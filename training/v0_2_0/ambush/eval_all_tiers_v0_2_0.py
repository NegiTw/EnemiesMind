"""All-Tier Paired-Seed Benchmark (`Kasual`, `Normal`, `Hardcore`) for EnemiesMind v0.2.0.

Evaluates 5 arms on 100% identical paired held-out seeds (`160_000_000..`) across two suites:
  - Suite A (`allchar` @ A10): 5 characters x `--n-per-char` (default 100 -> N=500)
  - Suite B (`ic_60m`  @ A3):  Ironclad     x `--ic-n`       (default 100 -> N=100)

5 Paired-Seed Arms (exact in-game `ModConfig.cs` + `MoveInterceptPatch.cs` + `AmbushDirectorPatch.cs` parity):
  1. `vanilla`         : Original STS2 monster AI (no CycleBag override, no Ambush, no Lookahead).
  2. `random_bag`      : Uniform random legal move strictly within the monster's Fair Cycle-Bag.
  3. `kasual_v0_2_0`   : Kasual (Tier 0, `T=3.0`): Normal Ambush (`max 1/Act`, `cd 2`, `margin 0.12`,
                         `tau_scale 1.25`, `FairIntel >= 5C`), Elite Ambush OFF, Lookahead OFF
                         (pure lightweight Raw Neural on all rooms).
  4. `normal_v0_2_0`   : Normal (Tier 1, `T=1.25`): Normal Ambush (`max 2/Act`, `cd 2`, `margin 0.08`,
                         `tau_scale 1.05`, `FairIntel >= 5C`), Elite Ambush `1x/Run` Trump Card
                         (`FairIntel >= 10C`, Act margins `0.28/0.20/0.12`, same-Act Normal forfeit),
                         1-Ply Lookahead (`K=4, tau=0.40`, `FairIntel >= 5C`) on Elite + Boss + Ambushed Normal.
  5. `hardcore_v0_2_0` : Hardcore (Tier 2, `T=0.0`): Normal Ambush (`max 3/Act`, `cd 1`, `margin 0.055`,
                         `tau_scale 0.78`, `FairIntel >= 5C`), Elite Ambush `1x/Run` Trump Card
                         (`FairIntel >= 10C`, Act margins `0.22/0.14/0.08`, same-Act Normal forfeit),
                         1-Ply Lookahead (`FairIntel >= 5C`, `tau=0.40`) on ALL Rooms (`K=4` on Elite,
                         Boss, Ambushed Normal, and `1-2` living enemy regular Normal; `K=2` Swarm
                         Micro-Hitch Guard on `>= 3` living enemy regular non-ambushed Normal).

Native Lookahead Path:
  Uses `sts2_rs_em.E2eTrainEnv.spawn_lookahead_branches(det_seeds)` (native Rust `sts2_core`
  zero-cheat `FairIntelMemory` belief blindfolding + Common Random Numbers across `M * K` branches)
  with multi-worker lockstep fused GPU batching (`cuda:0`, `bf16` AMP) for `EnemiesMindNet`
  (`enemiesmind_v0_1_0.emw`) and `allchar.e2ew` (`T_rollout = 0.40`, anti-oracle control).

Saves:
  - `runs/enemiesmind_v0_2_0/ambush/eval_all_tiers_v0_2_0_results.json`
  - `runs/enemiesmind_v0_2_0/ambush/eval_all_tiers_v0_2_0_summary.md`
"""

from __future__ import annotations

import argparse
import json
import math
import multiprocessing as mp
import os
import pathlib
import struct
import sys
import time
import traceback
from collections import Counter
from dataclasses import dataclass, field
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
STAGE2A_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2a"
STAGE2B_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2b"
STAGE2C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage2c"
AMBUSH_V2_DIR = REPO / "runs" / "enemiesmind_v0_2_0" / "ambush"

for _p in (
    str(PYCLI_PYTHON),
    str(STAGE1C_DIR),
    str(STAGE2A_DIR),
    str(STAGE2B_DIR),
    str(STAGE2C_DIR),
    str(AMBUSH_V2_DIR),
):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch

from ppo.e2e import contracts as C
from ppo.e2e import rsenv
from ppo.e2e import tokens as T

from ambush_common_v0_2_0 import (
    CLOSE_CALL_DELTA,
    ELITE_FAIR_INTEL_MIN_CARDS,
    ELITE_MARGIN_MIN_BY_ACT,
    FAIR_INTEL_MIN_CARDS,
    ROOM_KIND_ELITE,
    ROOM_KIND_NORMAL,
    TIMING_TEMP,
    TOP2_CLOSE_GAP,
    AmbushMatchupNetV2,
    decide_elite_ambush_v2,
    deterministic_uniform,
    encounter_to_id,
    extract_ambush_state_from_rm_v2,
    load_ambush_emw_v2,
)
from collect_matchups_v0_2_0 import (
    IC60M_WEIGHTS_PATH,
    MAIN_CAPS,
    _destination_node,
)
from env_pool import (
    CHARACTERS,
    CombatRewardTracker,
    EVAL_SEED_START,
    GAMMA_TURN,
    WEIGHTS_PATH,
    load_allchar_e2ew,
)
from eval_stage2b import select_allchar_actions_grouped
from eval_stage2c import prior_regularized_scores
from lookahead import _splitmix64, make_det_seeds
from model import EnemiesMindConfig, EnemiesMindNet
from obs_encoder import (
    concat_enemy_obs_batches,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)

DEFAULT_ENEMY_EMW_PATH = REPO / "dist_workshop" / "EnemiesMind" / "weights" / "enemiesmind_v0_1_0.emw"
DEFAULT_AMBUSH_EMW_PATH = AMBUSH_V2_DIR / "ambush_v0_2_0.emw"
DEFAULT_OUT_JSON = AMBUSH_V2_DIR / "eval_all_tiers_v0_2_0_results.json"
DEFAULT_OUT_MD = AMBUSH_V2_DIR / "eval_all_tiers_v0_2_0_summary.md"

# Exact Stage 2C / ModConfig.cs / MoveInterceptPatch.cs Lookahead constants
LOOKAHEAD_K_FULL = 4
LOOKAHEAD_K_SWARM = 2
LOOKAHEAD_SWARM_ENEMY_THRESHOLD = 3
LOOKAHEAD_TAU = 0.40
LOOKAHEAD_ROLLOUT_TEMP = 0.40
LOOKAHEAD_MIN_UNIQUE_CARDS = 5
ELITE_TAU_HOLD_SCALE = 1.00
NORMAL_ELITE_MARGIN_MIN_BY_ACT: tuple[tuple[int, float], ...] = (
    (1, 0.28),
    (2, 0.20),
    (3, 0.12),
)
HARDCORE_ELITE_MARGIN_MIN_BY_ACT: tuple[tuple[int, float], ...] = tuple(
    sorted((int(k), float(v)) for k, v in ELITE_MARGIN_MIN_BY_ACT.items())
)

# Anti-hang hard caps & stuck-episode diagnostics
MAX_STEPS_PER_COMBAT = 1000
MAX_TURNS_PER_COMBAT = 100
MAX_TOTAL_STEPS_PER_RUN = 8000
MAX_OOC_STEPS_PER_RUN = 2500
MAX_LOOKAHEAD_BRANCH_STEPS = 64
MAX_CONSECUTIVE_COMBAT_ENTRIES = 4
STUCK_DIAG_AFTER_S = 60.0
STUCK_DIAG_REPEAT_S = 30.0
WORKER_RECV_TIMEOUT_S = 300.0

ALL_ARM_NAMES: tuple[str, ...] = (
    "vanilla",
    "random_bag",
    "kasual_v0_2_0",
    "normal_v0_2_0",
    "hardcore_v0_2_0",
)


@dataclass(frozen=True)
class TierArmSpec:
    name: str
    label: str
    difficulty_tier: int  # -1=baseline, 0=Kasual, 1=Normal, 2=Hardcore
    use_cycle_bag: bool
    random_bag: bool
    enemy_temperature: float
    # Lookahead config
    use_lookahead: bool
    lookahead_on_ambushed_normal: bool
    lookahead_all_rooms: bool
    lookahead_swarm_k: int = LOOKAHEAD_K_SWARM
    lookahead_swarm_threshold: int = LOOKAHEAD_SWARM_ENEMY_THRESHOLD
    # Normal Ambush config
    use_normal_ambush: bool = False
    normal_quota: int = 0
    normal_cooldown_combats: int = 2
    normal_margin_min: float = 0.10
    normal_tau_hold_scale: float = 1.20
    # Elite Ambush (`1x/Run` Trump Card) config
    use_elite_ambush: bool = False
    elite_margin_min_by_act: tuple[tuple[int, float], ...] = HARDCORE_ELITE_MARGIN_MIN_BY_ACT
    elite_tau_hold_scale: float = ELITE_TAU_HOLD_SCALE

    @property
    def normal_min_gap(self) -> int:
        return self.normal_cooldown_combats + 1

    @property
    def elite_margin_min_map(self) -> dict[int, float]:
        return {int(k): float(v) for k, v in self.elite_margin_min_by_act}


ARM_SPECS: dict[str, TierArmSpec] = {
    "vanilla": TierArmSpec(
        name="vanilla",
        label="Vanilla",
        difficulty_tier=-1,
        use_cycle_bag=False,
        random_bag=False,
        enemy_temperature=0.0,
        use_lookahead=False,
        lookahead_on_ambushed_normal=False,
        lookahead_all_rooms=False,
    ),
    "random_bag": TierArmSpec(
        name="random_bag",
        label="RandomBag",
        difficulty_tier=-1,
        use_cycle_bag=True,
        random_bag=True,
        enemy_temperature=0.0,
        use_lookahead=False,
        lookahead_on_ambushed_normal=False,
        lookahead_all_rooms=False,
    ),
    "kasual_v0_2_0": TierArmSpec(
        name="kasual_v0_2_0",
        label="Kasual (T0, T=3.0)",
        difficulty_tier=0,
        use_cycle_bag=True,
        random_bag=False,
        enemy_temperature=3.0,
        use_lookahead=False,
        lookahead_on_ambushed_normal=False,
        lookahead_all_rooms=False,
        use_normal_ambush=True,
        normal_quota=1,
        normal_cooldown_combats=2,
        normal_margin_min=0.12,
        normal_tau_hold_scale=1.25,
        use_elite_ambush=False,
    ),
    "normal_v0_2_0": TierArmSpec(
        name="normal_v0_2_0",
        label="Normal (T1, T=1.25)",
        difficulty_tier=1,
        use_cycle_bag=True,
        random_bag=False,
        enemy_temperature=1.25,
        use_lookahead=True,
        lookahead_on_ambushed_normal=True,
        lookahead_all_rooms=False,
        use_normal_ambush=True,
        normal_quota=2,
        normal_cooldown_combats=2,
        normal_margin_min=0.08,
        normal_tau_hold_scale=1.05,
        use_elite_ambush=True,
        elite_margin_min_by_act=NORMAL_ELITE_MARGIN_MIN_BY_ACT,
        elite_tau_hold_scale=ELITE_TAU_HOLD_SCALE,
    ),
    "hardcore_v0_2_0": TierArmSpec(
        name="hardcore_v0_2_0",
        label="Hardcore (T2, T=0.0)",
        difficulty_tier=2,
        use_cycle_bag=True,
        random_bag=False,
        enemy_temperature=0.0,
        use_lookahead=True,
        lookahead_on_ambushed_normal=True,
        lookahead_all_rooms=True,
        lookahead_swarm_k=LOOKAHEAD_K_SWARM,
        lookahead_swarm_threshold=LOOKAHEAD_SWARM_ENEMY_THRESHOLD,
        use_normal_ambush=True,
        normal_quota=3,
        normal_cooldown_combats=1,
        normal_margin_min=0.055,
        normal_tau_hold_scale=0.78,
        use_elite_ambush=True,
        elite_margin_min_by_act=HARDCORE_ELITE_MARGIN_MIN_BY_ACT,
        elite_tau_hold_scale=ELITE_TAU_HOLD_SCALE,
    ),
}


def load_enemiesmind_emw(path: pathlib.Path, device: str = "cuda:0") -> tuple[EnemiesMindNet, dict[str, Any]]:
    """Load `EnemiesMindNet` directly from shipped `EMW1` (`enemiesmind_v0_1_0.emw`)."""
    with path.open("rb") as f:
        magic = f.read(4)
        if magic != b"EMW1":
            raise ValueError(f"Bad EMW1 magic in {path}: {magic!r}")
        version, header_len = struct.unpack("<II", f.read(8))
        if version != 1:
            raise ValueError(f"Unsupported EMW1 version in {path}: {version}")
        header = json.loads(f.read(header_len).decode("utf-8"))
        blob = f.read()

    cfg = EnemiesMindConfig.from_dict(header["cfg"])
    model = EnemiesMindNet(cfg)
    sd: dict[str, torch.Tensor] = {}
    for t in header["tensors"]:
        shape = tuple(int(x) for x in t["shape"])
        off = int(t["offset"])
        count = int(np.prod(shape))
        arr = np.frombuffer(blob, dtype="<f4", count=count, offset=off).reshape(shape).copy()
        sd[t["name"]] = torch.from_numpy(arr)
    model.load_state_dict(sd, strict=True)
    model.eval().to(device)
    for p in model.parameters():
        p.requires_grad_(False)
    return model, {
        "path": str(path),
        "format": header.get("format", "EMW1"),
        "source": header.get("source"),
        "source_sha256": header.get("source_sha256"),
        "n_params": header.get("n_params"),
    }


@torch.inference_mode()
def decide_normal_ambush_v2_scaled(
    model: AmbushMatchupNetV2,
    state_np: dict[str, np.ndarray],
    *,
    default_enc_id: str,
    candidates: list[tuple[int, str]],
    quota_rem: int,
    run_seed: int,
    act_index: int,
    total_floor: int,
    device: str = "cpu",
    margin_min: float = 0.07,
    tau_hold_scale: float = 1.00,
    close_call_delta: float = CLOSE_CALL_DELTA,
    timing_temp: float = TIMING_TEMP,
    top2_close_gap: float = TOP2_CLOSE_GAP,
) -> tuple[int | None, str | None, dict[str, float]]:
    """Normal room Ambush decision matching `ModConfig.cs` + `enemiesmind-native::ambush_model.rs`.

    Applies `effective_tau = tau_hold * tau_hold_scale` and `threshold = max(effective_tau, margin_min)`.
    """
    if quota_rem <= 0 or not candidates:
        return None, None, {"fired": 0.0, "best_adv": 0.0, "tau_hold": 0.0, "delta": 0.0}

    char_t = torch.tensor([int(state_np["char_id"])], dtype=torch.long, device=device)
    rk_t = torch.tensor([ROOM_KIND_NORMAL], dtype=torch.long, device=device)
    scal_t = torch.from_numpy(state_np["scalars"]).unsqueeze(0).to(device)
    cids_t = torch.from_numpy(state_np["card_ids"]).unsqueeze(0).to(device)
    cfts_t = torch.from_numpy(state_np["card_feats"]).unsqueeze(0).to(device)
    cmsk_t = torch.from_numpy(state_np["card_mask"]).unsqueeze(0).to(device)
    rids_t = torch.from_numpy(state_np["relic_ids"]).unsqueeze(0).to(device)
    rfts_t = torch.from_numpy(state_np["relic_feats"]).unsqueeze(0).to(device)
    rmsk_t = torch.from_numpy(state_np["relic_mask"]).unsqueeze(0).to(device)

    z_s = model.encode_state(char_t, rk_t, scal_t, cids_t, cfts_t, cmsk_t, rids_t, rfts_t, rmsk_t)

    all_eids = [encounter_to_id(default_enc_id)] + [encounter_to_id(eid) for _, eid in candidates]
    eids_t = torch.tensor([all_eids], dtype=torch.long, device=device)
    d_hats = model.score_encounters(z_s, rk_t, eids_t)[0].cpu().numpy()

    d_def = float(d_hats[0])
    cand_advs = [(float(d_hats[i + 1]) - d_def, slot_idx, eid) for i, (slot_idx, eid) in enumerate(candidates)]
    cand_advs.sort(key=lambda x: x[0], reverse=True)

    best_adv, best_slot, best_eid = cand_advs[0]
    q_norm = torch.tensor([min(float(quota_rem), 3.0) / 3.0], dtype=torch.float32, device=device)
    f_norm = torch.tensor([float(state_np["scalars"][6])], dtype=torch.float32, device=device)
    tau_hold = float(model.predict_hold_tau(z_s, q_norm, f_norm, room_kind=ROOM_KIND_NORMAL)[0].item())

    effective_tau = tau_hold * float(tau_hold_scale)
    threshold = max(effective_tau, float(margin_min))
    delta = best_adv - threshold

    diag = {
        "d_default": d_def,
        "best_adv": best_adv,
        "tau_hold": tau_hold,
        "effective_tau": effective_tau,
        "delta": delta,
        "fired": 0.0,
    }

    if best_adv < margin_min:
        return None, None, diag

    if delta <= -close_call_delta:
        return None, None, diag
    elif delta < close_call_delta:
        p_fire = 1.0 / (1.0 + math.exp(-delta / max(1e-6, timing_temp)))
        u = deterministic_uniform(run_seed, act_index, total_floor, salt=17)
        if u >= p_fire:
            return None, None, diag

    chosen_slot, chosen_eid = best_slot, best_eid
    if len(cand_advs) >= 2:
        second_adv, second_slot, second_eid = cand_advs[1]
        if (best_adv - second_adv) <= top2_close_gap and second_adv >= margin_min:
            gap = best_adv - second_adv
            p_best = 1.0 / (1.0 + math.exp(-gap / max(1e-6, timing_temp)))
            u2 = deterministic_uniform(run_seed, act_index, total_floor, salt=31)
            if u2 >= p_best:
                chosen_slot, chosen_eid = second_slot, second_eid

    diag["fired"] = 1.0
    return chosen_slot, chosen_eid, diag


def _rm_room_type(rm: Any) -> str:
    try:
        r = rm.current_room()
        if isinstance(r, dict) and "room_type" in r:
            return str(r["room_type"]).lower()
    except Exception:
        pass
    return "unknown"


def _rm_encounter_name(rm: Any, cbt: dict[str, Any] | None = None) -> str:
    if isinstance(cbt, dict):
        for k in ("encounter_id", "encounter", "encounter_name"):
            v = cbt.get(k)
            if v:
                return str(v)
    try:
        r = rm.current_room()
        if isinstance(r, dict):
            for k in ("encounter_id", "encounter", "encounter_name"):
                v = r.get(k)
                if v:
                    return str(v)
    except Exception:
        pass
    if isinstance(cbt, dict):
        enemies = cbt.get("enemies") or []
        names = [str(e.get("id") or e.get("name") or "?") for e in enemies[:3]]
        if names:
            return "+".join(names)
    return "unknown"


def _count_living_enemies(cbt: dict[str, Any]) -> int:
    enemies = cbt.get("enemies") or []
    alive = 0
    for e in enemies:
        if not bool(e.get("is_dead", False)) and int(e.get("hp", 1)) > 0:
            alive += 1
    return alive


def _resolve_lookahead_k(
    spec: TierArmSpec,
    *,
    room_type: str,
    is_current_combat_ambushed: bool,
    unique_fair_intel_cards: int,
    n_options: int,
    living_enemy_count: int,
    k_full: int = LOOKAHEAD_K_FULL,
) -> int:
    """Exact parity with `MoveInterceptPatch.ResolveLookaheadK`:
      - Returns 0 when Lookahead is disabled/ineligible (use Raw Neural).
      - Kasual (T0): Lookahead OFF (`0`) on all rooms (pure lightweight Raw Neural).
      - Normal (T1): `K = k_full (4)` on Elite, Boss, Ambushed Normal; `0` on regular Normal.
      - Hardcore (T2): Lookahead on ALL rooms; `K = 2` Swarm Micro-Hitch Guard on regular non-ambushed
        Normal/non-Boss-Elite rooms with `>= 3` living enemies; full `K = k_full (4)` on `1-2` enemies,
        `AMBUSH!` rooms, Elite, and Boss.
    """
    if not spec.use_lookahead:
        return 0
    if n_options < 2 or unique_fair_intel_cards < LOOKAHEAD_MIN_UNIQUE_CARDS:
        return 0

    rt = str(room_type).lower()
    if rt in ("boss", "elite"):
        return k_full
    if spec.lookahead_on_ambushed_normal and is_current_combat_ambushed and rt == "monster":
        return k_full
    if not spec.lookahead_all_rooms:
        return 0
    if living_enemy_count >= spec.lookahead_swarm_threshold:
        return min(k_full, spec.lookahead_swarm_k)
    return k_full


def _deterministic_u01(
    *,
    run_seed: int,
    floor: int,
    eff_turn: int,
    enemy_idx: int,
    enemy_decisions: int,
    salt: int,
) -> float:
    h = _splitmix64(salt ^ (int(run_seed) & 0xFFFFFFFFFFFFFFFF))
    h = _splitmix64(
        h
        ^ (
            ((int(floor) & 0xFFFF) << 32)
            ^ ((int(eff_turn) & 0xFFF) << 20)
            ^ ((int(enemy_idx) & 0xFF) << 12)
            ^ (int(enemy_decisions) & 0xFFF)
        )
    )
    return float((h >> 11) * (1.0 / float(1 << 53)))


def _deterministic_random_bag_choice(
    *,
    run_seed: int,
    floor: int,
    eff_turn: int,
    enemy_idx: int,
    enemy_decisions: int,
    n_options: int,
) -> int:
    if n_options <= 1:
        return 0
    h = _splitmix64(0x52414E4442414701 ^ (int(run_seed) & 0xFFFFFFFFFFFFFFFF))
    h = _splitmix64(h ^ ((int(floor) << 24) ^ (int(eff_turn) << 12) ^ (int(enemy_idx) << 4) ^ int(enemy_decisions)))
    return int(h % int(n_options))


def _softmax_f64(scores: np.ndarray, temp: float) -> np.ndarray:
    arr = np.asarray(scores, dtype=np.float64)
    if arr.size == 0:
        return arr
    inv_t = (1.0 / temp) if temp > 0.0 else 1.0
    shifted = (arr - float(np.max(arr))) * inv_t
    exps = np.exp(shifted)
    denom = max(float(np.sum(exps)), 1e-12)
    return exps / denom


def _sample_categorical_deterministic(
    probs: np.ndarray,
    *,
    run_seed: int,
    floor: int,
    eff_turn: int,
    enemy_idx: int,
    enemy_decisions: int,
    salt: int,
) -> int:
    n = int(probs.shape[0])
    if n <= 1:
        return 0
    u = _deterministic_u01(
        run_seed=run_seed,
        floor=floor,
        eff_turn=eff_turn,
        enemy_idx=enemy_idx,
        enemy_decisions=enemy_decisions,
        salt=salt,
    )
    acc = 0.0
    for i in range(n):
        acc += float(probs[i])
        if u < acc:
            return i
    return n - 1


# ---------------------------------------------------------------------------
# Multi-Worker Unified Benchmark Pool (OOC + Ambush + Combat + Tier-Scaled 1-Ply Lookahead)
# ---------------------------------------------------------------------------

@dataclass
class _LookaheadJobV2:
    n_options: int
    k_used: int
    room_type: str
    was_ambushed_normal: bool
    floor: int
    eff_turn: int
    enemy_idx: int
    encounter: str
    branches: list[Any]
    steps: list[dict[str, Any]]
    b_state: list[str]
    branch_steps: list[int]
    branch_c_idx: list[int]
    q_sums: np.ndarray
    counts: np.ndarray
    raw_action: int | None = None
    raw_probs: np.ndarray | None = None


@dataclass
class _BenchSlot:
    sid: int
    seed: int
    char: str
    rm: Any
    driver: Any
    mode: str = "ooc"  # "ooc" | "combat"
    pending_peek: Any = None
    cbt_env: Any = None
    init_n_combats: int = 0
    tracker: CombatRewardTracker = field(default_factory=CombatRewardTracker)
    ooc_steps: int = 0
    player_decisions: int = 0
    enemy_decisions: int = 0
    combat_steps: int = 0
    cur_combat_turn: int = 0
    cur_combat_encounter: str = "unknown"
    consecutive_combat_entries: int = 0

    # Pending lookahead job / pending raw enemy decision metadata
    la_job: _LookaheadJobV2 | None = None
    pending_enemy_n_opts: int = 0
    pending_enemy_floor: int = 1
    pending_enemy_eff_turn: int = 1
    pending_enemy_idx: int = 0

    # Per-Act Normal Ambush tracking
    last_seen_act: int = 1
    ambushes_this_act: int = 0
    last_ambush_cursor: int = -100
    pending_ambush_active: bool = False
    pending_ambush_room_type: str = "none"

    # Per-Run Elite Ambush tracking
    elite_ambush_used_this_run: bool = False

    # Current combat metadata
    cur_combat_room_type: str = "none"  # "monster" | "elite" | "boss" | "event" | "other"
    cur_combat_was_ambushed: bool = False
    cur_combat_act: int = 1

    # Accumulated per-run telemetry
    normal_ambushes_total: int = 0
    normal_ambushes_by_act: dict[int, int] = field(default_factory=lambda: {1: 0, 2: 0, 3: 0})
    elite_ambushes_total: int = 0
    elite_ambush_act: int = 0
    elite_rooms_entered: int = 0

    normal_combats_total: int = 0
    normal_hp_lost_total: int = 0
    normal_enemy_kills: int = 0
    ambushed_normal_total: int = 0
    ambushed_normal_hp_lost: int = 0
    non_ambushed_normal_total: int = 0
    non_ambushed_normal_hp_lost: int = 0

    elite_combats_total: int = 0
    elite_hp_lost_total: int = 0
    elite_enemy_kills: int = 0
    ambushed_elite_total: int = 0
    ambushed_elite_hp_lost: int = 0
    non_ambushed_elite_total: int = 0
    non_ambushed_elite_hp_lost: int = 0

    boss_combats_total: int = 0
    boss_hp_lost_total: int = 0
    boss_enemy_kills: int = 0

    # Lookahead telemetry (broken down by Norm / AmbN / Elite / Boss + K=2 Swarm Guard)
    lookahead_decisions_total: int = 0
    lookahead_decisions_normal: int = 0
    lookahead_decisions_normal_k4: int = 0
    lookahead_decisions_normal_k2: int = 0
    lookahead_decisions_ambushed_normal: int = 0
    lookahead_decisions_elite: int = 0
    lookahead_decisions_boss: int = 0
    lookahead_decisions_event: int = 0
    lookahead_k2_swarm_triggers: int = 0
    lookahead_disagree_vs_raw: int = 0

    # Safety / compliance counters
    cyclebag_illegal_moves: int = 0
    ambush_rule_violations: int = 0
    illegal_swaps: int = 0
    acts_reached: set[int] = field(default_factory=lambda: {1})


def _bench_worker_loop(
    conn: Any,
    worker_id: int,
    tok_weights_path: str,
    ambush_emw_path: str,
) -> None:
    try:
        _bench_worker_loop_inner(conn, worker_id, tok_weights_path, ambush_emw_path)
    except BaseException:
        tb = traceback.format_exc()
        try:
            conn.send(("error", worker_id, tb))
        except Exception:
            pass


def _bench_worker_loop_inner(
    conn: Any,
    worker_id: int,
    tok_weights_path: str,
    ambush_emw_path: str,
) -> None:
    os.environ["STS2_GAME_VERSION"] = "v0.111.0"
    for _p in (
        str(PYCLI_PYTHON),
        str(STAGE1C_DIR),
        str(STAGE2A_DIR),
        str(STAGE2B_DIR),
        str(STAGE2C_DIR),
        str(AMBUSH_V2_DIR),
    ):
        if _p not in sys.path:
            sys.path.insert(0, _p)

    import sts2_rs_em

    student = sts2_rs_em.E2eStudent(tok_weights_path)
    ambush_model, _emw_hdr = load_ambush_emw_v2(pathlib.Path(ambush_emw_path), device="cpu")
    ambush_model.eval()

    slots: dict[int, _BenchSlot] = {}
    spec: TierArmSpec = ARM_SPECS["hardcore_v0_2_0"]
    ascension_level: int = 10
    k_full: int = LOOKAHEAD_K_FULL
    tau: float = LOOKAHEAD_TAU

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
            arm_name = str(msg[1])
            spec = ARM_SPECS[arm_name]
            ascension_level = int(msg[2])
            k_full = int(msg[3])
            tau = float(msg[4])
            conn.send(("ok",))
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

            def finalize_slot(slot: _BenchSlot, error: bool = False) -> None:
                slots.pop(slot.sid, None)
                slot.cbt_env = None
                slot.la_job = None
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
                        "elite_ambushes_total": slot.elite_ambushes_total,
                        "elite_ambush_act": slot.elite_ambush_act,
                        "elite_rooms_entered": slot.elite_rooms_entered,
                        "reached_act2": 2 in slot.acts_reached,
                        "reached_act3": 3 in slot.acts_reached,
                        "normal_combats_total": slot.normal_combats_total,
                        "normal_hp_lost_total": slot.normal_hp_lost_total,
                        "normal_enemy_kills": slot.normal_enemy_kills,
                        "ambushed_normal_total": slot.ambushed_normal_total,
                        "ambushed_normal_hp_lost": slot.ambushed_normal_hp_lost,
                        "non_ambushed_normal_total": slot.non_ambushed_normal_total,
                        "non_ambushed_normal_hp_lost": slot.non_ambushed_normal_hp_lost,
                        "elite_combats_total": slot.elite_combats_total,
                        "elite_hp_lost_total": slot.elite_hp_lost_total,
                        "elite_enemy_kills": slot.elite_enemy_kills,
                        "ambushed_elite_total": slot.ambushed_elite_total,
                        "ambushed_elite_hp_lost": slot.ambushed_elite_hp_lost,
                        "non_ambushed_elite_total": slot.non_ambushed_elite_total,
                        "non_ambushed_elite_hp_lost": slot.non_ambushed_elite_hp_lost,
                        "boss_combats_total": slot.boss_combats_total,
                        "boss_hp_lost_total": slot.boss_hp_lost_total,
                        "boss_enemy_kills": slot.boss_enemy_kills,
                        "lookahead_decisions_total": slot.lookahead_decisions_total,
                        "lookahead_decisions_normal": slot.lookahead_decisions_normal,
                        "lookahead_decisions_normal_k4": slot.lookahead_decisions_normal_k4,
                        "lookahead_decisions_normal_k2": slot.lookahead_decisions_normal_k2,
                        "lookahead_decisions_ambushed_normal": slot.lookahead_decisions_ambushed_normal,
                        "lookahead_decisions_elite": slot.lookahead_decisions_elite,
                        "lookahead_decisions_boss": slot.lookahead_decisions_boss,
                        "lookahead_decisions_event": slot.lookahead_decisions_event,
                        "lookahead_k2_swarm_triggers": slot.lookahead_k2_swarm_triggers,
                        "lookahead_disagree_vs_raw": slot.lookahead_disagree_vs_raw,
                        "cyclebag_illegal_moves": slot.cyclebag_illegal_moves,
                        "ambush_rule_violations": slot.ambush_rule_violations,
                        "illegal_swaps": slot.illegal_swaps,
                    }
                )

            def sync_act_state(slot: _BenchSlot) -> None:
                cur_act = int(slot.rm.act_index)
                slot.acts_reached.add(cur_act)
                if cur_act != slot.last_seen_act:
                    slot.last_seen_act = cur_act
                    # Next Act resets Normal quota cleanly (zero cross-Act debt; Elite Trump stays per-run)
                    slot.ambushes_this_act = 0
                    slot.last_ambush_cursor = -100

            def handle_move_ambush(slot: _BenchSlot, move_act: dict[str, Any]) -> None:
                sync_act_state(slot)
                next_coord, ptype = _destination_node(slot.rm, move_act)
                slot.pending_ambush_active = False
                slot.pending_ambush_room_type = str(ptype or "unknown").lower()

                if not spec.use_normal_ambush and not spec.use_elite_ambush:
                    return

                act_index = int(slot.rm.act_index)
                act_idx0 = act_index - 1
                fi = slot.rm.fair_intel()
                n_uc = int(fi["n_unique_cards"])

                # ---- Normal Monster Room Ambush (Tier-Scaled ModConfig.cs thresholds) ----
                if ptype == "monster" and spec.use_normal_ambush:
                    cursor = int(slot.rm.monster_combats_this_act)
                    quota_rem = spec.normal_quota - slot.ambushes_this_act
                    cooldown_ok = (cursor - slot.last_ambush_cursor) >= spec.normal_min_gap
                    fair_intel_ok = n_uc >= FAIR_INTEL_MIN_CARDS
                    cands = slot.rm.eligible_ambush_candidates()

                    if quota_rem > 0 and cooldown_ok and fair_intel_ok and cands:
                        gen_before = list(slot.rm.generated_rooms()[act_idx0]["normal"])
                        default_enc = str(gen_before[cursor])
                        elite_trump_avail = spec.use_elite_ambush and (not slot.elite_ambush_used_this_run)
                        state_np = extract_ambush_state_from_rm_v2(
                            slot.rm,
                            next_coord=next_coord,
                            room_kind=ROOM_KIND_NORMAL,
                            quota_rem=quota_rem,
                            max_quota=spec.normal_quota,
                            elite_trump_avail=elite_trump_avail,
                        )
                        chosen_slot, chosen_eid, _diag = decide_normal_ambush_v2_scaled(
                            ambush_model,
                            state_np,
                            default_enc_id=default_enc,
                            candidates=cands,
                            quota_rem=quota_rem,
                            run_seed=slot.seed,
                            act_index=act_index,
                            total_floor=int(slot.rm.total_floor()),
                            device="cpu",
                            margin_min=spec.normal_margin_min,
                            tau_hold_scale=spec.normal_tau_hold_scale,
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
                                or slot.ambushes_this_act >= spec.normal_quota
                                or (cursor - slot.last_ambush_cursor) < spec.normal_min_gap
                            ):
                                slot.ambush_rule_violations += 1
                            else:
                                ok = slot.rm.swap_next_normal_encounter(int(chosen_slot))
                                if not ok:
                                    slot.illegal_swaps += 1
                                else:
                                    gen_after = list(slot.rm.generated_rooms()[act_idx0]["normal"])
                                    if Counter(gen_before) != Counter(gen_after) or gen_after[cursor] != chosen_eid:
                                        slot.ambush_rule_violations += 1
                                    slot.ambushes_this_act += 1
                                    slot.last_ambush_cursor = cursor
                                    slot.normal_ambushes_total += 1
                                    slot.normal_ambushes_by_act[act_index] = (
                                        slot.normal_ambushes_by_act.get(act_index, 0) + 1
                                    )
                                    slot.pending_ambush_active = True
                                    slot.pending_ambush_room_type = "monster"

                # ---- Elite Room Ambush (`1x Elite Ambush / Run` Trump Card; OFF on Kasual) ----
                elif ptype == "elite" and spec.use_elite_ambush:
                    ecur = int(slot.rm.elite_combats_this_act)
                    before_q = [str(e) for e in slot.rm.generated_rooms()[act_idx0].get("elite", [])]
                    if (
                        ecur < len(before_q)
                        and not slot.elite_ambush_used_this_run
                        and n_uc >= ELITE_FAIR_INTEL_MIN_CARDS
                    ):
                        default_elite = before_q[ecur]
                        cands_e = slot.rm.eligible_elite_ambush_candidates()
                        if cands_e:
                            state_np = extract_ambush_state_from_rm_v2(
                                slot.rm,
                                next_coord=next_coord,
                                room_kind=ROOM_KIND_ELITE,
                                quota_rem=max(0, spec.normal_quota - slot.ambushes_this_act),
                                max_quota=max(1, spec.normal_quota),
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
                                margin_min_by_act=spec.elite_margin_min_map,
                                tau_hold_scale=spec.elite_tau_hold_scale,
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
                                    slot.ambush_rule_violations += 1
                                else:
                                    ok = slot.rm.swap_next_elite_encounter(int(chosen_slot_e))
                                    if not ok:
                                        slot.illegal_swaps += 1
                                    else:
                                        after_q = [str(e) for e in slot.rm.generated_rooms()[act_idx0].get("elite", [])]
                                        if Counter(before_q) != Counter(after_q) or after_q[ecur] != chosen_elite:
                                            slot.ambush_rule_violations += 1
                                        slot.elite_ambush_used_this_run = True
                                        # Immediately forfeit remaining Normal Ambush quota for THIS Act only
                                        slot.ambushes_this_act = spec.normal_quota
                                        slot.elite_ambushes_total += 1
                                        slot.elite_ambush_act = act_index
                                        slot.pending_ambush_active = True
                                        slot.pending_ambush_room_type = "elite"

            def _slot_total_steps(slot: _BenchSlot) -> int:
                return slot.ooc_steps + slot.player_decisions + slot.enemy_decisions

            def _warn_cap(slot: _BenchSlot, reason: str, extra: str = "") -> None:
                try:
                    fl = int(slot.rm.total_floor())
                except Exception:
                    fl = -1
                suffix = f" | {extra}" if extra else ""
                print(
                    f"  [WARN][CAP] arm={spec.name} char={slot.char} seed={slot.seed} "
                    f"floor={fl} enc={slot.cur_combat_encounter} reason={reason} "
                    f"(combat_steps={slot.combat_steps}, turn={slot.cur_combat_turn}, "
                    f"total_steps={_slot_total_steps(slot)}){suffix}",
                    flush=True,
                )

            def process_branch_step(sid: int, job: _LookaheadJobV2, b_idx: int, step_d: dict[str, Any]) -> None:
                job.steps[b_idx] = step_d
                st = step_d["status"]
                if st in ("enemy_same_turn", "player") and job.branch_steps[b_idx] >= MAX_LOOKAHEAD_BRANCH_STEPS:
                    slot = slots.get(sid)
                    c_idx = int(step_d.get("candidate_idx", job.branch_c_idx[b_idx]))
                    r_j = float(step_d.get("round_reward", 0.0))
                    print(
                        f"  [WARN][CAP] Lookahead branch cap reached: arm={spec.name} "
                        f"char={slot.char if slot else '?'} seed={slot.seed if slot else -1} "
                        f"floor={job.floor} enc={job.encounter} branch={b_idx} "
                        f"steps={job.branch_steps[b_idx]} status={st}",
                        flush=True,
                    )
                    job.q_sums[c_idx] += r_j
                    job.counts[c_idx] += 1
                    job.b_state[b_idx] = "complete"
                    return
                if st == "enemy_same_turn":
                    job.b_state[b_idx] = "running"
                    ready_la_e_ids.append((sid, b_idx))
                    ready_la_e_obs.append(
                        encode_enemy_obs(
                            step_d["enemy_obs"],
                            effective_turn=int(step_d["effective_turn"]),
                            is_initial_roll=bool(step_d["is_initial_roll"]),
                            potions_used_this_combat=int(step_d["potions_used"]),
                            use_fair_intel=True,
                        )
                    )
                elif st == "player":
                    job.b_state[b_idx] = "running"
                    ready_la_p_ids.append((sid, b_idx))
                    ready_la_p_toks.append(rsenv.tok_of(step_d["tok"]))
                else:
                    c_idx = int(step_d.get("candidate_idx", job.branch_c_idx[b_idx]))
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
                                use_fair_intel=True,
                            )
                        )

            def process_combat_row(slot: _BenchSlot, row: dict[str, Any]) -> None:
                """Advance combat synchronously while random_bag makes instant decisions; pause on GPU/OOC."""
                while True:
                    if slot.cbt_env is None:
                        return
                    if slot.combat_steps > MAX_STEPS_PER_COMBAT:
                        _warn_cap(slot, f"max_steps_per_combat({MAX_STEPS_PER_COMBAT})")
                        finalize_slot(slot, error=True)
                        return
                    if _slot_total_steps(slot) > MAX_TOTAL_STEPS_PER_RUN:
                        _warn_cap(slot, f"max_total_steps_per_run({MAX_TOTAL_STEPS_PER_RUN})")
                        finalize_slot(slot, error=True)
                        return
                    cbt_raw = row.get("combat")
                    if isinstance(cbt_raw, dict):
                        slot.cur_combat_turn = int(cbt_raw.get("turn", slot.cur_combat_turn))
                        if slot.cur_combat_encounter == "unknown":
                            slot.cur_combat_encounter = _rm_encounter_name(slot.rm, cbt_raw)
                        if slot.cur_combat_turn > MAX_TURNS_PER_COMBAT:
                            _warn_cap(slot, f"max_turns_per_combat({MAX_TURNS_PER_COMBAT})")
                            finalize_slot(slot, error=True)
                            return

                    telem = slot.cbt_env.combat_telemetry()
                    if slot.cbt_env.done or bool(row.get("bootstrap", False)) or len(telem) > slot.init_n_combats:
                        exit_combat(slot, row_outcome=str(row.get("outcome", "")))
                        return

                    owner = row.get("turn_owner")
                    if owner == "enemy":
                        cbt = row["combat"]
                        plr = cbt["player"]
                        e_idx = int(row["enemy_idx"])
                        n_opts = int(row["n_options"])
                        cbt_floor = int(cbt["floor"])
                        _fin, eff_turn, is_init, pots_used = slot.tracker.on_enemy_decision(
                            0,
                            enemy_idx=e_idx,
                            combat_turn=int(cbt["turn"]),
                            player_hp=int(plr["hp"]),
                            player_max_hp=int(plr["max_hp"]),
                            player_potions=list(plr["potions"]),
                        )

                        # Arm 2: random_bag (instant uniform random within Fair Cycle-Bag)
                        if spec.random_bag:
                            act = _deterministic_random_bag_choice(
                                run_seed=slot.seed,
                                floor=cbt_floor,
                                eff_turn=eff_turn,
                                enemy_idx=e_idx,
                                enemy_decisions=slot.enemy_decisions,
                                n_options=n_opts,
                            )
                            if not (0 <= act < n_opts):
                                slot.cyclebag_illegal_moves += 1
                            slot.enemy_decisions += 1
                            slot.combat_steps += 1
                            try:
                                row = slot.cbt_env.step_enemy(int(act))
                            except Exception:
                                finalize_slot(slot, error=True)
                                return
                            continue

                        obs = encode_enemy_obs(
                            row,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used_this_combat=pots_used,
                            use_fair_intel=True,
                        )
                        fi_dict = row.get("fair_intel")
                        if isinstance(fi_dict, dict) and "n_unique_cards" in fi_dict:
                            unique_fi = int(fi_dict["n_unique_cards"])
                        else:
                            unique_fi = int(slot.cbt_env.fair_intel_unique_seen_cards)

                        living_enemies = _count_living_enemies(cbt)
                        la_k = _resolve_lookahead_k(
                            spec,
                            room_type=slot.cur_combat_room_type,
                            is_current_combat_ambushed=slot.cur_combat_was_ambushed,
                            unique_fair_intel_cards=unique_fi,
                            n_options=n_opts,
                            living_enemy_count=living_enemies,
                            k_full=k_full,
                        )

                        if la_k > 0:
                            det_seeds = make_det_seeds(
                                la_k,
                                run_seed=slot.seed,
                                floor=cbt_floor,
                                turn=eff_turn,
                                enemy_idx=e_idx,
                            )
                            try:
                                spawned = slot.cbt_env.spawn_lookahead_branches(det_seeds)
                            except Exception as exc:
                                _warn_cap(slot, "spawn_lookahead_branches_exception", extra=repr(exc))
                                finalize_slot(slot, error=True)
                                return
                            n_br = len(spawned)
                            job = _LookaheadJobV2(
                                n_options=n_opts,
                                k_used=la_k,
                                room_type=slot.cur_combat_room_type,
                                was_ambushed_normal=(
                                    slot.cur_combat_room_type == "monster" and slot.cur_combat_was_ambushed
                                ),
                                floor=cbt_floor,
                                eff_turn=eff_turn,
                                enemy_idx=e_idx,
                                encounter=slot.cur_combat_encounter,
                                branches=[b for b, _ in spawned],
                                steps=[s for _, s in spawned],
                                b_state=["running"] * n_br,
                                branch_steps=[0] * n_br,
                                branch_c_idx=[
                                    int(s.get("candidate_idx", i // max(1, la_k)))
                                    for i, (_, s) in enumerate(spawned)
                                ],
                                q_sums=np.zeros(n_opts, dtype=np.float64),
                                counts=np.zeros(n_opts, dtype=np.int64),
                            )
                            slot.la_job = job
                            ready_la_raw_sids.append(slot.sid)
                            ready_la_raw_obs.append(obs)
                            for b_idx in range(n_br):
                                process_branch_step(slot.sid, job, b_idx, job.steps[b_idx])
                            return
                        else:
                            slot.pending_enemy_n_opts = n_opts
                            slot.pending_enemy_floor = cbt_floor
                            slot.pending_enemy_eff_turn = eff_turn
                            slot.pending_enemy_idx = e_idx
                            ready_main_e_sids.append(slot.sid)
                            ready_main_e_obs.append(obs)
                            return
                    else:
                        if not bool(row.get("is_combat", False)):
                            exit_combat(slot, row_outcome=str(row.get("outcome", "")))
                            return
                        slot.tracker.on_player_step(True)
                        ready_main_p_sids.append(slot.sid)
                        ready_main_p_toks.append(rsenv.tok_of(row["tok"]))
                        return

            def try_finish_lookahead(slot: _BenchSlot) -> None:
                job = slot.la_job
                if job is None or slot.cbt_env is None:
                    return
                if job.raw_action is None or job.raw_probs is None:
                    return
                if any(s != "complete" for s in job.b_state):
                    return

                q_means = job.q_sums / np.maximum(job.counts, 1)
                scores = prior_regularized_scores(q_means, job.raw_probs, tau)
                if spec.enemy_temperature <= 0.01:
                    chosen_act = int(np.argmax(scores))
                else:
                    eff_la_temp = spec.enemy_temperature * tau if tau > 0.0 else spec.enemy_temperature
                    probs_t = _softmax_f64(scores, eff_la_temp)
                    chosen_act = _sample_categorical_deterministic(
                        probs_t,
                        run_seed=slot.seed,
                        floor=job.floor,
                        eff_turn=job.eff_turn,
                        enemy_idx=job.enemy_idx,
                        enemy_decisions=slot.enemy_decisions,
                        salt=0x4C4154454D500001,
                    )

                if not (0 <= chosen_act < job.n_options):
                    slot.cyclebag_illegal_moves += 1

                slot.lookahead_decisions_total += 1
                if job.room_type == "elite":
                    slot.lookahead_decisions_elite += 1
                elif job.room_type == "boss":
                    slot.lookahead_decisions_boss += 1
                elif job.was_ambushed_normal:
                    slot.lookahead_decisions_ambushed_normal += 1
                elif job.room_type == "monster":
                    slot.lookahead_decisions_normal += 1
                    if job.k_used <= spec.lookahead_swarm_k:
                        slot.lookahead_decisions_normal_k2 += 1
                        slot.lookahead_k2_swarm_triggers += 1
                    else:
                        slot.lookahead_decisions_normal_k4 += 1
                else:
                    slot.lookahead_decisions_event += 1
                    if job.k_used <= spec.lookahead_swarm_k:
                        slot.lookahead_k2_swarm_triggers += 1

                if chosen_act != int(job.raw_action):
                    slot.lookahead_disagree_vs_raw += 1

                slot.la_job = None
                slot.enemy_decisions += 1
                slot.combat_steps += 1
                try:
                    row = slot.cbt_env.step_enemy(chosen_act)
                except Exception:
                    finalize_slot(slot, error=True)
                    return
                process_combat_row(slot, row)

            def enter_combat(slot: _BenchSlot) -> None:
                slot.mode = "combat"
                slot.pending_peek = None
                slot.init_n_combats = len(slot.rm.combat_telemetry())
                slot.tracker.reset_combat_state()
                slot.cur_combat_act = int(slot.rm.act_index)
                slot.combat_steps = 0
                slot.cur_combat_turn = 0
                slot.cur_combat_encounter = _rm_encounter_name(slot.rm)

                rt = _rm_room_type(slot.rm)
                if rt not in ("monster", "elite", "boss", "event"):
                    rt = slot.pending_ambush_room_type if slot.pending_ambush_room_type in ("monster", "elite", "boss") else "other"
                slot.cur_combat_room_type = rt
                slot.cur_combat_was_ambushed = bool(
                    slot.pending_ambush_active and rt in ("monster", "elite") and rt == slot.pending_ambush_room_type
                )
                slot.pending_ambush_active = False
                slot.pending_ambush_room_type = "none"

                if rt == "elite":
                    slot.elite_rooms_entered += 1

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
                process_combat_row(slot, row)

            def exit_combat(slot: _BenchSlot, row_outcome: str = "") -> None:
                slot.rm = slot.cbt_env.rm()
                telem = slot.rm.combat_telemetry()
                combat_completed = len(telem) > slot.init_n_combats
                if combat_completed:
                    t = telem[slot.init_n_combats]
                    hpl = int(t["player_hp_lost"])
                    won_cbt = bool(t["won"])
                    rt = slot.cur_combat_room_type
                    if rt == "monster":
                        slot.normal_combats_total += 1
                        slot.normal_hp_lost_total += hpl
                        if not won_cbt:
                            slot.normal_enemy_kills += 1
                        if slot.cur_combat_was_ambushed:
                            slot.ambushed_normal_total += 1
                            slot.ambushed_normal_hp_lost += hpl
                        else:
                            slot.non_ambushed_normal_total += 1
                            slot.non_ambushed_normal_hp_lost += hpl
                    elif rt == "elite":
                        slot.elite_combats_total += 1
                        slot.elite_hp_lost_total += hpl
                        if not won_cbt:
                            slot.elite_enemy_kills += 1
                        if slot.cur_combat_was_ambushed:
                            slot.ambushed_elite_total += 1
                            slot.ambushed_elite_hp_lost += hpl
                        else:
                            slot.non_ambushed_elite_total += 1
                            slot.non_ambushed_elite_hp_lost += hpl
                    elif rt == "boss":
                        slot.boss_combats_total += 1
                        slot.boss_hp_lost_total += hpl
                        if not won_cbt:
                            slot.boss_enemy_kills += 1

                last_enc = slot.cur_combat_encounter
                slot.cur_combat_room_type = "none"
                slot.cur_combat_was_ambushed = False
                slot.cbt_env = None
                slot.la_job = None
                slot.tracker.reset_combat_state()
                sync_act_state(slot)

                if slot.rm.is_over():
                    finalize_slot(slot, error=False)
                    return
                if slot.rm.phase() == "combat":
                    # CRITICAL ANTI-HANG GUARD:
                    # If E2eTrainEnv hit MAIN_CAPS (fight_turns / fight_decisions / run_steps) or errored
                    # without finishing the combat in RunManager, `combat_completed` is False and
                    # `rm.phase()` is STILL "combat". Re-entering `enter_combat()` would create a fresh
                    # E2eTrainEnv with reset counters on the exact same unresolved combat -> infinite loop!
                    if (not combat_completed) or row_outcome in ("capped", "error"):
                        slot.cur_combat_encounter = last_enc
                        _warn_cap(
                            slot,
                            "combat_capped_without_finishing",
                            extra=f"row_outcome={row_outcome!r}, init_n_combats={slot.init_n_combats}, len_telem={len(telem)}",
                        )
                        finalize_slot(slot, error=True)
                        return
                    slot.consecutive_combat_entries += 1
                    if slot.consecutive_combat_entries > MAX_CONSECUTIVE_COMBAT_ENTRIES:
                        slot.cur_combat_encounter = last_enc
                        _warn_cap(
                            slot,
                            f"max_consecutive_combat_entries({MAX_CONSECUTIVE_COMBAT_ENTRIES})",
                        )
                        finalize_slot(slot, error=True)
                        return
                    enter_combat(slot)
                    return
                slot.consecutive_combat_entries = 0
                slot.cur_combat_encounter = "unknown"
                slot.mode = "ooc"
                advance_ooc(slot)

            def advance_ooc(slot: _BenchSlot) -> None:
                while True:
                    slot.ooc_steps += 1
                    sync_act_state(slot)
                    if slot.rm.is_over():
                        finalize_slot(slot, error=False)
                        return
                    if slot.ooc_steps > MAX_OOC_STEPS_PER_RUN:
                        _warn_cap(slot, f"max_ooc_steps({MAX_OOC_STEPS_PER_RUN})")
                        finalize_slot(slot, error=True)
                        return
                    if _slot_total_steps(slot) > MAX_TOTAL_STEPS_PER_RUN:
                        _warn_cap(slot, f"max_total_steps_per_run({MAX_TOTAL_STEPS_PER_RUN})")
                        finalize_slot(slot, error=True)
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
                        ready_main_p_sids.append(slot.sid)
                        ready_main_p_toks.append(rsenv.tok_of(tok))
                        return

            # 1. Apply lookahead prior policy results
            touched_la_sids: set[int] = set()
            for sid, raw_act, raw_probs in la_raw_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    slot.la_job.raw_action = int(raw_act)
                    slot.la_job.raw_probs = np.asarray(raw_probs, dtype=np.float64)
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

            # 3. Apply lookahead same-turn enemy steps (always greedy inside rollout, matching lookahead.rs)
            for sid, b_idx, act in la_e_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    job.branch_steps[b_idx] += 1
                    try:
                        step_d = job.branches[b_idx].step_enemy(int(act))
                    except Exception as exc:
                        _warn_cap(slot, "lookahead_branch_step_enemy_exception", extra=f"branch={b_idx} err={exc!r}")
                        c_idx = job.branch_c_idx[b_idx]
                        job.counts[c_idx] += 1
                        job.b_state[b_idx] = "complete"
                        touched_la_sids.add(sid)
                        continue
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            # 4. Apply lookahead player rollout steps
            for sid, b_idx, ch in la_p_cmds:
                slot = slots.get(sid)
                if slot is not None and slot.la_job is not None:
                    job = slot.la_job
                    job.branch_steps[b_idx] += 1
                    try:
                        step_d = job.branches[b_idx].step_player(int(ch))
                    except Exception as exc:
                        _warn_cap(slot, "lookahead_branch_step_player_exception", extra=f"branch={b_idx} err={exc!r}")
                        c_idx = job.branch_c_idx[b_idx]
                        job.counts[c_idx] += 1
                        job.b_state[b_idx] = "complete"
                        touched_la_sids.add(sid)
                        continue
                    process_branch_step(sid, job, b_idx, step_d)
                    touched_la_sids.add(sid)

            # 5. Finalize completed lookahead jobs
            for sid in sorted(touched_la_sids):
                slot = slots.get(sid)
                if slot is not None:
                    try_finish_lookahead(slot)

            # 6. Apply main player decisions (OOC or Combat)
            for sid, choice in main_p_cmds:
                slot = slots.get(sid)
                if slot is None:
                    continue
                slot.player_decisions += 1
                if slot.mode == "combat":
                    slot.combat_steps += 1
                    try:
                        row = slot.cbt_env.step(int(choice))
                    except Exception:
                        finalize_slot(slot, error=True)
                        continue
                    process_combat_row(slot, row)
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

            # 7. Apply main enemy Raw Neural decisions (greedy for T=0.0, deterministic temp sampling for T>0)
            for sid, act_or_probs in main_e_cmds:
                slot = slots.get(sid)
                if slot is None or slot.cbt_env is None:
                    continue
                n_opts = slot.pending_enemy_n_opts
                if isinstance(act_or_probs, int):
                    choice = act_or_probs
                else:
                    probs_arr = np.asarray(act_or_probs[:n_opts], dtype=np.float64)
                    choice = _sample_categorical_deterministic(
                        probs_arr,
                        run_seed=slot.seed,
                        floor=slot.pending_enemy_floor,
                        eff_turn=slot.pending_enemy_eff_turn,
                        enemy_idx=slot.pending_enemy_idx,
                        enemy_decisions=slot.enemy_decisions,
                        salt=0x52415754454D5002,
                    )
                if n_opts > 0 and not (0 <= int(choice) < n_opts):
                    slot.cyclebag_illegal_moves += 1
                slot.pending_enemy_n_opts = 0
                slot.enemy_decisions += 1
                slot.combat_steps += 1
                try:
                    row = slot.cbt_env.step_enemy(int(choice))
                except Exception:
                    finalize_slot(slot, error=True)
                    continue
                process_combat_row(slot, row)

            # 8. Open new paired-seed slots
            for sid, seed, char in open_cmds:
                rm_kwargs: dict[str, Any] = dict(
                    character=char,
                    ascension_level=ascension_level,
                    neow_start=True,
                    act1="roll",
                    game_version="v0.111.0",
                    mode="agent",
                    interactive_potion_swap=True,
                )
                if spec.use_cycle_bag:
                    rm_kwargs["enemy_ai_mode"] = "fair_cycle_bag_external"
                rm = sts2_rs_em.RunManager(int(seed), **rm_kwargs)
                driver = sts2_rs_em.E2eDriver(int(seed))
                slot = _BenchSlot(sid=sid, seed=seed, char=char, rm=rm, driver=driver)
                slots[sid] = slot
                advance_ooc(slot)

            main_p_rb = C.compact_rows(T.row_batch(ready_main_p_toks)) if ready_main_p_toks else None
            main_e_batch = stack_enemy_obs(ready_main_e_obs) if ready_main_e_obs else None
            la_p_rb = C.compact_rows(T.row_batch(ready_la_p_toks)) if ready_la_p_toks else None
            la_e_batch = stack_enemy_obs(ready_la_e_obs) if ready_la_e_obs else None
            la_v_batch = stack_enemy_obs(ready_la_v_obs) if ready_la_v_obs else None
            la_raw_batch = stack_enemy_obs(ready_la_raw_obs) if ready_la_raw_obs else None

            active_info: list[dict[str, Any]] = []
            if len(slots) <= 2:
                for sl in slots.values():
                    try:
                        fl = int(sl.rm.total_floor())
                    except Exception:
                        fl = -1
                    active_info.append(
                        {
                            "sid": sl.sid,
                            "char": sl.char,
                            "seed": sl.seed,
                            "floor": fl,
                            "step_count": _slot_total_steps(sl),
                            "combat_steps": sl.combat_steps,
                            "combat_turn": sl.cur_combat_turn,
                            "encounter": sl.cur_combat_encounter,
                            "in_lookahead": sl.la_job is not None,
                        }
                    )

            conn.send(
                (
                    "batch",
                    ready_main_p_sids,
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
                    active_info,
                )
            )


class AllTierBenchmarkPool:
    """High-throughput multi-worker pool supporting all 5 paired-seed tier arms."""

    def __init__(
        self,
        n_workers: int,
        tok_weights_path: pathlib.Path,
        ambush_emw_path: pathlib.Path,
    ) -> None:
        self.n_workers = n_workers
        ctx = mp.get_context("spawn")
        self.procs: list[Any] = []
        self.conns: list[Any] = []
        for wid in range(n_workers):
            pc, cc = ctx.Pipe(duplex=True)
            p = ctx.Process(
                target=_bench_worker_loop,
                args=(cc, wid, str(tok_weights_path), str(ambush_emw_path)),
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

    def _recv_worker(self, w: int, timeout_s: float = WORKER_RECV_TIMEOUT_S) -> Any:
        conn = self.conns[w]
        proc = self.procs[w]
        deadline = time.perf_counter() + timeout_s
        while True:
            if conn.poll(1.0):
                try:
                    msg = conn.recv()
                except EOFError as exc:
                    raise RuntimeError(
                        f"Benchmark worker {w} closed pipe unexpectedly (exitcode={proc.exitcode})"
                    ) from exc
                if isinstance(msg, tuple) and msg and msg[0] == "error":
                    _, wid, tb = msg
                    raise RuntimeError(f"Benchmark worker {wid} raised an exception:\n{tb}")
                return msg
            if not proc.is_alive():
                if conn.poll(0.05):
                    msg = conn.recv()
                    if isinstance(msg, tuple) and msg and msg[0] == "error":
                        _, wid, tb = msg
                        raise RuntimeError(f"Benchmark worker {wid} raised an exception:\n{tb}")
                    return msg
                raise RuntimeError(f"Benchmark worker {w} died unexpectedly (exitcode={proc.exitcode})")
            if time.perf_counter() >= deadline:
                raise TimeoutError(
                    f"Benchmark worker {w} timed out after {timeout_s:.0f}s without responding"
                )

    def run_arm(
        self,
        tasks: list[tuple[int, str]],
        *,
        arm_name: str,
        ascension_level: int,
        main_player_model: Any,
        rollout_player_model: Any,
        enemy_model: EnemiesMindNet,
        k_det: int = LOOKAHEAD_K_FULL,
        tau: float = LOOKAHEAD_TAU,
        rollout_player_temp: float = LOOKAHEAD_ROLLOUT_TEMP,
        max_open: int = 64,
        device: str = "cuda:0",
        torch_seed: int = 20260401,
        label: str = "eval",
    ) -> tuple[list[dict[str, Any]], float]:
        spec = ARM_SPECS[arm_name]
        for c in self.conns:
            c.send(("configure", arm_name, int(ascension_level), int(k_det), float(tau)))
        for w in range(self.n_workers):
            self._recv_worker(w)

        torch.manual_seed(torch_seed)
        if torch.cuda.is_available():
            torch.cuda.manual_seed_all(torch_seed)

        pending = list(tasks)
        total_tasks = len(tasks)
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
        last_log_t = t0
        last_done_t = t0
        last_stuck_log_t = 0.0
        worker_active_info: dict[int, list[dict[str, Any]]] = {w: [] for w in range(self.n_workers)}
        results: list[dict[str, Any]] = []

        main_p_cmds: list[list[tuple[int, int]]] = [[] for _ in range(self.n_workers)]
        main_e_cmds: list[list[tuple[int, Any]]] = [[] for _ in range(self.n_workers)]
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
                    if n_active > 0:
                        stuck = [info for infos in worker_active_info.values() for info in infos]
                        raise RuntimeError(
                            f"[{label}] Deadlock: n_active={n_active} with no pending worker commands. "
                            f"Active slots: {stuck}"
                        )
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
                        w_active_info,
                    ) = self._recv_worker(w)
                    worker_active_info[w] = w_active_info
                    if r_mp_rb is not None:
                        mp_sids.extend(r_mp_sids)
                        mp_rbs.append(r_mp_rb)
                        mp_temps_per_rb.append([0.0] * len(r_mp_sids))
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
                    if d_runs:
                        last_done_t = time.perf_counter()
                    for d in d_runs:
                        results.append(d)
                        owner = slot_owner.pop(d["slot_id"])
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
                        if spec.enemy_temperature <= 0.01:
                            for sid, act in zip(me_sids, acts_all[off : off + n_me], strict=True):
                                main_e_cmds[slot_owner[sid]].append((sid, int(act)))
                        else:
                            probs_me = torch.softmax(
                                logits_fp32[off : off + n_me] / float(spec.enemy_temperature), dim=-1
                            ).cpu().tolist()
                            for sid, pr in zip(me_sids, probs_me, strict=True):
                                main_e_cmds[slot_owner[sid]].append((sid, pr))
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
                        # Prior pi_0 is ALWAYS softmax at T=1.0 (matches lookahead.rs raw_probs_t1)
                        probs_lr = torch.softmax(logits_fp32[off : off + n_lr], dim=-1).cpu().tolist()
                        for sid, act, pr in zip(lr_sids, acts_all[off : off + n_lr], probs_lr, strict=True):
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
                if now - last_log_t >= 30.0:
                    elapsed = now - t0
                    done_n = len(results)
                    wr = (100.0 * sum(1 for r in results if r["won"]) / done_n) if done_n else 0.0
                    print(
                        f"  [{label}] {done_n}/{total_tasks} done | WR={wr:.1f}% | "
                        f"active={n_active} | elapsed={elapsed:.0f}s",
                        flush=True,
                    )
                    last_log_t = now
                if (
                    0 < n_active <= 2
                    and (now - last_done_t) > STUCK_DIAG_AFTER_S
                    and (now - last_stuck_log_t) >= STUCK_DIAG_REPEAT_S
                ):
                    stalled_s = now - last_done_t
                    stuck_infos = [info for infos in worker_active_info.values() for info in infos]
                    for info in stuck_infos:
                        print(
                            f"  [STUCK-DIAG][{label}] active={n_active} stalled={stalled_s:.0f}s | "
                            f"(char={info['char']}, seed={info['seed']}, floor={info['floor']}, "
                            f"step_count={info['step_count']}, in_lookahead={info['in_lookahead']}, "
                            f"combat_steps={info['combat_steps']}, turn={info['combat_turn']}, "
                            f"enc={info['encounter']})",
                            flush=True,
                        )
                    last_stuck_log_t = now

        if torch.cuda.is_available():
            torch.cuda.synchronize()
        wall_s = time.perf_counter() - t0
        results.sort(key=lambda r: (int(r["seed"]), str(r["character"])))
        return results, wall_s


# ---------------------------------------------------------------------------
# Paired Statistical Tests (Exact McNemar + Paired Bootstrap 95% CI)
# ---------------------------------------------------------------------------

def exact_mcnemar_pvalue(b: int, c: int) -> float:
    """Two-sided exact McNemar p-value via binomial distribution on discordant pairs `(b, c)`."""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(k + 1)) * (0.5**n)
    return float(min(1.0, 2.0 * tail))


def paired_winrate_stats(
    arm_rows: list[dict[str, Any]],
    ref_rows: list[dict[str, Any]],
    *,
    n_boot: int = 10_000,
    boot_seed: int = 20260401,
) -> dict[str, Any]:
    """Compute paired ΔWR (pp), 95% paired bootstrap CI, and exact two-sided McNemar p-value."""
    arm_map = {(int(r["seed"]), str(r["character"])): int(bool(r["won"])) for r in arm_rows}
    ref_map = {(int(r["seed"]), str(r["character"])): int(bool(r["won"])) for r in ref_rows}
    common_keys = sorted(set(arm_map.keys()) & set(ref_map.keys()))
    n = len(common_keys)
    if n == 0:
        return {
            "n_paired": 0,
            "delta_wr_pp": 0.0,
            "ci95_lo_pp": 0.0,
            "ci95_hi_pp": 0.0,
            "mcnemar_b_ref_only": 0,
            "mcnemar_c_arm_only": 0,
            "mcnemar_p": 1.0,
        }

    diffs = np.empty(n, dtype=np.float64)
    b_ref_only = 0
    c_arm_only = 0
    for i, key in enumerate(common_keys):
        a = arm_map[key]
        r = ref_map[key]
        diffs[i] = float(a - r)
        if r == 1 and a == 0:
            b_ref_only += 1
        elif r == 0 and a == 1:
            c_arm_only += 1

    delta_pp = float(diffs.mean() * 100.0)
    rng = np.random.default_rng(boot_seed)
    idx = rng.integers(0, n, size=(n_boot, n))
    boot_means = diffs[idx].mean(axis=1) * 100.0
    ci_lo = float(np.percentile(boot_means, 2.5))
    ci_hi = float(np.percentile(boot_means, 97.5))
    p_val = exact_mcnemar_pvalue(b_ref_only, c_arm_only)

    return {
        "n_paired": n,
        "delta_wr_pp": round(delta_pp, 2),
        "ci95_lo_pp": round(ci_lo, 2),
        "ci95_hi_pp": round(ci_hi, 2),
        "mcnemar_b_ref_only": int(b_ref_only),
        "mcnemar_c_arm_only": int(c_arm_only),
        "mcnemar_p": float(p_val),
    }


def _summarize_rows(rows: list[dict[str, Any]], wall_s: float) -> dict[str, Any]:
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
    n_amb_by_act = {
        "1": sum(r["normal_ambushes_act1"] for r in rows),
        "2": sum(r["normal_ambushes_act2"] for r in rows),
        "3": sum(r["normal_ambushes_act3"] for r in rows),
    }
    tot_e_amb = sum(r["elite_ambushes_total"] for r in rows)
    e_amb_by_act_cnt = Counter(r["elite_ambush_act"] for r in rows if r["elite_ambushes_total"] > 0)
    e_amb_by_act = {str(a): int(e_amb_by_act_cnt.get(a, 0)) for a in (1, 2, 3)}
    tot_e_rooms = sum(r["elite_rooms_entered"] for r in rows)

    norm_cbt = sum(r["normal_combats_total"] for r in rows)
    norm_hp = sum(r["normal_hp_lost_total"] for r in rows)
    norm_kills = sum(r["normal_enemy_kills"] for r in rows)
    amb_n_cbt = sum(r["ambushed_normal_total"] for r in rows)
    amb_n_hp = sum(r["ambushed_normal_hp_lost"] for r in rows)
    non_amb_n_cbt = sum(r["non_ambushed_normal_total"] for r in rows)
    non_amb_n_hp = sum(r["non_ambushed_normal_hp_lost"] for r in rows)

    elite_cbt = sum(r["elite_combats_total"] for r in rows)
    elite_hp = sum(r["elite_hp_lost_total"] for r in rows)
    elite_kills = sum(r["elite_enemy_kills"] for r in rows)
    amb_e_cbt = sum(r["ambushed_elite_total"] for r in rows)
    amb_e_hp = sum(r["ambushed_elite_hp_lost"] for r in rows)
    non_amb_e_cbt = sum(r["non_ambushed_elite_total"] for r in rows)
    non_amb_e_hp = sum(r["non_ambushed_elite_hp_lost"] for r in rows)

    boss_cbt = sum(r["boss_combats_total"] for r in rows)
    boss_hp = sum(r["boss_hp_lost_total"] for r in rows)
    boss_kills = sum(r["boss_enemy_kills"] for r in rows)

    la_tot = sum(r["lookahead_decisions_total"] for r in rows)
    la_norm = sum(r["lookahead_decisions_normal"] for r in rows)
    la_norm_k4 = sum(r["lookahead_decisions_normal_k4"] for r in rows)
    la_norm_k2 = sum(r["lookahead_decisions_normal_k2"] for r in rows)
    la_amb_norm = sum(r["lookahead_decisions_ambushed_normal"] for r in rows)
    la_elite = sum(r["lookahead_decisions_elite"] for r in rows)
    la_boss = sum(r["lookahead_decisions_boss"] for r in rows)
    la_event = sum(r["lookahead_decisions_event"] for r in rows)
    la_k2_swarm = sum(r["lookahead_k2_swarm_triggers"] for r in rows)
    la_disagree = sum(r["lookahead_disagree_vs_raw"] for r in rows)

    cb_viol = sum(r["cyclebag_illegal_moves"] for r in rows)
    amb_viol = sum(r["ambush_rule_violations"] for r in rows)
    illegal_sw = sum(r["illegal_swaps"] for r in rows)

    return {
        "n_runs": n,
        "wall_s": round(wall_s, 2),
        "wins": wins,
        "win_rate_pct": round(100.0 * wins / n, 2),
        "mean_floor": round(sum(r["floor"] for r in rows) / n, 2),
        "act2_plus_pct": round(100.0 * act2_plus / n, 2),
        "act3_plus_pct": round(100.0 * act3_plus / n, 2),
        "errors": errors,
        "mean_hp_lost_per_combat": round(tot_hp / max(1, tot_cbt), 2),
        "mean_potions_per_run": round(tot_pots / n, 2),
        "normal_combats_total": norm_cbt,
        "normal_hp_lost_mean": round(norm_hp / max(1, norm_cbt), 2) if norm_cbt > 0 else 0.0,
        "normal_kill_rate_pct": round(100.0 * norm_kills / max(1, norm_cbt), 2) if norm_cbt > 0 else 0.0,
        "ambushed_normal_total": amb_n_cbt,
        "ambushed_normal_hp_lost_mean": round(amb_n_hp / max(1, amb_n_cbt), 2) if amb_n_cbt > 0 else 0.0,
        "non_ambushed_normal_hp_lost_mean": round(non_amb_n_hp / max(1, non_amb_n_cbt), 2) if non_amb_n_cbt > 0 else 0.0,
        "elite_rooms_entered": tot_e_rooms,
        "elite_combats_total": elite_cbt,
        "elite_hp_lost_mean": round(elite_hp / max(1, elite_cbt), 2) if elite_cbt > 0 else 0.0,
        "elite_kill_rate_pct": round(100.0 * elite_kills / max(1, elite_cbt), 2) if elite_cbt > 0 else 0.0,
        "ambushed_elite_total": amb_e_cbt,
        "ambushed_elite_hp_lost_mean": round(amb_e_hp / max(1, amb_e_cbt), 2) if amb_e_cbt > 0 else 0.0,
        "non_ambushed_elite_hp_lost_mean": round(non_amb_e_hp / max(1, non_amb_e_cbt), 2) if non_amb_e_cbt > 0 else 0.0,
        "boss_combats_total": boss_cbt,
        "boss_hp_lost_mean": round(boss_hp / max(1, boss_cbt), 2) if boss_cbt > 0 else 0.0,
        "boss_kill_rate_pct": round(100.0 * boss_kills / max(1, boss_cbt), 2) if boss_cbt > 0 else 0.0,
        "normal_ambushes_total": tot_n_amb,
        "normal_ambushes_per_run": round(tot_n_amb / n, 2),
        "normal_ambushes_by_act": n_amb_by_act,
        "elite_ambushes_total": tot_e_amb,
        "elite_ambush_rate_pct": round(100.0 * tot_e_amb / n, 2),
        "elite_ambush_by_act": e_amb_by_act,
        "lookahead_decisions_total": la_tot,
        "lookahead_decisions_normal": la_norm,
        "lookahead_decisions_normal_k4": la_norm_k4,
        "lookahead_decisions_normal_k2": la_norm_k2,
        "lookahead_decisions_ambushed_normal": la_amb_norm,
        "lookahead_decisions_elite": la_elite,
        "lookahead_decisions_boss": la_boss,
        "lookahead_decisions_event": la_event,
        "lookahead_k2_swarm_triggers": la_k2_swarm,
        "lookahead_disagree_vs_raw": la_disagree,
        "lookahead_disagree_pct": round(100.0 * la_disagree / max(1, la_tot), 2) if la_tot > 0 else 0.0,
        "cyclebag_illegal_moves": cb_viol,
        "ambush_rule_violations": amb_viol,
        "illegal_swaps": illegal_sw,
    }


def summarize_suite_arm(
    rows: list[dict[str, Any]],
    wall_s: float,
    *,
    include_per_char: bool,
    vanilla_rows: list[dict[str, Any]] | None = None,
    random_bag_rows: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    out = _summarize_rows(rows, wall_s)
    if vanilla_rows is not None:
        out["vs_vanilla"] = paired_winrate_stats(rows, vanilla_rows)
    if random_bag_rows is not None:
        out["vs_random_bag"] = paired_winrate_stats(rows, random_bag_rows)

    if include_per_char:
        per_char: dict[str, Any] = {}
        for ch in CHARACTERS:
            ch_rows = [r for r in rows if r["character"] == ch]
            if not ch_rows:
                continue
            ch_sum = _summarize_rows(ch_rows, 0.0)
            if vanilla_rows is not None:
                v_ch = [r for r in vanilla_rows if r["character"] == ch]
                ch_sum["vs_vanilla"] = paired_winrate_stats(ch_rows, v_ch)
            if random_bag_rows is not None:
                rb_ch = [r for r in random_bag_rows if r["character"] == ch]
                ch_sum["vs_random_bag"] = paired_winrate_stats(ch_rows, rb_ch)
            per_char[ch] = ch_sum
        out["per_char"] = per_char
    return out


def _fmt_p(p: float) -> str:
    if p < 1e-4:
        return f"{p:.2e}"
    return f"{p:.4f}"


def _fmt_ci(stat: dict[str, Any] | None) -> str:
    if not stat or stat.get("n_paired", 0) == 0:
        return "—"
    return f"{stat['delta_wr_pp']:+.2f}pp [{stat['ci95_lo_pp']:+.2f}, {stat['ci95_hi_pp']:+.2f}] (p={_fmt_p(stat['mcnemar_p'])})"


def build_summary_markdown(payload: dict[str, Any]) -> str:
    cfg = payload["config"]
    lines: list[str] = [
        "# EnemiesMind v0.2.0 — All-Tier Paired-Seed Benchmark (`Kasual`, `Normal`, `Hardcore`)",
        "",
        "## Benchmark Configuration",
        f"- **Enemy Neural Weights:** `{cfg['enemy_emw']['path']}` (`EMW1`, `{cfg['enemy_emw'].get('n_params')}` params)",
        f"- **Ambush Weights:** `{cfg['ambush_emw']}` (`EMAMB2`)",
        f"- **Tier-Scaled Stack:**",
        "  - **`kasual_v0_2_0` (Tier 0, `T=3.0`):** Normal Ambush (`max 1/Act`, `cd 2`, `margin 0.12`, `tau_scale 1.25`, `FairIntel >= 5C`), Elite Ambush OFF, Lookahead OFF (pure lightweight Raw Neural on all rooms).",
        "  - **`normal_v0_2_0` (Tier 1, `T=1.25`):** Normal Ambush (`max 2/Act`, `cd 2`, `margin 0.08`, `tau_scale 1.05`, `FairIntel >= 5C`), Elite Ambush `1x/Run` Trump Card (`FairIntel >= 10C`, Act margins `0.28/0.20/0.12`, same-Act Normal forfeit), Lookahead (`K=4, tau=0.40`, `FairIntel >= 5C`) on Elite + Boss + Ambushed Normal.",
        "  - **`hardcore_v0_2_0` (Tier 2, `T=0.0`):** Normal Ambush (`max 3/Act`, `cd 1`, `margin 0.055`, `tau_scale 0.78`, `FairIntel >= 5C`), Elite Ambush `1x/Run` Trump Card (`FairIntel >= 10C`, Act margins `0.22/0.14/0.08`, same-Act Normal forfeit), Lookahead (`FairIntel >= 5C`, `tau=0.40`) on ALL Rooms (`K=4` on Elite, Boss, Ambushed Normal, and `1-2` enemy Normal; `K=2` swarm guard on `>= 3` living enemy regular Normal).",
        f"- **Runtime Settings:** `device={cfg['device']}`, `n_workers={cfg['n_workers']}`, `max_open={cfg['max_open']}`, `total_wall_s={payload['total_wall_s']:.1f}s`",
        "",
    ]

    for suite_key, suite_title in (
        ("allchar_a10", "Suite A: `allchar.e2ew` @ Ascension 10 (5 Characters, Paired Seeds)"),
        ("ic60m_a3", "Suite B: `ic_60m_ema0996.e2ew` @ Ascension 3 (Ironclad, Paired Seeds)"),
    ):
        suite = payload["suites"].get(suite_key)
        if not suite or not suite.get("arms"):
            continue
        arms = suite["arms"]
        n_runs = suite["n_runs"]
        lines.append(f"## {suite_title} (`N={n_runs}`)")
        lines.append("")
        lines.append(
            "| Arm | WR% | ΔWR vs Vanilla (95% CI, McNemar p) | ΔWR vs RandomBag (95% CI, McNemar p) | "
            "MeanFloor | NormHP/Cbt | EliteHP/Cbt | BossHP/Cbt | NormAmb/Run | EliteAmb% (A1/A2/A3) | "
            "LA Triggers (Norm / AmbN / Elite / Boss) | K2 Swarm | Viol (CB/Amb) | Wall (s) |"
        )
        lines.append("|---|---:|---|---|---:|---:|---:|---:|---:|---|---|---:|---:|---:|")
        for arm_name in ALL_ARM_NAMES:
            if arm_name not in arms:
                continue
            s = arms[arm_name]
            ea = s["elite_ambush_by_act"]
            ea_str = f"{s['elite_ambush_rate_pct']:.1f}% ({ea.get('1', 0)}/{ea.get('2', 0)}/{ea.get('3', 0)})"
            la_str = (
                f"{s['lookahead_decisions_total']} "
                f"({s['lookahead_decisions_normal']} / {s['lookahead_decisions_ambushed_normal']} / "
                f"{s['lookahead_decisions_elite']} / {s['lookahead_decisions_boss']})"
            )
            viol_str = f"{s['cyclebag_illegal_moves']}/{s['ambush_rule_violations'] + s['illegal_swaps']}"
            vs_v = "Baseline" if arm_name == "vanilla" else _fmt_ci(s.get("vs_vanilla"))
            vs_rb = "Baseline" if arm_name == "random_bag" else _fmt_ci(s.get("vs_random_bag"))
            bold = "**" if arm_name == "hardcore_v0_2_0" else ""
            lines.append(
                f"| {bold}{arm_name}{bold} | {bold}{s['win_rate_pct']:.2f}%{bold} | {vs_v} | {vs_rb} | "
                f"{s['mean_floor']:.2f} | {s['normal_hp_lost_mean']:.2f} | {s['elite_hp_lost_mean']:.2f} | "
                f"{s['boss_hp_lost_mean']:.2f} | {s['normal_ambushes_per_run']:.2f} | {ea_str} | "
                f"{la_str} | {s['lookahead_k2_swarm_triggers']} | {viol_str} | {s['wall_s']:.1f} |"
            )
        lines.append("")

        if suite_key == "allchar_a10":
            lines.append("### Per-Character Breakdown (`allchar` @ A10)")
            lines.append("")
            arm_cols = [a for a in ALL_ARM_NAMES if a in arms]
            hdr = "| Character | " + " | ".join(f"{a} WR% (Floor)" for a in arm_cols) + " |"
            sep = "|---|" + "|".join(["---:"] * len(arm_cols)) + "|"
            lines.append(hdr)
            lines.append(sep)
            for ch in CHARACTERS:
                cells = []
                for a in arm_cols:
                    pc = arms[a].get("per_char", {}).get(ch)
                    if pc:
                        cells.append(f"{pc['win_rate_pct']:.1f}% ({pc['mean_floor']:.1f})")
                    else:
                        cells.append("—")
                lines.append(f"| {ch} | " + " | ".join(cells) + " |")
            lines.append("")

    return "\n".join(lines) + "\n"


def _atomic_write_text(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(content, encoding="utf-8")
    os.replace(tmp, path)


def _refresh_paired_stats(
    arms_summary: dict[str, Any],
    arm_outcomes: dict[str, list[dict[str, Any]]],
    *,
    include_per_char: bool,
) -> None:
    vanilla_rows = arm_outcomes.get("vanilla")
    random_bag_rows = arm_outcomes.get("random_bag")
    for arm_name, summary in arms_summary.items():
        rows = arm_outcomes.get(arm_name)
        if not rows:
            continue
        if vanilla_rows is not None:
            summary["vs_vanilla"] = paired_winrate_stats(rows, vanilla_rows)
        if random_bag_rows is not None:
            summary["vs_random_bag"] = paired_winrate_stats(rows, random_bag_rows)
        if include_per_char and isinstance(summary.get("per_char"), dict):
            for ch, ch_sum in summary["per_char"].items():
                ch_rows = [r for r in rows if r["character"] == ch]
                if not ch_rows:
                    continue
                if vanilla_rows is not None:
                    v_ch = [r for r in vanilla_rows if r["character"] == ch]
                    ch_sum["vs_vanilla"] = paired_winrate_stats(ch_rows, v_ch)
                if random_bag_rows is not None:
                    rb_ch = [r for r in random_bag_rows if r["character"] == ch]
                    ch_sum["vs_random_bag"] = paired_winrate_stats(ch_rows, rb_ch)


def main() -> None:
    ap = argparse.ArgumentParser(description="All-Tier Paired-Seed Benchmark (Kasual/Normal/Hardcore) for EnemiesMind v0.2.0")
    ap.add_argument("--suite", choices=("both", "allchar", "ic60m"), default="both")
    ap.add_argument("--arms", nargs="+", choices=ALL_ARM_NAMES, default=list(ALL_ARM_NAMES))
    ap.add_argument("--n-per-char", type=int, default=100, help="Seeds per character for allchar @ A10 (5 chars -> N=500)")
    ap.add_argument("--ic-n", type=int, default=100, help="Seeds for ic_60m @ A3 (Ironclad -> N=100)")
    ap.add_argument("--allchar-asc", type=int, default=10, help="Ascension level for Suite A (allchar)")
    ap.add_argument("--ic-asc", type=int, default=3, help="Ascension level for Suite B (ic_60m)")
    ap.add_argument("--n-workers", type=int, default=8)
    ap.add_argument("--max-open", type=int, default=64)
    ap.add_argument("--k-det", type=int, default=LOOKAHEAD_K_FULL)
    ap.add_argument("--tau", type=float, default=LOOKAHEAD_TAU)
    ap.add_argument("--enemy-emw", type=str, default=str(DEFAULT_ENEMY_EMW_PATH))
    ap.add_argument("--ambush-emw", type=str, default=str(DEFAULT_AMBUSH_EMW_PATH))
    ap.add_argument("--out-json", type=str, default=str(DEFAULT_OUT_JSON))
    ap.add_argument("--out-md", type=str, default=str(DEFAULT_OUT_MD))
    ap.add_argument("--seed-start", type=int, default=EVAL_SEED_START)
    ap.add_argument("--resume", action="store_true", help="Resume from existing --out-json, skipping already-completed arms")
    ap.add_argument(
        "--force-arms",
        nargs="+",
        choices=ALL_ARM_NAMES,
        default=[],
        help="With --resume, force re-running ONLY these arms while keeping other completed arms from --out-json",
    )
    args = ap.parse_args()
    force_arms_set = set(args.force_arms or [])

    t_total = time.perf_counter()
    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    enemy_emw_path = pathlib.Path(args.enemy_emw)
    ambush_emw_path = pathlib.Path(args.ambush_emw)
    out_json = pathlib.Path(args.out_json)
    out_md = pathlib.Path(args.out_md)

    run_allchar = args.suite in ("both", "allchar") and args.n_per_char > 0
    run_ic60m = args.suite in ("both", "ic60m") and args.ic_n > 0 and IC60M_WEIGHTS_PATH.exists()

    gpu_name = torch.cuda.get_device_name(0) if torch.cuda.is_available() else "CPU"
    print(
        f"[EnemiesMind v0.2.0 All-Tier Benchmark] device={device} ({gpu_name}) | "
        f"workers={args.n_workers} | max_open={args.max_open} | K_full={args.k_det} | K_swarm={LOOKAHEAD_K_SWARM} | "
        f"tau={args.tau:.2f} | resume={args.resume}",
        flush=True,
    )
    print(
        f"  Suites: allchar@A{args.allchar_asc}={'ON (N=' + str(5 * args.n_per_char) + ')' if run_allchar else 'OFF'} | "
        f"ic60m@A{args.ic_asc}={'ON (N=' + str(args.ic_n) + ')' if run_ic60m else 'OFF'}",
        flush=True,
    )
    print(f"  Arms: {', '.join(args.arms)}", flush=True)
    if force_arms_set:
        print(f"  Force re-run arms: {', '.join(a for a in ALL_ARM_NAMES if a in force_arms_set)}", flush=True)

    allchar_model, allchar_info = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    ic60m_model, ic60m_info = (
        load_allchar_e2ew(IC60M_WEIGHTS_PATH, device=device) if run_ic60m else (None, None)
    )
    enemy_model, enemy_info = load_enemiesmind_emw(enemy_emw_path, device=device)

    suites_payload: dict[str, Any] = {}
    if args.resume and out_json.exists():
        try:
            prev = json.loads(out_json.read_text(encoding="utf-8"))
            if isinstance(prev, dict) and isinstance(prev.get("suites"), dict):
                suites_payload = dict(prev["suites"])
                print(f"  [RESUME] Loaded checkpoint from {out_json}", flush=True)
        except Exception as exc:
            print(f"  [RESUME][WARN] Could not parse existing {out_json}: {exc!r} (starting fresh)", flush=True)

    tier_configs = {
        name: {
            "difficulty_tier": sp.difficulty_tier,
            "enemy_temperature": sp.enemy_temperature,
            "use_lookahead": sp.use_lookahead,
            "lookahead_on_ambushed_normal": sp.lookahead_on_ambushed_normal,
            "lookahead_all_rooms": sp.lookahead_all_rooms,
            "lookahead_k_full": args.k_det,
            "lookahead_k_swarm": sp.lookahead_swarm_k,
            "lookahead_swarm_threshold": sp.lookahead_swarm_threshold,
            "use_normal_ambush": sp.use_normal_ambush,
            "normal_quota": sp.normal_quota,
            "normal_cooldown_combats": sp.normal_cooldown_combats,
            "normal_margin_min": sp.normal_margin_min,
            "normal_tau_hold_scale": sp.normal_tau_hold_scale,
            "use_elite_ambush": sp.use_elite_ambush,
            "elite_margin_min_by_act": {str(k): v for k, v in sp.elite_margin_min_map.items()} if sp.use_elite_ambush else {},
            "elite_tau_hold_scale": sp.elite_tau_hold_scale if sp.use_elite_ambush else 0.0,
        }
        for name, sp in ARM_SPECS.items()
    }

    def _build_and_save_outputs() -> dict[str, Any]:
        elapsed_s = time.perf_counter() - t_total
        payload = {
            "total_wall_s": round(elapsed_s, 2),
            "config": {
                "device": device,
                "gpu_name": gpu_name,
                "n_workers": args.n_workers,
                "max_open": args.max_open,
                "seed_start": args.seed_start,
                "n_per_char": args.n_per_char,
                "ic_n": args.ic_n,
                "allchar_asc": args.allchar_asc,
                "ic_asc": args.ic_asc,
                "arms": list(args.arms),
                "lookahead_k_det": args.k_det,
                "lookahead_k_swarm": LOOKAHEAD_K_SWARM,
                "lookahead_swarm_threshold": LOOKAHEAD_SWARM_ENEMY_THRESHOLD,
                "lookahead_tau": args.tau,
                "lookahead_rollout_temp": LOOKAHEAD_ROLLOUT_TEMP,
                "lookahead_min_unique_cards": LOOKAHEAD_MIN_UNIQUE_CARDS,
                "tier_arms": tier_configs,
                "enemy_emw": enemy_info,
                "ambush_emw": str(ambush_emw_path),
                "allchar_e2ew": allchar_info,
                "ic60m_e2ew": ic60m_info,
            },
            "suites": suites_payload,
        }
        _atomic_write_text(out_json, json.dumps(payload, indent=2) + "\n")
        _atomic_write_text(out_md, build_summary_markdown(payload))
        return payload

    def _run_suite(
        *,
        suite_key: str,
        tasks: list[tuple[int, str]],
        ascension_level: int,
        tok_weights_path: pathlib.Path,
        main_player_model: Any,
        include_per_char: bool,
    ) -> dict[str, Any]:
        arms_summary: dict[str, Any] = {}
        arm_outcomes: dict[str, list[dict[str, Any]]] = {}

        if args.resume:
            prev_suite = suites_payload.get(suite_key)
            if (
                isinstance(prev_suite, dict)
                and int(prev_suite.get("ascension_level", -1)) == int(ascension_level)
                and int(prev_suite.get("n_runs", -1)) == len(tasks)
                and int(prev_suite.get("seed_start", -1)) == int(args.seed_start)
            ):
                arms_summary = dict(prev_suite.get("arms", {}))
                arm_outcomes = dict(prev_suite.get("arm_outcomes", {}))

        arms_to_run: list[str] = []
        for arm_name in args.arms:
            saved_arm = arms_summary.get(arm_name)
            if (
                args.resume
                and arm_name not in force_arms_set
                and isinstance(saved_arm, dict)
                and int(saved_arm.get("n_runs", -1)) == len(tasks)
            ):
                print(
                    f"  [RESUME] Skipping completed arm '{arm_name}' in {suite_key} "
                    f"(N={saved_arm['n_runs']}, WR={saved_arm.get('win_rate_pct', 0.0):.2f}%, "
                    f"wall={saved_arm.get('wall_s', 0.0):.1f}s)",
                    flush=True,
                )
            else:
                if args.resume and arm_name in force_arms_set and isinstance(saved_arm, dict):
                    print(
                        f"  [FORCE] Re-running arm '{arm_name}' in {suite_key} "
                        f"(overwriting previous N={saved_arm.get('n_runs')}, "
                        f"WR={saved_arm.get('win_rate_pct', 0.0):.2f}%)",
                        flush=True,
                    )
                arms_to_run.append(arm_name)

        if arms_to_run:
            n_w = max(1, min(args.n_workers, len(tasks)))
            pool = AllTierBenchmarkPool(n_w, tok_weights_path, ambush_emw_path)
            try:
                for arm_name in arms_to_run:
                    print(
                        f"\n[{suite_key} A{ascension_level} N={len(tasks)}] arm={arm_name} ({ARM_SPECS[arm_name].label}) ...",
                        flush=True,
                    )
                    rows, wall_s = pool.run_arm(
                        tasks,
                        arm_name=arm_name,
                        ascension_level=ascension_level,
                        main_player_model=main_player_model,
                        rollout_player_model=allchar_model,
                        enemy_model=enemy_model,
                        k_det=args.k_det,
                        tau=args.tau,
                        rollout_player_temp=LOOKAHEAD_ROLLOUT_TEMP,
                        max_open=args.max_open,
                        device=device,
                        torch_seed=20260401,
                        label=f"{suite_key}-{arm_name}",
                    )
                    arm_outcomes[arm_name] = [
                        {"seed": int(r["seed"]), "character": str(r["character"]), "won": bool(r["won"])}
                        for r in rows
                    ]
                    arms_summary[arm_name] = summarize_suite_arm(
                        rows,
                        wall_s,
                        include_per_char=include_per_char,
                        vanilla_rows=arm_outcomes.get("vanilla"),
                        random_bag_rows=arm_outcomes.get("random_bag"),
                    )
                    if arm_name in ("vanilla", "random_bag"):
                        _refresh_paired_stats(arms_summary, arm_outcomes, include_per_char=include_per_char)

                    quick = arms_summary[arm_name]
                    print(
                        f"  -> {arm_name:16s} | WR={quick['win_rate_pct']:6.2f}% | Floor={quick['mean_floor']:5.2f} | "
                        f"NormHP={quick['normal_hp_lost_mean']:5.2f} | EliteHP={quick['elite_hp_lost_mean']:5.2f} | "
                        f"BossHP={quick['boss_hp_lost_mean']:5.2f} | NormAmb={quick['normal_ambushes_per_run']:.2f} | "
                        f"EliteAmb={quick['elite_ambush_rate_pct']:4.1f}% {quick['elite_ambush_by_act']} | "
                        f"LA={quick['lookahead_decisions_total']} "
                        f"(N={quick['lookahead_decisions_normal']},AmbN={quick['lookahead_decisions_ambushed_normal']},"
                        f"E={quick['lookahead_decisions_elite']},B={quick['lookahead_decisions_boss']},K2={quick['lookahead_k2_swarm_triggers']}) | "
                        f"Viol={quick['cyclebag_illegal_moves']}/{quick['ambush_rule_violations'] + quick['illegal_swaps']} | "
                        f"Err={quick['errors']} | {wall_s:.1f}s",
                        flush=True,
                    )
                    suites_payload[suite_key] = {
                        "ascension_level": ascension_level,
                        "n_runs": len(tasks),
                        "seed_start": args.seed_start,
                        "arms": arms_summary,
                        "arm_outcomes": arm_outcomes,
                    }
                    _build_and_save_outputs()
                    print(f"  [AUTOSAVE] Saved {suite_key}/{arm_name} -> {out_json}", flush=True)
            finally:
                pool.close()

        _refresh_paired_stats(arms_summary, arm_outcomes, include_per_char=include_per_char)
        suite_out = {
            "ascension_level": ascension_level,
            "n_runs": len(tasks),
            "seed_start": args.seed_start,
            "arms": arms_summary,
            "arm_outcomes": arm_outcomes,
        }
        suites_payload[suite_key] = suite_out
        _build_and_save_outputs()
        return suite_out

    if run_allchar:
        tasks_allchar = [
            (args.seed_start + i, c)
            for i in range(args.n_per_char)
            for c in CHARACTERS
        ]
        _run_suite(
            suite_key="allchar_a10",
            tasks=tasks_allchar,
            ascension_level=args.allchar_asc,
            tok_weights_path=WEIGHTS_PATH,
            main_player_model=allchar_model,
            include_per_char=True,
        )

    if run_ic60m and ic60m_model is not None:
        tasks_ic60m = [(args.seed_start + i, "Ironclad") for i in range(args.ic_n)]
        _run_suite(
            suite_key="ic60m_a3",
            tasks=tasks_ic60m,
            ascension_level=args.ic_asc,
            tok_weights_path=IC60M_WEIGHTS_PATH,
            main_player_model=ic60m_model,
            include_per_char=False,
        )

    payload = _build_and_save_outputs()
    total_wall_s = payload["total_wall_s"]
    print(f"\n[DONE in {total_wall_s:.1f}s] Saved:\n  - {out_json}\n  - {out_md}", flush=True)


if __name__ == "__main__":
    main()
