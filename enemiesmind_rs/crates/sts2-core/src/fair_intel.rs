//! Fair-intelligence run memory (`Option 1 — Strictly 0 Cheat`) and per-combat telemetry
//! for `EnemiesMind`.
//!
//! [`FairIntelMemory`] records ONLY information publicly observable by enemies during combat:
//! - Cards actually played by the player (`(CardId, upgraded) -> play count`).
//! - Relics that visibly triggered/activated during combat (`RelicId -> trigger count`).
//!
//! **Zero-Cheat Invariant:** This module MUST NEVER read `draw_pile`, unplayed `hand`,
//! or unseen `RunState::master_deck` / `RunState::relics`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::cards::{self, Card, CardEnchantments, CardId, CardType, EnchantmentId, TargetType};
use crate::dotnet_rng::Rng;
use crate::potions::CharacterId;
use crate::run_manager::RunManager;
use crate::run_rng_set::{outcome_stream_seed_u64, splitmix64, LEGACY_RNG_SALT};
use crate::{CardEnergyCost, CombatState, GameVersion, RelicId, RelicKind};

/// Distinct splitmix64 salt for FairIntel belief draw-pile reconstruction.
const FAIR_INTEL_BELIEF_PILE_SALT: u64 = 0xE11E_51D0_BEEF_0001;

/// Distinct splitmix64 salt for FairIntel belief combat-RNG reseeding.
const FAIR_INTEL_BELIEF_STREAM_SALT: u64 = 0xE11E_51D0_BEEF_0002;

/// Strictly zero-cheat enemy intelligence memory accumulated across a single run.
///
/// Automatically initialized empty at Floor 1 (`RunState::default` / `RunManager::build`),
/// copied into each `CombatState` on combat entry, updated only by observable player card
/// plays and relic activations, and flushed back to `RunState` on combat exit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FairIntelMemory {
    /// Cards observed being played by the player: `(card_id, upgraded) -> total play count`.
    pub seen_cards: BTreeMap<(CardId, bool), u32>,
    /// Card enchantments strictly observed when a card is played in combat:
    /// `(card_id, upgraded) -> set of observed EnchantmentIds`.
    pub seen_card_enchantments: BTreeMap<(CardId, bool), BTreeSet<EnchantmentId>>,
    /// Count of observed plays where `(card_id, upgraded)` carried at least one enchantment.
    pub seen_enchanted_card_plays: BTreeMap<(CardId, bool), u32>,
    /// Player relics observed visibly activating/triggering: `relic_id -> trigger count`.
    pub seen_relics: BTreeMap<RelicId, u32>,
    /// Total observed card plays across the run.
    pub total_card_plays: u32,
    /// Total observed plays of enchanted cards across the run.
    pub total_enchanted_card_plays: u32,
    /// Total observed relic triggers across the run.
    pub total_relic_triggers: u32,
}

impl FairIntelMemory {
    /// Construct an empty memory (Floor 1 hard reset).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hard-reset all observed intel.
    pub fn clear(&mut self) {
        self.seen_cards.clear();
        self.seen_card_enchantments.clear();
        self.seen_enchanted_card_plays.clear();
        self.seen_relics.clear();
        self.total_card_plays = 0;
        self.total_enchanted_card_plays = 0;
        self.total_relic_triggers = 0;
    }

    /// Record a card that the player actually played in combat.
    pub fn record_card_play(&mut self, card_id: CardId, upgraded: bool) {
        let entry = self.seen_cards.entry((card_id, upgraded)).or_insert(0);
        *entry = entry.saturating_add(1);
        self.total_card_plays = self.total_card_plays.saturating_add(1);
    }

    /// Record a card play along with any enchantments visibly carried on that played card.
    /// Strictly zero-cheat: called ONLY on cards actually played in combat.
    pub fn record_card_play_with_enchantments(
        &mut self,
        card_id: CardId,
        upgraded: bool,
        enchantments: &CardEnchantments,
    ) {
        self.record_card_play(card_id, upgraded);
        if !enchantments.is_empty() {
            let set = self
                .seen_card_enchantments
                .entry((card_id, upgraded))
                .or_default();
            for &eid in enchantments.keys() {
                set.insert(eid);
            }
            let cnt = self
                .seen_enchanted_card_plays
                .entry((card_id, upgraded))
                .or_insert(0);
            *cnt = cnt.saturating_add(1);
            self.total_enchanted_card_plays = self.total_enchanted_card_plays.saturating_add(1);
        }
    }

    /// Number of distinct `(card_id, upgraded)` entries observed carrying an enchantment.
    #[must_use]
    pub fn unique_enchanted_cards_seen(&self) -> usize {
        self.seen_card_enchantments.len()
    }

    /// Whether `(card_id, upgraded)` has ever been observed played with an enchantment.
    #[must_use]
    pub fn has_seen_enchantment(&self, card_id: CardId, upgraded: bool) -> bool {
        self.seen_card_enchantments
            .get(&(card_id, upgraded))
            .is_some_and(|s| !s.is_empty())
    }

    /// Record a player relic that visibly triggered/activated in combat.
    pub fn record_relic_trigger(&mut self, relic_id: RelicId) {
        let entry = self.seen_relics.entry(relic_id).or_insert(0);
        *entry = entry.saturating_add(1);
        self.total_relic_triggers = self.total_relic_triggers.saturating_add(1);
    }

    /// Whether the memory contains zero observations.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen_cards.is_empty() && self.seen_relics.is_empty()
    }

    /// Number of distinct `(card_id, upgraded)` entries observed so far.
    #[must_use]
    pub fn unique_cards_seen(&self) -> usize {
        self.seen_cards.len()
    }

    /// Number of distinct relics observed triggering so far.
    #[must_use]
    pub fn unique_relics_seen(&self) -> usize {
        self.seen_relics.len()
    }

    /// Play count observed for a specific `(card_id, upgraded)` pair.
    #[must_use]
    pub fn card_count(&self, card_id: CardId, upgraded: bool) -> u32 {
        self.seen_cards.get(&(card_id, upgraded)).copied().unwrap_or(0)
    }

    /// Whether any version (upgraded or base) of `card_id` has been played.
    #[must_use]
    pub fn has_seen_card(&self, card_id: CardId) -> bool {
        self.card_count(card_id, false) > 0 || self.card_count(card_id, true) > 0
    }

    /// Trigger count observed for `relic_id`.
    #[must_use]
    pub fn relic_count(&self, relic_id: RelicId) -> u32 {
        self.seen_relics.get(&relic_id).copied().unwrap_or(0)
    }

    /// Whether `relic_id` has been observed triggering.
    #[must_use]
    pub fn has_seen_relic(&self, relic_id: RelicId) -> bool {
        self.relic_count(relic_id) > 0
    }
}

/// Per-combat telemetry captured at combat exit for benchmarking and RL reward shaping.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CombatTelemetry {
    pub floor: i64,
    pub act: u8,
    pub won: bool,
    /// Net player HP lost over the combat (`(start_hp - end_hp).max(0)`).
    pub player_hp_lost: i32,
    /// Total unblocked damage received during the combat.
    pub unblocked_damage_received: u32,
    /// Potions consumed by the player during this combat.
    pub potions_used: u16,
    /// Number of open (`>= 2` legal options) enemy AI decisions in this combat.
    pub enemy_decisions_count: u32,
}

fn fallback_basic_cards(character: Option<CharacterId>) -> [(CardId, bool); 2] {
    match character {
        Some(CharacterId::Silent) => [(CardId::StrikeSilent, false), (CardId::DefendSilent, false)],
        Some(CharacterId::Defect) => [(CardId::StrikeDefect, false), (CardId::DefendDefect, false)],
        Some(CharacterId::Regent) => [(CardId::StrikeRegent, false), (CardId::DefendRegent, false)],
        Some(CharacterId::Necrobinder) => [
            (CardId::StrikeNecrobinder, false),
            (CardId::DefendNecrobinder, false),
        ],
        _ => [
            (CardId::StrikeIronclad, false),
            (CardId::DefendIronclad, false),
        ],
    }
}

fn build_belief_card(card_id: CardId, upgraded: bool, version: GameVersion) -> Card {
    if let Some(mut c) = crate::build_card_for_version(card_id, upgraded, version) {
        c.normalize_for_version(version);
        return c;
    }
    // Minimal POD fallback if content card factory is unregistered (core-only tests).
    let is_defend = matches!(
        card_id,
        CardId::DefendIronclad
            | CardId::DefendSilent
            | CardId::DefendDefect
            | CardId::DefendRegent
            | CardId::DefendNecrobinder
    );
    let mut c = Card {
        card_id,
        cost: CardEnergyCost::new(1),
        card_type: if is_defend {
            CardType::Skill
        } else {
            CardType::Attack
        },
        target_type: if is_defend {
            TargetType::Self_
        } else {
            TargetType::Enemy
        },
        upgraded,
        base_damage: if is_defend {
            0
        } else if upgraded {
            9
        } else {
            6
        },
        base_block: if is_defend {
            if upgraded {
                8
            } else {
                5
            }
        } else {
            0
        },
        ..Card::pod_defaults()
    };
    c.normalize_for_version(version);
    c
}

/// Strictly zero-cheat FairIntel belief reconstruction for a cloned [`CombatState`].
///
/// **Zero-Cheat Invariant:**
/// - NEVER reads card identities or ordering in `state.player.draw` or `state.player.hand`.
/// - Reconstructs every hidden card slot in `draw` (and any unplayed retained `hand`) strictly
///   from [`FairIntelMemory::seen_cards`], weighted by observed play counts minus publicly visible
///   copies currently in `discard`/`exhaust`/`play`, matching the public pile counts, then shuffles
///   `draw` deterministically from `det_seed`.
/// - Filters `state.relics` strictly to relics observed in [`FairIntelMemory::seen_relics`] (plus
///   publicly visible max-energy relics once max energy > 3 or round > 1).
/// - Reseeds all hidden combat RNG streams (`state.run_rng` + `state.rng`) strictly from `det_seed`.
pub fn blindfold_fair_intel_combat(state: &mut CombatState, det_seed: u64) {
    let fi = state.fair_intel().cloned().unwrap_or_default();
    let version = state.game_version;
    let character = state.player.character;

    // 1. Count publicly visible cards in discard, exhaust, and play piles ONLY.
    //    NEVER inspect `state.player.draw` or `state.player.hand` card identities!
    let mut visible_counts: BTreeMap<(CardId, bool), u32> = BTreeMap::new();
    for &uid in state
        .player
        .discard
        .iter()
        .chain(state.player.exhaust.iter())
        .chain(state.player.play.iter())
    {
        if let Some(c) = state.cards.get(uid.0.get() as usize - 1) {
            *visible_counts.entry((c.card_id, c.upgraded)).or_insert(0) += 1;
        }
    }

    let draw_len = state.player.draw.len();
    let hand_len = state.player.hand.len();
    let total_deck_slots =
        draw_len + hand_len + state.player.discard.len() + state.player.exhaust.len() + state.player.play.len();

    // 2. Build weighted sampling pool strictly from `FairIntelMemory::seen_cards`.
    let mut pool_cards: Vec<(CardId, bool)> = Vec::new();
    let mut base_weights: Vec<f64> = Vec::new();
    let mut total_plays: u64 = 0;
    for (&(cid, upg), &cnt) in &fi.seen_cards {
        if cnt > 0 && crate::build_card_for_version(cid, upg, version).is_some() {
            pool_cards.push((cid, upg));
            base_weights.push(f64::from(cnt));
            total_plays = total_plays.saturating_add(u64::from(cnt));
        }
    }
    // If card factory isn't registered (core-only unit tests), still honor `fi.seen_cards`.
    if pool_cards.is_empty() && !fi.seen_cards.is_empty() {
        for (&(cid, upg), &cnt) in &fi.seen_cards {
            if cnt > 0 {
                pool_cards.push((cid, upg));
                base_weights.push(f64::from(cnt));
                total_plays = total_plays.saturating_add(u64::from(cnt));
            }
        }
    }
    // Fallback if FairIntelMemory has zero seen cards: generic starter Strike/Defend only.
    if pool_cards.is_empty() {
        for pair in fallback_basic_cards(character) {
            pool_cards.push(pair);
            base_weights.push(1.0);
            total_plays += 1;
        }
    }

    // Scale observed play frequencies to estimated combat deck copies and subtract
    // publicly visible cards currently sitting in discard/exhaust/play.
    let deck_scale = if total_plays > 0 {
        (total_deck_slots.max(1) as f64) / (total_plays as f64)
    } else {
        1.0
    };
    let mut rem_weights: Vec<f64> = pool_cards
        .iter()
        .zip(base_weights.iter())
        .map(|(&key, &w)| {
            let vis = f64::from(visible_counts.get(&key).copied().unwrap_or(0));
            (w * deck_scale - vis).max(0.0)
        })
        .collect();

    let mut pile_rng = Rng::from_search_seed(splitmix64(det_seed ^ FAIR_INTEL_BELIEF_PILE_SALT));

    let mut sample_belief_pair = || -> (CardId, bool) {
        let mut sum_w: f64 = rem_weights.iter().sum();
        if sum_w <= 1e-9 {
            rem_weights.clone_from(&base_weights);
            sum_w = rem_weights.iter().sum();
        }
        let target = pile_rng.next_double() * sum_w;
        let mut acc = 0.0;
        let mut chosen_idx = pool_cards.len() - 1;
        for (i, &w) in rem_weights.iter().enumerate() {
            acc += w;
            if target < acc {
                chosen_idx = i;
                break;
            }
        }
        rem_weights[chosen_idx] = (rem_weights[chosen_idx] - 1.0).max(0.0);
        pool_cards[chosen_idx]
    };

    // 3. Canonicalize draw & hand UIDs (erasing incoming order & hidden pins) and overwrite
    //    every slot in-place strictly with FairIntel-sampled cards.
    state.player.pinned_top.clear();
    state.player.pinned_bottom.clear();
    state.player.deferred_draw_order = false;
    state.deck_link = None;

    state.player.draw.sort_unstable();
    let draw_uids = state.player.draw.clone();
    for uid in draw_uids {
        let (cid, upg) = sample_belief_pair();
        let mut card = build_belief_card(cid, upg, version);
        card.uid = uid;
        let idx = uid.0.get() as usize - 1;
        if idx < state.cards.len() {
            state.cards[idx] = card;
        }
    }

    state.player.hand.sort_unstable();
    let hand_uids = state.player.hand.clone();
    for uid in hand_uids {
        let (cid, upg) = sample_belief_pair();
        let mut card = build_belief_card(cid, upg, version);
        card.uid = uid;
        let idx = uid.0.get() as usize - 1;
        if idx < state.cards.len() {
            state.cards[idx] = card;
        }
    }

    // Shuffle the reconstructed belief draw pile deterministically from `det_seed`.
    cards::shuffle(&mut state.player, &mut pile_rng);

    // 4. Filter relics strictly to observed FairIntel relics (plus publicly visible
    //    max-energy modifiers if player's max energy has already been revealed).
    let seen_relic_kinds: HashSet<RelicKind> = fi
        .seen_relics
        .keys()
        .filter_map(|id| id.to_relic_kind())
        .collect();
    let energy_revealed = state.round > 1 || state.player.max_energy > 3;
    let energy_kinds: HashSet<RelicKind> = if energy_revealed {
        state
            .relics
            .iter()
            .filter(|r| !r.is_melted && crate::hooks::relic_modify_max_energy(state, r) != 0)
            .map(|r| r.kind)
            .collect()
    } else {
        HashSet::new()
    };
    state
        .relics
        .retain(|r| seen_relic_kinds.contains(&r.kind) || energy_kinds.contains(&r.kind));

    // 5. Reseed all hidden combat RNG streams cleanly from `det_seed` (no incoming cursor leak).
    let base = splitmix64(det_seed ^ FAIR_INTEL_BELIEF_STREAM_SALT);
    state.run_rng.reseed_combat_streams(base, 0);
    state.rng = Rng::from_search_seed(outcome_stream_seed_u64(base, 0, LEGACY_RNG_SALT));
}

/// Strictly zero-cheat FairIntel belief sanitization for a cloned [`RunManager`] paused in combat.
///
/// Reconstructs the active combat's hidden draw/hand piles and RNG streams via
/// [`blindfold_fair_intel_combat`], and sanitizes `rm.run_state.master_deck` and
/// `rm.run_state.relics` so even downstream player-side tokenizers (`sts2-e2e`) can NEVER
/// observe unseen real deck cards or untriggered relics.
pub fn blindfold_fair_intel_run(rm: &mut RunManager, det_seed: u64) {
    let fallback_fi = rm.run_state.fair_intel.clone();
    let Some(cs) = rm.combat.as_mut() else {
        return;
    };
    if cs.fair_intel().is_none() {
        cs.em_mut().fair_intel = fallback_fi;
    }
    blindfold_fair_intel_combat(cs, det_seed);

    // Rebuild `master_deck` strictly from public + belief-reconstructed combat cards.
    let mut belief_deck: Vec<Card> = Vec::with_capacity(
        cs.player.draw.len()
            + cs.player.hand.len()
            + cs.player.discard.len()
            + cs.player.exhaust.len()
            + cs.player.play.len(),
    );
    for &uid in cs
        .player
        .discard
        .iter()
        .chain(cs.player.exhaust.iter())
        .chain(cs.player.play.iter())
        .chain(cs.player.hand.iter())
        .chain(cs.player.draw.iter())
    {
        if let Some(c) = cs.cards.get(uid.0.get() as usize - 1) {
            belief_deck.push(*c);
        }
    }
    rm.run_state.master_deck = belief_deck;

    // Sanitize run-level relics to match the filtered belief combat relics.
    let kept_kinds: HashSet<RelicKind> = cs.relics.iter().map(|r| r.kind).collect();
    let fi_relics = cs.fair_intel().cloned().unwrap_or_default();
    rm.run_state.relics.retain(|id| {
        fi_relics.has_seen_relic(*id)
            || id.to_relic_kind().is_some_and(|k| kept_kinds.contains(&k))
    });
    rm.run_state.rng = cs.run_rng.clone();
}
