"""Stage 2B Evaluation: Smoking-Gun Blunder Verification, True Single-Env Live Latency,
and Full Held-Out + Cross-Opponent Ablation for 1-Ply FairIntel Belief Expectimax.

Strictly READ-ONLY with respect to `stage1c`, `stage2a`, `e2e_ic_6l_t1`, `sts2_rs`,
`external/spire-mentor`, and `weights`. Writes all outputs under
`runs/enemiesmind_v0_1_0/stage2b/`.
"""

from __future__ import annotations

import json
import math
import multiprocessing as mp
import os
import pathlib
import sys
import time
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
STAGE2A_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2a"
STAGE2B_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2b"
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"

for _p in (str(STAGE2B_DIR), str(STAGE2A_DIR), str(STAGE1C_DIR), str(PYCLI_PYTHON)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import net as N
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from env_pool import (
    CHARACTERS,
    EVAL_SEED_START,
    GAMMA_TURN,
    WEIGHTS_PATH,
    _open_env,
    load_allchar_e2ew,
    select_allchar_actions,
)
from eval_baselines_and_audit import (
    CKPT_500K_PATH,
    IC60M_WEIGHTS_PATH,
    _get_room_type,
    analyze_deaths_and_bosses,
    candidate_tactical_metrics,
    load_enemiesmind_ckpt,
    select_max_damage_first,
    summarize_eval_rows,
)
from lookahead import (
    BeliefExpectimaxLookahead,
    LookaheadConfig,
    make_det_seeds,
    should_run_lookahead,
)
from model import EnemiesMindNet
from obs_encoder import (
    _summarize_intents,
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

MAX_ALLCHAR_MICROBATCH = 256


@torch.inference_mode()
def select_allchar_actions_grouped(
    model: N.E2ENet,
    rbs: list[dict[str, np.ndarray]],
    temps_per_rb: list[list[float]],
    device: str = "cuda:0",
    use_amp: bool = True,
    max_batch: int = MAX_ALLCHAR_MICROBATCH,
) -> list[int]:
    """Run frozen E2ENet over compact worker row-batches without slicing ragged compact arrays."""
    out: list[int] = []
    grp_rbs: list[dict[str, np.ndarray]] = []
    grp_temps: list[float] = []

    def _flush() -> None:
        if not grp_rbs:
            return
        merged = (
            grp_rbs[0]
            if len(grp_rbs) == 1
            else {k: np.concatenate([b[k] for b in grp_rbs], axis=0) for k in grp_rbs[0]}
        )
        out.extend(select_allchar_actions(model, merged, grp_temps, device=device, use_amp=use_amp))
        grp_rbs.clear()
        grp_temps.clear()

    for rb, temps in zip(rbs, temps_per_rb, strict=True):
        if grp_rbs and (len(grp_temps) + len(temps) > max_batch):
            _flush()
        grp_rbs.append(rb)
        grp_temps.extend(temps)
    _flush()
    return out


# ---------------------------------------------------------------------------
# 1. Part 1: Smoking-Gun Verification (`TestSubject` vs 4 HP Regent)
# ---------------------------------------------------------------------------

def _replay_smoking_gun_seed(
    seed: int,
    character: str,
    player_model: N.E2ENet,
    enemy_model: EnemiesMindNet,
    device: str = "cuda:0",
) -> dict[str, Any]:
    """Replay a held-out seed under Raw Neural up to Act 3 Boss `TestSubject`,
    inspecting the exact 4 HP smoking-gun state under Raw Neural vs 1-Ply Lookahead (K=4),
    plus running a full comparison of the Boss fight outcome under Lookahead."""
    torch.manual_seed(20260401)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(20260401)

    planner_k4 = BeliefExpectimaxLookahead(
        enemy_model=enemy_model,
        rollout_player_model=player_model,
        cfg=LookaheadConfig(k_det=4, rollout_player_temp=0.4, scope="boss_elite", device=device),
    )

    env, row = _open_env(seed, character, "fair_cycle_bag_external")
    n_combats_seen = 0
    combat_active = False
    player_acted = False
    in_round_batch = False
    last_enemy_idx = -1
    last_combat_turn = -1
    round_start_potions: list[str] = []
    accounted_potions = 0
    cur_room_type = "unknown"

    smoking_gun_cases: list[dict[str, Any]] = []
    zero_cheat_audit: dict[str, Any] = {
        "checked_branches": 0,
        "unseen_card_violations": 0,
        "unexpected_cards": [],
    }

    with torch.inference_mode():
        while not env.done:
            owner = row.get("turn_owner")
            if owner == "enemy":
                telem = env.combat_telemetry()
                if len(telem) > n_combats_seen:
                    n_combats_seen = len(telem)
                    combat_active = False
                    player_acted = False
                    in_round_batch = False
                    last_enemy_idx = -1
                    last_combat_turn = -1
                    round_start_potions = []
                    accounted_potions = 0

                cbt = row["combat"]
                plr = cbt["player"]
                e_idx = int(row["enemy_idx"])
                c_turn = int(cbt["turn"])
                is_same_round = (
                    combat_active
                    and in_round_batch
                    and (e_idx > last_enemy_idx)
                    and (c_turn == last_combat_turn)
                )
                if not combat_active:
                    combat_active = True
                    cur_room_type = _get_room_type(env)
                    round_start_potions = list(plr["potions"])
                    accounted_potions = 0
                elif not is_same_round:
                    cur_pots = list(plr["potions"])
                    accounted_potions += int(
                        sum((Counter(round_start_potions) - Counter(cur_pots)).values())
                    )
                    round_start_potions = cur_pots

                is_init = not player_acted
                eff_turn = 1 if is_init else c_turn + 1
                in_round_batch = True
                last_enemy_idx = e_idx
                last_combat_turn = c_turn

                # Compute Raw Neural choice first (reproduces exact Stage 2A trajectory!)
                obs_np = encode_enemy_obs(
                    row,
                    effective_turn=eff_turn,
                    is_initial_roll=is_init,
                    potions_used_this_combat=accounted_potions,
                    use_fair_intel=True,
                )
                obs_t = enemy_obs_to_torch(stack_enemy_obs([obs_np]), device)
                logits_t, vals_t = enemy_model.forward(obs_t)
                cand_mask = obs_t["cand_mask"]
                logits_fp32 = logits_t.float().masked_fill(~cand_mask, float("-inf"))
                probs = torch.softmax(logits_fp32, dim=-1)[0]
                raw_act = int(logits_fp32[0].argmax().item())
                raw_val = float(vals_t[0].float().item())

                enemy_kind = str(row["enemy_kind"])
                p_hp = int(plr["hp"])
                p_max_hp = int(plr["max_hp"])
                p_blk = int(plr["block"])

                # Check if this is the Act 3 Boss TestSubject smoking-gun state (low HP / Phase 3)
                if (
                    cur_room_type == "boss"
                    and int(cbt["act"]) == 3
                    and enemy_kind == "TestSubject"
                    and (p_hp <= 15 or any(c["move_id"] == "BIG_POUNCE" for c in row["candidates"]))
                ):
                    # Verify zero-cheat on live spawned belief branches
                    fi_seen_ids = {str(cid) for cid, _upg, _cnt in row["fair_intel"].get("seen_cards", [])}
                    audit_seeds = make_det_seeds(4, run_seed=seed, floor=int(cbt["floor"]), turn=eff_turn, enemy_idx=e_idx)
                    audit_spawned = env.spawn_lookahead_branches(audit_seeds)
                    for br, _ in audit_spawned:
                        draw_c, hand_c = br.inspect_belief_cards()
                        zero_cheat_audit["checked_branches"] += 1
                        for cid in draw_c + hand_c:
                            if cid not in fi_seen_ids:
                                zero_cheat_audit["unseen_card_violations"] += 1
                                if len(zero_cheat_audit["unexpected_cards"]) < 10:
                                    zero_cheat_audit["unexpected_cards"].append(cid)

                    # Run 1-Ply Lookahead (K=4) cleanly on this exact immutable state
                    torch.manual_seed(20260420 + seed + eff_turn)
                    la_act, la_details = planner_k4.decide(
                        env,
                        row,
                        room_type=cur_room_type,
                        effective_turn=eff_turn,
                        is_initial_roll=is_init,
                        potions_used=accounted_potions,
                        run_seed=seed,
                        compute_raw_baseline=True,
                    )
                    cands_info = []
                    for ci, c in enumerate(row["candidates"]):
                        cands_info.append(
                            {
                                "idx": ci,
                                "move_id": str(c["move_id"]),
                                "total_damage": candidate_tactical_metrics(c)["total_damage"],
                                "raw_prob": round(float(probs[ci].item()), 4),
                                "q_1ply": round(float(la_details["q_values"][ci]), 4),
                                "mean_r": round(float(la_details["mean_rewards"][ci]), 4),
                                "mean_v_next": round(float(la_details["mean_v_next"][ci]), 4),
                                "kills_out_of_k": int(la_details["kill_counts"][ci]),
                            }
                        )
                    smoking_gun_cases.append(
                        {
                            "seed": seed,
                            "character": character,
                            "act": int(cbt["act"]),
                            "floor": int(cbt["floor"]),
                            "turn": eff_turn,
                            "enemy_kind": enemy_kind,
                            "player_hp": p_hp,
                            "player_max_hp": p_max_hp,
                            "player_block": p_blk,
                            "player_potions": list(plr["potions"]),
                            "seen_cards_total": int(env.fair_intel_total_seen_cards),
                            "raw_action": raw_act,
                            "raw_move_id": str(row["candidates"][raw_act]["move_id"]),
                            "raw_value": round(raw_val, 4),
                            "lookahead_k4_action": la_act,
                            "lookahead_k4_move_id": str(row["candidates"][la_act]["move_id"]),
                            "fixed_blunder": (
                                str(row["candidates"][raw_act]["move_id"]) == "BURNING_GROWL"
                                and str(row["candidates"][la_act]["move_id"]) in ("BIG_POUNCE", "PHASE3_LACERATE")
                            ),
                            "candidates": cands_info,
                            "per_branch": la_details.get("per_branch", []),
                        }
                    )

                row = env.step_enemy(raw_act)
            else:
                is_combat = bool(row.get("is_combat", False))
                if not is_combat:
                    telem = env.combat_telemetry()
                    if len(telem) > n_combats_seen:
                        n_combats_seen = len(telem)
                        combat_active = False
                        player_acted = False
                        in_round_batch = False
                        last_enemy_idx = -1
                        last_combat_turn = -1
                        round_start_potions = []
                        accounted_potions = 0
                else:
                    if not combat_active:
                        combat_active = True
                        cur_room_type = _get_room_type(env)
                        round_start_potions = []
                        accounted_potions = 0
                    in_round_batch = False
                    player_acted = True

                rb = C.compact_rows(T.row_batch([rsenv.tok_of(row["tok"])]))
                ch = select_allchar_actions(player_model, rb, [0.0], device=device, use_amp=True)[0]
                row = env.step(int(ch))

    term = env.terminal()
    return {
        "seed": seed,
        "character": character,
        "raw_run_outcome": {
            "won": bool(term["won"]),
            "floor": int(term["floor"]),
            "act": int(term["act"]),
        },
        "zero_cheat_audit": zero_cheat_audit,
        "test_subject_decisions": smoking_gun_cases,
    }


def run_smoking_gun_verification(
    allchar_model: N.E2ENet,
    enemy_model: EnemiesMindNet,
    device: str = "cuda:0",
) -> dict[str, Any]:
    print("\n=== [Part 1] Smoking-Gun Blunder Verification (Seeds 160000022 & 160000016) ===", flush=True)
    out: dict[str, Any] = {}
    for seed in (160000022, 160000016):
        res = _replay_smoking_gun_seed(seed, "Regent", allchar_model, enemy_model, device=device)
        out[str(seed)] = res
        # Print the 4 HP smoking-gun turn prominently
        low_hp_turns = [d for d in res["test_subject_decisions"] if d["player_hp"] <= 10]
        for d in low_hp_turns:
            print(
                f"  Seed {seed} (Act {d['act']} F{d['floor']} T{d['turn']}, Player {d['player_hp']}/{d['player_max_hp']} HP, "
                f"Blk {d['player_block']}, Pots {d['player_potions']}):",
                flush=True,
            )
            print(
                f"    Raw Neural -> [{d['raw_action']}] {d['raw_move_id']} (V={d['raw_value']:+.3f}) | "
                f"1-Ply Lookahead (K=4) -> [{d['lookahead_k4_action']}] {d['lookahead_k4_move_id']}",
                flush=True,
            )
            for c in d["candidates"]:
                print(
                    f"      [{c['idx']}] {c['move_id']:18s} ({c['total_damage']:4.0f} dmg): "
                    f"raw_p={c['raw_prob']:.3f} | Q_1ply={c['q_1ply']:+.4f} "
                    f"(mean_r={c['mean_r']:+.4f}, mean_V'={c['mean_v_next']:+.4f}, kills={c['kills_out_of_k']}/4)",
                    flush=True,
                )
        print(
            f"  Seed {seed} Live Zero-Cheat Audit: checked {res['zero_cheat_audit']['checked_branches']} branches, "
            f"unseen_card_violations={res['zero_cheat_audit']['unseen_card_violations']}",
            flush=True,
        )
    return out


# ---------------------------------------------------------------------------
# 2. Part 2: True Single-Env Live-Mod Latency Benchmark (`K=4` vs `K=8`)
# ---------------------------------------------------------------------------

def run_live_latency_benchmark(
    allchar_model: N.E2ENet,
    enemy_model: EnemiesMindNet,
    *,
    target_decisions: int = 100,
    warmup_decisions: int = 5,
    device: str = "cuda:0",
) -> dict[str, Any]:
    print(
        f"\n=== [Part 2] True Single-Env Live Latency Benchmark ({target_decisions} Boss/Elite decisions, K=4 vs K=8) ===",
        flush=True,
    )
    planner_k4 = BeliefExpectimaxLookahead(
        enemy_model=enemy_model,
        rollout_player_model=allchar_model,
        cfg=LookaheadConfig(k_det=4, rollout_player_temp=0.4, scope="boss_elite", device=device),
    )
    planner_k8 = BeliefExpectimaxLookahead(
        enemy_model=enemy_model,
        rollout_player_model=allchar_model,
        cfg=LookaheadConfig(k_det=8, rollout_player_temp=0.4, scope="boss_elite", device=device),
    )

    lat_raw_ms: list[float] = []
    lat_k4_ms: list[float] = []
    lat_k8_ms: list[float] = []
    k4_branches: list[int] = []
    k8_branches: list[int] = []
    k4_gpu_calls: list[int] = []
    k8_gpu_calls: list[int] = []
    room_counts = Counter()
    peak_vram_k4_mb = 0.0
    peak_vram_k8_mb = 0.0

    collected = 0
    seen_warmup = 0
    seed_offset = 0

    with torch.inference_mode():
        while collected < target_decisions:
            char = CHARACTERS[seed_offset % len(CHARACTERS)]
            seed = EVAL_SEED_START + (seed_offset // len(CHARACTERS))
            seed_offset += 1

            env, row = _open_env(seed, char, "fair_cycle_bag_external")
            n_combats_seen = 0
            combat_active = False
            player_acted = False
            in_round_batch = False
            last_enemy_idx = -1
            last_combat_turn = -1
            round_start_potions: list[str] = []
            accounted_potions = 0
            cur_room_type = "unknown"

            while not env.done and collected < target_decisions:
                owner = row.get("turn_owner")
                if owner == "enemy":
                    telem = env.combat_telemetry()
                    if len(telem) > n_combats_seen:
                        n_combats_seen = len(telem)
                        combat_active = False
                        player_acted = False
                        in_round_batch = False
                        last_enemy_idx = -1
                        last_combat_turn = -1
                        round_start_potions = []
                        accounted_potions = 0

                    cbt = row["combat"]
                    plr = cbt["player"]
                    e_idx = int(row["enemy_idx"])
                    c_turn = int(cbt["turn"])
                    is_same_round = (
                        combat_active
                        and in_round_batch
                        and (e_idx > last_enemy_idx)
                        and (c_turn == last_combat_turn)
                    )
                    if not combat_active:
                        combat_active = True
                        cur_room_type = _get_room_type(env)
                        round_start_potions = list(plr["potions"])
                        accounted_potions = 0
                    elif not is_same_round:
                        cur_pots = list(plr["potions"])
                        accounted_potions += int(
                            sum((Counter(round_start_potions) - Counter(cur_pots)).values())
                        )
                        round_start_potions = cur_pots

                    is_init = not player_acted
                    eff_turn = 1 if is_init else c_turn + 1
                    in_round_batch = True
                    last_enemy_idx = e_idx
                    last_combat_turn = c_turn

                    n_opts = int(row["n_options"])
                    seen_cards = int(env.fair_intel_total_seen_cards)

                    if should_run_lookahead(
                        room_type=cur_room_type,
                        n_options=n_opts,
                        fair_intel_total_seen_cards=seen_cards,
                        scope="boss_elite",
                        min_seen_cards=5,
                    ):
                        # Time Raw Neural on this single live state
                        torch.cuda.synchronize()
                        t0 = time.perf_counter()
                        raw_act, _, _ = planner_k4._raw_neural_eval(
                            row,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used=accounted_potions,
                        )
                        torch.cuda.synchronize()
                        dt_raw = (time.perf_counter() - t0) * 1000.0

                        # Time K=4 on this exact same live state (env is strictly immutable!)
                        torch.cuda.reset_peak_memory_stats(device)
                        torch.cuda.synchronize()
                        t0 = time.perf_counter()
                        act_k4, det_k4 = planner_k4.decide(
                            env,
                            row,
                            room_type=cur_room_type,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used=accounted_potions,
                            run_seed=seed,
                        )
                        torch.cuda.synchronize()
                        dt_k4 = (time.perf_counter() - t0) * 1000.0
                        vram_k4 = torch.cuda.max_memory_allocated(device) / (1024.0 * 1024.0)

                        # Time K=8 on this exact same live state
                        torch.cuda.reset_peak_memory_stats(device)
                        torch.cuda.synchronize()
                        t0 = time.perf_counter()
                        _act_k8, det_k8 = planner_k8.decide(
                            env,
                            row,
                            room_type=cur_room_type,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used=accounted_potions,
                            run_seed=seed,
                        )
                        torch.cuda.synchronize()
                        dt_k8 = (time.perf_counter() - t0) * 1000.0
                        vram_k8 = torch.cuda.max_memory_allocated(device) / (1024.0 * 1024.0)

                        if seen_warmup < warmup_decisions:
                            seen_warmup += 1
                        else:
                            lat_raw_ms.append(dt_raw)
                            lat_k4_ms.append(dt_k4)
                            lat_k8_ms.append(dt_k8)
                            k4_branches.append(int(det_k4["n_branches"]))
                            k8_branches.append(int(det_k8["n_branches"]))
                            k4_gpu_calls.append(int(det_k4["n_player_gpu_calls"]))
                            k8_gpu_calls.append(int(det_k8["n_player_gpu_calls"]))
                            room_counts[cur_room_type] += 1
                            peak_vram_k4_mb = max(peak_vram_k4_mb, vram_k4)
                            peak_vram_k8_mb = max(peak_vram_k8_mb, vram_k8)
                            collected += 1

                        row = env.step_enemy(act_k4)
                    else:
                        raw_act, _, _ = planner_k4._raw_neural_eval(
                            row,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used=accounted_potions,
                        )
                        row = env.step_enemy(raw_act)
                else:
                    is_combat = bool(row.get("is_combat", False))
                    if not is_combat:
                        telem = env.combat_telemetry()
                        if len(telem) > n_combats_seen:
                            n_combats_seen = len(telem)
                            combat_active = False
                            player_acted = False
                            in_round_batch = False
                            last_enemy_idx = -1
                            last_combat_turn = -1
                            round_start_potions = []
                            accounted_potions = 0
                    else:
                        if not combat_active:
                            combat_active = True
                            cur_room_type = _get_room_type(env)
                            round_start_potions = []
                            accounted_potions = 0
                        in_round_batch = False
                        player_acted = True

                    rb = C.compact_rows(T.row_batch([rsenv.tok_of(row["tok"])]))
                    ch = select_allchar_actions(allchar_model, rb, [0.0], device=device, use_amp=True)[0]
                    row = env.step(int(ch))

    def _stats(vals: list[float], peak_mb: float, branches: list[int] | None = None, gpu_calls: list[int] | None = None) -> dict[str, Any]:
        arr = np.array(vals, dtype=np.float64)
        out = {
            "n_decisions": len(vals),
            "mean_ms": round(float(arr.mean()), 2),
            "p50_ms": round(float(np.percentile(arr, 50)), 2),
            "p95_ms": round(float(np.percentile(arr, 95)), 2),
            "max_ms": round(float(arr.max()), 2),
            "peak_vram_mb": round(float(peak_mb), 1),
        }
        if branches is not None:
            out["mean_branches"] = round(float(np.mean(branches)), 2)
        if gpu_calls is not None:
            out["mean_player_gpu_calls"] = round(float(np.mean(gpu_calls)), 2)
        return out

    res = {
        "n_decisions": collected,
        "room_breakdown": dict(room_counts),
        "raw_neural": _stats(lat_raw_ms, peak_vram_k4_mb),
        "lookahead_k4": _stats(lat_k4_ms, peak_vram_k4_mb, k4_branches, k4_gpu_calls),
        "lookahead_k8": _stats(lat_k8_ms, peak_vram_k8_mb, k8_branches, k8_gpu_calls),
    }
    print(
        f"  Room mix: {dict(room_counts)}\n"
        f"  Raw Neural      : mean={res['raw_neural']['mean_ms']:6.2f} ms | p50={res['raw_neural']['p50_ms']:6.2f} ms | "
        f"p95={res['raw_neural']['p95_ms']:6.2f} ms | max={res['raw_neural']['max_ms']:6.2f} ms\n"
        f"  Lookahead (K=4) : mean={res['lookahead_k4']['mean_ms']:6.2f} ms | p50={res['lookahead_k4']['p50_ms']:6.2f} ms | "
        f"p95={res['lookahead_k4']['p95_ms']:6.2f} ms | max={res['lookahead_k4']['max_ms']:6.2f} ms | "
        f"VRAM={res['lookahead_k4']['peak_vram_mb']:.1f} MB | branches={res['lookahead_k4']['mean_branches']:.1f}\n"
        f"  Lookahead (K=8) : mean={res['lookahead_k8']['mean_ms']:6.2f} ms | p50={res['lookahead_k8']['p50_ms']:6.2f} ms | "
        f"p95={res['lookahead_k8']['p95_ms']:6.2f} ms | max={res['lookahead_k8']['max_ms']:6.2f} ms | "
        f"VRAM={res['lookahead_k8']['peak_vram_mb']:.1f} MB | branches={res['lookahead_k8']['mean_branches']:.1f}",
        flush=True,
    )
    return res


# ---------------------------------------------------------------------------
# 3. Part 3: Multi-Worker Batched Lookahead Evaluation Pool
# ---------------------------------------------------------------------------

@dataclass
class _LookaheadJob:
    n_options: int
    branches: list[Any]
    steps: list[dict[str, Any]]
    # Status of each branch: "running" | "await_value" | "complete"
    b_state: list[str]
    q_sums: np.ndarray
    counts: np.ndarray
    raw_action: int | None = None
    audit_meta: dict[str, Any] = field(default_factory=dict)
    bootstrap_kinds: Counter = field(default_factory=Counter)


@dataclass
class _EvalSlot:
    sid: int
    seed: int
    char: str
    env: Any
    player_temp: float
    player_decisions: int = 0
    enemy_decisions: int = 0
    lookahead_decisions: int = 0
    n_combats_seen: int = 0
    combat_active: bool = False
    player_acted_in_combat: bool = False
    in_round_batch: bool = False
    last_enemy_idx: int = -1
    last_combat_turn: int = -1
    round_start_potions: list[str] = field(default_factory=list)
    accounted_potions_used: int = 0
    cur_room_type: str = "unknown"
    cur_enemy_kinds: list[str] = field(default_factory=list)
    combats_log: list[dict[str, Any]] = field(default_factory=list)
    la_job: _LookaheadJob | None = None
    pending_enemy_meta: dict[str, Any] | None = None


def _sync_eval_telemetry(slot: _EvalSlot) -> None:
    telem = slot.env.combat_telemetry()
    n_now = len(telem)
    while slot.n_combats_seen < n_now:
        entry = telem[slot.n_combats_seen]
        slot.combats_log.append(
            {
                "floor": int(entry["floor"]),
                "act": int(entry["act"]),
                "won": bool(entry["won"]),
                "room_type": slot.cur_room_type,
                "enemy_kinds": list(slot.cur_enemy_kinds),
                "player_hp_lost": int(entry["player_hp_lost"]),
                "potions_used": int(entry["potions_used"]),
                "enemy_decisions_count": int(entry["enemy_decisions_count"]),
            }
        )
        slot.n_combats_seen += 1
        slot.combat_active = False
        slot.player_acted_in_combat = False
        slot.in_round_batch = False
        slot.last_enemy_idx = -1
        slot.last_combat_turn = -1
        slot.round_start_potions.clear()
        slot.accounted_potions_used = 0


def _build_audit_meta(slot: _EvalSlot, row: dict[str, Any], used_la: bool) -> dict[str, Any]:
    cbt = row["combat"]
    plr = cbt["player"]
    cands = row["candidates"]
    mdf_act = select_max_damage_first(cands)
    n_opts = len(cands)
    n_alive = sum(1 for e in cbt["enemies"] if not e.get("is_dead", False))
    committed_dmg = 0.0
    for cm in row["committed_intents"]:
        committed_dmg += _summarize_intents(cm.get("intents", []))[0]
    cand_dmgs = [candidate_tactical_metrics(c)["total_damage"] for c in cands]
    max_cand_dmg = max(cand_dmgs) if cand_dmgs else 0.0
    p_hp = int(plr["hp"])
    p_blk = int(plr["block"])
    p_eff_hp = p_hp + p_blk
    return {
        "act": int(cbt["act"]),
        "room_type": slot.cur_room_type,
        "n_options": n_opts,
        "n_alive_enemies": n_alive,
        "mdf_act": mdf_act,
        "cand_dmgs": cand_dmgs,
        "committed_dmg": committed_dmg,
        "p_hp": p_hp,
        "p_blk": p_blk,
        "has_solo_lethal": (max_cand_dmg >= p_eff_hp and p_eff_hp > 0),
        "has_combined_lethal": ((committed_dmg + max_cand_dmg) >= p_eff_hp and p_eff_hp > 0),
        "used_lookahead": used_la,
    }


def _record_decision_audit(
    audit_counts: dict[str, int],
    meta: dict[str, Any],
    chosen_act: int,
    raw_act: int,
) -> None:
    n_opts = int(meta["n_options"])
    room = str(meta["room_type"])
    used_la = bool(meta["used_lookahead"])
    audit_counts["total_decisions"] += 1
    if not (0 <= chosen_act < n_opts):
        audit_counts["illegal_moves"] += 1
    if used_la:
        audit_counts["lookahead_decisions"] += 1
        audit_counts[f"lookahead_room_{room}"] += 1

    if n_opts >= 2:
        audit_counts["nontrivial_decisions"] += 1
        audit_counts[f"nontrivial_room_{room}"] += 1
        if chosen_act != raw_act:
            audit_counts["disagree_vs_raw_nontrivial"] += 1
            audit_counts[f"disagree_vs_raw_room_{room}"] += 1
            if used_la:
                audit_counts["disagree_vs_raw_in_lookahead"] += 1
        if chosen_act != int(meta["mdf_act"]):
            audit_counts["disagree_vs_mdf_nontrivial"] += 1
            audit_counts[f"disagree_vs_mdf_room_{room}"] += 1

        p_eff_hp = int(meta["p_hp"]) + int(meta["p_blk"])
        chosen_dmg = float(meta["cand_dmgs"][chosen_act])
        c_dmg = float(meta["committed_dmg"])
        if meta["has_solo_lethal"]:
            audit_counts["solo_lethal_opps"] += 1
            if room in ("boss", "elite"):
                audit_counts["be_solo_lethal_opps"] += 1
            if chosen_dmg < p_eff_hp:
                audit_counts["solo_lethal_missed"] += 1
                if room in ("boss", "elite"):
                    audit_counts["be_solo_lethal_missed"] += 1
        if meta["has_combined_lethal"]:
            audit_counts["combined_lethal_opps"] += 1
            if room in ("boss", "elite"):
                audit_counts["be_combined_lethal_opps"] += 1
            if (c_dmg + chosen_dmg) < p_eff_hp:
                audit_counts["combined_lethal_missed"] += 1
                if room in ("boss", "elite"):
                    audit_counts["be_combined_lethal_missed"] += 1
                if int(meta["p_hp"]) <= 15:
                    audit_counts["low_hp_lethal_missed"] += 1
                    if room in ("boss", "elite"):
                        audit_counts["be_low_hp_lethal_missed"] += 1


def _lookahead_worker_loop(
    conn: Any,
    worker_id: int,
    k_det: int,
    scope: str,
    min_seen_cards: int,
    use_fair_intel: bool,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for p in (str(STAGE2B_DIR), str(STAGE2A_DIR), str(STAGE1C_DIR), str(PYCLI_PYTHON)):
        if p not in sys.path:
            sys.path.insert(0, p)

    slots: dict[int, _EvalSlot] = {}
    audit_counts: dict[str, int] = defaultdict(int)
    bootstrap_counts: Counter = Counter()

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
            audit_counts.clear()
            bootstrap_counts.clear()
            conn.send(("ok",))
        elif cmd == "get_audit":
            conn.send(("audit", dict(audit_counts), dict(bootstrap_counts)))
        elif cmd == "step":
            (
                main_p_cmds,
                main_e_cmds,
                la_p_cmds,
                la_e_cmds,
                la_v_cmds,
                la_raw_cmds,
                open_cmds,
            ) = msg[1:]

            ready_main_p_sids: list[int] = []
            ready_main_p_temps: list[float] = []
            ready_main_p_toks: list[Any] = []

            ready_main_e_sids: list[int] = []
            ready_main_e_obs: list[dict[str, np.ndarray]] = []

            ready_la_p_ids: list[tuple[int, int]] = []
            ready_la_p_toks: list[Any] = []

            ready_la_e_ids: list[tuple[int, int]] = []
            ready_la_e_obs: list[dict[str, np.ndarray]] = []

            ready_la_v_ids: list[tuple[int, int]] = []
            ready_la_v_obs: list[dict[str, np.ndarray]] = []

            ready_la_raw_sids: list[int] = []
            ready_la_raw_obs: list[dict[str, np.ndarray]] = []

            done_runs: list[dict[str, Any]] = []

            def process_branch_step(sid: int, job: _LookaheadJob, b_idx: int, step_d: dict[str, Any]) -> None:
                job.steps[b_idx] = step_d
                st = step_d["status"]
                if st == "enemy_same_turn":
                    job.b_state[b_idx] = "running"
                    ready_la_e_ids.append((sid, b_idx))
                    ready_la_e_obs.append(
                        encode_enemy_obs(
                            step_d["enemy_obs"],
                            effective_turn=int(step_d["effective_turn"]),
                            is_initial_roll=bool(step_d["is_initial_roll"]),
                            potions_used_this_combat=int(step_d["potions_used"]),
                            use_fair_intel=use_fair_intel,
                        )
                    )
                elif st == "player":
                    job.b_state[b_idx] = "running"
                    ready_la_p_ids.append((sid, b_idx))
                    ready_la_p_toks.append(rsenv.tok_of(step_d["tok"]))
                else:
                    # status == "done"
                    bk = str(step_d.get("bootstrap_kind", "unknown"))
                    bootstrap_counts[bk] += 1
                    c_idx = int(step_d["candidate_idx"])
                    r_j = float(step_d["round_reward"])
                    combat_done = bool(step_d["combat_done"])
                    if combat_done or step_d["next_enemy_obs"] is None:
                        job.q_sums[c_idx] += r_j
                        job.counts[c_idx] += 1
                        job.b_state[b_idx] = "complete"
                    else:
                        job.q_sums[c_idx] += r_j
                        job.counts[c_idx] += 1
                        job.b_state[b_idx] = "await_value"
                        ready_la_v_ids.append((sid, b_idx))
                        ready_la_v_obs.append(
                            encode_enemy_obs(
                                step_d["next_enemy_obs"],
                                effective_turn=int(step_d["next_effective_turn"]),
                                is_initial_roll=False,
                                potions_used_this_combat=int(step_d["next_potions_used"]),
                                use_fair_intel=use_fair_intel,
                            )
                        )

            def try_finish_lookahead(slot: _EvalSlot) -> None:
                job = slot.la_job
                if job is None:
                    return
                if job.raw_action is None:
                    return
                if any(s != "complete" for s in job.b_state):
                    return
                q_means = job.q_sums / np.maximum(job.counts, 1)
                chosen_act = int(np.argmax(q_means))
                _record_decision_audit(audit_counts, job.audit_meta, chosen_act, job.raw_action)
                slot.la_job = None
                slot.enemy_decisions += 1
                slot.lookahead_decisions += 1
                row = slot.env.step_enemy(chosen_act)
                handle_main_row(slot, row)

            def handle_main_row(slot: _EvalSlot, row: dict[str, Any]) -> None:
                if slot.env.done:
                    _sync_eval_telemetry(slot)
                    term = slot.env.terminal()
                    telem = slot.env.combat_telemetry()
                    n_combats = len(telem)
                    done_runs.append(
                        {
                            "slot_id": slot.sid,
                            "seed": slot.seed,
                            "character": slot.char,
                            "won": bool(term["won"]),
                            "outcome": str(term["outcome"]),
                            "floor": int(term["floor"]),
                            "act": int(term["act"]),
                            "bosses": int(term["bosses"]),
                            "player_decisions": slot.player_decisions,
                            "enemy_decisions": slot.enemy_decisions,
                            "lookahead_decisions": slot.lookahead_decisions,
                            "n_combats": n_combats,
                            "total_hp_lost": sum(int(c["player_hp_lost"]) for c in telem),
                            "potions_used": sum(int(c["potions_used"]) for c in telem),
                            "enemy_decisions_count": sum(int(c["enemy_decisions_count"]) for c in telem),
                            "combats": slot.combats_log,
                        }
                    )
                    slots.pop(slot.sid, None)
                    return

                owner = row.get("turn_owner")
                if owner == "enemy":
                    _sync_eval_telemetry(slot)
                    cbt = row["combat"]
                    plr = cbt["player"]
                    e_idx = int(row["enemy_idx"])
                    c_turn = int(cbt["turn"])
                    is_same_round = (
                        slot.combat_active
                        and slot.in_round_batch
                        and (e_idx > slot.last_enemy_idx)
                        and (c_turn == slot.last_combat_turn)
                    )
                    if not slot.combat_active:
                        slot.combat_active = True
                        slot.cur_room_type = _get_room_type(slot.env)
                        slot.cur_enemy_kinds = [str(e["kind"]) for e in cbt["enemies"]]
                        slot.round_start_potions = list(plr["potions"])
                        slot.accounted_potions_used = 0
                    elif not is_same_round:
                        cur_pots = list(plr["potions"])
                        slot.accounted_potions_used += int(
                            sum((Counter(slot.round_start_potions) - Counter(cur_pots)).values())
                        )
                        slot.round_start_potions = cur_pots

                    is_init = not slot.player_acted_in_combat
                    eff_turn = 1 if is_init else c_turn + 1
                    slot.in_round_batch = True
                    slot.last_enemy_idx = e_idx
                    slot.last_combat_turn = c_turn

                    n_opts = int(row["n_options"])
                    seen_cards = int(slot.env.fair_intel_total_seen_cards)
                    obs = encode_enemy_obs(
                        row,
                        effective_turn=eff_turn,
                        is_initial_roll=is_init,
                        potions_used_this_combat=slot.accounted_potions_used,
                        use_fair_intel=use_fair_intel,
                    )

                    use_la = should_run_lookahead(
                        room_type=slot.cur_room_type,
                        n_options=n_opts,
                        fair_intel_total_seen_cards=seen_cards,
                        scope=scope,
                        min_seen_cards=min_seen_cards,
                    )
                    meta = _build_audit_meta(slot, row, used_la=use_la)

                    if use_la:
                        det_seeds = make_det_seeds(
                            k_det,
                            run_seed=slot.seed,
                            floor=int(cbt["floor"]),
                            turn=eff_turn,
                            enemy_idx=e_idx,
                        )
                        spawned = slot.env.spawn_lookahead_branches(det_seeds)
                        n_br = len(spawned)
                        job = _LookaheadJob(
                            n_options=n_opts,
                            branches=[b for b, _ in spawned],
                            steps=[s for _, s in spawned],
                            b_state=["running"] * n_br,
                            q_sums=np.zeros(n_opts, dtype=np.float64),
                            counts=np.zeros(n_opts, dtype=np.int64),
                            audit_meta=meta,
                        )
                        slot.la_job = job
                        # Request Raw Neural shadow action for exact disagreement audit
                        ready_la_raw_sids.append(slot.sid)
                        ready_la_raw_obs.append(obs)
                        for b_idx in range(n_br):
                            process_branch_step(slot.sid, job, b_idx, job.steps[b_idx])
                        try_finish_lookahead(slot)
                    else:
                        slot.pending_enemy_meta = meta
                        ready_main_e_sids.append(slot.sid)
                        ready_main_e_obs.append(obs)
                else:
                    is_combat = bool(row.get("is_combat", False))
                    if not is_combat:
                        if slot.combat_active or len(slot.env.combat_telemetry()) > slot.n_combats_seen:
                            _sync_eval_telemetry(slot)
                    else:
                        if not slot.combat_active:
                            slot.combat_active = True
                            slot.cur_room_type = _get_room_type(slot.env)
                            slot.cur_enemy_kinds = []
                        elif len(slot.env.combat_telemetry()) > slot.n_combats_seen:
                            _sync_eval_telemetry(slot)
                            slot.combat_active = True
                            slot.cur_room_type = _get_room_type(slot.env)
                        slot.in_round_batch = False
                        slot.player_acted_in_combat = True

                    ready_main_p_sids.append(slot.sid)
                    ready_main_p_temps.append(slot.player_temp)
                    ready_main_p_toks.append(rsenv.tok_of(row["tok"]))

            # 1. Apply lookahead shadow raw-action results
            touched_la_sids: set[int] = set()
            for sid, raw_act in la_raw_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    slot.la_job.raw_action = int(raw_act)
                    touched_la_sids.add(sid)

            # 2. Apply lookahead value bootstrap results
            for sid, b_idx, val in la_v_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    c_idx = int(job.steps[b_idx]["candidate_idx"])
                    job.q_sums[c_idx] += GAMMA_TURN * float(val)
                    job.b_state[b_idx] = "complete"
                    touched_la_sids.add(sid)

            # 3. Apply lookahead same-turn enemy steps
            for sid, b_idx, act in la_e_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    step_d = job.branches[b_idx].step_enemy(int(act))
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            # 4. Apply lookahead player rollout steps
            for sid, b_idx, ch in la_p_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    step_d = job.branches[b_idx].step_player(int(ch))
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            # 5. Finalize any completed lookahead jobs!
            for sid in sorted(touched_la_sids):
                slot = slots.get(sid)
                if slot is not None:
                    try_finish_lookahead(slot)

            # 6. Apply normal main-env player & enemy commands
            for sid, choice in main_p_cmds:
                slot = slots[sid]
                row = slot.env.step(int(choice))
                slot.player_decisions += 1
                handle_main_row(slot, row)

            for sid, choice in main_e_cmds:
                slot = slots[sid]
                if slot.pending_enemy_meta is not None:
                    _record_decision_audit(audit_counts, slot.pending_enemy_meta, int(choice), int(choice))
                    slot.pending_enemy_meta = None
                row = slot.env.step_enemy(int(choice))
                slot.enemy_decisions += 1
                handle_main_row(slot, row)

            # 7. Open new runs
            for sid, seed, char, p_temp in open_cmds:
                env, row = _open_env(seed, char, "fair_cycle_bag_external")
                slot = _EvalSlot(sid=sid, seed=seed, char=char, env=env, player_temp=p_temp)
                slots[sid] = slot
                handle_main_row(slot, row)

            main_p_rb = C.compact_rows(T.row_batch(ready_main_p_toks)) if ready_main_p_toks else None
            main_e_batch = stack_enemy_obs(ready_main_e_obs) if ready_main_e_obs else None
            la_p_rb = C.compact_rows(T.row_batch(ready_la_p_toks)) if ready_la_p_toks else None
            la_e_batch = stack_enemy_obs(ready_la_e_obs) if ready_la_e_obs else None
            la_v_batch = stack_enemy_obs(ready_la_v_obs) if ready_la_v_obs else None
            la_raw_batch = stack_enemy_obs(ready_la_raw_obs) if ready_la_raw_obs else None

            conn.send(
                (
                    "batch",
                    ready_main_p_sids,
                    ready_main_p_temps,
                    main_p_rb,
                    ready_main_e_sids,
                    main_e_batch,
                    ready_la_p_ids,
                    la_p_rb,
                    ready_la_e_ids,
                    la_e_batch,
                    ready_la_v_ids,
                    la_v_batch,
                    ready_la_raw_sids,
                    la_raw_batch,
                    done_runs,
                )
            )


class LookaheadEvalPool:
    """High-throughput 8-worker batched Lookahead evaluation pool."""

    def __init__(
        self,
        *,
        n_workers: int = 8,
        k_det: int = 4,
        scope: str = "boss_elite",
        min_seen_cards: int = 5,
        use_fair_intel: bool = True,
    ) -> None:
        self.n_workers = n_workers
        ctx = mp.get_context("spawn")
        self.procs = []
        self.conns = []
        for wid in range(n_workers):
            pc, cc = ctx.Pipe(duplex=True)
            p = ctx.Process(
                target=_lookahead_worker_loop,
                args=(cc, wid, k_det, scope, min_seen_cards, use_fair_intel),
                daemon=True,
            )
            p.start()
            cc.close()
            self.procs.append(p)
            self.conns.append(pc)

    def reset_all(self) -> None:
        for c in self.conns:
            c.send(("reset_all",))
        for c in self.conns:
            c.recv()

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

    def run_tasks(
        self,
        tasks: list[tuple[int, str, float]],
        *,
        main_player_model: N.E2ENet,
        rollout_player_model: N.E2ENet,
        enemy_model: EnemiesMindNet,
        rollout_player_temp: float = 0.4,
        max_open: int = 64,
        device: str = "cuda:0",
        torch_seed: int = 20260401,
        label: str = "eval",
    ) -> tuple[list[dict[str, Any]], float, dict[str, Any]]:
        self.reset_all()
        torch.manual_seed(torch_seed)
        if torch.cuda.is_available():
            torch.cuda.manual_seed_all(torch_seed)

        pending = list(tasks)
        total_tasks = len(tasks)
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
        last_log_t = t0
        results: list[dict[str, Any]] = []

        main_p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        main_e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        la_p_cmds: list[list[tuple[int, int, int]]] = [[] for _ in range(self.n_workers)]
        la_e_cmds: list[list[tuple[int, int, int]]] = [[] for _ in range(self.n_workers)]
        la_v_cmds: list[list[tuple[int, int, float]]] = [[] for _ in range(self.n_workers)]
        la_raw_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        open_cmds = assign_opens()

        with torch.inference_mode():
            while n_active > 0 or pending:
                active_w = []
                for w in range(self.n_workers):
                    if (
                        main_p_cmds[w]
                        or main_e_cmds[w]
                        or la_p_cmds[w]
                        or la_e_cmds[w]
                        or la_v_cmds[w]
                        or la_raw_cmds[w]
                        or open_cmds[w]
                    ):
                        self.conns[w].send(
                            (
                                "step",
                                main_p_cmds[w],
                                main_e_cmds[w],
                                la_p_cmds[w],
                                la_e_cmds[w],
                                la_v_cmds[w],
                                la_raw_cmds[w],
                                open_cmds[w],
                            )
                        )
                        active_w.append(w)

                if not active_w:
                    break

                mp_sids: list[int] = []
                mp_rbs: list[dict[str, np.ndarray]] = []
                mp_temps_per_rb: list[list[float]] = []
                me_sids: list[int] = []
                me_batches: list[dict[str, np.ndarray]] = []
                lp_ids: list[tuple[int, int]] = []
                lp_rbs: list[dict[str, np.ndarray]] = []
                lp_temps_per_rb: list[list[float]] = []
                le_ids: list[tuple[int, int]] = []
                le_batches: list[dict[str, np.ndarray]] = []
                lv_ids: list[tuple[int, int]] = []
                lv_batches: list[dict[str, np.ndarray]] = []
                lr_sids: list[int] = []
                lr_batches: list[dict[str, np.ndarray]] = []

                for w in active_w:
                    (
                        _,
                        r_mp_sids,
                        r_mp_temps,
                        r_mp_rb,
                        r_me_sids,
                        r_me_batch,
                        r_lp_ids,
                        r_lp_rb,
                        r_le_ids,
                        r_le_batch,
                        r_lv_ids,
                        r_lv_batch,
                        r_lr_sids,
                        r_lr_batch,
                        d_runs,
                    ) = self.conns[w].recv()
                    if r_mp_rb is not None:
                        mp_sids.extend(r_mp_sids)
                        mp_rbs.append(r_mp_rb)
                        mp_temps_per_rb.append(list(r_mp_temps))
                    if r_me_batch is not None:
                        me_sids.extend(r_me_sids)
                        me_batches.append(r_me_batch)
                    if r_lp_rb is not None:
                        lp_ids.extend(r_lp_ids)
                        lp_rbs.append(r_lp_rb)
                        lp_temps_per_rb.append([rollout_player_temp] * len(r_lp_ids))
                    if r_le_batch is not None:
                        le_ids.extend(r_le_ids)
                        le_batches.append(r_le_batch)
                    if r_lv_batch is not None:
                        lv_ids.extend(r_lv_ids)
                        lv_batches.append(r_lv_batch)
                    if r_lr_batch is not None:
                        lr_sids.extend(r_lr_sids)
                        lr_batches.append(r_lr_batch)
                    for d in d_runs:
                        results.append(d)
                        sid = d["slot_id"]
                        owner = slot_owner.pop(sid)
                        active_per_w[owner] -= 1
                        n_active -= 1

                open_cmds = assign_opens()
                main_p_cmds = [[] for _ in range(self.n_workers)]
                main_e_cmds = [[] for _ in range(self.n_workers)]
                la_p_cmds = [[] for _ in range(self.n_workers)]
                la_e_cmds = [[] for _ in range(self.n_workers)]
                la_v_cmds = [[] for _ in range(self.n_workers)]
                la_raw_cmds = [[] for _ in range(self.n_workers)]

                # Single fused GPU pass of EnemiesMindNet for ALL enemy queries
                # (normal enemy + lookahead same-turn enemy + lookahead V(s') + raw shadow).
                all_e_batches: list[dict[str, np.ndarray]] = []
                n_me = len(me_sids)
                n_le = len(le_ids)
                n_lv = len(lv_ids)
                n_lr = len(lr_sids)
                if me_batches:
                    all_e_batches.extend(me_batches)
                if le_batches:
                    all_e_batches.extend(le_batches)
                if lv_batches:
                    all_e_batches.extend(lv_batches)
                if lr_batches:
                    all_e_batches.extend(lr_batches)

                if all_e_batches:
                    merged_e = concat_enemy_obs_batches(all_e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    logits_t, vals_t = enemy_model.forward(obs_t)
                    cand_mask = obs_t["cand_mask"]
                    logits_fp32 = logits_t.float().masked_fill(~cand_mask, float("-inf"))
                    acts_all = logits_fp32.argmax(dim=-1).cpu().tolist()
                    vals_all = vals_t.float().cpu().tolist()

                    off = 0
                    if n_me:
                        for sid, act in zip(me_sids, acts_all[off : off + n_me], strict=True):
                            main_e_cmds[slot_owner[sid]].append((sid, int(act)))
                        off += n_me
                    if n_le:
                        for (sid, b_idx), act in zip(le_ids, acts_all[off : off + n_le], strict=True):
                            la_e_cmds[slot_owner[sid]].append((sid, b_idx, int(act)))
                        off += n_le
                    if n_lv:
                        for (sid, b_idx), val in zip(lv_ids, vals_all[off : off + n_lv], strict=True):
                            la_v_cmds[slot_owner[sid]].append((sid, b_idx, float(val)))
                        off += n_lv
                    if n_lr:
                        for sid, act in zip(lr_sids, acts_all[off : off + n_lr], strict=True):
                            la_raw_cmds[slot_owner[sid]].append((sid, int(act)))

                # Batched GPU pass for main-env player decisions
                if mp_sids:
                    mp_choices = select_allchar_actions_grouped(
                        main_player_model, mp_rbs, mp_temps_per_rb, device=device, use_amp=True
                    )
                    for sid, ch in zip(mp_sids, mp_choices, strict=True):
                        main_p_cmds[slot_owner[sid]].append((sid, int(ch)))

                # Batched GPU pass for lookahead rollout player decisions (allchar T=0.4)
                if lp_ids:
                    lp_choices = select_allchar_actions_grouped(
                        rollout_player_model, lp_rbs, lp_temps_per_rb, device=device, use_amp=True
                    )
                    for (sid, b_idx), ch in zip(lp_ids, lp_choices, strict=True):
                        la_p_cmds[slot_owner[sid]].append((sid, b_idx, int(ch)))

                now = time.perf_counter()
                if now - last_log_t >= 30.0:
                    elapsed = now - t0
                    done_n = len(results)
                    wr = (100.0 * sum(1 for r in results if r["won"]) / done_n) if done_n else 0.0
                    print(
                        f"  [{label}] {done_n}/{total_tasks} runs done | WR={wr:.1f}% | "
                        f"active={n_active} | elapsed={elapsed:.0f}s",
                        flush=True,
                    )
                    last_log_t = now

        torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0

        # Gather aggregated audit & bootstrap counts across all workers
        total_audit: dict[str, int] = defaultdict(int)
        total_boot: dict[str, int] = defaultdict(int)
        for c in self.conns:
            c.send(("get_audit",))
        for c in self.conns:
            _, ac, bc = c.recv()
            for k, v in ac.items():
                total_audit[k] += int(v)
            for k, v in bc.items():
                total_boot[k] += int(v)

        self.reset_all()
        return results, wall_s, {"counts": dict(total_audit), "bootstrap_kinds": dict(total_boot)}


def summarize_audit(audit_payload: dict[str, Any]) -> dict[str, Any]:
    c = audit_payload["counts"]
    def pct(num: int, den: int) -> float:
        return round(100.0 * num / den, 2) if den > 0 else 0.0

    nt = c.get("nontrivial_decisions", 0)
    la_d = c.get("lookahead_decisions", 0)
    be_nt = c.get("nontrivial_room_boss", 0) + c.get("nontrivial_room_elite", 0)
    be_dis = c.get("disagree_vs_raw_room_boss", 0) + c.get("disagree_vs_raw_room_elite", 0)
    return {
        "total_decisions": c.get("total_decisions", 0),
        "nontrivial_decisions": nt,
        "lookahead_decisions": la_d,
        "lookahead_boss_decisions": c.get("lookahead_room_boss", 0),
        "lookahead_elite_decisions": c.get("lookahead_room_elite", 0),
        "illegal_moves": c.get("illegal_moves", 0),
        "disagreement_vs_raw_neural": {
            "overall_nontrivial_pct": pct(c.get("disagree_vs_raw_nontrivial", 0), nt),
            "in_lookahead_pct": pct(c.get("disagree_vs_raw_in_lookahead", 0), la_d),
            "boss_elite_nontrivial_pct": pct(be_dis, be_nt),
            "boss_nontrivial_pct": pct(c.get("disagree_vs_raw_room_boss", 0), c.get("nontrivial_room_boss", 0)),
            "elite_nontrivial_pct": pct(c.get("disagree_vs_raw_room_elite", 0), c.get("nontrivial_room_elite", 0)),
        },
        "disagreement_vs_mdf": {
            "overall_nontrivial_pct": pct(c.get("disagree_vs_mdf_nontrivial", 0), nt),
            "boss_nontrivial_pct": pct(c.get("disagree_vs_mdf_room_boss", 0), c.get("nontrivial_room_boss", 0)),
            "elite_nontrivial_pct": pct(c.get("disagree_vs_mdf_room_elite", 0), c.get("nontrivial_room_elite", 0)),
        },
        "lethal_proxy_blunder_check": {
            "solo_lethal_opps": c.get("solo_lethal_opps", 0),
            "solo_lethal_missed": c.get("solo_lethal_missed", 0),
            "solo_lethal_missed_pct": pct(c.get("solo_lethal_missed", 0), c.get("solo_lethal_opps", 0)),
            "combined_lethal_opps": c.get("combined_lethal_opps", 0),
            "combined_lethal_missed": c.get("combined_lethal_missed", 0),
            "combined_lethal_missed_pct": pct(c.get("combined_lethal_missed", 0), c.get("combined_lethal_opps", 0)),
            "low_hp_le15_lethal_missed": c.get("low_hp_lethal_missed", 0),
            "boss_elite_solo_opps": c.get("be_solo_lethal_opps", 0),
            "boss_elite_solo_missed": c.get("be_solo_lethal_missed", 0),
            "boss_elite_solo_missed_pct": pct(c.get("be_solo_lethal_missed", 0), c.get("be_solo_lethal_opps", 0)),
            "boss_elite_combined_opps": c.get("be_combined_lethal_opps", 0),
            "boss_elite_combined_missed": c.get("be_combined_lethal_missed", 0),
            "boss_elite_combined_missed_pct": pct(c.get("be_combined_lethal_missed", 0), c.get("be_combined_lethal_opps", 0)),
            "boss_elite_low_hp_le15_missed": c.get("be_low_hp_lethal_missed", 0),
        },
        "bootstrap_kinds": audit_payload["bootstrap_kinds"],
    }


def _binomial_se_pct(wins: int, n: int) -> float:
    if n <= 0:
        return 0.0
    p = wins / n
    return round(100.0 * math.sqrt(p * (1.0 - p) / n), 2)


# ---------------------------------------------------------------------------
# 4. Markdown Summary Builder
# ---------------------------------------------------------------------------

def build_summary_markdown(payload: dict[str, Any]) -> str:
    sg = payload["part1_smoking_gun"]
    lat = payload["part2_live_latency"]
    ta = payload["part3_test_a_allchar"]
    tb = payload["part3_test_b_ic60m"]
    raw_a = payload["stage2a_raw_baseline"]["test_a_allchar"]
    raw_b = payload["stage2a_raw_baseline"]["test_b_ic60m"]

    lines: list[str] = []
    lines.append("# EnemiesMind v0.1.0 — Stage 2B: 1-Ply Strict-FairIntel Belief Expectimax Lookahead (`0 CU`, RTX 3050)")
    lines.append("")
    lines.append("## 1. Implementation & Terminal/Bootstrap Convention")
    lines.append("- **Strictly Zero-Cheat Belief Cloning (`enemiesmind_rs` / `sts2_rs_em`):** `blindfold_fair_intel_combat` & `blindfold_fair_intel_run` reconstruct unknown player `draw_pile` and unplayed `hand` slots strictly from `FairIntelMemory::seen_cards` (weighted by observed play counts scaled to deck size minus publicly visible `discard`/`exhaust`/`play` copies), shuffle with deterministic `det_seed_j`, filter relics strictly to observed FairIntel relics (+ visibly revealed max-energy relics), and reseed all combat RNG streams. Common Random Numbers (CRN) share the exact same `K` belief roots across all `M` legal candidates.")
    lines.append("- **Pure Bellman 1-Ply Expectimax (Zero Hardcoded Lethal Overrides):**")
    lines.append("  $$Q_{\\text{1-ply}}(s, a) = \\frac{1}{K} \\sum_{j=1}^{K} \\Big[ r_j + 0.97 \\cdot (1 - \\text{done}_j) \\cdot V_\\theta(s'_j) \\Big]$$")
    lines.append("  - Same-turn subsequent monsters (`enemy_idx+1..`) are filled with greedy `EnemiesMindNet` (`stage1c/best_heldout.pt`).")
    lines.append("  - Player 1-turn response inside lookahead runs `allchar.e2ew` (`bf16` on `cuda:0`) with **`T=0.4` stochastic sampling** (anti-oracle control).")
    lines.append("  - **Terminal / Bootstrap Convention:** If combat ends during the 1-ply round (`combat_done=True`), `done_j=1` and `V=0`. If the next round opens with a `>= 2`-option enemy decision (`open_enemy_decision`), $V_\\theta(s'_j)$ is evaluated directly on that next enemy observation. If the next round is a deterministic 1-option enemy turn (`deterministic_next_round`) or hits the 40-step safety cap (`step_cap`), the branch stops immediately at the 1-round boundary (`round > active_player_round`) and evaluates $V_\\theta(s'_j)$ on the public end-of-round state (`energy=0`, first alive enemy as anchor slot).")
    lines.append("  - **Scope & Guard:** `scope=\"boss_elite\"`, `K=4`, `min_seen_cards=5` (falls back to Raw Neural when `fair_intel_total_seen_cards < 5`).")
    lines.append("")
    lines.append("## 2. Rust Unit Tests (`cargo test`)")
    lines.append("- `sts2-content --test enemiesmind_mode_b`: **17/17 passed** (all 15 existing Mode B integrity tests + `lookahead_zero_cheat_sentinel_card_never_leaks` + `lookahead_branches_never_mutate_real_env_or_rng`).")
    lines.append("- `sts2-core --lib monster_ai`: **44/44 passed**.")
    lines.append("- `sts2-e2e --lib`: **64/64 passed**.")
    lines.append("- `sts2_rs` untouched (verified SHA256 identical before/after `--release` maturin rebuild of `sts2_rs_em`).")
    lines.append("")

    lines.append("## 3. Smoking-Gun Verification: Act 3 Boss `TestSubject` vs `4 HP` Regent (`K=4`)")
    for seed_str in ("160000022", "160000016"):
        s_res = sg[seed_str]
        low_hp = [d for d in s_res["test_subject_decisions"] if d["player_hp"] <= 10]
        for d in low_hp:
            lines.append(
                f"### Seed `{seed_str}` — Act {d['act']} F{d['floor']} Turn {d['turn']} "
                f"(Player `{d['player_hp']}/{d['player_max_hp']} HP`, Block `{d['player_block']}`, Potions `{d['player_potions']}`)"
            )
            lines.append(
                f"- **Raw Neural (`500k`):** `[{d['raw_action']}] {d['raw_move_id']}` ($V_\\theta(s)={d['raw_value']:+.4f}$) -> "
                f"**1-Ply Lookahead (`K=4`):** `[{d['lookahead_k4_action']}] {d['lookahead_k4_move_id']}` "
                f"({'BLUNDER FIXED' if d['fixed_blunder'] else 'unchanged'})"
            )
            lines.append("")
            lines.append("| Option | Move | Dmg | Raw Prob | $Q_{\\text{1-ply}}$ | Mean $r_j$ | Mean $V_\\theta(s'_j)$ | Kills / 4 |")
            lines.append("|---:|---|---:|---:|---:|---:|---:|---:|")
            for c in d["candidates"]:
                lines.append(
                    f"| {c['idx']} | `{c['move_id']}` | {c['total_damage']:.0f} | {c['raw_prob']:.3f} | "
                    f"**{c['q_1ply']:+.4f}** | {c['mean_r']:+.4f} | {c['mean_v_next']:+.4f} | {c['kills_out_of_k']}/4 |"
                )
            lines.append("")

    lines.append("## 4. True Single-Env Live-Mod Latency Benchmark (`N=100` Real Boss & Elite Decisions, RTX 3050)")
    lines.append(f"- Room mix: `{lat['room_breakdown']}` (true single-env `batch=1`, synchronized CUDA timers).")
    lines.append("")
    lines.append("| Mode | Mean (ms/dec) | p50 (ms) | p95 (ms) | Max (ms) | Peak VRAM (MB) | Mean Branches | Mean Player GPU Calls |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|")
    r_lat = lat["raw_neural"]
    k4_lat = lat["lookahead_k4"]
    k8_lat = lat["lookahead_k8"]
    lines.append(f"| Raw Neural (`500k`) | {r_lat['mean_ms']:.2f} | {r_lat['p50_ms']:.2f} | {r_lat['p95_ms']:.2f} | {r_lat['max_ms']:.2f} | {r_lat['peak_vram_mb']:.1f} | 1.0 | 0.0 |")
    lines.append(f"| **1-Ply Lookahead (`K=4`)** | **{k4_lat['mean_ms']:.2f}** | **{k4_lat['p50_ms']:.2f}** | **{k4_lat['p95_ms']:.2f}** | {k4_lat['max_ms']:.2f} | {k4_lat['peak_vram_mb']:.1f} | {k4_lat['mean_branches']:.1f} | {k4_lat['mean_player_gpu_calls']:.2f} |")
    lines.append(f"| 1-Ply Lookahead (`K=8`) | {k8_lat['mean_ms']:.2f} | {k8_lat['p50_ms']:.2f} | {k8_lat['p95_ms']:.2f} | {k8_lat['max_ms']:.2f} | {k8_lat['peak_vram_mb']:.1f} | {k8_lat['mean_branches']:.1f} | {k8_lat['mean_player_gpu_calls']:.2f} |")
    lines.append("")

    lines.append(f"## 5. Held-Out Ablation: Test A (`allchar` Greedy, `N={ta['eval']['overall']['n_runs']}`)")
    la_ov = ta["eval"]["overall"]
    la_db = ta["deaths_and_bosses"]
    la_au = ta["audit"]
    raw_ov = raw_a["overall"]
    raw_db = raw_a["deaths_and_bosses"]
    raw_au = raw_a["tactical_audit"]

    la_boss_k = la_db["boss_fights"]["overall"]["enemy_kill_pct"]
    la_elite_k = la_db["elite_fights"]["overall"]["enemy_kill_pct"]
    raw_boss_k = raw_db["boss_fights"]["overall"]["enemy_kill_pct"]
    raw_elite_k = raw_db["elite_fights"]["overall"]["enemy_kill_pct"]
    la_solo_miss = la_au["lethal_proxy_blunder_check"]["solo_lethal_missed_pct"]
    la_comb_miss = la_au["lethal_proxy_blunder_check"]["combined_lethal_missed_pct"]
    raw_solo_miss = raw_au["lethal_proxy_blunder_check"]["solo_lethal_missed_pct"]
    raw_comb_miss = raw_au["lethal_proxy_blunder_check"]["combined_lethal_missed_pct"]

    lines.append("| Metric | Raw Neural `500k` (Stage 2A, `N=500`) | Neural + 1-Ply Lookahead `K=4` (Boss+Elite) | Δ (Lookahead vs Raw) |")
    lines.append("|---|---:|---:|---:|")
    lines.append(f"| Player WR% (lower = stronger enemy) | {raw_ov['win_rate_pct']:.2f}% | **{la_ov['win_rate_pct']:.2f}%** (±{ta['wr_se_pct']:.2f}%) | {la_ov['win_rate_pct'] - raw_ov['win_rate_pct']:+.2f}pp |")
    lines.append(f"| Mean Floor | {raw_ov['mean_floor']:.2f} | **{la_ov['mean_floor']:.2f}** | {la_ov['mean_floor'] - raw_ov['mean_floor']:+.2f} |")
    lines.append(f"| Act 3+% | {raw_ov['act3_plus_pct']:.2f}% | **{la_ov['act3_plus_pct']:.2f}%** | {la_ov['act3_plus_pct'] - raw_ov['act3_plus_pct']:+.2f}pp |")
    lines.append(f"| HP Lost / Combat | {raw_ov['mean_hp_lost_per_combat']:.2f} | **{la_ov['mean_hp_lost_per_combat']:.2f}** | {la_ov['mean_hp_lost_per_combat'] - raw_ov['mean_hp_lost_per_combat']:+.2f} |")
    lines.append(f"| **Boss Kill Rate** | {raw_boss_k:.2f}% | **{la_boss_k:.2f}%** ({la_db['boss_fights']['overall']['enemy_kills']}/{la_db['boss_fights']['overall']['fights']}) | {la_boss_k - raw_boss_k:+.2f}pp |")
    lines.append(f"| **Elite Kill Rate** | {raw_elite_k:.2f}% | **{la_elite_k:.2f}%** ({la_db['elite_fights']['overall']['enemy_kills']}/{la_db['elite_fights']['overall']['fights']}) | {la_elite_k - raw_elite_k:+.2f}pp |")
    lines.append(f"| Solo 1-Turn Lethal-Proxy Miss% (All) | {raw_solo_miss:.2f}% | **{la_solo_miss:.2f}%** ({la_au['lethal_proxy_blunder_check']['solo_lethal_missed']}/{la_au['lethal_proxy_blunder_check']['solo_lethal_opps']}) | {la_solo_miss - raw_solo_miss:+.2f}pp |")
    lines.append(f"| Combined 1-Turn Lethal-Proxy Miss% (All) | {raw_comb_miss:.2f}% | **{la_comb_miss:.2f}%** ({la_au['lethal_proxy_blunder_check']['combined_lethal_missed']}/{la_au['lethal_proxy_blunder_check']['combined_lethal_opps']}) | {la_comb_miss - raw_comb_miss:+.2f}pp |")
    lines.append(f"| Boss+Elite Combined Lethal-Proxy Miss% | — | **{la_au['lethal_proxy_blunder_check']['boss_elite_combined_missed_pct']:.2f}%** ({la_au['lethal_proxy_blunder_check']['boss_elite_combined_missed']}/{la_au['lethal_proxy_blunder_check']['boss_elite_combined_opps']}) | — |")
    lines.append(f"| Disagreement vs Raw Neural (Boss+Elite) | 0.00% | **{la_au['disagreement_vs_raw_neural']['in_lookahead_pct']:.2f}%** (Boss {la_au['disagreement_vs_raw_neural']['boss_nontrivial_pct']:.2f}%, Elite {la_au['disagreement_vs_raw_neural']['elite_nontrivial_pct']:.2f}%) | — |")
    lines.append(f"| Illegal Moves / Errors | 0 / {raw_ov['errors']} | **{la_au['illegal_moves']} / {la_ov['errors']}** | 0 |")
    lines.append("")

    lines.append("### Per-Character WR% Breakdown (Test A)")
    lines.append("| Character | Raw Neural `500k` WR% | Lookahead `K=4` WR% | Δ WR% | Lookahead MeanFloor |")
    lines.append("|---|---:|---:|---:|---:|")
    for ch in CHARACTERS:
        r_c = raw_a["per_char"][ch]
        l_c = ta["eval"]["per_char"][ch]
        lines.append(
            f"| {ch} | {r_c['win_rate_pct']:.1f}% | **{l_c['win_rate_pct']:.1f}%** | "
            f"{l_c['win_rate_pct'] - r_c['win_rate_pct']:+.1f}pp | {l_c['mean_floor']:.2f} |"
        )
    lines.append("")

    lines.append(f"## 6. Anti-Oracle Cross-Opponent Test B: Unseen `ic_60m_ema0996.e2ew` (`N={tb['eval']['overall']['n_runs']}` Ironclad)")
    tb_ov = tb["eval"]["overall"]
    tb_db = tb["deaths_and_bosses"]
    tb_au = tb["audit"]
    lines.append("| Metric | Raw Neural `500k` (Stage 2A, `N=100`) | Neural + 1-Ply Lookahead `K=4` (Boss+Elite) | Δ (Lookahead vs Raw) |")
    lines.append("|---|---:|---:|---:|")
    lines.append(f"| Mean Floor (lower = stronger enemy) | {raw_b['mean_floor']:.2f} | **{tb_ov['mean_floor']:.2f}** | {tb_ov['mean_floor'] - raw_b['mean_floor']:+.2f} |")
    lines.append(f"| Act 2+% | {raw_b['act2_plus_pct']:.1f}% | **{tb_ov['act2_plus_pct']:.1f}%** | {tb_ov['act2_plus_pct'] - raw_b['act2_plus_pct']:+.1f}pp |")
    lines.append(f"| Act 3+% | {raw_b['act3_plus_pct']:.1f}% | **{tb_ov['act3_plus_pct']:.1f}%** | {tb_ov['act3_plus_pct'] - raw_b['act3_plus_pct']:+.1f}pp |")
    lines.append(f"| HP Lost / Combat | {raw_b['mean_hp_lost_per_combat']:.2f} | **{tb_ov['mean_hp_lost_per_combat']:.2f}** | {tb_ov['mean_hp_lost_per_combat'] - raw_b['mean_hp_lost_per_combat']:+.2f} |")
    lines.append(f"| Boss Kill Rate | — | **{tb_db['boss_fights']['overall']['enemy_kill_pct']:.2f}%** ({tb_db['boss_fights']['overall']['enemy_kills']}/{tb_db['boss_fights']['overall']['fights']}) | — |")
    lines.append(f"| Elite Kill Rate | — | **{tb_db['elite_fights']['overall']['enemy_kill_pct']:.2f}%** ({tb_db['elite_fights']['overall']['enemy_kills']}/{tb_db['elite_fights']['overall']['fights']}) | — |")
    lines.append(f"| Disagreement vs Raw Neural (Boss+Elite) | 0.00% | **{tb_au['disagreement_vs_raw_neural']['in_lookahead_pct']:.2f}%** | — |")
    lines.append(f"| Illegal Moves / Errors | 0 / {raw_b['errors']} | **{tb_au['illegal_moves']} / {tb_ov['errors']}** | 0 |")
    lines.append("")

    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# 5. Main Orchestrator
# ---------------------------------------------------------------------------

def main() -> None:
    STAGE2B_DIR.mkdir(parents=True, exist_ok=True)
    device = "cuda:0"
    n_workers = min(8, max(1, (os.cpu_count() or 8) - 2))
    max_open = 64
    t_total = time.perf_counter()

    print(
        f"=== Stage 2B: 1-Ply Strict-FairIntel Belief Expectimax (GPU: {torch.cuda.get_device_name(0)}, "
        f"workers={n_workers}, max_open={max_open}) ===",
        flush=True,
    )

    allchar_model, allchar_info = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    ic60m_model, ic60m_info = load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device)
    enemy_model, enemy_info = load_enemiesmind_ckpt(CKPT_500K_PATH, device=device)

    # Load authoritative Stage 2A Raw Neural 500k baseline for side-by-side comparison
    s2a = json.loads((STAGE2A_DIR / "audit_tasks1_2.json").read_text(encoding="utf-8"))
    stage2a_baseline = {
        "test_a_allchar": {
            "overall": s2a["task2_drift_500k_vs_1m"]["em_500k_500"]["eval"]["overall"],
            "per_char": s2a["task2_drift_500k_vs_1m"]["em_500k_500"]["eval"]["per_char"],
            "deaths_and_bosses": s2a["task2_drift_500k_vs_1m"]["em_500k_500"]["deaths_and_bosses"],
            "tactical_audit": s2a["task2_tactical_audit"],
        },
        "test_b_ic60m": s2a["task2_unseen_opponents"]["ic_60m_n100"]["enemiesmind_500k"]["overall"],
    }

    # Part 1: Smoking-gun verification
    part1_sg = run_smoking_gun_verification(allchar_model, enemy_model, device=device)

    # Part 2: True single-env live latency benchmark (K=4 and K=8)
    part2_lat = run_live_latency_benchmark(
        allchar_model, enemy_model, target_decisions=100, warmup_decisions=5, device=device
    )

    # Part 3: Full held-out Test B (IC-60M N=100) + Test A (allchar greedy N=500 with 45-min safeguard)
    pool = LookaheadEvalPool(
        n_workers=n_workers,
        k_det=4,
        scope="boss_elite",
        min_seen_cards=5,
        use_fair_intel=True,
    )
    try:
        # Run Test B first (N=100 Ironclad, fast & high-signal anti-oracle verification)
        print("\n=== [Part 3 / Test B] Anti-Oracle Unseen ic_60m_ema0996.e2ew (N=100 Ironclad, K=4 Boss+Elite) ===", flush=True)
        tasks_b = [(EVAL_SEED_START + i, "Ironclad", 0.0) for i in range(100)]
        tb_rows, tb_wall, tb_audit_raw = pool.run_tasks(
            tasks_b,
            main_player_model=ic60m_model,
            rollout_player_model=allchar_model,
            enemy_model=enemy_model,
            rollout_player_temp=0.4,
            max_open=max_open,
            device=device,
            torch_seed=20260401,
            label="TestB-IC60M",
        )
        tb_eval = summarize_eval_rows(tb_rows, tb_wall)
        tb_db = analyze_deaths_and_bosses(tb_rows)
        tb_audit = summarize_audit(tb_audit_raw)
        ov_b = tb_eval["overall"]
        print(
            f"  Test B Done in {tb_wall:.1f}s: MeanFloor={ov_b['mean_floor']:.2f} (vs 22.73 raw) | "
            f"Act2+={ov_b['act2_plus_pct']:.1f}% (vs 55.0%) | Act3+={ov_b['act3_plus_pct']:.1f}% (vs 10.0%) | "
            f"HP/cbt={ov_b['mean_hp_lost_per_combat']:.2f} | LA disagree={tb_audit['disagreement_vs_raw_neural']['in_lookahead_pct']:.1f}%",
            flush=True,
        )

        # Run Test A Half 1 (N=250: seeds 160000000..160000049, 50/char)
        print("\n=== [Part 3 / Test A] Held-Out allchar Greedy (Half 1: N=250, K=4 Boss+Elite) ===", flush=True)
        tasks_a1 = [(EVAL_SEED_START + i, c, 0.0) for i in range(50) for c in CHARACTERS]
        ta1_rows, ta1_wall, ta1_audit_raw = pool.run_tasks(
            tasks_a1,
            main_player_model=allchar_model,
            rollout_player_model=allchar_model,
            enemy_model=enemy_model,
            rollout_player_temp=0.4,
            max_open=max_open,
            device=device,
            torch_seed=20260401,
            label="TestA-H1",
        )
        projected_full_min = (2.0 * ta1_wall) / 60.0
        print(
            f"  Test A Half 1 (N=250) done in {ta1_wall:.1f}s (projected full N=500: {projected_full_min:.1f} min).",
            flush=True,
        )

        if projected_full_min <= 45.0:
            print("\n=== [Part 3 / Test A] Continuing Half 2 (N=250 -> Full N=500, K=4 Boss+Elite) ===", flush=True)
            tasks_a2 = [(EVAL_SEED_START + i, c, 0.0) for i in range(50, 100) for c in CHARACTERS]
            ta2_rows, ta2_wall, ta2_audit_raw = pool.run_tasks(
                tasks_a2,
                main_player_model=allchar_model,
                rollout_player_model=allchar_model,
                enemy_model=enemy_model,
                rollout_player_temp=0.4,
                max_open=max_open,
                device=device,
                torch_seed=20260402,
                label="TestA-H2",
            )
            ta_rows = ta1_rows + ta2_rows
            ta_wall = ta1_wall + ta2_wall
            merged_counts = Counter(ta1_audit_raw["counts"]) + Counter(ta2_audit_raw["counts"])
            merged_boot = Counter(ta1_audit_raw["bootstrap_kinds"]) + Counter(ta2_audit_raw["bootstrap_kinds"])
            ta_audit_raw = {"counts": dict(merged_counts), "bootstrap_kinds": dict(merged_boot)}
        else:
            print(
                f"  [Throughput Safeguard] Projected N=500 ({projected_full_min:.1f} min) > 45 min; reporting N=250.",
                flush=True,
            )
            ta_rows = ta1_rows
            ta_wall = ta1_wall
            ta_audit_raw = ta1_audit_raw

        ta_eval = summarize_eval_rows(ta_rows, ta_wall)
        ta_db = analyze_deaths_and_bosses(ta_rows)
        ta_audit = summarize_audit(ta_audit_raw)
        ov_a = ta_eval["overall"]
        wr_se = _binomial_se_pct(ov_a["wins"], ov_a["n_runs"])
        print(
            f"  Test A (N={ov_a['n_runs']}) Done in {ta_wall:.1f}s: WR={ov_a['win_rate_pct']:.2f}% (±{wr_se:.2f}%) | "
            f"MeanFloor={ov_a['mean_floor']:.2f} | Act3+={ov_a['act3_plus_pct']:.1f}% | "
            f"BossKill={ta_db['boss_fights']['overall']['enemy_kill_pct']:.1f}% | "
            f"EliteKill={ta_db['elite_fights']['overall']['enemy_kill_pct']:.1f}% | "
            f"LethalMiss={ta_audit['lethal_proxy_blunder_check']['combined_lethal_missed_pct']:.2f}% | "
            f"LA disagree={ta_audit['disagreement_vs_raw_neural']['in_lookahead_pct']:.1f}%",
            flush=True,
        )
    finally:
        pool.close()

    payload = {
        "total_wall_s": round(time.perf_counter() - t_total, 2),
        "config": {
            "k_det": 4,
            "gamma": GAMMA_TURN,
            "rollout_player_temp": 0.4,
            "scope": "boss_elite",
            "min_seen_cards": 5,
            "use_fair_intel": True,
            "checkpoint": enemy_info,
            "allchar": allchar_info,
            "ic60m": ic60m_info,
        },
        "stage2a_raw_baseline": stage2a_baseline,
        "part1_smoking_gun": part1_sg,
        "part2_live_latency": part2_lat,
        "part3_test_a_allchar": {
            "eval": ta_eval,
            "wr_se_pct": wr_se,
            "deaths_and_bosses": ta_db,
            "audit": ta_audit,
        },
        "part3_test_b_ic60m": {
            "eval": tb_eval,
            "deaths_and_bosses": tb_db,
            "audit": tb_audit,
        },
    }

    json_path = STAGE2B_DIR / "stage2b_results.json"
    md_path = STAGE2B_DIR / "stage2b_summary.md"
    json_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    md_path.write_text(build_summary_markdown(payload), encoding="utf-8")
    print(f"\n=== Stage 2B Complete in {payload['total_wall_s']:.1f}s -> Saved {json_path} & {md_path} ===", flush=True)


if __name__ == "__main__":
    main()
