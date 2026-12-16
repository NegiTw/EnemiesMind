"""Prior-Regularized 1-Ply FairIntel Lookahead Engine (`tau=0.40, K=4, Boss+Elite`)
for EnemiesMind v0.1.0 live server.

Uses:
  - Frozen `runs/enemiesmind_v0_1_0/weights/allchar.e2ew` (`bf16` on `cuda:0`)
  - Frozen `runs/enemiesmind_v0_1_0/stage1c/best_heldout.pt` (via `RawPolicyEngine`)
  - `sts2_rs_em.combat_wire_from_bridge` + `sts2_rs_em.spawn_live_lookahead_branches`

Strict 0-cheat invariant:
  Never reads unseen `draw_pile` or unplayed `hand`; all belief draw piles are rebuilt
  inside Rust strictly from `FairIntelMemory`.

Fail-safe guarantee:
  Runs ONLY when `mode == "lookahead"` AND `room_type in ("Boss", "Elite")` AND
  `fair_intel_unique_cards >= 5` AND `len(candidates) >= 2` AND `bridge_combat_board`
  is present. On any gate miss or runtime error, cleanly falls back to `RawPolicyEngine`.
"""

from __future__ import annotations

import logging
import os
import pathlib
import sys
from dataclasses import dataclass
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
STAGE2B_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2b"
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
WEIGHTS_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "weights" / "allchar.e2ew"

for _p in (str(STAGE2B_DIR), str(STAGE1C_DIR), str(PYCLI_PYTHON)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ.setdefault("STS2_GAME_VERSION", "v0.111.0")

import numpy as np
import sts2_rs_em
import torch

from ppo.e2e import contracts as C
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from env_pool import GAMMA_TURN, load_allchar_e2ew, select_allchar_actions
from lookahead import make_det_seeds
from obs_encoder import encode_enemy_obs, enemy_obs_to_torch, stack_enemy_obs

from id_normalizer import IdNormalizer, get_normalizer
from raw_policy import RawPolicyEngine

LOG = logging.getLogger("enemiesmind.lookahead")

DEFAULT_TAU = 0.40
DEFAULT_K_DET = 4
DEFAULT_T_ROLLOUT = 0.40
DEFAULT_MIN_UNIQUE_CARDS = 5
PROB_FLOOR = 1e-6


@dataclass
class LookaheadDecisionResult:
    chosen_idx: int
    move_id: str
    used_lookahead: bool
    probs: list[float]
    q_values: list[float] | None = None
    scores: list[float] | None = None
    fallback_reason: str | None = None


class LiveLookaheadEngine:
    """Live Stage 2C prior-regularized 1-ply FairIntel Lookahead planner."""

    def __init__(
        self,
        raw_engine: RawPolicyEngine,
        *,
        weights_path: pathlib.Path = WEIGHTS_PATH,
        k_det: int = DEFAULT_K_DET,
        tau: float = DEFAULT_TAU,
        rollout_temp: float = DEFAULT_T_ROLLOUT,
        min_unique_cards: int = DEFAULT_MIN_UNIQUE_CARDS,
        normalizer: IdNormalizer | None = None,
    ) -> None:
        self.raw_engine = raw_engine
        self.device = raw_engine.device
        self.k_det = int(k_det)
        self.tau = float(tau)
        self.rollout_temp = float(rollout_temp)
        self.min_unique_cards = int(min_unique_cards)
        self.normalizer = normalizer or get_normalizer()

        self.use_amp = self.device.type == "cuda"
        self.ready = False
        self.allchar_model = None
        self.allchar_info: dict[str, Any] = {}

        try:
            self.allchar_model, self.allchar_info = load_allchar_e2ew(
                path=weights_path,
                device=str(self.device),
            )
            if not self.use_amp:
                self.allchar_model.bf16 = False
            self.ready = True
        except Exception as exc:
            LOG.warning("Failed to load allchar.e2ew (%s); Lookahead disabled (Raw fallback active).", exc)
            self.ready = False

    def _should_trigger(
        self,
        *,
        mode: str,
        room_type: str,
        fair_intel_unique_cards: int,
        n_candidates: int,
        has_bridge_board: bool,
    ) -> tuple[bool, str | None]:
        if str(mode).lower() != "lookahead":
            return False, "mode_not_lookahead"
        if not self.ready or self.allchar_model is None:
            return False, "lookahead_not_ready"
        if n_candidates < 2:
            return False, "single_candidate"
        if str(room_type).strip().lower() not in ("boss", "elite"):
            return False, "non_boss_elite_room"
        if fair_intel_unique_cards < self.min_unique_cards:
            return False, "insufficient_fair_intel"
        if not has_bridge_board:
            return False, "missing_bridge_combat_board"
        return True, None

    @torch.inference_mode()
    def decide(
        self,
        payload: dict[str, Any],
        enemy_row: dict[str, Any],
        *,
        rng: np.random.Generator | None = None,
    ) -> LookaheadDecisionResult:
        mode = str(payload.get("mode", "raw")).strip().lower()
        temperature = float(payload.get("temperature", 0.0))
        tau = float(payload.get("tau", self.tau))
        use_fair_intel = bool(payload.get("use_fair_intel", True))
        room_type = str(payload.get("room_type", "Monster"))
        effective_turn = int(
            payload.get(
                "effective_turn",
                enemy_row["combat"].get("turn", 1),
            )
        )
        is_initial_roll = bool(payload.get("is_initial_roll", False))
        potions_used = int(payload.get("potions_used", 0))
        cands = enemy_row["candidates"]
        n_opts = len(cands)

        if n_opts == 0:
            return LookaheadDecisionResult(
                chosen_idx=0,
                move_id="",
                used_lookahead=False,
                probs=[1.0],
                fallback_reason="no_candidates",
            )

        # Always compute Raw Neural prior first (needed both as fallback and for Stage 2C tau*log(pi)).
        raw_res = self.raw_engine.decide(
            enemy_row,
            effective_turn=effective_turn,
            is_initial_roll=is_initial_roll,
            potions_used=potions_used,
            use_fair_intel=use_fair_intel,
            temperature=temperature,
            rng=rng,
        )

        fi_norm = enemy_row["fair_intel"]
        unique_cards = int(fi_norm.get("n_unique_cards", len(fi_norm.get("seen_cards", []))))
        bridge_board = payload.get("bridge_combat_board")

        should_run, reason = self._should_trigger(
            mode=mode,
            room_type=room_type,
            fair_intel_unique_cards=unique_cards,
            n_candidates=n_opts,
            has_bridge_board=isinstance(bridge_board, dict) and bool(bridge_board),
        )
        if not should_run or not use_fair_intel:
            return LookaheadDecisionResult(
                chosen_idx=raw_res.chosen_idx,
                move_id=str(cands[raw_res.chosen_idx]["move_id"]),
                used_lookahead=False,
                probs=raw_res.probs,
                fallback_reason=reason if should_run is False else "fair_intel_disabled",
            )

        try:
            q_means = self._run_1ply_rollouts(
                payload=payload,
                enemy_row=enemy_row,
                bridge_board=bridge_board,
                room_type=room_type,
                effective_turn=effective_turn,
                is_initial_roll=is_initial_roll,
                use_fair_intel=use_fair_intel,
            )
            q_arr = np.asarray(q_means, dtype=np.float64)
            p_prior = np.asarray(raw_res.raw_probs_t1[:n_opts], dtype=np.float64)
            reg_scores = q_arr + tau * np.log(np.maximum(p_prior, PROB_FLOOR))

            # Convert scores into probability distribution (for telemetry & optional T sampling)
            if temperature <= 0.01:
                chosen_idx = int(np.argmax(reg_scores))
                # Softmax with scale 1.0 over regularized scores for clean UI/telemetry probs
                shifted = reg_scores - np.max(reg_scores)
                exp_s = np.exp(shifted)
                probs = (exp_s / max(float(exp_s.sum()), 1e-12)).tolist()
            else:
                scaled = (reg_scores - np.max(reg_scores)) / float(temperature)
                exp_s = np.exp(scaled)
                probs_np = exp_s / max(float(exp_s.sum()), 1e-12)
                if rng is not None:
                    chosen_idx = int(rng.choice(n_opts, p=probs_np))
                else:
                    chosen_idx = int(np.random.choice(n_opts, p=probs_np))
                probs = probs_np.tolist()

            return LookaheadDecisionResult(
                chosen_idx=chosen_idx,
                move_id=str(cands[chosen_idx]["move_id"]),
                used_lookahead=True,
                probs=[float(x) for x in probs],
                q_values=[float(x) for x in q_arr.tolist()],
                scores=[float(x) for x in reg_scores.tolist()],
            )
        except Exception as exc:
            LOG.warning("Lookahead failed (%s); cleanly falling back to Raw Neural.", exc)
            return LookaheadDecisionResult(
                chosen_idx=raw_res.chosen_idx,
                move_id=str(cands[raw_res.chosen_idx]["move_id"]),
                used_lookahead=False,
                probs=raw_res.probs,
                fallback_reason=f"lookahead_exception:{type(exc).__name__}",
            )

    @torch.inference_mode()
    def _run_1ply_rollouts(
        self,
        *,
        payload: dict[str, Any],
        enemy_row: dict[str, Any],
        bridge_board: dict[str, Any],
        room_type: str,
        effective_turn: int,
        is_initial_roll: bool,
        use_fair_intel: bool,
    ) -> list[float]:
        assert self.allchar_model is not None
        cbt = enemy_row["combat"]
        char_rs = str(cbt.get("character", "Ironclad"))
        ascension = int(payload.get("ascension", bridge_board.get("ascension", 0)))
        act = int(cbt.get("act", 1))
        floor = int(cbt.get("floor", 1))
        deciding_idx = int(enemy_row["enemy_idx"])
        cand_move_ids = [str(c["move_id"]) for c in enemy_row["candidates"]]
        n_opts = len(cand_move_ids)

        # Ensure bridge_board carries v0.111.0 version marker expected by allchar.e2ew
        board_for_wire = dict(bridge_board)
        board_for_wire.setdefault("game_version", "v0.111.0")
        board_for_wire.setdefault("room_type", room_type)

        wire, _warnings = sts2_rs_em.combat_wire_from_bridge(
            board_for_wire,
            char_rs,
            ascension,
            combat_id=0,
            seed=0,
        )
        wire["game_version"] = "v0.111.0"

        run_seed_raw = payload.get("run_seed", 0)
        try:
            run_seed = int(run_seed_raw)
        except (TypeError, ValueError):
            run_seed = abs(hash(str(run_seed_raw))) & 0xFFFFFFFF

        det_seeds = make_det_seeds(
            self.k_det,
            run_seed=run_seed,
            floor=floor,
            turn=effective_turn,
            enemy_idx=deciding_idx,
        )

        # Pass FairIntel using Rust/UPPER_SNAKE IDs (Rust resolve_card_id accepts both)
        fi_payload = enemy_row["fair_intel"]
        spawned = sts2_rs_em.spawn_live_lookahead_branches(
            wire,
            fi_payload,
            deciding_idx,
            cand_move_ids,
            det_seeds,
            act=act,
            floor=floor,
            room_type=room_type,
            is_initial_roll=is_initial_roll,
            chars=True,
        )

        branches = [b for b, _ in spawned]
        steps = [s for _, s in spawned]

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
                        use_fair_intel=use_fair_intel,
                    )
                    for i in enemy_idxs
                ]
                e_batch = enemy_obs_to_torch(
                    stack_enemy_obs(obs_list), self.device, non_blocking=False
                )
                e_acts, _, _, _ = self.raw_engine.model.get_action_and_value(e_batch, greedy=True)
                for i, act_choice in zip(enemy_idxs, e_acts.cpu().tolist(), strict=True):
                    steps[i] = branches[i].step_enemy(int(act_choice))

            if player_idxs:
                toks = [rsenv.tok_of(steps[i]["tok"]) for i in player_idxs]
                rb = C.compact_rows(T.row_batch(toks))
                temps = [self.rollout_temp] * len(player_idxs)
                p_choices = select_allchar_actions(
                    self.allchar_model,
                    rb,
                    temps,
                    device=str(self.device),
                    use_amp=self.use_amp,
                )
                for i, ch in zip(player_idxs, p_choices, strict=True):
                    steps[i] = branches[i].step_player(int(ch))

        # Batched Value Head bootstrap on non-terminal s'_j
        boot_idxs: list[int] = []
        boot_obs: list[dict[str, np.ndarray]] = []
        for i, s in enumerate(steps):
            if not bool(s["combat_done"]) and s.get("next_enemy_obs") is not None:
                boot_idxs.append(i)
                boot_obs.append(
                    encode_enemy_obs(
                        s["next_enemy_obs"],
                        effective_turn=int(s["next_effective_turn"]),
                        is_initial_roll=False,
                        potions_used_this_combat=int(s["next_potions_used"]),
                        use_fair_intel=use_fair_intel,
                    )
                )

        v_next = np.zeros(len(steps), dtype=np.float64)
        if boot_idxs:
            v_batch = enemy_obs_to_torch(
                stack_enemy_obs(boot_obs), self.device, non_blocking=False
            )
            _, vals_t = self.raw_engine.model.forward(v_batch)
            vals_np = vals_t.float().cpu().numpy()
            for bi, val in zip(boot_idxs, vals_np, strict=True):
                v_next[bi] = float(val)

        q_sums = np.zeros(n_opts, dtype=np.float64)
        counts = np.zeros(n_opts, dtype=np.int64)
        for i, s in enumerate(steps):
            c_idx = int(s["candidate_idx"])
            r_j = float(s["round_reward"])
            done_j = bool(s["combat_done"])
            q_j = r_j + GAMMA_TURN * (0.0 if done_j else float(v_next[i]))
            q_sums[c_idx] += q_j
            counts[c_idx] += 1

        q_means = q_sums / np.maximum(counts, 1)
        return [float(x) for x in q_means.tolist()]
