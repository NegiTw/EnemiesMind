"""Step 4: Strict Held-Out Benchmark (`Default` vs `Random-Ambush` vs `Neural Ambush`).

Evaluates frozen `stage1c/best_heldout.pt` (EnemiesMindNet, Raw Neural greedy, FairIntel ON)
on exact held-out seeds `160_000_000..160_000_099`:
  1. `allchar.e2ew` Greedy `N=500` (100/char):
     - Default Order (no ambush — verifies exact baseline ~28.40% WR)
     - Random-Ambush (Hardcore quota=3/Act, cooldown=2, FairIntel>=5C, random eligible candidate)
     - Neural Ambush — Hardcore (3/Act), Normal (2/Act), and Kasual (1/Act)
  2. Unseen `ic_60m_ema0996.e2ew` `N=100` (Ironclad):
     - Default Order (verifies exact baseline ~22.73 MeanFloor)
     - Random-Ambush (Hardcore 3/Act)
     - Neural Ambush (Hardcore 3/Act)
  3. Behavioral Sanity Metrics:
     - Average ambushes triggered per run & per Act
     - Mean `hp_lost` on ambushed Normal rooms vs non-ambushed Normal rooms (and all Normal rooms)
     - `%` of ambushes immediately after an Elite room (verify NOT a predictable 100% post-Elite script)
     - `0` rule violations / `0` illegal swaps (Atas->Bawah, duplicates, already-fought, quota, cooldown, pool conservation)

Saves `ambush_eval_results.json` and `ambush_eval_summary.md` under `runs/enemiesmind_v0_1_0/ambush/`.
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
AMBUSH_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "ambush"

for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from ambush_common import (
    COOLDOWN_NORMAL_COMBATS,
    FAIR_INTEL_MIN_CARDS,
    QUOTA_BY_TIER,
    decide_ambush_neural,
    deterministic_uniform,
    extract_ambush_state_from_rm,
    load_ambush_emw,
)
from collect_matchups import (
    CKPT_BEST_PATH,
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

IC60M_WEIGHTS_PATH = REPO / "runs" / "e2e_ic_6l_t1" / "export" / "ic_60m_ema0996.e2ew"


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

    # Per-Act ambush tracking
    last_seen_act: int = 1
    ambushes_this_act: int = 0
    last_ambush_cursor: int = -100
    prev_room_type: str = "none"

    # Current combat metadata (for Normal vs Ambushed HP-lost accounting)
    cur_combat_is_normal_monster: bool = False
    cur_combat_was_ambushed: bool = False
    cur_combat_act: int = 1
    cur_combat_post_elite: bool = False

    # Accumulated per-run telemetry
    ambushes_total: int = 0
    ambushes_by_act: dict[int, int] = field(default_factory=lambda: {1: 0, 2: 0, 3: 0})
    ambushes_post_elite: int = 0
    normal_combats_total: int = 0
    normal_hp_lost_total: int = 0
    ambushed_combats_total: int = 0
    ambushed_hp_lost_total: int = 0
    non_ambushed_normal_total: int = 0
    non_ambushed_normal_hp_lost: int = 0
    rule_violations: int = 0
    illegal_swaps: int = 0
    auto_combat_skips: int = 0
    acts_reached: set[int] = field(default_factory=lambda: {1})


def _eval_worker_loop(
    conn: Any,
    worker_id: int,
    tok_weights_path: str,
    emw_path: str,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_DIR)):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    import sts2_rs_em

    student = sts2_rs_em.E2eStudent(tok_weights_path)
    ambush_model, _emw_hdr = load_ambush_emw(pathlib.Path(emw_path), device="cpu")
    ambush_model.eval()

    slots: dict[int, _EvalSlot] = {}
    arm_mode: str = "default"  # "default" | "random" | "neural"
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
                        "ambushes_total": slot.ambushes_total,
                        "ambushes_act1": slot.ambushes_by_act[1],
                        "ambushes_act2": slot.ambushes_by_act[2],
                        "ambushes_act3": slot.ambushes_by_act[3],
                        "reached_act2": 2 in slot.acts_reached,
                        "reached_act3": 3 in slot.acts_reached,
                        "ambushes_post_elite": slot.ambushes_post_elite,
                        "normal_combats_total": slot.normal_combats_total,
                        "normal_hp_lost_total": slot.normal_hp_lost_total,
                        "ambushed_combats_total": slot.ambushed_combats_total,
                        "ambushed_hp_lost_total": slot.ambushed_hp_lost_total,
                        "non_ambushed_normal_total": slot.non_ambushed_normal_total,
                        "non_ambushed_normal_hp_lost": slot.non_ambushed_normal_hp_lost,
                        "rule_violations": slot.rule_violations,
                        "illegal_swaps": slot.illegal_swaps,
                        "auto_combat_skips": slot.auto_combat_skips,
                    }
                )

            def sync_act_state(slot: _EvalSlot) -> None:
                cur_act = int(slot.rm.act_index)
                slot.acts_reached.add(cur_act)
                if cur_act != slot.last_seen_act:
                    slot.last_seen_act = cur_act
                    slot.ambushes_this_act = 0
                    slot.last_ambush_cursor = -100
                    slot.prev_room_type = "none"

            def handle_move_ambush(slot: _EvalSlot, move_act: dict[str, Any]) -> None:
                sync_act_state(slot)
                next_coord, ptype = _destination_node(slot.rm, move_act)
                post_elite = slot.prev_room_type == "elite"
                slot.cur_combat_is_normal_monster = ptype == "monster"
                slot.cur_combat_was_ambushed = False
                slot.cur_combat_act = int(slot.rm.act_index)
                slot.cur_combat_post_elite = post_elite

                if ptype == "monster" and arm_mode != "default":
                    act_index = int(slot.rm.act_index)
                    cursor = int(slot.rm.monster_combats_this_act)
                    quota_rem = max_quota - slot.ambushes_this_act
                    cooldown_ok = (cursor - slot.last_ambush_cursor) >= COOLDOWN_NORMAL_COMBATS
                    fi = slot.rm.fair_intel()
                    fair_intel_ok = int(fi["n_unique_cards"]) >= FAIR_INTEL_MIN_CARDS
                    cands = slot.rm.eligible_ambush_candidates()

                    if quota_rem > 0 and cooldown_ok and fair_intel_ok and cands:
                        act_idx0 = act_index - 1
                        gen_before = list(slot.rm.generated_rooms()[act_idx0]["normal"])
                        default_enc = str(gen_before[cursor])
                        chosen_slot: int | None = None
                        chosen_eid: str | None = None

                        if arm_mode == "random":
                            u = deterministic_uniform(slot.seed, act_index, int(slot.rm.total_floor()), salt=99)
                            pick_i = min(len(cands) - 1, int(u * len(cands)))
                            chosen_slot, chosen_eid = cands[pick_i]
                        elif arm_mode == "neural":
                            state_np = extract_ambush_state_from_rm(
                                slot.rm,
                                next_coord=next_coord,
                                quota_rem=quota_rem,
                                max_quota=max_quota,
                            )
                            chosen_slot, chosen_eid, _diag = decide_ambush_neural(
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
                            # Strict pre-swap invariant assertions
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
                                    slot.ambushes_total += 1
                                    slot.ambushes_by_act[act_index] = slot.ambushes_by_act.get(act_index, 0) + 1
                                    if post_elite:
                                        slot.ambushes_post_elite += 1
                                    slot.cur_combat_was_ambushed = True

                # Update prev_room_type for the NEXT floor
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
                if len(telem) > slot.init_n_combats and slot.cur_combat_is_normal_monster:
                    t = telem[slot.init_n_combats]
                    hpl = int(t["player_hp_lost"])
                    slot.normal_combats_total += 1
                    slot.normal_hp_lost_total += hpl
                    if slot.cur_combat_was_ambushed:
                        slot.ambushed_combats_total += 1
                        slot.ambushed_hp_lost_total += hpl
                    else:
                        slot.non_ambushed_normal_total += 1
                        slot.non_ambushed_normal_hp_lost += hpl

                slot.cur_combat_is_normal_monster = False
                slot.cur_combat_was_ambushed = False
                slot.cbt_env = None
                slot.tracker.reset_combat_state()
                sync_act_state(slot)

                if slot.rm.is_over():
                    finalize_slot(slot, error=False)
                    return
                if slot.rm.phase() == "combat":
                    slot.auto_combat_skips += 1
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
                rm = sts2_rs_em.RunManager(
                    int(seed),
                    character=char,
                    ascension_level=10,
                    neow_start=True,
                    act1="roll",
                    game_version="v0.111.0",
                    mode="agent",
                    interactive_potion_swap=True,
                    enemy_ai_mode="fair_cycle_bag_external",
                )
                driver = sts2_rs_em.E2eDriver(int(seed))
                slot = _EvalSlot(sid=sid, seed=seed, char=char, rm=rm, driver=driver)
                slots[sid] = slot
                advance_ooc(slot)

            player_rb = T.row_batch(ready_p_toks) if ready_p_toks else None
            if player_rb is not None:
                player_rb = C.compact_rows(player_rb)
            enemy_batch = stack_enemy_obs(ready_e_obs) if ready_e_obs else None

            conn.send(("batch", ready_p_sids, player_rb, ready_e_sids, enemy_batch, done_runs))


class AmbushEvalPool:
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


def summarize_arm(rows: list[dict[str, Any]], wall_s: float) -> dict[str, Any]:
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

    tot_amb = sum(r["ambushes_total"] for r in rows)
    amb_a1 = sum(r["ambushes_act1"] for r in rows)
    amb_a2 = sum(r["ambushes_act2"] for r in rows)
    amb_a3 = sum(r["ambushes_act3"] for r in rows)
    n_a2 = max(1, sum(1 for r in rows if r["reached_act2"]))
    n_a3 = max(1, sum(1 for r in rows if r["reached_act3"]))
    tot_post_elite = sum(r["ambushes_post_elite"] for r in rows)

    norm_cbt = sum(r["normal_combats_total"] for r in rows)
    norm_hp = sum(r["normal_hp_lost_total"] for r in rows)
    amb_cbt = sum(r["ambushed_combats_total"] for r in rows)
    amb_hp = sum(r["ambushed_hp_lost_total"] for r in rows)
    non_amb_cbt = sum(r["non_ambushed_normal_total"] for r in rows)
    non_amb_hp = sum(r["non_ambushed_normal_hp_lost"] for r in rows)

    rule_viol = sum(r["rule_violations"] for r in rows)
    illegal_sw = sum(r["illegal_swaps"] for r in rows)

    per_char: dict[str, Any] = {}
    for ch in CHARACTERS:
        sub = [r for r in rows if r["character"] == ch]
        if sub:
            sw = sum(1 for r in sub if r["won"])
            s_nc = sum(r["normal_combats_total"] for r in sub)
            s_nh = sum(r["normal_hp_lost_total"] for r in sub)
            per_char[ch] = {
                "n_runs": len(sub),
                "win_rate_pct": 100.0 * sw / len(sub),
                "mean_floor": sum(r["floor"] for r in sub) / len(sub),
                "normal_hp_lost": s_nh / max(1, s_nc),
                "ambushes_per_run": sum(r["ambushes_total"] for r in sub) / len(sub),
            }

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
        "ambushed_combats_total": amb_cbt,
        "ambushed_hp_lost_mean": amb_hp / max(1, amb_cbt) if amb_cbt > 0 else 0.0,
        "non_ambushed_normal_total": non_amb_cbt,
        "non_ambushed_normal_hp_lost_mean": non_amb_hp / max(1, non_amb_cbt) if non_amb_cbt > 0 else 0.0,
        "ambushes_total": tot_amb,
        "ambushes_per_run": tot_amb / n,
        "ambushes_per_act1": amb_a1 / n,
        "ambushes_per_act2_reached": amb_a2 / n_a2,
        "ambushes_per_act3_reached": amb_a3 / n_a3,
        "post_elite_ambush_pct": 100.0 * tot_post_elite / tot_amb if tot_amb > 0 else 0.0,
        "rule_violations": rule_viol,
        "illegal_swaps": illegal_sw,
        "per_char": per_char,
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--emw", type=str, default=str(AMBUSH_DIR / "ambush_v0_1_0.emw"))
    ap.add_argument("--n-workers", type=int, default=8)
    ap.add_argument("--max-open", type=int, default=128)
    ap.add_argument("--n-per-char", type=int, default=100)
    args = ap.parse_args()

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    emw_path = pathlib.Path(args.emw)
    print(f"[Eval] Loading allchar, ic_60m, stage1c/best_heldout.pt, and {emw_path.name} on {device}...", flush=True)
    allchar_model, _ = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    ic60m_model, _ = load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device)
    enemy_model = load_enemiesmind_best(CKPT_BEST_PATH, device=device)

    tasks_allchar = [(EVAL_SEED_START + i, c) for i in range(args.n_per_char) for c in CHARACTERS]
    tasks_ic60m = [(EVAL_SEED_START + i, "Ironclad") for i in range(args.n_per_char)]

    pool = AmbushEvalPool(args.n_workers, WEIGHTS_PATH, emw_path)
    results_payload: dict[str, Any] = {"allchar_500": {}, "ic60m_100": {}}
    t_all = time.perf_counter()

    try:
        # 1. allchar N=500 across 5 arms
        allchar_arms = [
            ("default", "default", 0),
            ("random_hardcore", "random", QUOTA_BY_TIER["hardcore"]),
            ("neural_kasual", "neural", QUOTA_BY_TIER["kasual"]),
            ("neural_normal", "neural", QUOTA_BY_TIER["normal"]),
            ("neural_hardcore", "neural", QUOTA_BY_TIER["hardcore"]),
        ]
        for label, mode, quota in allchar_arms:
            print(f"\n[allchar N={len(tasks_allchar)}] Running arm={label} (mode={mode}, quota={quota})...", flush=True)
            rows, wall_s = pool.run_arm(
                tasks_allchar,
                arm_mode=mode,
                max_quota=quota,
                player_model=allchar_model,
                enemy_model=enemy_model,
                max_open=args.max_open,
                device=device,
            )
            summ = summarize_arm(rows, wall_s)
            results_payload["allchar_500"][label] = summ
            print(
                f"  -> {label}: WR={summ['win_rate_pct']:.2f}% | Floor={summ['mean_floor']:.2f} | "
                f"NormHP={summ['normal_hp_lost_mean']:.2f} (Amb={summ['ambushed_hp_lost_mean']:.2f} vs NonAmb={summ['non_ambushed_normal_hp_lost_mean']:.2f}) | "
                f"Amb/Run={summ['ambushes_per_run']:.2f} | PostElite={summ['post_elite_ambush_pct']:.1f}% | "
                f"Viol={summ['rule_violations']}/{summ['illegal_swaps']} | {wall_s:.1f}s",
                flush=True,
            )

        # 2. Unseen ic_60m N=100 across 3 arms
        ic_arms = [
            ("default", "default", 0),
            ("random_hardcore", "random", QUOTA_BY_TIER["hardcore"]),
            ("neural_hardcore", "neural", QUOTA_BY_TIER["hardcore"]),
        ]
        for label, mode, quota in ic_arms:
            print(f"\n[ic_60m N={len(tasks_ic60m)}] Running arm={label} (mode={mode}, quota={quota})...", flush=True)
            rows, wall_s = pool.run_arm(
                tasks_ic60m,
                arm_mode=mode,
                max_quota=quota,
                player_model=ic60m_model,
                enemy_model=enemy_model,
                max_open=args.max_open,
                device=device,
            )
            summ = summarize_arm(rows, wall_s)
            results_payload["ic60m_100"][label] = summ
            print(
                f"  -> {label}: WR={summ['win_rate_pct']:.2f}% | Floor={summ['mean_floor']:.2f} | "
                f"NormHP={summ['normal_hp_lost_mean']:.2f} (Amb={summ['ambushed_hp_lost_mean']:.2f} vs NonAmb={summ['non_ambushed_normal_hp_lost_mean']:.2f}) | "
                f"Amb/Run={summ['ambushes_per_run']:.2f} | PostElite={summ['post_elite_ambush_pct']:.1f}% | "
                f"Viol={summ['rule_violations']}/{summ['illegal_swaps']} | {wall_s:.1f}s",
                flush=True,
            )
    finally:
        pool.close()

    total_wall = time.perf_counter() - t_all

    # Panel Gate Verdict
    ac_def = results_payload["allchar_500"]["default"]
    ac_rnd = results_payload["allchar_500"]["random_hardcore"]
    ac_neu = results_payload["allchar_500"]["neural_hardcore"]

    ic_def = results_payload["ic60m_100"]["default"]
    ic_rnd = results_payload["ic60m_100"]["random_hardcore"]
    ic_neu = results_payload["ic60m_100"]["neural_hardcore"]

    total_violations = sum(
        v["rule_violations"] + v["illegal_swaps"]
        for grp in (results_payload["allchar_500"], results_payload["ic60m_100"])
        for v in grp.values()
    )
    total_errors = sum(
        v["errors"]
        for grp in (results_payload["allchar_500"], results_payload["ic60m_100"])
        for v in grp.values()
    )

    gate_checks = {
        "allchar_beats_default_wr": ac_neu["win_rate_pct"] < ac_def["win_rate_pct"],
        "allchar_beats_random_wr": ac_neu["win_rate_pct"] < ac_rnd["win_rate_pct"],
        "allchar_beats_default_floor": ac_neu["mean_floor"] < ac_def["mean_floor"],
        "allchar_beats_random_floor": ac_neu["mean_floor"] < ac_rnd["mean_floor"],
        "ic60m_beats_default_floor": ic_neu["mean_floor"] < ic_def["mean_floor"],
        "ic60m_beats_random_floor": ic_neu["mean_floor"] < ic_rnd["mean_floor"],
        "ambushed_hp_gt_non_ambushed": ac_neu["ambushed_hp_lost_mean"] > ac_neu["non_ambushed_normal_hp_lost_mean"],
        "not_post_elite_script": ac_neu["post_elite_ambush_pct"] < 50.0 and ic_neu["post_elite_ambush_pct"] < 50.0,
        "zero_rule_violations": total_violations == 0 and total_errors == 0,
    }
    passed = all(gate_checks.values())
    results_payload["panel_gate"] = {
        "verdict": "PASS" if passed else "FAIL",
        "checks": gate_checks,
        "total_violations": total_violations,
        "total_errors": total_errors,
        "total_eval_wall_s": total_wall,
    }

    out_json = AMBUSH_DIR / "ambush_eval_results.json"
    out_json.write_text(json.dumps(results_payload, indent=2) + "\n", encoding="utf-8")

    # Load training metrics if available for the summary table
    train_meta_path = AMBUSH_DIR / "train_ambush_metrics.json"
    train_m = json.loads(train_meta_path.read_text(encoding="utf-8")) if train_meta_path.exists() else {}

    md_lines = [
        "# Half-Act One-Way Ambush Director (`ambush_v0_1_0.emw`) — Held-Out Benchmark Summary",
        "",
        f"**Panel Gate Verdict: {'PASS' if passed else 'FAIL'}**",
        "",
        "## 1. Build, Dataset & Training Metrics",
        "",
        "| Metric | Value |",
        "|---|---:|",
    ]
    if train_m:
        md_lines.extend([
            f"| Dataset Size | `{train_m['dataset']['n_states']:,}` states / `{train_m['dataset']['n_labeled_combats']:,}` combats |",
            f"| Training Time | `{train_m['train_wall_s']:.1f}s` (RTX 3050, `0 CU`) |",
            f"| Model Size | `{train_m['n_params']:,}` params / `{train_m['emw']['size_kb']:.1f} KB` (`ambush_v0_1_0.emw`) |",
            f"| Val Pairwise Ranking Acc (`>0.02` / `>0.05`) | `{train_m['val_matchup']['pair_acc_02_pct']:.2f}%` / `{train_m['val_matchup']['pair_acc_05_pct']:.2f}%` |",
            f"| Val Calibration (`MAE` / `r`) | `{train_m['val_matchup']['mae_danger']:.4f}` / `{train_m['val_matchup']['pearson_r']:.3f}` |",
            f"| Val HOLD Head (`MAE` / `r`) | `{train_m['val_hold']['val_tau_mae']:.4f}` / `{train_m['val_hold']['val_tau_r']:.3f}` |",
        ])

    md_lines.extend([
        "",
        "## 2. Main Held-Out Benchmark (`Seeds 160000000..160000099`, Frozen `stage1c/best_heldout.pt` Greedy)",
        "",
        "| Suite & Arm | WR% | MeanFloor | Normal HP-Lost | Ambushed vs Non-Amb HP | Ambushes/Run (A1/A2/A3) | Post-Elite% | Violations |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ])

    def fmt_row(name: str, s: dict[str, Any]) -> str:
        amb_vs = (
            f"{s['ambushed_hp_lost_mean']:.2f} vs {s['non_ambushed_normal_hp_lost_mean']:.2f}"
            if s["ambushed_combats_total"] > 0
            else "—"
        )
        per_act = f"{s['ambushes_per_run']:.2f} ({s['ambushes_per_act1']:.2f}/{s['ambushes_per_act2_reached']:.2f}/{s['ambushes_per_act3_reached']:.2f})"
        pe = f"{s['post_elite_ambush_pct']:.1f}%" if s["ambushes_total"] > 0 else "—"
        return (
            f"| {name} | {s['win_rate_pct']:.2f}% | {s['mean_floor']:.2f} | "
            f"{s['normal_hp_lost_mean']:.2f} | {amb_vs} | {per_act} | {pe} | "
            f"{s['rule_violations'] + s['illegal_swaps']} |"
        )

    md_lines.append(fmt_row("`allchar N=500` Default Order", results_payload["allchar_500"]["default"]))
    md_lines.append(fmt_row("`allchar N=500` Random-Ambush (3/Act)", results_payload["allchar_500"]["random_hardcore"]))
    md_lines.append(fmt_row("`allchar N=500` Neural Kasual (1/Act)", results_payload["allchar_500"]["neural_kasual"]))
    md_lines.append(fmt_row("`allchar N=500` Neural Normal (2/Act)", results_payload["allchar_500"]["neural_normal"]))
    md_lines.append(fmt_row("**`allchar N=500` Neural Hardcore (3/Act)**", results_payload["allchar_500"]["neural_hardcore"]))
    md_lines.append(fmt_row("`ic_60m N=100` Default Order", results_payload["ic60m_100"]["default"]))
    md_lines.append(fmt_row("`ic_60m N=100` Random-Ambush (3/Act)", results_payload["ic60m_100"]["random_hardcore"]))
    md_lines.append(fmt_row("**`ic_60m N=100` Neural Hardcore (3/Act)**", results_payload["ic60m_100"]["neural_hardcore"]))

    md_lines.extend([
        "",
        "## 3. Panel Gate Checks",
        "",
        "| Check | Result |",
        "|---|---|",
    ])
    for k, v in gate_checks.items():
        md_lines.append(f"| `{k}` | {'PASS' if v else 'FAIL'} |")

    out_md = AMBUSH_DIR / "ambush_eval_summary.md"
    out_md.write_text("\n".join(md_lines) + "\n", encoding="utf-8")
    print(f"\n[Eval DONE] {total_wall:.1f}s | Verdict={'PASS' if passed else 'FAIL'} | Saved {out_json} & {out_md}", flush=True)


if __name__ == "__main__":
    main()
