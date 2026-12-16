//! Macro v11 (`2488 -> 102`) Rust Observation Encoder, Action Decoder & Rayon Vectorized Env.
//!
//! Faithfully ports `src/Sts2HeadlessRunner/MacroObsEncoderV10.cs` (v11 2,488-float layout)
//! and `src/Sts2HeadlessRunner/MacroRunSession.cs` (102-action Macro space, auto-advance rules,
//! and Macro reward shaping) onto `sts2-rs` pinned strictly to `GameVersion::V0_111_0`
//! across all 5 v0.111.1 characters (`Ironclad`, `Silent`, `Defect`, `Regent`, `Necrobinder`).

#![allow(clippy::pedantic, clippy::too_many_arguments, clippy::too_many_lines)]

use std::collections::VecDeque;
use std::fs;
use std::sync::{Arc, Mutex};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use rand::{RngCore, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;
use serde::Deserialize;
use smallvec::SmallVec;

use sts2_content::cards::dispatch as card_dispatch;
use sts2_content::cards::preview::raw_calculated_value;
use sts2_core::cards::{
    Card, CardId, CardTag, CardType, EnchantmentId, KeywordOverride, VarKey,
};
use sts2_core::enchantment_hooks::{
    enchant_block_additive, enchant_damage_additive_for, enchant_damage_multiplicative_x100,
};
use sts2_core::events::{EventId, EventOptionInfo, EventVar};
use sts2_core::hooks::ValueProps;
use sts2_core::map::{ActMap, MapCoord, MapPoint, MapPointType};
use sts2_core::potions::PotionKind;
use sts2_core::relics::RelicId;
use sts2_core::run_manager::{Phase, RunAction, RunManager};
use sts2_core::runstate::{RestSiteOption, RoomType, RunState};
use sts2_core::shop::{is_shop_entry_available, ShopCardEntry};
use sts2_core::{
    apply as core_apply, creature_by_id, legal_actions as core_legal_actions,
    lookup_card_rarity_rank, lookup_card_removable, powers::PowerKind, Action, CardUid, ChoiceKind,
    CombatState, GameVersion, MonsterKind,
};

use crate::mind_combat_v11::{
    active_enchantment_of, apply_v11_action_to_combat, card_replay_count, clamp_scalar,
    compute_dry_run_consequences_v13, drain_auto_choices, encode_combat_v11_and_mask,
    reconcile_run_manager_combat_end, target_type_int_to_norm_v11, total_alive_enemy_hp,
    CharSpec, RunContextView, ACTION_DIM as COMBAT_ACTION_DIM, CARD_STRIDE_V11,
    DRY_RUN_FEAT_DIM_V13, HAND_ACTION_COUNT, MAX_POTION_SLOTS, MAX_RELIC_SLOTS,
    MAX_TURNS_PER_COMBAT, OBS_DIM_V11 as COMBAT_OBS_DIM_V11, RELIC_STRIDE,
};
use crate::mind_vocab::{fnv1a_utf16, CardModelMeta, MindVocab};
use crate::run_manager::PyRunManager;

// ============================================================================
// Macro v11 Action & Observation Constants (Must match MacroObsEncoderV10.cs)
// ============================================================================

pub const ACTION_MAP_BRANCH_0: usize = 0;
pub const MAX_MAP_BRANCHES: usize = 6; // 0..5

pub const ACTION_CARD_REWARD_PICK_0: usize = 6;
pub const MAX_CARD_REWARD_OPTIONS: usize = 4; // 6..9
pub const ACTION_CARD_REWARD_SKIP: usize = 10;
pub const ACTION_CARD_REWARD_ALT: usize = 11;

pub const ACTION_REST_OPTION_0: usize = 12;
pub const MAX_REST_OPTIONS: usize = 6; // 12..17

pub const ACTION_SHOP_BUY_CARD_0: usize = 18;
pub const MAX_SHOP_CARDS: usize = 7; // 18..24 (0..4 character + 5..6 colorless)
pub const ACTION_SHOP_BUY_RELIC_0: usize = 25;
pub const MAX_SHOP_RELICS: usize = 3; // 25..27
pub const ACTION_SHOP_BUY_POTION_0: usize = 28;
pub const MAX_SHOP_POTIONS: usize = 3; // 28..30
pub const ACTION_SHOP_REMOVE_CARD: usize = 31;
pub const ACTION_SHOP_LEAVE: usize = 32;

pub const ACTION_EVENT_OPTION_0: usize = 33;
pub const MAX_EVENT_OPTIONS: usize = 8; // 33..40

pub const ACTION_DECK_SELECT_SLOT_0: usize = 41;
pub const MAX_DECK_SLOTS: usize = 48; // 41..88
pub const ACTION_DECK_SELECT_CANCEL: usize = 89;

pub const ACTION_TREASURE_TAKE: usize = 90;
pub const ACTION_TREASURE_SKIP: usize = 91;

pub const ACTION_USE_POTION_0: usize = 92; // 92..96
pub const ACTION_DISCARD_POTION_0: usize = 97; // 97..101

pub const MACRO_ACTION_DIM: usize = 102;

// Observation Offsets (Macro v11 = 2488 floats)
pub const GLOBAL_OFFSET: usize = 0;
pub const GLOBAL_DIM: usize = 44; // 0..43

pub const DECK_OFFSET_V11: usize = GLOBAL_OFFSET + GLOBAL_DIM; // 44
pub const DECK_DIM_V11: usize = MAX_DECK_SLOTS * CARD_STRIDE_V11; // 1632 (44..1675)

pub const CARD_REWARD_OFFSET_V11: usize = DECK_OFFSET_V11 + DECK_DIM_V11; // 1676
pub const CARD_REWARD_DIM_V11: usize = MAX_CARD_REWARD_OPTIONS * CARD_STRIDE_V11; // 136 (1676..1811)

pub const SHOP_CARDS_OFFSET_V11: usize = CARD_REWARD_OFFSET_V11 + CARD_REWARD_DIM_V11; // 1812
pub const SHOP_CARDS_DIM_V11: usize = MAX_SHOP_CARDS * CARD_STRIDE_V11; // 238 (1812..2049)

pub const RELICS_DIM: usize = MAX_RELIC_SLOTS * RELIC_STRIDE; // 140
pub const RELICS_OFFSET_V11: usize = SHOP_CARDS_OFFSET_V11 + SHOP_CARDS_DIM_V11; // 2050..2189

pub const MACRO_POTION_STRIDE: usize = 4;
pub const POTIONS_DIM: usize = MAX_POTION_SLOTS * MACRO_POTION_STRIDE; // 20
pub const POTIONS_OFFSET_V11: usize = RELICS_OFFSET_V11 + RELICS_DIM; // 2190..2209

pub const MAP_STRIDE: usize = 18;
pub const MAP_DIM: usize = MAX_MAP_BRANCHES * MAP_STRIDE; // 108
pub const MAP_OFFSET_V11: usize = POTIONS_OFFSET_V11 + POTIONS_DIM; // 2210..2317

pub const CARD_REWARD_ALT_DIM: usize = 4;
pub const CARD_REWARD_ALT_OFFSET_V11: usize = MAP_OFFSET_V11 + MAP_DIM; // 2318..2321

pub const SHOP_EXTRA_OFFSET_V11: usize = CARD_REWARD_ALT_OFFSET_V11 + CARD_REWARD_ALT_DIM; // 2322
pub const SHOP_CARD_META_STRIDE: usize = 4;
pub const SHOP_CARD_META_OFFSET_V11: usize = SHOP_EXTRA_OFFSET_V11; // 2322..2349 (28)
pub const SHOP_RELIC_STRIDE: usize = 4;
pub const SHOP_RELICS_OFFSET_V11: usize =
    SHOP_CARD_META_OFFSET_V11 + MAX_SHOP_CARDS * SHOP_CARD_META_STRIDE; // 2350..2361 (12)
pub const SHOP_POTION_STRIDE: usize = 4;
pub const SHOP_POTIONS_OFFSET_V11: usize =
    SHOP_RELICS_OFFSET_V11 + MAX_SHOP_RELICS * SHOP_RELIC_STRIDE; // 2362..2373 (12)
pub const SHOP_REMOVAL_OFFSET_V11: usize =
    SHOP_POTIONS_OFFSET_V11 + MAX_SHOP_POTIONS * SHOP_POTION_STRIDE; // 2374..2376 (3)
pub const SHOP_EXTRA_DIM: usize = (MAX_SHOP_CARDS * SHOP_CARD_META_STRIDE)
    + (MAX_SHOP_RELICS * SHOP_RELIC_STRIDE)
    + (MAX_SHOP_POTIONS * SHOP_POTION_STRIDE)
    + 3; // 55

pub const REST_STRIDE: usize = 5;
pub const REST_DIM: usize = MAX_REST_OPTIONS * REST_STRIDE; // 30
pub const REST_OFFSET_V11: usize = SHOP_EXTRA_OFFSET_V11 + SHOP_EXTRA_DIM; // 2377..2406

pub const EVENT_STRIDE: usize = 9;
pub const EVENT_DIM: usize = MAX_EVENT_OPTIONS * EVENT_STRIDE; // 72
pub const EVENT_OFFSET_V11: usize = REST_OFFSET_V11 + REST_DIM; // 2407..2478

pub const CHARACTER_ID_OFFSET_V11: usize = EVENT_OFFSET_V11 + EVENT_DIM; // 2479
pub const RESERVED_MACRO_OFFSET_V11: usize = CHARACTER_ID_OFFSET_V11 + 1; // 2480
pub const RESERVED_MACRO_DIM_V11: usize = 8; // 2480..2487
pub const DECK_STARTER_BASIC_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 2; // 2482
pub const DECK_BLOCK_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 3; // 2483
pub const DECK_EXHAUST_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 4; // 2484
pub const DECK_DRAW_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 5; // 2485
pub const DECK_POWER_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 6; // 2486
pub const DECK_ZERO_COST_ATTACK_COUNT_OFFSET_V11: usize = RESERVED_MACRO_OFFSET_V11 + 7; // 2487
pub const MACRO_OBS_DIM_V11: usize = RESERVED_MACRO_OFFSET_V11 + RESERVED_MACRO_DIM_V11; // 2488

// Step type byte values (must match sts2_macro_env.py)
pub const STEP_TYPE_COMBAT: u8 = 0;
pub const STEP_TYPE_CARD_REWARD: u8 = 1;
pub const STEP_TYPE_MAP: u8 = 2;
pub const STEP_TYPE_REST_SITE: u8 = 3;
pub const STEP_TYPE_EVENT: u8 = 4;
pub const STEP_TYPE_SHOP: u8 = 5;
pub const STEP_TYPE_DECK_SELECT: u8 = 6;
pub const STEP_TYPE_OTHER: u8 = 7;
pub const STEP_TYPE_TREASURE: u8 = 8;
pub const STEP_TYPE_POTION_MANAGE: u8 = 9;

// Episode guards from MacroRunSession.cs
pub const MAX_MACRO_STEPS_PER_EPISODE: u32 = 350;
pub const MAX_FLOORS_PER_EPISODE: i32 = 60;
pub const MAX_SHOP_STEPS_PER_VISIT: u32 = 8;
pub const MACRO_PRIV_DIM_V12: usize = 32;

const BLOCK_SYNERGY_ENTRIES: &[&str] = &[
    "FEEL_NO_PAIN",
    "BARRICADE",
    "STONE_ARMOR",
    "AFTERIMAGE",
    "METALLICIZE",
    "JUGGERNAUT",
    "RAGE",
];

const EXHAUST_SYNERGY_ENTRIES: &[&str] = &[
    "TRUE_GRIT",
    "BURNING_PACT",
    "SECOND_WIND",
    "FEEL_NO_PAIN",
    "DARK_EMBRACE",
    "FIEND_FIRE",
    "CORRUPTION",
    "HAVOC",
    "SEVER_SOUL",
    "PACTS_END",
    "ASHEN_STRIKE",
    "BRAND",
    "PURITY",
];

const DRAW_SYNERGY_ENTRIES: &[&str] = &[
    "DARK_EMBRACE",
    "BRUTALITY",
    "EVOLVE",
    "TOOLS_OF_THE_TRADE",
    "MACHINE_LEARNING",
    "CENTENNIAL_PUZZLE",
];

/// Terminal episode record returned to Python on episode completion:
/// `(env_idx, boss_win, floors_reached, combats_won, last_combat_turn, player_hp, player_max_hp, total_enemy_hp, terminated, truncated)`
pub type MacroDoneRecord = (
    usize,
    bool,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
    bool,
    bool,
);

#[inline]
fn assert_v0111_rm(rm: &RunManager) -> Result<(), String> {
    if rm.game_version != GameVersion::V0_111_0
        || rm.run_state.game_version != GameVersion::V0_111_0
    {
        return Err(format!(
            "Macro v11 bridge strictly requires GameVersion::V0_111_0, got rm={:?}, rs={:?}",
            rm.game_version, rm.run_state.game_version
        ));
    }
    Ok(())
}

// ============================================================================
// Card, Relic, Potion & Deck Helpers (Exact MacroObsEncoderV10.cs Parity)
// ============================================================================

#[inline]
fn card_rarity_rank_v0111(cid: CardId) -> u8 {
    lookup_card_rarity_rank().map_or(0, |f| f(cid, GameVersion::V0_111_0))
}

#[inline]
fn is_card_rare(cid: CardId) -> bool {
    card_rarity_rank_v0111(cid) == 4
}

#[inline]
fn is_starter_strike_or_defend(card: &Card, vocab: &MindVocab) -> bool {
    let rank = card_rarity_rank_v0111(card.card_id);
    if rank != 0 && rank != 1 {
        return false;
    }
    if card.tags.contains(CardTag::Strike) || card.tags.contains(CardTag::Defend) {
        return rank == 1 || {
            let entry = vocab.card_entry(card.card_id);
            entry.starts_with("STRIKE_") || entry.starts_with("DEFEND_")
        };
    }
    let entry = vocab.card_entry(card.card_id);
    entry.starts_with("STRIKE_") || entry.starts_with("DEFEND_")
}

#[inline]
fn is_card_removable_macro(card: &Card, cm: &CardModelMeta) -> bool {
    if let Some(pred) = lookup_card_removable() {
        return pred(card);
    }
    let kw_bits = if card.upgraded { cm.upg_kw_mask } else { cm.kw_mask };
    let eternal = (kw_bits & (1 << 6)) != 0
        || card.has_enchantment(EnchantmentId::TezcatarasEmber)
        || card
            .keyword_override
            .is_some_and(|ko| ko.contains(KeywordOverride::ETERNAL));
    cm.is_removable && !eternal && card.card_type != CardType::Quest
}

#[inline]
fn has_removable_deck_card(rs: &RunState, vocab: &MindVocab) -> bool {
    rs.master_deck
        .iter()
        .any(|c| is_card_removable_macro(c, &vocab.card_meta(c.card_id)))
}

#[inline]
fn out_of_combat_resolved_cost(card: &Card, cm: &CardModelMeta) -> i32 {
    let costs_x = if card.upgraded { cm.upg_costs_x } else { cm.costs_x };
    if costs_x {
        return -1;
    }
    let meta_base = if card.upgraded {
        cm.upg_base_cost
    } else {
        cm.base_cost
    };
    let pod_cost = i32::from(card.base_cost());
    // Unplayable cards carry negative cost in metadata (`-1` / `-2`).
    if meta_base < 0 {
        return meta_base;
    }
    // Real master-deck / rolled cards populate `card.cost`; pod_defaults sentinel is 0 unless set.
    let base = if card.has_enchantment(EnchantmentId::TezcatarasEmber) {
        0
    } else if card.uid.get() != u32::MAX - 1 && (pod_cost != 0 || meta_base == 0) {
        pod_cost
    } else {
        meta_base
    };
    base
}

#[inline]
fn are_equivalent_deck_cards(vocab: &MindVocab, a: &Card, b: &Card) -> bool {
    if a.card_id != b.card_id || a.upgraded != b.upgraded {
        return false;
    }
    let cm = vocab.card_meta(a.card_id);
    if out_of_combat_resolved_cost(a, &cm) != out_of_combat_resolved_cost(b, &cm) {
        return false;
    }
    if card_replay_count(a) != card_replay_count(b) {
        return false;
    }
    let ench_a = active_enchantment_of(a);
    let ench_b = active_enchantment_of(b);
    if ench_a != ench_b {
        return false;
    }
    let aff_a = a.affliction.map(|x| (x.kind, x.stacks));
    let aff_b = b.affliction.map(|x| (x.kind, x.stacks));
    aff_a == aff_b
}

fn build_offered_card(
    cid: CardId,
    upgraded: bool,
    enchantments: Option<&sts2_core::cards::CardEnchantments>,
) -> Card {
    let mut card = sts2_core::build_card_for_version(cid, upgraded, GameVersion::V0_111_0)
        .unwrap_or_else(|| Card {
            uid: CardUid::new(u32::MAX - 1).expect("non-zero"),
            card_id: cid,
            upgraded,
            ..Card::pod_defaults()
        });
    if let Some(enchs) = enchantments {
        card.enchantments = *enchs;
    }
    card
}

/// Encode a 34-float v11 card token out of combat (`computeLiveHooks = false`, `cs = null`),
/// matching `ObsEncoderV10.EncodeCardToken(..., cs: null, computeLiveHooks: false, isV11: true)`.
fn encode_macro_card_token_v11(
    dummy_cs: &CombatState,
    vocab: &MindVocab,
    card: &Card,
    buf: &mut [f32],
    offset: usize,
    is_selectable: bool,
    copies_count: i32,
) {
    let cm = vocab.card_meta(card.card_id);
    let upg = card.upgraded;
    let kw_bits = if upg { cm.upg_kw_mask } else { cm.kw_mask };
    let active_ench = active_enchantment_of(card);

    let dmg_props = ValueProps(u32::from(cm.dmg_props));
    let is_powered_dmg = dmg_props.is_powered();

    let raw_dmg: f32 = if cm.has_calc_dmg {
        raw_calculated_value(dummy_cs, card, None)
            .map(|v| v as f32)
            .unwrap_or_else(|| if upg { cm.upg_dmg_base } else { cm.dmg_base })
    } else if cm.dmg_base == 0.0 && cm.upg_dmg_base == 0.0 {
        0.0
    } else if card.base_damage > 0 {
        card.base_damage as f32
    } else if upg {
        cm.upg_dmg_base
    } else {
        cm.dmg_base
    };

    let powered_dmg = if raw_dmg <= 0.0 {
        0.0
    } else {
        let add = enchant_damage_additive_for(card, is_powered_dmg, GameVersion::V0_111_0) as f32;
        let mul = enchant_damage_multiplicative_x100(card, is_powered_dmg) as f32 / 100.0;
        ((raw_dmg + add) * mul).max(0.0)
    };

    let raw_blk: f32 = if cm.has_calc_blk {
        raw_calculated_value(dummy_cs, card, None)
            .map(|v| v as f32)
            .unwrap_or_else(|| if upg { cm.upg_blk_base } else { cm.blk_base })
    } else if cm.blk_base == 0.0 && cm.upg_blk_base == 0.0 {
        0.0
    } else {
        let mut b = if card.base_block > 0 {
            card.base_block as f32
        } else if upg {
            cm.upg_blk_base
        } else {
            cm.blk_base
        };
        if card.card_id == CardId::GeneticAlgorithm {
            b += card.combat_var(VarKey::GeneticAlgorithmBlock) as f32;
        }
        b
    };

    let powered_blk = if raw_blk <= 0.0 {
        0.0
    } else {
        (raw_blk + enchant_block_additive(card) as f32).max(0.0)
    };

    let mut repeats = if cm.has_calc_repeat {
        raw_calculated_value(dummy_cs, card, None)
            .map(|v| v as f32)
            .unwrap_or_else(|| if upg { cm.upg_repeat } else { cm.repeat })
    } else if upg {
        cm.upg_repeat
    } else {
        cm.repeat
    };
    if powered_dmg > 0.0 && repeats < 1.0 {
        repeats = 1.0;
    }

    let cards_draw = if cm.has_calc_cards {
        raw_calculated_value(dummy_cs, card, None)
            .map(|v| v as f32)
            .unwrap_or_else(|| if upg { cm.upg_cards } else { cm.cards })
    } else if upg {
        cm.upg_cards
    } else {
        cm.cards
    };

    let energy_gain = if upg { cm.upg_energy } else { cm.energy };
    let hp_loss = if upg { cm.upg_hp_loss } else { cm.hp_loss };

    let costs_x = if upg { cm.upg_costs_x } else { cm.costs_x };
    let raw_meta_base_cost = if upg { cm.upg_base_cost } else { cm.base_cost };
    let base_cost = if costs_x {
        -1
    } else if raw_meta_base_cost >= 0 && card.has_enchantment(EnchantmentId::TezcatarasEmber) {
        0
    } else {
        raw_meta_base_cost
    };
    let resolved_cost = out_of_combat_resolved_cost(card, &cm);

    let cost_norm = if costs_x {
        -1.0
    } else if resolved_cost < 0 {
        -0.5
    } else {
        clamp_scalar(resolved_cost as f32 / 5.0, 0.0, 10.0)
    };
    let cost_delta_norm = if !costs_x && resolved_cost >= 0 && base_cost >= 0 {
        clamp_scalar((resolved_cost - base_cost) as f32 / 5.0, -2.0, 2.0)
    } else {
        0.0
    };

    let target_type_int = if upg { cm.upg_target_type } else { cm.target_type };
    let target_norm = target_type_int_to_norm_v11(target_type_int);

    let kw_exhaust = sts2_core::card_effects::card_exhausts_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 0)) != 0);
    let kw_ethereal = sts2_core::card_effects::card_ethereal_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 1)) != 0);
    let kw_innate = sts2_core::card_effects::card_innate_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 2)) != 0);
    let kw_retain = sts2_core::card_effects::card_retain_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 3)) != 0);
    let kw_unplayable = sts2_core::card_effects::card_unplayable_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 4)) != 0);
    let kw_sly = sts2_core::card_effects::card_sly_in(card.card_id, GameVersion::V0_111_0)
        || (kw_bits & (1 << 5)) != 0;
    let kw_eternal = (kw_bits & (1 << 6)) != 0
        || card.has_enchantment(EnchantmentId::TezcatarasEmber)
        || card
            .keyword_override
            .is_some_and(|ko| ko.contains(KeywordOverride::ETERNAL));
    let is_removable = is_card_removable_macro(card, &cm);

    let upg_level = u32::from(upg) + u32::from(card.extra_upgrades);
    let card_type_int = if cm.card_type > 0 {
        cm.card_type
    } else {
        match card.card_type {
            CardType::Attack => 1,
            CardType::Skill => 2,
            CardType::Power => 3,
            CardType::Status => 4,
            CardType::Curse => 5,
            CardType::Quest => 6,
        }
    };

    buf[offset + 0] = cm.vocab_id as f32;
    buf[offset + 1] = active_ench.map_or(0.0, |(eid, _)| vocab.enchantment_id(eid) as f32);
    buf[offset + 2] = card
        .affliction
        .map_or(0.0, |aff| vocab.affliction_id(aff.kind) as f32);
    buf[offset + 3] = 1.0;
    buf[offset + 4] = if upg { 1.0 } else { 0.0 };
    buf[offset + 5] = clamp_scalar(upg_level as f32 / 3.0, 0.0, 5.0);
    buf[offset + 6] = if costs_x { 1.0 } else { 0.0 };
    buf[offset + 7] = if is_selectable { 1.0 } else { 0.0 };
    buf[offset + 8] = if kw_exhaust { 1.0 } else { 0.0 };
    buf[offset + 9] = if kw_ethereal { 1.0 } else { 0.0 };
    buf[offset + 10] = if kw_innate { 1.0 } else { 0.0 };
    buf[offset + 11] = if kw_retain { 1.0 } else { 0.0 };
    buf[offset + 12] = if kw_unplayable { 1.0 } else { 0.0 };
    buf[offset + 13] = if kw_sly { 1.0 } else { 0.0 };
    buf[offset + 14] = if kw_eternal { 1.0 } else { 0.0 };
    buf[offset + 15] = if is_removable { 1.0 } else { 0.0 };
    buf[offset + 16] = clamp_scalar(card_type_int as f32 / 6.0, 0.0, 2.0);
    buf[offset + 17] = active_ench.map_or(0.0, |(_, amt)| {
        clamp_scalar(amt.max(1) as f32 / 10.0, 0.0, 5.0)
    });
    buf[offset + 18] = card.affliction.map_or(0.0, |aff| {
        clamp_scalar(i32::from(aff.stacks).max(1) as f32 / 10.0, 0.0, 5.0)
    });
    buf[offset + 19] = target_norm;
    buf[offset + 20] = clamp_scalar(powered_dmg / 30.0, 0.0, 20.0);
    buf[offset + 21] = clamp_scalar(powered_blk / 30.0, 0.0, 20.0);
    buf[offset + 22] = clamp_scalar(repeats / 5.0, 0.0, 10.0);
    buf[offset + 23] = clamp_scalar(cards_draw / 5.0, 0.0, 5.0);
    buf[offset + 24] = clamp_scalar(energy_gain / 3.0, 0.0, 5.0);
    buf[offset + 25] = clamp_scalar(hp_loss / 10.0, 0.0, 5.0);
    buf[offset + 26] = clamp_scalar(card_replay_count(card) as f32 / 3.0, 0.0, 3.0);
    buf[offset + 27] = cost_norm;
    buf[offset + 28] = cost_delta_norm;
    buf[offset + 29] = clamp_scalar(copies_count as f32 / 5.0, 0.0, 10.0);

    let has_star_x = if upg {
        cm.upg_has_star_cost_x
    } else {
        cm.has_star_cost_x
    };
    let star_cost = if has_star_x {
        0
    } else if upg {
        cm.upg_star_cost.max(0)
    } else {
        cm.star_cost.max(0)
    };
    buf[offset + 30] = if !has_star_x && star_cost > 0 {
        clamp_scalar(star_cost as f32 / 5.0, 0.0, 10.0)
    } else {
        0.0
    };
    buf[offset + 31] = if has_star_x { 1.0 } else { 0.0 };
    buf[offset + 32] = 0.0;
    buf[offset + 33] = 0.0;
}

/// Encode owned relics on `RunManager` (`28 x 5 = 140` floats) matching `ObsEncoderV10.EncodeRelicTokens`.
fn encode_run_relic_tokens_v11(
    rm: &RunManager,
    vocab: &MindVocab,
    buf: &mut [f32],
    base_offset: usize,
    slot_cap: usize,
) {
    let rs = &rm.run_state;
    let mut written = 0usize;
    for &rid in &rs.relics {
        if written >= slot_cap {
            break;
        }
        if rs.melted_relics.contains(&rid) {
            continue;
        }
        let raw_counter = rs.relic_counters.get(&rid).copied().unwrap_or(0);
        let mut is_active = false;
        let mut is_disabled = false;
        let mut is_used_up = false;

        let disp = match rid {
            RelicId::PenNib
            | RelicId::Nunchaku
            | RelicId::TuningFork
            | RelicId::GalacticDust => {
                let c = raw_counter.rem_euclid(10);
                if c == 9 {
                    is_active = true;
                }
                c
            }
            RelicId::Kusarigama | RelicId::LetterOpener => {
                let c = raw_counter.rem_euclid(3);
                if c == 2 {
                    is_active = true;
                }
                c
            }
            RelicId::HappyFlower
            | RelicId::FishingRod
            | RelicId::Kunai
            | RelicId::Shuriken
            | RelicId::OrnamentalFan => raw_counter.rem_euclid(3),
            RelicId::JossPaper => {
                let c = raw_counter.rem_euclid(5);
                if c == 4 {
                    is_active = true;
                }
                c
            }
            RelicId::FakeHappyFlower | RelicId::BookOfFiveRings => raw_counter.rem_euclid(5),
            RelicId::IronClub => {
                let c = raw_counter.rem_euclid(4);
                if c == 3 {
                    is_active = true;
                }
                c
            }
            RelicId::PollinousCore => raw_counter.rem_euclid(4),
            RelicId::LastingCandy => raw_counter.rem_euclid(2),
            RelicId::PumpkinCandle => {
                if raw_counter <= 0 {
                    is_disabled = true;
                }
                raw_counter.max(0)
            }
            RelicId::Girya
            | RelicId::Pendulum
            | RelicId::Metronome => raw_counter.max(0),
            RelicId::Pocketwatch => raw_counter & 0xFF,
            RelicId::PaelsFlesh => rm
                .combat
                .as_ref()
                .map(|c| i32::from(c.turn_number()))
                .or_else(|| rs.last_combat_turn_number.map(i32::from))
                .unwrap_or(1),
            RelicId::StoneCalendar | RelicId::PaelsLegion => -1,
            RelicId::PaelsWing => i32::try_from(rs.pael_sacrificed_count() % 2).unwrap_or(0),
            RelicId::PaelsTooth => {
                let n = i32::try_from(rs.paels_tooth_stored.len()).unwrap_or(0);
                if n == 0 && !rs.pending_removal_paels_tooth {
                    is_disabled = true;
                }
                n
            }
            RelicId::SwordOfStone => (5 - raw_counter).max(0),
            RelicId::SilverCrucible => {
                let used = raw_counter & 0xFF;
                let chests = (raw_counter >> 8) & 0xFF;
                if used >= 3 && chests > 0 {
                    is_used_up = true;
                    is_disabled = true;
                }
                (3 - used).max(0)
            }
            RelicId::ToyBox => {
                let seen = raw_counter.max(0);
                if seen >= 15 {
                    is_used_up = true;
                    is_disabled = true;
                }
                seen.rem_euclid(3)
            }
            RelicId::WongosMysteryTicket => {
                if (0..5).contains(&raw_counter) {
                    5 - raw_counter
                } else {
                    is_used_up = true;
                    is_disabled = true;
                    0
                }
            }
            RelicId::WingedBoots => {
                let used = i32::try_from(rs.winged_boots_off_path_used).unwrap_or(0);
                if used >= 3 {
                    is_used_up = true;
                    is_disabled = true;
                }
                (3 - used).max(0)
            }
            RelicId::EmberTea => {
                if raw_counter <= 0 {
                    is_used_up = true;
                    is_disabled = true;
                }
                raw_counter.max(0)
            }
            RelicId::BoneTea | RelicId::TeaOfDiscourtesy => {
                if raw_counter <= 0 {
                    is_used_up = true;
                    is_disabled = true;
                }
                0
            }
            RelicId::LizardTail | RelicId::MawBank | RelicId::SilkenTress => {
                if raw_counter != 0 {
                    is_used_up = true;
                    is_disabled = true;
                }
                0
            }
            RelicId::LavaRock => {
                if raw_counter != 0 {
                    is_disabled = true;
                }
                0
            }
            RelicId::VenerableTeaSet | RelicId::FakeVenerableTeaSet => {
                is_active = raw_counter > 0;
                0
            }
            RelicId::RegalPillow => {
                is_active = rs.current_room.map(|r| r.room_type)
                    == Some(sts2_core::runstate::RoomType::RestSite)
                    && !rs.rest_site_healed_in_current_room;
                0
            }
            RelicId::Pantograph => {
                is_active = rs
                    .current_act_map
                    .as_ref()
                    .zip(rs.current_room.and_then(|r| r.map_coord))
                    .is_some_and(|(act_map, coord)| {
                        act_map.boss.is_some_and(|b_idx| {
                            let boss_coord = act_map.point(b_idx).coord;
                            coord != boss_coord
                                && act_map
                                    .children_of(coord)
                                    .iter()
                                    .any(|c| c.coord == boss_coord)
                        })
                    });
                0
            }
            _ => 0,
        };

        let slot = base_offset + written * RELIC_STRIDE;
        buf[slot + 0] = vocab.relic_id(rid) as f32;
        buf[slot + 1] = clamp_scalar(disp as f32 / 10.0, -5.0, 10.0);
        buf[slot + 2] = if is_active { 1.0 } else { 0.0 };
        buf[slot + 3] = if is_disabled { 1.0 } else { 0.0 };
        buf[slot + 4] = if is_used_up { 1.0 } else { 0.0 };
        written += 1;
    }
}

/// Map `RunState.potions` + `potion_slot_indices` onto physical belt slots `0..5`.
fn physical_potion_belt(rs: &RunState) -> ([Option<(usize, PotionKind)>; MAX_POTION_SLOTS], usize) {
    let actual_slots = rs.potion_belt_cap();
    let mut out = [None; MAX_POTION_SLOTS];
    let use_indices = rs.potion_slot_indices.len() == rs.potions.len();
    for (vis_idx, &kind) in rs.potions.iter().enumerate() {
        let phys = if use_indices {
            usize::from(rs.potion_slot_indices[vis_idx])
        } else {
            vis_idx
        };
        if phys < MAX_POTION_SLOTS && phys < actual_slots && out[phys].is_none() {
            out[phys] = Some((vis_idx, kind));
        }
    }
    (out, actual_slots)
}

#[inline]
fn can_use_or_remove_potions_ooc(rm: &RunManager) -> bool {
    !(rm.phase() == Phase::Event
        && matches!(
            rm.run_state.current_event,
            Some(EventId::TheFutureOfPotions | EventId::StoneOfAllTime | EventId::RanwidTheElder)
        ))
}

#[inline]
fn is_any_time_potion_usable_ooc(
    rm: &RunManager,
    kind: PotionKind,
    allow_full_hp_heal: bool,
) -> bool {
    if !can_use_or_remove_potions_ooc(rm) || !kind.is_usable_any_time() {
        return false;
    }
    let rs = &rm.run_state;
    match kind {
        PotionKind::FoulPotion => rm.phase() == Phase::Shop && rm.shop_inventory().is_some(),
        PotionKind::EntropicBrew => rs.potions.len() < rs.potion_belt_cap(),
        PotionKind::BloodPotion | PotionKind::Ambergris => {
            allow_full_hp_heal || rs.current_hp < rs.max_hp
        }
        _ => true,
    }
}

// ============================================================================
// DeckSelect Slot Builder & Resolution Mapping
// ============================================================================

#[derive(Debug, Clone, Copy, Default)]
struct DeckSelectInfoV11 {
    is_upgrade: bool,
    is_remove: bool,
    is_transform: bool,
    is_duplicate: bool,
    is_enchant: bool,
    pending_enchantment_id: i32,
    pending_enchant_amount: i32,
    remaining_picks: i32,
    can_cancel: bool,
}

#[derive(Debug, Clone, Copy)]
enum DeckSelectPickTarget {
    ShopRemove { deck_idx: usize },
    RemoveOffer { offer_idx: usize, deck_idx: usize },
    UpgradeSub { sub_idx: usize },
    TransformSub { sub_idx: usize },
    EnchantSub { sub_idx: usize },
    SmithSub { sub_idx: usize },
    ExternalGrant { opt_idx: usize },
    BundlePick { bundle_idx: usize },
    ChooseScreenPick { opt_idx: usize },
}

#[derive(Debug, Clone)]
struct BuiltDeckSlots {
    cards: [Option<Card>; MAX_DECK_SLOTS],
    selectable: [bool; MAX_DECK_SLOTS],
    copies: [i32; MAX_DECK_SLOTS],
    pick_targets: [Option<DeckSelectPickTarget>; MAX_DECK_SLOTS],
}

impl Default for BuiltDeckSlots {
    fn default() -> Self {
        Self {
            cards: [None; MAX_DECK_SLOTS],
            selectable: [false; MAX_DECK_SLOTS],
            copies: [0; MAX_DECK_SLOTS],
            pick_targets: [None; MAX_DECK_SLOTS],
        }
    }
}
/// Exact port of `MacroObsEncoderV10.BuildDeckSlots` over `rs.master_deck`.
fn build_deck_slots_from_deck_targets(
    deck: &[Card],
    vocab: &MindVocab,
    deck_targets: &[(usize, DeckSelectPickTarget)],
) -> BuiltDeckSlots {
    let mut out = BuiltDeckSlots::default();
    let cap = MAX_DECK_SLOTS;

    if deck_targets.is_empty() {
        if deck.len() <= cap {
            for (i, c) in deck.iter().enumerate() {
                out.cards[i] = Some(*c);
                out.copies[i] = 1;
            }
            return out;
        }
        let mut n_written = 0usize;
        for c in deck {
            if let Some(eq_idx) = (0..n_written).find(|&k| {
                out.cards[k]
                    .as_ref()
                    .is_some_and(|prev| are_equivalent_deck_cards(vocab, prev, c))
            }) {
                out.copies[eq_idx] += 1;
            } else if n_written < cap {
                out.cards[n_written] = Some(*c);
                out.copies[n_written] = 1;
                n_written += 1;
            }
        }
        return out;
    }

    let find_target = |deck_idx: usize| -> Option<DeckSelectPickTarget> {
        deck_targets
            .iter()
            .find_map(|&(di, tgt)| (di == deck_idx).then_some(tgt))
    };

    if deck.len() <= cap {
        for (i, c) in deck.iter().enumerate() {
            out.cards[i] = Some(*c);
            out.copies[i] = 1;
            if let Some(tgt) = find_target(i) {
                out.selectable[i] = true;
                out.pick_targets[i] = Some(tgt);
            }
        }
        return out;
    }

    // Deck > 48 during DeckSelect: unique selectable archetypes first, then remaining selectable,
    // then remaining deck cards merged by equivalence.
    let mut placed_deck_indices = [false; 512];
    let mut slot = 0usize;

    for (i, c) in deck.iter().enumerate() {
        if slot >= cap {
            break;
        }
        let Some(tgt) = find_target(i) else {
            continue;
        };
        let has_eq = (0..slot).any(|k| {
            out.cards[k]
                .as_ref()
                .is_some_and(|prev| are_equivalent_deck_cards(vocab, prev, c))
        });
        if !has_eq {
            out.cards[slot] = Some(*c);
            out.selectable[slot] = true;
            out.copies[slot] = 1;
            out.pick_targets[slot] = Some(tgt);
            if i < placed_deck_indices.len() {
                placed_deck_indices[i] = true;
            }
            slot += 1;
        }
    }

    for (i, c) in deck.iter().enumerate() {
        if slot >= cap {
            break;
        }
        if i < placed_deck_indices.len() && placed_deck_indices[i] {
            continue;
        }
        let Some(tgt) = find_target(i) else {
            continue;
        };
        out.cards[slot] = Some(*c);
        out.selectable[slot] = true;
        out.copies[slot] = 1;
        out.pick_targets[slot] = Some(tgt);
        if i < placed_deck_indices.len() {
            placed_deck_indices[i] = true;
        }
        slot += 1;
    }

    for (i, c) in deck.iter().enumerate() {
        if i < placed_deck_indices.len() && placed_deck_indices[i] {
            continue;
        }
        if let Some(eq_idx) = (0..slot).find(|&k| {
            !out.selectable[k]
                && out.cards[k]
                    .as_ref()
                    .is_some_and(|prev| are_equivalent_deck_cards(vocab, prev, c))
        }) {
            out.copies[eq_idx] += 1;
        } else if slot < cap {
            out.cards[slot] = Some(*c);
            out.selectable[slot] = false;
            out.copies[slot] = 1;
            slot += 1;
        }
    }

    out
}

fn build_external_target_slots(
    deck: &[Card],
    ext_options: &[(Card, DeckSelectPickTarget)],
) -> BuiltDeckSlots {
    let mut out = BuiltDeckSlots::default();
    let mut write_idx = 0usize;
    for &(cand, tgt) in ext_options {
        if write_idx >= MAX_DECK_SLOTS {
            break;
        }
        out.cards[write_idx] = Some(cand);
        out.selectable[write_idx] = true;
        out.copies[write_idx] = 1;
        out.pick_targets[write_idx] = Some(tgt);
        write_idx += 1;
    }
    for d in deck {
        if write_idx >= MAX_DECK_SLOTS {
            break;
        }
        out.cards[write_idx] = Some(*d);
        out.selectable[write_idx] = false;
        out.copies[write_idx] = 1;
        write_idx += 1;
    }
    out
}

fn build_external_grant_slots(deck: &[Card], options: &[Card]) -> BuiltDeckSlots {
    let ext: SmallVec<[(Card, DeckSelectPickTarget); 8]> = options
        .iter()
        .enumerate()
        .map(|(opt_idx, &c)| (c, DeckSelectPickTarget::ExternalGrant { opt_idx }))
        .collect();
    build_external_target_slots(deck, &ext)
}

// ============================================================================
// Map Candidates & Full-Act BFS Lookahead (`MacroObsEncoderV10.cs:1473-1580`)
// ============================================================================

/// Collect the current `MapChoice` candidate points sorted by `(col, row)`,
/// matching `MacroRunSession.cs:1962-1966` (`currPoint.Children.OrderBy(col).ThenBy(row)`).
fn collect_map_candidates(rm: &RunManager) -> SmallVec<[MapPoint; 8]> {
    let mut out: SmallVec<[MapPoint; 8]> = SmallVec::new();
    let Some(act_map) = rm.run_state.current_act_map.as_ref() else {
        return out;
    };
    let cur = rm.run_state.current_room.and_then(|r| r.map_coord);

    let raw_children: Vec<&MapPoint> = match cur {
        Some(coord) => act_map.children_of(coord),
        None => match act_map.start {
            Some(s) => act_map.children_of(act_map.point(s).coord),
            None => Vec::new(),
        },
    };

    for p in raw_children {
        if act_map.grid.contains_key(&p.coord) && !out.iter().any(|x| x.coord == p.coord) {
            out.push(p.clone());
        }
    }

    if !out.is_empty() {
        out.sort_by_key(|p| (p.coord.col, p.coord.row));
        return out;
    }

    if let Some(boss_idx) = act_map.boss {
        let boss_pt = act_map.point(boss_idx);
        if cur != Some(boss_pt.coord) {
            out.push(boss_pt.clone());
            return out;
        }
    }
    if let Some(sb_idx) = act_map.second_boss {
        let sb_pt = act_map.point(sb_idx);
        if cur != Some(sb_pt.coord) {
            out.push(sb_pt.clone());
        }
    }
    out
}

#[inline]
fn map_coord_bit(coord: MapCoord) -> Option<(usize, u64)> {
    if coord.col < 0 || coord.col >= 16 || coord.row < 0 || coord.row >= 32 {
        return None;
    }
    let bit = ((coord.row as usize) << 4) | (coord.col as usize);
    Some((bit >> 6, 1u64 << (bit & 63)))
}

fn encode_full_act_branch_lookahead(
    act_map: &ActMap,
    spoils_coord: Option<MapCoord>,
    start_node: &MapPoint,
    buf: &mut [f32],
    base_idx: usize,
) {
    let mut visited = [0u64; 8];
    let mut queue: SmallVec<[u16; 128]> = SmallVec::new();

    for &ch_idx in &start_node.children {
        let cp = act_map.point(ch_idx);
        let is_live = act_map.grid.contains_key(&cp.coord)
            || Some(ch_idx) == act_map.boss
            || Some(ch_idx) == act_map.second_boss;
        if !is_live {
            continue;
        }
        if let Some((w, m)) = map_coord_bit(cp.coord) {
            if (visited[w] & m) != 0 {
                continue;
            }
            visited[w] |= m;
        }
        if queue.len() < 256 {
            queue.push(ch_idx);
        }
    }

    let mut elites = 0i32;
    let mut rests = 0i32;
    let mut shops = 0i32;
    let mut events = 0i32;
    let mut monsters = 0i32;
    let mut treasures = 0i32;
    let mut has_spoils = spoils_coord == Some(start_node.coord);
    let start_row = start_node.coord.row;
    let mut min_rest_dist: i32 = if start_node.point_type == MapPointType::RestSite {
        0
    } else {
        -1
    };

    let mut head = 0usize;
    while head < queue.len() {
        let pt_idx = queue[head];
        head += 1;
        let pt = act_map.point(pt_idx);
        if spoils_coord == Some(pt.coord) {
            has_spoils = true;
        }
        match pt.point_type {
            MapPointType::Elite => elites += 1,
            MapPointType::RestSite => {
                rests += 1;
                let dist = (pt.coord.row - start_row).max(1);
                if min_rest_dist < 0 || dist < min_rest_dist {
                    min_rest_dist = dist;
                }
            }
            MapPointType::Shop => shops += 1,
            MapPointType::Unknown => events += 1,
            MapPointType::Monster => monsters += 1,
            MapPointType::Treasure => treasures += 1,
            _ => {}
        }

        for &next_idx in &pt.children {
            let np = act_map.point(next_idx);
            let is_live = act_map.grid.contains_key(&np.coord)
                || Some(next_idx) == act_map.boss
                || Some(next_idx) == act_map.second_boss;
            if !is_live {
                continue;
            }
            if let Some((w, m)) = map_coord_bit(np.coord) {
                if (visited[w] & m) != 0 {
                    continue;
                }
                visited[w] |= m;
            }
            if queue.len() < 256 {
                queue.push(next_idx);
            }
        }
    }

    buf[base_idx + 0] = clamp_scalar(elites as f32 / 6.0, 0.0, 2.0);
    buf[base_idx + 1] = clamp_scalar(rests as f32 / 6.0, 0.0, 2.0);
    buf[base_idx + 2] = clamp_scalar(shops as f32 / 4.0, 0.0, 2.0);
    buf[base_idx + 3] = clamp_scalar(events as f32 / 8.0, 0.0, 2.0);
    buf[base_idx + 4] = clamp_scalar(monsters as f32 / 10.0, 0.0, 2.0);
    buf[base_idx + 5] = clamp_scalar(treasures as f32 / 2.0, 0.0, 2.0);
    buf[base_idx + 6] = if has_spoils { 1.0 } else { 0.0 };
    buf[base_idx + 7] = if min_rest_dist >= 0 {
        clamp_scalar(1.0 - (min_rest_dist as f32 / 15.0), 0.0, 1.0)
    } else {
        0.0
    };
}

// ============================================================================
// Event Option Attachment Extraction (`MacroObsEncoderV10.ExtractEventOptionAttachments`)
// ============================================================================

/// Exact HoverTip attachments (`card_id1`, `card_id2`, `enchant_id`) exposed by
/// `RelicModel.HoverTipsExcludingRelic` across `decompiled_sts2`.
fn relic_hover_tip_attachments(
    rs: &RunState,
    vocab: &MindVocab,
    relic_id: RelicId,
) -> (i32, i32, i32) {
    let mut card_id1 = 0i32;
    let mut card_id2 = 0i32;
    let mut enchant_id = 0i32;

    match relic_id {
        // Static Card HoverTip attachments
        RelicId::BiiigHug => card_id1 = vocab.card_id_by_entry("SOOT"),
        RelicId::BlessedAntler | RelicId::TeaOfDiscourtesy => {
            card_id1 = vocab.card_id_by_entry("DAZED");
        }
        RelicId::BloodSoakedRose => card_id1 = vocab.card_id_by_entry("ENTHRALLED"),
        RelicId::Byrdpip => card_id1 = vocab.card_id_by_entry("BYRD_SWOOP"),
        RelicId::CallingBell => card_id1 = vocab.card_id_by_entry("CURSE_OF_THE_BELL"),
        RelicId::Claws => card_id1 = vocab.card_id_by_entry("MAUL"),
        RelicId::CursedPearl => card_id1 = vocab.card_id_by_entry("GREED"),
        RelicId::DistinguishedCape => card_id1 = vocab.card_id_by_entry("APPARITION"),
        RelicId::DowsingRod => {
            card_id1 = vocab.card_id_by_entry("DOWSING");
            card_id2 = vocab.card_id_by_entry("ABUNDANCE");
        }
        RelicId::FuneraryMask => card_id1 = vocab.card_id_by_entry("SOUL"),
        RelicId::HeftyTablet => card_id1 = vocab.card_id_by_entry("INJURY"),
        RelicId::HelicalDart | RelicId::NinjaScroll => {
            card_id1 = vocab.card_id_by_entry("SHIV");
        }
        RelicId::JewelryBox => card_id1 = vocab.card_id_by_entry("APOTHEOSIS"),
        RelicId::NeowsSacrifice => card_id1 = vocab.card_id_by_entry("GUILTY"),
        RelicId::NeowsTorment => card_id1 = vocab.card_id_by_entry("NEOWS_FURY"),
        RelicId::PaelsHorn => card_id1 = vocab.card_id_by_entry("RELAX"),
        RelicId::PreservedFog => card_id1 = vocab.card_id_by_entry("FOLLY"),
        RelicId::RadiantPearl => card_id1 = vocab.card_id_by_entry("LUMINESCE"),
        RelicId::SereTalon => card_id1 = vocab.card_id_by_entry("WISH"),
        RelicId::Storybook => card_id1 = vocab.card_id_by_entry("BRIGHTEST_FLAME"),
        RelicId::TanxsWhistle => card_id1 = vocab.card_id_by_entry("WHISTLE"),
        // Dynamic setup-rolled Card HoverTips
        RelicId::DustyTome => {
            if let Some(cid) = rs.dusty_tome_setup_card {
                card_id1 = vocab.card_meta(cid).vocab_id;
            }
        }
        RelicId::ArchaicTooth => {
            const TRANSCEND_PAIRS: [(CardId, CardId); 5] = [
                (CardId::Bash, CardId::Break),
                (CardId::Neutralize, CardId::Suppress),
                (CardId::Unleash, CardId::Protector),
                (CardId::FallingStar, CardId::MeteorShower),
                (CardId::Dualcast, CardId::Quadcast),
            ];
            for (starter_id, ancient_id) in TRANSCEND_PAIRS {
                if let Some(deck_card) = rs.master_deck.iter().find(|c| c.card_id == starter_id) {
                    card_id1 = vocab.card_meta(starter_id).vocab_id;
                    card_id2 = vocab.card_meta(ancient_id).vocab_id;
                    if let Some((eid, _)) = active_enchantment_of(deck_card) {
                        enchant_id = vocab.enchantment_id(eid);
                    }
                    break;
                }
            }
        }
        // Static Enchantment HoverTip attachments
        RelicId::BeautifulBracelet | RelicId::WingCharm => {
            enchant_id = vocab.enchantment_id(EnchantmentId::Swift);
        }
        RelicId::ElectricShrymp => enchant_id = vocab.enchantment_id(EnchantmentId::Imbued),
        RelicId::FresnelLens => enchant_id = vocab.enchantment_id(EnchantmentId::Nimble),
        RelicId::Glitter | RelicId::SilkenTress => {
            enchant_id = vocab.enchantment_id(EnchantmentId::Glam);
        }
        RelicId::GnarledHammer => enchant_id = vocab.enchantment_id(EnchantmentId::Sharp),
        RelicId::Kifuda => enchant_id = vocab.enchantment_id(EnchantmentId::Adroit),
        RelicId::NutritiousSoup => {
            enchant_id = vocab.enchantment_id(EnchantmentId::TezcatarasEmber);
        }
        RelicId::PaelsClaw => enchant_id = vocab.enchantment_id(EnchantmentId::Goopy),
        RelicId::PaelsGrowth => enchant_id = vocab.enchantment_id(EnchantmentId::Clone),
        RelicId::PunchDagger => enchant_id = vocab.enchantment_id(EnchantmentId::Momentum),
        RelicId::RoyalStamp => enchant_id = vocab.enchantment_id(EnchantmentId::RoyallyApproved),
        RelicId::TriBoomerang => enchant_id = vocab.enchantment_id(EnchantmentId::Instinct),
        _ => {}
    }

    (card_id1, card_id2, enchant_id)
}

fn extract_event_option_attachments(
    rs: &RunState,
    vocab: &MindVocab,
    opt_idx: usize,
    opt: &EventOptionInfo,
) -> (i32, i32, i32, i32) {
    let mut relic_id = 0i32;
    let mut card_id1 = 0i32;
    let mut card_id2 = 0i32;
    let mut enchant_id = 0i32;

    match rs.current_event {
        Some(EventId::Neow) => {
            if let Some(offers) = rs.neow_offers {
                let neow_relic = match opt_idx {
                    0 => Some(offers.positive_1),
                    1 => Some(offers.positive_2),
                    2 => Some(offers.cursed),
                    _ => None,
                };
                if let Some(r) = neow_relic {
                    relic_id = vocab.relic_id_by_entry(r.snake_case_id());
                    if let Some(rid) = r.to_relic_id() {
                        let (c1, c2, e1) = relic_hover_tip_attachments(rs, vocab, rid);
                        card_id1 = c1;
                        card_id2 = c2;
                        enchant_id = e1;
                    }
                }
            }
            return (relic_id, card_id1, card_id2, enchant_id);
        }
        Some(EventId::HungryForMushrooms) => {
            let mush_relic = match opt_idx {
                0 => Some(RelicId::BigMushroom),
                1 => Some(RelicId::FragrantMushroom),
                _ => None,
            };
            if let Some(rid) = mush_relic {
                relic_id = vocab.relic_id(rid);
                let (c1, c2, e1) = relic_hover_tip_attachments(rs, vocab, rid);
                card_id1 = c1;
                card_id2 = c2;
                enchant_id = e1;
            }
            return (relic_id, card_id1, card_id2, enchant_id);
        }
        Some(EventId::TheFutureOfPotions) => {
            if let Some(&pk) = rs.potions.get(opt_idx) {
                match pk {
                    PotionKind::CunningPotion => card_id1 = vocab.card_id_by_entry("SHIV"),
                    PotionKind::PotOfGhouls => card_id1 = vocab.card_id_by_entry("SOUL"),
                    _ => {}
                }
            }
            return (relic_id, card_id1, card_id2, enchant_id);
        }
        _ => {}
    }

    // Template vars (`{Relic}`, `{Card}`, `{Curse}`, `{Enchantment}`)
    for (var_name, val) in &opt.vars {
        let EventVar::Text(txt) = val else {
            continue;
        };
        let norm_txt = txt.replace('\'', "").replace('-', " ");
        let lower_name = var_name.to_ascii_lowercase();
        if lower_name.contains("relic") && relic_id == 0 {
            relic_id = vocab.relic_id_by_entry(&norm_txt);
        } else if (lower_name.contains("card") || lower_name.contains("curse")) && !txt.is_empty() {
            if let Some(cid) = sts2_content::names::card_id_from_str(txt) {
                let vid = vocab.card_meta(cid).vocab_id;
                if card_id1 == 0 {
                    card_id1 = vid;
                } else if card_id2 == 0 && vid != card_id1 {
                    card_id2 = vid;
                }
            } else {
                let vid = vocab.card_id_by_entry(&norm_txt);
                if card_id1 == 0 {
                    card_id1 = vid;
                } else if card_id2 == 0 && vid != card_id1 {
                    card_id2 = vid;
                }
            }
        } else if lower_name.contains("enchant") && enchant_id == 0 {
            enchant_id = vocab.enchantment_id_by_entry(&norm_txt);
        }
    }

    (relic_id, card_id1, card_id2, enchant_id)
}

// ============================================================================
// Resolved Macro Decision View + Full v11 Observation & Mask Encoder
// ============================================================================

#[derive(Debug, Clone)]
struct ResolvedMacroState {
    step_type: u8,
    deck_select_info: DeckSelectInfoV11,
    deck_slots: BuiltDeckSlots,
    treasure_relic: Option<RelicId>,
    treasure_can_take: bool,
    treasure_can_skip: bool,
    pending_potion_reward: Option<PotionKind>,
    card_reward_cards: SmallVec<[Card; MAX_CARD_REWARD_OPTIONS]>,
    can_skip_card_reward: bool,
    has_reroll_alt: bool,
    has_paels_wing_alt: bool,
    map_candidates: SmallVec<[MapPoint; 8]>,
    rest_options: SmallVec<[RestSiteOption; 6]>,
    event_options: Vec<EventOptionInfo>,
    is_boss_relic_event: bool,
}

fn inspect_macro_decision(
    rm: &RunManager,
    vocab: &MindVocab,
    pending_shop_removal: bool,
) -> ResolvedMacroState {
    let rs = &rm.run_state;

    // 1. Two-step Shop Card Removal sub-state (`31` -> `DeckSelect` remove)
    if pending_shop_removal && rm.phase() == Phase::Shop {
        let offer = rs.removal_offer_order();
        let targets: Vec<(usize, DeckSelectPickTarget)> = offer
            .into_iter()
            .map(|deck_idx| (deck_idx, DeckSelectPickTarget::ShopRemove { deck_idx }))
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_remove: true,
                remaining_picks: 1,
                can_cancel: false,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    // 2. Run-level preempting DeckSelect / PotionManage overlays
    let picked = rm.deck_select_picked();
    if rs.pending_deck_removals > 0 {
        let offer = rs.removal_offer_order();
        let total_req = (rs.pending_deck_removals as usize).min(offer.len()).max(1);
        let targets: Vec<(usize, DeckSelectPickTarget)> = offer
            .into_iter()
            .enumerate()
            .filter(|(orig_pos, _)| !picked.contains(orig_pos))
            .enumerate()
            .map(|(offer_idx, (_, deck_idx))| {
                (
                    deck_idx,
                    DeckSelectPickTarget::RemoveOffer {
                        offer_idx,
                        deck_idx,
                    },
                )
            })
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        let rem = total_req.saturating_sub(picked.len()).max(1);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_remove: true,
                remaining_picks: i32::try_from(rem).unwrap_or(1),
                can_cancel: false,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if rs.pending_deck_upgrades > 0 {
        let elig: Vec<usize> = rs
            .master_deck
            .iter()
            .enumerate()
            .filter_map(|(di, c)| c.is_upgradable().then_some(di))
            .collect();
        let total_req = (rs.pending_deck_upgrades as usize).min(elig.len()).max(1);
        let targets: Vec<(usize, DeckSelectPickTarget)> = elig
            .into_iter()
            .enumerate()
            .filter(|(orig_pos, _)| !picked.contains(orig_pos))
            .enumerate()
            .map(|(sub_idx, (_, deck_idx))| {
                (deck_idx, DeckSelectPickTarget::UpgradeSub { sub_idx })
            })
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        let rem = total_req.saturating_sub(picked.len()).max(1);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_upgrade: true,
                remaining_picks: i32::try_from(rem).unwrap_or(1),
                can_cancel: false,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if let Some(claws) = rs.pending_claws_selection.as_ref() {
        let elig = rm.transform_eligible_deck_indices();
        let targets: Vec<(usize, DeckSelectPickTarget)> = elig
            .into_iter()
            .enumerate()
            .map(|(sub_idx, deck_idx)| (deck_idx, DeckSelectPickTarget::TransformSub { sub_idx }))
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        let rem = claws.max_count.saturating_sub(claws.selected.len());
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_transform: true,
                remaining_picks: i32::try_from(rem).unwrap_or(0),
                can_cancel: true,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if let Some(front_tf) = rs.pending_deck_transforms.first() {
        let elig = rm.transform_eligible_deck_indices();
        let run_len = rs
            .pending_deck_transforms
            .iter()
            .take_while(|t| *t == front_tf)
            .count();
        let total_req = run_len.min(elig.len()).max(1);
        let targets: Vec<(usize, DeckSelectPickTarget)> = elig
            .into_iter()
            .enumerate()
            .filter(|(orig_pos, _)| !picked.contains(orig_pos))
            .enumerate()
            .map(|(sub_idx, (_, deck_idx))| {
                (deck_idx, DeckSelectPickTarget::TransformSub { sub_idx })
            })
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        let rem = total_req.saturating_sub(picked.len()).max(1);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_transform: true,
                remaining_picks: i32::try_from(rem).unwrap_or(1),
                can_cancel: false,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if let Some(front_ench) = rs.pending_deck_enchants.first() {
        let elig = rm.enchant_eligible_deck_indices();
        let run_len = rs
            .pending_deck_enchants
            .iter()
            .take_while(|e| *e == front_ench)
            .count();
        let total_req = run_len.min(elig.len()).max(1);
        let targets: Vec<(usize, DeckSelectPickTarget)> = elig
            .into_iter()
            .enumerate()
            .filter(|(orig_pos, _)| !picked.contains(orig_pos))
            .enumerate()
            .map(|(sub_idx, (_, deck_idx))| {
                (deck_idx, DeckSelectPickTarget::EnchantSub { sub_idx })
            })
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        let is_clone = front_ench.enchantment == EnchantmentId::Clone;
        let rem = total_req.saturating_sub(picked.len()).max(1);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_duplicate: is_clone,
                is_enchant: !is_clone,
                pending_enchantment_id: vocab.enchantment_id(front_ench.enchantment),
                pending_enchant_amount: front_ench.amount,
                remaining_picks: i32::try_from(rem).unwrap_or(1),
                can_cancel: front_ench.optional,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if let Some(grant) = rs.pending_card_grants.first() {
        let deck_slots = build_external_grant_slots(&rs.master_deck, &grant.options);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                remaining_picks: i32::try_from(grant.pick).unwrap_or(1),
                can_cancel: grant.min_pick == 0,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if rm.phase() == Phase::RestSite
        && rs
            .pending_choice
            .as_ref()
            .is_some_and(|pc| pc.kind == ChoiceKind::CardSelect)
    {
        let smith_indices = rs.card_select_option_deck_indices();
        let targets: Vec<(usize, DeckSelectPickTarget)> = smith_indices
            .into_iter()
            .enumerate()
            .filter_map(|(sub_idx, opt_di)| {
                opt_di.map(|deck_idx| (deck_idx, DeckSelectPickTarget::SmithSub { sub_idx }))
            })
            .collect();
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &targets);
        return ResolvedMacroState {
            step_type: STEP_TYPE_DECK_SELECT,
            deck_select_info: DeckSelectInfoV11 {
                is_upgrade: true,
                remaining_picks: 1,
                can_cancel: false,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    // `MacroRunSession.cs:1561-1652`: `_pendingCardRewards` (bundles, choose-screens, and
    // regular `CardReward`s) are served BEFORE `_pendingPotionRewards` (`PotionManage`).
    if rm.phase() == Phase::CardReward
        && !rm.is_egg_relic_reward_first()
        && (rm.card_reward_bundles().is_some() || !rm.card_reward_options().is_empty())
    {
        if let Some(bundles) = rm.card_reward_bundles() {
            let mut ext: SmallVec<[(Card, DeckSelectPickTarget); 8]> = SmallVec::new();
            for (bundle_idx, pack) in bundles.iter().enumerate() {
                for &cid in pack {
                    ext.push((
                        build_offered_card(cid, false, None),
                        DeckSelectPickTarget::BundlePick { bundle_idx },
                    ));
                }
            }
            let ext_slots = build_external_target_slots(&rs.master_deck, &ext);
            return ResolvedMacroState {
                step_type: STEP_TYPE_DECK_SELECT,
                deck_select_info: DeckSelectInfoV11 {
                    remaining_picks: 1,
                    can_cancel: false,
                    ..DeckSelectInfoV11::default()
                },
                deck_slots: ext_slots,
                treasure_relic: None,
                treasure_can_take: false,
                treasure_can_skip: false,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
                has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options: Vec::new(),
                is_boss_relic_event: false,
            };
        }

        let opts = rm.card_reward_options();
        let upg_flags = rm.card_reward_upgraded_flags();
        let ench_flags = rm.card_reward_enchantments();
        let can_skip = rm.card_offer_can_skip();

        if rm.card_offer_choose_screen() {
            let mut ext: SmallVec<[(Card, DeckSelectPickTarget); 8]> = SmallVec::new();
            for (opt_idx, &cid) in opts.iter().enumerate() {
                let upg = upg_flags.get(opt_idx).copied().unwrap_or(false);
                let ench = ench_flags.get(opt_idx);
                ext.push((
                    build_offered_card(cid, upg, ench),
                    DeckSelectPickTarget::ChooseScreenPick { opt_idx },
                ));
            }
            let ext_slots = build_external_target_slots(&rs.master_deck, &ext);
            return ResolvedMacroState {
                step_type: STEP_TYPE_DECK_SELECT,
                deck_select_info: DeckSelectInfoV11 {
                    remaining_picks: 1,
                    can_cancel: can_skip,
                    ..DeckSelectInfoV11::default()
                },
                deck_slots: ext_slots,
                treasure_relic: None,
                treasure_can_take: false,
                treasure_can_skip: false,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
                has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options: Vec::new(),
                is_boss_relic_event: false,
            };
        }

        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &[]);
        let mut cr_cards: SmallVec<[Card; MAX_CARD_REWARD_OPTIONS]> = SmallVec::new();
        for (i, &cid) in opts.iter().take(MAX_CARD_REWARD_OPTIONS).enumerate() {
            let upg = upg_flags.get(i).copied().unwrap_or(false);
            let ench = ench_flags.get(i);
            cr_cards.push(build_offered_card(cid, upg, ench));
        }
        let has_reroll_alt = rm.card_reward_can_reroll();
        let has_paels_wing_alt =
            !has_reroll_alt && can_skip && rs.owns_active_relic(RelicId::PaelsWing);
        return ResolvedMacroState {
            step_type: STEP_TYPE_CARD_REWARD,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: cr_cards,
            can_skip_card_reward: can_skip,
            has_reroll_alt,
            has_paels_wing_alt,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    if let Some(&pot_kind) = rs.pending_potion_swaps.first() {
        let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &[]);
        return ResolvedMacroState {
            step_type: STEP_TYPE_POTION_MANAGE,
            deck_select_info: DeckSelectInfoV11 {
                can_cancel: true,
                ..DeckSelectInfoV11::default()
            },
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: Some(pot_kind),
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        };
    }

    let deck_slots = build_deck_slots_from_deck_targets(&rs.master_deck, vocab, &[]);

    match rm.phase() {
        Phase::Combat => ResolvedMacroState {
            step_type: STEP_TYPE_COMBAT,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        },
        Phase::MapChoice => ResolvedMacroState {
            step_type: STEP_TYPE_MAP,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: collect_map_candidates(rm),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        },
        Phase::CardReward => {
            let relic = rs.relic_rewards.last().map(|r| r.relic_id);
            ResolvedMacroState {
                step_type: STEP_TYPE_TREASURE,
                deck_select_info: DeckSelectInfoV11::default(),
                deck_slots,
                treasure_relic: relic,
                treasure_can_take: relic.is_some(),
                treasure_can_skip: relic.is_some(),
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
                has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options: Vec::new(),
                is_boss_relic_event: false,
            }
        }
        Phase::RestSite => {
            let mut rest_options: SmallVec<[RestSiteOption; 6]> = SmallVec::new();
            for opt in rs.rest_site_options().into_iter().take(MAX_REST_OPTIONS) {
                rest_options.push(opt);
            }
            ResolvedMacroState {
                step_type: STEP_TYPE_REST_SITE,
                deck_select_info: DeckSelectInfoV11::default(),
                deck_slots,
                treasure_relic: None,
                treasure_can_take: false,
                treasure_can_skip: false,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
            has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options,
                event_options: Vec::new(),
                is_boss_relic_event: false,
            }
        }
        Phase::Shop => ResolvedMacroState {
            step_type: STEP_TYPE_SHOP,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        },
        Phase::BossRelic => ResolvedMacroState {
            step_type: STEP_TYPE_EVENT,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: false,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: true,
        },
        Phase::Event => {
            if rm.shop_inventory().is_some() {
                return ResolvedMacroState {
                    step_type: STEP_TYPE_SHOP,
                    deck_select_info: DeckSelectInfoV11::default(),
                    deck_slots,
                    treasure_relic: None,
                    treasure_can_take: false,
                    treasure_can_skip: false,
                    pending_potion_reward: None,
                    card_reward_cards: SmallVec::new(),
                    can_skip_card_reward: false,
                    has_reroll_alt: false,
            has_paels_wing_alt: false,
                    map_candidates: SmallVec::new(),
                    rest_options: SmallVec::new(),
                    event_options: Vec::new(),
                    is_boss_relic_event: false,
                };
            }
            let event_options =
                sts2_content::events::dispatch::present(rs).unwrap_or_default();
            ResolvedMacroState {
                step_type: STEP_TYPE_EVENT,
                deck_select_info: DeckSelectInfoV11::default(),
                deck_slots,
                treasure_relic: None,
                treasure_can_take: false,
                treasure_can_skip: false,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
            has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options,
                is_boss_relic_event: false,
            }
        }
        Phase::Treasure => {
            let relic = rs.relic_rewards.last().map(|r| r.relic_id);
            ResolvedMacroState {
                step_type: STEP_TYPE_TREASURE,
                deck_select_info: DeckSelectInfoV11::default(),
                deck_slots,
                treasure_relic: relic,
                treasure_can_take: true,
                treasure_can_skip: true,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: false,
                has_reroll_alt: false,
            has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options: Vec::new(),
                is_boss_relic_event: false,
            }
        }
        Phase::Rewards => {
            let chest_relic = rm.reward_screen().and_then(|entries| {
                entries.iter().find_map(|e| match e.reward {
                    sts2_core::runstate::ScreenReward::ChestRelic(rid) => Some(rid),
                    _ => None,
                })
            });
            if let Some(rid) = chest_relic {
                return ResolvedMacroState {
                    step_type: STEP_TYPE_TREASURE,
                    deck_select_info: DeckSelectInfoV11::default(),
                    deck_slots,
                    treasure_relic: Some(rid),
                    treasure_can_take: true,
                    treasure_can_skip: true,
                    pending_potion_reward: None,
                    card_reward_cards: SmallVec::new(),
                    can_skip_card_reward: false,
                    has_reroll_alt: false,
            has_paels_wing_alt: false,
                    map_candidates: SmallVec::new(),
                    rest_options: SmallVec::new(),
                    event_options: Vec::new(),
                    is_boss_relic_event: false,
                };
            }
            ResolvedMacroState {
                step_type: STEP_TYPE_OTHER,
                deck_select_info: DeckSelectInfoV11::default(),
                deck_slots,
                treasure_relic: None,
                treasure_can_take: false,
                treasure_can_skip: false,
                pending_potion_reward: None,
                card_reward_cards: SmallVec::new(),
                can_skip_card_reward: true,
                has_reroll_alt: false,
            has_paels_wing_alt: false,
                map_candidates: SmallVec::new(),
                rest_options: SmallVec::new(),
                event_options: Vec::new(),
                is_boss_relic_event: false,
            }
        }
        Phase::RunOver => ResolvedMacroState {
            step_type: STEP_TYPE_OTHER,
            deck_select_info: DeckSelectInfoV11::default(),
            deck_slots,
            treasure_relic: None,
            treasure_can_take: false,
            treasure_can_skip: false,
            pending_potion_reward: None,
            card_reward_cards: SmallVec::new(),
            can_skip_card_reward: true,
            has_reroll_alt: false,
            has_paels_wing_alt: false,
            map_candidates: SmallVec::new(),
            rest_options: SmallVec::new(),
            event_options: Vec::new(),
            is_boss_relic_event: false,
        },
    }
}

fn populate_shop_card_slots<'a>(
    inv: &'a sts2_core::shop::ShopInventory,
) -> [Option<&'a ShopCardEntry>; MAX_SHOP_CARDS] {
    let mut out: [Option<&'a ShopCardEntry>; MAX_SHOP_CARDS] = [None; MAX_SHOP_CARDS];
    for (i, entry) in inv.cards.iter().take(5).enumerate() {
        out[i] = Some(entry);
    }
    for (i, entry) in inv.colorless_cards.iter().take(2).enumerate() {
        out[5 + i] = Some(entry);
    }
    out
}

/// Encode BOTH the 2,488-float Macro v11 observation and the 102-bool ActionMask in one pass.
pub fn encode_macro_v11_and_mask(
    rm: &RunManager,
    vocab: &MindVocab,
    pending_shop_removal: bool,
    event_click_counts: &[u8; MAX_EVENT_OPTIONS],
    active_event_entry: Option<&str>,
    out_obs: &mut [f32; MACRO_OBS_DIM_V11],
    out_mask: &mut [bool; MACRO_ACTION_DIM],
) -> Result<u8, String> {
    assert_v0111_rm(rm)?;
    out_obs.fill(0.0);
    out_mask.fill(false);

    let rs = &rm.run_state;
    let state_view = inspect_macro_decision(rm, vocab, pending_shop_removal);
    let step_type = state_view.step_type;

    // Dummy CombatState for out-of-combat CalculatedDamage/CalculatedBlock evaluation (e.g. PerfectedStrike)
    let mut dummy_cs = CombatState {
        game_version: GameVersion::V0_111_0,
        ascension: rs.ascension_level,
        act_index: rs.act_index,
        gold: rs.gold,
        master_deck: rs.master_deck.iter().map(|c| c.card_id).collect(),
        ..CombatState::default()
    };
    dummy_cs.player.current_hp = rs.current_hp.max(0);
    dummy_cs.player.max_hp = rs.max_hp.max(1);
    dummy_cs.player.character = Some(rm.character_id);

    // -------------------------------------------------------------------------
    // 1. Global, Boss, Phase, DeckSelect & Treasure Context [0..43]
    // -------------------------------------------------------------------------
    let boss_relic_pre_advance = state_view.is_boss_relic_event
        && rs.act_index < 3
        && rs.current_room.map(|r| r.room_type) == Some(sts2_core::runstate::RoomType::Boss);
    let eff_act = if boss_relic_pre_advance {
        (rs.act_index + 1).min(3)
    } else {
        rs.act_index.max(1)
    };
    let eff_total_floor = if boss_relic_pre_advance {
        rs.csharp_total_floor() + 1
    } else {
        rs.csharp_total_floor()
    };
    let act_idx0 = usize::from(eff_act.saturating_sub(1));
    let gen = rs.generated_rooms.get(act_idx0);
    let boss1_entry = gen.map(|g| g.boss_id).or_else(|| {
        if boss_relic_pre_advance {
            None
        } else {
            rs.pinned_act_boss.as_ref().map(|p| p.display_name)
        }
    });
    let boss2_entry = gen.and_then(|g| g.second_boss_id);

    let mut is_double_boss_act = boss2_entry.is_some_and(|s| !s.is_empty());
    let mut rem_floors_to_boss = 0i32;
    if boss_relic_pre_advance {
        rem_floors_to_boss = rs
            .acts
            .get(act_idx0)
            .map_or(15, |a| i32::from(a.num_rooms) + 1);
    } else if let Some(act_map) = rs.current_act_map.as_ref() {
        if act_map.second_boss.is_some() {
            is_double_boss_act = true;
        }
        if let Some(boss_idx) = act_map.boss {
            let boss_row = act_map.point(boss_idx).coord.row;
            let curr_row = rs
                .current_room
                .and_then(|r| r.map_coord)
                .map_or(0, |c| c.row);
            let target_row = match act_map.second_boss {
                Some(sb_idx) if curr_row >= boss_row => act_map.point(sb_idx).coord.row,
                _ => boss_row,
            };
            rem_floors_to_boss = (target_row - curr_row).max(0);
        }
    }

    let event_entry: Option<&str> = if step_type == STEP_TYPE_EVENT {
        if state_view.is_boss_relic_event {
            // Between-act Ancient boss-relic offering (`eff_act` already points at the new act)
            Some(
                gen.and_then(|g| g.ancient)
                    .map_or("DARV", sts2_core::run_room_gen::AncientId::entry),
            )
        } else {
            rs.current_event
                .map(EventId::python_name)
                .or(active_event_entry)
        }
    } else if step_type == STEP_TYPE_DECK_SELECT {
        active_event_entry
    } else {
        None
    };

    let cur_hp = rs.current_hp.max(0) as f32;
    let max_hp = rs.max_hp.max(1) as f32;
    let gold = rs.gold.max(0);

    let (belt_slots, actual_pot_slots) = physical_potion_belt(rs);
    let max_potion_cap = rs.max_potion_slots.max(0);
    let held_potions = rs.potions.len();
    let total_relic_count = rs.relics.len();

    let deck_size = rs.master_deck.len();
    let denom = (deck_size.max(1)) as f32;

    let mut attacks = 0i32;
    let mut skills = 0i32;
    let mut powers = 0i32;
    let mut curses_or_statuses = 0i32;
    let mut upgraded = 0i32;
    let mut removable = 0i32;
    let mut starter_basic_or_curse = 0i32;
    let mut block_cards = 0i32;
    let mut exhaust_cards = 0i32;
    let mut draw_cards = 0i32;
    let mut zero_cost_attacks = 0i32;
    let mut total_cost = 0.0f32;
    let mut costed_cards = 0i32;

    for c in &rs.master_deck {
        let cm = vocab.card_meta(c.card_id);
        let upg = c.upgraded;
        if upg {
            upgraded += 1;
        }
        if is_card_removable_macro(c, &cm) {
            removable += 1;
        }
        match c.card_type {
            CardType::Attack => attacks += 1,
            CardType::Skill => skills += 1,
            CardType::Power => powers += 1,
            CardType::Curse | CardType::Status => curses_or_statuses += 1,
            CardType::Quest => {}
        }

        let costs_x = if upg { cm.upg_costs_x } else { cm.costs_x };
        let resolved = out_of_combat_resolved_cost(c, &cm);
        if !costs_x && resolved >= 0 {
            total_cost += resolved as f32;
            costed_cards += 1;
        }

        if c.card_type == CardType::Curse || is_starter_strike_or_defend(c, vocab) {
            starter_basic_or_curse += 1;
        }
        if c.card_type == CardType::Attack && !costs_x && resolved == 0 {
            zero_cost_attacks += 1;
        }

        let entry = vocab.card_entry(c.card_id);
        let blk_val = if upg { cm.upg_blk_base } else { cm.blk_base };
        if cm.has_calc_blk || blk_val > 0.0 || BLOCK_SYNERGY_ENTRIES.contains(&entry) {
            block_cards += 1;
        }

        let kw_bits = if upg { cm.upg_kw_mask } else { cm.kw_mask };
        let has_exhaust_kw = sts2_core::card_effects::card_exhausts_inst(c)
            || (c.keyword_override.is_none() && (kw_bits & (1 << 0)) != 0);
        if has_exhaust_kw || EXHAUST_SYNERGY_ENTRIES.contains(&entry) {
            exhaust_cards += 1;
        }

        let draw_val = if upg { cm.upg_cards } else { cm.cards };
        if cm.has_calc_cards || draw_val > 0.0 || DRAW_SYNERGY_ENTRIES.contains(&entry) {
            draw_cards += 1;
        }
    }

    let avg_cost = if costed_cards > 0 {
        total_cost / (costed_cards as f32)
    } else {
        1.0
    };

    out_obs[0] = vocab.encounter_id(boss1_entry) as f32;
    out_obs[1] = vocab.encounter_id(boss2_entry) as f32;
    out_obs[2] = vocab.event_id(event_entry) as f32;
    out_obs[3] = if step_type == STEP_TYPE_DECK_SELECT {
        state_view.deck_select_info.pending_enchantment_id as f32
    } else {
        0.0
    };
    out_obs[4] = if step_type == STEP_TYPE_TREASURE {
        state_view.treasure_relic.map_or(0.0, |r| vocab.relic_id(r) as f32)
    } else {
        0.0
    };
    out_obs[5] = if step_type == STEP_TYPE_POTION_MANAGE {
        state_view
            .pending_potion_reward
            .map_or(0.0, |pk| vocab.potion_meta(pk).vocab_id as f32)
    } else {
        0.0
    };

    out_obs[6] = clamp_scalar(rs.ascension_level as f32 / 10.0, 0.0, 1.0);
    out_obs[7] = clamp_scalar(eff_act as f32 / 3.0, 0.0, 2.0);
    out_obs[8] = clamp_scalar(eff_total_floor as f32 / 50.0, 0.0, 2.0);
    out_obs[9] = clamp_scalar(rem_floors_to_boss as f32 / 17.0, 0.0, 2.0);
    out_obs[10] = if is_double_boss_act { 1.0 } else { 0.0 };

    out_obs[11] = clamp_scalar(cur_hp / max_hp, 0.0, 2.0);
    out_obs[12] = clamp_scalar(cur_hp / 100.0, 0.0, 10.0);
    out_obs[13] = clamp_scalar(max_hp / 100.0, 0.0, 10.0);
    out_obs[14] = clamp_scalar(gold as f32 / 500.0, 0.0, 10.0);
    out_obs[15] = clamp_scalar(deck_size as f32 / 40.0, 0.0, 5.0);
    out_obs[16] = clamp_scalar(max_potion_cap as f32 / 5.0, 0.0, 2.0);
    out_obs[17] = clamp_scalar(
        held_potions as f32 / (max_potion_cap.max(1) as f32),
        0.0,
        1.0,
    );
    out_obs[18] = clamp_scalar(total_relic_count as f32 / 28.0, 0.0, 3.0);

    out_obs[19] = attacks as f32 / denom;
    out_obs[20] = skills as f32 / denom;
    out_obs[21] = powers as f32 / denom;
    out_obs[22] = curses_or_statuses as f32 / denom;
    out_obs[23] = upgraded as f32 / denom;
    out_obs[24] = clamp_scalar(avg_cost / 3.0, 0.0, 3.0);
    out_obs[25] = clamp_scalar(removable as f32 / 20.0, 0.0, 3.0);

    let phase_slot = match step_type {
        STEP_TYPE_MAP => 26,
        STEP_TYPE_CARD_REWARD => 27,
        STEP_TYPE_REST_SITE => 28,
        STEP_TYPE_SHOP => 29,
        STEP_TYPE_EVENT => 30,
        STEP_TYPE_DECK_SELECT => 31,
        STEP_TYPE_TREASURE => 32,
        STEP_TYPE_POTION_MANAGE => 33,
        _ => 26,
    };
    out_obs[phase_slot] = 1.0;

    if step_type == STEP_TYPE_DECK_SELECT {
        let dsi = state_view.deck_select_info;
        out_obs[34] = if dsi.is_upgrade { 1.0 } else { 0.0 };
        out_obs[35] = if dsi.is_remove { 1.0 } else { 0.0 };
        out_obs[36] = if dsi.is_transform { 1.0 } else { 0.0 };
        out_obs[37] = if dsi.is_duplicate { 1.0 } else { 0.0 };
        out_obs[38] = if dsi.is_enchant { 1.0 } else { 0.0 };
        out_obs[39] = clamp_scalar(dsi.pending_enchant_amount as f32 / 10.0, 0.0, 5.0);
        out_obs[40] = clamp_scalar(dsi.remaining_picks as f32 / 5.0, 0.0, 5.0);
        out_obs[41] = if dsi.can_cancel { 1.0 } else { 0.0 };
    } else if step_type == STEP_TYPE_POTION_MANAGE {
        out_obs[41] = 1.0;
    }

    out_obs[42] = if step_type == STEP_TYPE_TREASURE && state_view.treasure_can_skip {
        1.0
    } else {
        0.0
    };
    out_obs[43] = if step_type == STEP_TYPE_CARD_REWARD && state_view.can_skip_card_reward {
        1.0
    } else {
        0.0
    };

    // -------------------------------------------------------------------------
    // 2. Deck Tokens [44..1675] (48 x 34)
    // -------------------------------------------------------------------------
    for i in 0..MAX_DECK_SLOTS {
        if let Some(ref card) = state_view.deck_slots.cards[i] {
            let selectable = state_view.deck_slots.selectable[i];
            let copies = state_view.deck_slots.copies[i].max(1);
            encode_macro_card_token_v11(
                &dummy_cs,
                vocab,
                card,
                out_obs,
                DECK_OFFSET_V11 + i * CARD_STRIDE_V11,
                selectable,
                copies,
            );
        }
    }

    // -------------------------------------------------------------------------
    // 3. CardReward Tokens [1676..1811] + Alt Slot [2318..2321]
    // -------------------------------------------------------------------------
    if step_type == STEP_TYPE_CARD_REWARD {
        for (i, card) in state_view
            .card_reward_cards
            .iter()
            .take(MAX_CARD_REWARD_OPTIONS)
            .enumerate()
        {
            encode_macro_card_token_v11(
                &dummy_cs,
                vocab,
                card,
                out_obs,
                CARD_REWARD_OFFSET_V11 + i * CARD_STRIDE_V11,
                true,
                1,
            );
        }
        if state_view.has_reroll_alt {
            let opt_id = "REROLL";
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 0] = 1.0;
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 1] =
                (fnv1a_utf16(opt_id) % 10_000) as f32 / 10_000.0;
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 2] = 0.0;
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 3] = 1.0; // `PostAlternateCardRewardAction.DoNothing`
        } else if state_view.has_paels_wing_alt {
            let opt_id = "SACRIFICE";
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 0] = 1.0;
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 1] =
                (fnv1a_utf16(opt_id) % 10_000) as f32 / 10_000.0;
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 2] = 1.0; // Completes reward
            out_obs[CARD_REWARD_ALT_OFFSET_V11 + 3] = 0.0;
        }
    }

    // -------------------------------------------------------------------------
    // 4. Shop Card Tokens [1812..2049] + Shop Extra [2322..2376]
    // -------------------------------------------------------------------------
    let active_relics = rs.active_relics();
    if step_type == STEP_TYPE_SHOP {
        if let Some(inv) = rm.shop_inventory() {
            let shop_slots = populate_shop_card_slots(inv);
            for (i, slot_opt) in shop_slots.iter().enumerate() {
                if let Some(entry) = *slot_opt {
                    if is_shop_entry_available(entry.price) {
                        if let Some(ref s_card) = entry.card {
                            let price = inv.cost(&active_relics, entry.price);
                            let afford = price <= gold;
                            encode_macro_card_token_v11(
                                &dummy_cs,
                                vocab,
                                s_card,
                                out_obs,
                                SHOP_CARDS_OFFSET_V11 + i * CARD_STRIDE_V11,
                                afford,
                                1,
                            );
                            let meta_base = SHOP_CARD_META_OFFSET_V11 + i * SHOP_CARD_META_STRIDE;
                            out_obs[meta_base + 0] = 1.0;
                            out_obs[meta_base + 1] = clamp_scalar(price as f32 / 200.0, 0.0, 3.0);
                            out_obs[meta_base + 2] = if afford { 1.0 } else { 0.0 };
                            out_obs[meta_base + 3] = if entry.on_sale { 1.0 } else { 0.0 };
                        }
                    }
                }
            }

            for (i, r_entry) in inv.relics.iter().take(MAX_SHOP_RELICS).enumerate() {
                if is_shop_entry_available(r_entry.price) {
                    if let Some(rid) = r_entry.relic_id {
                        let price = inv.cost(&active_relics, r_entry.price);
                        let r_base = SHOP_RELICS_OFFSET_V11 + i * SHOP_RELIC_STRIDE;
                        out_obs[r_base + 0] = 1.0;
                        out_obs[r_base + 1] = vocab.relic_id(rid) as f32;
                        out_obs[r_base + 2] = clamp_scalar(price as f32 / 300.0, 0.0, 3.0);
                        out_obs[r_base + 3] = if price <= gold { 1.0 } else { 0.0 };
                    }
                }
            }

            for (i, p_entry) in inv.potions.iter().take(MAX_SHOP_POTIONS).enumerate() {
                if is_shop_entry_available(p_entry.price) {
                    if let Some(pk) = p_entry.potion_kind {
                        let price = inv.cost(&active_relics, p_entry.price);
                        let p_base = SHOP_POTIONS_OFFSET_V11 + i * SHOP_POTION_STRIDE;
                        out_obs[p_base + 0] = 1.0;
                        out_obs[p_base + 1] = vocab.potion_meta(pk).vocab_id as f32;
                        out_obs[p_base + 2] = clamp_scalar(price as f32 / 200.0, 0.0, 3.0);
                        out_obs[p_base + 3] = if price <= gold { 1.0 } else { 0.0 };
                    }
                }
            }

            if !inv.fake_merchant && !inv.removal_used && has_removable_deck_card(rs, vocab) {
                let rm_cost = inv.cost(&active_relics, inv.removal_cost);
                out_obs[SHOP_REMOVAL_OFFSET_V11 + 0] = 1.0;
                out_obs[SHOP_REMOVAL_OFFSET_V11 + 1] =
                    clamp_scalar(rm_cost as f32 / 200.0, 0.0, 3.0);
                out_obs[SHOP_REMOVAL_OFFSET_V11 + 2] = if rm_cost <= gold { 1.0 } else { 0.0 };
            }
        }
    }

    // -------------------------------------------------------------------------
    // 5. Owned Relics [2050..2189] (28 x 5) & Potions [2190..2209] (5 x 4)
    // -------------------------------------------------------------------------
    encode_run_relic_tokens_v11(rm, vocab, out_obs, RELICS_OFFSET_V11, MAX_RELIC_SLOTS);

    let in_potion_manage = step_type == STEP_TYPE_POTION_MANAGE;
    let potion_phase = rs.ooc_potion_actions
        && matches!(
            step_type,
            STEP_TYPE_POTION_MANAGE | STEP_TYPE_MAP | STEP_TYPE_SHOP | STEP_TYPE_REST_SITE
        );
    for i in 0..MAX_POTION_SLOTS {
        let p_base = POTIONS_OFFSET_V11 + i * MACRO_POTION_STRIDE;
        let slot_exists = i < actual_pot_slots;
        out_obs[p_base + 0] = if slot_exists { 1.0 } else { 0.0 };
        if let Some((_, pk)) = belt_slots[i] {
            out_obs[p_base + 1] = 1.0;
            out_obs[p_base + 2] = vocab.potion_meta(pk).vocab_id as f32;
            out_obs[p_base + 3] = if potion_phase
                && is_any_time_potion_usable_ooc(rm, pk, in_potion_manage)
            {
                1.0
            } else {
                0.0
            };
        }
    }

    // -------------------------------------------------------------------------
    // 6. Map Branches & Full-Act BFS Lookahead [2210..2317] (6 x 18)
    // -------------------------------------------------------------------------
    if step_type == STEP_TYPE_MAP {
        if let Some(act_map) = rs.current_act_map.as_ref() {
            for (i, node) in state_view
                .map_candidates
                .iter()
                .take(MAX_MAP_BRANCHES)
                .enumerate()
            {
                let m_base = MAP_OFFSET_V11 + i * MAP_STRIDE;
                out_obs[m_base + 0] = 1.0;
                let type_idx = match node.point_type {
                    MapPointType::Monster => 1,
                    MapPointType::Elite => 2,
                    MapPointType::RestSite => 3,
                    MapPointType::Shop => 4,
                    MapPointType::Unknown => 5,
                    MapPointType::Ancient => 6,
                    MapPointType::Treasure => 7,
                    MapPointType::Boss => 8,
                    MapPointType::Unassigned => 5,
                };
                out_obs[m_base + type_idx] = 1.0;
                out_obs[m_base + 9] = if rs.spoils_quest_coord == Some(node.coord) {
                    1.0
                } else {
                    0.0
                };
                encode_full_act_branch_lookahead(
                    act_map,
                    rs.spoils_quest_coord,
                    node,
                    out_obs,
                    m_base + 10,
                );
            }
        }
    }

    // -------------------------------------------------------------------------
    // 7. RestSite Dynamic Options [2377..2406] (6 x 5)
    // -------------------------------------------------------------------------
    if step_type == STEP_TYPE_REST_SITE {
        // Match `HealRestSiteOption.GetHealAmount(player)` (`maxHp * 0.3m` + relic deltas, un-floored!)
        let base_heal = (f64::from(rs.max_hp) * 0.3).max(0.0);
        let mod_delta = f64::from(rs.compute_rest_site_heal_amount(0));
        let heal_amt = (base_heal + mod_delta).max(0.0) as f32;
        let heal_ratio = clamp_scalar(heal_amt / max_hp, 0.0, 1.0);

        for (i, opt) in state_view
            .rest_options
            .iter()
            .take(MAX_REST_OPTIONS)
            .enumerate()
        {
            let r_base = REST_OFFSET_V11 + i * REST_STRIDE;
            let opt_id = opt.option_id();
            let is_heal = opt_id.eq_ignore_ascii_case("HEAL");
            let smith_norm = if matches!(opt, RestSiteOption::Smith { .. }) {
                clamp_scalar(1.0 / 3.0, 0.0, 2.0)
            } else {
                0.0
            };
            out_obs[r_base + 0] = vocab.rest_option_id(Some(opt_id)) as f32;
            out_obs[r_base + 1] = 1.0;
            out_obs[r_base + 2] = if opt.enabled() { 1.0 } else { 0.0 };
            out_obs[r_base + 3] = if is_heal { heal_ratio } else { 0.0 };
            out_obs[r_base + 4] = smith_norm;
        }
    }

    // -------------------------------------------------------------------------
    // 8. Event / Ancient / BossRelic Options [2407..2478] (8 x 9)
    // -------------------------------------------------------------------------
    if step_type == STEP_TYPE_EVENT {
        if state_view.is_boss_relic_event {
            let ancient = gen
                .and_then(|g| g.ancient)
                .unwrap_or(sts2_core::run_room_gen::AncientId::Darv);
            let ancient_entry = ancient.entry();
            let boss_offers = rm.boss_relic_options();
            for (i, &rid) in boss_offers.iter().take(MAX_EVENT_OPTIONS).enumerate() {
                let e_base = EVENT_OFFSET_V11 + i * EVENT_STRIDE;
                let key = format!("{ancient_entry}.pages.INITIAL.options.{}", rid.to_python_name());
                let will_kill = rid == RelicId::SereTalon && rs.max_hp <= 9;
                let (cid1, cid2, ench_id) = relic_hover_tip_attachments(rs, vocab, rid);
                out_obs[e_base + 0] = 1.0;
                out_obs[e_base + 1] = 1.0;
                out_obs[e_base + 2] = 0.0;
                out_obs[e_base + 3] = if will_kill { 1.0 } else { 0.0 };
                out_obs[e_base + 4] = (fnv1a_utf16(&key) % 10_000) as f32 / 10_000.0;
                out_obs[e_base + 5] = vocab.relic_id(rid) as f32;
                out_obs[e_base + 6] = cid1 as f32;
                out_obs[e_base + 7] = cid2 as f32;
                out_obs[e_base + 8] = ench_id as f32;
            }
            if ancient == sts2_core::run_room_gen::AncientId::Orobas && boss_offers.len() == 2 {
                let e_base = EVENT_OFFSET_V11 + 2 * EVENT_STRIDE;
                let locked_key = "OROBAS.pages.INITIAL.options.OPTION_POOL_3_LOCKED";
                out_obs[e_base + 0] = 1.0;
                out_obs[e_base + 1] = 0.0;
                out_obs[e_base + 4] = (fnv1a_utf16(locked_key) % 10_000) as f32 / 10_000.0;
            }
        } else {
            for (i, opt) in state_view
                .event_options
                .iter()
                .take(MAX_EVENT_OPTIONS)
                .enumerate()
            {
                let e_base = EVENT_OFFSET_V11 + i * EVENT_STRIDE;
                let is_proceed = opt.option_id.eq_ignore_ascii_case("proceed")
                    || opt.option_id.eq_ignore_ascii_case("leave")
                    || opt.loc_key.ends_with(".PROCEED");
                let will_kill = sts2_content::events::dispatch::option_will_kill_player(rs, opt)
                    || (rs.current_event == Some(EventId::HungryForMushrooms)
                        && i == 1
                        && rs.current_hp <= 15);
                let (rel_id, cid1, cid2, ench_id) =
                    extract_event_option_attachments(rs, vocab, i, opt);
                let neow_key_owned = if rs.current_event == Some(EventId::Neow) {
                    rs.neow_offers.and_then(|offers| {
                        let nr = match i {
                            0 => Some(offers.positive_1),
                            1 => Some(offers.positive_2),
                            2 => Some(offers.cursed),
                            _ => None,
                        };
                        nr.map(|r| format!("NEOW.pages.INITIAL.options.{}", r.snake_case_id()))
                    })
                } else {
                    None
                };
                let key: &str = if let Some(ref nk) = neow_key_owned {
                    nk.as_str()
                } else if !opt.loc_key.is_empty() {
                    opt.loc_key
                } else {
                    opt.option_id
                };

                out_obs[e_base + 0] = 1.0;
                out_obs[e_base + 1] = if opt.enabled { 1.0 } else { 0.0 };
                out_obs[e_base + 2] = if is_proceed { 1.0 } else { 0.0 };
                out_obs[e_base + 3] = if will_kill { 1.0 } else { 0.0 };
                out_obs[e_base + 4] = if key.is_empty() {
                    0.0
                } else {
                    (fnv1a_utf16(key) % 10_000) as f32 / 10_000.0
                };
                out_obs[e_base + 5] = rel_id as f32;
                out_obs[e_base + 6] = cid1 as f32;
                out_obs[e_base + 7] = cid2 as f32;
                out_obs[e_base + 8] = ench_id as f32;
            }
        }
    }

    // -------------------------------------------------------------------------
    // 9. CharacterId [2479] + Reserved [2480..2481] + 6 Archetype Counts [2482..2487]
    // -------------------------------------------------------------------------
    out_obs[CHARACTER_ID_OFFSET_V11] = vocab.character_id(Some(rm.character_id)) as f32;
    out_obs[DECK_STARTER_BASIC_COUNT_OFFSET_V11] =
        clamp_scalar(starter_basic_or_curse as f32 / 10.0, 0.0, 2.0);
    out_obs[DECK_BLOCK_COUNT_OFFSET_V11] = clamp_scalar(block_cards as f32 / 10.0, 0.0, 2.0);
    out_obs[DECK_EXHAUST_COUNT_OFFSET_V11] = clamp_scalar(exhaust_cards as f32 / 10.0, 0.0, 2.0);
    out_obs[DECK_DRAW_COUNT_OFFSET_V11] = clamp_scalar(draw_cards as f32 / 10.0, 0.0, 2.0);
    out_obs[DECK_POWER_COUNT_OFFSET_V11] = clamp_scalar(powers as f32 / 6.0, 0.0, 2.0);
    out_obs[DECK_ZERO_COST_ATTACK_COUNT_OFFSET_V11] =
        clamp_scalar(zero_cost_attacks as f32 / 6.0, 0.0, 2.0);

    // -------------------------------------------------------------------------
    // 10. Build 102-Action Mask (`MacroObsEncoderV10.BuildActionMask`)
    // -------------------------------------------------------------------------
    let mask_ooc_any_time_potions = |mask: &mut [bool; MACRO_ACTION_DIM], allow_full_heal: bool| {
        if !rs.ooc_potion_actions || !can_use_or_remove_potions_ooc(rm) {
            return;
        }
        for p in 0..MAX_POTION_SLOTS {
            if let Some((_, pk)) = belt_slots[p] {
                if is_any_time_potion_usable_ooc(rm, pk, allow_full_heal) {
                    mask[ACTION_USE_POTION_0 + p] = true;
                }
            }
        }
    };

    match step_type {
        STEP_TYPE_MAP => {
            let count = state_view.map_candidates.len().min(MAX_MAP_BRANCHES);
            for i in 0..count {
                out_mask[ACTION_MAP_BRANCH_0 + i] = true;
            }
            if count == 0 {
                out_mask[ACTION_MAP_BRANCH_0] = true;
            }
            mask_ooc_any_time_potions(out_mask, false);
        }
        STEP_TYPE_CARD_REWARD => {
            let count = state_view
                .card_reward_cards
                .len()
                .min(MAX_CARD_REWARD_OPTIONS);
            for i in 0..count {
                out_mask[ACTION_CARD_REWARD_PICK_0 + i] = true;
            }
            let has_alt = state_view.has_reroll_alt || state_view.has_paels_wing_alt;
            if has_alt {
                out_mask[ACTION_CARD_REWARD_ALT] = true;
            }
            if state_view.can_skip_card_reward || (count == 0 && !has_alt) {
                out_mask[ACTION_CARD_REWARD_SKIP] = true;
            }
        }
        STEP_TYPE_REST_SITE => {
            let r_count = state_view.rest_options.len().min(MAX_REST_OPTIONS);
            let full_hp = rs.current_hp >= rs.max_hp;
            let mut first_enabled: Option<usize> = None;
            let mut has_other_enabled = false;
            for i in 0..r_count {
                let opt = &state_view.rest_options[i];
                if !opt.enabled() {
                    continue;
                }
                if first_enabled.is_none() {
                    first_enabled = Some(i);
                }
                if !opt.option_id().eq_ignore_ascii_case("HEAL") {
                    has_other_enabled = true;
                }
            }

            let mut any_rest = false;
            for i in 0..r_count {
                let opt = &state_view.rest_options[i];
                if !opt.enabled() {
                    continue;
                }
                if full_hp && has_other_enabled && opt.option_id().eq_ignore_ascii_case("HEAL") {
                    continue;
                }
                out_mask[ACTION_REST_OPTION_0 + i] = true;
                any_rest = true;
            }
            if !any_rest {
                if let Some(fe) = first_enabled {
                    out_mask[ACTION_REST_OPTION_0 + fe] = true;
                    any_rest = true;
                }
            }
            if !any_rest {
                out_mask[ACTION_REST_OPTION_0] = true;
            }
            mask_ooc_any_time_potions(out_mask, false);
        }
        STEP_TYPE_SHOP => {
            if let Some(inv) = rm.shop_inventory() {
                let shop_slots = populate_shop_card_slots(inv);
                for (i, slot_opt) in shop_slots.iter().enumerate() {
                    if let Some(entry) = *slot_opt {
                        if is_shop_entry_available(entry.price)
                            && entry.card.is_some()
                            && inv.cost(&active_relics, entry.price) <= gold
                        {
                            out_mask[ACTION_SHOP_BUY_CARD_0 + i] = true;
                        }
                    }
                }

                for (i, r_entry) in inv.relics.iter().take(MAX_SHOP_RELICS).enumerate() {
                    if is_shop_entry_available(r_entry.price)
                        && r_entry.relic_id.is_some()
                        && inv.cost(&active_relics, r_entry.price) <= gold
                    {
                        out_mask[ACTION_SHOP_BUY_RELIC_0 + i] = true;
                    }
                }

                let has_open_pot_slots = rs.potions.len() < rs.potion_belt_cap();
                let mut any_affordable_shop_pot = false;
                for (i, p_entry) in inv.potions.iter().take(MAX_SHOP_POTIONS).enumerate() {
                    if is_shop_entry_available(p_entry.price)
                        && p_entry.potion_kind.is_some()
                        && inv.cost(&active_relics, p_entry.price) <= gold
                    {
                        any_affordable_shop_pot = true;
                        if has_open_pot_slots {
                            out_mask[ACTION_SHOP_BUY_POTION_0 + i] = true;
                        }
                    }
                }

                if !inv.fake_merchant
                    && !inv.removal_used
                    && inv.cost(&active_relics, inv.removal_cost) <= gold
                    && has_removable_deck_card(rs, vocab)
                {
                    out_mask[ACTION_SHOP_REMOVE_CARD] = true;
                }

                mask_ooc_any_time_potions(out_mask, false);
                if rs.ooc_potion_actions
                    && rs.potions.len() >= rs.potion_belt_cap()
                    && any_affordable_shop_pot
                    && can_use_or_remove_potions_ooc(rm)
                {
                    for p in 0..MAX_POTION_SLOTS {
                        if belt_slots[p].is_some() {
                            out_mask[ACTION_DISCARD_POTION_0 + p] = true;
                        }
                    }
                }
            }
            out_mask[ACTION_SHOP_LEAVE] = true;
        }
        STEP_TYPE_EVENT => {
            if state_view.is_boss_relic_event {
                let offers = rm.boss_relic_options();
                let count = offers.len().min(MAX_EVENT_OPTIONS);
                let hp_ratio = f64::from(rs.current_hp) / f64::from(rs.max_hp.max(1));
                let mut any_valid = false;
                for i in 0..count {
                    let will_kill = offers[i] == RelicId::SereTalon && rs.max_hp <= 9;
                    let low_hp_kill = hp_ratio < 0.35 && will_kill;
                    if !low_hp_kill {
                        out_mask[ACTION_EVENT_OPTION_0 + i] = true;
                        any_valid = true;
                    }
                }
                if !any_valid {
                    out_mask[ACTION_EVENT_OPTION_0] = true;
                }
            } else {
                let count = state_view.event_options.len().min(MAX_EVENT_OPTIONS);
                let hp_ratio = f64::from(rs.current_hp) / f64::from(rs.max_hp.max(1));
                let mut first_unlocked: Option<usize> = None;
                let mut any_valid = false;
                for i in 0..count {
                    let opt = &state_view.event_options[i];
                    if !opt.enabled {
                        continue;
                    }
                    // Withhold Trial's abandon-run option unless it's the sole fallback
                    let is_abandon = opt.loc_key == "TRIAL.pages.INITIAL.options.DOUBLE_DOWN";
                    if first_unlocked.is_none() && !is_abandon {
                        first_unlocked = Some(i);
                    }
                    let is_proceed = opt.option_id.eq_ignore_ascii_case("proceed")
                        || opt.option_id.eq_ignore_ascii_case("leave")
                        || opt.loc_key.ends_with(".PROCEED");
                    let clicks = event_click_counts[i];
                    let repeated_too_often = !is_proceed && clicks >= 3;
                    let will_kill = sts2_content::events::dispatch::option_will_kill_player(rs, opt)
                        || (rs.current_event == Some(EventId::HungryForMushrooms)
                            && i == 1
                            && rs.current_hp <= 15);
                    let low_hp_kill = !is_proceed && hp_ratio < 0.35 && will_kill;
                    if !is_abandon && !repeated_too_often && !low_hp_kill {
                        out_mask[ACTION_EVENT_OPTION_0 + i] = true;
                        any_valid = true;
                    }
                }
                if !any_valid {
                    let fb = first_unlocked.unwrap_or(0);
                    out_mask[ACTION_EVENT_OPTION_0 + fb] = true;
                }
            }
        }
        STEP_TYPE_DECK_SELECT => {
            let mut any_slot = false;
            for i in 0..MAX_DECK_SLOTS {
                if !state_view.deck_slots.selectable[i] {
                    continue;
                }
                let Some(ref card) = state_view.deck_slots.cards[i] else {
                    continue;
                };
                let mut dup = false;
                for prev in 0..i {
                    if state_view.deck_slots.selectable[prev] {
                        if let Some(ref prev_card) = state_view.deck_slots.cards[prev] {
                            if are_equivalent_deck_cards(vocab, prev_card, card) {
                                dup = true;
                                break;
                            }
                        }
                    }
                }
                if !dup {
                    out_mask[ACTION_DECK_SELECT_SLOT_0 + i] = true;
                    any_slot = true;
                }
            }
            if state_view.deck_select_info.can_cancel || !any_slot {
                out_mask[ACTION_DECK_SELECT_CANCEL] = true;
            }
        }
        STEP_TYPE_TREASURE => {
            if state_view.treasure_can_take {
                out_mask[ACTION_TREASURE_TAKE] = true;
            }
            if state_view.treasure_can_skip || !state_view.treasure_can_take {
                out_mask[ACTION_TREASURE_SKIP] = true;
            }
        }
        STEP_TYPE_POTION_MANAGE => {
            out_mask[ACTION_DECK_SELECT_CANCEL] = true;
            if rs.ooc_potion_actions && can_use_or_remove_potions_ooc(rm) {
                mask_ooc_any_time_potions(out_mask, true);
                for p in 0..MAX_POTION_SLOTS {
                    if belt_slots[p].is_some() {
                        out_mask[ACTION_DISCARD_POTION_0 + p] = true;
                    }
                }
            }
        }
        _ => {
            out_mask[ACTION_CARD_REWARD_SKIP] = true;
        }
    }

    if !out_mask.iter().any(|&b| b) {
        out_mask[ACTION_CARD_REWARD_SKIP] = true;
    }

    Ok(step_type)
}

// ============================================================================
// Macro Action Decoder + Built-in Combat Heuristic
// ============================================================================

/// Mirror `MacroCardSelector.GetSelectedCards` (`HeadlessCardSelector.cs:527-535`):
/// auto-select forced non-cancelable `DeckSelect` prompts when either:
/// 1) every remaining candidate must be selected (`total_selectable <= remaining_picks`), OR
/// 2) all initial candidates share a single equivalent archetype (`unique_selectable <= 1`).
fn forced_auto_deck_select_action(
    rm: &RunManager,
    sv: &ResolvedMacroState,
    vocab: &MindVocab,
) -> Option<usize> {
    if sv.step_type != STEP_TYPE_DECK_SELECT || sv.deck_select_info.can_cancel {
        return None;
    }
    let is_bundle = sv
        .deck_slots
        .pick_targets
        .iter()
        .flatten()
        .any(|t| matches!(t, DeckSelectPickTarget::BundlePick { .. }));
    let mut first_slot: Option<usize> = None;
    let mut first_card: Option<Card> = None;
    let mut total_selectable = 0usize;
    let mut unique_selectable = 0usize;

    for i in 0..MAX_DECK_SLOTS {
        if !sv.deck_slots.selectable[i] {
            continue;
        }
        let Some(ref card) = sv.deck_slots.cards[i] else {
            continue;
        };
        if first_slot.is_none() {
            first_slot = Some(i);
            first_card = Some(*card);
        }
        total_selectable += 1;
        let dup = (0..i).any(|prev| {
            sv.deck_slots.selectable[prev]
                && sv.deck_slots.cards[prev]
                    .as_ref()
                    .is_some_and(|pc| are_equivalent_deck_cards(vocab, pc, card))
        });
        if !dup {
            unique_selectable += 1;
        }
    }

    let slot = first_slot?;
    let rem = sv.deck_select_info.remaining_picks.max(1) as usize;

    // 1. `effectiveMin == effectiveMax && effectiveMin >= pool.Count` (non-bundle)
    if !is_bundle && total_selectable <= rem {
        return Some(ACTION_DECK_SELECT_SLOT_0 + slot);
    }

    // 2. `uniqueCount <= 1` across the full initial offer (including any deferred picks so far)
    if unique_selectable <= 1 {
        let picked_indices = rm.deck_select_picked_deck_indices();
        let all_picked_same = match first_card {
            Some(ref fc) => picked_indices.iter().all(|&di| {
                rm.run_state
                    .master_deck
                    .get(di)
                    .is_some_and(|pc| are_equivalent_deck_cards(vocab, pc, fc))
            }),
            None => true,
        };
        if all_picked_same {
            return Some(ACTION_DECK_SELECT_SLOT_0 + slot);
        }
    }

    None
}

/// Apply a single Macro `action_id` (`0..101`) to `rm`, returning immediate shaping reward delta.
fn apply_macro_v11_action(
    rm: &mut RunManager,
    vocab: &MindVocab,
    mask: &[bool; MACRO_ACTION_DIM],
    action_id: i32,
    minimalist_reward: bool,
    pending_shop_removal: &mut bool,
    shop_steps_in_room: &mut u32,
    potion_ops_on_current_floor: &mut u32,
    event_click_counts: &mut [u8; MAX_EVENT_OPTIONS],
) -> f32 {
    let resolved = if action_id >= 0
        && (action_id as usize) < MACRO_ACTION_DIM
        && mask[action_id as usize]
    {
        action_id as usize
    } else {
        mask.iter()
            .position(|&b| b)
            .unwrap_or(ACTION_CARD_REWARD_SKIP)
    };

    let state_view = inspect_macro_decision(rm, vocab, *pending_shop_removal);
    let (belt_slots, _) = physical_potion_belt(&rm.run_state);
    let mut shaping_reward = 0.0f32;

    // Out-of-combat Use AnyTime Potion (92..96)
    if (ACTION_USE_POTION_0..ACTION_USE_POTION_0 + MAX_POTION_SLOTS).contains(&resolved) {
        let phys = resolved - ACTION_USE_POTION_0;
        if let Some((vis_idx, _)) = belt_slots[phys] {
            let had_swap = state_view.step_type == STEP_TYPE_POTION_MANAGE
                && !rm.run_state.pending_potion_swaps.is_empty();
            if had_swap {
                // During PotionManage, `get_available_actions` is preempted by PotionSwap, so drink directly
                // using the exact same OOC effect and claim the pending reward potion into the freed slot!
                let kind = rm.run_state.remove_potion_from_belt(vis_idx);
                apply_direct_ooc_potion_effect(rm, kind);
                if rm.run_state.potions.len() < rm.run_state.potion_belt_cap() {
                    let offered = rm.run_state.pending_potion_swaps.remove(0);
                    let _ = rm.run_state.add_potion_to_belt(offered);
                }
            } else {
                *potion_ops_on_current_floor = potion_ops_on_current_floor.saturating_add(1);
                let _ = rm.take_action(RunAction::UsePotionOutOfCombat {
                    potion_slot: vis_idx,
                });
            }
        }
        return 0.0;
    }

    // Out-of-combat Discard Potion / PotionSwap replace (97..101)
    if (ACTION_DISCARD_POTION_0..ACTION_DISCARD_POTION_0 + MAX_POTION_SLOTS).contains(&resolved) {
        let phys = resolved - ACTION_DISCARD_POTION_0;
        if let Some((vis_idx, _)) = belt_slots[phys] {
            if state_view.step_type == STEP_TYPE_POTION_MANAGE {
                let _ = rm.take_action(RunAction::PotionSwap {
                    discard_slot: Some(vis_idx),
                });
            } else {
                *potion_ops_on_current_floor = potion_ops_on_current_floor.saturating_add(1);
                let _ = rm.take_action(RunAction::DiscardPotion {
                    potion_slot: vis_idx,
                });
            }
        }
        return 0.0;
    }

    match state_view.step_type {
        STEP_TYPE_MAP => {
            *shop_steps_in_room = 0;
            *potion_ops_on_current_floor = 0;
            *event_click_counts = [0; MAX_EVENT_OPTIONS];
            let branch = resolved
                .saturating_sub(ACTION_MAP_BRANCH_0)
                .min(state_view.map_candidates.len().saturating_sub(1));
            if let Some(pt) = state_view.map_candidates.get(branch) {
                let may_open_chest =
                    matches!(pt.point_type, MapPointType::Treasure | MapPointType::Unknown);
                if may_open_chest {
                    rm.run_state.reward_screen = true;
                }
                let _ = rm.take_action(RunAction::Move { col: pt.coord.col });
                if may_open_chest {
                    rm.run_state.reward_screen = false;
                }
            }
        }
        STEP_TYPE_CARD_REWARD => {
            if resolved == ACTION_CARD_REWARD_ALT && state_view.has_reroll_alt {
                let _ = rm.reroll_card_reward();
            } else if resolved == ACTION_CARD_REWARD_ALT && state_view.has_paels_wing_alt {
                let _ = rm.take_action(RunAction::SacrificeCardReward);
            } else if resolved == ACTION_CARD_REWARD_SKIP {
                let _ = rm.take_action(RunAction::PickCardReward { idx: None });
            } else if (ACTION_CARD_REWARD_PICK_0
                ..ACTION_CARD_REWARD_PICK_0 + MAX_CARD_REWARD_OPTIONS)
                .contains(&resolved)
            {
                let idx = resolved - ACTION_CARD_REWARD_PICK_0;
                if !minimalist_reward
                    && rm.card_offer_can_skip()
                    && rm.run_state.master_deck.len() >= 22
                {
                    shaping_reward -= 0.025;
                }
                let _ = rm.take_action(RunAction::PickCardReward { idx: Some(idx) });
            } else {
                let _ = rm.take_action(RunAction::PickCardReward { idx: None });
            }
        }
        STEP_TYPE_REST_SITE => {
            let idx = resolved
                .saturating_sub(ACTION_REST_OPTION_0)
                .min(state_view.rest_options.len().saturating_sub(1));
            if !minimalist_reward {
                if let Some(opt) = state_view.rest_options.get(idx) {
                    let hp_ratio_before = (rm.run_state.current_hp.max(0) as f32)
                        / (rm.run_state.max_hp.max(1) as f32);
                    let smith_avail = state_view
                        .rest_options
                        .iter()
                        .any(|o| matches!(o, RestSiteOption::Smith { enabled: true }));
                    match opt {
                        RestSiteOption::Smith { enabled: true } => {
                            shaping_reward += 0.10;
                        }
                        RestSiteOption::Rest => {
                            if smith_avail && hp_ratio_before >= 0.85 {
                                shaping_reward -= if hp_ratio_before >= 0.95 { 1.20 } else { 0.60 };
                            }
                        }
                        _ => {}
                    }
                }
            }
            let _ = rm.take_action(RunAction::RestOption { idx });
        }
        STEP_TYPE_SHOP => {
            if resolved == ACTION_SHOP_LEAVE {
                *shop_steps_in_room = 0;
                let _ = rm.take_action(RunAction::LeaveShop);
            } else if resolved == ACTION_SHOP_REMOVE_CARD {
                *shop_steps_in_room += 1;
                *pending_shop_removal = true;
            } else if (ACTION_SHOP_BUY_CARD_0..ACTION_SHOP_BUY_CARD_0 + MAX_SHOP_CARDS)
                .contains(&resolved)
            {
                *shop_steps_in_room += 1;
                let slot = resolved - ACTION_SHOP_BUY_CARD_0;
                if let Some(inv) = rm.shop_inventory() {
                    let chain_idx = if slot < 5 {
                        slot
                    } else {
                        inv.cards.len() + (slot - 5)
                    };
                    let _ = rm.take_action(RunAction::ShopBuyCard { idx: chain_idx });
                }
            } else if (ACTION_SHOP_BUY_RELIC_0..ACTION_SHOP_BUY_RELIC_0 + MAX_SHOP_RELICS)
                .contains(&resolved)
            {
                *shop_steps_in_room += 1;
                let idx = resolved - ACTION_SHOP_BUY_RELIC_0;
                let _ = rm.take_action(RunAction::ShopBuyRelic { idx });
            } else if (ACTION_SHOP_BUY_POTION_0..ACTION_SHOP_BUY_POTION_0 + MAX_SHOP_POTIONS)
                .contains(&resolved)
            {
                *shop_steps_in_room += 1;
                let idx = resolved - ACTION_SHOP_BUY_POTION_0;
                let _ = rm.take_action(RunAction::ShopBuyPotion { idx });
            } else {
                *shop_steps_in_room = 0;
                let _ = rm.take_action(RunAction::LeaveShop);
            }
        }
        STEP_TYPE_EVENT => {
            let idx = resolved.saturating_sub(ACTION_EVENT_OPTION_0);
            if state_view.is_boss_relic_event {
                *event_click_counts = [0; MAX_EVENT_OPTIONS];
                let clamped = idx.min(rm.boss_relic_options().len().saturating_sub(1));
                let _ = rm.take_action(RunAction::PickBossRelic { idx: clamped });
            } else {
                if idx < MAX_EVENT_OPTIONS {
                    event_click_counts[idx] = event_click_counts[idx].saturating_add(1);
                }
                let _ = rm.take_action(RunAction::EventChoice { idx });
            }
        }
        STEP_TYPE_DECK_SELECT => {
            if resolved == ACTION_DECK_SELECT_CANCEL {
                if *pending_shop_removal {
                    *pending_shop_removal = false;
                } else if rm.phase() == Phase::CardReward && rm.card_offer_choose_screen() {
                    let _ = rm.take_action(RunAction::PickCardReward { idx: None });
                } else if let Some(grant) = rm.run_state.pending_card_grants.first() {
                    if grant.min_pick == 0 {
                        let confirm_idx = grant.options.len();
                        let _ = rm.take_action(RunAction::GrantDeckCard { idx: confirm_idx });
                    }
                } else {
                    let _ = rm.take_action(RunAction::ConfirmDeckSelection);
                }
            } else if (ACTION_DECK_SELECT_SLOT_0..ACTION_DECK_SELECT_SLOT_0 + MAX_DECK_SLOTS)
                .contains(&resolved)
            {
                let slot = resolved - ACTION_DECK_SELECT_SLOT_0;
                let target = state_view.deck_slots.pick_targets[slot].or_else(|| {
                    state_view
                        .deck_slots
                        .pick_targets
                        .iter()
                        .copied()
                        .flatten()
                        .next()
                });
                if let Some(tgt) = target {
                    match tgt {
                        DeckSelectPickTarget::ShopRemove { deck_idx } => {
                            if !minimalist_reward {
                                if let Some(c) = rm.run_state.master_deck.get(deck_idx) {
                                    shaping_reward += removal_card_shaping(c, vocab);
                                }
                            }
                            *pending_shop_removal = false;
                            let _ = rm.take_action(RunAction::ShopRemoveCard { deck_idx });
                        }
                        DeckSelectPickTarget::RemoveOffer {
                            offer_idx,
                            deck_idx,
                        } => {
                            if !minimalist_reward {
                                if let Some(c) = rm.run_state.master_deck.get(deck_idx) {
                                    shaping_reward += removal_card_shaping(c, vocab);
                                }
                            }
                            let _ = rm.take_action(RunAction::RemoveDeckCard { idx: offer_idx });
                        }
                        DeckSelectPickTarget::UpgradeSub { sub_idx } => {
                            let _ = rm.take_action(RunAction::UpgradeDeckCard { idx: sub_idx });
                        }
                        DeckSelectPickTarget::TransformSub { sub_idx } => {
                            let _ = rm.take_action(RunAction::TransformDeckCard { idx: sub_idx });
                            if rm.run_state.pending_claws_selection.as_ref().is_some_and(|sel| {
                                sel.selected.len() >= sel.max_count
                                    || sel.selected.len() >= sel.candidates.len()
                            }) {
                                let _ = rm.take_action(RunAction::ConfirmDeckSelection);
                            }
                        }
                        DeckSelectPickTarget::EnchantSub { sub_idx } => {
                            let _ = rm.take_action(RunAction::EnchantDeckCard { idx: sub_idx });
                        }
                        DeckSelectPickTarget::SmithSub { sub_idx } => {
                            let _ = rm.take_action(RunAction::SmithCard { idx: sub_idx });
                        }
                        DeckSelectPickTarget::ExternalGrant { opt_idx } => {
                            let _ = rm.take_action(RunAction::GrantDeckCard { idx: opt_idx });
                        }
                        DeckSelectPickTarget::BundlePick { bundle_idx } => {
                            let _ = rm.take_action(RunAction::PickCardReward {
                                idx: Some(bundle_idx),
                            });
                        }
                        DeckSelectPickTarget::ChooseScreenPick { opt_idx } => {
                            let _ = rm.take_action(RunAction::PickCardReward {
                                idx: Some(opt_idx),
                            });
                        }
                    }
                } else {
                    *pending_shop_removal = false;
                }
            }
        }
        STEP_TYPE_TREASURE => {
            if rm.phase() == Phase::Rewards {
                let chest_idx = rm.reward_screen().and_then(|entries| {
                    entries.iter().find_map(|e| match e.reward {
                        sts2_core::runstate::ScreenReward::ChestRelic(_) => Some(e.index),
                        _ => None,
                    })
                });
                if let Some(idx) = chest_idx {
                    if resolved == ACTION_TREASURE_TAKE {
                        let _ = rm.take_action(RunAction::TakeReward { idx });
                        if rm.phase() == Phase::Rewards {
                            let _ = rm.take_action(RunAction::ProceedRewards);
                        }
                    } else {
                        let _ = rm.take_action(RunAction::SkipReward { idx });
                    }
                } else {
                    let _ = rm.take_action(RunAction::ProceedRewards);
                }
            } else {
                if rm.phase() == Phase::Treasure {
                    let _ = rm.take_action(RunAction::CollectTreasure);
                }
                if rm.phase() == Phase::CardReward {
                    if resolved == ACTION_TREASURE_TAKE {
                        let _ = rm.take_action(RunAction::PickRelicReward);
                    } else {
                        let _ = rm.take_action(RunAction::SkipRelic);
                    }
                }
            }
        }
        STEP_TYPE_POTION_MANAGE => {
            let _ = rm.take_action(RunAction::PotionSwap { discard_slot: None });
        }
        _ => {}
    }

    shaping_reward
}

#[inline]
fn removal_card_shaping(card: &Card, vocab: &MindVocab) -> f32 {
    if card.card_type == CardType::Curse {
        return 0.05;
    }
    if !is_starter_strike_or_defend(card, vocab)
        && (is_card_rare(card.card_id) || card.card_type == CardType::Power || card.upgraded)
    {
        return -0.15;
    }
    0.0
}

fn apply_direct_ooc_potion_effect(rm: &mut RunManager, kind: PotionKind) {
    let rs = &mut rm.run_state;
    match kind {
        PotionKind::BloodPotion => {
            let _ = rs.heal(rs.max_hp.saturating_mul(20) / 100);
        }
        PotionKind::Ambergris => {
            let _ = rs.heal(rs.max_hp.saturating_mul(50) / 100);
        }
        PotionKind::FruitJuice => rs.gain_max_hp(5),
        PotionKind::FoulPotion => rs.gain_gold(100),
        _ => {}
    }
}

/// Fast built-in combat policy for smoke testing / heuristic combat mode (`use_heuristic_combat = true`).
fn step_combat_heuristic_once(state: &mut CombatState, vocab: &MindVocab) {
    drain_auto_choices(state, vocab);
    if state.is_over {
        return;
    }
    if let Some(pc) = state.pending_choice.as_ref() {
        let sel: SmallVec<[u8; 4]> = if pc.picked.len() >= usize::from(pc.min_select) {
            SmallVec::new()
        } else {
            let next_opt = (0..pc.options.len())
                .filter_map(|i| u8::try_from(i).ok())
                .find(|i| !pc.picked.contains(i));
            match next_opt {
                Some(idx) => smallvec::smallvec![idx],
                None => SmallVec::new(),
            }
        };
        let _ = core_apply(state, Action::ResolveChoice { selection: sel });
        drain_auto_choices(state, vocab);
        return;
    }

    let legal = core_legal_actions(state);
    // Prefer playing a card (Power -> Attack -> Skill) before ending turn
    let mut best_play: Option<(i32, Action)> = None;
    for act in &legal {
        if let Action::PlayCard { hand_index, .. } = *act {
            let prio = state
                .player
                .hand
                .get(usize::from(hand_index))
                .and_then(|&uid| sts2_core::card_by_uid(&state.cards, uid))
                .map_or(1, |c| match c.card_type {
                    CardType::Power => 4,
                    CardType::Attack => 3,
                    CardType::Skill => {
                        if state.player.block < 15 {
                            3
                        } else {
                            2
                        }
                    }
                    _ => 0,
                });
            if prio > 0 && best_play.as_ref().is_none_or(|(bp, _)| prio > *bp) {
                best_play = Some((prio, act.clone()));
            }
        }
    }

    let chosen = best_play.map_or(Action::EndTurn, |(_, a)| a);
    let _ = core_apply(state, chosen);
    drain_auto_choices(state, vocab);
}

// ============================================================================
// V12 Minimalist Reward & Prioritized Snapshot Pool Helpers
// ============================================================================

#[inline]
fn hp_pot(hp: i32, max_hp: i32, hp_concavity: f32) -> f32 {
    ((hp.max(0) as f32) / (max_hp.max(1) as f32))
        .clamp(0.0, 1.0)
        .powf(hp_concavity)
}

#[inline]
fn combat_potion_waste_penalty(
    used_potion: bool,
    is_boss: bool,
    is_elite: bool,
    pre_hp_ratio: f32,
) -> f32 {
    if used_potion && !is_boss {
        if is_elite {
            0.10
        } else if pre_hp_ratio >= 0.50 {
            0.40
        } else {
            0.15
        }
    } else {
        0.0
    }
}

#[inline]
fn combat_terminal_minimalist_bonus(
    won: bool,
    is_elite: bool,
    is_boss: bool,
    is_first_double_boss: bool,
    act_idx0: u8,
) -> f32 {
    if !won {
        return -3.50;
    }
    if is_elite {
        0.30
    } else if is_boss {
        if is_first_double_boss {
            3.00
        } else {
            match act_idx0 {
                0 => 1.50,
                1 => 5.00,
                _ => 24.00,
            }
        }
    } else {
        0.0
    }
}

#[inline]
fn combat_initial_total_enemy_hp(state: &CombatState) -> i32 {
    let mut sum: i32 = 0;
    for &uid in &state.enemy_uids {
        if state.is_removed_corpse(uid) {
            continue;
        }
        if let Some(c) = creature_by_id(&state.creatures, uid.0) {
            if !c.is_beaten_sentinel() {
                sum = sum.saturating_add(c.max_hp.max(c.current_hp).max(0));
            }
        }
    }
    sum
}

#[inline]
fn read_test_subject_state(state: &CombatState) -> Option<(i32, i32, i32)> {
    for &uid in &state.enemy_uids {
        if let Some(c) = creature_by_id(&state.creatures, uid.0) {
            if c.species == Some(MonsterKind::TestSubject) {
                let mut found_adaptable = None;
                for &puid in &c.powers {
                    if let Some(p) = state.powers.get_by_id(puid.0) {
                        if p.kind == PowerKind::Adaptable {
                            found_adaptable = Some(p.counter);
                            break;
                        }
                    }
                }
                let completed_phases = found_adaptable.unwrap_or(2).clamp(0, 2);
                return Some((completed_phases, c.current_hp.max(0), c.max_hp.max(1)));
            }
        }
    }
    None
}

#[inline]
fn compute_boss_defeat_progress(state: &CombatState, combat_start_total_enemy_hp: i32) -> f32 {
    if let Some((completed_phases, cur_hp, cur_max_hp)) = read_test_subject_state(state) {
        let phase_prog = (1.0 - (cur_hp as f32) / (cur_max_hp as f32)).clamp(0.0, 1.0);
        return clamp_scalar(((completed_phases as f32) + phase_prog) / 3.0, 0.0, 1.0);
    }
    let sum_alive_hp = total_alive_enemy_hp(state).max(0) as f32;
    let cur_max_sum = combat_initial_total_enemy_hp(state);
    let denom = combat_start_total_enemy_hp.max(cur_max_sum).max(1) as f32;
    clamp_scalar(1.0 - (sum_alive_hp / denom), 0.0, 1.0)
}

#[inline]
fn boss_defeat_progress_bonus(won: bool, is_boss: bool, act_idx0: u8, boss_prog: f32) -> f32 {
    if won || !is_boss {
        return 0.0;
    }
    let prog = clamp_scalar(boss_prog, 0.0, 1.0);
    match act_idx0 {
        0 => 0.0,
        1 => 1.0 * prog,
        _ => 3.0 * prog,
    }
}

#[inline]
fn snapshot_combat_terminal_minimalist_bonus(
    won: bool,
    is_elite: bool,
    is_boss: bool,
    act_idx0: u8,
) -> f32 {
    if !won {
        return -3.50;
    }
    if is_boss {
        match act_idx0 {
            0 => 2.50,
            1 => 4.00,
            _ => 5.00,
        }
    } else if is_elite {
        2.50
    } else {
        1.00
    }
}

#[inline]
fn snapshot_boss_defeat_progress_bonus(
    won: bool,
    is_boss: bool,
    act_idx0: u8,
    boss_prog: f32,
) -> f32 {
    if won || !is_boss {
        return 0.0;
    }
    let prog = clamp_scalar(boss_prog, 0.0, 1.0);
    match act_idx0 {
        0 => 0.0,
        1 => 1.0 * prog,
        _ => 1.5 * prog,
    }
}

const SNAP_BUCKET_A2_ELITE: usize = 0;
const SNAP_BUCKET_A2_BOSS: usize = 1;
const SNAP_BUCKET_A3_ELITE: usize = 2;
const SNAP_BUCKET_A3_BOSS: usize = 3;
const SNAP_BUCKET_WEIGHTS: [f64; 4] = [0.15, 0.25, 0.15, 0.45];
/// Source target weights inside each bucket: 50% Codex v0.111.1 / 25% Live Teacher / 25% Live Learner
const SNAP_SOURCE_WEIGHTS: [f64; 3] = [0.50, 0.25, 0.25];
const SNAP_SOURCE_CODEX: u8 = 0;
const SNAP_SOURCE_TEACHER: u8 = 1;
const SNAP_SOURCE_LEARNER: u8 = 2;
const CODEX_SNAP_ID_FLAG: u64 = 1u64 << 62;
const SNAP_A1_FALLBACK_CAP: usize = 64;

#[derive(Deserialize)]
struct RawCodexCacheFile {
    #[serde(default)]
    states: Vec<RawCodexStateJson>,
}

const fn default_codex_ench_amt() -> i32 {
    1
}

#[derive(Deserialize)]
struct RawCodexEnchantmentJson {
    id: String,
    #[serde(default = "default_codex_ench_amt")]
    amount: i32,
}

#[derive(Deserialize)]
struct RawCodexCardJson {
    id: String,
    #[serde(default)]
    upgrade_level: i32,
    #[serde(default)]
    enchantment: Option<RawCodexEnchantmentJson>,
}

#[derive(Deserialize)]
struct RawCodexStateJson {
    #[serde(default)]
    state_id: String,
    #[serde(default)]
    build_id: Option<String>,
    #[serde(default)]
    ascension: i32,
    bucket: String,
    act: u8,
    floor: i32,
    room_type: String,
    encounter: String,
    current_hp: i32,
    max_hp: i32,
    #[serde(default)]
    deck: Vec<String>,
    #[serde(default)]
    deck_cards: Vec<RawCodexCardJson>,
    #[serde(default)]
    relics: Vec<String>,
    #[serde(default)]
    potions: Vec<String>,
}

#[derive(Clone, Debug)]
struct CodexCardSpec {
    id: String,
    upgrade_level: i32,
    enchantment: Option<(String, i32)>,
}

#[derive(Clone, Debug)]
struct CodexEntrySpec {
    #[allow(dead_code)]
    state_id: String,
    #[allow(dead_code)]
    build_id: String,
    #[allow(dead_code)]
    source_ascension: i32,
    act: u8,
    floor: i32,
    room_type: RoomType,
    room_type_str: &'static str,
    encounter: String,
    current_hp: i32,
    max_hp: i32,
    cards: Vec<CodexCardSpec>,
    relics: Vec<String>,
    potions: Vec<String>,
}

#[inline]
fn strip_codex_prefix(raw: &str) -> String {
    let s = raw.trim();
    match s.split_once('.') {
        Some((_, rest)) => rest.trim().to_string(),
        None => s.to_string(),
    }
}

fn parse_codex_card_wire(raw: &str) -> CodexCardSpec {
    let (main, ench_part) = match raw.split_once('@') {
        Some((m, e)) => (m, Some(e)),
        None => (raw, None),
    };
    let (base_id, upgrade_level) = match main.split_once('+') {
        Some((b, lvl_s)) => (b, lvl_s.trim().parse::<i32>().unwrap_or(1)),
        None => (main, 0),
    };
    let enchantment = ench_part.map(|ep| {
        if let Some((eid, amt_s)) = ep.split_once(':') {
            (
                strip_codex_prefix(eid),
                amt_s.trim().parse::<i32>().unwrap_or(1),
            )
        } else {
            (strip_codex_prefix(ep), 1)
        }
    });
    CodexCardSpec {
        id: strip_codex_prefix(base_id),
        upgrade_level,
        enchantment,
    }
}

#[inline]
fn format_codex_card_wire(c: &CodexCardSpec) -> String {
    let mut s = c.id.clone();
    if c.upgrade_level >= 1 {
        s.push_str("+1");
    }
    if let Some((ref eid, amt)) = c.enchantment {
        s.push('@');
        s.push_str(eid);
        s.push(':');
        s.push_str(&amt.to_string());
    }
    s
}

#[inline]
fn compute_codex_potion_slots(relics: &[String], target_asc: u8) -> u8 {
    let mut slots: i32 = 3 - i32::from(target_asc >= 4);
    for r in relics {
        slots += match r.as_str() {
            "POTION_BELT" => 2,
            "PHIAL_HOLSTER" => 1,
            "ALCHEMICAL_COFFER" => 4,
            _ => 0,
        };
    }
    slots.max(1).min(255) as u8
}

fn load_codex_cache_into_buckets(path: &str) -> Result<[Vec<CodexPoolEntry>; 4], String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read codex cache {path:?}: {e}"))?;
    let parsed: RawCodexCacheFile = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse codex cache {path:?}: {e}"))?;

    let mut buckets: [Vec<CodexPoolEntry>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for st in parsed.states {
        let b_idx = match st.bucket.as_str() {
            "A2_ELITE" => SNAP_BUCKET_A2_ELITE,
            "A2_BOSS" => SNAP_BUCKET_A2_BOSS,
            "A3_ELITE" => SNAP_BUCKET_A3_ELITE,
            "A3_BOSS" => SNAP_BUCKET_A3_BOSS,
            other => {
                return Err(format!(
                    "Unknown codex bucket {other:?} in state {}",
                    st.state_id
                ));
            }
        };
        let (room_type, room_type_str) = match st.room_type.trim().to_ascii_lowercase().as_str() {
            "boss" => (RoomType::Boss, "boss"),
            "elite" => (RoomType::Elite, "elite"),
            other => {
                return Err(format!(
                    "Unsupported codex room_type {other:?} in state {}",
                    st.state_id
                ));
            }
        };
        let cards: Vec<CodexCardSpec> = if !st.deck_cards.is_empty() {
            st.deck_cards
                .into_iter()
                .map(|c| CodexCardSpec {
                    id: strip_codex_prefix(&c.id),
                    upgrade_level: c.upgrade_level,
                    enchantment: c
                        .enchantment
                        .filter(|e| !e.id.trim().is_empty())
                        .map(|e| (strip_codex_prefix(&e.id), e.amount)),
                })
                .collect()
        } else {
            st.deck
                .iter()
                .map(|w| parse_codex_card_wire(w))
                .collect()
        };
        let relics: Vec<String> = st.relics.iter().map(|r| strip_codex_prefix(r)).collect();
        let potions: Vec<String> = st.potions.iter().map(|p| strip_codex_prefix(p)).collect();
        let encounter = strip_codex_prefix(&st.encounter);
        let build_id = st
            .build_id
            .filter(|b| b == "v0.111.1" || b == "v0.111.0")
            .unwrap_or_else(|| "v0.111.1".to_string());

        let idx_in_bucket = buckets[b_idx].len();
        let id = CODEX_SNAP_ID_FLAG | ((b_idx as u64) << 32) | (idx_in_bucket as u64);
        buckets[b_idx].push(CodexPoolEntry {
            id,
            spec: Arc::new(CodexEntrySpec {
                state_id: st.state_id,
                build_id,
                source_ascension: st.ascension,
                act: st.act.clamp(1, 3),
                floor: st.floor,
                room_type,
                room_type_str,
                encounter,
                current_hp: st.current_hp,
                max_hp: st.max_hp,
                cards,
                relics,
                potions,
            }),
            attempts: 0,
            losses: 0,
        });
    }
    Ok(buckets)
}

fn instantiate_codex_entry(
    spec: &CodexEntrySpec,
    env_ascension: u8,
    seed: u64,
) -> Result<RunManager, String> {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<RunManager, String> {
        let target_asc = env_ascension.min(10);
        let game_version = GameVersion::V0_111_0;
        let filtered_cards: Vec<&CodexCardSpec> = spec
            .cards
            .iter()
            .filter(|c| !(target_asc < 10 && c.id == "ASCENDERS_BANE"))
            .collect();
        if filtered_cards.is_empty() {
            return Err("Codex entry deck empty after ascension filter".to_string());
        }

        let deck_wire: Vec<String> = filtered_cards
            .iter()
            .map(|c| format_codex_card_wire(c))
            .collect();
        let potion_slots = compute_codex_potion_slots(&spec.relics, target_asc);
        let potions: Vec<String> = spec
            .potions
            .iter()
            .take(usize::from(potion_slots))
            .cloned()
            .collect();
        let max_hp = spec.max_hp.max(1);
        let cur_hp = spec.current_hp.clamp(1, max_hp);

        let mut cs = sts2_wire::scenario::build_scenario_state_for_version_with_slots(
            game_version,
            seed,
            "Ironclad",
            &deck_wire,
            cur_hp,
            max_hp,
            &spec.relics,
            &potions,
            &spec.encounter,
            target_asc,
            None,
            None,
            Some(potion_slots),
        )?;
        let act = spec.act.clamp(1, 3);
        cs.act_index = act;
        cs.total_floor = u16::try_from(spec.floor.max(0)).unwrap_or(0);

        let rm_seed = ((seed as i32) & 0x7FFF_FFFF).max(1);
        let (mut rm, _) = sts2_wire::run_builder::build_run(&sts2_wire::run_builder::RunOptions {
            seed: rm_seed,
            character: "Ironclad",
            deck: None,
            max_hp: None,
            string_seed: None,
            ascension_level: target_asc,
            neow_start: false,
            interactive_card_removal: None,
            direct_event_relic_grant: None,
            interactive_card_upgrade: None,
            interactive_card_transform: None,
            interactive_potion_swap: false,
            ooc_potion_actions: false,
            deck_select_screens: false,
            reward_screen: false,
            act1: "roll",
            game_version: Some("v0.111.0"),
            mode: None,
            game_mode: None,
        })?;

        // Mirror `debug_set_loadout(None, relics)`
        let mut resolved_relics = Vec::with_capacity(spec.relics.len());
        for rname in &spec.relics {
            let rid = sts2_wire::graft::resolve_relic_id(rname, game_version)
                .ok_or_else(|| format!("unknown codex relic id {rname:?}"))?;
            resolved_relics.push(rid);
        }
        for &rid in &resolved_relics {
            rm.run_state.remove_relic_from_grab_bags(rid);
        }
        rm.run_state.relics = resolved_relics.into_iter().collect();

        // Mirror `debug_set_master_deck(master_specs)`
        let mut master_cards = Vec::with_capacity(filtered_cards.len());
        for c in &filtered_cards {
            let gspec = sts2_wire::graft::CardSpec {
                id: c.id.clone(),
                upgraded: c.upgrade_level >= 1,
                enchantment: c.enchantment.clone(),
            };
            if let Ok(card) = sts2_wire::graft::build_card(&gspec, game_version) {
                master_cards.push(card);
            }
        }
        rm.debug_set_master_deck(master_cards);

        rm.run_state.headless_test_mode = true;
        rm.run_state.act_index = act;
        rm.run_state.total_floor = (spec.floor - i32::from(act)).max(0);
        rm.run_state.current_hp = cs.player.current_hp;
        rm.run_state.max_hp = cs.player.max_hp;
        rm.run_state.max_potion_slots = i32::from(potion_slots);
        rm.run_state.potions = cs.player.potions.iter().copied().collect();
        if spec.room_type == RoomType::Boss {
            if let Some(def) = sts2_content::encounters::find(&spec.encounter) {
                if let Some(gen) = rm.run_state.generated_rooms.get_mut(usize::from(act - 1)) {
                    gen.boss_id = def.id;
                }
            }
        }

        sts2_wire::graft::set_combat_encounter(&mut rm, &spec.encounter)?;
        rm.debug_enter_combat(cs, spec.room_type);
        let _ = spec.room_type_str;
        Ok(rm)
    }));
    match res {
        Ok(inner) => inner,
        Err(_) => Err(format!(
            "Panic while instantiating codex state {} ({})",
            spec.state_id, spec.encounter
        )),
    }
}

struct SnapshotEntry {
    id: u64,
    rm: RunManager,
    from_teacher: bool,
    #[allow(dead_code)]
    act_index: u8,
    #[allow(dead_code)]
    is_boss: bool,
    #[allow(dead_code)]
    is_elite: bool,
    #[allow(dead_code)]
    floor: i32,
    attempts: u32,
    losses: u32,
}

struct CodexPoolEntry {
    id: u64,
    spec: Arc<CodexEntrySpec>,
    attempts: u32,
    losses: u32,
}

enum SampledSnapshotPayload {
    Live(Box<RunManager>),
    Codex(Arc<CodexEntrySpec>),
}

#[inline]
fn loss_rate_weight(attempts: u32, losses: u32) -> f64 {
    ((f64::from(losses) + 1.0) / (f64::from(attempts) + 2.0)).max(1e-6)
}

#[inline]
fn next_rng_f64_01(rng: &mut Xoshiro256PlusPlus) -> f64 {
    ((rng.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

struct SnapshotPool {
    max_snapshots: usize,
    #[allow(dead_code)]
    bucket_caps: [usize; 4],
    teacher_caps: [usize; 4],
    learner_caps: [usize; 4],
    a1_cap: usize,
    next_id: u64,
    total_completed: usize,
    codex_completed: usize,
    teacher_completed: usize,
    learner_completed: usize,
    teacher_buckets: [VecDeque<SnapshotEntry>; 4],
    learner_buckets: [VecDeque<SnapshotEntry>; 4],
    codex_buckets: [Vec<CodexPoolEntry>; 4],
    a1_fallback: VecDeque<SnapshotEntry>,
}

type SnapshotPoolHandle = Option<Arc<Mutex<SnapshotPool>>>;

impl SnapshotPool {
    fn new(max_snapshots: usize, codex_cache_path: Option<&str>) -> Result<Self, String> {
        let (bucket_caps, a1_cap) = if max_snapshots == 0 {
            ([0; 4], 0)
        } else {
            let min_one = usize::from(max_snapshots < 16);
            (
                [
                    (max_snapshots * 3 / 16).max(min_one),
                    (max_snapshots * 4 / 16).max(min_one),
                    (max_snapshots * 3 / 16).max(min_one),
                    (max_snapshots * 6 / 16).max(min_one),
                ],
                SNAP_A1_FALLBACK_CAP.min(max_snapshots),
            )
        };
        let mut teacher_caps = [0usize; 4];
        let mut learner_caps = [0usize; 4];
        for b in 0..4 {
            let cap = bucket_caps[b];
            if cap > 0 {
                teacher_caps[b] = (cap / 2).max(1);
                learner_caps[b] = (cap - cap / 2).max(1);
            }
        }
        let codex_buckets = match codex_cache_path {
            Some(path) if !path.trim().is_empty() => load_codex_cache_into_buckets(path)?,
            _ => [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
        };
        Ok(Self {
            max_snapshots,
            bucket_caps,
            teacher_caps,
            learner_caps,
            a1_cap,
            next_id: 1,
            total_completed: 0,
            codex_completed: 0,
            teacher_completed: 0,
            learner_completed: 0,
            teacher_buckets: [
                VecDeque::with_capacity(teacher_caps[0].min(256)),
                VecDeque::with_capacity(teacher_caps[1].min(256)),
                VecDeque::with_capacity(teacher_caps[2].min(256)),
                VecDeque::with_capacity(teacher_caps[3].min(256)),
            ],
            learner_buckets: [
                VecDeque::with_capacity(learner_caps[0].min(256)),
                VecDeque::with_capacity(learner_caps[1].min(256)),
                VecDeque::with_capacity(learner_caps[2].min(256)),
                VecDeque::with_capacity(learner_caps[3].min(256)),
            ],
            codex_buckets,
            a1_fallback: VecDeque::with_capacity(a1_cap),
        })
    }

    #[inline]
    fn act23_live_len(&self) -> usize {
        (0..4)
            .map(|b| self.teacher_buckets[b].len() + self.learner_buckets[b].len())
            .sum()
    }

    #[inline]
    fn act23_codex_len(&self) -> usize {
        self.codex_buckets.iter().map(Vec::len).sum()
    }

    #[inline]
    fn bucket_has_any(&self, b: usize) -> bool {
        !self.codex_buckets[b].is_empty()
            || !self.teacher_buckets[b].is_empty()
            || !self.learner_buckets[b].is_empty()
    }

    fn push(
        &mut self,
        rm: RunManager,
        act_index: u8,
        is_boss: bool,
        is_elite: bool,
        floor: i32,
        from_teacher: bool,
    ) {
        if self.max_snapshots == 0 || (!is_boss && !is_elite) {
            return;
        }
        let act_clamped = act_index.max(1);
        if act_clamped <= 1 {
            if self.act23_live_len() > 0 || self.act23_codex_len() > 0 || self.a1_cap == 0 {
                return;
            }
            while self.a1_fallback.len() >= self.a1_cap {
                self.a1_fallback.pop_front();
            }
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            self.a1_fallback.push_back(SnapshotEntry {
                id,
                rm,
                from_teacher,
                act_index: act_clamped,
                is_boss,
                is_elite,
                floor,
                attempts: 0,
                losses: 0,
            });
            return;
        }

        let b_idx = if act_clamped == 2 {
            if is_boss {
                SNAP_BUCKET_A2_BOSS
            } else {
                SNAP_BUCKET_A2_ELITE
            }
        } else if is_boss {
            SNAP_BUCKET_A3_BOSS
        } else {
            SNAP_BUCKET_A3_ELITE
        };
        let (target_deque, sub_cap) = if from_teacher {
            (&mut self.teacher_buckets[b_idx], self.teacher_caps[b_idx])
        } else {
            (&mut self.learner_buckets[b_idx], self.learner_caps[b_idx])
        };
        if sub_cap == 0 {
            return;
        }
        if !self.a1_fallback.is_empty() {
            self.a1_fallback.clear();
        }
        while target_deque.len() >= sub_cap {
            target_deque.pop_front();
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        target_deque.push_back(SnapshotEntry {
            id,
            rm,
            from_teacher,
            act_index: act_clamped,
            is_boss,
            is_elite,
            floor,
            attempts: 0,
            losses: 0,
        });
    }

    fn record_outcome(&mut self, snapshot_id: u64, won: bool) {
        self.total_completed = self.total_completed.saturating_add(1);
        if (snapshot_id & CODEX_SNAP_ID_FLAG) != 0 {
            self.codex_completed = self.codex_completed.saturating_add(1);
            let b_idx = ((snapshot_id >> 32) & 0xFFFF) as usize;
            let entry_idx = (snapshot_id & 0xFFFF_FFFF) as usize;
            if let Some(bucket) = self.codex_buckets.get_mut(b_idx) {
                if let Some(entry) = bucket.get_mut(entry_idx) {
                    entry.attempts = entry.attempts.saturating_add(1);
                    if !won {
                        entry.losses = entry.losses.saturating_add(1);
                    }
                }
            }
            return;
        }
        if let Some(entry) = self
            .teacher_buckets
            .iter_mut()
            .chain(self.learner_buckets.iter_mut())
            .flat_map(|b| b.iter_mut())
            .chain(self.a1_fallback.iter_mut())
            .find(|e| e.id == snapshot_id)
        {
            entry.attempts = entry.attempts.saturating_add(1);
            if !won {
                entry.losses = entry.losses.saturating_add(1);
            }
            if entry.from_teacher {
                self.teacher_completed = self.teacher_completed.saturating_add(1);
            } else {
                self.learner_completed = self.learner_completed.saturating_add(1);
            }
        }
    }

    fn pick_weighted_live<'a>(
        deque: &'a VecDeque<SnapshotEntry>,
        rng: &mut Xoshiro256PlusPlus,
    ) -> &'a SnapshotEntry {
        let total_w: f64 = deque
            .iter()
            .map(|e| loss_rate_weight(e.attempts, e.losses))
            .sum();
        let mut pick_idx = deque.len() - 1;
        if total_w > 0.0 {
            let mut target = next_rng_f64_01(rng) * total_w;
            for (i, e) in deque.iter().enumerate() {
                target -= loss_rate_weight(e.attempts, e.losses);
                if target <= 0.0 {
                    pick_idx = i;
                    break;
                }
            }
        }
        &deque[pick_idx]
    }

    fn pick_weighted_codex<'a>(
        vec: &'a [CodexPoolEntry],
        rng: &mut Xoshiro256PlusPlus,
    ) -> &'a CodexPoolEntry {
        let total_w: f64 = vec
            .iter()
            .map(|e| loss_rate_weight(e.attempts, e.losses))
            .sum();
        let mut pick_idx = vec.len() - 1;
        if total_w > 0.0 {
            let mut target = next_rng_f64_01(rng) * total_w;
            for (i, e) in vec.iter().enumerate() {
                target -= loss_rate_weight(e.attempts, e.losses);
                if target <= 0.0 {
                    pick_idx = i;
                    break;
                }
            }
        }
        &vec[pick_idx]
    }

    fn sample_meta(
        &self,
        rng: &mut Xoshiro256PlusPlus,
    ) -> Option<(Option<usize>, u8, usize)> {
        let mut active_w_sum = 0.0f64;
        let mut last_nonempty: Option<usize> = None;
        for b in 0..4 {
            if self.bucket_has_any(b) {
                active_w_sum += SNAP_BUCKET_WEIGHTS[b];
                last_nonempty = Some(b);
            }
        }
        if let Some(fallback_b) = last_nonempty {
            let mut chosen_b = fallback_b;
            if active_w_sum > 0.0 {
                let mut target_b = next_rng_f64_01(rng) * active_w_sum;
                for b in 0..4 {
                    if !self.bucket_has_any(b) {
                        continue;
                    }
                    target_b -= SNAP_BUCKET_WEIGHTS[b];
                    if target_b <= 0.0 {
                        chosen_b = b;
                        break;
                    }
                }
            }
            let non_empty = [
                !self.codex_buckets[chosen_b].is_empty(),
                !self.teacher_buckets[chosen_b].is_empty(),
                !self.learner_buckets[chosen_b].is_empty(),
            ];
            let mut src_w_sum = 0.0f64;
            let mut last_src = 0u8;
            for s in 0..3 {
                if non_empty[s] {
                    src_w_sum += SNAP_SOURCE_WEIGHTS[s];
                    last_src = s as u8;
                }
            }
            let mut chosen_src = last_src;
            if src_w_sum > 0.0 {
                let mut target_s = next_rng_f64_01(rng) * src_w_sum;
                for s in 0..3 {
                    if !non_empty[s] {
                        continue;
                    }
                    target_s -= SNAP_SOURCE_WEIGHTS[s];
                    if target_s <= 0.0 {
                        chosen_src = s as u8;
                        break;
                    }
                }
            }
            return Some((Some(chosen_b), chosen_src, 0));
        }
        if !self.a1_fallback.is_empty() {
            return Some((None, SNAP_SOURCE_LEARNER, 0));
        }
        None
    }

    fn sample_candidate(
        &self,
        rng: &mut Xoshiro256PlusPlus,
    ) -> Option<(Option<usize>, u8, u64, SampledSnapshotPayload)> {
        let (bucket_opt, src, _) = self.sample_meta(rng)?;
        match bucket_opt {
            Some(b) => match src {
                SNAP_SOURCE_CODEX => {
                    let chosen = Self::pick_weighted_codex(&self.codex_buckets[b], rng);
                    Some((
                        Some(b),
                        SNAP_SOURCE_CODEX,
                        chosen.id,
                        SampledSnapshotPayload::Codex(Arc::clone(&chosen.spec)),
                    ))
                }
                SNAP_SOURCE_TEACHER => {
                    let chosen = Self::pick_weighted_live(&self.teacher_buckets[b], rng);
                    Some((
                        Some(b),
                        SNAP_SOURCE_TEACHER,
                        chosen.id,
                        SampledSnapshotPayload::Live(Box::new(chosen.rm.clone())),
                    ))
                }
                _ => {
                    let chosen = Self::pick_weighted_live(&self.learner_buckets[b], rng);
                    Some((
                        Some(b),
                        SNAP_SOURCE_LEARNER,
                        chosen.id,
                        SampledSnapshotPayload::Live(Box::new(chosen.rm.clone())),
                    ))
                }
            },
            None => {
                let chosen = Self::pick_weighted_live(&self.a1_fallback, rng);
                let src_flag = if chosen.from_teacher {
                    SNAP_SOURCE_TEACHER
                } else {
                    SNAP_SOURCE_LEARNER
                };
                Some((
                    None,
                    src_flag,
                    chosen.id,
                    SampledSnapshotPayload::Live(Box::new(chosen.rm.clone())),
                ))
            }
        }
    }

    fn stats(&self) -> (usize, usize, usize) {
        let act23_len = self.act23_live_len();
        let pool_len = act23_len + self.a1_fallback.len();
        (pool_len, act23_len, self.total_completed)
    }

    fn bucket_counts(&self) -> (usize, usize, usize, usize) {
        (
            self.teacher_buckets[SNAP_BUCKET_A2_ELITE].len()
                + self.learner_buckets[SNAP_BUCKET_A2_ELITE].len(),
            self.teacher_buckets[SNAP_BUCKET_A2_BOSS].len()
                + self.learner_buckets[SNAP_BUCKET_A2_BOSS].len(),
            self.teacher_buckets[SNAP_BUCKET_A3_ELITE].len()
                + self.learner_buckets[SNAP_BUCKET_A3_ELITE].len(),
            self.teacher_buckets[SNAP_BUCKET_A3_BOSS].len()
                + self.learner_buckets[SNAP_BUCKET_A3_BOSS].len(),
        )
    }

    fn teacher_bucket_counts(&self) -> (usize, usize, usize, usize) {
        (
            self.teacher_buckets[SNAP_BUCKET_A2_ELITE].len(),
            self.teacher_buckets[SNAP_BUCKET_A2_BOSS].len(),
            self.teacher_buckets[SNAP_BUCKET_A3_ELITE].len(),
            self.teacher_buckets[SNAP_BUCKET_A3_BOSS].len(),
        )
    }

    fn learner_bucket_counts(&self) -> (usize, usize, usize, usize) {
        (
            self.learner_buckets[SNAP_BUCKET_A2_ELITE].len(),
            self.learner_buckets[SNAP_BUCKET_A2_BOSS].len(),
            self.learner_buckets[SNAP_BUCKET_A3_ELITE].len(),
            self.learner_buckets[SNAP_BUCKET_A3_BOSS].len(),
        )
    }

    fn codex_bucket_counts(&self) -> (usize, usize, usize, usize) {
        (
            self.codex_buckets[SNAP_BUCKET_A2_ELITE].len(),
            self.codex_buckets[SNAP_BUCKET_A2_BOSS].len(),
            self.codex_buckets[SNAP_BUCKET_A3_ELITE].len(),
            self.codex_buckets[SNAP_BUCKET_A3_BOSS].len(),
        )
    }

    fn source_completed_counts(&self) -> (usize, usize, usize) {
        (
            self.codex_completed,
            self.teacher_completed,
            self.learner_completed,
        )
    }
}

// ============================================================================
// Single Worker State Machine & Vectorized Rayon Environment (`VecMacroV11Env`)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WorkerStopReason {
    MacroReady,
    NeedCombatStep,
    EpisodeFinished {
        boss_win: bool,
        terminated: bool,
        truncated: bool,
    },
}

struct SingleMacroWorker {
    idx: usize,
    base_seed: i32,
    char_spec: CharSpec,
    ascension: u8,
    normal_potion_guard: bool,
    act1_mode: &'static str,
    minimalist_reward: bool,
    hp_concavity: f32,
    is_snapshot_worker: bool,
    is_teacher_worker: bool,
    active_snapshot_id: Option<u64>,
    last_captured_combat_key: Option<(u64, i32, bool)>,
    next_seed_override: Option<String>,
    rng: Xoshiro256PlusPlus,
    episode_count: u64,

    rm: Option<RunManager>,
    pending_shop_removal: bool,
    shop_steps_in_room: u32,
    potion_ops_on_current_floor: u32,
    event_click_counts: [u8; MAX_EVENT_OPTIONS],
    active_event_entry: Option<&'static str>,

    // Macro reward & episode trackers
    acc_macro_reward: f32,
    last_macro_hp: i32,
    last_macro_hp_pot: f32,
    last_floor_rewarded: i32,
    floors_reached: i32,
    combats_won: i32,
    macro_steps_this_ep: u32,
    last_combat_turn: i32,
    last_enemy_hp: i32,

    // Active combat tracking for batched callback
    combat_turn_tracker: u16,
    combat_actions_this_turn: u32,
    combat_start_hp_pot: f32,
    combat_start_total_enemy_hp: i32,
    last_combat_mask: [bool; COMBAT_ACTION_DIM],
    last_macro_mask: [bool; MACRO_ACTION_DIM],
    current_step_type: u8,

    // Episode completion bookkeeping for the current Macro step
    done_this_step: bool,
    pending_done_record: Option<MacroDoneRecord>,
}

impl SingleMacroWorker {
    fn new(
        idx: usize,
        base_seed: i32,
        char_spec: CharSpec,
        ascension: u8,
        normal_potion_guard: bool,
        act1_mode: &'static str,
        minimalist_reward: bool,
        hp_concavity: f32,
        is_snapshot_worker: bool,
    ) -> Self {
        let seed64 = (u64::from(base_seed as u32))
            .wrapping_add((idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Self {
            idx,
            base_seed,
            char_spec,
            ascension,
            normal_potion_guard,
            act1_mode,
            minimalist_reward,
            hp_concavity,
            is_snapshot_worker,
            is_teacher_worker: false,
            active_snapshot_id: None,
            last_captured_combat_key: None,
            next_seed_override: None,
            rng: Xoshiro256PlusPlus::seed_from_u64(seed64),
            episode_count: 0,
            rm: None,
            pending_shop_removal: false,
            shop_steps_in_room: 0,
            potion_ops_on_current_floor: 0,
            event_click_counts: [0; MAX_EVENT_OPTIONS],
            active_event_entry: None,
            acc_macro_reward: 0.0,
            last_macro_hp: 80,
            last_macro_hp_pot: 1.0,
            last_floor_rewarded: 1,
            floors_reached: 1,
            combats_won: 0,
            macro_steps_this_ep: 0,
            last_combat_turn: 0,
            last_enemy_hp: 0,
            combat_turn_tracker: 1,
            combat_actions_this_turn: 0,
            combat_start_hp_pot: 1.0,
            combat_start_total_enemy_hp: 0,
            last_combat_mask: [false; COMBAT_ACTION_DIM],
            last_macro_mask: [false; MACRO_ACTION_DIM],
            current_step_type: STEP_TYPE_EVENT,
            done_this_step: false,
            pending_done_record: None,
        }
    }

    #[inline]
    fn current_hp_and_max(&self) -> (i32, i32) {
        let Some(ref rm) = self.rm else {
            return (80, 80);
        };
        if rm.phase() == Phase::Combat {
            if let Some(ref c) = rm.combat {
                return (c.player.current_hp.max(0), c.player.max_hp.max(1));
            }
        }
        (rm.run_state.current_hp.max(0), rm.run_state.max_hp.max(1))
    }

    #[inline]
    fn sync_macro_hp_baseline(&mut self) {
        let (cur_hp, max_hp) = self.current_hp_and_max();
        self.last_macro_hp = cur_hp;
        self.last_macro_hp_pot = hp_pot(cur_hp, max_hp, self.hp_concavity);
    }

    fn spawn_fresh_run(&mut self) {
        self.episode_count += 1;
        let ep = self.episode_count;
        let (char_name, _) = self.char_spec.resolve(&mut self.rng);
        let pinned_seed = self.next_seed_override.take();

        for attempt in 0..8u64 {
            let seed_str = if let Some(ref custom) = pinned_seed {
                if attempt == 0 {
                    custom.clone()
                } else {
                    format!("{custom}R{attempt}")
                }
            } else if attempt == 0 {
                format!("M2AE{:03}P{:06}", self.idx, ep)
            } else {
                format!("M2AE{:03}P{:06}R{}", self.idx, ep, attempt)
            };
            let built = sts2_wire::run_builder::build_run(&sts2_wire::run_builder::RunOptions {
                seed: self.base_seed,
                character: char_name,
                deck: None,
                max_hp: None,
                string_seed: Some(&seed_str),
                ascension_level: self.ascension,
                neow_start: true,
                interactive_card_removal: Some(true),
                direct_event_relic_grant: Some(true),
                interactive_card_upgrade: Some(true),
                interactive_card_transform: Some(true),
                interactive_potion_swap: true,
                ooc_potion_actions: true,
                deck_select_screens: true,
                reward_screen: false,
                act1: self.act1_mode,
                game_version: Some("v0.111.0"),
                mode: None,
                game_mode: None,
            });
            if let Ok((mut rm, _)) = built {
                debug_assert_eq!(rm.game_version, GameVersion::V0_111_0);
                debug_assert_eq!(rm.run_state.game_version, GameVersion::V0_111_0);
                rm.run_state.headless_test_mode = true;
                let init_floor = rm.run_state.csharp_total_floor();
                let init_hp = rm.run_state.current_hp.max(0);
                let init_max_hp = rm.run_state.max_hp.max(1);
                self.pending_shop_removal = false;
                self.shop_steps_in_room = 0;
                self.potion_ops_on_current_floor = 0;
                self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                self.active_event_entry = rm.run_state.current_event.map(EventId::python_name);
                self.acc_macro_reward = 0.0;
                self.last_macro_hp = init_hp;
                self.last_macro_hp_pot = hp_pot(init_hp, init_max_hp, self.hp_concavity);
                self.last_floor_rewarded = init_floor;
                self.floors_reached = init_floor;
                self.combats_won = 0;
                self.macro_steps_this_ep = 0;
                self.last_combat_turn = 0;
                self.last_enemy_hp = 0;
                self.combat_turn_tracker = 1;
                self.combat_actions_this_turn = 0;
                self.combat_start_hp_pot = hp_pot(init_hp, init_max_hp, self.hp_concavity);
                self.combat_start_total_enemy_hp = 0;
                self.last_captured_combat_key = None;
                self.rm = Some(rm);
                return;
            }
        }
        panic!("Failed to build V0_111_0 RunManager after 8 attempts");
    }

    #[inline]
    fn update_floor_progress(&mut self) {
        let Some(ref rm) = self.rm else {
            return;
        };
        let pre_advance_boss_relic = rm.phase() == Phase::BossRelic
            && rm.run_state.act_index < 3
            && rm.run_state.current_room.map(|r| r.room_type)
                == Some(sts2_core::runstate::RoomType::Boss);
        let curr_floor = if pre_advance_boss_relic {
            rm.run_state.csharp_total_floor() + 1
        } else {
            rm.run_state.csharp_total_floor()
        };
        if curr_floor > self.floors_reached {
            self.floors_reached = curr_floor;
        }
        if curr_floor > self.last_floor_rewarded {
            let delta = curr_floor - self.last_floor_rewarded;
            if self.minimalist_reward {
                let per_floor = if curr_floor <= 17 {
                    0.02
                } else if curr_floor <= 34 {
                    0.04
                } else {
                    0.06
                };
                self.acc_macro_reward += per_floor * (delta as f32);
            } else {
                self.acc_macro_reward += 0.10 * (delta as f32);
            }
            self.last_floor_rewarded = curr_floor;
        }
    }

    #[inline]
    fn settle_macro_hp_delta(&mut self) {
        if self.rm.is_none() {
            return;
        }
        let (curr_hp, max_hp) = self.current_hp_and_max();
        if self.minimalist_reward {
            let pot_now = hp_pot(curr_hp, max_hp, self.hp_concavity);
            self.acc_macro_reward += 0.15 * (pot_now - self.last_macro_hp_pot).min(0.0);
            self.last_macro_hp = curr_hp;
            self.last_macro_hp_pot = pot_now;
        } else {
            if curr_hp < self.last_macro_hp {
                let lost = self.last_macro_hp - curr_hp;
                self.acc_macro_reward -= 0.004 * (lost as f32);
            }
            self.last_macro_hp = curr_hp;
        }
    }

    /// Reconcile a finished combat (`state.is_over` or `turn >= 100`) and optionally apply Macro combat rewards.
    /// Returns `Some((boss_win, terminated, truncated))` if the run ended here.
    fn reconcile_finished_combat_ex(
        &mut self,
        emit_combat_terms_to_macro: bool,
    ) -> Option<(bool, bool, bool)> {
        let rm = self.rm.as_mut()?;
        let is_first_double_boss = RunContextView::from_run_manager(rm).is_first_of_double_boss;
        let act_idx0 = rm.run_state.act_index.saturating_sub(1);
        let (is_over, won, is_elite, is_boss, turn_num, enemy_hp) = {
            let c = rm.combat.as_ref()?;
            (
                c.is_over,
                c.player_won,
                c.is_elite && !c.is_boss,
                c.is_boss,
                c.turn_number(),
                total_alive_enemy_hp(c),
            )
        };
        self.last_combat_turn = i32::from(turn_num);
        self.last_enemy_hp = enemy_hp;

        if !is_over && turn_num >= MAX_TURNS_PER_COMBAT {
            return Some((false, false, true));
        }
        if !is_over {
            return None;
        }
        if !won {
            reconcile_run_manager_combat_end(rm);
            return Some((false, true, false));
        }

        self.combats_won += 1;
        if emit_combat_terms_to_macro {
            if self.minimalist_reward {
                if is_elite {
                    self.acc_macro_reward += match act_idx0 {
                        0 => 0.25,
                        1 => 0.35,
                        _ => 0.50,
                    };
                } else if is_boss {
                    if is_first_double_boss {
                        self.acc_macro_reward += 2.00;
                    } else {
                        self.acc_macro_reward += match act_idx0 {
                            0 => 0.40,
                            1 => 1.20,
                            _ => 18.00,
                        };
                    }
                }
            } else if is_elite {
                self.acc_macro_reward += 0.50;
            } else if is_boss {
                if is_first_double_boss {
                    self.acc_macro_reward += 3.00;
                } else {
                    self.acc_macro_reward += match act_idx0 {
                        0 => 2.00,
                        1 => 7.00,
                        _ => 16.00,
                    };
                }
            }
        }

        reconcile_run_manager_combat_end(rm);
        self.update_floor_progress();

        let rm_ref = self.rm.as_ref().unwrap();
        if rm_ref.is_over() {
            let boss_win = rm_ref.run_state.player_won;
            return Some((boss_win, true, false));
        }
        None
    }

    /// Advance auto-transitions (1-branch Map, 1-option Event, empty/exhausted Shop, Treasure chest open)
    /// until either a non-trivial Macro decision is ready, `Phase::Combat` needs stepping, or the episode ends.
    fn advance_until_macro_or_combat(
        &mut self,
        vocab: &MindVocab,
        snapshot_pool: &SnapshotPoolHandle,
    ) -> WorkerStopReason {
        for _ in 0..256 {
            self.update_floor_progress();

            if self.macro_steps_this_ep >= MAX_MACRO_STEPS_PER_EPISODE
                || self.floors_reached >= MAX_FLOORS_PER_EPISODE
            {
                return WorkerStopReason::EpisodeFinished {
                    boss_win: false,
                    terminated: false,
                    truncated: true,
                };
            }

            let Some(rm) = self.rm.as_mut() else {
                return WorkerStopReason::EpisodeFinished {
                    boss_win: false,
                    terminated: true,
                    truncated: false,
                };
            };

            if rm.is_over() || rm.run_state.current_hp <= 0 {
                let boss_win = rm.is_over() && rm.run_state.player_won;
                return WorkerStopReason::EpisodeFinished {
                    boss_win,
                    terminated: true,
                    truncated: false,
                };
            }

            if self.pending_shop_removal && rm.phase() == Phase::Shop {
                // Mirror `MacroCardSelector` auto-pick when all removable cards share 1 archetype
                let sv = inspect_macro_decision(rm, vocab, true);
                if let Some(auto_act) = forced_auto_deck_select_action(rm, &sv, vocab) {
                    let mut mask = [false; MACRO_ACTION_DIM];
                    mask[auto_act] = true;
                    let immediate = apply_macro_v11_action(
                        rm,
                        vocab,
                        &mask,
                        auto_act as i32,
                        self.minimalist_reward,
                        &mut self.pending_shop_removal,
                        &mut self.shop_steps_in_room,
                        &mut self.potion_ops_on_current_floor,
                        &mut self.event_click_counts,
                    );
                    self.acc_macro_reward += immediate;
                    continue;
                }
                return WorkerStopReason::MacroReady;
            }
            self.pending_shop_removal = false;

            // Preempting DeckSelect / PotionManage overlays (auto-pick forced 1-archetype DeckSelects)
            let has_overlay = rm.run_state.pending_deck_removals > 0
                || rm.run_state.pending_deck_upgrades > 0
                || rm.run_state.pending_claws_selection.is_some()
                || !rm.run_state.pending_deck_transforms.is_empty()
                || !rm.run_state.pending_deck_enchants.is_empty()
                || !rm.run_state.pending_card_grants.is_empty()
                || !rm.run_state.pending_potion_swaps.is_empty()
                || (rm.phase() == Phase::RestSite
                    && rm
                        .run_state
                        .pending_choice
                        .as_ref()
                        .is_some_and(|pc| pc.kind == ChoiceKind::CardSelect))
                || (rm.phase() == Phase::CardReward
                    && (rm.card_reward_bundles().is_some() || rm.card_offer_choose_screen()));
            if has_overlay {
                let sv = inspect_macro_decision(rm, vocab, false);
                if let Some(auto_act) = forced_auto_deck_select_action(rm, &sv, vocab) {
                    let mut mask = [false; MACRO_ACTION_DIM];
                    mask[auto_act] = true;
                    let immediate = apply_macro_v11_action(
                        rm,
                        vocab,
                        &mask,
                        auto_act as i32,
                        self.minimalist_reward,
                        &mut self.pending_shop_removal,
                        &mut self.shop_steps_in_room,
                        &mut self.potion_ops_on_current_floor,
                        &mut self.event_click_counts,
                    );
                    self.acc_macro_reward += immediate;
                    continue;
                }
                return WorkerStopReason::MacroReady;
            }

            match rm.phase() {
                Phase::Combat => {
                    if let Some(c) = rm.combat.as_mut() {
                        drain_auto_choices(c, vocab);
                    }
                    if rm
                        .combat
                        .as_ref()
                        .is_some_and(|c| c.is_over || c.turn_number() >= MAX_TURNS_PER_COMBAT)
                    {
                        if let Some((boss_win, terminated, truncated)) =
                            self.reconcile_finished_combat_ex(true)
                        {
                            return WorkerStopReason::EpisodeFinished {
                                boss_win,
                                terminated,
                                truncated,
                            };
                        }
                        continue;
                    }
                    if let Some((turn_num, is_boss, is_elite)) = rm
                        .combat
                        .as_ref()
                        .map(|c| (c.turn_number(), c.is_boss, c.is_elite))
                    {
                        if !self.is_snapshot_worker && (is_elite || is_boss) {
                            if let Some(ref pool_arc) = snapshot_pool {
                                let first_dbl =
                                    RunContextView::from_run_manager(rm).is_first_of_double_boss;
                                let floor = rm.run_state.csharp_total_floor();
                                let cap_key = (self.episode_count, floor, is_boss && !first_dbl);
                                if self.last_captured_combat_key != Some(cap_key) {
                                    self.last_captured_combat_key = Some(cap_key);
                                    let snap_rm = rm.clone();
                                    let act_idx = rm.run_state.act_index.max(1);
                                    if let Ok(mut guard) = pool_arc.lock() {
                                        guard.push(
                                            snap_rm,
                                            act_idx,
                                            is_boss,
                                            is_elite && !is_boss,
                                            floor,
                                            self.is_teacher_worker,
                                        );
                                    }
                                }
                            }
                        }
                        self.combat_turn_tracker = turn_num;
                        self.combat_actions_this_turn = 0;
                        if let Some(c) = rm.combat.as_ref() {
                            self.combat_start_hp_pot = hp_pot(
                                c.player.current_hp.max(0),
                                c.player.max_hp.max(1),
                                self.hp_concavity,
                            );
                            self.combat_start_total_enemy_hp = combat_initial_total_enemy_hp(c);
                        }
                        return WorkerStopReason::NeedCombatStep;
                    }
                    return WorkerStopReason::EpisodeFinished {
                        boss_win: false,
                        terminated: true,
                        truncated: false,
                    };
                }
                Phase::Treasure => {
                    // Auto-open the chest so `Phase::CardReward` surfaces the concrete relic Take/Skip
                    let _ = rm.take_action(RunAction::CollectTreasure);
                    continue;
                }
                Phase::MapChoice => {
                    let cands = collect_map_candidates(rm);
                    if cands.is_empty() {
                        return WorkerStopReason::EpisodeFinished {
                            boss_win: rm.run_state.player_won,
                            terminated: true,
                            truncated: false,
                        };
                    }
                    if cands.len() == 1 {
                        self.shop_steps_in_room = 0;
                        self.potion_ops_on_current_floor = 0;
                        self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                        self.active_event_entry = None;
                        let may_open_chest = matches!(
                            cands[0].point_type,
                            MapPointType::Treasure | MapPointType::Unknown
                        );
                        if may_open_chest {
                            rm.run_state.reward_screen = true;
                        }
                        let _ = rm.take_action(RunAction::Move {
                            col: cands[0].coord.col,
                        });
                        if may_open_chest {
                            rm.run_state.reward_screen = false;
                        }
                        continue;
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::Event => {
                    rm.bind_pending_event();
                    if rm.shop_inventory().is_some() {
                        // In `Sts2HeadlessRunner`, `FakeMerchant` runs `BeforeEventStarted` (6 `Shops` draws)
                        // and has `CurrentOptions.Count == 0`, so `MacroRunSession` exits immediately to `Map`.
                        if rm.shop_inventory().is_some_and(|inv| inv.fake_merchant) {
                            self.shop_steps_in_room = 0;
                            self.active_event_entry = None;
                            self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                            let _ = rm.take_action(RunAction::LeaveShop);
                            continue;
                        }
                        if self.should_auto_leave_shop(vocab) {
                            self.shop_steps_in_room = 0;
                            let rm_mut = self.rm.as_mut().unwrap();
                            let _ = rm_mut.take_action(RunAction::LeaveShop);
                            continue;
                        }
                        return WorkerStopReason::MacroReady;
                    }
                    if let Some(ev) = rm.run_state.current_event {
                        // Only Ancients (`Neow`), `HungryForMushrooms`, and `TheFutureOfPotions` populate
                        // `CurrentOptions` under `HeadlessPatches.LocStringExistsPrefix` (`LocString.Exists == false`).
                        if !matches!(
                            ev,
                            EventId::Neow
                                | EventId::HungryForMushrooms
                                | EventId::TheFutureOfPotions
                        ) {
                            // C# `GenerateInitialOptions` still executes before empty headless options exit:
                            // `RelicTrader` (v0.111.0) draws 3 rarities from `rng.rewards` + pops 3 relics;
                            // `WelcomeToWongos` pops 1 Rare shop-allowed relic from the grab bag.
                            if ev == EventId::RelicTrader {
                                for _ in 0..3 {
                                    let rarity = rm.run_state.roll_reward_relic_rarity();
                                    let _ = rm.run_state.pop_relic_from_grab_bag(rarity);
                                }
                            } else if ev == EventId::WelcomeToWongos {
                                let _ = rm.run_state.pop_relic_from_grab_bag_where(
                                    sts2_core::runstate::RelicRarity::Rare,
                                    sts2_core::shop::is_relic_allowed_in_shops,
                                );
                            }
                            rm.skip_headless_empty_event();
                            self.active_event_entry = None;
                            self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                            continue;
                        }
                        self.active_event_entry = Some(ev.python_name());
                    }
                    let opts = sts2_content::events::dispatch::present(&rm.run_state)
                        .unwrap_or_default();
                    let unlocked: SmallVec<[usize; 8]> = opts
                        .iter()
                        .enumerate()
                        .filter(|(_, o)| {
                            o.enabled && o.loc_key != "TRIAL.pages.INITIAL.options.DOUBLE_DOWN"
                        })
                        .map(|(i, _)| i)
                        .collect();
                    if unlocked.len() <= 1 {
                        let pick = unlocked.first().copied().unwrap_or(0);
                        let res = rm.take_action(RunAction::EventChoice { idx: pick });
                        if matches!(
                            res,
                            sts2_core::run_manager::ActionResult::InvalidForPhase
                                | sts2_core::run_manager::ActionResult::NotImplemented
                        ) {
                            return WorkerStopReason::MacroReady;
                        }
                        continue;
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::BossRelic => {
                    let pre_adv = rm.run_state.act_index < 3
                        && rm.run_state.current_room.map(|r| r.room_type)
                            == Some(sts2_core::runstate::RoomType::Boss);
                    let eff_act0 = if pre_adv {
                        usize::from(rm.run_state.act_index)
                    } else {
                        usize::from(rm.run_state.act_index.saturating_sub(1))
                    };
                    self.active_event_entry = Some(
                        rm.run_state
                            .generated_rooms
                            .get(eff_act0)
                            .and_then(|g| g.ancient)
                            .map_or("DARV", sts2_core::run_room_gen::AncientId::entry),
                    );
                    let n = rm.boss_relic_options().len();
                    if n == 0 {
                        return WorkerStopReason::EpisodeFinished {
                            boss_win: rm.run_state.player_won,
                            terminated: true,
                            truncated: false,
                        };
                    }
                    if n == 1 {
                        let _ = rm.take_action(RunAction::PickBossRelic { idx: 0 });
                        continue;
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::Shop => {
                    if rm.shop_inventory().is_some_and(|inv| inv.fake_merchant) {
                        self.shop_steps_in_room = 0;
                        self.active_event_entry = None;
                        self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                        let _ = rm.take_action(RunAction::LeaveShop);
                        continue;
                    }
                    if self.should_auto_leave_shop(vocab) {
                        self.shop_steps_in_room = 0;
                        let rm_mut = self.rm.as_mut().unwrap();
                        let _ = rm_mut.take_action(RunAction::LeaveShop);
                        continue;
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::CardReward => {
                    if rm.card_reward_options().is_empty()
                        && rm.card_reward_bundles().is_none()
                        && rm.run_state.relic_rewards.is_empty()
                    {
                        return WorkerStopReason::EpisodeFinished {
                            boss_win: rm.run_state.player_won,
                            terminated: true,
                            truncated: false,
                        };
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::RestSite => {
                    let avail = rm.get_available_actions();
                    if avail.is_empty() {
                        return WorkerStopReason::EpisodeFinished {
                            boss_win: rm.run_state.player_won,
                            terminated: true,
                            truncated: false,
                        };
                    }
                    return WorkerStopReason::MacroReady;
                }
                Phase::Rewards => {
                    let has_chest_relic = rm.reward_screen().is_some_and(|entries| {
                        entries.iter().any(|e| {
                            matches!(e.reward, sts2_core::runstate::ScreenReward::ChestRelic(_))
                        })
                    });
                    if has_chest_relic {
                        return WorkerStopReason::MacroReady;
                    }
                    let _ = rm.take_action(RunAction::ProceedRewards);
                    continue;
                }
                Phase::RunOver => {
                    return WorkerStopReason::EpisodeFinished {
                        boss_win: rm.run_state.player_won,
                        terminated: true,
                        truncated: false,
                    };
                }
            }
        }

        WorkerStopReason::EpisodeFinished {
            boss_win: false,
            terminated: false,
            truncated: true,
        }
    }

    fn should_auto_leave_shop(&self, vocab: &MindVocab) -> bool {
        if self.shop_steps_in_room >= MAX_SHOP_STEPS_PER_VISIT {
            return true;
        }
        let Some(ref rm) = self.rm else {
            return true;
        };
        let Some(inv) = rm.shop_inventory() else {
            return true;
        };
        let rs = &rm.run_state;
        let gold = rs.gold;
        let relics = rs.active_relics();

        let any_card_afford = inv
            .cards
            .iter()
            .chain(inv.colorless_cards.iter())
            .any(|e| is_shop_entry_available(e.price) && e.card.is_some() && inv.cost(&relics, e.price) <= gold);
        let any_relic_afford = inv.relics.iter().any(|e| {
            is_shop_entry_available(e.price)
                && e.relic_id.is_some()
                && inv.cost(&relics, e.price) <= gold
        });
        let any_pot_afford = inv.potions.iter().any(|e| {
            is_shop_entry_available(e.price)
                && e.potion_kind.is_some()
                && inv.cost(&relics, e.price) <= gold
        });
        let has_open_pot_slots = rs.potions.len() < rs.potion_belt_cap();
        let can_afford_shop_pot =
            any_pot_afford && (has_open_pot_slots || self.potion_ops_on_current_floor < 6);
        let removal_afford = !inv.fake_merchant
            && !inv.removal_used
            && inv.cost(&relics, inv.removal_cost) <= gold
            && has_removable_deck_card(rs, vocab);

        !(any_card_afford || any_relic_afford || can_afford_shop_pot || removal_afford)
    }

    fn finalize_episode_if_needed_ex(
        &mut self,
        boss_win: bool,
        terminated: bool,
        truncated: bool,
        record_done: bool,
        emit_loss_to_macro: bool,
    ) {
        self.update_floor_progress();
        self.settle_macro_hp_delta();
        if !boss_win && emit_loss_to_macro {
            self.acc_macro_reward -= if self.minimalist_reward { 3.50 } else { 1.50 };
        }

        if record_done && !self.done_this_step {
            let (cur_hp, max_hp) = self
                .rm
                .as_ref()
                .map_or((0, 80), |r| (r.run_state.current_hp.max(0), r.run_state.max_hp.max(1)));
            let enemy_hp = if boss_win { 0 } else { self.last_enemy_hp.max(0) };
            self.done_this_step = true;
            self.pending_done_record = Some((
                self.idx,
                boss_win,
                self.floors_reached,
                self.combats_won,
                self.last_combat_turn,
                cur_hp,
                max_hp,
                enemy_hp,
                terminated,
                truncated,
            ));
        }

        // Preserve accumulated terminal reward across auto-reset for the current Macro step!
        let saved_reward = if record_done {
            self.acc_macro_reward
        } else {
            0.0
        };
        self.spawn_fresh_run();
        self.acc_macro_reward = saved_reward;
    }

    /// Drive worker until `MacroReady` or `NeedCombatStep` (when `resolve_combat_with_heuristic == false`),
    /// auto-resetting on episode boundaries. Returns `(heuristic_combat_steps, any_episode_finished)`.
    fn drive_until_stop(
        &mut self,
        vocab: &MindVocab,
        resolve_combat_with_heuristic: bool,
        record_done: bool,
        snapshot_pool: &SnapshotPoolHandle,
    ) -> (usize, bool) {
        let mut heuristic_combat_steps = 0usize;
        let mut any_ep_finished = false;
        for _ in 0..64 {
            match self.advance_until_macro_or_combat(vocab, snapshot_pool) {
                WorkerStopReason::MacroReady => {
                    if !record_done {
                        self.acc_macro_reward = 0.0;
                        self.sync_macro_hp_baseline();
                    }
                    return (heuristic_combat_steps, any_ep_finished);
                }
                WorkerStopReason::NeedCombatStep => {
                    if !resolve_combat_with_heuristic {
                        if self.minimalist_reward {
                            self.settle_macro_hp_delta();
                        }
                        return (heuristic_combat_steps, any_ep_finished);
                    }
                    // Step entire combat inline via fast Rust heuristic
                    if let Some(rm) = self.rm.as_mut() {
                        if let Some(c) = rm.combat.as_mut() {
                            for _ in 0..4096 {
                                if c.is_over || c.turn_number() >= MAX_TURNS_PER_COMBAT {
                                    break;
                                }
                                step_combat_heuristic_once(c, vocab);
                                heuristic_combat_steps += 1;
                            }
                        }
                    }
                    if let Some((boss_win, terminated, truncated)) =
                        self.reconcile_finished_combat_ex(true)
                    {
                        any_ep_finished = true;
                        self.finalize_episode_if_needed_ex(
                            boss_win, terminated, truncated, record_done, true,
                        );
                    }
                }
                WorkerStopReason::EpisodeFinished {
                    boss_win,
                    terminated,
                    truncated,
                } => {
                    any_ep_finished = true;
                    self.finalize_episode_if_needed_ex(
                        boss_win, terminated, truncated, record_done, true,
                    );
                }
            }
        }
        (heuristic_combat_steps, any_ep_finished)
    }

    fn load_next_snapshot_or_fallback(
        &mut self,
        vocab: &MindVocab,
        snapshot_pool: &SnapshotPoolHandle,
        can_continue_current_rm: bool,
    ) {
        if let Some(ref pool_arc) = snapshot_pool {
            for _codex_retry in 0..4 {
                let sampled = pool_arc
                    .lock()
                    .ok()
                    .and_then(|guard| guard.sample_candidate(&mut self.rng));
                let Some((_b_opt, _src, snap_id, payload)) = sampled else {
                    break;
                };
                let built_rm = match payload {
                    SampledSnapshotPayload::Live(rm_box) => Some(*rm_box),
                    SampledSnapshotPayload::Codex(spec) => {
                        let c_seed = (self.rng.next_u64() & 0x7FFF_FFFF).max(1);
                        instantiate_codex_entry(&spec, self.ascension, c_seed).ok()
                    }
                };
                let Some(mut snap_rm) = built_rm else {
                    continue;
                };
                if let Some(c) = snap_rm.combat.as_mut() {
                    drain_auto_choices(c, vocab);
                }
                if snap_rm.phase() == Phase::Combat
                    && snap_rm
                        .combat
                        .as_ref()
                        .is_some_and(|c| !c.is_over && c.turn_number() < MAX_TURNS_PER_COMBAT)
                {
                    let turn_num = snap_rm.combat.as_ref().map_or(1, CombatState::turn_number);
                    self.active_snapshot_id = Some(snap_id);
                    self.pending_shop_removal = false;
                    self.shop_steps_in_room = 0;
                    self.potion_ops_on_current_floor = 0;
                    self.event_click_counts = [0; MAX_EVENT_OPTIONS];
                    self.active_event_entry = None;
                    self.combat_turn_tracker = turn_num;
                    self.combat_actions_this_turn = 0;
                    self.combat_start_hp_pot = snap_rm.combat.as_ref().map_or(1.0, |c| {
                        hp_pot(
                            c.player.current_hp.max(0),
                            c.player.max_hp.max(1),
                            self.hp_concavity,
                        )
                    });
                    self.combat_start_total_enemy_hp = snap_rm
                        .combat
                        .as_ref()
                        .map_or(0, combat_initial_total_enemy_hp);
                    self.acc_macro_reward = 0.0;
                    self.done_this_step = false;
                    self.pending_done_record = None;
                    self.rm = Some(snap_rm);
                    self.sync_macro_hp_baseline();
                    return;
                }
            }
        }

        // Pool still empty at startup: continue current fallback run or spawn fresh and advance cleanly to first combat.
        self.active_snapshot_id = None;
        let mut need_spawn = !can_continue_current_rm
            || self
                .rm
                .as_ref()
                .is_none_or(|r| r.is_over() || r.run_state.current_hp <= 0);
        for _attempt in 0..8 {
            if need_spawn {
                self.spawn_fresh_run();
            }
            need_spawn = true;

            for _step in 0..64 {
                match self.advance_until_macro_or_combat(vocab, &None) {
                    WorkerStopReason::NeedCombatStep => {
                        self.acc_macro_reward = 0.0;
                        self.done_this_step = false;
                        self.pending_done_record = None;
                        self.sync_macro_hp_baseline();
                        if self.needs_combat_callback() {
                            self.combat_start_hp_pot = self
                                .rm
                                .as_ref()
                                .and_then(|r| r.combat.as_ref())
                                .map_or(1.0, |c| {
                                    hp_pot(
                                        c.player.current_hp.max(0),
                                        c.player.max_hp.max(1),
                                        self.hp_concavity,
                                    )
                                });
                            self.combat_start_total_enemy_hp = self
                                .rm
                                .as_ref()
                                .and_then(|r| r.combat.as_ref())
                                .map_or(0, combat_initial_total_enemy_hp);
                            return;
                        }
                    }
                    WorkerStopReason::MacroReady => {
                        let mut dummy_obs = [0.0f32; MACRO_OBS_DIM_V11];
                        let mut mask = [false; MACRO_ACTION_DIM];
                        let st = if let Some(ref rm) = self.rm {
                            encode_macro_v11_and_mask(
                                rm,
                                vocab,
                                self.pending_shop_removal,
                                &self.event_click_counts,
                                self.active_event_entry,
                                &mut dummy_obs,
                                &mut mask,
                            )
                            .unwrap_or(STEP_TYPE_OTHER)
                        } else {
                            break;
                        };
                        if st == STEP_TYPE_MAP {
                            self.active_event_entry = None;
                        }
                        let act = if st == STEP_TYPE_SHOP && mask[ACTION_SHOP_LEAVE] {
                            ACTION_SHOP_LEAVE as i32
                        } else {
                            mask.iter()
                                .position(|&b| b)
                                .unwrap_or(ACTION_CARD_REWARD_SKIP) as i32
                        };
                        self.macro_steps_this_ep += 1;
                        if let Some(rm) = self.rm.as_mut() {
                            let _ = apply_macro_v11_action(
                                rm,
                                vocab,
                                &mask,
                                act,
                                true,
                                &mut self.pending_shop_removal,
                                &mut self.shop_steps_in_room,
                                &mut self.potion_ops_on_current_floor,
                                &mut self.event_click_counts,
                            );
                        }
                    }
                    WorkerStopReason::EpisodeFinished { .. } => {
                        break;
                    }
                }
            }
        }
    }

    fn reset_snapshot_worker(&mut self, vocab: &MindVocab, snapshot_pool: &SnapshotPoolHandle) {
        if let Some(prev_id) = self.active_snapshot_id.take() {
            let won = self
                .rm
                .as_ref()
                .and_then(|r| r.combat.as_ref())
                .is_some_and(|c| c.is_over && c.player_won);
            if let Some(ref pool_arc) = snapshot_pool {
                if let Ok(mut guard) = pool_arc.lock() {
                    guard.record_outcome(prev_id, won);
                }
            }
        }
        self.done_this_step = false;
        self.pending_done_record = None;
        self.acc_macro_reward = 0.0;
        self.load_next_snapshot_or_fallback(vocab, snapshot_pool, false);
    }

    fn begin_reset(
        &mut self,
        vocab: &MindVocab,
        use_heuristic_combat: bool,
        snapshot_pool: &SnapshotPoolHandle,
    ) -> usize {
        if self.is_snapshot_worker {
            self.reset_snapshot_worker(vocab, snapshot_pool);
            return 0;
        }
        self.done_this_step = false;
        self.pending_done_record = None;
        self.spawn_fresh_run();
        self.drive_until_stop(vocab, use_heuristic_combat, false, snapshot_pool)
            .0
    }

    fn begin_step(
        &mut self,
        action_id: i32,
        vocab: &MindVocab,
        use_heuristic_combat: bool,
        snapshot_pool: &SnapshotPoolHandle,
    ) -> usize {
        if self.is_snapshot_worker {
            self.done_this_step = false;
            self.pending_done_record = None;
            self.acc_macro_reward = 0.0;
            if !self.needs_combat_callback() {
                self.load_next_snapshot_or_fallback(vocab, snapshot_pool, false);
            }
            return 0;
        }

        self.done_this_step = false;
        self.pending_done_record = None;
        self.acc_macro_reward = 0.0;

        if self.rm.is_none() {
            self.spawn_fresh_run();
        }
        self.macro_steps_this_ep += 1;

        let pre_mask = self.last_macro_mask;
        if self.current_step_type == STEP_TYPE_MAP {
            self.active_event_entry = None;
        }
        if let Some(rm) = self.rm.as_mut() {
            let immediate = apply_macro_v11_action(
                rm,
                vocab,
                &pre_mask,
                action_id,
                self.minimalist_reward,
                &mut self.pending_shop_removal,
                &mut self.shop_steps_in_room,
                &mut self.potion_ops_on_current_floor,
                &mut self.event_click_counts,
            );
            self.acc_macro_reward += immediate;
        }

        self.drive_until_stop(vocab, use_heuristic_combat, true, snapshot_pool)
            .0
    }

    #[inline]
    fn needs_combat_callback(&self) -> bool {
        self.rm
            .as_ref()
            .is_some_and(|rm| rm.phase() == Phase::Combat && rm.combat.is_some())
    }

    fn encode_active_combat(
        &mut self,
        vocab: &MindVocab,
        out_obs: &mut [f32; COMBAT_OBS_DIM_V11],
        out_mask: &mut [bool; COMBAT_ACTION_DIM],
    ) {
        if let Some(ref rm) = self.rm {
            if let Some(ref c) = rm.combat {
                let ctx = RunContextView::from_run_manager(rm);
                let _ = encode_combat_v11_and_mask(
                    c,
                    &ctx,
                    vocab,
                    self.normal_potion_guard,
                    out_obs,
                    out_mask,
                );
                self.last_combat_mask = *out_mask;
            }
        }
    }

    fn encode_active_combat_v13(
        &mut self,
        vocab: &MindVocab,
        out_obs: &mut [f32; COMBAT_OBS_DIM_V11],
        out_mask: &mut [bool; COMBAT_ACTION_DIM],
        out_dry_run: &mut [[f32; DRY_RUN_FEAT_DIM_V13]; HAND_ACTION_COUNT],
    ) -> u64 {
        if let Some(ref rm) = self.rm {
            if let Some(ref c) = rm.combat {
                let ctx = RunContextView::from_run_manager(rm);
                let _ = encode_combat_v11_and_mask(
                    c,
                    &ctx,
                    vocab,
                    self.normal_potion_guard,
                    out_obs,
                    out_mask,
                );
                self.last_combat_mask = *out_mask;
                return compute_dry_run_consequences_v13(c, vocab, out_mask, out_dry_run);
            }
        }
        for row in out_dry_run.iter_mut() {
            row.fill(0.0);
        }
        0
    }

    fn step_active_combat_internal(
        &mut self,
        c_action: i32,
        vocab: &MindVocab,
        record_done: bool,
        v12_mode: bool,
        snapshot_pool: &SnapshotPoolHandle,
    ) -> (f32, u8, u8, f32, u8, u8, u8) {
        let is_snapshot_u8 = u8::from(self.is_snapshot_worker);
        let pre_mask = self.last_combat_mask;
        let mut actions_turn = self.combat_actions_this_turn;
        let mut turn_after = self.combat_turn_tracker;

        let (pre_hp, pre_max_hp, is_elite, is_boss, is_first_double_boss, act_idx0) =
            if let Some(ref rm) = self.rm {
                let first_dbl = RunContextView::from_run_manager(rm).is_first_of_double_boss;
                let act0 = rm.run_state.act_index.saturating_sub(1);
                if let Some(ref c) = rm.combat {
                    (
                        c.player.current_hp.max(0),
                        c.player.max_hp.max(1),
                        c.is_elite && !c.is_boss,
                        c.is_boss,
                        first_dbl,
                        act0,
                    )
                } else {
                    (
                        rm.run_state.current_hp.max(0),
                        rm.run_state.max_hp.max(1),
                        false,
                        false,
                        first_dbl,
                        act0,
                    )
                }
            } else {
                (0, 80, false, false, false, 0)
            };

        let room_type_u8 = if is_boss {
            2u8
        } else if is_elite {
            1u8
        } else {
            0u8
        };
        let pre_hp_ratio = (pre_hp as f32) / (pre_max_hp as f32);

        let mut used_potion = false;
        if let Some(rm) = self.rm.as_mut() {
            if let Some(c) = rm.combat.as_mut() {
                let (_ended_turn, up, _choice_open) =
                    apply_v11_action_to_combat(c, vocab, &pre_mask, c_action, &mut actions_turn);
                used_potion = up;
                turn_after = c.turn_number();
            }
        }

        if turn_after > self.combat_turn_tracker {
            self.combat_turn_tracker = turn_after;
            self.combat_actions_this_turn = 0;
        } else {
            self.combat_actions_this_turn = actions_turn;
        }

        let (is_over, c_won, post_c_hp, post_c_max_hp) = self
            .rm
            .as_ref()
            .and_then(|rm| rm.combat.as_ref())
            .map_or((true, false, pre_hp, pre_max_hp), |c| {
                (
                    c.is_over,
                    c.player_won,
                    c.player.current_hp.max(0),
                    c.player.max_hp.max(1),
                )
            });

        let truncated = !is_over && turn_after >= MAX_TURNS_PER_COMBAT;
        let combat_finished = is_over || truncated;
        let combat_won = is_over && c_won;

        if !combat_finished {
            let end_hp_ratio = ((post_c_hp as f32) / (post_c_max_hp as f32)).clamp(0.0, 1.0);
            let c_reward = if self.minimalist_reward {
                -combat_potion_waste_penalty(used_potion, is_boss, is_elite, pre_hp_ratio)
            } else {
                0.0
            };
            return (c_reward, 0, 0, end_hp_ratio, room_type_u8, is_snapshot_u8, 0);
        }

        let boss_prog = if !combat_won && self.minimalist_reward && is_boss && act_idx0 >= 1 {
            self.rm
                .as_ref()
                .and_then(|rm| rm.combat.as_ref())
                .map_or(0.0, |c| {
                    compute_boss_defeat_progress(c, self.combat_start_total_enemy_hp)
                })
        } else {
            0.0
        };
        let boss_loss_bonus = boss_defeat_progress_bonus(combat_won, is_boss, act_idx0, boss_prog);

        if self.is_snapshot_worker {
            if is_over {
                if let Some(rm) = self.rm.as_mut() {
                    reconcile_run_manager_combat_end(rm);
                }
            }
            let (end_hp, end_max_hp) = if !combat_won && is_over {
                (0, post_c_max_hp)
            } else if truncated {
                (post_c_hp, post_c_max_hp)
            } else {
                self.current_hp_and_max()
            };
            let end_hp_ratio = ((end_hp as f32) / (end_max_hp as f32)).clamp(0.0, 1.0);
            let c_reward = if self.minimalist_reward {
                let hp_pot_now = hp_pot(end_hp, end_max_hp, self.hp_concavity);
                let snap_boss_loss_bonus =
                    snapshot_boss_defeat_progress_bonus(combat_won, is_boss, act_idx0, boss_prog);
                1.5 * (hp_pot_now - self.combat_start_hp_pot)
                    - combat_potion_waste_penalty(used_potion, is_boss, is_elite, pre_hp_ratio)
                    + snapshot_combat_terminal_minimalist_bonus(
                        combat_won,
                        is_elite,
                        is_boss,
                        act_idx0,
                    )
                    + snap_boss_loss_bonus
            } else {
                0.0
            };

            if let Some(prev_id) = self.active_snapshot_id.take() {
                if let Some(ref pool_arc) = snapshot_pool {
                    if let Ok(mut guard) = pool_arc.lock() {
                        guard.record_outcome(prev_id, combat_won);
                    }
                }
            }
            self.load_next_snapshot_or_fallback(vocab, snapshot_pool, combat_won);
            return (
                c_reward,
                1,
                1,
                end_hp_ratio,
                room_type_u8,
                1,
                u8::from(combat_won),
            );
        }

        let emit_combat_terms_to_macro = true;
        let reconcile_res = self.reconcile_finished_combat_ex(emit_combat_terms_to_macro);
        let (end_hp, end_max_hp) = if !combat_won && is_over {
            (0, post_c_max_hp)
        } else if truncated {
            (post_c_hp, post_c_max_hp)
        } else {
            self.current_hp_and_max()
        };
        let end_hp_ratio = ((end_hp as f32) / (end_max_hp as f32)).clamp(0.0, 1.0);
        let hp_pot_now = hp_pot(end_hp, end_max_hp, self.hp_concavity);
        let c_reward = if self.minimalist_reward {
            1.5 * (hp_pot_now - self.combat_start_hp_pot)
                - combat_potion_waste_penalty(used_potion, is_boss, is_elite, pre_hp_ratio)
                + combat_terminal_minimalist_bonus(
                    combat_won,
                    is_elite,
                    is_boss,
                    is_first_double_boss,
                    act_idx0,
                )
                + boss_loss_bonus
        } else {
            0.0
        };

        if v12_mode && self.minimalist_reward {
            self.settle_macro_hp_delta();
        }

        let mut run_ended = false;
        if let Some((boss_win, terminated, truncated_ep)) = reconcile_res {
            run_ended = true;
            self.finalize_episode_if_needed_ex(
                boss_win,
                terminated,
                truncated_ep,
                record_done,
                emit_combat_terms_to_macro,
            );
        }
        let (_, ep_ended_in_drive) =
            self.drive_until_stop(vocab, false, record_done, snapshot_pool);
        if ep_ended_in_drive {
            run_ended = true;
        }

        (
            c_reward,
            1,
            u8::from(run_ended),
            end_hp_ratio,
            room_type_u8,
            0,
            u8::from(combat_won),
        )
    }

    fn write_macro_output(
        &mut self,
        vocab: &MindVocab,
        is_step: bool,
        out_obs: &mut [f32; MACRO_OBS_DIM_V11],
        out_mask: &mut [bool; MACRO_ACTION_DIM],
    ) -> (f32, u8, u8, Option<MacroDoneRecord>) {
        if self.is_snapshot_worker {
            out_obs.fill(0.0);
            out_mask.fill(false);
            out_mask[ACTION_CARD_REWARD_SKIP] = true;
            self.last_macro_mask = *out_mask;
            self.current_step_type = STEP_TYPE_OTHER;
            self.acc_macro_reward = 0.0;
            self.done_this_step = false;
            let _ = self.pending_done_record.take();
            return (0.0, 0, STEP_TYPE_OTHER, None);
        }

        if is_step {
            self.settle_macro_hp_delta();
        } else {
            self.acc_macro_reward = 0.0;
            self.sync_macro_hp_baseline();
        }

        let step_type = if let Some(ref rm) = self.rm {
            encode_macro_v11_and_mask(
                rm,
                vocab,
                self.pending_shop_removal,
                &self.event_click_counts,
                self.active_event_entry,
                out_obs,
                out_mask,
            )
            .unwrap_or(STEP_TYPE_OTHER)
        } else {
            out_obs.fill(0.0);
            out_mask.fill(false);
            out_mask[ACTION_CARD_REWARD_SKIP] = true;
            STEP_TYPE_OTHER
        };

        self.last_macro_mask = *out_mask;
        self.current_step_type = step_type;
        let rew = self.acc_macro_reward;
        self.acc_macro_reward = 0.0;
        let done_u8 = u8::from(self.done_this_step);
        let rec = self.pending_done_record.take();
        self.done_this_step = false;
        (rew, done_u8, step_type, rec)
    }
}

impl SingleMacroWorker {
    fn encode_active_combat_priv(
        &self,
        vocab: &MindVocab,
        out: &mut [f32; crate::mind_combat_v11::COMBAT_PRIV_DIM_V12],
    ) {
        out.fill(0.0);
        let Some(rm) = self.rm.as_ref() else {
            return;
        };
        if let Some(c) = rm.combat.as_ref() {
            crate::mind_combat_v11::encode_combat_priv_v12(c, vocab, out);
        }
        let rs = &rm.run_state;
        for a in 0..3usize {
            if let Some(g) = rs.generated_rooms.get(a) {
                out[36 + a * 2] = vocab.encounter_id(Some(g.boss_id)) as f32;
                out[36 + a * 2 + 1] = vocab.encounter_id(g.second_boss_id) as f32;
            }
        }
        out[42] = (rs.master_deck.len() as f32 / 40.0).clamp(0.0, 3.0);
        out[43] = (rs.relics.len() as f32 / 20.0).clamp(0.0, 3.0);
        out[44] = (rs.csharp_total_floor() as f32 / 50.0).clamp(0.0, 2.0);
    }

    fn encode_macro_priv(&self, vocab: &MindVocab, out: &mut [f32; MACRO_PRIV_DIM_V12]) {
        out.fill(0.0);
        let Some(rm) = self.rm.as_ref() else {
            return;
        };
        let rs = &rm.run_state;
        let mut any_double_boss = 0.0f32;
        for a in 0..3usize {
            if let Some(g) = rs.generated_rooms.get(a) {
                out[a * 2] = vocab.encounter_id(Some(g.boss_id)) as f32;
                out[a * 2 + 1] = vocab.encounter_id(g.second_boss_id) as f32;
                if g.second_boss_id.is_some_and(|s| !s.is_empty()) {
                    any_double_boss = 1.0;
                }
            }
        }
        let deck_n = rs.master_deck.len();
        let deck_denom = (deck_n.max(1)) as f32;
        let mut upg_cnt = 0u32;
        let mut kw_counts = [0u32; 16];
        for c in &rs.master_deck {
            if c.upgraded {
                upg_cnt += 1;
            }
            let cm = vocab.card_meta(c.card_id);
            let kw_bits = if c.upgraded { cm.upg_kw_mask } else { cm.kw_mask } as u64;
            for b in 0..16usize {
                if (kw_bits & (1u64 << b)) != 0 {
                    kw_counts[b] += 1;
                }
            }
        }
        let cur_hp = rs.current_hp.max(0) as f32;
        let max_hp = rs.max_hp.max(1) as f32;
        out[6] = (deck_n as f32 / 40.0).clamp(0.0, 3.0);
        out[7] = (upg_cnt as f32 / deck_denom).clamp(0.0, 1.0);
        out[8] = (rs.relics.len() as f32 / 20.0).clamp(0.0, 3.0);
        out[9] = (cur_hp / max_hp).clamp(0.0, 1.5);
        out[10] = hp_pot(rs.current_hp, rs.max_hp, self.hp_concavity);
        out[11] = (rs.csharp_total_floor() as f32 / 50.0).clamp(0.0, 2.0);
        out[12] = (self.combats_won as f32 / 35.0).clamp(0.0, 2.0);
        out[13] = (self.macro_steps_this_ep as f32 / 200.0).clamp(0.0, 2.0);
        out[14] = any_double_boss;
        out[15] = rs
            .current_act_map
            .as_ref()
            .map_or(0.0, |m| (m.grid.len() as f32 / 60.0).clamp(0.0, 2.0));
        for b in 0..16usize {
            out[16 + b] = (kw_counts[b] as f32 / 10.0).clamp(0.0, 3.0);
        }
    }
}

#[pyclass(name = "VecMacroV11Env", module = "sts2_rs_em")]
pub struct PyVecMacroV11Env {
    num_envs: usize,
    minimalist_reward: bool,
    hp_concavity: f32,
    snapshot_env_count: usize,
    max_snapshots: usize,
    vocab: Arc<MindVocab>,
    snapshot_pool: SnapshotPoolHandle,
    workers: Vec<SingleMacroWorker>,
    active_combat_envs: Vec<usize>,
}

impl std::fmt::Debug for PyVecMacroV11Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PyVecMacroV11Env")
            .field("num_envs", &self.num_envs)
            .field("minimalist_reward", &self.minimalist_reward)
            .field("snapshot_env_count", &self.snapshot_env_count)
            .finish_non_exhaustive()
    }
}

impl PyVecMacroV11Env {
    fn refresh_active_combat_envs(&mut self) -> usize {
        self.active_combat_envs.clear();
        for (i, w) in self.workers.iter().enumerate() {
            if w.needs_combat_callback() {
                self.active_combat_envs.push(i);
            }
        }
        self.active_combat_envs.len()
    }
}

#[pymethods]
impl PyVecMacroV11Env {
    #[new]
    #[pyo3(signature = (
        num_envs,
        base_seed = 42,
        character = "ironclad",
        ascension = 0,
        normal_potion_guard = true,
        vocab_manifest_path = None,
        model_meta_path = None,
        act1 = "overgrowth",
        minimalist_reward = false,
        hp_concavity = 0.5,
        snapshot_env_count = 0,
        max_snapshots = 512,
        codex_cache_path = None,
    ))]
    pub fn new(
        num_envs: usize,
        base_seed: i32,
        character: &str,
        ascension: u8,
        normal_potion_guard: bool,
        vocab_manifest_path: Option<&str>,
        model_meta_path: Option<&str>,
        act1: &str,
        minimalist_reward: bool,
        hp_concavity: f32,
        snapshot_env_count: usize,
        max_snapshots: usize,
        codex_cache_path: Option<&str>,
    ) -> PyResult<Self> {
        if num_envs == 0 {
            return Err(PyValueError::new_err("num_envs must be >= 1"));
        }
        if snapshot_env_count > num_envs {
            return Err(PyValueError::new_err(format!(
                "snapshot_env_count ({snapshot_env_count}) cannot exceed num_envs ({num_envs})"
            )));
        }
        let char_spec = CharSpec::parse(character).map_err(PyValueError::new_err)?;
        let asc = ascension.min(10);
        let act1_static: &'static str = match act1.trim().to_ascii_lowercase().as_str() {
            "overgrowth" => "overgrowth",
            "underdocks" => "underdocks",
            "roll" => "roll",
            other => {
                return Err(PyValueError::new_err(format!(
                    "Invalid act1={other:?} (expected 'overgrowth', 'underdocks', or 'roll')"
                )));
            }
        };

        card_dispatch::ensure_installed();
        sts2_content::relics::dispatch::ensure_installed();
        sts2_content::potions::dispatch::ensure_installed();

        let vocab = MindVocab::load_or_default(vocab_manifest_path, model_meta_path)
            .map_err(PyRuntimeError::new_err)?;

        let snapshot_start = num_envs - snapshot_env_count;
        let has_codex = codex_cache_path.is_some_and(|p| !p.trim().is_empty());
        let snapshot_pool = if snapshot_env_count > 0 || has_codex {
            Some(Arc::new(Mutex::new(
                SnapshotPool::new(max_snapshots, codex_cache_path)
                    .map_err(PyRuntimeError::new_err)?,
            )))
        } else {
            None
        };

        let workers = (0..num_envs)
            .map(|idx| {
                SingleMacroWorker::new(
                    idx,
                    base_seed,
                    char_spec,
                    asc,
                    normal_potion_guard,
                    act1_static,
                    minimalist_reward,
                    hp_concavity,
                    idx >= snapshot_start,
                )
            })
            .collect();

        Ok(Self {
            num_envs,
            minimalist_reward,
            hp_concavity,
            snapshot_env_count,
            max_snapshots,
            vocab,
            snapshot_pool,
            workers,
            active_combat_envs: Vec::with_capacity(num_envs),
        })
    }

    pub fn set_next_seed(&mut self, env_idx: usize, seed_str: &str) -> PyResult<()> {
        let Some(w) = self.workers.get_mut(env_idx) else {
            return Err(PyValueError::new_err(format!(
                "env_idx={env_idx} out of range 0..{}",
                self.num_envs
            )));
        };
        w.next_seed_override = Some(seed_str.to_string());
        Ok(())
    }

    #[getter]
    pub fn num_envs(&self) -> usize {
        self.num_envs
    }

    #[getter]
    pub fn minimalist_reward(&self) -> bool {
        self.minimalist_reward
    }

    #[getter]
    pub fn hp_concavity(&self) -> f32 {
        self.hp_concavity
    }

    #[getter]
    pub fn snapshot_env_count(&self) -> usize {
        self.snapshot_env_count
    }

    #[getter]
    pub fn max_snapshots(&self) -> usize {
        self.max_snapshots
    }

    #[getter]
    pub fn macro_obs_dim(&self) -> usize {
        MACRO_OBS_DIM_V11
    }

    #[getter]
    pub fn macro_action_dim(&self) -> usize {
        MACRO_ACTION_DIM
    }

    #[getter]
    pub fn combat_obs_dim(&self) -> usize {
        COMBAT_OBS_DIM_V11
    }

    #[getter]
    pub fn combat_action_dim(&self) -> usize {
        COMBAT_ACTION_DIM
    }

    pub fn active_combat_env_indices(&self) -> Vec<usize> {
        self.active_combat_envs.clone()
    }

    pub fn set_teacher_env_indices(&mut self, indices: Vec<usize>) -> PyResult<()> {
        for w in &mut self.workers {
            w.is_teacher_worker = false;
        }
        for idx in indices {
            let Some(w) = self.workers.get_mut(idx) else {
                return Err(PyValueError::new_err(format!(
                    "env_idx={idx} out of range 0..{}",
                    self.num_envs
                )));
            };
            if !w.is_snapshot_worker {
                w.is_teacher_worker = true;
            }
        }
        Ok(())
    }

    pub fn set_teacher_env_mask(&mut self, mask: Vec<bool>) -> PyResult<()> {
        if mask.len() != self.num_envs {
            return Err(PyValueError::new_err(format!(
                "teacher mask len {} != num_envs {}",
                mask.len(),
                self.num_envs
            )));
        }
        for (w, &is_tch) in self.workers.iter_mut().zip(mask.iter()) {
            w.is_teacher_worker = is_tch && !w.is_snapshot_worker;
        }
        Ok(())
    }

    pub fn snapshot_pool_stats(&self) -> (usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0);
        };
        pool_arc.lock().map_or((0, 0, 0), |guard| guard.stats())
    }

    pub fn snapshot_bucket_counts(&self) -> (usize, usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0, 0);
        };
        pool_arc
            .lock()
            .map_or((0, 0, 0, 0), |guard| guard.bucket_counts())
    }

    pub fn snapshot_teacher_bucket_counts(&self) -> (usize, usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0, 0);
        };
        pool_arc
            .lock()
            .map_or((0, 0, 0, 0), |guard| guard.teacher_bucket_counts())
    }

    pub fn snapshot_learner_bucket_counts(&self) -> (usize, usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0, 0);
        };
        pool_arc
            .lock()
            .map_or((0, 0, 0, 0), |guard| guard.learner_bucket_counts())
    }

    pub fn snapshot_codex_bucket_counts(&self) -> (usize, usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0, 0);
        };
        pool_arc
            .lock()
            .map_or((0, 0, 0, 0), |guard| guard.codex_bucket_counts())
    }

    pub fn snapshot_source_completed_counts(&self) -> (usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0);
        };
        pool_arc
            .lock()
            .map_or((0, 0, 0), |guard| guard.source_completed_counts())
    }

    #[pyo3(signature = (env_idx, act_index, is_boss, is_elite, floor, from_teacher = None))]
    pub fn debug_push_snapshot(
        &mut self,
        env_idx: usize,
        act_index: u8,
        is_boss: bool,
        is_elite: bool,
        floor: i32,
        from_teacher: Option<bool>,
    ) -> PyResult<()> {
        let Some(w) = self.workers.get(env_idx) else {
            return Err(PyValueError::new_err(format!(
                "env_idx={env_idx} out of range 0..{}",
                self.num_envs
            )));
        };
        let Some(ref rm) = w.rm else {
            return Err(PyRuntimeError::new_err("worker rm is None"));
        };
        let Some(ref pool_arc) = self.snapshot_pool else {
            return Err(PyRuntimeError::new_err("snapshot_pool is disabled"));
        };
        let mut guard = pool_arc
            .lock()
            .map_err(|_| PyRuntimeError::new_err("snapshot_pool mutex poisoned"))?;
        guard.push(
            rm.clone(),
            act_index,
            is_boss,
            is_elite,
            floor,
            from_teacher.unwrap_or(w.is_teacher_worker),
        );
        Ok(())
    }

    pub fn debug_sample_snapshot_buckets(
        &self,
        n_samples: usize,
        seed: u64,
    ) -> (usize, usize, usize, usize) {
        let Some(ref pool_arc) = self.snapshot_pool else {
            return (0, 0, 0, 0);
        };
        let Ok(guard) = pool_arc.lock() else {
            return (0, 0, 0, 0);
        };
        let mut rng = Xoshiro256PlusPlus::seed_from_u64(seed);
        let mut counts = [0usize; 4];
        for _ in 0..n_samples {
            if let Some((Some(b), _, _)) = guard.sample_meta(&mut rng) {
                if b < 4 {
                    counts[b] += 1;
                }
            }
        }
        (counts[0], counts[1], counts[2], counts[3])
    }

    pub fn debug_sample_hybrid_sources(
        &self,
        py: Python<'_>,
        n_samples: usize,
        seed: u64,
    ) -> PyResult<Py<PyDict>> {
        let out = PyDict::new(py);
        let mut bucket_counts = [0usize; 4];
        let mut source_counts = [[0usize; 3]; 4];
        if let Some(ref pool_arc) = self.snapshot_pool {
            let guard = pool_arc
                .lock()
                .map_err(|_| PyRuntimeError::new_err("snapshot_pool mutex poisoned"))?;
            let mut rng = Xoshiro256PlusPlus::seed_from_u64(seed);
            for _ in 0..n_samples {
                if let Some((Some(b), src, _)) = guard.sample_meta(&mut rng) {
                    if b < 4 && (src as usize) < 3 {
                        bucket_counts[b] += 1;
                        source_counts[b][src as usize] += 1;
                    }
                }
            }
        }
        out.set_item("buckets", bucket_counts.to_vec())?;
        out.set_item(
            "sources_by_bucket",
            source_counts.iter().map(|r| r.to_vec()).collect::<Vec<_>>(),
        )?;
        Ok(out.unbind())
    }

    pub fn debug_verify_boss_progress_mechanics(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        use std::num::NonZeroU32;
        use sts2_core::monsters::test_subject;
        use sts2_core::{Creature, CreatureUid, IntentHistory, MonsterId, Power, PowerUid};

        card_dispatch::ensure_installed();
        let out = PyDict::new(py);

        // 1. Test Subject 3-phase progression using real Adaptable revive handler
        let owner_raw = NonZeroU32::new(1).expect("nz");
        let owner = CreatureUid(owner_raw);
        let adaptable_pid = NonZeroU32::new(1).expect("nz");
        let mut ts_state = CombatState::default();
        let mut ts_powers: SmallVec<[PowerUid; 8]> = SmallVec::new();
        ts_powers.push(PowerUid(adaptable_pid));
        ts_state
            .powers
            .push(Power::new(adaptable_pid, PowerKind::Adaptable, 1));
        ts_state.creatures.push(Creature {
            id: owner_raw,
            current_hp: test_subject::FIRST_FORM_HP,
            max_hp: test_subject::FIRST_FORM_HP,
            block: 0,
            powers: ts_powers,
            species: Some(MonsterKind::TestSubject),
            monster_id: MonsterId("TestSubject"),
            intent: None,
            intent_history: IntentHistory::default(),
            ai: None,
        });
        ts_state.enemy_uids.push(owner);
        let ts_start_hp = combat_initial_total_enemy_hp(&ts_state);

        let mut ts_trace: Vec<f32> = Vec::new();
        let set_ts_hp = |st: &mut CombatState, hp: i32| {
            if let Some(c) = st.creatures.iter_mut().find(|c| c.id == owner_raw) {
                c.current_hp = hp;
            }
        };
        for hp in [
            test_subject::FIRST_FORM_HP,
            test_subject::FIRST_FORM_HP / 2,
            1,
            0,
        ] {
            set_ts_hp(&mut ts_state, hp);
            ts_trace.push(compute_boss_defeat_progress(&ts_state, ts_start_hp));
        }

        let revive = sts2_core::enemy_death_effects::lookup(PowerKind::Adaptable)
            .ok_or_else(|| PyRuntimeError::new_err("Adaptable revive handler missing"))?;
        revive(&mut ts_state, owner);
        for hp in [
            test_subject::SECOND_FORM_HP,
            test_subject::SECOND_FORM_HP / 2,
            1,
            0,
        ] {
            set_ts_hp(&mut ts_state, hp);
            ts_trace.push(compute_boss_defeat_progress(&ts_state, ts_start_hp));
        }

        revive(&mut ts_state, owner);
        for hp in [
            test_subject::THIRD_FORM_HP,
            test_subject::THIRD_FORM_HP / 2,
            1,
        ] {
            set_ts_hp(&mut ts_state, hp);
            ts_trace.push(compute_boss_defeat_progress(&ts_state, ts_start_hp));
        }
        out.set_item("test_subject_trace", ts_trace)?;

        // 2. Multi-enemy Boss (Queen + Torch Head Amalgam) with dead minion
        let mut q_state = CombatState::default();
        let amalg_uid = NonZeroU32::new(1).expect("nz");
        let queen_uid = NonZeroU32::new(2).expect("nz");
        q_state.creatures.push(Creature {
            id: amalg_uid,
            current_hp: 190,
            max_hp: 190,
            block: 0,
            powers: SmallVec::new(),
            species: Some(MonsterKind::TorchHeadAmalgam),
            monster_id: MonsterId("TorchHeadAmalgam"),
            intent: None,
            intent_history: IntentHistory::default(),
            ai: None,
        });
        q_state.creatures.push(Creature {
            id: queen_uid,
            current_hp: 400,
            max_hp: 400,
            block: 0,
            powers: SmallVec::new(),
            species: Some(MonsterKind::Queen),
            monster_id: MonsterId("Queen"),
            intent: None,
            intent_history: IntentHistory::default(),
            ai: None,
        });
        q_state.enemy_uids.push(CreatureUid(amalg_uid));
        q_state.enemy_uids.push(CreatureUid(queen_uid));
        let q_start_hp = combat_initial_total_enemy_hp(&q_state);

        let q_full = compute_boss_defeat_progress(&q_state, q_start_hp);
        q_state.creatures[0].current_hp = 0; // Amalgam killed
        let q_amalg_dead = compute_boss_defeat_progress(&q_state, q_start_hp);
        q_state.creatures[1].current_hp = 200; // Queen half HP
        let q_half = compute_boss_defeat_progress(&q_state, q_start_hp);
        q_state.creatures[1].current_hp = 1; // Queen 1 HP
        let q_one_hp = compute_boss_defeat_progress(&q_state, q_start_hp);

        out.set_item(
            "queen_amalgam_trace",
            vec![q_full, q_amalg_dead, q_half, q_one_hp],
        )?;
        out.set_item("queen_start_hp", q_start_hp)?;

        // 3. Bonus formula verification
        out.set_item("bonus_normal_loss", boss_defeat_progress_bonus(false, false, 2, 0.8))?;
        out.set_item("bonus_a1_boss_loss", boss_defeat_progress_bonus(false, true, 0, 0.8))?;
        out.set_item("bonus_a2_boss_loss", boss_defeat_progress_bonus(false, true, 1, 0.5))?;
        out.set_item("bonus_a3_boss_loss", boss_defeat_progress_bonus(false, true, 2, 0.5))?;
        out.set_item("bonus_a3_boss_win", boss_defeat_progress_bonus(true, true, 2, 1.0))?;

        Ok(out.unbind())
    }

    // -------------------------------------------------------------------------
    // Mode B: Single-call Heuristic Combat Fast Path (`obs`, `mask`, `rew`, `done: u8`)
    // -------------------------------------------------------------------------

    pub fn reset_into(
        &mut self,
        py: Python<'_>,
        obs_ptr: usize,
        mask_ptr: usize,
        step_types_ptr: usize,
    ) -> PyResult<usize> {
        if obs_ptr == 0 || mask_ptr == 0 || step_types_ptr == 0 {
            return Err(PyValueError::new_err("Null output buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let workers = &mut self.workers;
        self.active_combat_envs.clear();

        let total_c_steps: usize = py.allow_threads(move || {
            let obs_slice = unsafe {
                std::slice::from_raw_parts_mut(obs_ptr as *mut [f32; MACRO_OBS_DIM_V11], n)
            };
            let mask_slice = unsafe {
                std::slice::from_raw_parts_mut(mask_ptr as *mut [bool; MACRO_ACTION_DIM], n)
            };
            let st_slice =
                unsafe { std::slice::from_raw_parts_mut(step_types_ptr as *mut u8, n) };

            workers
                .par_iter_mut()
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .zip(st_slice.par_iter_mut())
                .map(|(((w, obs_row), mask_row), st_out)| {
                    let cs = w.begin_reset(&vocab, true, &snapshot_pool);
                    let (_, _, st, _) = w.write_macro_output(&vocab, false, obs_row, mask_row);
                    *st_out = st;
                    cs
                })
                .sum()
        });
        Ok(total_c_steps)
    }

    pub fn step_into(
        &mut self,
        py: Python<'_>,
        actions_ptr: usize,
        obs_ptr: usize,
        mask_ptr: usize,
        rewards_ptr: usize,
        dones_u8_ptr: usize,
        step_types_ptr: usize,
    ) -> PyResult<(usize, Vec<MacroDoneRecord>)> {
        if actions_ptr == 0
            || obs_ptr == 0
            || mask_ptr == 0
            || rewards_ptr == 0
            || dones_u8_ptr == 0
            || step_types_ptr == 0
        {
            return Err(PyValueError::new_err("Null input/output buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let workers = &mut self.workers;
        self.active_combat_envs.clear();

        let (total_c_steps, done_records) = py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(actions_ptr as *const i32, n) };
            let obs_slice = unsafe {
                std::slice::from_raw_parts_mut(obs_ptr as *mut [f32; MACRO_OBS_DIM_V11], n)
            };
            let mask_slice = unsafe {
                std::slice::from_raw_parts_mut(mask_ptr as *mut [bool; MACRO_ACTION_DIM], n)
            };
            let rew_slice = unsafe { std::slice::from_raw_parts_mut(rewards_ptr as *mut f32, n) };
            let done_slice =
                unsafe { std::slice::from_raw_parts_mut(dones_u8_ptr as *mut u8, n) };
            let st_slice =
                unsafe { std::slice::from_raw_parts_mut(step_types_ptr as *mut u8, n) };

            let per_worker: Vec<(usize, Option<MacroDoneRecord>)> = workers
                .par_iter_mut()
                .zip(act_slice.par_iter())
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .zip(rew_slice.par_iter_mut())
                .zip(done_slice.par_iter_mut())
                .zip(st_slice.par_iter_mut())
                .map(
                    |((((((w, &act), obs_row), mask_row), rew_out), done_out), st_out)| {
                        let cs = w.begin_step(act, &vocab, true, &snapshot_pool);
                        let (r, d, st, rec) = w.write_macro_output(&vocab, true, obs_row, mask_row);
                        *rew_out = r;
                        *done_out = d;
                        *st_out = st;
                        (cs, rec)
                    },
                )
                .collect();

            let mut c_sum = 0usize;
            let mut recs = Vec::new();
            for (cs, rec) in per_worker {
                c_sum += cs;
                if let Some(r) = rec {
                    recs.push(r);
                }
            }
            (c_sum, recs)
        });

        Ok((total_c_steps, done_records))
    }

    // -------------------------------------------------------------------------
    // Mode A: Batched GPU / ONNX Combat Handoff (`[M, 4182]` + `[M, 116]`)
    // -------------------------------------------------------------------------

    pub fn begin_reset_batch(&mut self, py: Python<'_>) -> PyResult<usize> {
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let workers = &mut self.workers;
        py.allow_threads(move || {
            workers.par_iter_mut().for_each(|w| {
                let _ = w.begin_reset(&vocab, false, &snapshot_pool);
            });
        });
        Ok(self.refresh_active_combat_envs())
    }

    pub fn begin_step_batch(&mut self, py: Python<'_>, actions_ptr: usize) -> PyResult<usize> {
        if actions_ptr == 0 {
            return Err(PyValueError::new_err("Null actions buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let workers = &mut self.workers;
        py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(actions_ptr as *const i32, n) };
            workers
                .par_iter_mut()
                .zip(act_slice.par_iter())
                .for_each(|(w, &act)| {
                    let _ = w.begin_step(act, &vocab, false, &snapshot_pool);
                });
        });
        Ok(self.refresh_active_combat_envs())
    }

    pub fn encode_active_combats_into(
        &mut self,
        py: Python<'_>,
        c_obs_ptr: usize,
        c_mask_ptr: usize,
    ) -> PyResult<usize> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok(0);
        }
        if c_obs_ptr == 0 || c_mask_ptr == 0 {
            return Err(PyValueError::new_err("Null combat buffer pointer"));
        }
        let vocab = Arc::clone(&self.vocab);
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_mut_ptr() as usize;

        py.allow_threads(move || {
            let obs_slice = unsafe {
                std::slice::from_raw_parts_mut(c_obs_ptr as *mut [f32; COMBAT_OBS_DIM_V11], m)
            };
            let mask_slice = unsafe {
                std::slice::from_raw_parts_mut(c_mask_ptr as *mut [bool; COMBAT_ACTION_DIM], m)
            };
            // Disjoint worker indices (`active_indices` is strictly increasing in `0..num_envs`)
            active_indices
                .par_iter()
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .for_each(|((&env_idx, obs_row), mask_row)| {
                    let w = unsafe { &mut *(workers_ptr as *mut SingleMacroWorker).add(env_idx) };
                    w.encode_active_combat(&vocab, obs_row, mask_row);
                });
        });
        Ok(m)
    }

    pub fn step_active_combats(
        &mut self,
        py: Python<'_>,
        c_actions_ptr: usize,
        count: usize,
        record_dones: bool,
    ) -> PyResult<usize> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok(0);
        }
        if c_actions_ptr == 0 || count < m {
            return Err(PyValueError::new_err(format!(
                "Invalid combat actions buffer (ptr={c_actions_ptr}, count={count}, active={m})"
            )));
        }
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_mut_ptr() as usize;

        py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(c_actions_ptr as *const i32, m) };
            active_indices
                .par_iter()
                .zip(act_slice.par_iter())
                .for_each(|(&env_idx, &c_act)| {
                    let w = unsafe { &mut *(workers_ptr as *mut SingleMacroWorker).add(env_idx) };
                    let _ = w.step_active_combat_internal(
                        c_act,
                        &vocab,
                        record_dones,
                        false,
                        &snapshot_pool,
                    );
                });
        });

        Ok(self.refresh_active_combat_envs())
    }

    pub fn step_active_combats_v12(
        &mut self,
        py: Python<'_>,
        c_actions_ptr: usize,
        count: usize,
        record_dones: bool,
        c_rewards_ptr: usize,
        c_dones_u8_ptr: usize,
        c_run_dones_u8_ptr: usize,
        c_end_hp_ratio_ptr: usize,
        c_room_type_u8_ptr: usize,
        c_is_snapshot_u8_ptr: usize,
    ) -> PyResult<usize> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok(0);
        }
        if c_actions_ptr == 0
            || count < m
            || c_rewards_ptr == 0
            || c_dones_u8_ptr == 0
            || c_run_dones_u8_ptr == 0
            || c_end_hp_ratio_ptr == 0
            || c_room_type_u8_ptr == 0
            || c_is_snapshot_u8_ptr == 0
        {
            return Err(PyValueError::new_err(format!(
                "Invalid V12 combat buffer (actions_ptr={c_actions_ptr}, count={count}, active={m})"
            )));
        }
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_mut_ptr() as usize;

        py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(c_actions_ptr as *const i32, m) };
            let rew_slice =
                unsafe { std::slice::from_raw_parts_mut(c_rewards_ptr as *mut f32, m) };
            let done_slice =
                unsafe { std::slice::from_raw_parts_mut(c_dones_u8_ptr as *mut u8, m) };
            let run_done_slice =
                unsafe { std::slice::from_raw_parts_mut(c_run_dones_u8_ptr as *mut u8, m) };
            let end_hp_slice =
                unsafe { std::slice::from_raw_parts_mut(c_end_hp_ratio_ptr as *mut f32, m) };
            let room_slice =
                unsafe { std::slice::from_raw_parts_mut(c_room_type_u8_ptr as *mut u8, m) };
            let snap_slice =
                unsafe { std::slice::from_raw_parts_mut(c_is_snapshot_u8_ptr as *mut u8, m) };

            active_indices
                .par_iter()
                .zip(act_slice.par_iter())
                .zip(rew_slice.par_iter_mut())
                .zip(done_slice.par_iter_mut())
                .zip(run_done_slice.par_iter_mut())
                .zip(end_hp_slice.par_iter_mut())
                .zip(room_slice.par_iter_mut())
                .zip(snap_slice.par_iter_mut())
                .for_each(
                    |(
                        (
                            (
                                ((((&env_idx, &c_act), rew_out), done_out), run_done_out),
                                end_hp_out,
                            ),
                            room_out,
                        ),
                        snap_out,
                    )| {
                        let w =
                            unsafe { &mut *(workers_ptr as *mut SingleMacroWorker).add(env_idx) };
                        let (r, d, rd, ehp, rt, is_snap, _won) = w.step_active_combat_internal(
                            c_act,
                            &vocab,
                            record_dones,
                            true,
                            &snapshot_pool,
                        );
                        *rew_out = r;
                        *done_out = d;
                        *run_done_out = rd;
                        *end_hp_out = ehp;
                        *room_out = rt;
                        *snap_out = is_snap;
                    },
                );
        });

        Ok(self.refresh_active_combat_envs())
    }

    #[getter]
    pub fn combat_dry_run_dim(&self) -> usize {
        DRY_RUN_FEAT_DIM_V13
    }

    pub fn encode_active_combats_v13_into(
        &mut self,
        py: Python<'_>,
        c_obs_ptr: usize,
        c_mask_ptr: usize,
        c_dry_run_ptr: usize,
    ) -> PyResult<(usize, u64)> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok((0, 0));
        }
        if c_obs_ptr == 0 || c_mask_ptr == 0 || c_dry_run_ptr == 0 {
            return Err(PyValueError::new_err("Null V13 combat buffer pointer"));
        }
        let vocab = Arc::clone(&self.vocab);
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_mut_ptr() as usize;

        let total_panics: u64 = py.allow_threads(move || {
            let obs_slice = unsafe {
                std::slice::from_raw_parts_mut(c_obs_ptr as *mut [f32; COMBAT_OBS_DIM_V11], m)
            };
            let mask_slice = unsafe {
                std::slice::from_raw_parts_mut(c_mask_ptr as *mut [bool; COMBAT_ACTION_DIM], m)
            };
            let dry_slice = unsafe {
                std::slice::from_raw_parts_mut(
                    c_dry_run_ptr as *mut [[f32; DRY_RUN_FEAT_DIM_V13]; HAND_ACTION_COUNT],
                    m,
                )
            };
            active_indices
                .par_iter()
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .zip(dry_slice.par_iter_mut())
                .map(|(((&env_idx, obs_row), mask_row), dry_row)| {
                    let w = unsafe { &mut *(workers_ptr as *mut SingleMacroWorker).add(env_idx) };
                    w.encode_active_combat_v13(&vocab, obs_row, mask_row, dry_row)
                })
                .sum()
        });
        Ok((m, total_panics))
    }

    pub fn step_active_combats_v13(
        &mut self,
        py: Python<'_>,
        c_actions_ptr: usize,
        count: usize,
        record_dones: bool,
        c_rewards_ptr: usize,
        c_dones_u8_ptr: usize,
        c_run_dones_u8_ptr: usize,
        c_end_hp_ratio_ptr: usize,
        c_room_type_u8_ptr: usize,
        c_is_snapshot_u8_ptr: usize,
        c_won_u8_ptr: usize,
    ) -> PyResult<usize> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok(0);
        }
        if c_actions_ptr == 0
            || count < m
            || c_rewards_ptr == 0
            || c_dones_u8_ptr == 0
            || c_run_dones_u8_ptr == 0
            || c_end_hp_ratio_ptr == 0
            || c_room_type_u8_ptr == 0
            || c_is_snapshot_u8_ptr == 0
            || c_won_u8_ptr == 0
        {
            return Err(PyValueError::new_err(format!(
                "Invalid V13 combat buffer (actions_ptr={c_actions_ptr}, count={count}, active={m})"
            )));
        }
        let vocab = Arc::clone(&self.vocab);
        let snapshot_pool = self.snapshot_pool.clone();
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_mut_ptr() as usize;

        py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(c_actions_ptr as *const i32, m) };
            let rew_slice =
                unsafe { std::slice::from_raw_parts_mut(c_rewards_ptr as *mut f32, m) };
            let done_slice =
                unsafe { std::slice::from_raw_parts_mut(c_dones_u8_ptr as *mut u8, m) };
            let run_done_slice =
                unsafe { std::slice::from_raw_parts_mut(c_run_dones_u8_ptr as *mut u8, m) };
            let end_hp_slice =
                unsafe { std::slice::from_raw_parts_mut(c_end_hp_ratio_ptr as *mut f32, m) };
            let room_slice =
                unsafe { std::slice::from_raw_parts_mut(c_room_type_u8_ptr as *mut u8, m) };
            let snap_slice =
                unsafe { std::slice::from_raw_parts_mut(c_is_snapshot_u8_ptr as *mut u8, m) };
            let won_slice =
                unsafe { std::slice::from_raw_parts_mut(c_won_u8_ptr as *mut u8, m) };

            active_indices
                .par_iter()
                .zip(act_slice.par_iter())
                .zip(rew_slice.par_iter_mut())
                .zip(done_slice.par_iter_mut())
                .zip(run_done_slice.par_iter_mut())
                .zip(end_hp_slice.par_iter_mut())
                .zip(room_slice.par_iter_mut())
                .zip(snap_slice.par_iter_mut())
                .zip(won_slice.par_iter_mut())
                .for_each(
                    |(
                        (
                            (
                                (
                                    (
                                        (((&env_idx, &c_act), rew_out), done_out),
                                        run_done_out,
                                    ),
                                    end_hp_out,
                                ),
                                room_out,
                            ),
                            snap_out,
                        ),
                        won_out,
                    )| {
                        let w =
                            unsafe { &mut *(workers_ptr as *mut SingleMacroWorker).add(env_idx) };
                        let (r, d, rd, ehp, rt, is_snap, won_u8) = w.step_active_combat_internal(
                            c_act,
                            &vocab,
                            record_dones,
                            true,
                            &snapshot_pool,
                        );
                        *rew_out = r;
                        *done_out = d;
                        *run_done_out = rd;
                        *end_hp_out = ehp;
                        *room_out = rt;
                        *snap_out = is_snap;
                        *won_out = won_u8;
                    },
                );
        });

        Ok(self.refresh_active_combat_envs())
    }

    pub fn finish_macro_batch_into(
        &mut self,
        py: Python<'_>,
        is_step: bool,
        obs_ptr: usize,
        mask_ptr: usize,
        rewards_ptr: usize,
        dones_u8_ptr: usize,
        step_types_ptr: usize,
    ) -> PyResult<Vec<MacroDoneRecord>> {
        if obs_ptr == 0 || mask_ptr == 0 || step_types_ptr == 0 {
            return Err(PyValueError::new_err("Null Macro output buffer pointer"));
        }
        if is_step && (rewards_ptr == 0 || dones_u8_ptr == 0) {
            return Err(PyValueError::new_err(
                "Null rewards/dones buffer pointer on Macro step",
            ));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let workers = &mut self.workers;

        let done_records: Vec<MacroDoneRecord> = py.allow_threads(move || {
            let obs_slice = unsafe {
                std::slice::from_raw_parts_mut(obs_ptr as *mut [f32; MACRO_OBS_DIM_V11], n)
            };
            let mask_slice = unsafe {
                std::slice::from_raw_parts_mut(mask_ptr as *mut [bool; MACRO_ACTION_DIM], n)
            };
            let st_slice =
                unsafe { std::slice::from_raw_parts_mut(step_types_ptr as *mut u8, n) };

            if is_step {
                let rew_slice =
                    unsafe { std::slice::from_raw_parts_mut(rewards_ptr as *mut f32, n) };
                let done_slice =
                    unsafe { std::slice::from_raw_parts_mut(dones_u8_ptr as *mut u8, n) };

                workers
                    .par_iter_mut()
                    .zip(obs_slice.par_iter_mut())
                    .zip(mask_slice.par_iter_mut())
                    .zip(rew_slice.par_iter_mut())
                    .zip(done_slice.par_iter_mut())
                    .zip(st_slice.par_iter_mut())
                    .filter_map(
                        |(((((w, obs_row), mask_row), rew_out), done_out), st_out)| {
                            let (r, d, st, rec) =
                                w.write_macro_output(&vocab, true, obs_row, mask_row);
                            *rew_out = r;
                            *done_out = d;
                            *st_out = st;
                            rec
                        },
                    )
                    .collect()
            } else {
                workers
                    .par_iter_mut()
                    .zip(obs_slice.par_iter_mut())
                    .zip(mask_slice.par_iter_mut())
                    .zip(st_slice.par_iter_mut())
                    .for_each(|(((w, obs_row), mask_row), st_out)| {
                        let (_, _, st, _) =
                            w.write_macro_output(&vocab, false, obs_row, mask_row);
                        *st_out = st;
                    });
                Vec::new()
            }
        });

        Ok(done_records)
    }

    pub fn combat_priv_dim(&self) -> usize {
        crate::mind_combat_v11::COMBAT_PRIV_DIM_V12
    }

    pub fn macro_priv_dim(&self) -> usize {
        MACRO_PRIV_DIM_V12
    }

    pub fn encode_active_combats_priv_into(
        &mut self,
        py: Python<'_>,
        c_priv_ptr: usize,
    ) -> PyResult<usize> {
        let m = self.active_combat_envs.len();
        if m == 0 {
            return Ok(0);
        }
        if c_priv_ptr == 0 {
            return Err(PyValueError::new_err("Null combat priv buffer pointer"));
        }
        let vocab = Arc::clone(&self.vocab);
        let active_indices = &self.active_combat_envs;
        let workers_ptr = self.workers.as_ptr() as usize;

        py.allow_threads(move || {
            let priv_slice = unsafe {
                std::slice::from_raw_parts_mut(
                    c_priv_ptr as *mut [f32; crate::mind_combat_v11::COMBAT_PRIV_DIM_V12],
                    m,
                )
            };
            active_indices
                .par_iter()
                .zip(priv_slice.par_iter_mut())
                .for_each(|(&env_idx, priv_row)| {
                    let w = unsafe { &*(workers_ptr as *const SingleMacroWorker).add(env_idx) };
                    w.encode_active_combat_priv(&vocab, priv_row);
                });
        });
        Ok(m)
    }

    pub fn encode_macro_priv_into(
        &mut self,
        py: Python<'_>,
        m_priv_ptr: usize,
    ) -> PyResult<usize> {
        if m_priv_ptr == 0 {
            return Err(PyValueError::new_err("Null macro priv buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let workers = &self.workers;

        py.allow_threads(move || {
            let priv_slice = unsafe {
                std::slice::from_raw_parts_mut(m_priv_ptr as *mut [f32; MACRO_PRIV_DIM_V12], n)
            };
            workers
                .par_iter()
                .zip(priv_slice.par_iter_mut())
                .for_each(|(w, priv_row)| {
                    w.encode_macro_priv(&vocab, priv_row);
                });
        });
        Ok(n)
    }
}

// ============================================================================
// Standalone Python Oracle Helpers (for parity inspection & diagnostics)
// ============================================================================

#[pyfunction]
#[pyo3(signature = (rm, pending_shop_removal = false))]
pub fn mind_encode_macro_v11(
    rm: &mut PyRunManager,
    pending_shop_removal: bool,
) -> PyResult<(u8, Vec<f32>, Vec<bool>)> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    rm.inner.bind_pending_event();
    let mut obs = [0.0f32; MACRO_OBS_DIM_V11];
    let mut mask = [false; MACRO_ACTION_DIM];
    let clicks = [0u8; MAX_EVENT_OPTIONS];
    let active_ev = rm.inner.run_state.current_event.map(EventId::python_name);
    let step_type = encode_macro_v11_and_mask(
        &rm.inner,
        &vocab,
        pending_shop_removal,
        &clicks,
        active_ev,
        &mut obs,
        &mut mask,
    )
    .map_err(PyValueError::new_err)?;
    Ok((step_type, obs.to_vec(), mask.to_vec()))
}

#[pyfunction]
#[pyo3(signature = (rm, action_id, pending_shop_removal = false))]
pub fn mind_step_macro_v11(
    py: Python<'_>,
    rm: &mut PyRunManager,
    action_id: i32,
    pending_shop_removal: bool,
) -> PyResult<Py<PyDict>> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    assert_v0111_rm(&rm.inner).map_err(PyValueError::new_err)?;
    rm.inner.bind_pending_event();

    let mut pre_obs = [0.0f32; MACRO_OBS_DIM_V11];
    let mut pre_mask = [false; MACRO_ACTION_DIM];
    let mut clicks = [0u8; MAX_EVENT_OPTIONS];
    let mut pending_rm = pending_shop_removal;
    let mut shop_steps = 0u32;
    let mut potion_ops = 0u32;
    let active_ev = rm.inner.run_state.current_event.map(EventId::python_name);

    let _ = encode_macro_v11_and_mask(
        &rm.inner,
        &vocab,
        pending_rm,
        &clicks,
        active_ev,
        &mut pre_obs,
        &mut pre_mask,
    )
    .map_err(PyValueError::new_err)?;

    let shaping = apply_macro_v11_action(
        &mut rm.inner,
        &vocab,
        &pre_mask,
        action_id,
        false,
        &mut pending_rm,
        &mut shop_steps,
        &mut potion_ops,
        &mut clicks,
    );

    let out = PyDict::new(py);
    out.set_item("shaping_reward", shaping)?;
    out.set_item("pending_shop_removal", pending_rm)?;
    out.set_item("is_over", rm.inner.is_over())?;
    out.set_item("in_combat", rm.inner.phase() == Phase::Combat)?;
    out.set_item("floor", rm.inner.run_state.csharp_total_floor())?;
    out.set_item("player_hp", rm.inner.run_state.current_hp)?;
    out.set_item("player_max_hp", rm.inner.run_state.max_hp)?;
    Ok(out.unbind())
}
