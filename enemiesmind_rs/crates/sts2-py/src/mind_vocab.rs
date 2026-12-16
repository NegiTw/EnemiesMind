//! Exact `vocab_manifest.json` + `v11_model_meta.json` mapper for SlayTheSpireMind Combat v11.
//!
//! Strictly maps `sts2-rs` entities (`CardId`, `PowerKind`, `RelicKind`, `RelicId`,
//! `PotionKind`, `MonsterKind`, `EnchantmentId`, `CardAfflictionKind`, `Orb`, `CharacterId`,
//! and encounter string IDs) to `checkpoints/vocab_manifest.json` integer IDs using canonical
//! `UPPER_SNAKE` names plus the exact UTF-16 FNV-1a fallback from `ObsEncoder.cs`.
//! NEVER exposes `sts2-vocab` internal indices or Rust enum discriminants.

#![allow(clippy::pedantic)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ahash::AHashMap;
use serde::Deserialize;
use sts2_core::card_afflictions::CardAfflictionKind;
use sts2_core::cards::{CardId, EnchantmentId};
use sts2_core::orbs::Orb;
use sts2_core::potions::{CharacterId, PotionKind};
use sts2_core::powers::PowerKind;
use sts2_core::relics::{RelicId, RelicKind};
use sts2_core::MonsterKind;

pub const MAX_CARD_ID_VOCAB: u32 = 1024;
pub const MAX_POWER_ID_VOCAB: u32 = 512;
pub const MAX_RELIC_ID_VOCAB: u32 = 512;
pub const MAX_POTION_ID_VOCAB: u32 = 128;
pub const MAX_MONSTER_ID_VOCAB: u32 = 256;
pub const MAX_ENCOUNTER_ID_VOCAB: u32 = 256;
pub const MAX_EVENT_ID_VOCAB: u32 = 256;
pub const MAX_ENCHANTMENT_ID_VOCAB: u32 = 64;
pub const MAX_AFFLICTION_ID_VOCAB: u32 = 32;
pub const MAX_REST_OPTION_ID_VOCAB: u32 = 32;
pub const MAX_CHARACTER_ID_VOCAB: u32 = 16;
pub const MAX_ORB_ID_VOCAB: u32 = 16;

#[derive(Debug, Clone, Copy)]
pub struct CardModelMeta {
    pub vocab_id: i32,
    pub card_type: i32,
    pub target_type: i32,
    pub upg_target_type: i32,
    pub costs_x: bool,
    pub upg_costs_x: bool,
    pub base_cost: i32,
    pub upg_base_cost: i32,
    pub star_cost: i32,
    pub upg_star_cost: i32,
    pub has_star_cost_x: bool,
    pub upg_has_star_cost_x: bool,
    pub is_removable: bool,
    pub max_upgrade_level: i32,
    pub kw_mask: u8,
    pub upg_kw_mask: u8,
    pub dmg_base: f32,
    pub upg_dmg_base: f32,
    pub dmg_props: u8,
    pub has_calc_dmg: bool,
    pub blk_base: f32,
    pub upg_blk_base: f32,
    pub blk_props: u8,
    pub has_calc_blk: bool,
    pub repeat: f32,
    pub upg_repeat: f32,
    pub has_calc_repeat: bool,
    pub cards: f32,
    pub upg_cards: f32,
    pub has_calc_cards: bool,
    pub energy: f32,
    pub upg_energy: f32,
    pub has_calc_energy: bool,
    pub hp_loss: f32,
    pub upg_hp_loss: f32,
    pub is_basic_strike_or_defend: bool,
}

impl Default for CardModelMeta {
    fn default() -> Self {
        Self {
            vocab_id: 0,
            card_type: 0,
            target_type: 0,
            upg_target_type: 0,
            costs_x: false,
            upg_costs_x: false,
            base_cost: 0,
            upg_base_cost: 0,
            star_cost: 0,
            upg_star_cost: 0,
            has_star_cost_x: false,
            upg_has_star_cost_x: false,
            is_removable: true,
            max_upgrade_level: 1,
            kw_mask: 0,
            upg_kw_mask: 0,
            dmg_base: 0.0,
            upg_dmg_base: 0.0,
            dmg_props: 8,
            has_calc_dmg: false,
            blk_base: 0.0,
            upg_blk_base: 0.0,
            blk_props: 8,
            has_calc_blk: false,
            repeat: 0.0,
            upg_repeat: 0.0,
            has_calc_repeat: false,
            cards: 0.0,
            upg_cards: 0.0,
            has_calc_cards: false,
            energy: 0.0,
            upg_energy: 0.0,
            has_calc_energy: false,
            hp_loss: 0.0,
            upg_hp_loss: 0.0,
            is_basic_strike_or_defend: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PowerModelMeta {
    pub vocab_id: i32,
    pub stack_type_norm: f32,
    pub stack_type_norm_neg: f32,
    pub debuff_pos: bool,
    pub debuff_zero: bool,
    pub debuff_neg: bool,
    pub is_secondary_enemy: bool,
    pub stops_combat_ending: bool,
}

impl Default for PowerModelMeta {
    fn default() -> Self {
        Self {
            vocab_id: 0,
            stack_type_norm: 1.0,
            stack_type_norm_neg: 1.0,
            debuff_pos: false,
            debuff_zero: false,
            debuff_neg: false,
            is_secondary_enemy: false,
            stops_combat_ending: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PotionModelMeta {
    pub vocab_id: i32,
    pub manual_usable: bool,
    pub target_type: i32,
    pub target_norm: f32,
}

impl Default for PotionModelMeta {
    fn default() -> Self {
        Self {
            vocab_id: 0,
            manual_usable: true,
            target_type: 1,
            target_norm: 0.0,
        }
    }
}

#[derive(Deserialize)]
struct RawVocabManifest {
    #[serde(alias = "Vocabs")]
    vocabs: HashMap<String, HashMap<String, i32>>,
}

#[derive(Deserialize, Default)]
struct RawCardMetaJson {
    #[serde(default)]
    card_type: i32,
    #[serde(default)]
    target_type: i32,
    #[serde(default)]
    upg_target_type: i32,
    #[serde(default)]
    costs_x: bool,
    #[serde(default)]
    upg_costs_x: bool,
    #[serde(default)]
    base_cost: i32,
    #[serde(default)]
    upg_base_cost: i32,
    #[serde(default)]
    star_cost: i32,
    #[serde(default)]
    upg_star_cost: i32,
    #[serde(default)]
    has_star_cost_x: bool,
    #[serde(default)]
    upg_has_star_cost_x: bool,
    #[serde(default = "default_true")]
    is_removable: bool,
    #[serde(default = "default_one")]
    max_upgrade_level: i32,
    #[serde(default)]
    kw_mask: u8,
    #[serde(default)]
    upg_kw_mask: u8,
    #[serde(default)]
    dmg_base: f32,
    #[serde(default)]
    upg_dmg_base: f32,
    #[serde(default = "default_move_prop")]
    dmg_props: u8,
    #[serde(default)]
    has_calc_dmg: bool,
    #[serde(default)]
    blk_base: f32,
    #[serde(default)]
    upg_blk_base: f32,
    #[serde(default = "default_move_prop")]
    blk_props: u8,
    #[serde(default)]
    has_calc_blk: bool,
    #[serde(default)]
    repeat: f32,
    #[serde(default)]
    upg_repeat: f32,
    #[serde(default)]
    has_calc_repeat: bool,
    #[serde(default)]
    cards: f32,
    #[serde(default)]
    upg_cards: f32,
    #[serde(default)]
    has_calc_cards: bool,
    #[serde(default)]
    energy: f32,
    #[serde(default)]
    upg_energy: f32,
    #[serde(default)]
    has_calc_energy: bool,
    #[serde(default)]
    hp_loss: f32,
    #[serde(default)]
    upg_hp_loss: f32,
}

const fn default_true() -> bool {
    true
}
const fn default_one() -> i32 {
    1
}
const fn default_move_prop() -> u8 {
    8
}

#[derive(Deserialize, Default)]
struct RawPowerMetaJson {
    #[serde(default = "default_one_f32")]
    stack_type_norm: f32,
    stack_type_norm_neg: Option<f32>,
    #[serde(default)]
    debuff_pos: bool,
    #[serde(default)]
    debuff_zero: bool,
    #[serde(default)]
    debuff_neg: bool,
    #[serde(default)]
    is_secondary_enemy: bool,
    #[serde(default)]
    stops_combat_ending: bool,
}

const fn default_one_f32() -> f32 {
    1.0
}

#[derive(Deserialize, Default)]
struct RawRelicMetaJson {
    #[serde(default)]
    default_display_amount: i32,
}

#[derive(Deserialize, Default)]
struct RawPotionMetaJson {
    #[serde(default = "default_true")]
    manual_usable: bool,
    #[serde(default)]
    target_type: i32,
    #[serde(default)]
    target_norm: f32,
}

#[derive(Deserialize, Default)]
struct RawModelMetaFile {
    #[serde(default)]
    cards: HashMap<String, RawCardMetaJson>,
    #[serde(default)]
    powers: HashMap<String, RawPowerMetaJson>,
    #[serde(default)]
    relics: HashMap<String, RawRelicMetaJson>,
    #[serde(default)]
    potions: HashMap<String, RawPotionMetaJson>,
}

/// Exact port of C# `ObsEncoder.Fnv1a(string)` over UTF-16 code units.
#[inline]
pub fn fnv1a_utf16(id: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for unit in id.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

/// Exact port of C# `ObsEncoder.LookupId(Dictionary<string, int>, string?, int)`.
#[inline]
pub fn lookup_id(map: &HashMap<String, i32>, entry: &str, vocab_cap: u32) -> i32 {
    if entry.is_empty() {
        return 0;
    }
    if let Some(&id) = map.get(entry) {
        return id;
    }
    ((fnv1a_utf16(entry) % (vocab_cap - 1)) + 1) as i32
}

/// Convert `PascalCase` or `PREFIX.Name` to `UPPER_SNAKE` WITHOUT blindly stripping `_CARD`.
pub fn to_upper_snake(raw: &str) -> String {
    let s = match raw.split_once('.') {
        Some((_, rest)) => rest,
        None => raw,
    };
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let boundary = prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase()
                    && chars.get(i + 1).is_some_and(char::is_ascii_lowercase));
            if boundary {
                out.push('_');
            }
        }
        out.push(c);
    }
    out.to_ascii_uppercase()
}

#[derive(Debug)]
pub struct MindVocab {
    card_table: AHashMap<CardId, CardModelMeta>,
    card_entry_table: AHashMap<CardId, String>,
    cards_raw_map: HashMap<String, i32>,
    power_table: AHashMap<PowerKind, PowerModelMeta>,
    relic_kind_table: AHashMap<RelicKind, i32>,
    relic_default_disp_table: AHashMap<RelicKind, i32>,
    relic_id_table: AHashMap<RelicId, i32>,
    relic_id_default_disp_table: AHashMap<RelicId, i32>,
    relics_raw_map: HashMap<String, i32>,
    potion_table: AHashMap<PotionKind, PotionModelMeta>,
    potions_raw_map: HashMap<String, i32>,
    monster_raw_map: HashMap<String, i32>,
    monster_table: AHashMap<MonsterKind, i32>,
    decimillipede_ids: [i32; 3],
    encounter_map: HashMap<String, i32>,
    event_map: HashMap<String, i32>,
    enchantment_map: HashMap<String, i32>,
    affliction_map: HashMap<String, i32>,
    rest_option_map: HashMap<String, i32>,
    character_map: HashMap<String, i32>,
    orb_map: HashMap<String, i32>,
    power_raw_map: HashMap<String, PowerModelMeta>,
}

static DEFAULT_MIND_VOCAB: OnceLock<Result<Arc<MindVocab>, String>> = OnceLock::new();

fn resolve_default_checkpoints_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("STS2_VOCAB_MANIFEST") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur: Option<&Path> = Some(cwd.as_path());
        while let Some(dir) = cur {
            let cand = dir.join("checkpoints").join("vocab_manifest.json");
            if cand.exists() {
                return Some(dir.join("checkpoints"));
            }
            cur = dir.parent();
        }
    }
    // Compile-time workspace fallback inside D:\SlayTheSpireMind_Sim:
    // crates/sts2-py -> crates -> sts2-rs -> spire-mentor -> external -> repo_root
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut cur: Option<&Path> = Some(manifest_dir.as_path());
    while let Some(dir) = cur {
        let cand = dir.join("checkpoints").join("vocab_manifest.json");
        if cand.exists() {
            return Some(dir.join("checkpoints"));
        }
        cur = dir.parent();
    }
    None
}

impl MindVocab {
    pub fn load_or_default(
        vocab_manifest_path: Option<&str>,
        model_meta_path: Option<&str>,
    ) -> Result<Arc<Self>, String> {
        if vocab_manifest_path.is_none() && model_meta_path.is_none() {
            return DEFAULT_MIND_VOCAB
                .get_or_init(|| {
                    let dir = resolve_default_checkpoints_dir().ok_or_else(|| {
                        "Could not locate checkpoints/vocab_manifest.json from current_dir or CARGO_MANIFEST_DIR"
                            .to_owned()
                    })?;
                    let v_path = dir.join("vocab_manifest.json");
                    let m_path = dir.join("v11_model_meta.json");
                    Self::from_files(&v_path, Some(&m_path)).map(Arc::new)
                })
                .clone();
        }

        let default_dir = resolve_default_checkpoints_dir();
        let v_path = match vocab_manifest_path {
            Some(p) => PathBuf::from(p),
            None => default_dir
                .as_ref()
                .map(|d| d.join("vocab_manifest.json"))
                .ok_or_else(|| "vocab_manifest.json path not provided and default not found".to_owned())?,
        };
        let m_path = match model_meta_path {
            Some(p) => Some(PathBuf::from(p)),
            None => v_path
                .parent()
                .map(|d| d.join("v11_model_meta.json"))
                .filter(|p| p.exists())
                .or_else(|| default_dir.map(|d| d.join("v11_model_meta.json")).filter(|p| p.exists())),
        };
        Self::from_files(&v_path, m_path.as_deref()).map(Arc::new)
    }

    pub fn from_files(vocab_path: &Path, meta_path: Option<&Path>) -> Result<Self, String> {
        sts2_content::cards::dispatch::ensure_installed();
        let raw_vocab_str = fs::read_to_string(vocab_path)
            .map_err(|e| format!("Failed to read {}: {e}", vocab_path.display()))?;
        let manifest: RawVocabManifest = serde_json::from_str(&raw_vocab_str)
            .map_err(|e| format!("Failed to parse {}: {e}", vocab_path.display()))?;

        let meta_file: RawModelMetaFile = match meta_path {
            Some(mp) if mp.exists() => {
                let s = fs::read_to_string(mp)
                    .map_err(|e| format!("Failed to read {}: {e}", mp.display()))?;
                serde_json::from_str(&s)
                    .map_err(|e| format!("Failed to parse {}: {e}", mp.display()))?
            }
            _ => RawModelMetaFile::default(),
        };

        let cards_vocab = manifest.vocabs.get("cards").cloned().unwrap_or_default();
        let powers_vocab = manifest.vocabs.get("powers").cloned().unwrap_or_default();
        let relics_vocab = manifest.vocabs.get("relics").cloned().unwrap_or_default();
        let potions_vocab = manifest.vocabs.get("potions").cloned().unwrap_or_default();
        let monsters_vocab = manifest.vocabs.get("monsters").cloned().unwrap_or_default();
        let encounter_map = manifest.vocabs.get("encounters").cloned().unwrap_or_default();
        let event_map = manifest.vocabs.get("events").cloned().unwrap_or_default();
        let enchantment_map = manifest.vocabs.get("enchantments").cloned().unwrap_or_default();
        let affliction_map = manifest.vocabs.get("afflictions").cloned().unwrap_or_default();
        let rest_option_map = manifest.vocabs.get("rest_options").cloned().unwrap_or_default();
        let character_map = manifest.vocabs.get("characters").cloned().unwrap_or_default();
        let orb_map = manifest.vocabs.get("orbs").cloned().unwrap_or_default();

        // 1. Build CardId -> CardModelMeta & canonical entry name
        let mut card_table = AHashMap::with_capacity(CardId::all().len() + 32);
        let mut card_entry_table = AHashMap::with_capacity(CardId::all().len() + 32);
        for &cid in CardId::all()
            .iter()
            .chain(CardId::V0111_ONLY.iter())
            .chain(CardId::V0113_ONLY.iter())
        {
            let raw_py = cid.to_python_name();
            let canon = to_upper_snake(raw_py);
            let entry_key = if cards_vocab.contains_key(&canon) {
                canon
            } else if let Some(stripped) = canon.strip_suffix("_CARD") {
                if cards_vocab.contains_key(stripped) {
                    stripped.to_owned()
                } else {
                    canon
                }
            } else if canon == "SLOTH_STATUS" && cards_vocab.contains_key("SLOTH") {
                "SLOTH".to_owned()
            } else {
                canon
            };

            let vocab_id = lookup_id(&cards_vocab, &entry_key, MAX_CARD_ID_VOCAB);
            let mut cm = CardModelMeta {
                vocab_id,
                ..CardModelMeta::default()
            };
            if let Some(rm) = meta_file.cards.get(&entry_key) {
                cm.card_type = rm.card_type;
                cm.target_type = rm.target_type;
                cm.upg_target_type = rm.upg_target_type;
                cm.costs_x = rm.costs_x;
                cm.upg_costs_x = rm.upg_costs_x;
                cm.base_cost = rm.base_cost;
                cm.upg_base_cost = rm.upg_base_cost;
                cm.star_cost = rm.star_cost;
                cm.upg_star_cost = rm.upg_star_cost;
                cm.has_star_cost_x = rm.has_star_cost_x;
                cm.upg_has_star_cost_x = rm.upg_has_star_cost_x;
                cm.is_removable = rm.is_removable;
                cm.max_upgrade_level = rm.max_upgrade_level;
                cm.kw_mask = rm.kw_mask;
                cm.upg_kw_mask = rm.upg_kw_mask;
                cm.dmg_base = rm.dmg_base;
                cm.upg_dmg_base = rm.upg_dmg_base;
                cm.dmg_props = rm.dmg_props;
                cm.has_calc_dmg = rm.has_calc_dmg;
                cm.blk_base = rm.blk_base;
                cm.upg_blk_base = rm.upg_blk_base;
                cm.blk_props = rm.blk_props;
                cm.has_calc_blk = rm.has_calc_blk;
                cm.repeat = rm.repeat;
                cm.upg_repeat = rm.upg_repeat;
                cm.has_calc_repeat = rm.has_calc_repeat;
                cm.cards = rm.cards;
                cm.upg_cards = rm.upg_cards;
                cm.has_calc_cards = rm.has_calc_cards;
                cm.energy = rm.energy;
                cm.upg_energy = rm.upg_energy;
                cm.has_calc_energy = rm.has_calc_energy;
                cm.hp_loss = rm.hp_loss;
                cm.upg_hp_loss = rm.upg_hp_loss;
            }
            let rarity_rank = sts2_core::lookup_card_rarity_rank()
                .map_or(0, |f| f(cid, sts2_core::GameVersion::V0_111_0));
            let tags = sts2_content::cards::status::helpers::tags_for_card_id(cid);
            cm.is_basic_strike_or_defend = rarity_rank == 1
                && (tags.contains(sts2_core::cards::CardTag::Strike)
                    || tags.contains(sts2_core::cards::CardTag::Defend));
            card_entry_table.insert(cid, entry_key);
            card_table.insert(cid, cm);
        }

        // 2. Build Power raw map + PowerKind -> PowerModelMeta
        let mut power_raw_map = HashMap::with_capacity(powers_vocab.len() + 16);
        for (entry, &vid) in &powers_vocab {
            let mut pm = PowerModelMeta {
                vocab_id: vid,
                ..PowerModelMeta::default()
            };
            if let Some(rp) = meta_file.powers.get(entry) {
                pm.stack_type_norm = rp.stack_type_norm;
                pm.stack_type_norm_neg = rp.stack_type_norm_neg.unwrap_or(rp.stack_type_norm);
                pm.debuff_pos = rp.debuff_pos;
                pm.debuff_zero = rp.debuff_zero;
                pm.debuff_neg = rp.debuff_neg;
                pm.is_secondary_enemy = rp.is_secondary_enemy;
                pm.stops_combat_ending = rp.stops_combat_ending;
            }
            power_raw_map.insert(entry.clone(), pm);
        }

        let mut power_table = AHashMap::with_capacity(PowerKind::all().len() + 32);
        for &pk in PowerKind::all()
            .iter()
            .chain(PowerKind::V0111_ONLY.iter())
            .chain(PowerKind::V0113_ONLY.iter())
        {
            let pm = resolve_power_meta(pk, &powers_vocab, &power_raw_map);
            power_table.insert(pk, pm);
        }

        // 3. Build RelicKind & RelicId -> vocab_id (+ default DisplayAmount)
        let mut relic_kind_table = AHashMap::with_capacity(RelicKind::ALL.len() + 8);
        let mut relic_default_disp_table = AHashMap::with_capacity(RelicKind::ALL.len() + 8);
        for &rk in RelicKind::ALL {
            let canon = to_upper_snake(rk.python_name());
            relic_kind_table.insert(rk, lookup_id(&relics_vocab, &canon, MAX_RELIC_ID_VOCAB));
            if let Some(rm) = meta_file.relics.get(&canon) {
                if rm.default_display_amount != 0 {
                    relic_default_disp_table.insert(rk, rm.default_display_amount);
                }
            }
        }

        let mut relic_id_table = AHashMap::with_capacity(RelicId::all().len() + 16);
        let mut relic_id_default_disp_table = AHashMap::with_capacity(RelicId::all().len() + 16);
        for &rid in RelicId::all()
            .iter()
            .chain(RelicId::V0111_ONLY.iter())
            .chain(RelicId::V0113_ONLY.iter())
        {
            let canon = to_upper_snake(rid.to_python_name());
            relic_id_table.insert(rid, lookup_id(&relics_vocab, &canon, MAX_RELIC_ID_VOCAB));
            if let Some(rm) = meta_file.relics.get(&canon) {
                if rm.default_display_amount != 0 {
                    relic_id_default_disp_table.insert(rid, rm.default_display_amount);
                }
            }
        }

        // 4. Build PotionKind -> PotionModelMeta
        let mut potion_table = AHashMap::with_capacity(PotionKind::ALL.len() + 8);
        for &pk in PotionKind::ALL
            .iter()
            .chain(PotionKind::V0111_ONLY.iter())
            .chain(PotionKind::V0113_ONLY.iter())
        {
            let canon = to_upper_snake(pk.python_name());
            let vocab_id = lookup_id(&potions_vocab, &canon, MAX_POTION_ID_VOCAB);
            let mut pm = PotionModelMeta {
                vocab_id,
                ..PotionModelMeta::default()
            };
            if let Some(rp) = meta_file.potions.get(&canon) {
                pm.manual_usable = rp.manual_usable;
                pm.target_type = rp.target_type;
                pm.target_norm = rp.target_norm;
            }
            potion_table.insert(pk, pm);
        }

        // 5. Build MonsterKind -> vocab_id
        let decimillipede_ids = [
            lookup_id(&monsters_vocab, "DECIMILLIPEDE_SEGMENT_FRONT", MAX_MONSTER_ID_VOCAB),
            lookup_id(&monsters_vocab, "DECIMILLIPEDE_SEGMENT_MIDDLE", MAX_MONSTER_ID_VOCAB),
            lookup_id(&monsters_vocab, "DECIMILLIPEDE_SEGMENT_BACK", MAX_MONSTER_ID_VOCAB),
        ];
        let mut monster_table = AHashMap::with_capacity(MonsterKind::ALL_KNOWN.len() + 8);
        for &mk in MonsterKind::ALL_KNOWN {
            let canon = match mk {
                MonsterKind::DenseVegetationWriggler => "WRIGGLER".to_owned(),
                MonsterKind::DecimillipedeSegmentFront => "DECIMILLIPEDE_SEGMENT_FRONT".to_owned(),
                MonsterKind::DecimillipedeSegmentMiddle => "DECIMILLIPEDE_SEGMENT_MIDDLE".to_owned(),
                MonsterKind::DecimillipedeSegmentBack => "DECIMILLIPEDE_SEGMENT_BACK".to_owned(),
                _ => to_upper_snake(mk.python_name()),
            };
            let vid = lookup_id(&monsters_vocab, &canon, MAX_MONSTER_ID_VOCAB);
            monster_table.insert(mk, vid);
        }

        Ok(Self {
            card_table,
            card_entry_table,
            cards_raw_map: cards_vocab,
            power_table,
            relic_kind_table,
            relic_default_disp_table,
            relic_id_table,
            relic_id_default_disp_table,
            relics_raw_map: relics_vocab,
            potion_table,
            potions_raw_map: potions_vocab,
            monster_raw_map: monsters_vocab,
            monster_table,
            decimillipede_ids,
            encounter_map,
            event_map,
            enchantment_map,
            affliction_map,
            rest_option_map,
            character_map,
            orb_map,
            power_raw_map,
        })
    }

    #[inline]
    pub fn card_meta(&self, cid: CardId) -> CardModelMeta {
        self.card_table.get(&cid).copied().unwrap_or_else(|| {
            let canon = to_upper_snake(cid.to_python_name());
            CardModelMeta {
                vocab_id: ((fnv1a_utf16(&canon) % (MAX_CARD_ID_VOCAB - 1)) + 1) as i32,
                ..CardModelMeta::default()
            }
        })
    }

    #[inline]
    pub fn power_meta(&self, pk: PowerKind) -> PowerModelMeta {
        self.power_table.get(&pk).copied().unwrap_or_else(|| {
            let canon = format!("{}_POWER", to_upper_snake(pk.python_name()));
            if let Some(&pm) = self.power_raw_map.get(&canon) {
                return pm;
            }
            let is_debuff = sts2_core::afflictions::classify(pk).is_debuff();
            PowerModelMeta {
                vocab_id: ((fnv1a_utf16(&canon) % (MAX_POWER_ID_VOCAB - 1)) + 1) as i32,
                stack_type_norm: 1.0,
                stack_type_norm_neg: 1.0,
                debuff_pos: is_debuff,
                debuff_zero: is_debuff,
                debuff_neg: is_debuff,
                is_secondary_enemy: pk == PowerKind::Minion,
                stops_combat_ending: matches!(pk, PowerKind::Adaptable | PowerKind::Reattach),
            }
        })
    }

    #[inline]
    pub fn relic_default_display_amount(&self, rk: RelicKind) -> i32 {
        self.relic_default_disp_table.get(&rk).copied().unwrap_or(0)
    }

    #[inline]
    pub fn relic_kind_id(&self, rk: RelicKind) -> i32 {
        self.relic_kind_table.get(&rk).copied().unwrap_or_else(|| {
            let canon = to_upper_snake(rk.python_name());
            ((fnv1a_utf16(&canon) % (MAX_RELIC_ID_VOCAB - 1)) + 1) as i32
        })
    }

    #[inline]
    pub fn relic_id(&self, rid: RelicId) -> i32 {
        self.relic_id_table.get(&rid).copied().unwrap_or_else(|| {
            let canon = to_upper_snake(rid.to_python_name());
            ((fnv1a_utf16(&canon) % (MAX_RELIC_ID_VOCAB - 1)) + 1) as i32
        })
    }

    #[inline]
    pub fn potion_meta(&self, pk: PotionKind) -> PotionModelMeta {
        self.potion_table.get(&pk).copied().unwrap_or_else(|| {
            let canon = to_upper_snake(pk.python_name());
            PotionModelMeta {
                vocab_id: ((fnv1a_utf16(&canon) % (MAX_POTION_ID_VOCAB - 1)) + 1) as i32,
                manual_usable: !pk.is_automatic(),
                target_type: 1,
                target_norm: 0.0,
            }
        })
    }

    #[inline]
    pub fn monster_id(&self, mk: MonsterKind, slot_hint: usize) -> i32 {
        if mk == MonsterKind::DecimillipedeSegment {
            let idx = match slot_hint % 3 {
                0 => 0,
                1 => 1,
                _ => 2,
            };
            return self.decimillipede_ids[idx];
        }
        self.monster_table.get(&mk).copied().unwrap_or_else(|| {
            let canon = to_upper_snake(mk.python_name());
            lookup_id(&self.monster_raw_map, &canon, MAX_MONSTER_ID_VOCAB)
        })
    }

    #[inline]
    pub fn encounter_id(&self, entry: Option<&str>) -> i32 {
        match entry {
            Some(s) if !s.is_empty() => {
                let canon = to_upper_snake(s);
                lookup_id(&self.encounter_map, &canon, MAX_ENCOUNTER_ID_VOCAB)
            }
            _ => 0,
        }
    }

    #[inline]
    pub fn enchantment_id(&self, eid: EnchantmentId) -> i32 {
        let entry = match eid {
            EnchantmentId::RoyallyApproved => "ROYALLY_APPROVED",
            EnchantmentId::Steady => "STEADY",
            EnchantmentId::TezcatarasEmber => "TEZCATARAS_EMBER",
            EnchantmentId::SoulsPower => "SOULS_POWER",
            EnchantmentId::Instinct => "INSTINCT",
            EnchantmentId::Goopy => "GOOPY",
            EnchantmentId::Sharp => "SHARP",
            EnchantmentId::Momentum => "MOMENTUM",
            EnchantmentId::Corrupted => "CORRUPTED",
            EnchantmentId::Favored => "FAVORED",
            EnchantmentId::Vigorous => "VIGOROUS",
            EnchantmentId::Nimble => "NIMBLE",
            EnchantmentId::Spiral => "SPIRAL",
            EnchantmentId::Glam => "GLAM",
            EnchantmentId::Adroit => "ADROIT",
            EnchantmentId::Swift => "SWIFT",
            EnchantmentId::Sown => "SOWN",
            EnchantmentId::Imbued => "IMBUED",
            EnchantmentId::Slither => "SLITHER",
            EnchantmentId::SlumberingEssence => "SLUMBERING_ESSENCE",
            EnchantmentId::PerfectFit => "PERFECT_FIT",
            EnchantmentId::Clone => "CLONE",
            EnchantmentId::Inky => "INKY",
        };
        lookup_id(&self.enchantment_map, entry, MAX_ENCHANTMENT_ID_VOCAB)
    }

    #[inline]
    pub fn affliction_id(&self, ak: CardAfflictionKind) -> i32 {
        let entry = match ak {
            CardAfflictionKind::Bound => "BOUND",
            CardAfflictionKind::Devoured => "DEVOURED",
            CardAfflictionKind::Entangled => "ENTANGLED",
            CardAfflictionKind::Galvanized => "GALVANIZED",
            CardAfflictionKind::Hexed => "HEXED",
            CardAfflictionKind::Ringing => "RINGING",
            CardAfflictionKind::Smog => "SMOG",
            CardAfflictionKind::Weighted => "WEIGHTED",
            CardAfflictionKind::Tainted => "TAINTED",
        };
        lookup_id(&self.affliction_map, entry, MAX_AFFLICTION_ID_VOCAB)
    }

    #[inline]
    pub fn character_id(&self, cid: Option<CharacterId>) -> i32 {
        let entry = match cid {
            Some(CharacterId::Ironclad) | None => "IRONCLAD",
            Some(CharacterId::Silent) => "SILENT",
            Some(CharacterId::Defect) => "DEFECT",
            Some(CharacterId::Regent) => "REGENT",
            Some(CharacterId::Necrobinder) => "NECROBINDER",
            Some(CharacterId::Fool) => "FOOL",
        };
        lookup_id(&self.character_map, entry, MAX_CHARACTER_ID_VOCAB)
    }

    #[inline]
    pub fn orb_id(&self, orb: Orb) -> i32 {
        let entry = match orb {
            Orb::Empty => return 0,
            Orb::Lightning => "LIGHTNING_ORB",
            Orb::Frost => "FROST_ORB",
            Orb::Dark { .. } => "DARK_ORB",
            Orb::Plasma => "PLASMA_ORB",
            Orb::Glass { .. } => "GLASS_ORB",
        };
        lookup_id(&self.orb_map, entry, MAX_ORB_ID_VOCAB)
    }

    #[inline]
    pub fn card_entry(&self, cid: CardId) -> &str {
        self.card_entry_table
            .get(&cid)
            .map_or_else(|| cid.to_python_name(), String::as_str)
    }

    #[inline]
    pub fn card_id_by_entry(&self, entry: &str) -> i32 {
        if entry.is_empty() {
            return 0;
        }
        let canon = to_upper_snake(entry);
        lookup_id(&self.cards_raw_map, &canon, MAX_CARD_ID_VOCAB)
    }

    #[inline]
    #[allow(dead_code)]
    pub fn relic_id_default_display_amount(&self, rid: RelicId) -> i32 {
        self.relic_id_default_disp_table.get(&rid).copied().unwrap_or(0)
    }

    #[inline]
    pub fn relic_id_by_entry(&self, entry: &str) -> i32 {
        if entry.is_empty() {
            return 0;
        }
        let canon = to_upper_snake(entry);
        lookup_id(&self.relics_raw_map, &canon, MAX_RELIC_ID_VOCAB)
    }

    #[inline]
    pub fn potion_id_by_entry(&self, entry: &str) -> i32 {
        if entry.is_empty() {
            return 0;
        }
        let canon = to_upper_snake(entry);
        lookup_id(&self.potions_raw_map, &canon, MAX_POTION_ID_VOCAB)
    }

    #[inline]
    pub fn enchantment_id_by_entry(&self, entry: &str) -> i32 {
        if entry.is_empty() {
            return 0;
        }
        let canon = to_upper_snake(entry);
        lookup_id(&self.enchantment_map, &canon, MAX_ENCHANTMENT_ID_VOCAB)
    }

    #[inline]
    pub fn event_id(&self, entry: Option<&str>) -> i32 {
        match entry {
            Some(s) if !s.is_empty() => {
                let canon = to_upper_snake(s);
                lookup_id(&self.event_map, &canon, MAX_EVENT_ID_VOCAB)
            }
            _ => 0,
        }
    }

    #[inline]
    pub fn rest_option_id(&self, entry: Option<&str>) -> i32 {
        match entry {
            Some(s) if !s.is_empty() => {
                let canon = to_upper_snake(s);
                lookup_id(&self.rest_option_map, &canon, MAX_REST_OPTION_ID_VOCAB)
            }
            _ => 0,
        }
    }
}

fn resolve_power_meta(
    pk: PowerKind,
    powers_vocab: &HashMap<String, i32>,
    power_raw_map: &HashMap<String, PowerModelMeta>,
) -> PowerModelMeta {
    let base = to_upper_snake(pk.python_name());
    let with_suffix = if base.ends_with("_POWER") {
        base.clone()
    } else {
        format!("{base}_POWER")
    };

    if let Some(&pm) = power_raw_map.get(&with_suffix) {
        return pm;
    }
    if let Some(&pm) = power_raw_map.get(&base) {
        return pm;
    }

    let is_debuff = sts2_core::afflictions::classify(pk).is_debuff();
    let vid = lookup_id(powers_vocab, &with_suffix, MAX_POWER_ID_VOCAB);
    PowerModelMeta {
        vocab_id: vid,
        stack_type_norm: 1.0,
        stack_type_norm_neg: 1.0,
        debuff_pos: is_debuff,
        debuff_zero: is_debuff,
        debuff_neg: is_debuff,
        is_secondary_enemy: pk == PowerKind::Minion,
        stops_combat_ending: matches!(pk, PowerKind::Adaptable | PowerKind::Reattach),
    }
}
