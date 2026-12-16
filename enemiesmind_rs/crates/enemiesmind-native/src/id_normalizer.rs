//! Exact bidirectional ID normalizer between C# STS 2 `ModelId.Entry` (`UPPER_SNAKE`)
//! and Rust debug names used by `EnemiesMindNet`'s `obs_encoder`.
//!
//! All tables are compiled directly from `sts2-core` (`GameVersion::V0_111_0`),
//! matching `python/enemiesmind_server/id_normalizer.py` with zero guesswork.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sts2_core::cards::{CardId, CardType};
use sts2_core::potions::CharacterId;
use sts2_core::powers::PowerKind;
use sts2_core::{GameVersion, MonsterKind, RelicId};

#[derive(Debug, Clone)]
pub struct IntentInfo {
    pub kind: String,
    pub damage: i32,
    pub hits: i32,
    pub block: i32,
    pub amount: i32,
}

#[derive(Debug, Clone)]
pub struct EnemyPublicInfo {
    pub idx: i32,
    pub kind: String,
    pub hp: i32,
    pub max_hp: i32,
    pub block: i32,
    pub is_dead: bool,
    pub powers: Vec<(String, i32)>,
    pub intent: Option<IntentInfo>,
}

#[derive(Debug, Clone)]
pub struct CandidateInfo {
    pub option_idx: usize,
    pub source: String,
    pub move_id: String,
    pub weight: f64,
    pub phase_idx: i32,
    pub block_idx: i32,
    pub refilled: bool,
    pub intents: Vec<IntentInfo>,
}

#[derive(Debug, Clone)]
pub struct CommittedIntentInfo {
    pub enemy_idx: i32,
    pub intents: Vec<IntentInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct FairIntelRow {
    pub seen_cards: Vec<(String, bool, u32)>,
    pub seen_enchanted_cards: HashSet<(String, bool)>,
    pub seen_relics: Vec<(String, u32)>,
    pub n_unique_cards: usize,
    pub n_unique_relics: usize,
    pub total_card_plays: u32,
    pub total_relic_triggers: u32,
}

#[derive(Debug, Clone)]
pub struct PlayerPublicInfo {
    pub hp: i32,
    pub max_hp: i32,
    pub block: i32,
    pub energy: i32,
    pub powers: Vec<(String, i32)>,
    pub n_potions: usize,
}

#[derive(Debug, Clone)]
pub struct EnemyObsRow {
    pub enemy_idx: i32,
    pub enemy_kind: String,
    pub turn: i32,
    pub floor: i32,
    pub act: i32,
    pub character: String,
    pub player: PlayerPublicInfo,
    pub enemies: Vec<EnemyPublicInfo>,
    pub candidates: Vec<CandidateInfo>,
    pub committed_intents: Vec<CommittedIntentInfo>,
    pub fair_intel: FairIntelRow,
}

fn pascal_to_upper_snake(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 6);
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0 && ch.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_is_lower)
            {
                out.push('_');
            }
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

fn id_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn strip_ns<'a>(raw: &'a str, prefixes: &[&str]) -> &'a str {
    let s = raw.trim();
    let upper = s.to_ascii_uppercase();
    for p in prefixes {
        if upper.starts_with(p) {
            return &s[p.len()..];
        }
    }
    s
}

#[derive(Debug, Default)]
struct IdTable {
    cs_to_rs: HashMap<String, String>,
    rs_to_cs: HashMap<String, String>,
    by_key: HashMap<String, String>,
}

impl IdTable {
    fn insert(&mut self, cs_name: &str, rs_name: &str) {
        let cs_u = cs_name.trim().to_ascii_uppercase();
        let rs_s = rs_name.to_owned();
        self.cs_to_rs.insert(cs_u.clone(), rs_s.clone());
        self.rs_to_cs.entry(rs_s.clone()).or_insert_with(|| cs_u.clone());
        self.by_key.entry(id_key(&cs_u)).or_insert_with(|| rs_s.clone());
        self.by_key.entry(id_key(&rs_s)).or_insert(rs_s);
    }

    fn insert_alias_if_absent(&mut self, cs_name: &str, rs_name: &str) {
        let cs_u = cs_name.trim().to_ascii_uppercase();
        let rs_s = rs_name.to_owned();
        self.cs_to_rs.entry(cs_u.clone()).or_insert_with(|| rs_s.clone());
        self.by_key.entry(id_key(&cs_u)).or_insert(rs_s);
    }
}

#[derive(Debug)]
pub struct IdNormalizer {
    chars: IdTable,
    monsters: IdTable,
    powers: IdTable,
    cards: IdTable,
    relics: IdTable,
    /// Public card metadata `(card_type_tag, is_rare)` keyed by normalized `id_key` and Rust debug name.
    /// `card_type_tag`: 1=Attack, 2=Skill, 3=Power, 0=Other.
    card_meta: HashMap<String, (u8, bool)>,
}

impl IdNormalizer {
    pub fn new() -> Self {
        let version = GameVersion::V0_111_0;
        let mut chars = IdTable::default();
        for ch in [
            CharacterId::Ironclad,
            CharacterId::Silent,
            CharacterId::Defect,
            CharacterId::Regent,
            CharacterId::Necrobinder,
        ] {
            let dbg = format!("{ch:?}");
            chars.insert(&pascal_to_upper_snake(&dbg), &dbg);
        }

        let mut monsters = IdTable::default();
        for &mk in MonsterKind::ALL_KNOWN {
            let dbg = format!("{mk:?}");
            monsters.insert(&pascal_to_upper_snake(&dbg), &dbg);
        }

        let mut powers = IdTable::default();
        for pk in PowerKind::all_for(version) {
            let dbg = format!("{pk:?}");
            powers.insert(pk.python_name(), &dbg);
            powers.insert(&pascal_to_upper_snake(&dbg), &dbg);
        }

        let mut cards = IdTable::default();
        for cid in CardId::all_for(version) {
            let dbg = format!("{cid:?}");
            cards.insert(cid.to_python_name(), &dbg);
        }
        // C# CardModel.Id.Entry omits the `_CARD` disambiguation suffix used by sts2-core
        // (e.g. C# `DEMON_FORM` / `BARRICADE` / `DARK_EMBRACE` -> Rust `DemonFormCard` / `BarricadeCard`).
        for cid in CardId::all_for(version) {
            let py_name = cid.to_python_name();
            if let Some(stripped) = py_name.strip_suffix("_CARD") {
                let dbg = format!("{cid:?}");
                cards.insert_alias_if_absent(stripped, &dbg);
            }
        }

        let mut card_meta = HashMap::new();
        for &cid in CardId::all() {
            if let Some(spec) = sts2_content::cards::spec_index::spec_for_card_id(cid) {
                let ctype_tag: u8 = match spec.card_type {
                    CardType::Attack => 1,
                    CardType::Skill => 2,
                    CardType::Power => 3,
                    _ => 0,
                };
                let is_rare = format!("{:?}", spec.rarity).eq_ignore_ascii_case("Rare");
                let dbg = format!("{cid:?}");
                let py_name = spec.id.to_python_name();
                card_meta.insert(dbg.clone(), (ctype_tag, is_rare));
                card_meta.insert(id_key(&dbg), (ctype_tag, is_rare));
                card_meta.insert(id_key(py_name), (ctype_tag, is_rare));
                if let Some(stripped) = py_name.strip_suffix("_CARD") {
                    card_meta.entry(id_key(stripped)).or_insert((ctype_tag, is_rare));
                }
            }
        }

        let mut relics = IdTable::default();
        for rid in RelicId::all_for(version) {
            let dbg = format!("{rid:?}");
            relics.insert(rid.to_python_name(), &dbg);
        }

        Self {
            chars,
            monsters,
            powers,
            cards,
            relics,
            card_meta,
        }
    }

    /// Public card-kind lookup `(card_type_tag, is_rare)` matching `sts2_rs_em.card_kinds()`.
    /// `card_type_tag`: 1=Attack, 2=Skill, 3=Power, 0=Other.
    pub fn card_type_and_rare(&self, raw: &str) -> (u8, bool) {
        if raw.is_empty() {
            return (0, false);
        }
        if let Some(&hit) = self.card_meta.get(raw) {
            return hit;
        }
        let s = strip_ns(raw, &["CARD."]);
        self.card_meta
            .get(&id_key(s))
            .copied()
            .unwrap_or((0, false))
    }

    pub fn character_to_rust(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
            return "Ironclad".to_owned();
        };
        let s = strip_ns(raw, &["CHARACTER."]);
        if self.chars.rs_to_cs.contains_key(s) {
            return s.to_owned();
        }
        let u = s.to_ascii_uppercase();
        if let Some(hit) = self.chars.cs_to_rs.get(&u) {
            return hit.clone();
        }
        self.chars
            .by_key
            .get(&id_key(s))
            .cloned()
            .unwrap_or_else(|| s.to_owned())
    }

    pub fn monster_to_rust(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
            return "Unknown".to_owned();
        };
        let s = strip_ns(raw, &["MONSTER."]);
        if self.monsters.rs_to_cs.contains_key(s) {
            return s.to_owned();
        }
        let u = s.to_ascii_uppercase();
        if let Some(hit) = self.monsters.cs_to_rs.get(&u) {
            return hit.clone();
        }
        if let Some(hit) = self.monsters.by_key.get(&id_key(s)) {
            return hit.clone();
        }
        // Fallback PascalCase conversion for any unmodeled monster
        s.split(|c: char| c == '_' || c == '-' || c.is_whitespace())
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut chs = part.chars();
                match chs.next() {
                    Some(first) => {
                        let mut p = String::with_capacity(part.len());
                        p.push(first.to_ascii_uppercase());
                        for c in chs {
                            p.push(c.to_ascii_lowercase());
                        }
                        p
                    }
                    None => String::new(),
                }
            })
            .collect()
    }

    pub fn power_to_rust(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        let s = strip_ns(raw, &["POWER."]);
        if self.powers.rs_to_cs.contains_key(s) {
            return s.to_owned();
        }
        let u = s.to_ascii_uppercase();
        if let Some(hit) = self.powers.cs_to_rs.get(&u) {
            return hit.clone();
        }
        if let Some(u2) = u.strip_suffix("_POWER") {
            if let Some(hit) = self.powers.cs_to_rs.get(u2) {
                return hit.clone();
            }
        }
        let k = id_key(s);
        if let Some(hit) = self.powers.by_key.get(&k) {
            return hit.clone();
        }
        if k.len() > 5 {
            if let Some(k2) = k.strip_suffix("POWER") {
                if let Some(hit) = self.powers.by_key.get(k2) {
                    return hit.clone();
                }
            }
        }
        s.to_owned()
    }

    pub fn card_to_rust(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        let s = strip_ns(raw, &["CARD."]);
        if self.cards.rs_to_cs.contains_key(s) {
            return s.to_owned();
        }
        let u = s.to_ascii_uppercase();
        if let Some(hit) = self.cards.cs_to_rs.get(&u) {
            return hit.clone();
        }
        self.cards
            .by_key
            .get(&id_key(s))
            .cloned()
            .unwrap_or_else(|| s.to_owned())
    }

    pub fn relic_to_rust(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        let s = strip_ns(raw, &["RELIC."]);
        if self.relics.rs_to_cs.contains_key(s) {
            return s.to_owned();
        }
        let u = s.to_ascii_uppercase();
        if let Some(hit) = self.relics.cs_to_rs.get(&u) {
            return hit.clone();
        }
        self.relics
            .by_key
            .get(&id_key(s))
            .cloned()
            .unwrap_or_else(|| s.to_owned())
    }

    pub fn normalize_intent(&self, intent: Option<&Value>) -> Option<IntentInfo> {
        let obj = intent?.as_object()?;
        let kind_raw = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .trim()
            .to_ascii_lowercase();
        let mut kind = match kind_raw.as_str() {
            "attack" | "singleattackintent" => "attack",
            "multiattack" | "multi_attack" | "multiattackintent" => "multi_attack",
            "deathblow" | "death_blow" | "deathblowintent" => "death_blow",
            "defend" | "defendintent" => "defend",
            "buff" | "buffintent" => "buff",
            "debuff" | "debuffintent" => "debuff",
            "debuffstrong" | "debuff_strong" => "debuff_strong",
            "status" | "status_card" | "statusintent" => "status_card",
            "summon" | "summonintent" => "summon",
            "heal" | "healintent" => "heal",
            "sleep" | "sleepintent" => "sleep",
            "stun" | "stunintent" => "stun",
            "escape" | "escapeintent" => "escape",
            "hidden" | "unknown" => "unknown",
            other => other,
        }
        .to_owned();

        let mut damage = 0i32;
        let mut hits = 1i32;
        let mut block = 0i32;
        let mut amount = 1i32;

        match kind.as_str() {
            "attack" | "multi_attack" | "death_blow" => {
                damage = val_i32(obj.get("damage"), 0);
                hits = val_i32(obj.get("hits"), 1).max(1);
                if kind == "attack" && hits > 1 {
                    kind = "multi_attack".to_owned();
                }
            }
            "defend" => {
                block = val_i32(obj.get("block"), 0);
            }
            "buff" | "debuff" => {
                amount = val_i32(obj.get("amount"), 1);
            }
            _ => {}
        }

        Some(IntentInfo {
            kind,
            damage,
            hits,
            block,
            amount,
        })
    }

    pub fn normalize_powers(&self, powers: Option<&Value>) -> Vec<(String, i32)> {
        let mut out = Vec::new();
        let Some(arr) = powers.and_then(Value::as_array) else {
            return out;
        };
        for p in arr {
            if let Some(obj) = p.as_object() {
                let pid = obj
                    .get("id")
                    .or_else(|| obj.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let amt = val_i32(obj.get("amount"), 0);
                out.push((self.power_to_rust(Some(pid)), amt));
            } else if let Some(pair) = p.as_array() {
                if pair.len() >= 2 {
                    let pid = pair[0].as_str().unwrap_or("");
                    let amt = val_i32(Some(&pair[1]), 0);
                    out.push((self.power_to_rust(Some(pid)), amt));
                }
            }
        }
        out
    }

    pub fn normalize_fair_intel(&self, fi: Option<&Value>) -> FairIntelRow {
        let Some(obj) = fi.and_then(Value::as_object) else {
            return FairIntelRow::default();
        };
        let mut seen_cards = Vec::new();
        let mut seen_enchanted_cards = HashSet::new();
        let mut total_plays = 0u32;
        if let Some(arr) = obj.get("seen_cards").and_then(Value::as_array) {
            for item in arr {
                let parsed = if let Some(d) = item.as_object() {
                    let cid = self.card_to_rust(
                        d.get("id")
                            .or_else(|| d.get("card_id"))
                            .and_then(Value::as_str),
                    );
                    let upg = val_bool(d.get("upgraded"), false);
                    let cnt = val_i32(d.get("count"), 1).max(0) as u32;
                    let ench = val_enchant_flag(d.get("enchanted"))
                        || val_enchant_flag(d.get("has_enchant"))
                        || val_enchant_flag(d.get("enchantment"));
                    Some((cid, upg, cnt, ench))
                } else if let Some(a) = item.as_array() {
                    if a.len() >= 3 {
                        let cid = self.card_to_rust(a[0].as_str());
                        let upg = val_bool(Some(&a[1]), false);
                        let cnt = val_i32(Some(&a[2]), 1).max(0) as u32;
                        let ench = a.len() >= 4 && val_enchant_flag(Some(&a[3]));
                        Some((cid, upg, cnt, ench))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((cid, upg, cnt, ench)) = parsed {
                    if !cid.is_empty() && cnt > 0 {
                        if ench {
                            seen_enchanted_cards.insert((cid.clone(), upg));
                        }
                        seen_cards.push((cid, upg, cnt));
                        total_plays = total_plays.saturating_add(cnt);
                    }
                }
            }
        }

        if let Some(arr) = obj.get("seen_enchantments").and_then(Value::as_array) {
            for item in arr {
                let parsed = if let Some(d) = item.as_object() {
                    let cid = self.card_to_rust(
                        d.get("id")
                            .or_else(|| d.get("card_id"))
                            .and_then(Value::as_str),
                    );
                    let upg = val_bool(d.get("upgraded"), false);
                    if !cid.is_empty() {
                        Some((cid, upg))
                    } else {
                        None
                    }
                } else if let Some(a) = item.as_array() {
                    if a.len() >= 2 {
                        let cid = self.card_to_rust(a[0].as_str());
                        let upg = val_bool(Some(&a[1]), false);
                        if !cid.is_empty() {
                            Some((cid, upg))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((cid, upg)) = parsed {
                    seen_enchanted_cards.insert((cid, upg));
                }
            }
        }

        let mut seen_relics = Vec::new();
        let mut total_triggers = 0u32;
        if let Some(arr) = obj.get("seen_relics").and_then(Value::as_array) {
            for item in arr {
                let parsed = if let Some(d) = item.as_object() {
                    let rid = self.relic_to_rust(d.get("id").and_then(Value::as_str));
                    let cnt = val_i32(d.get("count"), 1).max(0) as u32;
                    Some((rid, cnt))
                } else if let Some(a) = item.as_array() {
                    if a.len() >= 2 {
                        let rid = self.relic_to_rust(a[0].as_str());
                        let cnt = val_i32(Some(&a[1]), 1).max(0) as u32;
                        Some((rid, cnt))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((rid, cnt)) = parsed {
                    if !rid.is_empty() && cnt > 0 {
                        seen_relics.push((rid, cnt));
                        total_triggers = total_triggers.saturating_add(cnt);
                    }
                }
            }
        }

        let n_unique_cards = obj
            .get("n_unique_cards")
            .and_then(Value::as_u64)
            .map_or(seen_cards.len(), |v| v as usize);
        let n_unique_relics = obj
            .get("n_unique_relics")
            .and_then(Value::as_u64)
            .map_or(seen_relics.len(), |v| v as usize);
        let total_card_plays = obj
            .get("total_card_plays")
            .and_then(Value::as_u64)
            .map_or(total_plays, |v| (v as u32).max(total_plays));
        let total_relic_triggers = obj
            .get("total_relic_triggers")
            .and_then(Value::as_u64)
            .map_or(total_triggers, |v| (v as u32).max(total_triggers));

        FairIntelRow {
            seen_cards,
            seen_enchanted_cards,
            seen_relics,
            n_unique_cards,
            n_unique_relics,
            total_card_plays,
            total_relic_triggers,
        }
    }

    pub fn normalize_decide_request(&self, payload: &Value) -> EnemyObsRow {
        let cbt_in = payload
            .get("combat_public")
            .or_else(|| payload.get("combat"))
            .and_then(Value::as_object);
        let player_in = cbt_in.and_then(|c| c.get("player")).and_then(Value::as_object);

        let mut enemies = Vec::new();
        if let Some(arr) = cbt_in.and_then(|c| c.get("enemies")).and_then(Value::as_array) {
            for (idx_fallback, e) in arr.iter().enumerate() {
                if let Some(eo) = e.as_object() {
                    let kind_raw = eo
                        .get("kind")
                        .or_else(|| eo.get("id"))
                        .and_then(Value::as_str);
                    enemies.push(EnemyPublicInfo {
                        idx: val_i32(eo.get("idx"), idx_fallback as i32),
                        kind: self.monster_to_rust(kind_raw),
                        hp: val_i32(eo.get("hp"), 0),
                        max_hp: val_i32(eo.get("max_hp"), 1).max(1),
                        block: val_i32(eo.get("block"), 0),
                        is_dead: val_bool(eo.get("is_dead"), false),
                        powers: self.normalize_powers(eo.get("powers")),
                        intent: self.normalize_intent(eo.get("intent")),
                    });
                }
            }
        }

        let mut candidates = Vec::new();
        if let Some(arr) = payload.get("candidates").and_then(Value::as_array) {
            for (ci, c) in arr.iter().enumerate() {
                if let Some(co) = c.as_object() {
                    let intents = co
                        .get("intents")
                        .and_then(Value::as_array)
                        .map(|ia| {
                            ia.iter()
                                .filter_map(|x| self.normalize_intent(Some(x)))
                                .collect()
                        })
                        .unwrap_or_default();
                    candidates.push(CandidateInfo {
                        option_idx: val_i32(co.get("option_idx"), ci as i32).max(0) as usize,
                        source: co
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("cycle_bag")
                            .to_owned(),
                        move_id: co
                            .get("move_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        weight: val_f64(co.get("weight"), 0.0),
                        phase_idx: val_i32(co.get("phase_idx"), 0),
                        block_idx: val_i32(co.get("block_idx"), ci as i32),
                        refilled: val_bool(co.get("refilled"), false),
                        intents,
                    });
                }
            }
        }

        let mut committed_intents = Vec::new();
        if let Some(arr) = payload.get("committed_intents").and_then(Value::as_array) {
            for cm in arr {
                if let Some(cmo) = cm.as_object() {
                    let intents = cmo
                        .get("intents")
                        .and_then(Value::as_array)
                        .map(|ia| {
                            ia.iter()
                                .filter_map(|x| self.normalize_intent(Some(x)))
                                .collect()
                        })
                        .unwrap_or_default();
                    committed_intents.push(CommittedIntentInfo {
                        enemy_idx: val_i32(cmo.get("enemy_idx"), 0),
                        intents,
                    });
                }
            }
        }

        let enemy_idx = val_i32(
            payload
                .get("deciding_enemy_idx")
                .or_else(|| payload.get("enemy_idx")),
            0,
        );
        let enemy_kind = self.monster_to_rust(payload.get("enemy_kind").and_then(Value::as_str));
        let fair_intel = self.normalize_fair_intel(payload.get("fair_intel"));

        let turn = val_i32(
            cbt_in.and_then(|c| c.get("turn").or_else(|| c.get("round"))),
            1,
        );
        let floor = val_i32(cbt_in.and_then(|c| c.get("floor")), 1);
        let act = val_i32(cbt_in.and_then(|c| c.get("act")), 1);
        let character = self.character_to_rust(
            cbt_in
                .and_then(|c| c.get("character"))
                .and_then(Value::as_str),
        );

        let n_potions = player_in
            .and_then(|p| p.get("potions"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);

        let player = PlayerPublicInfo {
            hp: val_i32(player_in.and_then(|p| p.get("hp")), 50),
            max_hp: val_i32(player_in.and_then(|p| p.get("max_hp")), 80).max(1),
            block: val_i32(player_in.and_then(|p| p.get("block")), 0),
            energy: val_i32(player_in.and_then(|p| p.get("energy")), 0),
            powers: self.normalize_powers(player_in.and_then(|p| p.get("powers"))),
            n_potions,
        };

        EnemyObsRow {
            enemy_idx,
            enemy_kind,
            turn,
            floor,
            act,
            character,
            player,
            enemies,
            candidates,
            committed_intents,
            fair_intel,
        }
    }
}

pub fn val_i32(v: Option<&Value>, default: i32) -> i32 {
    let Some(v) = v else {
        return default;
    };
    if let Some(i) = v.as_i64() {
        i as i32
    } else if let Some(u) = v.as_u64() {
        u as i32
    } else if let Some(f) = v.as_f64() {
        f as i32
    } else if let Some(b) = v.as_bool() {
        i32::from(b)
    } else if let Some(s) = v.as_str() {
        s.parse::<i32>().unwrap_or(default)
    } else {
        default
    }
}

pub fn val_f64(v: Option<&Value>, default: f64) -> f64 {
    let Some(v) = v else {
        return default;
    };
    if let Some(f) = v.as_f64() {
        f
    } else if let Some(i) = v.as_i64() {
        i as f64
    } else if let Some(u) = v.as_u64() {
        u as f64
    } else if let Some(s) = v.as_str() {
        s.parse::<f64>().unwrap_or(default)
    } else {
        default
    }
}

pub fn val_bool(v: Option<&Value>, default: bool) -> bool {
    let Some(v) = v else {
        return default;
    };
    if let Some(b) = v.as_bool() {
        b
    } else if let Some(i) = v.as_i64() {
        i != 0
    } else if let Some(s) = v.as_str() {
        matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
    } else {
        default
    }
}

fn val_enchant_flag(v: Option<&Value>) -> bool {
    let Some(v) = v else {
        return false;
    };
    if let Some(b) = v.as_bool() {
        b
    } else if let Some(i) = v.as_i64() {
        i != 0
    } else if let Some(f) = v.as_f64() {
        f > 0.0
    } else if let Some(s) = v.as_str() {
        let t = s.trim();
        !t.is_empty() && !matches!(t.to_ascii_lowercase().as_str(), "false" | "0" | "none" | "null")
    } else if let Some(a) = v.as_array() {
        !a.is_empty()
    } else {
        false
    }
}
