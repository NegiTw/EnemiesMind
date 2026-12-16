"""High-throughput dual-batch worker pool, opponent wrapper, and reward/GAE engine
for EnemiesMind v0.1.0 Stage 1C.

Features:
  - Reuses the proven 8-worker spawn `Pipe` architecture from Stage 1B with
    `sts2_rs_em` in `fair_cycle_bag_external` mode (`max_open=128`).
  - Encodes enemy observations into compact NumPy arrays inside CPU workers.
  - Strictly disjoint training seeds (`1..100_000_000`) vs held-out evaluation
    seeds (`160_000_000..160_000_099`), with uniform 5-character sampling.
  - Opponent pool: frozen `allchar.e2ew` (`bf16` on `cuda:0`) with 70% greedy
    (`T=0.0`) + 30% stochastic (`T=0.4`) during training rollouts, and 100%
    greedy (`T=0.0`) during held-out evaluation.
  - Exact combat-horizon telescoping reward and multi-monster same-turn GAE
    alignment (`gamma=1.0, lam=1.0` across same-turn sequential monster choices;
    `gamma=0.97, lam=0.95` across turn boundaries; `done=True` at combat end).
"""

from __future__ import annotations

import json
import multiprocessing as mp
import os
import pathlib
import random
import struct
import sys
import time
from collections import Counter
from dataclasses import dataclass, field
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
if str(PYCLI_PYTHON) not in sys.path:
    sys.path.insert(0, str(PYCLI_PYTHON))

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import net as N
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from obs_encoder import (
    OBS_KEYS,
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

WEIGHTS_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "weights" / "allchar.e2ew"
CHARACTERS = ("Ironclad", "Silent", "Defect", "Regent", "Necrobinder")

# Strictly disjoint seed ranges
TRAIN_SEED_MIN = 1
TRAIN_SEED_MAX = 100_000_000
EVAL_SEED_START = 160_000_000
EVAL_SEED_END = 160_000_099  # inclusive (100 seeds/char = 500 runs)

# Reward & GAE constants
GAMMA_TURN = 0.97
GAE_LAMBDA_TURN = 0.95
GAMMA_SAME_TURN = 1.0
GAE_LAMBDA_SAME_TURN = 1.0
POTION_REWARD_WEIGHT = 0.15
DEATH_BONUS_REWARD = 2.0

CAPS = {
    "run_steps": 200_000,
    "fight_turns": 100,
    "fight_decisions": 1000,
    "run_decisions": 6000,
}


# ---------------------------------------------------------------------------
# 1. Seed & Task Helpers
# ---------------------------------------------------------------------------

def is_eval_seed(seed: int) -> bool:
    return EVAL_SEED_START <= int(seed) <= EVAL_SEED_END


def sample_train_task(
    rng: random.Random,
    stochastic_prob: float = 0.30,
    stochastic_temp: float = 0.40,
) -> tuple[int, str, float]:
    """Uniformly sample `(seed, character, player_temp)` strictly outside held-out seeds."""
    seed = rng.randint(TRAIN_SEED_MIN, TRAIN_SEED_MAX)
    assert not is_eval_seed(seed), f"Train seed {seed} overlapped held-out range!"
    char = CHARACTERS[rng.randrange(len(CHARACTERS))]
    temp = stochastic_temp if rng.random() < stochastic_prob else 0.0
    return seed, char, temp


def make_eval_tasks(n_per_char: int = 100) -> list[tuple[int, str, float]]:
    """Build deterministic held-out eval tasks (`160000000..160000000+n-1`, 100% greedy)."""
    assert 1 <= n_per_char <= (EVAL_SEED_END - EVAL_SEED_START + 1)
    return [(EVAL_SEED_START + i, c, 0.0) for i in range(n_per_char) for c in CHARACTERS]


# ---------------------------------------------------------------------------
# 2. Frozen `allchar.e2ew` Opponent Loader & Action Sampling
# ---------------------------------------------------------------------------

def load_allchar_e2ew(path: pathlib.Path = WEIGHTS_PATH, device: str = "cuda:0") -> tuple[N.E2ENet, dict[str, Any]]:
    with path.open("rb") as f:
        magic = f.read(4)
        if magic != b"E2EW":
            raise ValueError(f"Bad magic: {magic!r}")
        version, header_len = struct.unpack("<II", f.read(8))
        header = json.loads(f.read(header_len).decode("utf-8"))
        blob = f.read()

    cfg = N.NetConfig.from_dict(header["net"])
    filled = header.get("filled") or ()
    model = N.E2ENet(cfg, filled=filled)
    sd = model.state_dict()
    policy_keys = {k for k in sd if not (k.startswith("value.") or k == "priv_id_gain")}

    loaded: dict[str, torch.Tensor] = {}
    for t in header["tensors"]:
        name = t["name"]
        shape = tuple(int(x) for x in t["shape"])
        off = int(t["offset"])
        count = int(np.prod(shape))
        arr = np.frombuffer(blob, dtype="<f4", count=count, offset=off).reshape(shape).copy()
        loaded[name] = torch.from_numpy(arr)

    missing_policy = sorted(policy_keys - set(loaded))
    if missing_policy:
        raise RuntimeError(f"Missing policy keys: {missing_policy}")
    model.load_state_dict(loaded, strict=False)
    model.eval().to(device)
    for p in model.parameters():
        p.requires_grad_(False)
    model.bf16 = True
    model.amp_dtype = torch.bfloat16
    info = {
        "path": str(path),
        "version": version,
        "game_version": header.get("game_version"),
        "n_tensors_loaded": len(loaded),
    }
    return model, info


@torch.inference_mode()
def select_allchar_actions(
    model: N.E2ENet,
    merged_rb: dict[str, np.ndarray],
    temps: list[float],
    device: str = "cuda:0",
    use_amp: bool = True,
) -> list[int]:
    """Run frozen `allchar` on a batch of player states with per-row temperatures."""
    tb = N.to_batch(merged_rb, device, pin=True)
    logits = model.policy(tb, bf16=use_amp)[: tb.n_real]  # [B, A], fp32, -inf off opt_mask

    greedy_choices = logits.argmax(dim=-1)
    if all(t <= 0.0 for t in temps):
        return greedy_choices.cpu().tolist()

    temps_t = torch.tensor(temps, dtype=torch.float32, device=device)
    stoch_mask = temps_t > 0.0
    choices = greedy_choices.clone()
    if stoch_mask.any():
        s_logits = logits[stoch_mask] / temps_t[stoch_mask].unsqueeze(-1)
        s_probs = torch.softmax(s_logits, dim=-1)
        s_pick = torch.multinomial(s_probs, num_samples=1).squeeze(-1)
        choices[stoch_mask] = s_pick
    return choices.cpu().tolist()


# ---------------------------------------------------------------------------
# 3. Exact Multi-Monster Round Alignment & Telescoping Combat Reward Tracker
# ---------------------------------------------------------------------------

@dataclass
class FinalizedRound:
    """One resolved enemy decision round within a combat."""
    uids: list[int]
    reward: float
    done: bool
    next_uid: int | None
    hp_delta: float
    pot_delta: int
    died: bool


class CombatRewardTracker:
    """Tracks per-round enemy decisions inside a single run's combats.

    Multi-Monster & Telescoping Reward Math:
      - Within round `r`, monsters `k_1 < k_2 < ... < k_m` sequentially pick
        intents before the player acts. All share the same pre-round player HP
        `h_r`, fixed combat max HP `H_max` (captured at combat start so Feed or
        Fruit Juice never breaks telescoping), and potions counter `p_r`.
      - When round `r+1` starts (or combat ends at `r+1 = R`), round `r` gets:
            R_r = (h_r - h_{r+1}) / max(1, H_max)
                  + 0.15 * (p_{r+1} - p_r)
                  + (2.0 if player_died_in_combat else 0.0)
      - Exact telescoping invariant over any combat with rounds `0..R-1`:
            sum_r hp_delta_r == (h_0 - h_R) / max(1, H_max)
            sum_r pot_delta_r == combat_telemetry.potions_used
      - Credit assignment across sequential monsters `u_0, ..., u_{m-1}` in
        round `r`:
          * `u_0..u_{m-2}`: `reward = 0.0`, `gamma = 1.0`, `lam = 1.0`, `done = False`
          * `u_{m-1}`:      `reward = R_r`, `gamma = 0.97`, `lam = 0.95`, `done = (combat_ended)`
        With GAE backward recursion `A_t = delta_t + gamma_t * lam_t * A_{t+1}`,
        every monster `u_j` in round `r` receives the EXACT same return target
        `G_j = R_r + 0.97 * ...`, while its advantage `G_j - V(s_j)` is
        autoregressively baselined against the earlier monsters' committed intents!
    """

    def __init__(self) -> None:
        self.n_combats_seen: int = 0
        self.combat_active: bool = False
        self.combat_max_hp: int = 1
        self.player_acted_in_combat: bool = False
        self.in_round_batch: bool = False
        self.last_enemy_idx: int = -1
        self.last_combat_turn: int = -1

        self.pending_uids: list[int] = []
        self.round_start_hp: int = 0
        self.round_start_potions: list[str] = []
        self.accounted_potions_used: int = 0

    def reset_combat_state(self) -> None:
        self.combat_active = False
        self.combat_max_hp = 1
        self.player_acted_in_combat = False
        self.in_round_batch = False
        self.last_enemy_idx = -1
        self.last_combat_turn = -1
        self.pending_uids.clear()
        self.round_start_hp = 0
        self.round_start_potions.clear()
        self.accounted_potions_used = 0

    def on_player_step(self, is_combat: bool) -> None:
        if is_combat:
            self.in_round_batch = False
            self.player_acted_in_combat = True

    def on_combat_end(
        self,
        telem_entry: dict[str, Any],
        end_hp: int,
        new_n_combats: int,
    ) -> FinalizedRound | None:
        """Close the active combat using authoritative `CombatTelemetry` + `end_hp`."""
        self.n_combats_seen = new_n_combats
        if not self.pending_uids:
            self.reset_combat_state()
            return None

        died = not bool(telem_entry["won"])
        final_hp = 0 if died else int(end_hp)
        total_pots = int(telem_entry["potions_used"])
        pot_delta = total_pots - self.accounted_potions_used
        hp_delta = (self.round_start_hp - final_hp) / float(max(1, self.combat_max_hp))
        reward = hp_delta + POTION_REWARD_WEIGHT * float(pot_delta) + (DEATH_BONUS_REWARD if died else 0.0)

        out = FinalizedRound(
            uids=list(self.pending_uids),
            reward=float(reward),
            done=True,
            next_uid=None,
            hp_delta=float(hp_delta),
            pot_delta=int(pot_delta),
            died=died,
        )
        self.reset_combat_state()
        return out

    def on_enemy_decision(
        self,
        uid: int,
        *,
        enemy_idx: int,
        combat_turn: int,
        player_hp: int,
        player_max_hp: int,
        player_potions: list[str],
    ) -> tuple[FinalizedRound | None, int, bool, int]:
        """Register an enemy decision and finalize the previous round if a new round began.

        Returns:
            `(finalized_prev_round, effective_turn, is_initial_roll, potions_used_so_far)`
        """
        is_same_round = (
            self.combat_active
            and self.in_round_batch
            and (enemy_idx > self.last_enemy_idx)
            and (combat_turn == self.last_combat_turn)
        )

        finalized: FinalizedRound | None = None
        if not self.combat_active:
            self.combat_active = True
            self.combat_max_hp = max(1, int(player_max_hp))
            self.round_start_hp = int(player_hp)
            self.round_start_potions = list(player_potions)
            self.accounted_potions_used = 0
        elif not is_same_round:
            if self.pending_uids:
                cur_hp = int(player_hp)
                cur_pots = list(player_potions)
                pot_delta = int(sum((Counter(self.round_start_potions) - Counter(cur_pots)).values()))
                self.accounted_potions_used += pot_delta
                hp_delta = (self.round_start_hp - cur_hp) / float(max(1, self.combat_max_hp))
                reward = hp_delta + POTION_REWARD_WEIGHT * float(pot_delta)
                finalized = FinalizedRound(
                    uids=list(self.pending_uids),
                    reward=float(reward),
                    done=False,
                    next_uid=uid,
                    hp_delta=float(hp_delta),
                    pot_delta=pot_delta,
                    died=False,
                )
                self.pending_uids.clear()
            self.round_start_hp = int(player_hp)
            self.round_start_potions = list(player_potions)

        is_initial_roll = not self.player_acted_in_combat
        effective_turn = 1 if is_initial_roll else int(combat_turn) + 1

        self.pending_uids.append(uid)
        self.in_round_batch = True
        self.last_enemy_idx = int(enemy_idx)
        self.last_combat_turn = int(combat_turn)
        return finalized, effective_turn, is_initial_roll, self.accounted_potions_used


def compute_gae_segment(
    rewards: np.ndarray,
    values: np.ndarray,
    dones: np.ndarray,
    gammas: np.ndarray,
    lambdas: np.ndarray,
    next_value: float,
) -> tuple[np.ndarray, np.ndarray]:
    """Compute exact per-step GAE advantages and value targets for a single-combat segment.

    Supports heterogeneous per-step `(gamma_t, lambda_t)`:
      - Same-turn sequential monster edges: `gamma_t = 1.0`, `lambda_t = 1.0`
      - Cross-turn edges: `gamma_t = 0.97`, `lambda_t = 0.95`
    """
    T = len(rewards)
    advantages = np.zeros(T, dtype=np.float32)
    last_gae = 0.0
    for t in range(T - 1, -1, -1):
        not_done = 0.0 if dones[t] else 1.0
        next_v = float(next_value) if t == T - 1 else float(values[t + 1])
        delta = float(rewards[t]) + float(gammas[t]) * next_v * not_done - float(values[t])
        last_gae = delta + float(gammas[t]) * float(lambdas[t]) * not_done * last_gae
        advantages[t] = last_gae
    returns = advantages + values.astype(np.float32)
    return advantages, returns


# ---------------------------------------------------------------------------
# 4. Multi-Process CPU Worker Driving `sts2_rs_em`
# ---------------------------------------------------------------------------

def _open_env(seed: int, character: str, enemy_ai_mode: str = "fair_cycle_bag_external"):
    import sts2_rs_em

    rm = sts2_rs_em.RunManager(
        int(seed),
        character=character,
        ascension_level=10,
        neow_start=True,
        act1="roll",
        game_version="v0.111.0",
        mode="agent",
        interactive_potion_swap=True,
        enemy_ai_mode=enemy_ai_mode,
    )
    env = sts2_rs_em.E2eTrainEnv(
        rm,
        int(seed),
        encode=True,
        priv_=False,
        chars=True,
        game_version="v0.111.0",
        caps=CAPS,
    )
    row = env.reset()
    return env, row


def _finalize_run(
    sid: int,
    seed: int,
    char: str,
    env: Any,
    player_decisions: int,
    enemy_decisions: int,
) -> dict[str, Any]:
    term = env.terminal()
    telem = env.combat_telemetry()
    fi = env.fair_intel()
    n_combats = len(telem)
    total_hp_lost = sum(int(c["player_hp_lost"]) for c in telem)
    total_potions = sum(int(c["potions_used"]) for c in telem)
    total_enemy_dec_telem = sum(int(c["enemy_decisions_count"]) for c in telem)
    return {
        "slot_id": sid,
        "seed": seed,
        "character": char,
        "won": bool(term["won"]),
        "outcome": str(term["outcome"]),
        "floor": int(term["floor"]),
        "act": int(term["act"]),
        "bosses": int(term["bosses"]),
        "player_decisions": player_decisions,
        "enemy_decisions": enemy_decisions,
        "n_combats": n_combats,
        "total_hp_lost": total_hp_lost,
        "potions_used": total_potions,
        "enemy_decisions_count": total_enemy_dec_telem,
        "final_seen_cards": int(fi["n_unique_cards"]),
        "final_seen_relics": int(fi["n_unique_relics"]),
    }


@dataclass
class _WorkerSlot:
    sid: int
    seed: int
    char: str
    env: Any
    player_temp: float
    player_decisions: int = 0
    enemy_decisions: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)


def _check_combat_end(
    slot: _WorkerSlot,
    row: dict[str, Any] | None,
    finalized_out: list[tuple[int, list[int], float, bool, int | None]],
) -> None:
    """Detect if one or more combats ended and emit finalized reward rounds."""
    telem = slot.env.combat_telemetry()
    n_now = len(telem)
    if n_now <= slot.tracker.n_combats_seen:
        return

    entry = telem[slot.tracker.n_combats_seen]
    died = not bool(entry["won"])
    if died:
        end_hp = 0
    elif row is not None and row.get("turn_owner") == "enemy":
        # Back-to-back combat without OOC screen: new combat's starting HP == prev end HP
        end_hp = int(row["combat"]["player"]["hp"])
    else:
        end_hp = int(slot.env.rm().current_hp)

    fin = slot.tracker.on_combat_end(entry, end_hp=end_hp, new_n_combats=n_now)
    if fin is not None:
        finalized_out.append((slot.sid, fin.uids, fin.reward, fin.done, fin.next_uid))


def _worker_loop(conn: Any, worker_id: int, use_fair_intel: bool) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    if str(PYCLI_PYTHON) not in sys.path:
        sys.path.insert(0, str(PYCLI_PYTHON))
    stage1c_dir = str(pathlib.Path(__file__).resolve().parent)
    if stage1c_dir not in sys.path:
        sys.path.insert(0, stage1c_dir)

    slots: dict[int, _WorkerSlot] = {}
    # Globally unique decision IDs per worker (strided by 16 workers max, or offset)
    uid_counter = worker_id
    uid_stride = 64

    def next_uid() -> int:
        nonlocal uid_counter
        u = uid_counter
        uid_counter += uid_stride
        return u

    while True:
        try:
            msg = conn.recv()
        except EOFError:
            break
        cmd = msg[0]
        if cmd == "stop":
            break
        elif cmd == "reset_all":
            slots.clear()
            conn.send(("ok",))
        elif cmd == "step_dual":
            player_cmds, enemy_cmds, open_cmds = msg[1], msg[2], msg[3]
            t0 = time.perf_counter()

            ready_player_sids: list[int] = []
            ready_player_temps: list[float] = []
            ready_player_toks: list[Any] = []

            ready_enemy_sids: list[int] = []
            ready_enemy_uids: list[int] = []
            ready_enemy_obs: list[dict[str, np.ndarray]] = []

            finalized_rounds: list[tuple[int, list[int], float, bool, int | None]] = []
            discard_sids: list[tuple[int, list[int]]] = []
            done_runs: list[dict[str, Any]] = []

            def handle_row(slot: _WorkerSlot, row: dict[str, Any]) -> None:
                if slot.env.done:
                    _check_combat_end(slot, None, finalized_rounds)
                    if slot.tracker.pending_uids:
                        discard_sids.append((slot.sid, list(slot.tracker.pending_uids)))
                        slot.tracker.reset_combat_state()
                    done_runs.append(
                        _finalize_run(
                            slot.sid,
                            slot.seed,
                            slot.char,
                            slot.env,
                            slot.player_decisions,
                            slot.enemy_decisions,
                        )
                    )
                    slots.pop(slot.sid, None)
                    return

                owner = row.get("turn_owner")
                if owner == "enemy":
                    _check_combat_end(slot, row, finalized_rounds)
                    uid = next_uid()
                    cbt = row["combat"]
                    plr = cbt["player"]
                    fin, eff_turn, is_init, pots_used = slot.tracker.on_enemy_decision(
                        uid,
                        enemy_idx=int(row["enemy_idx"]),
                        combat_turn=int(cbt["turn"]),
                        player_hp=int(plr["hp"]),
                        player_max_hp=int(plr["max_hp"]),
                        player_potions=list(plr["potions"]),
                    )
                    if fin is not None:
                        finalized_rounds.append((slot.sid, fin.uids, fin.reward, fin.done, fin.next_uid))
                    obs = encode_enemy_obs(
                        row,
                        effective_turn=eff_turn,
                        is_initial_roll=is_init,
                        potions_used_this_combat=pots_used,
                        use_fair_intel=use_fair_intel,
                    )
                    ready_enemy_sids.append(slot.sid)
                    ready_enemy_uids.append(uid)
                    ready_enemy_obs.append(obs)
                else:
                    is_combat = bool(row.get("is_combat", False))
                    if not is_combat:
                        if slot.tracker.combat_active or slot.tracker.pending_uids:
                            _check_combat_end(slot, row, finalized_rounds)
                    else:
                        if slot.tracker.combat_active:
                            _check_combat_end(slot, row, finalized_rounds)
                        slot.tracker.on_player_step(True)

                    ready_player_sids.append(slot.sid)
                    ready_player_temps.append(slot.player_temp)
                    ready_player_toks.append(rsenv.tok_of(row["tok"]))

            for sid, choice in player_cmds:
                slot = slots[sid]
                row = slot.env.step(int(choice))
                slot.player_decisions += 1
                handle_row(slot, row)

            for sid, choice in enemy_cmds:
                slot = slots[sid]
                row = slot.env.step_enemy(int(choice))
                slot.enemy_decisions += 1
                handle_row(slot, row)

            for sid, seed, char, p_temp in open_cmds:
                env, row = _open_env(seed, char, "fair_cycle_bag_external")
                slot = _WorkerSlot(sid=sid, seed=seed, char=char, env=env, player_temp=p_temp)
                slots[sid] = slot
                handle_row(slot, row)

            player_rb = T.row_batch(ready_player_toks) if ready_player_toks else None
            if player_rb is not None:
                player_rb = C.compact_rows(player_rb)
            enemy_batch = stack_enemy_obs(ready_enemy_obs) if ready_enemy_obs else None
            dt_cpu = time.perf_counter() - t0

            conn.send(
                (
                    "dual_batch",
                    ready_player_sids,
                    ready_player_temps,
                    player_rb,
                    ready_enemy_sids,
                    ready_enemy_uids,
                    enemy_batch,
                    finalized_rounds,
                    discard_sids,
                    done_runs,
                    dt_cpu,
                )
            )


# ---------------------------------------------------------------------------
# 5. Dual-Batch Host Pool (Training Rollouts + Held-Out Evaluation)
# ---------------------------------------------------------------------------

@dataclass
class _PendingRecord:
    obs: dict[str, np.ndarray]
    action: int
    logp: float
    value: float


@dataclass
class _SegmentStep:
    obs: dict[str, np.ndarray]
    action: int
    logp: float
    value: float
    reward: float
    done: bool
    gamma: float
    lam: float


class EnemiesMindWorkerPool:
    """Dual-batch multi-process pool for concurrent `allchar` + `EnemiesMindNet` stepping."""

    def __init__(self, n_workers: int = 8, *, use_fair_intel: bool = True) -> None:
        self.n_workers = n_workers
        self.use_fair_intel = use_fair_intel
        ctx = mp.get_context("spawn")
        self.procs: list[Any] = []
        self.conns: list[Any] = []
        for wid in range(n_workers):
            parent_c, child_c = ctx.Pipe(duplex=True)
            p = ctx.Process(
                target=_worker_loop,
                args=(child_c, wid, use_fair_intel),
                daemon=True,
            )
            p.start()
            child_c.close()
            self.procs.append(p)
            self.conns.append(parent_c)

        # Persistent training pool state across PPO iterations
        self._train_initialized = False
        self._train_rng = random.Random(42)
        self._next_slot_id = 0
        self._slot_owner: dict[int, int] = {}
        self._active_per_worker: list[int] = [0] * n_workers
        self._n_active = 0
        self._next_player_cmds: list[list[tuple[int, int]]] = [[] for _ in range(n_workers)]
        self._next_enemy_cmds: list[list[tuple[int, int]]] = [[] for _ in range(n_workers)]
        self._pending_records: dict[int, _PendingRecord] = {}
        self._slot_segments: dict[int, list[_SegmentStep]] = {}
        self._slot_bootstrap_uid: dict[int, int] = {}

    def reset_all(self) -> None:
        for c in self.conns:
            c.send(("reset_all",))
        for c in self.conns:
            c.recv()
        self._train_initialized = False
        self._slot_owner.clear()
        self._active_per_worker = [0] * self.n_workers
        self._n_active = 0
        self._next_player_cmds = [[] for _ in range(self.n_workers)]
        self._next_enemy_cmds = [[] for _ in range(self.n_workers)]
        self._pending_records.clear()
        self._slot_segments.clear()
        self._slot_bootstrap_uid.clear()

    def close(self) -> None:
        for c in self.conns:
            try:
                c.send(("stop",))
            except Exception:
                pass
            c.close()
        for p in self.procs:
            p.join(timeout=5)
            if p.is_alive():
                p.kill()

    def _assign_train_opens(
        self,
        max_open: int,
        stochastic_prob: float = 0.30,
        stochastic_temp: float = 0.40,
    ) -> list[list[tuple[int, int, str, float]]]:
        per_w: list[list[tuple[int, int, str, float]]] = [[] for _ in range(self.n_workers)]
        while self._n_active < max_open:
            seed, char, temp = sample_train_task(self._train_rng, stochastic_prob, stochastic_temp)
            w = min(range(self.n_workers), key=lambda i: self._active_per_worker[i])
            sid = self._next_slot_id
            self._next_slot_id += 1
            self._slot_owner[sid] = w
            self._active_per_worker[w] += 1
            self._n_active += 1
            per_w[w].append((sid, seed, char, temp))
        return per_w

    def seed_train_rng(self, seed: int) -> None:
        self._train_rng = random.Random(seed)

    def init_train_pool(self, max_open: int = 128) -> None:
        self.reset_all()
        self._train_initialized = True
        self._train_max_open = max_open

    def collect_rollout(
        self,
        enemy_model: torch.nn.Module,
        allchar_model: N.E2ENet,
        *,
        rollout_steps: int = 8192,
        max_open: int = 128,
        device: str = "cuda:0",
        stochastic_prob: float = 0.30,
        stochastic_temp: float = 0.40,
    ) -> dict[str, Any]:
        """Collect `>= rollout_steps` finalized enemy transitions with exact GAE."""
        if not self._train_initialized:
            self.init_train_pool(max_open=max_open)

        enemy_model.eval()
        t0 = time.perf_counter()
        t_cpu = 0.0
        t_allchar = 0.0
        t_enemy_gpu = 0.0
        player_decisions = 0
        enemy_decisions = 0
        completed_runs: list[dict[str, Any]] = []
        completed_combats = 0
        combat_rewards: list[float] = []
        combat_deaths = 0

        # Flattened post-GAE training arrays accumulated as combats finish
        buf_obs: list[dict[str, np.ndarray]] = []
        buf_actions: list[int] = []
        buf_logps: list[float] = []
        buf_values: list[float] = []
        buf_advs: list[float] = []
        buf_rets: list[float] = []
        buf_rewards: list[float] = []

        def flush_segment(sid: int, next_val: float, is_combat_end: bool) -> None:
            nonlocal completed_combats, combat_deaths
            seg = self._slot_segments.pop(sid, None)
            self._slot_bootstrap_uid.pop(sid, None)
            if not seg:
                return
            rewards = np.array([s.reward for s in seg], dtype=np.float32)
            values = np.array([s.value for s in seg], dtype=np.float32)
            dones = np.array([s.done for s in seg], dtype=np.bool_)
            gammas = np.array([s.gamma for s in seg], dtype=np.float32)
            lambdas = np.array([s.lam for s in seg], dtype=np.float32)
            advs, rets = compute_gae_segment(rewards, values, dones, gammas, lambdas, next_val)
            for i, s in enumerate(seg):
                buf_obs.append(s.obs)
                buf_actions.append(s.action)
                buf_logps.append(s.logp)
                buf_values.append(s.value)
                buf_advs.append(float(advs[i]))
                buf_rets.append(float(rets[i]))
                buf_rewards.append(s.reward)
            if is_combat_end:
                completed_combats += 1
                total_r = float(rewards.sum())
                combat_rewards.append(total_r)
                if seg[-1].reward >= DEATH_BONUS_REWARD * 0.8:
                    combat_deaths += 1

        def total_buffered() -> int:
            return len(buf_actions) + sum(len(v) for v in self._slot_segments.values())

        with torch.inference_mode():
            while total_buffered() < rollout_steps:
                open_cmds = self._assign_train_opens(max_open, stochastic_prob, stochastic_temp)

                t_c0 = time.perf_counter()
                active_workers = []
                for w in range(self.n_workers):
                    if self._next_player_cmds[w] or self._next_enemy_cmds[w] or open_cmds[w]:
                        self.conns[w].send(
                            ("step_dual", self._next_player_cmds[w], self._next_enemy_cmds[w], open_cmds[w])
                        )
                        active_workers.append(w)

                p_sids: list[int] = []
                p_temps: list[float] = []
                p_rbs: list[dict[str, np.ndarray]] = []
                e_sids: list[int] = []
                e_uids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []
                all_finalized: list[tuple[int, list[int], float, bool, int | None]] = []
                all_discards: list[tuple[int, list[int]]] = []

                for w in active_workers:
                    (
                        _,
                        rp_sids,
                        rp_temps,
                        p_rb,
                        re_sids,
                        re_uids,
                        e_batch,
                        fin_rounds,
                        discards,
                        d_runs,
                        _dt_w,
                    ) = self.conns[w].recv()
                    if p_rb is not None:
                        p_sids.extend(rp_sids)
                        p_temps.extend(rp_temps)
                        p_rbs.append(p_rb)
                    if e_batch is not None:
                        e_sids.extend(re_sids)
                        e_uids.extend(re_uids)
                        e_batches.append(e_batch)
                    all_finalized.extend(fin_rounds)
                    all_discards.extend(discards)
                    for d in d_runs:
                        completed_runs.append(d)
                        sid = d["slot_id"]
                        owner = self._slot_owner.pop(sid)
                        self._active_per_worker[owner] -= 1
                        self._n_active -= 1
                t_cpu += time.perf_counter() - t_c0

                self._next_player_cmds = [[] for _ in range(self.n_workers)]
                self._next_enemy_cmds = [[] for _ in range(self.n_workers)]

                # 1. Run `EnemiesMindNet` on ready enemy decisions FIRST so next_uid values exist
                if e_sids:
                    t_e0 = time.perf_counter()
                    merged_e = concat_enemy_obs_batches(e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    acts_t, logps_t, _ents_t, vals_t = enemy_model.get_action_and_value(obs_t, greedy=False)
                    acts_np = acts_t.cpu().numpy()
                    logps_np = logps_t.cpu().numpy()
                    vals_np = vals_t.cpu().numpy()
                    t_enemy_gpu += time.perf_counter() - t_e0

                    enemy_decisions += len(e_sids)
                    for i, (sid, uid) in enumerate(zip(e_sids, e_uids, strict=True)):
                        single_obs = {k: merged_e[k][i].copy() for k in OBS_KEYS}
                        act_i = int(acts_np[i])
                        self._pending_records[uid] = _PendingRecord(
                            obs=single_obs,
                            action=act_i,
                            logp=float(logps_np[i]),
                            value=float(vals_np[i]),
                        )
                        self._next_enemy_cmds[self._slot_owner[sid]].append((sid, act_i))

                # 2. Process finalized rounds into per-slot segments & flush completed combats
                for sid, uids, r_round, done, next_uid in all_finalized:
                    seg = self._slot_segments.setdefault(sid, [])
                    n_u = len(uids)
                    for idx_u, u in enumerate(uids):
                        rec = self._pending_records.pop(u, None)
                        if rec is None:
                            continue
                        is_last = idx_u == (n_u - 1)
                        seg.append(
                            _SegmentStep(
                                obs=rec.obs,
                                action=rec.action,
                                logp=rec.logp,
                                value=rec.value,
                                reward=r_round if is_last else 0.0,
                                done=done if is_last else False,
                                gamma=GAMMA_TURN if is_last else GAMMA_SAME_TURN,
                                lam=GAE_LAMBDA_TURN if is_last else GAE_LAMBDA_SAME_TURN,
                            )
                        )
                    if done:
                        flush_segment(sid, next_val=0.0, is_combat_end=True)
                    elif next_uid is not None:
                        self._slot_bootstrap_uid[sid] = next_uid

                # 3. Clean up any truncated/errored runs' unfinalized records
                for sid, bad_uids in all_discards:
                    for u in bad_uids:
                        self._pending_records.pop(u, None)
                    self._slot_segments.pop(sid, None)
                    self._slot_bootstrap_uid.pop(sid, None)

                # 4. Run frozen `allchar` on ready player decisions
                if p_sids:
                    t_a0 = time.perf_counter()
                    merged_p = (
                        p_rbs[0]
                        if len(p_rbs) == 1
                        else {k: np.concatenate([b[k] for b in p_rbs], axis=0) for k in p_rbs[0]}
                    )
                    p_choices = select_allchar_actions(allchar_model, merged_p, p_temps, device=device, use_amp=True)
                    t_allchar += time.perf_counter() - t_a0
                    player_decisions += len(p_sids)
                    for sid, ch in zip(p_sids, p_choices, strict=True):
                        self._next_player_cmds[self._slot_owner[sid]].append((sid, int(ch)))

        # Flush any open mid-combat segments using exact bootstrap V(next_uid)
        for sid in list(self._slot_segments.keys()):
            b_uid = self._slot_bootstrap_uid.get(sid)
            if b_uid is not None and b_uid in self._pending_records:
                b_val = self._pending_records[b_uid].value
            else:
                b_val = 0.0
            flush_segment(sid, next_val=b_val, is_combat_end=False)

        wall_s = time.perf_counter() - t0
        obs_batch = stack_enemy_obs(buf_obs)
        return {
            "obs": obs_batch,
            "actions": np.array(buf_actions, dtype=np.int64),
            "logps": np.array(buf_logps, dtype=np.float32),
            "values": np.array(buf_values, dtype=np.float32),
            "advantages": np.array(buf_advs, dtype=np.float32),
            "returns": np.array(buf_rets, dtype=np.float32),
            "rewards": np.array(buf_rewards, dtype=np.float32),
            "stats": {
                "n_transitions": len(buf_actions),
                "enemy_decisions": enemy_decisions,
                "player_decisions": player_decisions,
                "completed_runs": len(completed_runs),
                "completed_combats": completed_combats,
                "mean_combat_reward": float(np.mean(combat_rewards)) if combat_rewards else 0.0,
                "train_win_rate_pct": (
                    100.0 * sum(1 for r in completed_runs if r["won"]) / len(completed_runs)
                    if completed_runs
                    else 0.0
                ),
                "train_errors": sum(1 for r in completed_runs if r["outcome"] == "error"),
                "wall_s": wall_s,
                "enemy_dec_per_s": enemy_decisions / wall_s if wall_s > 0 else 0.0,
                "player_dec_per_s": player_decisions / wall_s if wall_s > 0 else 0.0,
                "runs_per_s": len(completed_runs) / wall_s if wall_s > 0 else 0.0,
                "t_cpu_s": t_cpu,
                "t_allchar_s": t_allchar,
                "t_enemy_gpu_s": t_enemy_gpu,
            },
        }

    def run_eval(
        self,
        enemy_model: torch.nn.Module,
        allchar_model: N.E2ENet,
        *,
        n_per_char: int = 100,
        max_open: int = 128,
        device: str = "cuda:0",
    ) -> dict[str, Any]:
        """Run deterministic held-out evaluation (greedy EnemiesMind vs greedy allchar).

        Note: Resets pool slots before and after eval so training state stays isolated.
        """
        self.reset_all()
        enemy_model.eval()
        tasks = make_eval_tasks(n_per_char=n_per_char)
        pending = list(tasks)

        next_sid = 0
        slot_owner: dict[int, int] = {}
        active_per_w = [0] * self.n_workers
        n_active = 0

        def assign_opens() -> list[list[tuple[int, int, str, float]]]:
            nonlocal next_sid, n_active
            per_w: list[list[tuple[int, int, str, float]]] = [[] for _ in range(self.n_workers)]
            while pending and n_active < max_open:
                seed, char, temp = pending.pop(0)
                w = min(range(self.n_workers), key=lambda i: active_per_w[i])
                sid = next_sid
                next_sid += 1
                slot_owner[sid] = w
                active_per_w[w] += 1
                n_active += 1
                per_w[w].append((sid, seed, char, temp))
            return per_w

        torch.cuda.synchronize()
        t0 = time.perf_counter()
        results: list[dict[str, Any]] = []
        p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        open_cmds = assign_opens()

        with torch.inference_mode():
            while n_active > 0 or pending:
                active_workers = []
                for w in range(self.n_workers):
                    if p_cmds[w] or e_cmds[w] or open_cmds[w]:
                        self.conns[w].send(("step_dual", p_cmds[w], e_cmds[w], open_cmds[w]))
                        active_workers.append(w)

                p_sids: list[int] = []
                p_temps: list[float] = []
                p_rbs: list[dict[str, np.ndarray]] = []
                e_sids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []

                for w in active_workers:
                    (
                        _,
                        rp_sids,
                        rp_temps,
                        p_rb,
                        re_sids,
                        _re_uids,
                        e_batch,
                        _fin,
                        _disc,
                        d_runs,
                        _dt_w,
                    ) = self.conns[w].recv()
                    if p_rb is not None:
                        p_sids.extend(rp_sids)
                        p_temps.extend(rp_temps)
                        p_rbs.append(p_rb)
                    if e_batch is not None:
                        e_sids.extend(re_sids)
                        e_batches.append(e_batch)
                    for d in d_runs:
                        results.append(d)
                        sid = d["slot_id"]
                        owner = slot_owner.pop(sid)
                        active_per_w[owner] -= 1
                        n_active -= 1

                open_cmds = assign_opens()
                p_cmds = [[] for _ in range(self.n_workers)]
                e_cmds = [[] for _ in range(self.n_workers)]

                if e_sids:
                    merged_e = concat_enemy_obs_batches(e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    acts_t, _, _, _ = enemy_model.get_action_and_value(obs_t, greedy=True)
                    for sid, act in zip(e_sids, acts_t.cpu().tolist(), strict=True):
                        e_cmds[slot_owner[sid]].append((sid, int(act)))

                if p_sids:
                    merged_p = (
                        p_rbs[0]
                        if len(p_rbs) == 1
                        else {k: np.concatenate([b[k] for b in p_rbs], axis=0) for k in p_rbs[0]}
                    )
                    p_choices = select_allchar_actions(allchar_model, merged_p, p_temps, device=device, use_amp=True)
                    for sid, ch in zip(p_sids, p_choices, strict=True):
                        p_cmds[slot_owner[sid]].append((sid, int(ch)))

                if not p_sids and not e_sids and not any(open_cmds):
                    break

        torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0
        self.reset_all()
        return summarize_eval(results, wall_s=wall_s, n_per_char=n_per_char)


def summarize_subset(rows: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(rows)
    if n == 0:
        return {}
    wins = sum(1 for r in rows if r["won"])
    act3_plus = sum(1 for r in rows if r["act"] >= 3)
    errors = sum(1 for r in rows if r["outcome"] == "error")
    total_combats = sum(r["n_combats"] for r in rows)
    total_hp_lost = sum(r["total_hp_lost"] for r in rows)
    total_potions = sum(r["potions_used"] for r in rows)
    total_pdec = sum(r["player_decisions"] for r in rows)
    total_edec = sum(r["enemy_decisions_count"] for r in rows)
    return {
        "n_runs": n,
        "wins": wins,
        "win_rate_pct": 100.0 * wins / n,
        "mean_floor": sum(r["floor"] for r in rows) / n,
        "act3_plus_pct": 100.0 * act3_plus / n,
        "errors": errors,
        "total_combats": total_combats,
        "mean_hp_lost_per_combat": total_hp_lost / total_combats if total_combats else 0.0,
        "mean_potions_used_per_run": total_potions / n,
        "mean_player_dec_per_run": total_pdec / n,
        "mean_enemy_dec_per_run": total_edec / n,
        "total_player_decisions": total_pdec,
        "total_enemy_decisions": total_edec,
    }


def summarize_eval(results: list[dict[str, Any]], *, wall_s: float, n_per_char: int) -> dict[str, Any]:
    overall = summarize_subset(results)
    per_char = {
        c: summarize_subset([r for r in results if r["character"] == c])
        for c in CHARACTERS
        if any(r["character"] == c for r in results)
    }
    n_runs = overall.get("n_runs", 0)
    return {
        "n_per_char": n_per_char,
        "wall_s": wall_s,
        "runs_per_s": n_runs / wall_s if wall_s > 0 else 0.0,
        "player_dec_per_s": overall.get("total_player_decisions", 0) / wall_s if wall_s > 0 else 0.0,
        "enemy_dec_per_s": overall.get("total_enemy_decisions", 0) / wall_s if wall_s > 0 else 0.0,
        "overall": overall,
        "per_char": per_char,
    }
