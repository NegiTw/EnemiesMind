"""Held-Out A10 Benchmark for EnemiesMind v0.2.0 (Unified Normal + 1x Elite/Run Trump Card).

Evaluates 4 arms on held-out seeds `160_000_000..` across `allchar.e2ew` (all 5 characters)
and `ic_60m_ema0996.e2ew` (Ironclad, if present):
  1. `vanilla`: Vanilla STS2 enemy AI, no ambush
  2. `raw_v0_1_0`: Frozen `stage1c/best_heldout.pt` (EnemiesMindNet, FairIntel ON), no ambush
  3. `normal_ambush_v0_2_0`: Raw + Normal Ambush v0.2.0 (Hardcore 3/Act)
  4. `unified_v0_2_0`: Raw + Unified Normal (3/Act) + `1x Elite Ambush / Run` Trump Card v0.2.0

Exact `1x Elite Ambush / Run` Trump Card rule:
  - Max 1 Elite Ambush per entire run (`elite_ambush_used_this_run`).
  - Strict `FairIntel >= 10C` gate + Act-scaled Elite thresholds (Act 1: 0.22, Act 2: 0.14, Act 3: 0.08).
  - Zero duplicate Elites; only un-fought Elites from the same Act.
  - Once used in an Act, any remaining Normal Ambush quota for that SAME Act is immediately
    consumed/forfeited (`ambushes_this_act = max_quota`), then the next Act resets cleanly (no cross-act debt).

Saves `eval_ambush_v0_2_0_results.json` and `eval_ambush_v0_2_0_summary.md` under
`runs/enemiesmind_v0_2_0/ambush/`.
"""

from __future__ import annotations

import argparse
import json
import multiprocessing as mp
import os
import pathlib
import sys
import time
from collections import Counter
from dataclasses import dataclass, field
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
AMBUSH_V2_DIR = REPO / "runs" / "enemiesmind_v0_2_0" / "ambush"

for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_V2_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from ambush_common_v0_2_0 import (
    COOLDOWN_NORMAL_COMBATS,
    ELITE_FAIR_INTEL_MIN_CARDS,
    FAIR_INTEL_MIN_CARDS,
    QUOTA_BY_TIER,
    ROOM_KIND_ELITE,
    ROOM_KIND_NORMAL,
    decide_elite_ambush_v2,
    decide_normal_ambush_v2,
    extract_ambush_state_from_rm_v2,
    load_ambush_emw_v2,
)
from collect_matchups_v0_2_0 import (
    CKPT_BEST_PATH,
    IC60M_WEIGHTS_PATH,
    MAIN_CAPS,
    _destination_node,
    load_enemiesmind_best,
)
from env_pool import (
    CHARACTERS,
    CombatRewardTracker,
    EVAL_SEED_START,
    WEIGHTS_PATH,
    load_allchar_e2ew,
    select_allchar_actions,
)
from obs_encoder import (
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)


@dataclass
class _EvalSlot:
    sid: int
    seed: int
    char: str
    rm: Any
    driver: Any
    mode: str = "ooc"
    pending_peek: Any = None
    cbt_env: Any = None
    init_n_combats: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)
    ooc_steps: int = 0
    player_decisions: int = 0
    enemy_decisions: int = 0

    # Per-Act Normal ambush tracking
    last_seen_act: int = 1
    ambushes_this_act: int = 0
    last_ambush_cursor: int = -100
    prev_room_type: str = "none"

    # Per-Run Elite ambush tracking
    elite_ambush_used_this_run: bool = False

    # Current combat metadata
    cur_combat_room_type: str = "none"  # "monster" | "elite" | "other"
    cur_combat_was_ambushed: bool = False
    cur_combat_act: int = 1
    cur_combat_post_elite: bool = False

    # Accumulated per-run telemetry
    normal_ambushes_total: int = 0
    normal_ambushes_by_act: dict[int, int] = field(default_factory=lambda: {1: 0, 2: 0, 3: 0})
    normal_ambushes_post_elite: int = 0

    elite_ambushes_total: int = 0
    elite_ambush_act: int = 0
    elite_rooms_entered: int = 0

    normal_combats_total: int = 0
    normal_hp_lost_total: int = 0
    ambushed_normal_total: int = 0
    ambushed_normal_hp_lost: int = 0
    non_ambushed_normal_total: int = 0
    non_ambushed_normal_hp_lost: int = 0

    elite_combats_total: int = 0
    elite_hp_lost_total: int = 0
    ambushed_elite_total: int = 0
    ambushed_elite_hp_lost: int = 0
    non_ambushed_elite_total: int = 0
    non_ambushed_elite_hp_lost: int = 0

    rule_violations: int = 0
    illegal_swaps: int = 0
    acts_reached: set[int] = field(default_factory=lambda: {1})


def _eval_worker_loop(
    conn: Any,
    worker_id: int,
    tok_weights_path: str,
    emw_path: str,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_V2_DIR)):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    import sts2_rs_em

    student = sts2_rs_em.E2eStudent(tok_weights_path)
    ambush_model, _emw_hdr = load_ambush_emw_v2(pathlib.Path(emw_path), device="cpu")
    ambush_model.eval()

    slots: dict[int, _EvalSlot] = {}
    arm_mode: str = "raw"  # "vanilla" | "raw" | "normal_v2" | "unified_v2"
    max_quota: int = 3

    while True:
        try:
            msg = conn.recv()
        except EOFError:
            break
        cmd = msg[0]
        if cmd == "stop":
            break
        elif cmd == "configure":
            slots.clear()
            arm_mode = str(msg[1])
            max_quota = int(msg[2])
            conn.send(("ok",))
        elif cmd == "step":
            player_cmds, enemy_cmds, open_cmds = msg[1], msg[2], msg[3]

            ready_p_sids: list[int] = []
            ready_p_toks: list[Any] = []
            ready_e_sids: list[int] = []
            ready_e_obs: list[dict[str, np.ndarray]] = []
            done_runs: list[dict[str, Any]] = []

            def finalize_slot(slot: _EvalSlot, error: bool = False) -> None:
                slots.pop(slot.sid, None)
                rm = slot.rm
                telem = rm.combat_telemetry()
                fi = rm.fair_intel()
                won = bool(rm.player_won) if not error else False
                total_hp_lost = sum(int(c["player_hp_lost"]) for c in telem)
                total_pots = sum(int(c["potions_used"]) for c in telem)
                act = int(rm.act_index)
                slot.acts_reached.add(act)
                done_runs.append(
                    {
                        "slot_id": slot.sid,
                        "seed": slot.seed,
                        "character": slot.char,
                        "won": won,
                        "outcome": "error" if error else ("won" if won else "lost"),
                        "floor": int(rm.total_floor()),
                        "act": act,
                        "n_combats": len(telem),
                        "total_hp_lost": total_hp_lost,
                        "potions_used": total_pots,
                        "player_decisions": slot.player_decisions,
                        "enemy_decisions": slot.enemy_decisions,
                        "final_seen_cards": int(fi["n_unique_cards"]),
                        "normal_ambushes_total": slot.normal_ambushes_total,
                        "normal_ambushes_act1": slot.normal_ambushes_by_act[1],
                        "normal_ambushes_act2": slot.normal_ambushes_by_act[2],
                        "normal_ambushes_act3": slot.normal_ambushes_by_act[3],
                        "normal_ambushes_post_elite": slot.normal_ambushes_post_elite,
                        "elite_ambushes_total": slot.elite_ambushes_total,
                        "elite_ambush_act": slot.elite_ambush_act,
                        "elite_rooms_entered": slot.elite_rooms_entered,
                        "reached_act2": 2 in slot.acts_reached,
                        "reached_act3": 3 in slot.acts_reached,
                        "normal_combats_total": slot.normal_combats_total,
                        "normal_hp_lost_total": slot.normal_hp_lost_total,
                        "ambushed_normal_total": slot.ambushed_normal_total,
                        "ambushed_normal_hp_lost": slot.ambushed_normal_hp_lost,
                        "non_ambushed_normal_total": slot.non_ambushed_normal_total,
                        "non_ambushed_normal_hp_lost": slot.non_ambushed_normal_hp_lost,
                        "elite_combats_total": slot.elite_combats_total,
                        "elite_hp_lost_total": slot.elite_hp_lost_total,
                        "ambushed_elite_total": slot.ambushed_elite_total,
                        "ambushed_elite_hp_lost": slot.ambushed_elite_hp_lost,
                        "non_ambushed_elite_total": slot.non_ambushed_elite_total,
                        "non_ambushed_elite_hp_lost": slot.non_ambushed_elite_hp_lost,
                        "rule_violations": slot.rule_violations,
                        "illegal_swaps": slot.illegal_swaps,
                    }
                )

            def sync_act_state(slot: _EvalSlot) -> None:
                cur_act = int(slot.rm.act_index)
                slot.acts_reached.add(cur_act)
                if cur_act != slot.last_seen_act:
                    slot.last_seen_act = cur_act
                    # Next Act resets Normal quota cleanly (zero cross-act debt!)
                    slot.ambushes_this_act = 0
                    slot.last_ambush_cursor = -100
                    slot.prev_room_type = "none"

            def handle_move_ambush(slot: _EvalSlot, move_act: dict[str, Any]) -> None:
                sync_act_state(slot)
                next_coord, ptype = _destination_node(slot.rm, move_act)
                post_elite = slot.prev_room_type == "elite"
                slot.cur_combat_room_type = ptype if ptype in ("monster", "elite") else "other"
                slot.cur_combat_was_ambushed = False
                slot.cur_combat_act = int(slot.rm.act_index)
                slot.cur_combat_post_elite = post_elite

                act_index = int(slot.rm.act_index)
                act_idx0 = act_index - 1
                fi = slot.rm.fair_intel()
                n_uc = int(fi["n_unique_cards"])

                # ---- Normal Monster Room Ambush ----
                if ptype == "monster" and arm_mode in ("normal_v2", "unified_v2"):
                    cursor = int(slot.rm.monster_combats_this_act)
                    quota_rem = max_quota - slot.ambushes_this_act
                    cooldown_ok = (cursor - slot.last_ambush_cursor) >= COOLDOWN_NORMAL_COMBATS
                    fair_intel_ok = n_uc >= FAIR_INTEL_MIN_CARDS
                    cands = slot.rm.eligible_ambush_candidates()

                    if quota_rem > 0 and cooldown_ok and fair_intel_ok and cands:
                        gen_before = list(slot.rm.generated_rooms()[act_idx0]["normal"])
                        default_enc = str(gen_before[cursor])
                        state_np = extract_ambush_state_from_rm_v2(
                            slot.rm,
                            next_coord=next_coord,
                            room_kind=ROOM_KIND_NORMAL,
                            quota_rem=quota_rem,
                            max_quota=max_quota,
                            elite_trump_avail=(not slot.elite_ambush_used_this_run),
                        )
                        chosen_slot, chosen_eid, _diag = decide_normal_ambush_v2(
                            ambush_model,
                            state_np,
                            default_enc_id=default_enc,
                            candidates=cands,
                            quota_rem=quota_rem,
                            max_quota=max_quota,
                            run_seed=slot.seed,
                            act_index=act_index,
                            total_floor=int(slot.rm.total_floor()),
                            device="cpu",
                        )
                        if chosen_slot is not None:
                            num_weak = 3 if act_index == 1 else 2
                            already_fought = set(gen_before[:cursor])
                            if (
                                cursor < num_weak
                                or chosen_slot <= cursor
                                or chosen_slot >= len(gen_before)
                                or chosen_eid in already_fought
                                or chosen_eid == default_enc
                                or (chosen_eid is not None and chosen_eid.endswith("_WEAK"))
                                or slot.ambushes_this_act >= max_quota
                                or (cursor - slot.last_ambush_cursor) < COOLDOWN_NORMAL_COMBATS
                            ):
                                slot.rule_violations += 1
                            else:
                                ok = slot.rm.swap_next_normal_encounter(int(chosen_slot))
                                if not ok:
                                    slot.illegal_swaps += 1
                                else:
                                    gen_after = list(slot.rm.generated_rooms()[act_idx0]["normal"])
                                    if Counter(gen_before) != Counter(gen_after) or gen_after[cursor] != chosen_eid:
                                        slot.rule_violations += 1
                                    slot.ambushes_this_act += 1
                                    slot.last_ambush_cursor = cursor
                                    slot.normal_ambushes_total += 1
                                    slot.normal_ambushes_by_act[act_index] = (
                                        slot.normal_ambushes_by_act.get(act_index, 0) + 1
                                    )
                                    if post_elite:
                                        slot.normal_ambushes_post_elite += 1
                                    slot.cur_combat_was_ambushed = True

                # ---- Elite Room Ambush (`1x Elite Ambush / Run` Trump Card) ----
                elif ptype == "elite":
                    slot.elite_rooms_entered += 1
                    ecur = int(slot.rm.elite_combats_this_act)
                    before_q = [str(e) for e in slot.rm.generated_rooms()[act_idx0].get("elite", [])]
                    if ecur < len(before_q):
                        default_elite = before_q[ecur]
                        chosen_slot_e: int | None = None
                        chosen_elite: str | None = None

                        if (
                            arm_mode == "unified_v2"
                            and not slot.elite_ambush_used_this_run
                            and n_uc >= ELITE_FAIR_INTEL_MIN_CARDS
                        ):
                            cands_e = slot.rm.eligible_elite_ambush_candidates()
                            if cands_e:
                                state_np = extract_ambush_state_from_rm_v2(
                                    slot.rm,
                                    next_coord=next_coord,
                                    room_kind=ROOM_KIND_ELITE,
                                    quota_rem=max(0, max_quota - slot.ambushes_this_act),
                                    max_quota=max_quota,
                                    elite_trump_avail=True,
                                )
                                chosen_slot_e, chosen_elite, _diag = decide_elite_ambush_v2(
                                    ambush_model,
                                    state_np,
                                    default_enc_id=default_elite,
                                    candidates=cands_e,
                                    run_seed=slot.seed,
                                    act_index=act_index,
                                    total_floor=int(slot.rm.total_floor()),
                                    device="cpu",
                                )

                        if chosen_slot_e is not None and chosen_elite is not None:
                            already_fought_e = set(before_q[:ecur])
                            if (
                                slot.elite_ambush_used_this_run
                                or chosen_slot_e <= ecur
                                or chosen_slot_e >= len(before_q)
                                or chosen_elite in already_fought_e
                                or chosen_elite == default_elite
                                or n_uc < ELITE_FAIR_INTEL_MIN_CARDS
                            ):
                                slot.rule_violations += 1
                            else:
                                ok = slot.rm.swap_next_elite_encounter(int(chosen_slot_e))
                                if not ok:
                                    slot.illegal_swaps += 1
                                else:
                                    # Verify exact 1-for-1 pool conservation and target placed at cursor
                                    after_q = [str(e) for e in slot.rm.generated_rooms()[act_idx0].get("elite", [])]
                                    if Counter(before_q) != Counter(after_q) or after_q[ecur] != chosen_elite:
                                        slot.rule_violations += 1
                                    slot.elite_ambush_used_this_run = True
                                    # Immediately forfeit any remaining Normal Ambush quota for THIS Act
                                    slot.ambushes_this_act = max_quota
                                    slot.elite_ambushes_total += 1
                                    slot.elite_ambush_act = act_index
                                    slot.cur_combat_was_ambushed = True

                slot.prev_room_type = str(ptype or "unknown")

            def emit_combat_row(slot: _EvalSlot, row: dict[str, Any]) -> bool:
                telem = slot.cbt_env.combat_telemetry()
                if slot.cbt_env.done or bool(row.get("bootstrap", False)) or len(telem) > slot.init_n_combats:
                    return True
                owner = row.get("turn_owner")
                if owner == "enemy":
                    cbt = row["combat"]
                    plr = cbt["player"]
                    _fin, eff_turn, is_init, pots_used = slot.tracker.on_enemy_decision(
                        0,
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
                    return False
                else:
                    if not bool(row.get("is_combat", False)):
                        return True
                    slot.tracker.on_player_step(True)
                    ready_p_sids.append(slot.sid)
                    ready_p_toks.append(rsenv.tok_of(row["tok"]))
                    return False

            def enter_combat(slot: _EvalSlot) -> None:
                slot.mode = "combat"
                slot.pending_peek = None
                slot.init_n_combats = len(slot.rm.combat_telemetry())
                slot.tracker.reset_combat_state()
                cbt_env = sts2_rs_em.E2eTrainEnv(
                    slot.rm,
                    int(slot.seed),
                    first_ooc=True,
                    encode=True,
                    priv_=False,
                    chars=True,
                    game_version="v0.111.0",
                    caps=MAIN_CAPS,
                )
                slot.cbt_env = cbt_env
                try:
                    row = cbt_env.reset()
                except Exception:
                    finalize_slot(slot, error=True)
                    return
                if emit_combat_row(slot, row):
                    exit_combat(slot)

            def exit_combat(slot: _EvalSlot) -> None:
                slot.rm = slot.cbt_env.rm()
                telem = slot.rm.combat_telemetry()
                if len(telem) > slot.init_n_combats:
                    t = telem[slot.init_n_combats]
                    hpl = int(t["player_hp_lost"])
                    if slot.cur_combat_room_type == "monster":
                        slot.normal_combats_total += 1
                        slot.normal_hp_lost_total += hpl
                        if slot.cur_combat_was_ambushed:
                            slot.ambushed_normal_total += 1
                            slot.ambushed_normal_hp_lost += hpl
                        else:
                            slot.non_ambushed_normal_total += 1
                            slot.non_ambushed_normal_hp_lost += hpl
                    elif slot.cur_combat_room_type == "elite":
                        slot.elite_combats_total += 1
                        slot.elite_hp_lost_total += hpl
                        if slot.cur_combat_was_ambushed:
                            slot.ambushed_elite_total += 1
                            slot.ambushed_elite_hp_lost += hpl
                        else:
                            slot.non_ambushed_elite_total += 1
                            slot.non_ambushed_elite_hp_lost += hpl

                slot.cur_combat_room_type = "none"
                slot.cur_combat_was_ambushed = False
                slot.cbt_env = None
                slot.tracker.reset_combat_state()
                sync_act_state(slot)

                if slot.rm.is_over():
                    finalize_slot(slot, error=False)
                    return
                if slot.rm.phase() == "combat":
                    enter_combat(slot)
                    return
                slot.mode = "ooc"
                advance_ooc(slot)

            def advance_ooc(slot: _EvalSlot) -> None:
                while True:
                    slot.ooc_steps += 1
                    sync_act_state(slot)
                    if slot.rm.is_over() or slot.ooc_steps > 2500:
                        finalize_slot(slot, error=(slot.ooc_steps > 2500))
                        return
                    if slot.rm.phase() == "combat":
                        enter_combat(slot)
                        return
                    peek = slot.driver.peek(slot.rm)
                    kind = peek.kind
                    if kind == "terminal":
                        finalize_slot(slot, error=False)
                        return
                    elif kind == "forced":
                        f = peek.forced
                        act = f["action"]
                        akind = f["kind"]
                        if act.get("action") == "move":
                            handle_move_ambush(slot, act)
                        try:
                            slot.driver.apply(slot.rm, act, akind)
                        except Exception:
                            finalize_slot(slot, error=True)
                            return
                        continue
                    else:
                        slot.pending_peek = peek
                        try:
                            tok = student.encode(slot.driver, peek, slot.rm)
                        except Exception:
                            finalize_slot(slot, error=True)
                            return
                        ready_p_sids.append(slot.sid)
                        ready_p_toks.append(rsenv.tok_of(tok))
                        return

            for sid, choice in player_cmds:
                slot = slots.get(sid)
                if slot is None:
                    continue
                slot.player_decisions += 1
                if slot.mode == "combat":
                    try:
                        row = slot.cbt_env.step(int(choice))
                    except Exception:
                        finalize_slot(slot, error=True)
                        continue
                    if emit_combat_row(slot, row):
                        exit_combat(slot)
                else:
                    peek = slot.pending_peek
                    slot.pending_peek = None
                    try:
                        ca = peek.class_action(int(choice))
                        act = ca["action"]
                        akind = ca["kind"]
                    except Exception:
                        finalize_slot(slot, error=True)
                        continue
                    if act.get("action") == "move":
                        handle_move_ambush(slot, act)
                    try:
                        slot.driver.apply(slot.rm, act, akind)
                    except Exception:
                        finalize_slot(slot, error=True)
                        continue
                    advance_ooc(slot)

            for sid, choice in enemy_cmds:
                slot = slots.get(sid)
                if slot is None or slot.cbt_env is None:
                    continue
                slot.enemy_decisions += 1
                try:
                    row = slot.cbt_env.step_enemy(int(choice))
                except Exception:
                    finalize_slot(slot, error=True)
                    continue
                if emit_combat_row(slot, row):
                    exit_combat(slot)

            for sid, seed, char in open_cmds:
                rm_kwargs: dict[str, Any] = dict(
                    character=char,
                    ascension_level=10,
                    neow_start=True,
                    act1="roll",
                    game_version="v0.111.0",
                    mode="agent",
                    interactive_potion_swap=True,
                )
                if arm_mode != "vanilla":
                    rm_kwargs["enemy_ai_mode"] = "fair_cycle_bag_external"
                rm = sts2_rs_em.RunManager(int(seed), **rm_kwargs)
                driver = sts2_rs_em.E2eDriver(int(seed))
                slot = _EvalSlot(sid=sid, seed=seed, char=char, rm=rm, driver=driver)
                slots[sid] = slot
                advance_ooc(slot)

            player_rb = T.row_batch(ready_p_toks) if ready_p_toks else None
            if player_rb is not None:
                player_rb = C.compact_rows(player_rb)
            enemy_batch = stack_enemy_obs(ready_e_obs) if ready_e_obs else None

            conn.send(("batch", ready_p_sids, player_rb, ready_e_sids, enemy_batch, done_runs))


class AmbushEvalPoolV2:
    def __init__(self, n_workers: int, tok_weights_path: pathlib.Path, emw_path: pathlib.Path) -> None:
        self.n_workers = n_workers
        ctx = mp.get_context("spawn")
        self.procs: list[Any] = []
        self.conns: list[Any] = []
        for wid in range(n_workers):
            pc, cc = ctx.Pipe(duplex=True)
            p = ctx.Process(
                target=_eval_worker_loop,
                args=(cc, wid, str(tok_weights_path), str(emw_path)),
                daemon=True,
            )
            p.start()
            cc.close()
            self.procs.append(p)
            self.conns.append(pc)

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

    def run_arm(
        self,
        tasks: list[tuple[int, str]],
        *,
        arm_mode: str,
        max_quota: int,
        player_model: Any,
        enemy_model: Any,
        max_open: int = 128,
        device: str = "cuda:0",
    ) -> tuple[list[dict[str, Any]], float]:
        for c in self.conns:
            c.send(("configure", arm_mode, max_quota))
        for c in self.conns:
            c.recv()

        pending = list(tasks)
        next_sid = 1
        slot_owner: dict[int, int] = {}
        active_per_w = [0] * self.n_workers
        n_active = 0

        def assign_opens() -> list[list[tuple[int, int, str]]]:
            nonlocal next_sid, n_active
            per_w: list[list[tuple[int, int, str]]] = [[] for _ in range(self.n_workers)]
            while pending and n_active < max_open:
                seed, char = pending.pop(0)
                w = min(range(self.n_workers), key=lambda i: active_per_w[i])
                sid = next_sid
                next_sid += 1
                slot_owner[sid] = w
                active_per_w[w] += 1
                n_active += 1
                per_w[w].append((sid, seed, char))
            return per_w

        if torch.cuda.is_available():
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
                        self.conns[w].send(("step", p_cmds[w], e_cmds[w], open_cmds[w]))
                        active_w.append(w)

                p_sids: list[int] = []
                p_rbs: list[dict[str, np.ndarray]] = []
                e_sids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []

                for w in active_w:
                    _, rp_sids, p_rb, re_sids, e_batch, d_runs = self.conns[w].recv()
                    if p_rb is not None:
                        p_sids.extend(rp_sids)
                        p_rbs.append(p_rb)
                    if e_batch is not None:
                        e_sids.extend(re_sids)
                        e_batches.append(e_batch)
                    for d in d_runs:
                        results.append(d)
                        owner = slot_owner.pop(d["slot_id"])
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
                    p_choices = select_allchar_actions(
                        player_model, merged_p, [0.0] * len(p_sids), device=device, use_amp=True
                    )
                    for sid, ch in zip(p_sids, p_choices, strict=True):
                        p_cmds[slot_owner[sid]].append((sid, int(ch)))

                if not p_sids and not e_sids and not any(open_cmds):
                    break

        if torch.cuda.is_available():
            torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0
        return results, wall_s


def summarize_arm_v2(rows: list[dict[str, Any]], wall_s: float) -> dict[str, Any]:
    n = len(rows)
    if n == 0:
        return {}
    wins = sum(1 for r in rows if r["won"])
    errors = sum(1 for r in rows if r["outcome"] == "error")
    act2_plus = sum(1 for r in rows if r["act"] >= 2)
    act3_plus = sum(1 for r in rows if r["act"] >= 3)
    tot_cbt = sum(r["n_combats"] for r in rows)
    tot_hp = sum(r["total_hp_lost"] for r in rows)
    tot_pots = sum(r["potions_used"] for r in rows)

    tot_n_amb = sum(r["normal_ambushes_total"] for r in rows)
    tot_e_amb = sum(r["elite_ambushes_total"] for r in rows)
    e_amb_by_act = Counter(r["elite_ambush_act"] for r in rows if r["elite_ambushes_total"] > 0)
    tot_e_rooms = sum(r["elite_rooms_entered"] for r in rows)

    norm_cbt = sum(r["normal_combats_total"] for r in rows)
    norm_hp = sum(r["normal_hp_lost_total"] for r in rows)
    amb_n_cbt = sum(r["ambushed_normal_total"] for r in rows)
    amb_n_hp = sum(r["ambushed_normal_hp_lost"] for r in rows)
    non_amb_n_cbt = sum(r["non_ambushed_normal_total"] for r in rows)
    non_amb_n_hp = sum(r["non_ambushed_normal_hp_lost"] for r in rows)

    elite_cbt = sum(r["elite_combats_total"] for r in rows)
    elite_hp = sum(r["elite_hp_lost_total"] for r in rows)
    amb_e_cbt = sum(r["ambushed_elite_total"] for r in rows)
    amb_e_hp = sum(r["ambushed_elite_hp_lost"] for r in rows)
    non_amb_e_cbt = sum(r["non_ambushed_elite_total"] for r in rows)
    non_amb_e_hp = sum(r["non_ambushed_elite_hp_lost"] for r in rows)

    rule_viol = sum(r["rule_violations"] for r in rows)
    illegal_sw = sum(r["illegal_swaps"] for r in rows)

    return {
        "n_runs": n,
        "wall_s": wall_s,
        "wins": wins,
        "win_rate_pct": 100.0 * wins / n,
        "mean_floor": sum(r["floor"] for r in rows) / n,
        "act2_plus_pct": 100.0 * act2_plus / n,
        "act3_plus_pct": 100.0 * act3_plus / n,
        "errors": errors,
        "mean_hp_lost_per_combat": tot_hp / max(1, tot_cbt),
        "mean_potions_per_run": tot_pots / n,
        "normal_combats_total": norm_cbt,
        "normal_hp_lost_mean": norm_hp / max(1, norm_cbt),
        "ambushed_normal_total": amb_n_cbt,
        "ambushed_normal_hp_lost_mean": amb_n_hp / max(1, amb_n_cbt) if amb_n_cbt > 0 else 0.0,
        "non_ambushed_normal_hp_lost_mean": non_amb_n_hp / max(1, non_amb_n_cbt) if non_amb_n_cbt > 0 else 0.0,
        "elite_rooms_entered": tot_e_rooms,
        "elite_combats_total": elite_cbt,
        "elite_hp_lost_mean": elite_hp / max(1, elite_cbt) if elite_cbt > 0 else 0.0,
        "ambushed_elite_total": amb_e_cbt,
        "ambushed_elite_hp_lost_mean": amb_e_hp / max(1, amb_e_cbt) if amb_e_cbt > 0 else 0.0,
        "non_ambushed_elite_hp_lost_mean": non_amb_e_hp / max(1, non_amb_e_cbt) if non_amb_e_cbt > 0 else 0.0,
        "normal_ambushes_per_run": tot_n_amb / n,
        "elite_ambushes_total": tot_e_amb,
        "elite_ambush_rate_pct": 100.0 * tot_e_amb / n,
        "elite_ambush_by_act": {str(k): int(v) for k, v in sorted(e_amb_by_act.items())},
        "rule_violations": rule_viol,
        "illegal_swaps": illegal_sw,
    }


def write_summary_md(payload: dict[str, Any], out_md: pathlib.Path) -> None:
    lines = ["# EnemiesMind v0.2.0 Held-Out Evaluation Summary", ""]
    for suite_name, arms in payload.items():
        if not isinstance(arms, dict) or not arms:
            continue
        lines.append(f"## {suite_name}")
        lines.append("")
        lines.append("| Arm | WR (%) | Mean Floor | Norm HP | Elite HP | Norm Amb/Run | Elite Amb % | Viol/Ill |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|")
        for label, s in arms.items():
            lines.append(
                f"| {label} | {s['win_rate_pct']:.2f}% | {s['mean_floor']:.2f} | "
                f"{s['normal_hp_lost_mean']:.2f} | {s['elite_hp_lost_mean']:.2f} | "
                f"{s['normal_ambushes_per_run']:.2f} | {s['elite_ambush_rate_pct']:.1f}% | "
                f"{s['rule_violations']}/{s['illegal_swaps']} |"
            )
        lines.append("")
    out_md.write_text("\n".join(lines), encoding="utf-8")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--emw", type=str, default=str(AMBUSH_V2_DIR / "ambush_v0_2_0.emw"))
    ap.add_argument("--n-workers", type=int, default=8)
    ap.add_argument("--max-open", type=int, default=128)
    ap.add_argument("--n-per-char", type=int, default=100)
    ap.add_argument("--seeds", type=int, default=0, help="Shortcut override for smoke tests (e.g. --seeds 3)")
    args = ap.parse_args()

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    emw_path = pathlib.Path(args.emw)
    has_ic60m = IC60M_WEIGHTS_PATH.exists()

    print(
        f"[Eval v0.2.0] device={device} | emw={emw_path.name} | "
        f"ic_60m={'FOUND' if has_ic60m else 'ABSENT (skipping ic_60m suite)'}",
        flush=True,
    )
    allchar_model, _ = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    ic60m_model = load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device)[0] if has_ic60m else None
    enemy_model = load_enemiesmind_best(CKPT_BEST_PATH, device=device)

    if args.seeds > 0:
        tasks_allchar = [(EVAL_SEED_START + i, CHARACTERS[i % len(CHARACTERS)]) for i in range(args.seeds)]
        tasks_ic60m = [(EVAL_SEED_START + i, "Ironclad") for i in range(args.seeds)]
    else:
        tasks_allchar = [(EVAL_SEED_START + i, c) for i in range(args.n_per_char) for c in CHARACTERS]
        tasks_ic60m = [(EVAL_SEED_START + i, "Ironclad") for i in range(args.n_per_char)]

    arms = [
        ("vanilla", "vanilla", 0),
        ("raw_v0_1_0", "raw", 0),
        ("normal_ambush_v0_2_0", "normal_v2", QUOTA_BY_TIER["hardcore"]),
        ("unified_v0_2_0", "unified_v2", QUOTA_BY_TIER["hardcore"]),
    ]

    n_workers = max(1, min(args.n_workers, len(tasks_allchar)))
    results_payload: dict[str, Any] = {"allchar": {}, "ic60m": {}}

    # 1. allchar suite
    pool_ac = AmbushEvalPoolV2(n_workers, WEIGHTS_PATH, emw_path)
    try:
        for label, mode, quota in arms:
            print(f"\n[allchar N={len(tasks_allchar)}] arm={label} (mode={mode}, quota={quota})...", flush=True)
            rows, wall_s = pool_ac.run_arm(
                tasks_allchar,
                arm_mode=mode,
                max_quota=quota,
                player_model=allchar_model,
                enemy_model=enemy_model,
                max_open=args.max_open,
                device=device,
            )
            summ = summarize_arm_v2(rows, wall_s)
            results_payload["allchar"][label] = summ
            print(
                f"  -> {label}: WR={summ['win_rate_pct']:.2f}% | Floor={summ['mean_floor']:.2f} | "
                f"NormHP={summ['normal_hp_lost_mean']:.2f} | EliteHP={summ['elite_hp_lost_mean']:.2f} | "
                f"NormAmb/Run={summ['normal_ambushes_per_run']:.2f} | EliteAmb={summ['elite_ambushes_total']} "
                f"({summ['elite_ambush_rate_pct']:.1f}%, acts={summ['elite_ambush_by_act']}) | "
                f"Viol={summ['rule_violations']}/{summ['illegal_swaps']} | {wall_s:.1f}s",
                flush=True,
            )
    finally:
        pool_ac.close()

    # 2. ic_60m suite (if weights exist)
    if ic60m_model is not None:
        pool_ic = AmbushEvalPoolV2(n_workers, IC60M_WEIGHTS_PATH, emw_path)
        try:
            for label, mode, quota in arms:
                print(f"\n[ic_60m N={len(tasks_ic60m)}] arm={label} (mode={mode}, quota={quota})...", flush=True)
                rows, wall_s = pool_ic.run_arm(
                    tasks_ic60m,
                    arm_mode=mode,
                    max_quota=quota,
                    player_model=ic60m_model,
                    enemy_model=enemy_model,
                    max_open=args.max_open,
                    device=device,
                )
                summ = summarize_arm_v2(rows, wall_s)
                results_payload["ic60m"][label] = summ
                print(
                    f"  -> {label}: WR={summ['win_rate_pct']:.2f}% | Floor={summ['mean_floor']:.2f} | "
                    f"NormHP={summ['normal_hp_lost_mean']:.2f} | EliteHP={summ['elite_hp_lost_mean']:.2f} | "
                    f"NormAmb/Run={summ['normal_ambushes_per_run']:.2f} | EliteAmb={summ['elite_ambushes_total']} "
                    f"({summ['elite_ambush_rate_pct']:.1f}%, acts={summ['elite_ambush_by_act']}) | "
                    f"Viol={summ['rule_violations']}/{summ['illegal_swaps']} | {wall_s:.1f}s",
                    flush=True,
                )
        finally:
            pool_ic.close()

    out_json = AMBUSH_V2_DIR / "eval_ambush_v0_2_0_results.json"
    out_md = AMBUSH_V2_DIR / "eval_ambush_v0_2_0_summary.md"
    out_json.write_text(json.dumps(results_payload, indent=2) + "\n", encoding="utf-8")
    write_summary_md(results_payload, out_md)
    print(f"\n[Eval v0.2.0 DONE] Saved -> {out_json} & {out_md}", flush=True)


if __name__ == "__main__":
    main()
