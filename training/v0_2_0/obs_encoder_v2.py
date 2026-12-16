"""Deterministic, zero-cheat v0.2.0 observation encoder for `sts2_rs_em` enemy decisions.

Upgrades over v0.1.0 (`obs_encoder.py`):
  1. Monster's Own Remaining Fair Cycle-Bag State (100% fair):
       - Global features: `bag_size`, `bag_remaining_count`, `bag_remaining_frac`,
         `bag_cycle_index` (indices 41..44).
       - Per-candidate flags: `is_in_current_bag`, `is_atomic_coupled` (indices 24..25).
  2. Public Status/Curse Deck Pollution (100% 0-cheat — NEVER peeks at draw_pile/hand):
       - Global features: `discard_status_count`, `discard_curse_count`,
         `exhaust_status_count`, `exhaust_curse_count`,
         `status_cards_added_this_combat` (indices 36..40).

Zero-Cheat Invariant:
  Only reads public combat state (`combat`, `committed_intents`, `candidates`,
  acting monster's own cycle-bag cursor) and `fair_intel` (previously observed
  played cards and triggered relics). Never reads `draw_pile`, unplayed `hand`,
  or unseen deck/relics.
"""

from __future__ import annotations

import math
import zlib
from typing import Any

import numpy as np
import torch

# Fixed tensor dimensions
MAX_ENEMIES = 8
MAX_CANDIDATES = 6
MAX_INTEL_CARDS = 64
MAX_INTEL_RELICS = 16

# Deterministic hash-embedding vocabulary sizes (index 0 reserved for padding)
MONSTER_VOCAB_SIZE = 1024
MOVE_VOCAB_SIZE = 4096
CARD_VOCAB_SIZE = 2048
RELIC_VOCAB_SIZE = 1024
NUM_CHARACTERS = 6  # 5 characters + unknown

# v0.2.0 feature dimensions (+9 global, +2 candidate)
GLOBAL_FEAT_DIM = 45  # 36 (v0.1.0) + 5 (public status/curse) + 4 (own cycle-bag)
ENEMY_FEAT_DIM = 28
CAND_FEAT_DIM = 26    # 24 (v0.1.0) + 2 (is_in_current_bag, is_atomic_coupled)
INTEL_CARD_FEAT_DIM = 2
INTEL_RELIC_FEAT_DIM = 1

# Indices inside `global_feats` that summarize FairIntelMemory counts;
# zeroed cleanly inside the model when `use_fair_intel=False`.
GLOBAL_INTEL_SLICE = slice(16, 20)

# Named slices for Upgrade 1 features (for tests and inspection)
GLOBAL_PUBLIC_STATUS_SLICE = slice(36, 41)
GLOBAL_BAG_STATE_SLICE = slice(41, 45)
CAND_BAG_FLAGS_SLICE = slice(24, 26)

CHARACTER_TO_ID: dict[str, int] = {
    "Ironclad": 0,
    "Silent": 1,
    "Defect": 2,
    "Regent": 3,
    "Necrobinder": 4,
}

# Exact STS2 PowerKind debug names verified from `power_ids_generated.rs`
PLAYER_POWER_SLOTS: dict[str, int] = {
    "Strength": 0,
    "TemporaryStrength": 0,
    "Dexterity": 1,
    "TemporaryDexterity": 1,
    "Focus": 2,
    "TemporaryFocus": 2,
    "Vulnerable": 3,
    "Weak": 4,
    "Frail": 5,
    "Poison": 6,
    "Doom": 6,
    "Artifact": 7,
    "Plating": 8,
    "Barricade": 9,
    "Thorns": 10,
    "Intangible": 11,
    "Buffer": 11,
    "Ritual": 12,
    "DemonForm": 12,
    "Regen": 13,
}

ENEMY_POWER_SLOTS: dict[str, int] = {
    "Strength": 0,
    "TemporaryStrength": 0,
    "Vulnerable": 1,
    "Weak": 2,
    "Artifact": 3,
    "Ritual": 4,
    "Plating": 5,
    "Barricade": 5,
    "CurlUp": 5,
    "Thorns": 6,
    "Intangible": 6,
}

NEGATIVE_POWERS = frozenset({"Vulnerable", "Weak", "Frail", "Poison", "Doom"})

# Memoized deterministic string -> vocab index caches (per process)
_HASH_CACHE: dict[tuple[int, str], int] = {}


def stable_hash_id(text: str, vocab_size: int) -> int:
    """Deterministic CRC32 hash into `1 .. vocab_size - 1` (0 is reserved for padding)."""
    if not text:
        return 0
    key = (vocab_size, text)
    val = _HASH_CACHE.get(key)
    if val is not None:
        return val
    h = zlib.crc32(text.encode("utf-8")) & 0xFFFFFFFF
    idx = 1 + (h % (vocab_size - 1))
    _HASH_CACHE[key] = idx
    return idx


def _signed_log(x: float, scale: float = 4.0) -> float:
    if x == 0.0:
        return 0.0
    s = 1.0 if x > 0.0 else -1.0
    return s * math.log1p(abs(x)) / scale


def _summarize_intents(intents: list[dict[str, Any]]) -> tuple[
    float, float, float, float, float, float,
    float, float, float, float, float, float,
    float, float, float, float, float
]:
    """Extract dense numerical summary from a list of STS2 intent dicts."""
    total_dmg = 0.0
    max_per_hit = 0.0
    total_hits = 0.0
    has_attack = 0.0
    has_multi = 0.0
    has_death_blow = 0.0
    total_block = 0.0
    has_defend = 0.0
    has_buff = 0.0
    buff_amt = 0.0
    has_debuff = 0.0
    debuff_amt = 0.0
    has_debuff_strong = 0.0
    has_status = 0.0
    has_summon = 0.0
    has_heal = 0.0
    has_passive = 0.0

    for it in intents:
        if it is None:
            continue
        k = it.get("kind", "unknown")
        if k == "attack":
            d = float(it.get("damage", 0))
            h = float(it.get("hits", 1))
            total_dmg += d * h
            if d > max_per_hit:
                max_per_hit = d
            total_hits += h
            has_attack = 1.0
        elif k == "multi_attack":
            d = float(it.get("damage", 0))
            h = float(it.get("hits", 1))
            total_dmg += d * h
            if d > max_per_hit:
                max_per_hit = d
            total_hits += h
            has_attack = 1.0
            has_multi = 1.0
        elif k == "death_blow":
            d = float(it.get("damage", 0))
            h = float(it.get("hits", 1))
            total_dmg += d * h
            if d > max_per_hit:
                max_per_hit = d
            total_hits += h
            has_attack = 1.0
            has_death_blow = 1.0
        elif k == "defend":
            total_block += float(it.get("block", 0))
            has_defend = 1.0
        elif k == "buff":
            has_buff = 1.0
            buff_amt += float(it.get("amount", 1))
        elif k == "debuff":
            has_debuff = 1.0
            debuff_amt += float(it.get("amount", 1))
        elif k == "debuff_strong":
            has_debuff = 1.0
            has_debuff_strong = 1.0
        elif k == "status_card":
            has_debuff = 1.0
            has_status = 1.0
        elif k == "summon":
            has_summon = 1.0
        elif k == "heal":
            has_heal = 1.0
        else:
            has_passive = 1.0

    return (
        total_dmg,
        max_per_hit,
        total_hits,
        has_attack,
        has_multi,
        has_death_blow,
        total_block,
        has_defend,
        has_buff,
        buff_amt,
        has_debuff,
        debuff_amt,
        has_debuff_strong,
        has_status,
        has_summon,
        has_heal,
        has_passive,
    )


def encode_enemy_obs(
    row: dict[str, Any],
    *,
    effective_turn: int,
    is_initial_roll: bool,
    potions_used_this_combat: int = 0,
    use_fair_intel: bool = True,
) -> dict[str, np.ndarray]:
    """Convert a single `turn_owner == "enemy"` dict into fixed-shape v0.2.0 NumPy arrays."""
    cbt = row["combat"]
    player = cbt["player"]
    enemies_raw: list[dict[str, Any]] = cbt["enemies"]
    cands_raw: list[dict[str, Any]] = row["candidates"]
    committed_raw: list[dict[str, Any]] = row["committed_intents"]
    fi = row["fair_intel"]

    acting_orig_idx = int(row["enemy_idx"])
    acting_kind = str(row["enemy_kind"])

    committed_by_idx: dict[int, list[dict[str, Any]]] = {
        int(cm["enemy_idx"]): cm.get("intents", []) for cm in committed_raw
    }

    # --- 1. Global / Player features ---
    char_name = str(cbt.get("character", ""))
    char_id = CHARACTER_TO_ID.get(char_name, 5)
    act = int(cbt.get("act", 1))
    floor = int(cbt.get("floor", 1))
    p_hp = float(player.get("hp", 0))
    p_max_hp = float(max(1, player.get("max_hp", 1)))
    p_block = float(player.get("block", 0))
    p_energy = float(player.get("energy", 0))
    p_potions = player.get("potions", [])
    n_potions = float(len(p_potions))

    n_total_enemies = len(enemies_raw)
    n_alive_enemies = sum(1 for e in enemies_raw if not e.get("is_dead", False))

    global_feats = np.zeros(GLOBAL_FEAT_DIM, dtype=np.float32)
    global_feats[0] = act / 3.0
    if 1 <= act <= 3:
        global_feats[act] = 1.0  # indices 1, 2, 3 = one-hot Act 1/2/3
    global_feats[4] = min(floor, 60) / 50.0
    global_feats[5] = min(effective_turn, 30) / 15.0
    global_feats[6] = 1.0 if is_initial_roll else 0.0
    global_feats[7] = p_hp / 100.0
    global_feats[8] = p_max_hp / 100.0
    global_feats[9] = p_hp / p_max_hp
    global_feats[10] = min(p_block, 150.0) / 50.0
    global_feats[11] = min(p_energy, 10.0) / 5.0
    global_feats[12] = min(n_potions, 6.0) / 5.0
    global_feats[13] = min(float(potions_used_this_combat), 6.0) / 5.0
    global_feats[14] = min(float(n_alive_enemies), 8.0) / 5.0
    global_feats[15] = min(float(n_total_enemies), 8.0) / 5.0

    # FairIntel scalar summary (indices 16..19 = GLOBAL_INTEL_SLICE)
    if use_fair_intel:
        global_feats[16] = min(float(fi.get("n_unique_cards", 0)), 80.0) / 50.0
        global_feats[17] = min(float(fi.get("n_unique_relics", 0)), 25.0) / 15.0
        global_feats[18] = math.log1p(float(fi.get("total_card_plays", 0))) / 5.0
        global_feats[19] = math.log1p(float(fi.get("total_relic_triggers", 0))) / 5.0

    # Key player powers (indices 20..35: 14 specific + 2 totals)
    pos_cnt = 0
    neg_cnt = 0
    for pk, amt in player.get("powers", []):
        amt_f = float(amt)
        slot = PLAYER_POWER_SLOTS.get(pk)
        if slot is not None:
            global_feats[20 + slot] += _signed_log(amt_f, 4.0)
        if pk in NEGATIVE_POWERS or amt_f < 0:
            neg_cnt += 1
        else:
            pos_cnt += 1
    global_feats[34] = min(float(pos_cnt), 15.0) / 10.0
    global_feats[35] = min(float(neg_cnt), 10.0) / 5.0

    # --- Upgrade 1A: Public Status/Curse Deck Pollution (indices 36..40, 100% 0-cheat) ---
    disc_status = float(player.get("discard_status_count", 0))
    disc_curse = float(player.get("discard_curse_count", 0))
    exh_status = float(player.get("exhaust_status_count", 0))
    exh_curse = float(player.get("exhaust_curse_count", 0))
    status_added = float(player.get("status_cards_added_this_combat", 0))

    global_feats[36] = min(disc_status, 15.0) / 5.0
    global_feats[37] = min(disc_curse, 10.0) / 5.0
    global_feats[38] = min(exh_status, 15.0) / 5.0
    global_feats[39] = min(exh_curse, 10.0) / 5.0
    global_feats[40] = min(status_added, 20.0) / 5.0

    # --- Upgrade 1B: Monster's Own Remaining Fair Cycle-Bag State (indices 41..44, 100% fair) ---
    bag_size = float(row.get("bag_size", 0))
    bag_rem = float(row.get("bag_remaining_count", 0))
    bag_cyc = float(row.get("bag_cycle_index", 0))

    global_feats[41] = min(bag_size, 8.0) / 5.0
    global_feats[42] = min(bag_rem, 8.0) / 5.0
    global_feats[43] = (bag_rem / bag_size) if bag_size > 0.0 else 0.0
    global_feats[44] = min(bag_cyc, 10.0) / 5.0

    # --- 2. Arena Enemy Entity Tokens ---
    if len(enemies_raw) <= MAX_ENEMIES:
        selected_enemies = enemies_raw
    else:
        prioritized = sorted(
            enemies_raw,
            key=lambda e: (
                0 if int(e["idx"]) == acting_orig_idx else 1,
                0 if not e.get("is_dead", False) else 1,
                int(e["idx"]),
            ),
        )
        selected_enemies = sorted(prioritized[:MAX_ENEMIES], key=lambda e: int(e["idx"]))

    enemy_kind_ids = np.zeros(MAX_ENEMIES, dtype=np.int64)
    enemy_feats = np.zeros((MAX_ENEMIES, ENEMY_FEAT_DIM), dtype=np.float32)
    enemy_mask = np.zeros(MAX_ENEMIES, dtype=np.bool_)
    acting_slot = 0

    for slot_i, e in enumerate(selected_enemies):
        e_idx = int(e["idx"])
        is_acting = e_idx == acting_orig_idx
        if is_acting:
            acting_slot = slot_i
        is_dead = bool(e.get("is_dead", False))
        e_hp = float(max(0, e.get("hp", 0)))
        e_max_hp = float(max(1, e.get("max_hp", 1)))
        e_block = float(e.get("block", 0))

        enemy_mask[slot_i] = True
        enemy_kind_ids[slot_i] = stable_hash_id(str(e.get("kind", "")), MONSTER_VOCAB_SIZE)

        ef = enemy_feats[slot_i]
        ef[0] = 1.0 if is_acting else 0.0
        ef[1] = 0.0 if is_dead else 1.0
        ef[2] = min(e_hp, 600.0) / 200.0
        ef[3] = min(e_max_hp, 600.0) / 200.0
        ef[4] = e_hp / e_max_hp
        ef[5] = min(e_block, 150.0) / 50.0
        ef[6] = min(float(e_idx), 8.0) / 5.0

        has_committed = e_idx in committed_by_idx
        ef[7] = 1.0 if has_committed else 0.0
        if has_committed:
            intents_list = committed_by_idx[e_idx]
        else:
            prev_it = e.get("intent")
            intents_list = [prev_it] if prev_it is not None else []

        (
            tot_dmg, per_hit, hits, has_atk, _has_multi, has_db,
            tot_blk, has_def, has_buf, buf_amt, has_deb, deb_amt,
            _has_debs, _has_stat, has_sum, has_heal, has_pas
        ) = _summarize_intents(intents_list)

        ef[8] = min(tot_dmg, 120.0) / 40.0
        ef[9] = min(per_hit, 80.0) / 30.0
        ef[10] = min(hits, 8.0) / 5.0
        ef[11] = has_atk
        ef[12] = min(tot_blk, 80.0) / 30.0
        ef[13] = has_def
        ef[14] = has_buf
        ef[15] = _signed_log(buf_amt, 4.0)
        ef[16] = has_deb
        ef[17] = _signed_log(deb_amt, 4.0)
        ef[18] = has_sum
        ef[19] = has_heal
        ef[20] = max(has_pas, has_db)

        e_powers = e.get("powers", [])
        for pk, amt in e_powers:
            ps = ENEMY_POWER_SLOTS.get(pk)
            if ps is not None:
                ef[21 + ps] += _signed_log(float(amt), 4.0)

    # --- 3. Candidate Moves ---
    n_opts = len(cands_raw)
    if n_opts < 1 or n_opts > MAX_CANDIDATES:
        raise ValueError(f"Unsupported n_options={n_opts} (MAX_CANDIDATES={MAX_CANDIDATES})")

    cand_move_ids = np.zeros(MAX_CANDIDATES, dtype=np.int64)
    cand_feats = np.zeros((MAX_CANDIDATES, CAND_FEAT_DIM), dtype=np.float32)
    cand_mask = np.zeros(MAX_CANDIDATES, dtype=np.bool_)

    w_sum = sum(float(c.get("weight", 0.0)) for c in cands_raw)
    for ci, cand in enumerate(cands_raw):
        cand_mask[ci] = True
        move_key = f"{acting_kind}:{cand.get('move_id', '')}"
        cand_move_ids[ci] = stable_hash_id(move_key, MOVE_VOCAB_SIZE)

        cf = cand_feats[ci]
        is_bag = cand.get("source") == "cycle_bag"
        cf[0] = 1.0 if is_bag else 0.0
        cf[1] = 1.0 if cand.get("refilled", False) else 0.0
        cf[2] = float(cand.get("weight", 0.0)) / w_sum if (not is_bag and w_sum > 0.0) else 0.0
        cf[3] = min(float(cand.get("phase_idx", 0)), 5.0) / 4.0
        cf[4] = min(float(cand.get("block_idx", 0)), 6.0) / 5.0
        c_intents = cand.get("intents", [])
        cf[5] = min(float(len(c_intents)), 4.0) / 3.0

        (
            tot_dmg, per_hit, hits, has_atk, has_multi, has_db,
            tot_blk, has_def, has_buf, buf_amt, has_deb, deb_amt,
            has_debs, has_stat, has_sum, has_heal, has_pas
        ) = _summarize_intents(c_intents)

        cf[6] = min(tot_dmg, 120.0) / 40.0
        cf[7] = min(per_hit, 80.0) / 30.0
        cf[8] = min(hits, 8.0) / 5.0
        cf[9] = has_atk
        cf[10] = has_multi
        cf[11] = has_db
        cf[12] = min(tot_blk, 80.0) / 30.0
        cf[13] = has_def
        cf[14] = has_buf
        cf[15] = _signed_log(buf_amt, 4.0)
        cf[16] = has_deb
        cf[17] = _signed_log(deb_amt, 4.0)
        cf[18] = has_debs
        cf[19] = has_stat
        cf[20] = has_sum
        cf[21] = has_heal
        cf[22] = has_pas
        unblocked_est = max(0.0, tot_dmg - p_block)
        cf[23] = min(unblocked_est / max(1.0, p_hp), 2.0)

        # Upgrade 1B per-candidate flags (indices 24..25)
        cf[24] = 1.0 if cand.get("is_in_current_bag", is_bag) else 0.0
        cf[25] = 1.0 if cand.get("is_atomic_coupled", False) else 0.0

    # --- 4. FairIntelMemory (strictly zero-cheat) ---
    intel_card_ids = np.zeros(MAX_INTEL_CARDS, dtype=np.int64)
    intel_card_feats = np.zeros((MAX_INTEL_CARDS, INTEL_CARD_FEAT_DIM), dtype=np.float32)
    intel_card_mask = np.zeros(MAX_INTEL_CARDS, dtype=np.bool_)

    intel_relic_ids = np.zeros(MAX_INTEL_RELICS, dtype=np.int64)
    intel_relic_feats = np.zeros((MAX_INTEL_RELICS, INTEL_RELIC_FEAT_DIM), dtype=np.float32)
    intel_relic_mask = np.zeros(MAX_INTEL_RELICS, dtype=np.bool_)

    if use_fair_intel:
        seen_cards = fi.get("seen_cards", [])
        if seen_cards:
            if len(seen_cards) > MAX_INTEL_CARDS:
                seen_cards = sorted(seen_cards, key=lambda x: (-int(x[2]), str(x[0]), bool(x[1])))[:MAX_INTEL_CARDS]
            for i, (cid, upg, cnt) in enumerate(seen_cards):
                intel_card_ids[i] = stable_hash_id(str(cid), CARD_VOCAB_SIZE)
                intel_card_feats[i, 0] = 1.0 if upg else 0.0
                intel_card_feats[i, 1] = math.log1p(float(cnt)) / 4.0
                intel_card_mask[i] = True

        seen_relics = fi.get("seen_relics", [])
        if seen_relics:
            if len(seen_relics) > MAX_INTEL_RELICS:
                seen_relics = sorted(seen_relics, key=lambda x: (-int(x[1]), str(x[0])))[:MAX_INTEL_RELICS]
            for i, (rid, cnt) in enumerate(seen_relics):
                intel_relic_ids[i] = stable_hash_id(str(rid), RELIC_VOCAB_SIZE)
                intel_relic_feats[i, 0] = math.log1p(float(cnt)) / 4.0
                intel_relic_mask[i] = True

    return {
        "char_id": np.int64(char_id),
        "acting_slot": np.int64(acting_slot),
        "global_feats": global_feats,
        "enemy_kind_ids": enemy_kind_ids,
        "enemy_feats": enemy_feats,
        "enemy_mask": enemy_mask,
        "cand_move_ids": cand_move_ids,
        "cand_feats": cand_feats,
        "cand_mask": cand_mask,
        "intel_card_ids": intel_card_ids,
        "intel_card_feats": intel_card_feats,
        "intel_card_mask": intel_card_mask,
        "intel_relic_ids": intel_relic_ids,
        "intel_relic_feats": intel_relic_feats,
        "intel_relic_mask": intel_relic_mask,
    }


OBS_KEYS = (
    "char_id",
    "acting_slot",
    "global_feats",
    "enemy_kind_ids",
    "enemy_feats",
    "enemy_mask",
    "cand_move_ids",
    "cand_feats",
    "cand_mask",
    "intel_card_ids",
    "intel_card_feats",
    "intel_card_mask",
    "intel_relic_ids",
    "intel_relic_feats",
    "intel_relic_mask",
)


def stack_enemy_obs(obs_list: list[dict[str, np.ndarray]]) -> dict[str, np.ndarray]:
    """Stack a list of single-sample enemy obs dicts along axis 0."""
    return {k: np.stack([o[k] for o in obs_list], axis=0) for k in OBS_KEYS}


def concat_enemy_obs_batches(batches: list[dict[str, np.ndarray]]) -> dict[str, np.ndarray]:
    """Concatenate already-batched enemy obs dicts along axis 0."""
    if len(batches) == 1:
        return batches[0]
    return {k: np.concatenate([b[k] for b in batches], axis=0) for k in OBS_KEYS}


def enemy_obs_to_torch(
    batch: dict[str, np.ndarray],
    device: str | torch.device,
    *,
    non_blocking: bool = True,
) -> dict[str, torch.Tensor]:
    """Move a batched NumPy enemy obs dict to PyTorch tensors on `device`."""
    out: dict[str, torch.Tensor] = {}
    for k in OBS_KEYS:
        t = torch.from_numpy(batch[k])
        out[k] = t.to(device, non_blocking=non_blocking)
    return out
