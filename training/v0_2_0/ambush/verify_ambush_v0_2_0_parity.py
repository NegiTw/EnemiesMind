"""Strict Python <-> Rust Numerical Parity, Raw C# Encoding Parity, Mod Safety,
and EMW1 Backward-Compatibility Verification for EnemiesMind v0.2.0 (`EMAMB2`).

Tests:
  1. `EMAMB2` (`ambush_v0_2_0.emw`) fp32 numerical parity (`max_abs_diff < 1e-5`) on
     BOTH `d_hat` matchup scores AND `tau_hold` across:
       - Normal states (`room_kind=0`, `hold_normal` head)
       - Elite states (`room_kind=1`, `hold_elite` head)
     with 100% decision match (`should_ambush`, `target_slot`, `target_encounter_id`)
     and single-state native CPU latency measurement.
  2. End-to-end raw C# `UPPER_SNAKE` payload encoding parity (including genuine observed
     `seen_enchantments` -> `card_feats[:, 2]` & `scalars[19]`, plus observed card type/rarity
     ratios `scalars[14..19]`) for BOTH Normal (`room_kind=0`) and Elite (`room_kind=1`).
  3. Modded/unknown encounter & cross-room-kind masking safety.
  4. Read-only backward-compatible loading of `ambush_v0_1_0.emw` (`EMW1`), asserting
     `em_ambush_supports_elite() == 0` and Elite queries safely return `should_ambush=False`.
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
AMBUSH_V2_DIR = REPO / "runs" / "enemiesmind_v0_2_0" / "ambush"
if str(AMBUSH_V2_DIR) not in sys.path:
    sys.path.insert(0, str(AMBUSH_V2_DIR))

from ambush_common_v0_2_0 import (  # noqa: E402
    ELITE_ENCOUNTERS,
    ELITE_MARGIN_MIN_BY_ACT,
    ID_TO_ENCOUNTER,
    REGULAR_NORMAL_ENCOUNTERS,
    ROOM_KIND_ELITE,
    ROOM_KIND_NORMAL,
    decide_elite_ambush_v2,
    decide_normal_ambush_v2,
    encode_ambush_state_v2,
    load_ambush_emw_v2,
)

DLL_PATH = REPO / "enemiesmind_rs" / "target" / "release" / "enemiesmind_native.dll"
EMW_V2_PATH = AMBUSH_V2_DIR / "ambush_v0_2_0.emw"
DATASET_V2_PATH = AMBUSH_V2_DIR / "matchup_dataset_v0_2_0.npz"
EMW_V1_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "ambush" / "ambush_v0_1_0.emw"


class NativeAmbushV2Client:
    def __init__(self, dll_path: pathlib.Path) -> None:
        self.lib = ctypes.CDLL(str(dll_path))

        self.lib.em_ambush_init.argtypes = [ctypes.c_char_p]
        self.lib.em_ambush_init.restype = ctypes.c_int

        self.lib.em_ambush_supports_elite.argtypes = []
        self.lib.em_ambush_supports_elite.restype = ctypes.c_int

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

    def init_ambush(self, emw_path: pathlib.Path) -> None:
        rc = self.lib.em_ambush_init(str(emw_path).encode("utf-8"))
        if rc != 0:
            raise RuntimeError(f"em_ambush_init failed rc={rc}: {self.last_error()}")

    def supports_elite(self) -> bool:
        return bool(self.lib.em_ambush_supports_elite() != 0)

    def decide(self, payload: dict[str, Any]) -> tuple[dict[str, Any], float]:
        raw_in = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        t0 = time.perf_counter()
        n = self.lib.em_ambush_decide(raw_in, self._out_buf, len(self._out_buf))
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if n <= 0:
            raise RuntimeError(f"em_ambush_decide failed rc={n}: {self.last_error()}")
        return json.loads(self._out_buf.raw[:n].decode("utf-8")), wall_ms

    def shutdown(self) -> None:
        self.lib.em_shutdown()


def _extract_npz_samples(
    data: dict[str, np.ndarray],
    target_room_kind: int,
    max_n: int = 80,
) -> list[dict[str, Any]]:
    rk_arr = data["room_kind"]
    idxs = np.where(rk_arr == target_room_kind)[0]
    if len(idxs) == 0:
        return []
    step = max(1, len(idxs) // max_n)
    ptr = data["cand_ptr"]
    c_enc = data["cand_enc_idx"]
    c_def = data["cand_is_default"]

    out: list[dict[str, Any]] = []
    for si in idxs[::step]:
        lo, hi = int(ptr[si]), int(ptr[si + 1])
        e_idxs = c_enc[lo:hi]
        is_defs = c_def[lo:hi]
        def_pos = np.where(is_defs)[0]
        non_pos = np.where(~is_defs)[0]
        if len(def_pos) == 0 or len(non_pos) == 0:
            continue
        def_eid = ID_TO_ENCOUNTER[int(e_idxs[def_pos[0]])]
        cursor = int(data["cursor"][si])
        cands = [(cursor + 1 + k, ID_TO_ENCOUNTER[int(e_idxs[pos])]) for k, pos in enumerate(non_pos)]
        state_np = {
            "char_id": np.int64(data["char_id"][si]),
            "room_kind": np.int64(target_room_kind),
            "scalars": data["scalars"][si].astype(np.float32),
            "card_ids": data["card_ids"][si].astype(np.int64),
            "card_feats": data["card_feats"][si].astype(np.float32),
            "card_mask": data["card_mask"][si].astype(np.bool_),
            "relic_ids": data["relic_ids"][si].astype(np.int64),
            "relic_feats": data["relic_feats"][si].astype(np.float32),
            "relic_mask": data["relic_mask"][si].astype(np.bool_),
        }
        out.append(
            {
                "si": int(si),
                "seed": int(data["seed"][si]),
                "act_index": int(data["act_index"][si]),
                "total_floor": int(data["total_floor"][si]),
                "default_enc_id": def_eid,
                "candidates": cands,
                "state_np": state_np,
            }
        )
        if len(out) >= max_n:
            break
    return out


def _build_synthetic_samples(room_kind: int, n_samples: int = 24) -> list[dict[str, Any]]:
    """Deterministic diverse states (including enchanted cards) so both Normal and Elite
    are always thoroughly tested even with a small smoke dataset."""
    chars = ["Ironclad", "Silent", "Defect", "Regent", "Necrobinder"]
    act_elites = {
        1: ["BYGONE_EFFIGY_ELITE", "BYRDONIS_ELITE", "PHROG_PARASITE_ELITE"],
        2: ["DECIMILLIPEDE_ELITE", "ENTOMANCER_ELITE", "INFESTED_PRISMS_ELITE"],
        3: ["KNIGHTS_ELITE", "MECHA_KNIGHT_ELITE", "SOUL_NEXUS_ELITE"],
    }
    act_normals = {
        1: list(REGULAR_NORMAL_ENCOUNTERS[:6]),
        2: list(REGULAR_NORMAL_ENCOUNTERS[22:28]),
        3: list(REGULAR_NORMAL_ENCOUNTERS[32:38]),
    }
    samples: list[dict[str, Any]] = []
    for i in range(n_samples):
        act_idx = (i % 3) + 1
        ch = chars[i % len(chars)]
        seen_cards = [
            ("StrikeIronclad", False, 3 + (i % 4)),
            ("DefendIronclad", i % 2 == 0, 2 + (i % 3)),
            ("Bash", True, 2),
            ("PommelStrike", i % 3 == 0, 1 + (i % 2)),
            ("ShrugItOff", True, 2),
            ("Inflame", False, 1),
            ("DemonForm", i % 2 == 1, 1),
            ("BattleTrance", False, 1),
            ("Impervious", True, 1),
            ("Offering", False, 1),
        ]
        seen_ench = [("Bash", True, ["SHARP"], 2), ("ShrugItOff", True, ["NIMBLE"], 1)] if (i % 2 == 0) else []
        fi = {
            "seen_cards": seen_cards,
            "seen_enchantments": seen_ench,
            "seen_relics": [("BurningBlood", 3), ("Vajra", 1)],
            "n_unique_cards": len(seen_cards),
            "n_unique_relics": 2,
        }
        state_np = encode_ambush_state_v2(
            character=ch,
            act_index=act_idx,
            act_floor=5 + (i % 8),
            hp=35 + (i % 40),
            max_hp=80,
            n_potions=i % 3,
            max_potions=3,
            quota_rem=(i % 3) + 1,
            max_quota=3,
            est_normal_floors_rem=2.5 + 0.3 * (i % 5),
            est_elite_floors_rem=0.5 + 0.4 * (i % 4),
            ascension=10,
            combats_done_this_act=3 + (i % 5),
            room_kind=room_kind,
            elite_trump_avail=True,
            fair_intel=fi,
        )
        pool = act_elites[act_idx] if room_kind == ROOM_KIND_ELITE else act_normals[act_idx]
        def_eid = pool[i % len(pool)]
        cands = [(i % 3 + 1 + k, eid) for k, eid in enumerate(pool) if eid != def_eid]
        samples.append(
            {
                "si": 10000 + i,
                "seed": 500000 + i * 97,
                "act_index": act_idx,
                "total_floor": (act_idx - 1) * 16 + 5 + (i % 8),
                "default_enc_id": def_eid,
                "candidates": cands,
                "state_np": state_np,
            }
        )
    return samples


def _run_parity_group(
    *,
    tag: str,
    room_kind: int,
    samples: list[dict[str, Any]],
    pt_model: Any,
    hdr: dict[str, Any],
    client: NativeAmbushV2Client,
) -> tuple[float, float, list[float], int]:
    max_dhat_diff = 0.0
    max_tau_diff = 0.0
    decision_matches = 0
    native_latencies_ms: list[float] = []
    enc_map = hdr["encounter_to_id"]

    for idx, s in enumerate(samples):
        st = s["state_np"]
        quota_rem = (idx % 3) + 1
        max_quota = 3

        if room_kind == ROOM_KIND_NORMAL:
            pt_slot, pt_eid, pt_diag = decide_normal_ambush_v2(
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
            margin_override = 0.06
        else:
            pt_slot, pt_eid, pt_diag = decide_elite_ambush_v2(
                pt_model,
                st,
                default_enc_id=s["default_enc_id"],
                candidates=s["candidates"],
                run_seed=s["seed"],
                act_index=s["act_index"],
                total_floor=s["total_floor"],
                device="cpu",
                margin_min_by_act=ELITE_MARGIN_MIN_BY_ACT,
                tau_hold_scale=1.0,
            )
            margin_override = ELITE_MARGIN_MIN_BY_ACT.get(int(s["act_index"]), 0.14)

        pt_should = pt_slot is not None
        with torch.inference_mode():
            rk_t = torch.tensor([room_kind], dtype=torch.long)
            z_s = pt_model.encode_state(
                torch.tensor([int(st["char_id"])], dtype=torch.long),
                rk_t,
                torch.from_numpy(st["scalars"]).unsqueeze(0),
                torch.from_numpy(st["card_ids"]).unsqueeze(0),
                torch.from_numpy(st["card_feats"]).unsqueeze(0),
                torch.from_numpy(st["card_mask"]).unsqueeze(0),
                torch.from_numpy(st["relic_ids"]).unsqueeze(0),
                torch.from_numpy(st["relic_feats"]).unsqueeze(0),
                torch.from_numpy(st["relic_mask"]).unsqueeze(0),
            )
            all_eids = [enc_map[s["default_enc_id"]]] + [enc_map[eid] for _, eid in s["candidates"]]
            pt_dhats = pt_model.score_encounters(z_s, rk_t, torch.tensor([all_eids], dtype=torch.long))[0].numpy()

        payload = {
            "room_kind": room_kind,
            "difficulty_tier": 1,
            "margin_min": margin_override,
            "tau_hold_scale": 1.0,
            "quota_rem": quota_rem,
            "max_quota": max_quota,
            "elite_trump_avail": True,
            "act_index": s["act_index"],
            "total_floor": s["total_floor"],
            "run_seed": s["seed"],
            "default_encounter_id": s["default_enc_id"],
            "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in s["candidates"]],
            "return_debug": True,
            "preencoded_state": {
                "char_id": int(st["char_id"]),
                "room_kind": room_kind,
                "scalars": st["scalars"].tolist(),
                "card_ids": st["card_ids"].tolist(),
                "card_feats": st["card_feats"].tolist(),
                "card_mask": st["card_mask"].tolist(),
                "relic_ids": st["relic_ids"].tolist(),
                "relic_feats": st["relic_feats"].tolist(),
                "relic_mask": st["relic_mask"].tolist(),
            },
        }
        resp, _wall_ms = client.decide(payload)
        native_latencies_ms.append(float(resp["latency_ms"]))
        assert resp["format"] == "EMAMB2"
        assert resp["supports_elite"] is True
        assert resp["room_kind"] == room_kind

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
                f"  [{tag} MISMATCH si={s['si']}] PT=({pt_should},{pt_slot},{pt_eid}) "
                f"RS=({rs_should},{rs_slot},{rs_eid}) d_diff={d_diff:.2e} t_diff={t_diff:.2e}",
                flush=True,
            )

    med_ms = statistics.median(native_latencies_ms)
    p95_ms = float(np.percentile(native_latencies_ms, 95))
    print(
        f"[{tag} PARITY] n={len(samples)} | max_dhat_diff={max_dhat_diff:.2e} | "
        f"max_tau_diff={max_tau_diff:.2e} | decision_match={decision_matches}/{len(samples)} | "
        f"native_cpu median={med_ms:.3f} ms, p95={p95_ms:.3f} ms",
        flush=True,
    )
    assert max_dhat_diff < 1e-5, f"{tag} FAIL: max_dhat_diff={max_dhat_diff}"
    assert max_tau_diff < 1e-5, f"{tag} FAIL: max_tau_diff={max_tau_diff}"
    assert decision_matches == len(samples), f"{tag} FAIL: decision_matches={decision_matches}/{len(samples)}"
    return max_dhat_diff, max_tau_diff, native_latencies_ms, decision_matches


def main() -> None:
    print(f"DLL        : {DLL_PATH} ({DLL_PATH.stat().st_size:,} bytes)", flush=True)
    print(f"EMAMB2 EMW : {EMW_V2_PATH} ({EMW_V2_PATH.stat().st_size:,} bytes)", flush=True)

    pt_model, hdr = load_ambush_emw_v2(EMW_V2_PATH, device="cpu")
    normal_samples: list[dict[str, Any]] = []
    elite_samples: list[dict[str, Any]] = []
    if DATASET_V2_PATH.exists():
        with np.load(DATASET_V2_PATH) as z:
            data = {k: z[k] for k in z.files}
        normal_samples = _extract_npz_samples(data, ROOM_KIND_NORMAL, max_n=60)
        elite_samples = _extract_npz_samples(data, ROOM_KIND_ELITE, max_n=40)

    # Always include synthetic enchanted & multi-act states alongside real NPZ states
    normal_samples = normal_samples + _build_synthetic_samples(ROOM_KIND_NORMAL, n_samples=24)
    elite_samples = elite_samples + _build_synthetic_samples(ROOM_KIND_ELITE, n_samples=24)

    client = NativeAmbushV2Client(DLL_PATH)
    try:
        client.init_ambush(EMW_V2_PATH)
        assert client.supports_elite(), "EMAMB2 must report supports_elite=True"

        # Warmup
        for s in normal_samples[:3]:
            st = s["state_np"]
            client.decide(
                {
                    "room_kind": 0,
                    "quota_rem": 2,
                    "max_quota": 3,
                    "act_index": s["act_index"],
                    "total_floor": s["total_floor"],
                    "run_seed": s["seed"],
                    "default_encounter_id": s["default_enc_id"],
                    "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in s["candidates"]],
                    "preencoded_state": {
                        "char_id": int(st["char_id"]),
                        "room_kind": 0,
                        "scalars": st["scalars"].tolist(),
                        "card_ids": st["card_ids"].tolist(),
                        "card_feats": st["card_feats"].tolist(),
                        "card_mask": st["card_mask"].tolist(),
                        "relic_ids": st["relic_ids"].tolist(),
                        "relic_feats": st["relic_feats"].tolist(),
                        "relic_mask": st["relic_mask"].tolist(),
                    },
                }
            )

        # 1. Normal + Elite pre-encoded parity (< 1e-5)
        n_dhat, n_tau, n_lats, _ = _run_parity_group(
            tag="NORMAL (room_kind=0)",
            room_kind=ROOM_KIND_NORMAL,
            samples=normal_samples,
            pt_model=pt_model,
            hdr=hdr,
            client=client,
        )
        e_dhat, e_tau, e_lats, _ = _run_parity_group(
            tag="ELITE  (room_kind=1)",
            room_kind=ROOM_KIND_ELITE,
            samples=elite_samples,
            pt_model=pt_model,
            hdr=hdr,
            client=client,
        )

        # 2. End-to-end Raw C# UPPER_SNAKE payload encoding parity WITH genuine observed enchantments
        raw_fi_py = {
            "seen_cards": [
                ("StrikeIronclad", False, 4),
                ("DefendIronclad", False, 3),
                ("Bash", True, 2),
                ("PommelStrike", False, 2),
                ("ShrugItOff", True, 1),
                ("Inflame", False, 1),
                ("DemonFormCard", True, 1),
                ("BattleTrance", False, 1),
                ("Impervious", True, 1),
                ("Offering", False, 1),
            ],
            "seen_enchantments": [
                ("Bash", True, ["SHARP"], 2),
                ("ShrugItOff", True, ["NIMBLE"], 1),
            ],
            "seen_relics": [
                ("BurningBlood", 3),
                ("Vajra", 1),
            ],
            "n_unique_cards": 10,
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
                ["DEMON_FORM", True, 1],
                ["BATTLE_TRANCE", False, 1],
                ["IMPERVIOUS", True, 1],
                ["OFFERING", False, 1],
            ],
            "seen_enchantments": [
                ["BASH", True, ["SHARP"], 2],
                ["SHRUG_IT_OFF", True, ["NIMBLE"], 1],
            ],
            "seen_relics": [
                ["BURNING_BLOOD", 3],
                ["VAJRA", 1],
            ],
            "n_unique_cards": 10,
            "n_unique_relics": 2,
        }

        for rk, def_enc, cands_raw, margin_ov in [
            (
                ROOM_KIND_NORMAL,
                "SLIMES_NORMAL",
                [(5, "RUBY_RAIDERS_NORMAL"), (6, "NIBBITS_NORMAL"), (7, "MAWLER_NORMAL")],
                0.07,
            ),
            (
                ROOM_KIND_ELITE,
                "DECIMILLIPEDE_ELITE",
                [(2, "ENTOMANCER_ELITE"), (3, "INFESTED_PRISMS_ELITE")],
                0.14,
            ),
        ]:
            act_i = 1 if rk == ROOM_KIND_NORMAL else 2
            enc_py = encode_ambush_state_v2(
                character="Ironclad",
                act_index=act_i,
                act_floor=7,
                hp=58,
                max_hp=80,
                n_potions=1,
                max_potions=3,
                quota_rem=2,
                max_quota=3,
                est_normal_floors_rem=3.2,
                est_elite_floors_rem=1.4,
                ascension=10,
                combats_done_this_act=4,
                room_kind=rk,
                elite_trump_avail=True,
                fair_intel=raw_fi_py,
            )
            assert enc_py["scalars"][19] > 0.0, "obs_enchant_ratio must be > 0 when enchanted cards observed"
            assert enc_py["scalars"][14] > 0.0 and enc_py["scalars"][15] > 0.0 and enc_py["scalars"][16] > 0.0
            if rk == ROOM_KIND_NORMAL:
                _, _, pt_diag = decide_normal_ambush_v2(
                    pt_model,
                    enc_py,
                    default_enc_id=def_enc,
                    candidates=cands_raw,
                    quota_rem=2,
                    max_quota=3,
                    run_seed=123456789,
                    act_index=act_i,
                    total_floor=7,
                    margin_min=margin_ov,
                )
            else:
                _, _, pt_diag = decide_elite_ambush_v2(
                    pt_model,
                    enc_py,
                    default_enc_id=def_enc,
                    candidates=cands_raw,
                    run_seed=123456789,
                    act_index=act_i,
                    total_floor=23,
                    margin_min_by_act={1: 0.22, 2: margin_ov, 3: 0.08},
                    tau_hold_scale=1.0,
                )

            rs_resp, _ = client.decide(
                {
                    "character": "IRONCLAD",
                    "room_kind": rk,
                    "act_index": act_i,
                    "act_floor": 7,
                    "total_floor": 7 if rk == ROOM_KIND_NORMAL else 23,
                    "hp": 58,
                    "max_hp": 80,
                    "n_potions": 1,
                    "max_potions": 3,
                    "quota_rem": 2,
                    "max_quota": 3,
                    "est_normal_floors_rem": 3.2,
                    "est_elite_floors_rem": 1.4,
                    "elite_trump_avail": True,
                    "ascension": 10,
                    "combats_done_this_act": 4,
                    "run_seed": 123456789,
                    "difficulty_tier": 1,
                    "margin_min": margin_ov,
                    "tau_hold_scale": 1.0,
                    "default_encounter_id": def_enc,
                    "candidates": [{"slot": sl, "encounter_id": eid} for sl, eid in cands_raw],
                    "fair_intel": raw_fi_cs,
                    "return_debug": True,
                }
            )
            d_diff = abs(float(rs_resp["d_default"]) - float(pt_diag["d_default"]))
            t_diff = abs(float(rs_resp["tau_hold"]) - float(pt_diag["tau_hold"]))
            a_diff = abs(float(rs_resp["best_adv"]) - float(pt_diag["best_adv"]))
            assert d_diff < 1e-5 and t_diff < 1e-5 and a_diff < 1e-5, (
                f"Raw C# encoding mismatch (rk={rk}): d={d_diff:.2e}, t={t_diff:.2e}, a={a_diff:.2e}"
            )
            print(
                f"[RAW C# + ENCHANT PARITY rk={rk}] PASS "
                f"(d_diff={d_diff:.2e}, tau_diff={t_diff:.2e}, adv_diff={a_diff:.2e}, obs_ench={enc_py['scalars'][19]:.4f})",
                flush=True,
            )

        # 3. Mod safety + cross-room-kind masking + elite_trump_avail=False
        r_cross, _ = client.decide(
            {
                "room_kind": 1,
                "elite_trump_avail": True,
                "act_index": 1,
                "default_encounter_id": "SLIMES_NORMAL",  # Wrong kind!
                "candidates": [{"slot": 2, "encounter_id": "BYRDONIS_ELITE"}],
                "fair_intel": raw_fi_cs,
            }
        )
        assert r_cross["should_ambush"] is False

        r_used, _ = client.decide(
            {
                "room_kind": 1,
                "elite_trump_avail": False,
                "act_index": 2,
                "default_encounter_id": "DECIMILLIPEDE_ELITE",
                "candidates": [{"slot": 2, "encounter_id": "ENTOMANCER_ELITE"}],
                "fair_intel": raw_fi_cs,
            }
        )
        assert r_used["should_ambush"] is False

        r_mod, _ = client.decide(
            {
                "character": "MODDED_KNIGHT",
                "room_kind": 1,
                "elite_trump_avail": True,
                "act_index": 2,
                "default_encounter_id": "DECIMILLIPEDE_ELITE",
                "candidates": [
                    {"slot": 2, "encounter_id": "MODDED_DRAGON_ELITE"},
                    {"slot": 3, "encounter_id": "MODDED_LICH_ELITE"},
                ],
                "fair_intel": raw_fi_cs,
            }
        )
        assert r_mod["should_ambush"] is False and r_mod["target_slot"] == -1
        print("[MOD SAFETY & CROSS-KIND MASKING] PASS", flush=True)

        # 4. Backward-compatible EMW1 (ambush_v0_1_0.emw) read-only check
        if EMW_V1_PATH.exists():
            client.init_ambush(EMW_V1_PATH)
            assert client.supports_elite() is False, "EMW1 must report supports_elite=False"
            r_v1_norm, _ = client.decide(
                {
                    "room_kind": 0,
                    "quota_rem": 2,
                    "max_quota": 2,
                    "act_index": 1,
                    "default_encounter_id": "SLIMES_NORMAL",
                    "candidates": [{"slot": 5, "encounter_id": "RUBY_RAIDERS_NORMAL"}],
                    "fair_intel": raw_fi_cs,
                }
            )
            assert r_v1_norm["format"] == "EMW1" and r_v1_norm["supports_elite"] is False
            r_v1_elite, _ = client.decide(
                {
                    "room_kind": 1,
                    "elite_trump_avail": True,
                    "act_index": 2,
                    "default_encounter_id": "DECIMILLIPEDE_ELITE",
                    "candidates": [{"slot": 2, "encounter_id": "ENTOMANCER_ELITE"}],
                    "fair_intel": raw_fi_cs,
                }
            )
            assert r_v1_elite["should_ambush"] is False
            print("[EMW1 BACKWARD COMPAT] PASS (ambush_v0_1_0.emw loads, Elite safely disabled)", flush=True)

        all_lats = n_lats + e_lats
        print(
            f"ALL EMAMB2 PARITY GATES PASSED! "
            f"Normal max_diff=({n_dhat:.2e}, tau={n_tau:.2e}) | "
            f"Elite max_diff=({e_dhat:.2e}, tau={e_tau:.2e}) | "
            f"CPU median={statistics.median(all_lats):.3f} ms, p95={float(np.percentile(all_lats, 95)):.3f} ms",
            flush=True,
        )
    finally:
        client.shutdown()


if __name__ == "__main__":
    main()
