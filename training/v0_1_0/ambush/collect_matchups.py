"""Step 2: Natural Offline Matchup Dataset Collection (`0 CU`, ~40K–45K labeled combats).

Uses an 8-worker spawn `Pipe` pool driving `sts2_rs_em` across all 5 characters
(train seeds `10_000_000..150_000_000`, strictly disjoint from held-out `160_000_000..160_000_099`):
  - Player: frozen `allchar.e2ew` (`50%` greedy `T_macro=0.0, T_combat=0.0` +
            `50%` off-meta natural drafts `T_macro=0.8, T_combat=0.0`).
            `ic_60m_ema0996.e2ew` is strictly UNSEEN.
  - Enemy:  frozen `stage1c/best_heldout.pt` (`EnemiesMindNet`, greedy, `FairIntel ON`).
  - At every eligible Regular Normal room (`FairIntel >= 5C`, `cursor >= num_weak`),
    clones `RunManager` before entering the room and simulates EVERY remaining eligible
    candidate encounter plus the default slot `cur` (`1 + len(cands)` combats per state).
  - Saves compact `matchup_dataset.npz` + `matchup_dataset_meta.json` under
    `runs/enemiesmind_v0_1_0/ambush/`.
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
    FAIR_INTEL_MIN_CARDS,
    MAX_INTEL_CARDS,
    MAX_INTEL_RELICS,
    SCALAR_DIM,
    compute_danger_target,
    encounter_to_id,
    extract_ambush_state_from_rm,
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
    t_macro: float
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
    t_macro: float
    rm: Any
    driver: Any
    mode: str = "ooc"  # "ooc" | "combat"
    pending_peek: Any = None
    cbt_env: Any = None
    init_n_combats: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)
    ooc_steps: int = 0


def _collect_worker_loop(conn: Any, worker_id: int, weights_path_str: str) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (str(PYCLI_PYTHON), str(STAGE1C_DIR), str(AMBUSH_DIR)):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    import sts2_rs_em

    student = sts2_rs_em.E2eStudent(weights_path_str)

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

            ready_p_sids: list[int] = []
            ready_p_temps: list[float] = []
            ready_p_toks: list[Any] = []

            ready_e_sids: list[int] = []
            ready_e_obs: list[dict[str, np.ndarray]] = []

            completed_states: list[dict[str, Any]] = []
            done_main_sids: list[int] = []

            def emit_combat_row(
                sid: int,
                env: Any,
                tracker: CombatRewardTracker,
                row: dict[str, Any],
                is_probe: bool,
                init_n_combats: int,
            ) -> bool:
                """Handle one combat env row. Returns True if the single combat has finished."""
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
                    ready_p_sids.append(sid)
                    ready_p_temps.append(0.0)  # T_combat = 0.0 ALWAYS!
                    ready_p_toks.append(rsenv.tok_of(row["tok"]))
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
                    # Cap or error fallback — mark invalid so we skip corrupted outcomes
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
                    # Only emit state if default + at least 1 candidate completed cleanly
                    has_def = any(o["is_default"] for o in batch.outcomes)
                    if has_def and len(batch.outcomes) >= 2:
                        completed_states.append(
                            {
                                "state_uid": batch.state_uid,
                                "run_uid": batch.run_uid,
                                "seed": batch.seed,
                                "character": batch.character,
                                "t_macro": batch.t_macro,
                                "act_index": batch.act_index,
                                "act_floor": batch.act_floor,
                                "total_floor": batch.total_floor,
                                "cursor": batch.cursor,
                                "state_np": batch.state_np,
                                "outcomes": batch.outcomes,
                            }
                        )

            def maybe_spawn_probes(mslot: _MainSlot, move_act: dict[str, Any]) -> None:
                next_coord, ptype = _destination_node(mslot.rm, move_act)
                if ptype != "monster":
                    return
                fi = mslot.rm.fair_intel()
                if int(fi["n_unique_cards"]) < FAIR_INTEL_MIN_CARDS:
                    return
                cands = mslot.rm.eligible_ambush_candidates()
                if not cands:
                    return

                act_idx0 = int(mslot.rm.act_index) - 1
                cursor = int(mslot.rm.monster_combats_this_act)
                gen_rooms = mslot.rm.generated_rooms()
                default_enc = str(gen_rooms[act_idx0]["normal"][cursor])
                state_np = extract_ambush_state_from_rm(
                    mslot.rm,
                    next_coord=next_coord,
                    quota_rem=3,
                    max_quota=3,
                )
                pre_max_hp = max(1, int(mslot.rm.max_hp))
                init_n_cbt = len(mslot.rm.combat_telemetry())

                targets: list[tuple[int | None, str, bool]] = [(None, default_enc, True)]
                for slot_idx, enc_id in cands:
                    targets.append((int(slot_idx), str(enc_id), False))

                suid = alloc_state_uid()
                batch = _ProbeBatch(
                    state_uid=suid,
                    run_uid=mslot.run_uid,
                    seed=mslot.seed,
                    character=mslot.char,
                    t_macro=mslot.t_macro,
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
                    if target_slot is not None:
                        ok = prm.swap_next_normal_encounter(target_slot)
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
                    if emit_combat_row(psid, penv, pslot.tracker, prow, True, init_n_cbt):
                        finish_probe(pslot)

                if spawned_any and batch.expected_n > 0:
                    probe_batches[suid] = batch
                elif spawned_any and batch.expected_n == 0:
                    # All probes finished immediately (unlikely)
                    has_def = any(o["is_default"] for o in batch.outcomes)
                    if has_def and len(batch.outcomes) >= 2:
                        completed_states.append(
                            {
                                "state_uid": batch.state_uid,
                                "run_uid": batch.run_uid,
                                "seed": batch.seed,
                                "character": batch.character,
                                "t_macro": batch.t_macro,
                                "act_index": batch.act_index,
                                "act_floor": batch.act_floor,
                                "total_floor": batch.total_floor,
                                "cursor": batch.cursor,
                                "state_np": batch.state_np,
                                "outcomes": batch.outcomes,
                            }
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
                if emit_combat_row(mslot.sid, cbt_env, mslot.tracker, row, False, mslot.init_n_combats):
                    exit_main_combat(mslot)

            def exit_main_combat(mslot: _MainSlot) -> None:
                mslot.rm = mslot.cbt_env.rm()
                mslot.cbt_env = None
                mslot.tracker.reset_combat_state()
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
                        # Decision
                        mslot.pending_peek = peek
                        try:
                            tok = student.encode(mslot.driver, peek, mslot.rm)
                        except Exception:
                            main_slots.pop(mslot.sid, None)
                            done_main_sids.append(mslot.sid)
                            return
                        ready_p_sids.append(mslot.sid)
                        ready_p_temps.append(mslot.t_macro)
                        ready_p_toks.append(rsenv.tok_of(tok))
                        return

            # 1. Process player commands (both main runs and probes)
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
                    if emit_combat_row(pslot.sid, pslot.env, pslot.tracker, row, True, pslot.init_n_combats):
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
                        if emit_combat_row(mslot.sid, mslot.cbt_env, mslot.tracker, row, False, mslot.init_n_combats):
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

            # 2. Process enemy commands (both main runs and probes)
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
                    if emit_combat_row(pslot.sid, pslot.env, pslot.tracker, row, True, pslot.init_n_combats):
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
                    if emit_combat_row(mslot.sid, mslot.cbt_env, mslot.tracker, row, False, mslot.init_n_combats):
                        exit_main_combat(mslot)

            # 3. Open new main runs
            for sid, run_uid, seed, char, t_macro in open_cmds:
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
                    t_macro=t_macro,
                    rm=rm,
                    driver=driver,
                )
                main_slots[sid] = mslot
                advance_main_ooc(mslot)

            player_rb = T.row_batch(ready_p_toks) if ready_p_toks else None
            if player_rb is not None:
                player_rb = C.compact_rows(player_rb)
            enemy_batch = stack_enemy_obs(ready_e_obs) if ready_e_obs else None

            conn.send(
                (
                    "batch",
                    ready_p_sids,
                    ready_p_temps,
                    player_rb,
                    ready_e_sids,
                    enemy_batch,
                    completed_states,
                    done_main_sids,
                    len(probe_slots),
                )
            )


def save_dataset_npz(states: list[dict[str, Any]], out_path: pathlib.Path, meta: dict[str, Any]) -> None:
    """Pack collected states & candidate combat outcomes into compact `.npz`."""
    n_states = len(states)
    char_id = np.zeros(n_states, dtype=np.int64)
    scalars = np.zeros((n_states, SCALAR_DIM), dtype=np.float32)
    card_ids = np.zeros((n_states, MAX_INTEL_CARDS), dtype=np.int16)
    card_feats = np.zeros((n_states, MAX_INTEL_CARDS, 2), dtype=np.float32)
    card_mask = np.zeros((n_states, MAX_INTEL_CARDS), dtype=np.bool_)
    relic_ids = np.zeros((n_states, MAX_INTEL_RELICS), dtype=np.int16)
    relic_feats = np.zeros((n_states, MAX_INTEL_RELICS, 1), dtype=np.float32)
    relic_mask = np.zeros((n_states, MAX_INTEL_RELICS), dtype=np.bool_)

    run_uid = np.zeros(n_states, dtype=np.int64)
    seed = np.zeros(n_states, dtype=np.int64)
    act_index = np.zeros(n_states, dtype=np.int8)
    act_floor = np.zeros(n_states, dtype=np.int16)
    total_floor = np.zeros(n_states, dtype=np.int16)
    cursor = np.zeros(n_states, dtype=np.int16)
    t_macro = np.zeros(n_states, dtype=np.float32)

    # Flattened candidate combat arrays with CSR pointers `cand_ptr[i]..cand_ptr[i+1]`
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

        # Put default outcome first for deterministic indexing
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
    ap.add_argument("--target-states", type=int, default=5000)
    ap.add_argument("--n-workers", type=int, default=8)
    ap.add_argument("--max-main-open", type=int, default=32)
    ap.add_argument("--seed", type=int, default=20260401)
    ap.add_argument("--out", type=str, default=str(AMBUSH_DIR / "matchup_dataset.npz"))
    args = ap.parse_args()

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    print(f"[Collect] Loading allchar.e2ew + stage1c/best_heldout.pt on {device}...", flush=True)
    allchar_model, _ = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    enemy_model = load_enemiesmind_best(CKPT_BEST_PATH, device=device)

    ctx = mp.get_context("spawn")
    procs: list[Any] = []
    conns: list[Any] = []
    for wid in range(args.n_workers):
        pc, cc = ctx.Pipe(duplex=True)
        p = ctx.Process(target=_collect_worker_loop, args=(cc, wid, str(WEIGHTS_PATH)), daemon=True)
        p.start()
        cc.close()
        procs.append(p)
        conns.append(pc)

    rng = random.Random(args.seed)
    used_seeds: set[int] = set()
    next_main_sid = 1
    next_run_uid = 1
    slot_owner: dict[int, int] = {}
    active_main_per_w = [0] * args.n_workers
    active_probes_per_w = [0] * args.n_workers
    n_active_main = 0

    def sample_run() -> tuple[int, str, float]:
        while True:
            s = rng.randint(TRAIN_SEED_MIN, TRAIN_SEED_MAX)
            assert not (EVAL_SEED_START <= s <= EVAL_SEED_END), f"Held-out seed overlap: {s}"
            if s not in used_seeds:
                used_seeds.add(s)
                break
        char = CHARACTERS[(next_run_uid - 1) % len(CHARACTERS)]
        t_macro = 0.0 if (next_run_uid % 2 == 1) else 0.8
        return s, char, t_macro

    def assign_opens(draining: bool) -> list[list[tuple[int, int, int, str, float]]]:
        nonlocal next_main_sid, next_run_uid, n_active_main
        per_w: list[list[tuple[int, int, int, str, float]]] = [[] for _ in range(args.n_workers)]
        if draining:
            return per_w
        # Balance main runs across workers, avoiding opening on workers with heavy probe backlogs
        while n_active_main < args.max_main_open:
            w = min(range(args.n_workers), key=lambda i: active_main_per_w[i] * 8 + active_probes_per_w[i])
            if active_probes_per_w[w] > 48:
                break
            seed, char, t_macro = sample_run()
            sid = next_main_sid
            next_main_sid += 1
            ruid = next_run_uid
            next_run_uid += 1
            slot_owner[sid] = w
            active_main_per_w[w] += 1
            n_active_main += 1
            per_w[w].append((sid, ruid, seed, char, t_macro))
        return per_w

    t0 = time.perf_counter()
    last_log = t0
    states: list[dict[str, Any]] = []
    total_combats = 0
    total_runs_done = 0

    p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(args.n_workers)]
    e_cmds: list[list[tuple[int, int]]] = [[] for _ in range(args.n_workers)]
    open_cmds = assign_opens(draining=False)

    try:
        with torch.inference_mode():
            while len(states) < args.target_states:
                active_w = []
                for w in range(args.n_workers):
                    if p_cmds[w] or e_cmds[w] or open_cmds[w]:
                        conns[w].send(("step", p_cmds[w], e_cmds[w], open_cmds[w]))
                        active_w.append(w)

                if not active_w:
                    open_cmds = assign_opens(draining=False)
                    continue

                p_sids: list[int] = []
                p_temps: list[float] = []
                p_rbs: list[dict[str, np.ndarray]] = []
                e_sids: list[int] = []
                e_batches: list[dict[str, np.ndarray]] = []
                p_owners: list[int] = []
                e_owners: list[int] = []

                for w in active_w:
                    (
                        _,
                        rp_sids,
                        rp_temps,
                        p_rb,
                        re_sids,
                        e_batch,
                        comp_states,
                        done_mains,
                        n_probes_w,
                    ) = conns[w].recv()
                    active_probes_per_w[w] = int(n_probes_w)
                    if p_rb is not None:
                        p_sids.extend(rp_sids)
                        p_temps.extend(rp_temps)
                        p_rbs.append(p_rb)
                        p_owners.extend([w] * len(rp_sids))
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

                p_cmds = [[] for _ in range(args.n_workers)]
                e_cmds = [[] for _ in range(args.n_workers)]

                if e_sids:
                    merged_e = concat_enemy_obs_batches(e_batches)
                    obs_t = enemy_obs_to_torch(merged_e, device)
                    acts_t, _, _, _ = enemy_model.get_action_and_value(obs_t, greedy=True)
                    for sid, w, act in zip(e_sids, e_owners, acts_t.cpu().tolist(), strict=True):
                        e_cmds[w].append((sid, int(act)))

                if p_sids:
                    merged_p = (
                        p_rbs[0]
                        if len(p_rbs) == 1
                        else {k: np.concatenate([b[k] for b in p_rbs], axis=0) for k in p_rbs[0]}
                    )
                    p_choices = select_allchar_actions(allchar_model, merged_p, p_temps, device=device, use_amp=True)
                    for sid, w, ch in zip(p_sids, p_owners, p_choices, strict=True):
                        p_cmds[w].append((sid, int(ch)))

                open_cmds = assign_opens(draining=(len(states) >= args.target_states))

                now = time.perf_counter()
                if now - last_log >= 15.0:
                    dt = now - t0
                    by_act = Counter(s["act_index"] for s in states)
                    print(
                        f"  [{dt:5.1f}s] states={len(states)}/{args.target_states} | "
                        f"combats={total_combats} ({total_combats / max(dt, 1e-6):.1f}/s) | "
                        f"runs_done={total_runs_done} | probes={sum(active_probes_per_w)} | "
                        f"acts={dict(sorted(by_act.items()))}",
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
    by_tmacro = Counter(float(s["t_macro"]) for s in states)
    n_runs_unique = len({s["run_uid"] for s in states})

    # Compute empirical oracle spread stats
    spreads = []
    def_hps = []
    max_hps = []
    for st in states:
        hps = [o["hp_lost"] for o in st["outcomes"]]
        spreads.append(max(hps) - min(hps))
        for o in st["outcomes"]:
            if o["is_default"]:
                def_hps.append(o["hp_lost"])
        max_hps.append(max(hps))

    meta = {
        "n_states": len(states),
        "n_labeled_combats": total_combats,
        "avg_candidates_per_state": total_combats / max(1, len(states)),
        "n_unique_runs": n_runs_unique,
        "runs_completed": total_runs_done,
        "wall_s": wall_s,
        "combats_per_s": total_combats / max(wall_s, 1e-6),
        "seed_range": [TRAIN_SEED_MIN, TRAIN_SEED_MAX],
        "heldout_overlap": sum(1 for s in states if EVAL_SEED_START <= s["seed"] <= EVAL_SEED_END),
        "by_character": dict(sorted(by_char.items())),
        "by_act": {str(k): v for k, v in sorted(by_act.items())},
        "by_t_macro": {str(k): v for k, v in sorted(by_tmacro.items())},
        "mean_hp_spread": float(np.mean(spreads)) if spreads else 0.0,
        "mean_default_hp_lost": float(np.mean(def_hps)) if def_hps else 0.0,
        "mean_oracle_hp_lost": float(np.mean(max_hps)) if max_hps else 0.0,
    }
    assert meta["heldout_overlap"] == 0, "CRITICAL: Held-out seed overlap detected!"

    out_path = pathlib.Path(args.out)
    save_dataset_npz(states, out_path, meta)
    print(
        f"[Collect DONE] {len(states)} states, {total_combats} combats in {wall_s:.1f}s "
        f"({meta['combats_per_s']:.1f} cbts/s) | mean HP spread={meta['mean_hp_spread']:.2f} "
        f"(default={meta['mean_default_hp_lost']:.2f} vs oracle={meta['mean_oracle_hp_lost']:.2f}) | "
        f"saved -> {out_path} ({out_path.stat().st_size / 1024.0 / 1024.0:.2f} MB)",
        flush=True,
    )


if __name__ == "__main__":
    main()
