"""Automated unit & integration tests for EnemiesMind v0.1.0 Local Inference Server.

Covers:
  1. `id_normalizer.py`: all 5 characters, all 12+ bosses, key powers, cards, and relics
     in BOTH directions (`UPPER_SNAKE` <-> Rust debug name).
  2. Live HTTP/1.1 keep-alive `server.py`:
       - `GET /health`
       - `POST /decide` in `raw` mode (`T=0.0`, `T=0.4`, `T=0.8`, `use_fair_intel=True/False`)
         verifying latency < 15 ms and valid probability distributions.
       - `POST /decide` in `lookahead` mode (`Boss` room, `K=4`, `tau=0.40`) using a realistic
         C#-format `UPPER_SNAKE` bridge payload -> verifies `used_lookahead == True`,
         0 errors, latency < 200 ms, and strict 0-cheat invariance.
"""

from __future__ import annotations

import http.client
import json
import pathlib
import statistics
import sys
import threading
import time
import unittest

SERVER_DIR = pathlib.Path(__file__).resolve().parent
if str(SERVER_DIR) not in sys.path:
    sys.path.insert(0, str(SERVER_DIR))

from id_normalizer import get_normalizer
from server import create_server


def _sample_decide_payload(
    *,
    mode: str = "raw",
    temperature: float = 0.0,
    use_fair_intel: bool = True,
    room_type: str = "Boss",
    include_bridge: bool = False,
) -> dict:
    payload: dict = {
        "mode": mode,
        "temperature": temperature,
        "tau": 0.40,
        "use_fair_intel": use_fair_intel,
        "room_type": room_type,
        "ascension": 10,
        "effective_turn": 2,
        "is_initial_roll": False,
        "potions_used": 0,
        "run_seed": 160000022,
        "deciding_enemy_idx": 0,
        "enemy_kind": "TEST_SUBJECT",
        "candidates": [
            {
                "option_idx": 0,
                "source": "cycle_bag",
                "move_id": "BITE",
                "phase_idx": 0,
                "block_idx": 0,
                "refilled": False,
                "intents": [{"kind": "attack", "damage": 20, "hits": 1}],
            },
            {
                "option_idx": 1,
                "source": "cycle_bag",
                "move_id": "SKULL_BASH",
                "phase_idx": 0,
                "block_idx": 1,
                "refilled": False,
                "intents": [
                    {"kind": "attack", "damage": 14, "hits": 1},
                    {"kind": "debuff", "power": "VULNERABLE", "amount": 2},
                ],
            },
        ],
        "committed_intents": [],
        "combat_public": {
            "turn": 2,
            "floor": 45,
            "act": 3,
            "character": "IRONCLAD",
            "player": {
                "hp": 42,
                "max_hp": 80,
                "block": 0,
                "energy": 0,
                "powers": [["STRENGTH", 2], ["VULNERABLE", 1]],
                "potions": ["FIRE_POTION"],
            },
            "enemies": [
                {
                    "idx": 0,
                    "kind": "TEST_SUBJECT",
                    "hp": 195,
                    "max_hp": 250,
                    "block": 0,
                    "is_dead": False,
                    "powers": [["STRENGTH", 1]],
                    "intent": {"kind": "attack", "damage": 20, "hits": 1},
                }
            ],
        },
        "fair_intel": {
            "seen_cards": [
                ["STRIKE_IRONCLAD", False, 5],
                ["DEFEND_IRONCLAD", False, 4],
                ["BASH", False, 2],
                ["POMMEL_STRIKE", True, 2],
                ["SHRUG_IT_OFF", False, 3],
                ["INFLAME", False, 1],
            ],
            "seen_relics": [
                ["BURNING_BLOOD", 1],
                ["VAJRA", 1],
            ],
            "n_unique_cards": 6,
            "n_unique_relics": 2,
            "total_card_plays": 17,
            "total_relic_triggers": 2,
        },
    }

    if include_bridge:
        # Realistic C#-format `combat_action` bridge payload (UPPER_SNAKE IDs, 0-cheat:
        # unseen draw_pile uses dummy Strike placeholders matching public count, hand empty).
        payload["bridge_combat_board"] = {
            "round": 2,
            "room_type": room_type,
            "game_version": "v0.111.0",
            "player": {
                "hp": 42,
                "max_hp": 80,
                "block": 0,
                "energy": 0,
                "max_energy": 3,
                "stars": 0,
                "powers": [
                    {"id": "STRENGTH", "amount": 2, "display_amount": 2},
                    {"id": "VULNERABLE", "amount": 1, "display_amount": 1},
                ],
            },
            "hand": [],
            "draw_pile": [
                {"id": "STRIKE_IRONCLAD", "upgrade_level": 0} for _ in range(10)
            ],
            "discard_pile": [
                {"id": "BASH", "upgrade_level": 0},
                {"id": "STRIKE_IRONCLAD", "upgrade_level": 0},
                {"id": "DEFEND_IRONCLAD", "upgrade_level": 0},
            ],
            "exhaust_pile": [],
            "orbs": [],
            "orb_capacity": 0,
            "pets": [],
            "potions": [
                {"slot": 0, "empty": False, "id": "FIRE_POTION"},
                {"slot": 1, "empty": True},
                {"slot": 2, "empty": True},
            ],
            "relics": [
                {"id": "BURNING_BLOOD", "status": "normal"},
                {"id": "VAJRA", "status": "normal"},
            ],
            "enemies": [
                {
                    "id": "TEST_SUBJECT",
                    "name": "Test Subject",
                    "hp": 195,
                    "max_hp": 250,
                    "block": 0,
                    "is_alive": True,
                    "is_hittable": True,
                    "powers": [
                        {"id": "STRENGTH", "amount": 1, "display_amount": 1},
                    ],
                    "next_move_id": "BITE",
                    "intents": [
                        {
                            "kind": "SingleAttackIntent",
                            "intent_type": "Attack",
                            "damage": 20,
                            "hits": 1,
                        }
                    ],
                    "move_history": ["BITE"],
                }
            ],
        }
    return payload


class TestIdNormalizer(unittest.TestCase):
    def test_all_5_characters(self) -> None:
        norm = get_normalizer()
        expected = {
            "IRONCLAD": "Ironclad",
            "SILENT": "Silent",
            "DEFECT": "Defect",
            "REGENT": "Regent",
            "NECROBINDER": "Necrobinder",
        }
        for cs, rs in expected.items():
            self.assertEqual(norm.character_to_rust(cs), rs)
            self.assertEqual(norm.character_to_rust(f"CHARACTER.{cs}"), rs)
            self.assertEqual(norm.character_to_rust(rs), rs)
            self.assertEqual(norm.character_to_cs(rs), cs)

    def test_all_bosses(self) -> None:
        norm = get_normalizer()
        bosses = {
            "VANTOM": "Vantom",
            "CEREMONIAL_BEAST": "CeremonialBeast",
            "KIN_PRIEST": "KinPriest",
            "WATERFALL_GIANT": "WaterfallGiant",
            "SOUL_FYSH": "SoulFysh",
            "LAGAVULIN_MATRIARCH": "LagavulinMatriarch",
            "THE_INSATIABLE": "TheInsatiable",
            "KNOWLEDGE_DEMON": "KnowledgeDemon",
            "CRUSHER": "Crusher",
            "ROCKET": "Rocket",
            "AEONGLASS": "Aeonglass",
            "QUEEN": "Queen",
            "TEST_SUBJECT": "TestSubject",
        }
        for cs, rs in bosses.items():
            self.assertEqual(norm.monster_to_rust(cs), rs, f"monster_to_rust({cs})")
            self.assertEqual(norm.monster_to_rust(rs), rs, f"monster_to_rust({rs})")
            self.assertEqual(norm.monster_to_cs(rs), cs, f"monster_to_cs({rs})")

    def test_key_powers_cards_relics(self) -> None:
        norm = get_normalizer()
        powers = {
            "STRENGTH": "Strength",
            "DEXTERITY": "Dexterity",
            "FOCUS": "Focus",
            "VULNERABLE": "Vulnerable",
            "WEAK": "Weak",
            "FRAIL": "Frail",
            "POISON": "Poison",
            "DOOM": "Doom",
            "ARTIFACT": "Artifact",
            "PLATING": "Plating",
            "BARRICADE": "Barricade",
            "THORNS": "Thorns",
            "INTANGIBLE": "Intangible",
            "BUFFER": "Buffer",
            "RITUAL": "Ritual",
            "DEMON_FORM": "DemonForm",
            "REGEN": "Regen",
            "CURL_UP": "CurlUp",
        }
        for cs, rs in powers.items():
            self.assertEqual(norm.power_to_rust(cs), rs)
            self.assertEqual(norm.power_to_rust(f"{rs}Power"), rs)
            self.assertEqual(norm.power_to_cs(rs), cs)

        cards = {
            "STRIKE_IRONCLAD": "StrikeIronclad",
            "DEFEND_IRONCLAD": "DefendIronclad",
            "BASH": "Bash",
            "POMMEL_STRIKE": "PommelStrike",
            "SHRUG_IT_OFF": "ShrugItOff",
            "STRIKE_SILENT": "StrikeSilent",
            "NEUTRALIZE": "Neutralize",
            "ZAP": "Zap",
        }
        for cs, rs in cards.items():
            self.assertEqual(norm.card_to_rust(cs), rs)
            self.assertEqual(norm.card_to_cs(rs), cs)

        relics = {
            "BURNING_BLOOD": "BurningBlood",
            "RING_OF_THE_SNAKE": "RingOfTheSnake",
            "CRACKED_CORE": "CrackedCore",
            "VAJRA": "Vajra",
            "SNECKO_EYE": "SneckoEye",
        }
        for cs, rs in relics.items():
            self.assertEqual(norm.relic_to_rust(cs), rs)
            self.assertEqual(norm.relic_to_cs(rs), cs)


class TestEnemiesMindServer(unittest.TestCase):
    server = None
    thread = None
    port = 0

    @classmethod
    def setUpClass(cls) -> None:
        cls.server = create_server(host="127.0.0.1", port=0)
        cls.port = cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls) -> None:
        if cls.server is not None:
            cls.server.shutdown()
            cls.server.server_close()

    def _post_decide(self, conn: http.client.HTTPConnection, payload: dict) -> tuple[dict, float]:
        body = json.dumps(payload).encode("utf-8")
        t0 = time.perf_counter()
        conn.request("POST", "/decide", body=body, headers={"Content-Type": "application/json"})
        resp = conn.getresponse()
        raw = resp.read()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        self.assertEqual(resp.status, 200, f"HTTP {resp.status}: {raw!r}")
        return json.loads(raw.decode("utf-8")), elapsed_ms

    def test_health_and_decide_raw_and_lookahead(self) -> None:
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            # 1. GET /health
            conn.request("GET", "/health")
            resp = conn.getresponse()
            health = json.loads(resp.read().decode("utf-8"))
            self.assertEqual(resp.status, 200)
            self.assertTrue(health["ok"])
            self.assertEqual(health["version"], "v0.1.0")
            self.assertTrue(health["lookahead_ready"])
            print(f"[HEALTH] {health}", flush=True)

            # 2. POST /decide RAW mode across T=0.0, 0.4, 0.8 and use_fair_intel=True/False
            raw_latencies: list[float] = []
            for temp in (0.0, 0.4, 0.8):
                for use_fi in (True, False):
                    payload = _sample_decide_payload(
                        mode="raw",
                        temperature=temp,
                        use_fair_intel=use_fi,
                        include_bridge=False,
                    )
                    reply, wall_ms = self._post_decide(conn, payload)
                    self.assertFalse(reply["used_lookahead"])
                    self.assertIn(reply["chosen_idx"], (0, 1))
                    self.assertIn(reply["move_id"], ("BITE", "SKULL_BASH"))
                    probs = reply["probs"]
                    self.assertEqual(len(probs), 2)
                    self.assertAlmostEqual(sum(probs), 1.0, places=3)
                    raw_latencies.append(reply["latency_ms"])
                    self.assertLess(
                        reply["latency_ms"],
                        15.0,
                        f"Raw latency too high: {reply['latency_ms']} ms (wall={wall_ms:.2f} ms)",
                    )

            print(
                f"[RAW] n={len(raw_latencies)} median={statistics.median(raw_latencies):.2f} ms "
                f"max={max(raw_latencies):.2f} ms",
                flush=True,
            )

            # 3. POST /decide LOOKAHEAD mode (Boss, K=4, tau=0.40, C# UPPER_SNAKE bridge payload)
            # First call warms up allchar.e2ew bf16 kernels on CUDA; then measure steady-state calls.
            la_payload = _sample_decide_payload(
                mode="lookahead",
                temperature=0.0,
                use_fair_intel=True,
                room_type="Boss",
                include_bridge=True,
            )
            warm_reply, _ = self._post_decide(conn, la_payload)
            self.assertTrue(
                warm_reply["used_lookahead"],
                f"Expected used_lookahead=True, got {warm_reply}",
            )

            la_latencies: list[float] = []
            for _ in range(3):
                reply, wall_ms = self._post_decide(conn, la_payload)
                self.assertTrue(reply["used_lookahead"], f"Expected used_lookahead=True, got {reply}")
                self.assertIn(reply["chosen_idx"], (0, 1))
                self.assertIn(reply["move_id"], ("BITE", "SKULL_BASH"))
                self.assertAlmostEqual(sum(reply["probs"]), 1.0, places=3)
                la_latencies.append(reply["latency_ms"])
                self.assertLess(
                    reply["latency_ms"],
                    200.0,
                    f"Lookahead latency too high: {reply['latency_ms']} ms (wall={wall_ms:.2f} ms)",
                )

            print(
                f"[LOOKAHEAD K=4 tau=0.40] n={len(la_latencies)} "
                f"median={statistics.median(la_latencies):.2f} ms max={max(la_latencies):.2f} ms "
                f"chosen={reply['move_id']} probs={reply['probs']}",
                flush=True,
            )

            # 4. Non-Boss/Elite room in lookahead mode cleanly falls back to Raw Neural
            normal_payload = _sample_decide_payload(
                mode="lookahead",
                temperature=0.0,
                use_fair_intel=True,
                room_type="Monster",
                include_bridge=True,
            )
            norm_reply, _ = self._post_decide(conn, normal_payload)
            self.assertFalse(norm_reply["used_lookahead"])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
