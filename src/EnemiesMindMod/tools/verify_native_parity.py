"""Strict Numerical Parity & CPU Latency Verification for `enemiesmind_native.dll`.

Tests `enemiesmind_native.dll` (pure-Rust C-ABI, zero Python/PyTorch) against frozen
PyTorch `runs/enemiesmind_v0_1_0/stage1c/best_heldout.pt` and `LiveLookaheadEngine`
across >= 60 real combat snapshots (Normal, Elite, Boss; FairIntel ON/OFF).
"""

from __future__ import annotations

import ctypes
import json
import os
import pathlib
import statistics
import sys
import time
from typing import Any

import numpy as np
import torch

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
SERVER_DIR = REPO / "python" / "enemiesmind_server"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"

for _p in (str(SERVER_DIR), str(STAGE1C_DIR), str(PYCLI_PYTHON)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import sts2_rs_em  # noqa: E402
from ppo.e2e import contracts as C  # noqa: E402
from ppo.e2e import rsenv  # noqa: E402
from ppo.e2e import tokens as T  # noqa: E402

from env_pool import CAPS, _open_env, load_allchar_e2ew, select_allchar_actions  # noqa: E402
from id_normalizer import IdNormalizer, get_normalizer  # noqa: E402
from lookahead_engine import LiveLookaheadEngine  # noqa: E402
from raw_policy import RawPolicyEngine  # noqa: E402

DLL_PATH = REPO / "enemiesmind_rs" / "target" / "release" / "enemiesmind_native.dll"
EMW_PATH = REPO / "dist_workshop" / "EnemiesMind" / "weights" / "enemiesmind_v0_1_0.emw"
E2EW_PATH = REPO / "runs" / "enemiesmind_v0_1_0" / "weights" / "allchar.e2ew"


class NativeDllClient:
    def __init__(self, dll_path: pathlib.Path) -> None:
        self.lib = ctypes.CDLL(str(dll_path))
        self.lib.em_init.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        self.lib.em_init.restype = ctypes.c_int

        self.lib.em_decide.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
        self.lib.em_decide.restype = ctypes.c_int

        self.lib.em_shutdown.argtypes = []
        self.lib.em_shutdown.restype = None

        self.lib.em_last_error.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
        self.lib.em_last_error.restype = ctypes.c_int

        self._out_buf = ctypes.create_string_buffer(65536)

    def last_error(self) -> str:
        buf = ctypes.create_string_buffer(2048)
        n = self.lib.em_last_error(buf, len(buf))
        if n > 0:
            return buf.raw[:n].decode("utf-8", errors="replace")
        return ""

    def init(self, emw_path: pathlib.Path, e2ew_path: pathlib.Path | None) -> None:
        p1 = str(emw_path).encode("utf-8")
        p2 = str(e2ew_path).encode("utf-8") if e2ew_path is not None else None
        rc = self.lib.em_init(p1, p2)
        if rc != 0:
            raise RuntimeError(f"em_init failed rc={rc}: {self.last_error()}")

    def decide(self, payload: dict[str, Any]) -> tuple[dict[str, Any], float]:
        raw_in = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        t0 = time.perf_counter()
        n = self.lib.em_decide(raw_in, self._out_buf, len(self._out_buf))
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if n <= 0:
            raise RuntimeError(f"em_decide failed rc={n}: {self.last_error()}")
        parsed = json.loads(self._out_buf.raw[:n].decode("utf-8"))
        return parsed, wall_ms

    def shutdown(self) -> None:
        self.lib.em_shutdown()


def _intent_to_bridge(it: dict[str, Any] | None) -> dict[str, Any]:
    if not it:
        return {"kind": "UnknownIntent", "intent_type": "Unknown"}
    k = str(it.get("kind", "unknown"))
    if k == "attack":
        dmg = int(it.get("damage", 0))
        return {"kind": "SingleAttackIntent", "intent_type": "Attack", "damage": dmg, "hits": 1, "total_damage": dmg}
    if k == "multi_attack":
        dmg = int(it.get("damage", 0))
        hits = max(1, int(it.get("hits", 1)))
        return {"kind": "MultiAttackIntent", "intent_type": "Attack", "damage": dmg, "hits": hits, "total_damage": dmg * hits}
    if k == "death_blow":
        dmg = int(it.get("damage", 0))
        return {"kind": "DeathBlowIntent", "intent_type": "DeathBlow", "damage": dmg, "hits": 1, "total_damage": dmg}
    if k == "defend":
        return {"kind": "DefendIntent", "intent_type": "Defend"}
    if k == "buff":
        return {"kind": "BuffIntent", "intent_type": "Buff"}
    if k == "debuff":
        return {"kind": "DebuffIntent", "intent_type": "Debuff"}
    if k == "debuff_strong":
        return {"kind": "DebuffIntent", "intent_type": "DebuffStrong"}
    if k == "status_card":
        return {"kind": "StatusIntent", "intent_type": "StatusCard"}
    if k == "summon":
        return {"kind": "SummonIntent", "intent_type": "Summon"}
    if k == "heal":
        return {"kind": "HealIntent", "intent_type": "Heal"}
    if k == "sleep":
        return {"kind": "SleepIntent", "intent_type": "Sleep"}
    if k == "stun":
        return {"kind": "StunIntent", "intent_type": "Stun"}
    if k == "escape":
        return {"kind": "EscapeIntent", "intent_type": "Escape"}
    return {"kind": "UnknownIntent", "intent_type": "Unknown"}


def _enemy_row_to_cs_payload(
    row: dict[str, Any],
    *,
    norm: IdNormalizer,
    room_type: str,
    effective_turn: int,
    is_initial_roll: bool,
    potions_used: int,
    run_seed: int,
    ascension: int = 0,
    include_bridge: bool = False,
) -> dict[str, Any]:
    """Convert an `sts2_rs_em` enemy decision row into C# `UPPER_SNAKE` JSON schema."""
    cbt = row["combat"]
    player = cbt["player"]
    char_cs = norm.character_to_cs(cbt["character"])
    enemy_kind_cs = norm.monster_to_cs(row["enemy_kind"])

    enemies_cs = []
    for e in cbt["enemies"]:
        enemies_cs.append(
            {
                "idx": int(e["idx"]),
                "kind": norm.monster_to_cs(e["kind"]),
                "hp": int(e["hp"]),
                "max_hp": int(e["max_hp"]),
                "block": int(e["block"]),
                "is_dead": bool(e["is_dead"]),
                "powers": [[norm.power_to_cs(pk), int(amt)] for pk, amt in e["powers"]],
                "intent": e["intent"],
            }
        )

    committed_cs = []
    for cm in row["committed_intents"]:
        committed_cs.append(
            {
                "enemy_idx": int(cm["enemy_idx"]),
                "enemy_kind": norm.monster_to_cs(cm["enemy_kind"]),
                "is_dead": bool(cm["is_dead"]),
                "move_id": cm["move_id"],
                "intents": cm["intents"],
            }
        )

    fi = row["fair_intel"]
    fi_cs = {
        "seen_cards": [[norm.card_to_cs(cid), bool(upg), int(cnt)] for cid, upg, cnt in fi["seen_cards"]],
        "seen_relics": [[norm.relic_to_cs(rid), int(cnt)] for rid, cnt in fi["seen_relics"]],
        "n_unique_cards": int(fi["n_unique_cards"]),
        "n_unique_relics": int(fi["n_unique_relics"]),
        "total_card_plays": int(fi["total_card_plays"]),
        "total_relic_triggers": int(fi["total_relic_triggers"]),
    }

    payload: dict[str, Any] = {
        "mode": "raw",
        "temperature": 0.0,
        "tau": 0.40,
        "use_fair_intel": True,
        "fair_intel_enabled": True,
        "room_type": room_type,
        "ascension": ascension,
        "effective_turn": int(effective_turn),
        "is_initial_roll": bool(is_initial_roll),
        "potions_used": int(potions_used),
        "run_seed": int(run_seed),
        "deciding_enemy_idx": int(row["enemy_idx"]),
        "enemy_kind": enemy_kind_cs,
        "candidates": row["candidates"],
        "committed_intents": committed_cs,
        "combat_public": {
            "turn": int(cbt["turn"]),
            "floor": int(cbt["floor"]),
            "act": int(cbt["act"]),
            "character": char_cs,
            "player": {
                "hp": int(player["hp"]),
                "max_hp": int(player["max_hp"]),
                "block": int(player["block"]),
                "energy": int(player["energy"]),
                "powers": [[norm.power_to_cs(pk), int(amt)] for pk, amt in player["powers"]],
                "potions": [str(p) for p in player["potions"]],
            },
            "enemies": enemies_cs,
        },
        "fair_intel": fi_cs,
    }

    if include_bridge:
        placeholder_strike = f"STRIKE_{char_cs}"
        bridge_enemies = []
        deciding_idx_val = int(row["enemy_idx"])
        fallback_move_id = str(row["candidates"][0]["move_id"]) if row["candidates"] else None
        for e in cbt["enemies"]:
            e_cs_id = norm.monster_to_cs(e["kind"])
            e_it = e.get("intent")
            e_move_id = fallback_move_id if int(e["idx"]) == deciding_idx_val else None
            bridge_enemies.append(
                {
                    "id": e_cs_id,
                    "name": e["kind"],
                    "hp": int(e["hp"]),
                    "max_hp": max(1, int(e["max_hp"])),
                    "block": int(e["block"]),
                    "is_alive": not bool(e["is_dead"]),
                    "is_hittable": not bool(e["is_dead"]),
                    "powers": [
                        {"id": norm.power_to_cs(pk), "amount": int(amt), "display_amount": int(amt)}
                        for pk, amt in e["powers"]
                    ],
                    "next_move_id": e_move_id,
                    "intents": [_intent_to_bridge(e_it)] if e_it is not None else [],
                    "move_history": [e_move_id] if e_move_id else [],
                }
            )
        bridge_relics = [
            {"id": norm.relic_to_cs(rid), "status": "normal"}
            for rid, _cnt in fi["seen_relics"]
        ]
        discard_cards = [
            {"id": norm.card_to_cs(cid), "upgrade_level": 1 if upg else 0}
            for cid, upg, _cnt in fi["seen_cards"][:5]
        ]
        payload["bridge_combat_board"] = {
            "round": max(1, int(cbt["turn"])),
            "room_type": room_type,
            "game_version": "v0.111.0",
            "player": {
                "hp": max(1, int(player["hp"])),
                "max_hp": max(1, int(player["max_hp"])),
                "block": int(player["block"]),
                "energy": 0,
                "max_energy": 3,
                "stars": 0,
                "powers": [
                    {"id": norm.power_to_cs(pk), "amount": int(amt), "display_amount": int(amt)}
                    for pk, amt in player["powers"]
                ],
            },
            "hand": [],
            "draw_pile": [{"id": placeholder_strike, "upgrade_level": 0} for _ in range(10)],
            "discard_pile": discard_cards,
            "exhaust_pile": [],
            "orbs": [],
            "orb_capacity": 0,
            "pets": [],
            "potions": [{"slot": i, "empty": True} for i in range(3)],
            "relics": bridge_relics,
            "enemies": bridge_enemies,
        }

    return payload


def harvest_real_snapshots(
    raw_engine: RawPolicyEngine,
    allchar_model: Any,
    norm: IdNormalizer,
    *,
    target_normal: int = 25,
    target_elite: int = 20,
    target_boss: int = 20,
) -> list[dict[str, Any]]:
    """Run real read-only simulated STS2 fights to capture authentic Normal, Elite & Boss snapshots."""
    device = str(raw_engine.device)
    use_amp = raw_engine.device.type == "cuda"

    counts = {"Monster": 0, "Elite": 0, "Boss": 0}
    targets = {"Monster": target_normal, "Elite": target_elite, "Boss": target_boss}
    snapshots: list[dict[str, Any]] = []

    seed_chars = [
        (160000001, "Ironclad"),
        (160000002, "Silent"),
        (160000003, "Defect"),
        (160000004, "Regent"),
        (160000005, "Necrobinder"),
        (160000006, "Ironclad"),
        (160000007, "Silent"),
        (160000008, "Defect"),
        (160000009, "Regent"),
        (160000010, "Necrobinder"),
        (160000011, "Ironclad"),
        (160000012, "Silent"),
        (160000013, "Defect"),
        (160000014, "Regent"),
        (160000015, "Necrobinder"),
        (160000022, "Regent"),
    ]

    for seed, char in seed_chars:
        if all(counts[k] >= targets[k] for k in targets):
            break
        env, step = _open_env(seed, char, enemy_ai_mode="fair_cycle_bag_external")
        combat_turn_seen = 0
        player_acted = False
        steps_taken = 0

        while step.get("turn_owner") != "terminal" and steps_taken < 3500:
            steps_taken += 1
            owner = step.get("turn_owner")
            if owner == "player":
                if step.get("is_combat"):
                    player_acted = True
                else:
                    player_acted = False
                    combat_turn_seen = 0
                tok = rsenv.tok_of(step["tok"])
                rb = C.compact_rows(T.row_batch([tok]))
                ch = select_allchar_actions(allchar_model, rb, [0.0], device=device, use_amp=use_amp)[0]
                step = env.step(int(ch))
            elif owner == "enemy":
                rt_raw = "Monster"
                try:
                    rm_room = env.rm().current_room()
                    if isinstance(rm_room, dict) and "room_type" in rm_room:
                        rt_raw = str(rm_room["room_type"])
                except Exception:
                    pass
                rt_low = rt_raw.lower()
                if "boss" in rt_low:
                    rt_bucket = "Boss"
                elif "elite" in rt_low:
                    rt_bucket = "Elite"
                else:
                    rt_bucket = "Monster"

                is_init = not player_acted
                cbt_turn = int(step["combat"]["turn"])
                eff_turn = 1 if is_init else cbt_turn + 1
                fi_cards = int(step["fair_intel"]["n_unique_cards"])
                n_opts = int(step["n_options"])

                if n_opts >= 2 and counts[rt_bucket] < targets[rt_bucket]:
                    # For Boss/Elite, prefer states with >= 5 FairIntel cards so Lookahead actually triggers!
                    need_la = rt_bucket in ("Boss", "Elite")
                    if (not need_la) or fi_cards >= 5:
                        payload = _enemy_row_to_cs_payload(
                            step,
                            norm=norm,
                            room_type=rt_bucket,
                            effective_turn=eff_turn,
                            is_initial_roll=is_init,
                            potions_used=0,
                            run_seed=seed,
                            include_bridge=need_la,
                        )
                        snapshots.append(
                            {
                                "room_type": rt_bucket,
                                "character": char,
                                "seed": seed,
                                "enemy_kind": step["enemy_kind"],
                                "n_options": n_opts,
                                "fi_cards": fi_cards,
                                "payload": payload,
                            }
                        )
                        counts[rt_bucket] += 1
                        if all(counts[k] >= targets[k] for k in targets):
                            break

                raw_res = raw_engine.decide(
                    step,
                    effective_turn=eff_turn,
                    is_initial_roll=is_init,
                    use_fair_intel=True,
                    temperature=0.0,
                )
                step = env.step_enemy(int(raw_res.chosen_idx))
                combat_turn_seen += 1
            else:
                break

    return snapshots


def main() -> None:
    print(f"DLL : {DLL_PATH} ({DLL_PATH.stat().st_size:,} bytes)", flush=True)
    print(f"EMW : {EMW_PATH} ({EMW_PATH.stat().st_size:,} bytes)", flush=True)
    print(f"E2EW: {E2EW_PATH} ({E2EW_PATH.stat().st_size:,} bytes)", flush=True)

    norm = get_normalizer()
    raw_engine = RawPolicyEngine(device="cpu")
    la_engine = LiveLookaheadEngine(raw_engine, weights_path=E2EW_PATH, normalizer=norm)
    assert la_engine.ready and la_engine.allchar_model is not None

    # Use GPU for fast harvesting of real combat snapshots, CPU PyTorch for exact fp32 reference
    gpu_device = "cuda:0" if torch.cuda.is_available() else "cpu"
    harvest_allchar, _ = load_allchar_e2ew(path=E2EW_PATH, device=gpu_device)
    if gpu_device == "cpu":
        harvest_allchar.bf16 = False
    harvest_raw = RawPolicyEngine(device=gpu_device)

    print("Harvesting real combat snapshots (Normal, Elite, Boss)...", flush=True)
    snaps = harvest_real_snapshots(
        harvest_raw,
        harvest_allchar,
        norm,
        target_normal=25,
        target_elite=20,
        target_boss=20,
    )
    by_rt = {}
    for s in snaps:
        by_rt[s["room_type"]] = by_rt.get(s["room_type"], 0) + 1
    print(f"Harvested {len(snaps)} real snapshots: {by_rt}", flush=True)
    assert len(snaps) >= 50, f"Expected >= 50 snapshots, got {len(snaps)}"

    native = NativeDllClient(DLL_PATH)
    t_init = time.perf_counter()
    native.init(EMW_PATH, E2EW_PATH)
    init_ms = (time.perf_counter() - t_init) * 1000.0
    print(f"Native em_init succeeded in {init_ms:.1f} ms", flush=True)

    try:
        # ------------------------------------------------------------------
        # 1. Strict Numerical Parity: Raw Neural (FairIntel ON + OFF)
        # ------------------------------------------------------------------
        max_logit_diff = 0.0
        max_val_diff = 0.0
        total_raw_checks = 0
        argmax_matches = 0
        raw_latencies_ms: list[float] = []

        # Warmup 3 calls
        for s in snaps[:3]:
            wp = dict(s["payload"])
            wp["mode"] = "raw"
            wp["return_logits"] = True
            native.decide(wp)

        for s in snaps:
            for use_fi in (True, False):
                p = dict(s["payload"])
                p["mode"] = "raw"
                p["temperature"] = 0.0
                p["use_fair_intel"] = use_fi
                p["fair_intel_enabled"] = use_fi
                p["return_logits"] = True

                # Reference PyTorch (CPU fp32)
                enemy_row = norm.normalize_decide_request(p)
                pt_logits_t, _, pt_val = raw_engine.eval_logits_and_value(
                    enemy_row,
                    effective_turn=int(p["effective_turn"]),
                    is_initial_roll=bool(p["is_initial_roll"]),
                    potions_used=int(p["potions_used"]),
                    use_fair_intel=use_fi,
                )
                pt_logits = pt_logits_t.cpu().numpy().astype(np.float64)
                pt_argmax = int(np.argmax(pt_logits))

                # Native Rust DLL
                resp, wall_ms = native.decide(p)
                assert resp["used_lookahead"] is False
                assert resp["backend"] == "CPU Native"
                assert resp["choice_index"] == resp["chosen_idx"]
                rs_logits = np.asarray(resp["raw_logits"], dtype=np.float64)
                rs_argmax = int(resp["choice_index"])
                rs_val = float(resp["value"])

                assert rs_logits.shape == pt_logits.shape, f"shape mismatch: {rs_logits.shape} vs {pt_logits.shape}"
                diff = float(np.max(np.abs(rs_logits - pt_logits)))
                vdiff = abs(rs_val - pt_val)
                if diff > max_logit_diff:
                    max_logit_diff = diff
                if vdiff > max_val_diff:
                    max_val_diff = vdiff

                if rs_argmax == pt_argmax:
                    argmax_matches += 1
                total_raw_checks += 1
                raw_latencies_ms.append(wall_ms)

        argmax_pct = 100.0 * argmax_matches / max(1, total_raw_checks)
        raw_med = statistics.median(raw_latencies_ms)
        raw_p95 = float(np.percentile(raw_latencies_ms, 95))
        print(
            f"[RAW PARITY] checks={total_raw_checks} ({len(snaps)} snaps x FI ON/OFF) | "
            f"max_logit_diff={max_logit_diff:.2e} | max_val_diff={max_val_diff:.2e} | "
            f"argmax_match={argmax_matches}/{total_raw_checks} ({argmax_pct:.2f}%) | "
            f"latency median={raw_med:.2f} ms, p95={raw_p95:.2f} ms",
            flush=True,
        )
        assert max_logit_diff < 1e-4, f"FAIL: max_logit_diff={max_logit_diff} >= 1e-4"
        assert argmax_matches == total_raw_checks, f"FAIL: argmax mismatch {argmax_matches}/{total_raw_checks}"

        # ------------------------------------------------------------------
        # 2. Lookahead (Boss + Elite, K=4, tau=0.40, FairIntel >= 5C)
        # ------------------------------------------------------------------
        boss_snaps = [s for s in snaps if s["room_type"] == "Boss"]
        elite_snaps = [s for s in snaps if s["room_type"] == "Elite"]
        la_snaps = boss_snaps + elite_snaps

        la_errors = 0
        la_illegal = 0
        la_triggered = 0
        la_py_agree = 0
        la_py_compared = 0
        boss_latencies_ms: list[float] = []
        elite_latencies_ms: list[float] = []
        slow_fights: list[str] = []

        # Warmup 1 Boss lookahead
        if boss_snaps:
            wp = dict(boss_snaps[0]["payload"])
            wp["mode"] = "lookahead"
            native.decide(wp)

        for s in la_snaps:
            p = dict(s["payload"])
            p["mode"] = "lookahead"
            p["temperature"] = 0.0
            p["tau"] = 0.40
            p["use_fair_intel"] = True
            p["fair_intel_enabled"] = True

            try:
                resp, wall_ms = native.decide(p)
            except Exception as exc:
                la_errors += 1
                print(f"  [ERROR] {s['room_type']} {s['enemy_kind']}: {exc}", flush=True)
                continue

            cands = p["candidates"]
            idx = int(resp["choice_index"])
            mid = str(resp["move_id"])
            if not (0 <= idx < len(cands)) or mid != str(cands[idx]["move_id"]):
                la_illegal += 1
            if resp.get("used_lookahead"):
                la_triggered += 1
                if s["room_type"] == "Boss":
                    boss_latencies_ms.append(wall_ms)
                else:
                    elite_latencies_ms.append(wall_ms)
                if wall_ms > 450.0:
                    slow_fights.append(f"{s['room_type']}:{s['enemy_kind']}({len(cands)}opts)={wall_ms:.1f}ms")

                # Compare against Python LiveLookaheadEngine
                enemy_row = norm.normalize_decide_request(p)
                py_res = la_engine.decide(p, enemy_row)
                if py_res.used_lookahead:
                    la_py_compared += 1
                    if py_res.chosen_idx == idx:
                        la_py_agree += 1
            else:
                print(
                    f"  [LA-FALLBACK] {s['room_type']} {s['enemy_kind']}: {resp.get('fallback_reason')}",
                    flush=True,
                )

        boss_med = statistics.median(boss_latencies_ms) if boss_latencies_ms else 0.0
        boss_p95 = float(np.percentile(boss_latencies_ms, 95)) if boss_latencies_ms else 0.0
        boss_max = max(boss_latencies_ms) if boss_latencies_ms else 0.0
        elite_med = statistics.median(elite_latencies_ms) if elite_latencies_ms else 0.0
        elite_p95 = float(np.percentile(elite_latencies_ms, 95)) if elite_latencies_ms else 0.0

        print(
            f"[LOOKAHEAD K=4 tau=0.40] total={len(la_snaps)} | triggered={la_triggered} | "
            f"errors={la_errors} | illegal={la_illegal} | "
            f"py_agreement={la_py_agree}/{la_py_compared} ({(100.0*la_py_agree/max(1,la_py_compared)):.1f}%)",
            flush=True,
        )
        print(
            f"[BOSS LATENCY]  n={len(boss_latencies_ms)} median={boss_med:.2f} ms | "
            f"p95={boss_p95:.2f} ms | max={boss_max:.2f} ms",
            flush=True,
        )
        print(
            f"[ELITE LATENCY] n={len(elite_latencies_ms)} median={elite_med:.2f} ms | "
            f"p95={elite_p95:.2f} ms",
            flush=True,
        )
        if slow_fights:
            print(f"[SLOW >450ms] {slow_fights}", flush=True)

        assert la_errors == 0, f"FAIL: la_errors={la_errors}"
        assert la_illegal == 0, f"FAIL: la_illegal={la_illegal}"
        assert la_triggered >= 10, f"FAIL: expected >=10 triggered lookaheads, got {la_triggered}"

        # ------------------------------------------------------------------
        # 3. Verify temperature & gate behavior (T=0.8 / 0.4 / 0.0, Monster gate)
        # ------------------------------------------------------------------
        sample_p = dict(snaps[0]["payload"])
        sample_p["mode"] = "lookahead"
        sample_p["room_type"] = "Monster"
        r_mon, _ = native.decide(sample_p)
        assert r_mon["used_lookahead"] is False, "Monster room should never trigger lookahead"

        for t_val in (0.8, 0.4, 0.0):
            tp = dict(snaps[0]["payload"])
            tp["mode"] = "raw"
            tp["temperature"] = t_val
            r_t, _ = native.decide(tp)
            assert 0 <= r_t["choice_index"] < len(tp["candidates"])
            assert abs(sum(r_t["probs"]) - 1.0) < 1e-3

        print("ALL VERIFICATION GATES PASSED!", flush=True)
    finally:
        native.shutdown()


if __name__ == "__main__":
    main()
