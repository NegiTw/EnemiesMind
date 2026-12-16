"""Shared schema, feature encoder, AmbushMatchupNet, .emw export/import, and decision rule
for the Half-Act One-Way Ambush Director (`ambush_v0_1_0.emw`).

Strictly 100% FairIntel & public run state:
  - ZERO hardcoded deck rules (no keyword/archetype regexes)
  - ZERO "after Elite" flag or room-history features
  - Exact CRC32 `stable_hash_id` parity with `enemiesmind-native::obs_encoder.rs`
"""

from __future__ import annotations

import json
import math
import pathlib
import struct
import zlib
from dataclasses import asdict, dataclass
from typing import Any

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

EMW_MAGIC = b"EMW1"
EMW_VERSION = 1

MAX_INTEL_CARDS = 64
MAX_INTEL_RELICS = 16
CARD_VOCAB_SIZE = 512   # crc32 % 511 + 1 (0 = pad)
RELIC_VOCAB_SIZE = 256  # crc32 % 255 + 1 (0 = pad)
ENC_VOCAB_SIZE = 64     # 1..41 = Regular Normal encounters (0 = unknown/pad)
NUM_CHARACTERS = 6      # 0..4 = 5 STS2 chars, 5 = unknown
SCALAR_DIM = 11

CHARACTER_TO_ID: dict[str, int] = {
    "Ironclad": 0,
    "Silent": 1,
    "Defect": 2,
    "Regent": 3,
    "Necrobinder": 4,
}

BASE_ROOMS_BY_ACT: dict[int, float] = {
    1: 15.0,
    2: 14.0,
    3: 13.0,
}

# Canonical sorted list of all 41 Regular Normal encounters across Overgrowth, Underdocks, Hive, Glory
REGULAR_NORMAL_ENCOUNTERS: tuple[str, ...] = (
    # Act 1 Overgrowth (12)
    "CUBEX_CONSTRUCT_NORMAL",
    "FLYCONID_NORMAL",
    "FOGMOG_NORMAL",
    "INKLETS_NORMAL",
    "MAWLER_NORMAL",
    "NIBBITS_NORMAL",
    "OVERGROWTH_CRAWLERS",
    "RUBY_RAIDERS_NORMAL",
    "SLIMES_NORMAL",
    "SLITHERING_STRANGLER_NORMAL",
    "SNAPPING_JAXFRUIT_NORMAL",
    "VINE_SHAMBLER_NORMAL",
    # Act 1 Underdocks (10)
    "CORPSE_SLUGS_NORMAL",
    "CULTISTS_NORMAL",
    "FOSSIL_STALKER_NORMAL",
    "GREMLIN_MERC_NORMAL",
    "HAUNTED_SHIP_NORMAL",
    "LIVING_FOG_NORMAL",
    "PUNCH_CONSTRUCT_NORMAL",
    "SEAPUNK_NORMAL",
    "SEWER_CLAM_NORMAL",
    "TWO_TAILED_RATS_NORMAL",
    # Act 2 Hive (10)
    "BOWLBUGS_NORMAL",
    "CHOMPERS_NORMAL",
    "EXOSKELETONS_NORMAL",
    "HUNTER_KILLER_NORMAL",
    "LOUSE_PROGENITOR_NORMAL",
    "MYTES_NORMAL",
    "OVICOPTER_NORMAL",
    "SLUMBERING_BEETLE_NORMAL",
    "SPINY_TOAD_NORMAL",
    "THE_OBSCURA_NORMAL",
    # Act 3 Glory (9)
    "AXEBOTS_NORMAL",
    "CONSTRUCT_MENAGERIE_NORMAL",
    "FABRICATOR_NORMAL",
    "FROG_KNIGHT_NORMAL",
    "GLOBE_HEAD_NORMAL",
    "OWL_MAGISTRATE_NORMAL",
    "SCROLLS_OF_BITING_NORMAL",
    "SLIMED_BERSERKER_NORMAL",
    "THE_LOST_AND_FORGOTTEN_NORMAL",
)

ENCOUNTER_TO_ID: dict[str, int] = {
    enc: idx + 1 for idx, enc in enumerate(sorted(REGULAR_NORMAL_ENCOUNTERS))
}
ID_TO_ENCOUNTER: dict[int, str] = {v: k for k, v in ENCOUNTER_TO_ID.items()}

QUOTA_BY_TIER: dict[str, int] = {
    "kasual": 1,
    "normal": 2,
    "hardcore": 3,
}

# Decision rule constants (matching blueprint Section 4.1 & Step 3)
FAIR_INTEL_MIN_CARDS = 5
COOLDOWN_NORMAL_COMBATS = 2
MARGIN_MIN = 0.06
CLOSE_CALL_DELTA = 0.04
TIMING_TEMP = 0.02
TOP2_CLOSE_GAP = 0.02

_HASH_CACHE: dict[tuple[int, str], int] = {}


def stable_hash_id(text: str, vocab_size: int) -> int:
    """Exact CRC32 hash parity with `enemiesmind-native::obs_encoder::stable_hash_id`."""
    if not text or vocab_size <= 1:
        return 0
    key = (vocab_size, text)
    val = _HASH_CACHE.get(key)
    if val is not None:
        return val
    h = zlib.crc32(text.encode("utf-8")) & 0xFFFFFFFF
    idx = 1 + (h % (vocab_size - 1))
    _HASH_CACHE[key] = idx
    return idx


def encounter_to_id(enc_id: str) -> int:
    return ENCOUNTER_TO_ID.get(str(enc_id), 0)


def estimate_remaining_normal_floors(act_map: list[dict[str, Any]] | None, next_coord: tuple[int, int] | None, act_index: int, act_floor: int) -> float:
    """Compute expected remaining Normal Monster rooms strictly AFTER `next_coord` in the current Act DAG.

    Uses only the 100% public ActMap graph (exact DAG average over forward paths).
    """
    if not act_map:
        base = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
        return max(0.0, (base - 1.0 - float(act_floor)) * 0.45)

    nodes: dict[tuple[int, int], dict[str, Any]] = {
        (int(p["col"]), int(p["row"])): p for p in act_map
    }
    memo: dict[tuple[int, int], float] = {}

    def expected_from(coord: tuple[int, int], include_self: bool) -> float:
        if include_self and coord in memo:
            return memo[coord]
        node = nodes.get(coord)
        if node is None:
            return 0.0
        children = [tuple(c) for c in node.get("children", []) if tuple(c) in nodes]
        if children:
            child_avg = sum(expected_from(ch, True) for ch in children) / float(len(children))
        else:
            child_avg = 0.0
        self_val = 1.0 if node.get("point_type") == "monster" else 0.0
        if include_self:
            memo[coord] = self_val + child_avg
            return memo[coord]
        return child_avg

    if next_coord is not None and next_coord in nodes:
        return expected_from(next_coord, include_self=False)

    # Fallback if coord not found (e.g. before row 1)
    row1 = [coord for coord in nodes if coord[1] == 1]
    if row1:
        return max(0.0, (sum(expected_from(c, True) for c in row1) / float(len(row1))) - 1.0)
    base = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
    return max(0.0, (base - 1.0 - float(act_floor)) * 0.45)


def encode_ambush_state(
    *,
    character: str,
    act_index: int,
    act_floor: int,
    hp: int,
    max_hp: int,
    n_potions: int,
    max_potions: int,
    quota_rem: int,
    max_quota: int,
    est_normal_floors_rem: float,
    ascension: int,
    normal_combats_done: int,
    fair_intel: dict[str, Any],
) -> dict[str, np.ndarray]:
    """Encode public run state + FairIntel into fixed-shape NumPy arrays."""
    char_id = CHARACTER_TO_ID.get(str(character), 5)
    base_rooms = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
    mhp = max(1.0, float(max_hp))
    mpot = max(1.0, float(max_potions))
    mq = max(1.0, float(max_quota))

    n_uc = int(fair_intel.get("n_unique_cards", 0))
    n_ur = int(fair_intel.get("n_unique_relics", 0))

    scalars = np.zeros(SCALAR_DIM, dtype=np.float32)
    scalars[0] = float(act_index) / 3.0
    scalars[1] = float(act_floor) / base_rooms
    scalars[2] = float(hp) / mhp
    scalars[3] = mhp / 100.0
    scalars[4] = float(n_potions) / mpot
    scalars[5] = float(quota_rem) / mq
    scalars[6] = min(float(est_normal_floors_rem), 15.0) / 10.0
    scalars[7] = min(float(n_uc), 80.0) / 30.0
    scalars[8] = min(float(n_ur), 30.0) / 15.0
    scalars[9] = float(ascension) / 10.0
    scalars[10] = float(normal_combats_done) / 10.0

    card_ids = np.zeros(MAX_INTEL_CARDS, dtype=np.int64)
    card_feats = np.zeros((MAX_INTEL_CARDS, 2), dtype=np.float32)
    card_mask = np.zeros(MAX_INTEL_CARDS, dtype=np.bool_)

    seen_cards = fair_intel.get("seen_cards", [])
    if seen_cards:
        if len(seen_cards) > MAX_INTEL_CARDS:
            seen_cards = sorted(seen_cards, key=lambda x: (-int(x[2]), str(x[0]), bool(x[1])))[:MAX_INTEL_CARDS]
        for i, (cid, upg, cnt) in enumerate(seen_cards):
            card_ids[i] = stable_hash_id(str(cid), CARD_VOCAB_SIZE)
            card_feats[i, 0] = 1.0 if upg else 0.0
            card_feats[i, 1] = math.log1p(float(cnt)) / 4.0
            card_mask[i] = True

    relic_ids = np.zeros(MAX_INTEL_RELICS, dtype=np.int64)
    relic_feats = np.zeros((MAX_INTEL_RELICS, 1), dtype=np.float32)
    relic_mask = np.zeros(MAX_INTEL_RELICS, dtype=np.bool_)

    seen_relics = fair_intel.get("seen_relics", [])
    if seen_relics:
        if len(seen_relics) > MAX_INTEL_RELICS:
            seen_relics = sorted(seen_relics, key=lambda x: (-int(x[1]), str(x[0])))[:MAX_INTEL_RELICS]
        for i, (rid, cnt) in enumerate(seen_relics):
            relic_ids[i] = stable_hash_id(str(rid), RELIC_VOCAB_SIZE)
            relic_feats[i, 0] = math.log1p(float(cnt)) / 4.0
            relic_mask[i] = True

    return {
        "char_id": np.int64(char_id),
        "scalars": scalars,
        "card_ids": card_ids,
        "card_feats": card_feats,
        "card_mask": card_mask,
        "relic_ids": relic_ids,
        "relic_feats": relic_feats,
        "relic_mask": relic_mask,
    }


def extract_ambush_state_from_rm(
    rm: Any,
    *,
    next_coord: tuple[int, int] | None,
    quota_rem: int = 3,
    max_quota: int = 3,
) -> dict[str, np.ndarray]:
    """Read only public RunManager fields + FairIntelMemory right before entering a Monster room."""
    fi = rm.fair_intel()
    act_index = int(rm.act_index)
    act_floor = int(rm.act_floor())
    amap = rm.act_map()
    est_rem = estimate_remaining_normal_floors(amap, next_coord, act_index, act_floor)
    # Public potion count / capacity
    potions = rm.potions() if callable(getattr(rm, "potions", None)) else getattr(rm, "potions", [])
    n_potions = sum(1 for p in potions if p) if isinstance(potions, (list, tuple)) else int(potions)
    mps_attr = getattr(rm, "max_potion_slots", 3)
    max_potions = int(mps_attr() if callable(mps_attr) else mps_attr)
    asc = int(getattr(rm, "ascension_level", 10))
    return encode_ambush_state(
        character=str(rm.character),
        act_index=act_index,
        act_floor=act_floor,
        hp=int(rm.current_hp),
        max_hp=int(rm.max_hp),
        n_potions=n_potions,
        max_potions=max_potions,
        quota_rem=quota_rem,
        max_quota=max_quota,
        est_normal_floors_rem=est_rem,
        ascension=asc,
        normal_combats_done=int(rm.monster_combats_this_act),
        fair_intel=fi,
    )


def compute_danger_target(hp_lost: float, max_hp: float, potions_used: float, died: bool) -> float:
    """Normalized combat danger target: `hp_lost / max_hp + 0.15 * pots + 2.0 * died`."""
    return float(hp_lost) / float(max(1.0, max_hp)) + 0.15 * float(potions_used) + (2.0 if died else 0.0)


@dataclass
class AmbushNetConfig:
    card_vocab_size: int = CARD_VOCAB_SIZE
    relic_vocab_size: int = RELIC_VOCAB_SIZE
    enc_vocab_size: int = ENC_VOCAB_SIZE
    num_characters: int = NUM_CHARACTERS
    scalar_dim: int = SCALAR_DIM
    card_emb_dim: int = 24
    relic_emb_dim: int = 24
    enc_emb_dim: int = 32
    char_emb_dim: int = 8
    card_hidden: int = 64
    relic_hidden: int = 32
    scalar_hidden: int = 64
    state_dim: int = 64
    matchup_hidden: int = 64
    hold_hidden: int = 32

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "AmbushNetConfig":
        return cls(**{k: d[k] for k in cls.__dataclass_fields__ if k in d})


class MaskedAttentionPool(nn.Module):
    def __init__(self, d_in: int) -> None:
        super().__init__()
        self.score = nn.Sequential(
            nn.Linear(d_in, d_in // 2),
            nn.GELU(),
            nn.Linear(d_in // 2, 1),
        )

    def forward(self, x: torch.Tensor, mask: torch.Tensor) -> torch.Tensor:
        any_valid = mask.any(dim=1)  # [B]
        scores = self.score(x).squeeze(-1)  # [B, L]
        scores = scores.masked_fill(~mask, -1e9)
        safe_scores = torch.where(any_valid.unsqueeze(1), scores, torch.zeros_like(scores))
        weights = torch.softmax(safe_scores, dim=1) * mask.to(x.dtype)
        pooled = torch.bmm(weights.unsqueeze(1), x).squeeze(1)
        return pooled * any_valid.unsqueeze(1).to(x.dtype)


class AmbushMatchupNet(nn.Module):
    """~49K-parameter (`< 0.21 MB` fp32) FairIntel Ambush Matchup & HOLD Network."""

    def __init__(self, cfg: AmbushNetConfig | None = None) -> None:
        super().__init__()
        self.cfg = cfg or AmbushNetConfig()
        c = self.cfg

        self.card_emb = nn.Embedding(c.card_vocab_size, c.card_emb_dim, padding_idx=0)
        self.relic_emb = nn.Embedding(c.relic_vocab_size, c.relic_emb_dim, padding_idx=0)
        self.enc_emb = nn.Embedding(c.enc_vocab_size, c.enc_emb_dim, padding_idx=0)
        self.char_emb = nn.Embedding(c.num_characters, c.char_emb_dim)

        self.card_proj = nn.Linear(c.card_emb_dim + 2, c.card_hidden)
        self.card_pool = MaskedAttentionPool(c.card_hidden)

        self.relic_proj = nn.Linear(c.relic_emb_dim + 1, c.relic_hidden)
        self.relic_pool = MaskedAttentionPool(c.relic_hidden)

        self.scalar_proj = nn.Linear(c.scalar_dim + c.char_emb_dim, c.scalar_hidden)

        fusion_in = c.card_hidden + c.relic_hidden + c.scalar_hidden
        self.state_fc = nn.Linear(fusion_in, c.state_dim)
        self.state_ln = nn.LayerNorm(c.state_dim)

        # Bilinear Matchup Head: concat[z_s (64), enc (32), proj(z_s) * enc (32)] -> 64 -> 1
        self.drop = nn.Dropout(0.15)
        self.bilinear_proj = nn.Linear(c.state_dim, c.enc_emb_dim)
        self.matchup_fc1 = nn.Linear(c.state_dim + 2 * c.enc_emb_dim, c.matchup_hidden)
        self.matchup_fc2 = nn.Linear(c.matchup_hidden, 1)

        # Learned HOLD Opportunity-Cost Head: concat[z_s (64), quota_rem, est_floors_rem] -> 32 -> 1
        self.hold_fc1 = nn.Linear(c.state_dim + 2, c.hold_hidden)
        self.hold_fc2 = nn.Linear(c.hold_hidden, 1)

    def encode_state(
        self,
        char_id: torch.Tensor,
        scalars: torch.Tensor,
        card_ids: torch.Tensor,
        card_feats: torch.Tensor,
        card_mask: torch.Tensor,
        relic_ids: torch.Tensor,
        relic_feats: torch.Tensor,
        relic_mask: torch.Tensor,
    ) -> torch.Tensor:
        ce = self.card_emb(card_ids)
        ch = F.gelu(self.card_proj(torch.cat([ce, card_feats], dim=-1)))
        cp = self.card_pool(ch, card_mask)

        re = self.relic_emb(relic_ids)
        rh = F.gelu(self.relic_proj(torch.cat([re, relic_feats], dim=-1)))
        rp = self.relic_pool(rh, relic_mask)

        che = self.char_emb(char_id)
        sh = F.gelu(self.scalar_proj(torch.cat([scalars, che], dim=-1)))

        fused = torch.cat([cp, rp, sh], dim=-1)
        z_s = F.gelu(self.state_ln(self.state_fc(fused)))
        return z_s

    def score_encounters(self, z_s: torch.Tensor, enc_ids: torch.Tensor) -> torch.Tensor:
        """Predict normalized danger `d_hat(s, e)` for `[B, K]` (or `[B]`) candidate encounter IDs."""
        single = enc_ids.dim() == 1
        if single:
            enc_ids = enc_ids.unsqueeze(1)  # [B, 1]
        B, K = enc_ids.shape
        z_d = self.drop(z_s)
        ee = self.enc_emb(enc_ids)  # [B, K, D_e]
        zp = self.bilinear_proj(z_d).unsqueeze(1).expand(B, K, -1)  # [B, K, D_e]
        z_exp = z_d.unsqueeze(1).expand(B, K, -1)  # [B, K, D_s]
        h = torch.cat([z_exp, ee, zp * ee], dim=-1)
        out = self.matchup_fc2(self.drop(F.gelu(self.matchup_fc1(h)))).squeeze(-1)  # [B, K]
        return out.squeeze(1) if single else out

    def predict_hold_tau(
        self,
        z_s: torch.Tensor,
        quota_rem_norm: torch.Tensor,
        est_floors_rem_norm: torch.Tensor,
    ) -> torch.Tensor:
        """Predict learned opportunity-cost threshold `tau_hold(s) >= 0`."""
        inp = torch.cat(
            [z_s, quota_rem_norm.unsqueeze(-1), est_floors_rem_norm.unsqueeze(-1)],
            dim=-1,
        )
        raw = self.hold_fc2(F.gelu(self.hold_fc1(inp))).squeeze(-1)
        return F.softplus(raw)


def count_parameters(model: nn.Module) -> int:
    return sum(p.numel() for p in model.parameters())


def export_ambush_emw(model: AmbushMatchupNet, out_path: pathlib.Path) -> dict[str, Any]:
    """Export `AmbushMatchupNet` + encounter table to `EMW1` fp32 binary format (`< 0.5 MB`)."""
    model_cpu = model.eval().cpu()
    sd = model_cpu.state_dict()
    tensors_meta: list[dict[str, Any]] = []
    chunks: list[bytes] = []
    offset = 0
    for name, tensor in sd.items():
        arr = np.ascontiguousarray(tensor.detach().numpy(), dtype="<f4")
        raw = arr.tobytes()
        tensors_meta.append(
            {
                "name": name,
                "shape": list(arr.shape),
                "offset": offset,
            }
        )
        chunks.append(raw)
        offset += len(raw)

    header = {
        "format": "ambush_v0_1_0",
        "version": "0.1.0",
        "n_params": count_parameters(model_cpu),
        "n_tensors": len(tensors_meta),
        "cfg": model_cpu.cfg.to_dict(),
        "encounter_to_id": ENCOUNTER_TO_ID,
        "character_to_id": CHARACTER_TO_ID,
        "decision_rule": {
            "fair_intel_min_cards": FAIR_INTEL_MIN_CARDS,
            "cooldown_normal_combats": COOLDOWN_NORMAL_COMBATS,
            "margin_min": MARGIN_MIN,
            "close_call_delta": CLOSE_CALL_DELTA,
            "timing_temp": TIMING_TEMP,
            "top2_close_gap": TOP2_CLOSE_GAP,
            "quota_by_tier": QUOTA_BY_TIER,
        },
        "tensors": tensors_meta,
        "data_bytes": offset,
    }
    header_bytes = json.dumps(header, separators=(",", ":")).encode("utf-8")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as f:
        f.write(EMW_MAGIC)
        f.write(struct.pack("<II", EMW_VERSION, len(header_bytes)))
        f.write(header_bytes)
        for ch in chunks:
            f.write(ch)
    return {
        "path": str(out_path),
        "size_bytes": out_path.stat().st_size,
        "size_kb": out_path.stat().st_size / 1024.0,
        "n_params": header["n_params"],
        "n_tensors": header["n_tensors"],
    }


def load_ambush_emw(path: pathlib.Path, device: str = "cpu") -> tuple[AmbushMatchupNet, dict[str, Any]]:
    """Load `AmbushMatchupNet` from `ambush_v0_1_0.emw`."""
    with path.open("rb") as f:
        magic = f.read(4)
        if magic != EMW_MAGIC:
            raise ValueError(f"Bad EMW magic: {magic!r}")
        version, header_len = struct.unpack("<II", f.read(8))
        header = json.loads(f.read(header_len).decode("utf-8"))
        blob = f.read()

    cfg = AmbushNetConfig.from_dict(header["cfg"])
    model = AmbushMatchupNet(cfg)
    loaded: dict[str, torch.Tensor] = {}
    for t in header["tensors"]:
        shape = tuple(int(x) for x in t["shape"])
        off = int(t["offset"])
        count = int(np.prod(shape))
        arr = np.frombuffer(blob, dtype="<f4", count=count, offset=off).reshape(shape).copy()
        loaded[t["name"]] = torch.from_numpy(arr)
    model.load_state_dict(loaded, strict=True)
    model.eval().to(device)
    return model, header


def deterministic_uniform(run_seed: int, act_index: int, total_floor: int, salt: int = 0) -> float:
    """Deterministic uniform float in `[0, 1)` hashed from `(run_seed, act, floor, salt)`."""
    payload = f"{int(run_seed)}:{int(act_index)}:{int(total_floor)}:{int(salt)}".encode("utf-8")
    h = zlib.crc32(payload) & 0xFFFFFFFF
    return float(h) / 4294967296.0


@torch.inference_mode()
def decide_ambush_neural(
    model: AmbushMatchupNet,
    state_np: dict[str, np.ndarray],
    *,
    default_enc_id: str,
    candidates: list[tuple[int, str]],
    quota_rem: int,
    max_quota: int,
    run_seed: int,
    act_index: int,
    total_floor: int,
    device: str = "cpu",
    margin_min: float = MARGIN_MIN,
    close_call_delta: float = CLOSE_CALL_DELTA,
    timing_temp: float = TIMING_TEMP,
    top2_close_gap: float = TOP2_CLOSE_GAP,
) -> tuple[int | None, str | None, dict[str, float]]:
    """Apply the exact blueprint decision rule:
    1. Score `d_hat(s, e)` for default encounter + all eligible candidates `e != e_default`.
    2. Compute `adv(e) = d_hat(s, e) - d_hat(s, e_default)`.
    3. Hard-reject (`HOLD`) if `best_adv < margin_min` (anti-fake-ambush guard).
    4. Compute `tau_hold(s)` from learned HOLD head. Let `delta = best_adv - max(tau_hold, margin_min)`.
       - If `delta >= close_call_delta`: fire AMBUSH.
       - If `|delta| < close_call_delta`: deterministic-seeded Bernoulli `sigmoid(delta / timing_temp)`.
       - If `delta <= -close_call_delta`: HOLD.
    5. When firing AMBUSH, if top-2 candidates are within `top2_close_gap`, softmax-sample between them.
    """
    if quota_rem <= 0 or not candidates:
        return None, None, {"fired": 0.0, "best_adv": 0.0, "tau_hold": 0.0, "delta": 0.0}

    char_t = torch.tensor([int(state_np["char_id"])], dtype=torch.long, device=device)
    scal_t = torch.from_numpy(state_np["scalars"]).unsqueeze(0).to(device)
    cids_t = torch.from_numpy(state_np["card_ids"]).unsqueeze(0).to(device)
    cfts_t = torch.from_numpy(state_np["card_feats"]).unsqueeze(0).to(device)
    cmsk_t = torch.from_numpy(state_np["card_mask"]).unsqueeze(0).to(device)
    rids_t = torch.from_numpy(state_np["relic_ids"]).unsqueeze(0).to(device)
    rfts_t = torch.from_numpy(state_np["relic_feats"]).unsqueeze(0).to(device)
    rmsk_t = torch.from_numpy(state_np["relic_mask"]).unsqueeze(0).to(device)

    z_s = model.encode_state(char_t, scal_t, cids_t, cfts_t, cmsk_t, rids_t, rfts_t, rmsk_t)

    all_eids = [encounter_to_id(default_enc_id)] + [encounter_to_id(eid) for _, eid in candidates]
    eids_t = torch.tensor([all_eids], dtype=torch.long, device=device)
    d_hats = model.score_encounters(z_s, eids_t)[0].cpu().numpy()

    d_def = float(d_hats[0])
    cand_advs = [(float(d_hats[i + 1]) - d_def, slot_idx, eid) for i, (slot_idx, eid) in enumerate(candidates)]
    cand_advs.sort(key=lambda x: x[0], reverse=True)

    best_adv, best_slot, best_eid = cand_advs[0]
    q_norm = torch.tensor([min(float(quota_rem), 3.0) / 3.0], dtype=torch.float32, device=device)
    f_norm = torch.tensor([float(state_np["scalars"][6])], dtype=torch.float32, device=device)
    tau_hold = float(model.predict_hold_tau(z_s, q_norm, f_norm)[0].item())

    diag = {
        "d_default": d_def,
        "best_adv": best_adv,
        "tau_hold": tau_hold,
        "delta": best_adv - max(tau_hold, margin_min),
        "fired": 0.0,
    }

    # Anti-fake-ambush hard floor
    if best_adv < margin_min:
        return None, None, diag

    delta = best_adv - max(tau_hold, margin_min)
    if delta <= -close_call_delta:
        return None, None, diag
    elif delta < close_call_delta:
        p_fire = 1.0 / (1.0 + math.exp(-delta / max(1e-6, timing_temp)))
        u = deterministic_uniform(run_seed, act_index, total_floor, salt=17)
        if u >= p_fire:
            return None, None, diag

    # Top-2 close-call tie-break softmax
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
