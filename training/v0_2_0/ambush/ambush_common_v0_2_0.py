"""Shared schema, FairIntel encoder, AmbushMatchupNetV2, EMAMB2 binary export/import,
and unified Normal + 1x-Elite/Run Trump Card decision rules for EnemiesMind v0.2.0.

Strictly 100% FairIntel & public run state:
  - ZERO deck peeking (never reads master_deck or master_deck_enchantments)
  - ZERO hardcoded deck archetype regexes
  - Exact CRC32 `stable_hash_id` parity with `enemiesmind-native::obs_encoder.rs`
  - Unified Normal (41) + Elite (12) encounter vocabulary (53 total, vocab=64)
  - Separate calibrated `tau_hold` heads for Normal vs Elite
  - Optional card enchantment slot (populated from genuine observed `rm.fair_intel()` enchantments; 0.0 when none observed)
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

EMAMB2_MAGIC = b"EMAMB2"
EMAMB2_VERSION = 2

MAX_INTEL_CARDS = 64
MAX_INTEL_RELICS = 16
CARD_VOCAB_SIZE = 512   # crc32 % 511 + 1 (0 = pad)
RELIC_VOCAB_SIZE = 256  # crc32 % 255 + 1 (0 = pad)
ENC_VOCAB_SIZE = 64     # 1..41 = Regular Normal, 42..53 = Elite, 0 = unknown/pad
NUM_CHARACTERS = 6      # 0..4 = 5 STS2 chars, 5 = unknown
NUM_ROOM_KINDS = 2      # 0 = Normal Monster, 1 = Elite
CARD_FEAT_DIM = 3       # [upgraded, log1p(cnt)/4, has_enchant(optional, 0 if unavailable)]
RELIC_FEAT_DIM = 1      # [log1p(cnt)/4]
SCALAR_DIM = 20

ROOM_KIND_NORMAL = 0
ROOM_KIND_ELITE = 1

SCALAR_FEATURE_NAMES: tuple[str, ...] = (
    "act_index_div3",
    "act_floor_norm",
    "hp_ratio",
    "max_hp_div100",
    "potions_ratio",
    "quota_rem_ratio",
    "est_normal_floors_rem_div10",
    "n_unique_cards_div30",
    "n_unique_relics_div15",
    "ascension_div10",
    "combats_done_this_act_div10",
    "room_kind_flag",
    "est_elite_floors_rem_div5",
    "elite_trump_avail_flag",
    "obs_attack_ratio",
    "obs_skill_ratio",
    "obs_power_ratio",
    "obs_rare_ratio",
    "obs_upgrade_ratio",
    "obs_enchant_ratio",
)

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

# Canonical sorted list of all 12 Elite encounters across Overgrowth, Underdocks, Hive, Glory
ELITE_ENCOUNTERS: tuple[str, ...] = (
    # Act 1 Overgrowth (3)
    "BYGONE_EFFIGY_ELITE",
    "BYRDONIS_ELITE",
    "PHROG_PARASITE_ELITE",
    # Act 1 Underdocks (3)
    "PHANTASMAL_GARDENERS_ELITE",
    "SKULKING_COLONY_ELITE",
    "TERROR_EEL_ELITE",
    # Act 2 Hive (3)
    "DECIMILLIPEDE_ELITE",
    "ENTOMANCER_ELITE",
    "INFESTED_PRISMS_ELITE",
    # Act 3 Glory (3)
    "KNIGHTS_ELITE",
    "MECHA_KNIGHT_ELITE",
    "SOUL_NEXUS_ELITE",
)

# IDs 1..41 = Normal (preserving exact v0.1.0 ordering), IDs 42..53 = Elite
_SORTED_NORMALS = sorted(REGULAR_NORMAL_ENCOUNTERS)
_SORTED_ELITES = sorted(ELITE_ENCOUNTERS)
ENCOUNTER_TO_ID: dict[str, int] = {
    **{enc: idx + 1 for idx, enc in enumerate(_SORTED_NORMALS)},
    **{enc: len(_SORTED_NORMALS) + idx + 1 for idx, enc in enumerate(_SORTED_ELITES)},
}
ID_TO_ENCOUNTER: dict[int, str] = {v: k for k, v in ENCOUNTER_TO_ID.items()}
ELITE_ENCOUNTER_SET: frozenset[str] = frozenset(ELITE_ENCOUNTERS)

QUOTA_BY_TIER: dict[str, int] = {
    "kasual": 1,
    "normal": 2,
    "hardcore": 3,
}

# Normal ambush decision rule constants
FAIR_INTEL_MIN_CARDS = 5
COOLDOWN_NORMAL_COMBATS = 2
MARGIN_MIN = 0.06
CLOSE_CALL_DELTA = 0.04
TIMING_TEMP = 0.02
TOP2_CLOSE_GAP = 0.02

# Elite 1x/Run Trump Card decision rule constants
ELITE_FAIR_INTEL_MIN_CARDS = 10
ELITE_MARGIN_MIN_BY_ACT: dict[int, float] = {
    1: 0.22,  # Strictest in Act 1 to prevent premature blind firing
    2: 0.14,  # Medium in Act 2
    3: 0.08,  # Looser in Act 3
}
ELITE_CLOSE_CALL_DELTA = 0.04
ELITE_TIMING_TEMP = 0.025
ELITE_TOP2_CLOSE_GAP = 0.025

_HASH_CACHE: dict[tuple[int, str], int] = {}
_CARD_META_CACHE: dict[str, tuple[str, str]] | None = None


def _card_meta_key(cid: str) -> str:
    s = str(cid).strip()
    if s.upper().startswith("CARD."):
        s = s[5:]
    return "".join(ch for ch in s.upper() if ch.isalnum())


def _get_card_meta_table() -> dict[str, tuple[str, str]]:
    """Lazy public card-kind lookup `(card_type, rarity)` from `sts2_rs_em.card_kinds()`."""
    global _CARD_META_CACHE
    if _CARD_META_CACHE is not None:
        return _CARD_META_CACHE
    table: dict[str, tuple[str, str]] = {}
    try:
        import sts2_rs_em  # type: ignore

        for cid, ctype, rarity in sts2_rs_em.card_kinds():
            val = (str(ctype).upper(), str(rarity).upper())
            table[str(cid)] = val
            table[_card_meta_key(str(cid))] = val
    except Exception:
        pass
    _CARD_META_CACHE = table
    return table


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


def is_elite_encounter(enc_id: str) -> bool:
    return str(enc_id) in ELITE_ENCOUNTER_SET


def estimate_remaining_rooms_by_type(
    act_map: list[dict[str, Any]] | None,
    next_coord: tuple[int, int] | None,
    act_index: int,
    act_floor: int,
    target_point_type: str,
) -> float:
    """Exact DAG average of remaining rooms of `target_point_type` strictly AFTER `next_coord`."""
    fallback_rate = 0.45 if target_point_type == "monster" else 0.16
    if not act_map:
        base = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
        return max(0.0, (base - 1.0 - float(act_floor)) * fallback_rate)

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
        self_val = 1.0 if node.get("point_type") == target_point_type else 0.0
        if include_self:
            memo[coord] = self_val + child_avg
            return memo[coord]
        return child_avg

    if next_coord is not None and next_coord in nodes:
        return expected_from(next_coord, include_self=False)

    row1 = [coord for coord in nodes if coord[1] == 1]
    if row1:
        return max(0.0, (sum(expected_from(c, True) for c in row1) / float(len(row1))) - (1.0 if target_point_type == "monster" else 0.0))
    base = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
    return max(0.0, (base - 1.0 - float(act_floor)) * fallback_rate)


def _extract_observed_enchanted_keys(fair_intel: dict[str, Any]) -> set[tuple[str, bool]]:
    """Extract `(card_id, upgraded)` pairs observed carrying an enchantment when played."""
    out: set[tuple[str, bool]] = set()
    for entry in fair_intel.get("seen_enchantments", []) or []:
        if isinstance(entry, dict):
            cid = str(entry.get("id") or entry.get("card_id") or "")
            upg = bool(entry.get("upgraded", False))
            if cid:
                out.add((cid, upg))
        elif isinstance(entry, (list, tuple)) and len(entry) >= 2:
            cid = str(entry[0])
            upg = bool(entry[1])
            if cid:
                out.add((cid, upg))
    return out


def encode_ambush_state_v2(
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
    est_elite_floors_rem: float,
    ascension: int,
    combats_done_this_act: int,
    room_kind: int,
    elite_trump_avail: bool,
    fair_intel: dict[str, Any],
) -> dict[str, np.ndarray]:
    """Encode public run state + FairIntel into fixed-shape v0.2.0 NumPy arrays."""
    char_id = CHARACTER_TO_ID.get(str(character), 5)
    base_rooms = BASE_ROOMS_BY_ACT.get(int(act_index), 14.0)
    mhp = max(1.0, float(max_hp))
    mpot = max(1.0, float(max_potions))
    mq = max(1.0, float(max_quota))

    n_uc = int(fair_intel.get("n_unique_cards", 0))
    n_ur = int(fair_intel.get("n_unique_relics", 0))

    card_ids = np.zeros(MAX_INTEL_CARDS, dtype=np.int64)
    card_feats = np.zeros((MAX_INTEL_CARDS, CARD_FEAT_DIM), dtype=np.float32)
    card_mask = np.zeros(MAX_INTEL_CARDS, dtype=np.bool_)

    # Public observed archetype signals derived strictly from FairIntel seen cards
    card_meta = _get_card_meta_table()
    w_total = 0.0
    w_atk = 0.0
    w_skl = 0.0
    w_pwr = 0.0
    w_rare = 0.0
    w_upg = 0.0
    w_ench = 0.0

    seen_cards = fair_intel.get("seen_cards", [])
    enchanted_keys = _extract_observed_enchanted_keys(fair_intel)
    if seen_cards:
        # Compute observed ratios over ALL seen cards in FairIntel
        for entry in seen_cards:
            cid = str(entry[0])
            upg = bool(entry[1])
            cnt = int(entry[2])
            ench = ((cid, upg) in enchanted_keys) or (len(entry) >= 4 and bool(entry[3]))
            w = math.log1p(float(max(1, cnt)))
            w_total += w
            if upg:
                w_upg += w
            if ench:
                w_ench += w
            ctype, rarity = card_meta.get(cid) or card_meta.get(_card_meta_key(cid), ("", ""))
            if ctype == "ATTACK":
                w_atk += w
            elif ctype == "SKILL":
                w_skl += w
            elif ctype == "POWER":
                w_pwr += w
            if rarity == "RARE":
                w_rare += w

        if len(seen_cards) > MAX_INTEL_CARDS:
            seen_cards = sorted(seen_cards, key=lambda x: (-int(x[2]), str(x[0]), bool(x[1])))[:MAX_INTEL_CARDS]
        for i, entry in enumerate(seen_cards):
            cid = str(entry[0])
            upg = bool(entry[1])
            cnt = int(entry[2])
            ench = ((cid, upg) in enchanted_keys) or (len(entry) >= 4 and bool(entry[3]))
            card_ids[i] = stable_hash_id(cid, CARD_VOCAB_SIZE)
            card_feats[i, 0] = 1.0 if upg else 0.0
            card_feats[i, 1] = math.log1p(float(cnt)) / 4.0
            card_feats[i, 2] = 1.0 if ench else 0.0
            card_mask[i] = True

    inv_w = 1.0 / w_total if w_total > 0.0 else 0.0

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
    scalars[10] = float(combats_done_this_act) / 10.0
    scalars[11] = float(room_kind)
    scalars[12] = min(float(est_elite_floors_rem), 6.0) / 5.0
    scalars[13] = 1.0 if elite_trump_avail else 0.0
    scalars[14] = w_atk * inv_w
    scalars[15] = w_skl * inv_w
    scalars[16] = w_pwr * inv_w
    scalars[17] = w_rare * inv_w
    scalars[18] = w_upg * inv_w
    scalars[19] = w_ench * inv_w

    relic_ids = np.zeros(MAX_INTEL_RELICS, dtype=np.int64)
    relic_feats = np.zeros((MAX_INTEL_RELICS, RELIC_FEAT_DIM), dtype=np.float32)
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
        "room_kind": np.int64(room_kind),
        "scalars": scalars,
        "card_ids": card_ids,
        "card_feats": card_feats,
        "card_mask": card_mask,
        "relic_ids": relic_ids,
        "relic_feats": relic_feats,
        "relic_mask": relic_mask,
    }


def extract_ambush_state_from_rm_v2(
    rm: Any,
    *,
    next_coord: tuple[int, int] | None,
    room_kind: int,
    quota_rem: int = 3,
    max_quota: int = 3,
    elite_trump_avail: bool = True,
) -> dict[str, np.ndarray]:
    """Read strictly public RunManager fields + FairIntelMemory right before entering a room."""
    fi = rm.fair_intel()
    act_index = int(rm.act_index)
    act_floor = int(rm.act_floor())
    amap = rm.act_map()
    est_norm_rem = estimate_remaining_rooms_by_type(amap, next_coord, act_index, act_floor, "monster")
    est_elite_rem = estimate_remaining_rooms_by_type(amap, next_coord, act_index, act_floor, "elite")
    potions = rm.potions() if callable(getattr(rm, "potions", None)) else getattr(rm, "potions", [])
    n_potions = sum(1 for p in potions if p) if isinstance(potions, (list, tuple)) else int(potions)
    mps_attr = getattr(rm, "max_potion_slots", 3)
    max_potions = int(mps_attr() if callable(mps_attr) else mps_attr)
    asc = int(getattr(rm, "ascension_level", 10))
    return encode_ambush_state_v2(
        character=str(rm.character),
        act_index=act_index,
        act_floor=act_floor,
        hp=int(rm.current_hp),
        max_hp=int(rm.max_hp),
        n_potions=n_potions,
        max_potions=max_potions,
        quota_rem=quota_rem,
        max_quota=max_quota,
        est_normal_floors_rem=est_norm_rem,
        est_elite_floors_rem=est_elite_rem,
        ascension=asc,
        combats_done_this_act=int(rm.monster_combats_this_act),
        room_kind=int(room_kind),
        elite_trump_avail=bool(elite_trump_avail),
        fair_intel=fi,
    )


def compute_danger_target(hp_lost: float, max_hp: float, potions_used: float, died: bool) -> float:
    """Normalized combat danger target: `hp_lost / max_hp + 0.15 * pots + 2.0 * died`."""
    return float(hp_lost) / float(max(1.0, max_hp)) + 0.15 * float(potions_used) + (2.0 if died else 0.0)


@dataclass
class AmbushNetV2Config:
    card_vocab_size: int = CARD_VOCAB_SIZE
    relic_vocab_size: int = RELIC_VOCAB_SIZE
    enc_vocab_size: int = ENC_VOCAB_SIZE
    num_characters: int = NUM_CHARACTERS
    num_room_kinds: int = NUM_ROOM_KINDS
    card_feat_dim: int = CARD_FEAT_DIM
    relic_feat_dim: int = RELIC_FEAT_DIM
    scalar_dim: int = SCALAR_DIM
    card_emb_dim: int = 24
    relic_emb_dim: int = 24
    enc_emb_dim: int = 32
    char_emb_dim: int = 8
    room_kind_emb_dim: int = 8
    card_hidden: int = 64
    relic_hidden: int = 32
    scalar_hidden: int = 64
    state_dim: int = 64
    matchup_hidden: int = 64
    hold_hidden: int = 32

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "AmbushNetV2Config":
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
        any_valid = mask.any(dim=1)
        scores = self.score(x).squeeze(-1)
        scores = scores.masked_fill(~mask, -1e9)
        safe_scores = torch.where(any_valid.unsqueeze(1), scores, torch.zeros_like(scores))
        weights = torch.softmax(safe_scores, dim=1) * mask.to(x.dtype)
        pooled = torch.bmm(weights.unsqueeze(1), x).squeeze(1)
        return pooled * any_valid.unsqueeze(1).to(x.dtype)


class AmbushMatchupNetV2(nn.Module):
    """Compact FP32 (`~55K params`, `< 260 KB`, `< 0.25 ms` CPU) Unified Normal + Elite Ambush Net."""

    def __init__(self, cfg: AmbushNetV2Config | None = None) -> None:
        super().__init__()
        self.cfg = cfg or AmbushNetV2Config()
        c = self.cfg

        self.card_emb = nn.Embedding(c.card_vocab_size, c.card_emb_dim, padding_idx=0)
        self.relic_emb = nn.Embedding(c.relic_vocab_size, c.relic_emb_dim, padding_idx=0)
        self.enc_emb = nn.Embedding(c.enc_vocab_size, c.enc_emb_dim, padding_idx=0)
        self.char_emb = nn.Embedding(c.num_characters, c.char_emb_dim)
        self.room_kind_emb = nn.Embedding(c.num_room_kinds, c.room_kind_emb_dim)

        self.card_proj = nn.Linear(c.card_emb_dim + c.card_feat_dim, c.card_hidden)
        self.card_pool = MaskedAttentionPool(c.card_hidden)

        self.relic_proj = nn.Linear(c.relic_emb_dim + c.relic_feat_dim, c.relic_hidden)
        self.relic_pool = MaskedAttentionPool(c.relic_hidden)

        self.scalar_proj = nn.Linear(c.scalar_dim + c.char_emb_dim + c.room_kind_emb_dim, c.scalar_hidden)

        fusion_in = c.card_hidden + c.relic_hidden + c.scalar_hidden
        self.state_fc = nn.Linear(fusion_in, c.state_dim)
        self.state_ln = nn.LayerNorm(c.state_dim)

        # Room-conditioned Bilinear Matchup Head
        self.drop = nn.Dropout(0.15)
        self.bilinear_proj = nn.Linear(c.state_dim, c.enc_emb_dim)
        self.matchup_fc1 = nn.Linear(c.state_dim + 2 * c.enc_emb_dim + c.room_kind_emb_dim, c.matchup_hidden)
        self.matchup_fc2 = nn.Linear(c.matchup_hidden, 1)

        # Separate calibrated HOLD Opportunity-Cost Heads for Normal vs Elite
        self.hold_normal_fc1 = nn.Linear(c.state_dim + 2, c.hold_hidden)
        self.hold_normal_fc2 = nn.Linear(c.hold_hidden, 1)

        self.hold_elite_fc1 = nn.Linear(c.state_dim + 2, c.hold_hidden)
        self.hold_elite_fc2 = nn.Linear(c.hold_hidden, 1)

    def encode_state(
        self,
        char_id: torch.Tensor,
        room_kind: torch.Tensor,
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
        rke = self.room_kind_emb(room_kind)
        sh = F.gelu(self.scalar_proj(torch.cat([scalars, che, rke], dim=-1)))

        fused = torch.cat([cp, rp, sh], dim=-1)
        z_s = F.gelu(self.state_ln(self.state_fc(fused)))
        return z_s

    def score_encounters(
        self,
        z_s: torch.Tensor,
        room_kind: torch.Tensor,
        enc_ids: torch.Tensor,
    ) -> torch.Tensor:
        """Predict normalized danger `d_hat(s, room_kind, e)` for `[B, K]` (or `[B]`)."""
        single = enc_ids.dim() == 1
        if single:
            enc_ids = enc_ids.unsqueeze(1)
        B, K = enc_ids.shape
        z_d = self.drop(z_s)
        ee = self.enc_emb(enc_ids)
        zp = self.bilinear_proj(z_d).unsqueeze(1).expand(B, K, -1)
        z_exp = z_d.unsqueeze(1).expand(B, K, -1)
        rke = self.room_kind_emb(room_kind).unsqueeze(1).expand(B, K, -1)
        h = torch.cat([z_exp, ee, zp * ee, rke], dim=-1)
        out = self.matchup_fc2(self.drop(F.gelu(self.matchup_fc1(h)))).squeeze(-1)
        return out.squeeze(1) if single else out

    def predict_hold_tau(
        self,
        z_s: torch.Tensor,
        quota_rem_norm: torch.Tensor,
        est_floors_rem_norm: torch.Tensor,
        room_kind: int | torch.Tensor = ROOM_KIND_NORMAL,
    ) -> torch.Tensor:
        """Predict calibrated opportunity-cost threshold `tau_hold(s) >= 0` for Normal or Elite."""
        inp = torch.cat(
            [z_s, quota_rem_norm.unsqueeze(-1), est_floors_rem_norm.unsqueeze(-1)],
            dim=-1,
        )
        if isinstance(room_kind, int):
            if room_kind == ROOM_KIND_ELITE:
                raw = self.hold_elite_fc2(F.gelu(self.hold_elite_fc1(inp))).squeeze(-1)
            else:
                raw = self.hold_normal_fc2(F.gelu(self.hold_normal_fc1(inp))).squeeze(-1)
            return F.softplus(raw)

        raw_n = self.hold_normal_fc2(F.gelu(self.hold_normal_fc1(inp))).squeeze(-1)
        raw_e = self.hold_elite_fc2(F.gelu(self.hold_elite_fc1(inp))).squeeze(-1)
        is_elite = room_kind == ROOM_KIND_ELITE
        return F.softplus(torch.where(is_elite, raw_e, raw_n))


def count_parameters(model: nn.Module) -> int:
    return sum(p.numel() for p in model.parameters())


def get_input_schema_summary(cfg: AmbushNetV2Config) -> dict[str, Any]:
    return {
        "char_id": {"shape": [1], "dtype": "int64", "range": [0, cfg.num_characters - 1]},
        "room_kind": {"shape": [1], "dtype": "int64", "values": {"0": "Normal", "1": "Elite"}},
        "scalars": {
            "shape": [cfg.scalar_dim],
            "dtype": "float32",
            "features": list(SCALAR_FEATURE_NAMES),
        },
        "card_ids": {"shape": [MAX_INTEL_CARDS], "dtype": "int64", "vocab_size": cfg.card_vocab_size},
        "card_feats": {
            "shape": [MAX_INTEL_CARDS, cfg.card_feat_dim],
            "dtype": "float32",
            "columns": ["upgraded", "log1p_count_div4", "has_enchant_optional"],
        },
        "card_mask": {"shape": [MAX_INTEL_CARDS], "dtype": "bool"},
        "relic_ids": {"shape": [MAX_INTEL_RELICS], "dtype": "int64", "vocab_size": cfg.relic_vocab_size},
        "relic_feats": {
            "shape": [MAX_INTEL_RELICS, cfg.relic_feat_dim],
            "dtype": "float32",
            "columns": ["log1p_count_div4"],
        },
        "relic_mask": {"shape": [MAX_INTEL_RELICS], "dtype": "bool"},
        "enc_ids": {"shape": ["K"], "dtype": "int64", "vocab_size": cfg.enc_vocab_size, "normal_ids": "1..41", "elite_ids": "42..53"},
    }


def export_ambush_emw_v2(model: AmbushMatchupNetV2, out_path: pathlib.Path) -> dict[str, Any]:
    """Export `AmbushMatchupNetV2` to `EMAMB2` fp32 binary format (`< 400 KB`)."""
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
        "format": "ambush_v0_2_0",
        "magic": EMAMB2_MAGIC.decode("ascii"),
        "version": EMAMB2_VERSION,
        "n_params": count_parameters(model_cpu),
        "n_tensors": len(tensors_meta),
        "cfg": model_cpu.cfg.to_dict(),
        "input_schema": get_input_schema_summary(model_cpu.cfg),
        "encounter_to_id": ENCOUNTER_TO_ID,
        "normal_encounters": list(_SORTED_NORMALS),
        "elite_encounters": list(_SORTED_ELITES),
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
        "elite_trump_rule": {
            "max_per_run": 1,
            "forfeits_remaining_normal_quota_same_act": True,
            "no_cross_act_debt": True,
            "fair_intel_min_cards": ELITE_FAIR_INTEL_MIN_CARDS,
            "margin_min_by_act": {str(k): v for k, v in ELITE_MARGIN_MIN_BY_ACT.items()},
            "close_call_delta": ELITE_CLOSE_CALL_DELTA,
            "timing_temp": ELITE_TIMING_TEMP,
            "top2_close_gap": ELITE_TOP2_CLOSE_GAP,
        },
        "tensors": tensors_meta,
        "data_bytes": offset,
    }
    header_bytes = json.dumps(header, separators=(",", ":")).encode("utf-8")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as f:
        f.write(EMAMB2_MAGIC)
        f.write(struct.pack("<II", EMAMB2_VERSION, len(header_bytes)))
        f.write(header_bytes)
        for ch in chunks:
            f.write(ch)
    size_bytes = out_path.stat().st_size
    return {
        "path": str(out_path),
        "magic": EMAMB2_MAGIC.decode("ascii"),
        "version": EMAMB2_VERSION,
        "header_bytes": len(header_bytes),
        "data_bytes": offset,
        "size_bytes": size_bytes,
        "size_kb": size_bytes / 1024.0,
        "n_params": header["n_params"],
        "n_tensors": header["n_tensors"],
        "binary_layout": "6B magic 'EMAMB2' | 4B u32 version=2 | 4B u32 header_len | UTF-8 JSON header | contiguous <f4 tensor blob",
        "tensors": tensors_meta,
    }


def load_ambush_emw_v2(path: pathlib.Path, device: str = "cpu") -> tuple[AmbushMatchupNetV2, dict[str, Any]]:
    """Load `AmbushMatchupNetV2` from `EMAMB2` binary file."""
    with path.open("rb") as f:
        magic = f.read(6)
        if magic != EMAMB2_MAGIC:
            raise ValueError(f"Bad EMAMB2 magic: {magic!r}")
        version, header_len = struct.unpack("<II", f.read(8))
        if version != EMAMB2_VERSION:
            raise ValueError(f"Unsupported EMAMB2 version: {version}")
        header = json.loads(f.read(header_len).decode("utf-8"))
        blob = f.read()

    cfg = AmbushNetV2Config.from_dict(header["cfg"])
    model = AmbushMatchupNetV2(cfg)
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
def decide_normal_ambush_v2(
    model: AmbushMatchupNetV2,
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
    """Normal room Ambush decision using `AmbushMatchupNetV2` + `hold_normal` head."""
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

    diag = {
        "d_default": d_def,
        "best_adv": best_adv,
        "tau_hold": tau_hold,
        "delta": best_adv - max(tau_hold, margin_min),
        "fired": 0.0,
    }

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


@torch.inference_mode()
def decide_elite_ambush_v2(
    model: AmbushMatchupNetV2,
    state_np: dict[str, np.ndarray],
    *,
    default_enc_id: str,
    candidates: list[tuple[int, str]],
    run_seed: int,
    act_index: int,
    total_floor: int,
    device: str = "cpu",
    margin_min_by_act: dict[int, float] | None = None,
    tau_hold_scale: float = 1.0,
    close_call_delta: float = ELITE_CLOSE_CALL_DELTA,
    timing_temp: float = ELITE_TIMING_TEMP,
    top2_close_gap: float = ELITE_TOP2_CLOSE_GAP,
) -> tuple[int | None, str | None, dict[str, float]]:
    """`1x Elite Ambush / Run` Trump Card decision using `AmbushMatchupNetV2` + `hold_elite` head.

    Uses Act-scaled Elite margin floors (strictest in Act 1, medium in Act 2, looser in Act 3)
    combined with the learned `tau_hold_elite` head.
    """
    if not candidates:
        return None, None, {"fired": 0.0, "best_adv": 0.0, "tau_hold": 0.0, "delta": 0.0}

    margins = margin_min_by_act or ELITE_MARGIN_MIN_BY_ACT
    act_margin_min = float(margins.get(int(act_index), 0.14))

    char_t = torch.tensor([int(state_np["char_id"])], dtype=torch.long, device=device)
    rk_t = torch.tensor([ROOM_KIND_ELITE], dtype=torch.long, device=device)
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
    q_norm = torch.tensor([1.0], dtype=torch.float32, device=device)
    f_norm = torch.tensor([float(state_np["scalars"][12])], dtype=torch.float32, device=device)
    tau_hold = float(model.predict_hold_tau(z_s, q_norm, f_norm, room_kind=ROOM_KIND_ELITE)[0].item())

    eff_thresh = max(tau_hold * float(tau_hold_scale), act_margin_min)
    delta = best_adv - eff_thresh
    diag = {
        "d_default": d_def,
        "best_adv": best_adv,
        "tau_hold": tau_hold,
        "act_margin_min": act_margin_min,
        "delta": delta,
        "fired": 0.0,
    }

    if best_adv < act_margin_min:
        return None, None, diag

    if delta <= -close_call_delta:
        return None, None, diag
    elif delta < close_call_delta:
        p_fire = 1.0 / (1.0 + math.exp(-delta / max(1e-6, timing_temp)))
        u = deterministic_uniform(run_seed, act_index, total_floor, salt=73)
        if u >= p_fire:
            return None, None, diag

    chosen_slot, chosen_eid = best_slot, best_eid
    if len(cand_advs) >= 2:
        second_adv, second_slot, second_eid = cand_advs[1]
        if (best_adv - second_adv) <= top2_close_gap and second_adv >= act_margin_min:
            gap = best_adv - second_adv
            p_best = 1.0 / (1.0 + math.exp(-gap / max(1e-6, timing_temp)))
            u2 = deterministic_uniform(run_seed, act_index, total_floor, salt=89)
            if u2 >= p_best:
                chosen_slot, chosen_eid = second_slot, second_eid

    diag["fired"] = 1.0
    return chosen_slot, chosen_eid, diag
