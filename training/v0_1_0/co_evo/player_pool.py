"""Round 1A (`allchar_adapted` vs frozen `enemiesmindv0.1.0`) dual-batch worker pool.

Collects 100% natural Floor 1 -> Act 3 player rollouts across all 5 characters using
`sts2_rs_em.E2eTrainEnv(..., encode=True, priv_=True, chars=True, detail=True, game_version="v0.111.0")`
with `enemy_ai_mode="fair_cycle_bag_external"`, routing `turn_owner == "enemy"` to
frozen `stage1c/best_heldout.pt` (greedy `T=0.0`, `FairIntel ON`).

Also supports deterministic held-out evaluation (`N=500`, seeds `160000000..160000099`,
100/char, greedy) against both frozen `enemiesmindv0.1.0` and `vanilla` enemies.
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
from dataclasses import dataclass, field
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import net as N
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from env_pool import CombatRewardTracker
from model import EnemiesMindConfig, EnemiesMindNet
from obs_encoder import (
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

WEIGHTS_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "weights" / "allchar.e2ew"
ENEMIESMIND_CKPT = STAGE1C_DIR / "best_heldout.pt"
CHARACTERS = ("Ironclad", "Silent", "Defect", "Regent", "Necrobinder")

# Strictly disjoint seed ranges (0 overlap with held-out 160000000..160000099)
TRAIN_SEED_MIN = 1
TRAIN_SEED_MAX = 100_000_000
EVAL_SEED_START = 160_000_000
EVAL_SEED_END = 160_000_099

CAPS = {
    "run_steps": 200_000,
    "fight_turns": 100,
    "fight_decisions": 1000,
    "run_decisions": 6000,
}


def is_eval_seed(seed: int) -> bool:
    return EVAL_SEED_START <= int(seed) <= EVAL_SEED_END


def sample_train_task(rng: random.Random) -> tuple[int, str]:
    seed = rng.randint(TRAIN_SEED_MIN, TRAIN_SEED_MAX)
    assert not is_eval_seed(seed), f"Train seed {seed} overlapped held-out range!"
    char = CHARACTERS[rng.randrange(len(CHARACTERS))]
    return seed, char


def make_eval_tasks(n_per_char: int = 100) -> list[tuple[int, str]]:
    assert 1 <= n_per_char <= (EVAL_SEED_END - EVAL_SEED_START + 1)
    return [(EVAL_SEED_START + i, c) for i in range(n_per_char) for c in CHARACTERS]


# ---------------------------------------------------------------------------
# Model Loaders (allchar.e2ew & frozen stage1c/best_heldout.pt)
# ---------------------------------------------------------------------------

def load_allchar_e2ew_model(
    path: pathlib.Path = WEIGHTS_PATH,
    *,
    device: str = "cuda:0",
    trainable: bool = False,
) -> tuple[N.E2ENet, dict[str, Any]]:
    """Load `allchar.e2ew` into `E2ENet` (`strict=False`), preserving exact header metadata."""
    with path.open("rb") as f:
        magic = f.read(4)
        if magic != b"E2EW":
            raise ValueError(f"Bad magic: {magic!r}")
        version, header_len = struct.unpack("<II", f.read(8))
        header = json.loads(f.read(header_len).decode("utf-8"))
        blob = f.read()

    cfg = N.NetConfig.from_dict(header["net"])
    filled = tuple(header.get("filled") or ())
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

    res = model.load_state_dict(loaded, strict=False)
    # Verify only value.* and priv_id_gain are missing
    unexpected_missing = [
        k for k in res.missing_keys if not (k.startswith("value.") or k == "priv_id_gain")
    ]
    if unexpected_missing or res.unexpected_keys:
        raise RuntimeError(
            f"Unexpected state_dict diff: missing={unexpected_missing}, unexpected={res.unexpected_keys}"
        )

    model.prior_sha256 = header.get("prior_sha256")
    N.check_prior(model, str(path))

    model.to(device)
    model.bf16 = True
    model.amp_dtype = torch.bfloat16
    if trainable:
        model.train()
        for p in model.parameters():
            p.requires_grad_(True)
    else:
        model.eval()
        for p in model.parameters():
            p.requires_grad_(False)

    return model, header


def load_frozen_enemiesmind(
    path: pathlib.Path = ENEMIESMIND_CKPT,
    device: str = "cuda:0",
) -> tuple[EnemiesMindNet, dict[str, Any]]:
    ckpt = torch.load(path, map_location="cpu", weights_only=False)
    cfg = EnemiesMindConfig.from_dict(ckpt["cfg"])
    assert cfg.use_fair_intel is True, "Expected FairIntel ON for frozen stage1c/best_heldout.pt"
    model = EnemiesMindNet(cfg)
    model.load_state_dict(ckpt["model_state"])
    model.eval().to(device)
    for p in model.parameters():
        p.requires_grad_(False)
    info = {
        "path": str(path),
        "iteration": int(ckpt.get("iteration", 0)),
        "total_enemy_decisions": int(ckpt.get("total_enemy_decisions", 0)),
        "params": model.count_parameters(),
        "use_fair_intel": cfg.use_fair_intel,
    }
    return model, info


def concat_compact_rbs(rbs: list[dict[str, np.ndarray]]) -> dict[str, np.ndarray]:
    if len(rbs) == 1:
        return rbs[0]
    return {k: np.concatenate([b[k] for b in rbs], axis=0) for k in rbs[0]}


# ---------------------------------------------------------------------------
# Multi-Process CPU Worker
# ---------------------------------------------------------------------------

def _open_env(
    seed: int,
    character: str,
    enemy_ai_mode: str,
    priv_: bool,
    detail: bool,
):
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
        priv_=priv_,
        chars=True,
        detail=detail,
        game_version="v0.111.0",
        caps=CAPS,
    )
    row = env.reset()
    return env, row


def _finalize_run(
    sid: int,
    run_uid: int,
    seed: int,
    char: str,
    env: Any,
    player_decisions: int,
    enemy_decisions: int,
) -> dict[str, Any]:
    term = env.terminal()
    telem = env.combat_telemetry()
    n_combats = len(telem)
    total_hp_lost = sum(int(c["player_hp_lost"]) for c in telem)
    total_potions = sum(int(c["potions_used"]) for c in telem)
    total_enemy_dec_telem = sum(int(c["enemy_decisions_count"]) for c in telem)
    return {
        "slot_id": sid,
        "run_uid": run_uid,
        "seed": seed,
        "character": char,
        "won": bool(term["won"]),
        "outcome": str(term["outcome"]),
        "reward": float(term["reward"]),
        "total_reward": float(term["total_reward"]),
        "floor": int(term["floor"]),
        "act": int(term["act"]),
        "bosses": int(term["bosses"]),
        "player_decisions": player_decisions,
        "enemy_decisions": enemy_decisions,
        "n_combats": n_combats,
        "total_hp_lost": total_hp_lost,
        "potions_used": total_potions,
        "enemy_decisions_count": total_enemy_dec_telem,
    }


@dataclass
class _WorkerSlot:
    sid: int
    run_uid: int
    seed: int
    char: str
    env: Any
    enemy_ai_mode: str
    player_decisions: int = 0
    enemy_decisions: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)


def _sync_tracker_combat_end(slot: _WorkerSlot, row: dict[str, Any] | None) -> None:
    telem = slot.env.combat_telemetry()
    n_now = len(telem)
    if n_now <= slot.tracker.n_combats_seen:
        return
    entry = telem[slot.tracker.n_combats_seen]
    died = not bool(entry["won"])
    if died:
        end_hp = 0
    elif row is not None and row.get("turn_owner") == "enemy":
        end_hp = int(row["combat"]["player"]["hp"])
    else:
        end_hp = int(slot.env.rm().current_hp)
    slot.tracker.on_combat_end(entry, end_hp=end_hp, new_n_combats=n_now)


def _worker_loop(conn: Any, worker_id: int) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR)):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    slots: dict[int, _WorkerSlot] = {}
    uid_counter = worker_id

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

            ready_p_sids: list[int] = []
            ready_p_meta: list[tuple[float, bool, int, int, int]] = []
            ready_p_toks: list[Any] = []

            ready_e_sids: list[int] = []
            ready_e_obs: list[dict[str, np.ndarray]] = []

            done_runs: list[dict[str, Any]] = []

            def handle_row(slot: _WorkerSlot, row: dict[str, Any]) -> None:
                if slot.env.done:
                    if slot.enemy_ai_mode == "fair_cycle_bag_external":
                        _sync_tracker_combat_end(slot, None)
                    done_runs.append(
                        _finalize_run(
                            slot.sid,
                            slot.run_uid,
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
                    _sync_tracker_combat_end(slot, row)
                    nonlocal uid_counter
                    uid_counter += 64
                    cbt = row["combat"]
                    plr = cbt["player"]
                    _, eff_turn, is_init, pots_used = slot.tracker.on_enemy_decision(
                        uid_counter,
                        enemy_idx=int(row["enemy_idx"]),
                        combat_turn=int(cbt["turn"]),
                        player_hp=int(plr["hp"]),
                        player_max_hp=int(plr["max_hp"]),
                        player_potions=list(plr["potions"]),
                    )
                    obs = encode_enemy_obs(
                        row,
                        effective_turn=eff_turn,
                        is_initial_roll=is_init,
                        potions_used_this_combat=pots_used,
                        use_fair_intel=True,
                    )
                    ready_e_sids.append(slot.sid)
                    ready_e_obs.append(obs)
                else:
                    is_combat = bool(row.get("is_combat", False))
                    if slot.enemy_ai_mode == "fair_cycle_bag_external":
                        if not is_combat:
                            if slot.tracker.combat_active or slot.tracker.pending_uids:
                                _sync_tracker_combat_end(slot, row)
                        else:
                            if slot.tracker.combat_active:
                                _sync_tracker_combat_end(slot, row)
                            slot.tracker.on_player_step(True)

                    tok = rsenv.tok_of(row["tok"])
                    ready_p_sids.append(slot.sid)
                    ready_p_meta.append(
                        (
                            float(row["reward"]),
                            is_combat,
                            int(row["dtype"]),
                            int(row["n_classes"]),
                            int(len(tok.sec)),
                        )
                    )
                    ready_p_toks.append(tok)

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

            for sid, run_uid, seed, char, ai_mode, priv_, detail in open_cmds:
                env, row = _open_env(seed, char, ai_mode, priv_, detail)
                slot = _WorkerSlot(
                    sid=sid,
                    run_uid=run_uid,
                    seed=seed,
                    char=char,
                    env=env,
                    enemy_ai_mode=ai_mode,
                )
                slots[sid] = slot
                handle_row(slot, row)

            p_rb = C.compact_rows(T.row_batch(ready_p_toks)) if ready_p_toks else None
            e_batch = stack_enemy_obs(ready_e_obs) if ready_e_obs else None
            dt_cpu = time.perf_counter() - t0

            conn.send(
                (
                    "dual_batch",
                    ready_p_sids,
                    ready_p_meta,
                    p_rb,
                    ready_e_sids,
                    e_batch,
                    done_runs,
                    dt_cpu,
                )
            )


# ---------------------------------------------------------------------------
# Host Pool: Player Rollout Collector + Held-Out Evaluator
# ---------------------------------------------------------------------------

@dataclass
class _ActiveSlotState:
    sid: int
    run_uid: int
    worker: int
    seed: int
    char: str
    t: int = 0
    last_row_idx: int | None = None
    # Pending player decision (waiting to be acted on or used as bootstrap row)
    pending_rb: dict[str, np.ndarray] | None = None  # 1-row compact row_batch
    pending_meta: tuple[bool, int, int, int] | None = None  # (is_combat, dtype, n_classes, n_tok)


def _extract_single_compact_rows(
    rb: dict[str, np.ndarray],
) -> list[dict[str, np.ndarray]]:
    """Slice a compact row batch into a list of 1-row compact row batches (only for bootstrap/pending)."""
    from ppo.e2e import rowstore

    ch = rowstore.Chunk(rb)
    return [rowstore.take(ch, np.array([i], dtype=np.int64)) for i in range(ch.n)]


class PlayerCoEvoPool:
    """8-worker dual-batch pool for player PPO+KL fine-tuning & held-out evaluation."""

    def __init__(self, n_workers: int = 8) -> None:
        self.n_workers = n_workers
        ctx = mp.get_context("spawn")
        self.procs: list[Any] = []
        self.conns: list[Any] = []
        for wid in range(n_workers):
            parent_c, child_c = ctx.Pipe(duplex=True)
            p = ctx.Process(target=_worker_loop, args=(child_c, wid), daemon=True)
            p.start()
            child_c.close()
            self.procs.append(p)
            self.conns.append(parent_c)

        self._train_rng = random.Random(2026)
        self._next_sid = 0
        self._next_run_uid = 1
        self._slots: dict[int, _ActiveSlotState] = {}
        self._active_per_w: list[int] = [0] * n_workers
        self._train_initialized = False

    def seed_train_rng(self, seed: int) -> None:
        self._train_rng = random.Random(seed)

    def reset_all(self) -> None:
        for c in self.conns:
            c.send(("reset_all",))
        for c in self.conns:
            c.recv()
        self._slots.clear()
        self._active_per_w = [0] * self.n_workers
        self._train_initialized = False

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
        self, max_open: int
    ) -> list[list[tuple[int, int, int, str, str, bool, bool]]]:
        per_w: list[list[tuple[int, int, int, str, str, bool, bool]]] = [
            [] for _ in range(self.n_workers)
        ]
        while len(self._slots) < max_open:
            seed, char = sample_train_task(self._train_rng)
            w = min(range(self.n_workers), key=lambda i: self._active_per_w[i])
            sid = self._next_sid
            self._next_sid += 1
            run_uid = self._next_run_uid
            self._next_run_uid += 1
            self._slots[sid] = _ActiveSlotState(
                sid=sid, run_uid=run_uid, worker=w, seed=seed, char=char
            )
            self._active_per_w[w] += 1
            per_w[w].append((sid, run_uid, seed, char, "fair_cycle_bag_external", True, True))
        return per_w

    def collect_rollout(
        self,
        player_net: N.E2ENet,
        enemy_net: EnemiesMindNet,
        *,
        iter_decisions: int = 50_000,
        max_open: int = 128,
        device: str = "cuda:0",
        temperature: float = 1.0,
    ) -> dict[str, Any]:
        """Collect `>= iter_decisions` on-policy player transitions + exact bootstrap cut rows."""
        from ppo.e2e import rowstore

        if not self._train_initialized:
            self.reset_all()
            self._train_initialized = True

        player_net.eval()
        enemy_net.eval()

        t0 = time.perf_counter()
        t_cpu = 0.0
        t_player_gpu = 0.0
        t_enemy_gpu = 0.0
        enemy_decisions = 0
        completed_runs: list[dict[str, Any]] = []

        # Reset per-iteration last_row_idx on all persistent open slots
        for st in self._slots.values():
            st.last_row_idx = None

        # Per-row table columns (aligned with chunked compact row_batches)
        rb_chunks: list[dict[str, np.ndarray]] = []
        col_run_uid: list[int] = []
        col_t: list[int] = []
        col_is_combat: list[bool] = []
        col_dtype: list[int] = []
        col_n_classes: list[int] = []
        col_n_tok: list[int] = []
        col_action: list[int] = []
        col_logp_behav: list[float] = []
        col_reward: list[float] = []
        col_done: list[bool] = []
        col_bootstrap: list[bool] = []

        n_acted = 0
        enemy_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]

        def _dispatch_step(
            p_cmds: list[list[tuple[int, int]]],
            e_cmds: list[list[tuple[int, int]]],
            o_cmds: list[list[tuple[int, int, int, str, str, bool, bool]]],
        ) -> tuple[
            list[int],
            list[tuple[float, bool, int, int, int]],
            dict[str, np.ndarray] | None,
            list[int],
            dict[str, np.ndarray] | None,
        ]:
            nonlocal t_cpu
            tc0 = time.perf_counter()
            active_w = []
            for w in range(self.n_workers):
                if p_cmds[w] or e_cmds[w] or o_cmds[w]:
                    self.conns[w].send(("step_dual", p_cmds[w], e_cmds[w], o_cmds[w]))
                    active_w.append(w)

            rp_sids_all: list[int] = []
            rp_meta_all: list[tuple[float, bool, int, int, int]] = []
            p_rbs: list[dict[str, np.ndarray]] = []
            re_sids_all: list[int] = []
            e_batches: list[dict[str, np.ndarray]] = []

            for w in active_w:
                _, rp_sids, rp_meta, p_rb, re_sids, e_batch, d_runs, _dt = self.conns[w].recv()
                if p_rb is not None:
                    rp_sids_all.extend(rp_sids)
                    rp_meta_all.extend(rp_meta)
                    p_rbs.append(p_rb)
                if e_batch is not None:
                    re_sids_all.extend(re_sids)
                    e_batches.append(e_batch)
                for d in d_runs:
                    completed_runs.append(d)
                    sid = d["slot_id"]
                    st = self._slots.pop(sid)
                    self._active_per_w[st.worker] -= 1
                    if st.last_row_idx is not None:
                        col_reward[st.last_row_idx] = float(d["reward"])
                        col_done[st.last_row_idx] = True
            t_cpu += time.perf_counter() - tc0

            merged_p = concat_compact_rbs(p_rbs) if p_rbs else None
            merged_e = concat_enemy_obs_batches(e_batches) if e_batches else None
            return rp_sids_all, rp_meta_all, merged_p, re_sids_all, merged_e

        def _score_and_act_player(
            sids: list[int],
            metas: list[tuple[bool, int, int, int]],
            rb: dict[str, np.ndarray],
        ) -> list[list[tuple[int, int]]]:
            nonlocal t_player_gpu, n_acted
            tp0 = time.perf_counter()
            tb = N.to_batch(rb, device, pin=True)
            logits = player_net.policy(tb, bf16=True)[: tb.n_real]  # [B, A], fp32, -inf off mask
            log_probs = torch.log_softmax(logits, dim=-1)
            if temperature <= 0.0:
                acts_t = logits.argmax(dim=-1)
            elif temperature == 1.0:
                probs = log_probs.exp()
                acts_t = torch.multinomial(probs, num_samples=1).squeeze(-1)
            else:
                scaled = torch.log_softmax(logits / temperature, dim=-1)
                acts_t = torch.multinomial(scaled.exp(), num_samples=1).squeeze(-1)
            lp_t = log_probs.gather(1, acts_t[:, None]).squeeze(1)
            acts = acts_t.cpu().tolist()
            lps = lp_t.cpu().tolist()
            t_player_gpu += time.perf_counter() - tp0

            rb_chunks.append(rb)
            p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
            for sid, (is_cbt, dt, nc, ntok), act, lp in zip(sids, metas, acts, lps, strict=True):
                st = self._slots[sid]
                idx = len(col_run_uid)
                col_run_uid.append(st.run_uid)
                col_t.append(st.t)
                col_is_combat.append(is_cbt)
                col_dtype.append(dt)
                col_n_classes.append(nc)
                col_n_tok.append(ntok)
                col_action.append(int(act))
                col_logp_behav.append(float(lp))
                col_reward.append(0.0)
                col_done.append(False)
                col_bootstrap.append(False)
                st.last_row_idx = idx
                st.t += 1
                st.pending_rb = None
                st.pending_meta = None
                p_cmds[st.worker].append((sid, int(act)))
                n_acted += 1
            return p_cmds

        def _score_enemy(
            e_sids: list[int],
            merged_e: dict[str, np.ndarray] | None,
        ) -> list[list[tuple[int, int]]]:
            nonlocal t_enemy_gpu, enemy_decisions
            e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
            if not e_sids or merged_e is None:
                return e_cmds
            te0 = time.perf_counter()
            obs_t = enemy_obs_to_torch(merged_e, device)
            acts_t, _, _, _ = enemy_net.get_action_and_value(obs_t, greedy=True)
            acts = acts_t.cpu().tolist()
            t_enemy_gpu += time.perf_counter() - te0
            enemy_decisions += len(e_sids)
            for sid, act in zip(e_sids, acts, strict=True):
                st = self._slots[sid]
                e_cmds[st.worker].append((sid, int(act)))
            return e_cmds

        with torch.inference_mode():
            # 1. Start from any persistent slots carrying pending_player from previous iter
            init_sids: list[int] = []
            init_metas: list[tuple[bool, int, int, int]] = []
            init_rbs: list[dict[str, np.ndarray]] = []
            for st in self._slots.values():
                if st.pending_rb is not None and st.pending_meta is not None:
                    init_sids.append(st.sid)
                    init_metas.append(st.pending_meta)
                    init_rbs.append(st.pending_rb)

            if init_sids:
                p_cmds = _score_and_act_player(init_sids, init_metas, concat_compact_rbs(init_rbs))
            else:
                p_cmds = [[] for _ in range(self.n_workers)]

            # 2. Main collection loop until >= iter_decisions acted player rows
            while n_acted < iter_decisions:
                open_cmds = self._assign_train_opens(max_open)
                rp_sids, rp_meta, merged_p, re_sids, merged_e = _dispatch_step(
                    p_cmds, enemy_cmds, open_cmds
                )

                # Attach arrived rewards to each slot's previous acted row
                for sid, (r_arr, _ic, _dt, _nc, _nt) in zip(rp_sids, rp_meta, strict=True):
                    st = self._slots[sid]
                    if st.last_row_idx is not None:
                        col_reward[st.last_row_idx] = r_arr

                enemy_cmds = _score_enemy(re_sids, merged_e)

                if rp_sids and merged_p is not None:
                    if n_acted < iter_decisions:
                        clean_meta = [(ic, dt, nc, nt) for (_r, ic, dt, nc, nt) in rp_meta]
                        p_cmds = _score_and_act_player(rp_sids, clean_meta, merged_p)
                    else:
                        # Target reached; stash these rows as pending_player for bootstrap & next iter
                        singles = _extract_single_compact_rows(merged_p)
                        for sid, (_r, ic, dt, nc, nt), rb1 in zip(
                            rp_sids, rp_meta, singles, strict=True
                        ):
                            st = self._slots[sid]
                            st.pending_rb = rb1
                            st.pending_meta = (ic, dt, nc, nt)
                        p_cmds = [[] for _ in range(self.n_workers)]
                else:
                    p_cmds = [[] for _ in range(self.n_workers)]

            # 3. Drain phase: finish any in-flight player_cmds (from the tick that crossed
            #    iter_decisions) and any enemy turns until EVERY active slot is paused cleanly
            #    at pending_player (or finished with done=True).
            empty_opens: list[list[tuple[int, int, int, str, str, bool, bool]]] = [
                [] for _ in range(self.n_workers)
            ]
            while any(p_cmds) or any(enemy_cmds):
                rp_sids, rp_meta, merged_p, re_sids, merged_e = _dispatch_step(
                    p_cmds, enemy_cmds, empty_opens
                )
                p_cmds = [[] for _ in range(self.n_workers)]

                if rp_sids and merged_p is not None:
                    singles = _extract_single_compact_rows(merged_p)
                    for sid, (r_arr, ic, dt, nc, nt), rb1 in zip(
                        rp_sids, rp_meta, singles, strict=True
                    ):
                        st = self._slots[sid]
                        if st.last_row_idx is not None:
                            col_reward[st.last_row_idx] = r_arr
                        st.pending_rb = rb1
                        st.pending_meta = (ic, dt, nc, nt)

                enemy_cmds = _score_enemy(re_sids, merged_e)

        # 4. Append exact bootstrap rows for every still-open slot that acted this iteration
        boot_rbs: list[dict[str, np.ndarray]] = []
        n_bootstrap = 0
        for st in self._slots.values():
            if st.last_row_idx is not None:
                assert st.pending_rb is not None and st.pending_meta is not None, (
                    f"Slot {st.sid} acted in iter but has no pending_player after drain!"
                )
                ic, dt, nc, nt = st.pending_meta
                boot_rbs.append(st.pending_rb)
                col_run_uid.append(st.run_uid)
                col_t.append(st.t)
                col_is_combat.append(ic)
                col_dtype.append(dt)
                col_n_classes.append(nc)
                col_n_tok.append(nt)
                col_action.append(0)
                col_logp_behav.append(0.0)
                col_reward.append(0.0)
                col_done.append(False)
                col_bootstrap.append(True)
                n_bootstrap += 1
                st.last_row_idx = None

        if boot_rbs:
            rb_chunks.append(concat_compact_rbs(boot_rbs))

        full_rb = concat_compact_rbs(rb_chunks)
        n_total = len(col_run_uid)
        assert len(full_rb["n_tok"]) == n_total, (
            f"Row batch length {len(full_rb['n_tok'])} != table length {n_total}"
        )

        table = {
            "run_uid": np.asarray(col_run_uid, dtype=np.int64),
            "t": np.asarray(col_t, dtype=np.int32),
            "is_combat": np.asarray(col_is_combat, dtype=np.bool_),
            "dtype": np.asarray(col_dtype, dtype=np.int64),
            "n_classes": np.asarray(col_n_classes, dtype=np.int64),
            "n_tok": np.asarray(col_n_tok, dtype=np.int64),
            "action": np.asarray(col_action, dtype=np.int64),
            "logp_behav": np.asarray(col_logp_behav, dtype=np.float32),
            "reward": np.asarray(col_reward, dtype=np.float64),
            "done": np.asarray(col_done, dtype=np.bool_),
            "bootstrap": np.asarray(col_bootstrap, dtype=np.bool_),
            "actor": np.zeros(n_total, dtype=np.int64),  # 0 = ACTOR_STUDENT
        }

        wall_s = time.perf_counter() - t0
        n_runs = len(completed_runs)
        wins = sum(1 for r in completed_runs if r["won"])
        errs = sum(1 for r in completed_runs if r["outcome"] == "error")

        return {
            "table": table,
            "rows": rowstore.Chunk(full_rb),
            "stats": {
                "n_acted": n_acted,
                "n_bootstrap": n_bootstrap,
                "n_total_rows": n_total,
                "enemy_decisions": enemy_decisions,
                "completed_runs": n_runs,
                "train_wins": wins,
                "train_win_rate_pct": 100.0 * wins / n_runs if n_runs else 0.0,
                "train_mean_floor": float(np.mean([r["floor"] for r in completed_runs])) if n_runs else 0.0,
                "train_errors": errs,
                "wall_s": wall_s,
                "player_dec_per_s": n_acted / wall_s if wall_s > 0 else 0.0,
                "runs_per_s": n_runs / wall_s if wall_s > 0 else 0.0,
                "t_cpu_s": t_cpu,
                "t_player_gpu_s": t_player_gpu,
                "t_enemy_gpu_s": t_enemy_gpu,
            },
        }

    def run_eval(
        self,
        player_net: N.E2ENet,
        *,
        enemy_net: EnemiesMindNet | None = None,
        enemy_ai_mode: str = "fair_cycle_bag_external",
        n_per_char: int = 100,
        max_open: int = 128,
        device: str = "cuda:0",
    ) -> dict[str, Any]:
        """Run deterministic held-out evaluation (`160000000..`, greedy player vs greedy enemy/vanilla).

        Resets pool slots before and after eval so training state stays completely isolated.
        """
        if enemy_ai_mode == "fair_cycle_bag_external" and enemy_net is None:
            raise ValueError("enemy_net is required for fair_cycle_bag_external eval")

        self.reset_all()
        player_net.eval()
        if enemy_net is not None:
            enemy_net.eval()

        tasks = make_eval_tasks(n_per_char=n_per_char)
        pending = list(tasks)

        next_sid = 0
        slot_owner: dict[int, int] = {}
        active_per_w = [0] * self.n_workers
        n_active = 0

        def assign_opens() -> list[list[tuple[int, int, int, str, str, bool, bool]]]:
            nonlocal next_sid, n_active
            per_w: list[list[tuple[int, int, int, str, str, bool, bool]]] = [
                [] for _ in range(self.n_workers)
            ]
            while pending and n_active < max_open:
                seed, char = pending.pop(0)
                w = min(range(self.n_workers), key=lambda i: active_per_w[i])
                sid = next_sid
                next_sid += 1
                slot_owner[sid] = w
                active_per_w[w] += 1
                n_active += 1
                # priv_=False, detail=False during eval (matches stage1b/stage1c identically)
                per_w[w].append((sid, sid, seed, char, enemy_ai_mode, False, False))
            return per_w

        torch.cuda.synchronize()
        t0 = time.perf_counter()
        results: list[dict[str, Any]] = []
        p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        open_cmds = assign_opens()

        with torch.inference_mode():
            while n_active > 0 or pending:
                active_w = []
                for w in range(self.n_workers):
                    if p_cmds[w] or e_cmds[w] or open_cmds[w]:
                        self.conns[w].send(("step_dual", p_cmds[w], e_cmds[w], open_cmds[w]))
                        active_w.append(w)

                p_sids: list[int] = []
                p_rbs: list[dict[str, np.ndarray]] = []
                e_sids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []

                for w in active_w:
                    _, rp_sids, _rp_meta, p_rb, re_sids, e_batch, d_runs, _dt = self.conns[w].recv()
                    if p_rb is not None:
                        p_sids.extend(rp_sids)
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
                    assert enemy_net is not None
                    merged_e = concat_enemy_obs_batches(e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    acts_t, _, _, _ = enemy_net.get_action_and_value(obs_t, greedy=True)
                    for sid, act in zip(e_sids, acts_t.cpu().tolist(), strict=True):
                        e_cmds[slot_owner[sid]].append((sid, int(act)))

                if p_sids:
                    merged_p = concat_compact_rbs(p_rbs)
                    tb = N.to_batch(merged_p, device, pin=True)
                    logits = player_net.policy(tb, bf16=True)[: tb.n_real]
                    choices = logits.argmax(dim=-1).cpu().tolist()
                    for sid, ch in zip(p_sids, choices, strict=True):
                        p_cmds[slot_owner[sid]].append((sid, int(ch)))

                if not p_sids and not e_sids and not any(open_cmds):
                    break

        torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0
        self.reset_all()
        return summarize_eval(results, wall_s=wall_s, n_per_char=n_per_char, mode=enemy_ai_mode)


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


def summarize_eval(
    results: list[dict[str, Any]],
    *,
    wall_s: float,
    n_per_char: int,
    mode: str,
) -> dict[str, Any]:
    overall = summarize_subset(results)
    per_char = {
        c: summarize_subset([r for r in results if r["character"] == c])
        for c in CHARACTERS
        if any(r["character"] == c for r in results)
    }
    n_runs = overall.get("n_runs", 0)
    return {
        "mode": mode,
        "n_per_char": n_per_char,
        "wall_s": wall_s,
        "runs_per_s": n_runs / wall_s if wall_s > 0 else 0.0,
        "player_dec_per_s": overall.get("total_player_decisions", 0) / wall_s if wall_s > 0 else 0.0,
        "overall": overall,
        "per_char": per_char,
    }
