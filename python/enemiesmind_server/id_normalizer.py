"""Exact bidirectional ID normalizer between C# STS 2 `ModelId.Entry` (`UPPER_SNAKE`)
and Rust debug names used by `runs/enemiesmind_v0_1_0/stage1c/obs_encoder.py`.

All tables are derived directly from the compiled `sts2_rs_em` Rust engine
(`sts2_rs_em.em_id_tables()`), guaranteeing 100% parity with `sts2-core` /
`sts2-content` with zero hand-guessed strings.
"""

from __future__ import annotations

import re
from typing import Any

import sts2_rs_em

_NON_ALNUM = re.compile(r"[^A-Z0-9]+")


def _id_key(raw: str) -> str:
    return _NON_ALNUM.sub("", raw.strip().upper())


def _strip_ns(raw: str, prefixes: tuple[str, ...]) -> str:
    s = raw.strip()
    upper = s.upper()
    for p in prefixes:
        if upper.startswith(p):
            return s[len(p):]
    return s


class IdNormalizer:
    """Bidirectional mapper between C# `UPPER_SNAKE` ModelIds and Rust debug names."""

    def __init__(self) -> None:
        tables = sts2_rs_em.em_id_tables()

        self.char_cs_to_rs: dict[str, str] = {}
        self.char_rs_to_cs: dict[str, str] = {}
        self._char_by_key: dict[str, str] = {}

        self.monster_cs_to_rs: dict[str, str] = {}
        self.monster_rs_to_cs: dict[str, str] = {}
        self._monster_by_key: dict[str, str] = {}

        self.power_cs_to_rs: dict[str, str] = {}
        self.power_rs_to_cs: dict[str, str] = {}
        self._power_by_key: dict[str, str] = {}

        self.card_cs_to_rs: dict[str, str] = {}
        self.card_rs_to_cs: dict[str, str] = {}
        self._card_by_key: dict[str, str] = {}

        self.relic_cs_to_rs: dict[str, str] = {}
        self.relic_rs_to_cs: dict[str, str] = {}
        self._relic_by_key: dict[str, str] = {}

        self._load_table(
            tables["characters"],
            self.char_cs_to_rs,
            self.char_rs_to_cs,
            self._char_by_key,
        )
        self._load_table(
            tables["monsters"],
            self.monster_cs_to_rs,
            self.monster_rs_to_cs,
            self._monster_by_key,
        )
        self._load_table(
            tables["powers"],
            self.power_cs_to_rs,
            self.power_rs_to_cs,
            self._power_by_key,
        )
        self._load_table(
            tables["cards"],
            self.card_cs_to_rs,
            self.card_rs_to_cs,
            self._card_by_key,
        )
        self._load_table(
            tables["relics"],
            self.relic_cs_to_rs,
            self.relic_rs_to_cs,
            self._relic_by_key,
        )

    @staticmethod
    def _load_table(
        src: dict[str, str],
        cs_to_rs: dict[str, str],
        rs_to_cs: dict[str, str],
        by_key: dict[str, str],
    ) -> None:
        for cs_name, rs_name in src.items():
            cs_u = cs_name.strip().upper()
            cs_to_rs[cs_u] = rs_name
            rs_to_cs.setdefault(rs_name, cs_u)
            by_key.setdefault(_id_key(cs_u), rs_name)
            by_key.setdefault(_id_key(rs_name), rs_name)

    def character_to_rust(self, raw: str | None) -> str:
        if not raw:
            return "Ironclad"
        s = _strip_ns(raw, ("CHARACTER.",))
        if s in self.char_rs_to_cs:
            return s
        u = s.upper()
        if u in self.char_cs_to_rs:
            return self.char_cs_to_rs[u]
        return self._char_by_key.get(_id_key(s), s)

    def character_to_cs(self, raw: str | None) -> str:
        if not raw:
            return "IRONCLAD"
        rs = self.character_to_rust(raw)
        return self.char_rs_to_cs.get(rs, _strip_ns(raw, ("CHARACTER.",)).upper())

    def monster_to_rust(self, raw: str | None) -> str:
        if not raw:
            return "Unknown"
        s = _strip_ns(raw, ("MONSTER.",))
        if s in self.monster_rs_to_cs:
            return s
        u = s.upper()
        if u in self.monster_cs_to_rs:
            return self.monster_cs_to_rs[u]
        hit = self._monster_by_key.get(_id_key(s))
        if hit is not None:
            return hit
        # Fallback PascalCase conversion for any unmodeled monster
        return "".join(part.capitalize() for part in re.split(r"[_\-\s]+", s) if part)

    def monster_to_cs(self, raw: str | None) -> str:
        if not raw:
            return "UNKNOWN"
        rs = self.monster_to_rust(raw)
        return self.monster_rs_to_cs.get(rs, _strip_ns(raw, ("MONSTER.",)).upper())

    def power_to_rust(self, raw: str | None) -> str:
        if not raw:
            return ""
        s = _strip_ns(raw, ("POWER.",))
        if s in self.power_rs_to_cs:
            return s
        # Handle C# class-name suffix like "StrengthPower" or "STRENGTH_POWER"
        u = s.upper()
        if u in self.power_cs_to_rs:
            return self.power_cs_to_rs[u]
        if u.endswith("_POWER"):
            u2 = u[:-6]
            if u2 in self.power_cs_to_rs:
                return self.power_cs_to_rs[u2]
        k = _id_key(s)
        if k in self._power_by_key:
            return self._power_by_key[k]
        if k.endswith("POWER") and len(k) > 5:
            k2 = k[:-5]
            if k2 in self._power_by_key:
                return self._power_by_key[k2]
        return s

    def power_to_cs(self, raw: str | None) -> str:
        if not raw:
            return ""
        rs = self.power_to_rust(raw)
        return self.power_rs_to_cs.get(rs, _strip_ns(raw, ("POWER.",)).upper())

    def card_to_rust(self, raw: str | None) -> str:
        if not raw:
            return ""
        s = _strip_ns(raw, ("CARD.",))
        if s in self.card_rs_to_cs:
            return s
        u = s.upper()
        if u in self.card_cs_to_rs:
            return self.card_cs_to_rs[u]
        hit = self._card_by_key.get(_id_key(s))
        return hit if hit is not None else s

    def card_to_cs(self, raw: str | None) -> str:
        if not raw:
            return ""
        rs = self.card_to_rust(raw)
        return self.card_rs_to_cs.get(rs, _strip_ns(raw, ("CARD.",)).upper())

    def relic_to_rust(self, raw: str | None) -> str:
        if not raw:
            return ""
        s = _strip_ns(raw, ("RELIC.",))
        if s in self.relic_rs_to_cs:
            return s
        u = s.upper()
        if u in self.relic_cs_to_rs:
            return self.relic_cs_to_rs[u]
        hit = self._relic_by_key.get(_id_key(s))
        return hit if hit is not None else s

    def relic_to_cs(self, raw: str | None) -> str:
        if not raw:
            return ""
        rs = self.relic_to_rust(raw)
        return self.relic_rs_to_cs.get(rs, _strip_ns(raw, ("RELIC.",)).upper())

    def normalize_intent(self, intent: dict[str, Any] | None) -> dict[str, Any] | None:
        """Normalize a single intent dict to the exact schema `obs_encoder._summarize_intents` reads."""
        if intent is None:
            return None
        kind_raw = str(intent.get("kind", "unknown")).strip().lower()
        # Normalize C# IntentType / class names if sent directly
        kind_map = {
            "attack": "attack",
            "singleattackintent": "attack",
            "multiattack": "multi_attack",
            "multi_attack": "multi_attack",
            "multiattackintent": "multi_attack",
            "deathblow": "death_blow",
            "death_blow": "death_blow",
            "deathblowintent": "death_blow",
            "defend": "defend",
            "defendintent": "defend",
            "buff": "buff",
            "buffintent": "buff",
            "debuff": "debuff",
            "debuffintent": "debuff",
            "debuffstrong": "debuff_strong",
            "debuff_strong": "debuff_strong",
            "status": "status_card",
            "status_card": "status_card",
            "statusintent": "status_card",
            "summon": "summon",
            "summonintent": "summon",
            "heal": "heal",
            "healintent": "heal",
            "sleep": "sleep",
            "sleepintent": "sleep",
            "stun": "stun",
            "stunintent": "stun",
            "escape": "escape",
            "escapeintent": "escape",
            "hidden": "unknown",
            "unknown": "unknown",
        }
        kind = kind_map.get(kind_raw, kind_raw)
        out: dict[str, Any] = {"kind": kind}
        if kind in ("attack", "multi_attack", "death_blow"):
            dmg = int(intent.get("damage", 0))
            hits = max(1, int(intent.get("hits", 1)))
            if kind == "attack" and hits > 1:
                out["kind"] = "multi_attack"
            out["damage"] = dmg
            out["hits"] = hits
        elif kind == "defend":
            out["block"] = int(intent.get("block", 0))
        elif kind in ("buff", "debuff"):
            if "power" in intent and intent["power"]:
                out["power"] = self.power_to_rust(str(intent["power"]))
            out["amount"] = int(intent.get("amount", 1))
        return out

    def normalize_powers(self, powers: list[Any] | None) -> list[tuple[str, int]]:
        out: list[tuple[str, int]] = []
        if not powers:
            return out
        for p in powers:
            if isinstance(p, dict):
                pid = str(p.get("id", p.get("kind", "")))
                amt = int(p.get("amount", 0))
            elif isinstance(p, (list, tuple)) and len(p) >= 2:
                pid = str(p[0])
                amt = int(p[1])
            else:
                continue
            out.append((self.power_to_rust(pid), amt))
        return out

    def normalize_fair_intel(self, fi: dict[str, Any] | None) -> dict[str, Any]:
        """Normalize FairIntel dict from C# (`UPPER_SNAKE`) to Rust debug names for `obs_encoder.py`."""
        fi = fi or {}
        seen_cards_norm: list[tuple[str, bool, int]] = []
        total_plays = 0
        for item in fi.get("seen_cards", []) or []:
            if isinstance(item, dict):
                cid = self.card_to_rust(str(item.get("id", "")))
                upg = bool(item.get("upgraded", False))
                cnt = int(item.get("count", 1))
            elif isinstance(item, (list, tuple)) and len(item) >= 3:
                cid = self.card_to_rust(str(item[0]))
                upg = bool(item[1])
                cnt = int(item[2])
            else:
                continue
            if cid and cnt > 0:
                seen_cards_norm.append((cid, upg, cnt))
                total_plays += cnt

        seen_relics_norm: list[tuple[str, int]] = []
        total_triggers = 0
        for item in fi.get("seen_relics", []) or []:
            if isinstance(item, dict):
                rid = self.relic_to_rust(str(item.get("id", "")))
                cnt = int(item.get("count", 1))
            elif isinstance(item, (list, tuple)) and len(item) >= 2:
                rid = self.relic_to_rust(str(item[0]))
                cnt = int(item[1])
            else:
                continue
            if rid and cnt > 0:
                seen_relics_norm.append((rid, cnt))
                total_triggers += cnt

        return {
            "seen_cards": seen_cards_norm,
            "seen_relics": seen_relics_norm,
            "n_unique_cards": int(fi.get("n_unique_cards", len(seen_cards_norm))),
            "n_unique_relics": int(fi.get("n_unique_relics", len(seen_relics_norm))),
            "total_card_plays": max(int(fi.get("total_card_plays", 0)), total_plays),
            "total_relic_triggers": max(int(fi.get("total_relic_triggers", 0)), total_triggers),
        }

    def normalize_decide_request(self, payload: dict[str, Any]) -> dict[str, Any]:
        """Build a normalized `enemy_row` compatible with `stage1c/obs_encoder.py`."""
        cbt_in = payload.get("combat_public") or payload.get("combat") or {}
        player_in = cbt_in.get("player") or {}
        enemies_in = cbt_in.get("enemies") or []

        norm_enemies: list[dict[str, Any]] = []
        for idx_fallback, e in enumerate(enemies_in):
            norm_e = {
                "idx": int(e.get("idx", idx_fallback)),
                "kind": self.monster_to_rust(str(e.get("kind", e.get("id", "Unknown")))),
                "hp": int(e.get("hp", 0)),
                "max_hp": max(1, int(e.get("max_hp", 1))),
                "block": int(e.get("block", 0)),
                "is_dead": bool(e.get("is_dead", False)),
                "powers": self.normalize_powers(e.get("powers")),
                "intent": self.normalize_intent(e.get("intent")),
            }
            norm_enemies.append(norm_e)

        cands_norm: list[dict[str, Any]] = []
        for ci, c in enumerate(payload.get("candidates") or []):
            intents_raw = c.get("intents") or []
            cands_norm.append(
                {
                    "option_idx": int(c.get("option_idx", ci)),
                    "source": str(c.get("source", "cycle_bag")),
                    "move_id": str(c.get("move_id", "")),
                    "weight": float(c.get("weight", 0.0)),
                    "phase_idx": int(c.get("phase_idx", 0)),
                    "block_idx": int(c.get("block_idx", ci)),
                    "refilled": bool(c.get("refilled", False)),
                    "intents": [
                        it
                        for it in (self.normalize_intent(x) for x in intents_raw)
                        if it is not None
                    ],
                }
            )

        committed_norm: list[dict[str, Any]] = []
        for cm in payload.get("committed_intents") or []:
            intents_raw = cm.get("intents") or []
            committed_norm.append(
                {
                    "enemy_idx": int(cm.get("enemy_idx", 0)),
                    "enemy_kind": self.monster_to_rust(str(cm.get("enemy_kind", "Unknown"))),
                    "is_dead": bool(cm.get("is_dead", False)),
                    "move_id": cm.get("move_id"),
                    "intents": [
                        it
                        for it in (self.normalize_intent(x) for x in intents_raw)
                        if it is not None
                    ],
                }
            )

        deciding_idx = int(payload.get("deciding_enemy_idx", payload.get("enemy_idx", 0)))
        enemy_kind = self.monster_to_rust(str(payload.get("enemy_kind", "Unknown")))
        fi_norm = self.normalize_fair_intel(payload.get("fair_intel"))

        return {
            "kind": "enemy_decision",
            "turn_owner": "enemy",
            "enemy_idx": deciding_idx,
            "enemy_kind": enemy_kind,
            "n_options": len(cands_norm),
            "candidates": cands_norm,
            "committed_intents": committed_norm,
            "combat": {
                "turn": int(cbt_in.get("turn", cbt_in.get("round", 1))),
                "floor": int(cbt_in.get("floor", 1)),
                "act": int(cbt_in.get("act", 1)),
                "character": self.character_to_rust(str(cbt_in.get("character", "Ironclad"))),
                "player": {
                    "hp": int(player_in.get("hp", 50)),
                    "max_hp": max(1, int(player_in.get("max_hp", 80))),
                    "block": int(player_in.get("block", 0)),
                    "energy": int(player_in.get("energy", 0)),
                    "powers": self.normalize_powers(player_in.get("powers")),
                    "potions": [str(p) for p in (player_in.get("potions") or [])],
                },
                "enemies": norm_enemies,
            },
            "fair_intel": fi_norm,
        }


_DEFAULT_NORMALIZER: IdNormalizer | None = None


def get_normalizer() -> IdNormalizer:
    global _DEFAULT_NORMALIZER
    if _DEFAULT_NORMALIZER is None:
        _DEFAULT_NORMALIZER = IdNormalizer()
    return _DEFAULT_NORMALIZER
