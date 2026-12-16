"""Stage 2B — Strict-FairIntel 1-Ply Belief Expectimax Lookahead (`0 CU`, RTX 3050).

Zero hardcoded lethal heuristics or overrides. Evaluates each legal enemy candidate `a`
via pure Bellman 1-step Expectimax over `K` independent FairIntel belief determinizations:

    Q_1ply(s, a) = (1 / K) * sum_{j=1..K} [ r_j + 0.97 * (1 - done_j) * V_theta(s'_j) ]

where:
  - Belief draw piles & hidden hands are reconstructed strictly from `FairIntelMemory`
    inside Rust (`sts2_rs_em.E2eTrainEnv.spawn_lookahead_branches`), NEVER reading the
    player's true unseen `draw_pile`, unplayed `hand`, or unseen `master_deck`/relics.
  - All `M` legal candidates share the exact same `K` determinizations (Common Random
    Numbers) to reduce Monte Carlo variance at small `K` (`K=4`).
  - Subsequent same-turn monsters (`enemy_idx + 1 ..`) are filled via batched greedy
    `EnemiesMindNet` (`stage1c/best_heldout.pt`).
  - The player's 1-turn response is simulated with batched `allchar.e2ew` (`bf16` on
    `cuda:0`) using **stochastic sampling `T = 0.4`** (anti-oracle control).
  - Exact Stage 1C telescoping round reward:
        r_j = (hp_before - hp_after) / max(1, player_max_hp)
              + 0.15 * potions_used_delta
              + (2.0 if player_died else 0.0)
  - Terminal & bootstrap convention:
      * If combat ends during the 1-ply round (`combat_done=True`): `done_j = 1`, `V = 0`.
      * If the next round starts with an open (`>= 2` options) enemy decision
        (`bootstrap_kind == "open_enemy_decision"`): evaluate `V_theta(s'_j)` directly on
        the next open enemy observation.
      * If the next round is a deterministic 1-option enemy turn
        (`bootstrap_kind == "deterministic_next_round"`) or hits the 40-step safety cap:
        stop immediately at the 1-round boundary and evaluate `V_theta(s'_j)` on the
        public end-of-round combat state (`energy=0`, first alive enemy as anchor slot).
  - Early-run guard: when `fair_intel_total_seen_cards < min_seen_cards` (default 5),
    skip search cleanly and fall back to Raw Neural `best_heldout.pt`.
"""

from __future__ import annotations

import os
import pathlib
import sys
from dataclasses import dataclass
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"

for _p in (str(STAGE1C_DIR), str(PYCLI_PYTHON)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import net as N
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from env_pool import GAMMA_TURN, select_allchar_actions
from model import EnemiesMindNet
from obs_encoder import encode_enemy_obs, enemy_obs_to_torch, stack_enemy_obs


def _splitmix64(x: int) -> int:
    x = (x + 0x9E3779B97F4A7C15) & 0xFFFFFFFFFFFFFFFF
    x = ((x ^ (x >> 30)) * 0xBF58476D1CE4E5B9) & 0xFFFFFFFFFFFFFFFF
    x = ((x ^ (x >> 27)) * 0x94D049BB133111EB) & 0xFFFFFFFFFFFFFFFF
    return (x ^ (x >> 31)) & 0xFFFFFFFFFFFFFFFF


def make_det_seeds(
    k: int,
    *,
    run_seed: int,
    floor: int,
    turn: int,
    enemy_idx: int,
    salt: int = 0x57A6E2B,
) -> list[int]:
    """Derive `k` deterministic 64-bit belief seeds purely from public decision coordinates."""
    h = _splitmix64(salt ^ (int(run_seed) & 0xFFFFFFFFFFFFFFFF))
    h = _splitmix64(h ^ ((int(floor) << 16) ^ (int(turn) << 8) ^ int(enemy_idx)))
    return [_splitmix64(h ^ (j * 0xD6E8FEB86659FD93)) for j in range(k)]


def should_run_lookahead(
    *,
    room_type: str,
    n_options: int,
    fair_intel_total_seen_cards: int,
    scope: str = "boss_elite",
    min_seen_cards: int = 5,
) -> bool:
    """Return True iff 1-ply Lookahead should run on this decision."""
    if n_options < 2:
        return False
    if fair_intel_total_seen_cards < min_seen_cards:
        return False
    rt = str(room_type).lower()
    if scope == "boss_elite":
        return rt in ("boss", "elite")
    if scope == "boss":
        return rt == "boss"
    if scope == "all":
        return True
    raise ValueError(f"Unknown lookahead scope: {scope!r}")


@dataclass
class LookaheadConfig:
    k_det: int = 4
    gamma: float = GAMMA_TURN  # 0.97
    rollout_player_temp: float = 0.4  # Anti-oracle stochastic opponent in rollouts
    scope: str = "boss_elite"  # "boss_elite" | "boss" | "all"
    min_seen_cards: int = 5
    use_fair_intel: bool = True
    device: str = "cuda:0"


class BeliefExpectimaxLookahead:
    """Single-environment live 1-ply FairIntel Belief Expectimax planner."""

    def __init__(
        self,
        enemy_model: EnemiesMindNet,
        rollout_player_model: N.E2ENet,
        cfg: LookaheadConfig | None = None,
    ) -> None:
        self.enemy_model = enemy_model
        self.rollout_player_model = rollout_player_model
        self.cfg = cfg or LookaheadConfig()

    @torch.inference_mode()
    def _raw_neural_eval(
        self,
        enemy_row: dict[str, Any],
        *,
        effective_turn: int,
        is_initial_roll: bool,
        potions_used: int,
    ) -> tuple[int, list[float], float]:
        obs_np = encode_enemy_obs(
            enemy_row,
            effective_turn=effective_turn,
            is_initial_roll=is_initial_roll,
            potions_used_this_combat=potions_used,
            use_fair_intel=self.cfg.use_fair_intel,
        )
        batch_t = enemy_obs_to_torch(stack_enemy_obs([obs_np]), self.cfg.device)
        logits, values = self.enemy_model.forward(batch_t)
        cand_mask = batch_t["cand_mask"]
        logits_fp32 = logits.float().masked_fill(~cand_mask, float("-inf"))
        probs = torch.softmax(logits_fp32, dim=-1)[0]
        act = int(logits_fp32[0].argmax().item())
        n_opts = int(enemy_row["n_options"])
        return act, [float(probs[i].item()) for i in range(n_opts)], float(values[0].float().item())

    @torch.inference_mode()
    def decide(
        self,
        env: Any,
        enemy_row: dict[str, Any],
        *,
        room_type: str,
        effective_turn: int,
        is_initial_roll: bool,
        potions_used: int = 0,
        run_seed: int = 0,
        compute_raw_baseline: bool = False,
    ) -> tuple[int, dict[str, Any]]:
        """Choose a legal enemy candidate via 1-ply FairIntel Expectimax (or Raw Neural fallback)."""
        n_opts = int(enemy_row["n_options"])
        seen_cards = int(env.fair_intel_total_seen_cards)

        if not should_run_lookahead(
            room_type=room_type,
            n_options=n_opts,
            fair_intel_total_seen_cards=seen_cards,
            scope=self.cfg.scope,
            min_seen_cards=self.cfg.min_seen_cards,
        ):
            raw_act, raw_probs, raw_val = self._raw_neural_eval(
                enemy_row,
                effective_turn=effective_turn,
                is_initial_roll=is_initial_roll,
                potions_used=potions_used,
            )
            return raw_act, {
                "used_lookahead": False,
                "chosen_action": raw_act,
                "raw_action": raw_act,
                "raw_probs": raw_probs,
                "raw_value": raw_val,
                "seen_cards": seen_cards,
            }

        cbt = enemy_row["combat"]
        det_seeds = make_det_seeds(
            self.cfg.k_det,
            run_seed=run_seed,
            floor=int(cbt["floor"]),
            turn=int(effective_turn),
            enemy_idx=int(enemy_row["enemy_idx"]),
        )

        # Spawn M * K strictly zero-cheat belief branches (CRN across all M candidates).
        spawned = env.spawn_lookahead_branches(det_seeds)
        branches: list[Any] = [b for b, _ in spawned]
        steps: list[dict[str, Any]] = [s for _, s in spawned]

        n_player_gpu_calls = 0
        n_player_decisions = 0
        n_enemy_same_turn_calls = 0

        # Step all M * K branches in lockstep until every branch completes 1 full round.
        while True:
            enemy_idxs: list[int] = []
            player_idxs: list[int] = []
            for i, s in enumerate(steps):
                st = s["status"]
                if st == "enemy_same_turn":
                    enemy_idxs.append(i)
                elif st == "player":
                    player_idxs.append(i)

            if not enemy_idxs and not player_idxs:
                break

            if enemy_idxs:
                obs_list = [
                    encode_enemy_obs(
                        steps[i]["enemy_obs"],
                        effective_turn=int(steps[i]["effective_turn"]),
                        is_initial_roll=bool(steps[i]["is_initial_roll"]),
                        potions_used_this_combat=int(steps[i]["potions_used"]),
                        use_fair_intel=self.cfg.use_fair_intel,
                    )
                    for i in enemy_idxs
                ]
                e_batch = enemy_obs_to_torch(stack_enemy_obs(obs_list), self.cfg.device)
                e_acts, _, _, _ = self.enemy_model.get_action_and_value(e_batch, greedy=True)
                n_enemy_same_turn_calls += 1
                for i, act in zip(enemy_idxs, e_acts.cpu().tolist(), strict=True):
                    steps[i] = branches[i].step_enemy(int(act))

            if player_idxs:
                toks = [rsenv.tok_of(steps[i]["tok"]) for i in player_idxs]
                rb = C.compact_rows(T.row_batch(toks))
                temps = [self.cfg.rollout_player_temp] * len(player_idxs)
                p_choices = select_allchar_actions(
                    self.rollout_player_model,
                    rb,
                    temps,
                    device=self.cfg.device,
                    use_amp=True,
                )
                n_player_gpu_calls += 1
                n_player_decisions += len(player_idxs)
                for i, ch in zip(player_idxs, p_choices, strict=True):
                    steps[i] = branches[i].step_player(int(ch))

        # Batched Value Head evaluation on all non-terminal next-round states s'_j.
        boot_idxs: list[int] = []
        boot_obs: list[dict[str, np.ndarray]] = []
        for i, s in enumerate(steps):
            if not bool(s["combat_done"]) and s["next_enemy_obs"] is not None:
                boot_idxs.append(i)
                boot_obs.append(
                    encode_enemy_obs(
                        s["next_enemy_obs"],
                        effective_turn=int(s["next_effective_turn"]),
                        is_initial_roll=False,
                        potions_used_this_combat=int(s["next_potions_used"]),
                        use_fair_intel=self.cfg.use_fair_intel,
                    )
                )

        v_next = np.zeros(len(steps), dtype=np.float64)
        if boot_idxs:
            v_batch = enemy_obs_to_torch(stack_enemy_obs(boot_obs), self.cfg.device)
            _, vals_t = self.enemy_model.forward(v_batch)
            vals_np = vals_t.float().cpu().numpy()
            for bi, val in zip(boot_idxs, vals_np, strict=True):
                v_next[bi] = float(val)

        # Pure Bellman 1-ply Expectimax aggregation per candidate a in 0..M-1.
        q_sums = np.zeros(n_opts, dtype=np.float64)
        r_sums = np.zeros(n_opts, dtype=np.float64)
        v_sums = np.zeros(n_opts, dtype=np.float64)
        kill_counts = np.zeros(n_opts, dtype=np.int64)
        done_counts = np.zeros(n_opts, dtype=np.int64)
        counts = np.zeros(n_opts, dtype=np.int64)
        bootstrap_kinds: dict[str, int] = {}
        per_branch_details: list[dict[str, Any]] = []

        for i, s in enumerate(steps):
            c_idx = int(s["candidate_idx"])
            r_j = float(s["round_reward"])
            done_j = bool(s["combat_done"])
            died_j = bool(s["player_died"])
            v_j = 0.0 if done_j else float(v_next[i])
            q_j = r_j + self.cfg.gamma * (0.0 if done_j else v_j)

            q_sums[c_idx] += q_j
            r_sums[c_idx] += r_j
            v_sums[c_idx] += v_j
            counts[c_idx] += 1
            if done_j:
                done_counts[c_idx] += 1
            if died_j:
                kill_counts[c_idx] += 1
            bk = str(s.get("bootstrap_kind", "unknown"))
            bootstrap_kinds[bk] = bootstrap_kinds.get(bk, 0) + 1

            if compute_raw_baseline:
                per_branch_details.append(
                    {
                        "cand_idx": c_idx,
                        "det_idx": int(s["det_idx"]),
                        "round_reward": round(r_j, 4),
                        "combat_done": done_j,
                        "player_died": died_j,
                        "v_next": round(v_j, 4),
                        "q_branch": round(q_j, 4),
                        "hp_before": int(s["hp_before"]),
                        "hp_after": int(s["hp_after"]),
                        "potions_delta": int(s["potions_delta"]),
                        "bootstrap_kind": bk,
                    }
                )

        q_means = q_sums / np.maximum(counts, 1)
        r_means = r_sums / np.maximum(counts, 1)
        v_means = v_sums / np.maximum(counts, 1)
        chosen_act = int(np.argmax(q_means))

        details: dict[str, Any] = {
            "used_lookahead": True,
            "chosen_action": chosen_act,
            "k_det": self.cfg.k_det,
            "n_branches": len(steps),
            "q_values": [float(x) for x in q_means],
            "mean_rewards": [float(x) for x in r_means],
            "mean_v_next": [float(x) for x in v_means],
            "kill_counts": [int(x) for x in kill_counts],
            "done_counts": [int(x) for x in done_counts],
            "bootstrap_kinds": bootstrap_kinds,
            "n_player_gpu_calls": n_player_gpu_calls,
            "n_player_decisions": n_player_decisions,
            "n_enemy_same_turn_calls": n_enemy_same_turn_calls,
            "seen_cards": seen_cards,
        }
        if compute_raw_baseline:
            raw_act, raw_probs, raw_val = self._raw_neural_eval(
                enemy_row,
                effective_turn=effective_turn,
                is_initial_roll=is_initial_roll,
                potions_used=potions_used,
            )
            details["raw_action"] = raw_act
            details["raw_probs"] = raw_probs
            details["raw_value"] = raw_val
            details["per_branch"] = per_branch_details

        return chosen_act, details
