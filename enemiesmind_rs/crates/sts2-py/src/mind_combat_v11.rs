//! Combat v11 (`4182 -> 116`) Rust Observation Encoder, Action Decoder & Rayon Vectorized Env.
//!
//! Faithfully ports `src/Sts2HeadlessRunner/ObsEncoderV10.cs` (v11 4,182-float layout),
//! `CombatSession.cs` (Arena mode), and `FullRunSession.cs` (Full-Run mode) onto `sts2-rs`
//! pinned strictly to `GameVersion::V0_111_0` across all 5 v0.111.1 characters
//! (`Ironclad`, `Silent`, `Defect`, `Regent`, `Necrobinder`).

#![allow(clippy::pedantic, clippy::too_many_arguments, clippy::too_many_lines)]

use std::sync::Arc;

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use rand::Rng as _;
use rand::SeedableRng;
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;
use smallvec::{smallvec, SmallVec};

use sts2_content::cards::dispatch as card_dispatch;
use sts2_content::cards::preview::raw_calculated_value;
use sts2_content::encounters::{
    act1_overgrowth, act1_underdocks, act2_hive, act3_glory, EncounterDef, EncounterTier,
};
use sts2_core::cards::{Card, CardId, CardTag, CardType, EnchantmentId, PileKind, VarKey};
use sts2_core::combat_loop::{effective_max_energy, preview_damage_to_player};
use sts2_core::enchantment_hooks::{
    enchant_block_additive, enchant_damage_additive_for, enchant_damage_multiplicative_x100,
    enchant_play_count_bonus,
};
use sts2_core::full_run::RunPolicy;
use sts2_core::hooks::{
    effective_card_cost, modify_block_parts, modify_damage_unfloored_f32, BlockCtx, CreatureRef,
    DamageCtx, ValueProps,
};
use sts2_core::orbs::{focus_bonus, focus_scaled, lightning_orb_bonus, Orb, DARK_ORB_BASE_EVOKE};
use sts2_core::potions::CharacterId;
use sts2_core::powers::PowerKind;
use sts2_core::relics::RelicKind;
use sts2_core::run_manager::{Phase, RunAction, RunManager};
use sts2_core::{
    apply as core_apply, card_by_uid, creature_by_id, effective_star_cost_in_combat,
    legal_actions as core_legal_actions, Action, CardUid, ChoiceKind, CombatState, Creature,
    CreatureUid, GameVersion, Intent, MonsterKind, PendingChoice, PowerUid, Relic,
};
use sts2_runai::policy::HeuristicPolicy;
use sts2_wire::emit::run_manager as emit_rm;

use crate::mind_vocab::{CardModelMeta, MindVocab};
use crate::run_manager::PyRunManager;
use crate::PyCombatState;

// ============================================================================
// Combat v11 Observation & Action Constants (Must match ObsEncoderV10.cs)
// ============================================================================

pub const GLOBAL_OFFSET: usize = 0;
pub const GLOBAL_DIM: usize = 42;

pub const MAX_HAND_SLOTS: usize = 10;
pub const MAX_CHOICE_SLOTS: usize = 24;
pub const MAX_DRAW_SLOTS: usize = 24;
pub const MAX_DISCARD_SLOTS: usize = 24;
pub const MAX_EXHAUST_SLOTS: usize = 16;
pub const CARD_STRIDE_V11: usize = 34;

pub const HAND_OFFSET_V11: usize = GLOBAL_OFFSET + GLOBAL_DIM; // 42
pub const CHOICE_OFFSET_V11: usize = HAND_OFFSET_V11 + MAX_HAND_SLOTS * CARD_STRIDE_V11; // 382
pub const DRAW_OFFSET_V11: usize = CHOICE_OFFSET_V11 + MAX_CHOICE_SLOTS * CARD_STRIDE_V11; // 1198
pub const DISCARD_OFFSET_V11: usize = DRAW_OFFSET_V11 + MAX_DRAW_SLOTS * CARD_STRIDE_V11; // 2014
pub const EXHAUST_OFFSET_V11: usize = DISCARD_OFFSET_V11 + MAX_DISCARD_SLOTS * CARD_STRIDE_V11; // 2830

pub const MAX_PLAYER_POWER_SLOTS: usize = 16;
pub const POWER_STRIDE: usize = 5;
pub const PLAYER_POWERS_OFFSET_V11: usize =
    EXHAUST_OFFSET_V11 + MAX_EXHAUST_SLOTS * CARD_STRIDE_V11; // 3374

pub const MAX_RELIC_SLOTS: usize = 28;
pub const RELIC_STRIDE: usize = 5;
pub const RELICS_OFFSET_V11: usize =
    PLAYER_POWERS_OFFSET_V11 + MAX_PLAYER_POWER_SLOTS * POWER_STRIDE; // 3454

pub const MAX_POTION_SLOTS: usize = 5;
pub const POTION_STRIDE: usize = 5;
pub const POTIONS_OFFSET_V11: usize = RELICS_OFFSET_V11 + MAX_RELIC_SLOTS * RELIC_STRIDE; // 3594

pub const MAX_ENEMY_SLOTS: usize = 6;
pub const MAX_ENEMY_POWER_SLOTS: usize = 10;
pub const INTENT_TYPE_DIM: usize = 15;
pub const ENEMY_BASE_DIM: usize = 27;
pub const ENEMY_STRIDE: usize = ENEMY_BASE_DIM + MAX_ENEMY_POWER_SLOTS * POWER_STRIDE; // 77
pub const ENEMIES_OFFSET_V11: usize = POTIONS_OFFSET_V11 + MAX_POTION_SLOTS * POTION_STRIDE; // 3619

pub const CHARACTER_ID_OFFSET_V11: usize = ENEMIES_OFFSET_V11 + MAX_ENEMY_SLOTS * ENEMY_STRIDE; // 4081
pub const MAX_ORB_SLOTS: usize = 10;
pub const ORB_STRIDE: usize = 4;
pub const ORB_SECTION_OFFSET_V11: usize = CHARACTER_ID_OFFSET_V11 + 1; // 4082
pub const ORB_SECTION_DIM_V11: usize = 2 + MAX_ORB_SLOTS * ORB_STRIDE; // 42 (4082..4123)

pub const MAX_OSTY_POWER_SLOTS: usize = 4;
pub const OSTY_BASE_DIM_V11: usize = 6;
pub const OSTY_SECTION_OFFSET_V11: usize = ORB_SECTION_OFFSET_V11 + ORB_SECTION_DIM_V11; // 4124
pub const OSTY_SECTION_DIM_V11: usize = OSTY_BASE_DIM_V11 + MAX_OSTY_POWER_SLOTS * POWER_STRIDE; // 26 (4124..4149)

pub const RESERVED_COMBAT_OFFSET_V11: usize = OSTY_SECTION_OFFSET_V11 + OSTY_SECTION_DIM_V11; // 4150
pub const RESERVED_COMBAT_DIM_V11: usize = 32;
pub const SURROUNDED_FACING_OFFSET_V11: usize = RESERVED_COMBAT_OFFSET_V11 + 30; // 4180
pub const TEST_SUBJECT_RESPAWNS_OFFSET_V11: usize = RESERVED_COMBAT_OFFSET_V11 + 31; // 4181
pub const OBS_DIM_V11: usize = RESERVED_COMBAT_OFFSET_V11 + RESERVED_COMBAT_DIM_V11; // 4182

// Action Space (116)
pub const MAX_ACTION_ENEMY_TARGETS: usize = 5;
pub const TARGETS_PER_SLOT: usize = 1 + MAX_ACTION_ENEMY_TARGETS; // 6
pub const HAND_ACTION_OFFSET: usize = 0;
pub const HAND_ACTION_COUNT: usize = MAX_HAND_SLOTS * TARGETS_PER_SLOT; // 60 (0..59)
pub const POTION_ACTION_OFFSET: usize = HAND_ACTION_OFFSET + HAND_ACTION_COUNT; // 60 (60..89)
pub const POTION_ACTION_COUNT: usize = MAX_POTION_SLOTS * TARGETS_PER_SLOT; // 30
pub const END_TURN_ACTION_ID: usize = POTION_ACTION_OFFSET + POTION_ACTION_COUNT; // 90
pub const CHOICE_ACTION_OFFSET: usize = END_TURN_ACTION_ID + 1; // 91 (91..114)
pub const CHOICE_CONFIRM_ACTION_ID: usize = CHOICE_ACTION_OFFSET + MAX_CHOICE_SLOTS; // 115
pub const ACTION_DIM: usize = CHOICE_CONFIRM_ACTION_ID + 1; // 116

pub const MAX_TURNS_PER_COMBAT: u16 = 100;
pub const MAX_ACTIONS_PER_TURN: u32 = 50;
pub const NORMAL_POTION_GUARD_HP_THRESHOLD: f32 = 0.50;
pub const DRY_RUN_FEAT_DIM_V13: usize = 24;
pub const DRY_RUN_DIM_V13: usize = DRY_RUN_FEAT_DIM_V13;
pub const DRY_RUN_ACTION_SLOTS_V13: usize = HAND_ACTION_COUNT;

const VIGOROUS_USED_BIT: i32 = 0b0001;
const GLAM_USED_BIT: i32 = 0b0010;
const SWIFT_USED_BIT: i32 = 0b0100;
const SOWN_USED_BIT: i32 = 0b1000;

const FIVE_CHARACTERS: [(&str, CharacterId); 5] = [
    ("Ironclad", CharacterId::Ironclad),
    ("Silent", CharacterId::Silent),
    ("Defect", CharacterId::Defect),
    ("Regent", CharacterId::Regent),
    ("Necrobinder", CharacterId::Necrobinder),
];

const IRONCLAD_ENGINE_CARD_NAMES: &[&str] = &[
    "TRUE_GRIT",
    "BODY_SLAM",
    "ARMAMENTS",
    "WHIRLWIND",
    "FEEL_NO_PAIN",
    "BURNING_PACT",
    "SECOND_WIND",
    "FEED",
    "BARRICADE",
    "DARK_EMBRACE",
    "FIEND_FIRE",
    "IMPERVIOUS",
    "DEMON_FORM",
    "CORRUPTION",
    "LIMIT_BREAK",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct RunContextView<'a> {
    pub encounter_entry: Option<&'a str>,
    pub boss1_entry: Option<&'a str>,
    pub boss2_entry: Option<&'a str>,
    pub is_first_of_double_boss: bool,
    pub csharp_total_floor: Option<i32>,
    pub deck_size: Option<usize>,
    pub max_potion_slots: Option<i32>,
    pub run_relics: Option<&'a [sts2_core::RelicId]>,
    pub treasure_rooms_entered: usize,
    pub paels_tooth_stored: usize,
}

impl<'a> RunContextView<'a> {
    pub fn from_run_manager(rm: &'a RunManager) -> Self {
        let rs = &rm.run_state;
        let encounter_entry = emit_rm::combat_encounter_id(rm);
        let act_idx0 = usize::from(rs.act_index.saturating_sub(1));
        let gen = rs.generated_rooms.get(act_idx0);
        let boss1_entry = gen.map(|g| g.boss_id).or_else(|| {
            rs.pinned_act_boss.as_ref().map(|p| p.display_name)
        });
        let boss2_entry = gen.and_then(|g| g.second_boss_id);

        let is_first_of_double_boss = rm.combat.as_ref().is_some_and(|c| c.is_boss)
            && rs.current_act_map.as_ref().is_some_and(|am| {
                am.second_boss.is_some()
                    && am.boss.is_some_and(|b_idx| {
                        let b_coord = am.point(b_idx).coord;
                        rs.current_room.and_then(|r| r.map_coord) == Some(b_coord)
                    })
            });

        let active_stolen = rm
            .combat
            .as_ref()
            .map_or(0usize, |c| c.swipe_stolen.iter().filter(|s| !s.reclaimed).count());
        let deck_size = rs.master_deck.len().saturating_sub(active_stolen);

        Self {
            encounter_entry,
            boss1_entry,
            boss2_entry,
            is_first_of_double_boss,
            csharp_total_floor: Some(rs.csharp_total_floor()),
            deck_size: Some(deck_size),
            max_potion_slots: Some(i32::from(rs.max_potion_slots)),
            run_relics: Some(&rs.relics),
            treasure_rooms_entered: rs.count_map_point_history_entries(Some(sts2_core::RoomType::Treasure), None),
            paels_tooth_stored: rs.paels_tooth_stored.len(),
        }
    }
}

#[inline]
pub(crate) fn clamp_scalar(val: f32, min: f32, max: f32) -> f32 {
    if val.is_nan() || val.is_infinite() {
        0.0
    } else {
        val.clamp(min, max)
    }
}

#[inline]
fn assert_v0111(state: &CombatState) -> Result<(), String> {
    if state.game_version != GameVersion::V0_111_0 {
        return Err(format!(
            "Combat v11 bridge strictly requires GameVersion::V0_111_0, got {:?}",
            state.game_version
        ));
    }
    Ok(())
}

#[inline]
pub fn is_normal_potion_guarded(state: &CombatState, enable_guard: bool) -> bool {
    if !enable_guard || state.is_elite || state.is_boss {
        return false;
    }
    if state.act_index >= 2 {
        return false;
    }
    let max_slots = if state.player.potion_slots > 0 {
        usize::from(state.player.potion_slots)
    } else if state.ascension >= 4 {
        2
    } else {
        3
    };
    if state.player.potions.len() >= max_slots {
        return false;
    }
    let cur_hp = state.player.current_hp.max(0);
    let unblocked = total_incoming_attack_damage(state).saturating_sub(state.player.block.max(0));
    if unblocked >= 12 || unblocked >= cur_hp {
        return false;
    }
    let max_hp = state.player.max_hp.max(1) as f32;
    let hp_ratio = (cur_hp as f32) / max_hp;
    hp_ratio >= NORMAL_POTION_GUARD_HP_THRESHOLD
}

#[inline]
pub(crate) fn active_enchantment_of(card: &Card) -> Option<(EnchantmentId, i32)> {
    let (eid, amt) = card.enchantments.first()?;
    let used_bits = card.combat_var(VarKey::EnchantmentUsed);
    let disabled = match eid {
        EnchantmentId::Vigorous => (used_bits & VIGOROUS_USED_BIT) != 0,
        EnchantmentId::Glam => (used_bits & GLAM_USED_BIT) != 0,
        EnchantmentId::Swift => (used_bits & SWIFT_USED_BIT) != 0,
        EnchantmentId::Sown => (used_bits & SOWN_USED_BIT) != 0,
        _ => false,
    };
    if disabled {
        None
    } else {
        Some((eid, amt))
    }
}

#[inline]
pub(crate) fn card_replay_count(card: &Card) -> i32 {
    (card.base_replay_count + enchant_play_count_bonus(card)).max(0)
}

#[inline]
fn card_resolved_cost(state: &CombatState, card: &Card, cm: &CardModelMeta) -> i32 {
    let costs_x = if card.upgraded { cm.upg_costs_x } else { cm.costs_x };
    if costs_x {
        -1
    } else {
        effective_card_cost(state, card.uid)
    }
}

/// Exact port of `ObsEncoderV10.AreEquivalentCards` / `ObsEncoder.IsDuplicateHandCard`.
#[inline]
fn are_equivalent_cards_in_state(
    state: &CombatState,
    vocab: &MindVocab,
    a: &Card,
    b: &Card,
) -> bool {
    if a.uid == b.uid {
        return true;
    }
    if a.upgraded != b.upgraded || a.card_id != b.card_id {
        return false;
    }
    let cm_a = vocab.card_meta(a.card_id);
    if card_resolved_cost(state, a, &cm_a) != card_resolved_cost(state, b, &cm_a) {
        return false;
    }
    if card_replay_count(a) != card_replay_count(b) {
        return false;
    }
    let ench_a = active_enchantment_of(a).map(|(e, _)| e);
    let ench_b = active_enchantment_of(b).map(|(e, _)| e);
    if ench_a != ench_b {
        return false;
    }
    let aff_a = a.affliction.map(|x| x.kind);
    let aff_b = b.affliction.map(|x| x.kind);
    aff_a == aff_b
}

#[inline]
fn is_duplicate_hand_card(state: &CombatState, vocab: &MindVocab, index: usize) -> bool {
    let Some(&uid) = state.player.hand.get(index) else {
        return false;
    };
    let Some(card) = card_by_uid(&state.cards, uid) else {
        return false;
    };
    for prev in 0..index {
        if let Some(&prev_uid) = state.player.hand.get(prev) {
            if let Some(prev_card) = card_by_uid(&state.cards, prev_uid) {
                if are_equivalent_cards_in_state(state, vocab, prev_card, card) {
                    return true;
                }
            }
        }
    }
    false
}

fn materialize_choice_option_card(state: &CombatState, opt: &sts2_core::ChoiceOption) -> Card {
    if let Some(uid) = opt.card_uid {
        if let Some(c) = card_by_uid(&state.cards, uid) {
            return *c;
        }
    }
    if let Some(mut built) =
        sts2_core::build_card_for_version(opt.card_id, opt.upgraded, GameVersion::V0_111_0)
    {
        if matches!(opt.card_id, CardId::MindRot | CardId::SlothStatus | CardId::WasteAway | CardId::Disintegration) {
            built.uid = CardUid::new(u32::MAX - 1).expect("non-zero");
        }
        return built;
    }
    Card {
        uid: CardUid::new(u32::MAX - 1).expect("non-zero"),
        card_id: opt.card_id,
        upgraded: opt.upgraded,
        ..Card::pod_defaults()
    }
}

/// Populate up to 24 deduplicated, unselected option indices for an open `PendingChoice`,
/// matching `ObsEncoderV10.PopulateChoiceSlots`.
pub fn populate_choice_slots(
    state: &CombatState,
    pc: &PendingChoice,
    vocab: &MindVocab,
    out_opt_indices: &mut [Option<u8>; MAX_CHOICE_SLOTS],
    out_cards: &mut [Option<Card>; MAX_CHOICE_SLOTS],
) -> usize {
    *out_opt_indices = [None; MAX_CHOICE_SLOTS];
    *out_cards = [None; MAX_CHOICE_SLOTS];

    if pc.options.is_empty() {
        return 0;
    }

    let mut write_idx = 0usize;
    for (i, opt) in pc.options.iter().enumerate() {
        if write_idx >= MAX_CHOICE_SLOTS {
            break;
        }
        let Ok(opt_u8) = u8::try_from(i) else {
            break;
        };
        if pc.picked.contains(&opt_u8) {
            continue;
        }
        let cand = materialize_choice_option_card(state, opt);
        let mut dup = false;
        for prev in 0..write_idx {
            if let Some(ref prev_card) = out_cards[prev] {
                if prev_card.uid == cand.uid && opt.card_uid.is_some() {
                    dup = true;
                    break;
                }
                // Synthetic generated cards have identical placeholder uid, so compare card equivalence
                let eq = if opt.card_uid.is_some() && out_opt_indices[prev].is_some() {
                    are_equivalent_cards_in_state(state, vocab, prev_card, &cand)
                } else {
                    prev_card.card_id == cand.card_id && prev_card.upgraded == cand.upgraded
                };
                if eq {
                    dup = true;
                    break;
                }
            }
        }
        if dup {
            continue;
        }
        out_opt_indices[write_idx] = Some(opt_u8);
        out_cards[write_idx] = Some(cand);
        write_idx += 1;
    }
    write_idx
}

#[inline]
pub fn choice_can_finish_now(pc: &PendingChoice) -> bool {
    let picked = pc.picked.len();
    picked >= usize::from(pc.min_select) || (pc.can_skip && picked == 0)
}

/// Auto-resolve forced single-outcome choices inline without surfacing a policy step,
/// matching `CombatV10CardSelector.GetSelectedCards` (`HeadlessCardSelector.cs:253-262`).
pub fn drain_auto_choices(state: &mut CombatState, vocab: &MindVocab) {
    for _ in 0..16 {
        if state.is_over {
            break;
        }
        let Some(pc) = state.pending_choice.as_ref() else {
            break;
        };
        if !pc.picked.is_empty() {
            break;
        }
        let can_skip = pc.can_skip || pc.min_select == 0;
        if can_skip || pc.min_select != pc.max_select {
            break;
        }
        let min_sel = usize::from(pc.min_select);
        let opt_len = pc.options.len();
        if min_sel >= opt_len {
            let sel: SmallVec<[u8; 4]> = (0..opt_len)
                .filter_map(|i| u8::try_from(i).ok())
                .collect();
            let _ = core_apply(state, Action::ResolveChoice { selection: sel });
            continue;
        }
        if min_sel >= 1 {
            let mut slot_idxs = [None; MAX_CHOICE_SLOTS];
            let mut slot_cards = [None; MAX_CHOICE_SLOTS];
            let unique_cnt = populate_choice_slots(state, pc, vocab, &mut slot_idxs, &mut slot_cards);
            if unique_cnt <= 1 {
                let sel: SmallVec<[u8; 4]> = (0..min_sel)
                    .filter_map(|i| u8::try_from(i).ok())
                    .collect();
                let _ = core_apply(state, Action::ResolveChoice { selection: sel });
                continue;
            }
        }
        break;
    }
}

/// Map `PendingChoice` to `(source_pile_norm, purpose_offset)` matching `HeadlessPatches.cs`.
fn choice_context_norms(pc: &PendingChoice) -> (f32, usize) {
    // SourcePile: None=0.0, Hand=0.2, Draw=0.4, Discard=0.6, Exhaust=0.8, GeneratedOrBoss=1.0
    // Purpose offset: 31=Upgrade, 32=Exhaust, 33=Discard, 34=ToHand, 35=ToDrawTop,
    //                 36=ChooseGenerated, 37=BossCurse, 38=Other
    match pc.kind {
        ChoiceKind::UpgradeInHand => (0.2, 31),
        ChoiceKind::ExhaustFromHand => if pc.min_select == 0 { (0.2, 38) } else { (0.2, 32) },
        ChoiceKind::DiscardFromHand | ChoiceKind::DiscardFromHandAndDraw => (0.2, 33),
        ChoiceKind::PutBack => {
            let from_discard = pc
                .options
                .first()
                .and_then(|o| o.source_pile)
                .is_some_and(|p| p == PileKind::Discard);
            if from_discard {
                (0.6, 35)
            } else {
                (0.2, 35)
            }
        }
        ChoiceKind::ForegoneConclusionFromDraw
        | ChoiceKind::AddFromDrawToHand
        | ChoiceKind::AddFromDrawByType => (0.4, 35),
        ChoiceKind::TransformDrawCardToSoul
        | ChoiceKind::TransformDrawCardsToMinionDiveBomb => (0.4, 34),
        ChoiceKind::AddFromDiscardToHand | ChoiceKind::AddFromDiscardFree => (0.6, 34),
        ChoiceKind::ExhaustPile => (0.8, 34),
        ChoiceKind::AddGeneratedToHand
        | ChoiceKind::AddGeneratedRetainedToHand
        | ChoiceKind::AddGeneratedFreeToHand
        | ChoiceKind::PaelsToothStash => (1.0, 36),
        ChoiceKind::MonsterCurseSelect => (1.0, 37),
        ChoiceKind::MakeFreeInHand
        | ChoiceKind::ApplyRetainInHand
        | ChoiceKind::ApplySlyInHand
        | ChoiceKind::ApplyEtherealInHand
        | ChoiceKind::TransformInHandToMinionStrike
        | ChoiceKind::TransformInHandRandom
        | ChoiceKind::TransformInHandToMinionSacrifice
        | ChoiceKind::TransfigureCardInHand
        | ChoiceKind::CloneChosenCardNextTurn
        | ChoiceKind::RetainAtTurnEnd
        | ChoiceKind::AutoPlaySkillFromHand => (0.2, 38),
        ChoiceKind::CardSelect | ChoiceKind::OrbSlot | ChoiceKind::EnemyTarget => {
            let src = match pc.options.first().and_then(|o| o.source_pile) {
                Some(PileKind::Hand) => 0.2,
                Some(PileKind::Draw) => 0.4,
                Some(PileKind::Discard) => 0.6,
                Some(PileKind::Exhaust) => 0.8,
                _ => 1.0,
            };
            (src, 38)
        }
    }
}

#[inline]
pub(crate) fn target_type_int_to_norm_v11(target_type_int: i32) -> f32 {
    // C# TargetType: None=0, Self=1, AnyEnemy=2, AllEnemies=3, RandomEnemy=4, ..., Osty=9
    match target_type_int {
        3 => 1.0,  // AllEnemies
        4 => 0.75, // RandomEnemy
        2 => 0.5,  // AnyEnemy
        9 => 0.25, // Osty (v11)
        _ => 0.0,
    }
}

fn compute_card_damage_and_block(
    state: &CombatState,
    card: &Card,
    cm: &CardModelMeta,
    compute_live_hooks: bool,
) -> (f32, f32) {
    let dmg_props = ValueProps(u32::from(cm.dmg_props));
    let blk_props = ValueProps(u32::from(cm.blk_props));
    let is_powered_dmg = dmg_props.is_powered();
    let in_arena = card_by_uid(&state.cards, card.uid).is_some_and(|c| c.card_id == card.card_id);

    // 1. Raw Damage (`ObsEncoderV10.TryGetDamageVar` only reads `"Damage"` or `"CalculatedDamage"`,
    //    NOT `"OstyDamage"`, so cards with neither have `raw_dmg = 0.0`).
    let raw_dmg: f32 = if cm.has_calc_dmg {
        raw_calculated_value(state, card, None)
            .map(|v| v as f32)
            .unwrap_or_else(|| if card.upgraded { cm.upg_dmg_base } else { cm.dmg_base })
    } else if cm.dmg_base == 0.0 && cm.upg_dmg_base == 0.0 {
        0.0
    } else {
        let mut d = if card.base_damage > 0 {
            card.base_damage as f32
        } else if card.upgraded {
            cm.upg_dmg_base
        } else {
            cm.dmg_base
        };
        if card.card_id == CardId::Rampage {
            d += card.combat_var(VarKey::RampageDamage) as f32;
        } else if card.card_id == CardId::Claw {
            d += card.combat_var(VarKey::ClawBuff) as f32;
        } else if card.card_id == CardId::Wither {
            d += (3 * card.combat_var(VarKey::WitherFakeUpgradeLevel)) as f32;
        }
        d
    };

    let powered_dmg: f32 = if raw_dmg <= 0.0 {
        0.0
    } else if compute_live_hooks {
        // `ObsEncoderV10.cs:767-778`: `Hook.ModifyDamage(runState, cs, target: null, dealer: player.Creature, ...)`
        // returns an UNFLOORED `decimal`, then casts `(float)poweredDamage / 30f`.
        let ench_add = enchant_damage_additive_for(card, is_powered_dmg, GameVersion::V0_111_0);
        let ench_mul = i64::from(enchant_damage_multiplicative_x100(card, is_powered_dmg));
        let (rem_num, rem_den) = if card.card_id == CardId::Thrash {
            let den = card.combat_var(VarKey::ThrashFoldRemDen);
            if den > 0 {
                (i64::from(card.combat_var(VarKey::ThrashFoldRemNum)), i64::from(den))
            } else {
                (0, 1)
            }
        } else {
            (0, 1)
        };
        let base_after_ench_num = i64::from((raw_dmg.round() as i32) + ench_add)
            .saturating_mul(rem_den)
            .saturating_add(rem_num)
            .saturating_mul(ench_mul);
        let base_after_ench_den = 100i64.saturating_mul(rem_den);

        let mut relic_add = 0i32;
        if is_powered_dmg {
            if card.tags.contains(CardTag::Strike)
                && state.relics.iter().any(|r| {
                    !r.is_melted
                        && matches!(r.kind, RelicKind::StrikeDummy | RelicKind::FakeStrikeDummy)
                })
            {
                relic_add += 3;
            }
            if card.upgraded
                && state
                    .relics
                    .iter()
                    .any(|r| !r.is_melted && r.kind == RelicKind::MiniatureCannon)
            {
                relic_add += 3;
            }
        }

        let ctx = DamageCtx {
            dealer: CreatureRef::Player,
            target: CreatureRef::Nobody,
            props: dmg_props,
        };
        modify_damage_unfloored_f32(state, base_after_ench_num, base_after_ench_den, relic_add, &ctx)
    } else {
        let add = enchant_damage_additive_for(card, is_powered_dmg, GameVersion::V0_111_0) as f32;
        let mul = enchant_damage_multiplicative_x100(card, is_powered_dmg) as f32 / 100.0;
        ((raw_dmg + add) * mul).max(0.0)
    };

    // 2. Raw Block (`ObsEncoderV10.TryGetBlockVar` only reads `"Block"` or `"CalculatedBlock"`).
    let raw_blk: f32 = if cm.has_calc_blk {
        if in_arena {
            raw_calculated_value(state, card, None)
                .map(|v| v as f32)
                .unwrap_or_else(|| if card.upgraded { cm.upg_blk_base } else { cm.blk_base })
        } else if card.upgraded {
            cm.upg_blk_base
        } else {
            cm.blk_base
        }
    } else if cm.blk_base == 0.0 && cm.upg_blk_base == 0.0 {
        0.0
    } else {
        let mut b = if card.base_block > 0 {
            card.base_block as f32
        } else if card.upgraded {
            cm.upg_blk_base
        } else {
            cm.blk_base
        };
        if card.card_id == CardId::GeneticAlgorithm {
            b += card.combat_var(VarKey::GeneticAlgorithmBlock) as f32;
        }
        b
    };

    let powered_blk: f32 = if raw_blk <= 0.0 {
        0.0
    } else if compute_live_hooks {
        let bctx = BlockCtx {
            target: CreatureRef::Player,
            props: blk_props,
            card_source: if in_arena { Some(card.uid) } else { None },
        };
        let base_i = if in_arena {
            raw_blk.round() as i32
        } else {
            (raw_blk.round() as i32) + enchant_block_additive(card)
        };
        let (after_add, mul) = modify_block_parts(state, base_i, &bctx);
        let mut unfloored = (f64::from(after_add) * (mul.num as f64)) / (mul.den.max(1) as f64);
        if !in_arena {
            if state
                .relics
                .iter()
                .any(|r| !r.is_melted && r.kind == RelicKind::PaelsLegion && r.counter <= 0)
            {
                unfloored *= 2.0;
            }
            if card.has_tag(CardTag::Minion)
                && state
                    .relics
                    .iter()
                    .any(|r| !r.is_melted && r.kind == RelicKind::VitruvianMinion)
            {
                unfloored *= 2.0;
            }
        }
        unfloored.max(0.0) as f32
    } else {
        (raw_blk + enchant_block_additive(card) as f32).max(0.0)
    };

    (powered_dmg, powered_blk)
}

fn encode_card_token_v11(
    state: &CombatState,
    vocab: &MindVocab,
    card: &Card,
    buf: &mut [f32],
    offset: usize,
    is_playable_or_selectable: bool,
    compute_live_hooks: bool,
    copies_count: i32,
) {
    let cm = vocab.card_meta(card.card_id);
    let upg = card.upgraded;
    let kw_bits = if upg { cm.upg_kw_mask } else { cm.kw_mask };
    let active_ench = active_enchantment_of(card);

    let (powered_dmg, powered_blk) =
        compute_card_damage_and_block(state, card, &cm, compute_live_hooks);

    let mut repeats = if cm.has_calc_repeat {
        raw_calculated_value(state, card, None)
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
        raw_calculated_value(state, card, None)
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
    let in_arena = card_by_uid(&state.cards, card.uid).is_some_and(|c| c.card_id == card.card_id);
    let base_cost = if costs_x {
        -1
    } else if in_arena {
        i32::from(card.base_cost())
    } else if upg {
        cm.upg_base_cost
    } else {
        cm.base_cost
    };
    let resolved_cost = if costs_x {
        -1
    } else if in_arena {
        effective_card_cost(state, card.uid)
    } else {
        base_cost
    };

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

    let target_type_int = if card.card_id == CardId::Shiv
        && sts2_core::cards::shiv_hits_all_enemies(state)
    {
        3 // AllEnemies
    } else if upg {
        cm.upg_target_type
    } else {
        cm.target_type
    };
    let target_norm = target_type_int_to_norm_v11(target_type_int);

    let kw_exhaust = sts2_core::card_effects::card_exhausts_inst(card)
        || card.devoured_added_exhaust()
        || (card.keyword_override.is_none() && (kw_bits & (1 << 0)) != 0);
    let kw_ethereal = sts2_core::card_effects::card_ethereal_inst(card)
        || card.combat_var(VarKey::EtherealThisCombat) != 0
        || (sts2_core::combat_loop::card_is_hexed(card)
            && state.player_power_amount(PowerKind::Hex) > 0)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 1)) != 0);
    let kw_innate = sts2_core::card_effects::card_innate_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 2)) != 0);
    let kw_retain = sts2_core::card_effects::card_retain_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 3)) != 0);
    let kw_unplayable = sts2_core::card_effects::card_unplayable_inst(card)
        || (card.keyword_override.is_none() && (kw_bits & (1 << 4)) != 0);
    let kw_sly = sts2_core::card_effects::card_sly_in(card.card_id, GameVersion::V0_111_0)
        || (in_arena
            && (state.player.sly_this_combat.contains(&card.uid)
                || state.player.sly_this_turn.contains(&card.uid)))
        || (kw_bits & (1 << 5)) != 0;
    let kw_eternal = (kw_bits & (1 << 6)) != 0
        || card
            .keyword_override
            .is_some_and(|ko| ko.contains(sts2_core::cards::KeywordOverride::ETERNAL))
        || card
            .enchantments
            .iter()
            .any(|e| format!("{:?}", e.0) == "TezcatarasEmber");
    let is_removable = cm.is_removable && !kw_eternal;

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
    buf[offset + 7] = if is_playable_or_selectable { 1.0 } else { 0.0 };
    buf[offset + 8] = if kw_exhaust { 1.0 } else { 0.0 };
    buf[offset + 9] = if kw_ethereal { 1.0 } else { 0.0 };
    buf[offset + 10] = if kw_innate { 1.0 } else { 0.0 };
    buf[offset + 11] = if kw_retain { 1.0 } else { 0.0 };
    let is_boss_curse_opt = matches!(
        card.card_id,
        CardId::MindRot | CardId::SlothStatus | CardId::WasteAway | CardId::Disintegration
    );
    buf[offset + 12] = if kw_unplayable && !is_boss_curse_opt { 1.0 } else { 0.0 };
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
    buf[offset + 27] = if kw_unplayable && !costs_x && resolved_cost <= 0 { -0.5 } else { cost_norm };
    buf[offset + 28] = cost_delta_norm;
    buf[offset + 29] = clamp_scalar(copies_count as f32 / 5.0, 0.0, 10.0);

    let has_star_x = if upg {
        cm.upg_has_star_cost_x
    } else {
        cm.has_star_cost_x
    };
    let star_cost = if has_star_x {
        0
    } else if in_arena {
        effective_star_cost_in_combat(state, card).max(0)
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

/// Exact port of `ObsEncoderV10.EncodePileTokens` — sorts ascending by card key so
/// draw-pile shuffle order NEVER leaks into observations, then merges duplicates when `n > slot_cap`.
fn encode_pile_tokens_v11(
    state: &CombatState,
    vocab: &MindVocab,
    pile_uids: &[CardUid],
    buf: &mut [f32],
    base_offset: usize,
    slot_cap: usize,
) {
    if pile_uids.is_empty() || slot_cap == 0 {
        return;
    }
    const MAX_COLLECT: usize = 128;
    let raw_count = pile_uids.len().min(MAX_COLLECT);
    let mut keys = [0i64; MAX_COLLECT];
    let mut uids = [CardUid::new(1).unwrap(); MAX_COLLECT];
    let mut n = 0usize;

    for &uid in pile_uids.iter().take(raw_count) {
        let Some(c) = card_by_uid(&state.cards, uid) else {
            continue;
        };
        let cm = vocab.card_meta(c.card_id);
        let cid = i64::from(cm.vocab_id);
        let upg = i64::from(u8::from(c.upgraded));
        let eid = active_enchantment_of(c).map_or(0i64, |(e, _)| i64::from(vocab.enchantment_id(e)));
        let aid = c
            .affliction
            .map_or(0i64, |a| i64::from(vocab.affliction_id(a.kind)));
        let cost = i64::from((card_resolved_cost(state, c, &cm) + 2).clamp(0, 31));
        keys[n] = (cid << 18) | (upg << 17) | (eid << 11) | (aid << 5) | cost;
        uids[n] = uid;
        n += 1;
    }

    if n == 0 {
        return;
    }

    // Insertion sort ascending
    for i in 1..n {
        let key = keys[i];
        let u = uids[i];
        let mut j = i;
        while j > 0 && keys[j - 1] > key {
            keys[j] = keys[j - 1];
            uids[j] = uids[j - 1];
            j -= 1;
        }
        keys[j] = key;
        uids[j] = u;
    }

    if n <= slot_cap {
        for k in 0..n {
            if let Some(card) = card_by_uid(&state.cards, uids[k]) {
                encode_card_token_v11(
                    state,
                    vocab,
                    card,
                    buf,
                    base_offset + k * CARD_STRIDE_V11,
                    false,
                    false,
                    1,
                );
            }
        }
        return;
    }

    let mut merged_uids = [CardUid::new(1).unwrap(); MAX_COLLECT];
    let mut merged_copies = [0i32; MAX_COLLECT];
    let mut m = 0usize;
    for i in 0..n {
        if m > 0 && keys[i] == keys[i - 1] {
            merged_copies[m - 1] += 1;
        } else {
            merged_uids[m] = uids[i];
            merged_copies[m] = 1;
            m += 1;
        }
    }

    if m <= slot_cap {
        for k in 0..m {
            if let Some(card) = card_by_uid(&state.cards, merged_uids[k]) {
                encode_card_token_v11(
                    state,
                    vocab,
                    card,
                    buf,
                    base_offset + k * CARD_STRIDE_V11,
                    false,
                    false,
                    merged_copies[k],
                );
            }
        }
    } else {
        for k in 0..slot_cap {
            let src = (k * m) / slot_cap;
            if let Some(card) = card_by_uid(&state.cards, merged_uids[src]) {
                encode_card_token_v11(
                    state,
                    vocab,
                    card,
                    buf,
                    base_offset + k * CARD_STRIDE_V11,
                    false,
                    false,
                    merged_copies[src],
                );
            }
        }
    }
}

fn power_display_amount(state: &CombatState, kind: PowerKind, amount: i32, counter: i32) -> i32 {
    match kind {
        PowerKind::Automation => 10 - counter.rem_euclid(10),
        PowerKind::Panache => 5 - counter.rem_euclid(5),
        PowerKind::Slow => counter.saturating_mul(10),
        PowerKind::Orbit => 4 - counter.rem_euclid(4),
        PowerKind::WitheringPresence => {
            let cyc = amount.max(1);
            cyc - counter.rem_euclid(cyc)
        }
        PowerKind::HardenedShell | PowerKind::Feral => (amount - counter).max(0),
        PowerKind::Impaled | PowerKind::Monologue => counter,
        PowerKind::Sloth | PowerKind::Tender => {
            let played: u32 = state.player.cards_played_this_turn.iter().sum();
            i32::try_from(played).unwrap_or(0)
        }
        PowerKind::PaleBlueDot => {
            let attacks = state.player.cards_played_this_turn[CardType::Attack.index()];
            i32::try_from(5_u32.saturating_sub(attacks)).unwrap_or(0)
        }
        _ => amount,
    }
}

fn encode_power_tokens_v11(
    state: &CombatState,
    vocab: &MindVocab,
    power_uids: &[PowerUid],
    buf: &mut [f32],
    base_offset: usize,
    slot_cap: usize,
) {
    let mut written = 0usize;
    for puid in power_uids {
        if written >= slot_cap {
            break;
        }
        let Some(p) = state.powers.get_by_id(puid.0) else {
            continue;
        };
        let pm = vocab.power_meta(p.kind);
        let disp = power_display_amount(state, p.kind, p.amount, p.counter);
        let is_debuff = if p.amount > 0 {
            pm.debuff_pos
        } else if p.amount < 0 {
            pm.debuff_neg
        } else {
            pm.debuff_zero
        };
        let slot = base_offset + written * POWER_STRIDE;
        buf[slot + 0] = pm.vocab_id as f32;
        buf[slot + 1] = clamp_scalar(p.amount as f32 / 10.0, -10.0, 10.0);
        buf[slot + 2] = clamp_scalar(disp as f32 / 10.0, -10.0, 10.0);
        buf[slot + 3] = if is_debuff { 1.0 } else { 0.0 };
        buf[slot + 4] = if p.amount < 0 {
            pm.stack_type_norm_neg
        } else {
            pm.stack_type_norm
        };
        written += 1;
    }
}

fn relic_token_scalars(state: &CombatState, ctx: &RunContextView<'_>, vocab: &MindVocab, r: &Relic) -> (i32, bool, bool, bool) {
    // Returns (display_amount, is_active, is_disabled, is_used_up)
    let armed = sts2_core::relic_effects::relic_armed(state, r);
    let mut is_active = armed.unwrap_or(false);
    let mut is_disabled = false;
    let mut is_used_up = false;

    let display_amount = match r.kind {
        RelicKind::PenNib => {
            let c = r.counter.rem_euclid(10);
            if c == 9 {
                is_active = true;
            }
            c
        }
        RelicKind::LizardTail => {
            if r.counter != 0 {
                is_used_up = true;
                is_disabled = true;
            }
            0
        }
        RelicKind::WingedBoots => {
            let used = r.counter.max(0);
            if used >= 3 {
                is_used_up = true;
            }
            (3 - used).max(0)
        }
        RelicKind::CentennialPuzzle | RelicKind::Akabeko | RelicKind::Lantern | RelicKind::Anchor | RelicKind::BagOfMarbles | RelicKind::BagOfPreparation | RelicKind::BloodVial | RelicKind::BronzeScales | RelicKind::Vajra | RelicKind::OddlySmoothStone | RelicKind::DataDisk | RelicKind::RedMask => {
            0
        }
        RelicKind::RedSkull => {
            let low = (state.player.current_hp * 2) <= state.player.max_hp;
            is_active = low;
            0
        }
        RelicKind::PaelsFlesh => {
            let turn = i32::from(state.turn_number()).max(1);
            if turn >= 3 {
                is_active = true;
            }
            turn
        }
        RelicKind::Nunchaku => {
            let c = r.counter.rem_euclid(10);
            if c == 9 {
                is_active = true;
            }
            c
        }
        RelicKind::Kusarigama => {
            let c = r.counter.rem_euclid(3);
            if c == 2 {
                is_active = true;
            }
            c
        }
        RelicKind::Pendulum => {
            let c = r.counter.rem_euclid(3);
            if c == 2 {
                is_active = true;
            }
            c
        }
        RelicKind::FishingRod => r.counter.rem_euclid(3),
        RelicKind::ToyBox => {
            let seen = r.counter.max(0);
            if seen >= 15 {
                is_used_up = true;
                is_disabled = true;
                0
            } else {
                seen % 3
            }
        }
        RelicKind::LavaRock => {
            if r.counter != 0 {
                is_disabled = true;
            }
            0
        }
        RelicKind::SilkenTress => {
            if r.counter != 0 {
                is_used_up = true;
                is_disabled = true;
            }
            0
        }
        RelicKind::SilverCrucible => {
            let raw = r.counter.max(0);
            let used = raw & 0xFF;
            let treasure_entered = (raw >> 8) > 0 || ctx.treasure_rooms_entered > 0;
            if used >= 3 && treasure_entered {
                is_used_up = true;
                is_disabled = true;
            }
            (3 - used).max(0)
        }
        RelicKind::HappyFlower | RelicKind::Kunai | RelicKind::Shuriken | RelicKind::OrnamentalFan | RelicKind::LetterOpener => {
            let c = r.counter.rem_euclid(3);
            if c == 2 {
                is_active = true;
            }
            c
        }
        RelicKind::JossPaper => {
            let c = r.counter.rem_euclid(5);
            if c == 4 {
                is_active = true;
            }
            c
        }
        RelicKind::TuningFork => {
            let c = r.counter.rem_euclid(10);
            if c == 9 {
                is_active = true;
            }
            c
        }
        RelicKind::PaelsLegion => {
            let cd = r.counter.max(0);
            if cd == 0 {
                is_active = true;
                -1
            } else {
                cd
            }
        }
        RelicKind::MeatOnTheBone => {
            is_active = (state.player.current_hp * 2) <= state.player.max_hp;
            0
        }
        RelicKind::RippleBasin
        | RelicKind::ArtOfWar
        | RelicKind::PaelsEye
        | RelicKind::UnsettlingLamp
        | RelicKind::ThrowingAxe
        | RelicKind::Vambrace
        | RelicKind::BurningSticks => {
            if r.counter == 0 {
                is_active = true;
            }
            0
        }
        RelicKind::StoneCalendar => {
            let turn = i32::from(state.turn_number()).max(1);
            if turn == 7 {
                is_active = true;
            }
            if turn < 7 { turn } else { -1 }
        }
        RelicKind::BeatingRemnant
        | RelicKind::Permafrost
        | RelicKind::RainbowRing
        | RelicKind::GoldenCompass
        | RelicKind::RuinedHelmet
        | RelicKind::Toolbox => 0,
        RelicKind::PaelsTooth => {
            let n = i32::try_from(ctx.paels_tooth_stored).unwrap_or(0);
            if n == 0 {
                is_disabled = true;
            }
            n
        }
        RelicKind::BeltBuckle => {
            if r.counter != 0 {
                is_active = true;
            }
            0
        }
        RelicKind::Pocketwatch => {
            let c = r.counter & 0xFF;
            if c <= 3 {
                is_active = true;
            }
            c
        }
        RelicKind::GalacticDust
        | RelicKind::Metronome
        | RelicKind::HelicalDart
        | RelicKind::LastingCandy
        | RelicKind::Girya => r.counter.max(0),
        RelicKind::PumpkinCandle => {
            if r.counter <= 0 {
                is_disabled = true;
            }
            r.counter.max(0)
        }
        _ => {
            if r.counter > 0 {
                r.counter
            } else {
                vocab.relic_default_display_amount(r.kind)
            }
        }
    };
    (display_amount, is_active, is_disabled, is_used_up)
}

fn encode_relic_tokens_v11(
    state: &CombatState,
    ctx: &RunContextView<'_>,
    vocab: &MindVocab,
    buf: &mut [f32],
    base_offset: usize,
    slot_cap: usize,
) {
    let mut written = 0usize;
    if let Some(run_relics) = ctx.run_relics {
        let combat_relics: SmallVec<[&Relic; 32]> = state.relics.iter().collect();
        let mut used = [false; 64];
        for &rid in run_relics {
            if written >= slot_cap {
                break;
            }
            let slot = base_offset + written * RELIC_STRIDE;
            if let Some(kind) = rid.to_relic_kind() {
                if let Some((idx, r)) = combat_relics
                    .iter()
                    .enumerate()
                    .find(|(idx, r)| *idx < 64 && !used[*idx] && r.kind == kind)
                {
                    used[idx] = true;
                    if r.is_melted {
                        continue;
                    }
                    let (disp, is_active, is_disabled, is_used_up) =
                        relic_token_scalars(state, ctx, vocab, r);
                    buf[slot + 0] = vocab.relic_kind_id(r.kind) as f32;
                    buf[slot + 1] = clamp_scalar(disp as f32 / 10.0, -5.0, 10.0);
                    buf[slot + 2] = if is_active { 1.0 } else { 0.0 };
                    buf[slot + 3] = if is_disabled { 1.0 } else { 0.0 };
                    buf[slot + 4] = if is_used_up { 1.0 } else { 0.0 };
                    written += 1;
                    continue;
                }
            }
            buf[slot + 0] = vocab.relic_id(rid) as f32;
            written += 1;
        }
        return;
    }
    for r in state.relics.iter() {
        if r.is_melted {
            continue;
        }
        if written >= slot_cap {
            break;
        }
        let (disp, is_active, is_disabled, is_used_up) = relic_token_scalars(state, ctx, vocab, r);
        let slot = base_offset + written * RELIC_STRIDE;
        buf[slot + 0] = vocab.relic_kind_id(r.kind) as f32;
        buf[slot + 1] = clamp_scalar(disp as f32 / 10.0, -5.0, 10.0);
        buf[slot + 2] = if is_active { 1.0 } else { 0.0 };
        buf[slot + 3] = if is_disabled { 1.0 } else { 0.0 };
        buf[slot + 4] = if is_used_up { 1.0 } else { 0.0 };
        written += 1;
    }
}

/// Exact `StatusIntent.CardCount` lookup matching `decompiled_sts2` monster moves.
fn status_intent_card_count(
    species: Option<MonsterKind>,
    move_id: Option<&str>,
    ascension: u8,
) -> i32 {
    let deadly = ascension >= 9; // AscensionLevel.DeadlyEnemies == 9
    match species {
        Some(MonsterKind::SlimedBerserker) => 10,
        Some(MonsterKind::TheInsatiable) => 6,
        Some(MonsterKind::HauntedShip) => 5,
        Some(MonsterKind::MechaKnight) => 4,
        Some(MonsterKind::TestSubject) => {
            if deadly {
                5
            } else {
                3
            }
        }
        Some(
            MonsterKind::Chomper
            | MonsterKind::EyeWithTeeth
            | MonsterKind::PhrogParasite
            | MonsterKind::Vantom,
        ) => 3,
        Some(MonsterKind::LeafSlimeM | MonsterKind::Myte | MonsterKind::Noisebot) => 2,
        Some(MonsterKind::SoulFysh) => match move_id {
            Some(m) if m.starts_with("GAZE") => 1,
            _ => 2,
        },
        Some(MonsterKind::Aeonglass) => {
            if deadly {
                2
            } else {
                1
            }
        }
        _ => 1,
    }
}

fn map_intent_type_ordinal(intent: Intent) -> usize {
    // C# IntentType enum (IntentType.cs):
    // 0=Attack, 1=Buff, 2=Debuff, 3=DebuffStrong, 4=Defend, 5=Escape,
    // 6=Heal, 7=Hidden, 8=Summon, 9=Sleep, 10=Stun, 11=StatusCard,
    // 12=CardDebuff, 13=DeathBlow, 14=Unknown
    match intent {
        Intent::Attack { .. } | Intent::MultiAttack { .. } => 0,
        Intent::Buff { .. } => 1,
        Intent::Debuff { .. } => 2,
        Intent::DebuffStrong => 3,
        Intent::Defend { .. } => 4,
        Intent::Escape => 5,
        Intent::Heal => 6,
        Intent::Summon => 8,
        Intent::Sleep => 9,
        Intent::Stun => 10,
        Intent::StatusCard => 11,
        Intent::DeathBlow { .. } => 13,
        Intent::Unknown | _ => 14,
    }
}

fn merged_player_powers(state: &CombatState) -> SmallVec<[PowerUid; 16]> {
    let mut out: SmallVec<[PowerUid; 16]> = SmallVec::new();
    if let Some(p_uid) = state.player.creature_uid {
        if let Some(pc) = creature_by_id(&state.creatures, p_uid.0) {
            for &uid in &pc.powers {
                out.push(uid);
            }
        }
    }
    for &uid in &state.player.powers {
        if !out.iter().any(|u| u.0 == uid.0) {
            out.push(uid);
        }
    }
    // Sort chronologically by PowerUid so merged `pc.powers` + `state.player.powers`
    // preserve exact C# `Creature._powers` insertion order (`sts2-core/src/lib.rs:10765`).
    out.sort_unstable_by_key(|u| u.0);
    out
}

fn compacted_enemies_view(state: &CombatState) -> SmallVec<[(usize, CreatureUid); 8]> {
    let mut out: SmallVec<[(usize, CreatureUid); 8]> = SmallVec::new();
    for (stable_idx, &uid) in state.enemy_uids.iter().enumerate() {
        if !state.is_removed_corpse(uid) {
            out.push((stable_idx, uid));
        }
    }
    out
}

/// Encode BOTH the 4,182-float Combat v11 observation and the 116-bool ActionMask in one pass.
pub fn encode_combat_v11_and_mask(
    state: &CombatState,
    ctx: &RunContextView<'_>,
    vocab: &MindVocab,
    normal_potion_guard: bool,
    out_obs: &mut [f32; OBS_DIM_V11],
    out_mask: &mut [bool; ACTION_DIM],
) -> Result<(), String> {
    assert_v0111(state)?;
    out_obs.fill(0.0);
    out_mask.fill(false);

    let is_choice_mode = state.pending_choice.is_some();
    let legal = if is_choice_mode || state.is_over {
        SmallVec::new()
    } else {
        core_legal_actions(state)
    };

    let compacted = compacted_enemies_view(state);
    let mut stable_to_compacted = [None; 32];
    for (comp_idx, &(stable_idx, _)) in compacted.iter().enumerate() {
        if stable_idx < stable_to_compacted.len() {
            stable_to_compacted[stable_idx] = Some(comp_idx);
        }
    }

    let any_enemy_alive = state.enemy_uids.is_empty()
        || state.enemy_uids.iter().any(|&uid| {
            creature_by_id(&state.creatures, uid.0).is_some_and(|c| c.current_hp > 0)
        });

    // Build PlayCard & DrinkPotion legality bitmaps from `core_legal_actions`
    let mut hand_playable = [false; MAX_HAND_SLOTS];
    if !is_choice_mode && !state.is_over {
        for act in &legal {
            if let Action::PlayCard { hand_index, target } = *act {
                let h = usize::from(hand_index);
                if h < MAX_HAND_SLOTS {
                    hand_playable[h] = true;
                    if !is_duplicate_hand_card(state, vocab, h) {
                        let base = HAND_ACTION_OFFSET + h * TARGETS_PER_SLOT;
                        match target {
                            None => out_mask[base] = true,
                            Some(st) => {
                                if let Some(Some(e)) = stable_to_compacted.get(usize::from(st)) {
                                    if *e < MAX_ACTION_ENEMY_TARGETS {
                                        out_mask[base + 1 + *e] = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // C# `ObsEncoderV10` uses `card.CanPlay()` for the obs bit even when 0 enemies are alive
        // (reviving corpse), while `out_mask` stays false (no enemy targets).
        if !any_enemy_alive {
            for (h, &cuid) in state.player.hand.iter().take(MAX_HAND_SLOTS).enumerate() {
                if hand_playable[h] {
                    continue;
                }
                if let Some(card) = card_by_uid(&state.cards, cuid) {
                    let clash_ok = card.card_id != CardId::Clash
                        || state.player.hand.iter().all(|&u| {
                            card_by_uid(&state.cards, u)
                                .is_some_and(|c| c.card_type == CardType::Attack)
                        });
                    if clash_ok
                        && card.target_type == sts2_core::cards::TargetType::Enemy
                        && !sts2_core::card_effects::card_unplayable_inst(card)
                        && state.player.energy >= effective_card_cost(state, card.uid)
                        && effective_star_cost_in_combat(state, card) <= i32::from(state.player.stars)
                    {
                        hand_playable[h] = true;
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 1. Global, Run & Choice Context [0..41]
    // -------------------------------------------------------------------------
    let act_index_1based = state.act_index.max(1);
    let total_floor = ctx
        .csharp_total_floor
        .unwrap_or_else(|| i32::from(state.total_floor) + i32::from(act_index_1based));
    let is_monster_room = !state.is_elite && !state.is_boss;
    let is_elite_room = state.is_elite && !state.is_boss;
    let is_boss_room = state.is_boss;

    let max_potions = if state.player.potion_slots > 0 {
        i32::from(state.player.potion_slots)
    } else if let Some(mp) = ctx.max_potion_slots {
        mp
    } else if state.ascension >= 4 {
        2
    } else {
        3
    };

    let cur_hp = state.player.current_hp.max(0);
    let max_hp = state.player.max_hp.max(1);
    let max_energy = effective_max_energy(state);
    let turn_num = state.turn_number();
    let stars = i32::from(state.player.stars).max(0);
    let deck_size = ctx.deck_size.unwrap_or_else(|| {
        if !state.master_deck.is_empty() {
            state.master_deck.len()
        } else {
            state.player.hand.len()
                + state.player.draw.len()
                + state.player.discard.len()
                + state.player.exhaust.len()
                + state.player.play.len()
        }
    });

    let cards_played_turn: u32 = state.player.cards_played_this_turn.iter().sum();
    let attacks_played_turn: u32 =
        state.player.cards_played_this_turn[CardType::Attack.index()];

    out_obs[0] = vocab.encounter_id(ctx.encounter_entry) as f32;
    out_obs[1] = vocab.encounter_id(ctx.boss1_entry) as f32;
    out_obs[2] = vocab.encounter_id(ctx.boss2_entry) as f32;
    out_obs[3] = clamp_scalar(state.ascension as f32 / 10.0, 0.0, 1.0);
    out_obs[4] = clamp_scalar(act_index_1based as f32 / 3.0, 0.0, 2.0);
    out_obs[5] = clamp_scalar(total_floor as f32 / 50.0, 0.0, 2.0);
    out_obs[6] = if is_monster_room { 1.0 } else { 0.0 };
    out_obs[7] = if is_elite_room { 1.0 } else { 0.0 };
    out_obs[8] = if is_boss_room { 1.0 } else { 0.0 };
    out_obs[9] = if ctx.is_first_of_double_boss { 1.0 } else { 0.0 };
    out_obs[10] = clamp_scalar(max_potions as f32 / 5.0, 0.0, 2.0);
    out_obs[11] = if is_choice_mode { 1.0 } else { 0.0 };
    out_obs[12] = clamp_scalar(cur_hp as f32 / max_hp as f32, 0.0, 2.0);
    out_obs[13] = clamp_scalar(cur_hp as f32 / 100.0, 0.0, 10.0);
    out_obs[14] = clamp_scalar(max_hp as f32 / 100.0, 0.0, 10.0);
    out_obs[15] = clamp_scalar(state.player.block.max(0) as f32 / 50.0, 0.0, 10.0);
    out_obs[16] = clamp_scalar(state.player.energy.max(0) as f32 / 5.0, 0.0, 10.0);
    let eff_max_energy = if turn_num >= 3 && state.relics.owns(RelicKind::PaelsFlesh) {
        max_energy + 1
    } else {
        max_energy
    };
    out_obs[17] = clamp_scalar(eff_max_energy as f32 / 5.0, 0.0, 10.0);
    out_obs[18] = clamp_scalar(turn_num as f32 / 20.0, 0.0, 10.0);
    out_obs[19] = clamp_scalar(stars as f32 / 5.0, 0.0, 10.0);
    out_obs[20] = clamp_scalar(state.gold as f32 / 500.0, 0.0, 10.0);
    out_obs[21] = clamp_scalar(deck_size as f32 / 40.0, 0.0, 5.0);
    // [22..23] incoming damage filled after Enemy scan
    let is_boss_curse_choice = state
        .pending_choice
        .as_ref()
        .is_some_and(|pc| pc.kind == ChoiceKind::MonsterCurseSelect);
    out_obs[24] = if is_boss_curse_choice { 0.0 } else { clamp_scalar(cards_played_turn as f32 / 10.0, 0.0, 10.0) };
    out_obs[25] = if is_boss_curse_choice { 0.0 } else { clamp_scalar(attacks_played_turn as f32 / 10.0, 0.0, 10.0) };
    out_obs[26] = clamp_scalar(state.player.hand.len() as f32 / 10.0, 0.0, 2.0);
    out_obs[27] = clamp_scalar(state.player.draw.len() as f32 / 30.0, 0.0, 5.0);
    out_obs[28] = clamp_scalar(state.player.discard.len() as f32 / 30.0, 0.0, 5.0);
    out_obs[29] = clamp_scalar(state.player.exhaust.len() as f32 / 30.0, 0.0, 5.0);

    // -------------------------------------------------------------------------
    // 2. Hand, Choice & Pile Card Tokens
    // -------------------------------------------------------------------------
    let hand_cnt = state.player.hand.len().min(MAX_HAND_SLOTS);
    for i in 0..hand_cnt {
        let uid = state.player.hand[i];
        if let Some(card) = card_by_uid(&state.cards, uid) {
            encode_card_token_v11(
                state,
                vocab,
                card,
                out_obs,
                HAND_OFFSET_V11 + i * CARD_STRIDE_V11,
                !is_choice_mode && hand_playable[i],
                true,
                1,
            );
        }
    }

    if let Some(pc) = state.pending_choice.as_ref() {
        let (src_norm, purpose_offset) = choice_context_norms(pc);
        out_obs[30] = clamp_scalar(src_norm, 0.0, 1.0);
        out_obs[purpose_offset] = 1.0;

        let sel_cnt = pc.picked.len() as i32;
        let can_finish = choice_can_finish_now(pc);
        let min_rem = if can_finish {
            0
        } else {
            (i32::from(pc.min_select) - sel_cnt).max(0)
        };
        let max_rem = (i32::from(pc.max_select) - sel_cnt).max(0);
        out_obs[39] = clamp_scalar(min_rem as f32 / 5.0, 0.0, 5.0);
        out_obs[40] = clamp_scalar(max_rem as f32 / 10.0, 0.0, 5.0);
        out_obs[41] = if can_finish { 1.0 } else { 0.0 };

        let mut slot_idxs = [None; MAX_CHOICE_SLOTS];
        let mut slot_cards = [None; MAX_CHOICE_SLOTS];
        let count = populate_choice_slots(state, pc, vocab, &mut slot_idxs, &mut slot_cards);
        for i in 0..count {
            if let Some(ref cand) = slot_cards[i] {
                encode_card_token_v11(
                    state,
                    vocab,
                    cand,
                    out_obs,
                    CHOICE_OFFSET_V11 + i * CARD_STRIDE_V11,
                    true,
                    true,
                    1,
                );
                if !state.is_over {
                    out_mask[CHOICE_ACTION_OFFSET + i] = true;
                }
            }
        }
        if !state.is_over && (can_finish || count == 0) {
            out_mask[CHOICE_CONFIRM_ACTION_ID] = true;
        }
    }

    encode_pile_tokens_v11(
        state,
        vocab,
        &state.player.draw,
        out_obs,
        DRAW_OFFSET_V11,
        MAX_DRAW_SLOTS,
    );
    encode_pile_tokens_v11(
        state,
        vocab,
        &state.player.discard,
        out_obs,
        DISCARD_OFFSET_V11,
        MAX_DISCARD_SLOTS,
    );
    encode_pile_tokens_v11(
        state,
        vocab,
        &state.player.exhaust,
        out_obs,
        EXHAUST_OFFSET_V11,
        MAX_EXHAUST_SLOTS,
    );

    // -------------------------------------------------------------------------
    // 3. Player Powers [3374..3453] & Relics [3454..3593]
    // -------------------------------------------------------------------------
    let p_powers = merged_player_powers(state);
    encode_power_tokens_v11(
        state,
        vocab,
        &p_powers,
        out_obs,
        PLAYER_POWERS_OFFSET_V11,
        MAX_PLAYER_POWER_SLOTS,
    );
    encode_relic_tokens_v11(state, ctx, vocab, out_obs, RELICS_OFFSET_V11, MAX_RELIC_SLOTS);

    // -------------------------------------------------------------------------
    // 4. Potions [3594..3618] & Potion Action Mask [60..89]
    // -------------------------------------------------------------------------
    let guard_potions = is_normal_potion_guarded(state, normal_potion_guard);
    let cap_slots = (max_potions.max(0) as usize).min(MAX_POTION_SLOTS);
    for i in 0..cap_slots {
        out_obs[POTIONS_OFFSET_V11 + i * POTION_STRIDE] = 1.0;
    }

    let use_slot_indices =
        state.player.potion_slot_indices.len() == state.player.potions.len();
    for (vis_idx, &pk) in state.player.potions.iter().enumerate() {
        let phys_slot = if use_slot_indices {
            usize::from(state.player.potion_slot_indices[vis_idx])
        } else {
            vis_idx
        };
        if phys_slot >= MAX_POTION_SLOTS {
            continue;
        }
        let p_base = POTIONS_OFFSET_V11 + phys_slot * POTION_STRIDE;
        out_obs[p_base + 0] = 1.0;

        let pm = vocab.potion_meta(pk);
        let mut usable = false;
        if !is_choice_mode && !guard_potions && !state.is_over && pm.manual_usable {
            for act in &legal {
                if let Action::DrinkPotion {
                    potion_slot,
                    target,
                } = *act
                {
                    if usize::from(potion_slot) == vis_idx {
                        usable = true;
                        let m_base = POTION_ACTION_OFFSET + phys_slot * TARGETS_PER_SLOT;
                        match target {
                            None => out_mask[m_base] = true,
                            Some(st) => {
                                if let Some(Some(e)) = stable_to_compacted.get(usize::from(st)) {
                                    if *e < MAX_ACTION_ENEMY_TARGETS {
                                        out_mask[m_base + 1 + *e] = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !usable && !any_enemy_alive && (pm.target_norm - 0.5).abs() < 0.01 {
                usable = true;
            }
        }

        out_obs[p_base + 1] = 1.0;
        out_obs[p_base + 2] = pm.vocab_id as f32;
        out_obs[p_base + 3] = if usable { 1.0 } else { 0.0 };
        out_obs[p_base + 4] = pm.target_norm;
    }

    if !is_choice_mode && !state.is_over {
        out_mask[END_TURN_ACTION_ID] = true;
    }

    // -------------------------------------------------------------------------
    // 5. Enemies [3619..4080] (Compacted active enemies, matching C# cs.Enemies)
    // -------------------------------------------------------------------------
    let mut total_incoming_dmg: i32 = 0;

    for (e, &(stable_idx, uid)) in compacted.iter().enumerate() {
        let Some(enemy) = creature_by_id(&state.creatures, uid.0) else {
            continue;
        };
        let is_alive = enemy.current_hp > 0;
        let is_reviving = !is_alive && !state.should_remove_from_combat_on_death(uid);
        if !is_alive && !is_reviving {
            continue;
        }

        let e_base = ENEMIES_OFFSET_V11 + e * ENEMY_STRIDE;
        let write_slot = e < MAX_ENEMY_SLOTS;

        let move_id = enemy.ai.as_ref().map(|ai| ai.current_state_id());
        let mut intents_buf: SmallVec<[Intent; 4]> = SmallVec::new();
        let has_adaptable = !is_alive
            && is_reviving
            && enemy.powers.iter().any(|puid| {
                state
                    .powers
                    .get_by_id(puid.0)
                    .is_some_and(|p| p.kind == PowerKind::Adaptable)
            });
        if has_adaptable {
            intents_buf.push(Intent::Heal);
            intents_buf.push(Intent::Buff {
                kind: PowerKind::Strength,
                amount: 0,
            });
        } else if let Some(ai) = enemy.ai.as_ref() {
            if let Some(mv) = ai.current_move_opt() {
                if mv.intents.first().copied() == enemy.intent {
                    intents_buf.extend_from_slice(&mv.intents);
                } else if let Some(head) = enemy.intent {
                    intents_buf.push(head);
                }
            } else if let Some(head) = enemy.intent {
                intents_buf.push(head);
            }
        } else if let Some(head) = enemy.intent {
            intents_buf.push(head);
        }

        let mut enemy_single_dmg: i32 = 0;
        let mut enemy_max_hits: i32 = 0;
        let mut enemy_total_incoming: i32 = 0;
        let mut status_card_count: i32 = 0;

        let mut suppress_card_debuff_intent =
            enemy.species == Some(sts2_core::MonsterKind::VineShambler);
        if write_slot {
            let cur_mv_id = enemy
                .ai
                .as_ref()
                .and_then(|ai| ai.current_move_opt())
                .map(|m| m.id)
                .unwrap_or("");
            match enemy.species {
                Some(sts2_core::MonsterKind::ThievingHopper) if cur_mv_id == "THIEVERY_MOVE" => {
                    out_obs[e_base + 18] = 1.0;
                }
                Some(sts2_core::MonsterKind::VineShambler) if cur_mv_id == "GRASPING_VINES" => {
                    out_obs[e_base + 18] = 1.0;
                }
                Some(sts2_core::MonsterKind::LivingFog) if cur_mv_id.contains("ADVANCED_GAS") => {
                    out_obs[e_base + 18] = 1.0;
                }
                Some(sts2_core::MonsterKind::Queen) if cur_mv_id.contains("PUPPET_STRINGS") => {
                    out_obs[e_base + 18] = 1.0;
                    suppress_card_debuff_intent = true;
                }
                _ => {}
            }
        }
        for &cand in &intents_buf {
            let it_idx = map_intent_type_ordinal(cand);
            if write_slot && it_idx < INTENT_TYPE_DIM {
                if !(suppress_card_debuff_intent && it_idx == 2) {
                    out_obs[e_base + 6 + it_idx] = 1.0;
                }
            }
            match cand {
                Intent::Attack { damage } | Intent::DeathBlow { damage } => {
                    let dmg = preview_damage_to_player(
                        state,
                        CreatureRef::Enemy(uid),
                        damage,
                        ValueProps::MOVE,
                        None,
                    )
                    .max(0);
                    enemy_total_incoming += dmg;
                    enemy_single_dmg += dmg;
                    enemy_max_hits = enemy_max_hits.max(1);
                }
                Intent::MultiAttack { damage, hits } => {
                    let dmg = preview_damage_to_player(
                        state,
                        CreatureRef::Enemy(uid),
                        damage,
                        ValueProps::MOVE,
                        None,
                    )
                    .max(0);
                    let h = i32::from(hits).max(1);
                    enemy_total_incoming += (dmg * h).max(0);
                    enemy_single_dmg += dmg;
                    enemy_max_hits = enemy_max_hits.max(h);
                }
                Intent::StatusCard => {
                    status_card_count +=
                        status_intent_card_count(enemy.species, move_id, state.ascension).max(1);
                }
                _ => {}
            }
        }

        if is_alive {
            total_incoming_dmg += enemy_total_incoming;
        }
        if !write_slot {
            continue;
        }

        let (scored_cur_hp, scored_max_hp) = if enemy.is_beaten_sentinel() {
            (enemy.current_hp, enemy.max_hp)
        } else {
            (enemy.current_hp.max(0), enemy.max_hp.max(1))
        };
        let e_max_hp = scored_max_hp.max(1) as f32;
        let monster_vid = enemy
            .species
            .map_or(0, |mk| vocab.monster_id(mk, stable_idx));

        let is_minion = enemy.powers.iter().any(|puid| {
            state
                .powers
                .get_by_id(puid.0)
                .is_some_and(|p| vocab.power_meta(p.kind).is_secondary_enemy)
        });

        out_obs[e_base + 0] = 1.0;
        out_obs[e_base + 1] = monster_vid as f32;
        out_obs[e_base + 2] = clamp_scalar(scored_cur_hp as f32 / e_max_hp, 0.0, 2.0);
        out_obs[e_base + 3] = clamp_scalar(scored_cur_hp as f32 / 100.0, 0.0, 10.0);
        out_obs[e_base + 4] = clamp_scalar(e_max_hp / 100.0, 0.0, 10.0);
        out_obs[e_base + 5] = clamp_scalar(enemy.block.max(0) as f32 / 50.0, 0.0, 10.0);
        out_obs[e_base + 21] = clamp_scalar(enemy_single_dmg as f32 / 30.0, 0.0, 10.0);
        out_obs[e_base + 22] = clamp_scalar(enemy_max_hits as f32 / 5.0, 0.0, 10.0);
        out_obs[e_base + 23] = clamp_scalar(enemy_total_incoming as f32 / 30.0, 0.0, 10.0);
        out_obs[e_base + 24] = clamp_scalar(status_card_count as f32 / 5.0, 0.0, 10.0);
        out_obs[e_base + 25] = if is_minion { 1.0 } else { 0.0 };
        out_obs[e_base + 26] = if is_reviving { 1.0 } else { 0.0 };

        encode_power_tokens_v11(
            state,
            vocab,
            &enemy.powers,
            out_obs,
            e_base + ENEMY_BASE_DIM,
            MAX_ENEMY_POWER_SLOTS,
        );
    }

    let unblocked_incoming = (total_incoming_dmg - state.player.block.max(0)).max(0);
    out_obs[22] = clamp_scalar(total_incoming_dmg as f32 / 50.0, 0.0, 10.0);
    out_obs[23] = clamp_scalar(unblocked_incoming as f32 / 50.0, 0.0, 10.0);

    // -------------------------------------------------------------------------
    // 6. Combat v11 5-Character & Boss Tail [4081..4181]
    // -------------------------------------------------------------------------
    out_obs[CHARACTER_ID_OFFSET_V11] = vocab.character_id(state.player.character) as f32;

    // Defect OrbQueue [4082..4123]
    if state.player.orbs.capacity > 0 || state.player.orbs.sized {
        let focus = focus_bonus(state);
        let l_bonus = lightning_orb_bonus(state);
        let non_empty: SmallVec<[Orb; 10]> = state
            .player
            .orbs
            .slots
            .iter()
            .copied()
            .filter(|o| !o.is_empty())
            .collect();
        out_obs[ORB_SECTION_OFFSET_V11 + 0] =
            clamp_scalar(state.player.orbs.capacity as f32 / 10.0, 0.0, 2.0);
        out_obs[ORB_SECTION_OFFSET_V11 + 1] =
            clamp_scalar(non_empty.len() as f32 / 10.0, 0.0, 2.0);

        for (i, &orb) in non_empty.iter().take(MAX_ORB_SLOTS).enumerate() {
            let (passive, evoke) = match orb {
                Orb::Empty => continue,
                Orb::Lightning => (
                    focus_scaled(3, focus) + l_bonus,
                    focus_scaled(8, focus) + l_bonus,
                ),
                Orb::Frost => (focus_scaled(2, focus), focus_scaled(5, focus)),
                Orb::Dark { stored } => (
                    focus_scaled(6, focus),
                    stored.saturating_add(DARK_ORB_BASE_EVOKE),
                ),
                Orb::Plasma => (1, 2),
                Orb::Glass { current_passive } => {
                    let p = focus_scaled(current_passive, focus);
                    (p, p * 2)
                }
            };
            let o_base = ORB_SECTION_OFFSET_V11 + 2 + i * ORB_STRIDE;
            out_obs[o_base + 0] = 1.0;
            out_obs[o_base + 1] = vocab.orb_id(orb) as f32;
            out_obs[o_base + 2] = clamp_scalar(passive as f32 / 20.0, -5.0, 20.0);
            out_obs[o_base + 3] = clamp_scalar(evoke as f32 / 20.0, -5.0, 20.0);
        }
    }

    // Necrobinder Pets / Osty [4124..4149]
    let mut pet_creatures: SmallVec<[&Creature; 4]> = SmallVec::new();
    if let Some(pet_uid) = state.player.pet_uid {
        if let Some(c) = creature_by_id(&state.creatures, pet_uid.0) {
            pet_creatures.push(c);
        }
    }
    for r in state.relics.iter() {
        if !r.is_melted && matches!(r.kind, RelicKind::Byrdpip | RelicKind::PaelsLegion) {
            // Cosmetic/companion pet count alignment
            if let Some(dummy) = pet_creatures.first().copied() {
                let _ = dummy;
            }
        }
    }
    let extra_pet_relics = state
        .relics
        .iter()
        .filter(|r| !r.is_melted && matches!(r.kind, RelicKind::Byrdpip | RelicKind::PaelsLegion))
        .count();
    let total_pets = pet_creatures.len() + extra_pet_relics;
    if total_pets > 0 {
        out_obs[OSTY_SECTION_OFFSET_V11 + 5] = clamp_scalar(total_pets as f32 / 5.0, 0.0, 4.0);
        if let Some(osty) = pet_creatures
            .iter()
            .copied()
            .find(|c| c.current_hp > 0)
            .or_else(|| pet_creatures.first().copied())
        {
            let o_alive = osty.current_hp > 0;
            let o_cur = osty.current_hp.max(0);
            let o_max = osty.max_hp.max(1);
            out_obs[OSTY_SECTION_OFFSET_V11 + 0] = if o_alive { 1.0 } else { 0.0 };
            out_obs[OSTY_SECTION_OFFSET_V11 + 1] =
                clamp_scalar(o_cur as f32 / o_max as f32, 0.0, 2.0);
            out_obs[OSTY_SECTION_OFFSET_V11 + 2] = clamp_scalar(o_cur as f32 / 100.0, 0.0, 10.0);
            out_obs[OSTY_SECTION_OFFSET_V11 + 3] = clamp_scalar(o_max as f32 / 100.0, 0.0, 10.0);
            out_obs[OSTY_SECTION_OFFSET_V11 + 4] =
                clamp_scalar(osty.block.max(0) as f32 / 50.0, 0.0, 10.0);
            encode_power_tokens_v11(
                state,
                vocab,
                &osty.powers,
                out_obs,
                OSTY_SECTION_OFFSET_V11 + OSTY_BASE_DIM_V11,
                MAX_OSTY_POWER_SLOTS,
            );
        } else if state
            .relics
            .iter()
            .any(|r| !r.is_melted && r.kind == RelicKind::PaelsLegion)
        {
            out_obs[OSTY_SECTION_OFFSET_V11 + 0] = 1.0;
            out_obs[OSTY_SECTION_OFFSET_V11 + 1] = 1.0;
            out_obs[OSTY_SECTION_OFFSET_V11 + 2] = 10.0;
            out_obs[OSTY_SECTION_OFFSET_V11 + 3] = 10.0;
        }
    }

    // [4180] SurroundedPower facing (+1.0 Right, -1.0 Left, 0.0 absent)
    for &puid in &p_powers {
        if let Some(p) = state.powers.get_by_id(puid.0) {
            if p.kind == PowerKind::Surrounded {
                out_obs[SURROUNDED_FACING_OFFSET_V11] = if p.counter == 0 { 1.0 } else { -1.0 };
                break;
            }
        }
    }

    // [4181] TestSubject respawn/phase counter (_respawns / 2.0 -> 0.0 / 0.5 / 1.0)
    for &(_, uid) in &compacted {
        if let Some(enemy) = creature_by_id(&state.creatures, uid.0) {
            if enemy.species == Some(MonsterKind::TestSubject) {
                let mut found_adaptable = None;
                for &puid in &enemy.powers {
                    if let Some(p) = state.powers.get_by_id(puid.0) {
                        if p.kind == PowerKind::Adaptable {
                            found_adaptable = Some(p.counter);
                            break;
                        }
                    }
                }
                let respawns = found_adaptable.unwrap_or(2);
                out_obs[TEST_SUBJECT_RESPAWNS_OFFSET_V11] =
                    clamp_scalar(respawns as f32 / 2.0, 0.0, 1.0);
                break;
            }
        }
    }

    Ok(())
}

#[inline]
pub(crate) fn total_alive_enemy_hp(state: &CombatState) -> i32 {
    let mut sum: i32 = 0;
    for &uid in &state.enemy_uids {
        if state.is_removed_corpse(uid) {
            continue;
        }
        if let Some(c) = creature_by_id(&state.creatures, uid.0) {
            if c.current_hp > 0 && !c.is_beaten_sentinel() {
                sum = sum.saturating_add(c.current_hp);
            }
        }
    }
    sum
}

#[inline]
fn total_incoming_attack_damage(state: &CombatState) -> i32 {
    let mut total: i32 = 0;
    for &uid in &state.enemy_uids {
        if state.is_removed_corpse(uid) {
            continue;
        }
        let Some(enemy) = creature_by_id(&state.creatures, uid.0) else {
            continue;
        };
        if enemy.current_hp <= 0 {
            continue;
        }
        let mut intents_buf: SmallVec<[Intent; 4]> = SmallVec::new();
        if let Some(ai) = enemy.ai.as_ref() {
            if let Some(mv) = ai.current_move_opt() {
                if mv.intents.first().copied() == enemy.intent {
                    intents_buf.extend_from_slice(&mv.intents);
                } else if let Some(h) = enemy.intent {
                    intents_buf.push(h);
                }
            } else if let Some(h) = enemy.intent {
                intents_buf.push(h);
            }
        } else if let Some(h) = enemy.intent {
            intents_buf.push(h);
        }
        for cand in intents_buf {
            match cand {
                Intent::Attack { damage } | Intent::DeathBlow { damage } => {
                    total += preview_damage_to_player(
                        state,
                        CreatureRef::Enemy(uid),
                        damage,
                        ValueProps::MOVE,
                        None,
                    )
                    .max(0);
                }
                Intent::MultiAttack { damage, hits } => {
                    let dmg = preview_damage_to_player(
                        state,
                        CreatureRef::Enemy(uid),
                        damage,
                        ValueProps::MOVE,
                        None,
                    )
                    .max(0);
                    total += (dmg * i32::from(hits).max(1)).max(0);
                }
                _ => {}
            }
        }
    }
    total
}

/// Decode a v11 `action_id` (`0..115`) into a `sts2_core::Action` and apply one step to `state`.
/// Returns `(ended_turn, used_potion, choice_still_open_mid_multi)`.
pub(crate) fn apply_v11_action_to_combat(
    state: &mut CombatState,
    vocab: &MindVocab,
    mask: &[bool; ACTION_DIM],
    action_id: i32,
    actions_this_turn: &mut u32,
) -> (bool, bool, bool) {
    let resolved = if action_id >= 0
        && (action_id as usize) < ACTION_DIM
        && mask[action_id as usize]
    {
        action_id as usize
    } else if state.pending_choice.is_some() {
        (CHOICE_ACTION_OFFSET..=CHOICE_CONFIRM_ACTION_ID)
            .find(|&i| mask[i])
            .unwrap_or(CHOICE_CONFIRM_ACTION_ID)
    } else {
        END_TURN_ACTION_ID
    };

    if let Some(pc) = state.pending_choice.clone() {
        if resolved == CHOICE_CONFIRM_ACTION_ID && choice_can_finish_now(&pc) {
            let _ = core_apply(
                state,
                Action::ResolveChoice {
                    selection: SmallVec::new(),
                },
            );
            drain_auto_choices(state, vocab);
            return (false, false, false);
        }

        let mut slot_idxs = [None; MAX_CHOICE_SLOTS];
        let mut slot_cards = [None; MAX_CHOICE_SLOTS];
        let count = populate_choice_slots(state, &pc, vocab, &mut slot_idxs, &mut slot_cards);
        let slot_pos = resolved.saturating_sub(CHOICE_ACTION_OFFSET);
        let picked_opt = slot_idxs
            .get(slot_pos)
            .copied()
            .flatten()
            .or_else(|| slot_idxs.iter().copied().flatten().next());

        if let Some(opt_idx) = picked_opt {
            let _ = core_apply(
                state,
                Action::ResolveChoice {
                    selection: smallvec![opt_idx],
                },
            );
            // If incremental multi-pick ran out of unselected options before max_select, finalize immediately
            let force_finalize = state.pending_choice.as_ref().is_some_and(| next_pc | {
                !next_pc.picked.is_empty() && next_pc.picked.len() >= next_pc.options.len()
            });
            if force_finalize {
                let _ = core_apply(
                    state,
                    Action::ResolveChoice {
                        selection: SmallVec::new(),
                    },
                );
            }
            let still_accumulating = state
                .pending_choice
                .as_ref()
                .is_some_and(|next_pc| !next_pc.picked.is_empty());
            if still_accumulating {
                return (false, false, true);
            }
            drain_auto_choices(state, vocab);
            return (false, false, false);
        } else if count == 0 || choice_can_finish_now(&pc) {
            let _ = core_apply(
                state,
                Action::ResolveChoice {
                    selection: SmallVec::new(),
                },
            );
            drain_auto_choices(state, vocab);
            return (false, false, false);
        }
    }

    let compacted = compacted_enemies_view(state);
    if resolved < POTION_ACTION_OFFSET {
        let hand_idx = resolved / TARGETS_PER_SLOT;
        let t_slot = resolved % TARGETS_PER_SLOT;
        let target = if t_slot == 0 {
            None
        } else {
            compacted.get(t_slot - 1).map(|&(st, _)| st as u8)
        };
        let prev_round = state.turn_number();
        let _ = core_apply(
            state,
            Action::PlayCard {
                hand_index: hand_idx as u8,
                target,
            },
        );
        *actions_this_turn += 1;
        drain_auto_choices(state, vocab);
        if state.pending_choice.is_none()
            && !state.is_over
            && state.turn_number() == prev_round
            && *actions_this_turn >= MAX_ACTIONS_PER_TURN
        {
            let _ = core_apply(state, Action::EndTurn);
            drain_auto_choices(state, vocab);
            return (true, false, false);
        }
        return (false, false, false);
    }

    if resolved < END_TURN_ACTION_ID {
        let phys_slot = (resolved - POTION_ACTION_OFFSET) / TARGETS_PER_SLOT;
        let t_slot = (resolved - POTION_ACTION_OFFSET) % TARGETS_PER_SLOT;
        let use_slot_indices =
            state.player.potion_slot_indices.len() == state.player.potions.len();
        let vis_slot = if use_slot_indices {
            state
                .player
                .potion_slot_indices
                .iter()
                .position(|&ps| usize::from(ps) == phys_slot)
        } else if phys_slot < state.player.potions.len() {
            Some(phys_slot)
        } else {
            None
        };
        if let Some(vs) = vis_slot {
            let target = if t_slot == 0 {
                None
            } else {
                compacted.get(t_slot - 1).map(|&(st, _)| st as u8)
            };
            let _ = core_apply(
                state,
                Action::DrinkPotion {
                    potion_slot: vs as u8,
                    target,
                },
            );
            *actions_this_turn += 1;
            drain_auto_choices(state, vocab);
            return (false, true, false);
        }
    }

    let _ = core_apply(state, Action::EndTurn);
    drain_auto_choices(state, vocab);
    (true, false, false)
}

/// Reconcile a finished `rm.combat` through `RunManager` when we stepped `rm.combat` directly.
pub(crate) fn reconcile_run_manager_combat_end(rm: &mut RunManager) {
    if rm.phase() != Phase::Combat {
        return;
    }
    let is_over = rm.combat.as_ref().is_some_and(|c| c.is_over);
    if !is_over {
        return;
    }
    // `RunManager::take_action(RunAction::EndTurn)` checks `combat.is_over` and invokes
    // `finish_combat_phase` cleanly.
    let _ = rm.take_action(RunAction::EndTurn);
}

// ============================================================================
// Standalone Python Oracle Helpers (for test_rust_dll_parity.py)
// ============================================================================

#[pyfunction]
pub fn mind_drain_auto_choices(rm: &mut PyRunManager) -> PyResult<()> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    if let Some(combat) = rm.inner.combat.as_mut() {
        assert_v0111(combat).map_err(PyValueError::new_err)?;
        drain_auto_choices(combat, &vocab);
        reconcile_run_manager_combat_end(&mut rm.inner);
    }
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (rm, normal_potion_guard = true))]
pub fn mind_encode_combat_v11(
    rm: &PyRunManager,
    normal_potion_guard: bool,
) -> PyResult<(Vec<f32>, Vec<bool>)> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    let combat = rm
        .inner
        .combat
        .as_ref()
        .ok_or_else(|| PyRuntimeError::new_err("RunManager has no active combat"))?;
    let ctx = RunContextView::from_run_manager(&rm.inner);
    let mut obs = [0.0f32; OBS_DIM_V11];
    let mut mask = [false; ACTION_DIM];
    encode_combat_v11_and_mask(
        combat,
        &ctx,
        &vocab,
        normal_potion_guard,
        &mut obs,
        &mut mask,
    )
    .map_err(PyValueError::new_err)?;
    Ok((obs.to_vec(), mask.to_vec()))
}

#[pyfunction]
#[pyo3(signature = (cs, encounter_id = None, boss1_id = None, boss2_id = None, total_floor = None, deck_size = None, normal_potion_guard = true))]
pub fn mind_encode_combat_state_v11(
    cs: &PyCombatState,
    encounter_id: Option<&str>,
    boss1_id: Option<&str>,
    boss2_id: Option<&str>,
    total_floor: Option<i32>,
    deck_size: Option<usize>,
    normal_potion_guard: bool,
) -> PyResult<(Vec<f32>, Vec<bool>)> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    let ctx = RunContextView {
        encounter_entry: encounter_id,
        boss1_entry: boss1_id,
        boss2_entry: boss2_id,
        is_first_of_double_boss: false,
        csharp_total_floor: total_floor,
        deck_size,
        max_potion_slots: None,
        run_relics: None,
        treasure_rooms_entered: 0,
        paels_tooth_stored: 0,
    };
    let mut obs = [0.0f32; OBS_DIM_V11];
    let mut mask = [false; ACTION_DIM];
    encode_combat_v11_and_mask(
        cs.inner_ref(),
        &ctx,
        &vocab,
        normal_potion_guard,
        &mut obs,
        &mut mask,
    )
    .map_err(PyValueError::new_err)?;
    Ok((obs.to_vec(), mask.to_vec()))
}

#[pyfunction]
#[pyo3(signature = (rm, action_id, normal_potion_guard = true))]
pub fn mind_step_combat_v11(
    py: Python<'_>,
    rm: &mut PyRunManager,
    action_id: i32,
    normal_potion_guard: bool,
) -> PyResult<Py<PyDict>> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    if rm.inner.phase() != Phase::Combat || rm.inner.combat.is_none() {
        return Err(PyRuntimeError::new_err(
            "mind_step_combat_v11: RunManager is not in Phase::Combat",
        ));
    }

    let ctx_before = RunContextView::from_run_manager(&rm.inner);
    let mut pre_obs = [0.0f32; OBS_DIM_V11];
    let mut pre_mask = [false; ACTION_DIM];
    {
        let combat = rm.inner.combat.as_ref().unwrap();
        encode_combat_v11_and_mask(
            combat,
            &ctx_before,
            &vocab,
            normal_potion_guard,
            &mut pre_obs,
            &mut pre_mask,
        )
        .map_err(PyValueError::new_err)?;
    }

    let (prev_hp, prev_enemy_hp, block_before, incoming_dmg, rem_energy) = {
        let c = rm.inner.combat.as_ref().unwrap();
        (
            c.player.current_hp.max(0),
            total_alive_enemy_hp(c),
            c.player.block.max(0),
            total_incoming_attack_damage(c),
            c.player.energy.max(0),
        )
    };

    let mut actions_this_turn = 0u32;
    let (ended_turn, used_potion, choice_accumulating) = {
        let combat = rm.inner.combat.as_mut().unwrap();
        apply_v11_action_to_combat(
            combat,
            &vocab,
            &pre_mask,
            action_id,
            &mut actions_this_turn,
        )
    };

    let combat_over = rm.inner.combat.as_ref().is_some_and(|c| c.is_over);
    let won = rm.inner.combat.as_ref().is_some_and(|c| c.player_won);
    let (curr_hp, max_hp, curr_enemy_hp, block_after, turn_num, is_boss, is_elite) = {
        let c = rm.inner.combat.as_ref().unwrap();
        (
            c.player.current_hp.max(0),
            c.player.max_hp.max(1),
            total_alive_enemy_hp(c),
            c.player.block.max(0),
            i32::from(c.turn_number()),
            c.is_boss,
            c.is_elite,
        )
    };

    let mut reward = 0.0f32;
    if !choice_accumulating {
        let block_gained = if !ended_turn {
            (block_after - block_before).max(0)
        } else {
            0
        };
        let wasted_block = if !ended_turn && block_before >= incoming_dmg && block_gained > 0 {
            block_gained
        } else {
            0
        };
        let dmg_dealt = (prev_enemy_hp - curr_enemy_hp).max(0);
        let hp_lost = (prev_hp - curr_hp).max(0);
        reward = 0.020 * (dmg_dealt as f32)
            - 0.015 * (wasted_block as f32)
            - 0.120 * (hp_lost as f32);
        if ended_turn {
            reward -= 0.040;
            let had_playable = pre_mask[..HAND_ACTION_COUNT].iter().any(|&b| b);
            if had_playable && rem_energy > 0 {
                reward -= 0.250 * (rem_energy as f32);
            }
        }
        if used_potion && !is_boss {
            reward -= if is_elite { 0.25 } else { 0.85 };
        }
    }

    if combat_over {
        reconcile_run_manager_combat_end(&mut rm.inner);
    }

    let mut post_obs = [0.0f32; OBS_DIM_V11];
    let mut post_mask = [false; ACTION_DIM];
    if !combat_over && rm.inner.phase() == Phase::Combat {
        if let Some(c) = rm.inner.combat.as_ref() {
            let ctx_after = RunContextView::from_run_manager(&rm.inner);
            encode_combat_v11_and_mask(
                c,
                &ctx_after,
                &vocab,
                normal_potion_guard,
                &mut post_obs,
                &mut post_mask,
            )
            .map_err(PyValueError::new_err)?;
        }
    }

    let out = PyDict::new(py);
    out.set_item("reward", reward)?;
    out.set_item("combat_over", combat_over)?;
    out.set_item("won", won)?;
    out.set_item("turn", turn_num)?;
    out.set_item("player_hp", curr_hp)?;
    out.set_item("player_max_hp", max_hp)?;
    out.set_item("total_enemy_hp", curr_enemy_hp)?;
    out.set_item("obs", post_obs.to_vec())?;
    out.set_item("action_mask", post_mask.to_vec())?;
    Ok(out.unbind())
}

// ============================================================================
// Vectorized Rayon Environment (`VecCombatV11Env`)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EnvMode {
    Arena,
    FullRun,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CharSpec {
    Fixed(&'static str, CharacterId),
    Random,
}

impl CharSpec {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ironclad" => Ok(Self::Fixed("Ironclad", CharacterId::Ironclad)),
            "silent" => Ok(Self::Fixed("Silent", CharacterId::Silent)),
            "defect" => Ok(Self::Fixed("Defect", CharacterId::Defect)),
            "regent" => Ok(Self::Fixed("Regent", CharacterId::Regent)),
            "necrobinder" => Ok(Self::Fixed("Necrobinder", CharacterId::Necrobinder)),
            "random" => Ok(Self::Random),
            other => Err(format!(
                "Unsupported character {other:?}; expected ironclad|silent|defect|regent|necrobinder|random"
            )),
        }
    }

    pub(crate) fn resolve(self, rng: &mut Xoshiro256PlusPlus) -> (&'static str, CharacterId) {
        match self {
            Self::Fixed(name, cid) => (name, cid),
            Self::Random => FIVE_CHARACTERS[rng.gen_range(0..FIVE_CHARACTERS.len())],
        }
    }
}

struct ArenaCatalog {
    act_weak_normal: [Vec<&'static str>; 3],
    act_elite: [Vec<&'static str>; 3],
    act_boss: [Vec<&'static str>; 3],
    char_cards: [Vec<String>; 5],
    common_relics: Vec<String>,
}

impl ArenaCatalog {
    fn build() -> Self {
        let mut act_weak_normal: [Vec<&'static str>; 3] = Default::default();
        let mut act_elite: [Vec<&'static str>; 3] = Default::default();
        let mut act_boss: [Vec<&'static str>; 3] = Default::default();

        let tables: [(&'static [EncounterDef], usize); 4] = [
            (act1_overgrowth::ACT1_ENCOUNTERS, 0),
            (act1_underdocks::ACT1_UNDERDOCKS_ENCOUNTERS, 0),
            (act2_hive::ACT2_ENCOUNTERS, 1),
            (act3_glory::ACT3_ENCOUNTERS, 2),
        ];
        for (defs, act_i) in tables {
            for def in defs {
                match def.tier {
                    EncounterTier::Weak | EncounterTier::Normal => act_weak_normal[act_i].push(def.id),
                    EncounterTier::Elite => act_elite[act_i].push(def.id),
                    EncounterTier::Boss => act_boss[act_i].push(def.id),
                    _ => {}
                }
            }
        }

        let mut char_cards: [Vec<String>; 5] = Default::default();
        for &cid in CardId::all() {
            if !cid.exists_in(GameVersion::V0_111_0) {
                continue;
            }
            let idx = match sts2_core::cards::character_of(cid) {
                "ironclad" => Some(0),
                "silent" => Some(1),
                "defect" => Some(2),
                "regent" => Some(3),
                "necrobinder" => Some(4),
                _ => None,
            };
            if let Some(i) = idx {
                let py = cid.to_python_name();
                if !py.starts_with("STRIKE_") && !py.starts_with("DEFEND_") {
                    char_cards[i].push(py.to_owned());
                }
            }
        }

        let common_relics = vec![
            "VAJRA".to_owned(),
            "ODDLY_SMOOTH_STONE".to_owned(),
            "ANCHOR".to_owned(),
            "BAG_OF_MARBLES".to_owned(),
            "BAG_OF_PREPARATION".to_owned(),
            "BRONZE_SCALES".to_owned(),
            "BLOOD_VIAL".to_owned(),
            "LANTERN".to_owned(),
            "HAPPY_FLOWER".to_owned(),
            "PEN_NIB".to_owned(),
            "SHURIKEN".to_owned(),
            "KUNAI".to_owned(),
            "ORNAMENTAL_FAN".to_owned(),
            "HORN_CLEAT".to_owned(),
        ];

        Self {
            act_weak_normal,
            act_elite,
            act_boss,
            char_cards,
            common_relics,
        }
    }
}

type DoneRecord = (usize, i32, i32, i32, i32, i32, i32, i32, bool);

struct SingleCombatWorker {
    idx: usize,
    base_seed: i32,
    episode_count: u64,
    mode: EnvMode,
    char_spec: CharSpec,
    ascension: u8,
    normal_potion_guard: bool,
    macro_card_eps: f32,
    macro_engine_eps: f32,
    rng: Xoshiro256PlusPlus,
    heuristic: HeuristicPolicy,
    rm: Option<RunManager>,
    arena_state: Option<CombatState>,
    arena_encounter_id: Option<&'static str>,
    arena_floor: i32,
    arena_deck_size: usize,
    last_mask: [bool; ACTION_DIM],
    current_turn: u16,
    actions_this_turn: u32,
    prev_player_hp: i32,
    prev_enemy_hp: i32,
    prev_test_subject_respawns: i32,
    combats_won: i32,
    floors_reached: i32,
}

impl SingleCombatWorker {
    fn new(
        idx: usize,
        base_seed: i32,
        mode: EnvMode,
        char_spec: CharSpec,
        ascension: u8,
        normal_potion_guard: bool,
        macro_card_eps: f32,
        macro_engine_eps: f32,
    ) -> Self {
        let stream_seed = u64::from((base_seed as u32).wrapping_add((idx as u32).wrapping_mul(100_003)))
            ^ 0x9E37_79B9_7F4A_7C15;
        Self {
            idx,
            base_seed,
            episode_count: 0,
            mode,
            char_spec,
            ascension,
            normal_potion_guard,
            macro_card_eps,
            macro_engine_eps,
            rng: Xoshiro256PlusPlus::seed_from_u64(stream_seed),
            heuristic: HeuristicPolicy::new(),
            rm: None,
            arena_state: None,
            arena_encounter_id: None,
            arena_floor: 1,
            arena_deck_size: 10,
            last_mask: [false; ACTION_DIM],
            current_turn: 1,
            actions_this_turn: 0,
            prev_player_hp: 80,
            prev_enemy_hp: 0,
            prev_test_subject_respawns: 0,
            combats_won: 0,
            floors_reached: 0,
        }
    }

    fn reset_episode(&mut self, vocab: &MindVocab, catalog: &ArenaCatalog) {
        let ep = self.episode_count;
        self.episode_count += 1;
        self.combats_won = 0;
        self.floors_reached = 0;
        self.actions_this_turn = 0;

        match self.mode {
            EnvMode::Arena => self.reset_arena(ep, vocab, catalog),
            EnvMode::FullRun => self.reset_full_run(ep, vocab, catalog),
        }
    }

    fn reset_arena(&mut self, ep: u64, vocab: &MindVocab, catalog: &ArenaCatalog) {
        self.rm = None;
        let (char_name, char_id) = self.char_spec.resolve(&mut self.rng);
        let starter = sts2_core::character_starter(char_id);
        let char_idx = match char_id {
            CharacterId::Ironclad => 0,
            CharacterId::Silent => 1,
            CharacterId::Defect => 2,
            CharacterId::Regent => 3,
            CharacterId::Necrobinder | _ => 4,
        };

        let act_roll: f64 = self.rng.gen();
        let act_idx = if act_roll < 0.40 {
            0usize
        } else if act_roll < 0.75 {
            1usize
        } else {
            2usize
        };
        let tier_roll: f64 = self.rng.gen();
        let pool = if tier_roll < 0.55 {
            &catalog.act_weak_normal[act_idx]
        } else if tier_roll < 0.80 {
            &catalog.act_elite[act_idx]
        } else {
            &catalog.act_boss[act_idx]
        };
        let encounter = if pool.is_empty() {
            "NIBBITS_WEAK"
        } else {
            pool[self.rng.gen_range(0..pool.len())]
        };

        // Starter deck + act-scaled card & relic additions (mirrors CombatSession.ApplyActScaledLoadoutAsync)
        let starter_slice: &[&str] = match char_id {
            CharacterId::Ironclad => &[
                "STRIKE_IRONCLAD", "STRIKE_IRONCLAD", "STRIKE_IRONCLAD", "STRIKE_IRONCLAD", "STRIKE_IRONCLAD",
                "DEFEND_IRONCLAD", "DEFEND_IRONCLAD", "DEFEND_IRONCLAD", "DEFEND_IRONCLAD", "BASH",
            ],
            CharacterId::Silent => &[
                "STRIKE_SILENT", "STRIKE_SILENT", "STRIKE_SILENT", "STRIKE_SILENT", "STRIKE_SILENT",
                "DEFEND_SILENT", "DEFEND_SILENT", "DEFEND_SILENT", "DEFEND_SILENT", "DEFEND_SILENT",
                "NEUTRALIZE", "SURVIVOR",
            ],
            CharacterId::Defect => &[
                "STRIKE_DEFECT", "STRIKE_DEFECT", "STRIKE_DEFECT", "STRIKE_DEFECT",
                "DEFEND_DEFECT", "DEFEND_DEFECT", "DEFEND_DEFECT", "DEFEND_DEFECT",
                "ZAP", "DUALCAST",
            ],
            CharacterId::Regent => &[
                "STRIKE_REGENT", "STRIKE_REGENT", "STRIKE_REGENT", "STRIKE_REGENT",
                "DEFEND_REGENT", "DEFEND_REGENT", "DEFEND_REGENT", "DEFEND_REGENT",
                "FALLING_STAR", "VENERATE",
            ],
            CharacterId::Necrobinder | _ => &[
                "STRIKE_NECROBINDER", "STRIKE_NECROBINDER", "STRIKE_NECROBINDER", "STRIKE_NECROBINDER",
                "DEFEND_NECROBINDER", "DEFEND_NECROBINDER", "DEFEND_NECROBINDER", "DEFEND_NECROBINDER",
                "BODYGUARD", "UNLEASH",
            ],
        };
        let mut deck: Vec<String> = starter_slice.iter().map(|s| (*s).to_owned()).collect();
        let extra_cards = match act_idx {
            0 => self.rng.gen_range(0..=4),
            1 => self.rng.gen_range(5..=10),
            _ => self.rng.gen_range(10..=16),
        };
        let cpool = &catalog.char_cards[char_idx];
        if !cpool.is_empty() {
            for _ in 0..extra_cards {
                let base_c = &cpool[self.rng.gen_range(0..cpool.len())];
                let upg_prob = match act_idx {
                    0 => 0.15,
                    1 => 0.35,
                    _ => 0.50,
                };
                if self.rng.gen::<f64>() < upg_prob {
                    deck.push(format!("{base_c}+1"));
                } else {
                    deck.push(base_c.clone());
                }
            }
        }

        let mut relics = vec![starter.starter_relic.to_python_name().to_owned()];
        let extra_relics = match act_idx {
            0 => self.rng.gen_range(0..=2),
            1 => self.rng.gen_range(2..=5),
            _ => self.rng.gen_range(5..=9),
        };
        for _ in 0..extra_relics {
            let r = &catalog.common_relics[self.rng.gen_range(0..catalog.common_relics.len())];
            if !relics.contains(r) {
                relics.push(r.clone());
            }
        }

        let max_hp = starter.hp;
        let hp_frac: f32 = match act_idx {
            0 => self.rng.gen_range(0.70..=1.00),
            1 => self.rng.gen_range(0.55..=0.95),
            _ => self.rng.gen_range(0.50..=0.95),
        };
        let hp = ((max_hp as f32 * hp_frac).round() as i32).clamp(15, max_hp);
        let belt_slots: u8 = if self.ascension >= 4 { 2 } else { 3 };
        let seed_u64 = u64::from((self.base_seed as u32).wrapping_add(self.idx as u32 * 100_000))
            .wrapping_add(ep);

        let mut state = sts2_wire::scenario::build_scenario_state_for_version_with_slots(
            GameVersion::V0_111_0,
            seed_u64,
            char_name,
            &deck,
            hp,
            max_hp,
            &relics,
            &[],
            encounter,
            self.ascension,
            None,
            None,
            Some(belt_slots),
        )
        .unwrap_or_else(|_| {
            sts2_wire::scenario::build_scenario_state_for_version_with_slots(
                GameVersion::V0_111_0,
                seed_u64,
                "Ironclad",
                &[
                    "STRIKE_IRONCLAD".to_owned(),
                    "STRIKE_IRONCLAD".to_owned(),
                    "STRIKE_IRONCLAD".to_owned(),
                    "STRIKE_IRONCLAD".to_owned(),
                    "STRIKE_IRONCLAD".to_owned(),
                    "DEFEND_IRONCLAD".to_owned(),
                    "DEFEND_IRONCLAD".to_owned(),
                    "DEFEND_IRONCLAD".to_owned(),
                    "DEFEND_IRONCLAD".to_owned(),
                    "BASH".to_owned(),
                ],
                80,
                80,
                &["BURNING_BLOOD".to_owned()],
                &[],
                "NIBBITS_WEAK",
                self.ascension,
                None,
                None,
                Some(belt_slots),
            )
            .expect("fallback scenario builds")
        });

        state.act_index = (act_idx + 1) as u8;
        drain_auto_choices(&mut state, vocab);
        self.arena_floor = (act_idx as i32) * 16 + 4;
        self.arena_deck_size = deck.len();
        self.arena_encounter_id = Some(encounter);
        self.sync_combat_trackers(&state);
        self.arena_state = Some(state);
    }

    fn reset_full_run(&mut self, ep: u64, vocab: &MindVocab, catalog: &ArenaCatalog) {
        self.arena_state = None;
        for attempt in 0..8u64 {
            let (char_name, _) = self.char_spec.resolve(&mut self.rng);
            let seed_str = if attempt == 0 {
                format!("RUN_E{}_{:06}", self.idx, ep)
            } else {
                format!("RUN_E{}_{:06}_R{}", self.idx, ep, attempt)
            };
            let built = sts2_wire::run_builder::build_run(&sts2_wire::run_builder::RunOptions {
                seed: self.base_seed,
                character: char_name,
                deck: None,
                max_hp: None,
                string_seed: Some(&seed_str),
                ascension_level: self.ascension,
                neow_start: true,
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
            });
            let Ok((mut rm, _)) = built else {
                continue;
            };
            rm.run_state.headless_test_mode = true;
            if self.advance_macro_until_combat(&mut rm, vocab) {
                if let Some(c) = rm.combat.as_ref() {
                    self.sync_combat_trackers(c);
                }
                self.floors_reached = self.floors_reached.max(rm.run_state.csharp_total_floor());
                self.rm = Some(rm);
                return;
            }
        }
        // Defensive fallback if 8 random seeds died in Neow/Events before Combat 1
        self.reset_arena(ep, vocab, catalog);
    }

    fn advance_macro_until_combat(&mut self, rm: &mut RunManager, vocab: &MindVocab) -> bool {
        for _ in 0..512 {
            self.floors_reached = self.floors_reached.max(rm.run_state.csharp_total_floor());
            if rm.is_over() {
                return false;
            }
            if rm.phase() == Phase::Combat {
                if let Some(c) = rm.combat.as_mut() {
                    drain_auto_choices(c, vocab);
                }
                if rm.combat.as_ref().is_some_and(|c| c.is_over) {
                    reconcile_run_manager_combat_end(rm);
                    continue;
                }
                if rm.combat.is_some() {
                    return true;
                }
            }

            rm.bind_pending_event();
            let actions = rm.get_available_actions();
            if actions.is_empty() {
                return false;
            }

            let chosen = self.pick_macro_action(rm, &actions);
            let _ = rm.take_action(chosen);
        }
        false
    }

    fn pick_macro_action(&mut self, rm: &RunManager, actions: &[RunAction]) -> RunAction {
        if rm.phase() == Phase::CardReward && !rm.card_reward_options().is_empty() {
            if self.macro_engine_eps > 0.0
                && rm.character_id == CharacterId::Ironclad
                && self.rng.gen::<f32>() < self.macro_engine_eps
            {
                let mut eng_idxs: SmallVec<[usize; 4]> = SmallVec::new();
                for (i, cid) in rm.card_reward_options().iter().enumerate() {
                    if IRONCLAD_ENGINE_CARD_NAMES.contains(&cid.to_python_name()) {
                        eng_idxs.push(i);
                    }
                }
                if !eng_idxs.is_empty() {
                    let pick = eng_idxs[self.rng.gen_range(0..eng_idxs.len())];
                    if actions.contains(&RunAction::PickCardReward { idx: Some(pick) }) {
                        return RunAction::PickCardReward { idx: Some(pick) };
                    }
                }
            }
            if self.macro_card_eps > 0.0 && self.rng.gen::<f32>() < self.macro_card_eps {
                let non_skip: SmallVec<[RunAction; 4]> = actions
                    .iter()
                    .copied()
                    .filter(|a| matches!(a, RunAction::PickCardReward { idx: Some(_) }))
                    .collect();
                if !non_skip.is_empty() {
                    return non_skip[self.rng.gen_range(0..non_skip.len())];
                }
            }
        }
        let idx = self.heuristic.choose(rm, actions).unwrap_or(0);
        actions[idx.min(actions.len() - 1)]
    }

    fn sync_combat_trackers(&mut self, state: &CombatState) {
        self.current_turn = state.turn_number();
        self.actions_this_turn = 0;
        self.prev_player_hp = state.player.current_hp.max(0);
        self.prev_enemy_hp = total_alive_enemy_hp(state);
        self.prev_test_subject_respawns = Self::read_test_subject_respawns(state);
    }

    fn read_test_subject_respawns(state: &CombatState) -> i32 {
        for &uid in &state.enemy_uids {
            if let Some(c) = creature_by_id(&state.creatures, uid.0) {
                if c.species == Some(MonsterKind::TestSubject) {
                    for &puid in &c.powers {
                        if let Some(p) = state.powers.get_by_id(puid.0) {
                            if p.kind == PowerKind::Adaptable {
                                return p.counter;
                            }
                        }
                    }
                    return 2;
                }
            }
        }
        0
    }

    fn write_obs_and_mask(
        &mut self,
        vocab: &MindVocab,
        out_obs: &mut [f32; OBS_DIM_V11],
        out_mask: &mut [bool; ACTION_DIM],
    ) {
        match self.mode {
            EnvMode::Arena => {
                if let Some(ref state) = self.arena_state {
                    let ctx = RunContextView {
                        encounter_entry: self.arena_encounter_id,
                        boss1_entry: None,
                        boss2_entry: None,
                        is_first_of_double_boss: false,
                        csharp_total_floor: Some(self.arena_floor),
                        deck_size: Some(self.arena_deck_size),
                        max_potion_slots: None,
                        run_relics: None,
                        treasure_rooms_entered: 0,
                        paels_tooth_stored: 0,
                    };
                    let _ = encode_combat_v11_and_mask(
                        state,
                        &ctx,
                        vocab,
                        self.normal_potion_guard,
                        out_obs,
                        out_mask,
                    );
                }
            }
            EnvMode::FullRun => {
                if let Some(ref rm) = self.rm {
                    if let Some(ref state) = rm.combat {
                        let ctx = RunContextView::from_run_manager(rm);
                        let _ = encode_combat_v11_and_mask(
                            state,
                            &ctx,
                            vocab,
                            self.normal_potion_guard,
                            out_obs,
                            out_mask,
                        );
                    } else if let Some(ref state) = self.arena_state {
                        let ctx = RunContextView::default();
                        let _ = encode_combat_v11_and_mask(
                            state,
                            &ctx,
                            vocab,
                            self.normal_potion_guard,
                            out_obs,
                            out_mask,
                        );
                    }
                } else if let Some(ref state) = self.arena_state {
                    let ctx = RunContextView::default();
                    let _ = encode_combat_v11_and_mask(
                        state,
                        &ctx,
                        vocab,
                        self.normal_potion_guard,
                        out_obs,
                        out_mask,
                    );
                }
            }
        }
        self.last_mask = *out_mask;
    }

    fn step_one(
        &mut self,
        action_id: i32,
        vocab: &MindVocab,
        catalog: &ArenaCatalog,
        out_obs: &mut [f32; OBS_DIM_V11],
        out_mask: &mut [bool; ACTION_DIM],
    ) -> (f32, f32, Option<DoneRecord>) {
        match self.mode {
            EnvMode::Arena => self.step_arena(action_id, vocab, catalog, out_obs, out_mask),
            EnvMode::FullRun => self.step_full_run(action_id, vocab, catalog, out_obs, out_mask),
        }
    }

    fn step_arena(
        &mut self,
        action_id: i32,
        vocab: &MindVocab,
        catalog: &ArenaCatalog,
        out_obs: &mut [f32; OBS_DIM_V11],
        out_mask: &mut [bool; ACTION_DIM],
    ) -> (f32, f32, Option<DoneRecord>) {
        if self.arena_state.is_none() {
            self.reset_episode(vocab, catalog);
        }
        let pre_mask = self.last_mask;
        let mut actions_turn = self.actions_this_turn;

        let (
            ended_turn,
            used_potion,
            choice_accum,
            block_before,
            incoming_dmg,
            rem_energy,
            block_after,
            curr_hp,
            max_hp,
            curr_enemy_hp,
            turn_after,
            combat_over,
            won,
            is_boss,
            is_elite,
        ) = {
            let state = self.arena_state.as_mut().unwrap();
            let block_before = state.player.block.max(0);
            let incoming_dmg = total_incoming_attack_damage(state);
            let rem_energy = state.player.energy.max(0);
            let (ended_turn, used_potion, choice_accum) = apply_v11_action_to_combat(
                state,
                vocab,
                &pre_mask,
                action_id,
                &mut actions_turn,
            );
            (
                ended_turn,
                used_potion,
                choice_accum,
                block_before,
                incoming_dmg,
                rem_energy,
                state.player.block.max(0),
                state.player.current_hp.max(0),
                state.player.max_hp.max(1),
                total_alive_enemy_hp(state),
                state.turn_number(),
                state.is_over,
                state.player_won,
                state.is_boss,
                state.is_elite,
            )
        };

        if turn_after > self.current_turn {
            self.current_turn = turn_after;
            self.actions_this_turn = 0;
        } else {
            self.actions_this_turn = actions_turn;
        }

        if choice_accum {
            self.write_obs_and_mask(vocab, out_obs, out_mask);
            return (0.0, 0.0, None);
        }

        let block_gained = if !ended_turn {
            (block_after - block_before).max(0)
        } else {
            0
        };
        let wasted_block = if !ended_turn && block_before >= incoming_dmg && block_gained > 0 {
            block_gained
        } else {
            0
        };
        let dmg_dealt = (self.prev_enemy_hp - curr_enemy_hp).max(0);
        let hp_lost = (self.prev_player_hp - curr_hp).max(0);

        let mut reward = 0.020 * (dmg_dealt as f32)
            - 0.015 * (wasted_block as f32)
            - 0.120 * (hp_lost as f32);
        if ended_turn {
            reward -= 0.040;
            let had_playable = pre_mask[..HAND_ACTION_COUNT].iter().any(|&b| b);
            if had_playable && rem_energy > 0 {
                reward -= 0.080 * (rem_energy as f32);
            }
        }
        if used_potion && !is_boss {
            reward -= if is_elite { 0.25 } else { 0.50 };
        }

        self.prev_player_hp = curr_hp;
        self.prev_enemy_hp = curr_enemy_hp;

        let truncated = !combat_over && self.current_turn >= MAX_TURNS_PER_COMBAT;
        if combat_over || truncated {
            let final_won = combat_over && won;
            let hp_ratio = (curr_hp as f32) / (max_hp as f32);
            reward += if final_won {
                0.60 + 0.80 * hp_ratio
            } else {
                -1.0
            };
            let rec = (
                self.idx,
                i32::from(self.current_turn) & 0xFF,
                i32::from(final_won),
                self.arena_floor,
                0,
                curr_hp,
                max_hp,
                curr_enemy_hp,
                final_won,
            );
            self.reset_episode(vocab, catalog);
            self.write_obs_and_mask(vocab, out_obs, out_mask);
            return (reward, 1.0, Some(rec));
        }

        self.write_obs_and_mask(vocab, out_obs, out_mask);
        (reward, 0.0, None)
    }

    fn step_full_run(
        &mut self,
        action_id: i32,
        vocab: &MindVocab,
        catalog: &ArenaCatalog,
        out_obs: &mut [f32; OBS_DIM_V11],
        out_mask: &mut [bool; ACTION_DIM],
    ) -> (f32, f32, Option<DoneRecord>) {
        if self.rm.is_none() {
            if self.arena_state.is_some() {
                return self.step_arena(action_id, vocab, catalog, out_obs, out_mask);
            }
            self.reset_episode(vocab, catalog);
            if self.rm.is_none() {
                return self.step_arena(action_id, vocab, catalog, out_obs, out_mask);
            }
        }

        let pre_mask = self.last_mask;
        let mut actions_turn = self.actions_this_turn;

        let (
            ended_turn,
            used_potion,
            choice_accum,
            block_before,
            incoming_dmg,
            rem_energy,
            pre_hp_ratio,
            block_after,
            curr_hp,
            max_hp,
            curr_enemy_hp,
            curr_ts_respawns,
            turn_after,
            combat_over,
            won,
            is_boss,
            is_elite,
            act_idx_1based,
            is_first_double_boss,
        ) = {
            let rm = self.rm.as_mut().unwrap();
            let is_first_double_boss = RunContextView::from_run_manager(rm).is_first_of_double_boss;
            let act_idx_1based = rm.run_state.act_index;
            let Some(state) = rm.combat.as_mut() else {
                self.reset_episode(vocab, catalog);
                self.write_obs_and_mask(vocab, out_obs, out_mask);
                return (0.0, 0.0, None);
            };
            let block_before = state.player.block.max(0);
            let incoming_dmg = total_incoming_attack_damage(state);
            let rem_energy = state.player.energy.max(0);
            let pre_hp_ratio =
                (state.player.current_hp.max(0) as f32) / (state.player.max_hp.max(1) as f32);

            let (ended_turn, used_potion, choice_accum) = apply_v11_action_to_combat(
                state,
                vocab,
                &pre_mask,
                action_id,
                &mut actions_turn,
            );
            (
                ended_turn,
                used_potion,
                choice_accum,
                block_before,
                incoming_dmg,
                rem_energy,
                pre_hp_ratio,
                state.player.block.max(0),
                state.player.current_hp.max(0),
                state.player.max_hp.max(1),
                total_alive_enemy_hp(state),
                Self::read_test_subject_respawns(state),
                state.turn_number(),
                state.is_over,
                state.player_won,
                state.is_boss,
                state.is_elite,
                act_idx_1based,
                is_first_double_boss,
            )
        };

        if turn_after > self.current_turn {
            self.current_turn = turn_after;
            self.actions_this_turn = 0;
        } else {
            self.actions_this_turn = actions_turn;
        }

        if choice_accum {
            self.write_obs_and_mask(vocab, out_obs, out_mask);
            return (0.0, 0.0, None);
        }

        let block_gained = if !ended_turn {
            (block_after - block_before).max(0)
        } else {
            0
        };
        let wasted_block = if !ended_turn && block_before >= incoming_dmg && block_gained > 0 {
            block_gained
        } else {
            0
        };
        let phase_breaks = (curr_ts_respawns - self.prev_test_subject_respawns).max(0);
        let dmg_dealt = if phase_breaks > 0 {
            self.prev_enemy_hp.max(0)
        } else {
            (self.prev_enemy_hp - curr_enemy_hp).max(0)
        };
        let hp_lost = (self.prev_player_hp - curr_hp).max(0);

        let mut reward = 0.020 * (dmg_dealt as f32)
            + 1.000 * (phase_breaks as f32)
            - 0.015 * (wasted_block as f32)
            - 0.120 * (hp_lost as f32);
        if ended_turn {
            reward -= 0.040;
            let had_playable = pre_mask[..HAND_ACTION_COUNT].iter().any(|&b| b);
            if had_playable && rem_energy > 0 {
                reward -= 0.250 * (rem_energy as f32);
            }
        }
        if used_potion && !is_boss {
            reward -= if is_elite {
                0.25
            } else if pre_hp_ratio >= 0.50 {
                1.50
            } else {
                0.85
            };
        }

        self.prev_player_hp = curr_hp;
        self.prev_enemy_hp = curr_enemy_hp;
        self.prev_test_subject_respawns = curr_ts_respawns;

        let truncated = !combat_over && self.current_turn >= MAX_TURNS_PER_COMBAT;
        if truncated {
            reward -= 2.0;
            let rec = (
                self.idx,
                i32::from(self.current_turn) & 0xFF,
                self.combats_won & 0xFF,
                self.floors_reached & 0xFF,
                0,
                curr_hp,
                max_hp,
                curr_enemy_hp,
                false,
            );
            self.reset_episode(vocab, catalog);
            self.write_obs_and_mask(vocab, out_obs, out_mask);
            return (reward, 1.0, Some(rec));
        }

        if combat_over {
            if !won {
                reward -= if is_boss { 5.0 } else { 2.0 };
                let rec = (
                    self.idx,
                    i32::from(self.current_turn) & 0xFF,
                    self.combats_won & 0xFF,
                    self.floors_reached & 0xFF,
                    0,
                    curr_hp,
                    max_hp,
                    curr_enemy_hp,
                    false,
                );
                self.reset_episode(vocab, catalog);
                self.write_obs_and_mask(vocab, out_obs, out_mask);
                return (reward, 1.0, Some(rec));
            }

            self.combats_won += 1;
            let hp_ratio = (curr_hp as f32) / (max_hp as f32);
            reward += 0.60 + 0.80 * hp_ratio;

            if is_boss && !is_first_double_boss {
                reward += match act_idx_1based {
                    1 => 5.0,
                    2 => 8.0,
                    _ => 15.0,
                };
            } else if is_first_double_boss {
                reward += 6.0;
            }

            let mut rm = self.rm.take().unwrap();
            reconcile_run_manager_combat_end(&mut rm);
            self.floors_reached = self.floors_reached.max(rm.run_state.csharp_total_floor());

            if rm.is_over() && rm.run_state.player_won {
                let final_hp = rm.run_state.current_hp.max(0);
                let final_max_hp = rm.run_state.max_hp.max(1);
                let rec = (
                    self.idx,
                    i32::from(self.current_turn) & 0xFF,
                    self.combats_won & 0xFF,
                    self.floors_reached & 0xFF,
                    0,
                    final_hp,
                    final_max_hp,
                    0,
                    true,
                );
                self.reset_episode(vocab, catalog);
                self.write_obs_and_mask(vocab, out_obs, out_mask);
                return (reward, 1.0, Some(rec));
            }

            if self.advance_macro_until_combat(&mut rm, vocab) {
                if let Some(c) = rm.combat.as_ref() {
                    self.sync_combat_trackers(c);
                }
                self.rm = Some(rm);
                self.write_obs_and_mask(vocab, out_obs, out_mask);
                return (reward, 0.0, None);
            }

            let run_won = rm.run_state.player_won;
            if !run_won {
                reward -= 2.0;
            }
            let final_hp = rm.run_state.current_hp.max(0);
            let final_max_hp = rm.run_state.max_hp.max(1);
            let rec = (
                self.idx,
                i32::from(self.current_turn) & 0xFF,
                self.combats_won & 0xFF,
                self.floors_reached & 0xFF,
                0,
                final_hp,
                final_max_hp,
                0,
                run_won,
            );
            self.reset_episode(vocab, catalog);
            self.write_obs_and_mask(vocab, out_obs, out_mask);
            return (reward, 1.0, Some(rec));
        }

        self.write_obs_and_mask(vocab, out_obs, out_mask);
        (reward, 0.0, None)
    }
}

#[pyclass(name = "VecCombatV11Env", module = "sts2_rs_em")]
pub struct PyVecCombatV11Env {
    num_envs: usize,
    vocab: Arc<MindVocab>,
    catalog: Arc<ArenaCatalog>,
    workers: Vec<SingleCombatWorker>,
}

impl std::fmt::Debug for PyVecCombatV11Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PyVecCombatV11Env")
            .field("num_envs", &self.num_envs)
            .finish_non_exhaustive()
    }
}

#[pymethods]
impl PyVecCombatV11Env {
    #[new]
    #[pyo3(signature = (
        num_envs,
        base_seed = 42,
        mode = "arena",
        character = "ironclad",
        ascension = 0,
        normal_potion_guard = true,
        macro_card_eps = 0.0,
        macro_engine_eps = 0.0,
        vocab_manifest_path = None,
        model_meta_path = None,
    ))]
    pub fn new(
        num_envs: usize,
        base_seed: i32,
        mode: &str,
        character: &str,
        ascension: u8,
        normal_potion_guard: bool,
        macro_card_eps: f32,
        macro_engine_eps: f32,
        vocab_manifest_path: Option<&str>,
        model_meta_path: Option<&str>,
    ) -> PyResult<Self> {
        if num_envs == 0 {
            return Err(PyValueError::new_err("num_envs must be >= 1"));
        }
        let env_mode = match mode.trim().to_ascii_lowercase().as_str() {
            "arena" => EnvMode::Arena,
            "full_run" => EnvMode::FullRun,
            other => {
                return Err(PyValueError::new_err(format!(
                    "Unsupported mode {other:?}; expected 'arena' or 'full_run'"
                )))
            }
        };
        let char_spec = CharSpec::parse(character).map_err(PyValueError::new_err)?;
        let asc = ascension.min(10);

        card_dispatch::ensure_installed();
        sts2_content::relics::dispatch::ensure_installed();
        sts2_content::potions::dispatch::ensure_installed();

        let vocab = MindVocab::load_or_default(vocab_manifest_path, model_meta_path)
            .map_err(PyRuntimeError::new_err)?;
        let catalog = Arc::new(ArenaCatalog::build());

        let workers = (0..num_envs)
            .map(|idx| {
                SingleCombatWorker::new(
                    idx,
                    base_seed,
                    env_mode,
                    char_spec,
                    asc,
                    normal_potion_guard,
                    macro_card_eps.clamp(0.0, 1.0),
                    macro_engine_eps.clamp(0.0, 1.0),
                )
            })
            .collect();

        Ok(Self {
            num_envs,
            vocab,
            catalog,
            workers,
        })
    }

    #[getter]
    pub fn num_envs(&self) -> usize {
        self.num_envs
    }

    #[getter]
    pub fn obs_dim(&self) -> usize {
        OBS_DIM_V11
    }

    #[getter]
    pub fn action_dim(&self) -> usize {
        ACTION_DIM
    }

    /// Parallel reset of all `N` workers directly into pre-allocated NumPy buffers.
    pub fn reset_into(&mut self, py: Python<'_>, obs_ptr: usize, mask_ptr: usize) -> PyResult<()> {
        if obs_ptr == 0 || mask_ptr == 0 {
            return Err(PyValueError::new_err("Null output buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let catalog = Arc::clone(&self.catalog);
        let workers = &mut self.workers;

        py.allow_threads(move || {
            let obs_slice =
                unsafe { std::slice::from_raw_parts_mut(obs_ptr as *mut [f32; OBS_DIM_V11], n) };
            let mask_slice =
                unsafe { std::slice::from_raw_parts_mut(mask_ptr as *mut [bool; ACTION_DIM], n) };

            workers
                .par_iter_mut()
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .for_each(|((w, obs_row), mask_row)| {
                    w.reset_episode(&vocab, &catalog);
                    w.write_obs_and_mask(&vocab, obs_row, mask_row);
                });
        });
        Ok(())
    }

    /// Parallel step of all `N` workers directly into pre-allocated NumPy buffers.
    /// Returns terminal metadata tuples ONLY for workers whose episode ended on this step.
    pub fn step_into(
        &mut self,
        py: Python<'_>,
        actions_ptr: usize,
        obs_ptr: usize,
        mask_ptr: usize,
        rewards_ptr: usize,
        dones_ptr: usize,
    ) -> PyResult<Vec<DoneRecord>> {
        if actions_ptr == 0
            || obs_ptr == 0
            || mask_ptr == 0
            || rewards_ptr == 0
            || dones_ptr == 0
        {
            return Err(PyValueError::new_err("Null input/output buffer pointer"));
        }
        let n = self.num_envs;
        let vocab = Arc::clone(&self.vocab);
        let catalog = Arc::clone(&self.catalog);
        let workers = &mut self.workers;

        let done_records: Vec<DoneRecord> = py.allow_threads(move || {
            let act_slice = unsafe { std::slice::from_raw_parts(actions_ptr as *const i32, n) };
            let obs_slice =
                unsafe { std::slice::from_raw_parts_mut(obs_ptr as *mut [f32; OBS_DIM_V11], n) };
            let mask_slice =
                unsafe { std::slice::from_raw_parts_mut(mask_ptr as *mut [bool; ACTION_DIM], n) };
            let rew_slice = unsafe { std::slice::from_raw_parts_mut(rewards_ptr as *mut f32, n) };
            let done_slice = unsafe { std::slice::from_raw_parts_mut(dones_ptr as *mut f32, n) };

            workers
                .par_iter_mut()
                .zip(act_slice.par_iter())
                .zip(obs_slice.par_iter_mut())
                .zip(mask_slice.par_iter_mut())
                .zip(rew_slice.par_iter_mut())
                .zip(done_slice.par_iter_mut())
                .filter_map(|(((((w, &act), obs_row), mask_row), rew_out), done_out)| {
                    let (r, d, done_rec) = w.step_one(act, &vocab, &catalog, obs_row, mask_row);
                    *rew_out = r;
                    *done_out = d;
                    done_rec
                })
                .collect()
        });
        Ok(done_records)
    }
}

// ============================================================================
// V12.5 Asymmetric Critic: Privileged Combat Value Features (48 floats)
// ============================================================================
pub(crate) const COMBAT_PRIV_DIM_V12: usize = 48;

pub(crate) fn encode_combat_priv_v12(
    state: &CombatState,
    vocab: &MindVocab,
    out: &mut [f32; COMBAT_PRIV_DIM_V12],
) {
    out.fill(0.0);
    let draw = &state.player.draw;
    let dlen = draw.len();
    // Exact ordered draw pile: first 6 slots (0..6) + last 6 slots reversed (6..12)
    for i in 0..6usize {
        if let Some(&uid) = draw.get(i) {
            if let Some(c) = card_by_uid(&state.cards, uid) {
                let cm = vocab.card_meta(c.card_id);
                out[i] = cm.vocab_id as f32;
                out[12 + i] = if c.upgraded { 1.0 } else { 0.0 };
                out[24 + i] = (card_resolved_cost(state, c, &cm) as f32 / 5.0).clamp(-0.2, 2.0);
            }
        }
        if i < dlen {
            let uid = draw[dlen - 1 - i];
            if let Some(c) = card_by_uid(&state.cards, uid) {
                let cm = vocab.card_meta(c.card_id);
                out[6 + i] = cm.vocab_id as f32;
                out[18 + i] = if c.upgraded { 1.0 } else { 0.0 };
                out[30 + i] = (card_resolved_cost(state, c, &cm) as f32 / 5.0).clamp(-0.2, 2.0);
            }
        }
    }
    out[45] = (state.player.draw.len() as f32 / 30.0).clamp(0.0, 5.0);
    out[46] = (state.player.discard.len() as f32 / 30.0).clamp(0.0, 5.0);
    out[47] = (state.player.exhaust.len() as f32 / 30.0).clamp(0.0, 5.0);
}

// ============================================================================
// V13 Engine-Computed Zero-Leakage Dry-Run Public Consequences (60 x 16)
// ============================================================================

#[inline]
fn enemy_vw_sum(state: &CombatState, c: &Creature) -> i32 {
    let mut s = 0i32;
    for &puid in &c.powers {
        if let Some(p) = state.powers.get_by_id(puid.0) {
            if matches!(p.kind, PowerKind::Vulnerable | PowerKind::Weak) {
                s = s.saturating_add(p.amount);
            }
        }
    }
    s
}

fn pick_deterministic_dry_run_choice(state: &CombatState, pc: &PendingChoice) -> SmallVec<[u8; 4]> {
    if pc.options.is_empty() || pc.picked.len() >= usize::from(pc.min_select) {
        return SmallVec::new();
    }
    let is_negative_pick = matches!(
        pc.kind,
        ChoiceKind::ExhaustFromHand
            | ChoiceKind::DiscardFromHand
            | ChoiceKind::DiscardFromHandAndDraw
    );
    let mut best_idx: Option<u8> = None;
    let mut best_score: i32 = i32::MIN;
    for (i, opt) in pc.options.iter().enumerate() {
        let Ok(opt_u8) = u8::try_from(i) else {
            break;
        };
        if pc.picked.contains(&opt_u8) {
            continue;
        }
        let card = materialize_choice_option_card(state, opt);
        let is_bad = matches!(card.card_type, CardType::Status | CardType::Curse);
        let is_starter = matches!(
            card.card_id,
            CardId::StrikeIronclad | CardId::DefendIronclad
        );
        let base_cost = i32::from(card.cost.base().max(0));
        let score = if is_negative_pick {
            if is_bad {
                1000 - base_cost
            } else if is_starter {
                500 - base_cost
            } else {
                100 - base_cost - if card.upgraded { 20 } else { 0 }
            }
        } else if pc.kind == ChoiceKind::UpgradeInHand {
            let upg_bonus = if card.upgraded { -1000 } else { 200 };
            upg_bonus + base_cost * 20 - if is_starter { 50 } else { 0 }
        } else {
            (if is_bad { -1000 } else { 200 })
                + base_cost * 20
                + if card.upgraded { 30 } else { 0 }
                - if is_starter { 40 } else { 0 }
        };
        if score > best_score {
            best_score = score;
            best_idx = Some(opt_u8);
        }
    }
    match best_idx {
        Some(idx) => smallvec![idx],
        None => SmallVec::new(),
    }
}

/// Beneficial/non-debuff player power stacks EXCLUDING Strength and Dexterity.
#[inline]
fn beneficial_other_player_power_stacks(state: &CombatState, vocab: &MindVocab) -> i32 {
    let mut sum = 0i32;
    for uid in merged_player_powers(state) {
        let Some(p) = state.powers.get_by_id(uid.0) else {
            continue;
        };
        if matches!(p.kind, PowerKind::Strength | PowerKind::Dexterity) {
            continue;
        }
        let pm = vocab.power_meta(p.kind);
        let is_debuff = if p.amount > 0 {
            pm.debuff_pos
        } else if p.amount < 0 {
            pm.debuff_neg
        } else {
            pm.debuff_zero
        };
        if is_debuff {
            continue;
        }
        let stacks = if p.amount > 0 {
            p.amount
        } else if p.amount == 0 {
            1
        } else {
            0
        };
        sum = sum.saturating_add(stacks);
    }
    sum
}

#[inline]
fn player_has_no_draw(state: &CombatState) -> bool {
    merged_player_powers(state).into_iter().any(|uid| {
        state
            .powers
            .get_by_id(uid.0)
            .is_some_and(|p| p.kind == PowerKind::NoDraw)
    })
}

/// Count of non-basic, non-Status/Curse cards remaining in hand + draw_pile + discard_pile.
#[inline]
fn count_non_basic_deck_cards(state: &CombatState, vocab: &MindVocab) -> i32 {
    let mut cnt = 0i32;
    for &uid in state
        .player
        .hand
        .iter()
        .chain(state.player.draw.iter())
        .chain(state.player.discard.iter())
    {
        let Some(card) = card_by_uid(&state.cards, uid) else {
            continue;
        };
        if matches!(card.card_type, CardType::Status | CardType::Curse) {
            continue;
        }
        if vocab.card_meta(card.card_id).is_basic_strike_or_defend {
            continue;
        }
        cnt += 1;
    }
    cnt
}

/// Sum of positive `Strength` + beneficial enemy power stacks and sum of `c.block.max(0)`
/// across alive, non-removed enemies.
#[inline]
fn alive_enemy_beneficial_powers_and_block(state: &CombatState, vocab: &MindVocab) -> (i32, i32) {
    let mut ben_pw = 0i32;
    let mut total_blk = 0i32;
    for &uid in &state.enemy_uids {
        if state.is_removed_corpse(uid) {
            continue;
        }
        let Some(c) = creature_by_id(&state.creatures, uid.0) else {
            continue;
        };
        if c.current_hp <= 0 || c.is_beaten_sentinel() {
            continue;
        }
        total_blk = total_blk.saturating_add(c.block.max(0));
        for &puid in &c.powers {
            let Some(p) = state.powers.get_by_id(puid.0) else {
                continue;
            };
            if p.kind == PowerKind::Strength {
                if p.amount > 0 {
                    ben_pw = ben_pw.saturating_add(p.amount);
                }
                continue;
            }
            if p.kind == PowerKind::Dexterity {
                if p.amount > 0 {
                    ben_pw = ben_pw.saturating_add(p.amount);
                }
                continue;
            }
            let pm = vocab.power_meta(p.kind);
            let is_debuff = if p.amount > 0 {
                pm.debuff_pos
            } else if p.amount < 0 {
                pm.debuff_neg
            } else {
                pm.debuff_zero
            };
            if is_debuff {
                continue;
            }
            let stacks = if p.amount > 0 {
                p.amount
            } else if p.amount == 0 {
                1
            } else {
                0
            };
            ben_pw = ben_pw.saturating_add(stacks);
        }
    }
    (ben_pw, total_blk)
}

/// Count of unique playable hand slots (`h in 0..10` with any legal target) from `mask`.
#[inline]
fn count_playable_hand_slots_from_mask(mask: &[bool; ACTION_DIM]) -> i32 {
    let mut cnt = 0i32;
    for h in 0..MAX_HAND_SLOTS {
        let base = HAND_ACTION_OFFSET + h * TARGETS_PER_SLOT;
        if mask[base..base + TARGETS_PER_SLOT].iter().any(|&b| b) {
            cnt += 1;
        }
    }
    cnt
}

/// Count of unique playable hand slots on a post-play simulated `&CombatState`,
/// matching the exact hand legality & duplicate-suppression semantics of `encode_combat_v11_and_mask`.
#[inline]
fn count_sim_playable_hand_cards(state: &CombatState, vocab: &MindVocab) -> i32 {
    if state.is_over || state.pending_choice.is_some() {
        return 0;
    }
    let legal = core_legal_actions(state);
    let compacted = compacted_enemies_view(state);
    let mut stable_to_compacted = [None; 32];
    for (comp_idx, &(stable_idx, _)) in compacted.iter().enumerate() {
        if stable_idx < stable_to_compacted.len() {
            stable_to_compacted[stable_idx] = Some(comp_idx);
        }
    }
    let mut slot_legal = [false; MAX_HAND_SLOTS];
    for act in &legal {
        if let Action::PlayCard { hand_index, target } = *act {
            let h = usize::from(hand_index);
            if h < MAX_HAND_SLOTS && !slot_legal[h] && !is_duplicate_hand_card(state, vocab, h) {
                let target_ok = match target {
                    None => true,
                    Some(st) => stable_to_compacted
                        .get(usize::from(st))
                        .and_then(|&x| x)
                        .is_some_and(|e| e < MAX_ACTION_ENEMY_TARGETS),
                };
                if target_ok {
                    slot_legal[h] = true;
                }
            }
        }
    }
    slot_legal.iter().filter(|&&b| b).count() as i32
}

/// Total player debuff stacks (mirroring `beneficial_other_player_power_stacks` vocab classification).
#[inline]
fn player_debuff_stacks(state: &CombatState, vocab: &MindVocab) -> i32 {
    let mut sum = 0i32;
    for uid in merged_player_powers(state) {
        let Some(p) = state.powers.get_by_id(uid.0) else {
            continue;
        };
        let pm = vocab.power_meta(p.kind);
        let is_debuff = if p.amount > 0 {
            pm.debuff_pos
        } else if p.amount < 0 {
            pm.debuff_neg
        } else {
            pm.debuff_zero
        };
        if !is_debuff {
            continue;
        }
        let stacks = if p.amount != 0 {
            p.amount.saturating_abs()
        } else {
            1
        };
        sum = sum.saturating_add(stacks);
    }
    sum
}

/// Count of `Status` and `Curse` cards across hand + draw_pile + discard_pile.
#[inline]
fn count_status_curse_cards(state: &CombatState) -> i32 {
    let mut cnt = 0i32;
    for &uid in state
        .player
        .hand
        .iter()
        .chain(state.player.draw.iter())
        .chain(state.player.discard.iter())
    {
        if let Some(card) = card_by_uid(&state.cards, uid) {
            if matches!(card.card_type, CardType::Status | CardType::Curse) {
                cnt += 1;
            }
        }
    }
    cnt
}

/// Computes zero-leakage post-play public deltas `[60, 24]` for all legal hand actions `0..59`.
/// Uses `sts2_core::blindfold::blindfold_root` seeded strictly from public state BEFORE `core_apply`
/// so unknown draw-pile order and RNG cursors cannot leak into actor features.
pub fn compute_dry_run_consequences_v13(
    state: &CombatState,
    vocab: &MindVocab,
    mask: &[bool; ACTION_DIM],
    out: &mut [[f32; DRY_RUN_FEAT_DIM_V13]; HAND_ACTION_COUNT],
) -> u64 {
    for row in out.iter_mut() {
        row.fill(0.0);
    }
    if state.pending_choice.is_some() || state.is_over {
        return 0;
    }
    if !mask[..HAND_ACTION_COUNT].iter().any(|&b| b) {
        return 0;
    }

    let pre_hp = state.player.current_hp.max(0);
    let pre_max_hp = state.player.max_hp.max(1);
    let pre_blk = state.player.block.max(0);
    let pre_eng = state.player.energy.max(0);
    let pre_hand = state.player.hand.len() as i32;
    let pre_exh = state.player.exhaust.len() as i32;
    let pre_disc = state.player.discard.len() as i32;
    let pre_inc = total_incoming_attack_damage(state);
    let pre_unblk = (pre_inc - pre_blk).max(0);
    let pre_str = state.player_power_amount(PowerKind::Strength);
    let pre_dex = state.player_power_amount(PowerKind::Dexterity);
    let pre_other_pw = beneficial_other_player_power_stacks(state, vocab);
    let pre_max_eng = effective_max_energy(state);
    let pre_non_basic = count_non_basic_deck_cards(state, vocab);
    let (pre_enemy_ben_pw, pre_enemy_blk) = alive_enemy_beneficial_powers_and_block(state, vocab);
    let pre_playable_cnt = count_playable_hand_slots_from_mask(mask);
    let pre_p_debuffs = player_debuff_stacks(state, vocab);
    let pre_status_curse = count_status_curse_cards(state);

    let compacted = compacted_enemies_view(state);
    let mut pre_enemy_hp = [0i32; MAX_ACTION_ENEMY_TARGETS];
    let mut pre_enemy_alive = [false; MAX_ACTION_ENEMY_TARGETS];
    let mut pre_total_e_hp = 0i32;
    let mut pre_alive_cnt = 0i32;
    let mut pre_total_vw = 0i32;

    for (slot_idx, &(_st, uid)) in compacted.iter().enumerate() {
        if let Some(c) = creature_by_id(&state.creatures, uid.0) {
            let alive = c.current_hp > 0 && !c.is_beaten_sentinel();
            let hp = c.current_hp.max(0);
            if alive {
                pre_total_e_hp = pre_total_e_hp.saturating_add(hp);
                pre_alive_cnt += 1;
                pre_total_vw = pre_total_vw.saturating_add(enemy_vw_sum(state, c));
            }
            if slot_idx < MAX_ACTION_ENEMY_TARGETS {
                pre_enemy_hp[slot_idx] = hp;
                pre_enemy_alive[slot_idx] = alive;
            }
        }
    }

    let cards_played_turn: u32 = state.player.cards_played_this_turn.iter().sum();
    let mut pub_seed: u64 = 0xD12B_0013_A5A5_5A5Au64;
    for v in [
        u64::from(state.turn_number()),
        u64::from(cards_played_turn),
        pre_hp as u64,
        pre_blk as u64,
        pre_eng as u64,
        pre_hand as u64,
        pre_exh as u64,
        pre_disc as u64,
        pre_total_e_hp as u64,
        compacted.len() as u64,
    ] {
        pub_seed = sts2_core::run_rng_set::splitmix64(pub_seed ^ v);
    }

    let mut base_blind = state.clone();
    sts2_core::blindfold::blindfold_root(&mut base_blind, pub_seed);

    let mut panic_count = 0u64;
    let mut prev_equiv_slot: [Option<usize>; MAX_HAND_SLOTS] = [None; MAX_HAND_SLOTS];
    for h in 0..MAX_HAND_SLOTS {
        let Some(&uid) = state.player.hand.get(h) else {
            continue;
        };
        let Some(card) = card_by_uid(&state.cards, uid) else {
            continue;
        };
        for p in 0..h {
            if let Some(&p_uid) = state.player.hand.get(p) {
                if let Some(p_card) = card_by_uid(&state.cards, p_uid) {
                    if are_equivalent_cards_in_state(state, vocab, p_card, card) {
                        prev_equiv_slot[h] = Some(p);
                        break;
                    }
                }
            }
        }
    }

    for a in 0..HAND_ACTION_COUNT {
        if !mask[a] {
            continue;
        }
        let hand_idx = a / TARGETS_PER_SLOT;
        let t_slot = a % TARGETS_PER_SLOT;
        if let Some(prev_h) = prev_equiv_slot[hand_idx] {
            let prev_a = prev_h * TARGETS_PER_SLOT + t_slot;
            if mask[prev_a] {
                out[a] = out[prev_a];
                continue;
            }
        }
        let target = if t_slot == 0 {
            None
        } else {
            compacted.get(t_slot - 1).map(|&(st, _)| st as u8)
        };

        let mut sim = base_blind.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> [f32; DRY_RUN_FEAT_DIM_V13] {
            let _ = core_apply(
                &mut sim,
                Action::PlayCard {
                    hand_index: hand_idx as u8,
                    target,
                },
            );
            drain_auto_choices(&mut sim, vocab);
            let opens_choice = if sim.pending_choice.is_some() {
                1.0f32
            } else {
                0.0f32
            };
            for _ in 0..4 {
                if sim.is_over {
                    break;
                }
                let Some(pc) = sim.pending_choice.clone() else {
                    break;
                };
                let sel = pick_deterministic_dry_run_choice(&sim, &pc);
                let _ = core_apply(&mut sim, Action::ResolveChoice { selection: sel });
                drain_auto_choices(&mut sim, vocab);
            }

            let sim_hp = sim.player.current_hp.max(0);
            let sim_blk = sim.player.block.max(0);
            let sim_eng = sim.player.energy.max(0);
            let sim_hand = sim.player.hand.len() as i32;
            let sim_exh = sim.player.exhaust.len() as i32;
            let sim_disc = sim.player.discard.len() as i32;
            let sim_inc = total_incoming_attack_damage(&sim);
            let sim_unblk = (sim_inc - sim_blk).max(0);
            let sim_str = sim.player_power_amount(PowerKind::Strength);
            let sim_dex = sim.player_power_amount(PowerKind::Dexterity);
            let sim_other_pw = beneficial_other_player_power_stacks(&sim, vocab);
            let sim_max_eng = effective_max_energy(&sim);
            let no_draw_after = if player_has_no_draw(&sim) { 1.0f32 } else { 0.0f32 };
            let sim_non_basic = count_non_basic_deck_cards(&sim, vocab);
            let (sim_enemy_ben_pw, sim_enemy_blk) =
                alive_enemy_beneficial_powers_and_block(&sim, vocab);
            let sim_playable_cnt = count_sim_playable_hand_cards(&sim, vocab);
            let sim_p_debuffs = player_debuff_stacks(&sim, vocab);
            let sim_status_curse = count_status_curse_cards(&sim);

            let mut sim_total_e_hp = 0i32;
            let mut sim_alive_cnt = 0i32;
            let mut sim_total_vw = 0i32;
            for &uid in &sim.enemy_uids {
                if sim.is_removed_corpse(uid) {
                    continue;
                }
                if let Some(c) = creature_by_id(&sim.creatures, uid.0) {
                    if c.current_hp > 0 && !c.is_beaten_sentinel() {
                        sim_total_e_hp = sim_total_e_hp.saturating_add(c.current_hp.max(0));
                        sim_alive_cnt += 1;
                        sim_total_vw = sim_total_vw.saturating_add(enemy_vw_sum(&sim, c));
                    }
                }
            }

            let mut target_dmg = 0i32;
            let mut target_killed = false;
            if t_slot > 0 && t_slot <= MAX_ACTION_ENEMY_TARGETS {
                let s_idx = t_slot - 1;
                if let Some(&(_st, uid)) = compacted.get(s_idx) {
                    let post_hp = if sim.is_removed_corpse(uid) {
                        0
                    } else {
                        creature_by_id(&sim.creatures, uid.0).map_or(0, |c| {
                            if c.is_beaten_sentinel() {
                                0
                            } else {
                                c.current_hp.max(0)
                            }
                        })
                    };
                    target_dmg = (pre_enemy_hp[s_idx] - post_hp).max(0);
                    let post_alive = !sim.is_removed_corpse(uid)
                        && creature_by_id(&sim.creatures, uid.0)
                            .is_some_and(|c| c.current_hp > 0 && !c.is_beaten_sentinel());
                    target_killed = pre_enemy_alive[s_idx] && !post_alive;
                }
            }

            let total_e_dmg = (pre_total_e_hp - sim_total_e_hp).max(0);
            let enemies_killed = (pre_alive_cnt - sim_alive_cnt).max(0);
            let delta_str_dex = (sim_str - pre_str) + (sim_dex - pre_dex);
            let delta_vw = sim_total_vw - pre_total_vw;

            [
                1.0,
                clamp_scalar((sim_hp - pre_hp) as f32 / 20.0, -3.0, 3.0),
                clamp_scalar((sim_blk - pre_blk) as f32 / 30.0, -2.0, 5.0),
                clamp_scalar((sim_eng - pre_eng) as f32 / 5.0, -2.0, 3.0),
                clamp_scalar((sim_hand - pre_hand) as f32 / 5.0, -3.0, 3.0),
                clamp_scalar((sim_exh - pre_exh) as f32 / 5.0, -2.0, 3.0),
                clamp_scalar((sim_disc - pre_disc) as f32 / 5.0, -2.0, 3.0),
                clamp_scalar((pre_unblk - sim_unblk) as f32 / 30.0, -3.0, 3.0),
                clamp_scalar((sim_hp - sim_unblk) as f32 / (pre_max_hp as f32), -2.0, 2.0),
                clamp_scalar(target_dmg as f32 / 30.0, 0.0, 5.0),
                if target_killed { 1.0 } else { 0.0 },
                clamp_scalar(total_e_dmg as f32 / 30.0, 0.0, 6.0),
                clamp_scalar(enemies_killed as f32 / 3.0, 0.0, 2.0),
                clamp_scalar(delta_str_dex as f32 / 5.0, -2.0, 3.0),
                clamp_scalar(delta_vw as f32 / 5.0, -2.0, 3.0),
                opens_choice,
                clamp_scalar((sim_other_pw - pre_other_pw) as f32 / 3.0, -1.0, 1.0),
                clamp_scalar((sim_max_eng - pre_max_eng) as f32 / 2.0, -1.0, 1.0),
                no_draw_after,
                clamp_scalar((sim_non_basic - pre_non_basic) as f32 / 4.0, -1.0, 1.0),
                clamp_scalar(
                    (sim_enemy_ben_pw - pre_enemy_ben_pw) as f32 / 4.0,
                    -2.0,
                    3.0,
                ),
                clamp_scalar((sim_enemy_blk - pre_enemy_blk) as f32 / 20.0, -2.0, 3.0),
                clamp_scalar(
                    (sim_playable_cnt - pre_playable_cnt) as f32 / 5.0,
                    -3.0,
                    3.0,
                ),
                clamp_scalar(
                    ((sim_p_debuffs - pre_p_debuffs) + (sim_status_curse - pre_status_curse))
                        as f32
                        / 3.0,
                    -2.0,
                    3.0,
                ),
            ]
        }));

        match res {
            Ok(feat) => out[a] = feat,
            Err(_) => {
                panic_count += 1;
                out[a].fill(0.0);
            }
        }
    }

    panic_count
}

#[pyfunction]
#[pyo3(signature = (rm, normal_potion_guard = true))]
pub fn mind_dry_run_combat_v13(
    rm: &PyRunManager,
    normal_potion_guard: bool,
) -> PyResult<(Vec<f32>, u64)> {
    let vocab = MindVocab::load_or_default(None, None).map_err(PyRuntimeError::new_err)?;
    let combat = rm
        .inner
        .combat
        .as_ref()
        .ok_or_else(|| PyRuntimeError::new_err("RunManager has no active combat"))?;
    let ctx = RunContextView::from_run_manager(&rm.inner);
    let mut obs = [0.0f32; OBS_DIM_V11];
    let mut mask = [false; ACTION_DIM];
    encode_combat_v11_and_mask(
        combat,
        &ctx,
        &vocab,
        normal_potion_guard,
        &mut obs,
        &mut mask,
    )
    .map_err(PyValueError::new_err)?;
    let mut dry = [[0.0f32; DRY_RUN_FEAT_DIM_V13]; HAND_ACTION_COUNT];
    let panics = compute_dry_run_consequences_v13(combat, &vocab, &mask, &mut dry);
    let mut flat = Vec::with_capacity(HAND_ACTION_COUNT * DRY_RUN_FEAT_DIM_V13);
    for row in &dry {
        flat.extend_from_slice(row);
    }
    Ok((flat, panics))
}
