"""Unified Normal + Elite Matchup Dataset Collection for EnemiesMind v0.2.0.

Collects labeled combat matchups across:
  - Room kinds: BOTH Regular Normal Monster rooms (`room_kind=0`) AND Elite rooms (`room_kind=1`,
    Act-local un-fought Elite candidates only).
  - Multi-policy deck/synergy diversity:
      * `allchar.e2ew` greedy (`T_macro=0.0`, `T_combat=0.0`)
      * `allchar.e2ew` temperature-sampled (`T_macro=0.8`, `T_combat=0.0`)
      * `ic_60m_ema0996.e2ew` greedy (`T_macro=0.0`) + temp-sampled (`T_macro=0.7`) if present
        (falls back cleanly to `allchar` greedy + temp-sampled if `ic_60m` is absent)
  - Enemy: frozen `runs/enemiesmind_v0_1_0/stage1c/best_heldout.pt` (`EnemiesMindNet`, FairIntel ON).
  - Strictly disjoint train seeds `10_000_000..150_000_000` (held-out `160_000_000..160_000_099`).

Saves `matchup_dataset_v0_2_0.npz` + `matchup_dataset_v0_2_0_meta.json` under
`runs/enemiesmind_v0_2_0/ambush/`.
"""

from __future__ import annotations

import argparse
import json
import multiprocessing as mp
import os
import pathlib
import random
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
    CARD_FEAT_DIM,
    FAIR_INTEL_MIN_CARDS,
    MAX_INTEL_CARDS,
    MAX_INTEL_RELICS,
    RELIC_FEAT_DIM,
    ROOM_KIND_ELITE,
    ROOM_KIND_NORMAL,
    SCALAR_DIM,
    compute_danger_target,
    encounter_to_id,
    extract_ambush_state_from_rm_v2,
)
from env_pool import (
    CHARACTERS,
    CombatRewardTracker,
    EVAL_SEED_END,
    EVAL_SEED_START,
    WEIGHTS_PATH,
    load_allchar_e2ew,
    select_allchar_actions,
)
from model import EnemiesMindConfig, EnemiesMindNet
from obs_encoder import (
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

CKPT_BEST_PATH = STAGE1C_DIR / "best_heldout.pt"
IC60M_WEIGHTS_PATH = REPO / "runs" / "e2e_ic_6l_t1" / "export" / "ic_60m_ema0996.e2ew"

POLICY_ALLCHAR = 0
POLICY_IC60M = 1
POLICY_NAMES = {POLICY_ALLCHAR: "allchar", POLICY_IC60M: "ic_60m"}

TRAIN_SEED_MIN = 10_000_000
TRAIN_SEED_MAX = 150_000_000

MAIN_CAPS = {
    "run_steps": 200_000,
    "fight_turns": 100,
    "fight_decisions": 1000,
    "run_decisions": 6000,
}

PROBE_CAPS = {
    "run_steps": 20_000,
    "fight_turns": 100,
    "fight_decisions": 800,
    "run_decisions": 200,
}


def load_enemiesmind_best(path: pathlib.Path = CKPT_BEST_PATH, device: str = "cuda:0") -> EnemiesMindNet:
    ckpt = torch.load(path, map_location="cpu", weights_only=False)
    cfg_dict = ckpt.get("cfg") or ckpt.get("model_cfg") or {}
    cfg = EnemiesMindConfig.from_dict(cfg_dict) if cfg_dict else EnemiesMindConfig()
    model = EnemiesMindNet(cfg)
    sd = ckpt.get("model_state") or ckpt.get("model_state_dict") or ckpt.get("model") or ckpt
    model.load_state_dict(sd, strict=True)
    model.eval().to(device)
    for p in model.parameters():
        p.requires_grad_(False)
    return model


def _destination_node(rm: Any, move_action: dict[str, Any]) -> tuple[tuple[int, int] | None, str | None]:
    col = int(move_action["col"])
    cur = rm.map_coord()
    next_row = 1 if cur is None else int(cur[1]) + 1
    amap = rm.act_map()
    if not amap:
        return (col, next_row), None
    for p in amap:
        if int(p["col"]) == col and int(p["row"]) == next_row:
            return (col, next_row), str(p["point_type"])
    return (col, next_row), None


@dataclass
class _ProbeBatch:
    state_uid: int
    run_uid: int
    seed: int
    character: str
    policy_id: int
    t_macro: float
    room_kind: int
    act_index: int
    act_floor: int
    total_floor: int
    cursor: int
    state_np: dict[str, np.ndarray]
    expected_n: int
    outcomes: list[dict[str, Any]] = field(default_factory=list)


@dataclass
class _ProbeSlot:
    sid: int
    state_uid: int
    policy_id: int
    enc_id: str
    is_default: bool
    slot_idx: int
    env: Any
    pre_max_hp: int
    init_n_combats: int
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)


@dataclass
class _MainSlot:
    sid: int
    run_uid: int
    seed: int
    char: str
    policy_id: int
    t_macro: float
    rm: Any
    driver: Any
    mode: str = "ooc"
    pending_peek: Any = None
    cbt_env: Any = None
    init_n_combats: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)
    ooc_steps: int = 0
    last_seen_act: int = 1


def _collect_worker_loop(
    conn: Any,
    worker_id: int,
    allchar_weights_str: str,
    ic60m_weights_str: str | None,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_V2_DIR)):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    import sts2_rs_em

    students: dict[int, Any] = {
        POLICY_ALLCHAR: sts2_rs_em.E2eStudent(allchar_weights_str),
    }
    if ic60m_weights_str:
        students[POLICY_IC60M] = sts2_rs_em.E2eStudent(ic60m_weights_str)

    main_slots: dict[int, _MainSlot] = {}
    probe_slots: dict[int, _ProbeSlot] = {}
    probe_batches: dict[int, _ProbeBatch] = {}

    next_state_uid = worker_id
    state_uid_stride = 64
    next_probe_sid = -(worker_id + 1)
    probe_sid_stride = 64

    def alloc_state_uid() -> int:
        nonlocal next_state_uid
        u = next_state_uid
        next_state_uid += state_uid_stride
        return u

    def alloc_probe_sid() -> int:
        nonlocal next_probe_sid
        s = next_probe_sid
        next_probe_sid -= probe_sid_stride
        return s

    while True:
        try:
            msg = conn.recv()
        except EOFError:
            break
        cmd = msg[0]
        if cmd == "stop":
            break
        elif cmd == "step":
            player_cmds, enemy_cmds, open_cmds = msg[1], msg[2], msg[3]

            # Separate player queues by policy_id (0=allchar, 1=ic_60m)
            ready_p_sids: dict[int, list[int]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}
            ready_p_temps: dict[int, list[float]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}
            ready_p_toks: dict[int, list[Any]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}

            ready_e_sids: list[int] = []
            ready_e_obs: list[dict[str, np.ndarray]] = []

            completed_states: list[dict[str, Any]] = []
            done_main_sids: list[int] = []

            def sync_act_state(mslot: _MainSlot) -> None:
                cur_act = int(mslot.rm.act_index)
                if cur_act != mslot.last_seen_act:
                    mslot.last_seen_act = cur_act

            def emit_combat_row(
                sid: int,
                policy_id: int,
                env: Any,
                tracker: CombatRewardTracker,
                row: dict[str, Any],
                init_n_combats: int,
            ) -> bool:
                telem = env.combat_telemetry()
                if env.done or bool(row.get("bootstrap", False)) or len(telem) > init_n_combats:
                    return True
                owner = row.get("turn_owner")
                if owner == "enemy":
                    cbt = row["combat"]
                    plr = cbt["player"]
                    _fin, eff_turn, is_init, pots_used = tracker.on_enemy_decision(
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
                    ready_e_sids.append(sid)
                    ready_e_obs.append(obs)
                    return False
                else:
                    if not bool(row.get("is_combat", False)):
                        return True
                    tracker.on_player_step(True)
                    ready_p_sids[policy_id].append(sid)
                    ready_p_temps[policy_id].append(0.0)  # T_combat = 0.0 ALWAYS
                    ready_p_toks[policy_id].append(rsenv.tok_of(row["tok"]))
                    return False

            def finish_probe(pslot: _ProbeSlot) -> None:
                probe_slots.pop(pslot.sid, None)
                telem = pslot.env.combat_telemetry()
                if len(telem) > pslot.init_n_combats:
                    t = telem[pslot.init_n_combats]
                    won = bool(t["won"])
                    died = not won
                    hp_lost = int(t["player_hp_lost"])
                    pots_used = int(t["potions_used"])
                    valid = True
                else:
                    rm_end = pslot.env.rm()
                    died = bool(rm_end.is_over() and not rm_end.player_won)
                    hp_lost = max(0, pslot.pre_max_hp - int(rm_end.current_hp))
                    pots_used = 0
                    valid = False

                batch = probe_batches.get(pslot.state_uid)
                if batch is None:
                    return
                if valid:
                    batch.outcomes.append(
                        {
                            "enc_id": pslot.enc_id,
                            "enc_idx": encounter_to_id(pslot.enc_id),
                            "is_default": pslot.is_default,
                            "slot_idx": pslot.slot_idx,
                            "hp_lost": hp_lost,
                            "max_hp": pslot.pre_max_hp,
                            "potions_used": pots_used,
                            "died": died,
                            "danger": compute_danger_target(hp_lost, pslot.pre_max_hp, pots_used, died),
                        }
                    )
                batch.expected_n -= 1
                if batch.expected_n <= 0:
                    probe_batches.pop(pslot.state_uid, None)
                    has_def = any(o["is_default"] for o in batch.outcomes)
                    if has_def and len(batch.outcomes) >= 2:
                        completed_states.append(
                            {
                                "state_uid": batch.state_uid,
                                "run_uid": batch.run_uid,
                                "seed": batch.seed,
                                "character": batch.character,
                                "policy_id": batch.policy_id,
                                "t_macro": batch.t_macro,
                                "room_kind": batch.room_kind,
                                "act_index": batch.act_index,
                                "act_floor": batch.act_floor,
                                "total_floor": batch.total_floor,
                                "cursor": batch.cursor,
                                "state_np": batch.state_np,
                                "outcomes": batch.outcomes,
                            }
                        )

            def _launch_probe_batch(
                mslot: _MainSlot,
                move_act: dict[str, Any],
                *,
                room_kind: int,
                cursor: int,
                state_np: dict[str, np.ndarray],
                targets: list[tuple[int | None, str, bool]],
            ) -> None:
                pre_max_hp = max(1, int(mslot.rm.max_hp))
                init_n_cbt = len(mslot.rm.combat_telemetry())
                suid = alloc_state_uid()
                batch = _ProbeBatch(
                    state_uid=suid,
                    run_uid=mslot.run_uid,
                    seed=mslot.seed,
                    character=mslot.char,
                    policy_id=mslot.policy_id,
                    t_macro=mslot.t_macro,
                    room_kind=room_kind,
                    act_index=int(mslot.rm.act_index),
                    act_floor=int(mslot.rm.act_floor()),
                    total_floor=int(mslot.rm.total_floor()),
                    cursor=cursor,
                    state_np=state_np,
                    expected_n=0,
                )

                spawned_any = False
                for target_slot, enc_id, is_def in targets:
                    prm = mslot.rm.clone()
                    if not is_def:
                        assert target_slot is not None
                        if room_kind == ROOM_KIND_NORMAL:
                            ok = prm.swap_next_normal_encounter(int(target_slot))
                        else:
                            ok = prm.swap_next_elite_encounter(int(target_slot))
                        if not ok:
                            continue
                    prm.take_action(move_act)
                    if prm.phase() != "combat":
                        continue
                    penv = sts2_rs_em.E2eTrainEnv(
                        prm,
                        int(mslot.seed),
                        first_ooc=True,
                        encode=True,
                        priv_=False,
                        chars=True,
                        game_version="v0.111.0",
                        caps=PROBE_CAPS,
                    )
                    try:
                        prow = penv.reset()
                    except Exception:
                        continue
                    psid = alloc_probe_sid()
                    pslot = _ProbeSlot(
                        sid=psid,
                        state_uid=suid,
                        policy_id=mslot.policy_id,
                        enc_id=enc_id,
                        is_default=is_def,
                        slot_idx=cursor if target_slot is None else int(target_slot),
                        env=penv,
                        pre_max_hp=pre_max_hp,
                        init_n_combats=init_n_cbt,
                    )
                    probe_slots[psid] = pslot
                    batch.expected_n += 1
                    spawned_any = True
                    if emit_combat_row(psid, mslot.policy_id, penv, pslot.tracker, prow, init_n_cbt):
                        finish_probe(pslot)

                if spawned_any and batch.expected_n > 0:
                    probe_batches[suid] = batch
                elif spawned_any and batch.expected_n == 0:
                    has_def = any(o["is_default"] for o in batch.outcomes)
                    if has_def and len(batch.outcomes) >= 2:
                        completed_states.append(
                            {
                                "state_uid": batch.state_uid,
                                "run_uid": batch.run_uid,
                                "seed": batch.seed,
                                "character": batch.character,
                                "policy_id": batch.policy_id,
                                "t_macro": batch.t_macro,
                                "room_kind": batch.room_kind,
                                "act_index": batch.act_index,
                                "act_floor": batch.act_floor,
                                "total_floor": batch.total_floor,
                                "cursor": batch.cursor,
                                "state_np": batch.state_np,
                                "outcomes": batch.outcomes,
                            }
                        )

            def maybe_spawn_probes(mslot: _MainSlot, move_act: dict[str, Any]) -> None:
                sync_act_state(mslot)
                next_coord, ptype = _destination_node(mslot.rm, move_act)
                if ptype not in ("monster", "elite"):
                    return

                act_idx0 = int(mslot.rm.act_index) - 1
                gen_rooms = mslot.rm.generated_rooms()
                fi = mslot.rm.fair_intel()
                n_uc = int(fi["n_unique_cards"])

                if ptype == "monster":
                    if n_uc < FAIR_INTEL_MIN_CARDS:
                        return
                    cands = mslot.rm.eligible_ambush_candidates()
                    if not cands:
                        return
                    cursor = int(mslot.rm.monster_combats_this_act)
                    default_enc = str(gen_rooms[act_idx0]["normal"][cursor])
                    state_np = extract_ambush_state_from_rm_v2(
                        mslot.rm,
                        next_coord=next_coord,
                        room_kind=ROOM_KIND_NORMAL,
                        quota_rem=3,
                        max_quota=3,
                        elite_trump_avail=True,
                    )
                    targets: list[tuple[int | None, str, bool]] = [(None, default_enc, True)]
                    for slot_idx, enc_id in cands:
                        targets.append((int(slot_idx), str(enc_id), False))
                    _launch_probe_batch(
                        mslot,
                        move_act,
                        room_kind=ROOM_KIND_NORMAL,
                        cursor=cursor,
                        state_np=state_np,
                        targets=targets,
                    )

                elif ptype == "elite":
                    if n_uc < FAIR_INTEL_MIN_CARDS:
                        return
                    cands_e = mslot.rm.eligible_elite_ambush_candidates()
                    if not cands_e:
                        return
                    ecur = int(mslot.rm.elite_combats_this_act)
                    act_elites_q = gen_rooms[act_idx0].get("elite", [])
                    if ecur >= len(act_elites_q):
                        return
                    default_elite = str(act_elites_q[ecur])
                    state_np = extract_ambush_state_from_rm_v2(
                        mslot.rm,
                        next_coord=next_coord,
                        room_kind=ROOM_KIND_ELITE,
                        quota_rem=3,
                        max_quota=3,
                        elite_trump_avail=True,
                    )
                    targets_e: list[tuple[int | None, str, bool]] = [(None, default_elite, True)]
                    for slot_idx, eid in cands_e:
                        targets_e.append((int(slot_idx), str(eid), False))
                    _launch_probe_batch(
                        mslot,
                        move_act,
                        room_kind=ROOM_KIND_ELITE,
                        cursor=ecur,
                        state_np=state_np,
                        targets=targets_e,
                    )

            def enter_main_combat(mslot: _MainSlot) -> None:
                mslot.mode = "combat"
                mslot.pending_peek = None
                mslot.init_n_combats = len(mslot.rm.combat_telemetry())
                mslot.tracker.reset_combat_state()
                cbt_env = sts2_rs_em.E2eTrainEnv(
                    mslot.rm,
                    int(mslot.seed),
                    first_ooc=True,
                    encode=True,
                    priv_=False,
                    chars=True,
                    game_version="v0.111.0",
                    caps=MAIN_CAPS,
                )
                mslot.cbt_env = cbt_env
                try:
                    row = cbt_env.reset()
                except Exception:
                    main_slots.pop(mslot.sid, None)
                    done_main_sids.append(mslot.sid)
                    return
                if emit_combat_row(mslot.sid, mslot.policy_id, cbt_env, mslot.tracker, row, mslot.init_n_combats):
                    exit_main_combat(mslot)

            def exit_main_combat(mslot: _MainSlot) -> None:
                mslot.rm = mslot.cbt_env.rm()
                mslot.cbt_env = None
                mslot.tracker.reset_combat_state()
                sync_act_state(mslot)
                if mslot.rm.is_over():
                    main_slots.pop(mslot.sid, None)
                    done_main_sids.append(mslot.sid)
                    return
                if mslot.rm.phase() == "combat":
                    enter_main_combat(mslot)
                    return
                mslot.mode = "ooc"
                advance_main_ooc(mslot)

            def advance_main_ooc(mslot: _MainSlot) -> None:
                while True:
                    mslot.ooc_steps += 1
                    sync_act_state(mslot)
                    if mslot.rm.is_over() or mslot.ooc_steps > 2000:
                        main_slots.pop(mslot.sid, None)
                        done_main_sids.append(mslot.sid)
                        return
                    if mslot.rm.phase() == "combat":
                        enter_main_combat(mslot)
                        return
                    peek = mslot.driver.peek(mslot.rm)
                    kind = peek.kind
                    if kind == "terminal":
                        main_slots.pop(mslot.sid, None)
                        done_main_sids.append(mslot.sid)
                        return
                    elif kind == "forced":
                        f = peek.forced
                        act = f["action"]
                        akind = f["kind"]
                        if act.get("action") == "move":
                            maybe_spawn_probes(mslot, act)
                        try:
                            mslot.driver.apply(mslot.rm, act, akind)
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            return
                        continue
                    else:
                        mslot.pending_peek = peek
                        try:
                            st_enc = students[mslot.policy_id]
                            tok = st_enc.encode(mslot.driver, peek, mslot.rm)
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            return
                        ready_p_sids[mslot.policy_id].append(mslot.sid)
                        ready_p_temps[mslot.policy_id].append(mslot.t_macro)
                        ready_p_toks[mslot.policy_id].append(rsenv.tok_of(tok))
                        return

            # 1. Process player commands
            for sid, choice in player_cmds:
                if sid < 0:
                    pslot = probe_slots.get(sid)
                    if pslot is None:
                        continue
                    try:
                        row = pslot.env.step(int(choice))
                    except Exception:
                        finish_probe(pslot)
                        continue
                    if emit_combat_row(pslot.sid, pslot.policy_id, pslot.env, pslot.tracker, row, pslot.init_n_combats):
                        finish_probe(pslot)
                else:
                    mslot = main_slots.get(sid)
                    if mslot is None:
                        continue
                    if mslot.mode == "combat":
                        try:
                            row = mslot.cbt_env.step(int(choice))
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            continue
                        if emit_combat_row(mslot.sid, mslot.policy_id, mslot.cbt_env, mslot.tracker, row, mslot.init_n_combats):
                            exit_main_combat(mslot)
                    else:
                        peek = mslot.pending_peek
                        mslot.pending_peek = None
                        try:
                            ca = peek.class_action(int(choice))
                            act = ca["action"]
                            akind = ca["kind"]
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            continue
                        if act.get("action") == "move":
                            maybe_spawn_probes(mslot, act)
                        try:
                            mslot.driver.apply(mslot.rm, act, akind)
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            continue
                        advance_main_ooc(mslot)

            # 2. Process enemy commands
            for sid, choice in enemy_cmds:
                if sid < 0:
                    pslot = probe_slots.get(sid)
                    if pslot is None:
                        continue
                    try:
                        row = pslot.env.step_enemy(int(choice))
                    except Exception:
                        finish_probe(pslot)
                        continue
                    if emit_combat_row(pslot.sid, pslot.policy_id, pslot.env, pslot.tracker, row, pslot.init_n_combats):
                        finish_probe(pslot)
                else:
                    mslot = main_slots.get(sid)
                    if mslot is None or mslot.cbt_env is None:
                        continue
                    try:
                        row = mslot.cbt_env.step_enemy(int(choice))
                    except Exception:
                        main_slots.pop(mslot.sid, None)
                        done_main_sids.append(mslot.sid)
                        continue
                    if emit_combat_row(mslot.sid, mslot.policy_id, mslot.cbt_env, mslot.tracker, row, mslot.init_n_combats):
                        exit_main_combat(mslot)

            # 3. Open new main runs
            for sid, run_uid, seed, char, policy_id, t_macro in open_cmds:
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
                mslot = _MainSlot(
                    sid=sid,
                    run_uid=run_uid,
                    seed=seed,
                    char=char,
                    policy_id=policy_id,
                    t_macro=t_macro,
                    rm=rm,
                    driver=driver,
                )
                main_slots[sid] = mslot
                advance_main_ooc(mslot)

            player_rbs: dict[int, Any] = {}
            for pid in (POLICY_ALLCHAR, POLICY_IC60M):
                if ready_p_toks[pid]:
                    rb = T.row_batch(ready_p_toks[pid])
                    player_rbs[pid] = C.compact_rows(rb)
                else:
                    player_rbs[pid] = None

            enemy_batch = stack_enemy_obs(ready_e_obs) if ready_e_obs else None

            conn.send(
                (
                    "batch",
                    ready_p_sids,
                    ready_p_temps,
                    player_rbs,
                    ready_e_sids,
                    enemy_batch,
                    completed_states,
                    done_main_sids,
                    len(probe_slots),
                )
            )


def save_dataset_npz_v2(states: list[dict[str, Any]], out_path: pathlib.Path, meta: dict[str, Any]) -> None:
    """Pack unified Normal + Elite states & candidate combat outcomes into compact `.npz`."""
    n_states = len(states)
    char_id = np.zeros(n_states, dtype=np.int64)
    room_kind = np.zeros(n_states, dtype=np.int8)
    policy_id = np.zeros(n_states, dtype=np.int8)
    scalars = np.zeros((n_states, SCALAR_DIM), dtype=np.float32)
    card_ids = np.zeros((n_states, MAX_INTEL_CARDS), dtype=np.int16)
    card_feats = np.zeros((n_states, MAX_INTEL_CARDS, CARD_FEAT_DIM), dtype=np.float32)
    card_mask = np.zeros((n_states, MAX_INTEL_CARDS), dtype=np.bool_)
    relic_ids = np.zeros((n_states, MAX_INTEL_RELICS), dtype=np.int16)
    relic_feats = np.zeros((n_states, MAX_INTEL_RELICS, RELIC_FEAT_DIM), dtype=np.float32)
    relic_mask = np.zeros((n_states, MAX_INTEL_RELICS), dtype=np.bool_)

    run_uid = np.zeros(n_states, dtype=np.int64)
    seed = np.zeros(n_states, dtype=np.int64)
    act_index = np.zeros(n_states, dtype=np.int8)
    act_floor = np.zeros(n_states, dtype=np.int16)
    total_floor = np.zeros(n_states, dtype=np.int16)
    cursor = np.zeros(n_states, dtype=np.int16)
    t_macro = np.zeros(n_states, dtype=np.float32)

    cand_ptr = np.zeros(n_states + 1, dtype=np.int64)
    c_enc_idx: list[int] = []
    c_is_default: list[bool] = []
    c_hp_lost: list[int] = []
    c_max_hp: list[int] = []
    c_potions: list[int] = []
    c_died: list[bool] = []
    c_danger: list[float] = []

    for i, st in enumerate(states):
        snp = st["state_np"]
        char_id[i] = int(snp["char_id"])
        room_kind[i] = int(st["room_kind"])
        policy_id[i] = int(st["policy_id"])
        scalars[i] = snp["scalars"]
        card_ids[i] = snp["card_ids"].astype(np.int16)
        card_feats[i] = snp["card_feats"]
        card_mask[i] = snp["card_mask"]
        relic_ids[i] = snp["relic_ids"].astype(np.int16)
        relic_feats[i] = snp["relic_feats"]
        relic_mask[i] = snp["relic_mask"]

        run_uid[i] = int(st["run_uid"])
        seed[i] = int(st["seed"])
        act_index[i] = int(st["act_index"])
        act_floor[i] = int(st["act_floor"])
        total_floor[i] = int(st["total_floor"])
        cursor[i] = int(st["cursor"])
        t_macro[i] = float(st["t_macro"])

        outs = sorted(st["outcomes"], key=lambda o: (0 if o["is_default"] else 1, o["slot_idx"]))
        for o in outs:
            c_enc_idx.append(int(o["enc_idx"]))
            c_is_default.append(bool(o["is_default"]))
            c_hp_lost.append(int(o["hp_lost"]))
            c_max_hp.append(int(o["max_hp"]))
            c_potions.append(int(o["potions_used"]))
            c_died.append(bool(o["died"]))
            c_danger.append(float(o["danger"]))
        cand_ptr[i + 1] = len(c_enc_idx)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    np.savez_compressed(
        out_path,
        char_id=char_id,
        room_kind=room_kind,
        policy_id=policy_id,
        scalars=scalars,
        card_ids=card_ids,
        card_feats=card_feats,
        card_mask=card_mask,
        relic_ids=relic_ids,
        relic_feats=relic_feats,
        relic_mask=relic_mask,
        run_uid=run_uid,
        seed=seed,
        act_index=act_index,
        act_floor=act_floor,
        total_floor=total_floor,
        cursor=cursor,
        t_macro=t_macro,
        cand_ptr=cand_ptr,
        cand_enc_idx=np.array(c_enc_idx, dtype=np.int16),
        cand_is_default=np.array(c_is_default, dtype=np.bool_),
        cand_hp_lost=np.array(c_hp_lost, dtype=np.int16),
        cand_max_hp=np.array(c_max_hp, dtype=np.int16),
        cand_potions=np.array(c_potions, dtype=np.int8),
        cand_died=np.array(c_died, dtype=np.bool_),
        cand_danger=np.array(c_danger, dtype=np.float32),
    )

    meta_path = out_path.with_name(out_path.stem + "_meta.json")
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--target-states", type=int, default=6500)
    ap.add_argument("--seeds", type=int, default=0, help="Optional max runs to open (for smoke tests; 0 = unlimited)")
    ap.add_argument("--n-workers", type=int, default=8)
    ap.add_argument("--max-main-open", type=int, default=32)
    ap.add_argument("--seed", type=int, default=20260501)
    ap.add_argument("--out", type=str, default=str(AMBUSH_V2_DIR / "matchup_dataset_v0_2_0.npz"))
    args = ap.parse_args()

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    has_ic60m = IC60M_WEIGHTS_PATH.exists()
    print(
        f"[Collect v0.2.0] device={device} | allchar={WEIGHTS_PATH.name} | "
        f"ic_60m={'FOUND (' + str(IC60M_WEIGHTS_PATH) + ')' if has_ic60m else 'ABSENT (fallback: allchar greedy+temp)'}",
        flush=True,
    )

    player_models: dict[int, Any] = {}
    player_models[POLICY_ALLCHAR], _ = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    if has_ic60m:
        player_models[POLICY_IC60M], _ = load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device)
    enemy_model = load_enemiesmind_best(CKPT_BEST_PATH, device=device)

    n_workers = max(1, min(args.n_workers, args.seeds if args.seeds > 0 else args.n_workers))
    ctx = mp.get_context("spawn")
    procs: list[Any] = []
    conns: list[Any] = []
    for wid in range(n_workers):
        pc, cc = ctx.Pipe(duplex=True)
        p = ctx.Process(
            target=_collect_worker_loop,
            args=(cc, wid, str(WEIGHTS_PATH), str(IC60M_WEIGHTS_PATH) if has_ic60m else None),
            daemon=True,
        )
        p.start()
        cc.close()
        procs.append(p)
        conns.append(pc)

    rng = random.Random(args.seed)
    used_seeds: set[int] = set()
    next_main_sid = 1
    next_run_uid = 1
    slot_owner: dict[int, int] = {}
    active_main_per_w = [0] * n_workers
    active_probes_per_w = [0] * n_workers
    n_active_main = 0
    runs_opened = 0

    # Diverse policy schedule: allchar greedy + allchar temp + (ic_60m greedy + ic_60m temp if present)
    schedule: list[tuple[str, int, float]] = []
    for idx_c, ch in enumerate(CHARACTERS):
        schedule.append((ch, POLICY_ALLCHAR, 0.0 if idx_c % 2 == 0 else 0.8))
    for idx_c, ch in enumerate(CHARACTERS):
        schedule.append((ch, POLICY_ALLCHAR, 0.8 if idx_c % 2 == 0 else 0.0))
    if has_ic60m:
        schedule.append(("Ironclad", POLICY_IC60M, 0.0))
        schedule.append(("Ironclad", POLICY_IC60M, 0.7))
        schedule.append(("Ironclad", POLICY_IC60M, 0.0))
        schedule.append(("Ironclad", POLICY_IC60M, 0.7))

    def sample_run() -> tuple[int, str, int, float]:
        while True:
            s = rng.randint(TRAIN_SEED_MIN, TRAIN_SEED_MAX)
            assert not (EVAL_SEED_START <= s <= EVAL_SEED_END), f"Held-out seed overlap: {s}"
            if s not in used_seeds:
                used_seeds.add(s)
                break
        char, pid, t_macro = schedule[(next_run_uid - 1) % len(schedule)]
        return s, char, pid, t_macro

    def assign_opens(draining: bool) -> list[list[tuple[int, int, int, str, int, float]]]:
        nonlocal next_main_sid, next_run_uid, n_active_main, runs_opened
        per_w: list[list[tuple[int, int, int, str, int, float]]] = [[] for _ in range(n_workers)]
        if draining:
            return per_w
        max_open = min(args.max_main_open, args.seeds) if args.seeds > 0 else args.max_main_open
        while n_active_main < max_open:
            if args.seeds > 0 and runs_opened >= args.seeds:
                break
            w = min(range(n_workers), key=lambda i: active_main_per_w[i] * 8 + active_probes_per_w[i])
            if active_probes_per_w[w] > 48:
                break
            seed, char, pid, t_macro = sample_run()
            sid = next_main_sid
            next_main_sid += 1
            ruid = next_run_uid
            next_run_uid += 1
            runs_opened += 1
            slot_owner[sid] = w
            active_main_per_w[w] += 1
            n_active_main += 1
            per_w[w].append((sid, ruid, seed, char, pid, t_macro))
        return per_w

    t0 = time.perf_counter()
    last_log = t0
    states: list[dict[str, Any]] = []
    total_combats = 0
    total_runs_done = 0

    p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(n_workers)]
    e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(n_workers)]
    open_cmds = assign_opens(draining=False)

    try:
        with torch.inference_mode():
            while True:
                if len(states) >= args.target_states:
                    break
                if args.seeds > 0 and runs_opened >= args.seeds and n_active_main == 0 and sum(active_probes_per_w) == 0:
                    break

                active_w = []
                for w in range(n_workers):
                    if p_cmds[w] or e_cmds[w] or open_cmds[w]:
                        conns[w].send(("step", p_cmds[w], e_cmds[w], open_cmds[w]))
                        active_w.append(w)

                if not active_w:
                    draining = (len(states) >= args.target_states) or (args.seeds > 0 and runs_opened >= args.seeds)
                    open_cmds = assign_opens(draining=draining)
                    if not any(open_cmds):
                        break
                    continue

                p_sids_by_pol: dict[int, list[int]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}
                p_temps_by_pol: dict[int, list[float]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}
                p_rbs_by_pol: dict[int, list[dict[str, np.ndarray]]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}
                p_owners_by_pol: dict[int, list[int]] = {POLICY_ALLCHAR: [], POLICY_IC60M: []}

                e_sids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []
                e_owners: list[int] = []

                for w in active_w:
                    (
                        _,
                        rp_sids,
                        rp_temps,
                        p_rbs,
                        re_sids,
                        e_batch,
                        comp_states,
                        done_mains,
                        n_probes_w,
                    ) = conns[w].recv()
                    active_probes_per_w[w] = int(n_probes_w)
                    for pid in (POLICY_ALLCHAR, POLICY_IC60M):
                        if p_rbs[pid] is not None:
                            p_sids_by_pol[pid].extend(rp_sids[pid])
                            p_temps_by_pol[pid].extend(rp_temps[pid])
                            p_rbs_by_pol[pid].append(p_rbs[pid])
                            p_owners_by_pol[pid].extend([w] * len(rp_sids[pid]))
                    if e_batch is not None:
                        e_sids.extend(re_sids)
                        e_batches.append(e_batch)
                        e_owners.extend([w] * len(re_sids))
                    for st in comp_states:
                        states.append(st)
                        total_combats += len(st["outcomes"])
                    for msid in done_mains:
                        owner = slot_owner.pop(msid, w)
                        active_main_per_w[owner] -= 1
                        n_active_main -= 1
                        total_runs_done += 1

                p_cmds = [[] for _ in range(n_workers)]
                e_cmds = [[] for _ in range(n_workers)]

                if e_sids:
                    merged_e = concat_enemy_obs_batches(e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    acts_t, _, _, _ = enemy_model.get_action_and_value(obs_t, greedy=True)
                    for sid, w, act in zip(e_sids, e_owners, acts_t.cpu().tolist(), strict=True):
                        e_cmds[w].append((sid, int(act)))

                for pid in (POLICY_ALLCHAR, POLICY_IC60M):
                    if p_sids_by_pol[pid]:
                        rbs = p_rbs_by_pol[pid]
                        merged_p = (
                            rbs[0]
                            if len(rbs) == 1
                            else {k: np.concatenate([b[k] for b in rbs], axis=0) for k in rbs[0]}
                        )
                        p_choices = select_allchar_actions(
                            player_models[pid], merged_p, p_temps_by_pol[pid], device=device, use_amp=True
                        )
                        for sid, w, ch in zip(p_sids_by_pol[pid], p_owners_by_pol[pid], p_choices, strict=True):
                            p_cmds[w].append((sid, int(ch)))

                draining = (len(states) >= args.target_states) or (args.seeds > 0 and runs_opened >= args.seeds)
                open_cmds = assign_opens(draining=draining)

                now = time.perf_counter()
                if now - last_log >= 15.0:
                    dt = now - t0
                    n_norm = sum(1 for s in states if s["room_kind"] == ROOM_KIND_NORMAL)
                    n_elite = sum(1 for s in states if s["room_kind"] == ROOM_KIND_ELITE)
                    print(
                        f"  [{dt:5.1f}s] states={len(states)}/{args.target_states} "
                        f"(norm={n_norm}, elite={n_elite}) | combats={total_combats} ({total_combats / max(dt, 1e-6):.1f}/s) | "
                        f"runs_done={total_runs_done} | probes={sum(active_probes_per_w)}",
                        flush=True,
                    )
                    last_log = now
    finally:
        for c in conns:
            try:
                c.send(("stop",))
            except Exception:
                pass
            c.close()
        for p in procs:
            p.join(timeout=5)
            if p.is_alive():
                p.kill()

    wall_s = time.perf_counter() - t0
    by_char = Counter(s["character"] for s in states)
    by_act = Counter(int(s["act_index"]) for s in states)
    by_room = Counter("elite" if s["room_kind"] == ROOM_KIND_ELITE else "normal" for s in states)
    by_policy = Counter(POLICY_NAMES.get(int(s["policy_id"]), str(s["policy_id"])) for s in states)
    by_tmacro = Counter(float(s["t_macro"]) for s in states)
    n_runs_unique = len({s["run_uid"] for s in states})

    spreads, def_hps, max_hps = [], [], []
    for st in states:
        hps = [o["hp_lost"] for o in st["outcomes"]]
        spreads.append(max(hps) - min(hps))
        for o in st["outcomes"]:
            if o["is_default"]:
                def_hps.append(o["hp_lost"])
        max_hps.append(max(hps))

    meta = {
        "version": "0.2.0",
        "n_states": len(states),
        "n_normal_states": int(by_room.get("normal", 0)),
        "n_elite_states": int(by_room.get("elite", 0)),
        "n_labeled_combats": total_combats,
        "avg_candidates_per_state": total_combats / max(1, len(states)),
        "n_unique_runs": n_runs_unique,
        "runs_completed": total_runs_done,
        "ic60m_used": has_ic60m,
        "wall_s": wall_s,
        "combats_per_s": total_combats / max(wall_s, 1e-6),
        "seed_range": [TRAIN_SEED_MIN, TRAIN_SEED_MAX],
        "heldout_overlap": sum(1 for s in states if EVAL_SEED_START <= s["seed"] <= EVAL_SEED_END),
        "by_room_kind": dict(sorted(by_room.items())),
        "by_policy": dict(sorted(by_policy.items())),
        "by_character": dict(sorted(by_char.items())),
        "by_act": {str(k): v for k, v in sorted(by_act.items())},
        "by_t_macro": {str(k): v for k, v in sorted(by_tmacro.items())},
        "mean_hp_spread": float(np.mean(spreads)) if spreads else 0.0,
        "mean_default_hp_lost": float(np.mean(def_hps)) if def_hps else 0.0,
        "mean_oracle_hp_lost": float(np.mean(max_hps)) if max_hps else 0.0,
    }
    assert meta["heldout_overlap"] == 0, "CRITICAL: Held-out seed overlap detected!"

    out_path = pathlib.Path(args.out)
    save_dataset_npz_v2(states, out_path, meta)
    print(
        f"[Collect v0.2.0 DONE] {len(states)} states (normal={meta['n_normal_states']}, elite={meta['n_elite_states']}), "
        f"{total_combats} combats in {wall_s:.1f}s ({meta['combats_per_s']:.1f} cbts/s) | "
        f"policies={meta['by_policy']} | mean HP spread={meta['mean_hp_spread']:.2f} | "
        f"saved -> {out_path} ({out_path.stat().st_size / 1024.0 / 1024.0:.2f} MB)",
        flush=True,
    )


if __name__ == "__main__":
    main()
