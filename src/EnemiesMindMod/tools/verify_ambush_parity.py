"""Strict Numerical Parity, 3-Tier Difficulty Progression, & Third-Party Mod Safety Verification
for `enemiesmind_native.dll` Ambush Director (`em_ambush_init`, `em_ambush_decide`) and
mod-safety fallback in `em_decide`.

Tests:
  1. Exact fp32 numerical parity (`d_hat` & `tau_hold` `max_abs_diff < 1e-4`) and
     100% `should_ambush` + `target_slot` decision match vs PyTorch `AmbushMatchupNet`
     across >= 200 real states from `matchup_dataset.npz` under Normal tier (`0.06 / 1.00`),
     plus CPU median latency `< 0.5 ms`.
  2. End-to-end raw JSON string encoding parity (`IdNormalizer` + `stable_hash_id` + 11 scalars)
     comparing C# `UPPER_SNAKE` FairIntel payloads in Rust vs `ambush_common.encode_ambush_state`.
  3. 3-tier difficulty progression on the exact same real states:
     `Kasual (0.10 / 1.25) < Normal (0.06 / 1.00) < Hardcore (0.04 / 0.70)`.
  4. Third-party mod safety tests:
     - Unknown/modded candidate encounters silently ignored; all-unknown returns `should_ambush=False`.
     - Unknown/modded `default_encounter_id` returns `should_ambush=False`.
     - Unknown/modded `character`, `card_ids`, `relic_ids`, and out-of-range `char_id` never crash.
     - Modded character / monster / card snapshot in `em_decide` (`mode="lookahead"`) gracefully
       falls back to Raw Neural (`used_lookahead=False`) with 0 errors.
"""

from __future__ import annotations

import ctypes
import json
import pathlib
import statistics
import sys
import time
from typing import Any

import numpy as np
import torch

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
AMBUSH_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "ambush"
if str(AMBUSH_DIR) not in sys.path:
    sys.path.insert(0, str(AMBUSH_DIR))

from ambush_common import (  # noqa: E402
    ID_TO_ENCOUNTER,
    decide_ambush_neural,
    encode_ambush_state,
    load_ambush_emw,
)

DLL_PATH = REPO / "enemiesmind_rs" / "target" / "release" / "enemiesmind_native.dll"
AMBUSH_EMW_PATH = AMBUSH_DIR / "ambush_v0_1_0.emw"
DATASET_PATH = AMBUSH_DIR / "matchup_dataset.npz"
COMBAT_EMW_PATH = REPO / "dist_workshop" / "EnemiesMind" / "weights" / "enemiesmind_v0_1_0.emw"
E2EW_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "weights" / "allchar.e2ew"


class NativeAmbushClient:
    def __init__(self, dll_path: pathlib.Path) -> None:
        self.lib = ctypes.CDLL(str(dll_path))

        self.lib.em_init.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        self.lib.em_init.restype = ctypes.c_int

        self.lib.em_decide.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
        self.lib.em_decide.restype = ctypes.c_int

        self.lib.em_ambush_init.argtypes = [ctypes.c_char_p]
        self.lib.em_ambush_init.restype = ctypes.c_int

        self.lib.em_ambush_decide.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
        self.lib.em_ambush_decide.restype = ctypes.c_int

        self.lib.em_shutdown.argtypes = []
        self.lib.em_shutdown.restype = None

        self.lib.em_last_error.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
        self.lib.em_last_error.restype = ctypes.c_int

        self._out_buf = ctypes.create_string_buffer(65536)

    def last_error(self) -> str:
        buf = ctypes.create_string_buffer(2048)
        n = self.lib.em_last_error(buf, len(buf))
        return buf.raw[:n].decode("utf-8", errors="replace") if n > 0 else ""

    def init_combat(self, emw_path: pathlib.Path, e2ew_path: pathlib.Path | None) -> None:
        p1 = str(emw_path).encode("utf-8")
        p2 = str(e2ew_path).encode("utf-8") if e2ew_path is not None else None
        rc = self.lib.em_init(p1, p2)
        if rc != 0:
            raise RuntimeError(f"em_init failed rc={rc}: {self.last_error()}")

    def init_ambush(self, ambush_emw_path: pathlib.Path) -> None:
        rc = self.lib.em_ambush_init(str(ambush_emw_path).encode("utf-8"))
        if rc != 0:
            raise RuntimeError(f"em_ambush_init failed rc={rc}: {self.last_error()}")

    def decide_ambush(self, payload: dict[str, Any]) -> tuple[dict[str, Any], float]:
        raw_in = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        t0 = time.perf_counter()
        n = self.lib.em_ambush_decide(raw_in, self._out_buf, len(self._out_buf))
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if n <= 0:
            raise RuntimeError(f"em_ambush_decide failed rc={n}: {self.last_error()}")
        return json.loads(self._out_buf.raw[:n].decode("utf-8")), wall_ms

    def decide_combat(self, payload: dict[str, Any]) -> dict[str, Any]:
        raw_in = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        n = self.lib.em_decide(raw_in, self._out_buf, len(self._out_buf))
        if n <= 0:
            raise RuntimeError(f"em_decide failed rc={n}: {self.last_error()}")
        return json.loads(self._out_buf.raw[:n].decode("utf-8"))

    def shutdown(self) -> None:
        self.lib.em_shutdown()


def build_state_payloads_from_npz(data: dict[str, np.ndarray], n_states: int = 200) -> list[dict[str, Any]]:
    """Select >= 50 diverse real states from `matchup_dataset.npz` across all acts & characters."""
    total = len(data["char_id"])
    ptr = data["cand_ptr"]
    c_enc = data["cand_enc_idx"]
    c_def = data["cand_is_default"]

    # Deterministic strided sample across dataset for full coverage of acts, chars, and floors
    step = max(1, total // n_states)
    samples: list[dict[str, Any]] = []
    for si in range(0, total, step):
        lo = int(ptr[si])
        hi = int(ptr[si + 1])
        e_idxs = c_enc[lo:hi]
        is_defs = c_def[lo:hi]
        def_pos = np.where(is_defs)[0]
        non_pos = np.where(~is_defs)[0]
        if len(def_pos) == 0 or len(non_pos) == 0:
            continue

        def_eid = ID_TO_ENCOUNTER[int(e_idxs[def_pos[0]])]
        cands: list[tuple[int, str]] = []
        cursor = int(data["cursor"][si])
        for k, pos in enumerate(non_pos):
            cands.append((cursor + 1 + k, ID_TO_ENCOUNTER[int(e_idxs[pos])]))

        state_np = {
            "char_id": np.int64(data["char_id"][si]),
            "scalars": data["scalars"][si].astype(np.float32),
            "card_ids": data["card_ids"][si].astype(np.int64),
            "card_feats": data["card_feats"][si].astype(np.float32),
            "card_mask": data["card_mask"][si].astype(np.bool_),
            "relic_ids": data["relic_ids"][si].astype(np.int64),
            "relic_feats": data["relic_feats"][si].astype(np.float32),
            "relic_mask": data["relic_mask"][si].astype(np.bool_),
        }
        samples.append(
            {
                "si": si,
                "seed": int(data["seed"][si]),
                "act_index": int(data["act_index"][si]),
                "total_floor": int(data["total_floor"][si]),
                "default_enc_id": def_eid,
                "candidates": cands,
                "state_np": state_np,
            }
        )
        if len(samples) >= n_states:
            break
    return samples


def main() -> None:
    print(f"DLL       : {DLL_PATH} ({DLL_PATH.stat().st_size:,} bytes)", flush=True)
    print(f"AMBUSH EMW: {AMBUSH_EMW_PATH} ({AMBUSH_EMW_PATH.stat().st_size:,} bytes)", flush=True)

    pt_model, hdr = load_ambush_emw(AMBUSH_EMW_PATH, device="cpu")
    with np.load(DATASET_PATH) as z:
        data = {k: z[k] for k in z.files}

    samples = build_state_payloads_from_npz(data, n_states=200)
    assert len(samples) >= 50, f"Need >= 50 states, got {len(samples)}"

    client = NativeAmbushClient(DLL_PATH)
    client.init_ambush(AMBUSH_EMW_PATH)
    client.init_combat(COMBAT_EMW_PATH, E2EW_PATH)

    try:
        # ------------------------------------------------------------------
        # 1. Strict Numerical + Decision Parity on 200 Real NPZ States (Normal tier)
        # ------------------------------------------------------------------
        max_dhat_diff = 0.0
        max_tau_diff = 0.0
        decision_matches = 0
        latencies_ms: list[float] = []
        native_latencies_ms: list[float] = []

        # Warmup 5 calls
        for s in samples[:5]:
            st = s["state_np"]
            wp = {
                "difficulty_tier": 1,
                "quota_rem": 2,
                "max_quota": 2,
                "act_index": s["act_index"],
                "total_floor": s["total_floor"],
                "run_seed": s["seed"],
                "default_encounter_id": s["default_enc_id"],
                "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in s["candidates"]],
                "preencoded_state": {
                    "char_id": int(st["char_id"]),
                    "scalars": st["scalars"].tolist(),
                    "card_ids": st["card_ids"].tolist(),
                    "card_feats": st["card_feats"].tolist(),
                    "card_mask": st["card_mask"].tolist(),
                    "relic_ids": st["relic_ids"].tolist(),
                    "relic_feats": st["relic_feats"].tolist(),
                    "relic_mask": st["relic_mask"].tolist(),
                },
            }
            client.decide_ambush(wp)

        for idx, s in enumerate(samples):
            st = s["state_np"]
            # Vary quota_rem in {1, 2} to test Markov HOLD head across charges
            quota_rem = 2 if (idx % 2 == 0) else 1
            max_quota = 2

            # PyTorch reference
            pt_slot, pt_eid, pt_diag = decide_ambush_neural(
                pt_model,
                st,
                default_enc_id=s["default_enc_id"],
                candidates=s["candidates"],
                quota_rem=quota_rem,
                max_quota=max_quota,
                run_seed=s["seed"],
                act_index=s["act_index"],
                total_floor=s["total_floor"],
                device="cpu",
                margin_min=0.06,
            )
            pt_should = pt_slot is not None
            with torch.inference_mode():
                z_s = pt_model.encode_state(
                    torch.tensor([int(st["char_id"])], dtype=torch.long),
                    torch.from_numpy(st["scalars"]).unsqueeze(0),
                    torch.from_numpy(st["card_ids"]).unsqueeze(0),
                    torch.from_numpy(st["card_feats"]).unsqueeze(0),
                    torch.from_numpy(st["card_mask"]).unsqueeze(0),
                    torch.from_numpy(st["relic_ids"]).unsqueeze(0),
                    torch.from_numpy(st["relic_feats"]).unsqueeze(0),
                    torch.from_numpy(st["relic_mask"]).unsqueeze(0),
                )
                enc_map = hdr["encounter_to_id"]
                all_eids = [enc_map[s["default_enc_id"]]] + [enc_map[eid] for _, eid in s["candidates"]]
                pt_dhats = pt_model.score_encounters(z_s, torch.tensor([all_eids], dtype=torch.long))[0].numpy()

            # Native Rust DLL (Normal tier=1 default: margin_min=0.06, tau_hold_scale=1.00)
            payload = {
                "difficulty_tier": 1,
                "quota_rem": quota_rem,
                "max_quota": max_quota,
                "act_index": s["act_index"],
                "total_floor": s["total_floor"],
                "run_seed": s["seed"],
                "default_encounter_id": s["default_enc_id"],
                "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in s["candidates"]],
                "return_debug": True,
                "preencoded_state": {
                    "char_id": int(st["char_id"]),
                    "scalars": st["scalars"].tolist(),
                    "card_ids": st["card_ids"].tolist(),
                    "card_feats": st["card_feats"].tolist(),
                    "card_mask": st["card_mask"].tolist(),
                    "relic_ids": st["relic_ids"].tolist(),
                    "relic_feats": st["relic_feats"].tolist(),
                    "relic_mask": st["relic_mask"].tolist(),
                },
            }
            resp, wall_ms = client.decide_ambush(payload)
            latencies_ms.append(wall_ms)
            native_latencies_ms.append(float(resp["latency_ms"]))

            # Compare d_hat for default + all candidates
            rs_dhats = [float(resp["d_default"])] + [float(c["d_hat"]) for c in resp["cand_d_hats"]]
            d_diff = float(np.max(np.abs(np.asarray(rs_dhats) - pt_dhats)))
            t_diff = abs(float(resp["tau_hold"]) - float(pt_diag["tau_hold"]))
            max_dhat_diff = max(max_dhat_diff, d_diff)
            max_tau_diff = max(max_tau_diff, t_diff)

            rs_should = bool(resp["should_ambush"])
            rs_slot = int(resp["target_slot"]) if rs_should else None
            rs_eid = str(resp["target_encounter_id"]) if rs_should else None

            if rs_should == pt_should and rs_slot == pt_slot and rs_eid == pt_eid:
                decision_matches += 1
            else:
                print(
                    f"  [MISMATCH si={s['si']}] PT=({pt_should},{pt_slot},{pt_eid}) "
                    f"RS=({rs_should},{rs_slot},{rs_eid}) d_diff={d_diff:.2e} t_diff={t_diff:.2e}",
                    flush=True,
                )

        match_pct = 100.0 * decision_matches / len(samples)
        med_ms = statistics.median(native_latencies_ms)
        p95_ms = float(np.percentile(native_latencies_ms, 95))
        wall_med_ms = statistics.median(latencies_ms)
        wall_p95_ms = float(np.percentile(latencies_ms, 95))
        print(
            f"[AMBUSH PARITY] states={len(samples)} | "
            f"max_dhat_diff={max_dhat_diff:.2e} | max_tau_diff={max_tau_diff:.2e} | "
            f"decision_match={decision_matches}/{len(samples)} ({match_pct:.2f}%) | "
            f"native_cpu median={med_ms:.3f} ms, p95={p95_ms:.3f} ms "
            f"(ctypes_wall median={wall_med_ms:.3f} ms, p95={wall_p95_ms:.3f} ms)",
            flush=True,
        )
        assert max_dhat_diff < 1e-4, f"FAIL: max_dhat_diff={max_dhat_diff}"
        assert max_tau_diff < 1e-4, f"FAIL: max_tau_diff={max_tau_diff}"
        assert decision_matches == len(samples), f"FAIL: decision_matches={decision_matches}/{len(samples)}"
        assert med_ms < 0.5, f"FAIL: median CPU latency {med_ms:.3f} ms >= 0.5 ms"

        # ------------------------------------------------------------------
        # 2. End-to-End Raw C# UPPER_SNAKE Payload Encoding Parity
        # ------------------------------------------------------------------
        raw_fi_py = {
            "seen_cards": [
                ("StrikeIronclad", False, 4),
                ("DefendIronclad", False, 3),
                ("Bash", True, 2),
                ("PommelStrike", False, 2),
                ("ShrugItOff", True, 1),
                ("Inflame", False, 1),
            ],
            "seen_relics": [
                ("BurningBlood", 3),
                ("Vajra", 1),
            ],
            "n_unique_cards": 6,
            "n_unique_relics": 2,
        }
        raw_fi_cs = {
            "seen_cards": [
                ["STRIKE_IRONCLAD", False, 4],
                ["DEFEND_IRONCLAD", False, 3],
                ["BASH", True, 2],
                ["POMMEL_STRIKE", False, 2],
                ["SHRUG_IT_OFF", True, 1],
                ["INFLAME", False, 1],
            ],
            "seen_relics": [
                ["BURNING_BLOOD", 3],
                ["VAJRA", 1],
            ],
            "n_unique_cards": 6,
            "n_unique_relics": 2,
        }
        enc_py = encode_ambush_state(
            character="Ironclad",
            act_index=1,
            act_floor=7,
            hp=58,
            max_hp=80,
            n_potions=1,
            max_potions=3,
            quota_rem=2,
            max_quota=2,
            est_normal_floors_rem=3.2,
            ascension=10,
            normal_combats_done=4,
            fair_intel=raw_fi_py,
        )
        cands_raw = [
            (5, "RUBY_RAIDERS_NORMAL"),
            (6, "NIBBITS_NORMAL"),
            (7, "MAWLER_NORMAL"),
            (8, "OVERGROWTH_CRAWLERS"),
        ]
        pt_slot_r, pt_eid_r, pt_diag_r = decide_ambush_neural(
            pt_model,
            enc_py,
            default_enc_id="SLIMES_NORMAL",
            candidates=cands_raw,
            quota_rem=2,
            max_quota=2,
            run_seed=123456789,
            act_index=1,
            total_floor=7,
            margin_min=0.06,
        )
        rs_raw_resp, _ = client.decide_ambush(
            {
                "character": "IRONCLAD",
                "act_index": 1,
                "act_floor": 7,
                "total_floor": 7,
                "hp": 58,
                "max_hp": 80,
                "n_potions": 1,
                "max_potions": 3,
                "quota_rem": 2,
                "max_quota": 2,
                "est_normal_floors_rem": 3.2,
                "ascension": 10,
                "normal_combats_done": 4,
                "run_seed": 123456789,
                "difficulty_tier": 1,
                "default_encounter_id": "SLIMES_NORMAL",
                "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in cands_raw],
                "fair_intel": raw_fi_cs,
                "return_debug": True,
            }
        )
        raw_d_diff = abs(float(rs_raw_resp["d_default"]) - float(pt_diag_r["d_default"]))
        raw_t_diff = abs(float(rs_raw_resp["tau_hold"]) - float(pt_diag_r["tau_hold"]))
        raw_a_diff = abs(float(rs_raw_resp["best_adv"]) - float(pt_diag_r["best_adv"]))
        assert raw_d_diff < 1e-4 and raw_t_diff < 1e-4 and raw_a_diff < 1e-4, (
            f"Raw C# encoding mismatch: d={raw_d_diff}, t={raw_t_diff}, a={raw_a_diff}"
        )
        assert bool(rs_raw_resp["should_ambush"]) == (pt_slot_r is not None)
        if pt_slot_r is not None:
            assert int(rs_raw_resp["target_slot"]) == pt_slot_r
            assert str(rs_raw_resp["target_encounter_id"]) == pt_eid_r
        print(
            f"[RAW C# ENCODING PARITY] PASS (d_diff={raw_d_diff:.2e}, tau_diff={raw_t_diff:.2e}, adv_diff={raw_a_diff:.2e})",
            flush=True,
        )

        # ------------------------------------------------------------------
        # 3. 3-Tier Difficulty Trigger Progression (Kasual < Normal < Hardcore)
        # ------------------------------------------------------------------
        tier_triggers = {0: 0, 1: 0, 2: 0}
        for s in samples:
            st = s["state_np"]
            base_p = {
                "quota_rem": 2,
                "max_quota": 2,
                "act_index": s["act_index"],
                "total_floor": s["total_floor"],
                "run_seed": s["seed"],
                "default_encounter_id": s["default_enc_id"],
                "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in s["candidates"]],
                "preencoded_state": {
                    "char_id": int(st["char_id"]),
                    "scalars": st["scalars"].tolist(),
                    "card_ids": st["card_ids"].tolist(),
                    "card_feats": st["card_feats"].tolist(),
                    "card_mask": st["card_mask"].tolist(),
                    "relic_ids": st["relic_ids"].tolist(),
                    "relic_feats": st["relic_feats"].tolist(),
                    "relic_mask": st["relic_mask"].tolist(),
                },
            }
            for tier in (0, 1, 2):
                p = dict(base_p)
                p["difficulty_tier"] = tier
                r, _ = client.decide_ambush(p)
                if r["should_ambush"]:
                    tier_triggers[tier] += 1

        print(
            f"[3-TIER PROGRESSION] (n={len(samples)} states): "
            f"Kasual(0)={tier_triggers[0]} < Normal(1)={tier_triggers[1]} < Hardcore(2)={tier_triggers[2]}",
            flush=True,
        )
        assert tier_triggers[0] < tier_triggers[1] < tier_triggers[2], (
            f"FAIL: expected Kasual < Normal < Hardcore, got {tier_triggers}"
        )

        # ------------------------------------------------------------------
        # 4. Third-Party Mod Safety Tests (Ambush + Lookahead fallback)
        # ------------------------------------------------------------------
        # 4a. Unknown modded candidate encounters mixed with known + unknown character/cards/relics
        mod_resp_1, _ = client.decide_ambush(
            {
                "character": "MODDED_DRAGON_KNIGHT",
                "act_index": 2,
                "act_floor": 6,
                "total_floor": 22,
                "hp": 45,
                "max_hp": 75,
                "n_potions": 1,
                "max_potions": 3,
                "quota_rem": 2,
                "max_quota": 2,
                "est_normal_floors_rem": 3.0,
                "ascension": 10,
                "normal_combats_done": 3,
                "run_seed": "MODDED_SEED_XYZ",
                "difficulty_tier": 2,
                "default_encounter_id": "BOWLBUGS_NORMAL",
                "candidates": [
                    {"slot": 4, "encounter_id": "MODDED_VOID_DRAGON_NORMAL"},
                    {"slot": 5, "encounter_id": "CHOMPERS_NORMAL"},
                    {"slot": 6, "encounter_id": "MY_CUSTOM_ENCOUNTER_99"},
                ],
                "fair_intel": {
                    "seen_cards": [
                        ["MODDED_FLAME_SLASH", True, 5],
                        ["MODDED_SCALE_ARMOR", False, 3],
                        ["STRIKE_IRONCLAD", False, 2],
                        ["CUSTOM_DRAGON_ROAR", True, 1],
                        ["CUSTOM_TAIL_WHIP", False, 2],
                    ],
                    "seen_relics": [["MODDED_DRAGON_HEART", 4]],
                    "n_unique_cards": 5,
                    "n_unique_relics": 1,
                },
            }
        )
        assert mod_resp_1["target_encounter_id"] in ("", "CHOMPERS_NORMAL"), (
            f"Modded encounter leaked: {mod_resp_1}"
        )

        # 4b. ALL candidates unknown modded encounters -> must safely return should_ambush=False
        mod_resp_2, _ = client.decide_ambush(
            {
                "character": "MODDED_HERO",
                "act_index": 1,
                "act_floor": 5,
                "total_floor": 5,
                "hp": 60,
                "max_hp": 80,
                "quota_rem": 2,
                "max_quota": 2,
                "default_encounter_id": "SLIMES_NORMAL",
                "candidates": [
                    {"slot": 4, "encounter_id": "MODDED_FOO"},
                    {"slot": 5, "encounter_id": "MODDED_BAR"},
                ],
                "fair_intel": {"seen_cards": [["MODDED_CARD", False, 5]], "seen_relics": []},
            }
        )
        assert mod_resp_2["should_ambush"] is False and mod_resp_2["target_slot"] == -1

        # 4c. Unknown modded default encounter -> must safely return should_ambush=False
        mod_resp_3, _ = client.decide_ambush(
            {
                "char_id": 999,
                "act_index": 1,
                "act_floor": 5,
                "total_floor": 5,
                "hp": 60,
                "max_hp": 80,
                "quota_rem": 2,
                "max_quota": 2,
                "default_encounter_id": "MODDED_CUSTOM_DEFAULT",
                "candidates": [{"slot": 4, "encounter_id": "RUBY_RAIDERS_NORMAL"}],
                "fair_intel": {"seen_cards": [], "seen_relics": []},
            }
        )
        assert mod_resp_3["should_ambush"] is False

        # 4d. Modded character / modded boss in `em_decide` with mode="lookahead" -> graceful fallback to Raw Neural
        mod_combat_payload = {
            "mode": "lookahead",
            "temperature": 0.0,
            "tau": 0.40,
            "use_fair_intel": True,
            "fair_intel_enabled": True,
            "room_type": "Boss",
            "ascension": 10,
            "effective_turn": 2,
            "is_initial_roll": False,
            "potions_used": 0,
            "run_seed": "MODDED_RUN_01",
            "deciding_enemy_idx": 0,
            "enemy_kind": "MODDED_SUPER_BOSS",
            "candidates": [
                {
                    "option_idx": 0,
                    "source": "random_branch",
                    "move_id": "MODDED_SLAM",
                    "weight": 1.0,
                    "phase_idx": 0,
                    "block_idx": 0,
                    "refilled": False,
                    "intents": [{"kind": "attack", "damage": 18, "hits": 1}],
                },
                {
                    "option_idx": 1,
                    "source": "random_branch",
                    "move_id": "MODDED_SHIELD",
                    "weight": 1.0,
                    "phase_idx": 0,
                    "block_idx": 1,
                    "refilled": False,
                    "intents": [{"kind": "defend", "block": 15}],
                },
            ],
            "committed_intents": [],
            "combat_public": {
                "turn": 1,
                "floor": 16,
                "act": 1,
                "character": "MODDED_HERO_CLASS",
                "player": {
                    "hp": 50,
                    "max_hp": 80,
                    "block": 0,
                    "energy": 3,
                    "powers": [["MODDED_AURA", 2]],
                    "potions": ["MODDED_ELIXIR"],
                },
                "enemies": [
                    {
                        "idx": 0,
                        "kind": "MODDED_SUPER_BOSS",
                        "hp": 220,
                        "max_hp": 250,
                        "block": 0,
                        "is_dead": False,
                        "powers": [["STRENGTH", 2]],
                        "intent": {"kind": "attack", "damage": 18, "hits": 1},
                    }
                ],
            },
            "fair_intel": {
                "seen_cards": [
                    ["MODDED_CARD_1", False, 2],
                    ["MODDED_CARD_2", True, 1],
                    ["MODDED_CARD_3", False, 1],
                    ["MODDED_CARD_4", False, 1],
                    ["MODDED_CARD_5", False, 1],
                ],
                "seen_relics": [["MODDED_RELIC_1", 2]],
                "n_unique_cards": 5,
                "n_unique_relics": 1,
                "total_card_plays": 6,
                "total_relic_triggers": 2,
            },
            "bridge_combat_board": {
                "round": 1,
                "room_type": "Boss",
                "game_version": "v0.111.0",
                "player": {"hp": 50, "max_hp": 80, "block": 0, "energy": 0, "max_energy": 3, "stars": 0, "powers": []},
                "hand": [],
                "draw_pile": [{"id": "MODDED_CARD_1", "upgrade_level": 0}] * 10,
                "discard_pile": [],
                "exhaust_pile": [],
                "orbs": [],
                "orb_capacity": 0,
                "pets": [],
                "potions": [],
                "relics": [{"id": "MODDED_RELIC_1", "status": "normal"}],
                "enemies": [
                    {
                        "id": "MODDED_SUPER_BOSS",
                        "name": "Modded Super Boss",
                        "hp": 220,
                        "max_hp": 250,
                        "block": 0,
                        "is_alive": True,
                        "is_hittable": True,
                        "powers": [],
                        "next_move_id": "MODDED_SLAM",
                        "intents": [{"kind": "SingleAttackIntent", "intent_type": "Attack", "damage": 18, "hits": 1}],
                        "move_history": [],
                    }
                ],
            },
        }
        mod_cbt_resp = client.decide_combat(mod_combat_payload)
        assert mod_cbt_resp["used_lookahead"] is False, f"Expected fallback to Raw Neural, got {mod_cbt_resp}"
        assert mod_cbt_resp["choice_index"] in (0, 1)
        assert "lookahead_fallback" in str(mod_cbt_resp.get("fallback_reason", ""))

        # 4e. Vanilla character (IRONCLAD) + modded monster/encounter + modded cards in lookahead -> fallback to Raw Neural
        mod_monster_payload = json.loads(json.dumps(mod_combat_payload))
        mod_monster_payload["combat_public"]["character"] = "IRONCLAD"
        mod_mon_resp = client.decide_combat(mod_monster_payload)
        assert mod_mon_resp["used_lookahead"] is False, f"Expected fallback to Raw Neural, got {mod_mon_resp}"
        assert mod_mon_resp["choice_index"] in (0, 1)
        assert "lookahead_fallback" in str(mod_mon_resp.get("fallback_reason", ""))

        print(
            f"[MOD SAFETY] PASS (all 5 modded ambush & combat lookahead fallback checks: 0 errors, "
            f"char_fallback={mod_cbt_resp.get('fallback_reason')}, "
            f"monster_fallback={mod_mon_resp.get('fallback_reason')})",
            flush=True,
        )

        print("ALL AMBUSH PARITY & SAFETY GATES PASSED!", flush=True)
    finally:
        client.shutdown()


if __name__ == "__main__":
    main()
