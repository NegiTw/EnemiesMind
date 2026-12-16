"""Unit tests for Step 1 additive `sts2_rs_em` ambush methods:
- Pool conservation (multiset unchanged before/after swap)
- `Atas ↛ Bawah` (Weak starter slots NEVER eligible / NEVER swappable)
- Zero duplicates & zero already-fought candidates (incl. Underdocks/Hive/Glory refills)
- Swapped encounter actually spawns upon entering a Monster room
- `sts2_rs.pyd` SHA256 strictly untouched
"""

from __future__ import annotations

import hashlib
import pathlib
from collections import Counter

import sts2_rs_em

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
EXPECTED_STS2_RS_SHA256 = "97579BFD3AA07E2F5BD0D26AF2CD5F850023265487CCBC9F419021FCD01FE1B9"


def verify_sts2_rs_untouched() -> None:
    p = REPO / ".venv" / "Lib" / "site-packages" / "sts2_rs" / "sts2_rs.pyd"
    h = hashlib.sha256(p.read_bytes()).hexdigest().upper()
    assert h == EXPECTED_STS2_RS_SHA256, f"sts2_rs.pyd SHA256 mismatch! {h} != {EXPECTED_STS2_RS_SHA256}"
    print(f"[PASS] sts2_rs.pyd SHA256 untouched: {h}")


def advance_to_next_monster_move(rm: sts2_rs_em.RunManager) -> dict | None:
    """Walk deterministically until the run is at a map_choice with a Monster move (or ends)."""
    for _ in range(500):
        if rm.is_over():
            return None
        phase = rm.phase()
        if phase == "combat":
            rm.debug_win_combat()
            continue
        actions = rm.available_actions()
        if not actions:
            return None
        if phase == "map_choice" and any(a.get("action") == "move" for a in actions):
            amap = rm.act_map()
            cur = rm.map_coord()
            by_coord = {(p["col"], p["row"]): p for p in amap}
            next_row = 1 if cur is None else cur[1] + 1
            for a in actions:
                if a.get("action") == "move":
                    node = by_coord.get((a["col"], next_row))
                    if node and node["point_type"] == "monster":
                        return a
        rm.take_action(actions[0])
    return None


def test_ambush_invariants() -> None:
    verify_sts2_rs_untouched()

    saw_overgrowth = False
    saw_underdocks = False
    weak_checks = 0
    regular_checks = 0
    swaps_verified = 0
    refill_dedup_checks = 0

    for seed in range(1000, 1080):
        rm = sts2_rs_em.RunManager(
            seed,
            character="Ironclad",
            ascension_level=10,
            neow_start=True,
            act1="roll",
            game_version="v0.111.0",
            mode="agent",
            interactive_potion_swap=True,
            enemy_ai_mode="fair_cycle_bag_external",
        )
        if rm.act1 == "overgrowth":
            saw_overgrowth = True
        elif rm.act1 == "underdocks":
            saw_underdocks = True

        # Check floor 0 (cursor == 0 -> Weak!)
        assert rm.monster_combats_this_act == 0
        assert rm.eligible_ambush_candidates() == [], "Weak slot 0 must have 0 ambush candidates!"
        for slot in range(15):
            assert rm.swap_next_normal_encounter(slot) is False, "Atas->Bawah swap must fail on Weak slot 0!"
        weak_checks += 1

        # Walk through Act 1 & Act 2/3 monster rooms
        for _ in range(12):
            move_act = advance_to_next_monster_move(rm)
            if move_act is None:
                break
            act_idx = rm.act_index - 1
            gen_before = rm.generated_rooms()[act_idx]["normal"]
            cursor = rm.monster_combats_this_act
            num_weak = 3 if rm.act_index == 1 else 2

            cands = rm.eligible_ambush_candidates()
            if cursor < num_weak:
                assert cands == [], f"Atas->Bawah violation at seed={seed}, act={rm.act_index}, cursor={cursor}: {cands}"
                assert rm.swap_next_normal_encounter(num_weak) is False
                weak_checks += 1
            else:
                regular_checks += 1
                # Verify zero duplicates, zero already-fought, zero cur_id, all slot_idx > cursor
                cur_id = gen_before[cursor]
                already_fought = set(gen_before[:cursor])
                cand_ids = [eid for _, eid in cands]
                assert len(cand_ids) == len(set(cand_ids)), f"Duplicate candidate IDs: {cands}"
                for slot_idx, eid in cands:
                    assert slot_idx > cursor, f"slot_idx {slot_idx} <= cursor {cursor}"
                    assert eid not in already_fought, f"Already-fought {eid} offered!"
                    assert eid != cur_id, f"Current encounter {cur_id} offered as ambush!"
                    assert not eid.endswith("_WEAK"), f"Weak encounter {eid} offered!"

                # Check invalid swaps rejected
                assert rm.swap_next_normal_encounter(cursor) is False
                assert rm.swap_next_normal_encounter(len(gen_before)) is False
                if cursor > 0:
                    assert rm.swap_next_normal_encounter(0) is False

                # Check if refill duplicates exist and are properly rejected
                for s_idx in range(cursor + 1, len(gen_before)):
                    if gen_before[s_idx] in already_fought or gen_before[s_idx] == cur_id:
                        assert rm.swap_next_normal_encounter(s_idx) is False, (
                            f"Refill duplicate/already-fought slot {s_idx} ({gen_before[s_idx]}) must be rejected!"
                        )
                        refill_dedup_checks += 1

                # Perform a real swap on a clone AND verify pool conservation + spawned combat!
                if cands:
                    target_slot, target_id = cands[-1]
                    clone = rm.clone()
                    ok = clone.swap_next_normal_encounter(target_slot)
                    assert ok is True
                    gen_after = clone.generated_rooms()[act_idx]["normal"]
                    assert Counter(gen_before) == Counter(gen_after), "Pool conservation violated!"
                    assert gen_after[cursor] == target_id
                    assert gen_after[target_slot] == cur_id
                    # Enter the monster room on the clone and confirm the exact swapped encounter spawns!
                    clone.take_action(move_act)
                    assert clone.phase() == "combat"
                    cs = clone.combat_state()
                    assert cs is not None
                    assert cs.encounter_id == target_id, f"Spawned {cs.encounter_id} != swapped {target_id}"
                    assert clone.monster_combats_this_act == cursor + 1
                    swaps_verified += 1

            # Advance main run through the monster room
            rm.take_action(move_act)
            if rm.phase() == "combat":
                rm.debug_win_combat()

    assert saw_overgrowth and saw_underdocks, "Expected both Overgrowth and Underdocks seeds!"
    assert weak_checks >= 50 and regular_checks >= 30 and swaps_verified >= 30
    print(
        f"[PASS] All Step 1 ambush invariants verified: "
        f"weak_checks={weak_checks}, regular_checks={regular_checks}, "
        f"swaps_verified={swaps_verified}, refill_dedup_checks={refill_dedup_checks}"
    )


if __name__ == "__main__":
    test_ambush_invariants()
