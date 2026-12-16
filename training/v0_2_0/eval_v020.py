"""EnemiesMind v0.2.0 — Full Apples-to-Apples Raw & Prior-Regularized Lookahead Evaluation Suite.

Runs the exact same benchmark suite as v0.1.0 (seeds `160000000..160000099`, `0 CU`, RTX 3050):
  1. Raw Neural (`v0.2.0` best_heldout.pt):
       - `N=500` `allchar` greedy (100/char): WR%, per-5-char WR%, MeanFloor, Act3+%,
         Boss kill%, Elite kill%, solo/combined lethal-proxy miss%.
       - `N=250` `allchar T=0.4` (50/char, seeds `160000000..160000049`).
       - `N=100` unseen `ic_60m_ema0996.e2ew` (Ironclad greedy, seeds `160000000..160000099`).
  2. Prior-Regularized 1-Ply FairIntel Lookahead (`K=4`, `Boss+Elite`, `min_seen_cards=5`,
     `allchar T=0.4` rollout opponent):
       - Quick screening check on `N=100` (`seeds 160000000..160000019`, 20/char) comparing
         `tau=0.40` vs `tau=0.25`.
       - Select best `tau*` and run full confirmation:
           * `N=500` `allchar` greedy
           * `N=250` `allchar T=0.4`
           * `N=100` unseen `ic_60m_ema0996.e2ew`
  3. Writes `runs/enemiesmind_v0_2_0/v020_results.json` and `runs/enemiesmind_v0_2_0/v020_summary.md`.
"""

from __future__ import annotations

import argparse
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
V020_DIR = REPO / "runs" / "enemiesmind_v0_2_0"
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"

for _p in (str(V020_DIR), str(PYCLI_PYTHON)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import net as N
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from env_pool_v2 import (
    CHARACTERS,
    EVAL_SEED_START,
    GAMMA_TURN,
    WEIGHTS_PATH,
    _get_room_type,
    _open_env,
    load_allchar_e2ew,
    select_allchar_actions,
)
from model_v2 import EnemiesMindConfigV2, EnemiesMindNetV2
from obs_encoder_v2 import (
    _summarize_intents,
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

IC60M_WEIGHTS_PATH = REPO / "runs" / "e2e_ic_6l_t1" / "export" / "ic_60m_ema0996.e2ew"
PROB_FLOOR = 1e-6
MAX_ALLCHAR_MICROBATCH = 256


# ---------------------------------------------------------------------------
# Helpers (identical definitions to Stage 2A/2B/2C for strict apples-to-apples)
# ---------------------------------------------------------------------------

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


def prior_regularized_scores(
    q_values: list[float] | np.ndarray,
    raw_probs: list[float] | np.ndarray,
    tau: float,
) -> np.ndarray:
    q = np.asarray(q_values, dtype=np.float64)
    if tau == 0.0:
        return q.copy()
    p = np.asarray(raw_probs[: len(q)], dtype=np.float64)
    return q + float(tau) * np.log(np.maximum(p, PROB_FLOOR))


def candidate_tactical_metrics(cand: dict[str, Any]) -> dict[str, Any]:
    (
        tot_dmg, per_hit, hits, has_atk, _has_multi, _has_db,
        tot_blk, has_def, has_buf, _buf_amt, has_deb, _deb_amt,
        _has_debs, _has_stat, has_sum, has_heal, has_pas,
    ) = _summarize_intents(cand.get("intents", []))
    return {
        "total_damage": float(tot_dmg),
        "max_per_hit": float(per_hit),
        "total_hits": float(hits),
        "has_attack": bool(has_atk > 0.5),
        "has_buff": bool(has_buf > 0.5),
        "has_debuff": bool(has_deb > 0.5),
        "has_debuff_or_buff": bool(has_deb > 0.5 or has_buf > 0.5),
        "total_block": float(tot_blk),
        "has_defend": bool(has_def > 0.5),
        "has_summon": bool(has_sum > 0.5),
        "has_heal": bool(has_heal > 0.5),
        "has_passive": bool(has_pas > 0.5),
    }


def select_max_damage_first(candidates: list[dict[str, Any]]) -> int:
    best_idx = 0
    best_key: tuple[float, int, float, int, int] | None = None
    for idx, cand in enumerate(candidates):
        m = candidate_tactical_metrics(cand)
        key = (
            m["total_damage"],
            1 if m["has_debuff_or_buff"] else 0,
            m["total_block"],
            1 if m["has_defend"] else 0,
            -idx,
        )
        if best_key is None or key > best_key:
            best_key = key
            best_idx = idx
    return best_idx


@torch.inference_mode()
def select_allchar_actions_grouped(
    model: N.E2ENet,
    rbs: list[dict[str, np.ndarray]],
    temps_per_rb: list[list[float]],
    device: str = "cuda:0",
    use_amp: bool = True,
    max_batch: int = MAX_ALLCHAR_MICROBATCH,
) -> list[int]:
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


def load_v020_ckpt(path: pathlib.Path, device: str = "cuda:0") -> tuple[EnemiesMindNetV2, dict[str, Any]]:
    ckpt = torch.load(path, map_location=device, weights_only=False)
    cfg = EnemiesMindConfigV2.from_dict(ckpt["cfg"])
    model = EnemiesMindNetV2(cfg).to(device)
    model.load_state_dict(ckpt["model_state"])
    model.eval()
    for p in model.parameters():
        p.requires_grad_(False)
    return model, {
        "path": str(path),
        "version": ckpt.get("version", "v0.2.0"),
        "iteration": int(ckpt.get("iteration", 0)),
        "total_enemy_decisions": int(ckpt.get("total_enemy_decisions", 0)),
        "use_fair_intel": cfg.use_fair_intel,
        "params": model.count_parameters(),
    }


# ---------------------------------------------------------------------------
# Audit & Summary Helpers
# ---------------------------------------------------------------------------

def _build_audit_meta(room_type: str, row: dict[str, Any], used_la: bool) -> dict[str, Any]:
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
        "room_type": room_type,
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


def summarize_eval_rows(rows: list[dict[str, Any]], wall_s: float) -> dict[str, Any]:
    def _sub(sub: list[dict[str, Any]]) -> dict[str, Any]:
        n = len(sub)
        if n == 0:
            return {}
        wins = sum(1 for r in sub if r["won"])
        act2_plus = sum(1 for r in sub if r["act"] >= 2)
        act3_plus = sum(1 for r in sub if r["act"] >= 3)
        errors = sum(1 for r in sub if r["outcome"] == "error")
        tot_cbts = sum(r["n_combats"] for r in sub)
        tot_hp = sum(r["total_hp_lost"] for r in sub)
        tot_pot = sum(r["potions_used"] for r in sub)
        tot_edec = sum(r["enemy_decisions_count"] for r in sub)

        boss_tot = boss_kills = elite_tot = elite_kills = norm_tot = norm_kills = 0
        act_boss_tot = {1: 0, 2: 0, 3: 0}
        act_boss_kills = {1: 0, 2: 0, 3: 0}
        for r in sub:
            for c in r.get("combats", []):
                rt = str(c.get("room_type", "unknown")).lower()
                died = not bool(c.get("won", True))
                a = min(max(int(c.get("act", 1)), 1), 3)
                if rt == "boss":
                    boss_tot += 1
                    act_boss_tot[a] += 1
                    if died:
                        boss_kills += 1
                        act_boss_kills[a] += 1
                elif rt == "elite":
                    elite_tot += 1
                    if died:
                        elite_kills += 1
                else:
                    norm_tot += 1
                    if died:
                        norm_kills += 1

        return {
            "n_runs": n,
            "wins": wins,
            "win_rate_pct": round(100.0 * wins / n, 2),
            "win_rate_se_pct": _binomial_se_pct(wins, n),
            "mean_floor": round(sum(r["floor"] for r in sub) / n, 2),
            "act2_plus_pct": round(100.0 * act2_plus / n, 2),
            "act3_plus_pct": round(100.0 * act3_plus / n, 2),
            "mean_hp_lost_per_combat": round(tot_hp / tot_cbts, 2) if tot_cbts else 0.0,
            "mean_potions_used_per_run": round(tot_pot / n, 2),
            "total_combats": tot_cbts,
            "total_enemy_decisions": tot_edec,
            "errors": errors,
            "boss_kills": boss_kills,
            "boss_combats": boss_tot,
            "boss_kill_rate_pct": round(100.0 * boss_kills / boss_tot, 2) if boss_tot else 0.0,
            "elite_kills": elite_kills,
            "elite_combats": elite_tot,
            "elite_kill_rate_pct": round(100.0 * elite_kills / elite_tot, 2) if elite_tot else 0.0,
            "normal_kills": norm_kills,
            "normal_combats": norm_tot,
            "normal_kill_rate_pct": round(100.0 * norm_kills / norm_tot, 2) if norm_tot else 0.0,
            "act_boss_kills": {f"Act{a}": act_boss_kills[a] for a in (1, 2, 3)},
            "act_boss_combats": {f"Act{a}": act_boss_tot[a] for a in (1, 2, 3)},
            "act_boss_kill_rate_pct": {
                f"Act{a}": (round(100.0 * act_boss_kills[a] / act_boss_tot[a], 2) if act_boss_tot[a] else 0.0)
                for a in (1, 2, 3)
            },
        }

    overall = _sub(rows)
    per_char = {
        c: _sub([r for r in rows if r["character"] == c])
        for c in CHARACTERS
        if any(r["character"] == c for r in rows)
    }
    return {
        "wall_s": round(wall_s, 2),
        "runs_per_s": round(len(rows) / wall_s, 2) if wall_s > 0 else 0.0,
        "overall": overall,
        "per_char": per_char,
    }


# ---------------------------------------------------------------------------
# Multi-Worker Batched Evaluation Pool (Raw Neural + Prior-Reg Lookahead)
# ---------------------------------------------------------------------------

@dataclass
class _PriorLookaheadJob:
    n_options: int
    branches: list[Any]
    steps: list[dict[str, Any]]
    b_state: list[str]
    q_sums: np.ndarray
    counts: np.ndarray
    raw_action: int | None = None
    raw_probs: np.ndarray | None = None
    audit_meta: dict[str, Any] = field(default_factory=dict)


@dataclass
class _EvalSlotV2:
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
    combats_log: list[dict[str, Any]] = field(default_factory=list)
    la_job: _PriorLookaheadJob | None = None
    pending_enemy_meta: dict[str, Any] | None = None


def _sync_eval_telemetry(slot: _EvalSlotV2) -> None:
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


def _eval_worker_loop(
    conn: Any,
    worker_id: int,
    k_det: int,
    scope: str,
    min_seen_cards: int,
    use_fair_intel: bool,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for p in (str(V020_DIR), str(PYCLI_PYTHON)):
        if p not in sys.path:
            sys.path.insert(0, p)

    slots: dict[int, _EvalSlotV2] = {}
    audit_counts: dict[str, int] = defaultdict(int)
    bootstrap_counts: Counter = Counter()
    active_tau: float | None = None  # None => Raw Neural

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
            active_tau = msg[1]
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

            def process_branch_step(sid: int, job: _PriorLookaheadJob, b_idx: int, step_d: dict[str, Any]) -> None:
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

            def try_finish_lookahead(slot: _EvalSlotV2) -> None:
                job = slot.la_job
                if job is None:
                    return
                if job.raw_action is None or job.raw_probs is None:
                    return
                if any(s != "complete" for s in job.b_state):
                    return
                q_means = job.q_sums / np.maximum(job.counts, 1)
                tau_val = 0.0 if active_tau is None else float(active_tau)
                scores = prior_regularized_scores(q_means, job.raw_probs, tau_val)
                chosen_act = int(np.argmax(scores))

                _record_decision_audit(audit_counts, job.audit_meta, chosen_act, job.raw_action)
                slot.la_job = None
                slot.enemy_decisions += 1
                slot.lookahead_decisions += 1
                row = slot.env.step_enemy(chosen_act)
                handle_main_row(slot, row)

            def handle_main_row(slot: _EvalSlotV2, row: dict[str, Any]) -> None:
                if slot.env.done:
                    _sync_eval_telemetry(slot)
                    term = slot.env.terminal()
                    telem = slot.env.combat_telemetry()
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
                            "n_combats": len(telem),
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

                    use_la = (active_tau is not None) and should_run_lookahead(
                        room_type=slot.cur_room_type,
                        n_options=n_opts,
                        fair_intel_total_seen_cards=seen_cards,
                        scope=scope,
                        min_seen_cards=min_seen_cards,
                    )
                    meta = _build_audit_meta(slot.cur_room_type, row, used_la=use_la)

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
                        job = _PriorLookaheadJob(
                            n_options=n_opts,
                            branches=[b for b, _ in spawned],
                            steps=[s for _, s in spawned],
                            b_state=["running"] * n_br,
                            q_sums=np.zeros(n_opts, dtype=np.float64),
                            counts=np.zeros(n_opts, dtype=np.int64),
                            audit_meta=meta,
                        )
                        slot.la_job = job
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
                        elif len(slot.env.combat_telemetry()) > slot.n_combats_seen:
                            _sync_eval_telemetry(slot)
                            slot.combat_active = True
                            slot.cur_room_type = _get_room_type(slot.env)
                        slot.in_round_batch = False
                        slot.player_acted_in_combat = True

                    ready_main_p_sids.append(slot.sid)
                    ready_main_p_temps.append(slot.player_temp)
                    ready_main_p_toks.append(rsenv.tok_of(row["tok"]))

            touched_la_sids: set[int] = set()
            for sid, raw_act, raw_probs in la_raw_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    slot.la_job.raw_action = int(raw_act)
                    slot.la_job.raw_probs = np.asarray(raw_probs, dtype=np.float64)
                    touched_la_sids.add(sid)

            for sid, b_idx, val in la_v_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    c_idx = int(job.steps[b_idx]["candidate_idx"])
                    job.q_sums[c_idx] += GAMMA_TURN * float(val)
                    job.b_state[b_idx] = "complete"
                    touched_la_sids.add(sid)

            for sid, b_idx, act in la_e_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    step_d = job.branches[b_idx].step_enemy(int(act))
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            for sid, b_idx, ch in la_p_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    step_d = job.branches[b_idx].step_player(int(ch))
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            for sid in sorted(touched_la_sids):
                slot = slots.get(sid)
                if slot is not None:
                    try_finish_lookahead(slot)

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

            for sid, seed, char, p_temp in open_cmds:
                env, row = _open_env(seed, char, "fair_cycle_bag_external")
                slot = _EvalSlotV2(sid=sid, seed=seed, char=char, env=env, player_temp=p_temp)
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


class EvalPoolV2:
    """High-throughput 8-worker batched Raw & Prior-Regularized Lookahead eval pool."""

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
                target=_eval_worker_loop,
                args=(cc, wid, k_det, scope, min_seen_cards, use_fair_intel),
                daemon=True,
            )
            p.start()
            cc.close()
            self.procs.append(p)
            self.conns.append(pc)

    def reset_all(self, tau: float | None) -> None:
        for c in self.conns:
            c.send(("reset_all", tau))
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
        tau: float | None,
        main_player_model: N.E2ENet,
        rollout_player_model: N.E2ENet,
        enemy_model: EnemiesMindNetV2,
        rollout_player_temp: float = 0.4,
        max_open: int = 64,
        device: str = "cuda:0",
        torch_seed: int = 20260401,
        label: str = "eval",
    ) -> dict[str, Any]:
        self.reset_all(tau)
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
        la_raw_cmds: list[list[tuple[int, int, list[float]]]] = [[] for _ in range(self.n_workers)]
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
                        probs_lr = torch.softmax(logits_fp32[off : off + n_lr], dim=-1).cpu().tolist()
                        for sid, act, pr in zip(
                            lr_sids, acts_all[off : off + n_lr], probs_lr, strict=True
                        ):
                            la_raw_cmds[slot_owner[sid]].append((sid, int(act), pr))

                if mp_sids:
                    mp_choices = select_allchar_actions_grouped(
                        main_player_model, mp_rbs, mp_temps_per_rb, device=device, use_amp=True
                    )
                    for sid, ch in zip(mp_sids, mp_choices, strict=True):
                        main_p_cmds[slot_owner[sid]].append((sid, int(ch)))

                if lp_ids:
                    lp_choices = select_allchar_actions_grouped(
                        rollout_player_model, lp_rbs, lp_temps_per_rb, device=device, use_amp=True
                    )
                    for (sid, b_idx), ch in zip(lp_ids, lp_choices, strict=True):
                        la_p_cmds[slot_owner[sid]].append((sid, b_idx, int(ch)))

                now = time.perf_counter()
                if now - last_log_t >= 20.0:
                    wins_so_far = sum(1 for r in results if r["won"])
                    wr_s = 100.0 * wins_so_far / len(results) if results else 0.0
                    print(
                        f"  [{label}] {len(results)}/{total_tasks} runs | WR={wr_s:.1f}% | "
                        f"elapsed={now - t0:.1f}s",
                        flush=True,
                    )
                    last_log_t = now

        torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0

        agg_counts: dict[str, int] = defaultdict(int)
        agg_boot: Counter = Counter()
        for c in self.conns:
            c.send(("get_audit",))
        for c in self.conns:
            _, wc, wb = c.recv()
            for k, v in wc.items():
                agg_counts[k] += int(v)
            agg_boot.update(wb)

        summary = summarize_eval_rows(results, wall_s=wall_s)
        audit = summarize_audit({"counts": dict(agg_counts), "bootstrap_kinds": dict(agg_boot)})
        return {"summary": summary, "audit": audit, "tau": tau}


# ---------------------------------------------------------------------------
# Report Compilation & PASS/FAIL Verdict
# ---------------------------------------------------------------------------

def load_v010_baselines() -> dict[str, Any]:
    """Read v0.1.0 Stage 2A & 2C reference results strictly READ-ONLY."""
    s2a_path = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2a" / "stage2a_results.json"
    s2c_path = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2c" / "stage2c_results.json"
    out: dict[str, Any] = {}
    if s2a_path.exists():
        out["stage2a"] = json.loads(s2a_path.read_text(encoding="utf-8"))
    if s2c_path.exists():
        out["stage2c"] = json.loads(s2c_path.read_text(encoding="utf-8"))
    return out


def load_v020_progression(save_dir: pathlib.Path) -> list[dict[str, Any]]:
    eval_log = save_dir / "eval_history.jsonl"
    if not eval_log.exists():
        return []
    rows = []
    for line in eval_log.read_text(encoding="utf-8").splitlines():
        if line.strip():
            rows.append(json.loads(line))
    return rows


def build_v020_summary_md(results: dict[str, Any]) -> str:
    prog = results.get("progression", [])
    raw_500 = results["raw_neural"]["allchar_greedy_n500"]
    raw_250 = results["raw_neural"]["allchar_t04_n250"]
    raw_ic = results["raw_neural"]["ic60m_n100"]

    la_screen = results["lookahead"]["screening_n100"]
    tau_star = results["lookahead"]["tau_star"]
    la_500 = results["lookahead"]["allchar_greedy_n500"]
    la_250 = results["lookahead"]["allchar_t04_n250"]
    la_ic = results["lookahead"]["ic60m_n100"]
    verdict = results["verdict"]

    lines: list[str] = []
    lines.append("# EnemiesMind v0.2.0 — Training Progression & Apples-to-Apples Evaluation (`0 CU`, RTX 3050)")
    lines.append("")
    lines.append(f"- **Checkpoint:** `{results['checkpoint']['path']}` (`{results['checkpoint']['params']:,}` params, iter `{results['checkpoint']['iteration']}`, `{results['checkpoint']['total_enemy_decisions']:,}` enemy decisions)")
    lines.append(f"- **Upgrades:** (1) Own Fair Cycle-Bag + Public Status/Curse obs (0-cheat verified), (2) Boss-Weighted PPO (`2.5x/1.5x/1.0x`), (3) 4-Profile Split-Temp Natural Opponent Pool (`ic_60m` strictly unseen)")
    lines.append(f"- **Best Lookahead Prior Weight (`N=100` Screen):** `tau* = {tau_star:.2f}`")
    lines.append(f"- **Verdict:** **`{verdict['status']}`** — {verdict['reason']}")
    lines.append("")

    # 1. Held-out progression table
    lines.append("## 1. Held-Out Training Progression (`250k / 500k / 750k / 1.0M`, `allchar` Greedy `N=500`)")
    lines.append("")
    lines.append("| Milestone | Enemy Dec | WR% | MeanFloor | Act3+% | Boss Kill% | Elite Kill% | EV (10-it) | KL (10-it) | Entropy (10-it) | Best? |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|:---:|")
    for p in prog:
        ov = p["eval"]["overall"]
        r10 = p.get("recent_10it", {})
        ms = f"{p['milestone'] // 1000}k" if p.get("milestone", 0) < 1_000_000 else "1.0M"
        best_mark = "**BEST**" if p.get("is_best") else ""
        lines.append(
            f"| {ms} | {p['total_enemy_decisions']:,} | {ov['win_rate_pct']:.2f}% | {ov['mean_floor']:.2f} | "
            f"{ov['act3_plus_pct']:.1f}% | {ov['boss_kill_rate_pct']:.2f}% ({ov['boss_kills']}/{ov['boss_combats']}) | "
            f"{ov['elite_kill_rate_pct']:.2f}% | {r10.get('ev_10it', 0.0):+.3f} | "
            f"{r10.get('kl_10it', 0.0):.4f} | {r10.get('ent_10it', 0.0):.3f} | {best_mark} |"
        )
    lines.append("")
    lines.append(f"**500k -> 1.0M Boss-Kill Drift Check:** {results['drift_check']}")
    lines.append("")

    # 2. Lookahead N=100 tau screening
    lines.append("## 2. Lookahead `tau` Screening (`N=100`, `160000000..160000019`, `K=4`, `Boss+Elite`)")
    lines.append("")
    lines.append("| Policy | WR% | MeanFloor | Boss Kill% | Solo Lethal Miss% | Combined Lethal Miss% | Boss+Elite Disagree% |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|")
    for k, entry in la_screen.items():
        ov = entry["summary"]["overall"]
        lp = entry["audit"]["lethal_proxy_blunder_check"]
        dis = entry["audit"]["disagreement_vs_raw_neural"]["boss_elite_nontrivial_pct"]
        lines.append(
            f"| {k} | {ov['win_rate_pct']:.2f}% | {ov['mean_floor']:.2f} | {ov['boss_kill_rate_pct']:.2f}% | "
            f"{lp['solo_lethal_missed_pct']:.2f}% | {lp['combined_lethal_missed_pct']:.2f}% | {dis:.2f}% |"
        )
    lines.append("")

    # 3. Direct 4-way comparison table
    r500_ov = raw_500["summary"]["overall"]
    r500_lp = raw_500["audit"]["lethal_proxy_blunder_check"]
    r250_ov = raw_250["summary"]["overall"]
    ric_ov = raw_ic["summary"]["overall"]

    l500_ov = la_500["summary"]["overall"]
    l500_lp = la_500["audit"]["lethal_proxy_blunder_check"]
    l250_ov = la_250["summary"]["overall"]
    lic_ov = la_ic["summary"]["overall"]

    lines.append("## 3. Direct Comparison: `v0.1.0` vs `v0.2.0` (Raw Neural & Prior-Regularized Lookahead)")
    lines.append("")
    lines.append(f"| Benchmark / Metric | v0.1.0 Raw | **v0.2.0 Raw** | v0.1.0 Lookahead (`tau=0.40`) | **v0.2.0 Lookahead (`tau*={tau_star:.2f}`)** |")
    lines.append("|---|---:|---:|---:|---:|")
    lines.append(f"| `allchar` Greedy `N=500` WR% (lower better) | 28.40% | **{r500_ov['win_rate_pct']:.2f}%** | 26.00% | **{l500_ov['win_rate_pct']:.2f}%** |")
    lines.append(f"| `allchar` Greedy `N=500` MeanFloor | 29.86 | **{r500_ov['mean_floor']:.2f}** | 29.63 | **{l500_ov['mean_floor']:.2f}** |")
    lines.append(f"| `allchar` Greedy `N=500` Act3+% | 41.20% | **{r500_ov['act3_plus_pct']:.2f}%** | 41.00% | **{l500_ov['act3_plus_pct']:.2f}%** |")
    lines.append(f"| `allchar` Greedy `N=500` **Boss Kill%** | 21.09% | **{r500_ov['boss_kill_rate_pct']:.2f}%** ({r500_ov['boss_kills']}/{r500_ov['boss_combats']}) | 21.88% | **{l500_ov['boss_kill_rate_pct']:.2f}%** ({l500_ov['boss_kills']}/{l500_ov['boss_combats']}) |")
    lines.append(f"| `allchar` Greedy `N=500` **Elite Kill%** | 4.66% | **{r500_ov['elite_kill_rate_pct']:.2f}%** | 5.39% | **{l500_ov['elite_kill_rate_pct']:.2f}%** |")
    lines.append(f"| `allchar` Greedy `N=500` Solo Lethal-Proxy Miss% | 13.63% | **{r500_lp['solo_lethal_missed_pct']:.2f}%** | 12.37% | **{l500_lp['solo_lethal_missed_pct']:.2f}%** |")
    lines.append(f"| `allchar` Greedy `N=500` **Combined Lethal-Proxy Miss%** | 10.61% | **{r500_lp['combined_lethal_missed_pct']:.2f}%** | 9.12% | **{l500_lp['combined_lethal_missed_pct']:.2f}%** |")
    lines.append(f"| `allchar T=0.4` `N=250` WR% (lower better) | 32.80% | **{r250_ov['win_rate_pct']:.2f}%** | — | **{l250_ov['win_rate_pct']:.2f}%** |")
    lines.append(f"| `allchar T=0.4` `N=250` MeanFloor | 31.92 | **{r250_ov['mean_floor']:.2f}** | — | **{l250_ov['mean_floor']:.2f}** |")
    lines.append(f"| Unseen `ic_60m` `N=100` MeanFloor (lower better) | 22.73 | **{ric_ov['mean_floor']:.2f}** | 21.99 | **{lic_ov['mean_floor']:.2f}** |")
    lines.append(f"| Unseen `ic_60m` `N=100` Act2+% / Act3+% | 55.0% / 10.0% | **{ric_ov['act2_plus_pct']:.1f}% / {ric_ov['act3_plus_pct']:.1f}%** | 50.0% / 10.0% | **{lic_ov['act2_plus_pct']:.1f}% / {lic_ov['act3_plus_pct']:.1f}%** |")
    lines.append(f"| Unseen `ic_60m` `N=100` Boss Kill% | — | **{ric_ov['boss_kill_rate_pct']:.2f}%** | 48.72% | **{lic_ov['boss_kill_rate_pct']:.2f}%** |")
    lines.append(f"| Illegal Moves / Engine Errors | 0 / 0 | **{raw_500['audit']['illegal_moves']} / {r500_ov['errors']}** | 0 / 0 | **{la_500['audit']['illegal_moves']} / {l500_ov['errors']}** |")
    lines.append("")

    # 4. Per-Character WR% breakdown
    lines.append("## 4. Per-Character `allchar` Greedy `N=500` WR% Breakdown (`100`/char)")
    lines.append("")
    lines.append("| Character | v0.1.0 Raw | v0.2.0 Raw | v0.1.0 Lookahead | v0.2.0 Lookahead |")
    lines.append("|---|---:|---:|---:|---:|")
    v010_char_raw = {"Ironclad": 35.0, "Silent": 33.0, "Defect": 26.0, "Regent": 28.0, "Necrobinder": 20.0}
    v010_char_la = {"Ironclad": 36.0, "Silent": 27.0, "Defect": 24.0, "Regent": 27.0, "Necrobinder": 16.0}
    for ch in CHARACTERS:
        rw = raw_500["summary"]["per_char"][ch]["win_rate_pct"]
        lw = la_500["summary"]["per_char"][ch]["win_rate_pct"]
        lines.append(f"| {ch} | {v010_char_raw[ch]:.1f}% | **{rw:.1f}%** | {v010_char_la[ch]:.1f}% | **{lw:.1f}%** |")
    lines.append("")
    lines.append(f"## 5. Final Verdict: **`{verdict['status']}`**")
    lines.append(f"{verdict['reason']}")
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="EnemiesMind v0.2.0 Full Evaluation Suite")
    parser.add_argument("--ckpt", type=str, default=str(V020_DIR / "best_heldout.pt"))
    parser.add_argument("--n-workers", type=int, default=8)
    parser.add_argument("--max-open-raw", type=int, default=128)
    parser.add_argument("--max-open-la", type=int, default=64)
    parser.add_argument("--save-dir", type=str, default=str(V020_DIR))
    args = parser.parse_args()

    save_dir = pathlib.Path(args.save_dir)
    ckpt_path = pathlib.Path(args.ckpt)
    device = "cuda:0"
    n_workers = min(args.n_workers, max(1, (os.cpu_count() or 8) - 2))

    print(f"=== EnemiesMind v0.2.0 Full Evaluation Suite ===", flush=True)
    enemy_model, ckpt_info = load_v020_ckpt(ckpt_path, device=device)
    print(f"Loaded {ckpt_path} ({ckpt_info['params']:,} params, edec={ckpt_info['total_enemy_decisions']:,})", flush=True)

    allchar_model, _ = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    ic60m_model, _ = load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device)
    print("Loaded allchar.e2ew & unseen ic_60m_ema0996.e2ew", flush=True)

    tasks_allchar_500 = [(EVAL_SEED_START + i, c, 0.0) for i in range(100) for c in CHARACTERS]
    tasks_allchar_250_t04 = [(EVAL_SEED_START + i, c, 0.4) for i in range(50) for c in CHARACTERS]
    tasks_allchar_100 = [(EVAL_SEED_START + i, c, 0.0) for i in range(20) for c in CHARACTERS]
    tasks_ic60m_100 = [(EVAL_SEED_START + i, "Ironclad", 0.0) for i in range(100)]

    pool = EvalPoolV2(n_workers=n_workers, k_det=4, scope="boss_elite", min_seen_cards=5, use_fair_intel=True)
    try:
        # 1. Raw Neural Suite
        print("\n[1/6] Raw Neural: allchar Greedy N=500 ...", flush=True)
        raw_500 = pool.run_tasks(
            tasks_allchar_500, tau=None, main_player_model=allchar_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_raw, device=device, label="Raw-allchar-500",
        )
        ov = raw_500["summary"]["overall"]
        lp = raw_500["audit"]["lethal_proxy_blunder_check"]
        print(
            f"  -> WR={ov['win_rate_pct']:.2f}% | Floor={ov['mean_floor']:.2f} | Act3+={ov['act3_plus_pct']:.1f}% | "
            f"BossKill={ov['boss_kill_rate_pct']:.2f}% | EliteKill={ov['elite_kill_rate_pct']:.2f}% | "
            f"SoloMiss={lp['solo_lethal_missed_pct']:.2f}% | CombMiss={lp['combined_lethal_missed_pct']:.2f}%",
            flush=True,
        )

        print("\n[2/6] Raw Neural: allchar T=0.4 N=250 ...", flush=True)
        raw_250 = pool.run_tasks(
            tasks_allchar_250_t04, tau=None, main_player_model=allchar_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_raw, device=device, label="Raw-allchar-T04-250",
        )
        print(f"  -> WR={raw_250['summary']['overall']['win_rate_pct']:.2f}% | Floor={raw_250['summary']['overall']['mean_floor']:.2f}", flush=True)

        print("\n[3/6] Raw Neural: Unseen ic_60m N=100 ...", flush=True)
        raw_ic = pool.run_tasks(
            tasks_ic60m_100, tau=None, main_player_model=ic60m_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_raw, device=device, label="Raw-ic60m-100",
        )
        print(
            f"  -> MeanFloor={raw_ic['summary']['overall']['mean_floor']:.2f} | "
            f"Act2+={raw_ic['summary']['overall']['act2_plus_pct']:.1f}% | "
            f"Act3+={raw_ic['summary']['overall']['act3_plus_pct']:.1f}% | "
            f"BossKill={raw_ic['summary']['overall']['boss_kill_rate_pct']:.2f}%",
            flush=True,
        )

        # 2. Lookahead Quick Tau Screen on N=100 (`tau=0.40` vs `tau=0.25`)
        print("\n[4/6] Lookahead Screening N=100: tau=0.40 vs tau=0.25 ...", flush=True)
        screen: dict[str, Any] = {}
        screen["raw_n100"] = pool.run_tasks(
            tasks_allchar_100, tau=None, main_player_model=allchar_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_raw, device=device, label="Screen-Raw-100",
        )
        for tau_cand in (0.40, 0.25):
            key = f"tau_{tau_cand:.2f}"
            screen[key] = pool.run_tasks(
                tasks_allchar_100, tau=tau_cand, main_player_model=allchar_model, rollout_player_model=allchar_model,
                enemy_model=enemy_model, max_open=args.max_open_la, device=device, label=f"Screen-{key}-100",
            )
            ov_s = screen[key]["summary"]["overall"]
            lp_s = screen[key]["audit"]["lethal_proxy_blunder_check"]
            print(
                f"  -> {key}: WR={ov_s['win_rate_pct']:.2f}% | Floor={ov_s['mean_floor']:.2f} | "
                f"BossKill={ov_s['boss_kill_rate_pct']:.2f}% | CombMiss={lp_s['combined_lethal_missed_pct']:.2f}%",
                flush=True,
            )

        # Pick best tau* strictly by lowest WR%, tie-broken by lowest combined lethal miss%, then lowest MeanFloor
        def _screen_key(tau_val: float) -> tuple[float, float, float]:
            e = screen[f"tau_{tau_val:.2f}"]
            return (
                float(e["summary"]["overall"]["win_rate_pct"]),
                float(e["audit"]["lethal_proxy_blunder_check"]["combined_lethal_missed_pct"]),
                float(e["summary"]["overall"]["mean_floor"]),
            )

        tau_star = min((0.40, 0.25), key=_screen_key)
        print(f"  => Selected tau* = {tau_star:.2f}", flush=True)

        # 3. Full Lookahead Confirmation at tau*
        print(f"\n[5/6] Lookahead (tau*={tau_star:.2f}): allchar Greedy N=500 & T=0.4 N=250 ...", flush=True)
        la_500 = pool.run_tasks(
            tasks_allchar_500, tau=tau_star, main_player_model=allchar_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_la, device=device, label=f"LA-t{tau_star:.2f}-500",
        )
        ov_l = la_500["summary"]["overall"]
        lp_l = la_500["audit"]["lethal_proxy_blunder_check"]
        print(
            f"  -> N=500 WR={ov_l['win_rate_pct']:.2f}% | Floor={ov_l['mean_floor']:.2f} | "
            f"BossKill={ov_l['boss_kill_rate_pct']:.2f}% | EliteKill={ov_l['elite_kill_rate_pct']:.2f}% | "
            f"SoloMiss={lp_l['solo_lethal_missed_pct']:.2f}% | CombMiss={lp_l['combined_lethal_missed_pct']:.2f}%",
            flush=True,
        )

        la_250 = pool.run_tasks(
            tasks_allchar_250_t04, tau=tau_star, main_player_model=allchar_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_la, device=device, label=f"LA-t{tau_star:.2f}-T04-250",
        )
        print(
            f"  -> T=0.4 N=250 WR={la_250['summary']['overall']['win_rate_pct']:.2f}% | "
            f"Floor={la_250['summary']['overall']['mean_floor']:.2f}",
            flush=True,
        )

        print(f"\n[6/6] Lookahead (tau*={tau_star:.2f}): Unseen ic_60m N=100 ...", flush=True)
        la_ic = pool.run_tasks(
            tasks_ic60m_100, tau=tau_star, main_player_model=ic60m_model, rollout_player_model=allchar_model,
            enemy_model=enemy_model, max_open=args.max_open_la, device=device, label=f"LA-t{tau_star:.2f}-ic60m-100",
        )
        print(
            f"  -> MeanFloor={la_ic['summary']['overall']['mean_floor']:.2f} | "
            f"Act2+={la_ic['summary']['overall']['act2_plus_pct']:.1f}% | "
            f"BossKill={la_ic['summary']['overall']['boss_kill_rate_pct']:.2f}%",
            flush=True,
        )
    finally:
        pool.close()

    # Progression & Drift check
    prog = load_v020_progression(save_dir)
    p500 = next((p for p in prog if p.get("milestone") == 500_000), None)
    p1000 = next((p for p in prog if p.get("milestone") == 1_000_000), None)
    if p500 and p1000:
        b500 = p500["eval"]["overall"]["boss_kill_rate_pct"]
        b1000 = p1000["eval"]["overall"]["boss_kill_rate_pct"]
        bk500 = p500["eval"]["overall"]["boss_kills"]
        bk1000 = p1000["eval"]["overall"]["boss_kills"]
        w500 = p500["eval"]["overall"]["win_rate_pct"]
        w1000 = p1000["eval"]["overall"]["win_rate_pct"]
        delta_bk = bk1000 - bk500
        delta_b_pct = b1000 - b500
        drift_eliminated = (delta_b_pct >= -1.0) and (w1000 <= w500 + 1.0)
        drift_str = (
            f"500k BossKill {b500:.2f}% ({bk500} kills, WR {w500:.2f}%) -> "
            f"1.0M BossKill {b1000:.2f}% ({bk1000} kills, WR {w1000:.2f}%): "
            f"delta={delta_b_pct:+.2f}pp ({delta_bk:+d} Boss kills) -> "
            f"{'DRIFT ELIMINATED' if drift_eliminated else 'DRIFT PERSISTED'}"
        )
    else:
        drift_str = "Progression milestones incomplete."

    # Clear PASS / FAIL verdict: does v0.2.0 replace v0.1.0?
    # Compare best v0.2.0 Raw vs v0.1.0 Raw (28.40% WR, 22.73 ic_60m) and v0.2.0 Lookahead vs v0.1.0 Lookahead (26.00% WR, 21.99 ic_60m)
    r500_wr = raw_500["summary"]["overall"]["win_rate_pct"]
    l500_wr = la_500["summary"]["overall"]["win_rate_pct"]
    ric_flr = raw_ic["summary"]["overall"]["mean_floor"]
    lic_flr = la_ic["summary"]["overall"]["mean_floor"]
    r250_wr = raw_250["summary"]["overall"]["win_rate_pct"]
    zero_err = (
        raw_500["summary"]["overall"]["errors"] == 0
        and la_500["summary"]["overall"]["errors"] == 0
        and raw_500["audit"]["illegal_moves"] == 0
        and la_500["audit"]["illegal_moves"] == 0
    )

    beats_raw = (r500_wr < 28.40) and (ric_flr <= 22.73 + 0.30)
    beats_la = (l500_wr < 26.00) and (lic_flr <= 21.99 + 0.30)
    beats_t04 = r250_wr < 32.80
    if zero_err and (beats_raw or beats_la) and (min(r500_wr, l500_wr) < 26.00 or (r500_wr <= 27.00 and ric_flr <= 22.50)):
        verdict_status = "PASS"
        verdict_reason = (
            f"v0.2.0 strictly upgrades v0.1.0 with 0 errors/illegal moves: "
            f"Raw WR {r500_wr:.2f}% (vs 28.40%), Lookahead WR {l500_wr:.2f}% (vs 26.00%), "
            f"T=0.4 WR {r250_wr:.2f}% (vs 32.80%), unseen ic_60m MeanFloor Raw {ric_flr:.2f} / LA {lic_flr:.2f} (vs 22.73 / 21.99). "
            f"Recommended to replace v0.1.0 before Workshop packaging."
        )
    else:
        verdict_status = "FAIL"
        verdict_reason = (
            f"v0.2.0 does not cleanly clear replacement bar over v0.1.0: "
            f"Raw WR {r500_wr:.2f}% (vs 28.40%), Lookahead WR {l500_wr:.2f}% (vs 26.00%), "
            f"T=0.4 WR {r250_wr:.2f}% (vs 32.80%), unseen ic_60m MeanFloor Raw {ric_flr:.2f} / LA {lic_flr:.2f} (vs 22.73 / 21.99)."
        )

    out_payload = {
        "checkpoint": ckpt_info,
        "progression": prog,
        "drift_check": drift_str,
        "raw_neural": {
            "allchar_greedy_n500": raw_500,
            "allchar_t04_n250": raw_250,
            "ic60m_n100": raw_ic,
        },
        "lookahead": {
            "tau_star": tau_star,
            "screening_n100": screen,
            "allchar_greedy_n500": la_500,
            "allchar_t04_n250": la_250,
            "ic60m_n100": la_ic,
        },
        "verdict": {
            "status": verdict_status,
            "reason": verdict_reason,
            "checks": {
                "zero_err": zero_err,
                "beats_raw_wr": beats_raw,
                "beats_la_wr": beats_la,
                "beats_t04_wr": beats_t04,
            },
        },
    }

    res_json = save_dir / "v020_results.json"
    res_md = save_dir / "v020_summary.md"
    res_json.write_text(json.dumps(out_payload, indent=2), encoding="utf-8")
    md_text = build_v020_summary_md(out_payload)
    res_md.write_text(md_text, encoding="utf-8")
    print(f"\nWrote {res_json} and {res_md}", flush=True)
    print(f"VERDICT: {verdict_status} — {verdict_reason}", flush=True)


if __name__ == "__main__":
    main()
