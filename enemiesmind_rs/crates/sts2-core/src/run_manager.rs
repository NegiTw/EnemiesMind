//! Top-level run orchestrator (skeleton).
//!
//! Ports the *structure* of Python's `RunManager`
//! (`sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:182-450`) — the
//! [`Phase`] enum, the `RunManager` struct, and the phase / action API
//! surface — without porting any phase behavior. Bead `sts2-rs-zfmfz`
//! (P9.0.d) lights up the state-machine skeleton so downstream P9.0.e
//! (`sts2-rs-5fsbh` linear 3-room thin-slice map driver) and the rest
//! of the P9.0 phases can wire concrete transitions into the existing
//! `phase` / `take_action` slots without churning the public surface.
//!
//! ## What's intentionally NOT here
//!
//! - **No phase transitions.** `take_action` returns
//!   [`ActionResult::NotImplemented`] for every input. Per-phase
//!   `_enter_*` methods are added by individual phase beads.
//! - **No map.** `Phase::MapChoice` is the initial phase, but
//!   `get_available_actions` returns `[]` until P9.0.e ports the
//!   linear hand-coded map.
//! - **No combat bridge.** `combat` defaults to `None`; the
//!   `enter_combat` / `exit_combat` bridge (already landed in
//!   `sts2-rs-tjn0v`) is invoked by the future `_enter_combat` phase
//!   handler, not by `RunManager::new`.
//! - **No real RNG.** The legacy `rewards_rng_seed: u64` shim is set;
//!   the multi-stream [`crate::RunRngSet`] migration (bead
//!   `sts2-rs-ewm6b`) lands a follow-up that hangs the bundle on
//!   `RunState` directly.

use crate::act_selection::ActVariant;
use crate::characters::{character_starter, CharacterStarter};
use crate::potions::CharacterId;
use crate::runstate::RunState;
use crate::CombatState;

/// Run-loop phase. Mirrors Python's `RunManager.PHASE_*` string
/// constants (`run_manager.py:193-201`) as a typed enum.
///
/// All nine canonical phases are listed for forward-compat; the thin
/// slice (`sts2-rs-zfmfz` / `sts2-rs-5fsbh`) only drives `MapChoice`,
/// `Combat`, `CardReward`, and `RunOver`. The remaining variants
/// (`BossRelic`, `Shop`, `RestSite`, `Event`, `Treasure`) are activated
/// by their respective P9.1+ phase beads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Player picks the next map node (or, in the linear thin slice,
    /// auto-advances to the next room).
    MapChoice,
    /// Active combat. [`RunManager::combat`] is `Some`.
    Combat,
    /// Post-combat card reward screen. Player picks 1-of-3 or skips.
    CardReward,
    /// Boss-relic choice screen (3 picks from the boss-relic pool).
    BossRelic,
    /// Shop browsing / purchase phase.
    Shop,
    /// Rest-site option pick (rest vs upgrade vs channel-injected).
    RestSite,
    /// Event resolution (Neow + run events).
    Event,
    /// Treasure-room chest resolution.
    Treasure,
    /// The game's reward screen (`NRewardsScreen`, GH #1620): every reward of
    /// a won combat room, or the treasure chest's relic, taken or skipped one
    /// by one ([`RunAction::TakeReward`] / [`RunAction::SkipReward`]) until
    /// [`RunAction::ProceedRewards`] leaves the rest. Only reached with
    /// [`crate::runstate::RunState::reward_screen`] set.
    Rewards,
    /// Run is finished — `run_state.player_won` resolves outcome.
    RunOver,
}

/// Action the agent can submit to advance the run. Mirrors Python's
/// `action: dict` shape, but typed.
///
/// The skeleton only declares the variants; every variant is routed
/// to [`ActionResult::NotImplemented`] until the corresponding phase
/// handler lands. Adding a new action type is a non-breaking change
/// (the enum is `#[non_exhaustive]`), but adding behavior is the
/// downstream bead's job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunAction {
    /// MapChoice: move to a specified map column (or, in the linear
    /// slice, the only available next node). The `col` value is the
    /// `MapCoord.col` — interpreted by the future map driver.
    Move { col: i32 },
    /// Combat: play card at hand index `hand_idx`, optionally
    /// targeting creature `target`.
    PlayCard {
        hand_idx: usize,
        target: Option<u32>,
    },
    /// Combat: end turn.
    EndTurn,
    /// Combat: resolve an open `pending_choice` (Headbutt's PutBack,
    /// Armaments' UpgradeInHand, a potion choice, a deferred
    /// turn-setup choice, …). `Some(i)` selects option `i`; `None`
    /// skips (empty selection) when the choice allows it. Routed to
    /// [`crate::apply`]`(Action::ResolveChoice)`. Skip + single-pick
    /// only — a multi-pick combat choice (e.g. HIDDEN_DAGGERS' discard-2,
    /// now that a played card's OnPlay select SURFACES — bead
    /// `sts2-rs-mcts-surface-onplay-select`) is surfaced as
    /// [`Self::CombatResolveChoiceSelection`] instead. Bead `sts2-rs-6dtxp`.
    CombatResolveChoice { option: Option<usize> },
    /// Combat: resolve an open multi-pick `pending_choice` by taking the
    /// first `count` options. The general form of
    /// [`Self::CombatResolveChoice`] for `max_select > 1` choices (e.g.
    /// HIDDEN_DAGGERS "discard 2"), now reachable because a played card's
    /// OnPlay select SURFACES instead of resolving inline. `legal_actions`
    /// enumerates multi-pick selections as the first-`k` prefixes
    /// `[0, 1, …, k-1]` for `k in min_select..=max_select` (a bounded
    /// `O(max_select)` fan-out, not a `2^N` subset explosion), so a single
    /// `count` describes the selection exactly and keeps `RunAction` `Copy`.
    /// Routed to [`crate::apply`]`(Action::ResolveChoice)` as
    /// `(0..count).collect()`. Bead `sts2-rs-mcts-surface-onplay-select`.
    CombatResolveChoiceTakeFirst { count: u8 },
    /// Combat: drink the held potion in belt slot `potion_slot`,
    /// optionally targeting enemy index `target`. Routed to
    /// [`crate::apply`]`(Action::DrinkPotion)`, which consumes the slot
    /// and dispatches the potion effect. The combat-side belt is seeded
    /// from / written back to the run-level belt by
    /// `sts2-content::run_bridge` (`enter_combat` / `exit_combat`), so a
    /// potion drunk mid-fight is gone from the run belt afterward. Bead
    /// `sts2-rs-01o` follow-up (combat potions surfaced at the run-action
    /// level for the workbench UI).
    DrinkPotion {
        potion_slot: usize,
        target: Option<u32>,
    },
    /// CardReward: pick option index `idx` (0..3), or skip via `None`.
    PickCardReward { idx: Option<usize> },
    /// CardReward: accept the currently-offered relic reward.
    PickRelicReward,
    /// CardReward: skip the currently-offered relic reward.
    SkipRelic,
    /// BossRelic: pick relic index `idx` from the 3-option boss pool.
    PickBossRelic { idx: usize },
    /// Shop: skip-only initial impl — leave shop without buying.
    LeaveShop,
    /// Shop: purchase the card-row entry at `idx`. Indexes the
    /// concatenated `[character_cards … colorless_cards]` slice exactly
    /// like [`crate::shop::buy_card`]. Bead `sts2-rs-if6ry` (W3).
    ShopBuyCard { idx: usize },
    /// Shop: purchase the relic-row entry at `idx` (rolled-rarity
    /// slots 0..=1, shop-pool slot 2). Bead `sts2-rs-if6ry` (W3).
    ShopBuyRelic { idx: usize },
    /// Shop: purchase the potion-row entry at `idx`. Bead
    /// `sts2-rs-if6ry` (W3).
    ShopBuyPotion { idx: usize },
    /// Shop: consume the one-per-visit remove-card slot, popping
    /// `master_deck[deck_idx]`. The removable predicate
    /// (Strike/Defend basics) is NOT enforced at this surface —
    /// callers that present a UI should pre-filter via
    /// [`crate::RunState::removable_deck_card_count`]; scripted
    /// drivers get verbatim deck-index semantics. Bead
    /// `sts2-rs-if6ry` (W3).
    ShopRemoveCard { deck_idx: usize },
    /// RestSite: pick rest-site option at index `idx` from the list
    /// returned by [`RunManager::enter_rest_site`].
    RestOption { idx: usize },
    /// RestSite (smith sub-state): pick which upgradable card to
    /// upgrade after [`RestOption`] selected Smith and the resolver
    /// returned [`crate::runstate::RestSiteActionOutcome::SmithAwaitingChoice`]
    /// (>1 upgradable cards in the master deck — single-card case
    /// auto-resolves at the engine level). `idx` indexes into the
    /// `pending_choice.options` list opened during the Smith
    /// transition; the same list is enumerated by
    /// [`RunManager::get_available_actions`] in this sub-state.
    ///
    /// **Port pin:**
    /// - Python: `sts2-rl-agent@01c094d:sts2_env/run/rest_site.py:88-107`
    ///   (`SmithRestSiteOption.execute` — `request_deck_choice` with
    ///   `cards=candidates` over `not card.upgraded` filter, then
    ///   `resolver=lambda selected: [upgrade_card_instance(c) for c
    ///   in selected]`).
    /// - C#: `v0.103.2 MegaCrit.Sts2.Core.Entities.RestSite/SmithRestSiteOption.cs:58-75`
    ///   (`OnSelect` → `CardSelectCmd.FromDeckForUpgrade` with
    ///   `RequireManualConfirmation=true`, then `CardCmd.Upgrade` per
    ///   selected card + `Hook.AfterRestSiteSmith`).
    ///
    /// Bead `sts2-rs-5abnx` (W5b — drives the scraped
    /// `upgraded_cards[]` choice during Act-1 replay); pin headers
    /// added by `sts2-rs-z4qwd`.
    SmithCard { idx: usize },
    /// Resolve the front pending full-belt potion-reward swap (see
    /// [`crate::runstate::RunState::pending_potion_swaps`]).
    /// `Some(slot)` discards the held potion in belt slot `slot` and
    /// claims the pending reward potion in its place; `None` declines
    /// the reward (the potion is lost and counted in
    /// [`crate::runstate::RunState::potions_overflow_dropped`]).
    /// Phase-agnostic like [`Self::RemoveDeckCard`] — the swap preempts
    /// the current phase's actions while pending. Only ever surfaced
    /// when [`crate::runstate::RunState::interactive_potion_swap`] is
    /// set. Mirrors C# `PotionReward` TooFull + `DiscardPotionGameAction`
    /// semantics (v0.107.1 `PotionReward.cs:86`). GH #252.
    PotionSwap { discard_slot: Option<usize> },
    /// Event: pick event-choice option at index `idx`.
    EventChoice { idx: usize },
    /// Treasure: open the chest, consuming the pending relic reward.
    CollectTreasure,
    /// CardReward: sacrifice the current card reward (Pael's Wing).
    /// Available only when the player owns the PAELS_WING relic and a
    /// card-reward is currently being offered. Every 2nd sacrifice
    /// pulls a random relic from the player's relic grab-bag.
    /// Mirrors Python `_do_card_reward_sacrifice` at
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:1380-1399`.
    SacrificeCardReward,
    /// Remove the master-deck card at `idx`, draining one pending
    /// interactive removal (see [`crate::runstate::RunState::pending_deck_removals`]).
    /// Phase-agnostic: an on-obtain card-removal relic (Precise Scissors,
    /// Empty Cage, …) can be granted from several phases (Neow event,
    /// card reward, treasure, shop), so this resolves regardless of the
    /// current [`Phase`] while removals are pending. Only offered when
    /// [`crate::runstate::RunState::interactive_card_removal`] is set.
    RemoveDeckCard { idx: usize },
    /// Upgrade a deck card, draining one pending interactive upgrade (see
    /// [`crate::runstate::RunState::pending_deck_upgrades`]). `idx` is the
    /// position within the NON-UPGRADED subset of the master deck (the same
    /// index C#'s `FromDeckForUpgrade` `PendingOptions` / headless card_select
    /// uses), NOT a raw master-deck index. Phase-agnostic like
    /// [`Self::RemoveDeckCard`]: an on-obtain card-upgrade relic (Pomander)
    /// can be granted from several phases (Neow event, card reward, shop), so
    /// this resolves regardless of the current [`Phase`] while upgrades are
    /// pending. Only offered when
    /// [`crate::runstate::RunState::interactive_card_upgrade`] is set. Mirrors
    /// C# `Pomander.AfterObtained` → `CardSelectCmd.FromDeckForUpgrade`. Bead
    /// `sts2-rs-1hiht`.
    UpgradeDeckCard { idx: usize },
    /// Transform a deck card, draining one pending interactive transform
    /// (see [`crate::runstate::RunState::pending_deck_transforms`]). `idx`
    /// is the position within the ELIGIBLE subset for the front pending
    /// entry ([`RunManager::transform_eligible_deck_indices`] — the whole
    /// deck for the unfiltered NewLeaf shape, so backward-compatibly equal
    /// to the raw master-deck position there; the Basic-rarity subset for
    /// Wood Carvings Bird/Torus). The replacement is the entry's
    /// `fixed_target` when set (C# `CardCmd.TransformTo<T>`, no RNG) or is
    /// rolled at resolve time via the `roll_transform_replacement` content
    /// callback (C# rolls only after the pick: `NewLeaf.AfterObtained` →
    /// select → `CardCmd.TransformToRandom(item, Rng.Niche)`); applied with
    /// the C# Deck-pile transform shape — remove the original, append the
    /// replacement at the deck tail. Phase-agnostic like
    /// [`Self::RemoveDeckCard`]. Only offered when
    /// [`crate::runstate::RunState::interactive_card_transform`] is set.
    /// Bead 6ynt.4.deck-add / GH #34.
    TransformDeckCard { idx: usize },
    /// Confirm Claws' optional multi-pick (see
    /// [`crate::runstate::RunState::pending_claws_selection`]): every card
    /// picked so far with [`Self::TransformDeckCard`] becomes a Maul at once,
    /// and confirming with no pick leaves the deck unchanged. C#
    /// `CardSelectorPrefs(prompt, 0, 6) { RequireManualConfirmation = true }`
    /// (`Claws.cs:22-29`). Phase-agnostic like [`Self::RemoveDeckCard`].
    ConfirmDeckSelection,
    /// Enchant a deck card, draining one pending interactive enchant (see
    /// [`crate::runstate::RunState::pending_deck_enchants`] — Wood
    /// Carvings' Snake → Slither). `idx` is the position within the
    /// eligible subset ([`RunManager::enchant_eligible_deck_indices`],
    /// mirroring C# `FromDeckForEnchantment`'s `CanEnchant` pool).
    /// Phase-agnostic like [`Self::RemoveDeckCard`].
    EnchantDeckCard { idx: usize },
    /// Pick one of the FRONT pending card grant's generated options and add it
    /// to the deck, draining one pick (see
    /// [`crate::runstate::RunState::pending_card_grants`] — `RoomFullOfCheese`'s
    /// Gorge "pick 2 of 8 Common cards"). `idx` is the position within the
    /// front grant's current `options` list (C# `FromSimpleGridForRewards`
    /// index space). The run loop offers one per remaining option and the
    /// harness drives an N-index `select_cards` as N sequential picks (each
    /// pick removes its option, so later indices shift down — mirrors the
    /// `TransformDeckCard` fan-out). Phase-agnostic like [`Self::RemoveDeckCard`].
    /// Bead `sts2-rs-gorge-select`.
    GrantDeckCard { idx: usize },
    /// Shop, Blitz merchant (GH #1347): take ware `idx` of
    /// [`RunManager::blitz_shop`] (0-based, in inventory order). Free; spends
    /// one of the merchant's picks once the ware's effect completes. A ware
    /// that opens a deck pick (CardUpgrade, CardTransform, CardRemoval,
    /// CardEnchant, Glam) preempts the phase with that pick plus
    /// [`Self::ConfirmDeckSelection`], which cancels it and leaves the ware
    /// available (C# `CardSelectorPrefs.Cancelable`).
    BlitzChoice { idx: usize },
    /// Treasure, Blitz chest (GH #1347): take the chest relic first listed
    /// at `idx` ([`crate::blitz::Chest::relics`]). The chest holds two
    /// relics taken over two rounds; [`Self::SkipRelic`] closes it with
    /// nothing more awarded.
    TakeChestRelic { idx: usize },
    /// Out of combat: drink the potion in visible belt slot `potion_slot`
    /// (the game's potion popup, `NPotionPopup` Use, GH #1606). Offered for
    /// `PotionUsage.AnyTime` potions only
    /// ([`crate::potions::PotionKind::is_usable_any_time`]): Blood Potion and
    /// Ambergris heal, Fruit Juice raises max HP, Entropic Brew fills the
    /// open slots, and Foul Potion, thrown at a merchant (shop phase only),
    /// gains 100 gold (`FoulPotion.cs`). Only surfaced when
    /// [`crate::runstate::RunState::ooc_potion_actions`] is set.
    UsePotionOutOfCombat { potion_slot: usize },
    /// Discard the potion in visible belt slot `potion_slot` (`NPotionPopup`
    /// Discard → `PotionCmd.Discard`, GH #1606). Offered at every
    /// out-of-combat decision and on the player's turn in combat while
    /// [`crate::runstate::RunState::ooc_potion_actions`] is set. The combat
    /// search never offers it (`crate::legal_actions` has no discard).
    DiscardPotion { potion_slot: usize },
    /// Reward screen (GH #1620): take the reward first listed under `idx`
    /// ([`RewardScreenEntry::index`]; the indices of the rewards still on the
    /// screen do not shift). C# `Reward.OnSelect` via `NRewardButton`: gold is
    /// gained, a potion procured (a full belt parks a potion swap, as the
    /// host's `NotePotionRewardOutcome`), a relic obtained, a special card
    /// added, a card reward opens its pick, a card removal its deck pick.
    TakeReward { idx: usize },
    /// Reward screen (GH #1620): leave the reward first listed under `idx`
    /// (`Reward.OnSkipped`). The chest relic's skip closes the chest
    /// (`TreasureRoomRelicSynchronizer.SkipRelicLocally`).
    SkipReward { idx: usize },
    /// Reward screen (GH #1620): leave the screen, skipping every reward
    /// still on it (`RewardsSetSynchronizer.SkipLocalRewardsSet`).
    ProceedRewards,
    /// Catch-all for not-yet-modeled actions. Routes to
    /// [`ActionResult::NotImplemented`].
    Unhandled,
}

/// Outcome of [`RunManager::take_action`]. Mirrors the loose `dict`
/// return shape of Python's `take_action`, lifted to an enum so the
/// caller can pattern-match without string-checking.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActionResult {
    /// The phase machine accepted the action and advanced. The new
    /// phase is reachable via [`RunManager::phase`].
    Advanced,
    /// The action is not valid in the current phase (e.g. `PlayCard`
    /// during `MapChoice`).
    InvalidForPhase,
    /// The action variant is recognized but the phase handler is not
    /// yet implemented. Returned by the skeleton for every action.
    NotImplemented,
    /// The run has finished. Subsequent `take_action` calls keep
    /// returning this until a new `RunManager` is constructed.
    RunOver,
    /// A `Phase::Shop` purchase attempt was rejected by the shop layer
    /// (mis-priced, mis-indexed, sold-out, etc.). Carries the typed
    /// failure reason from [`crate::shop::ShopPurchaseOutcome`] so
    /// replay/parity harnesses can distinguish failure modes instead
    /// of collapsing every non-success to `InvalidForPhase`. Bead
    /// `sts2-rs-8he0t` (follow-up to `sts2-rs-if6ry` W3).
    ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome),
    /// A `Phase::Shop` card-removal attempt was rejected by the shop
    /// layer (already used this visit, insufficient gold, deck index
    /// out of range). Carries the typed
    /// [`crate::shop::PurchaseCardRemovalResult`] failure for the
    /// same diagnostic reasons as
    /// [`ActionResult::ShopPurchaseFailed`]. Bead `sts2-rs-8he0t`.
    ShopRemoveCardFailed(crate::shop::PurchaseCardRemovalResult),
    /// A combat `PlayCard` / `DrinkPotion` named a target that is not a live
    /// enemy (or omitted one for a single-enemy card with no live enemy).
    /// The combat layer rejected it as [`crate::StepResult::InvalidTarget`]
    /// and left the state untouched. Before GH #1119 this collapsed to
    /// `Advanced`, so a driver aiming at a dead enemy livelocked silently.
    InvalidTarget,
    /// A combat `PlayCard` the combat layer refused for a reason other than
    /// its target ([`crate::StepResult::IllegalPlay`]: wrong phase, open
    /// choice, bad hand index, `ShouldPlay` veto, too little energy). State
    /// untouched. GH #1122 — this used to be `Advanced`.
    IllegalPlay,
}

/// Cross-crate content callbacks. The dispatch table in
/// [`RunManager::take_action`] lives in `sts2-core` (engine-agnostic),
/// but a full run requires `sts2-content` for combat bridging,
/// encounter selection, card-reward generation, etc. To keep the
/// `content → core` dep direction intact, those entry points are
/// injected as plain `fn` pointers — the caller (e.g. the
/// `full_run_act1to3_ironclad` test driver, or any future runtime
/// host) wires concrete `sts2-content` functions in at construction
/// via [`RunManager::with_content_callbacks`].
///
/// Every field is `Option`; a `None` slot makes the corresponding
/// phase dispatch return [`ActionResult::NotImplemented`] (so the
/// skeleton run-manager — `RunManager::new` with no callbacks wired
/// — still type-checks and the existing thin-slice tests stay green).
///
/// Bead `sts2-rs-7kl4f` (P9-DISPATCH).
#[derive(Clone, Copy, Default)]
pub struct ContentCallbacks {
    /// Build a fresh [`CombatState`] for `encounter`. Mirrors
    /// `sts2-content::run_bridge::enter_combat`.
    pub enter_combat: Option<fn(&RunState, &crate::encounters::EncounterSpec) -> CombatState>,
    /// Flush combat-side state back into [`RunState`] on combat end.
    /// Mirrors `sts2-content::run_bridge::exit_combat`.
    pub exit_combat: Option<fn(&mut RunState, &CombatState)>,
    /// Pick the encounter spec for the room the player just entered.
    /// `act_index` is 1-based.
    pub select_encounter: Option<
        fn(
            rs: &mut RunState,
            act_index: u8,
            room_type: crate::runstate::RoomType,
        ) -> &'static crate::encounters::EncounterSpec,
    >,
    /// Build a combat directly for the room the player just entered,
    /// returning `None` to defer to the [`Self::select_encounter`] +
    /// [`Self::enter_combat`] pair. Lets the content side select from its
    /// richer `EncounterDef` table (tier-by-floor, roster randomizers,
    /// per-monster starting-HP rolls, real `MonsterSpawnArgs`) instead of
    /// the pinned static [`crate::encounters::EncounterSpec`] pools.
    /// `enter_combat_phase` prefers this when wired and accepting.
    pub build_combat_for_room: Option<
        fn(
            rs: &mut RunState,
            act_index: u8,
            room_type: crate::runstate::RoomType,
        ) -> Option<CombatState>,
    >,
    /// Generate the 3-card option list for a normal card reward. The
    /// callback resolves character pool + rarity rolls.
    pub generate_card_reward_options: Option<fn(rs: &mut RunState) -> Vec<crate::cards::CardId>>,
    /// Generate the card option list for a NON-combat (`CardCreationSource.Other`)
    /// card reward — Lost Coffer / Orrery / event card grants drained from
    /// `pending_rewards`. Unlike [`Self::generate_card_reward_options`] (the
    /// combat-reward roller, `CardCreationSource.Encounter` → pity-updating
    /// `Roll`), this rolls **base odds** (`RollWithBaseOdds`): no pity offset
    /// read and — critically — no pity-counter mutation. Sharing the
    /// pity-updating roller here over-accumulated the run's pity offset, which
    /// then flipped a later combat reward's rarity (PARITY132). Consumes the
    /// identical float sequence (1 rarity + 1 pick + 1 upgrade per card) so the
    /// `Rewards` cursor stays aligned. `None` falls back to the pity roller.
    pub generate_noncombat_card_reward_options:
        Option<fn(rs: &mut RunState) -> Vec<crate::cards::CardId>>,
    /// Roll an extra card reward a fight added to its combat room (C#
    /// `CombatRoom.AddExtraReward(player, new CardReward(ForRoom(...), 3))`,
    /// TheHunt's Fatal). Same room-scoped, pity-updating roll as
    /// [`Self::generate_card_reward_options`] but WITHOUT the v0.111.0
    /// `IsFromCombat` flag (only the room's own reward carries it), returned
    /// pre-resolved so it can wait on `pending_rewards` until the room's own
    /// card reward resolves. `None` skips the extra reward.
    pub generate_extra_combat_card_reward:
        Option<fn(rs: &mut RunState) -> crate::runstate::CardReward>,
    /// Roll the extra card reward a relic's `TryModifyRewards` adds to a
    /// combat (Prayer Wheel: `CardCreationOptions.ForRoom(Monster)`, White
    /// Star: `ForRoom(Boss)`), with the odds of the given room type, as a
    /// pre-resolved [`crate::runstate::CardReward`].
    pub roll_hook_card_reward: Option<
        fn(rs: &mut RunState, room: crate::runstate::RoomType) -> crate::runstate::CardReward,
    >,
    /// Generate the 3-relic option list for a boss-relic reward.
    pub generate_boss_relic_pool: Option<fn(rs: &mut RunState) -> Vec<crate::RelicId>>,
    /// Apply any `Rewards`-stream side effects of *presenting* a boss-relic /
    /// next-act Ancient option list (mirrors the per-relic `SetupForPlayer`
    /// calls inside C# `AncientEventModel.GenerateInitialOptions`). Today the
    /// only such effect is `DustyTome.SetupForPlayer` rolling one
    /// `PlayerRng.Rewards` read to pick its Ancient card (`DustyTome.cs:55`);
    /// the callback consumes it (and stashes the card on
    /// [`RunState::dusty_tome_setup_card`]) iff `DustyTome` is among `offers`.
    /// Invoked at `Phase::BossRelic` entry — AFTER the boss combat reward's
    /// gold/potion/card `Rewards` reads, BEFORE the relic pick — so the shared
    /// `Rewards` cursor matches C# read-for-read. `None` is a no-op.
    pub setup_boss_relic_ancient: Option<fn(rs: &mut RunState, offers: &[crate::RelicId])>,
    /// Generate per-rarity relic pools for treasure rooms (common,
    /// uncommon, rare). Threaded into [`RunManager::enter_treasure`].
    pub generate_treasure_relic_pools: Option<
        fn(
            rs: &mut RunState,
        ) -> (
            Vec<crate::RelicId>,
            Vec<crate::RelicId>,
            Vec<crate::RelicId>,
        ),
    >,
    /// Resolve the current event by picking option `idx`. When
    /// [`RunState::current_event`] is `None` (engine-driven Event-room
    /// entry — the legacy pre-Neow path), the callback lazily rolls an
    /// event via `pick_event`, enters its room, and resolves option
    /// `idx`. When `current_event` is already set (e.g.
    /// [`RunManager::with_neow_start`] pre-binds Neow), the callback
    /// resolves option `idx` of that event directly without re-picking.
    /// Returns `true` on success, `false` if no event could be picked
    /// or the index was out of range.
    ///
    /// Bead `sts2-rs-nzdz1`: replaces the prior first-option-only
    /// `resolve_event` slot so multi-option events (Neow,
    /// `TheFutureOfPotions`, …) are reachable through the public
    /// action surface.
    pub resolve_event_at: Option<fn(rs: &mut RunState, idx: usize) -> bool>,
    /// Number of options the currently-active event offers. Returns 0
    /// when no event is active (`current_event == None`). The engine
    /// uses this in `get_available_actions` to enumerate one
    /// `RunAction::EventChoice { idx }` per option. Bead
    /// `sts2-rs-nzdz1`.
    pub event_option_count: Option<fn(rs: &RunState) -> usize>,
    /// Whether the active event's option `idx` can be picked. The game
    /// greys a locked option out and ignores clicks on it, so
    /// `get_available_actions` leaves a disabled option out (its
    /// `EventChoice { idx }` keeps the presented position, so the later
    /// options do not shift). Unwired means every option is enabled
    /// (GH #885).
    pub event_option_enabled: Option<fn(rs: &RunState, idx: usize) -> bool>,
    /// Bind the pending event room: roll its event via `pick_event` and
    /// enter it, so [`RunManager::get_available_actions`] offers the
    /// room's real options instead of the single unbound placeholder.
    /// Idempotent and RNG-free. Called through
    /// [`RunManager::bind_pending_event`] (GH #841).
    pub bind_pending_event: Option<fn(rs: &mut RunState)>,
    /// Build the active [`crate::shop::ShopInventory`] for the shop
    /// room the player just entered. Invoked once on Shop-room entry;
    /// the returned inventory is owned by the [`RunManager`] until
    /// [`RunAction::LeaveShop`] drains it. When unwired, `Phase::Shop`
    /// surfaces only `LeaveShop` (the legacy skip-only behavior).
    /// Mirrors C# `Shop.Initialize` / `Shop.GenerateInventory` and
    /// `crate::shop::generate_shop_inventory`; the content-layer
    /// wrapper is responsible for filling concrete `card` / `relic_id`
    /// / `potion_kind` slots from the character + colorless pools.
    /// Bead `sts2-rs-if6ry` (W3).
    pub generate_shop_inventory: Option<fn(rs: &mut RunState) -> crate::shop::ShopInventory>,
    /// Re-populate a single merchant slot after a successful purchase
    /// when the player owns `TheCourier` (C#
    /// `MerchantEntry.OnTryPurchaseWrapper` →
    /// `Hook.ShouldRefillMerchantEntry` → `RestockAfterPurchase`, which
    /// only `TheCourier` overrides to `true`). The callback re-rolls the
    /// slot's concrete item + price on the run's `Shops`/`Rewards`
    /// streams read-for-read with the initial merchant roll, restoring
    /// stream alignment for any later shop visit. Mirrors
    /// `MerchantCardEntry.RestockAfterPurchase` (`Populate`),
    /// `MerchantRelicEntry.RestockAfterPurchase`, and
    /// `MerchantPotionEntry.RestockAfterPurchase`. When unwired, a
    /// bought slot simply stays sold-out (the pre-Courier behavior).
    /// Bead `sts2-rs` run-shop-gold (parity sweep 2026-07-07).
    pub restock_shop_entry: Option<
        fn(rs: &mut RunState, inv: &mut crate::shop::ShopInventory, slot: crate::shop::ShopSlot),
    >,
    /// Roll a single random out-of-combat potion kind for an
    /// unspecified [`crate::runstate::Reward::Potion`] sentinel (Lost
    /// Coffer / event "procure 1 random potion" grants). The callback
    /// owns the character + rarity pool walk and consumes the
    /// `CombatPotionGeneration` RNG stream, mirroring
    /// `content::potions::all::create_random_potions_out_of_combat`.
    /// Returns `None` only if the pool is empty (unreachable in
    /// practice). When unwired, potion sentinels are dropped during
    /// [`RunManager::drain_pending_rewards`]. Bead `sts2-rs-01o`.
    pub roll_potion_reward_kind:
        Option<fn(rs: &mut RunState) -> Option<crate::potions::PotionKind>>,
    /// Roll ONE Entropic Brew fill out of combat (GH #1606): C#
    /// `PotionFactory.CreateRandomPotionOutOfCombat(owner,
    /// Rng.CombatPotionGeneration)` (`EntropicBrew.cs`; v0.113.0 rolls on
    /// `PlayerRng.NonCombatGeneration`), the stream the in-combat Brew uses.
    /// When unwired, an out-of-combat Brew fills nothing.
    pub roll_entropic_brew_potion:
        Option<fn(rs: &mut RunState) -> Option<crate::potions::PotionKind>>,
    /// Roll ONE `NeowsBones` curse on the `Niche` stream (C#
    /// `Rng.Niche.NextItem(availableCurses)`), returning its POD. Invoked by
    /// [`RunManager::drain_post_pick_deck_cards_if_settled`] once the grant
    /// batch settles, so the curse is drawn AFTER any granted relic's own
    /// interactive `Niche` read (NewLeaf's transform) — matching C#'s
    /// post-`Offer()` order. The pool is content-owned; when unwired the
    /// deferred curse count is simply dropped (raw-core tests). Wired by
    /// `sts2_content::relics::neow_relics::roll_neows_bones_curse`.
    pub roll_neows_bones_curse: Option<fn(rs: &mut RunState) -> Option<crate::cards::Card>>,
    /// Pre-roll the current act's boss encounter at act-map generation
    /// time and stash it on [`RunState::pinned_act_boss`]. Mirrors the
    /// C# game where the boss identity is locked when the map is laid
    /// out (visible on the map widget from floor 1), instead of rolled
    /// lazily at boss-room entry. The boss-room dispatch
    /// ([`Self::build_combat_for_room`]) consumes the pin instead of
    /// rolling fresh, so total `run_manager` RNG advancement is
    /// preserved — only the *timing* of the boss roll moves from boss
    /// entry to act start. Wired by
    /// `sts2_content::run_callbacks::pre_roll_act_boss`; when unwired
    /// (e.g. raw-core tests), the boss-room dispatch falls back to its
    /// legacy lazy roll.
    pub pre_roll_act_boss: Option<fn(rs: &mut RunState)>,
    /// Consume the run-level `Rewards` stream for a Monster/Elite combat
    /// win in C#'s `RewardsSet.GenerateRewardsFor` order — potion-odds
    /// `NextFloat` → gold `NextInt` → potion-contents — and apply the
    /// rolled gold ([`RunState::gain_gold`]) and any dropped potion (to
    /// the belt) immediately. Invoked by
    /// [`RunManager::exit_combat_and_transition`] BEFORE
    /// [`RunManager::enter_card_reward_phase`], so the card reward rolls
    /// off the now-correctly-advanced `Rewards` cursor (C# populates
    /// Gold/Potion before Card on the same stream). When unwired, the
    /// card reward rolls at the un-advanced cursor (legacy behavior).
    /// Mirrors `sts2_content::run_callbacks::apply_combat_gold_and_potion`.
    /// Bead `sts2-rs-jenwp` (M4 live reward stream).
    /// Returns whether a potion reward dropped (the set's `PotionReward`).
    pub apply_combat_gold_and_potion:
        Option<fn(rs: &mut RunState, room_type: crate::runstate::RoomType) -> bool>,
    /// Roll the replacement card for one interactive deck transform
    /// (NewLeaf's `CardCmd.TransformToRandom(item, RunState.Rng.Niche)`).
    /// The callback owns the character transform pool walk (C/U/R,
    /// non-MP-only, != original) and consumes the **niche** stream — or,
    /// when `event_stream` is `Some((name, skip))`, the named event's own
    /// non-shared stream (WhisperingHollow Hug; see
    /// [`crate::runstate::PendingDeckTransform::event_stream_roll`]). It
    /// returns a spec-populated POD (not `pod_defaults`). Consumed by
    /// [`RunManager::do_transform_deck_card_at`] while
    /// [`RunState::pending_deck_transforms`] drains. When unwired
    /// (raw-core tests), the transform pick is dropped without mutating
    /// the deck. Bead 6ynt.4.deck-add / GH #34.
    pub roll_transform_replacement: Option<
        fn(
            rs: &mut RunState,
            original: crate::cards::CardId,
            event_stream: Option<(&'static str, u32)>,
        ) -> Option<crate::cards::Card>,
    >,
    /// Build the [`CombatState`] for an event-nested combat
    /// ([`crate::events::EventCombatRequest`]). Mirrors C#
    /// `EventModel.EnterCombatWithoutExitingEvent` building a `CombatRoom`
    /// from the event encounter: maps the request's
    /// [`crate::events::EventEncounter`] to a concrete monster roster and
    /// runs the same combat-assembly path as a normal encounter
    /// (`run_bridge::enter_combat_from_roster`). Consumed by
    /// [`RunManager::do_event_choice`] when an event handler stages a
    /// fight on [`RunState::event_combat`]. When unwired, the request is
    /// dropped and the event routes straight to its post-event rewards
    /// (legacy instant-resolution). Bead `sts2-rs-ck9z6` (GH #166).
    pub build_event_combat:
        Option<fn(rs: &mut RunState, req: &crate::events::EventCombatRequest) -> CombatState>,
    /// Resume a parent event after its nested combat ends, granting the
    /// per-encounter victory reward. Mirrors C# `EventModel.Resume(room)`
    /// (e.g. `BattlewornDummy.Resume` rolling the per-setting potion /
    /// upgrade / relic). Called by [`RunManager::exit_combat_and_transition`]
    /// only for `resume`-flagged requests; `clean_victory` is `false` when
    /// the dummy ran out of time
    /// ([`CombatState::event_combat_timed_out`]) → no reward. When unwired,
    /// the resume is a no-op. Bead `sts2-rs-ck9z6` (GH #166).
    pub resume_event_after_combat: Option<
        fn(rs: &mut RunState, encounter: &crate::events::EventEncounter, clean_victory: bool),
    >,
    /// Blitz (GH #1347): roll the merchant's six wares on entering its room
    /// (C# `MerchantInventory.CreateForBlitzMerchant`), including the draws
    /// two wares' constructors make.
    pub generate_blitz_merchant: Option<fn(rs: &mut RunState) -> crate::blitz::MerchantInventory>,
    /// Blitz: run a ware's C# `OnTrySelect` up to its first player decision:
    /// immediate effects and reward rolls land on the run state, rewards
    /// that need a pick are queued on it, a deck pick is queued and reported.
    pub blitz_merchant_select: Option<
        fn(rs: &mut RunState, entry: &crate::blitz::MerchantEntry) -> crate::blitz::SelectOutcome,
    >,
    /// Blitz: the rest of a ware's `OnTrySelect` once its deck pick resolved
    /// (Glam's curse, CardRemoval's removal count).
    pub blitz_merchant_after_pick:
        Option<fn(rs: &mut RunState, entry: &crate::blitz::MerchantEntry)>,
    /// Blitz: populate and claim the `PotionReward` a won room's replaced
    /// reward set holds after its card reward (C# `BlitzRunModel.
    /// TryReplaceDefaultRoomRewards`: a non-weak Monster room, a boss before
    /// the last act). Returns whether the room had one.
    pub blitz_room_potion:
        Option<fn(rs: &mut RunState, room_type: crate::runstate::RoomType) -> bool>,
}

impl core::fmt::Debug for ContentCallbacks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ContentCallbacks")
            .field("enter_combat", &self.enter_combat.is_some())
            .field("exit_combat", &self.exit_combat.is_some())
            .field("select_encounter", &self.select_encounter.is_some())
            .field(
                "build_combat_for_room",
                &self.build_combat_for_room.is_some(),
            )
            .field(
                "generate_card_reward_options",
                &self.generate_card_reward_options.is_some(),
            )
            .field(
                "generate_noncombat_card_reward_options",
                &self.generate_noncombat_card_reward_options.is_some(),
            )
            .field(
                "generate_extra_combat_card_reward",
                &self.generate_extra_combat_card_reward.is_some(),
            )
            .field(
                "roll_hook_card_reward",
                &self.roll_hook_card_reward.is_some(),
            )
            .field(
                "generate_boss_relic_pool",
                &self.generate_boss_relic_pool.is_some(),
            )
            .field(
                "setup_boss_relic_ancient",
                &self.setup_boss_relic_ancient.is_some(),
            )
            .field(
                "generate_treasure_relic_pools",
                &self.generate_treasure_relic_pools.is_some(),
            )
            .field("resolve_event_at", &self.resolve_event_at.is_some())
            .field("event_option_count", &self.event_option_count.is_some())
            .field("event_option_enabled", &self.event_option_enabled.is_some())
            .field("bind_pending_event", &self.bind_pending_event.is_some())
            .field(
                "generate_shop_inventory",
                &self.generate_shop_inventory.is_some(),
            )
            .field("restock_shop_entry", &self.restock_shop_entry.is_some())
            .field(
                "roll_potion_reward_kind",
                &self.roll_potion_reward_kind.is_some(),
            )
            .field(
                "roll_entropic_brew_potion",
                &self.roll_entropic_brew_potion.is_some(),
            )
            .field(
                "roll_neows_bones_curse",
                &self.roll_neows_bones_curse.is_some(),
            )
            .field("pre_roll_act_boss", &self.pre_roll_act_boss.is_some())
            .field(
                "apply_combat_gold_and_potion",
                &self.apply_combat_gold_and_potion.is_some(),
            )
            .field(
                "roll_transform_replacement",
                &self.roll_transform_replacement.is_some(),
            )
            .field("build_event_combat", &self.build_event_combat.is_some())
            .field(
                "resume_event_after_combat",
                &self.resume_event_after_combat.is_some(),
            )
            .field(
                "generate_blitz_merchant",
                &self.generate_blitz_merchant.is_some(),
            )
            .field(
                "blitz_merchant_select",
                &self.blitz_merchant_select.is_some(),
            )
            .field(
                "blitz_merchant_after_pick",
                &self.blitz_merchant_after_pick.is_some(),
            )
            .field("blitz_room_potion", &self.blitz_room_potion.is_some())
            .finish()
    }
}

/// Top-level run orchestrator. Owns the run-side state ([`RunState`])
/// and the optional combat-side state ([`CombatState`]) plus the
/// per-run scratch (seed, character, ascension, post-combat heal).
///
/// The struct is intentionally `#[non_exhaustive]` so downstream phase
/// beads can grow private scratch fields (offered cards, pending
/// reward queue, current-room handle, …) without breaking call sites
/// that construct `RunManager` via [`Self::new`].
///
/// `Clone` is cheap-ish: it deep-copies the run-side state ([`RunState`])
/// and the live [`CombatState`] (when in combat) — no heap-shared
/// internals, every field is a plain value (the [`ContentCallbacks`]
/// slots are bare `fn` pointers, so the callback table is `Copy`). The
/// full-run-AI tier-2/3 rollout machinery and the offline labeler clone
/// the manager to simulate candidate futures without perturbing the
/// live run (plan 2026-06-12, P0 — bead `sts2-rs-40ikw.1`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RunManager {
    /// Run-side state — deck, relics, gold, map, pending rewards.
    pub run_state: RunState,
    /// Live combat state during [`Phase::Combat`], `None` otherwise.
    pub combat: Option<CombatState>,
    /// Master seed for this run. Mirrors Python's `_seed`.
    pub seed: i32,
    /// Character class. Mirrors Python's `_character_id` (string in
    /// Python, typed here).
    pub character_id: CharacterId,
    /// Ascension level (0-20). Stubbed at 0 across the thin slice —
    /// see `feedback: ascension is identity at pin 01c094d`.
    pub ascension_level: u8,
    /// Game build this run simulates (GH #787). Set with
    /// [`Self::with_game_version`]; mirrored onto
    /// [`RunState::game_version`] and from there onto every combat.
    pub game_version: crate::GameVersion,
    /// HP healed after every non-boss combat (Ironclad's Burning
    /// Blood is +6; every other starter relic is 0). Cached at
    /// construction from the [`CharacterStarter`] registry.
    pub heal_after_combat: i32,
    /// Current phase. Set by `RunManager::new` to [`Phase::MapChoice`].
    phase: Phase,
    /// Injected content-layer callbacks. Default is all-`None` (every
    /// content-dependent phase dispatch then returns
    /// [`ActionResult::NotImplemented`]). Wire concrete fns via
    /// [`Self::with_content_callbacks`]. Bead `sts2-rs-7kl4f`.
    callbacks: ContentCallbacks,
    /// Currently-offered card-reward options (CardReward phase). Set
    /// when entering CardReward, drained when consumed.
    card_reward_options: Vec<crate::cards::CardId>,
    /// Per-option upgrade flags parallel to `card_reward_options`,
    /// taken from `RunState::card_reward_upgraded_flags` when the
    /// offering is callback-generated (SilverCrucible's pre-upgraded
    /// rewards, act-2+ upgrade rolls). Empty for choose-screen / bundle
    /// offerings, which carry no upgrade state.
    card_reward_upgraded: Vec<bool>,
    /// Per-option enchantments parallel to `card_reward_options`, taken from
    /// `RunState::card_reward_enchantments` / `PendingCardSelect::enchantments`
    /// alongside `card_reward_upgraded`. Empty when the offering carries none.
    /// GH #806 (SilkenTress's Glam stamp survives the pick).
    card_reward_enchantments: Vec<crate::cards::CardEnchantments>,
    /// When `Some`, the current `Phase::CardReward` offering is a Scroll
    /// Boxes *bundle* pick rather than a single-card reward: each inner
    /// `Vec<CardId>` is one pack, the player picks one pack index and **all**
    /// its cards are added to the deck, and no skip is offered. Kept parallel
    /// to `card_reward_options` (which holds one representative card per pack
    /// so the phase stays non-empty and the fan-out count is right); the pick
    /// reads this, not `card_reward_options`. Surfaced as a `bundle_select`
    /// decision by the Python backend. `None` for ordinary card rewards.
    card_reward_bundles: Option<Vec<Vec<crate::cards::CardId>>>,
    /// Currently-offered boss-relic pool (BossRelic phase).
    boss_relic_options: Vec<crate::RelicId>,
    /// Set when a boss-relic pick has routed into the boss's standard
    /// combat reward (gold + potion + card, mirroring C#
    /// `RewardsCmd.OfferForRoomEnd` firing for boss rooms too). The
    /// act-advance + next-map regen is deferred until that reward chain
    /// fully drains, at which point [`Self::advance_after_card_reward`]
    /// consumes this flag and calls [`Self::advance_boss_act`]. Without
    /// the defer, the act would advance (changing `current_room`) before
    /// the boss gold roll reads the boss room type. Bead `sts2-rs-jenwp`
    /// (M4 live reward stream — Boss follow-up).
    pending_boss_act_advance: bool,
    /// The final boss is dead on v0.113.0+, but its reward set still holds
    /// an interactive pick (Forbidden Grimoire's `CardRemovalReward`,
    /// `RewardsSet.cs:96-103`). `advance_after_card_reward` stamps the win
    /// once the set has drained.
    pending_run_win: bool,
    /// The next act's Ancient-event entry heal already landed when the
    /// boss-relic (= Ancient) screen opened (`AncientEventModel.cs:172-193`
    /// heals in `BeforeEventStarted`, before the options are offered), so
    /// [`Self::advance_boss_act`] must not heal again: the A2 WearyTraveler
    /// heal is 80% of the HP still missing, which is not idempotent.
    ancient_heal_done: bool,
    /// The next act's `DreadRunModel.AfterActEntered` already ran when the
    /// boss-relic (= Ancient) offers were rolled, so
    /// [`Self::advance_boss_act`] must not run it again
    /// ([`Self::dread_after_act_entered`], GH #1346). Always `false` outside
    /// the window between that roll and the act advance.
    dread_act_entry_done: bool,
    /// Set when an intermediate page of a multi-page event offered rewards
    /// (C# `RewardsCmd.OfferCustom` awaited inside the option, e.g. Dream
    /// Catcher's card from DenseVegetation's mimicked rest heal). Once the
    /// CardReward phase drains, [`Self::advance_after_card_reward`] consumes
    /// it and returns to [`Phase::Event`] for the event's next page instead
    /// of the map (GH #817).
    resume_event_after_rewards: bool,
    /// Set when a relic bought in the shop offered a card / relic pick on
    /// pickup (Orrery's card rewards, `RewardsCmd.OfferCustom` awaited inside
    /// the purchase). Once the CardReward phase drains,
    /// [`Self::advance_after_card_reward`] consumes it, runs the bought
    /// slot's TheCourier restock and returns to [`Phase::Shop`] instead of
    /// the map.
    resume_shop_after_rewards: Option<crate::shop::ShopSlot>,
    /// Where a suspended `LordsParasol.PurchaseEverything` resumes. C#
    /// awaits each bought relic's `AfterObtained` (a card select, a reward
    /// screen) before buying the next item (`LordsParasol.cs:81-111`), so
    /// when a relic opens an interactive pick the walk parks here and
    /// [`Self::take_action`] continues it once the pick settles.
    parasol_resume: Option<ParasolStep>,
    /// Set when a rest-site option offered rewards (Dream Catcher's card,
    /// Tiny Mailbox's potions, a dug relic) while `MiniatureTent` keeps the
    /// remaining options open. Once the CardReward phase drains,
    /// [`Self::advance_after_card_reward`] returns to [`Phase::RestSite`].
    resume_rest_site_after_rewards: bool,
    /// `true` while the current `card_reward_options` offering is a
    /// *choose screen* drained from
    /// [`crate::runstate::RunState::pending_card_selects`] (C#
    /// `CardSelectCmd.FromChooseACardScreen` — HeftyTablet's 3 Rares,
    /// LeadPaperweight's 2 Colorless) rather than a post-combat card
    /// reward. The Python backend reads this to emit a `card_select`
    /// decision (`min 0 / max 1`, skippable) matching the C# headless,
    /// instead of `card_reward`. Cleared when the offering resolves.
    card_offer_choose_screen: bool,
    /// Cards appended to the master deck once the active choose screen
    /// resolves (after the chosen card, if any) — see
    /// [`crate::runstate::PendingCardSelect::post_add`]. Drained on both
    /// the pick and the skip path of `do_card_reward_pick`.
    pending_choose_screen_post_add: Vec<crate::cards::Card>,
    /// Whether the open choose screen may be skipped
    /// ([`crate::runstate::PendingCardSelect::can_skip`]); `true` whenever no
    /// such screen is open.
    card_offer_can_skip: bool,
    /// Whether the currently open `CardReward` can be rerolled once via
    /// `Driftwood` (`CardReward.CanReroll`, `Driftwood.cs:22`).
    card_reward_can_reroll: bool,
    /// Source pool/odds mode used if `Driftwood` rerolls the open `CardReward`.
    card_reward_reroll_mode: Option<CardRewardRerollMode>,
    /// Active shop inventory during [`Phase::Shop`], built by
    /// [`ContentCallbacks::generate_shop_inventory`] on Shop-room
    /// entry and drained on [`RunAction::LeaveShop`]. `None` when no
    /// shop is open OR the callback isn't wired (legacy skip-only
    /// behavior). Bead `sts2-rs-if6ry` (W3).
    shop_inventory: Option<crate::shop::ShopInventory>,
    /// The Blitz merchant's wares during [`Phase::Shop`] of a Blitz run
    /// (GH #1347), `None` otherwise. Rolled on entering the room, dropped on
    /// [`RunAction::LeaveShop`].
    blitz_shop: Option<crate::blitz::MerchantInventory>,
    /// The Blitz ware whose cancelable deck pick is open: its index in
    /// [`Self::blitz_shop`] and which pick it queued.
    blitz_pick: Option<(usize, crate::blitz::DeckPick)>,
    /// The open Blitz chest during [`Phase::Treasure`] of a Blitz run.
    blitz_chest: Option<crate::blitz::Chest>,
    /// The open reward screen of a
    /// [`crate::runstate::RunState::reward_screen`] run (GH #1620): the
    /// rewards not yet taken or skipped, in screen order. Stays set while a
    /// taken card reward's pick (or anything a taken relic queued) is up;
    /// [`Phase::Rewards`] comes back once that resolves.
    reward_screen: Option<Vec<RewardScreenEntry>>,
    /// Reward screens under the open one (GH #1641): a relic taken off a
    /// screen whose `AfterObtained` offers its own set (Orrery, Small
    /// Capsule) opens that set on top (`RewardsSetSynchronizer` keeps a
    /// stack); the outer screen comes back once it is left.
    outer_reward_screens: Vec<(Vec<RewardScreenEntry>, bool)>,
    /// The open reward screen's set disallows skipping
    /// (`RewardsSet.WithSkippingDisallowed`, Neow's Bones, GH #1641): the
    /// player must take every reward; no skip, no proceed.
    reward_screen_must_take: bool,
    /// Player HP captured upon entering the current combat (for `CombatTelemetry::player_hp_lost`).
    combat_start_hp: i32,
}

/// One reward still on the open reward screen ([`RunManager::reward_screen`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewardScreenEntry {
    /// The position the reward was first listed at (C# host `reward_index`):
    /// stable while other rewards are taken or skipped.
    pub index: usize,
    /// What taking it grants.
    pub reward: crate::runstate::ScreenReward,
}

/// Resume point of a suspended `LordsParasol.PurchaseEverything` (see
/// `RunManager::parasol_resume`): the next relic / potion slot to buy, the
/// potion row's end opening the forced removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParasolStep {
    Relic(usize),
    Potion(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardRewardRerollMode {
    CombatRoom,
    ForRoom(crate::runstate::RoomType),
    NonCombat,
}

/// A fresh `AscendersBane` for the run deck (`Models.Cards/AscendersBane.cs`:
/// an unplayable, ethereal, eternal Curse): the A5 one of run start and the
/// one a Dread run adds on entering acts 2 and 3.
fn ascenders_bane_card() -> crate::cards::Card {
    let mut curse = crate::cards::Card::pod_defaults();
    curse.card_id = crate::cards::CardId::AscendersBane;
    curse.cost = crate::CardEnergyCost::new(-1);
    curse.card_type = crate::cards::CardType::Curse;
    curse.target_type = crate::cards::TargetType::None;
    curse
}

impl RunManager {
    /// Construct a new run for `character_id` seeded by `seed`.
    /// Ascension defaults to 0 (the only ascension level at pin
    /// `01c094d`); use [`Self::with_ascension`] when the A1-A10
    /// follow-up (`sts2-rs-unf7l`) is ready.
    ///
    /// Initializes [`RunState`] with the per-character starter pack
    /// (HP/gold/starter relic via the bead-`jjcb8` registry),
    /// seeds the legacy `rewards_rng_seed`, and leaves
    /// [`Self::combat`] as `None`. Initial phase is
    /// [`Phase::MapChoice`].
    ///
    /// **Not** yet wired:
    /// - Starter-deck card-pod population (lives in `sts2-content`;
    ///   the `enter_combat` bridge in `sts2-rs-tjn0v` pulls it in).
    /// - Map generation (P9.2.b / linear thin-slice in P9.0.e).
    /// - Multi-stream [`crate::RunRngSet`] integration onto
    ///   [`RunState`] (deferred follow-up to bead `sts2-rs-ewm6b`).
    #[must_use]
    pub fn new(seed: i32, character_id: CharacterId) -> Self {
        Self::with_ascension(seed, character_id, 0)
    }

    /// Like [`Self::new`] but takes an explicit ascension level.
    /// Most A1-A10 effects live outside this constructor (map gen, Neow
    /// event, per-monster scaling); the run-state-side effects land via
    /// the per-effect sub-beads filed under `sts2-rs-unf7l`. A3 Poverty
    /// (reward gold × 0.75) lives in `RunState::roll_encounter_gold` +
    /// `resolve_treasure_room`, NOT here (C# never scales starting
    /// gold); wired here are A4 TightBelt
    /// (-1 max potion slot, `sts2-rs-dms9f`), A5 AscendersBane
    /// (append curse to deck, `sts2-rs-9vypz`), A7 Scarcity
    /// (halve card-upgrade scaling + flip *_SCARCITY rarity tables
    /// via the run's `CardRarityOdds`, `sts2-rs-brq2l`), and A10
    /// DoubleBoss (set `has_double_boss = true`, `sts2-rs-oyzw5`).
    #[must_use]
    pub fn with_ascension(seed: i32, character_id: CharacterId, ascension_level: u8) -> Self {
        Self::build(
            seed,
            character_id,
            ascension_level,
            crate::GameVersion::V0_107_1,
        )
    }

    /// Re-target this run at game build `version` (GH #787). Builder-style,
    /// next to [`Self::with_ascension`]: chain it right after the
    /// constructor (or a `sts2-content` run factory) and before the run
    /// starts — before [`Self::with_neow_start`] and before
    /// `initialize_run_setup`.
    ///
    /// Sets [`Self::game_version`] and [`RunState::game_version`]; every
    /// combat built from the run then inherits it. A no-op when `version` is
    /// already this run's version, so the default build stays bit-identical.
    ///
    /// # Panics
    /// If the run has left its initial [`Phase::MapChoice`] or is in combat:
    /// a mid-run version switch is not a thing the game can do.
    #[must_use]
    pub fn with_game_version(mut self, version: crate::GameVersion) -> Self {
        if version == self.game_version {
            return self;
        }
        assert!(
            self.phase == Phase::MapChoice && self.combat.is_none(),
            "RunManager::with_game_version must be chained before the run starts \
             (phase = {:?})",
            self.phase
        );
        self.game_version = version;
        self.run_state.game_version = version;
        // Everything the constructor derived from the master seed is in the
        // build's seed arithmetic (GH #788), so re-derive it.
        let master = self.run_state.rng.seed;
        self.reseed_run(master);
        self
    }

    /// Set the run's game mode (GH #1346). Builder-style, chained after
    /// [`Self::with_game_version`] and before the run starts.
    ///
    /// A Dread run is an ascension-10 run on v0.113.0 or later: the game's
    /// Dread screen embarks with the literal 10 (`NDreadScreen.cs:584`), so
    /// build it with [`Self::with_ascension`]`(.., 10)`. Every A1-A10 effect
    /// then applies as in a standard A10 run; Dread adds the per-act dominion
    /// ([`RunState::act_dominion`]), one more Ascender's Bane on entering
    /// acts 2 and 3, and the `IsDread()` boss changes.
    ///
    /// A Blitz run (GH #1347) is built with [`Self::with_ascension`] at its
    /// Blitz level 0..=5; this re-reads that number as the Blitz level set
    /// ([`crate::ascension::blitz_levels`]) and lays out the Blitz act map.
    /// Chain it after the starter deck is populated (the content run
    /// factories do that), so Ascender's Bane lands at the deck tail.
    ///
    /// # Panics
    /// If the run has started, if the build is older than the mode's first
    /// (v0.113.0 for Dread and Blitz), or if the ascension is not one the
    /// mode has (Dread: 10; Blitz: 0..=5).
    #[must_use]
    pub fn with_game_mode(mut self, mode: crate::GameMode) -> Self {
        if mode == self.run_state.game_mode {
            return self;
        }
        assert!(
            self.phase == Phase::MapChoice && self.combat.is_none(),
            "RunManager::with_game_mode must be chained before the run starts \
             (phase = {:?})",
            self.phase
        );
        assert!(
            self.game_version >= mode.min_game_version(),
            "{} exists from {} (this run is {})",
            mode.name(),
            mode.min_game_version(),
            self.game_version
        );
        if let Some(level) = mode.forced_ascension() {
            assert_eq!(
                self.ascension_level, level,
                "a {mode} run is an ascension-{level} run"
            );
        }
        assert!(
            self.ascension_level <= mode.max_ascension(),
            "a {mode} run's ascension is 0..={} (got {})",
            mode.max_ascension(),
            self.ascension_level
        );
        if mode.is_blitz() || self.run_state.game_mode.is_blitz() {
            // Blitz reads the ascension number as a level SET
            // (`AscensionHelper.GetLevelForBlitz`), and its act map is the
            // fixed line. Redo what the constructor derived from the number
            // under the standard ladder, then the map.
            let rs = &mut self.run_state;
            rs.game_mode = mode;
            rs.current_hp = rs.max_hp;
            rs.max_potion_slots = RunState::new().max_potion_slots;
            rs.master_deck
                .retain(|c| c.card_id != crate::cards::CardId::AscendersBane);
            Self::apply_ascension_setup(rs);
            let master = self.run_state.rng.seed;
            self.reseed_run(master);
            return self;
        }
        self.run_state.game_mode = mode;
        self
    }

    /// Set the run's hashed master seed (C# `RunRngSet.Seed`) to the full
    /// `master` — the way into a v0.111.0 run, whose master seed is a 64-bit
    /// XxHash64 that the `i32` constructors cannot carry (GH #788). Use
    /// [`crate::GameVersion::run_seed_hash`] to go from a seed string.
    ///
    /// The value is brought into the run's build range first (v0.107.1 keeps
    /// the low 32 bits) and [`Self::seed`] becomes its `i32` view. Re-derives
    /// every RNG stream, the act-1 map and the act-1 boss pin, like a fresh
    /// constructor would. A no-op when `master` already is the run's seed.
    ///
    /// # Panics
    /// If the run has left its initial [`Phase::MapChoice`] or is in combat.
    #[must_use]
    pub fn with_run_seed(mut self, master: u64) -> Self {
        let master = self.game_version.normalize_seed(master);
        if master == self.run_state.rng.seed {
            return self;
        }
        assert!(
            self.phase == Phase::MapChoice && self.combat.is_none(),
            "RunManager::with_run_seed must be chained before the run starts \
             (phase = {:?})",
            self.phase
        );
        self.seed = master as i32;
        self.run_state.rewards_rng_seed = u64::from(self.seed as u32);
        self.reseed_run(master);
        self
    }

    /// Rebuild everything the constructor derives from the master seed:
    /// the [`crate::RunRngSet`] (in the run's game build), the act-1 map, and
    /// — when content callbacks are wired — the act-1 boss pre-roll.
    fn reseed_run(&mut self, master: u64) {
        self.run_state.rng = crate::run_rng_set::RunRngSet::new_for(self.game_version, master);
        self.run_state.generate_map();
        self.run_state.pinned_act_boss = None;
        if let Some(pre_roll) = self.callbacks.pre_roll_act_boss {
            pre_roll(&mut self.run_state);
        }
    }

    /// The run-start ascension effects, read off `run_state`'s
    /// `ascension_level` and `game_mode` through
    /// [`RunState::has_ascension`] (C# `AscensionManager.ApplyEffectsTo`,
    /// `AscensionManager.cs:80-95`, plus the flags the engine derives once):
    /// WearyTraveler's 80% Neow start, TightBelt's lost potion slot,
    /// AscendersBane at the deck tail, Scarcity's rarity odds, DoubleBoss.
    ///
    /// Expects `current_hp == max_hp`, the default potion slots and no
    /// Ascender's Bane in the deck: [`Self::build`] calls it on a fresh
    /// state, [`Self::with_game_mode`] resets those first.
    fn apply_ascension_setup(run_state: &mut RunState) {
        use crate::AscensionLevel as L;
        if run_state.has_ascension(L::WearyTraveler) {
            run_state.current_hp = (f64::from(run_state.max_hp)
                * crate::runstate::WEARY_TRAVELER_HEAL_MULTIPLIER)
                .floor() as i32;
        }
        if run_state.has_ascension(L::TightBelt) {
            run_state.max_potion_slots = (run_state.max_potion_slots - 1).max(0);
        }
        if run_state.has_ascension(L::AscendersBane) {
            run_state.master_deck.push(ascenders_bane_card());
        }
        run_state.card_rarity_odds =
            crate::card_rewards::CardRarityOdds::new(run_state.ascension_view(&[L::Scarcity]));
        run_state.has_double_boss = run_state.has_ascension(L::DoubleBoss);
    }

    /// Shared body of [`Self::with_ascension`] / [`Self::with_game_version`].
    fn build(
        seed: i32,
        character_id: CharacterId,
        ascension_level: u8,
        game_version: crate::GameVersion,
    ) -> Self {
        let starter: CharacterStarter = character_starter(character_id);
        let mut run_state = RunState::new();
        run_state.game_version = game_version;

        // Bead `sts2-rs-xbkhd` (P9.3.b): thread the character class
        // onto `RunState.character_id` so the run-side sampler walks
        // (character-pool replacement sampling for card / relic
        // rewards, the post-combat heal gate, …) can read the class
        // directly instead of reverse-engineering it from starter-deck
        // contents. Mirrors Python `RunState.__init__` wiring at
        // `sts2-rl-agent@01c094d:sts2_env/run/run_state.py:1383-1387`.
        run_state.character_id = character_id;
        // Bead `sts2-rs-4aunm`: thread ascension onto RunState so
        // `RunState::generate_map` and other map-side consumers can
        // read it without the caller plumbing an extra arg.
        run_state.ascension_level = ascension_level;
        run_state.current_hp = starter.hp;
        run_state.max_hp = starter.hp;
        run_state.gold = starter.gold;
        // A3 Poverty does NOT touch starting gold. C# starting gold is the
        // flat `CharacterModel.StartingGold = 99` (`Player.cs:226` — no
        // ascension hook anywhere on the construction path); the 0.75×
        // multiplier applies only to encounter gold REWARDS
        // (`EncounterModel.cs:52-57`, see `RunState::roll_encounter_gold`)
        // and treasure-chest gold (`OneOffSynchronizer.cs:110-114`, see
        // `resolve_treasure_room`). The Python pin's starting-gold multiply
        // (run_state.py:1513) was fictional — removed per the 2026-06-12
        // ascension audit (bead sts2-rs-40ikw.2).
        // A2 WearyTraveler: Neow is the act-1 Ancient event, whose
        // `BeforeEventStarted` zeroes HP then heals `0.8 * MaxHp` at A2 — so
        // the run begins at 80% HP. (At base ascension Neow heals to full,
        // which is the default full-HP start, so this is a no-op below A2.)
        // C# truncates the decimal heal (`(int)Math.Min(amount, MaxHp)`).
        // Inter-act Ancient heals land in `advance_boss_act` /
        // `advance_act_on_boss_kill` via `RunState::apply_ancient_event_heal`.
        // A4 TightBelt: -1 max potion slot, saturating at 0.
        // A5 AscendersBane: append the unplayable+ethereal curse to the
        // master deck. Pin: sts2-rl-agent@01c094d run_state.py:1520-1532
        // / cards/status.py:160-166. Spec mirrors
        // `sts2-content::cards::ironclad_basic::ascenders_bane`
        // (cost=-1, type=Curse, target=None); spec-only fields
        // (keywords/effect) hang off the `CardId` lookup, not `Card`.
        // Standalone vs the rest of starter-deck plumbing (still
        // pending per the module header) — the curse-add step is its
        // own line in the Python pin, distinct from base-deck assembly.
        // A7 Scarcity: rebind the run's `CardRarityOdds` to the real
        // ascension level so both the rarity-roller's *_SCARCITY tables
        // (`CardRarityOdds::new`, gated on `SCARCITY_ASCENSION_LEVEL = 7`)
        // and the act-scaled upgrade roll (`roll_for_upgrade` →
        // `SCARCITY_CARD_UPGRADE_ODD_SCALING = 0.125` vs `0.25`) pick up
        // the halved upgrade rate at asc ≥ 7. Both branches were already
        // in place; this just threads the live level into `RunState`. Pin:
        // sts2-rl-agent@01c094d run_state.py:1534-1536 + rewards.py:30-31
        // + odds.py:160-189.
        // A10 DoubleBoss: flip the run-level flag at asc ≥ 10. The
        // actual two-boss-per-act map-gen wiring is a P9.A.10b follow-up;
        // this is the field + threshold setter only. Pin:
        // sts2-rl-agent@01c094d run_state.py:1544-1545.
        Self::apply_ascension_setup(&mut run_state);
        // Seed the legacy single-stream RNG so deterministic tests can
        // rely on a non-zero seed. The named-stream bundle on
        // RunState itself lands in the ewm6b follow-up.
        run_state.rewards_rng_seed = u64::from(seed as u32);
        // Bead `sts2-rs-4d93v`: re-seed the multi-stream RunRngSet from
        // the caller's seed. Without this, `RunState::new()` defaults
        // to `RunRngSet::new(0)` and every map/encounter/reward roll
        // uses the same fixed seed regardless of what the caller
        // passes. Discovered via R3.2 map-parity script: 3 different
        // string seeds produced byte-identical act maps.
        //
        // GH #788: seeded in the run's game build. `seed` is the i32 view of
        // the hashed master seed; a v0.111.0 master wider than 32 bits comes
        // in through [`Self::with_run_seed`].
        run_state.rng =
            crate::run_rng_set::RunRngSet::new_for(game_version, u64::from(seed as u32));
        // Grant the starter relic. Mirrors Python's
        // `player.obtain_relic(config["starter_relic"])`.
        run_state.relics.push(starter.starter_relic);
        run_state.last_obtained_relic = Some(starter.starter_relic);

        // Bead `sts2-rs-7kl4f` (P9-DISPATCH foundation): generate the
        // act-1 map so `Phase::MapChoice` has children to enumerate.
        // Mirrors Python `RunManager.__init__` ordering at
        // `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:226-241` —
        // the run-start map is rolled before the agent ever sees
        // `get_available_actions`. The relic-grab-bag populate /
        // `after_relic_grab_bags_populated` / `_generate_rooms` /
        // `after_act_entered` legs of `initialize_run` stay caller-
        // driven (workspace-dep direction: their inputs live in
        // `sts2-content`); only the content-agnostic map roll is
        // wired here.
        run_state.generate_map();

        Self {
            run_state,
            combat: None,
            seed,
            character_id,
            ascension_level,
            game_version,
            heal_after_combat: starter.heal_after_combat,
            phase: Phase::MapChoice,
            callbacks: ContentCallbacks::default(),
            card_reward_options: Vec::new(),
            card_reward_upgraded: Vec::new(),
            card_reward_enchantments: Vec::new(),
            card_reward_bundles: None,
            boss_relic_options: Vec::new(),
            pending_boss_act_advance: false,
            pending_run_win: false,
            ancient_heal_done: false,
            dread_act_entry_done: false,
            resume_event_after_rewards: false,
            resume_shop_after_rewards: None,
            parasol_resume: None,
            resume_rest_site_after_rewards: false,
            card_offer_choose_screen: false,
            pending_choose_screen_post_add: Vec::new(),
            card_offer_can_skip: true,
            card_reward_can_reroll: false,
            card_reward_reroll_mode: None,
            shop_inventory: None,
            blitz_shop: None,
            blitz_pick: None,
            blitz_chest: None,
            reward_screen: None,
            outer_reward_screens: Vec::new(),
            reward_screen_must_take: false,
            combat_start_hp: 0,
        }
    }

    /// Builder-style setter for [`crate::monster_ai::EnemyAiMode`].
    #[must_use]
    pub fn with_enemy_ai_mode(mut self, mode: crate::monster_ai::EnemyAiMode) -> Self {
        self.set_enemy_ai_mode(mode);
        self
    }

    /// Set the run's [`crate::monster_ai::EnemyAiMode`] (propagates onto any live combat too).
    pub fn set_enemy_ai_mode(&mut self, mode: crate::monster_ai::EnemyAiMode) {
        self.run_state.enemy_ai_mode = mode;
        if let Some(c) = self.combat.as_mut() {
            c.enemy_ai_mode = mode;
        }
    }

    /// Read the run's active [`crate::monster_ai::EnemyAiMode`].
    #[must_use]
    pub fn enemy_ai_mode(&self) -> crate::monster_ai::EnemyAiMode {
        self.run_state.enemy_ai_mode
    }

    /// Whether the active combat is paused awaiting an external Mode B enemy decision.
    #[must_use]
    pub fn has_pending_enemy_decision(&self) -> bool {
        self.combat
            .as_ref()
            .is_some_and(CombatState::has_pending_enemy_decision)
    }

    /// Commit an external enemy policy's `choice_idx` for the paused enemy decision.
    pub fn step_enemy_decision(&mut self, choice_idx: usize) -> Result<ActionResult, String> {
        let Some(combat) = self.combat.as_mut() else {
            return Err("step_enemy_decision called outside combat".to_owned());
        };
        let _ = crate::combat_loop::apply_enemy_decision(combat, choice_idx)?;
        if combat.is_over {
            return Ok(self.exit_combat_and_transition());
        }
        Ok(ActionResult::Advanced)
    }

    /// Choose which of the two Act-1 models this run walks (GH #544).
    ///
    /// Builder-style; chain after [`Self::new`] / [`Self::with_ascension`]
    /// and **before** `initialize_run_setup`, which is where the act's rooms
    /// are pre-generated off `up_front`. Setting it afterwards changes
    /// nothing about the rooms already rolled.
    ///
    /// Only [`ActVariant::Overgrowth`] and [`ActVariant::Underdocks`] are
    /// act-1 models; passing an act-2/3 variant leaves act 1 on the default.
    #[must_use]
    pub fn with_act1(mut self, act1: ActVariant) -> Self {
        self.run_state.act1 = act1;
        self
    }

    /// Roll the Act-1 variant from this run's seed, the way the real game
    /// does at `StartRunLobby.BeginRunLocally` (GH #544).
    ///
    /// Uses the dedicated `act_selection` stream and assumes Underdocks is
    /// **unlocked** with `TestMode.IsOn` semantics — i.e. the seed alone
    /// decides, with no unlock gate and no first-discovery force-pick. That
    /// is a deliberate simplification of the live game, where a player's
    /// first Underdocks-eligible run is forced to Underdocks regardless of
    /// seed; see [`crate::act_selection`] for why reproducibility from the
    /// seed is what the training harness needs.
    #[must_use]
    pub fn with_rolled_act1(self) -> Self {
        // The run's master seed in its game build (GH #788) — for v0.107.1
        // this is `self.seed` as a `uint`, exactly the old `roll_acts(seed)`.
        let acts = crate::act_selection::roll_acts_for(
            self.game_version,
            self.run_state.rng.seed,
            &crate::act_selection::ActSelectionUnlocks::test_mode_on(true),
        );
        self.with_act1(acts[0])
    }

    /// Inject content-layer callbacks. Builder-style — chain after
    /// [`Self::new`] / [`Self::with_ascension`]. Bead `sts2-rs-7kl4f`.
    #[must_use]
    pub fn with_content_callbacks(mut self, callbacks: ContentCallbacks) -> Self {
        self.callbacks = callbacks;
        // The Act-1 map was generated in [`Self::new`] before callbacks
        // were available, so the act-start boss pre-roll happens here
        // instead. Subsequent acts get their pre-roll inline in
        // [`Self::advance_act_on_boss_kill`] right after the new map is
        // laid out.
        if let Some(pre_roll) = self.callbacks.pre_roll_act_boss {
            pre_roll(&mut self.run_state);
        }
        self
    }

    /// Start the run inside the Neow event room instead of the default
    /// [`Phase::MapChoice`]. Rolls the run-start relic offers via
    /// [`crate::runstate::RunState::roll_neow_offers_if_needed`], sets
    /// [`crate::runstate::RunState::current_event`] to
    /// [`crate::events::EventId::Neow`], and parks the phase at
    /// [`Phase::Event`] so the agent's first action is a Neow choice.
    ///
    /// Mirrors C# / real-game behavior: every captured scraped run
    /// (`../sts2_run_scraper/data/`) starts with `first_room_type='ancient'`
    /// and `EVENT.NEOW` active. The default [`Self::new`] skips Neow so
    /// the ~75 existing run_manager tests and downstream consumers that
    /// rely on "fresh run = ready to pick first map column" keep
    /// working unchanged; the corpus-replay path (sub-bead
    /// `sts2-rs-k8z6m`) opts into Neow-start via this builder.
    ///
    /// Resolving the Neow option transitions through the generic
    /// event-resolve path in [`Self::do_event_choice`] which sets phase
    /// to [`Phase::MapChoice`] — same code path used by every other
    /// `Phase::Event` exit.
    ///
    /// Builder-style; chain after [`Self::new`] /
    /// [`Self::with_content_callbacks`].
    ///
    /// Bead `sts2-rs-g24zv` (R3.1.3 under `sts2-rs-nr8l4`).
    #[must_use]
    pub fn with_neow_start(mut self) -> Self {
        // A Blitz Neow offers its one BLITZ option before any `Rng` draw
        // (`Neow.cs:218-223`), so its relic offers are never rolled.
        if !self.run_state.game_mode.is_blitz() {
            self.run_state.roll_neow_offers_if_needed();
        }
        self.run_state
            .enter_event_room(crate::events::EventId::Neow);
        // C# `RunManager` calls `State.Act.MarkRoomVisited(room.RoomType)` on
        // every top-level room entry (`RunManager.cs:903`), and the Neow room
        // is an EventRoom — so entering it advances act 1's `eventsVisited`
        // cursor to 1 BEFORE any pool event is pulled (verified live:
        // `dump_rooms` right after StartRun shows `events_visited == 1`).
        // Without this the first act-1 event room offers the slot-0 event
        // that C# never sees (RP3: Rust JungleMazeAdventure vs C#
        // RoomFullOfCheese).
        self.run_state.acts[0].events_visited += 1;
        self.phase = Phase::Event;
        self
    }

    /// Bind a pending event room so the next
    /// [`Self::get_available_actions`] offers its real options (GH #841).
    ///
    /// While `current_event` is `None` the engine offers one placeholder
    /// `EventChoice`, and taking it resolves option 0: a driver that never
    /// binds never makes an event choice. The game (and `PpoRunEnv`, GH #302)
    /// binds on room entry. No-op outside an unbound event room or when the
    /// callback isn't wired; idempotent and RNG-free otherwise.
    pub fn bind_pending_event(&mut self) {
        if self.phase == Phase::Event && self.run_state.current_event.is_none() {
            if let Some(bind) = self.callbacks.bind_pending_event {
                bind(&mut self.run_state);
            }
        }
        self.open_fake_merchant_if_bound();
    }

    /// Open the Fake Merchant's shop page once its event is bound (GH #1607).
    ///
    /// C# `FakeMerchant` has no options (`GenerateInitialOptions` is empty):
    /// its page is `NFakeMerchant`, a merchant inventory over the six fake
    /// relics `BeforeEventStarted` stocked, with Proceed to the map. The
    /// engine plays it as [`Phase::Shop`] over that inventory (moved out of
    /// `event_state.fake_merchant`, [`crate::shop::ShopInventory::fake_merchant`]
    /// set): `ShopBuyRelic` buys any stocked relic it can afford, any number
    /// of times; `LeaveShop` ends the event; a thrown Foul Potion
    /// ([`RunAction::UsePotionOutOfCombat`]) starts its fight. The event stays
    /// bound (`current_event`) for the whole visit, as the room does.
    ///
    /// No-op unless the run stands on the bound Fake Merchant's page with
    /// its stock not yet opened; idempotent and RNG-free. Hosts that bind an
    /// event through the content callback directly (not
    /// [`Self::bind_pending_event`]) call this after it.
    pub fn open_fake_merchant_if_bound(&mut self) {
        if self.phase != Phase::Event
            || self.run_state.current_event != Some(crate::events::EventId::FakeMerchant)
            || self.run_state.event_combat.is_some()
        {
            return;
        }
        if let Some(inv) = self.run_state.event_state.fake_merchant.take() {
            self.shop_inventory = Some(inv);
            self.phase = Phase::Shop;
        }
    }

    /// Exit a bound event room that yields 0 options in `Sts2HeadlessRunner`
    /// (`LocString.Exists == false`), preserving `current_room`'s `(map_coord, map_point_type)`
    /// and advancing to [`Phase::MapChoice`], matching `MacroRunSession.cs:1764-1804`.
    pub fn skip_headless_empty_event(&mut self) {
        let coord_keep = self.run_state.current_room.and_then(|r| r.map_coord);
        let point_keep = self.run_state.current_room.and_then(|r| r.map_point_type);
        let _ = self.run_state.exit_event_room();
        if let (Some(coord), Some(point_type)) = (coord_keep, point_keep) {
            let room_type = self
                .run_state
                .current_room
                .map_or(crate::runstate::RoomType::Event, |r| r.room_type);
            self.run_state.current_room =
                Some(crate::runstate::Room::at(coord, point_type, room_type));
        }
        self.phase = Phase::MapChoice;
    }

    /// True when an unredeemed Egg relic (`FrozenEgg`/`MoltenEgg`/`ToxicEgg`)
    /// is queued alongside an open `CardReward` so the relic pick surfaces first.
    #[must_use]
    pub fn is_egg_relic_reward_first(&self) -> bool {
        self.egg_relic_reward_first()
    }

    /// True when the currently open `CardReward` can be rerolled via `Driftwood`.
    #[must_use]
    pub fn card_reward_can_reroll(&self) -> bool {
        self.phase == Phase::CardReward
            && self.card_reward_can_reroll
            && !self.card_reward_options.is_empty()
            && !self.card_offer_choose_screen
            && self.card_reward_bundles.is_none()
    }

    /// Reroll the currently open `CardReward` once via `Driftwood` (`CardReward.Reroll`,
    /// `CardReward.cs:321-331`), consuming `CanReroll` and staying in `Phase::CardReward`.
    pub fn reroll_card_reward(&mut self) -> ActionResult {
        if !self.card_reward_can_reroll() {
            return ActionResult::InvalidForPhase;
        }
        self.card_reward_can_reroll = false;
        match self.card_reward_reroll_mode.unwrap_or(CardRewardRerollMode::CombatRoom) {
            CardRewardRerollMode::CombatRoom => {
                self.roll_card_reward_options();
            }
            CardRewardRerollMode::ForRoom(room) => {
                if let Some(roll) = self.callbacks.roll_hook_card_reward {
                    let reward = roll(&mut self.run_state, room);
                    self.card_reward_options = reward.options;
                    self.card_reward_upgraded = reward.upgraded;
                    self.card_reward_enchantments = reward.enchantments;
                } else {
                    self.roll_card_reward_options();
                }
            }
            CardRewardRerollMode::NonCombat => {
                let roller = self
                    .callbacks
                    .generate_noncombat_card_reward_options
                    .or(self.callbacks.generate_card_reward_options);
                self.card_reward_options =
                    roller.map(|f| f(&mut self.run_state)).unwrap_or_default();
                self.card_reward_upgraded =
                    std::mem::take(&mut self.run_state.card_reward_upgraded_flags);
                self.card_reward_enchantments =
                    std::mem::take(&mut self.run_state.card_reward_enchantments);
            }
        }
        if self.card_reward_options.is_empty() {
            self.advance_after_card_reward();
        }
        ActionResult::Advanced
    }

    /// The bound Fake Merchant's stock while its shop page is not yet open.
    fn staged_fake_merchant(&self) -> Option<&crate::shop::ShopInventory> {
        if self.run_state.current_event != Some(crate::events::EventId::FakeMerchant)
            || self.run_state.event_combat.is_some()
        {
            return None;
        }
        self.run_state.event_state.fake_merchant.as_ref()
    }

    /// Whether the open shop is the Fake Merchant's (GH #1607).
    #[must_use]
    pub fn in_fake_merchant_shop(&self) -> bool {
        self.phase == Phase::Shop
            && self
                .shop_inventory
                .as_ref()
                .is_some_and(|i| i.fake_merchant)
    }

    /// Access the wired callbacks (mostly for tests).
    #[must_use]
    pub const fn content_callbacks(&self) -> &ContentCallbacks {
        &self.callbacks
    }

    /// Current run phase. Mirrors Python's `phase` property
    /// (`run_manager.py:274-278`). Returns [`Phase::RunOver`] iff
    /// the run is finished (currently never — `take_action` is a
    /// no-op skeleton).
    #[must_use]
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    /// Set the current phase. Restricted to within-crate callers so
    /// the future per-phase `_enter_*` handlers (sub-modules of
    /// `run_manager`) can transition without exposing a public
    /// "stomp the state machine" footgun. Currently only the unit
    /// tests use it; the `dead_code` allow drops once the first
    /// phase handler lands.
    #[allow(dead_code)]
    pub(crate) fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
    }

    /// Open the merchant with `inventory` as stocked (no roll) — a test /
    /// reconstruction surface like [`Self::debug_place_on_map`]. Never call it
    /// on a recorded or parity-pinned run.
    pub fn debug_open_shop(&mut self, inventory: crate::shop::ShopInventory) {
        self.shop_inventory = Some(inventory);
        self.phase = Phase::Shop;
    }

    /// Build this run's act maps the way a co-op run does: one room fewer
    /// per act. C# `StandardActMap` sets `_mapLength =
    /// actModel.GetNumberOfRooms(isMultiplayer) + 1`, and `GetNumberOfRooms`
    /// subtracts one in multiplayer (`ActModel.cs:261-268`); the map's RNG
    /// (`act_N_map` off the run seed), its point-type counts and its pruning
    /// do not depend on the player count. Verified against 19 recorded co-op
    /// act maps (7 seeds, 2026-11-08): node for node and edge for edge, the
    /// Spoils Map act included (`apply_spoils_map` sizes from the map).
    ///
    /// Shortens every act's `num_rooms` once and rebuilds the current act's
    /// map from a fresh map stream, so call it right after constructing the
    /// run and before [`Self::debug_place_on_map`] (which builds later acts
    /// from `num_rooms` as it advances). Only the map: encounter counts and
    /// everything else stay single-player.
    ///
    /// Reconstruction surface, NOT a parity surface.
    ///
    /// # Errors
    /// When the run has no act list, or its maps are already co-op sized.
    pub fn debug_use_coop_maps(&mut self) -> Result<(), String> {
        if self.run_state.acts.is_empty() {
            return Err("this run has no act list to shorten".to_owned());
        }
        if self.run_state.coop_maps {
            return Err("this run already builds co-op maps".to_owned());
        }
        for act in &mut self.run_state.acts {
            act.num_rooms = act.num_rooms.saturating_sub(1);
        }
        self.run_state.coop_maps = true;
        // The single-player maps already drew from their `act_N_map`
        // streams; the co-op ones start them fresh, as the game does.
        self.run_state.rng.map_rngs.clear();
        if self.run_state.current_act_map.is_some() {
            self.run_state.generate_map();
        }
        Ok(())
    }

    /// Place this run on `act`'s map at `coord` without walking to it.
    ///
    /// The positioning half of a live-state import. The map graph is a pure
    /// function of `(seed, act)`, so a run rebuilt at the same seed already
    /// HAS the node the player is standing on — it just has not travelled
    /// there. This sets the traversal trackers directly (current node,
    /// [`RunState::visited_map_coords`], both floor counters) and parks the
    /// run in [`Phase::MapChoice`], so the next decision is "where do I go
    /// from here" with the correct children enumerated.
    ///
    /// No room is resolved and no `after_room_entered` hook fires: placement
    /// is not a walk, and a walk would consume RNG the importer has no
    /// business consuming — the cursors are restored from the world instead.
    /// Any live combat is discarded.
    ///
    /// `visited` is recorded verbatim (the live wire carries the exact list),
    /// with `coord` appended if it is missing.
    ///
    /// Reconstruction surface, NOT a parity surface: never call it on a
    /// recorded or parity-pinned run.
    ///
    /// # Errors
    /// When `act` is outside this run's range, when the run has already
    /// advanced past `act`, when the act map cannot be generated, or when
    /// `coord` is not a grid-live node on that map.
    pub fn debug_place_on_map(
        &mut self,
        act: u8,
        coord: crate::map::MapCoord,
        visited: Vec<crate::map::MapCoord>,
        act_floor: i32,
        total_floor: i32,
    ) -> Result<(), String> {
        let acts = self.run_state.acts.len().max(3);
        if act < 1 || usize::from(act) > acts {
            return Err(format!("act {act} is outside this run's 1..={acts}"));
        }
        if self.run_state.act_index > act {
            return Err(format!(
                "run is already at act {}, cannot go back to act {act}",
                self.run_state.act_index
            ));
        }
        // Advance the way the run itself would (per-act reset + regeneration
        // off the act's own map RNG), so the map placed onto is the one this
        // run would have generated on arrival.
        while self.run_state.act_index < act {
            self.run_state.advance_act();
            self.run_state.generate_map();
        }
        if self.run_state.current_act_map.is_none() {
            self.run_state.generate_map();
        }
        let point_type = {
            let map = self
                .run_state
                .current_act_map
                .as_ref()
                .ok_or_else(|| format!("act {act}'s map could not be generated"))?;
            // The start, boss and A10 second-boss points sit outside the room
            // grid (`ActMap.boss` / `second_boss`), and a boss fight is a
            // position the live game can be in.
            let idx = map
                .grid
                .get(&coord)
                .copied()
                .or_else(|| {
                    [map.start, map.boss, map.second_boss]
                        .into_iter()
                        .flatten()
                        .find(|&i| map.point(i).coord == coord)
                })
                .ok_or_else(|| {
                    format!(
                        "({}, {}) is not a live node on act {act}'s map",
                        coord.col, coord.row
                    )
                })?;
            map.point(idx).point_type
        };
        self.run_state.visited_map_coords = visited;
        if !self.run_state.visited_map_coords.contains(&coord) {
            self.run_state.visited_map_coords.push(coord);
        }
        self.run_state.act_floor = act_floor;
        self.run_state.total_floor = total_floor;
        self.run_state.current_room = Some(crate::runstate::Room::at(
            coord,
            point_type,
            point_type.to_room_type(),
        ));
        self.run_state.in_ancient_room = false;
        // Leaving an event room drops its binding, or the next event room
        // would reuse this event instead of drawing from the act pool.
        self.run_state.exit_event_room();
        self.combat = None;
        self.phase = Phase::MapChoice;
        Ok(())
    }

    /// Park the run at `act`'s entrance, the way a run stands before its
    /// first map choice of the act: the act entered (advanced and generated
    /// as [`Self::debug_place_on_map`] does), no node, nothing visited, act
    /// floor 0, `total_floor` floors behind it, choosing a path. The game's
    /// own state stands on the act's start node there (the Ancient, row 0),
    /// which the engine never enters (GH #1654).
    ///
    /// # Errors
    ///
    /// As [`Self::debug_place_on_map`]: `act` out of range or behind the run,
    /// or its map cannot be generated.
    pub fn debug_park_at_act_entrance(&mut self, act: u8, total_floor: i32) -> Result<(), String> {
        let acts = self.run_state.acts.len().max(3);
        if act < 1 || usize::from(act) > acts {
            return Err(format!("act {act} is outside this run's 1..={acts}"));
        }
        if self.run_state.act_index > act {
            return Err(format!(
                "run is already at act {}, cannot go back to act {act}",
                self.run_state.act_index
            ));
        }
        while self.run_state.act_index < act {
            self.run_state.advance_act();
            self.run_state.generate_map();
        }
        if self.run_state.current_act_map.is_none() {
            self.run_state.generate_map();
        }
        if self.run_state.current_act_map.is_none() {
            return Err(format!("act {act}'s map could not be generated"));
        }
        self.run_state.visited_map_coords.clear();
        self.run_state.act_floor = 0;
        self.run_state.total_floor = total_floor;
        self.run_state.current_room = None;
        self.run_state.in_ancient_room = false;
        self.run_state.exit_event_room();
        self.combat = None;
        self.phase = Phase::MapChoice;
        Ok(())
    }

    /// Drop the run into `combat` as it stands — the workbench's state-import
    /// combat lane (GH #708): a fight rebuilt from a live-game paste
    /// (`sts2_wire::state_from_json`) grafted onto the run the run lane
    /// rebuilt, so the play loop, the advisors and the post-combat flow run
    /// over the exact board. Nothing is rolled: the combat carries its own
    /// RNG lineage. A run with no current room (a map-less paste parked at
    /// the act entrance) gets a map-less room of `room_type` so the reward
    /// chain after the fight knows what kind of fight it was.
    pub fn debug_enter_combat(
        &mut self,
        combat: CombatState,
        room_type: crate::runstate::RoomType,
    ) {
        if self.run_state.current_room.is_none() {
            self.run_state.current_room = Some(crate::runstate::Room::new(room_type));
        }
        self.run_state.in_ancient_room = false;
        self.combat = Some(combat);
        self.phase = Phase::Combat;
    }

    // -----------------------------------------------------------------------
    // Graft setters: park a rebuilt run AT a decision the live game shows.
    //
    // Every one is a reconstruction surface like `debug_place_on_map` /
    // `debug_open_shop`: never call it on a recorded or parity-pinned run.
    // None of them reads an RNG stream or fires an on-obtain / room-entered
    // hook — the live game already did that work, and the cursors restored
    // from its snapshot already count it.
    // -----------------------------------------------------------------------

    /// Replace the master deck with `deck` verbatim — no `after_obtained`,
    /// no `ModifyCardBeingAddedToDeck`, no deck-add listeners. The cards are
    /// the caller's: build them for the run's game version
    /// ([`crate::build_card_for_version`]) and stamp their enchantments first.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_set_master_deck(&mut self, deck: Vec<crate::cards::Card>) {
        self.run_state.master_deck = deck;
    }

    /// Set the current room's [`crate::runstate::RoomType`], keeping its map
    /// coordinate and point type (a coord-less room is created when the run
    /// stands in none). The reward chain reads it: a card reward after a `?`
    /// node's fight must know the fight was a Monster / Elite room.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_set_room_type(&mut self, room_type: crate::runstate::RoomType) {
        self.run_state.current_room = Some(match self.run_state.current_room {
            Some(mut room) => {
                room.room_type = room_type;
                room
            }
            None => crate::runstate::Room::new(room_type),
        });
        self.run_state.in_ancient_room = false;
    }

    /// Open [`Phase::CardReward`] offering `cards` (each built with its
    /// upgrade flag and enchantment, which the pick keeps).
    ///
    /// `choose_screen` marks a run-effect choose-a-card screen (C#
    /// `FromChooseACardScreen`, `card_offer_choose_screen()`), `can_skip`
    /// whether the offer may be skipped (a forced grid offers neither the skip
    /// nor Pael's Wing's sacrifice). With `bundles` the offering is a Scroll
    /// Boxes pack pick instead (pick one pack, every card of it is added, no
    /// skip) and `cards` is ignored.
    ///
    /// Any open offer, choose-screen tail (HeftyTablet's Injury) and
    /// "return to the event / shop / rest site" marker is dropped, so the pick
    /// settles to the map like a plain combat reward; a queued relic reward
    /// is kept.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_open_card_offer(
        &mut self,
        cards: &[crate::cards::Card],
        can_skip: bool,
        choose_screen: bool,
        bundles: Option<Vec<Vec<crate::cards::CardId>>>,
    ) {
        self.pending_choose_screen_post_add.clear();
        self.resume_event_after_rewards = false;
        self.resume_shop_after_rewards = None;
        self.resume_rest_site_after_rewards = false;
        if let Some(bundles) = bundles {
            self.card_reward_options = bundles.iter().filter_map(|b| b.first().copied()).collect();
            self.card_reward_upgraded.clear();
            self.card_reward_enchantments.clear();
            self.card_reward_bundles = Some(bundles);
            self.card_offer_choose_screen = false;
            self.card_offer_can_skip = true;
        } else {
            self.card_reward_options = cards.iter().map(|c| c.card_id).collect();
            self.card_reward_upgraded = cards.iter().map(|c| c.upgraded).collect();
            self.card_reward_enchantments = cards.iter().map(|c| c.enchantments).collect();
            self.card_reward_bundles = None;
            self.card_offer_choose_screen = choose_screen;
            self.card_offer_can_skip = can_skip;
        }
        self.phase = Phase::CardReward;
    }

    /// Stand in an Event room bound to `event_id` at its first page, phase
    /// [`Phase::Event`] — the state real room entry leaves behind.
    ///
    /// The room keeps its map coordinate (its type becomes Event); any live
    /// combat and any bound event are dropped. `begin` binds the event: pass
    /// `sts2_content::events::dispatch::begin_event_in_entered_room` (which
    /// also runs FakeMerchant's `BeforeEventStarted`), or
    /// [`RunState::bind_event`] where content is not wired. The event's own
    /// RNG is derived from the run seed and the event id, so page 0
    /// reproduces; later pages are reached by replaying
    /// [`RunAction::EventChoice`] from here.
    ///
    /// Does NOT advance the act's `events_visited` cursor (this is not a pool
    /// draw) and fires no `AfterRoomEntered`. Every run-level RNG stream is
    /// restored after `begin`: binding re-runs entry work the live game
    /// already did (a Combat-layout event's `Rng.Niche` HP rolls), and the
    /// snapshot's cursors already count it. A FakeMerchant inventory rolled
    /// here therefore reads the post-roll cursor and need not match the game's.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_enter_event(
        &mut self,
        event_id: crate::events::EventId,
        begin: impl FnOnce(&mut RunState, crate::events::EventId),
    ) {
        self.debug_set_room_type(crate::runstate::RoomType::Event);
        let _ = self.run_state.exit_event_room();
        self.run_state.event_combat = None;
        let rng = self.run_state.rng.clone();
        begin(&mut self.run_state, event_id);
        self.run_state.rng = rng;
        self.combat = None;
        self.shop_inventory = None;
        self.phase = Phase::Event;
        self.open_fake_merchant_if_bound();
    }

    /// Stand at a rest site ([`Phase::RestSite`]) and return the options it
    /// offers, in [`RunAction::RestOption`] index order. `taken` are options
    /// already used this visit (a `MiniatureTent` second pick), which the
    /// offer then omits and which also make leaving legal.
    ///
    /// The room keeps its map coordinate (its type becomes RestSite); any open
    /// Smith pick and any live combat are dropped. Smith then works through
    /// `take_action(RestOption)` → `SmithCard` as on a real visit.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_enter_rest_site(
        &mut self,
        taken: Vec<crate::runstate::RestSiteOption>,
    ) -> Vec<crate::runstate::RestSiteOption> {
        self.debug_set_room_type(crate::runstate::RoomType::RestSite);
        self.run_state.pending_choice = None;
        self.run_state.cook_select_open = false;
        self.run_state.deck_select_picked.clear();
        self.run_state.rest_site_taken = taken;
        self.resume_rest_site_after_rewards = false;
        self.combat = None;
        self.enter_rest_site()
    }

    /// Queue `n` interactive deck removals (Precise Scissors, Empty Cage,
    /// an event's "remove a card"): `RemoveDeckCard` picks preempt the phase.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_deck_removals(&mut self, n: u32) {
        self.run_state.pending_deck_removals += n;
    }

    /// Queue `n` interactive deck upgrades (Pomander, an event's "upgrade a
    /// card"): `UpgradeDeckCard` picks over the upgradable subset.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_deck_upgrades(&mut self, n: u32) {
        self.run_state.pending_deck_upgrades += n;
    }

    /// Queue `n` interactive deck transforms of the NewLeaf shape: the
    /// replacement is rolled off `Rng.Niche` AFTER the pick, as in C#
    /// (`TransformToRandom`), so no roll happens here. `basic_only`
    /// restricts the pool to Basic-rarity cards (Wood Carvings' select), but
    /// its fixed replacement (Peck / Toric Toughness) is not modelled — the
    /// pick choice is what this surface reproduces.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_deck_transforms(&mut self, n: u32, basic_only: bool) {
        for _ in 0..n {
            self.run_state
                .pending_deck_transforms
                .push(crate::runstate::PendingDeckTransform {
                    basic_only,
                    ..Default::default()
                });
        }
    }

    /// Queue `n` interactive deck enchants stamping `amount` of
    /// `enchantment`, optionally restricted to one card type (Self-Help Book).
    /// `optional` marks an "up to N" screen (Kifuda / Gnarled Hammer).
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_deck_enchants(
        &mut self,
        n: u32,
        enchantment: crate::cards::EnchantmentId,
        amount: i32,
        optional: bool,
        type_restriction: Option<crate::cards::CardType>,
    ) {
        for _ in 0..n {
            self.run_state
                .pending_deck_enchants
                .push(crate::runstate::PendingDeckEnchant {
                    enchantment,
                    amount,
                    type_restriction,
                    secondary_type: None,
                    optional,
                });
        }
    }

    /// Drop every queued player choice, and every effect deferred until one
    /// resolves: rewards, choose-a-card screens, card grants, bundles, deck
    /// removals / upgrades / transforms / enchants, potion swaps, post-pick
    /// relic grants and curses, and the legacy `pending_choice`.
    ///
    /// A run rebuilt from a live screen adds the owned relics with their
    /// pickup hooks (`force_add_relic` → `dispatch_after_obtained`). The live
    /// run already resolved those pickups' choices; left queued, they
    /// surface the first time the rebuilt run advances (Lead Paperweight's
    /// choose screen in place of Tablet of Truth's next page, GH #1183).
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_clear_pending_choices(&mut self) {
        let rs = &mut self.run_state;
        rs.pending_rewards.clear();
        rs.relic_rewards.clear();
        rs.pending_card_selects.clear();
        rs.pending_card_grants.clear();
        rs.pending_bundles.clear();
        rs.pending_deck_removals = 0;
        rs.pending_removal_basic_tag = None;
        rs.pending_removal_paels_tooth = false;
        rs.pending_paels_tooth_picks.clear();
        rs.pending_post_removal_cards.clear();
        rs.pending_post_removal_hp_loss = 0;
        rs.pending_post_removal_max_hp_gain = 0;
        rs.pending_post_removal_gold_loss = 0;
        rs.pending_post_upgrade_hp_loss = 0;
        rs.pending_post_pick_cards.clear();
        rs.pending_swipe_returns.clear();
        rs.pending_neows_bones_curses = 0;
        rs.pending_post_pick_relic_grants.clear();
        rs.pending_deck_upgrades = 0;
        rs.pending_deck_transforms.clear();
        rs.pending_claws_selection = None;
        rs.pending_deck_enchants.clear();
        rs.pending_potion_swaps.clear();
        rs.pending_choice = None;
        rs.deck_select_picked.clear();
        rs.cook_select_open = false;
    }

    /// Queue a multi-pick card grant (Room Full of Cheese's Gorge, Sea Glass):
    /// pick up to `pick` of `options`, at least `min_pick` of them.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_card_grant(
        &mut self,
        options: Vec<crate::cards::Card>,
        pick: usize,
        min_pick: usize,
    ) {
        self.run_state
            .pending_card_grants
            .push(crate::runstate::PendingCardGrant {
                options,
                pick,
                min_pick: min_pick.min(pick),
             picked: Vec::new(), });
    }

    /// Queue a full-belt potion reward of `kind`: the `PotionSwap` decision
    /// (decline first, then one per belt slot) preempts the phase. Surfaced
    /// only on a run with `interactive_potion_swap` set.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_queue_potion_swap(&mut self, kind: crate::potions::PotionKind) {
        self.run_state.pending_potion_swaps.push(kind);
    }

    /// Open the reward screen ([`Phase::Rewards`], GH #1620) over `rewards`,
    /// listed in the given order. Leaving it routes on as after a combat
    /// room's rewards.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_open_reward_screen(&mut self, rewards: Vec<crate::runstate::ScreenReward>) {
        self.reward_screen_must_take = false;
        self.reward_screen = Some(
            rewards
                .into_iter()
                .enumerate()
                .map(|(index, reward)| RewardScreenEntry { index, reward })
                .collect(),
        );
        self.phase = Phase::Rewards;
    }

    /// Open [`Phase::BossRelic`] offering `relics` — the post-boss relic pick,
    /// which is also how this engine models the Act 2/3 Ancient's choice.
    ///
    /// The player is taken as already healed (the Ancient heals on entry,
    /// before its options; the live HP includes it), so the Ancient's
    /// `BeforeEventStarted` heal, its option setup (DustyTome's `Rewards`
    /// read) and its `AfterRoomEntered` (MawBank) are all skipped. The pick
    /// itself runs the real path: the act advances first iff the run stands
    /// in a Boss room below act 3 (a graft of the previous act's boss node);
    /// a run already placed on the NEW act's map keeps its act, gains the
    /// relic (with its on-obtain effect) and returns to the map.
    ///
    /// Reconstruction surface, never call on a recorded or parity-pinned run.
    pub fn debug_open_boss_relic(&mut self, relics: Vec<crate::RelicId>) {
        self.boss_relic_options = relics;
        self.ancient_heal_done = true;
        // Likewise the act-entry Ascender's Bane of a Dread run: the deck the
        // caller rebuilt at this screen already holds it.
        self.dread_act_entry_done = true;
        self.pending_boss_act_advance = false;
        self.combat = None;
        self.phase = Phase::BossRelic;
    }

    /// Actions legal in the current phase. Empty `Vec` when the run
    /// is over or the current phase has no callback wired. Bead
    /// `sts2-rs-7kl4f`.
    #[must_use]
    pub fn get_available_actions(&self) -> Vec<RunAction> {
        let mut actions = self.phase_available_actions();
        // A Blitz ware's deck pick is cancelable (C# `Cancelable = true`):
        // the confirm with no card picked, last.
        if self.blitz_pick.is_some() && self.deck_pick_pending() {
            actions.push(RunAction::ConfirmDeckSelection);
        }
        if !actions.is_empty() {
            self.push_potion_belt_actions(&mut actions);
        }
        actions
    }

    /// The potion popup's actions (GH #1606), appended after the phase's own
    /// so a policy that takes the first action is unaffected: out of combat
    /// one [`RunAction::UsePotionOutOfCombat`] per usable potion, then one
    /// [`RunAction::DiscardPotion`] per held potion; in combat (the player's
    /// turn, no open choice) the discards only. Only with
    /// [`crate::runstate::RunState::ooc_potion_actions`] set.
    ///
    /// C# `NPotionPopup`: Discard is enabled whenever the potion is not
    /// queued and `Player.CanUseOrRemovePotions` holds (`RefreshButtons`);
    /// Use for a `PotionUsage.AnyTime` potion likewise, plus
    /// `PassesCustomUsabilityCheck` (Foul Potion: a merchant to throw it
    /// at). `CanUseOrRemovePotions` is false while The Future of Potions,
    /// Stone of All Time or Ranwid the Elder runs (their `OnEventStarted`
    /// clears it until `OnEventFinished`). The popup also stays available on
    /// the reward, boss-relic and treasure screens; it is not offered while a
    /// deck pick, a card grant, a potion swap or the Smith pick preempts the
    /// phase (each is a card-select overlay the run loop resolves first).
    fn push_potion_belt_actions(&self, actions: &mut Vec<RunAction>) {
        if !self.run_state.ooc_potion_actions {
            return;
        }
        if self.phase == Phase::Combat {
            let Some(combat) = self.combat.as_ref() else {
                return;
            };
            if combat.is_over || combat.pending_choice.is_some() {
                return;
            }
            actions.extend(
                (0..combat.player.potions.len())
                    .map(|potion_slot| RunAction::DiscardPotion { potion_slot }),
            );
            return;
        }
        if self.run_state.potions.is_empty() || !self.ooc_potion_belt_open() {
            return;
        }
        for (potion_slot, &kind) in self.run_state.potions.iter().enumerate() {
            if self.potion_usable_out_of_combat(kind) {
                actions.push(RunAction::UsePotionOutOfCombat { potion_slot });
            }
        }
        actions.extend(
            (0..self.run_state.potions.len())
                .map(|potion_slot| RunAction::DiscardPotion { potion_slot }),
        );
    }

    /// Whether the out-of-combat potion popup is interactable now: a main
    /// out-of-combat screen with nothing preempting it, outside the three
    /// events that set `CanUseOrRemovePotions = false`.
    fn ooc_potion_belt_open(&self) -> bool {
        use crate::events::EventId;
        if !matches!(
            self.phase,
            Phase::MapChoice
                | Phase::Event
                | Phase::RestSite
                | Phase::Shop
                | Phase::CardReward
                | Phase::BossRelic
                | Phase::Treasure
                | Phase::Rewards
        ) {
            return false;
        }
        if self.deck_pick_pending()
            || self.blitz_pick.is_some()
            || !self.run_state.pending_card_grants.is_empty()
            || !self.run_state.pending_potion_swaps.is_empty()
            || self.run_state.pending_choice.is_some()
        {
            return false;
        }
        !(self.phase == Phase::Event
            && matches!(
                self.run_state.current_event,
                Some(
                    EventId::TheFutureOfPotions | EventId::StoneOfAllTime | EventId::RanwidTheElder
                )
            ))
    }

    /// Whether `kind` can be drunk out of combat in the current phase:
    /// `PotionUsage.AnyTime`, and Foul Potion only at a merchant shop
    /// (`FoulPotion.PassesCustomUsabilityCheck`: a `MerchantRoom`; the Fake
    /// Merchant event keeps its own throw option, GH #1607).
    fn potion_usable_out_of_combat(&self, kind: crate::potions::PotionKind) -> bool {
        if !kind.is_usable_any_time() {
            return false;
        }
        if kind == crate::potions::PotionKind::FoulPotion {
            return self.phase == Phase::Shop && self.shop_inventory.is_some();
        }
        true
    }

    /// Apply [`RunAction::UsePotionOutOfCombat`] / [`RunAction::DiscardPotion`]
    /// (GH #1606). Refused (`InvalidForPhase`) unless the action is currently
    /// offered.
    fn do_potion_belt_action(&mut self, action: RunAction) -> ActionResult {
        if !self.get_available_actions().contains(&action) {
            return ActionResult::InvalidForPhase;
        }
        match action {
            RunAction::DiscardPotion { potion_slot } => {
                if self.phase == Phase::Combat {
                    if let Some(combat) = self.combat.as_mut() {
                        combat.discard_potion(potion_slot);
                    }
                } else {
                    // C# `PotionCmd.Discard`: its only `AfterPotionDiscarded`
                    // listener (Belt Buckle) acts in combat only.
                    let _ = self.run_state.remove_potion_from_belt(potion_slot);
                }
                ActionResult::Advanced
            }
            RunAction::UsePotionOutOfCombat { potion_slot } => {
                // C# `PotionModel.OnUseWrapper`: `RemoveBeforeUse` frees the
                // slot first (Entropic Brew refills it), then `OnUse`. The
                // Before/AfterPotionUsed listeners (Belt Buckle, Reptile
                // Trinket) act in combat only.
                let kind = self.run_state.remove_potion_from_belt(potion_slot);
                self.use_potion_out_of_combat(kind);
                ActionResult::Advanced
            }
            _ => ActionResult::InvalidForPhase,
        }
    }

    /// A Foul Potion thrown at the Fake Merchant (GH #1607): C#
    /// `FakeMerchant.FoulPotionThrown` →
    /// `EnterCombatWithoutExitingEvent<FakeMerchantEventEncounter>(rewards,
    /// shouldResumeAfterCombat: false)`. The extra rewards are
    /// `FakeMerchantsRug`, then every relic still stocked, in shop order;
    /// what was bought is gone (`IsStocked`). The shop page closes.
    fn throw_foul_potion_at_fake_merchant(&mut self) {
        use crate::runstate::{RelicReward, Reward};
        let Some(inv) = self.shop_inventory.take() else {
            return;
        };
        let mut rewards = vec![Reward::Relic(RelicReward::new(
            crate::relics::RelicId::FakeMerchantsRug,
        ))];
        rewards.extend(
            inv.relics
                .iter()
                .filter(|e| crate::shop::is_shop_entry_available(e.price))
                .filter_map(|e| e.relic_id)
                .map(|id| Reward::Relic(RelicReward::new(id))),
        );
        let req = crate::events::EventCombatRequest::no_resume(
            crate::events::EventEncounter::FakeMerchant,
            crate::events::EventId::FakeMerchant,
            rewards,
        );
        self.run_state.event_combat = Some(req.clone());
        if let Some(build) = self.callbacks.build_event_combat {
            let combat = build(&mut self.run_state, &req);
            let _ = self.enter_built_combat(combat);
            return;
        }
        // No builder wired (raw-core tests): resolve as a won fight.
        self.run_state.event_combat = None;
        self.grant_event_combat_outcome(&req, true);
        let _ = self.run_state.exit_event_room();
        let _ = self.route_after_event_rewards();
    }

    /// The out-of-combat `OnUse` of the five `PotionUsage.AnyTime` potions.
    fn use_potion_out_of_combat(&mut self, kind: crate::potions::PotionKind) {
        use crate::potions::PotionKind;
        let rs = &mut self.run_state;
        match kind {
            // `CreatureCmd.Heal(target, MaxHp * HealPercent / 100m)`;
            // `HealInternal` truncates, as the combat port does.
            PotionKind::BloodPotion => {
                let _ = rs.heal(rs.max_hp.saturating_mul(20) / 100);
            }
            // Out of combat no `AmbergrisPower` (`if IsInProgress`).
            PotionKind::Ambergris => {
                let _ = rs.heal(rs.max_hp.saturating_mul(50) / 100);
            }
            // `CreatureCmd.GainMaxHp(target, 5)`: max HP, then a heal by it.
            PotionKind::FruitJuice => rs.gain_max_hp(5),
            // Thrown at the Fake Merchant: its fight (GH #1607).
            PotionKind::FoulPotion
                if self
                    .shop_inventory
                    .as_ref()
                    .is_some_and(|i| i.fake_merchant) =>
            {
                self.throw_foul_potion_at_fake_merchant();
            }
            // Thrown at the merchant: `PlayerCmd.GainGold(100)`.
            PotionKind::FoulPotion => rs.gain_gold(100),
            // `while (HasOpenPotionSlots) { roll; if (!TryToProcure) break; }`:
            // the roll comes first, so a Sozu veto still spends one roll.
            PotionKind::EntropicBrew => {
                let Some(roll) = self.callbacks.roll_entropic_brew_potion else {
                    return;
                };
                while self.run_state.potions.len() < self.run_state.potion_belt_cap() {
                    let Some(rolled) = roll(&mut self.run_state) else {
                        break;
                    };
                    if !crate::run_effects::dispatch_should_procure_potion(&mut self.run_state)
                        || !self.run_state.add_potion_to_belt(rolled)
                    {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    /// [`Self::get_available_actions`] without the Blitz pick's cancel.
    fn phase_available_actions(&self) -> Vec<RunAction> {
        use crate::runstate::RestSiteOption;
        // A pick-N deck select on a `deck_select_screens` run (GH #1621): one
        // pick per card still offered, then Cook's cancel while nothing is
        // picked (GH #1619).
        if let Some(sel) = self.deferred_deck_select() {
            let picked = self.run_state.deck_select_picked.len();
            let mut actions: Vec<RunAction> = (0..sel.offer_len.saturating_sub(picked))
                .map(|idx| sel.kind.action(idx))
                .collect();
            if self.deck_select_cancelable() {
                actions.push(RunAction::ConfirmDeckSelection);
            }
            return actions;
        }
        // Interactive deck removal preempts the current phase's actions:
        // an on-obtain relic (e.g. Precise Scissors) queues removals that
        // the player resolves before the run continues, regardless of which
        // phase granted the relic. Offer one `RemoveDeckCard` per deck card
        // (removal is mandatory — no skip, matching C#'s forced card_select).
        if self.run_state.pending_deck_removals > 0 {
            // `idx` indexes the C# `FromDeckForRemoval` offer order (removable
            // cards, curses sorted to the front), NOT raw master-deck position —
            // see `RunState::removal_offer_order`. `do_remove_deck_card_at` maps
            // it back. Bead: deck-removal curse-front parity (RP94).
            let n = self.run_state.removal_offer_order().len();
            return (0..n)
                .map(|idx| RunAction::RemoveDeckCard { idx })
                .collect();
        }
        // Interactive deck upgrade (Pomander) preempts the current phase's
        // actions the same way removals do. C# `FromDeckForUpgrade` only lets
        // the player pick NON-upgraded cards and indexes them by their
        // position in that upgradeable subset (the headless `PendingOptions`
        // index), so offer `UpgradeDeckCard{idx}` for `idx` in
        // `0..num_non_upgraded` — NOT raw master-deck indices. Upgrade is
        // mandatory (no skip, matching C#'s forced upgrade card_select).
        // Bead `sts2-rs-1hiht`.
        if self.run_state.pending_deck_upgrades > 0 {
            // C# `FromDeckForUpgrade` lists cards `Where(IsUpgradable)`, NOT
            // merely non-upgraded: non-upgradable Curse/Status (INJURY, GUILTY,
            // …) must be excluded or they occupy indices and shift the
            // lockstep-replayed pick to a different card. Must match the
            // `do_upgrade_deck_card_at` resolution and the pending-choice option
            // builder below so `idx` maps to the same deck card everywhere.
            let upgradeable = self
                .run_state
                .master_deck
                .iter()
                .filter(|c| c.is_upgradable())
                .count();
            return (0..upgradeable)
                .map(|idx| RunAction::UpgradeDeckCard { idx })
                .collect();
        }
        // Interactive deck transform (NewLeaf / Wood Carvings Bird+Torus)
        // preempts the same way. `idx` is the position within the ELIGIBLE
        // subset for the front pending entry — the whole deck for the
        // unfiltered NewLeaf shape (C# `FromDeckForTransformation`'s
        // `Type != Quest && IsTransformable` over-offer, documented at
        // `transform_eligible_deck_indices`) or the Basic-rarity subset for
        // Wood Carvings (C# `FromDeckGeneric(c => c.IsTransformable &&
        // c.Rarity == Basic)`) — matching the C# headless card_select index
        // space. Mandatory, no skip (`CardSelectorPrefs(
        // TransformSelectionPrompt, N)` → min==max==N).
        // Bead 6ynt.4.deck-add / GH #34.
        // Claws' optional "up to 6" select (C# min 0, manual confirm): one
        // TransformDeckCard per candidate not picked yet (none once the cap is
        // reached) plus the confirm, always last. GH #1353.
        if self.run_state.pending_claws_selection.is_some() {
            let mut actions: Vec<RunAction> = (0..self.transform_eligible_deck_indices().len())
                .map(|idx| RunAction::TransformDeckCard { idx })
                .collect();
            actions.push(RunAction::ConfirmDeckSelection);
            return actions;
        }
        if !self.run_state.pending_deck_transforms.is_empty() {
            return (0..self.transform_eligible_deck_indices().len())
                .map(|idx| RunAction::TransformDeckCard { idx })
                .collect();
        }
        // Interactive deck enchant (Wood Carvings Snake → Slither). `idx`
        // indexes the eligible subset (C# `FromDeckForEnchantment` pool =
        // cards `CanEnchant` accepts). Mandatory, no skip.
        if !self.run_state.pending_deck_enchants.is_empty() {
            return (0..self.enchant_eligible_deck_indices().len())
                .map(|idx| RunAction::EnchantDeckCard { idx })
                .collect();
        }
        // Interactive multi-pick card grant (RoomFullOfCheese Gorge). `idx`
        // indexes the front grant's current generated options; one action per
        // option (C# `FromSimpleGridForRewards` grid). Once no more picks are
        // required (`min_pick == 0`, e.g. SeaGlass's 0..=15 grid), one extra
        // `idx == options.len()` action confirms and closes the grid.
        // Bead `sts2-rs-gorge-select`.
        if let Some(grant) = self.run_state.pending_card_grants.first() {
            let confirm = usize::from(grant.min_pick == 0);
            return (0..grant.options.len() + confirm)
                .map(|idx| RunAction::GrantDeckCard { idx })
                .collect();
        }
        // Interactive full-belt potion swap (GH #252): a potion reward
        // that found no free slot preempts the same way. Decline is
        // listed FIRST so a policy that blindly takes the first option
        // preserves the historical drop-the-reward behaviour instead of
        // always discarding belt slot 0; skippable, matching the C#
        // reward screen (the reward can simply be left unclaimed).
        if !self.run_state.pending_potion_swaps.is_empty() {
            return std::iter::once(RunAction::PotionSwap { discard_slot: None })
                .chain(
                    (0..self.run_state.potions.len()).map(|slot| RunAction::PotionSwap {
                        discard_slot: Some(slot),
                    }),
                )
                .collect();
        }
        match self.phase {
            Phase::RunOver => Vec::new(),
            Phase::MapChoice => self
                .next_map_children_cols()
                .into_iter()
                .map(|col| RunAction::Move { col })
                .collect(),
            Phase::Combat => {
                let Some(combat) = self.combat.as_ref() else {
                    return Vec::new();
                };
                if combat.is_over {
                    return Vec::new();
                }
                // Bead `sts2-rs-rbb10`: delegate Combat enumeration to
                // the canonical combat-side [`crate::legal_actions`]
                // and translate each [`crate::Action`] to a
                // [`RunAction`]. This fixes the infinite-loop bug from
                // the rkz98 partial-fix: the prior hand-rolled
                // enumeration always emitted `target: None`, which
                // makes Enemy-targeted cards (Strike, Bash) no-op at
                // [`crate::combat_loop::play_card`]'s target-validation
                // gate — every PlayCard step left combat unchanged so
                // the driver looped forever without dealing damage.
                //
                // `crate::legal_actions` already fans out target=Some(i)
                // for each alive enemy on Enemy cards, respects energy
                // affordability via `effective_card_cost`, and emits
                // EndTurn as the trivial fallback.
                //
                // Bead `sts2-rs-6dtxp`: when combat has an open
                // `pending_choice`, `legal_actions` returns ONLY
                // `ResolveChoice` variants (no PlayCard / EndTurn). The
                // prior code dropped every `ResolveChoice` and then the
                // "empty → push EndTurn" fallback injected a bogus
                // EndTurn. Taking that EndTurn abandoned the unresolved
                // choice; the still-set `pending_choice` then poisoned
                // the next `start_player_turn` into resting at
                // `PlayerTurnStart` (deferred turn-setup), and the
                // following EndTurn tripped the `PlayerPlayPhase`
                // `debug_assert` in `end_player_turn_phase_one`. The run
                // loop must instead resolve the choice — surface each
                // legal selection as a `CombatResolveChoice` and never
                // fall through to the EndTurn fallback while a choice is
                // open.
                let has_pending_choice = combat.pending_choice.is_some();
                let mut v: Vec<RunAction> = Vec::new();
                for action in crate::legal_actions(combat) {
                    match action {
                        crate::Action::PlayCard { hand_index, target } => {
                            v.push(RunAction::PlayCard {
                                hand_idx: usize::from(hand_index),
                                target: target.map(u32::from),
                            });
                        }
                        crate::Action::EndTurn => v.push(RunAction::EndTurn),
                        crate::Action::ResolveChoice { selection } => {
                            // Bead `sts2-rs-sopgf`: `legal_actions` now fans a
                            // `max_select > 1` choice out SEQUENTIALLY — one
                            // incremental single-pick `[i]` per still-unpicked
                            // option plus a FINALIZE `[]` — so it emits only
                            // length-0 / length-1 selections (each maps to a
                            // `CombatResolveChoice`, which accumulates in
                            // `pc.picked` and re-opens until FINALIZE). The
                            // length >= 2 arm is kept as a defensive fallback
                            // for any external full-set selection and routes to
                            // the atomic take-first path.
                            match selection.as_slice() {
                                [] => v.push(RunAction::CombatResolveChoice { option: None }),
                                [i] => v.push(RunAction::CombatResolveChoice {
                                    option: Some(usize::from(*i)),
                                }),
                                #[allow(clippy::cast_possible_truncation)]
                                sel => v.push(RunAction::CombatResolveChoiceTakeFirst {
                                    count: sel.len() as u8,
                                }),
                            }
                        }
                        crate::Action::DrinkPotion {
                            potion_slot,
                            target,
                        } => {
                            v.push(RunAction::DrinkPotion {
                                potion_slot: usize::from(potion_slot),
                                target: target.map(u32::from),
                            });
                        }
                        // GH #303: the legacy alias maps onto the same
                        // RunAction as the canonical variant. Dropping it
                        // here was survivable only because
                        // `legal_actions` never emits it (asserted by
                        // `legal_actions_emits_drink_potion_per_slot`) —
                        // but this loop is fed a caller-supplied action
                        // list, so "unreachable today" is not a
                        // guarantee, and a dropped potion action silently
                        // shortens the run-level menu.
                        crate::Action::UsePotion { slot, target } => {
                            v.push(RunAction::DrinkPotion {
                                potion_slot: usize::from(slot),
                                target: target.map(u32::from),
                            });
                        }
                        // Channel / Evoke have no RunAction equivalent
                        // yet — file a follow-up bead when orb actions
                        // surface as a run-loop need.
                        _ => {}
                    }
                }
                if v.is_empty() && !has_pending_choice {
                    // legal_actions emits at least EndTurn unless the
                    // combat is over (guarded above) — defensive
                    // fallback so the driver never gets a stuck empty
                    // action list. Suppressed when a choice is open: a
                    // bogus EndTurn there abandons the choice and
                    // (eventually) trips the PlayerTurnStart assert.
                    v.push(RunAction::EndTurn);
                }
                v
            }
            Phase::CardReward => {
                // CardReward sub-states fan out from `advance_after_card_reward`:
                // (a) `card_reward_options` non-empty → PickCardReward{Some(i)}
                //     for each option + PickCardReward{None} for skip;
                // (b) `card_reward_options` empty + `relic_rewards` non-empty →
                //     PickRelicReward / SkipRelic for the head of the queue;
                // (c) both empty → unreachable (handler would have phase-
                //     advanced to MapChoice; emit empty so a stuck loop is
                //     visible to the caller rather than papered over).
                // An egg queued beside an open card reward is offered FIRST
                // (GH #1094); see [`Self::egg_relic_reward_first`].
                if self.egg_relic_reward_first() {
                    return vec![RunAction::PickRelicReward, RunAction::SkipRelic];
                }
                if let Some(bundles) = &self.card_reward_bundles {
                    // Scroll Boxes: pick exactly one pack, no skip, no
                    // Pael's Wing sacrifice (C# `FromChooseABundleScreen`
                    // offers no skip — the relic forces a pack choice).
                    (0..bundles.len())
                        .map(|i| RunAction::PickCardReward { idx: Some(i) })
                        .collect()
                } else if !self.card_reward_options.is_empty() {
                    let mut v: Vec<RunAction> = (0..self.card_reward_options.len())
                        .map(|i| RunAction::PickCardReward { idx: Some(i) })
                        .collect();
                    // A forced pick (Brain Leech's grid) offers neither a skip
                    // nor Pael's Wing's sacrifice (that is a card reward's).
                    if !self.card_offer_can_skip {
                        return v;
                    }
                    v.push(RunAction::PickCardReward { idx: None });
                    // PAELS_WING surface: only offered when the player
                    // owns the relic AND a card-reward is currently up.
                    // Mirrors Python `_actions` arm at
                    // `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:945-946`.
                    if self.run_state.owns_active_relic(crate::RelicId::PaelsWing) {
                        v.push(RunAction::SacrificeCardReward);
                    }
                    v
                } else if !self.run_state.relic_rewards.is_empty() {
                    vec![RunAction::PickRelicReward, RunAction::SkipRelic]
                } else {
                    Vec::new()
                }
            }
            Phase::BossRelic => (0..self.boss_relic_options.len())
                .map(|idx| RunAction::PickBossRelic { idx })
                .collect(),
            // The C# host's order (`RefereeView` "rewards"): every take, every
            // skip, then proceed.
            Phase::Rewards => {
                let entries = self.reward_screen.as_deref().unwrap_or_default();
                let takes = entries
                    .iter()
                    .map(|e| RunAction::TakeReward { idx: e.index });
                if self.reward_screen_must_take {
                    return takes.collect();
                }
                takes
                    .chain(
                        entries
                            .iter()
                            .map(|e| RunAction::SkipReward { idx: e.index }),
                    )
                    .chain(std::iter::once(RunAction::ProceedRewards))
                    .collect()
            }
            Phase::Shop => {
                // Bead sts2-rs-if6ry (W3): when an inventory is wired,
                // emit one action per affordable, in-stock item plus
                // LeaveShop. Sold-out slots (price ==
                // SHOP_ENTRY_SOLD_OUT_PRICE) and slots with empty
                // payloads are filtered out. With no inventory wired
                // we keep the legacy skip-only behavior.
                if let Some(blitz) = self.blitz_shop.as_ref() {
                    // The Blitz merchant: its available wares while picks
                    // remain, then leave (always allowed).
                    let mut actions: Vec<RunAction> = (0..blitz.entries.len())
                        .filter(|&idx| blitz.can_take(idx))
                        .map(|idx| RunAction::BlitzChoice { idx })
                        .collect();
                    actions.push(RunAction::LeaveShop);
                    return actions;
                }
                let Some(inv) = self.shop_inventory.as_ref() else {
                    return vec![RunAction::LeaveShop];
                };
                let gold = self.run_state.gold;
                // `MerchantEntry.Cost` folds `Hook.ModifyMerchantPrice` over
                // the rolled price and `EnoughGold => Cost <= Gold`
                // (MerchantEntry.cs:19-32, both builds); `shop::buy_*` and
                // `purchase_card_removal` already charge that discounted
                // price, so affordability must compare it too.
                let relics_now = self.run_state.active_relics();
                let cost_of = |price: i32| inv.cost(&relics_now, price);
                let mut actions: Vec<RunAction> = Vec::new();
                let card_total = inv.cards.len() + inv.colorless_cards.len();
                for idx in 0..card_total {
                    let entry = if idx < inv.cards.len() {
                        &inv.cards[idx]
                    } else {
                        &inv.colorless_cards[idx - inv.cards.len()]
                    };
                    if crate::shop::is_shop_entry_available(entry.price)
                        && cost_of(entry.price) <= gold
                        && entry.card.is_some()
                    {
                        actions.push(RunAction::ShopBuyCard { idx });
                    }
                }
                for (idx, entry) in inv.relics.iter().enumerate() {
                    if crate::shop::is_shop_entry_available(entry.price)
                        && cost_of(entry.price) <= gold
                        && entry.relic_id.is_some()
                    {
                        actions.push(RunAction::ShopBuyRelic { idx });
                    }
                }
                // GH #270: drop the whole potion row when the purchase
                // is guaranteed to refuse — `buy_potion` returns
                // `PotionBeltFull` on a full belt AND on the
                // `should_procure_potion` veto (Sozu), and
                // `do_shop_buy_potion` maps that to `Advanced` with
                // zero state change (mirroring the C# merchant
                // accepting the click and doing nothing). Surfacing it
                // livelocks deterministic greedy policies: identical
                // observation → identical argmax, forever, until the
                // stall watchdog kills the run as a loss. C# greys the
                // entry visually; this filter is the AI-side grey.
                let potion_cap = self.run_state.potion_belt_cap();
                let potion_row_locked = self.run_state.potions.len() >= potion_cap
                    || crate::run_effects::would_veto_procure_potion(&self.run_state);
                if !potion_row_locked {
                    for (idx, entry) in inv.potions.iter().enumerate() {
                        if crate::shop::is_shop_entry_available(entry.price)
                            && cost_of(entry.price) <= gold
                            && entry.potion_kind.is_some()
                        {
                            actions.push(RunAction::ShopBuyPotion { idx });
                        }
                    }
                }
                if !inv.removal_used && gold >= cost_of(inv.removal_cost) {
                    // v0.107.1 shop removal is `CardSelectCmd.FromDeckForRemoval`
                    // with NO extra filter (`OneOffSynchronizer.DoMerchantCard
                    // Removal` → `CardModel.IsRemovable`: `Type != Quest &&
                    // !Eternal`) — basic Strikes / Defends ARE removable at the
                    // shop; only Eternal cards are excluded. The old per-id
                    // basic-card filter (bead `sts2-rs-hrz2m`, a Python-pin
                    // rule) hid the standard Strike-thinning line from the
                    // search and desynced the shadow's removal select vs the
                    // DLL (census seeds 1042/1045/1047/1055). Enumerate in the
                    // C# offer order (curse-front) so pick indices line up.
                    for deck_idx in self.run_state.removal_offer_order() {
                        actions.push(RunAction::ShopRemoveCard { deck_idx });
                    }
                }
                actions.push(RunAction::LeaveShop);
                actions
            }
            Phase::RestSite => {
                // Smith sub-state: a Smith pick with >1 upgradable cards
                // opens a CardSelect `pending_choice` (see
                // `RunState::do_rest_site_action` → SmithAwaitingChoice).
                // The phase stays at RestSite until the agent picks
                // which card to upgrade; surface those picks as
                // `SmithCard{idx}` so the action dispatch can resolve
                // the pending choice and apply the upgrade.
                //
                // Port pin: mirrors Python
                // `sts2-rl-agent@01c094d:sts2_env/run/rest_site.py:96-105`
                // (`SmithRestSiteOption.execute` → `request_deck_choice`
                // over the `candidates = [c for c in deck if not
                // c.upgraded]` set) and C# `v0.103.2 MegaCrit.Sts2.Core
                // .Entities.RestSite/SmithRestSiteOption.cs:60-65`
                // (`CardSelectorPrefs(UpgradeSelectionPrompt, SmithCount=1)`
                // → `CardSelectCmd.FromDeckForUpgrade`).
                //
                // Bead `sts2-rs-5abnx` (W5b); pin headers added by
                // `sts2-rs-z4qwd`.
                if let Some(pc) = self.run_state.pending_choice.as_ref() {
                    if pc.kind == crate::ChoiceKind::CardSelect {
                        let mut actions: Vec<RunAction> = (0..pc.options.len())
                            .map(|idx| RunAction::SmithCard { idx })
                            .collect();
                        // GH #1619: the game's Smith select is cancelable.
                        if self.deck_select_cancelable() {
                            actions.push(RunAction::ConfirmDeckSelection);
                        }
                        return actions;
                    }
                }
                // Enumerate one `RestOption{idx}` per option the rest site
                // actually offers. `rest_site_options` builds `[Rest, Smith]`,
                // appends `Hatch` when the deck holds a `ByrdonisEgg`, then
                // folds the `modify_rest_site_options` channel (Shovel →
                // Dig, MeatCleaver → Cook) — so the offered set is dynamic. The
                // accessor is `&self` (its listeners only read RunState), so
                // this `&self` enumeration shares the exact index space
                // `do_rest_site_at` resolves against. Bead `sts2-rs-RP24`
                // (was hard-coded `[0, 1]`, which made Hatch/Dig/Cook
                // unselectable — an `act_reject` whenever C# offered one).
                //
                // A DISABLED option (Smith with nothing upgradable, Cook with
                // <2 removable cards) keeps its slot in the index space but is
                // not an action: C# `NRestSiteButton.Create` marks it
                // `_isUnclickable = !option.IsEnabled` (`NRestSiteButton.cs:229`
                // v0.107.1) and `OnRelease` drops the click. Offering it was a
                // free "skip the rest site" move the game does not have.
                //
                // After a MiniatureTent-kept pick, `rest_site_options` omits
                // the taken options and the player may also leave (C#
                // `AfterSelectingOptionAsync` → `ShowProceedButton`,
                // `NRestSiteRoom.cs:591`) — the only exit when what remains is
                // all disabled.
                let _ = RestSiteOption::Rest;
                let mut actions: Vec<RunAction> = self
                    .run_state
                    .rest_site_options()
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| o.enabled())
                    .map(|(idx, _)| RunAction::RestOption { idx })
                    .collect();
                if self.rest_site_can_leave(actions.is_empty()) {
                    actions.push(RunAction::LeaveShop);
                }
                debug_assert!(!actions.is_empty(), "rest site with no legal action");
                actions
            }
            // The Fake Merchant bound but its shop not yet opened (a host
            // bound through the content callback): the shop's actions, which
            // `take_action` opens it for (GH #1607).
            Phase::Event if self.staged_fake_merchant().is_some() => {
                let inv = self.staged_fake_merchant().expect("checked");
                let gold = self.run_state.gold;
                let mut actions: Vec<RunAction> = inv
                    .relics
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        crate::shop::is_shop_entry_available(e.price)
                            && e.price <= gold
                            && e.relic_id.is_some()
                    })
                    .map(|(idx, _)| RunAction::ShopBuyRelic { idx })
                    .collect();
                actions.push(RunAction::LeaveShop);
                actions
            }
            Phase::Event => {
                // Bead sts2-rs-nzdz1: enumerate one EventChoice per
                // option offered by the active event. When no
                // event_option_count callback is wired OR the active
                // event has not yet been picked (current_event ==
                // None — engine will lazily pick inside the
                // resolve_event_at callback), fall back to a single
                // idx=0 entry so the existing first-option-only
                // acceptance driver still has something to take.
                let n = self
                    .callbacks
                    .event_option_count
                    .map(|f| f(&self.run_state))
                    .filter(|&n| n > 0)
                    .unwrap_or(1);
                // GH #885: a disabled option is not an action. If every
                // option is disabled, offer them all rather than stall.
                let enabled: Vec<usize> = match self.callbacks.event_option_enabled {
                    Some(f) => (0..n).filter(|&idx| f(&self.run_state, idx)).collect(),
                    None => (0..n).collect(),
                };
                let idxs = if enabled.is_empty() {
                    (0..n).collect()
                } else {
                    enabled
                };
                idxs.into_iter()
                    .map(|idx| RunAction::EventChoice { idx })
                    .collect()
            }
            Phase::Treasure => match self.blitz_chest.as_ref() {
                // A Blitz chest: take either relic still in it, or skip.
                Some(chest) => chest
                    .relics
                    .iter()
                    .map(|&(idx, _)| RunAction::TakeChestRelic { idx })
                    .chain(std::iter::once(RunAction::SkipRelic))
                    .collect(),
                None => vec![RunAction::CollectTreasure],
            },
        }
    }

    /// Apply `action`. Dispatches to the per-phase handler. Returns
    /// [`ActionResult::RunOver`] when the run has finished,
    /// [`ActionResult::InvalidForPhase`] when the action variant is
    /// not legal in the current phase, [`ActionResult::NotImplemented`]
    /// when a required callback (see [`ContentCallbacks`]) is not
    /// wired, and [`ActionResult::Advanced`] on success. Bead
    /// `sts2-rs-7kl4f`.
    pub fn take_action(&mut self, action: RunAction) -> ActionResult {
        let result = self.take_action_inner(action);
        self.resume_lords_parasol_if_settled();
        while self.take_forced_deck_picks() {
            self.resume_lords_parasol_if_settled();
        }
        result
    }

    /// Resolve the queued interactive deck picks the game takes without a
    /// screen: C# `FromDeckForUpgrade`, `FromDeckForTransformation` and
    /// `FromDeckGeneric` (behind `FromDeckForRemoval`) return the whole
    /// eligible list when `list.Count <= prefs.MinSelect &&
    /// !prefs.RequireManualConfirmation`, and `FromDeckForEnchantment` when
    /// `cards.Count <= prefs.MinSelect` (v0.111.0 `CardSelectCmd.cs:546`,
    /// `:598`, `:776`, `:691`; v0.113.1 `:375`, `:429`, `:611`, `:524`).
    /// The engine queues an N-card select as N single picks, so the test is
    /// eligible cards `<=` the queued picks of the front batch; the picks
    /// then run in offer order through the same resolvers the actions use
    /// (`idx` 0 each time), which is the order C#'s returned list is walked
    /// in. A transform or enchant batch with fewer eligible cards than picks
    /// drops its remaining picks, as C# acts on the shorter list only.
    /// Returns whether anything was taken (GH #1624).
    fn take_forced_deck_picks(&mut self) -> bool {
        let mut took = false;
        loop {
            if !self.deck_pick_pending() {
                self.run_state.deck_pick_manual_confirm = false;
                break;
            }
            if self.phase == Phase::RunOver
                || self.run_state.deck_pick_manual_confirm
                || self.run_state.pending_claws_selection.is_some()
                || !self.run_state.deck_select_picked.is_empty()
                || self.run_state.cook_select_open
            {
                break;
            }
            let rs = &self.run_state;
            if rs.pending_deck_removals > 0 {
                let eligible = rs.removal_offer_order().len();
                if eligible == 0 || eligible > rs.pending_deck_removals as usize {
                    break;
                }
                for _ in 0..eligible {
                    let _ = self.do_remove_deck_card_at(0);
                }
            } else if rs.pending_deck_upgrades > 0 {
                let eligible = rs.master_deck.iter().filter(|c| c.is_upgradable()).count();
                if eligible == 0 || eligible > rs.pending_deck_upgrades as usize {
                    break;
                }
                for _ in 0..eligible {
                    let _ = self.do_upgrade_deck_card_at(0);
                }
            } else if let Some(front) = rs.pending_deck_transforms.first().cloned() {
                let batch = rs
                    .pending_deck_transforms
                    .iter()
                    .take_while(|t| **t == front)
                    .count();
                let eligible = self.transform_eligible_deck_indices().len();
                if eligible == 0 || eligible > batch {
                    break;
                }
                for _ in 0..eligible {
                    let _ = self.do_transform_deck_card_at(0);
                }
                // The replacements are eligible again; C# transformed the
                // listed cards only, so the batch's other picks never happen.
                let rest = (batch - eligible).min(
                    self.run_state
                        .pending_deck_transforms
                        .iter()
                        .take_while(|t| **t == front)
                        .count(),
                );
                if rest > 0 {
                    self.run_state.pending_deck_transforms.drain(..rest);
                    let hp_loss = front.post_hp_loss * i32::try_from(rest).unwrap_or(0);
                    if hp_loss > 0 {
                        let _ = self.run_state.lose_hp(hp_loss);
                        if self.run_state.current_hp <= 0 {
                            self.run_state.is_over = true;
                            self.run_state.player_won = false;
                            self.phase = Phase::RunOver;
                        }
                    }
                    self.settle_after_deck_pick();
                }
            } else if let Some(front) = rs.pending_deck_enchants.first().cloned() {
                // An "up to N" screen (min 0) only skips when nothing is
                // eligible, which no pick is queued for.
                if front.optional {
                    break;
                }
                let batch = rs
                    .pending_deck_enchants
                    .iter()
                    .take_while(|e| **e == front)
                    .count();
                let eligible = self.enchant_eligible_deck_indices().len();
                if eligible == 0 || eligible > batch {
                    break;
                }
                for _ in 0..eligible {
                    let _ = self.do_enchant_deck_card_at(0);
                }
                let rest = (batch - eligible).min(
                    self.run_state
                        .pending_deck_enchants
                        .iter()
                        .take_while(|e| **e == front)
                        .count(),
                );
                if rest > 0 {
                    self.run_state.pending_deck_enchants.drain(..rest);
                    self.settle_after_deck_pick();
                }
            } else {
                break;
            }
            took = true;
        }
        took
    }

    fn take_action_inner(&mut self, action: RunAction) -> ActionResult {
        if self.phase == Phase::RunOver {
            return ActionResult::RunOver;
        }
        // A Fake Merchant bound through the content callback directly is
        // still on its event page; its actions are the shop's (GH #1607).
        self.open_fake_merchant_if_bound();
        // A pick-N deck select on a `deck_select_screens` run (GH #1621):
        // the pick is recorded, and the last one applies them all.
        if let Some(sel) = self.deferred_deck_select() {
            if let Some(idx) = sel.kind.idx_of(action) {
                return self.do_deferred_deck_pick(sel, idx);
            }
        }
        // Phase-agnostic: a pending interactive deck removal is resolved
        // before any phase action (it preempts the action surface in
        // `get_available_actions`).
        if let RunAction::RemoveDeckCard { idx } = action {
            return self.do_remove_deck_card_at(idx);
        }
        // Phase-agnostic, same as removal: drain a pending interactive deck
        // upgrade before any phase action. Bead `sts2-rs-1hiht`.
        if let RunAction::UpgradeDeckCard { idx } = action {
            return self.do_upgrade_deck_card_at(idx);
        }
        // Phase-agnostic: drain a pending interactive deck transform
        // (NewLeaf / Wood Carvings). Bead 6ynt.4.deck-add / GH #34.
        if let RunAction::TransformDeckCard { idx } = action {
            return self.do_transform_deck_card_at(idx);
        }
        if let RunAction::ConfirmDeckSelection = action {
            // GH #1619: cancel Smith's or Cook's select.
            if self.deck_select_cancelable() {
                return self.cancel_deck_select();
            }
            if self.blitz_pick.is_some() && self.deck_pick_pending() {
                return self.cancel_blitz_pick();
            }
            return self.do_confirm_deck_selection();
        }
        // Phase-agnostic: drain a pending interactive deck enchant
        // (Wood Carvings Snake).
        if let RunAction::EnchantDeckCard { idx } = action {
            return self.do_enchant_deck_card_at(idx);
        }
        // Phase-agnostic: drain a pending interactive multi-pick card grant
        // (RoomFullOfCheese Gorge). Bead `sts2-rs-gorge-select`.
        if let RunAction::GrantDeckCard { idx } = action {
            return self.do_grant_deck_card_at(idx);
        }
        // Phase-agnostic: resolve a pending full-belt potion-reward swap
        // (GH #252).
        if let RunAction::PotionSwap { discard_slot } = action {
            return self.do_potion_swap(discard_slot);
        }
        // The potion popup (GH #1606), in and out of combat.
        if matches!(
            action,
            RunAction::UsePotionOutOfCombat { .. } | RunAction::DiscardPotion { .. }
        ) {
            return self.do_potion_belt_action(action);
        }
        match (self.phase, action) {
            (Phase::MapChoice, RunAction::Move { col }) => self.do_map_move(col),
            (Phase::Combat, RunAction::PlayCard { hand_idx, target }) => {
                self.do_combat_play_card(hand_idx, target)
            }
            (Phase::Combat, RunAction::EndTurn) => self.do_combat_end_turn(),
            (Phase::Combat, RunAction::CombatResolveChoice { option }) => {
                self.do_combat_resolve_choice(option)
            }
            (Phase::Combat, RunAction::CombatResolveChoiceTakeFirst { count }) => {
                // ATOMIC: take-first forces the full `0..count` prefix in one
                // shot, so it bypasses sequential accumulation (bead
                // `sts2-rs-sopgf`).
                self.do_combat_resolve_choice_selection((0..count).collect(), /*atomic=*/ true)
            }
            (
                Phase::Combat,
                RunAction::DrinkPotion {
                    potion_slot,
                    target,
                },
            ) => self.do_combat_drink_potion(potion_slot, target),
            (Phase::CardReward, RunAction::PickCardReward { idx }) => self.do_card_reward_pick(idx),
            (Phase::CardReward, RunAction::PickRelicReward) => self.do_relic_reward_pick(),
            (Phase::CardReward, RunAction::SkipRelic) => self.do_relic_reward_skip(),
            (Phase::CardReward, RunAction::SacrificeCardReward) => self.do_card_reward_sacrifice(),
            (Phase::BossRelic, RunAction::PickBossRelic { idx }) => self.do_boss_relic_pick(idx),
            (
                Phase::Rewards,
                RunAction::TakeReward { .. }
                | RunAction::SkipReward { .. }
                | RunAction::ProceedRewards,
            ) => self.do_reward_screen_action(action),
            (Phase::Shop, RunAction::LeaveShop) => {
                // The Fake Merchant's Proceed (`NFakeMerchant.HideScreen`)
                // finishes its event: leave the event room too.
                if self
                    .shop_inventory
                    .as_ref()
                    .is_some_and(|i| i.fake_merchant)
                {
                    let _ = self.run_state.exit_event_room();
                }
                self.shop_inventory = None;
                self.blitz_shop = None;
                self.phase = Phase::MapChoice;
                ActionResult::Advanced
            }
            (Phase::Shop, RunAction::BlitzChoice { idx }) => self.do_blitz_choice(idx),
            (Phase::Treasure, RunAction::TakeChestRelic { idx }) => self.do_take_chest_relic(idx),
            (Phase::Treasure, RunAction::SkipRelic) if self.blitz_chest.is_some() => {
                // The chest's one SKIP (`NTreasureRoom.cs:256`
                // `SkipRelicLocally` -> `OnPicked(null)`): in single player
                // the picking ends with nothing awarded and no shuffle
                // (`TreasureRoomRelicSynchronizer.cs:222-226`).
                self.blitz_chest = None;
                self.phase = Phase::MapChoice;
                ActionResult::Advanced
            }
            (Phase::Shop, RunAction::ShopBuyCard { idx }) => self.do_shop_buy_card(idx),
            (Phase::Shop, RunAction::ShopBuyRelic { idx }) => self.do_shop_buy_relic(idx),
            (Phase::Shop, RunAction::ShopBuyPotion { idx }) => self.do_shop_buy_potion(idx),
            (Phase::Shop, RunAction::ShopRemoveCard { deck_idx }) => {
                self.do_shop_remove_card(deck_idx)
            }
            (Phase::RestSite, RunAction::RestOption { idx }) => self.do_rest_site_at(idx),
            (Phase::RestSite, RunAction::SmithCard { idx }) => self.do_smith_card_at(idx),
            // MiniatureTent: leave with options still open (C#
            // `RestSiteSynchronizer.BeforeLocalRestSiteExited`). Only offered
            // once an option was taken; reuses the shop's leave-room action.
            (Phase::RestSite, RunAction::LeaveShop)
                if self.rest_site_can_leave(!self.rest_site_has_enabled_option()) =>
            {
                self.run_state.rest_site_taken.clear();
                self.phase = Phase::MapChoice;
                ActionResult::Advanced
            }
            (Phase::Event, RunAction::EventChoice { idx }) => self.do_event_choice(idx),
            (Phase::Treasure, RunAction::CollectTreasure) => {
                // Open the chest. `enter_treasure` queued the relic via
                // `offer_relic_rewards`; surface it on the standard relic-reward
                // screen (Phase::CardReward fans out PickRelicReward/SkipRelic)
                // so the player sees which relic they got, then takes it. An
                // empty chest (pools exhausted) skips straight to the map.
                // Previously this silently auto-granted and jumped to the map,
                // so the player got no on-screen feedback.
                if self.run_state.relic_rewards.is_empty() {
                    self.phase = Phase::MapChoice;
                } else {
                    self.phase = Phase::CardReward;
                }
                ActionResult::Advanced
            }
            _ => ActionResult::InvalidForPhase,
        }
    }

    // ── Dispatch helpers ─────────────────────────────────────────────

    /// Available column values for the next map step. Mirrors Python's
    /// `_actions_map_choice` shape (current row's children).
    fn next_map_children_cols(&self) -> Vec<i32> {
        let Some(act_map) = self.run_state.current_act_map.as_ref() else {
            return Vec::new();
        };
        let cur = self.run_state.current_room.and_then(|r| r.map_coord);
        let children: Vec<&crate::map::MapPoint> = match cur {
            Some(coord) => act_map.children_of(coord),
            None => {
                // Row 0 — the start row. The legal first moves are the
                // start node's children, NOT every point at row 1.
                // `prune_and_repair` removes duplicate path segments from
                // `grid` but leaves the pruned ghost nodes in `points`
                // (see `full_map_view`'s grid-live filter / bead
                // `sts2-rs-l8hcp`). Reading `points.filter(row == 1)`
                // here surfaced those ghosts as moves; a ghost has no
                // children, so the move fell through to the boss below —
                // collapsing every run to "row-1 combat → act boss".
                // Use the start node's children instead, exactly as the
                // `Some` branch uses `children_of`.
                match act_map.start {
                    Some(s) => act_map.children_of(act_map.point(s).coord),
                    None => Vec::new(),
                }
            }
        };
        // Drop any pruned ghost children (present in `points` but removed
        // from `grid`), mirroring `full_map_view` so the move space and
        // the rendered map agree.
        // WingedBoots: while ignore-paths uses remain, the next move may
        // be ANY grid-live node in the next row, not just connected
        // children (the children are always a subset). Mirrors the C#
        // `RunSimulator.MapSelectState` `GetPointsInRow(nextRow)`
        // override. Only applies mid-map (current coord known) — the
        // start-row surface and the final-row→boss fall-through stay
        // unchanged, matching C# (the override lives inside the
        // `currentPoint != null` branch, gated on uses remaining).
        if let Some(coord) = cur {
            if self.run_state.winged_boots_uses_remaining() {
                let row_cols: Vec<i32> = act_map
                    .points_in_row(coord.row + 1)
                    .iter()
                    .map(|p| p.col())
                    .collect();
                // `points_in_row` is already grid-live + col-sorted.
                if !row_cols.is_empty() {
                    return row_cols;
                }
            }
        }
        let mut cols: Vec<i32> = children
            .iter()
            .filter(|p| act_map.grid.contains_key(&p.coord))
            .map(|p| p.col())
            .collect();
        if !cols.is_empty() {
            cols.sort_unstable();
            return cols;
        }
        // No children — final row. Fall through to boss node.
        if let Some(boss_idx) = act_map.boss {
            return vec![act_map.point(boss_idx).col()];
        }
        Vec::new()
    }

    fn do_map_move(&mut self, col: i32) -> ActionResult {
        // `off_path` rides out of the resolver block alongside the target
        // so the `WingedBoots` charge can be spent after the immutable
        // `act_map` borrow ends (the decrement needs `&mut self`).
        let (target_point, off_path): (Option<crate::map::MapPoint>, bool) = {
            let Some(act_map) = self.run_state.current_act_map.as_ref() else {
                return ActionResult::NotImplemented;
            };
            let cur = self.run_state.current_room.and_then(|r| r.map_coord);
            // Resolve the act boss node iff its col matches `col`. Shared
            // by both branches below.
            let boss_if_col = || {
                act_map
                    .boss
                    .map(|idx| act_map.point(idx).clone())
                    .filter(|p| p.col() == col)
            };
            // Grid-live children of `coord` (drops pruned ghosts that
            // linger in `points` but were removed from `grid`), matching
            // `next_map_children_cols` so every offered Move resolves.
            let live_children = |coord: crate::map::MapCoord| -> Vec<crate::map::MapPoint> {
                act_map
                    .children_of(coord)
                    .into_iter()
                    .filter(|p| act_map.grid.contains_key(&p.coord))
                    .cloned()
                    .collect()
            };
            match cur {
                Some(coord) => {
                    let children = live_children(coord);
                    if let Some(p) = children.iter().find(|p| p.col() == col) {
                        // On-path move to a connected child — no charge.
                        (Some(p.clone()), false)
                    } else {
                        // Not a connected child. `WingedBoots` (if uses
                        // remain) lets the player ignore paths and travel
                        // to any grid-live next-row node, spending one
                        // ignore-paths use. Mirrors C# `DoMapSelect`'s
                        // `IsOffPathChoice` + `_wingedBootsOffPathUsed++`.
                        let off_target = if self.run_state.winged_boots_uses_remaining() {
                            act_map
                                .points_in_row(coord.row + 1)
                                .into_iter()
                                .find(|p| p.col() == col)
                                .cloned()
                        } else {
                            None
                        };
                        if let Some(off) = off_target {
                            (Some(off), true)
                        } else if children.is_empty() {
                            // Final row before the act boss: the only
                            // forward move is the boss.
                            // `next_map_children_cols` surfaces the boss
                            // col here, so `do_map_move` must accept it
                            // too — otherwise `get_available_actions`
                            // offers a `Move` this resolver rejects,
                            // stalling the run loop. Bead `sts2-rs-wt4w1`
                            // (surfaced when on-obtain dispatch shifted a
                            // trajectory onto a final-row node).
                            (boss_if_col(), false)
                        } else {
                            (None, false)
                        }
                    }
                }
                // Start row: the start node's grid-live children, NOT
                // `points.filter(row == 1)` (which leaks pruned ghosts —
                // see `next_map_children_cols`). Falls through to the
                // boss col for the degenerate single-row map. WingedBoots
                // does not override the start row (matches C#, whose
                // override lives only in the `currentPoint != null` path).
                None => (
                    act_map
                        .start
                        .map(|s| act_map.point(s).coord)
                        .and_then(|sc| live_children(sc).into_iter().find(|p| p.col() == col))
                        .or_else(boss_if_col),
                    false,
                ),
            }
        };
        let Some(point) = target_point else {
            return ActionResult::InvalidForPhase;
        };
        if off_path {
            self.run_state.winged_boots_record_off_path();
        }
        let coord = point.coord;
        let point_type = point.point_type;
        // Resolve Unknown → concrete (consuming the same RNG as
        // `enter_room_for_point`), then enter the *coord-bearing* room
        // through `enter_room` so the map-traversal trackers
        // (`visited_map_coords`, `act_floor`, `total_floor`,
        // `map_point_history`) bump and `after_room_entered` fires once
        // with the player's actual position. Previously this entered a
        // coord-less `Room::new` (no floor bump) and then overwrote
        // `current_room` by direct assignment, which also skipped
        // `add_visited_coord` — so every run reported `total_floor == 0`
        // and an empty visit history. Setting a coord-bearing room is
        // still required so subsequent `next_map_children_cols` /
        // `do_map_move` calls see the real map position (bead
        // `sts2-rs-rbb10`).
        let resolved = if point_type == crate::map::MapPointType::Unknown {
            let blacklist = self.build_unknown_room_blacklist(coord);
            self.run_state.resolve_unknown_room(blacklist)
        } else {
            point_type.to_room_type()
        };
        // v0.111.0 (GH #793): `Hook.BeforeRoomEntered` runs after the room is
        // pushed and before it is entered (decomp RunManager.cs:1228-1231);
        // its one card listener is the Dowsing quest (Dowsing.cs:43-60).
        if self.run_state.game_version >= crate::GameVersion::V0_111_0
            && point_type == crate::map::MapPointType::Unknown
        {
            self.run_state.tick_dowsing_quests_v0111();
        }
        self.run_state
            .enter_room(crate::runstate::Room::at(coord, point_type, resolved));
        // Dispatch by resolved room type.
        match resolved {
            crate::runstate::RoomType::Monster
            | crate::runstate::RoomType::Elite
            | crate::runstate::RoomType::Boss => self.enter_combat_phase(resolved),
            crate::runstate::RoomType::Shop if self.run_state.game_mode.is_blitz() => {
                // C# `MerchantSynchronizer` builds `CreateForBlitzMerchant`
                // for the player on entering the room
                // (`MerchantSynchronizer.cs:51`): six free wares, no cards,
                // relics, potions or removal, so none of the standard
                // inventory's draws.
                self.blitz_shop = self
                    .callbacks
                    .generate_blitz_merchant
                    .map(|f| f(&mut self.run_state));
                self.phase = Phase::Shop;
                ActionResult::Advanced
            }
            crate::runstate::RoomType::Shop => {
                // Bead sts2-rs-if6ry (W3): build the active inventory
                // via the content callback. When unwired (legacy thin-
                // slice tests, pre-W3 callers), leave `shop_inventory`
                // None — get_available_actions falls back to
                // `[LeaveShop]` so existing behavior is preserved.
                self.shop_inventory = self
                    .callbacks
                    .generate_shop_inventory
                    .map(|f| f(&mut self.run_state));
                self.phase = Phase::Shop;
                if let Some(inv) = self.shop_inventory.as_mut() {
                    let _ = crate::run_effects::dispatch_after_shop_inventory_generated(
                        &mut self.run_state,
                        inv,
                    );
                }
                self.lords_parasol_purchase_everything();
                ActionResult::Advanced
            }
            crate::runstate::RoomType::RestSite => {
                self.enter_rest_site();
                ActionResult::Advanced
            }
            crate::runstate::RoomType::Treasure => self.resolve_treasure_room(),
            crate::runstate::RoomType::Event => {
                self.phase = Phase::Event;
                ActionResult::Advanced
            }
            crate::runstate::RoomType::Unknown => ActionResult::InvalidForPhase,
        }
    }

    /// C# treasure room, as the (BUG-016-patched) headless plays it —
    /// fully auto-resolved, no decision surface:
    ///   1. room enter → `BeginRelicPicking`: ONE float
    ///      (`RelicFactory.RollRarity(TreasureRoomRelics)`) +
    ///      `SharedRelicGrabBag.PullFromFront(rarity)`;
    ///   2. `DoNormalRewards`: gold = `Rewards.NextInt(42, 53)`;
    ///   3. the (single) player picks the relic up — direct obtain,
    ///      `AfterObtained` fires (AutoSlay's `TreasureRoomHandler`
    ///      always grabs it).
    /// When the shared bag was never installed (legacy hosts / raw-core
    /// tests), falls back to the old pool-callback `Phase::Treasure`
    /// decision surface.
    fn resolve_treasure_room(&mut self) -> ActionResult {
        // SilverCrucible's "first Treasure Chest you open is empty" veto. C#
        // `TreasureRoomRelicSynchronizer` / `OneOffSynchronizer` early-return
        // BEFORE any Rewards read when the veto fires, so the relic rarity roll,
        // the grab-bag pop, and the `rng.rewards.next_int(42,52)` gold read are
        // all SKIPPED ENTIRELY (not rolled-then-discarded) — rolling-then-
        // discarding would desync the rewards/treasure streams for the rest of
        // the run. `after_room_entered` already incremented the counter in
        // `enter_room`, so `TreasureRoomsEntered == 1` here on the first chest.
        if self.run_state.game_mode.is_blitz() {
            return self.open_blitz_chest();
        }
        if !crate::run_effects::dispatch_should_generate_treasure(&mut self.run_state) {
            self.phase = Phase::MapChoice;
            return ActionResult::Advanced;
        }
        if self.run_state.shared_relic_grab_bag_by_rarity.is_empty() {
            let pools = self
                .callbacks
                .generate_treasure_relic_pools
                .map(|f| f(&mut self.run_state));
            if let Some((mut common, mut uncommon, mut rare)) = pools {
                let _ = self.enter_treasure(&mut common, &mut uncommon, &mut rare);
            } else {
                self.phase = Phase::Treasure;
            }
            return ActionResult::Advanced;
        }
        let rolled = self.run_state.roll_treasure_relic_rarity();
        let rarity = match rolled {
            crate::card_rewards::RewardRarity::Common => crate::runstate::RelicRarity::Common,
            crate::card_rewards::RewardRarity::Uncommon => crate::runstate::RelicRarity::Uncommon,
            crate::card_rewards::RewardRarity::Rare => crate::runstate::RelicRarity::Rare,
        };
        let picked = self.run_state.pop_relic_from_shared_grab_bag(rarity);
        // C# `OneOffSynchronizer.DoTreasureRoomRewards`
        // (`OneOffSynchronizer.cs:104-117`): `double gold =
        // Rewards.NextInt(42, 53)`, then A3 Poverty multiplies the ROLLED
        // value by 0.75 and `GainGold((int)gold)` truncates — so at A3+
        // the chest pays [31, 39] off the same RNG read. Bead
        // sts2-rs-40ikw.2 (2026-06-12 ascension audit).
        let mut gold = f64::from(self.run_state.rng.rewards.next_int(42, 52));
        if self.run_state.has_ascension(crate::AscensionLevel::Poverty) {
            gold *= crate::runstate::POVERTY_ASCENSION_GOLD_MULTIPLIER;
        }
        self.run_state.gain_gold(gold.trunc() as i32);
        // Spoils Map quest: paid right after the chest's gold
        // (`OneOffSynchronizer.cs:138-140`).
        let _ = self.run_state.try_complete_spoils_quest();
        if let (Some(id), true) = (picked, self.run_state.reward_screen) {
            // The chest's relic waits on the reward screen, with its own
            // skip (`NTreasureRoom.cs:248-262`, GH #1620); the gold was
            // paid on opening (`OneOffSynchronizer.DoTreasureRoomRewards`).
            // The award's shuffle draw waits for the take: a single
            // player's skip returns before `AwardRelics`
            // (`TreasureRoomRelicSynchronizer.OnPicked`).
            self.reward_screen_must_take = false;
            self.reward_screen = Some(vec![RewardScreenEntry {
                index: 0,
                reward: crate::runstate::ScreenReward::ChestRelic(id),
            }]);
            self.phase = Phase::Rewards;
            return ActionResult::Advanced;
        }
        self.award_chest_relic_draw();
        if let Some(id) = picked {
            self.run_state.obtain_relic(id);
        }
        // AfterObtained listeners may have queued follow-up rewards
        // (same routing as the event path).
        let opened_card_reward = self.drain_pending_rewards();
        if opened_card_reward
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        } else {
            self.phase = Phase::MapChoice;
        }
        ActionResult::Advanced
    }

    /// A Blitz treasure room (GH #1347). C# `TreasureRoomRelicSynchronizer.
    /// BeginRelicPicking` (`TreasureRoomRelicSynchronizer.cs:96-152`), all on
    /// `Rng.TreasureRoomRelics`: the player's relic as in a standard chest
    /// (`RollRarity` + `SharedRelicGrabBag.PullFromFront`, unless a
    /// `ShouldGenerateTreasure` listener vetoes it), then in a solo Blitz run
    /// ONE more relic the same way, not gated by that hook, with
    /// `_roundsLeft = 2`. No gold: `OneOffSynchronizer.DoTreasureRoomRewards`
    /// (`OneOffSynchronizer.cs:79-97`) skips the `Rewards.NextInt(42, 53)`
    /// roll, the Poverty cut and the Spoils Map payout in Blitz.
    ///
    /// The relics are offered through [`Phase::Treasure`]
    /// ([`RunAction::TakeChestRelic`] / [`RunAction::SkipRelic`]); an empty
    /// bag pulls nothing (C# falls back to Circlet, which the engine does
    /// not model, as in a standard chest).
    fn open_blitz_chest(&mut self) -> ActionResult {
        let mut pulled = Vec::new();
        let mut pull = |rm: &mut Self| {
            let rarity = match rm.run_state.roll_treasure_relic_rarity() {
                crate::card_rewards::RewardRarity::Common => crate::runstate::RelicRarity::Common,
                crate::card_rewards::RewardRarity::Uncommon => {
                    crate::runstate::RelicRarity::Uncommon
                }
                crate::card_rewards::RewardRarity::Rare => crate::runstate::RelicRarity::Rare,
            };
            if let Some(id) = rm.run_state.pop_relic_from_shared_grab_bag(rarity) {
                pulled.push(id);
            }
        };
        if crate::run_effects::dispatch_should_generate_treasure(&mut self.run_state) {
            pull(self);
        }
        pull(self);
        if pulled.is_empty() {
            self.phase = Phase::MapChoice;
            return ActionResult::Advanced;
        }
        self.blitz_chest = Some(crate::blitz::Chest {
            relics: pulled.into_iter().enumerate().collect(),
        });
        self.phase = Phase::Treasure;
        ActionResult::Advanced
    }

    /// One round of a Blitz chest: C# `PickRelicLocally(index)` ->
    /// `OnPicked` -> `AwardRelics` (`TreasureRoomRelicSynchronizer.cs:
    /// 196-333`). The award shuffles the list of unpicked relic indices with
    /// `list.StableShuffle(_rng)`, one `TreasureRoomRelics` draw whatever its
    /// length (v0.113.0 `ListExtensions.cs:45-61`), then the picked relic
    /// leaves the chest and is obtained. In round one the other relic stays
    /// (`_roundsLeft > 1`: neither a consolation prize nor skipped); the
    /// chest closes when it is empty.
    fn do_take_chest_relic(&mut self, idx: usize) -> ActionResult {
        let Some(chest) = self.blitz_chest.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let Some(pos) = chest.relics.iter().position(|&(i, _)| i == idx) else {
            return ActionResult::InvalidForPhase;
        };
        let (_, relic) = chest.relics.remove(pos);
        let mut unpicked: Vec<usize> = chest.relics.iter().map(|&(i, _)| i).collect();
        if chest.relics.is_empty() {
            self.blitz_chest = None;
        }
        let version = self.run_state.game_version;
        self.run_state.rng.treasure_room.stable_shuffle_by_for(
            version,
            &mut unpicked,
            &|a: usize, b: usize| a.cmp(&b),
        );
        self.run_state.obtain_relic(relic);
        // `AfterObtained` may have queued a reward or a deck pick; the room
        // resumes once it drains (`advance_after_card_reward`).
        let opened_card_reward = self.drain_pending_rewards();
        if opened_card_reward
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        } else {
            self.phase = self.blitz_room_phase();
        }
        ActionResult::Advanced
    }

    /// The phase a Blitz room that stays open across a reward screen returns
    /// to: the chest while relics remain, the merchant until it is left, else
    /// the map. [`Phase::MapChoice`] in every other mode.
    fn blitz_room_phase(&self) -> Phase {
        if self.blitz_chest.is_some() {
            Phase::Treasure
        } else if self.blitz_shop.is_some() {
            Phase::Shop
        } else {
            Phase::MapChoice
        }
    }

    /// The Blitz merchant's wares while its room is open (GH #1347).
    #[must_use]
    pub const fn blitz_shop(&self) -> Option<&crate::blitz::MerchantInventory> {
        self.blitz_shop.as_ref()
    }

    /// The open Blitz chest, while relics remain in it.
    #[must_use]
    pub const fn blitz_chest(&self) -> Option<&crate::blitz::Chest> {
        self.blitz_chest.as_ref()
    }

    /// Whether a Blitz ware's cancelable deck pick is open.
    #[must_use]
    pub const fn blitz_pick_open(&self) -> bool {
        self.blitz_pick.is_some()
    }

    /// Take Blitz ware `idx`: C# `BlitzMerchantEntry.OnTryPurchaseInternal`
    /// (`BlitzMerchantEntry.cs:131-145`). The ware's `OnTrySelect` runs in
    /// the content layer up to its first player decision; on success the
    /// ware is used and `MerchantInventory.UpdateEntries` spends a pick.
    fn do_blitz_choice(&mut self, idx: usize) -> ActionResult {
        let Some(inv) = self.blitz_shop.as_ref() else {
            return ActionResult::InvalidForPhase;
        };
        if !inv.can_take(idx) {
            return ActionResult::InvalidForPhase;
        }
        let entry = inv.entries[idx];
        let Some(select) = self.callbacks.blitz_merchant_select else {
            return ActionResult::NotImplemented;
        };
        match select(&mut self.run_state, &entry) {
            crate::blitz::SelectOutcome::Refused => ActionResult::Advanced,
            crate::blitz::SelectOutcome::DeckPick(pick) => {
                self.blitz_pick = Some((idx, pick));
                ActionResult::Advanced
            }
            crate::blitz::SelectOutcome::Taken => {
                self.complete_blitz_purchase(idx);
                ActionResult::Advanced
            }
        }
    }

    /// A taken ware: `SetUsed`, `MerchantInventory.UpdateEntries`
    /// (`MerchantInventory.cs:265-285`), then whatever rewards the ware
    /// queued are surfaced, coming back to the merchant afterwards.
    fn complete_blitz_purchase(&mut self, idx: usize) {
        if let Some(inv) = self.blitz_shop.as_mut() {
            if inv.entries[idx].kind == crate::blitz::MerchantEntryType::TwoMoreChoices {
                // `BlitzChoicesRemaining += 2` inside `OnTrySelect`, before
                // `UpdateEntries` takes this pick.
                inv.choices_remaining += 2;
            }
            inv.complete_purchase(idx);
        }
        // The ware's relics (Relic, TwoRelics) are taken as they are
        // offered, like every relic reward the C# host auto-collects; a
        // relic's own pickup rewards then drain with the ware's.
        let _ = self.run_state.drain_relic_rewards_directly();
        let opened_card_reward = self.drain_pending_rewards();
        if opened_card_reward
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        }
    }

    /// Cancel the open Blitz deck pick: C# returns no card from the
    /// cancelable select, `OnTrySelect` returns false, and the ware stays
    /// available with no pick spent.
    fn cancel_blitz_pick(&mut self) -> ActionResult {
        let Some((_, pick)) = self.blitz_pick.take() else {
            return ActionResult::InvalidForPhase;
        };
        let rs = &mut self.run_state;
        match pick {
            crate::blitz::DeckPick::Upgrade => {
                rs.pending_deck_upgrades = rs.pending_deck_upgrades.saturating_sub(1);
            }
            crate::blitz::DeckPick::Removal => {
                rs.pending_deck_removals = rs.pending_deck_removals.saturating_sub(1);
            }
            crate::blitz::DeckPick::Transform => {
                rs.pending_deck_transforms.pop();
            }
            crate::blitz::DeckPick::Enchant => {
                rs.pending_deck_enchants.pop();
            }
        }
        ActionResult::Advanced
    }

    /// Finish the Blitz ware whose deck pick just resolved, if one was open
    /// and every pick has drained.
    fn finish_blitz_pick_if_settled(&mut self) {
        if self.blitz_pick.is_none() || self.deck_pick_pending() {
            return;
        }
        let Some((idx, _)) = self.blitz_pick.take() else {
            return;
        };
        if let (Some(after), Some(inv)) = (
            self.callbacks.blitz_merchant_after_pick,
            self.blitz_shop.as_ref(),
        ) {
            let entry = inv.entries[idx];
            after(&mut self.run_state, &entry);
        }
        self.complete_blitz_purchase(idx);
    }

    fn enter_combat_phase(&mut self, room_type: crate::runstate::RoomType) -> ActionResult {
        let act = self.run_state.act_index;
        // Prefer the EncounterDef-based builder (tier-by-floor selection,
        // roster randomizers, per-monster HP rolls). It returns `None` to
        // defer — e.g. for acts it doesn't yet cover — falling back to the
        // legacy `select_encounter` + `enter_combat` pinned-spec path.
        if let Some(build) = self.callbacks.build_combat_for_room {
            if let Some(combat) = build(&mut self.run_state, act, room_type) {
                return self.enter_built_combat(combat);
            }
        }
        let (Some(select), Some(enter)) =
            (self.callbacks.select_encounter, self.callbacks.enter_combat)
        else {
            return ActionResult::NotImplemented;
        };
        let spec = select(&mut self.run_state, act, room_type);
        let combat = enter(&self.run_state, spec);
        self.enter_built_combat(combat)
    }

    /// Install a freshly built combat and enter `Phase::Combat` — or, when the
    /// fight already ended while it was being set up, settle it at once.
    ///
    /// Building a combat runs its start-of-combat and turn-1 effects, and
    /// those can end it: on Ironclad A0 seed 132,010,135 the 75-HP
    /// BattlewornDummy (Setting1) was dead before the player's first
    /// decision. A combat that is over lists no actions (see
    /// `available_actions`), and nothing else calls
    /// [`Self::exit_combat_and_transition`], so the run stalled in
    /// `Phase::Combat` with an empty action list (`no_actions`). The exit
    /// call settles the fight through the normal combat-end path instead.
    fn enter_built_combat(&mut self, combat: CombatState) -> ActionResult {
        let over = combat.is_over;
        self.combat_start_hp = self.run_state.current_hp;
        self.combat = Some(combat);
        self.phase = Phase::Combat;
        if over {
            return self.exit_combat_and_transition();
        }
        ActionResult::Advanced
    }

    fn do_combat_play_card(&mut self, hand_idx: usize, target: Option<u32>) -> ActionResult {
        let Some(combat) = self.combat.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let Ok(hand_idx_u8) = u8::try_from(hand_idx) else {
            return ActionResult::InvalidForPhase;
        };
        // Bead `sts2-rs-rkz98`: auto-target the first live enemy when the
        // caller passed `target: None` but the card needs a single-enemy
        // target. The "first available action" driver pattern (used by
        // the full_run_act1to3_ironclad acceptance test) emits
        // `target: None` from `get_available_actions`; without this
        // fallback every untargeted Strike is silently rejected by
        // `combat_loop::play_card`, the player makes no progress, and
        // combat stalls forever. Mirrors Python's reward_picker default
        // of "target the first enemy" when the agent omits a target.
        let resolved_target: Option<u32> = if let Some(t) = target {
            Some(t)
        } else {
            let card_target_type = combat
                .player
                .hand
                .get(hand_idx)
                .and_then(|uid| {
                    let idx = uid.0.get() as usize - 1;
                    combat.cards.get(idx)
                })
                .map(|c| c.target_type);
            if matches!(card_target_type, Some(crate::cards::TargetType::Enemy)) {
                // `target: u8` is an INDEX into combat.enemy_uids (see
                // combat_loop::play_card lines 2530-2534), NOT a raw
                // CreatureUid. Find the first live enemy's position in
                // enemy_uids.
                combat
                    .enemy_uids
                    .iter()
                    .position(|uid| {
                        combat
                            .creatures
                            .iter()
                            .find(|c| c.id == uid.0)
                            .is_some_and(|c| c.current_hp > 0)
                    })
                    .and_then(|i| u32::try_from(i).ok())
            } else {
                None
            }
        };
        let target_u8 = match resolved_target {
            Some(t) => match u8::try_from(t) {
                Ok(t) => Some(t),
                Err(_) => return ActionResult::InvalidForPhase,
            },
            None => None,
        };
        match crate::combat_loop::play_card(combat, hand_idx_u8, target_u8) {
            crate::StepResult::InvalidTarget => return ActionResult::InvalidTarget,
            crate::StepResult::IllegalPlay => return ActionResult::IllegalPlay,
            _ => {}
        }
        if combat.is_over {
            return self.exit_combat_and_transition();
        }
        ActionResult::Advanced
    }

    fn do_combat_end_turn(&mut self) -> ActionResult {
        let Some(combat) = self.combat.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let _ = crate::combat_loop::end_turn_dispatch(combat);
        if combat.is_over {
            return self.exit_combat_and_transition();
        }
        ActionResult::Advanced
    }

    /// Resolve an open combat `pending_choice` (bead `sts2-rs-6dtxp`).
    /// `option = Some(i)` → selection `[i]`; `None` → empty selection
    /// (skip). Routes through [`crate::apply`]`(Action::ResolveChoice)`,
    /// which clears the choice, runs the per-`ChoiceKind` resolver, and
    /// (if this choice paused turn-setup) resumes
    /// `continue_player_turn_setup` to advance back to `PlayerPlayPhase`.
    fn do_combat_resolve_choice(&mut self, option: Option<usize>) -> ActionResult {
        let mut selection: smallvec::SmallVec<[u8; 4]> = smallvec::SmallVec::new();
        if let Some(i) = option {
            let Ok(i_u8) = u8::try_from(i) else {
                return ActionResult::InvalidForPhase;
            };
            selection.push(i_u8);
        }
        // INCREMENTAL: `CombatResolveChoice { option }` is the single-pick /
        // skip surface the run loop drives, and for a `max_select > 1` choice a
        // bare `[i]` is one SEQUENTIAL pick that must ACCUMULATE in
        // `pc.picked` (bead `sts2-rs-sopgf`) rather than resolve at once.
        // Route through `apply` so the accumulation/finalize split runs.
        self.do_combat_resolve_choice_selection(selection, /*atomic=*/ false)
    }

    /// Resolve an open multi-pick combat `pending_choice` by the EXACT
    /// option indices in `selection` — NOT the first-`count` prefix that
    /// [`RunAction::CombatResolveChoiceTakeFirst`] forces. Needed when a
    /// parity/replay driver must reproduce a *specific* C# multi-select:
    /// e.g. Dredge's "choose 3 discard cards", where the chosen indices
    /// (say `[1, 2, 4]`) are not a `0..k` prefix, so taking the first 3
    /// would add different cards to hand and desync the run (sweep RP115).
    /// Thin public wrapper over [`Self::do_combat_resolve_choice_selection`].
    ///
    /// ATOMIC: the replay driver hands the COMPLETE C# multi-select in one
    /// shot, so this bypasses the sequential per-pick accumulation (bead
    /// `sts2-rs-sopgf`) — the per-`ChoiceKind` resolver sees the identical full
    /// index set, keeping the end state byte-identical to the pre-`sopgf` path.
    pub fn resolve_combat_choice_selection(
        &mut self,
        selection: smallvec::SmallVec<[u8; 4]>,
    ) -> ActionResult {
        self.do_combat_resolve_choice_selection(selection, /*atomic=*/ true)
    }

    /// General combat-choice resolver: apply a full `selection` (skip = empty,
    /// single-pick = `[i]`, multi-pick = `[i, j, …]`) to the open
    /// `pending_choice`. Backs both `CombatResolveChoice` (skip/single) and
    /// `CombatResolveChoiceSelection` (multi-pick). Bead
    /// `sts2-rs-mcts-surface-onplay-select`.
    ///
    /// When `atomic` is true the selection is resolved in ONE shot via
    /// [`crate::resolve_choice_atomic_apply`], bypassing the sequential
    /// multi-pick accumulation (the replay / take-first drivers). When false it
    /// routes through [`crate::apply`]`(Action::ResolveChoice)`, which
    /// accumulates a bare `[i]` on a `max_select > 1` choice into `pc.picked`
    /// and re-opens (the MCTS / run-loop incremental drive). Bead
    /// `sts2-rs-sopgf`.
    fn do_combat_resolve_choice_selection(
        &mut self,
        selection: smallvec::SmallVec<[u8; 4]>,
        atomic: bool,
    ) -> ActionResult {
        let Some(combat) = self.combat.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        // Reject when no choice is open — `legal_actions` wouldn't have
        // surfaced this, so it's a malformed input rather than a no-op.
        if combat.pending_choice.is_none() {
            return ActionResult::InvalidForPhase;
        }
        if atomic {
            let _ = crate::resolve_choice_atomic_apply(combat, &selection);
        } else {
            let _ = crate::apply(combat, crate::Action::ResolveChoice { selection });
        }
        if combat.is_over {
            return self.exit_combat_and_transition();
        }
        ActionResult::Advanced
    }

    /// Drink the held potion in belt slot `potion_slot` (combat-side
    /// belt, seeded from the run belt at `enter_combat`), optionally
    /// targeting enemy index `target`. Routes through
    /// [`crate::apply`]`(Action::DrinkPotion)`, which consumes the slot
    /// and dispatches the potion effect; `exit_combat` later writes the
    /// surviving belt back to the run state. An out-of-range slot is
    /// rejected (`legal_actions` only surfaces occupied, character-legal
    /// slots, so this guards against malformed scripted input).
    fn do_combat_drink_potion(&mut self, potion_slot: usize, target: Option<u32>) -> ActionResult {
        let Some(combat) = self.combat.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        if potion_slot >= combat.player.potions.len() {
            return ActionResult::InvalidForPhase;
        }
        let Ok(slot_u8) = u8::try_from(potion_slot) else {
            return ActionResult::InvalidForPhase;
        };
        let target_u8 = match target {
            Some(t) => match u8::try_from(t) {
                Ok(t) => Some(t),
                Err(_) => return ActionResult::InvalidForPhase,
            },
            None => None,
        };
        if matches!(
            crate::apply(
                combat,
                crate::Action::DrinkPotion {
                    potion_slot: slot_u8,
                    target: target_u8,
                },
            ),
            crate::StepResult::InvalidTarget
        ) {
            return ActionResult::InvalidTarget;
        }
        if combat.is_over {
            return self.exit_combat_and_transition();
        }
        ActionResult::Advanced
    }

    /// Fast-forward the current combat from a surrogate outcome instead of
    /// playing it out (AZ M2 planning-transition). Precondition: `phase ==
    /// Phase::Combat` with `combat` set (built by `enter_combat_phase`).
    ///
    /// Stamps the built `CombatState` terminal — `is_over = true`,
    /// `player_won = survived`, and player HP reduced by `hp_frac_lost` of max
    /// HP (clamped ≥ 1 on a win, set to 0 on a loss) — then delegates to the
    /// normal [`Self::exit_combat_and_transition`], so gold / potion / card-
    /// reward generation run through the exact deployed reward bridge. The
    /// surrogate replaces only the *playing* of the fight, not its rewards.
    ///
    /// `hp_frac_lost` is the surrogate's mean HP-loss fraction; there is no
    /// variance head, so a fast-forwarded fight is a two-outcome event
    /// (win-with-mean-HP / loss), not an HP distribution.
    pub fn resolve_combat_fast(&mut self, hp_frac_lost: f32, survived: bool) -> ActionResult {
        if self.phase != Phase::Combat {
            return ActionResult::InvalidForPhase;
        }
        let Some(combat) = self.combat.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let max_hp = combat.player.max_hp;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let lost = (hp_frac_lost.clamp(0.0, 1.0) * max_hp as f32).round() as i32;
        if survived {
            combat.player.current_hp = (combat.player.current_hp - lost).max(1);
            combat.player_won = true;
        } else {
            combat.player.current_hp = 0;
            combat.player_won = false;
        }
        combat.is_over = true;
        self.exit_combat_and_transition()
    }

    fn exit_combat_and_transition(&mut self) -> ActionResult {
        // A reward-screen run (GH #1620): generate the room's set as always,
        // capturing what auto-collect would grant, then open the screen.
        if !(self.run_state.reward_screen && self.combat_reward_screen_due()) {
            return self.exit_combat_and_offer_rewards();
        }
        let pending_before = self.run_state.pending_rewards.len();
        self.run_state.reward_capture = Some(Vec::new());
        let result = self.exit_combat_and_offer_rewards();
        self.open_reward_screen(pending_before);
        result
    }

    /// Whether the combat that just ended offers its room's reward set on a
    /// screen: a won fight whose set C# offers (`RewardsCmd.OfferForRoomEnd`),
    /// i.e. every map combat but the run's last boss, and an event fight that
    /// grants its room rewards (see [`Self::finish_event_combat`]).
    fn combat_reward_screen_due(&self) -> bool {
        let Some(combat) = self.combat.as_ref() else {
            return false;
        };
        if !combat.player_won {
            return false;
        }
        if let Some(req) = self.run_state.event_combat.as_ref() {
            return !req.resume
                && !combat.event_combat_timed_out
                && req.encounter.grants_base_room_rewards();
        }
        let is_boss = self.run_state.current_room.map(|r| r.room_type)
            == Some(crate::runstate::RoomType::Boss);
        !(is_boss && self.run_state.act_index >= 3 && !self.run_state.awaiting_second_boss())
    }

    fn exit_combat_and_offer_rewards(&mut self) -> ActionResult {
        let combat = self.combat.as_ref().expect("combat slot set");
        let player_won = combat.player_won;
        let telemetry = crate::CombatTelemetry {
            floor: i64::from(self.run_state.total_floor),
            act: self.run_state.act_index,
            won: player_won,
            player_hp_lost: (self.combat_start_hp - combat.player.current_hp).max(0),
            unblocked_damage_received: combat.combat_log.unblocked_damage_received_this_combat,
            potions_used: combat.potions_used_this_combat(),
            enemy_decisions_count: combat.enemy_decisions_this_combat(),
        };
        self.run_state.combat_telemetry.push(telemetry);
        self.run_state.last_combat_turn_number = Some(combat.turn_number());
        if let Some(exit) = self.callbacks.exit_combat {
            // Take ownership of combat ref-share via clone-free split: the
            // callback only reads combat + mutates rs, no aliasing on
            // RunManager itself.
            let mut combat_ref = self.combat.take().expect("combat slot set");
            exit(&mut self.run_state, &combat_ref);
            // The exit callback settles SwipePower steals into `master_deck`
            // (removing each un-reclaimed stolen card exactly once). Clear the
            // ledger so any deck view that subtracts in-progress steals (the
            // sts2-py `effective_master_deck_indices` serialization) stops
            // re-subtracting already-flushed entries during the reward screen —
            // with a duplicate-identity deck that double-subtract ate the
            // player's surviving copy (shadow census seed 1034, 2×Stampede).
            combat_ref.swipe_stolen.clear();
            self.combat = Some(combat_ref);
        }
        if !player_won {
            // Player died.
            self.run_state.is_over = true;
            self.run_state.player_won = false;
            self.phase = Phase::RunOver;
            return ActionResult::Advanced;
        }
        // C# `Hook.AfterCombatEnd` fires for the RUN-side relic models on
        // every combat end (`CombatManager.cs:784` — ChosenCheese's +1 max
        // HP, etc.), before the rewards screen. Fired here AFTER the
        // combat→run HP write-back so listener HP mutations stick — and only
        // on a WON combat: the C# hook runs on loss too, but the dead
        // player's post-hook HP is unobservable (the headless pins death at
        // 0), and a +1 max-HP bump on a dead run made Rust report hp=1
        // where C# shows 0. Ordering: C# runs this BEFORE
        // `AfterCombatVictory` (Burning Blood's heal), Rust runs the victory
        // heals combat-side first. A capped heal totals the same either way
        // (min(h + 1 + x, m + 1) = min(h + x, m) + 1); what reads the HP or
        // the relic list in between is previewed combat-side: Meat on the
        // Bone's half-HP check counts Chosen Cheese's +1, and
        // `toy_box_melts_before_victory` takes this end's melt out first.
        let _ = crate::run_effects::dispatch_after_combat_end(&mut self.run_state);
        // Guilty's own AfterCombatEnd counts the combat and removes the curse
        // after its fifth (decomp `Models.Cards/Guilty.cs:46`, identical in
        // v0.107.1 and v0.111.0, so both builds: GH #806). Deck cards come
        // after the relics in `IterateHookListeners`, so it runs after the
        // relic listeners above (FishingRod's random upgrade, …).
        let _ = self.run_state.tick_guilty_after_combat_end();
        // C# `Hook.AfterCombatVictory` for the run-side relic models, fired
        // right after `AfterCombatEnd` (`CombatManager.cs:991-1002`): Sword of
        // Stone's replacement by Sword of Jade at its fifth elite
        // (`SwordOfStone.cs:40-51` — the combat side counted the elite down
        // and the exit callback flushed the count) and War Hammer's four
        // elite upgrades (`WarHammer.cs:19-31`, a `Rng.Niche` shuffle). Before
        // this, the channel had no production firing site and neither relic
        // ever acted. Fired before the event-combat resume: C# fires the hook
        // for every won combat room.
        let is_elite = self.combat.as_ref().is_some_and(CombatState::is_elite);
        let _ = crate::run_effects::dispatch_after_combat_victory_run(
            &mut self.run_state,
            &crate::run_effects::CombatVictoryRunCtx { is_elite },
        );
        // A killed SwipePower thief's card comes back through its
        // `SpecialCardReward` (`SwipePower.cs:50-67`), whose `OnSelect` is a
        // hooked `CardPileCmd.Add(_card, PileType.Deck)`
        // (`SpecialCardReward.cs:82-92`): on the reward screen, so after the
        // hooks above (Pael's Tooth's return lands first), and with the
        // deck-add listeners (Lucky Fysh's +15 gold). The harness auto-takes
        // it. One reward per stolen card, so one add each.
        for card in std::mem::take(&mut self.run_state.pending_swipe_returns) {
            if let Some(capture) = self.run_state.reward_capture.as_mut() {
                capture.push(crate::runstate::ScreenReward::SpecialCard(card));
                continue;
            }
            self.run_state
                .add_card_to_deck_with_hooks(card, crate::relic_effects::AddSource::Reward);
        }
        // Event→combat resume (bead `sts2-rs-ck9z6`, GH #166): if this fight
        // was launched from an event option (`EnterCombatWithoutExitingEvent`),
        // route back through the event instead of the normal combat-reward
        // chain. A player death already short-circuited to `Phase::RunOver`
        // above, so this is reached only on a WON (incl. timed-out) fight.
        if let Some(req) = self.run_state.event_combat.take() {
            return self.finish_event_combat(req);
        }
        // NOTE: the post-combat victory heal (Ironclad's BurningBlood +6
        // etc.) is now modeled COMBAT-SIDE — `enter_combat_from_roster`
        // mirrors every run-carried relic into combat, and the combat-end
        // sequence fires `dispatch_after_combat_victory`
        // (`combat_loop.rs:3911`), so BurningBlood heals `combat.player`
        // before `exit_combat` writes the HP back. This matches C#
        // `BurningBlood.AfterCombatVictory` firing inside
        // `CombatManager.EndCombatInternal` (before the rewards screen).
        // The legacy `heal_after_combat` run-manager shim (a Python-pin
        // port from when combat didn't model relics) DOUBLE-applied it —
        // removed. `heal_after_combat` is retained on the starter struct as
        // documentation of the relic amount but is no longer applied here.
        // Bead `sts2-rs-jenwp` (M3b/M4 whole-run RNG parity).
        // Boss-room win on act 3 → run won (unless A10's second boss is
        // still pending).
        let room_type = self.run_state.current_room.map(|r| r.room_type);
        if room_type == Some(crate::runstate::RoomType::Boss) {
            if self.run_state.act_index >= 3 {
                // A10 DoubleBoss: the final act carries a second boss node
                // directly above the first. After the FIRST boss the run is
                // NOT over — C# routes the terminal boss-rewards screen back
                // to map travel (`NRewardsScreen.cs:449-456`) so the player
                // walks boss → second boss; the win is stamped only at the
                // second-boss point, or at the boss point when no second
                // exists (`CombatManager.cs:801-806`). Bead sts2-rs-40ikw.2.
                // v0.113.0 offers the last-act boss room's `ExtraRewards`
                // (Royalties, Heist gold-back; `RewardsSet.cs:96-103`); the
                // exit callback queued them only on that build, so this is a
                // no-op before it. Collected before the win is stamped.
                self.run_state.grant_extra_reward_gold();
                if !self.run_state.awaiting_second_boss() {
                    // The kept `ExtraRewards` include Forbidden Grimoire's
                    // `CardRemovalReward`s: C# offers them on the rewards
                    // screen and only then enters TheArchitect, whose last
                    // page calls `WinRun`. Resolve them before the win
                    // (Dread act23 Necrobinder:1001 v0.113.0).
                    let removal_queued = self
                        .run_state
                        .pending_rewards
                        .iter()
                        .any(|r| matches!(r, crate::runstate::Reward::RemoveCard { .. }));
                    if removal_queued {
                        self.pending_run_win = true;
                        self.card_reward_options.clear();
                        self.card_reward_upgraded.clear();
                        self.card_reward_enchantments.clear();
                        self.open_card_reward_phase();
                        return ActionResult::Advanced;
                    }
                    self.stamp_run_won();
                    return ActionResult::Advanced;
                }
                // First boss of the A10 double-boss pair. C#
                // `RewardsSet.WithRewardsFromRoom` returns an EMPTY set for a
                // Boss room in the last act (`RewardsSet.cs:91-94`, v0.107.1
                // and v0.111.0): no gold, no potion roll, no card reward, no
                // `ExtraRewards`. v0.113.0 keeps the `ExtraRewards` (gold
                // collected above, Grimoire removals drained after the card
                // reward step). `GenerateWithoutOffering` still runs
                // `Hook.ModifyRewards` on that empty set (`RewardsSet.cs:139`),
                // so a relic hook that adds rewards on any combat room
                // (WongosMysteryTicket) can still fire. There is no
                // boss-relic screen and no act advance: the empty offering
                // routes onward (`advance_after_card_reward`) to
                // `Phase::MapChoice`, where the only legal move is the
                // second-boss node.
                let reward_room_type = self
                    .run_state
                    .current_room
                    .map_or(crate::runstate::RoomType::Boss, |r| r.room_type);
                let hook_relics = self.reward_hook_relics();
                self.card_reward_options.clear();
                self.card_reward_upgraded.clear();
                self.card_reward_enchantments.clear();
                if self.run_state.game_version >= crate::GameVersion::V0_113_0 {
                    // The kept extras are populated (one `Rewards` draw per
                    // fixed gold reward, TheHunt card rolls) ahead of the
                    // hook rewards, as on any other boss.
                    self.populate_fixed_extra_gold_rewards();
                }
                self.populate_hook_rewards(reward_room_type, hook_relics, false);
                self.open_card_reward_phase();
                return ActionResult::Advanced;
            }
            // Act-1/2 boss kill: grant the combat card reward FIRST (3
            // boss-context cards → all Rare), THEN surface the boss-relic
            // choice. Mirrors C# `RewardsSet.GenerateRewardsFor`
            // (`RewardsSet.cs:181-185`): a Boss room yields gold + potion
            // + `CardReward(ForRoom(Boss), 3)`, with the boss relic
            // offered as its own screen afterward. The prior code routed
            // straight to `Phase::BossRelic` and dropped the card reward
            // entirely (GH #25 — winning the Ceremonial Beast offered only
            // a relic, never the 3 rare cards).
            //
            // The boss-relic / next-act Ancient offers are NOT rolled here:
            // C# rolls them when the Ancient event starts
            // (`EventModel.BeginEvent` → `SetInitialEventState` →
            // `GenerateInitialOptions`, `EventModel.cs:242-267`, both builds),
            // i.e. AFTER the boss card reward is taken, and several Ancients
            // read the deck (`Tanx.cs:136-141`, `Pael.cs:157-172`).
            // `advance_after_card_reward` rolls them once the boss reward
            // chain has drained.
            // Apply the boss combat reward (gold + potion-odds) on the
            // `Rewards` stream BEFORE the card reward, matching C#
            // `RewardsSet.GenerateRewardsFor(Boss)` populate order
            // (gold → potion → card; `RewardsSet.cs:181-185`). The
            // boss-relic / next-act Ancient choice reads no `Rewards`
            // (pre-shuffled off `up_front`), so showing it AFTER the card
            // reward does not disturb this cursor. Bead `sts2-rs-jenwp`
            // (M4 live reward stream — Boss).
            let reward_room_type = self
                .run_state
                .current_room
                .map_or(crate::runstate::RoomType::Boss, |r| r.room_type);
            let hook_relics = self.reward_hook_relics();
            if let Some(apply) = self.callbacks.apply_combat_gold_and_potion {
                let _ = apply(&mut self.run_state, reward_room_type);
            }
            // The callback collects the room's extra gold after its base
            // gold; without one (raw-core tests) it is collected here.
            self.run_state.grant_extra_reward_gold();
            // Advance into the next act only AFTER the boss reward chain
            // (card reward, then the boss-relic / Ancient choice) fully
            // drains — `advance_after_card_reward` (empty pool) or
            // `do_boss_relic_pick` (relic picked) consumes this flag and
            // calls `advance_boss_act`.
            self.pending_boss_act_advance = true;
            let card_options = self.enter_card_reward_phase();
            // Blitz: `[CardReward(Rare), PotionReward]`, populated in that
            // order (`BlitzRunModel.cs:108-116`).
            self.populate_blitz_room_potion(reward_room_type);
            self.populate_fixed_extra_gold_rewards();
            // LavaRock's two act-1 boss relics, Wongo's three (`LavaRock.cs:38`,
            // `WongosMysteryTicket.cs:80`). They are obtained after the boss
            // card slate is rolled, so an egg among them upgrades the shown
            // options (`CardReward.OnRelicObtained`, CardReward.cs:168-182),
            // as on a Monster/Elite room (Spire Bench seed 180001039: Toxic
            // Egg off Lava Rock upgrades Dominate / Impervious / Stoke).
            let relics_before_card_reward = self.run_state.relics.len();
            self.populate_hook_rewards(reward_room_type, hook_relics.clone(), false);
            self.apply_obtained_eggs_to_open_card_reward(relics_before_card_reward, &[]);
            self.fire_before_combat_reward_offered(
                reward_room_type,
                card_options,
                None,
                hook_relics,
            );
            return ActionResult::Advanced;
        }
        // Normal / Elite combat win → combat rewards + CardReward.
        let reward_room_type = self
            .run_state
            .current_room
            .map_or(crate::runstate::RoomType::Monster, |r| r.room_type);
        self.offer_combat_room_rewards(reward_room_type, &[], 0)
    }

    /// Grant a won Monster/Elite combat room's reward set and surface its
    /// card reward: C# `RewardsCmd.OfferForRoomEnd` →
    /// `RewardsSet.WithRewardsFromRoom` → `GenerateRewardsFor(room)`.
    /// Shared by the map-room path ([`Self::exit_combat_and_transition`]) and
    /// an event fight whose encounter grants its room rewards
    /// ([`Self::finish_event_combat`]).
    ///
    /// C# `RewardsSet.GenerateRewardsFor(Monster/Elite)` consumes the
    /// run-level `PlayerRng.Rewards` stream in this exact order, all
    /// BEFORE the card reward (which `enter_card_reward_phase` rolls off
    /// the same cursor):
    ///   1. potion-odds `NextFloat`  (`RollForPotionAndAddTo`, ctor)
    ///   2. gold `NextInt`           (`GoldReward.Populate`)
    ///   3. potion-contents          (`PotionReward.Populate`, if (1) dropped)
    ///   4. card 3×[rarity,pick,upgrade] (`CardReward.Populate`)
    /// The content callback applies gold + any dropped potion eagerly
    /// (C# auto-claims both on the rewards screen; only the card needs a
    /// pick). Without it wired (raw-core tests) the card rolls at the
    /// un-advanced cursor. Bead `sts2-rs-jenwp`.
    ///
    /// `extra_rewards` are the room's C# `ExtraRewards` (an event fight's
    /// `extraRewards`), appended after the base set and collected before the
    /// card reward is shown; see [`Self::collect_extra_combat_rewards`].
    fn offer_combat_room_rewards(
        &mut self,
        reward_room_type: crate::runstate::RoomType,
        extra_rewards: &[crate::runstate::Reward],
        extra_random_relics: usize,
    ) -> ActionResult {
        // The relics whose `TryModifyRewards` runs below: the ones owned while
        // the set is generated, i.e. BEFORE the auto-collected Elite relic is
        // obtained (`RewardsSet.GenerateWithoutOffering` calls the hook,
        // `RewardsSet.cs:139`; the reward is only taken afterwards). A White
        // Star dropped by this very elite must not add a card reward to it.
        let hook_relics = self.reward_hook_relics();
        let potion_dropped = self
            .callbacks
            .apply_combat_gold_and_potion
            .is_some_and(|apply| apply(&mut self.run_state, reward_room_type));
        self.run_state.grant_extra_reward_gold();
        // The set in C# insertion order, as (`RewardsSetIndex`, slot), for
        // the `List.Sort` emulation below (`RewardsSet.cs:148`).
        let mut reward_set = Vec::new();
        // C# adds a Monster room's `GoldReward` only for `GoldProportion > 0`
        // (`RewardsSet.cs:228`); Elite / Boss always. A Blitz room's
        // replaced set has no gold reward (`BlitzRunModel.cs:90-118`).
        let blitz = self.run_state.game_mode.is_blitz();
        if !blitz
            && (reward_room_type != crate::runstate::RoomType::Monster
                || self.run_state.last_combat_gold_proportion > 0.0)
        {
            reward_set.push((1, RewardSlot::Other));
        }
        if potion_dropped {
            reward_set.push((2, RewardSlot::Other));
        }
        reward_set.push((5, RewardSlot::Room));
        self.roll_card_reward_options();
        // Blitz Monster room: `[CardReward(Common), PotionReward?]`, the
        // potion populated after the card.
        if self.populate_blitz_room_potion(reward_room_type) {
            reward_set.push((2, RewardSlot::Other));
        }
        let relics_before_card_reward = self.run_state.relics.len();
        let card_options = if self.run_state.game_version >= crate::GameVersion::V0_111_0 {
            self.card_reward_options.clone()
        } else {
            Vec::new()
        };
        self.offer_extra_random_relics(extra_random_relics);
        self.collect_extra_combat_rewards(extra_rewards);
        self.open_card_reward_phase();
        let mut elite_relic = None;
        let queued_before_elite = self.run_state.relic_rewards.len();
        // Elite rooms append a 5th reward: C# `RewardsSet.GenerateRewardsFor`
        // (Elite case) adds `new RelicReward(player)` LAST, whose `Populate`
        // runs AFTER the card reward — `RelicFactory.RollRarity` reads one
        // `NextFloat` off `PlayerRng.Rewards`, then pulls front-of-bucket from
        // the (up_front-shuffled) grab bag with NO further `Rewards` read.
        // `offer_random_relic_rewards(1, &[None])` replicates both exactly
        // (`roll_reward_relic_rarity` on `rewards` + `pop_relic_from_grab_bag`)
        // and queues the relic so the player picks it via the existing
        // PickRelicReward/SkipRelic fan-out the CardReward phase already
        // surfaces when `relic_rewards` is non-empty. Must come after
        // `enter_card_reward_phase` so the `Rewards` cursor matches C#'s
        // populate order (gold → potion → card 3× → relic rarity). Bead
        // `sts2-rs-jenwp` (M4 live reward stream — Elite follow-up).
        if reward_room_type == crate::runstate::RoomType::Elite {
            let queued = self.run_state.relic_rewards.len();
            // A Blitz elite's replaced set holds TWO `RelicReward`s after
            // its card reward (`BlitzRunModel.cs:103-105`), each populated
            // like the standard one.
            let relic_rewards = if blitz { 2 } else { 1 };
            self.run_state
                .offer_random_relic_rewards(relic_rewards, &[None, None]);
            elite_relic = self.run_state.relic_rewards.get(queued).map(|r| r.relic_id);
            // The C# headless oracle auto-collects the Elite `RelicReward`
            // (along with gold + potion) the moment rewards are generated —
            // only `CardReward` is surfaced to the agent. See
            // `Sts2Headless/RunSimulator.cs` (`GenerateWithoutOffering` →
            // foreach reward: GoldReward/RelicReward/PotionReward get
            // `OnSelectWrapper()` auto-invoked), matching C#
            // `RewardsSet.Offer()` under `TestMode.IsOn`
            // (`RewardsSet.cs:125-136`). So the relic is already in the
            // player's relic list at the card-reward screen, NOT a separate
            // PickRelicReward/SkipRelic decision presented after the card.
            // `drain_relic_rewards_directly` obtains the just-queued relic
            // immediately (no further `Rewards` read), keeping the relic
            // list — and the rewards-stream cursor — in lockstep with the
            // oracle. Without this the relic surfaced one step late, so the
            // card-reward-screen relic-list diff diverged (RP109/RP72).
            // It is obtained only once the whole set is populated, hook
            // additions included: `populate_hook_rewards` drains the queue at
            // its end.
        }
        if elite_relic.is_some() {
            reward_set.push((3, RewardSlot::Other));
        }
        if blitz && self.run_state.relic_rewards.len() > queued_before_elite + 1 {
            reward_set.push((3, RewardSlot::Other));
        }
        reward_set.extend(
            extra_rewards
                .iter()
                .map(|r| (extra_reward_set_index(r), RewardSlot::Other)),
        );
        // The room's `ExtraRewards` populate after the base set (Elite relic
        // included) and before the hook additions below.
        reward_set.extend(self.populate_fixed_extra_gold_rewards());
        // `Hook.ModifyRewards` additions, populated after the base rewards
        // (`Rewards/RewardsSet.cs:139-146`) in the relics' hook order:
        //  - BlackStar (Elite) appends one more `RelicReward(player)`
        //    (decomp `Models.Relics/BlackStar.cs:23`): a second rarity roll on
        //    `Rewards` and grab-bag pull, auto-collected by the oracle like the
        //    first (GH #806).
        //  - PrayerWheel (Monster, `PrayerWheel.cs:24`) and WhiteStar (Elite,
        //    `WhiteStar.cs:29`) append a second `CardReward` with Monster /
        //    Boss odds. It is rolled here, in populate order, and offered
        //    after the room's own card reward (queued on `pending_rewards`,
        //    surfaced by the drain once the first pick resolves). Before,
        //    neither was rolled, so the `Rewards` cursor fell 9 reads behind
        //    C# (act23 probe Necrobinder:1012, White Star).
        // All identical in v0.107.1 and v0.111.0.
        reward_set.extend(self.populate_hook_rewards(
            reward_room_type,
            hook_relics.clone(),
            reward_room_type == crate::runstate::RoomType::Elite,
        ));
        let queued: Vec<usize> = reward_set
            .iter()
            .filter_map(|&(_, slot)| match slot {
                RewardSlot::Queued(i) => Some(i),
                _ => None,
            })
            .collect();
        self.apply_obtained_eggs_to_open_card_reward(relics_before_card_reward, &queued);
        self.offer_first_sorted_card_reward(&reward_set);
        self.fire_before_combat_reward_offered(
            reward_room_type,
            card_options,
            elite_relic,
            hook_relics,
        );
        ActionResult::Advanced
    }

    /// Blitz only: the `PotionReward` of a won room's replaced reward set
    /// ([`ContentCallbacks::blitz_room_potion`]). `false`, with nothing
    /// rolled, in every other mode.
    fn populate_blitz_room_potion(&mut self, room_type: crate::runstate::RoomType) -> bool {
        self.run_state.game_mode.is_blitz()
            && self
                .callbacks
                .blitz_room_potion
                .is_some_and(|f| f(&mut self.run_state, room_type))
    }

    /// Whether the relic-reward queue is offered BEFORE the open card reward:
    /// an egg (Frozen / Molten / Toxic) is queued and a standard card reward
    /// is open (not a Scroll Boxes bundle, not a custom choose-a-card
    /// screen, neither of which is a C# `CardReward` listening for
    /// `RelicObtained`).
    ///
    /// C# shows the relic and the card reward on one screen, in either order.
    /// Taking the egg first upgrades the matching options
    /// (`CardReward.OnRelicObtained`, CardReward.cs:169-182, both builds), so
    /// that order is never worse; the engine offers the queue first instead of
    /// adding a relic pick to the card screen, which keeps every decision's
    /// action set unchanged for trained policies (the e2e contract gives a
    /// card-reward decision only pick / skip / sacrifice). The queue is taken
    /// last-first as usual, so a non-egg relic queued after the egg is
    /// offered before it. With no egg queued nothing changes: the card reward
    /// comes first. GH #1094.
    fn egg_relic_reward_first(&self) -> bool {
        self.phase == Phase::CardReward
            && !self.card_reward_options.is_empty()
            && self.card_reward_bundles.is_none()
            && !self.card_offer_choose_screen
            && self.run_state.relic_rewards.iter().any(|r| {
                matches!(
                    r.relic_id,
                    crate::RelicId::FrozenEgg
                        | crate::RelicId::MoltenEgg
                        | crate::RelicId::ToxicEgg
                )
            })
    }

    /// A populated `CardReward` listens for `RelicObtained` and runs the new
    /// relic's `TryModifyCardRewardOptionsLate` over its shown options
    /// (CardReward.cs:119,169-182, both builds). The Elite / BlackStar /
    /// Wongo / LavaRock relics are obtained after the card slate is rolled,
    /// so an egg among them upgrades the matching options already on screen.
    ///
    /// Only the three eggs: their late hook needs nothing but the card. The
    /// other late-hook relics (FresnelLens, Glitter, LavaLamp, SilkenTress,
    /// SilverCrucible, WingCharm) read the reward's creation options or carry
    /// state that this id + upgrade + enchantment slate does not model, and
    /// LastingCandy's `TryModifyCardRewardOptions` adds a card.
    fn apply_obtained_eggs_to_open_card_reward(&mut self, relics_before: usize, queued: &[usize]) {
        let new_eggs: Vec<crate::RelicId> = self
            .run_state
            .relics
            .get(relics_before..)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|id| {
                matches!(
                    id,
                    crate::RelicId::FrozenEgg
                        | crate::RelicId::MoltenEgg
                        | crate::RelicId::ToxicEgg
                )
            })
            .collect();
        if new_eggs.is_empty() {
            return;
        }
        if self.phase == Phase::CardReward && !self.card_reward_options.is_empty() {
            if let Some(upgraded) = self.eggs_over_slate(
                &new_eggs,
                &self.card_reward_options.clone(),
                &self.card_reward_upgraded.clone(),
            ) {
                self.card_reward_upgraded = upgraded;
            }
        }
        // A hook-added card reward of the same set (White Star / Prayer
        // Wheel) is populated before the set's relics are obtained too, so it
        // hears the same `RelicObtained`.
        for &i in queued {
            let Some(crate::runstate::Reward::Card(reward)) = self.run_state.pending_rewards.get(i)
            else {
                continue;
            };
            if reward.options.is_empty() {
                continue;
            }
            let (options, upgraded) = (reward.options.clone(), reward.upgraded.clone());
            if let Some(upgraded) = self.eggs_over_slate(&new_eggs, &options, &upgraded) {
                if let Some(crate::runstate::Reward::Card(reward)) =
                    self.run_state.pending_rewards.get_mut(i)
                {
                    reward.upgraded = upgraded;
                }
            }
        }
    }

    /// Run `eggs`' late hooks over a slate of `options` (with per-option
    /// `upgraded` flags, empty for none); the new flags when any option ends
    /// up upgraded.
    fn eggs_over_slate(
        &mut self,
        eggs: &[crate::RelicId],
        options: &[crate::cards::CardId],
        upgraded: &[bool],
    ) -> Option<Vec<bool>> {
        let version = self.run_state.game_version;
        let mut cards: Vec<crate::cards::Card> = options
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let upgraded = upgraded.get(i).copied().unwrap_or(false);
                crate::build_card_for_version(id, upgraded, version).unwrap_or_else(|| {
                    crate::cards::Card {
                        card_id: id,
                        upgraded,
                        ..crate::cards::Card::pod_defaults()
                    }
                })
            })
            .collect();
        for &id in eggs {
            if let Some(hook) = crate::run_effects::lookup_modify_card_reward_options_late(id) {
                let _ = hook(&mut self.run_state, &mut cards);
            }
        }
        cards
            .iter()
            .any(|c| c.upgraded)
            .then(|| cards.iter().map(|c| c.upgraded).collect())
    }

    /// Open the card reward C# offers first: the oracle offers a room's
    /// `CardReward`s in the set's sorted order, and `RewardsSet.cs:148` sorts
    /// by `RewardsSetIndex` with the unstable `List.Sort` (both builds). When
    /// that puts a queued card reward (Prayer Wheel / White Star / TheHunt)
    /// ahead of the room's own, swap the two slates. Only the 3-item swap
    /// network reorders equal keys at these sizes ([room card, hook card,
    /// gold] → [gold, hook card, room card]); 2-item and insertion sorts are
    /// stable, so every other set keeps the room's card first.
    fn offer_first_sorted_card_reward(&mut self, reward_set: &[(u8, RewardSlot)]) {
        if self.phase != Phase::CardReward
            || self.card_reward_options.is_empty()
            || self.card_reward_bundles.is_some()
            || self.card_offer_choose_screen
        {
            return;
        }
        let keys: Vec<u8> = reward_set.iter().map(|&(key, _)| key).collect();
        let first_card = dotnet_list_sort_order(&keys)
            .into_iter()
            .map(|i| reward_set[i].1)
            .find(|slot| !matches!(slot, RewardSlot::Other));
        let Some(RewardSlot::Queued(i)) = first_card else {
            return;
        };
        let Some(crate::runstate::Reward::Card(reward)) = self.run_state.pending_rewards.get_mut(i)
        else {
            return;
        };
        if reward.options.is_empty() {
            return;
        }
        let prev_mode = self.card_reward_reroll_mode;
        let next_mode = match reward.for_room {
            Some(r) => Some(CardRewardRerollMode::ForRoom(r)),
            None => Some(CardRewardRerollMode::NonCombat),
        };
        reward.for_room = match prev_mode {
            Some(CardRewardRerollMode::ForRoom(r)) => Some(r),
            Some(CardRewardRerollMode::CombatRoom) => self
                .run_state
                .current_room
                .map_or(Some(crate::runstate::RoomType::Monster), |r| Some(r.room_type)),
            _ => None,
        };
        self.card_reward_reroll_mode = next_mode;
        std::mem::swap(&mut reward.options, &mut self.card_reward_options);
        std::mem::swap(&mut reward.upgraded, &mut self.card_reward_upgraded);
        std::mem::swap(&mut reward.enchantments, &mut self.card_reward_enchantments);
    }

    /// The relics whose `TryModifyRewards` runs for a combat room's set: the
    /// ones owned while the set is generated, i.e. BEFORE any auto-collected
    /// reward relic is obtained (`RewardsSet.GenerateWithoutOffering` calls
    /// the hook, `RewardsSet.cs:139`; rewards are only taken afterwards), in
    /// `rs.relics` (acquisition) order.
    fn reward_hook_relics(&self) -> Vec<crate::RelicId> {
        self.run_state
            .relics
            .iter()
            .copied()
            .filter(|&r| self.run_state.owns_active_relic(r))
            .collect()
    }

    /// Populate a combat room's `Hook.ModifyRewards` additions, after the
    /// base rewards and the room's ExtraRewards (`RewardsSet.cs:139-146`), in
    /// the relics' hook order (`RunState.IterateHookListeners` walks
    /// `player.Relics` in acquisition order):
    ///  - BlackStar (Elite) appends one more `RelicReward(player)`
    ///    (`BlackStar.cs:23`): a rarity roll on `Rewards` and a grab-bag
    ///    pull, auto-collected by the oracle like the Elite relic (GH #806).
    ///  - WongosMysteryTicket (any combat room, once, after its fifth combat:
    ///    `WongosMysteryTicket.cs:80-104`) appends three, and LavaRock (the
    ///    act-1 boss, once: `LavaRock.cs:38-62`) two `RelicReward(player)`,
    ///    populated and auto-collected the same way. Their gating and
    ///    once-only latch live in the content `modify_rewards` listeners,
    ///    whose returned relic rewards are rolled here; before, the listener
    ///    latched from the base gold step and its relics were dropped.
    ///  - PrayerWheel (Monster, `PrayerWheel.cs:24`) and WhiteStar (Elite,
    ///    `WhiteStar.cs:29`) append a second `CardReward` with Monster /
    ///    Boss odds. It is rolled here, in populate order, and offered
    ///    after the room's own card reward (queued on `pending_rewards`,
    ///    surfaced by the drain once the first pick resolves). Before,
    ///    neither was rolled, so the `Rewards` cursor fell 9 reads behind
    ///    C# (act23 probe Necrobinder:1012, White Star).
    /// All identical in v0.107.1 and v0.111.0. AmethystAubergine's gold is
    /// built populated (no draw) and is credited with the base gold.
    fn populate_hook_rewards(
        &mut self,
        reward_room_type: crate::runstate::RoomType,
        hook_relics: Vec<crate::RelicId>,
        mut collect_relics: bool,
    ) -> Vec<(u8, RewardSlot)> {
        use crate::runstate::RoomType;
        let mut added_set = Vec::new();
        for relic in hook_relics {
            match (relic, reward_room_type) {
                (crate::RelicId::BlackStar, RoomType::Elite) => {
                    self.run_state.offer_random_relic_rewards(1, &[None]);
                    collect_relics = true;
                    added_set.push((3, RewardSlot::Other));
                }
                (crate::RelicId::AmethystAubergine, _) => {
                    // Its gold is credited with the base gold (content
                    // `apply_combat_gold_and_potion`); here it only takes its
                    // place in the set. The listener is a pure push.
                    if let Some(listener) = crate::run_effects::lookup_modify_rewards(relic) {
                        let mut added = Vec::new();
                        let _ = listener(&mut self.run_state, &mut added, reward_room_type);
                        added_set.extend(
                            added
                                .iter()
                                .map(|r| (extra_reward_set_index(r), RewardSlot::Other)),
                        );
                    }
                }
                (crate::RelicId::WongosMysteryTicket | crate::RelicId::LavaRock, _) => {
                    let Some(listener) = crate::run_effects::lookup_modify_rewards(relic) else {
                        continue;
                    };
                    let mut added = Vec::new();
                    let _ = listener(&mut self.run_state, &mut added, reward_room_type);
                    for reward in added {
                        if matches!(reward, crate::runstate::Reward::Relic(_)) {
                            self.run_state.offer_random_relic_rewards(1, &[None]);
                            collect_relics = true;
                            added_set.push((3, RewardSlot::Other));
                        }
                    }
                }
                (crate::RelicId::PrayerWheel, RoomType::Monster)
                | (crate::RelicId::WhiteStar, RoomType::Elite) => {
                    let odds = if relic == crate::RelicId::WhiteStar {
                        RoomType::Boss
                    } else {
                        RoomType::Monster
                    };
                    if let Some(roll) = self.callbacks.roll_hook_card_reward {
                        let mut reward = roll(&mut self.run_state, odds);
                        reward.for_room = Some(odds);
                        added_set
                            .push((5, RewardSlot::Queued(self.run_state.pending_rewards.len())));
                        self.run_state
                            .pending_rewards
                            .push(crate::runstate::Reward::Card(reward));
                    }
                }
                _ => {}
            }
        }
        // The oracle auto-collects the set's relic rewards (the Elite's own
        // and the ones added above) only after `GenerateWithoutOffering` has
        // populated every reward (`RunSimulator.cs` collects after the call;
        // the real game shows the populated set first). So a relic's
        // `AfterObtained` reads RNG after a White Star / Prayer Wheel slate
        // has rolled: Whetstone's `StableShuffle(Rng.Niche)` follows the Wing
        // Charm `Rng.Niche` pick on the White Star reward (loadout Regent
        // 7371, v0.107.1). `collect_relics` is set when the set holds an
        // auto-collected relic reward (the Elite's, passed in, or one added
        // above).
        if collect_relics {
            self.run_state.drain_relic_rewards_directly();
        }
        added_set
    }

    /// Advance the `Rewards` stream once per fixed-amount gold reward the
    /// fight added to its room (C# `CombatRoom.AddExtraReward`): Royalties'
    /// `GoldReward(Amount)` (`RoyaltiesPower.cs:16`, `AfterCombatEnd`) and a
    /// killed carrier's Heist gold (`HeistPower.cs:25`, `BeforeDeath`).
    /// `RewardsSet.WithRewardsFromRoom` appends `ExtraRewards` after
    /// `GenerateRewardsFor(room)` (`RewardsSet.cs:97-102`) and
    /// `GenerateWithoutOffering` populates every reward in list order
    /// (`RewardsSet.cs:135-138`), before the `ModifyRewards` hook additions
    /// (`:139-146`). `GoldReward.Populate` draws even for a fixed amount:
    ///
    /// [decompiled C# omitted — see the cited path]
    ///
    /// The amounts themselves (`_min == _max`) are collected from
    /// `RunState::pending_extra_reward_gold`, so only the draw is left.
    /// Hook gold (Amethyst Aubergine's `GoldReward(15)`) is populated by its
    /// constructor and `GenerateWithoutOffering` skips it (`!IsPopulated`),
    /// so it reads nothing. Same in v0.111.0. Ported from
    /// manojnuthakki/spire-mentor 9262b2d6e.
    fn populate_fixed_extra_gold_rewards(&mut self) -> Vec<(u8, RewardSlot)> {
        let mut added_set = Vec::new();
        let Some(combat) = self.combat.as_ref() else {
            return added_set;
        };
        if !combat.player_won {
            return added_set;
        }
        // Heist is added at the carrier's death, Royalties at combat end; one
        // draw each (solo: one Heist instance per merc theft).
        let heist = combat.heist_recovered_gold;
        let royalties = combat.player_power_amount(crate::PowerKind::Royalties);
        // TheHunt adds one `CardReward(ForRoom(owner, roomType), 3)` per Fatal
        // kill (TheHunt.cs:45-48, both builds), counted on the combat log:
        // the `TheHuntPower` it also applies is dropped when the kill ends the
        // combat, the reward is not (random-loadout Silent 5307 v0.107.1).
        let hunt_rewards = i32::from(combat.combat_log.extra_card_rewards_this_combat);
        if heist > 0 {
            let _ = self.run_state.rng.rewards.next_int(heist, heist);
            added_set.push((1, RewardSlot::Other));
        }
        // Mid-combat kills, so ahead of Royalties' combat-end gold. (A Heist
        // carrier killed after a Fatal kill would populate after it; the two
        // never meet in one solo fight in practice.)
        added_set.extend(self.roll_extra_combat_card_rewards(hunt_rewards));
        if royalties > 0 {
            let _ = self.run_state.rng.rewards.next_int(royalties, royalties);
            added_set.push((1, RewardSlot::Other));
        }
        added_set
    }

    /// Populate `count` extra card rewards the fight added to its room
    /// (TheHunt) and queue them on `pending_rewards`. `GenerateWithoutOffering`
    /// populates every reward up front (`RewardsSet.cs:135-138`), so their
    /// `Rewards` draws (3x rarity, pick, upgrade each) land here, with the
    /// room's other extras; each is offered once the reward before it resolves
    /// (`drain_pending_rewards` surfaces a pre-resolved `Reward::Card`).
    fn roll_extra_combat_card_rewards(&mut self, count: i32) -> Vec<(u8, RewardSlot)> {
        let mut added_set = Vec::new();
        let Some(roll) = self.callbacks.generate_extra_combat_card_reward else {
            return added_set;
        };
        for _ in 0..count {
            let reward = roll(&mut self.run_state);
            if !reward.options.is_empty() {
                added_set.push((5, RewardSlot::Queued(self.run_state.pending_rewards.len())));
                self.run_state
                    .pending_rewards
                    .push(crate::runstate::Reward::Card(reward));
            }
        }
        added_set
    }

    /// Collect a combat room's `ExtraRewards` the way the C# headless does,
    /// once the base set is populated and before the card reward is shown.
    ///
    /// `RewardsSet.WithRewardsFromRoom` appends `ExtraRewards` after
    /// `GenerateRewardsFor(room)` (`RewardsSet.cs:88-104`), so their
    /// `Populate` runs after the card roll. Both kinds an event fight carries
    /// are pre-populated: a `RelicReward(model)` (`RelicReward.cs:61-67`) and a
    /// `SpecialCardReward` (`Populate` is empty), so neither reads RNG.
    /// `GenerateWithoutOffering` then sorts the set by `RewardsSetIndex`
    /// (`RewardsSet.cs:148`; Gold 1, Potion 2, Relic 3, SpecialCard 4,
    /// Card 5), and the oracle auto-collects every reward but the
    /// `CardReward` in that order (`RunSimulator.cs` `DetectPostCombatState`):
    /// relics before the special card, both before the card pick.
    ///
    /// A relic is queued on `relic_rewards` and, under
    /// `direct_event_relic_grant` (the parity / workbench mode), obtained at
    /// once; otherwise it is left for the CardReward phase's
    /// PickRelicReward/SkipRelic surface, as before. A `Reward::Card` with
    /// pre-resolved options is the request's model of a `SpecialCardReward`
    /// (TheLanternKey's LanternKey): each card goes straight into the deck
    /// (`SpecialCardReward.OnSelect` → `CardPileCmd.Add(card, Deck)`). A gold
    /// extra is gained on the spot (`GoldReward.OnSelect`); any other kind is
    /// queued on `pending_rewards` (GH #817).
    /// The room's extra `new RelicReward(player)`s
    /// ([`crate::events::EventEncounter::extra_random_relics`]): each rolls its
    /// rarity off `rewards` and pulls the grab bag when the set is populated,
    /// after the card reward (like an Elite's relic), then rides the
    /// PickRelicReward/SkipRelic surface like a fixed extra relic.
    fn offer_extra_random_relics(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.run_state.offer_random_relic_rewards(count, &[]);
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
    }

    fn collect_extra_combat_rewards(&mut self, extra_rewards: &[crate::runstate::Reward]) {
        use crate::runstate::Reward;
        const fn rewards_set_index(reward: &Reward) -> u8 {
            match reward {
                Reward::Gold { .. } => 1,
                Reward::Potion(_) => 2,
                Reward::Relic(_) => 3,
                Reward::Card(_) => 4,
                _ => 6,
            }
        }
        let mut ordered: Vec<&Reward> = extra_rewards.iter().collect();
        // C# sorts the WHOLE set (base + extras) with the unstable
        // `List.Sort` (RewardsSet.cs:148). Its only tie-reordering case at
        // these sizes is the 3-item swap network on equal keys ahead of a
        // lower one; extras follow the base rewards, and with any base reward
        // in front the network keeps the extras' tie order. Insertion sort
        // (4..=16 items) and 2-item sorts are stable. So a stable sort of the
        // extras alone matches.
        ordered.sort_by_key(|r| rewards_set_index(r));
        for reward in ordered {
            match reward {
                Reward::Gold { amount } => self.run_state.gain_reward_gold(*amount),
                Reward::Relic(rr) => {
                    self.run_state.offer_relic_rewards(rr.relic_id, 1);
                    if self.run_state.direct_event_relic_grant {
                        let _ = self.run_state.drain_relic_rewards_directly();
                    }
                }
                Reward::Card(cr) if !cr.options.is_empty() => {
                    for (i, &card_id) in cr.options.iter().enumerate() {
                        let upgraded = cr.upgraded.get(i).copied().unwrap_or(false);
                        let mut card = crate::build_card_for_version(
                            card_id,
                            upgraded,
                            self.run_state.game_version,
                        )
                        .unwrap_or_else(|| {
                            let mut c = crate::cards::Card::pod_defaults();
                            c.card_id = card_id;
                            c.upgraded = upgraded;
                            c
                        });
                        if let Some(ench) = cr.enchantments.get(i) {
                            if !ench.is_empty() {
                                card.enchantments = *ench;
                            }
                        }
                        if let Some(capture) = self.run_state.reward_capture.as_mut() {
                            capture.push(crate::runstate::ScreenReward::SpecialCard(card));
                            continue;
                        }
                        self.run_state.add_card_to_deck_with_hooks(
                            card,
                            crate::relic_effects::AddSource::Reward,
                        );
                    }
                }
                // `PotionReward.Populate` rolls with the set, before the
                // hook additions (Prayer Wheel's card reads the `Rewards`
                // stream after it): rolled here, not when the screen drains.
                // It is claimed with the room's own potion, before the card
                // pick, as the room's set is taken in `RewardsSetIndex` order
                // (potion 2, card 5; GH #1845). On a full belt it waits for
                // the card pick instead and its swap is asked after it, as
                // the bench takes it (`referee_game.host_answer`, GH #1832).
                Reward::Potion(p) if !p.direct && p.potion_kind.is_none() => {
                    if let Some(kind) = self
                        .callbacks
                        .roll_potion_reward_kind
                        .and_then(|f| f(&mut self.run_state))
                    {
                        let rs = &mut self.run_state;
                        let full = rs.potions.len() >= rs.potion_belt_cap();
                        if full && rs.reward_capture.is_none() {
                            let mut p = *p;
                            p.potion_kind = Some(kind);
                            rs.pending_rewards.push(Reward::Potion(p));
                        } else {
                            let _ = rs.claim_potion_reward(kind);
                        }
                    }
                }
                other => self.run_state.pending_rewards.push(other.clone()),
            }
        }
    }

    /// v0.111.0 `Hook.BeforeCombatRewardOffered` (decomp CombatRoom.cs:264-276)
    /// for a combat room's reward set, fired once the set is fully built: the
    /// card options rolled (with `TryModifyCardRewardOptions`, i.e.
    /// LastingCandy's extra Power, already applied) and the Elite relic
    /// rolled. The gold and potion were claimed as they were rolled (see
    /// [`crate::run_effects::CombatRewardsSet`]). No-op in v0.107.1, which
    /// has no such hook.
    fn fire_before_combat_reward_offered(
        &mut self,
        room_type: crate::runstate::RoomType,
        card_options: Vec<crate::cards::CardId>,
        elite_relic: Option<crate::RelicId>,
        hook_relics: Vec<crate::RelicId>,
    ) {
        if self.run_state.game_version < crate::GameVersion::V0_111_0
            || self.run_state.headless_test_mode
        {
            return;
        }
        let mut rewards = vec![crate::runstate::Reward::Card(
            crate::runstate::CardReward::from_options(card_options),
        )];
        if let Some(id) = elite_relic {
            rewards.push(crate::runstate::Reward::Relic(
                crate::runstate::RelicReward::new(id),
            ));
        }
        // The listeners are the relics owned when the set was generated: the
        // oracle auto-collects the Elite relic before the card screen, but C#
        // fires the hook first, so an Elite's own Lasting Candy does not count
        // this set (act23 probe v0.111.0: Defect 1001, Necrobinder / Regent /
        // Silent 1004, Regent 1007 — Rust's 4th Power card one set early).
        let set = crate::run_effects::CombatRewardsSet {
            room_type,
            rewards,
            hook_relics,
        };
        crate::run_effects::dispatch_before_combat_reward_offered(&mut self.run_state, &set);
    }

    /// Roll and surface a combat room's card reward, returning the rolled
    /// options for the reward set
    /// [`Self::fire_before_combat_reward_offered`] carries (captured before
    /// an empty offering routes onward). Empty in v0.107.1, where nothing
    /// reads them.
    fn enter_card_reward_phase(&mut self) -> Vec<crate::cards::CardId> {
        self.roll_card_reward_options();
        let rolled = if self.run_state.game_version >= crate::GameVersion::V0_111_0 {
            self.card_reward_options.clone()
        } else {
            Vec::new()
        };
        self.open_card_reward_phase();
        rolled
    }

    /// Roll the post-combat card offering (C# `CardReward.Populate`).
    fn roll_card_reward_options(&mut self) {
        self.card_reward_options = self
            .callbacks
            .generate_card_reward_options
            .map(|f| f(&mut self.run_state))
            .unwrap_or_default();
        self.card_reward_upgraded = std::mem::take(&mut self.run_state.card_reward_upgraded_flags);
        self.card_reward_enchantments =
            std::mem::take(&mut self.run_state.card_reward_enchantments);
    }

    /// Surface the rolled offering as the `CardReward` phase.
    fn open_card_reward_phase(&mut self) {
        // A fresh post-combat offering is never a choose screen.
        self.card_offer_choose_screen = false;
        self.card_offer_can_skip = true;
        self.card_reward_can_reroll = !self.card_reward_options.is_empty()
            && self.run_state.owns_active_relic(crate::RelicId::Driftwood);
        self.card_reward_reroll_mode = (!self.card_reward_options.is_empty())
            .then_some(CardRewardRerollMode::CombatRoom);
        self.phase = Phase::CardReward;
        // A reward-screen set is still being generated (GH #1620): the screen
        // routes onward once it is left.
        if self.run_state.reward_capture.is_some() {
            return;
        }
        // If the offering came back empty (no card callback wired, or an
        // exhausted pool), route onward immediately rather than stranding
        // the caller on a zero-action CardReward screen. With a non-empty
        // offering `advance_after_card_reward` returns at its first guard,
        // so this is a no-op for the normal pick path; when empty it
        // surfaces any queued relic-reward, the pre-generated boss-relic
        // choice (boss combats), or finally the map.
        if self.card_reward_options.is_empty() {
            self.advance_after_card_reward();
        }
    }

    fn do_card_reward_pick(&mut self, idx: Option<usize>) -> ActionResult {
        // Scroll Boxes bundle pick: add EVERY card in the chosen pack to the
        // deck (C# `foreach (card in ...) CardPileCmd.Add(card, Deck)`), with
        // no skip. Reads `card_reward_bundles`, not `card_reward_options`.
        if let Some(bundles) = self.card_reward_bundles.take() {
            let Some(i) = idx else {
                // No skip for bundles; restore and reject.
                self.card_reward_bundles = Some(bundles);
                return ActionResult::InvalidForPhase;
            };
            let Some(pack) = bundles.get(i) else {
                self.card_reward_bundles = Some(bundles);
                return ActionResult::InvalidForPhase;
            };
            for &card_id in pack {
                // GH #793: built at the run's game build (v0.107.1 is
                // exactly the build-agnostic factory).
                let mut card =
                    crate::build_card_for_version(card_id, false, self.run_state.game_version)
                        .unwrap_or_else(|| {
                            let mut c = crate::cards::Card::pod_defaults();
                            c.card_id = card_id;
                            c
                        });
                // C# `CardPileCmd.cs:502` fires `Hook.ModifyCardBeingAddedToDeck`
                // on EVERY new Deck add, BEFORE the add — so egg relics
                // (MoltenEgg/FrozenEgg/ToxicEgg) upgrade a matching reward card at
                // pick time. Must run before the push (run-starter-upgrade-flip A).
                self.run_state.modify_card_being_added_to_deck(&mut card);
                // C# `CardReward.cs:173 CardPileCmd.Add(result, Deck)` →
                // `CardPileCmd.cs:583 Hook.AfterCardChangedPiles` fires for
                // every successful deck add, which is where `LuckyFysh.cs`
                // grants `GoldVar(15)` per card landing in the deck. Capture
                // identity/type BEFORE the moving push, then dispatch the
                // run-side `on_card_added_to_deck` channel so LuckyFysh fires
                // per bundled card (parity map_gold_necro).
                let ctx = crate::run_effects::CardAddedRunCtx {
                    card_id: card.card_id,
                    card_type: card.card_type,
                    source: crate::relic_effects::AddSource::Reward,
                };
                self.run_state.master_deck.push(card);
                let _ =
                    crate::run_effects::dispatch_on_card_added_to_deck(&mut self.run_state, &ctx);
            }
            self.card_reward_options.clear();
            self.advance_after_card_reward();
            return ActionResult::Advanced;
        }
        // A forced pick (Brain Leech's grid, `Cancelable = false`) can't be
        // skipped.
        if idx.is_none() && !self.card_offer_can_skip {
            return ActionResult::InvalidForPhase;
        }
        match idx {
            Some(i) if i < self.card_reward_options.len() => {
                let card_id = self.card_reward_options[i];
                // Offer-time upgrade state (SilverCrucible pre-upgrade,
                // act-2+ upgrade rolls) — empty for choose screens/bundles.
                let upgraded = self.card_reward_upgraded.get(i).copied().unwrap_or(false);
                // Build the card through the registered factory so its
                // spec stats (cost / base_damage / base_block / keywords)
                // are populated. `pod_defaults()` alone leaves cost at the
                // POD default (1), which mis-displayed e.g. Anger (cost 0)
                // as cost 1. Fall back to a bare POD only if no factory /
                // spec is available.
                // GH #793: built at the run's game build (v0.107.1 is
                // exactly the build-agnostic factory).
                let mut card =
                    crate::build_card_for_version(card_id, upgraded, self.run_state.game_version)
                        .unwrap_or_else(|| {
                            let mut c = crate::cards::Card::pod_defaults();
                            c.card_id = card_id;
                            c.upgraded = upgraded;
                            c
                        });
                // Offer-time enchantment (SilkenTress's Glam clone,
                // `SilkenTress.cs:61-70`): C# adds the enchanted clone itself.
                // GH #806.
                if let Some(ench) = self.card_reward_enchantments.get(i) {
                    if !ench.is_empty() {
                        card.enchantments = *ench;
                    }
                }
                // C# fires `Hook.ModifyCardBeingAddedToDeck` before the deck add
                // (CardPileCmd.cs:502) — egg relics upgrade a matching pick at add
                // time (run-starter-upgrade-flip A).
                self.run_state.modify_card_being_added_to_deck(&mut card);
                // Fire the run-side `on_card_added_to_deck` channel for the
                // single-pick deck add — see the bundle-loop comment above
                // (C# CardReward.cs:173 → CardPileCmd.cs:583 AfterCardChangedPiles;
                // LuckyFysh grants 15 gold per deck add). parity map_gold_necro.
                let ctx = crate::run_effects::CardAddedRunCtx {
                    card_id: card.card_id,
                    card_type: card.card_type,
                    source: crate::relic_effects::AddSource::Reward,
                };
                self.run_state.master_deck.push(card);
                let _ =
                    crate::run_effects::dispatch_on_card_added_to_deck(&mut self.run_state, &ctx);
                self.card_reward_options.clear();
            }
            Some(_) => return ActionResult::InvalidForPhase,
            None => self.card_reward_options.clear(),
        }
        // A resolved choose screen (HeftyTablet / LeadPaperweight) appends
        // its deferred cards now — after the chosen card, on pick AND skip —
        // matching C#'s post-select `CardPileCmd.Add([chosen?, Injury], Deck)`.
        self.card_offer_can_skip = true;
        self.card_reward_can_reroll = false;
        self.card_reward_reroll_mode = None;
        if std::mem::take(&mut self.card_offer_choose_screen) {
            let post = std::mem::take(&mut self.pending_choose_screen_post_add);
            // Each appended card is a separate `CardPileCmd.Add(.., Deck)` in
            // C# (post-select `Add([chosen?, Injury], Deck)`), so fire the
            // run-side `on_card_added_to_deck` channel once per card (LuckyFysh
            // grants 15 gold per deck add). parity map_gold_necro.
            for mut card in post {
                // Egg-relic deck-add upgrade also applies to the choose-screen
                // post-add cards (C# ModifyCardBeingAddedToDeck per Deck add).
                self.run_state.modify_card_being_added_to_deck(&mut card);
                let ctx = crate::run_effects::CardAddedRunCtx {
                    card_id: card.card_id,
                    card_type: card.card_type,
                    source: crate::relic_effects::AddSource::Reward,
                };
                self.run_state.master_deck.push(card);
                let _ =
                    crate::run_effects::dispatch_on_card_added_to_deck(&mut self.run_state, &ctx);
            }
        }
        self.advance_after_card_reward();
        ActionResult::Advanced
    }

    /// `PAELS_WING.sacrifice_card_reward` (bead sts2-rs-1jg54). Consumes
    /// the current card-reward offering and, on every Nth sacrifice
    /// (N=2 per `sts2-rl-agent@01c094d:sts2_env/relics/shop_event.py:
    /// 2827 class PaelsWing.SACRIFICES`), pulls one relic from the
    /// player's grab-bag and obtains it.
    ///
    /// The sacrifice-counter lives on [`RunState`] (see
    /// [`crate::runstate::RunState::pael_record_sacrifice`]) so it
    /// survives `RunManager` reconstruction and matches Python's
    /// per-instance `_rewards_sacrificed` semantics (collapsed into the
    /// Pael cluster ledger at bead `sts2-rs-70anj.3.20`). Pull rarity
    /// defaults to Common — Python rolls a random rarity via the
    /// rewards RNG; the cross-rarity fallback in
    /// [`crate::runstate::RunState::pop_relic_from_grab_bag`] covers
    /// the degenerate exhaustion path. A follow-up bead can wire the
    /// proper rarity-roll once a per-RunState rewards-RNG handle is
    /// threaded.
    fn do_card_reward_sacrifice(&mut self) -> ActionResult {
        if self.card_reward_options.is_empty() {
            return ActionResult::InvalidForPhase;
        }
        if !self.card_offer_can_skip {
            return ActionResult::InvalidForPhase;
        }
        if !self.run_state.owns_active_relic(crate::RelicId::PaelsWing) {
            return ActionResult::InvalidForPhase;
        }
        let count = self.run_state.pael_record_sacrifice();
        if count.is_multiple_of(2) {
            if let Some(relic) = self
                .run_state
                .pop_relic_from_grab_bag(crate::RelicRarity::Common)
            {
                self.run_state.relics.push(relic);
                self.run_state.last_obtained_relic = Some(relic);
                // Bead `sts2-rs-wt4w1`: fire the on-obtain channel
                // (eager, matching the shop path) so run-side
                // `after_obtained` listeners apply for the grab-bag
                // grant. `last_obtained_relic` is intentionally left
                // set — a downstream test + display read it post-pick.
                let _ = crate::run_effects::dispatch_after_obtained(&mut self.run_state);
            }
        }
        self.card_reward_options.clear();
        // Defensive: a sacrifice consuming a choose screen still owes its
        // post-add cards (HeftyTablet's Injury is unconditional in C#).
        self.card_offer_can_skip = true;
        self.card_reward_can_reroll = false;
        self.card_reward_reroll_mode = None;
        if std::mem::take(&mut self.card_offer_choose_screen) {
            let post = std::mem::take(&mut self.pending_choose_screen_post_add);
            self.run_state
                .add_cards_to_deck_with_hooks(post, crate::relic_effects::AddSource::Reward);
        }
        self.advance_after_card_reward();
        ActionResult::Advanced
    }

    fn do_relic_reward_pick(&mut self) -> ActionResult {
        // Redeem the last queued relic reward through the canonical
        // helper so the `after_obtained` channel fires (Strawberry /
        // PotionBelt / NeowsTalisman / MawBank / Orrery / … run-side
        // listeners). The raw `relics.push` here previously skipped
        // dispatch, silently no-op'ing every on-obtain relic picked
        // through the native run loop. `accept_relic_reward` runs the
        // dispatch under `with_deferred_followup_rewards`, so any
        // follow-up-reward listener (WarPaint et al.) queues a
        // player-pickable reward that `advance_after_card_reward` then
        // surfaces. Bead `sts2-rs-wt4w1`.
        let relics_before = self.run_state.relics.len();
        if let Some(idx) = self.run_state.relic_rewards.len().checked_sub(1) {
            let _ = self.run_state.accept_relic_reward(idx);
        }
        // An egg taken while its card reward is still open upgrades the
        // shown options (`CardReward.OnRelicObtained`), as when the egg came
        // with the combat rewards. A no-op when no card reward is open.
        self.apply_obtained_eggs_to_open_card_reward(relics_before, &[]);
        // Bead `sts2-rs-l0wbw` (GH #70): same C# `TestMode.IsOn`
        // auto-resolution as `do_event_choice` — if accepting this relic
        // fired an after-obtained listener that queued more rewards
        // (SmallCapsule chains a follow-up Common; ToyBox chains 1),
        // drain them inline so the workbench's `direct_event_relic_grant`
        // path doesn't bounce back to `Phase::CardReward` for each.
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
        self.advance_after_card_reward();
        ActionResult::Advanced
    }

    /// Open the reward screen over the set a [`Self::exit_combat_and_transition`]
    /// just generated under capture (GH #1620): the captured gold, potions,
    /// relics and special cards, any relic still queued, the room's card
    /// reward and the set's queued card rewards and card removals (those
    /// queued on `pending_rewards` from `pending_before` on), sorted by C#
    /// `RewardsSetIndex` (`RewardsSet.cs:148`; stable here). An empty set
    /// routes onward as the auto-collect path does.
    fn open_reward_screen(&mut self, pending_before: usize) {
        use crate::runstate::{Reward, ScreenReward};
        let Some(mut items) = self.run_state.reward_capture.take() else {
            return;
        };
        items.extend(
            self.run_state
                .relic_rewards
                .drain(..)
                .map(|r| ScreenReward::Relic {
                    relic: r.relic_id,
                    is_wax: r.is_wax,
                }),
        );
        if self.phase == Phase::CardReward
            && !self.card_reward_options.is_empty()
            && self.card_reward_bundles.is_none()
            && !self.card_offer_choose_screen
        {
            items.push(ScreenReward::Card(crate::runstate::CardReward {
                options: std::mem::take(&mut self.card_reward_options),
                upgraded: std::mem::take(&mut self.card_reward_upgraded),
                enchantments: std::mem::take(&mut self.card_reward_enchantments),
                for_room: None,
            }));
        }
        let mut i = pending_before;
        while i < self.run_state.pending_rewards.len() {
            let item = match &self.run_state.pending_rewards[i] {
                Reward::Card(r) if !r.options.is_empty() => ScreenReward::Card(r.clone()),
                Reward::RemoveCard { count } => ScreenReward::CardRemoval(*count),
                Reward::Potion(p) if !p.direct && p.potion_kind.is_some() => {
                    ScreenReward::Potion(p.potion_kind.expect("checked"))
                }
                _ => {
                    i += 1;
                    continue;
                }
            };
            self.run_state.pending_rewards.remove(i);
            items.push(item);
        }
        items.sort_by_key(ScreenReward::rewards_set_index);
        if items.is_empty() {
            // Nothing to take: on as `open_card_reward_phase` would have.
            if self.phase == Phase::CardReward && self.card_reward_options.is_empty() {
                self.advance_after_card_reward();
            }
            return;
        }
        self.reward_screen_must_take = false;
        self.reward_screen = Some(
            items
                .into_iter()
                .enumerate()
                .map(|(index, reward)| RewardScreenEntry { index, reward })
                .collect(),
        );
        self.phase = Phase::Rewards;
    }

    /// [`RunAction::TakeReward`] / [`RunAction::SkipReward`] /
    /// [`RunAction::ProceedRewards`] on the open reward screen (GH #1620).
    /// The chest award's shuffle (`TreasureRoomRelicSynchronizer.AwardRelics`
    /// runs `list.StableShuffle(_rng)` on the unclaimed-relic list, which is
    /// empty in single player). Before v0.113.0 an empty shuffle drew
    /// nothing; v0.113.0 seeds a child Rng off ONE TreasureRoomRelics draw
    /// whatever the length, so a taken chest costs two draws and the next
    /// chest's rarity roll lands one draw later.
    fn award_chest_relic_draw(&mut self) {
        let version = self.run_state.game_version;
        self.run_state
            .rng
            .treasure_room
            .shuffle_for::<u8>(version, &mut []);
    }

    fn do_reward_screen_action(&mut self, action: RunAction) -> ActionResult {
        if !self.get_available_actions().contains(&action) {
            return ActionResult::InvalidForPhase;
        }
        let (take, idx) = match action {
            RunAction::TakeReward { idx } => (true, idx),
            RunAction::SkipReward { idx } => (false, idx),
            _ => {
                // Every reward still listed is skipped (`OnSkipped` only
                // writes run history).
                self.reward_screen = None;
                self.leave_reward_screen();
                return ActionResult::Advanced;
            }
        };
        let Some(screen) = self.reward_screen.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let Some(pos) = screen.iter().position(|e| e.index == idx) else {
            return ActionResult::InvalidForPhase;
        };
        let entry = screen.remove(pos);
        if screen.is_empty() {
            self.reward_screen = None;
        }
        if take {
            self.take_screen_reward(entry.reward);
        } else if self.reward_screen.is_none() {
            self.leave_reward_screen();
        }
        ActionResult::Advanced
    }

    /// The reward screen is done (left, or its last reward taken or skipped):
    /// on as after a resolved card reward (the boss relic, the next act, the
    /// map).
    /// Bring back the reward screen under the one just left (GH #1641), if
    /// any.
    fn pop_outer_reward_screen(&mut self) {
        let (screen, must_take) = self.outer_reward_screens.pop().unzip();
        self.reward_screen = screen;
        self.reward_screen_must_take = must_take.unwrap_or(false);
    }

    fn leave_reward_screen(&mut self) {
        // The screen under this one, if any (GH #1641), comes back once
        // whatever is still queued has been surfaced.
        self.pop_outer_reward_screen();
        self.phase = Phase::CardReward;
        self.advance_after_card_reward();
    }

    /// Open the reward screen over an event's or relic's own reward set
    /// (C# `RewardsCmd.OfferCustom` → `RewardsSet.Offer` → `NRewardsScreen`,
    /// GH #1641) on a [`crate::runstate::RunState::reward_screen`] run: the
    /// queued card rewards and potion rewards (`pending_rewards`, populated
    /// here in queue order, as `GenerateWithoutOffering` populates the list)
    /// and the queued relic rewards, sorted by `RewardsSetIndex`. A screen
    /// already open stays under it. Returns `true` iff a screen opened.
    ///
    /// Not while a combat room's set is being captured (that screen is
    /// [`Self::open_reward_screen`]'s) or a card pick is up. A direct potion
    /// procure (`PotionCmd.TryToProcure`) and a card removal are not set
    /// rewards here and stay queued.
    fn open_custom_reward_screen(&mut self) -> bool {
        use crate::runstate::{Reward, ScreenReward};
        if !self.run_state.reward_screen
            || self.run_state.reward_capture.is_some()
            || !self.card_reward_options.is_empty()
            || self.card_reward_bundles.is_some()
        {
            return false;
        }
        let queued = !self.run_state.relic_rewards.is_empty()
            || self.run_state.pending_rewards.iter().any(|r| match r {
                Reward::Card(_) => true,
                Reward::Potion(p) => !p.direct,
                _ => false,
            });
        if !queued {
            return false;
        }
        let mut items: Vec<ScreenReward> = Vec::new();
        let mut i = 0;
        while i < self.run_state.pending_rewards.len() {
            match &self.run_state.pending_rewards[i] {
                Reward::Card(_) => {
                    let Reward::Card(reward) = self.run_state.pending_rewards.remove(i) else {
                        unreachable!("matched above");
                    };
                    let slate = self.roll_card_reward_slate(reward);
                    if !slate.options.is_empty() {
                        items.push(ScreenReward::Card(slate));
                    }
                }
                Reward::Potion(p) if !p.direct => {
                    let kind = p.potion_kind;
                    self.run_state.pending_rewards.remove(i);
                    let kind = kind.or_else(|| {
                        self.callbacks
                            .roll_potion_reward_kind
                            .and_then(|f| f(&mut self.run_state))
                    });
                    if let Some(kind) = kind {
                        items.push(ScreenReward::Potion(kind));
                    }
                }
                _ => i += 1,
            }
        }
        items.extend(
            self.run_state
                .relic_rewards
                .drain(..)
                .map(|r| ScreenReward::Relic {
                    relic: r.relic_id,
                    is_wax: r.is_wax,
                }),
        );
        items.sort_by_key(ScreenReward::rewards_set_index);
        if items.is_empty() {
            self.run_state.reward_set_must_take = false;
            return false;
        }
        if let Some(outer) = self.reward_screen.take() {
            self.outer_reward_screens
                .push((outer, self.reward_screen_must_take));
        }
        self.reward_screen_must_take = std::mem::take(&mut self.run_state.reward_set_must_take);
        self.reward_screen = Some(
            items
                .into_iter()
                .enumerate()
                .map(|(index, reward)| RewardScreenEntry { index, reward })
                .collect(),
        );
        self.phase = Phase::Rewards;
        true
    }

    /// Take one reward off the screen: C# `Reward.OnSelect`, as the
    /// auto-collect path grants it.
    fn take_screen_reward(&mut self, reward: crate::runstate::ScreenReward) {
        use crate::runstate::ScreenReward;
        match reward {
            ScreenReward::Gold(amount) => self.run_state.gain_gold(amount),
            ScreenReward::Potion(kind) => {
                // A full belt parks the swap decision (or drops it), as the
                // host's `NotePotionRewardOutcome`.
                let _ = self.run_state.claim_potion_reward(kind);
            }
            ScreenReward::SpecialCard(card) => {
                self.run_state
                    .add_card_to_deck_with_hooks(card, crate::relic_effects::AddSource::Reward);
            }
            ScreenReward::Relic { relic, is_wax } => {
                if is_wax {
                    self.run_state.wax_relics.insert(relic);
                }
                self.obtain_screen_relic(relic);
            }
            ScreenReward::ChestRelic(relic) => {
                self.award_chest_relic_draw();
                self.obtain_screen_relic(relic);
            }
            ScreenReward::CardRemoval(count) => {
                // As `drain_pending_rewards` resolves a `CardRemovalReward`.
                if self.run_state.interactive_card_removal {
                    self.run_state.deck_pick_manual_confirm = true;
                }
                let _ = self.run_state.remove_cards_from_deck(count as usize);
            }
            ScreenReward::Card(reward) => {
                // `CardReward.OnSelect` opens its pick; a pick or a skip
                // comes back to the screen (`advance_after_card_reward`).
                let reroll_mode = match reward.for_room {
                    Some(r) => CardRewardRerollMode::ForRoom(r),
                    None => CardRewardRerollMode::NonCombat,
                };
                self.card_reward_options = reward.options;
                self.card_reward_upgraded = reward.upgraded;
                self.card_reward_enchantments = reward.enchantments;
                self.card_offer_choose_screen = false;
                self.card_offer_can_skip = true;
                self.card_reward_can_reroll = !self.card_reward_options.is_empty()
                    && self.run_state.owns_active_relic(crate::RelicId::Driftwood);
                self.card_reward_reroll_mode = (!self.card_reward_options.is_empty())
                    .then_some(reroll_mode);
                self.phase = Phase::CardReward;
                return;
            }
        }
        self.route_after_screen_take();
    }

    /// Obtain a relic taken off the reward screen. A card reward still on the
    /// screen hears its `RelicObtained` (`CardReward.OnRelicObtained`, so a
    /// taken egg upgrades its matching options); follow-up relic rewards are
    /// taken at once on a direct-grant host, as after any obtain.
    fn obtain_screen_relic(&mut self, relic: crate::RelicId) {
        let relics_before = self.run_state.relics.len();
        self.run_state.obtain_relic(relic);
        let new_eggs: Vec<crate::RelicId> = self
            .run_state
            .relics
            .get(relics_before..)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|id| {
                matches!(
                    id,
                    crate::RelicId::FrozenEgg
                        | crate::RelicId::MoltenEgg
                        | crate::RelicId::ToxicEgg
                )
            })
            .collect();
        if !new_eggs.is_empty() {
            let mut screen = self.reward_screen.take();
            for entry in screen.iter_mut().flatten() {
                if let crate::runstate::ScreenReward::Card(reward) = &mut entry.reward {
                    if let Some(upgraded) =
                        self.eggs_over_slate(&new_eggs, &reward.options, &reward.upgraded)
                    {
                        reward.upgraded = upgraded;
                    }
                }
            }
            self.reward_screen = screen;
        }
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
    }

    /// After a take: surface whatever it queued (a relic's follow-up rewards
    /// or card select; a deck pick preempts on its own), else back to the
    /// screen, or on once it is empty.
    fn route_after_screen_take(&mut self) {
        let opened_card_reward = self.drain_pending_rewards();
        if opened_card_reward
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
            || !self.run_state.pending_bundles.is_empty()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        } else if self.reward_screen.is_some() {
            self.phase = Phase::Rewards;
        } else {
            self.leave_reward_screen();
        }
    }

    /// The open reward screen (GH #1620): the rewards not yet taken or
    /// skipped, in screen order. `None` unless a
    /// [`crate::runstate::RunState::reward_screen`] run has one open (it
    /// stays `Some` while a reward taken off it is being resolved).
    #[must_use]
    pub fn reward_screen(&self) -> Option<&[RewardScreenEntry]> {
        self.reward_screen.as_deref()
    }

    fn do_relic_reward_skip(&mut self) -> ActionResult {
        let _ = self.run_state.relic_rewards.pop();
        self.advance_after_card_reward();
        ActionResult::Advanced
    }

    /// Materialize the otherwise write-only `pending_rewards` queue
    /// (bead `sts2-rs-01o`). Drains every [`Reward::Potion`] sentinel
    /// into the run-level potion belt (rolling a random kind via
    /// `roll_potion_reward_kind` when the sentinel carries none), and —
    /// if no card-reward offering is already open — pops one queued
    /// [`Reward::Card`] sentinel and fills `card_reward_options` via
    /// `generate_card_reward_options`.
    ///
    /// Returns `true` iff a card-reward offering was opened, so the
    /// caller can route to [`Phase::CardReward`]. Potion drains resolve
    /// immediately and never block this drain — though on a full belt
    /// under `interactive_potion_swap` the potion parks on
    /// `pending_potion_swaps`, whose `PotionSwap` decision preempts the
    /// action surface afterwards (GH #252). Other [`Reward`] variants
    /// (Gold / Relic / UpgradeCards / EnchantCards) are left in place —
    /// they have their own surfaces or are not yet routed through this
    /// queue.
    ///
    /// Before this, relics and events that pushed `Reward::Card` /
    /// `Reward::Potion` onto `pending_rewards` (Lost Coffer, Orrery,
    /// PhialHolster, BrainLeech, Overgrowth, …) silently granted
    /// nothing: nothing in the run loop ever read the queue.
    ///
    /// [`Reward::Potion`]: crate::runstate::Reward::Potion
    /// [`Reward::Card`]: crate::runstate::Reward::Card
    /// [`Reward`]: crate::runstate::Reward
    fn drain_pending_rewards(&mut self) -> bool {
        use crate::runstate::Reward;
        // A reward-screen run (GH #1641): an event's or relic's own set waits
        // on the screen instead.
        if self.open_custom_reward_screen() {
            return true;
        }
        // Walk the queue IN ORDER: C# `RewardsCmd.OfferCustom` populates the
        // offered rewards in list order, so a `[Card, Potion]` queue (Lost
        // Coffer) must consume the Rewards stream as [card rolls, potion
        // rolls] — resolving all potions first shifted every card pick (RP0:
        // Rust offered Bully where C# offered PommelStrike). The first Card
        // sentinel surfaces inline (rolling its options right here, in queue
        // position); processing stops at a SECOND Card sentinel, whose rolls
        // belong to a later drain.
        let mut opened = false;
        let mut i = 0;
        while i < self.run_state.pending_rewards.len() {
            // Copy the resolvable payload out before mutating — the branches
            // carry `Copy` data, so this ends the immutable borrow cleanly.
            enum Resolve {
                Potion(Option<crate::potions::PotionKind>, bool),
                RemoveCard(u32),
                SurfaceCard(
                    Vec<crate::cards::CardId>,
                    Vec<bool>,
                    Vec<crate::cards::CardEnchantments>,
                    Option<crate::runstate::RoomType>,
                ),
            }
            // A card removal waits until every card reward is taken: the C#
            // harness offers the room's CardRewards in set order first and
            // only then its queued CardRemovalRewards (RunSimulator.cs
            // `OfferNextCardRemovalReward`). The real game lets the player
            // claim in any order, so this is a convention; matching it keeps
            // Forbidden Grimoire's removal after a later WhiteStar card
            // reward (loadout Necrobinder 1017).
            let card_reward_pending = opened
                || !self.card_reward_options.is_empty()
                || self
                    .run_state
                    .pending_rewards
                    .iter()
                    .any(|r| matches!(r, Reward::Card(_)));
            let queued = match &self.run_state.pending_rewards[i] {
                Reward::Potion(reward) => Some(Resolve::Potion(reward.potion_kind, reward.direct)),
                Reward::RemoveCard { .. } if card_reward_pending => None,
                Reward::RemoveCard { count } => Some(Resolve::RemoveCard(*count)),
                Reward::Card(reward) if self.card_reward_options.is_empty() && !opened => {
                    // Pre-resolved options (C# `OfferCustom` with an
                    // already-populated CardReward — BrainLeech's
                    // colorless 3) surface verbatim; an empty sentinel
                    // rolls at queue position below.
                    Some(Resolve::SurfaceCard(
                        reward.options.clone(),
                        reward.upgraded.clone(),
                        reward.enchantments.clone(),
                        reward.for_room,
                    ))
                }
                Reward::Card(_) => break, // later drain rolls this one
                _ => None,
            };
            let Some(resolve) = queued else {
                i += 1;
                continue;
            };
            self.run_state.pending_rewards.remove(i);
            match resolve {
                Resolve::Potion(kind_opt, direct) => {
                    let kind = kind_opt.or_else(|| {
                        self.callbacks
                            .roll_potion_reward_kind
                            .and_then(|f| f(&mut self.run_state))
                    });
                    if let Some(kind) = kind {
                        if direct {
                            // A direct procure has no reward screen to keep
                            // it claimable: a full belt drops it (GH #1069).
                            let _ = self.run_state.claim_direct_potion(kind);
                        } else {
                            // Full belt: queue an interactive swap or count
                            // the drop — never silently evaporate (GH #252).
                            let _ = self.run_state.claim_potion_reward(kind);
                        }
                    }
                }
                Resolve::RemoveCard(count) => {
                    // Interactive hosts queue `count` deck picks
                    // (`pending_deck_removals`); parity mode auto-removes
                    // `count` from the deck front. Either way this is the
                    // `CardRemovalReward.OnSelect` → `DoLocalCardRemoval` analog.
                    // `DoUnsyncedCardRemoval` asks for manual confirmation
                    // (`RewardSynchronizer.cs:326`). Doors of Light and Dark's
                    // dark door also routes here although its C# is a plain
                    // `FromDeckForRemoval(1)`; it differs only on a 1-card deck.
                    if self.run_state.interactive_card_removal {
                        self.run_state.deck_pick_manual_confirm = true;
                    }
                    let _ = self.run_state.remove_cards_from_deck(count as usize);
                }
                Resolve::SurfaceCard(pre_resolved, pre_upgraded, pre_enchantments, for_room) => {
                    let reroll_mode = match for_room {
                        Some(r) => CardRewardRerollMode::ForRoom(r),
                        None => CardRewardRerollMode::NonCombat,
                    };
                    let slate = self.roll_card_reward_slate(crate::runstate::CardReward {
                        options: pre_resolved,
                        upgraded: pre_upgraded,
                        enchantments: pre_enchantments,
                        for_room,
                    });
                    self.card_reward_options = slate.options;
                    self.card_reward_upgraded = slate.upgraded;
                    self.card_reward_enchantments = slate.enchantments;
                    self.card_offer_choose_screen = false;
                    self.card_offer_can_skip = true;
                    self.card_reward_can_reroll = !self.card_reward_options.is_empty()
                        && self.run_state.owns_active_relic(crate::RelicId::Driftwood);
                    self.card_reward_reroll_mode = (!self.card_reward_options.is_empty())
                        .then_some(reroll_mode);
                    opened = true;
                }
            }
            // Do not advance `i`: the vector shifted left.
        }
        opened
    }

    /// The options a queued [`crate::runstate::CardReward`] offers once it is
    /// populated (C# `CardReward.Populate`), with their upgrade flags and
    /// enchantments in [`crate::runstate::CardReward::options`] order.
    fn roll_card_reward_slate(
        &mut self,
        reward: crate::runstate::CardReward,
    ) -> crate::runstate::CardReward {
        let crate::runstate::CardReward {
            options: pre_resolved,
            upgraded: pre_upgraded,
            enchantments: pre_enchantments,
            for_room,
        } = reward;
        let room_roll = for_room
            .filter(|_| pre_resolved.is_empty())
            .and_then(|room| {
                self.callbacks
                    .roll_hook_card_reward
                    .map(|f| f(&mut self.run_state, room))
            });
        if let Some(reward) = room_roll {
            // `CardCreationOptions.ForRoom(player, room)` (Dream
            // Catcher's rest-heal card): an `Encounter`-source roll with
            // the room's odds, like Prayer Wheel's.
            return crate::runstate::CardReward {
                options: reward.options,
                upgraded: reward.upgraded,
                enchantments: reward.enchantments,
                for_room: None,
            };
        }
        if pre_resolved.is_empty() {
            // Non-combat (`CardCreationSource.Other`) reward: roll BASE
            // odds, NOT the pity-updating combat roller. These sentinels
            // (Lost Coffer, Orrery, event card grants) must not mutate the
            // run pity counter — doing so over-accumulated the offset and
            // flipped a later combat reward's rarity (PARITY132). Falls back
            // to the pity roller only if the base-odds callback is unwired.
            let roller = self
                .callbacks
                .generate_noncombat_card_reward_options
                .or(self.callbacks.generate_card_reward_options);
            let options = roller.map(|f| f(&mut self.run_state)).unwrap_or_default();
            return crate::runstate::CardReward {
                options,
                upgraded: std::mem::take(&mut self.run_state.card_reward_upgraded_flags),
                enchantments: std::mem::take(&mut self.run_state.card_reward_enchantments),
                for_room: None,
            };
        }
        // Empty flags unless the caller built the reward with
        // `CardReward::from_cards` (v0.111.0 BrainLeech Rip, CrystalSphere,
        // …): the offered upgrade flags and relic-stamped enchantments
        // (FresnelLens / Glitter / WingCharm) travel to the pick. GH #806.
        crate::runstate::CardReward {
            options: pre_resolved,
            upgraded: pre_upgraded,
            enchantments: pre_enchantments,
            for_room: None,
        }
    }

    /// Move a pending Scroll Boxes bundle choice (`run_state.pending_bundles`)
    /// into the `card_reward_bundles` marker, surfacing it through the normal
    /// `Phase::CardReward` fan-out as a pick-1-of-N-packs (no skip). Returns
    /// `true` iff a bundle offering was opened. No-op when a card/bundle
    /// offering is already up or no bundle is pending.
    fn surface_pending_bundle(&mut self) -> bool {
        if !self.card_reward_options.is_empty() || self.card_reward_bundles.is_some() {
            return false;
        }
        if self.run_state.pending_bundles.is_empty() {
            return false;
        }
        let bundles = std::mem::take(&mut self.run_state.pending_bundles);
        // One representative card per pack keeps `card_reward_options`
        // non-empty (so the phase stays CardReward and the fan-out yields one
        // pick per pack); `do_card_reward_pick` reads `card_reward_bundles`,
        // never these representatives.
        self.card_reward_options = bundles.iter().filter_map(|b| b.first().copied()).collect();
        self.card_reward_upgraded.clear();
        self.card_reward_enchantments.clear();
        self.card_reward_can_reroll = false;
        self.card_reward_reroll_mode = None;
        self.card_reward_bundles = Some(bundles);
        true
    }

    fn advance_after_card_reward(&mut self) {
        if !self.card_reward_options.is_empty() {
            return;
        }
        // A reward-screen run (GH #1641): a queued custom set (relics only
        // included) opens its screen.
        if self.open_custom_reward_screen() {
            return;
        }
        if !self.run_state.relic_rewards.is_empty() {
            // Stay in CardReward; the caller picks PickRelicReward/SkipRelic next.
            return;
        }
        // Drain any pending custom card-select (HeftyTablet's 3-Rare /
        // LeadPaperweight's 2-Colorless offer) once the relic-reward queue
        // is empty. Moving its options into `card_reward_options` surfaces
        // the choice through the normal PickCardReward fan-out (skip is
        // always offered, matching C# `canSkip: true`); the
        // `card_offer_choose_screen` marker lets the Python backend emit it
        // as a `card_select` decision (C# `FromChooseACardScreen` headless
        // shape, min 0 / max 1) instead of `card_reward`. Any `post_add`
        // cards (HeftyTablet's Injury) land when the screen resolves —
        // AFTER the chosen card, matching C#'s single
        // `CardPileCmd.Add([chosen?, Injury], Deck)`. The standard
        // post-combat reward is callback-generated and never touches this
        // queue, so the two never collide.
        if !self.run_state.pending_card_selects.is_empty() {
            let select = self.run_state.pending_card_selects.remove(0);
            self.card_reward_options = select.options;
            // Carry the per-option offered-upgrade flags so `do_card_reward_pick`
            // grants the picked card with its offered upgrade state. For
            // SilverCrucible-modified slates (BrainLeech ShareKnowledge routed
            // through `offer_card_reward`) every upgradable option is offered
            // upgraded (C# `SilverCrucible.TryModifyCardRewardOptionsLate`);
            // for the bare-id callers (HeftyTablet, shop-event) these are
            // all-false. Replaces the prior unconditional `.clear()`, which
            // always granted unupgraded.
            self.card_reward_upgraded = select.upgraded;
            self.card_reward_enchantments = select.enchantments;
            self.card_offer_choose_screen = true;
            self.pending_choose_screen_post_add = select.post_add;
            self.card_offer_can_skip = select.can_skip;
            self.card_reward_can_reroll = false;
            self.card_reward_reroll_mode = None;
            // Stay in CardReward — get_available_actions now fans out the
            // option picks.
            return;
        }
        // Bead `sts2-rs-01o`: materialize any reward sentinels left on
        // `pending_rewards` (Lost Coffer / Orrery / event card+potion
        // grants). Potions drain into the belt; a queued card opens a
        // fresh offering and keeps us in CardReward.
        if self.drain_pending_rewards() {
            return;
        }
        // Scroll Boxes: surface the pending bundle pick (pick 1 of N packs).
        if self.surface_pending_bundle() {
            return;
        }
        // Card/relic-reward queues are now drained — a relic grant that opened
        // an offering (a NeowsBones-granted ArcaneScroll / LostCoffer) has
        // settled, so append any curse it deferred. No-op unless the deck-pick
        // queues are also clear; safe regardless. See
        // `drain_post_pick_deck_cards_if_settled`.
        self.drain_post_pick_relic_grants_if_settled();
        self.drain_post_pick_deck_cards_if_settled();
        // A deferred relic grant (NeowsBones → LostCoffer-then-HeftyTablet)
        // just fired its `after_obtained`, which may have queued an
        // interactive card select (HeftyTablet's 3-Rare choice + post_add
        // Injury) or a follow-up reward. Surface it now instead of falling
        // through to the map — mirroring `settle_after_deck_pick`'s tail.
        // Without this, the card-reward-first defer path (LostCoffer's card
        // pick resolves and re-enters here with `pending_card_selects` still
        // empty at line ~2284, THEN the drain above grants HeftyTablet and
        // queues its select) strands the just-queued select and drops the
        // Injury (C# `HeftyTablet.cs:32-38` adds `[chosen?, Injury]` to the
        // Deck only after the surfaced `FromChooseACardScreen` resolves).
        // Recursion terminates: the inner call hits the
        // `pending_card_selects` branch, moves the options into
        // `card_reward_options`, and returns; any further inner drain is a
        // no-op because `grant_batch_settled()` is false while
        // `card_reward_options` is non-empty. The `return` keeps the
        // boss/map fall-through from running once a select is surfaced.
        //
        // A deferred Scroll Boxes (NeowsBones' 2nd relic after Kaleidoscope's
        // card rewards) queues its pack choice on `pending_bundles`; C# awaits
        // it inside the same `RewardsSet.Offer()` (`NeowsBones.cs:40-44`), so
        // it surfaces here too (parity seed 6104 v0.107.1, all characters).
        if !self.run_state.pending_card_selects.is_empty()
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_bundles.is_empty()
            || self.drain_pending_rewards()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
            return;
        }
        // A reward taken off the open reward screen (a card pick, what a relic
        // queued) has resolved: back to the screen (GH #1620), or to the one
        // under it once that screen is done (GH #1641).
        if self.reward_screen.is_none() {
            self.pop_outer_reward_screen();
        }
        if self.reward_screen.is_some() {
            self.phase = Phase::Rewards;
            return;
        }
        // Fall-through reached ONLY when nothing above re-entered: the reward
        // queues drained without surfacing a fresh card/relic select. A
        // chained POTION reward (PhialHolster's 2 procured potions, queued on
        // `pending_rewards` by its `AfterObtained`) drains into the belt as a
        // side effect of the `drain_pending_rewards()` call above WITHOUT
        // returning a Card sentinel — so none of the three `||` conditions
        // fire and we never recurse. That side-effect drain is exactly what
        // settles the grant batch: with PhialHolster's potions cleared,
        // `pending_rewards` is empty, the last owed Neow relic is in, and
        // `card_reward_options`/`relic_rewards` are empty, so
        // `grant_batch_settled()` finally becomes true. Roll the deferred
        // NeowsBones curse NOW — matching C# `NeowsBones.cs:45-54`, which adds
        // the curse via `Rng.Niche.NextItem` strictly AFTER
        // `await RewardsSet().Offer()` returns (i.e. after BOTH granted Neow
        // relics' `AfterObtained` — including PhialHolster's potion procure —
        // settle). Without this the curse stays stranded and the deck is
        // off-by-one (parity neow_deck_size_minus1). Idempotent/safe: the
        // drain returns immediately when no curse/post-pick-card is pending
        // (the normal no-defer path), and the curse count is consumed via
        // `std::mem::take`, so it can never double-roll. This runs only on the
        // non-recursing fall-through, so it cannot perturb the recursion path
        // (which `return`s above) nor the already-passing chained-RELIC defer
        // case (A5P41 SmallCapsule).
        self.drain_post_pick_deck_cards_if_settled();
        // Rewards offered by an intermediate event page have drained: back to
        // the event for its next page (see `route_mid_event_rewards`).
        if std::mem::take(&mut self.resume_event_after_rewards) {
            self.phase = Phase::Event;
            return;
        }
        // C# `RestockAfterPurchase` follows the whole purchase, the relic's
        // `RewardsCmd.OfferCustom` included, so TheCourier's `RollRarity`
        // reads `Rewards` after every card roll (see `do_shop_buy_relic`).
        if let Some(slot) = self.resume_shop_after_rewards.take() {
            self.restock_slot_if_courier(slot);
            self.phase = Phase::Shop;
            return;
        }
        if std::mem::take(&mut self.resume_rest_site_after_rewards) {
            self.phase = Phase::RestSite;
            return;
        }
        // Boss combat: after the card reward resolves, roll and surface the
        // boss-relic / next-act Ancient choice (C# shows the card reward
        // first, then the relic — the boss `RewardsSet` carries no relic;
        // `RewardsSet.cs:181-185`). The offers are rolled HERE, not at
        // boss-win: C# generates them when the Ancient event starts
        // (`EventModel.cs:242-267`, both builds), so the deck they read —
        // Tanx's `Instinct.CanEnchant` count (`Tanx.cs:136-141`), Pael's
        // Goopy / removable counts (`Pael.cs:157-172`) — already holds the
        // boss card-reward pick. The roll uses the Ancient's own per-event
        // RNG (`RunState::roll_boss_relic_offers`), so no shared stream
        // moves. `boss_relic_options` is only ever non-empty in this window
        // (cleared on `do_boss_relic_pick`), so this never fires for a
        // normal/elite card reward. The act advances only AFTER the relic is
        // picked (`do_boss_relic_pick` → `advance_boss_act`), so the
        // `pending_boss_act_advance` flag stays set here. GH #25 + bead
        // `sts2-rs-jenwp`.
        //
        // Bead `sts2-rs-7ufeb`: an empty pool (pool exhaustion / content
        // gap) leaves `boss_relic_options` empty and falls through to
        // `advance_boss_act` below — no softlock on a zero-action
        // `BossRelic` screen.
        //
        // The roll also waits for any interactive deck pick the boss
        // `RewardsSet` opened (Forbidden Grimoire's `CardRemovalReward`):
        // C# starts the Ancient only after the whole set resolves, so Tanx /
        // Pael read the post-removal deck (parity Necrobinder 6125 v0.111.0).
        // `settle_after_deck_pick` re-enters here once the picks drain.
        if self.pending_run_win {
            // The final boss's reward set: wait for its interactive picks,
            // then the run is won.
            if self.deck_pick_pending() {
                self.phase = Phase::CardReward;
                return;
            }
            self.pending_run_win = false;
            self.stamp_run_won();
            return;
        }
        if self.pending_boss_act_advance
            && self.boss_relic_options.is_empty()
            && self.deck_pick_pending()
        {
            self.phase = Phase::CardReward;
            return;
        }
        if self.pending_boss_act_advance && self.boss_relic_options.is_empty() {
            // Dread: the next act is entered, and `AfterActEntered` adds its
            // Ascender's Bane, BEFORE that act's Ancient starts
            // (`Runs/RunManager.cs:1462-1491`), so the offers below are
            // rolled over a deck that holds it (GH #1346).
            if !self.dread_act_entry_done {
                self.dread_after_act_entered();
                self.dread_act_entry_done = true;
            }
            if let Some(gen) = self.callbacks.generate_boss_relic_pool {
                self.boss_relic_options = gen(&mut self.run_state);
            }
        }
        if !self.boss_relic_options.is_empty() {
            // Apply the `Rewards`-stream side effect of presenting the
            // next-act Ancient's options (C# `GenerateInitialOptions` runs the
            // per-relic `SetupForPlayer` here). Only `DustyTome.SetupForPlayer`
            // touches RNG — one `Rewards` read whenever DustyTome is offered.
            // This must fire AFTER the boss reward's gold/potion/card reads
            // (already drained above) and BEFORE the relic pick, so the shared
            // `Rewards` cursor stays read-for-read aligned with C#.
            // The Ancient event heals when it STARTS
            // (`AncientEventModel.BeforeEventStarted`,
            // `AncientEventModel.cs:172-193`, same in both builds), before
            // `GenerateInitialOptions`: the player is already healed on this
            // screen, not only after the pick. `advance_boss_act` skips its
            // own heal then.
            let entering_ancient = !self.ancient_heal_done;
            if entering_ancient {
                let _ = self.run_state.apply_ancient_event_heal();
                self.ancient_heal_done = true;
            }
            if let Some(setup) = self.callbacks.setup_boss_relic_ancient {
                setup(&mut self.run_state, &self.boss_relic_options);
            }
            // The Ancient is an EventRoom: `EventRoom.EnterInternal`
            // (`EventRoom.cs:81`, both builds) fires `Hook.AfterRoomEntered`
            // after `BeginEvent` (heal + option roll) — MawBank pays out here.
            if entering_ancient {
                self.fire_ancient_room_entered();
            }
            self.phase = Phase::BossRelic;
            return;
        }
        // Boss with an EMPTY relic pool (content gap / exhaustion): the relic
        // screen is skipped, so advance into the next act now that the boss's
        // card reward has drained. Consumes the flag so a later (non-boss)
        // card reward doesn't re-trigger it. Bead `sts2-rs-jenwp`.
        if std::mem::take(&mut self.pending_boss_act_advance) {
            self.advance_boss_act();
        }
        // Nothing left — back to map (or, in Blitz, to the merchant or the
        // chest whose reward screen just drained).
        self.phase = self.blitz_room_phase();
    }

    fn do_boss_relic_pick(&mut self, idx: usize) -> ActionResult {
        if idx >= self.boss_relic_options.len() {
            return ActionResult::InvalidForPhase;
        }
        let relic = self.boss_relic_options[idx];
        self.boss_relic_options.clear();
        // ADVANCE THE ACT *BEFORE* GRANTING THE BOSS RELIC. C# obtains the
        // boss relic via the NEW act's opening Ancient event: `EnterNextAct`
        // → `EnterAct(CurrentActIndex + 1)` → `SetActInternal`
        // (`RunManager.cs:987/1003/1041`) sets `CurrentActIndex` to the new
        // act, runs `AfterActEntered` + the Ancient-entry heal, THEN the
        // Ancient event grants the relic and fires its `AfterObtained`. So a
        // boss relic is obtained while `CurrentActIndex` already names the new
        // act. This matters for act-snapshot relics — FurCoat, GoldenCompass,
        // SpoilsMap — whose `AfterObtained` records `CurrentActIndex` and which
        // are active only while `CurrentActIndex == snapshot` (e.g.
        // `FurCoat.after_obtained` latches the obtain act, granting its bonus
        // only in that act). Dispatching the obtain BEFORE the advance
        // snapshotted the OLD act, so the relic was dead the instant we landed
        // in the act where C# considers it obtained (a Regent A5 run-parity
        // divergence found by the first C#-oracle ascension sweep).
        // (PumpkinCandle was in this family under v0.103.2 but its v0.107.1
        // redesign replaced the act gate with a decaying KindleCount.)
        // The map regen + Ancient heal in `advance_boss_act` likewise precede
        // the relic obtain in C# (heal-to-full, then boss relic). Consumes the
        // `pending_boss_act_advance` flag set in the Boss win branch
        // (bead `sts2-rs-jenwp`).
        let _ = std::mem::take(&mut self.pending_boss_act_advance);
        self.advance_boss_act();
        self.run_state.relics.push(relic);
        self.run_state.last_obtained_relic = Some(relic);
        // Bead `sts2-rs-wt4w1`: fire the on-obtain channel so boss-relic
        // `after_obtained` listeners apply (matches the shop path, which
        // dispatches eagerly) — now with the act already advanced, matching C#.
        let _ = crate::run_effects::dispatch_after_obtained(&mut self.run_state);
        // An Ancient-rarity boss relic with an upon-pickup effect can QUEUE
        // follow-up relic rewards rather than just mutating run state — Toy Box
        // (`ToyBox.AfterObtained`, ToyBox.cs:87-97) pulls 4 wax relics via
        // `RewardsCmd.OfferCustom` (relic-queue pull, act-independent). The
        // boss pick has no later card-reward drain step before the map, so
        // those queued `relic_rewards` would be stranded (the player silently
        // loses them). C# auto-collects them on obtain (the headless grants all
        // four "from relic reward"), so drain the queue directly here to match.
        // No-op for the common case where the picked relic queues nothing.
        let _ = self.run_state.drain_relic_rewards_directly();
        // An Ancient-rarity boss relic can ALSO queue follow-up CARD rewards
        // via `RewardsCmd.OfferCustom` — Glass Eye's `AfterObtained`
        // (`GlassEye.cs:15-33`) builds 5 `CardReward`s (Common, Common,
        // Uncommon, Uncommon, Rare; each pick-1-of-3) and offers them. The C#
        // headless surfaces these as real interactive card-reward decisions
        // (the auto-collect short-circuit covers Gold/Relic/Potion only, NOT
        // Card; `RunSimulator.cs:3102-3115`), with the act already advanced
        // (probe shows act=2 alongside the card reward). So drain the
        // card/potion queue exactly like the treasure-relic path
        // (`do_relic_reward_pick`, run_manager.rs ~1573) and, if a card
        // offering opened, route to `Phase::CardReward` instead of straight to
        // the map. No-op for the common case (e.g. Toy Box, drained above as
        // `relic_rewards`) where the picked relic queued no card rewards.
        let opened_card_reward = self.drain_pending_rewards();
        if opened_card_reward
            || !self.run_state.relic_rewards.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        } else {
            self.phase = Phase::MapChoice;
        }
        ActionResult::Advanced
    }

    /// Advance from a just-cleared boss room into the next act: bump the
    /// act index, carry run state forward, regenerate the Act-N+1 map, and
    /// pre-roll that act's boss. Split out of [`Self::do_boss_relic_pick`]
    /// (bead `sts2-rs-el3lx`) so the boss's standard combat reward (gold +
    /// card, bead `sts2-rs-jenwp`) can drain BEFORE the act advances —
    /// `advance_after_card_reward` calls this once `pending_boss_act_advance`
    /// is set and every boss reward is claimed.
    ///
    /// Without the act-advance, `current_act_map` stays pinned to Act-1 and
    /// `next_map_children_cols` / `do_map_move` read a stale map whose nodes
    /// don't match the player's freshly-cleared boss coord. Mirrors Python
    /// `_on_boss_relic_picked` → `_advance_to_next_act` at
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:1331-1345`.
    fn advance_boss_act(&mut self) {
        let ancient_heal_done = std::mem::take(&mut self.ancient_heal_done);
        let dread_act_entry_done = std::mem::take(&mut self.dread_act_entry_done);
        if self.run_state.act_index < 3
            && self.run_state.current_room.map(|r| r.room_type)
                == Some(crate::runstate::RoomType::Boss)
        {
            self.run_state.advance_act();
            let new_act = self.run_state.act_index;
            self.carry_to_next_act();
            // Dread's act-entry bane, unless the Ancient screen's roll
            // already ran it. Before the Ancient's heal, as in C#
            // (`AfterActEntered`, then the Ancient event starts).
            if !dread_act_entry_done {
                self.dread_after_act_entered();
            }
            // Ancient-event entry heal (C# AncientEventModel.BeforeEventStarted):
            // the new act's Ancient event heals the player — to full at base
            // ascension, 80% of missing HP at A2 WearyTraveler. Mirror of the
            // same step in `advance_act_on_boss_kill`; this is the production
            // phase-machine act-advance path driven by `do_boss_relic_pick`.
            // Already applied if the Ancient screen opened (see
            // `ancient_heal_done`); the empty-pool path still heals here.
            if !ancient_heal_done {
                let _ = self.run_state.apply_ancient_event_heal();
            }
            // Each act opens with its Ancient event room (the "boss relic"
            // Ancient for acts 2/3). C# `MarkRoomVisited`s that RoomType.Event
            // room on entry (`RunManager.cs:901-903` — CurrentRoomCount==1 →
            // `RoomSet.MarkVisited(Event)` → `eventsVisited++`,
            // `RoomSet.cs:92-93`), so the NEW act's event-pool cursor is 1
            // before any pool event is pulled. WITHOUT this bump the act-2/3
            // first event is pulled from pool slot 0 instead of 1, serving the
            // wrong event (cascading gold/relic/phase divergences). The sibling
            // `advance_act_on_boss_kill` (3219-3221) and the act-1 Neow path
            // (`with_neow_start`, ~836) already do this; this LIVE
            // phase-machine path had drifted and omitted it (sts2-rs-RP19).
            if let Some(act) = self.run_state.acts.get_mut(usize::from(new_act) - 1) {
                act.events_visited += 1;
            }
            // Per-act map length: acts shrink (C# `ActModel.BaseNumberOfRooms`
            // 15/14/13 for acts 1/2/3 → `StandardActMap._mapLength = rooms + 1`,
            // boss at rows 16/15/14). Source the NEW act's `num_rooms` instead
            // of a hardcoded 15 (which built a too-tall act-2/3 map with the
            // boss one row low); mirrors `RunState::generate_map` / `act_map_for`.
            let num_rooms = self
                .run_state
                .acts
                .get(usize::from(new_act).saturating_sub(1))
                .map_or(crate::acts::DEFAULT_ACT_NUM_ROOMS, |a| {
                    i32::from(a.num_rooms)
                });
            let act_idx_rng_arg = i32::from(new_act).saturating_sub(1);
            let act_idx_gen = i32::from(new_act);
            // A1 SwarmingElites must reach EVERY act's map, not just act
            // 1 — C# `MapPointTypeCounts.NumOfElites` reads the live
            // ascension on each `StandardActMap` build
            // (`MapPointTypeCounts.cs:15`). This seam previously passed a
            // hardcoded 0, so acts 2/3 dropped back to 5 elites at A1+.
            // Fixed per the 2026-06-12 ascension audit (sts2-rs-40ikw.2).
            let ascension_level = self.run_state.map_ascension();
            let mut act_map = if let Some(blitz) = self.run_state.blitz_act_map(new_act) {
                blitz
            } else {
                let rng = self.run_state.rng.map_rng(act_idx_rng_arg);
                let mut act_map = crate::map_generator::generate_act_map_for(
                    self.run_state.game_version,
                    num_rooms,
                    rng,
                    ascension_level,
                    false,
                    act_idx_gen,
                    None,
                );
                self.run_state.modify_generated_map(&mut act_map, new_act);
                act_map
            };
            // A10 DoubleBoss: the final act's map carries the second boss
            // node (C# threads `Act.HasSecondBoss` into the map ctor,
            // `StandardActMap.cs:96`). No RNG. Bead sts2-rs-40ikw.2.
            if self.run_state.has_double_boss && self.run_state.is_last_act() {
                act_map.attach_second_boss();
            }
            let _ = crate::run_effects::dispatch_after_act_entered(&mut self.run_state, new_act);
            self.run_state.current_act_map = Some(act_map);
            // No Ancient screen opened (empty pool): the Ancient room is still
            // entered, so fire its `AfterRoomEntered` here (EventRoom.cs:81).
            if !ancient_heal_done {
                self.fire_ancient_room_entered();
            }
            // Pre-roll the new act's boss now that the map is laid out
            // (same timing as the C# game). Mirrors the Act-1 invocation
            // wired in [`Self::with_content_callbacks`].
            if let Some(pre_roll) = self.callbacks.pre_roll_act_boss {
                pre_roll(&mut self.run_state);
            }
        }
    }

    /// Active shop inventory while [`Self::phase`] is [`Phase::Shop`].
    /// `None` outside Shop or when
    /// [`ContentCallbacks::generate_shop_inventory`] is not wired.
    /// Bead `sts2-rs-if6ry` (W3).
    #[must_use]
    pub const fn shop_inventory(&self) -> Option<&crate::shop::ShopInventory> {
        self.shop_inventory.as_ref()
    }

    /// Boss-relic offers currently visible to the player on the
    /// [`Phase::BossRelic`] choice screen, in the order
    /// `RunAction::PickBossRelic { idx }` indexes them. Empty outside
    /// `BossRelic` (cleared on the pick / on every act-advance).
    #[must_use]
    pub fn boss_relic_options(&self) -> &[crate::RelicId] {
        &self.boss_relic_options
    }

    /// After a successful merchant purchase, re-populate the just-bought
    /// slot when the player owns `TheCourier` (the only relic whose C#
    /// `ShouldRefillMerchantEntry` returns `true`). Re-rolls the slot's
    /// item + price on the run's `Shops`/`Rewards` streams via the
    /// content-layer [`ContentCallbacks::restock_shop_entry`], keeping
    /// the streams aligned with C# `RestockAfterPurchase` for any later
    /// shop visit. No-op without Courier or when the callback is unwired.
    /// Every completed purchase re-runs `UpdateEntry` on each stocked entry
    /// (MerchantInventory.cs:88,150), and a card entry's `UpdateEntry`
    /// re-runs `Hook.ModifyMerchantCardCreationResults` over its card
    /// (MerchantCardEntry.cs:96-110, both builds). Only a relic purchase
    /// can add a listener (an egg bought here upgrades the shown cards), so
    /// only that path calls this.
    fn reapply_merchant_card_hooks(&mut self) {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return;
        };
        for e in inv.cards.iter_mut().chain(inv.colorless_cards.iter_mut()) {
            if !crate::shop::is_shop_entry_available(e.price) {
                continue;
            }
            if let Some(card) = e.card.as_mut() {
                self.run_state
                    .modify_merchant_card_creation_results(card, e.is_colorless);
            }
        }
    }

    fn restock_slot_if_courier(&mut self, slot: crate::shop::ShopSlot) {
        // `Hook.ShouldRefillMerchantEntry` is asked only in a `MerchantRoom`
        // (`MerchantEntry.cs`): the Fake Merchant's slots stay bought.
        if !self
            .run_state
            .owns_active_relic(crate::relics::RelicId::TheCourier)
            || self
                .shop_inventory
                .as_ref()
                .is_some_and(|i| i.fake_merchant)
        {
            return;
        }
        let Some(restock) = self.callbacks.restock_shop_entry else {
            return;
        };
        let Some(inv) = self.shop_inventory.as_mut() else {
            return;
        };
        restock(&mut self.run_state, inv, slot);
    }

    /// `LordsParasol.AfterRoomEntered` → `PurchaseEverything` (decomp
    /// `LordsParasol.cs:21-112`, same logic in v0.107.1): on entering a
    /// merchant room, buy every stocked character card, then colorless card,
    /// then relic, then potion with `OnTryPurchaseWrapper(ignoreCost: true)`,
    /// then open a forced (`cancelable: false`), free card removal.
    ///
    /// Each free buy runs the same wrapper tail as an interactive one
    /// (`MerchantEntry.cs:81-93`): Courier's `ShouldRefillMerchantEntry`
    /// restock and `AfterItemPurchased` with `goldSpent == 0` (so MawBank
    /// does NOT latch). A full potion belt refuses the potion and leaves its
    /// slot stocked. A bought relic's `AfterObtained` resolves inside the
    /// loop: when it opens a pick (Kifuda's enchant, a reward screen) the
    /// walk parks in [`Self::parasol_resume`] and the remaining relics,
    /// potions and the removal wait for it, matching the C# await order.
    ///
    /// Not version-gated: v0.107.1's `LordsParasol.cs` is the same walk
    /// (only null-conditional UI calls and the `IsInProgress` removal guard
    /// differ).
    fn lords_parasol_purchase_everything(&mut self) {
        if !self
            .run_state
            .owns_active_relic(crate::relics::RelicId::LordsParasol)
        {
            return;
        }
        let Some(inv) = self.shop_inventory.as_ref() else {
            return;
        };
        let n_cards = inv.cards.len() + inv.colorless_cards.len();
        // Character row then colorless row — `buy_card`'s unified index
        // space is exactly that concatenation (`LordsParasol.cs:56-80`).
        // A card buy runs no interactive hook, so the row never suspends.
        for idx in 0..n_cards {
            let Some(inv) = self.shop_inventory.as_mut() else {
                return;
            };
            if crate::shop::buy_card_free(&mut self.run_state, inv, idx)
                == crate::shop::ShopPurchaseOutcome::Bought
            {
                self.restock_slot_if_courier(crate::shop::ShopSlot::Card(idx));
            }
        }
        self.run_lords_parasol_from(ParasolStep::Relic(0));
    }

    /// Continue `PurchaseEverything` at `step`: the relic row, the potion
    /// row, then the forced removal. Parks in [`Self::parasol_resume`] when
    /// a bought relic opens an interactive pick, as the C# `await` does.
    fn run_lords_parasol_from(&mut self, mut step: ParasolStep) {
        loop {
            let Some(inv) = self.shop_inventory.as_mut() else {
                return;
            };
            match step {
                ParasolStep::Relic(idx) if idx < inv.relics.len() => {
                    step = ParasolStep::Relic(idx + 1);
                    if crate::shop::buy_relic_free(&mut self.run_state, inv, idx)
                        != crate::shop::ShopPurchaseOutcome::Bought
                    {
                        continue;
                    }
                    let slot = crate::shop::ShopSlot::Relic(idx);
                    self.reapply_merchant_card_hooks();
                    let opened_card_reward = self.drain_pending_rewards();
                    if self.run_state.direct_event_relic_grant {
                        let _ = self.run_state.drain_relic_rewards_directly();
                    }
                    if opened_card_reward
                        || !self.run_state.relic_rewards.is_empty()
                        || !self.run_state.pending_card_selects.is_empty()
                    {
                        self.parasol_resume = Some(step);
                        self.resume_shop_after_rewards = Some(slot);
                        self.phase = Phase::CardReward;
                        self.advance_after_card_reward();
                        return;
                    }
                    self.restock_slot_if_courier(slot);
                    if !self.parasol_settled() {
                        // A deck pick (upgrade / transform / removal /
                        // enchant) preempts the action surface in place.
                        self.parasol_resume = Some(step);
                        return;
                    }
                }
                ParasolStep::Relic(_) => step = ParasolStep::Potion(0),
                ParasolStep::Potion(idx) if idx < inv.potions.len() => {
                    step = ParasolStep::Potion(idx + 1);
                    if crate::shop::buy_potion_free(&mut self.run_state, inv, idx)
                        == crate::shop::ShopPurchaseOutcome::Bought
                    {
                        self.restock_slot_if_courier(crate::shop::ShopSlot::Potion(idx));
                        self.drain_bought_potion();
                    }
                }
                ParasolStep::Potion(_) => {
                    self.queue_lords_parasol_removal();
                    return;
                }
            }
        }
    }

    /// True once nothing an auto-bought relic opened is still waiting on
    /// the player and the run is back in the merchant room.
    fn parasol_settled(&self) -> bool {
        self.phase == Phase::Shop
            && self.grant_batch_settled()
            && self.run_state.pending_card_grants.is_empty()
            && self.run_state.pending_potion_swaps.is_empty()
    }

    /// Resume a parked `PurchaseEverything` once its pick has settled.
    fn resume_lords_parasol_if_settled(&mut self) {
        if self.parasol_resume.is_none() || !self.parasol_settled() {
            return;
        }
        if let Some(step) = self.parasol_resume.take() {
            self.run_lords_parasol_from(step);
        }
    }

    /// The forced free removal closing `LordsParasol.PurchaseEverything`:
    /// `CardRemovalEntry.OnTryPurchaseWrapper(ignoreCost: true, cancelable:
    /// false)` → `DoMerchantCardRemoval(goldCost 0)` (`OneOffSynchronizer.cs:
    /// 87-101`), a mandatory `FromDeckForRemoval` pick that bumps
    /// `CardShopRemovalsUsed` and uses up the shop's removal slot. Skipped
    /// when the slot is already used (`MerchantCardRemovalEntry.cs:63-66`) or
    /// no card is removable (the select returns null: no bump).
    fn queue_lords_parasol_removal(&mut self) {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return;
        };
        if inv.removal_used || self.run_state.removal_offer_order().is_empty() {
            return;
        }
        // The count bump + slot use land before the pick resolves rather
        // than after; nothing can observe the gap, because the pending
        // removal preempts every other action.
        self.run_state.card_shop_removals_used =
            self.run_state.card_shop_removals_used.saturating_add(1);
        inv.removal_used = true;
        inv.removal_cost = crate::shop::card_removal_cost(
            self.run_state.card_shop_removals_used,
            self.run_state.shop_ascension(),
        );
        // `DoMerchantCardRemoval` asks for manual confirmation
        // (`OneOffSynchronizer.cs:91`).
        self.run_state.deck_pick_manual_confirm = true;
        self.run_state.pending_deck_removals += 1;
    }

    fn do_shop_buy_card(&mut self, idx: usize) -> ActionResult {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        match crate::shop::buy_card(&mut self.run_state, inv, idx) {
            crate::shop::ShopPurchaseOutcome::Bought => {
                self.restock_slot_if_courier(crate::shop::ShopSlot::Card(idx));
                ActionResult::Advanced
            }
            other => ActionResult::ShopPurchaseFailed(other),
        }
    }

    fn do_shop_buy_relic(&mut self, idx: usize) -> ActionResult {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        match crate::shop::buy_relic(&mut self.run_state, inv, idx) {
            crate::shop::ShopPurchaseOutcome::Bought => {
                self.reapply_merchant_card_hooks();
                // An upon-pickup `RewardsCmd.OfferCustom` (Cauldron's 5 potions,
                // `Cauldron.cs:33`; Orrery's card rewards) resolves inside the
                // purchase, while still in the shop. `after_obtained` only
                // queues them on `pending_rewards`; drain like
                // `do_shop_buy_potion`, and surface any pick through the
                // CardReward phase, coming back to the shop afterwards.
                // TheCourier restocks after all of it: C#
                // `MerchantRelicEntry.OnTryPurchase` awaits `RelicCmd.Obtain`
                // before `RestockAfterPurchase` rolls the new relic's rarity
                // off `Rewards`. The engine rolls each card reward as it
                // surfaces, so the restock waits for the screens to drain.
                let slot = crate::shop::ShopSlot::Relic(idx);
                let opened_card_reward = self.drain_pending_rewards();
                if self.run_state.direct_event_relic_grant {
                    let _ = self.run_state.drain_relic_rewards_directly();
                }
                if opened_card_reward
                    || !self.run_state.relic_rewards.is_empty()
                    || !self.run_state.pending_card_selects.is_empty()
                {
                    self.resume_shop_after_rewards = Some(slot);
                    self.phase = Phase::CardReward;
                    self.advance_after_card_reward();
                    return ActionResult::Advanced;
                }
                self.restock_slot_if_courier(slot);
                ActionResult::Advanced
            }
            other => ActionResult::ShopPurchaseFailed(other),
        }
    }

    /// Put a bought potion (queued by `buy_potion` as a `PotionReward`) on
    /// the belt. A purchase is no reward set, so it never opens a reward
    /// screen (GH #1641).
    fn drain_bought_potion(&mut self) {
        let screen = std::mem::replace(&mut self.run_state.reward_screen, false);
        self.drain_pending_rewards();
        self.run_state.reward_screen = screen;
    }

    fn do_shop_buy_potion(&mut self, idx: usize) -> ActionResult {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        match crate::shop::buy_potion(&mut self.run_state, inv, idx) {
            crate::shop::ShopPurchaseOutcome::Bought => {
                // `buy_potion` routes through `procure_potion`, which
                // queues the potion on `pending_rewards` rather than
                // adding it to the belt directly. Combat rewards drain
                // that queue at the reward screen, but a shop stays in
                // `Phase::Shop`, so without an explicit drain the bought
                // potion never reaches `run_state.potions` and the UI
                // shows nothing for it. Drain now so the held belt
                // reflects the purchase immediately (matching the Python
                // pin, where the potion is held the moment it's bought).
                //
                // Restock BEFORE the drain: C# `RestockAfterPurchase` runs
                // inside `OnTryPurchaseWrapper` right after the buy, and the
                // re-roll consumes `Shops` RNG while the pending-reward drain
                // is RNG-free — so the stream position stays C#-aligned.
                self.restock_slot_if_courier(crate::shop::ShopSlot::Potion(idx));
                self.drain_bought_potion();
                ActionResult::Advanced
            }
            // A full belt (or procure veto) is a graceful no-op in C#:
            // `MerchantPotionEntry.OnTryPurchase` returns `(false, 0)` —
            // no gold spent, slot stays stocked, the merchant room stays
            // open. Surface it as an accepted no-op so the run stays in
            // `Phase::Shop` rather than a hard failure (a failure would
            // read as an illegal action and break whole-run lockstep,
            // where C# accepts the click and simply does nothing).
            crate::shop::ShopPurchaseOutcome::PotionBeltFull => ActionResult::Advanced,
            other => ActionResult::ShopPurchaseFailed(other),
        }
    }

    fn do_shop_remove_card(&mut self, deck_idx: usize) -> ActionResult {
        let Some(inv) = self.shop_inventory.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        match crate::shop::purchase_card_removal(&mut self.run_state, inv, deck_idx) {
            crate::shop::PurchaseCardRemovalResult::Removed { .. } => ActionResult::Advanced,
            other => ActionResult::ShopRemoveCardFailed(other),
        }
    }

    /// Whether the rest site may be left now. C# enables Proceed once an
    /// option was taken (`NRestSiteRoom.AfterSelectingOptionAsync`, only
    /// reachable with `MiniatureTent`). `no_enabled_option` is a backstop
    /// that C# never needs: Heal is always generated, never disabled and
    /// never removed by a modify hook (`RestSiteOption.Generate`,
    /// `HealRestSiteOption` has no `IsEnabled` override; Midas only removes
    /// Smith), so an untouched rest site always has an enabled option. If the
    /// engine ever builds one without, leaving beats stranding the run.
    fn rest_site_can_leave(&self, no_enabled_option: bool) -> bool {
        !self.run_state.rest_site_taken.is_empty() || no_enabled_option
    }

    fn rest_site_has_enabled_option(&self) -> bool {
        self.run_state
            .rest_site_options()
            .iter()
            .any(crate::runstate::RestSiteOption::enabled)
    }

    fn do_rest_site_at(&mut self, idx: usize) -> ActionResult {
        let opts = self.run_state.rest_site_options();
        // A disabled option is unclickable in C# (`NRestSiteButton.cs:229`),
        // so it is rejected without consuming the rest site.
        if idx >= opts.len() || !opts[idx].enabled() {
            return ActionResult::InvalidForPhase;
        }
        let _ = self.do_rest_site_action(opts[idx]);
        // do_rest_site_action transitions to MapChoice on terminal outcomes.
        ActionResult::Advanced
    }

    /// Resolve the smith sub-state opened by a multi-card Smith pick.
    /// Pops the [`crate::ChoiceKind::CardSelect`] pending choice via
    /// [`crate::runstate::RunState::resolve_pending_card_choice`],
    /// upgrades the first matching un-upgraded master-deck entry, and
    /// transitions back to [`Phase::MapChoice`]. Mirrors the side
    /// effect of the single-card auto-resolve path inside
    /// `RunState::do_rest_site_action`.
    ///
    /// `idx` indexes the same options list that
    /// [`RunManager::get_available_actions`] enumerates while the
    /// smith pending choice is open. Returns
    /// [`ActionResult::InvalidForPhase`] when no pending choice is
    /// open, the choice is not a `CardSelect`, or `idx` is out of
    /// range.
    ///
    /// **Port pin:** the upgrade side effect mirrors Python
    /// `sts2-rl-agent@01c094d:sts2_env/run/rest_site.py:99-104`
    /// (`resolver=lambda selected: [player.upgrade_card_instance(c)
    /// for c in selected]` consumed by `request_deck_choice`) and C#
    /// `v0.103.2 MegaCrit.Sts2.Core.Entities.RestSite/SmithRestSiteOption.cs:69-72`
    /// (`foreach (CardModel item in _selection) CardCmd.Upgrade(item,
    /// CardPreviewStyle.None);`). The `Hook.AfterRestSiteSmith`
    /// listener-channel fan-out from the C# pin (line 73) is NOT
    /// invoked here yet — file a follow-up bead once a listener
    /// requires it (no production listener at the current pin).
    ///
    /// Bead `sts2-rs-5abnx` (W5b); pin headers added by
    /// `sts2-rs-z4qwd`.
    /// Resolve one pending interactive deck removal: drop the master-deck
    /// card at `idx` and decrement the pending count. Bounds-checked; only
    /// valid while [`crate::runstate::RunState::pending_deck_removals`] is
    /// `> 0` (the action surface guards this). When the count hits zero the
    /// run resumes the phase that granted the removing relic.
    fn do_remove_deck_card_at(&mut self, idx: usize) -> ActionResult {
        if self.run_state.pending_deck_removals == 0 {
            return ActionResult::InvalidForPhase;
        }
        // `idx` is a position in the C# `FromDeckForRemoval` offer order
        // (removable, curse-front), recomputed each call so a prior removal in
        // the same batch keeps earlier indices valid — map it to the raw
        // master-deck position before removing. Bead: deck-removal curse-front
        // parity (RP94 Necrobinder).
        let Some(&deck_idx) = self.run_state.removal_offer_order().get(idx) else {
            return ActionResult::InvalidForPhase;
        };
        let removed = self.run_state.master_deck.remove(deck_idx);
        if self.run_state.pending_removal_paels_tooth {
            // Removing a card leaves the rest of the offer in order, so `idx`
            // maps back to the batch's original offer by skipping every
            // earlier pick at or below it.
            let mut taken: Vec<usize> = self
                .run_state
                .pending_paels_tooth_picks
                .iter()
                .map(|&(orig, _)| orig)
                .collect();
            taken.sort_unstable();
            let mut orig = idx;
            for t in taken {
                if t <= orig {
                    orig += 1;
                }
            }
            self.run_state
                .pending_paels_tooth_picks
                .push((orig, removed));
        }
        self.run_state.pending_deck_removals -= 1;
        // Once the removal batch fully drains, append any cards a
        // "remove-then-add" event deferred (Wellspring Bathe → Guilty).
        // Deferring kept them out of the removal `card_select` pool so the
        // offering matched C#. Bead `sts2-rs-1hiht`.
        if self.run_state.pending_deck_removals == 0 {
            self.run_state.pending_removal_basic_tag = None;
            if std::mem::take(&mut self.run_state.pending_removal_paels_tooth) {
                // `PaelsTooth.AfterObtained` orders the picks by `Id.Entry`
                // (ordinal) before stashing them (`PaelsTooth.cs:83-88`). The
                // `OrderBy` is stable, so equal entries keep the selection
                // order — ascending offer order, as the selector returns them —
                // not the order this batch happened to be resolved in (the
                // workbench / RustGame drivers remove descending; Ironclad
                // seed 2081 stashed its Strikes reversed).
                let mut picks = std::mem::take(&mut self.run_state.pending_paels_tooth_picks);
                picks.sort_by_key(|&(orig, _)| orig);
                picks.sort_by(|(_, a), (_, b)| {
                    crate::cards::card_model_entry(a.card_id)
                        .cmp(crate::cards::card_model_entry(b.card_id))
                });
                self.run_state
                    .paels_tooth_stored
                    .extend(picks.into_iter().map(|(_, c)| c));
            }
            if !self.run_state.pending_post_removal_cards.is_empty() {
                // Each deferred card is a C# `CardPileCmd.Add(.., Deck)`
                // (`AddCurseToDeck` / `AddCursesToDeck`), so it runs the
                // deck-add hooks (GH #806).
                let cards = std::mem::take(&mut self.run_state.pending_post_removal_cards);
                self.run_state.add_cards_to_deck_with_hooks(
                    cards,
                    crate::relic_effects::AddSource::EventGain,
                );
            }
            // Apply any HP damage a "remove-then-damage" relic deferred
            // (PrecariousShears → Damage(16)). C# suspends on the removal pick
            // and damages only after it returns, so the HP drop must land here,
            // not at obtain. Bead `sts2-rs-1hiht`.
            let hp_loss = std::mem::take(&mut self.run_state.pending_post_removal_hp_loss);
            if hp_loss > 0 {
                let _ = self.run_state.lose_hp(hp_loss);
            }
            // v0.111.0 Cook: `GainMaxHp(5)` after its two removals
            // (decomp CookRestSiteOption.cs:58). Always 0 in v0.107.1.
            let max_hp_gain = std::mem::take(&mut self.run_state.pending_post_removal_max_hp_gain);
            if max_hp_gain > 0 {
                self.run_state.gain_max_hp(max_hp_gain);
            }
            // ZenWeaver: `LoseGold(cost)` after its removals (decomp
            // ZenWeaver.cs:72-73, both builds).
            let gold_loss = std::mem::take(&mut self.run_state.pending_post_removal_gold_loss);
            if gold_loss > 0 {
                self.run_state.gold = self.run_state.gold.saturating_sub(gold_loss);
            }
        }
        self.settle_after_deck_pick();
        ActionResult::Advanced
    }

    /// Resolve the FRONT pending full-belt potion-reward swap (GH #252).
    /// `Some(slot)` discards the held belt potion at `slot` and claims the
    /// pending reward potion in its place (C# `DiscardPotionGameAction`
    /// followed by re-selecting the TooFull `PotionReward`); `None`
    /// declines — the reward potion is lost and counted in
    /// [`crate::runstate::RunState::potions_overflow_dropped`] (C#: the
    /// reward screen is left with the potion unclaimed). Out-of-range
    /// slots are rejected. Only valid while
    /// [`crate::runstate::RunState::pending_potion_swaps`] is non-empty.
    fn do_potion_swap(&mut self, discard_slot: Option<usize>) -> ActionResult {
        if self.run_state.pending_potion_swaps.is_empty() {
            return ActionResult::InvalidForPhase;
        }
        if let Some(slot) = discard_slot {
            if slot >= self.run_state.potions.len() {
                return ActionResult::InvalidForPhase;
            }
            let kind = self.run_state.pending_potion_swaps.remove(0);
            self.run_state.potions[slot] = kind;
        } else {
            self.run_state.pending_potion_swaps.remove(0);
            self.run_state.potions_overflow_dropped += 1;
        }
        ActionResult::Advanced
    }

    /// Resolve one pending interactive deck upgrade. `idx` is the position
    /// within the NON-UPGRADED subset of the master deck (matching C#'s
    /// `FromDeckForUpgrade` `PendingOptions` index — the same value the
    /// headless card_select emits), NOT a raw master-deck index. Maps it to
    /// the deck card, upgrades it, and decrements the pending count.
    /// Out-of-range picks are rejected. Only valid while
    /// [`crate::runstate::RunState::pending_deck_upgrades`] is `> 0`. When the
    /// count hits zero the run resumes the phase that granted the upgrading
    /// relic. Bead `sts2-rs-1hiht`.
    fn do_upgrade_deck_card_at(&mut self, idx: usize) -> ActionResult {
        if self.run_state.pending_deck_upgrades == 0 {
            return ActionResult::InvalidForPhase;
        }
        let Some(deck_idx) = self
            .run_state
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_upgradable())
            .nth(idx)
            .map(|(i, _)| i)
        else {
            return ActionResult::InvalidForPhase;
        };
        let version = self.run_state.game_version;
        self.run_state.master_deck[deck_idx].upgrade_for(version);
        self.run_state.pending_deck_upgrades -= 1;
        // SpiritGrafter Rejection: the 10 damage lands after the upgrade pick
        // returns (decomp SpiritGrafter.cs:47-52, both builds).
        if self.run_state.pending_deck_upgrades == 0 {
            let hp_loss = std::mem::take(&mut self.run_state.pending_post_upgrade_hp_loss);
            if hp_loss > 0 {
                let _ = self.run_state.lose_hp(hp_loss);
            }
        }
        self.settle_after_deck_pick();
        ActionResult::Advanced
    }

    /// Append any cards a relic-grant batch deferred (currently only
    /// `NeowsBones`' curse, via [`crate::runstate::RunState::pending_post_pick_cards`])
    /// once the run has fully settled after the grant — i.e. every interactive
    /// deck pick (upgrade / removal / transform / enchant) the granted relics
    /// queued AND any card/relic-reward offering they opened has resolved.
    /// Mirrors C# `NeowsBones.AfterObtained`, which adds its curse only after
    /// `await RewardsSet.Offer()` (the granted relics, each running its own
    /// `AfterObtained`) returns. A no-op while any of those queues is still
    /// pending, and a no-op when the deferral queue is empty (the common case),
    /// so it is safe — and cheap — to call from every settle point.
    /// True when no interactive deck pick or reward offering opened by a
    /// relic/event grant is still outstanding — the RunState-side check
    /// ([`RunState::has_pending_grant_choice`]) plus this manager's own
    /// `card_reward_options`. The shared settle gate for the two post-pick
    /// drains below.
    fn grant_batch_settled(&self) -> bool {
        !self.run_state.has_pending_grant_choice()
            && self.card_reward_options.is_empty()
            && self.reward_screen.is_none()
            && self.outer_reward_screens.is_empty()
    }

    /// Grant the next relic a multi-grant listener deferred
    /// ([`RunState::pending_post_pick_relic_grants`]) once the previously
    /// granted relic's interactive `AfterObtained` has fully settled. Grants
    /// exactly ONE per call: obtaining it may itself surface a fresh pick, in
    /// which case the batch is no longer settled and the remaining relics stay
    /// queued until the next drain. Mirrors C# `RewardsSet.Offer()` awaiting
    /// each relic in turn. Must run BEFORE
    /// [`Self::drain_post_pick_deck_cards_if_settled`] so the deferred curse
    /// lands only after every owed relic (and its picks) is in.
    fn drain_post_pick_relic_grants_if_settled(&mut self) {
        if self.run_state.pending_post_pick_relic_grants.is_empty() || !self.grant_batch_settled() {
            return;
        }
        let rid = self.run_state.pending_post_pick_relic_grants.remove(0);
        self.run_state
            .relic_rewards
            .push(crate::runstate::RelicReward::new(rid));
        let idx = self.run_state.relic_rewards.len() - 1;
        let _ = self.run_state.accept_relic_reward(idx);
        // The deferred relic's own `AfterObtained` may have chained a fresh
        // relic reward (e.g. NeowsBones → SmallCapsule deferred here, whose
        // `OfferCustom(new RelicReward)` rolls PotionBelt). Under
        // `direct_event_relic_grant` (run-parity / workbench) auto-collect it
        // inline, exactly as `do_relic_reward_pick` (L2120) and the
        // `do_event_choice` block (L3115) do — mirroring C#
        // `RewardsSet.Offer()` under `TestMode.IsOn`
        // (`MegaCrit.Sts2.Core.Rewards/RewardsSet.cs:125-136`), which
        // auto-invokes `OnSelectWrapper()` per reward with no UI step. Without
        // this the chained PotionBelt lingers on `relic_rewards`, so
        // `grant_batch_settled()` stays false forever and the immediately
        // following `drain_post_pick_deck_cards_if_settled()` can never roll
        // the deferred NeowsBones curse — stranding BOTH the relic and the
        // curse (deck off-by-one). (parity deck_size_minus1_step2)
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
    }

    /// Shared tail for the interactive deck-pick resolvers (transform /
    /// remove / upgrade / enchant). Once this pick settles it grants the next
    /// relic a multi-grant listener deferred (NeowsBones' 2nd relic) and
    /// SURFACES any follow-up reward that relic's `AfterObtained` opened —
    /// e.g. Lost Coffer's card + potion — mirroring the direct grant paths
    /// (treasure room / event ~L1523), so the promised reward screen appears
    /// instead of silently dropping to the map. The deferred curse lands
    /// last, and only after any reward offering surfaced here also resolves
    /// (`grant_batch_settled` gates the deck-card drain on
    /// `card_reward_options`).
    fn settle_after_deck_pick(&mut self) {
        self.drain_post_pick_relic_grants_if_settled();
        // Surface a follow-up reward only once every interactive deck pick the
        // grant batch queued has resolved — mid-batch picks keep their own
        // queues hot. The reward queues (`pending_rewards` / `relic_rewards`)
        // are exactly what we're about to surface, so they're excluded from
        // this "still picking?" test (which is why `has_pending_grant_choice`
        // can't be reused here verbatim).
        if !self.deck_pick_pending() {
            let opened_card_reward = self.drain_pending_rewards();
            // A deferred Scroll Boxes (NeowsBones' 2nd relic after a Pomander
            // pick) queues its pack choice; C# awaits it inside the same
            // `RewardsSet.Offer()` (loadout Necrobinder 3116 v0.107.1: Rust
            // went to the map and never offered the packs).
            if opened_card_reward
                || !self.run_state.relic_rewards.is_empty()
                || !self.run_state.pending_card_selects.is_empty()
                || !self.run_state.pending_bundles.is_empty()
            {
                self.phase = Phase::CardReward;
                self.advance_after_card_reward();
            } else if (self.pending_run_win
                || (self.pending_boss_act_advance && self.boss_relic_options.is_empty()))
                && self.phase == Phase::CardReward
                && self.card_reward_options.is_empty()
                && self.card_reward_bundles.is_none()
            {
                // The boss reward set's last interactive pick (a Grimoire
                // removal) resolved: start the deferred next-act Ancient.
                self.advance_after_card_reward();
            }
        }
        self.drain_post_pick_deck_cards_if_settled();
        self.finish_blitz_pick_if_settled();
    }

    /// True while an interactive deck pick (removal / upgrade / transform /
    /// enchant) is still outstanding; those preempt every phase's actions.
    fn deck_pick_pending(&self) -> bool {
        self.run_state.pending_deck_removals != 0
            || self.run_state.pending_deck_upgrades != 0
            || !self.run_state.pending_deck_transforms.is_empty()
            || self.run_state.pending_claws_selection.is_some()
            || !self.run_state.pending_deck_enchants.is_empty()
    }

    fn drain_post_pick_deck_cards_if_settled(&mut self) {
        if self.run_state.pending_post_pick_cards.is_empty()
            && self.run_state.pending_neows_bones_curses == 0
        {
            return;
        }
        // The curse waits for every owed relic grant too, not just picks —
        // C# adds it only after the whole `RewardsSet.Offer()` await returns.
        let settled =
            self.grant_batch_settled() && self.run_state.pending_post_pick_relic_grants.is_empty();
        if !settled {
            return;
        }
        // Roll any deferred NeowsBones curse NOW — AFTER every granted relic's
        // own interactive `Niche` read (NewLeaf's transform) — matching C#'s
        // post-`Offer()` draw order, then append it (RP135). When the callback
        // is unwired (raw-core tests) the count is consumed without a roll.
        let curses = std::mem::take(&mut self.run_state.pending_neows_bones_curses);
        if let Some(roll) = self.callbacks.roll_neows_bones_curse {
            for _ in 0..curses {
                if let Some(card) = roll(&mut self.run_state) {
                    self.run_state.add_card_to_deck_with_hooks(
                        card,
                        crate::relic_effects::AddSource::RelicGain,
                    );
                }
            }
        }
        let cards = std::mem::take(&mut self.run_state.pending_post_pick_cards);
        self.run_state
            .add_cards_to_deck_with_hooks(cards, crate::relic_effects::AddSource::RelicGain);
    }

    /// Master-deck positions eligible for the FRONT pending interactive
    /// transform. Mirrors C# `CardSelectCmd.FromDeckForTransformation`
    /// (`CardSelectCmd.cs:306`), which offers
    /// `Deck.Cards.Where(c => c.Type != Quest && c.IsTransformable)`. In the
    /// Deck pile `IsTransformable` (`CardModel.cs:576-587`) reduces to
    /// `IsRemovable` (`CardModel.cs:574` = `!Keywords.Contains(Eternal)`):
    /// a non-removable card (the Eternal curses — Ascender's Bane, Greed) is
    /// transformable only when it is OUTSIDE the Deck pile, so in the deck it
    /// is excluded. We drop those via the registered
    /// [`crate::lookup_card_removable`] fn (Ascender's Bane carries
    /// `CardKeyword.Eternal`, `AscendersBane.cs:12-17`; appended to the
    /// starter deck at Ascension 5+). This is load-bearing: an over-offer
    /// here shifts every later deck index, so a fixed-index pick lands on the
    /// wrong card (PARITY127, Silent A5). The `Type != Quest` half drops the
    /// Quest cards ([`crate::cards::Card::is_quest`]; Rust types them as
    /// Skills): QX79 Ironclad v0.111.0 offered Dowsing in WhisperingHollow's
    /// Hug pick and shifted the picked index onto the wrong card.
    ///
    /// `basic_only` entries (Wood Carvings) additionally filter to Basic
    /// rarity via the registered [`crate::lookup_card_rarity_rank`] fn (C#
    /// discriminant `Basic == 1`). When either registry is unregistered
    /// (raw-core tests that never install the content registry) that filter
    /// falls back to "everything", keeping the legacy unfiltered order.
    #[must_use]
    ///
    /// While Claws' select is open it is that select's offer instead: the
    /// candidates not picked yet, in deck order, and nothing once
    /// `max_count` cards are picked.
    pub fn transform_eligible_deck_indices(&self) -> Vec<usize> {
        if let Some(sel) = &self.run_state.pending_claws_selection {
            if sel.selected.len() >= sel.max_count {
                return Vec::new();
            }
            return sel
                .candidates
                .iter()
                .enumerate()
                .filter(|(i, _)| !sel.selected.contains(i))
                .map(|(_, (deck_idx, _))| *deck_idx)
                .collect();
        }
        let basic_only = self
            .run_state
            .pending_deck_transforms
            .first()
            .is_some_and(|t| t.basic_only);
        let rank = crate::lookup_card_rarity_rank();
        let removable = crate::lookup_card_removable();
        self.run_state
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                // CardSelectCmd.cs:488 (v0.111.0 :592): `c.Type != CardType.Quest`.
                if c.is_quest() {
                    return false;
                }
                // C# `IsTransformable` in the Deck pile == `IsRemovable`:
                // drop the Eternal curses (Ascender's Bane / Greed).
                if let Some(f) = removable {
                    if !f(c) {
                        return false;
                    }
                }
                if !basic_only {
                    return true;
                }
                match rank {
                    Some(f) => f(c.card_id, self.run_state.game_version) == 1,
                    None => true,
                }
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Master-deck positions eligible for the FRONT pending interactive
    /// enchant. Mirrors C# `EnchantmentModel.CanEnchant` (type not
    /// Status/Curse/Quest, no existing enchantment, not Unplayable) plus
    /// the entry's optional `type_restriction` (SelfHelpBook's
    /// `c => c.Type == typeRestriction` selector predicate), OR-ed with
    /// `secondary_type` for two-type gates (RoyalStamp's RoyallyApproved =
    /// Attack OR Skill). X-cost cards
    /// pass the BASE `CanEnchant`; only `Slither.CanEnchant` overrides to
    /// reject them, so the `cost == -1` exclusion is keyed to Slither.
    /// `Nimble.CanEnchant` additionally requires `card.GainsBlock`
    /// (`Nimble.cs:7-14`) — proxied by `base_block > 0`; surfaced by the
    /// 2026-07-18 shadow-replay census (the real DLL offered only the
    /// deck's Defends for SelfHelpBook's Nimble pick, the engine also
    /// offered blockless Skills).
    #[must_use]
    pub fn enchant_eligible_deck_indices(&self) -> Vec<usize> {
        use crate::cards::CardType;
        let front = self.run_state.pending_deck_enchants.first();
        let restriction = front.and_then(|e| e.type_restriction);
        let secondary = front.and_then(|e| e.secondary_type);
        let allow_x_cost =
            front.is_some_and(|e| e.enchantment != crate::cards::EnchantmentId::Slither);
        let requires_block =
            front.is_some_and(|e| e.enchantment == crate::cards::EnchantmentId::Nimble);
        // `SoulsPower.CanEnchant` (`SoulsPower.cs:12-29`): base CanEnchant
        // (incl. not Unplayable) AND the card's own Exhaust keyword
        // (GraveOfTheForgotten's Confront pick, GH #1054). The candidate has
        // no enchantment yet, so `card_exhausts_inst` is the keyword check.
        let requires_exhaust =
            front.is_some_and(|e| e.enchantment == crate::cards::EnchantmentId::SoulsPower);
        // `Spiral.CanEnchant` (`Spiral.cs:17-28`): a Basic card tagged Strike
        // or Defend (SpiralingWhirlpool's Observe pick, GH #1493). Rarity via
        // the content-registered rank fn (C# `Basic == 1`); unregistered
        // (raw-core tests) ⇒ every card counts as Basic.
        let requires_basic_strike_or_defend =
            front.is_some_and(|e| e.enchantment == crate::cards::EnchantmentId::Spiral);
        let rarity_rank = crate::lookup_card_rarity_rank();
        let basic_strike_or_defend = |c: &crate::cards::Card| {
            rarity_rank.is_none_or(|f| f(c.card_id, self.run_state.game_version) == 1)
                && (c.tags.contains(crate::cards::CardTag::Strike)
                    || c.tags.contains(crate::cards::CardTag::Defend))
        };
        // A deck card keeps the v0.107.1 POD until it enters a combat, so read
        // its keywords in this build: v0.111.0 drops Times Up's Exhaust and
        // gives Eidolon one, and the C# selector lists exactly the live
        // keyword set (loadout Necrobinder 1172 / 1149: an extra or missing
        // option shifted the picked index onto another card).
        let version = self.run_state.game_version;
        let souls_power_keywords_ok = |c: &crate::cards::Card| {
            let mut card = *c;
            card.normalize_for_version(version);
            crate::card_effects::card_exhausts_inst(&card)
                && !crate::card_effects::card_unplayable_inst(&card)
        };
        self.run_state
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                // Rust `CardType` has no Quest variant (Quest cards are
                // identified by rarity); Status/Curse covers C#'s
                // `(uint)(type - 4) <= 2u` exclusion for the live decks.
                !matches!(c.card_type, CardType::Status | CardType::Curse)
                    && !c.is_quest()
                    && c.enchantments.is_empty()
                    && (c.base_cost() >= 0 || (allow_x_cost && c.is_x_cost()))
                    // `Nimble.CanEnchant` → `CardModel.GainsBlock` (GH #1021).
                    && (!requires_block || c.gains_block_for(self.run_state.game_version))
                    && (!requires_exhaust || souls_power_keywords_ok(c))
                    && (!requires_basic_strike_or_defend || basic_strike_or_defend(c))
                    && restriction
                        .is_none_or(|t| c.card_type == t || secondary == Some(c.card_type))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Resolve one pending interactive deck transform: map `idx` (position
    /// in [`Self::transform_eligible_deck_indices`]) to the deck card, take
    /// the front entry's `fixed_target` (C# `TransformTo<T>`, no RNG) or
    /// roll the replacement (content callback — C# rolls only AFTER the
    /// pick, `CardCmd.TransformToRandom(item, Rng.Niche)`), then apply the
    /// C# Deck-pile transform shape: remove the original, append the
    /// replacement at the deck tail (`CardCmd.Transform` `Deck` branch →
    /// `AddInternal(index: -1)`; the master-deck list order is load-bearing
    /// as the combat-start shuffle input). Bounds-checked; only valid while
    /// [`crate::runstate::RunState::pending_deck_transforms`] is non-empty.
    /// When a rolled entry's callback is unwired (raw-core tests) the pick
    /// drains without mutating the deck. Bead 6ynt.4.deck-add / GH #34.
    fn do_transform_deck_card_at(&mut self, idx: usize) -> ActionResult {
        if self.run_state.pending_claws_selection.is_some() {
            return self.do_pick_claws_card(idx);
        }
        if self.run_state.pending_deck_transforms.is_empty() {
            return ActionResult::InvalidForPhase;
        }
        let Some(&deck_idx) = self.transform_eligible_deck_indices().get(idx) else {
            return ActionResult::InvalidForPhase;
        };
        let entry = self.run_state.pending_deck_transforms.remove(0);
        // The replacement goes through the deck-add hooks, as C#
        // `CardCmd.Transform` runs `ModifyCardBeingAddedToDeck` and
        // `AfterCardChangedPiles` on it (`CardCmd.cs:427-447`, GH #806).
        let version = self.run_state.game_version;
        let finish = |mut card: crate::cards::Card| {
            if entry.upgrade {
                card.upgrade_for(version);
            }
            card
        };
        if let Some(replacement) = entry.fixed_target {
            self.run_state.master_deck.remove(deck_idx);
            self.run_state.add_card_to_deck_with_hooks(
                finish(replacement),
                crate::relic_effects::AddSource::Other,
            );
        } else if let Some(roll) = self.callbacks.roll_transform_replacement {
            let original = self.run_state.master_deck[deck_idx].card_id;
            if let Some(replacement) = roll(&mut self.run_state, original, entry.event_stream_roll)
            {
                let replacement = finish(replacement);
                self.run_state.master_deck.remove(deck_idx);
                self.run_state.add_card_to_deck_with_hooks(
                    replacement,
                    crate::relic_effects::AddSource::Other,
                );
            }
        }
        // C# applies the event's follow-up damage only after the picked
        // card transforms (WhisperingHollow.Hug: `CreatureCmd.Damage`
        // awaits the `TransformToRandom`), so the HP change lands on the
        // same step as the deck mutation. Out-of-combat death ends the
        // run on the spot (same check as `do_choose_event_option`).
        if entry.post_hp_loss > 0 {
            self.run_state.lose_hp(entry.post_hp_loss);
            if self.run_state.current_hp <= 0 {
                self.run_state.is_over = true;
                self.run_state.player_won = false;
                self.phase = Phase::RunOver;
            }
        }
        self.settle_after_deck_pick();
        ActionResult::Advanced
    }

    /// Pick one more card for Claws' open select: `idx` is a position in
    /// [`Self::transform_eligible_deck_indices`]. The deck is untouched until
    /// [`RunAction::ConfirmDeckSelection`].
    fn do_pick_claws_card(&mut self, idx: usize) -> ActionResult {
        let Some(&deck_idx) = self.transform_eligible_deck_indices().get(idx) else {
            return ActionResult::InvalidForPhase;
        };
        let Some(sel) = self.run_state.pending_claws_selection.as_mut() else {
            return ActionResult::InvalidForPhase;
        };
        let Some(pos) = sel.candidates.iter().position(|(i, _)| *i == deck_idx) else {
            return ActionResult::InvalidForPhase;
        };
        sel.selected.push(pos);
        ActionResult::Advanced
    }

    /// The open pick-N deck select whose picks wait for the last one, on a
    /// [`crate::runstate::RunState::deck_select_screens`] run (GH #1621).
    /// `None` without the flag, for a single pick (it applies at once, as
    /// before), for Claws and the Blitz wares (their own selects) and for an
    /// "up to N" enchant (confirmed early through
    /// [`Self::decline_optional_deck_enchants`]). The front select is the one
    /// [`Self::phase_available_actions`] offers: removals, then upgrades,
    /// transforms (the leading run of equal entries) and enchants.
    fn deferred_deck_select(&self) -> Option<DeferredDeckSelect> {
        let rs = &self.run_state;
        if !rs.deck_select_screens
            || self.blitz_pick.is_some()
            || rs.pending_claws_selection.is_some()
        {
            return None;
        }
        let (kind, n, offer_len) = if rs.pending_deck_removals > 0 {
            (
                DeckSelectKind::Removal,
                rs.pending_deck_removals as usize,
                rs.removal_offer_order().len(),
            )
        } else if rs.pending_deck_upgrades > 0 {
            (
                DeckSelectKind::Upgrade,
                rs.pending_deck_upgrades as usize,
                rs.master_deck.iter().filter(|c| c.is_upgradable()).count(),
            )
        } else if let Some(front) = rs.pending_deck_transforms.first() {
            (
                DeckSelectKind::Transform,
                rs.pending_deck_transforms
                    .iter()
                    .take_while(|t| *t == front)
                    .count(),
                self.transform_eligible_deck_indices().len(),
            )
        } else {
            let front = rs.pending_deck_enchants.first()?;
            (
                DeckSelectKind::Enchant,
                rs.pending_deck_enchants
                    .iter()
                    .take_while(|e| *e == front)
                    .count(),
                self.enchant_eligible_deck_indices().len(),
            )
        };
        let target = n.min(offer_len);
        (n >= 2 && target > 0).then_some(DeferredDeckSelect {
            kind,
            offer_len,
            target,
        })
    }

    /// Record one pick of the open pick-N select: `idx` is a position among
    /// the cards still offered (the select's offer minus the picks so far).
    /// The last pick applies them all through the single-pick resolvers, in
    /// the order C# walks the selected list: transforms ascending
    /// (`CardCmd.Transform` sorts by pile index; each original leaves and its
    /// replacement is appended at the tail, so a later position moves down by
    /// the earlier picks), the others descending (a removed, upgraded or
    /// enchanted card leaves the offer, the positions below it stay put).
    fn do_deferred_deck_pick(&mut self, sel: DeferredDeckSelect, idx: usize) -> ActionResult {
        let picked = &self.run_state.deck_select_picked;
        let Some(pos) = (0..sel.offer_len).filter(|p| !picked.contains(p)).nth(idx) else {
            return ActionResult::InvalidForPhase;
        };
        self.run_state.deck_select_picked.push(pos);
        if self.run_state.deck_select_picked.len() < sel.target {
            return ActionResult::Advanced;
        }
        let mut picks = std::mem::take(&mut self.run_state.deck_select_picked);
        picks.sort_unstable();
        if sel.kind == DeckSelectKind::Transform {
            for (k, p) in picks.iter().enumerate() {
                if self.phase == Phase::RunOver {
                    break;
                }
                let _ = self.do_transform_deck_card_at(p - k);
            }
        } else {
            for &p in picks.iter().rev() {
                let _ = match sel.kind {
                    DeckSelectKind::Removal => self.do_remove_deck_card_at(p),
                    DeckSelectKind::Upgrade => self.do_upgrade_deck_card_at(p),
                    DeckSelectKind::Enchant | DeckSelectKind::Transform => {
                        self.do_enchant_deck_card_at(p)
                    }
                };
            }
        }
        if self.run_state.cook_select_open && self.run_state.pending_deck_removals == 0 {
            // Cook's two removals and its max HP are in: the option is used.
            self.run_state.cook_select_open = false;
            if self.phase == Phase::RestSite {
                self.phase = Phase::MapChoice;
                self.finish_rest_site_option(crate::runstate::RestSiteOption::Cook {
                    enabled: true,
                });
            }
        }
        if self.phase == Phase::RunOver {
            return ActionResult::RunOver;
        }
        ActionResult::Advanced
    }

    /// Whether the open select can be cancelled with
    /// [`RunAction::ConfirmDeckSelection`] (GH #1619): on a
    /// [`crate::runstate::RunState::deck_select_screens`] run, Smith's upgrade
    /// select, and Cook's removal select while no card is picked. C#
    /// `SmithRestSiteOption` / `CookRestSiteOption.OnSelect` open their select
    /// with `Cancelable = true`; an empty selection returns `false`, so the
    /// option is not used and the campfire keeps every option. (The game also
    /// lets Cook cancel after one pick; that ends the same way, so it is not
    /// offered twice.)
    #[must_use]
    pub fn deck_select_cancelable(&self) -> bool {
        let rs = &self.run_state;
        if !rs.deck_select_screens {
            return false;
        }
        if rs.cook_select_open {
            return rs.deck_select_picked.is_empty();
        }
        self.phase == Phase::RestSite
            && !self.deck_pick_pending()
            && rs
                .pending_choice
                .as_ref()
                .is_some_and(|pc| pc.kind == crate::ChoiceKind::CardSelect)
    }

    /// Picks made so far in the open pick-N deck select (GH #1621), as
    /// positions in its offer; empty when none is open.
    #[must_use]
    pub fn deck_select_picked(&self) -> &[usize] {
        &self.run_state.deck_select_picked
    }

    /// The open pick-N deck select's kind once a pick is made (GH #1790):
    /// `"removal"`, `"upgrade"`, `"transform"` or `"enchant"`; `None` when no
    /// such select is open or nothing is picked yet. Its picks index the offer
    /// list of that kind (`removal_offer_order`, the upgradable cards,
    /// [`Self::transform_eligible_deck_indices`],
    /// [`Self::enchant_eligible_deck_indices`]).
    #[must_use]
    pub fn deck_select_picked_kind(&self) -> Option<&'static str> {
        if self.run_state.deck_select_picked.is_empty() {
            return None;
        }
        self.deferred_deck_select().map(|s| match s.kind {
            DeckSelectKind::Removal => "removal",
            DeckSelectKind::Upgrade => "upgrade",
            DeckSelectKind::Transform => "transform",
            DeckSelectKind::Enchant => "enchant",
        })
    }

    /// Master-deck positions of the picks made so far in the open pick-N deck
    /// select (GH #1790), in pick order; empty when none is open. The deck
    /// does not change until the last pick, so these stay valid.
    #[must_use]
    pub fn deck_select_picked_deck_indices(&self) -> Vec<usize> {
        let rs = &self.run_state;
        if rs.deck_select_picked.is_empty() {
            return Vec::new();
        }
        let Some(sel) = self.deferred_deck_select() else {
            return Vec::new();
        };
        let offer: Vec<usize> = match sel.kind {
            DeckSelectKind::Removal => rs.removal_offer_order(),
            DeckSelectKind::Upgrade => (0..rs.master_deck.len())
                .filter(|&i| rs.master_deck[i].is_upgradable())
                .collect(),
            DeckSelectKind::Transform => self.transform_eligible_deck_indices(),
            DeckSelectKind::Enchant => self.enchant_eligible_deck_indices(),
        };
        rs.deck_select_picked
            .iter()
            .filter_map(|p| offer.get(*p).copied())
            .collect()
    }

    /// Cancel Smith's or Cook's select (GH #1619): back to the campfire, the
    /// option unused.
    fn cancel_deck_select(&mut self) -> ActionResult {
        let rs = &mut self.run_state;
        if rs.cook_select_open {
            rs.cook_select_open = false;
            rs.deck_select_picked.clear();
            rs.pending_deck_removals = 0;
            rs.pending_post_removal_max_hp_gain = 0;
            rs.deck_pick_manual_confirm = false;
        } else {
            rs.pending_choice = None;
        }
        ActionResult::Advanced
    }

    /// Close Claws' select: transform every picked card into its Maul in one
    /// `CardCmd.Transform` (originals leave, Mauls are appended in original
    /// deck order — [`crate::runstate::RunState::transform_specific_cards`]).
    fn do_confirm_deck_selection(&mut self) -> ActionResult {
        if self.run_state.pending_deck_enchants.first().is_some_and(|e| e.optional) {
            let mut picks = std::mem::take(&mut self.run_state.deck_select_picked);
            picks.sort_unstable();
            for &p in picks.iter().rev() {
                let _ = self.do_enchant_deck_card_at(p);
            }
            let _ = self.decline_optional_deck_enchants();
            return if self.phase == Phase::RunOver {
                ActionResult::RunOver
            } else {
                ActionResult::Advanced
            };
        }
        let Some(sel) = self.run_state.pending_claws_selection.take() else {
            return ActionResult::InvalidForPhase;
        };
        let (indices, mauls): (Vec<usize>, Vec<crate::cards::Card>) = sel
            .candidates
            .into_iter()
            .enumerate()
            .filter(|(i, _)| sel.selected.contains(i))
            .map(|(_, c)| c)
            .unzip();
        let _ = self.run_state.transform_specific_cards(&indices, mauls);
        self.settle_after_deck_pick();
        ActionResult::Advanced
    }

    /// Resolve one pending interactive deck enchant: map `idx` (position in
    /// [`Self::enchant_eligible_deck_indices`]) to the deck card and stamp
    /// the front entry's enchantment stacks onto it (C#
    /// `CardCmd.Enchant<T>(card, amount)` — the enchantment is
    /// run-persistent on the master-deck card).
    fn do_enchant_deck_card_at(&mut self, idx: usize) -> ActionResult {
        if self.run_state.pending_deck_enchants.is_empty() {
            return ActionResult::InvalidForPhase;
        }
        let Some(&deck_idx) = self.enchant_eligible_deck_indices().get(idx) else {
            return ActionResult::InvalidForPhase;
        };
        let entry = self.run_state.pending_deck_enchants.remove(0);
        let card = &mut self.run_state.master_deck[deck_idx];
        // Add to the first existing stack, else append `(id, amount)` (an
        // absent id reads 0). Plain `+`, not the saturating `add_enchantment`.
        let stacks = card.enchantment(entry.enchantment);
        card.enchantments
            .set(entry.enchantment, stacks + entry.amount);
        // The one static (`OnEnchant`) side effect combat cannot read off the
        // enchantment: `TezcatarasEmber.OnEnchant` sets the cost to 0
        // (content's `apply_static_enchantment` does the same; GH #1021).
        if entry.enchantment == crate::cards::EnchantmentId::TezcatarasEmber {
            // `UpgradeBy(-GetWithModifiers(None))`: the base goes to 0.
            card.cost.upgrade_by(-i32::from(card.base_cost()));
        }
        self.settle_after_deck_pick();
        ActionResult::Advanced
    }

    /// Confirm an "up to N" deck-enchant screen with fewer cards than N:
    /// drop the rest of the front optional batch and settle, as C#'s
    /// `CardSelectorPrefs(prompt, 0, N)` screen does when confirmed early
    /// (Kifuda / Gnarled Hammer, `Kifuda.cs:26`, `GnarledHammer.cs:30`).
    /// Returns how many queued picks were dropped (0 when the front pick is
    /// not optional).
    pub fn decline_optional_deck_enchants(&mut self) -> usize {
        let mut dropped = 0;
        while self
            .run_state
            .pending_deck_enchants
            .first()
            .is_some_and(|e| e.optional)
        {
            self.run_state.pending_deck_enchants.remove(0);
            dropped += 1;
        }
        if dropped > 0 {
            self.settle_after_deck_pick();
            // Confirming early can end a pick a `LordsParasol` buy opened
            // (Kifuda's "up to 3" enchant); resume the walk like
            // `take_action` does.
            self.resume_lords_parasol_if_settled();
            while self.take_forced_deck_picks() {
                self.resume_lords_parasol_if_settled();
            }
        }
        dropped
    }

    fn do_smith_card_at(&mut self, idx: usize) -> ActionResult {
        {
            let Some(pc) = self.run_state.pending_choice.as_ref() else {
                return ActionResult::InvalidForPhase;
            };
            if pc.kind != crate::ChoiceKind::CardSelect {
                return ActionResult::InvalidForPhase;
            }
            if pc.options.get(idx).is_none() {
                return ActionResult::InvalidForPhase;
            }
        }
        let Ok(idx_u8) = u8::try_from(idx) else {
            return ActionResult::InvalidForPhase;
        };
        // resolve_pending_card_choice validates bounds + duplicates,
        // clears the slot on success, and returns the chosen options.
        if self
            .run_state
            .resolve_pending_card_choice(&[idx_u8])
            .is_none()
        {
            return ActionResult::InvalidForPhase;
        }
        // Upgrade the SPECIFIC deck instance the pick refers to: the Smith
        // pending_choice options are built 1:1 from `upgradable_deck_cards()`
        // (master-deck order, non-upgraded), so option `idx` is the idx-th
        // non-upgraded deck card. C# `FromDeckForUpgrade` presents the
        // upgradable cards in deck order and `CardCmd.Upgrade(list[idx])`
        // upgrades that instance in place. The previous body upgraded the
        // FIRST deck card matching the chosen id, which for a deck with
        // duplicate non-upgraded cards (e.g. four base STRIKE_REGENT) upgraded
        // the wrong copy — diverging the deck ORDER from C# (whole-run seed
        // RP0: picking the 4th Strike upgraded the 1st, so STRIKE+ landed at
        // deck index 0 instead of 3, cascading into a later combat-draw diff).
        // Mirrors `do_upgrade_deck_card_at` (Pomander). Bead `sts2-rs-smith-idx`.
        if let Some(deck_idx) = self
            .run_state
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_upgradable())
            .nth(idx)
            .map(|(i, _)| i)
        {
            let version = self.run_state.game_version;
            self.run_state.master_deck[deck_idx].upgrade_for(version);
        }
        self.phase = Phase::MapChoice;
        self.finish_rest_site_option(crate::runstate::RestSiteOption::Smith { enabled: true });
        ActionResult::Advanced
    }

    /// After a rest-site option resolves, apply C# `RestSiteSynchronizer
    /// .ChooseOption`'s tail (v0.111.0 `:202-215`): when
    /// `Hook.ShouldDisableRemainingRestSiteOptions` is `false`
    /// (`MiniatureTent`), remove only the chosen option and stay at the rest
    /// site while any remain. Otherwise the rest site is done.
    ///
    /// Call with the phase the outcome would land on without the Tent
    /// (`MapChoice`, or `CardReward` when rewards are being offered). A
    /// `MapChoice` landing becomes `RestSite`; a `CardReward` landing sets
    /// [`Self::resume_rest_site_after_rewards`] so the rewards drain first.
    fn finish_rest_site_option(&mut self, chosen: crate::runstate::RestSiteOption) {
        if self
            .run_state
            .should_disable_remaining_rest_site_options(chosen)
        {
            self.run_state.rest_site_taken.clear();
            return;
        }
        self.run_state.rest_site_taken.push(chosen);
        if self.run_state.rest_site_options().is_empty() {
            self.run_state.rest_site_taken.clear();
            return;
        }
        match self.phase {
            Phase::MapChoice => self.phase = Phase::RestSite,
            Phase::CardReward => self.resume_rest_site_after_rewards = true,
            _ => {}
        }
    }

    /// Resolve one pick of the FRONT pending card grant (RoomFullOfCheese
    /// Gorge): append the chosen generated option to the master deck, remove it
    /// from the grant's option list, and decrement the remaining-pick count.
    /// When the count reaches 0 the grant is removed and its un-picked options
    /// are discarded (C# `FromSimpleGridForRewards` keeps only the selected
    /// cards). `idx` indexes the front grant's CURRENT options; `idx ==
    /// options.len()` confirms an optional grid once `min_pick` is 0;
    /// any other out-of-range index, or no grant, is rejected. Bead `sts2-rs-gorge-select`.
    fn do_grant_deck_card_at(&mut self, idx: usize) -> ActionResult {
        let Some(grant) = self.run_state.pending_card_grants.first_mut() else {
            return ActionResult::InvalidForPhase;
        };
        if idx == grant.options.len() && grant.min_pick == 0 {
            // Confirm: flush picks made so far to master_deck, discard the rest.
            let finished = self.run_state.pending_card_grants.remove(0);
            for card in finished.picked {
                self.run_state
                    .add_card_to_deck_with_hooks(card, crate::relic_effects::AddSource::EventGain);
            }
            return ActionResult::Advanced;
        }
        if idx >= grant.options.len() {
            return ActionResult::InvalidForPhase;
        }
        let card = grant.options.remove(idx);
        grant.picked.push(card);
        grant.pick = grant.pick.saturating_sub(1);
        grant.min_pick = grant.min_pick.saturating_sub(1);
        let done = grant.pick == 0 || grant.options.is_empty();
        if done {
            let finished = self.run_state.pending_card_grants.remove(0);
            for c in finished.picked {
                self.run_state
                    .add_card_to_deck_with_hooks(c, crate::relic_effects::AddSource::EventGain);
            }
        }
        ActionResult::Advanced
    }

    fn do_event_choice(&mut self, idx: usize) -> ActionResult {
        // Bead `sts2-rs-26qg3`: snapshot the current map coord BEFORE the
        // event resolver runs so we can re-write `current_room` with a
        // coord-bearing variant after. The event framework's
        // `RunState::enter_event_room` calls `enter_room(Room::new(...))`
        // (runstate.rs:1512) which writes a Room WITHOUT map_coord —
        // identical to the `enter_room_for_point` clobber fixed in
        // rkz98/rbb10. Without the restore, `next_map_children_cols`
        // reads coord=None on the next MapChoice tick and falls back to
        // row-1 children, teleporting the player back to the start row
        // every event visit. (Same restore should land on every other
        // phase whose resolve callback may call `enter_room`; doing
        // event here pre-emptively until the broader sweep lands.)
        // An unbound room binds its event first, as the game does on entry:
        // the Fake Merchant then opens its shop page instead of resolving an
        // option (GH #1607). The lazy pick inside `resolve_event_at` is the
        // same draw.
        if self.run_state.current_event.is_none() {
            self.bind_pending_event();
            if self.phase == Phase::Shop {
                return ActionResult::Advanced;
            }
        }
        let coord_keep = self.run_state.current_room.and_then(|r| r.map_coord);
        let point_keep = self.run_state.current_room.and_then(|r| r.map_point_type);
        if let Some(resolve) = self.callbacks.resolve_event_at {
            let _ = resolve(&mut self.run_state, idx);
        }
        // Event HP-loss death: an event option that loses HP (BrainLeech "Rip",
        // RoomFullOfCheese "Search", TheLegendsWereTrue "Slowly Find an Exit",
        // …) can drop the player to 0 HP. C# `CreatureCmd` ends the run when
        // every player is dead (`CreatureCmd.cs:306`), so a lethal event kill
        // routes straight to the death screen — it does NOT first surface the
        // option's card/relic reward. Mirror that here BEFORE draining any
        // queued rewards, so a fatal Rip ends the run instead of opening a
        // phantom card-reward (parity RP45: hp 4 − 5 = dead, C# game_over vs
        // Rust card_reward).
        if self.run_state.current_hp <= 0 {
            self.run_state.is_over = true;
            self.run_state.player_won = false;
            self.phase = Phase::RunOver;
            return ActionResult::Advanced;
        }
        if let (Some(coord), Some(point_type)) = (coord_keep, point_keep) {
            // Preserve coord even if resolve_event left the room as
            // RoomType::Event — what matters for `next_map_children_cols`
            // is `map_coord`. Use the existing room's room_type so we
            // don't override any resolve-time room re-classification.
            let room_type = self
                .run_state
                .current_room
                .map_or(crate::runstate::RoomType::Event, |r| r.room_type);
            self.run_state.current_room =
                Some(crate::runstate::Room::at(coord, point_type, room_type));
        }
        // Out-of-combat death: C# `CreatureCmd.Damage` on the event screen
        // kills at 0 HP and ends the run right there (RP21: DenseVegetation
        // TrudgeOn at <=8 HP → game_over before any reward). The run-side
        // HP-loss surfaces clamp at 0 without a phase transition, so check
        // here before draining rewards a dead player never sees.
        if self.run_state.current_hp <= 0 {
            self.run_state.is_over = true;
            self.run_state.player_won = false;
            self.phase = Phase::RunOver;
            return ActionResult::Advanced;
        }
        // Event→combat bridge (bead `sts2-rs-ck9z6`, GH #166): the option
        // handler staged a real fight on `event_combat` (C#
        // `EnterCombatWithoutExitingEvent`). Build the combat and enter
        // `Phase::Combat`; the request stays on `RunState::event_combat` so
        // `exit_combat_and_transition` knows to resume the event / grant the
        // victory reward when the fight ends. Must precede the multi-page
        // check below — the handler returns a NOT-finished outcome (the event
        // resumes after combat), which would otherwise route to `Phase::Event`.
        if self.run_state.event_combat.is_some() {
            if let Some(build) = self.callbacks.build_event_combat {
                // Clone the request out so the builder can take `&mut run_state`
                // (it rolls per-monster HP off the shared `niche` stream, like
                // C# `CreateCreature` → `SetUniqueMonsterHpValue`). The request
                // stays set on `run_state.event_combat` for the resume path.
                let req = self.run_state.event_combat.clone().expect("set");
                let combat = build(&mut self.run_state, &req);
                return self.enter_built_combat(combat);
            }
            // No builder wired (raw-core tests): fall through to the legacy
            // instant-resolution path — drop the request and grant any
            // staged victory rewards / resume immediately.
            let req = self.run_state.event_combat.take().expect("set");
            self.grant_event_combat_outcome(&req, true);
        }
        // Multi-page event chain (bead `sts2-rs-m3n0g.3`): an intermediate
        // page handler returns a NOT-finished outcome, so the dispatcher
        // leaves `current_event` set instead of calling `exit_event_room`.
        // Stay in `Phase::Event` so the next page's options are presented;
        // reward draining + the map transition belong to the FINAL
        // (finished) page, which clears `current_event`. Intermediate-page
        // HP loss (DollRoom Examine −15) is already applied and checked for
        // lethality above, so this is reached only with the player alive.
        //
        // Guarded on a wired `resolve_event_at`: the legacy no-callback
        // fallback never dispatches a handler (so it can't clear
        // `current_event`) and must keep its single-shot advance-to-map
        // behavior rather than wedge the run in `Phase::Event`.
        //
        // A page can still OFFER rewards before the next one appears: C#
        // awaits `RewardsCmd.OfferCustom` inside the option, so the rewards
        // screen comes before `SetEventState` shows the next page (Dream
        // Catcher on DenseVegetation's Rest heal: the card reward precedes
        // FIGHT). Surface whatever the page queued now and come back to the
        // event once it drains (GH #817).
        if self.callbacks.resolve_event_at.is_some() && self.run_state.current_event.is_some() {
            return self.route_mid_event_rewards();
        }
        self.route_after_event_rewards()
    }

    /// Surface the rewards an intermediate event page queued, then return to
    /// [`Phase::Event`] (directly, or via [`Self::advance_after_card_reward`]
    /// once the CardReward phase drains). The mid-event counterpart of
    /// [`Self::route_after_event_rewards`]: the same drains, but the event is
    /// still open, so the fall-through is the event's next page, not the map.
    fn route_mid_event_rewards(&mut self) -> ActionResult {
        let opened_card_reward = self.drain_pending_rewards();
        let opened_bundle = self.surface_pending_bundle();
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
        if opened_card_reward
            || opened_bundle
            || !self.run_state.relic_rewards.is_empty()
            || !self.card_reward_options.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.resume_event_after_rewards = true;
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        } else {
            self.phase = Phase::Event;
        }
        ActionResult::Advanced
    }

    /// Drain an event's staged rewards and route to the next phase
    /// (`Phase::CardReward` if anything needs a pick / relic / bundle
    /// resolution, else `Phase::MapChoice`). Shared by [`Self::do_event_choice`]
    /// (single-page finish) and [`Self::finish_event_combat`] (post-combat
    /// resume), so both reach the same post-event reward routing.
    fn route_after_event_rewards(&mut self) -> ActionResult {
        // Bead sts2-rs-5pjsc: if the event resolver queued any
        // relic / card rewards (Neow → state.relic_rewards,
        // TheFutureOfPotions → potion grants on a future bead, …),
        // route into Phase::CardReward so the agent can drain them via
        // PickRelicReward / SkipRelic / PickCardReward before
        // returning to the map. `advance_after_card_reward` clears
        // back to MapChoice once both queues are empty.
        // Bead `sts2-rs-01o`: materialize reward sentinels the event
        // resolver pushed onto `pending_rewards` (Neow → Lost Coffer's
        // card+potion, BrainLeech / Overgrowth card grants, …). Potions
        // drain straight into the belt; a queued card opens an offering.
        let opened_card_reward = self.drain_pending_rewards();
        // Scroll Boxes (`ScrollBoxes::after_obtained`) queued a bundle pick on
        // `pending_bundles`; surface it as a CardReward-phase bundle offering.
        let opened_bundle = self.surface_pending_bundle();
        // Bead `sts2-rs-l0wbw` (GH #70): under `direct_event_relic_grant`
        // (workbench), auto-resolve any relic-reward sentinels queued by
        // an after-obtained listener (SmallCapsule's free-Common roll,
        // LargeCapsule x2, CallingBell C/U/R, ToyBox, …). Matches C#
        // `RewardsSet.Offer()` under `TestMode.IsOn`, which auto-invokes
        // `OnSelectWrapper()` on each reward and never surfaces a
        // "Take / Skip" decision. Without this, Rust would route to
        // `Phase::CardReward` and expose a phantom `PickRelicReward`
        // action the C# headless never has.
        if self.run_state.direct_event_relic_grant {
            let _ = self.run_state.drain_relic_rewards_directly();
        }
        if opened_card_reward
            || opened_bundle
            || !self.run_state.relic_rewards.is_empty()
            || !self.card_reward_options.is_empty()
            || !self.run_state.pending_card_selects.is_empty()
        {
            self.phase = Phase::CardReward;
            // A pending custom select with no relic/card reward ahead of
            // it would otherwise sit undrained — surface it now.
            self.advance_after_card_reward();
        } else {
            self.phase = Phase::MapChoice;
        }
        // A relic-grant batch (NeowsBones) may have deferred a curse to
        // `pending_post_pick_cards`. If the grant queued no interactive pick or
        // reward (all granted relics passive), the run is already settled and
        // the curse drops in now — same step C# adds it once `Offer()` returns.
        // Otherwise this is a no-op and the curse drains at the last pick /
        // reward settle point instead.
        self.drain_post_pick_relic_grants_if_settled();
        // The deferred relic just granted may itself offer rewards
        // (Kaleidoscope's two card rewards, `OfferCustom` awaited inside
        // C# `RewardsSet.Offer()`). The route above already chose the map, so
        // surface them now, as `settle_after_deck_pick` does — before the
        // curse drain, which must wait for them.
        if self.phase == Phase::MapChoice
            && (self.drain_pending_rewards()
                || self.surface_pending_bundle()
                || !self.run_state.relic_rewards.is_empty()
                || !self.run_state.pending_card_selects.is_empty())
        {
            self.phase = Phase::CardReward;
            self.advance_after_card_reward();
        }
        self.drain_post_pick_deck_cards_if_settled();
        ActionResult::Advanced
    }

    /// Grant an event→combat request's victory outcome. For a
    /// `resume`-flagged request (BattlewornDummy) this fires the
    /// `resume_event_after_combat` content callback (which rolls the
    /// per-setting reward, gated on `clean_victory`); for a no-resume
    /// request it pushes the request's `victory_rewards` onto
    /// `pending_rewards` only on a clean victory. A won no-resume fight
    /// normally takes the room-reward path in [`Self::finish_event_combat`]
    /// instead (GH #817); this arm remains for the builder-less fallback in
    /// [`Self::do_event_choice`]. Bead `sts2-rs-ck9z6` (GH #166).
    fn grant_event_combat_outcome(
        &mut self,
        req: &crate::events::EventCombatRequest,
        clean_victory: bool,
    ) {
        if req.resume {
            if let Some(resume) = self.callbacks.resume_event_after_combat {
                resume(&mut self.run_state, &req.encounter, clean_victory);
            }
        } else if clean_victory {
            // No-resume combat-room rewards (C# `CombatRoom.AddExtraReward`):
            // a relic offer routes to the `relic_rewards` queue (drained via
            // the PickRelicReward/SkipRelic surface), everything else
            // (TheLanternKey's card) onto `pending_rewards`.
            for reward in &req.victory_rewards {
                match reward {
                    crate::runstate::Reward::Relic(rr) => {
                        self.run_state.offer_relic_rewards(rr.relic_id, 1);
                    }
                    other => self.run_state.pending_rewards.push(other.clone()),
                }
            }
        }
    }

    /// Resolve a finished event→combat: grant the victory outcome, exit the
    /// parent event room, and route the staged rewards. Called from
    /// [`Self::exit_combat_and_transition`] on a WON fight whose
    /// [`RunState::event_combat`] is set (a player DEATH never reaches here —
    /// the lost-combat branch routes to `Phase::RunOver` first). A
    /// `BattlewornDummyTimeLimit` expiry makes `player_won` true but flags
    /// [`CombatState::event_combat_timed_out`], which suppresses the reward.
    /// Bead `sts2-rs-ck9z6` (GH #166).
    fn finish_event_combat(&mut self, req: crate::events::EventCombatRequest) -> ActionResult {
        // A timed-out dummy "wins" (it fled) but yields nothing. The flag is
        // read off the combat slot, set back by `exit_combat` having already
        // run above; read it directly from the live combat here.
        let timed_out = self
            .combat
            .as_ref()
            .is_some_and(|c| c.event_combat_timed_out);
        let clean_victory = !timed_out;
        // An event fight is a real C# `CombatRoom` whose `RoomType` is the
        // encounter's, so the run's end-of-room reward set is generated for
        // it like for any map combat (`RewardsSet.WithRewardsFromRoom`):
        // gold, potion odds and a card reward. The parent event is torn down
        // first; with `shouldResumeAfterCombat: false` the player proceeds to
        // the map once the rewards resolve. The request's `victory_rewards`
        // are the room's `ExtraRewards`, collected with the set. Every
        // encounter but BattlewornDummy's takes this path (see
        // `EventEncounter::grants_base_room_rewards`).
        if !req.resume && clean_victory && req.encounter.grants_base_room_rewards() {
            self.run_state.exit_event_room();
            // `FakeMerchantEventEncounter` fixes its gold at 300; the roll
            // reads the override, then it is cleared for every later room.
            self.run_state.combat_gold_bounds_override = req.encounter.gold_reward_bounds();
            let result = self.offer_combat_room_rewards(
                crate::runstate::RoomType::Monster,
                &req.victory_rewards,
                req.encounter.extra_random_relics(),
            );
            self.run_state.combat_gold_bounds_override = None;
            return result;
        }
        self.grant_event_combat_outcome(&req, clean_victory);
        // The extra gold `exit_combat` queued for a fight that grants its
        // room rewards outside the base set (BattlewornDummy's
        // `RewardsCmd.OfferCustom`).
        self.run_state.grant_extra_reward_gold();
        // v0.111.0 `BattlewornDummy.Resume` appends the room's `ExtraRewards`
        // after its own setting reward and offers the lot through
        // `RewardsCmd.OfferCustom` (`BattlewornDummy.cs:110-116`), whose
        // populate pass reads `Rewards` once per fixed extra `GoldReward`
        // (Heist, Royalties; `RewardsSet.cs:135-138`). The setting reward was
        // rolled just above in the resume, so these draws land after it.
        // The gold itself was collected from the queue above.
        if clean_victory
            && self.run_state.game_version >= crate::GameVersion::V0_111_0
            && matches!(
                req.encounter,
                crate::events::EventEncounter::BattlewornDummy(_)
            )
        {
            self.populate_fixed_extra_gold_rewards();
        }
        // Tear down the parent event (C# `SetEventFinished` inside Resume /
        // the no-resume combat room exit). `exit_event_room` clears
        // `current_event` + `event_state`; `event_combat` is already taken.
        self.run_state.exit_event_room();
        self.route_after_event_rewards()
    }

    /// `true` iff the run has finished — `Phase::RunOver`.
    #[must_use]
    pub const fn is_over(&self) -> bool {
        matches!(self.phase, Phase::RunOver)
    }

    /// Enter a treasure room. Transitions to [`Phase::Treasure`],
    /// rolls a rarity bucket via
    /// [`crate::runstate::RunState::roll_treasure_relic_rarity`]
    /// (uses the `treasure_room` RNG stream), and walks the
    /// Python fallback chain to pick the first non-owned relic from
    /// the caller-supplied per-rarity pools:
    ///
    /// - `Common` rolled → try `common`, then `uncommon`, then `rare`.
    /// - `Uncommon` rolled → try `uncommon`, then `rare`.
    /// - `Rare` rolled → try `rare` only.
    ///
    /// Mirrors `_relic_grab_bag_order` at
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_state.py:284-292` and
    /// the wider `pull_next_relic_reward_id` walk (`run_state.py:304-339`).
    ///
    /// On the first match: drains the picked entry from the relevant
    /// pool, calls
    /// [`crate::runstate::RunState::offer_relic_rewards`] with
    /// `count = 1`, and returns `Some(id)`. When every pool in the
    /// fallback chain is exhausted of non-owned entries: leaves
    /// `relic_rewards` untouched and returns `None` (the Python
    /// `"CIRCLET"` sentinel is intentionally NOT modeled — the Rust
    /// thin slice exposes the None case so the caller can fall back
    /// onto the sentinel path themselves when it lands).
    ///
    /// Pools are passed by `&mut Vec<RelicId>` so the driver can
    /// drain the chosen entry in-place; this matches the established
    /// content-agnostic idiom of
    /// [`crate::runstate::RunState::populate_relic_grab_bag`] (the
    /// per-rarity buckets live in `sts2-content` since rarity is a
    /// `RelicSpec` field, but the run-side handler stays
    /// content-free by accepting pre-resolved
    /// [`crate::RelicId`] lists).
    ///
    /// Bead `sts2-rs-ycria` (P9.2.a).
    pub fn enter_treasure(
        &mut self,
        common: &mut Vec<crate::RelicId>,
        uncommon: &mut Vec<crate::RelicId>,
        rare: &mut Vec<crate::RelicId>,
    ) -> Option<crate::RelicId> {
        self.phase = Phase::Treasure;
        let rolled = self.run_state.roll_treasure_relic_rarity();
        let owned: std::collections::BTreeSet<crate::RelicId> =
            self.run_state.relics.iter().copied().collect();
        let pick_from = |pool: &mut Vec<crate::RelicId>| -> Option<crate::RelicId> {
            let idx = pool.iter().position(|id| !owned.contains(id))?;
            Some(pool.remove(idx))
        };
        let picked = match rolled {
            crate::card_rewards::RewardRarity::Common => pick_from(common)
                .or_else(|| pick_from(uncommon))
                .or_else(|| pick_from(rare)),
            crate::card_rewards::RewardRarity::Uncommon => {
                pick_from(uncommon).or_else(|| pick_from(rare))
            }
            crate::card_rewards::RewardRarity::Rare => pick_from(rare),
        };
        if let Some(id) = picked {
            self.run_state.offer_relic_rewards(id, 1);
        }
        picked
    }

    /// Handle the act-boundary crossing on a boss-kill. Mirrors the
    /// exit path of Python `run_manager._enter_boss_relic` — once the
    /// player wins the boss combat and walks out of the boss room,
    /// the run advances to the next act and a fresh `ActMap` is
    /// generated for it.
    ///
    /// **Guards**: returns `None` (no state mutation) when any of:
    /// - `combat.is_over` is `false`,
    /// - `combat.player_won` is `false`,
    /// - `self.run_state.current_room` is not a [`crate::runstate::RoomType::Boss`],
    /// - `self.run_state.act_index >= 3` (final-boss handling lives
    ///   in bead `sts2-rs-8i1kn`; act 3 is the last act at this pin).
    ///
    /// **On success**:
    /// 1. [`crate::runstate::RunState::advance_act`] bumps
    ///    `act_index` (1→2 or 2→3).
    /// 2. A new [`crate::map::ActMap`] is generated by
    ///    [`crate::map_generator::generate_act_map`] using the new
    ///    act's `num_rooms` (15/14/13 for acts 1/2/3), the per-act `map_rng`
    ///    stream (1-based salt `act_<i>_map`), the supplied
    ///    `ascension_level`, `replace_treasure_with_elite = false`
    ///    (matches the Python default), the new `act_index`, and
    ///    `num_elites_override = None`.
    /// 3. [`crate::runstate::RunState::modify_generated_map`] fires
    ///    the `modify_generated_map` channel so listeners like
    ///    `GoldenCompass` can rewrite the layout (Python's
    ///    `for relic in self.relics: act_map = relic.modify_generated_map(...)`).
    /// 4. [`crate::run_effects::dispatch_after_act_entered`] fires
    ///    with the new `act_index` so per-act listeners (LavaRock,
    ///    FurCoat) react.
    /// 5. Returns `Some(new_act_map)` — the caller stores the map
    ///    wherever it tracks per-act layouts (RunManager does not
    ///    own an `ActMap` field at this pin; see
    ///    [`crate::runstate::RunState::current_room`] for the
    ///    current-position-only state).
    ///
    /// Bead `sts2-rs-7uzk3` (P9.2.g.1). Unblocks `sts2-rs-oo78v`
    /// (cross-act state carry) and `sts2-rs-8i1kn` (final-boss
    /// kill → `is_over`).
    pub fn advance_act_on_boss_kill(
        &mut self,
        combat: &CombatState,
        ascension_level: i32,
    ) -> Option<crate::map::ActMap> {
        if !combat.is_over || !combat.player_won {
            return None;
        }
        let room_type = self.run_state.current_room.map(|r| r.room_type);
        if room_type != Some(crate::runstate::RoomType::Boss) {
            return None;
        }
        if self.run_state.act_index >= 3 {
            return None;
        }
        self.run_state.advance_act();
        let new_act = self.run_state.act_index;

        // Carry run-persistent state into the new act, clear the
        // combat-only slot. Bead `sts2-rs-oo78v` (P9.2.g.2).
        self.carry_to_next_act();

        // Dread: `DreadRunModel.AfterActEntered`, before the Ancient event.
        self.dread_after_act_entered();

        // Ancient-event entry heal (C# AncientEventModel.BeforeEventStarted):
        // entering the new act's Ancient event heals the player — to full at
        // base ascension, or 80% of the missing HP at A2 WearyTraveler. This
        // is the between-acts recovery from boss damage.
        let _ = self.run_state.apply_ancient_event_heal();

        // Each act opens with its Ancient event room (Neow for act 1, the
        // "boss relic" Ancient for acts 2/3 — task #19). C# MarkRoomVisited's
        // that room on entry (`RunManager.cs:903`, RoomType.Event), advancing
        // the NEW act's `eventsVisited` cursor to 1 before any pool event is
        // pulled — same mechanism verified live for Neow/act 1 (`dump_rooms`
        // right after StartRun shows act-1 `events_visited == 1`).
        if let Some(act) = self.run_state.acts.get_mut(usize::from(new_act) - 1) {
            act.events_visited += 1;
        }

        // Map regen — use the dedicated per-act map RNG stream from
        // ewm6b's RunRngSet so re-running the same seed reproduces
        // the same layout independent of any rewards/treasure rolls.
        // The RunRngSet API takes a 0-based `act_index` argument but
        // names the stream salt `act_<1-based>_map`; pass
        // `new_act - 1` to mirror Python exactly.
        // Per-act map length: each act has fewer rooms (15/14/13, boss rows
        // 16/15/14) — source the new act's `num_rooms` rather than a hardcoded
        // 15 so acts 2/3 aren't one row too tall. See `advance_boss_act`.
        let num_rooms = self
            .run_state
            .acts
            .get(usize::from(new_act).saturating_sub(1))
            .map_or(crate::acts::DEFAULT_ACT_NUM_ROOMS, |a| {
                i32::from(a.num_rooms)
            });
        let act_idx_rng_arg = i32::from(new_act).saturating_sub(1);
        let act_idx_gen = i32::from(new_act);
        let mut act_map = if let Some(blitz) = self.run_state.blitz_act_map(new_act) {
            blitz
        } else {
            let rng = self.run_state.rng.map_rng(act_idx_rng_arg);
            let mut act_map = crate::map_generator::generate_act_map_for(
                self.run_state.game_version,
                num_rooms,
                rng,
                ascension_level,
                false,
                act_idx_gen,
                None,
            );
            self.run_state.modify_generated_map(&mut act_map, new_act);
            act_map
        };
        // A10 DoubleBoss: the final act's map carries the second boss node
        // (C# `StandardActMap.cs:96` via `Act.HasSecondBoss`). No RNG.
        // Bead sts2-rs-40ikw.2.
        if self.run_state.has_double_boss && self.run_state.is_last_act() {
            act_map.attach_second_boss();
        }
        let _ = crate::run_effects::dispatch_after_act_entered(&mut self.run_state, new_act);
        // Then the Ancient EventRoom is entered (EventRoom.cs:81).
        self.fire_ancient_room_entered();
        Some(act_map)
    }

    /// C# `DreadRunModel.AfterActEntered` (`Models.Dread/DreadRunModel.cs:
    /// 17-29`, v0.113.0, GH #1346) for an act after the first
    /// (`CurrentActIndex > 0`): the player gets one more `AscendersBane`
    /// through `CardPileCmd.AddCursesToDeck` -> `CardPileCmd.Add(card,
    /// PileType.Deck)` (`Commands/CardPileCmd.cs:1271-1285`), so
    /// `Hook.ModifyCardBeingAddedToDeck` and the deck-add listeners run
    /// ([`RunState::add_card_to_deck_with_hooks`]) — unlike the A5 bane of
    /// run start, which `AscensionManager.ApplyEffectsTo` appends silently.
    /// The act's dominion, the hook's other half, is derived on demand
    /// ([`RunState::act_dominion`]). A no-op outside Dread.
    ///
    /// C# dispatches `Hook.AfterActEntered` at the end of `EnterAct`
    /// (`Runs/RunManager.cs:1462-1491`): after the old act's boss rewards
    /// and the new act's map room, before the new act's Ancient event (its
    /// heal, its option roll, its relic). `DreadRunModel` and the
    /// `CursedRun` modifier are the hook's only C# listeners, so nothing
    /// else has an order against it. Called once per act entered, by
    /// whichever of the Ancient-offer roll and the act advance comes first.
    fn dread_after_act_entered(&mut self) {
        if !self.run_state.game_mode.is_dread() {
            return;
        }
        self.run_state.add_card_to_deck_with_hooks(
            ascenders_bane_card(),
            crate::relic_effects::AddSource::Other,
        );
    }

    /// Fire `after_room_entered(Event)` for the act-2/3 opening Ancient room
    /// WITHOUT moving `current_room` (Rust keeps the boss room until the next
    /// map move). C# enters the Ancient as an `EventRoom`, whose
    /// `EnterInternal` runs `Hook.AfterRoomEntered` (`EventRoom.cs:81`, both
    /// builds); of the room-entered relics only MawBank reacts to it.
    ///
    /// From here until the next map move C# `CurrentRoom` is that
    /// `EventRoom`, so `in_ancient_room` is raised first (C# pushes the room
    /// before `EnterInternal` runs the hook).
    fn fire_ancient_room_entered(&mut self) {
        self.run_state.in_ancient_room = true;
        let _ = crate::run_effects::dispatch_after_room_entered(
            &mut self.run_state,
            crate::runstate::RoomType::Event,
        );
    }

    /// Handle the final-boss kill — Act-3 boss-clear is the run-end
    /// terminal state. Mirrors Python's `_on_boss_combat_won` path
    /// that sets `self._run_state.is_over = True` /
    /// `self._run_state.player_won = True` when
    /// `post_combat_phase == PHASE_RUN_OVER`
    /// (`sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:1318-1322`).
    ///
    /// **Guards** — returns `false` (no mutation) when any of:
    /// - `combat.is_over` is `false`,
    /// - `combat.player_won` is `false`,
    /// - `self.run_state.current_room` is not [`crate::runstate::RoomType::Boss`],
    /// - `self.run_state.act_index != 3` (Act-1 / Act-2 boss-clear is
    ///   handled by [`Self::advance_act_on_boss_kill`]; this method is
    ///   the Act-3-only terminal sibling).
    ///
    /// **On success**:
    /// - `run_state.is_over = true`
    /// - `run_state.player_won = true`
    /// - `self.phase` → [`Phase::RunOver`]
    /// - returns `true`.
    ///
    /// Bead `sts2-rs-8i1kn` (P9.2.g.3).
    pub fn finish_run_on_final_boss_kill(&mut self, combat: &CombatState) -> bool {
        if !combat.is_over || !combat.player_won {
            return false;
        }
        let room_type = self.run_state.current_room.map(|r| r.room_type);
        if room_type != Some(crate::runstate::RoomType::Boss) {
            return false;
        }
        if self.run_state.act_index != 3 {
            return false;
        }
        self.run_state.is_over = true;
        self.run_state.player_won = true;
        self.phase = Phase::RunOver;
        true
    }

    /// Stamp the run as won (the final boss's reward set has resolved).
    fn stamp_run_won(&mut self) {
        self.run_state.is_over = true;
        self.run_state.player_won = true;
        self.phase = Phase::RunOver;
    }

    /// Debug/coverage override mirroring the scalar subset of the C#
    /// headless `set_player` (`RunSimulator.SetPlayerImpl`): overwrite the
    /// run-state's current/max HP and gold, and — when a combat is live —
    /// propagate the HP override into the mirror creature + legacy
    /// `PlayerCombatState` fields so the d03 unified-Creature invariant
    /// holds either way (same dual-write as
    /// [`crate::full_run::apply_invincible_buffs`]).
    ///
    /// C# writes `player.Creature._currentHp/_maxHp` directly; because STS2
    /// runs combat on that same persistent Creature, a mid-run `set_player`
    /// reaches the active fight. This mirrors that for Rust.
    ///
    /// Each argument is applied only when `Some`. Writes consume no RNG and
    /// fire no hooks, so they do not perturb the run stream — but they DO
    /// perturb combat state, so this must never run on a trace-recorded run
    /// (same contract as the invincible coverage mode).
    pub fn debug_set_player(&mut self, hp: Option<i32>, max_hp: Option<i32>, gold: Option<i32>) {
        if let Some(v) = max_hp {
            self.run_state.max_hp = v;
        }
        if let Some(v) = hp {
            self.run_state.current_hp = v;
        }
        if let Some(v) = gold {
            self.run_state.gold = v;
        }
        if let Some(combat) = self.combat.as_mut() {
            if let Some(uid) = combat.player.creature_uid {
                if let Some(c) = combat.creatures.iter_mut().find(|c| c.id == uid.0) {
                    if let Some(v) = max_hp {
                        c.max_hp = v;
                    }
                    if let Some(v) = hp {
                        c.current_hp = v;
                    }
                }
            }
            if let Some(v) = max_hp {
                combat.player.max_hp = v;
            }
            if let Some(v) = hp {
                combat.player.current_hp = v;
            }
        }
    }

    /// Cross-act state-carry: clear per-act and combat-only fields
    /// while leaving every run-persistent surface untouched. Called
    /// by [`Self::advance_act_on_boss_kill`] before the map regen +
    /// `after_act_entered` dispatch, but also exposed standalone so
    /// future per-character / Neow-driven act transitions can reuse
    /// the same boundary contract.
    ///
    /// **Preserved (run-persistent — explicitly untouched here):**
    /// - `run_state.master_deck`
    /// - `run_state.relics` + `run_state.relic_counters` +
    ///   `run_state.last_obtained_relic`
    /// - `run_state.current_hp` / `max_hp` / `gold`
    /// - `run_state.pael_state` and other cluster-wide trackers
    /// - `run_state.rng` (per-act streams are derivable from the
    ///   master seed; the bundle itself stays put so non-map
    ///   streams keep advancing across acts)
    /// - `run_state.acts` (the per-act registry snapshot)
    /// - `run_state.card_rarity_odds` (Python carries this across
    ///   acts; the rare-pity offset is run-scoped, not act-scoped)
    ///
    /// **Cleared / reset (per-act or combat-only):**
    /// - `self.combat` → `None` (combat-only fields — energy, hand,
    ///   draw, discard, exhaust, status/curse cards — live on
    ///   [`CombatState`] which is reconstructed per fight via the
    ///   `enter_combat` bridge in `sts2-rs-tjn0v`)
    /// - `run_state.current_room` → `None` (the boss room is done;
    ///   the next act has no current room until the map driver
    ///   places the player on the new start node)
    /// - `run_state.unknown_map_point_odds.reset_to_base()` —
    ///   Python's `unknown_odds.reset_to_base()` from `enter_act`
    ///
    /// **Not yet modeled** (Python pin lists these but they're not
    /// ported at this Rust pin — file follow-up sub-beads when the
    /// host fields land):
    /// - `visited_map_coords.clear()` (no field on RunState yet)
    /// - `act_floor = 0` (no field on RunState yet)
    /// - `map_point_history` carry semantics
    ///
    /// Mirrors the cross-act behavior in
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_state.py::enter_act`
    /// (lines 1577-1583), composed with the run-persistent default
    /// of every other field.
    ///
    /// Bead `sts2-rs-oo78v` (P9.2.g.2).
    pub fn carry_to_next_act(&mut self) {
        if let Some(ref c) = self.combat {
            self.run_state.last_combat_turn_number = Some(c.turn_number());
        }
        self.combat = None;
        self.run_state.current_room = None;
        self.run_state.unknown_map_point_odds.reset_to_base();
    }

    /// Top-level run-start sequencer. Mirrors Python
    /// `RunState.initialize_run` (`run_state.py:1466-1479`):
    ///
    /// 1. **Ascension effects** — already applied by
    ///    [`Self::with_ascension`] at construction, NOT re-applied
    ///    here. Python combines construction and `initialize_run`
    ///    over two calls; the Rust port consolidates A3/A4/A5/A7/A10
    ///    into the constructor because every field is set at the same
    ///    boundary and there is no Rust counterpart to Python's
    ///    "construct → mutate fields → initialize" two-step.
    /// 2. **`on_run_created` modifier chain** — identity at the pin
    ///    (`RunState.modifiers: list[Any]` is empty on a fresh run;
    ///    the modifier system isn't ported in Rust yet). Will fold in
    ///    once the modifier registry lands.
    /// 3. **Populate relic grab bag** —
    ///    [`crate::runstate::RunState::populate_relic_grab_bag`] with
    ///    the caller-supplied pre-resolved pools. The workspace dep
    ///    direction (`content → core`) prevents `sts2-core` from
    ///    inverting onto `sts2-content`'s `RelicSpec` rarity registry,
    ///    so the caller (which has access to `sts2-content`) merges
    ///    rarity buckets and hands them in here.
    /// 4. **`after_relic_grab_bags_populated`** — identity (no modifier
    ///    registry; see step 2).
    /// 5. **`_generate_rooms`** — for each act in
    ///    [`crate::runstate::RunState::acts`], populate
    ///    `event_ids_shuffled` from the static `event_ids` slice and
    ///    shuffle in place via the `rng.up_front` stream, then reset
    ///    `events_visited = 0`. Guarded by
    ///    [`crate::runstate::RunState::rooms_generated`] so repeat
    ///    `initialize_run` calls are no-ops at this step. Mirrors
    ///    Python `_generate_rooms` (`run_state.py:1481-1487`). Bead
    ///    `sts2-rs-wk1t6` (P9.2.n follow-up).
    /// 6. **Generate first `ActMap`** — uses the same path as
    ///    [`Self::advance_act_on_boss_kill`]'s map regen
    ///    (`map_rng(act_idx - 1)` + the act's `num_rooms` + the
    ///    `replace_treasure_with_elite = false` Python default), then
    ///    fires the `modify_generated_map` channel so listeners like
    ///    `GoldenCompass` can rewrite layout.
    /// 7. **`after_act_entered`** —
    ///    [`crate::run_effects::dispatch_after_act_entered`] with the
    ///    current `act_index` so LavaRock / FurCoat listeners get their
    ///    entry signal.
    ///
    /// Returns the generated `ActMap` so the caller can store it
    /// wherever it tracks per-act layouts. Bead `sts2-rs-otj0g`
    /// (P9.2.n).
    pub fn initialize_run(
        &mut self,
        grab_bag: Vec<crate::RelicId>,
        grab_bag_fallback: Vec<crate::RelicId>,
        boss_pool: Vec<crate::RelicId>,
    ) -> crate::map::ActMap {
        // Step 3: populate relic grab bag.
        self.run_state
            .populate_relic_grab_bag(grab_bag, grab_bag_fallback, boss_pool);

        // Step 5: _generate_rooms — shuffle each act's event pool via
        // the `up_front` named RNG stream. Idempotent: gated by
        // `rooms_generated` so subsequent `initialize_run` calls
        // (re-init paths) don't re-shuffle.
        if !self.run_state.rooms_generated {
            let version = self.run_state.game_version;
            let act1 = self.run_state.act1;
            for (i, act) in self.run_state.acts.iter_mut().enumerate() {
                // v0.113.0: the same version-aware `own ++ shared` pools
                // `run_room_gen` shuffles (the legacy static `acts.rs`
                // lists lack every v0.113-only event).
                let mut shuffled: Vec<&'static str> =
                    if version >= crate::GameVersion::V0_113_0 && i < 3 {
                        crate::run_room_gen::act_event_pool_for(version, act1, i)
                    } else {
                        act.event_ids.to_vec()
                    };
                self.run_state
                    .rng
                    .up_front
                    .shuffle_for(version, &mut shuffled);
                act.event_ids_shuffled = shuffled;
                act.events_visited = 0;
            }
            self.run_state.rooms_generated = true;
        }

        // Step 6: generate first ActMap. Use the per-act map RNG
        // stream (1-based salt `act_<i>_map`) — pass `act_index - 1`
        // since `RunRngSet::map_rng` takes a 0-based index argument.
        // Per-act map length from the act's `num_rooms` (act 1 = 15 at init,
        // but source it so this stays correct if ever called for a later act);
        // mirrors `RunState::generate_map`.
        let act_idx_gen = i32::from(self.run_state.act_index);
        let act_idx_rng_arg = act_idx_gen.saturating_sub(1);
        let num_rooms = self
            .run_state
            .acts
            .get(act_idx_rng_arg as usize)
            .map_or(crate::acts::DEFAULT_ACT_NUM_ROOMS, |a| {
                i32::from(a.num_rooms)
            });
        let ascension_level = self.run_state.map_ascension();
        let act_index = self.run_state.act_index;
        let act_map = if let Some(blitz) = self.run_state.blitz_act_map(act_index) {
            blitz
        } else {
            let rng = self.run_state.rng.map_rng(act_idx_rng_arg);
            let mut act_map = crate::map_generator::generate_act_map_for(
                self.run_state.game_version,
                num_rooms,
                rng,
                ascension_level,
                false,
                act_idx_gen,
                None,
            );
            self.run_state.modify_generated_map(&mut act_map, act_index);
            act_map
        };

        // Step 7: fire after_act_entered for the run's starting act.
        let _ = crate::run_effects::dispatch_after_act_entered(&mut self.run_state, act_index);

        act_map
    }

    /// Resolve a [`crate::map::MapPointType`] to a concrete
    /// [`crate::runstate::RoomType`] and enter that room. Mirrors the
    /// dispatch Python performs at `_enter_room` (`run_manager.py`):
    /// when the player steps onto an `?` node, roll
    /// [`crate::runstate::RunState::resolve_unknown_room`] (which
    /// consumes the `unknown_map_point` named RNG stream, walks the
    /// `modify_unknown_map_point_room_types` channel for JuzuBracelet
    /// et al., and rolls `UnknownMapPointOdds`); for every other point
    /// type, map directly via [`crate::map::MapPointType::to_room_type`].
    ///
    /// The resolved [`crate::runstate::RoomType`] is wrapped in a
    /// [`crate::runstate::Room`] and routed through
    /// [`crate::runstate::RunState::enter_room`], so the
    /// `after_room_entered` channel (MawBank gold, DreamCatcher card,
    /// etc.) still fires for the resolved type. Returns the resolved
    /// room type so the caller can dispatch to the matching `_enter_*`
    /// phase handler.
    ///
    /// `point_type == MapPointType::Unassigned` is treated as a bug:
    /// `to_room_type` would return `RoomType::Unknown`, which the
    /// resolver does not handle; callers must only pass map-generated
    /// nodes (`is_assigned() == true`).
    ///
    /// Bead `sts2-rs-2h627` (P9.2.h).
    /// Port of C# `RunManager.BuildRoomTypeBlacklist` (RunManager.cs:410):
    /// a `?` room may not roll Shop when the room just left was a Shop, or
    /// when every child node ahead is a Shop. Rust previously passed an empty
    /// blacklist, over-rolling Shop where C# excluded it (RP111/RP139:
    /// cs=event rs=shop). `current_room` is still the PREVIOUS room at this
    /// point — the call runs before `enter_room` records the new one.
    fn build_unknown_room_blacklist(
        &self,
        coord: crate::map::MapCoord,
    ) -> std::collections::BTreeSet<crate::runstate::RoomType> {
        use crate::runstate::RoomType;
        let mut blacklist = std::collections::BTreeSet::new();
        let prev_was_shop = self
            .run_state
            .current_room
            .as_ref()
            .is_some_and(|r| r.room_type == RoomType::Shop);
        let children_all_shop = self.run_state.current_act_map.as_ref().is_some_and(|m| {
            let children = m.children_of(coord);
            !children.is_empty()
                && children
                    .iter()
                    .all(|p| p.point_type == crate::map::MapPointType::Shop)
        });
        if prev_was_shop || children_all_shop {
            blacklist.insert(RoomType::Shop);
        }
        blacklist
    }

    pub fn enter_room_for_point(
        &mut self,
        point_type: crate::map::MapPointType,
    ) -> crate::runstate::RoomType {
        let resolved = if point_type == crate::map::MapPointType::Unknown {
            self.run_state
                .resolve_unknown_room(std::collections::BTreeSet::new())
        } else {
            point_type.to_room_type()
        };
        self.run_state
            .enter_room(crate::runstate::Room::new(resolved));
        resolved
    }

    /// Enter a rest-site room: transition to [`Phase::RestSite`] and
    /// return the offered option list.
    ///
    /// Delegates option generation to
    /// [`crate::runstate::RunState::rest_site_options`], which builds
    /// the base [`Rest`, `Smith`] pair (with `Smith.enabled` keyed off
    /// the deck's upgradable cards) and folds the
    /// `modify_rest_site_options` channel — so relic / modifier
    /// listeners (e.g. `Shovel` enabling `Dig`, `Girya` injecting
    /// `Lift`) get a chance to add or disable choices before the
    /// agent picks.
    ///
    /// Mirrors Python `_enter_rest_site` at
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:739-741`.
    ///
    /// [`Rest`]: crate::runstate::RestSiteOption::Rest
    /// [`Smith`]: crate::runstate::RestSiteOption::Smith
    ///
    /// Bead `sts2-rs-76mdy` (P9.2.d).
    pub fn enter_rest_site(&mut self) -> Vec<crate::runstate::RestSiteOption> {
        self.phase = Phase::RestSite;
        self.run_state.rest_site_options()
    }

    /// Apply a rest-site choice. Delegates the mutation to
    /// [`crate::runstate::RunState::do_rest_site_action`] and, on a
    /// terminal outcome, transitions the run back to
    /// [`Phase::MapChoice`].
    ///
    /// **Terminal outcomes** (phase → `MapChoice`):
    /// - [`Rested`](crate::runstate::RestSiteActionOutcome::Rested)
    /// - [`SmithUpgraded`](crate::runstate::RestSiteActionOutcome::SmithUpgraded)
    /// - [`Hatched`](crate::runstate::RestSiteActionOutcome::Hatched)
    /// - [`Dug`](crate::runstate::RestSiteActionOutcome::Dug)
    /// - [`Cloned`](crate::runstate::RestSiteActionOutcome::Cloned)
    /// - [`Unsupported`](crate::runstate::RestSiteActionOutcome::Unsupported)
    ///   (deferred variant — handler not yet ported; the run still
    ///   advances so simulation can continue past partial content)
    ///
    /// **Non-terminal outcomes** (phase stays at `RestSite`):
    /// - [`Disabled`](crate::runstate::RestSiteActionOutcome::Disabled)
    ///   — a disabled option (C# `IsEnabled == false`) is unclickable
    ///   (`NRestSiteButton.cs:229`); nothing changes and the rest site
    ///   stays open. It used to consume the room — a free skip.
    /// - [`SmithAwaitingChoice`](crate::runstate::RestSiteActionOutcome::SmithAwaitingChoice)
    ///   — a `pending_choice` is open over the upgradable cards. The
    ///   caller resolves it via
    ///   [`RunState::resolve_pending_card_choice`] and applies the
    ///   upgrade out-of-band; the rest-site phase exits on the next
    ///   `do_rest_site_action` call (or the caller transitions
    ///   directly once the upgrade lands).
    ///
    /// Mirrors `_do_rest_site` at
    /// `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py:1589-1638`.
    /// The Python `should_disable_remaining_rest_site_options` /
    /// re-prompt path (multi-choice rest sites) is **not** modeled
    /// here — the engine's outcome enum collapses to a single-pick
    /// transition. File a follow-up sub-bead when a relic that
    /// requires the multi-pick surface lands.
    ///
    /// [`RunState::resolve_pending_card_choice`]: crate::runstate::RunState::resolve_pending_card_choice
    ///
    /// Bead `sts2-rs-76mdy` (P9.2.d).
    pub fn do_rest_site_action(
        &mut self,
        chosen: crate::runstate::RestSiteOption,
    ) -> crate::runstate::RestSiteActionOutcome {
        let outcome = self.run_state.do_rest_site_action(chosen);
        use crate::runstate::RestSiteActionOutcome as O;
        match outcome {
            // GH #1619: Cook's removal select is cancelable; the option is
            // used only once both cards are picked (`do_deferred_deck_pick`).
            O::Cooked
                if self.run_state.deck_select_screens
                    && self.run_state.pending_deck_removals > 0 =>
            {
                self.run_state.cook_select_open = true;
            }
            O::Rested { .. }
            | O::SmithUpgraded { .. }
            | O::Hatched
            | O::Evolved
            | O::Restored
            | O::Dug { .. }
            | O::Kindled
            | O::Lifted
            | O::Cooked
            | O::Cloned
            | O::Unsupported => {
                // A heal offers the `ModifyRestSiteHealRewards` list right away
                // (`HealRestSiteOption.cs:112-113` → `RewardsCmd.OfferCustom`):
                // Tiny Mailbox's 2 potions land on the belt before the player
                // leaves the rest site, and a Dream Catcher card is picked
                // there. `RunState::rest_site_heal` only queues them on
                // `pending_rewards`, so drain them here, through the
                // card-reward router when a card was queued. Left queued, the
                // potions only reached the belt at the next reward drain, rolled
                // later in the Rewards stream.
                // A dug relic's own pickup rewards (Shovel → e.g. Lost
                // Coffer) are offered the same way.
                let dug_pickup_pending = matches!(outcome, O::Dug { .. })
                    && (!self.run_state.relic_rewards.is_empty()
                        || !self.run_state.pending_card_selects.is_empty());
                let succeeded = !matches!(outcome, O::Unsupported);
                if self.run_state.pending_rewards.is_empty() && !dug_pickup_pending {
                    self.phase = Phase::MapChoice;
                    if succeeded {
                        self.finish_rest_site_option(chosen);
                    }
                } else {
                    self.phase = Phase::CardReward;
                    // Decide before draining: the drain may finish the
                    // rewards synchronously and consume the resume flag.
                    if succeeded {
                        self.finish_rest_site_option(chosen);
                    }
                    self.advance_after_card_reward();
                }
            }
            // A disabled option (or a request blocked by an open pending
            // choice) changes nothing and the rest site stays open: C# ignores
            // the click on an unclickable button.
            O::SmithAwaitingChoice | O::Disabled => {}
        }
        outcome
    }
}

// Public accessors added by bead `sts2-rs-ze744` (R-Act1-Replay W5a):
// expose the currently-offered card-reward CardId list so the Python
// replay driver can match scraped `card_choices[*].card_id` against
// the engine's offer and dispatch the matching `PickCardReward{Some(idx)}`.
// Lives in a separate `impl` block to avoid touching the dispatch core
// (which is concurrently being extended by sibling W5b smith work).
impl RunManager {
    /// Currently-offered card-reward [`crate::cards::CardId`] list for
    /// the `Phase::CardReward` sub-state. Empty when no card-reward
    /// fan-out is pending (e.g. relic-only reward, or outside the
    /// CardReward phase entirely).
    ///
    /// Bead `sts2-rs-ze744` (W5a). Mirrors the index space used by
    /// [`RunAction::PickCardReward`] — `card_reward_options()[i]` is
    /// the card offered at `idx = i`.
    #[must_use]
    pub fn card_reward_options(&self) -> &[crate::cards::CardId] {
        &self.card_reward_options
    }

    /// Per-option upgrade flags parallel to [`Self::card_reward_options`]
    /// (SilverCrucible pre-upgrades, act-2+ upgrade rolls). May be shorter
    /// than the options list (choose-screen / bundle offerings carry no
    /// upgrade state) — missing entries mean "not upgraded". On-screen
    /// player-visible info, exposed for the run-AI `VisibleRunView`
    /// feature chokepoint (full-run-AI plan §2.5, bead `sts2-rs-40ikw.5`).
    #[must_use]
    pub fn card_reward_upgraded_flags(&self) -> &[bool] {
        &self.card_reward_upgraded
    }

    /// Per-option enchantments parallel to [`Self::card_reward_options`]
    /// (a relic stamp such as FresnelLens's Nimble or SilkenTress's Glam,
    /// GH #806). Same shape rule as [`Self::card_reward_upgraded_flags`]:
    /// may be shorter than the options list, and a missing entry means "not
    /// enchanted". Read by the PPO obs (GH #947), which used to featurize a
    /// stamped option as the bare card.
    #[must_use]
    pub fn card_reward_enchantments(&self) -> &[crate::cards::CardEnchantments] {
        &self.card_reward_enchantments
    }

    /// When the current `CardReward` offering is a Scroll Boxes bundle pick,
    /// returns the packs (`[[CardId; 3]; 2]`-shaped — one inner `Vec` per
    /// selectable pack, aligned with `PickCardReward{Some(i)}`). `None` for an
    /// ordinary single-card reward. Lets a host render the "choose 1 of N
    /// packs" screen instead of a single-card fan-out.
    #[must_use]
    pub fn card_reward_bundles(&self) -> Option<&[Vec<crate::cards::CardId>]> {
        self.card_reward_bundles.as_deref()
    }

    /// `true` while the current `CardReward` offering is a *choose screen*
    /// (C# `CardSelectCmd.FromChooseACardScreen` — HeftyTablet /
    /// LeadPaperweight) rather than a post-combat card reward. Hosts render
    /// it as a skippable 1-of-N `card_select` (min 0 / max 1), matching the
    /// C# headless decision vocabulary. Bead 6ynt.4.deck-add / GH #34.
    #[must_use]
    pub const fn card_offer_choose_screen(&self) -> bool {
        self.card_offer_choose_screen
    }

    /// Whether the open choose screen may be skipped: `false` for a pick the
    /// game forces (Brain Leech's Share Knowledge grid, `Cancelable = false`),
    /// `true` otherwise.
    #[must_use]
    pub const fn card_offer_can_skip(&self) -> bool {
        self.card_offer_can_skip
    }
}

/// Which deck select [`RunManager::deferred_deck_select`] found open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeckSelectKind {
    Removal,
    Upgrade,
    Transform,
    Enchant,
}

impl DeckSelectKind {
    /// The pick action at `idx`.
    const fn action(self, idx: usize) -> RunAction {
        match self {
            Self::Removal => RunAction::RemoveDeckCard { idx },
            Self::Upgrade => RunAction::UpgradeDeckCard { idx },
            Self::Transform => RunAction::TransformDeckCard { idx },
            Self::Enchant => RunAction::EnchantDeckCard { idx },
        }
    }

    /// `idx` when `action` is this select's pick.
    const fn idx_of(self, action: RunAction) -> Option<usize> {
        match (self, action) {
            (Self::Removal, RunAction::RemoveDeckCard { idx })
            | (Self::Upgrade, RunAction::UpgradeDeckCard { idx })
            | (Self::Transform, RunAction::TransformDeckCard { idx })
            | (Self::Enchant, RunAction::EnchantDeckCard { idx }) => Some(idx),
            _ => None,
        }
    }
}

/// An open pick-N deck select whose picks wait for the last one (GH #1621).
#[derive(Clone, Copy, Debug)]
struct DeferredDeckSelect {
    kind: DeckSelectKind,
    /// Cards the select offered when it opened.
    offer_len: usize,
    /// Picks that complete it: N, or every card when fewer are offered.
    target: usize,
}

/// Where a reward of a combat room's set lives once populated, for
/// [`RunManager::offer_first_sorted_card_reward`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewardSlot {
    /// The room's own card reward (the open slate).
    Room,
    /// A card reward queued on `pending_rewards` at this index.
    Queued(usize),
    /// Anything else (gold, potion, relic, ...).
    Other,
}

/// C# `RewardsSetIndex` of a populated reward: Gold 1, Potion 2, Relic 3,
/// SpecialCard 4, Card 5, CardRemoval 7. A pre-resolved `Reward::Card` among
/// an event fight's `ExtraRewards` is its `SpecialCardReward`.
const fn extra_reward_set_index(reward: &crate::runstate::Reward) -> u8 {
    use crate::runstate::Reward;
    match reward {
        Reward::Gold { .. } => 1,
        Reward::Potion(_) => 2,
        Reward::Relic(_) => 3,
        Reward::Card(_) => 4,
        Reward::RemoveCard { .. } => 7,
        _ => 6,
    }
}

/// The order .NET `List<T>.Sort` leaves `keys` in, as source indices: the
/// introsort's small-size paths (`ArraySortHelper.IntroSort`): 2 items
/// `SwapIfGreater`, 3 items the (0,1) (0,2) (1,2) swap network, up to 16 an
/// insertion sort. Larger sets (never a reward set) fall back to a stable
/// sort.
fn dotnet_list_sort_order(keys: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    let swap_if_greater = |order: &mut Vec<usize>, i: usize, j: usize| {
        if keys[order[i]] > keys[order[j]] {
            order.swap(i, j);
        }
    };
    match keys.len() {
        0 | 1 => {}
        2 => swap_if_greater(&mut order, 0, 1),
        3 => {
            swap_if_greater(&mut order, 0, 1);
            swap_if_greater(&mut order, 0, 2);
            swap_if_greater(&mut order, 1, 2);
        }
        _ => order.sort_by_key(|&i| keys[i]),
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RelicId;

    // -----------------------------------------------------------------
    // parity map_gold_necro: `do_card_reward_pick` must fire the run-side
    // `on_card_added_to_deck` channel for EVERY card it adds to the master
    // deck — single-pick, Scroll-Boxes bundle, and choose-screen post-add.
    //
    // C# `CardReward.cs:173 CardPileCmd.Add(.., Deck)` → `CardPileCmd.cs:583
    // Hook.AfterCardChangedPiles` runs per successful deck add; `LuckyFysh.cs`
    // overrides that hook to grant `GoldVar(15)` per card. The Rust card-reward
    // path raw-pushed cards without dispatching the channel, so a LuckyFysh
    // holder missed its 15 gold on every card-reward pick. These tests register
    // a counting/gold-granting stub on the channel and assert the firing sites
    // dispatch once per added card. (The full LuckyFysh integration is covered
    // by `uncommon.rs::lucky_fysh_*` in sts2-content, where the real listener
    // is installed.)
    // -----------------------------------------------------------------

    /// Stub `on_card_added_to_deck` listener: grants a fixed +15 gold per
    /// dispatch, mirroring LuckyFysh's `GoldVar(15)`.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn map_gold_necro_stub(
        rs: &mut crate::runstate::RunState,
        _ctx: &crate::run_effects::CardAddedRunCtx,
    ) -> crate::EffectResult {
        rs.gain_gold(15);
        crate::EffectResult::Resolved
    }

    fn register_map_gold_necro_stub() {
        crate::run_effects::register_on_card_added_to_deck(
            RelicId::LuckyFysh,
            map_gold_necro_stub as crate::run_effects::OnCardAddedToDeckRunFn,
        );
    }

    #[test]
    #[serial_test::serial(global_registry)]
    fn map_gold_necro_single_pick_fires_card_added_channel() {
        register_map_gold_necro_stub();
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.card_reward_options = vec![crate::cards::CardId::Bash];
        let gold_before = rm.run_state.gold;
        let result = rm.do_card_reward_pick(Some(0));
        assert_eq!(result, ActionResult::Advanced);
        // Exactly one card added → exactly one +15 gold grant.
        assert_eq!(rm.run_state.gold, gold_before + 15);
    }

    #[test]
    #[serial_test::serial(global_registry)]
    fn map_gold_necro_bundle_fires_per_card() {
        register_map_gold_necro_stub();
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        // A Scroll-Boxes bundle pack with three cards: all three land in the
        // deck (no skip), so all three fire the channel → +45 gold.
        rm.card_reward_bundles = Some(vec![vec![
            crate::cards::CardId::Bash,
            crate::cards::CardId::StrikeIronclad,
            crate::cards::CardId::DefendIronclad,
        ]]);
        rm.card_reward_options = vec![crate::cards::CardId::Bash];
        let gold_before = rm.run_state.gold;
        let result = rm.do_card_reward_pick(Some(0));
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before + 3 * 15);
    }

    #[test]
    #[serial_test::serial(global_registry)]
    fn map_gold_necro_choose_screen_post_add_fires_per_card() {
        register_map_gold_necro_stub();
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        // Choose-screen pick (HeftyTablet-style): the chosen option PLUS the
        // deferred post-add cards each fire the channel. One option + two
        // post-add cards = three deck adds → +45 gold.
        rm.card_offer_choose_screen = true;
        rm.card_reward_options = vec![crate::cards::CardId::Thrash];
        let mk = |id| {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = id;
            c
        };
        rm.pending_choose_screen_post_add = vec![
            mk(crate::cards::CardId::Injury),
            mk(crate::cards::CardId::Injury),
        ];
        let gold_before = rm.run_state.gold;
        let result = rm.do_card_reward_pick(Some(0));
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before + 3 * 15);
    }

    #[test]
    fn new_ironclad_pulls_starter_pack_from_registry() {
        let rm = RunManager::new(0, CharacterId::Ironclad);
        assert_eq!(rm.run_state.max_hp, 80);
        assert_eq!(rm.run_state.current_hp, 80);
        assert_eq!(rm.run_state.gold, 99);
        assert_eq!(rm.run_state.relics, vec![RelicId::BurningBlood]);
        assert_eq!(rm.heal_after_combat, 6);
    }

    #[test]
    fn debug_set_player_overrides_run_state_scalars_selectively() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        // Only the `Some` fields are applied; `None` leaves the value alone.
        rm.debug_set_player(Some(100_000), Some(100_000), None);
        assert_eq!(rm.run_state.current_hp, 100_000);
        assert_eq!(rm.run_state.max_hp, 100_000);
        assert_eq!(rm.run_state.gold, 99, "gold untouched when None");
        rm.debug_set_player(None, None, Some(1234));
        assert_eq!(rm.run_state.gold, 1234);
        assert_eq!(rm.run_state.current_hp, 100_000, "hp untouched when None");
    }

    #[test]
    fn new_silent_starter_pack() {
        let rm = RunManager::new(42, CharacterId::Silent);
        assert_eq!(rm.run_state.max_hp, 70);
        assert_eq!(rm.run_state.relics, vec![RelicId::RingOfTheSnake]);
        assert_eq!(rm.heal_after_combat, 0);
    }

    #[test]
    fn initial_phase_is_map_choice() {
        let rm = RunManager::new(0, CharacterId::Ironclad);
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(!rm.is_over());
    }

    // ── g24zv: `with_neow_start()` builder ──────────────────────────────

    #[test]
    fn with_neow_start_lands_in_event_phase_with_neow_active() {
        let rm = RunManager::new(0, CharacterId::Ironclad).with_neow_start();
        assert_eq!(rm.phase(), Phase::Event);
        assert_eq!(
            rm.run_state.current_event,
            Some(crate::events::EventId::Neow)
        );
        assert!(
            rm.run_state.neow_offers.is_some(),
            "with_neow_start populates the offer cache"
        );
    }

    #[test]
    fn with_neow_start_offers_are_deterministic_per_seed() {
        let a = RunManager::new(123, CharacterId::Ironclad).with_neow_start();
        let b = RunManager::new(123, CharacterId::Ironclad).with_neow_start();
        assert_eq!(a.run_state.neow_offers, b.run_state.neow_offers);
    }

    #[test]
    fn with_neow_start_event_choice_advances_to_map_choice() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_neow_start();
        // Without any content-callbacks wired (`RunManager::new` ships
        // zero callbacks), the engine falls back to a single
        // `EventChoice { idx: 0 }` entry — the broader 3-option
        // enumeration is verified separately via
        // `with_event_option_count_callback_enumerates_all_options`
        // below and end-to-end through
        // `run_callbacks::tests::neow_choice_at_idx_2_grants_cursed_relic`.
        assert_eq!(
            rm.get_available_actions(),
            vec![RunAction::EventChoice { idx: 0 }]
        );
        let result = rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn multi_page_event_choice_stays_in_event_phase_until_finished() {
        // Bead `sts2-rs-m3n0g.3`: a multi-page event's intermediate page
        // leaves `current_event` SET (the dispatcher skips
        // `exit_event_room` on a not-finished outcome). `do_event_choice`
        // must then KEEP `Phase::Event` so the next page is presented,
        // only transitioning to the map once a finished page clears the
        // event. Simulated here with a 2-page resolve callback keyed off
        // `event_state.page`.
        fn two_page_resolve(rs: &mut crate::runstate::RunState, _idx: usize) -> bool {
            if rs.event_state.page == 0 {
                rs.event_state.page = 1; // linger: current_event stays Some
            } else {
                rs.exit_event_room(); // final page: clear current_event
            }
            true
        }
        let callbacks = ContentCallbacks {
            resolve_event_at: Some(two_page_resolve),
            ..Default::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state
            .enter_event_room(crate::events::EventId::DollRoom);
        rm.phase = Phase::Event;

        // Page-0 choice: lingers, so we stay in the event.
        let r1 = rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(r1, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::Event, "intermediate page keeps Event");
        assert!(rm.run_state.current_event.is_some());

        // Page-1 choice: finishes, so the run advances to the map.
        let r2 = rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(r2, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice, "finished page exits to map");
        assert!(rm.run_state.current_event.is_none());
    }

    #[test]
    fn with_event_option_count_callback_enumerates_all_options() {
        // Bead sts2-rs-nzdz1: when an `event_option_count` callback is
        // wired and reports N > 0, `get_available_actions` enumerates
        // one `EventChoice { idx }` per option. Uses a test-only
        // count-3 stub so the engine layer can assert the
        // enumeration shape without depending on sts2-content.
        fn count_three(_: &crate::runstate::RunState) -> usize {
            3
        }
        let callbacks = ContentCallbacks {
            event_option_count: Some(count_three),
            ..Default::default()
        };
        let rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(callbacks)
            .with_neow_start();
        assert_eq!(
            rm.get_available_actions(),
            vec![
                RunAction::EventChoice { idx: 0 },
                RunAction::EventChoice { idx: 1 },
                RunAction::EventChoice { idx: 2 },
            ]
        );
    }

    #[test]
    fn disabled_event_option_is_not_an_action() {
        // GH #885: a disabled option is left out, and the options after it
        // keep their presented idx. All-disabled offers every option.
        fn count_three(_: &crate::runstate::RunState) -> usize {
            3
        }
        fn middle_off(_: &crate::runstate::RunState, idx: usize) -> bool {
            idx != 1
        }
        fn all_off(_: &crate::runstate::RunState, _: usize) -> bool {
            false
        }
        let rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(ContentCallbacks {
                event_option_count: Some(count_three),
                event_option_enabled: Some(middle_off),
                ..Default::default()
            })
            .with_neow_start();
        assert_eq!(
            rm.get_available_actions(),
            vec![
                RunAction::EventChoice { idx: 0 },
                RunAction::EventChoice { idx: 2 },
            ]
        );
        let rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(ContentCallbacks {
                event_option_count: Some(count_three),
                event_option_enabled: Some(all_off),
                ..Default::default()
            })
            .with_neow_start();
        assert_eq!(rm.get_available_actions().len(), 3);
    }

    #[test]
    fn event_option_count_zero_falls_back_to_idx_zero() {
        // Defensive: a callback that returns 0 (e.g. current_event is
        // None at the time `get_available_actions` is called — engine
        // will lazily pick inside `resolve_event_at`) must NOT collapse
        // the action list to empty. Fall back to the single idx=0
        // entry so the legacy first-option driver path still works.
        fn count_zero(_: &crate::runstate::RunState) -> usize {
            0
        }
        let callbacks = ContentCallbacks {
            event_option_count: Some(count_zero),
            ..Default::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        // Force Phase::Event without pre-binding current_event so the
        // count callback sees the None case.
        rm.phase = Phase::Event;
        assert_eq!(
            rm.get_available_actions(),
            vec![RunAction::EventChoice { idx: 0 }]
        );
    }

    /// Regression for `sts2-rs-6dtxp`: a combat resting at
    /// `PlayerTurnStart` with a deferred-turn-setup `pending_choice`
    /// must surface a `CombatResolveChoice` (NOT a bogus `EndTurn`), and
    /// taking it must resume turn-setup to `PlayerPlayPhase` without
    /// tripping the `end_player_turn_phase_one` `PlayerPlayPhase`
    /// `debug_assert`. Before the fix, `get_available_actions` dropped
    /// the `ResolveChoice` and injected an `EndTurn` fallback; driving
    /// that `EndTurn` re-entered `end_player_turn_phase_one` at
    /// `PlayerTurnStart` and panicked.
    #[test]
    fn combat_pending_choice_surfaces_resolve_not_endturn() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::Combat;

        let combat = crate::CombatState {
            phase: crate::CombatPhase::PlayerTurnStart,
            pending_turn_setup_resume: true,
            pending_curse_choice: None,
            pending_potion_hook_resume: None,
            pending_enemy_exec_resume: None,
            enemy_side_capture: None,
            enemy_side_replay: None,
            pending_choice: Some(crate::PendingChoice {
                kind: crate::ChoiceKind::CardSelect,
                options: Vec::new(),
                min_select: 0,
                max_select: 0,
                can_skip: false,
                post_effect: None,
                picked: smallvec::SmallVec::new(),
            }),
            ..crate::CombatState::default()
        };
        rm.combat = Some(combat);

        let actions = rm.get_available_actions();
        assert!(
            !actions.contains(&RunAction::EndTurn),
            "must not surface a bogus EndTurn while a choice is open: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, RunAction::CombatResolveChoice { .. })),
            "must surface CombatResolveChoice: {actions:?}"
        );

        // Resolving the (empty) choice resumes the deferred turn-setup,
        // advancing the combat to PlayerPlayPhase without panic.
        let res = rm.take_action(RunAction::CombatResolveChoice { option: None });
        assert_eq!(res, ActionResult::Advanced);
        let combat = rm.combat.as_ref().expect("combat slot set");
        assert!(combat.pending_choice.is_none(), "choice cleared");
        assert_eq!(combat.phase, crate::CombatPhase::PlayerPlayPhase);
    }

    /// A mid-play-phase combat choice is also resolvable through the run
    /// loop (no bogus EndTurn, no abandonment). Resolving leaves the
    /// combat in `PlayerPlayPhase` (no turn-setup resume here).
    #[test]
    fn combat_pending_choice_in_play_phase_is_resolvable() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::Combat;

        let combat = crate::CombatState {
            phase: crate::CombatPhase::PlayerPlayPhase,
            pending_choice: Some(crate::PendingChoice {
                kind: crate::ChoiceKind::CardSelect,
                options: Vec::new(),
                min_select: 0,
                max_select: 0,
                can_skip: false,
                post_effect: None,
                picked: smallvec::SmallVec::new(),
            }),
            ..crate::CombatState::default()
        };
        rm.combat = Some(combat);

        let actions = rm.get_available_actions();
        assert!(!actions.contains(&RunAction::EndTurn));
        assert!(actions
            .iter()
            .any(|a| matches!(a, RunAction::CombatResolveChoice { .. })));

        let res = rm.take_action(RunAction::CombatResolveChoice { option: None });
        assert_eq!(res, ActionResult::Advanced);
        let combat = rm.combat.as_ref().expect("combat slot set");
        assert!(combat.pending_choice.is_none());
        assert_eq!(combat.phase, crate::CombatPhase::PlayerPlayPhase);
    }

    /// A held potion is surfaced as a `RunAction::DrinkPotion` during
    /// combat, and taking it consumes the combat-belt slot. (Effect
    /// dispatch is a no-op here — no content registry is installed in a
    /// bare sts2-core test — but the slot is consumed regardless, which
    /// is what the run-action surface must guarantee.)
    #[test]
    fn drink_potion_run_action_consumes_combat_belt_slot() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::Combat;

        let mut combat = crate::CombatState {
            phase: crate::CombatPhase::PlayerPlayPhase,
            ..crate::CombatState::default()
        };
        let _ = combat.init_player_creature();
        combat
            .player
            .potions
            .push(crate::potions::PotionKind::BlockPotion);
        combat
            .player
            .potions
            .push(crate::potions::PotionKind::FirePotion);
        rm.combat = Some(combat);

        // Both held potions are offered as DrinkPotion actions.
        let actions = rm.get_available_actions();
        let drink_slots: Vec<usize> = actions
            .iter()
            .filter_map(|a| match a {
                RunAction::DrinkPotion { potion_slot, .. } => Some(*potion_slot),
                _ => None,
            })
            .collect();
        assert_eq!(
            drink_slots,
            vec![0, 1],
            "one DrinkPotion per held slot: {actions:?}"
        );

        let res = rm.take_action(RunAction::DrinkPotion {
            potion_slot: 0,
            target: None,
        });
        assert_eq!(res, ActionResult::Advanced);
        let combat = rm.combat.as_ref().expect("combat slot set");
        assert_eq!(
            combat.player.potions.as_slice(),
            [crate::potions::PotionKind::FirePotion],
            "slot 0 (BlockPotion) consumed, FirePotion shifts down",
        );
    }

    /// An out-of-range `DrinkPotion` slot is rejected rather than
    /// panicking on the belt index.
    #[test]
    fn drink_potion_out_of_range_slot_is_rejected() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::Combat;
        let combat = crate::CombatState {
            phase: crate::CombatPhase::PlayerPlayPhase,
            ..crate::CombatState::default()
        };
        rm.combat = Some(combat);
        let res = rm.take_action(RunAction::DrinkPotion {
            potion_slot: 9,
            target: None,
        });
        assert_eq!(res, ActionResult::InvalidForPhase);
    }

    #[test]
    fn default_new_does_not_roll_neow_offers() {
        // Per bead g24zv, RunManager::new (without the builder) is
        // unchanged — no Neow roll, no Event phase. Keeps the ~75
        // existing run_manager tests passing without modification.
        let rm = RunManager::new(0, CharacterId::Ironclad);
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(rm.run_state.current_event.is_none());
        assert!(rm.run_state.neow_offers.is_none());
    }

    // ── 7kl4f foundation: act-1 map exists at Phase::MapChoice ──────

    #[test]
    fn new_generates_act_1_map_so_map_choice_has_children_to_enumerate() {
        let rm = RunManager::new(7, CharacterId::Ironclad);
        let act_map = rm
            .run_state
            .current_act_map
            .as_ref()
            .expect("RunManager::new populates the act-1 map");
        assert!(act_map.start.is_some(), "start node placed");
        assert!(act_map.boss.is_some(), "boss node placed");
        assert!(!act_map.points.is_empty(), "map has nodes");
    }

    #[test]
    fn new_map_generation_is_deterministic_under_same_seed() {
        let a = RunManager::new(42, CharacterId::Ironclad);
        let b = RunManager::new(42, CharacterId::Ironclad);
        let ma = a.run_state.current_act_map.as_ref().unwrap();
        let mb = b.run_state.current_act_map.as_ref().unwrap();
        assert_eq!(ma.start, mb.start);
        assert_eq!(ma.boss, mb.boss);
        assert_eq!(
            ma.points.iter().map(|p| p.point_type).collect::<Vec<_>>(),
            mb.points.iter().map(|p| p.point_type).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn take_action_endturn_during_map_choice_is_invalid_for_phase() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        assert_eq!(
            rm.take_action(RunAction::EndTurn),
            ActionResult::InvalidForPhase
        );
        // Wrong-phase actions don't advance the state machine.
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn run_over_take_action_returns_run_over() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::RunOver);
        assert!(rm.is_over());
        assert_eq!(rm.take_action(RunAction::EndTurn), ActionResult::RunOver);
    }

    #[test]
    fn card_reward_actions_emit_relic_variants_when_only_relic_rewards_pending() {
        // Bead `sts2-rs-7kl4f`: when CardReward is reached with no card
        // options remaining (e.g. a relic reward from an event flowed
        // into the CardReward phase), enumeration must surface the
        // PickRelicReward / SkipRelic pair so the caller can drain the
        // queue without getting stuck on PickCardReward variants that
        // route to an empty option list.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        assert!(rm.card_reward_options.is_empty());
        assert!(rm.run_state.relic_rewards.is_empty());
        // (c): both empty → no actions (stuck-loop visible).
        assert!(rm.get_available_actions().is_empty());

        // (b): relic-reward-only fan-out.
        rm.run_state
            .relic_rewards
            .push(crate::runstate::RelicReward::new(RelicId::BurningBlood));
        let actions = rm.get_available_actions();
        assert_eq!(actions.len(), 2, "{actions:?}");
        assert!(actions.contains(&RunAction::PickRelicReward));
        assert!(actions.contains(&RunAction::SkipRelic));

        // (a): card-options take priority over relic-reward fan-out.
        rm.card_reward_options.push(crate::cards::CardId::Bash);
        let actions = rm.get_available_actions();
        assert!(actions
            .iter()
            .all(|a| matches!(a, RunAction::PickCardReward { .. })));
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(0) }));
        assert!(actions.contains(&RunAction::PickCardReward { idx: None }));
    }

    /// A select the game opens with `Cancelable = false` (Brain Leech's
    /// Share Knowledge grid, `BrainLeech.cs:67-70`) has no skip: no
    /// `PickCardReward { idx: None }`, no Pael's Wing sacrifice, and a skip
    /// taken anyway is refused.
    #[test]
    fn a_no_skip_card_select_offers_and_takes_no_skip() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.run_state.relics.push(crate::RelicId::PaelsWing);
        let mut select = crate::runstate::PendingCardSelect::from_options(vec![
            crate::cards::CardId::Bash,
            crate::cards::CardId::Anger,
        ]);
        select.can_skip = false;
        rm.run_state.pending_card_selects.push(select);
        rm.advance_after_card_reward();
        assert!(rm.card_offer_choose_screen());
        assert!(!rm.card_offer_can_skip());
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            [
                RunAction::PickCardReward { idx: Some(0) },
                RunAction::PickCardReward { idx: Some(1) }
            ]
        );
        assert_eq!(
            rm.take_action(RunAction::PickCardReward { idx: None }),
            ActionResult::InvalidForPhase
        );
        assert_eq!(
            rm.take_action(RunAction::PickCardReward { idx: Some(1) }),
            ActionResult::Advanced
        );
        assert!(
            rm.card_offer_can_skip(),
            "the next offer is skippable again"
        );
    }

    #[test]
    fn pending_card_select_drains_into_card_reward_then_back_to_map() {
        // Bead `sts2-rs-w6hdj` (W9d): a custom card-select queued on
        // `RunState.pending_card_selects` (HeftyTablet's 3-Rare offer)
        // must drain into `card_reward_options` once the relic-reward
        // queue is empty, surface as a normal PickCardReward fan-out
        // (with skip), and clear back to MapChoice once picked.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.run_state
            .pending_card_selects
            .push(crate::runstate::PendingCardSelect::from_options(vec![
                crate::cards::CardId::Bash,
                crate::cards::CardId::Anger,
            ]));
        // No card/relic rewards ahead → advance drains the select.
        rm.advance_after_card_reward();
        assert_eq!(
            rm.card_reward_options(),
            &[crate::cards::CardId::Bash, crate::cards::CardId::Anger]
        );
        assert!(rm.run_state.pending_card_selects.is_empty());
        assert_eq!(rm.phase(), Phase::CardReward);
        // The drained offering is marked as a choose screen (C#
        // FromChooseACardScreen → headless `card_select`, not
        // `card_reward`).
        assert!(rm.card_offer_choose_screen());
        // Skip is offered (canSkip: true).
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickCardReward { idx: None }));
        // Picking the first option adds it and returns to the map.
        assert_eq!(
            rm.take_action(RunAction::PickCardReward { idx: Some(0) }),
            ActionResult::Advanced
        );
        assert!(rm
            .run_state
            .master_deck
            .iter()
            .any(|c| c.card_id == crate::cards::CardId::Bash));
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(!rm.card_offer_choose_screen());
    }

    #[test]
    fn choose_screen_post_add_lands_after_chosen_card_on_pick_and_on_skip() {
        // C# HeftyTablet adds `[chosen?, Injury]` in ONE CardPileCmd.Add
        // AFTER the select resolves — the deck-tail order is
        // chosen-then-Injury on a pick, and the Injury alone on a skip.
        let mk_post = || {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = crate::cards::CardId::Injury;
            vec![c]
        };
        // Pick path.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.run_state
            .pending_card_selects
            .push(crate::runstate::PendingCardSelect::with_post_add(
                vec![crate::cards::CardId::Bash],
                mk_post(),
            ));
        rm.advance_after_card_reward();
        let deck_before = rm.run_state.master_deck.len();
        assert_eq!(
            rm.take_action(RunAction::PickCardReward { idx: Some(0) }),
            ActionResult::Advanced
        );
        let deck = &rm.run_state.master_deck;
        assert_eq!(deck.len(), deck_before + 2);
        assert_eq!(deck[deck.len() - 2].card_id, crate::cards::CardId::Bash);
        assert_eq!(deck[deck.len() - 1].card_id, crate::cards::CardId::Injury);
        // Skip path: the post-add still lands.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.run_state
            .pending_card_selects
            .push(crate::runstate::PendingCardSelect::with_post_add(
                vec![crate::cards::CardId::Bash],
                mk_post(),
            ));
        rm.advance_after_card_reward();
        let deck_before = rm.run_state.master_deck.len();
        assert_eq!(
            rm.take_action(RunAction::PickCardReward { idx: None }),
            ActionResult::Advanced
        );
        let deck = &rm.run_state.master_deck;
        assert_eq!(deck.len(), deck_before + 1);
        assert_eq!(deck[deck.len() - 1].card_id, crate::cards::CardId::Injury);
        assert!(!rm.card_offer_choose_screen());
    }

    #[test]
    fn transform_deck_card_preempts_and_applies_remove_then_append() {
        // Interactive transform (NewLeaf): pending picks preempt the phase
        // with one TransformDeckCard per deck card; resolving rolls the
        // replacement via the content callback and applies the C# Deck-pile
        // shape (remove original, append replacement at the tail).
        // The Option wrap is dictated by the callback signature.
        #[allow(clippy::unnecessary_wraps)]
        fn fake_roll(
            _rs: &mut RunState,
            _original: crate::cards::CardId,
            _event_stream: Option<(&'static str, u32)>,
        ) -> Option<crate::cards::Card> {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = crate::cards::CardId::Anger;
            Some(c)
        }
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.callbacks.roll_transform_replacement = Some(fake_roll);
        rm.run_state.interactive_card_transform = true;
        for id in [
            crate::cards::CardId::Bash,
            crate::cards::CardId::StrikeIronclad,
            crate::cards::CardId::DefendIronclad,
        ] {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = id;
            rm.run_state.master_deck.push(c);
        }
        assert!(rm.run_state.offer_transform_cards_reward(1));
        assert_eq!(rm.run_state.pending_deck_transforms.len(), 1);
        let actions = rm.get_available_actions();
        assert_eq!(actions.len(), rm.run_state.master_deck.len());
        assert!(actions
            .iter()
            .all(|a| matches!(a, RunAction::TransformDeckCard { .. })));
        let deck_len = rm.run_state.master_deck.len();
        let original = rm.run_state.master_deck[0].card_id;
        assert_eq!(
            rm.take_action(RunAction::TransformDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert!(rm.run_state.pending_deck_transforms.is_empty());
        assert_eq!(rm.run_state.master_deck.len(), deck_len);
        // Original removed from slot 0, replacement appended at the tail.
        assert_ne!(rm.run_state.master_deck[0].card_id, original);
        assert_eq!(
            rm.run_state.master_deck[deck_len - 1].card_id,
            crate::cards::CardId::Anger
        );
    }

    #[test]
    fn fixed_target_transform_uses_eligible_subset_index_and_no_callback() {
        // Wood Carvings Bird/Torus shape: a queued fixed-target transform
        // resolves WITHOUT the roll callback (C# `TransformTo<T>`), and
        // `idx` indexes the eligible subset, not the raw deck. With no
        // rarity-rank fn registered the basic_only filter falls back to the
        // whole deck, so subset position == deck position here; the
        // fixed-target path itself is what's under test.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        for id in [
            crate::cards::CardId::Bash,
            crate::cards::CardId::StrikeIronclad,
        ] {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = id;
            rm.run_state.master_deck.push(c);
        }
        let mut peck = crate::cards::Card::pod_defaults();
        peck.card_id = crate::cards::CardId::Peck;
        rm.run_state
            .pending_deck_transforms
            .push(crate::runstate::PendingDeckTransform {
                basic_only: true,
                fixed_target: Some(peck),
                ..Default::default()
            });
        assert_eq!(
            rm.take_action(RunAction::TransformDeckCard { idx: 1 }),
            ActionResult::Advanced
        );
        assert!(rm.run_state.pending_deck_transforms.is_empty());
        let deck = &rm.run_state.master_deck;
        assert_eq!(deck.len(), 2);
        // StrikeIronclad (subset idx 1) removed; Peck appended at the tail.
        assert_eq!(deck[0].card_id, crate::cards::CardId::Bash);
        assert_eq!(deck[1].card_id, crate::cards::CardId::Peck);
    }

    /// An upgrading transform (Astrolabe, `Astrolabe.cs:33-38`) lands the
    /// replacement upgraded.
    #[test]
    fn upgrading_transform_lands_the_replacement_upgraded() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        rm.run_state.master_deck.clear();
        let mut bash = crate::cards::Card::pod_defaults();
        bash.card_id = crate::cards::CardId::Bash;
        rm.run_state.master_deck.push(bash);
        let mut anger = crate::cards::Card::pod_defaults();
        anger.card_id = crate::cards::CardId::Anger;
        rm.run_state
            .pending_deck_transforms
            .push(crate::runstate::PendingDeckTransform {
                fixed_target: Some(anger),
                upgrade: true,
                ..Default::default()
            });
        assert_eq!(
            rm.take_action(RunAction::TransformDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        let deck = &rm.run_state.master_deck;
        assert_eq!(deck.len(), 1);
        assert_eq!(deck[0].card_id, crate::cards::CardId::Anger);
        assert!(deck[0].upgraded);
    }

    #[test]
    fn enchant_deck_card_stamps_enchantment_on_eligible_subset_pick() {
        // Wood Carvings Snake shape: the eligible pool skips
        // Status/Curse-typed, already-enchanted, and cost<0 cards; the
        // pick stamps the queued enchantment stacks on the subset card.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        let mut wound = crate::cards::Card::pod_defaults();
        wound.card_id = crate::cards::CardId::Wound;
        wound.card_type = crate::cards::CardType::Status;
        wound.cost = crate::CardEnergyCost::new(-1);
        let mut bash = crate::cards::Card::pod_defaults();
        bash.card_id = crate::cards::CardId::Bash;
        let mut strike = crate::cards::Card::pod_defaults();
        strike.card_id = crate::cards::CardId::StrikeIronclad;
        rm.run_state.master_deck.extend([wound, bash, strike]);
        rm.run_state
            .pending_deck_enchants
            .push(crate::runstate::PendingDeckEnchant {
                enchantment: crate::cards::EnchantmentId::Slither,
                amount: 1,
                type_restriction: None,
                secondary_type: None,
                optional: false,
            });
        // Eligible subset = [Bash, Strike] (Wound excluded) → idx 1 = Strike.
        assert_eq!(rm.enchant_eligible_deck_indices(), vec![1, 2]);
        let actions = rm.get_available_actions();
        assert_eq!(actions.len(), 2);
        assert!(actions
            .iter()
            .all(|a| matches!(a, RunAction::EnchantDeckCard { .. })));
        assert_eq!(
            rm.take_action(RunAction::EnchantDeckCard { idx: 1 }),
            ActionResult::Advanced
        );
        assert!(rm.run_state.pending_deck_enchants.is_empty());
        assert_eq!(
            rm.run_state.master_deck[2].enchantments.to_vec(),
            &[(crate::cards::EnchantmentId::Slither, 1)]
        );
        // The enchanted card drops out of the eligible pool.
        assert_eq!(rm.enchant_eligible_deck_indices(), vec![1]);
    }

    #[test]
    fn souls_power_enchant_pool_requires_own_exhaust_keyword() {
        // `SoulsPower.CanEnchant` (`SoulsPower.cs:12-29`): only cards with
        // their own Exhaust keyword, and not Unplayable (GraveOfTheForgotten
        // Confront pick, GH #1054). Keywords set via `keyword_override` so
        // the test does not depend on the content-installed registry.
        use crate::cards::KeywordOverride;
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        let mut strike = crate::cards::Card::pod_defaults();
        strike.card_id = crate::cards::CardId::StrikeIronclad;
        strike.keyword_override = Some(KeywordOverride::NONE);
        let mut fiend_fire = crate::cards::Card::pod_defaults();
        fiend_fire.card_id = crate::cards::CardId::FiendFire;
        fiend_fire.keyword_override = Some(KeywordOverride::EXHAUST);
        let mut unplayable = crate::cards::Card::pod_defaults();
        unplayable.card_id = crate::cards::CardId::Impervious;
        unplayable.keyword_override =
            Some(KeywordOverride::EXHAUST.with(KeywordOverride::UNPLAYABLE));
        let mut impervious = crate::cards::Card::pod_defaults();
        impervious.card_id = crate::cards::CardId::Impervious;
        impervious.keyword_override = Some(KeywordOverride::EXHAUST);
        rm.run_state
            .master_deck
            .extend([strike, fiend_fire, unplayable, impervious]);
        rm.run_state
            .pending_deck_enchants
            .push(crate::runstate::PendingDeckEnchant {
                enchantment: crate::cards::EnchantmentId::SoulsPower,
                amount: 1,
                type_restriction: None,
                secondary_type: None,
                optional: false,
            });
        assert_eq!(rm.enchant_eligible_deck_indices(), vec![1, 3]);
    }

    #[test]
    fn enchant_eligible_indices_honor_type_restriction() {
        // SelfHelpBook shape: a type-restricted pending enchant narrows
        // the eligible subset to deck cards of that CardType (C#
        // `SelectAndEnchant`'s `c => c.Type == typeRestriction`).
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        let mut bash = crate::cards::Card::pod_defaults();
        bash.card_id = crate::cards::CardId::Bash;
        bash.card_type = crate::cards::CardType::Attack;
        let mut defend = crate::cards::Card::pod_defaults();
        defend.card_id = crate::cards::CardId::DefendIronclad;
        defend.card_type = crate::cards::CardType::Skill;
        let mut strike = crate::cards::Card::pod_defaults();
        strike.card_id = crate::cards::CardId::StrikeIronclad;
        strike.card_type = crate::cards::CardType::Attack;
        rm.run_state.master_deck.extend([bash, defend, strike]);
        rm.run_state
            .pending_deck_enchants
            .push(crate::runstate::PendingDeckEnchant {
                enchantment: crate::cards::EnchantmentId::Sharp,
                amount: 2,
                type_restriction: Some(crate::cards::CardType::Attack),
                secondary_type: None,
                optional: false,
            });
        // Attacks only: Bash (0) + Strike (2); the Skill is filtered out.
        assert_eq!(rm.enchant_eligible_deck_indices(), vec![0, 2]);
        assert_eq!(
            rm.take_action(RunAction::EnchantDeckCard { idx: 1 }),
            ActionResult::Advanced
        );
        // Subset idx 1 = deck idx 2 (Strike).
        assert_eq!(
            rm.run_state.master_deck[2].enchantments.to_vec(),
            &[(crate::cards::EnchantmentId::Sharp, 2)]
        );
    }

    #[test]
    fn enchant_eligible_indices_honor_secondary_type() {
        // RoyalStamp shape: RoyallyApproved's `can_enchant_card` admits
        // Attack OR Skill, expressed as type_restriction + secondary_type.
        // A Power card is filtered out.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_transform = true;
        let mut attack = crate::cards::Card::pod_defaults();
        attack.card_id = crate::cards::CardId::StrikeIronclad;
        attack.card_type = crate::cards::CardType::Attack;
        let mut skill = crate::cards::Card::pod_defaults();
        skill.card_id = crate::cards::CardId::DefendIronclad;
        skill.card_type = crate::cards::CardType::Skill;
        let mut power = crate::cards::Card::pod_defaults();
        power.card_id = crate::cards::CardId::Inflame;
        power.card_type = crate::cards::CardType::Power;
        rm.run_state.master_deck.extend([attack, skill, power]);
        rm.run_state
            .pending_deck_enchants
            .push(crate::runstate::PendingDeckEnchant {
                enchantment: crate::cards::EnchantmentId::RoyallyApproved,
                amount: 1,
                type_restriction: Some(crate::cards::CardType::Attack),
                secondary_type: Some(crate::cards::CardType::Skill),
                optional: false,
            });
        // Attack (0) + Skill (1); the Power (2) is filtered out.
        assert_eq!(rm.enchant_eligible_deck_indices(), vec![0, 1]);
    }

    #[test]
    fn relic_rewards_drain_before_pending_card_selects() {
        // Ordering invariant: a queued relic reward is surfaced before a
        // pending card-select, so HeftyTablet's own pick (relic) resolves
        // before the 3-Rare select it queues.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.run_state
            .relic_rewards
            .push(crate::runstate::RelicReward::new(RelicId::BurningBlood));
        rm.run_state
            .pending_card_selects
            .push(crate::runstate::PendingCardSelect::from_options(vec![
                crate::cards::CardId::Bash,
            ]));
        rm.advance_after_card_reward();
        // Still on the relic reward — card options not yet populated.
        assert!(rm.card_reward_options().is_empty());
        assert_eq!(rm.run_state.pending_card_selects.len(), 1);
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickRelicReward));
    }

    /// Parity `heftytablet_pickup_select` (A5P187/Ironclad/A5): NeowsBones
    /// shuffles the Neow-relic pool, takes 2, and offers them sequentially —
    /// in this repro a CARD-REWARD relic (LostCoffer) is granted/awaited
    /// FIRST and a CARD-SELECT relic (HeftyTablet) is deferred onto
    /// `pending_post_pick_relic_grants`. When LostCoffer's card pick resolves,
    /// `advance_after_card_reward` re-runs, finds `pending_card_selects` empty,
    /// then drains the deferred HeftyTablet grant — whose `after_obtained`
    /// queues HeftyTablet's skippable 3-Rare select (+ a deck-tail Injury
    /// `post_add`). Before the fix the function fell through to the boss/map
    /// branches, STRANDING that just-queued select and dropping the Injury
    /// (C# `HeftyTablet.cs:32-38` adds `[chosen?, Injury]` to the Deck only
    /// after the surfaced `FromChooseACardScreen` resolves). The re-check
    /// inserted after the two grant drains must now surface it.
    #[test]
    fn deferred_relic_grant_after_card_pick_surfaces_its_card_select() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_after_obtained, AfterObtainedRunFn};

        // Stand-in for HeftyTablet's `after_obtained`: queue a skippable
        // 3-card select with a deferred Injury `post_add`, mirroring
        // `listener_hefty_tablet` (sts2-content). Kunai is otherwise
        // un-granted / un-listened-on in sts2-core tests, so overriding its
        // process-global listener is parallel-safe.
        fn hefty_like_stub(rs: &mut RunState) -> EffectResult {
            if rs.last_obtained_relic == Some(RelicId::Kunai) {
                rs.pending_card_selects
                    .push(crate::runstate::PendingCardSelect::with_post_add(
                        vec![
                            crate::cards::CardId::Thrash,
                            crate::cards::CardId::DemonFormCard,
                            crate::cards::CardId::Feed,
                        ],
                        vec![{
                            let mut c = crate::cards::Card::pod_defaults();
                            c.card_id = crate::cards::CardId::Injury;
                            c
                        }],
                    ));
            }
            EffectResult::Resolved
        }
        register_after_obtained(RelicId::Kunai, hefty_like_stub as AfterObtainedRunFn);

        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.set_phase(Phase::CardReward);
        let deck_before = rm.run_state.master_deck.len();

        // LostCoffer's card offering is already up; HeftyTablet is deferred —
        // the exact state `advance_after_card_reward` re-enters once the
        // LostCoffer card pick resolves. `pending_post_pick_relic_grants` only
        // drains while `card_reward_options` is empty (`grant_batch_settled`),
        // so it stays parked until the pick clears the offering.
        rm.card_reward_options = vec![crate::cards::CardId::Bash];
        rm.run_state
            .pending_post_pick_relic_grants
            .push(RelicId::Kunai);

        // Resolve LostCoffer's card pick (idx 0 → the offered Bash).
        let result = rm.do_card_reward_pick(Some(0));
        assert_eq!(result, ActionResult::Advanced);

        // LostCoffer's chosen card landed in the deck.
        assert!(rm
            .run_state
            .master_deck
            .iter()
            .any(|c| c.card_id == crate::cards::CardId::Bash));
        // The deferred HeftyTablet was granted.
        assert!(rm.run_state.relics.contains(&RelicId::Kunai));

        // CRITICAL: HeftyTablet's 3-Rare select is now SURFACED (was stranded
        // before the fix), not the map.
        assert_eq!(
            rm.phase(),
            Phase::CardReward,
            "deferred relic's card-select must surface, not fall through to the map"
        );
        assert!(
            rm.card_offer_choose_screen(),
            "the surfaced offer is a FromChooseACardScreen (skippable 1-of-N)"
        );
        assert_eq!(
            rm.card_reward_options(),
            &[
                crate::cards::CardId::Thrash,
                crate::cards::CardId::DemonFormCard,
                crate::cards::CardId::Feed,
            ],
        );
        // Skip is always offered (C# `canSkip: true`).
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickCardReward { idx: None }));
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(0) }));

        // Resolve the select by picking the first option (THRASH). The Injury
        // post_add lands AFTER the chosen card, deck-tail — matching C#'s
        // single `CardPileCmd.Add([chosen?, Injury], Deck)`.
        let _ = rm.do_card_reward_pick(Some(0));
        let tail: Vec<_> = rm
            .run_state
            .master_deck
            .iter()
            .rev()
            .take(2)
            .map(|c| c.card_id)
            .collect();
        assert_eq!(
            tail,
            vec![crate::cards::CardId::Injury, crate::cards::CardId::Thrash],
            "deck tail is chosen-then-Injury (reversed: Injury, Thrash)"
        );
        // Bash (LostCoffer) + Thrash (chosen) + Injury = 3 cards added.
        assert_eq!(rm.run_state.master_deck.len(), deck_before + 3);
        // Choice fully resolved — back to the map.
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    /// Parity `neow_deck_size_minus1` (A9P400/Defect/A9): NeowsBones shuffles
    /// the Neow-relic pool, takes 2, and grants both — here a CARD-SELECT relic
    /// (LeadPaperweight's 2-colorless offer, surfaced via `pending_card_selects`)
    /// resolves FIRST, and a POTION-PROCURING relic (PhialHolster) is deferred
    /// onto `pending_post_pick_relic_grants`. PhialHolster's `after_obtained`
    /// procures 2 random potions onto `pending_rewards` (a chained POTION
    /// reward), then a NeowsBones curse is deferred onto
    /// `pending_neows_bones_curses` to be rolled LAST.
    ///
    /// When the LeadPaperweight select resolves, `advance_after_card_reward`
    /// re-runs: it grants the deferred PhialHolster (queuing 2 potions), so
    /// `drain_post_pick_deck_cards_if_settled` SKIPS (the grant batch isn't
    /// settled while `pending_rewards` is non-empty). The fall-through
    /// `drain_pending_rewards()` then drains those potions into the belt but
    /// returns `false` (no Card sentinel) — so the function does NOT recurse,
    /// and BEFORE the fix it fell straight through to the map with the curse
    /// stranded (deck off-by-one). The unconditional
    /// `drain_post_pick_deck_cards_if_settled()` added on the non-recursing
    /// fall-through must now roll/append the curse, matching C#
    /// `NeowsBones.cs:45-54` (curse added AFTER `RewardsSet.Offer()` — including
    /// PhialHolster's potion procure — settles). Distinct from the chained-RELIC
    /// SmallCapsule case (`drain_post_pick_relic_grants_if_settled`'s tail).
    #[test]
    fn deferred_curse_lands_after_chained_potion_reward_drains() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_after_obtained, AfterObtainedRunFn};
        use crate::runstate::{PotionReward, Reward};

        // Stand-in for PhialHolster's `after_obtained`: procure 2 potions onto
        // `pending_rewards` (a chained POTION reward, NOT a card/relic). Kunai
        // is otherwise un-granted / un-listened-on in sts2-core tests, so
        // overriding its process-global listener is parallel-safe.
        fn phial_like_stub(rs: &mut RunState) -> EffectResult {
            if rs.last_obtained_relic == Some(RelicId::Kunai) {
                let _ = rs.procure_potion(PotionReward::with_kind(
                    crate::potions::PotionKind::FirePotion,
                ));
                let _ = rs.procure_potion(PotionReward::with_kind(
                    crate::potions::PotionKind::FirePotion,
                ));
            }
            EffectResult::Resolved
        }
        register_after_obtained(RelicId::Kunai, phial_like_stub as AfterObtainedRunFn);

        // Roll-curse callback: append a single GUILTY (the A9P400 curse).
        // The `Option` wrap is required by the `roll_neows_bones_curse`
        // callback signature even though this stub always returns `Some`.
        #[allow(clippy::unnecessary_wraps)]
        fn roll_guilty(_rs: &mut RunState) -> Option<crate::cards::Card> {
            let mut c = crate::cards::Card::pod_defaults();
            c.card_id = crate::cards::CardId::Guilty;
            Some(c)
        }
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_neows_bones_curse = Some(roll_guilty);

        let mut rm = RunManager::new(0, CharacterId::Defect).with_content_callbacks(callbacks);
        rm.set_phase(Phase::CardReward);
        // Direct-grant mode (run-parity / workbench backend), so the deferred
        // relic auto-collects inline.
        rm.run_state.direct_event_relic_grant = true;
        let deck_before = rm.run_state.master_deck.len();

        // LeadPaperweight's 2-colorless offer is already surfaced as a choose
        // screen; PhialHolster is deferred and the NeowsBones curse is parked.
        // This is exactly the state `advance_after_card_reward` re-enters once
        // the LeadPaperweight pick resolves.
        rm.card_reward_options = vec![crate::cards::CardId::Prolong];
        rm.card_offer_choose_screen = true;
        rm.run_state
            .pending_post_pick_relic_grants
            .push(RelicId::Kunai);
        rm.run_state.pending_neows_bones_curses = 1;

        // Resolve LeadPaperweight's pick (idx 0 → PROLONG).
        let result = rm.do_card_reward_pick(Some(0));
        assert_eq!(result, ActionResult::Advanced);

        // PhialHolster was granted, its 2 potions drained into the belt, and —
        // CRITICALLY — the deferred GUILTY curse landed in the deck (was
        // stranded before the fix). PROLONG (chosen) + GUILTY = 2 cards added.
        assert!(rm.run_state.relics.contains(&RelicId::Kunai));
        assert!(
            rm.run_state
                .master_deck
                .iter()
                .any(|c| c.card_id == crate::cards::CardId::Guilty),
            "deferred NeowsBones curse must land after the chained potion reward drains"
        );
        assert!(rm.run_state.pending_rewards.is_empty());
        assert_eq!(rm.run_state.pending_neows_bones_curses, 0);
        assert!(!matches!(
            rm.run_state.pending_rewards.first(),
            Some(Reward::Potion(_))
        ));
        assert_eq!(rm.run_state.master_deck.len(), deck_before + 2);
        // Run is fully settled — back to the map.
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn card_reward_options_accessor_mirrors_internal_offer_list() {
        // Bead `sts2-rs-ze744` (W5a): public accessor returns the same
        // CardId list that get_available_actions() fans out as
        // PickCardReward{Some(i)} variants. Index alignment matters for
        // Python drivers that look up `card_choices[*].card_id` and
        // dispatch the matching idx.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        assert!(rm.card_reward_options().is_empty());
        rm.card_reward_options.push(crate::cards::CardId::Bash);
        rm.card_reward_options.push(crate::cards::CardId::Anger);
        let offers = rm.card_reward_options();
        assert_eq!(
            offers,
            &[crate::cards::CardId::Bash, crate::cards::CardId::Anger]
        );
        // Index alignment with the public action fan-out.
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(0) }));
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(1) }));
    }

    #[test]
    fn exit_combat_does_not_double_apply_heal_after_combat_on_win() {
        // Bead `sts2-rs-jenwp`: the BurningBlood post-combat heal is now
        // modeled COMBAT-SIDE (`dispatch_after_combat_victory` heals
        // `combat.player` before `exit_combat` writes HP back), matching
        // C# `BurningBlood.AfterCombatVictory` in `EndCombatInternal`. The
        // legacy `heal_after_combat` run-manager shim that re-applied +6
        // here is removed, so `exit_combat_and_transition` must NOT mutate
        // HP on a win.
        //
        // This synthetic slot wires no `exit_combat` callback, so
        // `run_state.current_hp` is whatever the test set (the combat-side
        // heal already ran in a real combat). Assert it is left untouched.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.current_hp = 70; // 10 below Ironclad's 80 max.
        rm.run_state.current_room = Some(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let _ = rm.exit_combat_and_transition();
        assert_eq!(
            rm.run_state.current_hp, 70,
            "no run-manager shim heal: HP must be left at the combat-side value",
        );
        // Same on an Elite win — no shim heal applied at the exit seam.
        rm.run_state.current_hp = 77;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Elite));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(
            rm.run_state.current_hp, 77,
            "no shim heal on Elite win either"
        );
    }

    /// Win `n` synthetic Monster combats through `exit_combat_and_transition`
    /// (no content callbacks, so only the run-manager seam runs).
    fn win_synthetic_combats(rm: &mut RunManager, n: usize) {
        for _ in 0..n {
            rm.run_state.current_room = Some(crate::runstate::Room::new(
                crate::runstate::RoomType::Monster,
            ));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let _ = rm.exit_combat_and_transition();
        }
    }

    fn guilty_count(rm: &RunManager) -> usize {
        rm.run_state
            .master_deck
            .iter()
            .filter(|c| c.card_id == crate::cards::CardId::Guilty)
            .count()
    }

    fn guilty_card() -> crate::cards::Card {
        let mut c = crate::cards::Card::pod_defaults();
        c.card_id = crate::cards::CardId::Guilty;
        c
    }

    /// Win one synthetic Elite combat holding BlackStar with a small grab bag;
    /// return the relics obtained by the reward chain.
    fn black_star_elite_relics(version: crate::GameVersion) -> Vec<crate::RelicId> {
        use crate::RelicId;
        use crate::RelicRarity;
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_game_version(version);
        let mut by_rarity = std::collections::BTreeMap::new();
        for rarity in [
            RelicRarity::Common,
            RelicRarity::Uncommon,
            RelicRarity::Rare,
        ] {
            by_rarity.insert(
                rarity,
                vec![RelicId::Anchor, RelicId::Vajra, RelicId::LuckyFysh],
            );
        }
        rm.run_state
            .populate_relic_grab_bag_by_rarity(by_rarity, Vec::new(), Vec::new());
        rm.run_state.relics = vec![RelicId::BlackStar];
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Elite));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        rm.run_state
            .relics
            .iter()
            .copied()
            .filter(|&r| r != RelicId::BlackStar)
            .collect()
    }

    /// The `Rewards` cursor after winning a Monster room whose combat carries
    /// `royalties` Royalties stacks and `heist` recovered Heist gold.
    fn rewards_counter_after_room_win(royalties: i32, heist: i32) -> u32 {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.current_room = Some(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        let mut combat = crate::CombatState {
            player_won: true,
            heist_recovered_gold: heist,
            ..crate::CombatState::default()
        };
        combat.player.current_hp = 50;
        combat.player.max_hp = 50;
        let player = combat.init_player_creature();
        if royalties > 0 {
            crate::card_effects::apply_power_to_creature(
                &mut combat,
                player,
                crate::PowerKind::Royalties,
                royalties,
            );
        }
        assert_eq!(
            combat.player_power_amount(crate::PowerKind::Royalties),
            royalties
        );
        combat.is_over = true;
        rm.combat = Some(combat);
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        rm.run_state.rng.rewards.counter()
    }

    /// A room's fixed extra gold rewards — Royalties' `GoldReward(Amount)`
    /// (`RoyaltiesPower.cs:16`) and a killed carrier's Heist gold
    /// (`HeistPower.cs:25`) — each read one `Rewards` draw when the set is
    /// populated: `RewardsSet.GenerateWithoutOffering` calls `Populate` on
    /// every reward (`RewardsSet.cs:135-138`), and `GoldReward.Populate` is
    /// `Rewards.NextInt(_min, _max + 1)` even when `_min == _max`
    /// (`GoldReward.cs:70-74`). Same in v0.111.0.
    #[test]
    fn fixed_extra_gold_rewards_each_read_the_rewards_stream() {
        let base = rewards_counter_after_room_win(0, 0);
        assert_eq!(rewards_counter_after_room_win(30, 0), base + 1, "Royalties");
        assert_eq!(rewards_counter_after_room_win(0, 37), base + 1, "Heist");
        assert_eq!(rewards_counter_after_room_win(30, 37), base + 2, "both");
    }

    /// Win a combat in a `room` with `relics` owned; return the `Rewards`
    /// cursor advance and the card offerings surfaced one after another
    /// (each skipped to reach the next).
    fn card_rewards_after_room_win(
        room: crate::runstate::RoomType,
        relics: &[crate::RelicId],
    ) -> (u32, Vec<Vec<crate::cards::CardId>>) {
        fn base_cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash]
        }
        // Stands in for the content roller: one draw per extra reward.
        fn hook_cards(
            rs: &mut RunState,
            _room: crate::runstate::RoomType,
        ) -> crate::runstate::CardReward {
            let _ = rs.rng.rewards.next_float(1.0);
            crate::runstate::CardReward::from_options(vec![crate::cards::CardId::Anger])
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(base_cards),
            roll_hook_card_reward: Some(hook_cards),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.relics.extend_from_slice(relics);
        rm.run_state.current_room = Some(crate::runstate::Room::new(room));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let before = rm.run_state.rng.rewards.counter();
        let _ = rm.exit_combat_and_transition();
        let advance = rm.run_state.rng.rewards.counter() - before;
        let mut offered = Vec::new();
        while rm.phase() == Phase::CardReward && !rm.card_reward_options.is_empty() {
            offered.push(rm.card_reward_options.clone());
            let _ = rm.take_action(RunAction::PickCardReward { idx: None });
        }
        (advance, offered)
    }

    /// PrayerWheel's `TryModifyRewards` (`PrayerWheel.cs:14-24`, both builds)
    /// adds a second `CardReward(ForRoom(Monster), 3)` to a Monster room's set
    /// only: rolled with the set, offered after the room's own reward.
    #[test]
    fn prayer_wheel_adds_a_second_card_reward_to_monster_rooms_only() {
        use crate::cards::CardId;
        use crate::runstate::RoomType;
        let wheel = [crate::RelicId::PrayerWheel];
        let (base_advance, base) = card_rewards_after_room_win(RoomType::Monster, &[]);
        assert_eq!(base, vec![vec![CardId::Bash]]);
        let (advance, offered) = card_rewards_after_room_win(RoomType::Monster, &wheel);
        assert_eq!(advance, base_advance + 1);
        assert_eq!(offered, vec![vec![CardId::Bash], vec![CardId::Anger]]);
        let (elite_base, _) = card_rewards_after_room_win(RoomType::Elite, &[]);
        let (elite_advance, elite) = card_rewards_after_room_win(RoomType::Elite, &wheel);
        assert_eq!(elite_advance, elite_base, "no PrayerWheel roll on an Elite");
        assert_eq!(elite, vec![vec![CardId::Bash]]);
    }

    /// An event fight's extra `PotionReward` (Punch Off's prize) populates
    /// with the set, in the extras' list order, BEFORE the hook additions:
    /// Prayer Wheel's second card reward reads the `Rewards` stream after
    /// it (`RewardsSet.GenerateWithoutOffering`). Rolled only when drained,
    /// after the card pick, it took the card's draws and the card the
    /// potion's (Spire Bench seed 170000019: Power Potion and Bloodletting /
    /// Rampage / Sword Boomerang natively, Blessing of the Forge and Havoc /
    /// Stampede / Hemokinesis in the game).
    #[test]
    fn an_event_fights_extra_potion_rolls_before_the_prayer_wheel_card() {
        use crate::cards::CardId;
        use crate::runstate::{PotionReward, Reward, RoomType};
        use std::cell::RefCell;
        thread_local! {
            static ROLLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        }
        fn base_cards(_rs: &mut RunState) -> Vec<CardId> {
            ROLLS.with(|r| r.borrow_mut().push("room card"));
            vec![CardId::Bash]
        }
        fn hook_cards(_rs: &mut RunState, _room: RoomType) -> crate::runstate::CardReward {
            ROLLS.with(|r| r.borrow_mut().push("prayer wheel card"));
            crate::runstate::CardReward::from_options(vec![CardId::Anger])
        }
        #[allow(clippy::unnecessary_wraps)] // the callback's signature
        fn potion(_rs: &mut RunState) -> Option<crate::potions::PotionKind> {
            ROLLS.with(|r| r.borrow_mut().push("extra potion"));
            Some(crate::potions::PotionKind::PowerPotion)
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(base_cards),
            roll_hook_card_reward: Some(hook_cards),
            roll_potion_reward_kind: Some(potion),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.relics.push(crate::RelicId::PrayerWheel);
        rm.run_state.last_combat_gold_proportion = 1.0;
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Monster));
        let _ = rm.offer_combat_room_rewards(
            RoomType::Monster,
            &[Reward::Potion(PotionReward::empty())],
            0,
        );
        while rm.phase() == Phase::CardReward && !rm.card_reward_options.is_empty() {
            let _ = rm.take_action(RunAction::PickCardReward { idx: None });
        }
        let rolls = ROLLS.with(|r| r.borrow().clone());
        assert_eq!(rolls, ["room card", "extra potion", "prayer wheel card"]);
    }

    /// An event fight's extra potion (Punch Off's prize) is on the belt at
    /// the card pick, like the room's own potion: the set is taken in
    /// `RewardsSetIndex` order, potions before cards (GH #1845). Queued on
    /// `pending_rewards`, it reached the belt only after the card pick.
    #[test]
    fn an_event_fights_extra_potion_is_on_the_belt_at_the_card_pick() {
        use crate::cards::CardId;
        use crate::runstate::{PotionReward, Reward, RoomType};
        fn base_cards(_rs: &mut RunState) -> Vec<CardId> {
            vec![CardId::Bash]
        }
        #[allow(clippy::unnecessary_wraps)] // the callback's signature
        fn potion(_rs: &mut RunState) -> Option<crate::potions::PotionKind> {
            Some(crate::potions::PotionKind::PowerPotion)
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(base_cards),
            roll_potion_reward_kind: Some(potion),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.potions.clear();
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Monster));
        let _ = rm.offer_combat_room_rewards(
            RoomType::Monster,
            &[Reward::Potion(PotionReward::empty())],
            0,
        );
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(
            rm.run_state.potions,
            [crate::potions::PotionKind::PowerPotion]
        );
    }

    /// On a full belt an event fight's extra potion asks its swap after the
    /// card pick, as the bench takes it (GH #1832): claimed at once (GH
    /// #1845) the swap came first, where the game showed the card reward
    /// (Spire Bench seeds 180000054, 180001805, ... at Punch Off).
    #[test]
    fn an_event_fights_extra_potion_on_a_full_belt_waits_for_the_card_pick() {
        use crate::cards::CardId;
        use crate::potions::PotionKind;
        use crate::runstate::{PotionReward, Reward, RoomType};
        fn base_cards(_rs: &mut RunState) -> Vec<CardId> {
            vec![CardId::Bash]
        }
        #[allow(clippy::unnecessary_wraps)] // the callback's signature
        fn potion(_rs: &mut RunState) -> Option<PotionKind> {
            Some(PotionKind::PowerPotion)
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(base_cards),
            roll_potion_reward_kind: Some(potion),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.interactive_potion_swap = true;
        rm.run_state.max_potion_slots = 2;
        rm.run_state.potions.clear();
        assert!(rm.run_state.add_potion_to_belt(PotionKind::BlockPotion));
        assert!(rm.run_state.add_potion_to_belt(PotionKind::FirePotion));
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Monster));
        let _ = rm.offer_combat_room_rewards(
            RoomType::Monster,
            &[Reward::Potion(PotionReward::empty())],
            0,
        );
        assert_eq!(rm.phase(), Phase::CardReward);
        assert!(
            rm.run_state.pending_potion_swaps.is_empty(),
            "the card pick comes before the extra potion's swap"
        );
        let _ = rm.take_action(RunAction::PickCardReward { idx: None });
        assert_eq!(rm.run_state.pending_potion_swaps, [PotionKind::PowerPotion]);
    }

    /// C# sorts a room's reward set by `RewardsSetIndex` with the unstable
    /// `List.Sort` (`RewardsSet.cs:148`, both builds). With exactly three
    /// rewards it runs a swap network, so a Monster set with no gold (every
    /// monster fled, `GoldProportion` 0) and no potion — [card, PrayerWheel
    /// card, AmethystAubergine gold] — sorts to [gold, PrayerWheel card,
    /// room card]: the Prayer Wheel slate is offered first. Any other shape
    /// keeps the room's own card first. Loadout Necrobinder 5073 (v0.107.1).
    #[test]
    fn three_reward_set_offers_the_prayer_wheel_card_first() {
        use crate::cards::CardId;
        use crate::runstate::RoomType;
        use crate::RelicId::{AmethystAubergine, PrayerWheel};
        fn aubergine(
            _rs: &mut RunState,
            r: &mut Vec<crate::runstate::Reward>,
            _room: RoomType,
        ) -> crate::card_effects::EffectResult {
            r.push(crate::runstate::Reward::Gold { amount: 15 });
            crate::card_effects::EffectResult::Resolved
        }
        crate::run_effects::register_modify_rewards(
            AmethystAubergine,
            aubergine as crate::run_effects::ModifyRewardsRunFn,
        );
        let offered = |relics: &[crate::RelicId], proportion: f64| {
            fn base_cards(_rs: &mut RunState) -> Vec<CardId> {
                vec![CardId::Bash]
            }
            fn hook_cards(_rs: &mut RunState, _room: RoomType) -> crate::runstate::CardReward {
                crate::runstate::CardReward::from_options(vec![CardId::Anger])
            }
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(base_cards),
                roll_hook_card_reward: Some(hook_cards),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.relics.extend_from_slice(relics);
            rm.run_state.last_combat_gold_proportion = proportion;
            rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Monster));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let _ = rm.exit_combat_and_transition();
            let mut offered = Vec::new();
            while rm.phase() == Phase::CardReward && !rm.card_reward_options.is_empty() {
                offered.push(rm.card_reward_options.clone());
                let _ = rm.take_action(RunAction::PickCardReward { idx: None });
            }
            offered
        };
        let wheel_first = vec![vec![CardId::Anger], vec![CardId::Bash]];
        let room_first = vec![vec![CardId::Bash], vec![CardId::Anger]];
        assert_eq!(offered(&[PrayerWheel, AmethystAubergine], 0.0), wheel_first);
        // [card, gold, card]: the network keeps the cards' order.
        assert_eq!(offered(&[AmethystAubergine, PrayerWheel], 0.0), room_first);
        // Base gold in front: [gold, card, card, gold] is an insertion sort.
        assert_eq!(offered(&[PrayerWheel, AmethystAubergine], 1.0), room_first);
        // No third reward: a 2-item sort of equal keys keeps the order.
        assert_eq!(offered(&[PrayerWheel], 0.0), room_first);
    }

    /// TheHunt's Fatal kill adds a `CardReward(ForRoom(...), 3)` to the
    /// combat room (`TheHunt.cs:47`, both builds), one per kill counted on the
    /// combat log. It is rolled when the room's rewards populate, right after
    /// the room's own card reward, and offered once that one resolves
    /// (run_parity Silent PARITY193 at v0.111.0: the oracle drew 9 more
    /// `Rewards`). With or without the base gold and potion, the set sorts the
    /// room's card first (random-loadout Silent 5307 v0.107.1).
    #[test]
    fn the_hunt_kills_each_add_an_extra_card_reward() {
        fn base_cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash]
        }
        fn hunt_cards(rs: &mut RunState) -> crate::runstate::CardReward {
            let _ = rs.rng.rewards.next_float(1.0);
            crate::runstate::CardReward::from_options(vec![crate::cards::CardId::Anger])
        }
        fn potion(_rs: &mut RunState, _room: crate::runstate::RoomType) -> bool {
            true
        }
        fn no_potion(_rs: &mut RunState, _room: crate::runstate::RoomType) -> bool {
            false
        }
        for (kills, proportion, potion_drops) in [
            (2u16, 1.0, false),
            (1, 1.0, false),
            (1, 0.0, false),
            (1, 1.0, true),
            (1, 0.0, true),
        ] {
            let case = format!("kills {kills} gold {proportion} potion {potion_drops}");
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(base_cards),
                generate_extra_combat_card_reward: Some(hunt_cards),
                apply_combat_gold_and_potion: Some(if potion_drops { potion } else { no_potion }),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.last_combat_gold_proportion = proportion;
            rm.run_state.current_room = Some(crate::runstate::Room::new(
                crate::runstate::RoomType::Monster,
            ));
            let mut combat = crate::CombatState {
                player_won: true,
                ..crate::CombatState::default()
            };
            combat.combat_log.extra_card_rewards_this_combat = kills;
            combat.is_over = true;
            rm.combat = Some(combat);
            rm.set_phase(Phase::Combat);
            let before = rm.run_state.rng.rewards.counter();
            let _ = rm.exit_combat_and_transition();
            // Every extra reward rolled up front, with the room's own.
            assert_eq!(
                rm.run_state.rng.rewards.counter(),
                before + u32::from(kills),
                "{case}"
            );
            assert_eq!(
                rm.card_reward_options,
                vec![crate::cards::CardId::Bash],
                "{case}"
            );
            for _ in 0..kills {
                let _ = rm.take_action(RunAction::PickCardReward { idx: None });
                assert_eq!(rm.phase(), Phase::CardReward, "{case}");
                assert_eq!(
                    rm.card_reward_options,
                    vec![crate::cards::CardId::Anger],
                    "{case}"
                );
            }
            let _ = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
            assert_ne!(rm.phase(), Phase::CardReward, "{case}");
            assert!(
                rm.run_state
                    .master_deck
                    .iter()
                    .any(|c| c.card_id == crate::cards::CardId::Anger),
                "{case}"
            );
        }
    }

    /// BlackStar (`BlackStar.cs:23`, same in both builds) appends a second
    /// relic reward to an Elite's set; the oracle auto-collects both (GH #806).
    #[test]
    fn black_star_elite_gives_two_relics_both_versions() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            assert_eq!(black_star_elite_relics(version).len(), 2, "{version:?}");
        }
    }

    /// Stand-ins for the content `modify_rewards` listeners of
    /// WongosMysteryTicket (3 relics, any combat room, once) and LavaRock (2
    /// relics, act-1 boss, once); the latch is `relic_counters`, as there.
    fn register_relic_reward_hook_stubs() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_modify_rewards, ModifyRewardsRunFn};
        use crate::runstate::{RelicReward, Reward, RoomType};
        fn once(rs: &mut RunState, relic: crate::RelicId, n: usize, r: &mut Vec<Reward>) {
            if rs.relic_counters.insert(relic, 1).is_none() {
                for _ in 0..n {
                    r.push(Reward::Relic(RelicReward::new(relic)));
                }
            }
        }
        fn wongo(rs: &mut RunState, r: &mut Vec<Reward>, _: RoomType) -> EffectResult {
            once(rs, crate::RelicId::WongosMysteryTicket, 3, r);
            EffectResult::Resolved
        }
        fn lava(rs: &mut RunState, r: &mut Vec<Reward>, room: RoomType) -> EffectResult {
            if room == RoomType::Boss && rs.act_index == 1 {
                once(rs, crate::RelicId::LavaRock, 2, r);
            }
            EffectResult::Resolved
        }
        register_modify_rewards(
            crate::RelicId::WongosMysteryTicket,
            wongo as ModifyRewardsRunFn,
        );
        register_modify_rewards(crate::RelicId::LavaRock, lava as ModifyRewardsRunFn);
    }

    /// `Rewards` cursor at the Prayer Wheel roll of the last
    /// [`win_room_with_hook_relics`] (one per test process).
    static HOOK_CARD_ROLL_AT: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);

    /// Win a combat in `room` (act 1) owning `relics` in that acquisition
    /// order; return the relics gained and the `Rewards` cursor advance.
    fn win_room_with_hook_relics(
        room: crate::runstate::RoomType,
        relics: &[crate::RelicId],
    ) -> (Vec<crate::RelicId>, u32) {
        use crate::runstate::{CardReward, RoomType};
        use crate::{RelicId, RelicRarity};
        fn hook(rs: &mut RunState, _room: RoomType) -> CardReward {
            *HOOK_CARD_ROLL_AT.lock().expect("lock") = Some(rs.rng.rewards.counter());
            CardReward::from_options(vec![crate::cards::CardId::Anger; 3])
        }
        register_relic_reward_hook_stubs();
        *HOOK_CARD_ROLL_AT.lock().expect("lock") = None;
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_hook_card_reward = Some(hook);
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(callbacks);
        let mut by_rarity = std::collections::BTreeMap::new();
        for rarity in [
            RelicRarity::Common,
            RelicRarity::Uncommon,
            RelicRarity::Rare,
        ] {
            by_rarity.insert(
                rarity,
                vec![RelicId::Anchor, RelicId::Vajra, RelicId::LuckyFysh],
            );
        }
        rm.run_state
            .populate_relic_grab_bag_by_rarity(by_rarity, Vec::new(), Vec::new());
        rm.run_state.relics = relics.to_vec();
        rm.run_state.act_index = 1;
        rm.run_state.current_room = Some(crate::runstate::Room::new(room));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let before = rm.run_state.rng.rewards.counter();
        let _ = rm.exit_combat_and_transition();
        let gained = rm.run_state.relics[relics.len()..].to_vec();
        (gained, rm.run_state.rng.rewards.counter() - before)
    }

    /// WongosMysteryTicket (`WongosMysteryTicket.cs:80-104`) adds three
    /// `RelicReward(player)` and LavaRock (`LavaRock.cs:38-62`, act-1 boss)
    /// two; each populates (a `Rewards` rarity roll + grab-bag pull) and is
    /// auto-collected. Before, the listener latched and the relics were lost.
    #[test]
    #[serial_test::serial(global_registry)]
    fn wongo_and_lava_rock_grant_their_relic_rewards() {
        use crate::runstate::RoomType;
        use crate::RelicId::{LavaRock, WongosMysteryTicket};
        let (_, base) = win_room_with_hook_relics(RoomType::Monster, &[]);
        let (gained, adv) = win_room_with_hook_relics(RoomType::Monster, &[WongosMysteryTicket]);
        assert_eq!(gained.len(), 3, "Wongo's three relics: {gained:?}");
        assert!(adv > base, "each relic reward reads Rewards");

        let (boss_gained, _) = win_room_with_hook_relics(RoomType::Boss, &[LavaRock]);
        assert_eq!(
            boss_gained.len(),
            2,
            "LavaRock's two relics: {boss_gained:?}"
        );
        let (monster_gained, _) = win_room_with_hook_relics(RoomType::Monster, &[LavaRock]);
        assert!(monster_gained.is_empty(), "LavaRock is boss-only");
    }

    /// An egg among LavaRock's boss relics is obtained after the boss card
    /// slate is rolled, so it upgrades the shown options
    /// (`CardReward.OnRelicObtained`, CardReward.cs:168-182). Before, only
    /// the Monster/Elite path ran the eggs over the open reward (Spire Bench
    /// seed 180001039, Toxic Egg off Lava Rock).
    #[test]
    #[serial_test::serial(global_registry)]
    fn an_egg_off_lava_rock_upgrades_the_boss_card_reward() {
        use crate::{RelicId, RelicRarity};
        register_relic_reward_hook_stubs();
        crate::run_effects::register_modify_card_reward_options_late(
            RelicId::MoltenEgg,
            upgrade_all_if_molten_egg as crate::run_effects::ModifyCardRewardOptionsLateRunFn,
        );
        let mut rm = RunManager::new(7, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        let mut by_rarity = std::collections::BTreeMap::new();
        for rarity in [
            RelicRarity::Common,
            RelicRarity::Uncommon,
            RelicRarity::Rare,
        ] {
            by_rarity.insert(rarity, vec![RelicId::MoltenEgg, RelicId::Anchor]);
        }
        rm.run_state
            .populate_relic_grab_bag_by_rarity(by_rarity, Vec::new(), Vec::new());
        rm.run_state.relics = vec![RelicId::LavaRock];
        rm.run_state.act_index = 1;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert!(rm.run_state.relics.contains(&RelicId::MoltenEgg));
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(rm.card_reward_options.len(), 3);
        assert_eq!(rm.card_reward_upgraded, vec![true; 3]);
    }

    /// `Hook.ModifyRewards` walks the relics in acquisition order, so a
    /// Prayer Wheel card reward rolls before or after Wongo's relic rarity
    /// draws depending on which relic was obtained first.
    #[test]
    #[serial_test::serial(global_registry)]
    fn hook_rewards_populate_in_relic_acquisition_order() {
        use crate::runstate::RoomType;
        use crate::RelicId::{PrayerWheel, WongosMysteryTicket};
        let (_, wheel_only) = win_room_with_hook_relics(RoomType::Monster, &[PrayerWheel]);
        let wheel_at = HOOK_CARD_ROLL_AT.lock().expect("lock").expect("rolled");
        let (_, wongo_only) = win_room_with_hook_relics(RoomType::Monster, &[WongosMysteryTicket]);
        let (_, base) = win_room_with_hook_relics(RoomType::Monster, &[]);
        let relic_draws = wongo_only - base;

        let (gained, adv) =
            win_room_with_hook_relics(RoomType::Monster, &[PrayerWheel, WongosMysteryTicket]);
        assert_eq!(gained.len(), 3);
        assert_eq!(adv, wheel_only + relic_draws);
        assert_eq!(
            HOOK_CARD_ROLL_AT.lock().expect("lock").expect("rolled"),
            wheel_at
        );

        let (_, adv) =
            win_room_with_hook_relics(RoomType::Monster, &[WongosMysteryTicket, PrayerWheel]);
        assert_eq!(adv, wheel_only + relic_draws);
        assert_eq!(
            HOOK_CARD_ROLL_AT.lock().expect("lock").expect("rolled"),
            wheel_at + relic_draws
        );
    }

    /// A White Star dropped by this very elite is obtained after the set's
    /// `TryModifyRewards` ran, so it adds no card reward to its own fight
    /// (act23 probe Ironclad:1001).
    #[test]
    fn white_star_from_this_elite_adds_no_card_reward() {
        use crate::runstate::{CardReward, RoomType};
        use crate::{RelicId, RelicRarity};
        fn hook(_rs: &mut RunState, _room: RoomType) -> CardReward {
            panic!("White Star obtained from this elite must not roll a reward")
        }
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_hook_card_reward = Some(hook);
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(callbacks);
        let mut by_rarity = std::collections::BTreeMap::new();
        for rarity in [
            RelicRarity::Common,
            RelicRarity::Uncommon,
            RelicRarity::Rare,
        ] {
            by_rarity.insert(rarity, vec![RelicId::WhiteStar]);
        }
        rm.run_state
            .populate_relic_grab_bag_by_rarity(by_rarity, Vec::new(), Vec::new());
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Elite));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert!(rm.run_state.relics.contains(&RelicId::WhiteStar));
        assert!(rm.run_state.pending_rewards.is_empty());
    }

    /// The Elite's relic is obtained only once the whole reward set is
    /// populated: a White Star card reward rolls first (its Wing Charm pick
    /// reads `Rng.Niche` before Whetstone's `AfterObtained` shuffle does), and
    /// an egg among the relics still upgrades that queued slate through
    /// `CardReward.OnRelicObtained` (`CardReward.cs`). Loadout Regent 7371
    /// (v0.107.1).
    #[test]
    fn white_star_card_reward_rolls_before_the_elite_relic_is_obtained() {
        use crate::runstate::{CardReward, Reward, RoomType};
        use crate::{RelicId, RelicRarity};
        static EGG_OWNED_AT_ROLL: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);
        fn hook(rs: &mut RunState, _room: RoomType) -> CardReward {
            *EGG_OWNED_AT_ROLL.lock().expect("lock") =
                Some(rs.relics.contains(&RelicId::MoltenEgg));
            CardReward::from_options(vec![crate::cards::CardId::Anger; 3])
        }
        crate::run_effects::register_modify_card_reward_options_late(
            RelicId::MoltenEgg,
            upgrade_all_if_molten_egg as crate::run_effects::ModifyCardRewardOptionsLateRunFn,
        );
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_hook_card_reward = Some(hook);
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(callbacks);
        let mut by_rarity = std::collections::BTreeMap::new();
        for rarity in [
            RelicRarity::Common,
            RelicRarity::Uncommon,
            RelicRarity::Rare,
        ] {
            by_rarity.insert(rarity, vec![RelicId::MoltenEgg]);
        }
        rm.run_state
            .populate_relic_grab_bag_by_rarity(by_rarity, Vec::new(), Vec::new());
        rm.run_state.relics = vec![RelicId::WhiteStar];
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Elite));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert!(rm.run_state.relics.contains(&RelicId::MoltenEgg));
        assert_eq!(*EGG_OWNED_AT_ROLL.lock().expect("lock"), Some(false));
        let Some(Reward::Card(white_star)) = rm.run_state.pending_rewards.first() else {
            panic!(
                "White Star reward queued: {:?}",
                rm.run_state.pending_rewards
            );
        };
        assert_eq!(
            white_star.upgraded,
            vec![true; 3],
            "the egg upgrades the queued slate"
        );
    }

    /// An "up to N" deck-enchant batch (Kifuda / Gnarled Hammer,
    /// `CardSelectorPrefs(prompt, 0, 3)`, `Kifuda.cs:26`) can be confirmed
    /// after one pick: the rest is dropped and the run moves on (act23 probe
    /// Regent:1001 at v0.111.0). An exact-N batch is never dropped.
    #[test]
    fn decline_optional_deck_enchants_drops_only_the_optional_batch() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::MapChoice);
        for _ in 0..3 {
            let mut strike = crate::cards::Card::pod_defaults();
            strike.card_id = crate::cards::CardId::StrikeIronclad;
            rm.run_state.master_deck.push(strike);
        }
        let pick = |optional| crate::runstate::PendingDeckEnchant {
            enchantment: crate::cards::EnchantmentId::Adroit,
            amount: 3,
            type_restriction: None,
            secondary_type: None,
            optional,
        };
        rm.run_state.pending_deck_enchants = vec![pick(true), pick(true), pick(true)];
        assert_eq!(
            rm.take_action(RunAction::EnchantDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.decline_optional_deck_enchants(), 2);
        assert!(rm.run_state.pending_deck_enchants.is_empty());
        assert_eq!(rm.phase(), Phase::MapChoice);

        rm.run_state.pending_deck_enchants = vec![pick(false)];
        assert_eq!(rm.decline_optional_deck_enchants(), 0);
        assert_eq!(rm.run_state.pending_deck_enchants.len(), 1);
    }

    /// PrayerWheel (Monster) / WhiteStar (Elite) add a second card reward to
    /// the room (`PrayerWheel.cs:24`, `WhiteStar.cs:29`): rolled with the
    /// room's rewards and offered right after the room's own card reward
    /// (act23 probe Necrobinder:1012).
    #[test]
    fn relic_hook_card_reward_follows_the_rooms_card_reward() {
        use crate::runstate::{CardReward, RoomType};
        fn hook(_rs: &mut RunState, room: RoomType) -> CardReward {
            assert_eq!(room, RoomType::Monster, "Prayer Wheel rolls Monster odds");
            CardReward::from_options(vec![crate::cards::CardId::Anger; 3])
        }
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_hook_card_reward = Some(hook);
        let mut rm = RunManager::new(7, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state.relics = vec![crate::RelicId::PrayerWheel];
        rm.run_state.current_room = Some(crate::runstate::Room::new(RoomType::Monster));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(
            rm.card_reward_options()[0],
            crate::cards::CardId::StrikeIronclad,
            "the room's own reward first"
        );
        let _ = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(
            rm.card_reward_options(),
            &[crate::cards::CardId::Anger; 3][..],
            "then the Prayer Wheel reward"
        );
        let _ = rm.take_action(RunAction::PickCardReward { idx: None });
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    /// `Guilty.AfterCombatEnd` (`Guilty.cs:46`, same in both builds): each
    /// Guilty counts its own combats and removes itself at the end of its
    /// fifth; a Guilty gained later keeps its own count (GH #806).
    #[test]
    fn guilty_removes_itself_after_five_combats_both_versions() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_game_version(version);
            rm.run_state.master_deck.push(guilty_card());
            win_synthetic_combats(&mut rm, 3);
            rm.run_state.master_deck.push(guilty_card());
            win_synthetic_combats(&mut rm, 1);
            assert_eq!(guilty_count(&rm), 2, "4 and 1 combats seen ({version:?})");
            win_synthetic_combats(&mut rm, 1);
            assert_eq!(guilty_count(&rm), 1, "the first leaves after its 5th");
            win_synthetic_combats(&mut rm, 2);
            assert_eq!(guilty_count(&rm), 1, "the second has seen 4");
            win_synthetic_combats(&mut rm, 1);
            assert_eq!(guilty_count(&rm), 0);
        }
    }

    #[test]
    fn exit_combat_clears_settled_swipe_ledger() {
        // Bead `sts2-rs-RP13` follow-up (shadow census seed 1034): the exit
        // callback removes each un-reclaimed stolen card from `master_deck`
        // exactly once. The combat object is then restored into `self.combat`
        // for the reward screen, so a stale `swipe_stolen` ledger makes the
        // sts2-py deck view subtract the same identity AGAIN — with a
        // duplicate-id deck (2× Stampede) that ate the surviving copy. After
        // `exit_combat_and_transition` the ledger must be empty.
        fn flushing_exit(rs: &mut crate::runstate::RunState, combat: &crate::CombatState) {
            // Minimal stand-in for run_bridge's exit_combat swipe flush.
            for stolen in &combat.swipe_stolen {
                if stolen.reclaimed {
                    continue;
                }
                if let Some(pos) = rs
                    .master_deck
                    .iter()
                    .position(|c| c.card_id == stolen.card_id && c.upgraded == stolen.upgraded)
                {
                    rs.master_deck.remove(pos);
                }
            }
        }
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.callbacks.exit_combat = Some(flushing_exit);
        rm.run_state.current_room = Some(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        // Duplicate-identity deck: the double-subtract only bites when a
        // second (card_id, upgraded) match survives the flush.
        for _ in 0..2 {
            let mut strike = crate::cards::Card::pod_defaults();
            strike.card_id = crate::cards::CardId::StrikeIronclad;
            rm.run_state.master_deck.push(strike);
        }
        let strikes_before = rm
            .run_state
            .master_deck
            .iter()
            .filter(|c| c.card_id == crate::cards::CardId::StrikeIronclad && !c.upgraded)
            .count();
        let mut combat = crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        };
        let thief = crate::CreatureUid::new(1).unwrap();
        combat.record_swipe_steal(thief, crate::cards::CardId::StrikeIronclad, false);
        rm.combat = Some(combat);
        rm.set_phase(Phase::Combat);

        let _ = rm.exit_combat_and_transition();
        let strikes_after = rm
            .run_state
            .master_deck
            .iter()
            .filter(|c| c.card_id == crate::cards::CardId::StrikeIronclad && !c.upgraded)
            .count();
        assert_eq!(
            strikes_after,
            strikes_before - 1,
            "the flush removes the stolen copy exactly once"
        );
        assert!(
            rm.combat
                .as_ref()
                .expect("combat retained for reward screen")
                .swipe_stolen
                .is_empty(),
            "settled steals must not linger for the deck view to re-subtract"
        );
    }

    #[test]
    fn exit_combat_skips_heal_after_combat_on_loss() {
        // The !player_won branch returns before the heal application,
        // so a defeated Ironclad's post-RunOver current_hp stays
        // wherever the combat-side exit_combat callback left it (here
        // the synthetic combat had current_hp=0 via default).
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.current_hp = 0;
        rm.run_state.current_room = Some(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: false,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::RunOver);
        assert_eq!(
            rm.run_state.current_hp, 0,
            "heal must not fire on loss path"
        );
    }

    #[test]
    fn resolve_combat_fast_loss_ends_run() {
        // AZ M2 planning-transition seam: resolve_combat_fast stamps the
        // built CombatState terminal from a surrogate outcome (instead of
        // playing it) and delegates to exit_combat_and_transition. This
        // exercises the loss -> RunOver branch, which is fully
        // core-testable without content callbacks.
        let mut rm = RunManager::new(1, CharacterId::Ironclad);
        rm.combat = Some(crate::CombatState::default());
        rm.set_phase(Phase::Combat);
        let res = rm.resolve_combat_fast(0.5, /* survived = */ false);
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.is_over && !rm.run_state.player_won);
    }

    /// `AncientEventModel.BeforeEventStarted` (`AncientEventModel.cs:172-193`,
    /// identical in v0.107.1 and v0.111.0) heals when the next act's Ancient
    /// event STARTS, before its options are offered: `MaxHp - CurrentHp`, x0.8
    /// at A2 WearyTraveler. So the player is already healed on the Ancient
    /// (boss-relic) screen, and the pick must not heal a second time (the A2
    /// heal is 80% of what is still missing, not idempotent).
    #[test]
    fn ancient_entry_heal_lands_when_the_ancient_screen_opens() {
        fn pool_stub(_rs: &mut RunState) -> Vec<crate::RelicId> {
            vec![crate::RelicId::Anchor, crate::RelicId::CallingBell]
        }
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            for ascension in [0u8, crate::runstate::WEARY_TRAVELER_ASCENSION_LEVEL] {
                let cb = ContentCallbacks {
                    generate_boss_relic_pool: Some(pool_stub),
                    ..ContentCallbacks::default()
                };
                let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
                rm.run_state.game_version = version;
                rm.run_state.ascension_level = ascension;
                rm.run_state.act_index = 1;
                rm.run_state.max_hp = 100;
                rm.run_state.current_hp = 60;
                rm.run_state.current_room =
                    Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
                rm.combat = Some(crate::CombatState {
                    is_over: true,
                    player_won: true,
                    ..crate::CombatState::default()
                });
                rm.set_phase(Phase::Combat);
                assert_eq!(rm.exit_combat_and_transition(), ActionResult::Advanced);
                // Drain the boss card reward (skip) to reach the Ancient screen.
                while rm.phase() == Phase::CardReward {
                    assert_eq!(
                        rm.take_action(RunAction::PickCardReward { idx: None }),
                        ActionResult::Advanced
                    );
                }
                assert_eq!(rm.phase(), Phase::BossRelic);
                // 40 missing: full heal, or floor(40 * 0.8) = 32 from A2.
                let healed = if ascension >= crate::runstate::WEARY_TRAVELER_ASCENSION_LEVEL {
                    92
                } else {
                    100
                };
                assert_eq!(
                    rm.run_state.current_hp, healed,
                    "{version:?} A{ascension}: healed on the Ancient screen"
                );
                assert_eq!(
                    rm.take_action(RunAction::PickBossRelic { idx: 0 }),
                    ActionResult::Advanced
                );
                assert_eq!(
                    rm.run_state.current_hp, healed,
                    "{version:?} A{ascension}: not healed again by the pick"
                );
                assert_eq!(rm.run_state.act_index, 2);
            }
        }
    }

    /// The act-2/3 Ancient is an `EventRoom`, and `EventRoom.EnterInternal`
    /// (`EventRoom.cs:81`, both builds) fires `Hook.AfterRoomEntered` after
    /// the Ancient heal + option roll. So an Event-room listener (MawBank)
    /// fires once when the boss-relic screen opens and not again on the
    /// pick; the empty-pool path (no screen) fires it during the act advance.
    #[test]
    fn ancient_room_fires_after_room_entered_once() {
        use crate::run_effects::{register_after_room_entered, AfterRoomEnteredRunFn};
        fn listener(rs: &mut RunState, rt: crate::runstate::RoomType) -> crate::EffectResult {
            if rt == crate::runstate::RoomType::Event {
                rs.gold += 12;
            }
            crate::EffectResult::Resolved
        }
        fn pool_stub(_rs: &mut RunState) -> Vec<crate::RelicId> {
            vec![crate::RelicId::Anchor, crate::RelicId::CallingBell]
        }
        fn empty_pool(_rs: &mut RunState) -> Vec<crate::RelicId> {
            Vec::new()
        }
        register_after_room_entered(crate::RelicId::MawBank, listener as AfterRoomEnteredRunFn);
        for (pool, opens_screen) in [
            (pool_stub as fn(&mut RunState) -> Vec<crate::RelicId>, true),
            (empty_pool, false),
        ] {
            let cb = ContentCallbacks {
                generate_boss_relic_pool: Some(pool),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.act_index = 1;
            rm.run_state.current_room =
                Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let before = rm.run_state.gold;
            let _ = rm.exit_combat_and_transition();
            while rm.phase() == Phase::CardReward {
                let _ = rm.take_action(RunAction::PickCardReward { idx: None });
            }
            if opens_screen {
                assert_eq!(rm.phase(), Phase::BossRelic);
                assert_eq!(rm.run_state.gold, before + 12, "fired as the screen opens");
                let _ = rm.take_action(RunAction::PickBossRelic { idx: 0 });
            }
            assert_eq!(rm.run_state.act_index, 2);
            assert_eq!(
                rm.run_state.gold,
                before + 12,
                "exactly one Ancient-room entry (screen opened: {opens_screen})"
            );
        }
    }

    #[test]
    fn bossrelic_dispatch_via_exit_combat_on_act1_or_act2_boss_win() {
        // Bead `sts2-rs-4srxg`: verify the BossRelic transition is
        // wired correctly. exit_combat_and_transition routes a player-
        // won Boss-room combat (act_index < 3) through the
        // `generate_boss_relic_pool` callback into Phase::BossRelic
        // with the offered options stashed on RunManager. This is the
        // engine-side proof-of-correctness that complements the
        // full_run_act1to3_ironclad acceptance test, whose pick-first
        // driver cannot win Vantom and therefore can't exercise this
        // path end-to-end.
        fn pool_stub(_rs: &mut RunState) -> Vec<crate::RelicId> {
            vec![
                crate::RelicId::CallingBell,
                crate::RelicId::Anchor,
                crate::RelicId::OldCoin,
            ]
        }
        let cb = ContentCallbacks {
            generate_boss_relic_pool: Some(pool_stub),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.act_index = 1;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let result = rm.exit_combat_and_transition();
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::BossRelic);
        // Available actions on the BossRelic phase fan out one
        // PickBossRelic per pool entry.
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::PickBossRelic { idx: 0 },
                RunAction::PickBossRelic { idx: 1 },
                RunAction::PickBossRelic { idx: 2 },
            ],
            "got {actions:?}"
        );
        // PickBossRelic transitions back to MapChoice and grants the
        // chosen relic.
        let result = rm.take_action(RunAction::PickBossRelic { idx: 1 });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(rm.run_state.relics.contains(&crate::RelicId::Anchor));
    }

    #[test]
    fn act1_boss_win_offers_card_reward_before_boss_relic() {
        // GH #25: winning an Act-1 boss (e.g. the Ceremonial Beast) must
        // offer the combat card reward FIRST and only then the boss-relic
        // choice — mirroring C# `RewardsSet.GenerateRewardsFor`
        // (`RewardsSet.cs:181-185`), where a Boss room yields a
        // `CardReward(ForRoom(Boss), 3)` alongside the boss relic. The
        // pre-fix dispatch routed straight to `Phase::BossRelic` and
        // dropped the card reward entirely.
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::DefendIronclad,
                crate::cards::CardId::Bash,
            ]
        }
        fn pool_stub(_rs: &mut RunState) -> Vec<crate::RelicId> {
            vec![crate::RelicId::CallingBell, crate::RelicId::Anchor]
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(cards),
            generate_boss_relic_pool: Some(pool_stub),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.act_index = 1;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        // Boss win lands on the card-reward screen, not BossRelic.
        let result = rm.exit_combat_and_transition();
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.phase(),
            Phase::CardReward,
            "Act-1 boss win must surface the card reward first"
        );
        assert!(
            rm.get_available_actions()
                .iter()
                .any(|a| matches!(a, RunAction::PickCardReward { idx: Some(_) })),
            "a card pick is offered"
        );
        let deck_before = rm.run_state.master_deck.len();

        // Picking a card adds it to the deck and then advances to the
        // boss-relic choice (pre-generated at boss-win time).
        let result = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.run_state.master_deck.len(), deck_before + 1);
        assert_eq!(
            rm.phase(),
            Phase::BossRelic,
            "after the card reward resolves, the boss relic is offered"
        );
        assert_eq!(rm.boss_relic_options().len(), 2);

        // Picking the boss relic finally returns to the map.
        let result = rm.take_action(RunAction::PickBossRelic { idx: 0 });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(rm.run_state.relics.contains(&crate::RelicId::CallingBell));
    }

    /// v0.111.0 `Hook.BeforeCombatRewardOffered` fires once per combat
    /// reward set, after the set is built, carrying the rolled card options
    /// (and an Elite's relic); v0.107.1 has no such hook (decomp
    /// CombatRoom.cs:264-276). GH #795.
    #[test]
    fn act1_boss_win_offers_card_reward_before_boss_relic_v0111() {
        use std::sync::Mutex;
        static SEEN: Mutex<Vec<crate::run_effects::CombatRewardsSet>> = Mutex::new(Vec::new());
        fn record(
            _rs: &mut RunState,
            set: &crate::run_effects::CombatRewardsSet,
        ) -> crate::card_effects::EffectResult {
            SEEN.lock().expect("lock").push(set.clone());
            crate::card_effects::EffectResult::Resolved
        }
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::Bash,
            ]
        }
        crate::run_effects::register_before_combat_reward_offered(
            crate::RelicId::LastingCandy,
            record,
        );
        for (version, room, fired) in [
            (
                crate::GameVersion::V0_107_1,
                crate::runstate::RoomType::Monster,
                false,
            ),
            (
                crate::GameVersion::V0_111_0,
                crate::runstate::RoomType::Monster,
                true,
            ),
            (
                crate::GameVersion::V0_111_0,
                crate::runstate::RoomType::Boss,
                true,
            ),
        ] {
            SEEN.lock().expect("lock").clear();
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(cards),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.game_version = version;
            // The hook runs for relics owned when the set is generated.
            rm.run_state.relics.push(crate::RelicId::LastingCandy);
            rm.run_state.act_index = 1;
            rm.run_state.current_room = Some(crate::runstate::Room::new(room));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let _ = rm.exit_combat_and_transition();
            let seen = SEEN.lock().expect("lock").clone();
            if fired {
                assert_eq!(seen.len(), 1, "{version} {room:?}: one set");
                assert_eq!(seen[0].room_type, room);
                assert!(seen[0].has_card_reward());
                assert_eq!(
                    seen[0].rewards[0],
                    crate::runstate::Reward::Card(crate::runstate::CardReward::from_options(
                        cards(&mut rm.run_state)
                    ))
                );
            } else {
                assert!(seen.is_empty(), "{version}: no hook");
            }
        }
    }

    #[test]
    fn act1_boss_card_reward_can_be_skipped_to_boss_relic() {
        // The boss card reward honors skip (`PickCardReward { idx: None }`)
        // and still surfaces the boss-relic choice afterward — skipping the
        // card must not strand the run nor drop the boss relic.
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash]
        }
        fn pool_stub(_rs: &mut RunState) -> Vec<crate::RelicId> {
            vec![crate::RelicId::Anchor]
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(cards),
            generate_boss_relic_pool: Some(pool_stub),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.act_index = 2;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::CardReward);
        let deck_before = rm.run_state.master_deck.len();

        // Skip the card.
        let result = rm.take_action(RunAction::PickCardReward { idx: None });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.master_deck.len(),
            deck_before,
            "skipping adds no card"
        );
        assert_eq!(rm.phase(), Phase::BossRelic);
    }

    /// The boss-relic (next-act Ancient) offers are rolled when the Ancient
    /// event STARTS — C# `EventModel.BeginEvent` → `SetInitialEventState` →
    /// `GenerateInitialOptions` (`EventModel.cs:242-267`, both builds) — which
    /// is AFTER the boss card reward was taken. Tanx adds TriBoomerang to its
    /// pool iff the deck holds >= 3 `Instinct.CanEnchant` cards
    /// (`Tanx.cs:136-141`, both builds), so a 2-Attack deck that takes an
    /// Attack from the boss card reward must be able to see TriBoomerang,
    /// and one that skips must not. Rolling the offers at boss-win (before
    /// the pick) read the 2-Attack deck in both cases.
    #[test]
    fn boss_card_pick_feeds_the_tanx_triboomerang_condition() {
        use crate::cards::{Card, CardId, CardType};
        use crate::run_room_gen::{AncientId, GeneratedActRooms};
        fn real_roll(rs: &mut RunState) -> Vec<crate::RelicId> {
            rs.roll_boss_relic_offers()
        }
        fn cards(_rs: &mut RunState) -> Vec<CardId> {
            vec![CardId::Bash]
        }
        fn card(id: CardId, ty: CardType) -> Card {
            let mut c = Card::pod_defaults();
            c.card_id = id;
            c.card_type = ty;
            c
        }
        fn boss_won(seed: i32, version: crate::GameVersion) -> RunManager {
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(cards),
                generate_boss_relic_pool: Some(real_roll),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(seed, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.game_version = version;
            // Act-2 boss: the next act's (act 3, 0-based 2) Ancient is Tanx.
            rm.run_state.act_index = 2;
            rm.run_state.generated_rooms = vec![
                GeneratedActRooms::default(),
                GeneratedActRooms::default(),
                GeneratedActRooms {
                    ancient: Some(AncientId::Tanx),
                    ..GeneratedActRooms::default()
                },
            ];
            // Two Instinct-enchantable (unenchanted Attack) cards: one short.
            rm.run_state.master_deck = vec![
                card(CardId::StrikeIronclad, CardType::Attack),
                card(CardId::StrikeIronclad, CardType::Attack),
                card(CardId::DefendIronclad, CardType::Skill),
                card(CardId::DefendIronclad, CardType::Skill),
            ];
            rm.run_state.current_room =
                Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            assert_eq!(rm.exit_combat_and_transition(), ActionResult::Advanced);
            assert_eq!(rm.phase(), Phase::CardReward);
            assert!(
                rm.boss_relic_options().is_empty(),
                "no Ancient offers exist while the boss card reward is open"
            );
            rm
        }
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            // A seed whose Tanx shuffle puts TriBoomerang in the top 3 once
            // it is in the pool (~30% of seeds).
            let seed = (0..256)
                .find(|&seed| {
                    let mut rm = boss_won(seed, version);
                    rm.run_state
                        .master_deck
                        .push(card(CardId::Bash, CardType::Attack));
                    rm.run_state
                        .roll_boss_relic_offers()
                        .contains(&crate::RelicId::TriBoomerang)
                })
                .expect("some seed rolls TriBoomerang");

            let mut took = boss_won(seed, version);
            assert_eq!(
                took.take_action(RunAction::PickCardReward { idx: Some(0) }),
                ActionResult::Advanced
            );
            assert_eq!(took.phase(), Phase::BossRelic);
            assert!(
                took.boss_relic_options()
                    .contains(&crate::RelicId::TriBoomerang),
                "{version:?} seed {seed}: taking Bash makes 3 Attacks → TriBoomerang, got {:?}",
                took.boss_relic_options()
            );

            let mut skipped = boss_won(seed, version);
            assert_eq!(
                skipped.take_action(RunAction::PickCardReward { idx: None }),
                ActionResult::Advanced
            );
            assert_eq!(skipped.phase(), Phase::BossRelic);
            assert!(
                !skipped
                    .boss_relic_options()
                    .contains(&crate::RelicId::TriBoomerang),
                "{version:?} seed {seed}: skipping leaves 2 Attacks → no TriBoomerang, got {:?}",
                skipped.boss_relic_options()
            );

            // Forbidden Grimoire's interactive `CardRemovalReward` belongs to
            // the same boss `RewardsSet`, so it too resolves before the
            // Ancient starts (parity Necrobinder 6125 v0.111.0). A 3-Attack
            // deck that removes an Attack must NOT see TriBoomerang.
            let mut removed = boss_won(seed, version);
            removed
                .run_state
                .master_deck
                .push(card(CardId::Bash, CardType::Attack));
            removed.run_state.interactive_card_removal = true;
            removed
                .run_state
                .pending_rewards
                .push(crate::runstate::Reward::RemoveCard { count: 1 });
            assert_eq!(
                removed.take_action(RunAction::PickCardReward { idx: None }),
                ActionResult::Advanced
            );
            assert_eq!(removed.run_state.pending_deck_removals, 1);
            assert!(
                removed.boss_relic_options().is_empty(),
                "{version:?}: the Ancient waits for the removal pick"
            );
            let order = removed.run_state.removal_offer_order();
            let attack = (0..order.len())
                .find(|&i| removed.run_state.master_deck[order[i]].card_type == CardType::Attack)
                .expect("an Attack is removable");
            assert_eq!(
                removed.take_action(RunAction::RemoveDeckCard { idx: attack }),
                ActionResult::Advanced
            );
            assert_eq!(removed.phase(), Phase::BossRelic);
            assert!(
                !removed
                    .boss_relic_options()
                    .contains(&crate::RelicId::TriBoomerang),
                "{version:?} seed {seed}: removing an Attack leaves 2 → no TriBoomerang, got {:?}",
                removed.boss_relic_options()
            );
        }
    }

    // ── sts2-rs-01o: pending_rewards drain ──────────────────────────────

    fn drain_test_callbacks() -> ContentCallbacks {
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::DefendIronclad,
                crate::cards::CardId::Bash,
            ]
        }
        // `Option` is required by the `roll_potion_reward_kind` callback
        // signature (`fn(&mut RunState) -> Option<PotionKind>`); the wrap is
        // not removable here even though this stub always returns `Some`.
        #[allow(clippy::unnecessary_wraps)]
        fn potion(_rs: &mut RunState) -> Option<crate::potions::PotionKind> {
            Some(crate::potions::PotionKind::FirePotion)
        }
        ContentCallbacks {
            generate_card_reward_options: Some(cards),
            roll_potion_reward_kind: Some(potion),
            ..ContentCallbacks::default()
        }
    }

    #[test]
    fn drain_pending_rewards_materializes_card_and_potion_sentinels() {
        use crate::runstate::{CardReward, PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        // Lost Coffer's after_obtained shape: 1 empty Card + 1 empty Potion.
        rm.run_state
            .pending_rewards
            .push(Reward::Card(CardReward::empty()));
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::empty()));

        let opened = rm.drain_pending_rewards();

        assert!(
            opened,
            "a queued Card sentinel opens a card-reward offering"
        );
        assert_eq!(
            rm.card_reward_options.len(),
            3,
            "card offering filled via generate_card_reward_options"
        );
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::FirePotion],
            "potion sentinel rolled + procured into the run belt"
        );
        assert!(
            rm.run_state.pending_rewards.is_empty(),
            "both sentinels consumed"
        );
    }

    #[test]
    fn drain_pending_card_reward_prefers_noncombat_roller_and_preserves_pity() {
        // PARITY132: a `pending_rewards` Card sentinel (Lost Coffer / Orrery /
        // event card grant) is a `CardCreationSource.Other` reward — it must
        // roll through the NON-combat (base-odds) roller, NOT the pity-updating
        // combat roller, and must leave the run pity counter untouched.
        use crate::runstate::{CardReward, Reward};

        // Distinct stubs so we can tell which roller fired. The non-combat
        // stub also MUTATES pity the way the buggy pity path would, to prove
        // the production base-odds roller is the one that must not.
        fn combat_cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash]
        }
        fn noncombat_cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::DefendIronclad,
            ]
        }
        let callbacks = ContentCallbacks {
            generate_card_reward_options: Some(combat_cards),
            generate_noncombat_card_reward_options: Some(noncombat_cards),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        let pity_before = rm.run_state.card_rarity_odds.current_value;
        rm.run_state
            .pending_rewards
            .push(Reward::Card(CardReward::empty()));

        let opened = rm.drain_pending_rewards();

        assert!(opened, "queued Card sentinel opens an offering");
        assert_eq!(
            rm.card_reward_options,
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::DefendIronclad,
            ],
            "non-combat sentinel rolls via generate_noncombat_card_reward_options, \
             NOT the combat pity roller"
        );
        assert!(
            (rm.run_state.card_rarity_odds.current_value - pity_before).abs() < f32::EPSILON,
            "non-combat card reward must not mutate the run pity counter"
        );
    }

    #[test]
    fn drain_pending_card_reward_falls_back_to_combat_roller_when_noncombat_unwired() {
        // Back-compat: if only the combat roller is wired, the drain path
        // still fills the offering (the `.or(...)` fallback).
        use crate::runstate::{CardReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state
            .pending_rewards
            .push(Reward::Card(CardReward::empty()));
        assert!(rm.drain_pending_rewards());
        assert_eq!(
            rm.card_reward_options.len(),
            3,
            "fallback roller filled offering"
        );
    }

    #[test]
    fn drain_pending_rewards_resolves_card_removal() {
        use crate::runstate::Reward;
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        // Seed a 3-card master deck (parity mode auto-removes from the front).
        rm.run_state.master_deck = vec![
            crate::cards::Card::pod_defaults(),
            crate::cards::Card::pod_defaults(),
            crate::cards::Card::pod_defaults(),
        ];
        rm.run_state
            .pending_rewards
            .push(Reward::RemoveCard { count: 2 });

        let opened = rm.drain_pending_rewards();

        assert!(
            !opened,
            "card-removal resolves immediately, opens no offering"
        );
        assert_eq!(
            rm.run_state.master_deck.len(),
            1,
            "RemoveCard {{ count: 2 }} thinned the deck by 2 (parity mode)"
        );
        assert!(
            rm.run_state.pending_rewards.is_empty(),
            "the RemoveCard sentinel is consumed"
        );
    }

    /// The C# harness offers every CardReward before the room's queued
    /// CardRemovalRewards (`OfferNextCardRemovalReward`), so a removal queued
    /// between two card rewards (Forbidden Grimoire, then WhiteStar) waits
    /// for both picks (loadout Necrobinder 1017).
    #[test]
    fn drain_pending_rewards_defers_card_removal_past_card_rewards() {
        use crate::runstate::{CardReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.master_deck = vec![crate::cards::Card::pod_defaults(); 3];
        rm.run_state.pending_rewards = vec![
            Reward::Card(CardReward::empty()),
            Reward::RemoveCard { count: 1 },
            Reward::Card(CardReward::empty()),
        ];

        assert!(rm.drain_pending_rewards(), "first card reward opens");
        assert_eq!(rm.run_state.master_deck.len(), 3, "removal waits");
        rm.card_reward_options.clear();
        assert!(rm.drain_pending_rewards(), "second card reward opens");
        assert_eq!(rm.run_state.master_deck.len(), 3, "removal still waits");
        rm.card_reward_options.clear();
        assert!(!rm.drain_pending_rewards());
        assert_eq!(
            rm.run_state.master_deck.len(),
            2,
            "removal after the last card reward"
        );
        assert!(rm.run_state.pending_rewards.is_empty());
    }

    #[test]
    fn drain_pending_rewards_honors_belt_capacity() {
        use crate::runstate::{PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.max_potion_slots = 1;
        for _ in 0..3 {
            rm.run_state
                .pending_rewards
                .push(Reward::Potion(PotionReward::empty()));
        }

        let opened = rm.drain_pending_rewards();

        assert!(!opened, "no card sentinel queued");
        assert_eq!(
            rm.run_state.potions.len(),
            1,
            "belt capped at max_potion_slots; overflow potions dropped"
        );
        assert!(
            rm.run_state.pending_rewards.is_empty(),
            "queue fully drained"
        );
        assert_eq!(
            rm.run_state.potions_overflow_dropped, 2,
            "the 2 overflow potions are counted, not silently evaporated (GH #252)"
        );
        assert!(
            rm.run_state.pending_potion_swaps.is_empty(),
            "non-interactive default never queues a swap decision"
        );
    }

    #[test]
    fn full_belt_direct_procure_drops_without_swap() {
        // GH #1069: PhialHolster / NeowsSacrifice call `PotionCmd.TryToProcure`
        // directly — no reward screen keeps the potion claimable, so a full
        // belt loses it even with the interactive swap on.
        use crate::potions::PotionKind;
        use crate::runstate::{PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.interactive_potion_swap = true;
        rm.run_state.max_potion_slots = 2;
        assert!(rm.run_state.add_potion_to_belt(PotionKind::BlockPotion));
        assert!(rm.run_state.add_potion_to_belt(PotionKind::FirePotion));
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::direct(
                PotionKind::EnergyPotion,
            )));

        let _ = rm.drain_pending_rewards();

        assert!(
            rm.run_state.pending_potion_swaps.is_empty(),
            "no swap for a direct procure"
        );
        assert_eq!(rm.run_state.potions_overflow_dropped, 1);
        assert_eq!(
            rm.run_state.potions,
            vec![PotionKind::BlockPotion, PotionKind::FirePotion]
        );
    }

    #[test]
    fn full_belt_potion_reward_surfaces_interactive_swap() {
        use crate::potions::PotionKind;
        use crate::runstate::{PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.interactive_potion_swap = true;
        rm.run_state.max_potion_slots = 2;
        assert!(rm.run_state.add_potion_to_belt(PotionKind::BlockPotion));
        assert!(rm.run_state.add_potion_to_belt(PotionKind::FirePotion));
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::with_kind(
                PotionKind::EnergyPotion,
            )));

        let _ = rm.drain_pending_rewards();

        assert_eq!(
            rm.run_state.pending_potion_swaps,
            vec![PotionKind::EnergyPotion],
            "full belt queues the reward as a pending swap decision"
        );
        // Decline-first action surface: [None, Some(0), Some(1)].
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::PotionSwap { discard_slot: None },
                RunAction::PotionSwap {
                    discard_slot: Some(0)
                },
                RunAction::PotionSwap {
                    discard_slot: Some(1)
                },
            ],
            "swap preempt lists decline first, then one discard per held slot"
        );
        // Swap out slot 1: FirePotion discarded, EnergyPotion in its place.
        let result = rm.take_action(RunAction::PotionSwap {
            discard_slot: Some(1),
        });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.potions,
            vec![PotionKind::BlockPotion, PotionKind::EnergyPotion],
            "discarded slot is refilled in place (C# fill-first-empty)"
        );
        assert!(rm.run_state.pending_potion_swaps.is_empty());
        assert_eq!(
            rm.run_state.potions_overflow_dropped, 0,
            "a completed swap loses nothing"
        );
    }

    #[test]
    fn declined_potion_swap_counts_overflow_and_keeps_belt() {
        use crate::potions::PotionKind;
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.interactive_potion_swap = true;
        rm.run_state.max_potion_slots = 1;
        assert!(rm.run_state.add_potion_to_belt(PotionKind::BlockPotion));
        assert!(!rm.run_state.claim_potion_reward(PotionKind::EnergyPotion));

        let result = rm.take_action(RunAction::PotionSwap { discard_slot: None });

        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.potions,
            vec![PotionKind::BlockPotion],
            "declining keeps the held belt untouched"
        );
        assert!(rm.run_state.pending_potion_swaps.is_empty());
        assert_eq!(
            rm.run_state.potions_overflow_dropped, 1,
            "a declined reward potion is counted as overflow waste"
        );
        // With no swap pending, the action is rejected.
        assert_eq!(
            rm.take_action(RunAction::PotionSwap { discard_slot: None }),
            ActionResult::InvalidForPhase
        );
    }

    #[test]
    fn drain_pending_rewards_uses_prerolled_potion_kind() {
        use crate::runstate::{PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        // A pre-rolled kind (PhialHolster procure) must be kept verbatim,
        // not re-rolled through the callback (which would yield FirePotion).
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::with_kind(
                crate::potions::PotionKind::EnergyPotion,
            )));

        let _ = rm.drain_pending_rewards();

        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::EnergyPotion],
            "pre-rolled potion kind preserved"
        );
    }

    #[test]
    fn bossrelic_empty_pool_falls_through_to_map_not_softlock() {
        // Bead `sts2-rs-7ufeb`: a won Act-1 boss whose
        // `generate_boss_relic_pool` callback yields an EMPTY pool must
        // NOT strand at Phase::BossRelic (which would surface zero legal
        // actions and softlock the external driver) — it falls through to
        // MapChoice, same as the no-callback path. Surfaced by the W8.2
        // act1_replay corpus driver: seed H4AJPJL7Y2 (asc 5) won the boss
        // but the driver recorded engine_won=None on no_actions_phase=
        // boss_relic.
        fn empty_pool(_rs: &mut RunState) -> Vec<crate::RelicId> {
            Vec::new()
        }
        let cb = ContentCallbacks {
            generate_boss_relic_pool: Some(empty_pool),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.act_index = 1;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let result = rm.exit_combat_and_transition();
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.phase(),
            Phase::MapChoice,
            "empty boss-relic pool must fall through to MapChoice, not strand at BossRelic"
        );
        assert!(
            rm.boss_relic_options.is_empty(),
            "no boss-relic options should be offered"
        );
        // And the run is not over (a won Act-1 boss continues to Act-2).
        assert!(!rm.run_state.is_over);
    }

    #[test]
    fn bossrelic_skipped_on_act3_boss_win_for_run_over() {
        // Act-3 boss-win is terminal (player_won + final act); the
        // dispatch routes directly to RunOver, NOT BossRelic.
        let cb = ContentCallbacks::default();
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
        rm.run_state.act_index = 3;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.player_won);
    }

    // SLOW (~30s in debug): sweeps 24 seeds × full act-map generation.
    // The `slow_` name prefix is the project's slow-test marker —
    // `.config/nextest.toml`'s `default-filter` excludes it from the
    // default run. Execute it with `cargo nextest run --profile slow`.
    #[test]
    fn slow_start_map_moves_only_offer_live_row1_children_not_pruned_ghosts() {
        // Regression (workbench-combat-parity): `prune_and_repair`
        // removes duplicate path segments from the map's `grid` but
        // leaves the pruned ghost nodes in the raw `points` vec (the
        // convention `full_map_view` documents). `next_map_children_cols`
        // / `do_map_move` used to read `points.filter(row == 1)` for the
        // start row, so those ghosts surfaced as legal first moves. A
        // ghost has no children, so taking that move fell through to the
        // act-boss col — collapsing every run to "row-1 combat → boss".
        //
        // Invariant: the start row's offered Move cols must exactly equal
        // the grid-live row-1 nodes (= the start node's children, what
        // `full_map_view` renders), and taking any offered start move must
        // land on row 1 (never the boss).
        // 24 seeds spans both pruned-ghost maps (the pre-fix bug, common
        // — ~half of seeds) and clean maps; map generation is the costly
        // part in a debug build, so cap the sweep rather than probe
        // hundreds of layouts.
        for seed in 0..24_i32 {
            let rm = RunManager::new(seed, CharacterId::Ironclad);
            assert_eq!(rm.phase(), Phase::MapChoice, "seed {seed}");

            let offered: Vec<i32> = rm
                .get_available_actions()
                .into_iter()
                .filter_map(|a| match a {
                    RunAction::Move { col } => Some(col),
                    _ => None,
                })
                .collect();

            let act_map = rm.run_state.current_act_map.as_ref().expect("map");
            let view = act_map.full_map_view(None, &[]);
            let mut row1_cols: Vec<i32> = view
                .rows
                .get(1)
                .map(|row| row.iter().map(|n| n.coord.col).collect())
                .unwrap_or_default();
            row1_cols.sort_unstable();
            let boss_row = view.boss.map_or(i32::MAX, |b| b.coord.row);

            assert_eq!(
                offered, row1_cols,
                "seed {seed}: offered start moves {offered:?} must match \
                 grid-live row-1 cols {row1_cols:?} (no pruned ghosts)"
            );

            // Every offered start move must resolve to a row-1 node, not
            // teleport to the boss. `do_map_move` writes `current_room`
            // with the resolved coord before dispatching by room type, so
            // we read the coord directly — the dispatch itself returns
            // `NotImplemented` here because pure-core tests wire no content
            // combat callback, which is irrelevant to the map resolution
            // under test.
            for &col in &offered {
                let mut probe = RunManager::new(seed, CharacterId::Ironclad);
                let _ = probe.do_map_move(col);
                let landed = probe
                    .run_state
                    .current_room
                    .and_then(|r| r.map_coord)
                    .expect("entered room carries a coord");
                assert_eq!(
                    landed.row, 1,
                    "seed {seed}: start move col {col} landed at row {} (boss row {boss_row}); \
                     a ghost first move fell through to the boss",
                    landed.row
                );
            }
        }
    }

    #[test]
    fn interactive_card_removal_defers_to_a_player_pick_else_auto_removes() {
        fn deck_of(n: u32) -> Vec<crate::Card> {
            (1..=n)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect()
        }

        // Default (parity) mode: removal happens immediately, no pending
        // picks surface.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck = deck_of(3);
        assert_eq!(rm.run_state.remove_cards_from_deck(1), 1);
        assert_eq!(rm.run_state.master_deck.len(), 2);
        assert_eq!(rm.run_state.pending_deck_removals, 0);

        // Interactive mode: removal is deferred to a player pick.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_removal = true;
        rm.run_state.master_deck = deck_of(3);
        assert_eq!(
            rm.run_state.remove_cards_from_deck(1),
            0,
            "nothing removed yet"
        );
        assert_eq!(
            rm.run_state.master_deck.len(),
            3,
            "deck untouched until the pick"
        );
        assert_eq!(rm.run_state.pending_deck_removals, 1);

        // The pending removal preempts the current phase's actions with one
        // RemoveDeckCard per deck card, and resolving one drains the queue.
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::RemoveDeckCard { idx: 0 },
                RunAction::RemoveDeckCard { idx: 1 },
                RunAction::RemoveDeckCard { idx: 2 },
            ],
        );
        assert_eq!(
            rm.take_action(RunAction::RemoveDeckCard { idx: 1 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.master_deck.len(), 2);
        assert_eq!(rm.run_state.pending_deck_removals, 0);
        // With the queue drained, the normal phase action surface returns.
        assert!(!rm
            .get_available_actions()
            .iter()
            .any(|a| matches!(a, RunAction::RemoveDeckCard { .. })));
    }

    /// Bead `sts2-rs-1hiht`: a "remove-then-damage" relic (PrecariousShears)
    /// parks its HP cost in `pending_post_removal_hp_loss`; the damage must
    /// land only when the interactive removal batch FULLY drains — not on the
    /// first of multiple picks — matching C#'s suspend-then-`Damage` order.
    #[test]
    fn pending_post_removal_hp_loss_applies_when_removal_batch_drains() {
        fn deck_of(n: u32) -> Vec<crate::Card> {
            (1..=n)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect()
        }
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_removal = true;
        rm.run_state.master_deck = deck_of(5);
        let hp0 = rm.run_state.current_hp;
        // Simulate PrecariousShears: queue 2 removals + defer 16 damage.
        rm.run_state.pending_deck_removals = 2;
        rm.run_state.pending_post_removal_hp_loss = 16;

        // First pick: one removal resolved, batch not yet drained → no damage.
        assert_eq!(
            rm.take_action(RunAction::RemoveDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.pending_deck_removals, 1);
        assert_eq!(rm.run_state.current_hp, hp0, "no damage mid-batch");
        assert_eq!(rm.run_state.pending_post_removal_hp_loss, 16);

        // Second pick: batch drains → the deferred 16 damage applies once.
        assert_eq!(
            rm.take_action(RunAction::RemoveDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.pending_deck_removals, 0);
        assert_eq!(rm.run_state.current_hp, hp0 - 16);
        assert_eq!(rm.run_state.pending_post_removal_hp_loss, 0, "consumed");
    }

    /// Pael's Tooth's stash pick (`PaelsTooth.cs:68-78`): only upgradable
    /// cards are offered, and the picked cards land in the stash in
    /// `Id.Entry` ordinal order once the batch drains.
    #[test]
    fn paels_tooth_removal_batch_stashes_upgradable_picks_in_entry_order() {
        let card = |i: u32, id: crate::cards::CardId, upgraded: bool| crate::Card {
            uid: crate::CardUid::new(i).expect("nz"),
            card_id: id,
            upgraded,
            ..crate::Card::pod_defaults()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_removal = true;
        rm.run_state.master_deck = vec![
            card(1, crate::cards::CardId::StrikeIronclad, true),
            card(2, crate::cards::CardId::StrikeIronclad, false),
            card(3, crate::cards::CardId::Bash, false),
        ];
        rm.run_state.pending_removal_paels_tooth = true;
        rm.run_state.pending_deck_removals = 2;
        // The upgraded Strike is not offered.
        assert_eq!(rm.run_state.removal_offer_order(), vec![1, 2]);
        // Two upgradable cards for `prefs(5)`: C# takes both without a
        // screen (GH #1624), in offer order.
        assert!(rm.take_forced_deck_picks());
        assert!(!rm.run_state.pending_removal_paels_tooth);
        let stored: Vec<_> = rm
            .run_state
            .paels_tooth_stored
            .iter()
            .map(|c| c.card_id)
            .collect();
        assert_eq!(
            stored,
            vec![
                crate::cards::CardId::Bash,
                crate::cards::CardId::StrikeIronclad
            ]
        );
        assert_eq!(rm.run_state.master_deck.len(), 1);
    }

    /// Equal-`Id.Entry` picks keep the SELECTION order through C#'s stable
    /// `OrderBy` (`PaelsTooth.cs:83-88`), and the selector hands them back in
    /// ascending offer order — so the stash must not depend on the order the
    /// driver resolves the batch in. The workbench/RustGame drivers remove
    /// descending, which reversed the Strikes (Ironclad seed 2081: a Sown
    /// Strike at stash slot 1 instead of 2, so the Rewards roll returned a
    /// different Strike).
    #[test]
    fn paels_tooth_stash_keeps_offer_order_for_equal_entries_whatever_the_removal_order() {
        let card = |i: u32, id: crate::cards::CardId| crate::Card {
            uid: crate::CardUid::new(i).expect("nz"),
            card_id: id,
            ..crate::Card::pod_defaults()
        };
        let deck = vec![
            card(1, crate::cards::CardId::StrikeIronclad),
            card(2, crate::cards::CardId::StrikeIronclad),
            card(3, crate::cards::CardId::Bash),
            card(4, crate::cards::CardId::StrikeIronclad),
            card(5, crate::cards::CardId::StrikeIronclad),
        ];
        // Descending, ascending-with-shifts, and a scrambled order: each picks
        // the four Strikes (offer indices are into the CURRENT offer, which
        // shrinks per removal) and keeps the Bash.
        for order in [[4usize, 3, 1, 0], [0, 0, 1, 1], [1, 0, 2, 1]] {
            let mut rm = RunManager::new(0, CharacterId::Ironclad);
            rm.run_state.interactive_card_removal = true;
            rm.run_state.master_deck = deck.clone();
            rm.run_state.pending_removal_paels_tooth = true;
            rm.run_state.pending_deck_removals = 4;
            for idx in order {
                assert_eq!(
                    rm.take_action(RunAction::RemoveDeckCard { idx }),
                    ActionResult::Advanced
                );
            }
            let stored: Vec<u32> = rm
                .run_state
                .paels_tooth_stored
                .iter()
                .map(|c| c.uid.0.get())
                .collect();
            assert_eq!(stored, vec![1, 2, 4, 5], "removal order {order:?}");
            assert_eq!(rm.run_state.master_deck.len(), 1);
        }
    }

    /// ZenWeaver parks its cost in `pending_post_removal_gold_loss`
    /// (`ZenWeaver.cs:72-73`, both builds); it is spent once, when the removal
    /// batch drains.
    #[test]
    fn pending_post_removal_gold_loss_applies_when_removal_batch_drains_both_versions() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_game_version(version);
            rm.run_state.interactive_card_removal = true;
            rm.run_state.master_deck = (1..=4)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect();
            rm.run_state.gold = 300;
            rm.run_state.pending_deck_removals = 2;
            rm.run_state.pending_post_removal_gold_loss = 250;
            let _ = rm.take_action(RunAction::RemoveDeckCard { idx: 0 });
            assert_eq!(rm.run_state.gold, 300, "unpaid mid-batch");
            let _ = rm.take_action(RunAction::RemoveDeckCard { idx: 0 });
            assert_eq!(rm.run_state.gold, 50);
            assert_eq!(rm.run_state.pending_post_removal_gold_loss, 0, "consumed");
        }
    }

    /// SpiritGrafter parks its damage in `pending_post_upgrade_hp_loss`
    /// (`SpiritGrafter.cs:47-52`, both builds); it lands when the upgrade pick
    /// drains.
    #[test]
    fn pending_post_upgrade_hp_loss_applies_when_upgrade_pick_drains_both_versions() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_game_version(version);
            rm.run_state.master_deck = (1..=3)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect();
            let hp0 = rm.run_state.current_hp;
            rm.run_state.pending_deck_upgrades = 1;
            rm.run_state.pending_post_upgrade_hp_loss = 10;
            assert_eq!(rm.do_upgrade_deck_card_at(0), ActionResult::Advanced);
            assert_eq!(rm.run_state.current_hp, hp0 - 10);
            assert_eq!(rm.run_state.pending_post_upgrade_hp_loss, 0, "consumed");
        }
    }

    /// NeowsBones defers its curse to `pending_post_pick_cards`; it must land in
    /// the deck only AFTER the granted relics' interactive picks (here a
    /// Pomander upgrade batch) fully drain — matching C#'s
    /// `await RewardsSet.Offer()` THEN add-curse order. Deck-size-offset parity
    /// cluster (Neow's Bones curse-timing).
    #[test]
    fn pending_post_pick_curse_lands_only_after_upgrade_batch_drains() {
        fn deck_of(n: u32) -> Vec<crate::Card> {
            (1..=n)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect()
        }
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_upgrade = true;
        rm.run_state.master_deck = deck_of(5);
        let curse = crate::Card {
            uid: crate::CardUid::new(99).expect("nz"),
            card_id: crate::cards::CardId::Decay,
            ..crate::Card::pod_defaults()
        };
        // Simulate NeowsBones granting a Pomander (2 interactive upgrades
        // queued) and deferring its curse.
        rm.run_state.pending_deck_upgrades = 2;
        rm.run_state.pending_post_pick_cards = vec![curse];

        // First upgrade pick: batch not yet drained → curse still deferred.
        assert_eq!(
            rm.take_action(RunAction::UpgradeDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.pending_deck_upgrades, 1);
        assert_eq!(
            rm.run_state.master_deck.len(),
            5,
            "curse not added mid-batch"
        );
        assert_eq!(rm.run_state.pending_post_pick_cards.len(), 1);

        // Second upgrade pick: batch drains → the deferred curse drops in once.
        assert_eq!(
            rm.take_action(RunAction::UpgradeDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.pending_deck_upgrades, 0);
        assert_eq!(rm.run_state.master_deck.len(), 6);
        assert_eq!(
            rm.run_state.master_deck.last().map(|c| c.card_id),
            Some(crate::cards::CardId::Decay),
            "curse appended at the deck tail, after the upgrade batch"
        );
        assert!(
            rm.run_state.pending_post_pick_cards.is_empty(),
            "deferral queue consumed"
        );
    }

    /// NeowsBones grants its 2 relics ONE AT A TIME: a relic deferred onto
    /// `pending_post_pick_relic_grants` lands only after the previously
    /// granted relic's interactive pick (here an upgrade batch) settles, and
    /// strictly BEFORE the deferred curse — matching C#'s sequential
    /// `await RewardsSet.Offer()` THEN add-curse order. Multi-relic
    /// interleaving cluster (PARITY22 deck_size, PARITY69 bundle relics).
    #[test]
    fn deferred_relic_grant_lands_after_pick_settles_and_before_curse() {
        fn deck_of(n: u32) -> Vec<crate::Card> {
            (1..=n)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(i).expect("nz"),
                    card_id: crate::cards::CardId::StrikeIronclad,
                    ..crate::Card::pod_defaults()
                })
                .collect()
        }
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_upgrade = true;
        rm.run_state.master_deck = deck_of(5);
        let curse = crate::Card {
            uid: crate::CardUid::new(99).expect("nz"),
            card_id: crate::cards::CardId::Decay,
            ..crate::Card::pod_defaults()
        };
        // Simulate NeowsBones having granted relic[0] (which surfaced a
        // 1-upgrade pick), deferred relic[1] (LavaRock, passive), and deferred
        // its curse.
        rm.run_state.pending_deck_upgrades = 1;
        rm.run_state.pending_post_pick_relic_grants = vec![crate::RelicId::LavaRock];
        rm.run_state.pending_post_pick_cards = vec![curse];

        // Before the pick resolves: neither the relic nor the curse has landed.
        assert!(!rm.run_state.relics.contains(&crate::RelicId::LavaRock));
        assert_eq!(rm.run_state.master_deck.len(), 5);

        // Resolve the upgrade pick → batch settles. The relic-grant drain runs
        // first (LavaRock obtained), then the curse drops in.
        assert_eq!(
            rm.take_action(RunAction::UpgradeDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.pending_deck_upgrades, 0);
        assert!(
            rm.run_state.relics.contains(&crate::RelicId::LavaRock),
            "deferred relic granted once the pick settled"
        );
        assert!(
            rm.run_state.pending_post_pick_relic_grants.is_empty(),
            "relic-grant queue consumed"
        );
        assert_eq!(rm.run_state.master_deck.len(), 6);
        assert_eq!(
            rm.run_state.master_deck.last().map(|c| c.card_id),
            Some(crate::cards::CardId::Decay),
            "curse appended only after the deferred relic was granted"
        );
    }

    /// Bead `sts2-rs-1hiht`: Pomander's `upgrade_random_cards(1)` either
    /// auto-upgrades a random card (default/parity) or — with
    /// `interactive_card_upgrade` — defers to a player pick that surfaces only
    /// the NON-upgraded deck cards, mirroring C#
    /// `Pomander.AfterObtained` → `CardSelectCmd.FromDeckForUpgrade`.
    #[test]
    fn interactive_card_upgrade_defers_to_a_player_pick_else_auto_upgrades() {
        fn deck_mixed() -> Vec<crate::Card> {
            // 3 cards: idx 1 starts already-upgraded (so the interactive
            // surface must skip it).
            (1..=3)
                .map(|i| {
                    let mut c = crate::Card {
                        uid: crate::CardUid::new(i).expect("nz"),
                        card_id: crate::cards::CardId::StrikeIronclad,
                        ..crate::Card::pod_defaults()
                    };
                    if i == 2 {
                        c.upgrade();
                    }
                    c
                })
                .collect()
        }

        // Default (parity) mode: a card is upgraded immediately off the
        // rewards stream; no pending picks surface.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck = deck_mixed();
        assert_eq!(rm.run_state.upgrade_random_cards(1), 1);
        assert_eq!(
            rm.run_state
                .master_deck
                .iter()
                .filter(|c| c.upgraded)
                .count(),
            2,
            "the pre-upgraded card plus one freshly upgraded"
        );
        assert_eq!(rm.run_state.pending_deck_upgrades, 0);

        // Interactive mode: the upgrade is deferred, consuming no RNG.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.interactive_card_upgrade = true;
        rm.run_state.master_deck = deck_mixed();
        let rewards_before = rm.run_state.rng.rewards.counter();
        assert_eq!(
            rm.run_state.upgrade_random_cards(1),
            0,
            "nothing upgraded yet"
        );
        assert_eq!(
            rm.run_state
                .master_deck
                .iter()
                .filter(|c| c.upgraded)
                .count(),
            1,
            "deck untouched until the pick (only the pre-upgraded card)"
        );
        assert_eq!(rm.run_state.pending_deck_upgrades, 1);
        assert_eq!(
            rm.run_state.rng.rewards.counter(),
            rewards_before,
            "interactive defer consumes no rewards RNG"
        );

        // The pending upgrade preempts the phase actions, offering one
        // UpgradeDeckCard per NON-upgraded card, indexed by position in the
        // upgradeable subset (the pre-upgraded master idx 1 is not a slot):
        // subset = [master0, master2] → idx 0, 1.
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::UpgradeDeckCard { idx: 0 },
                RunAction::UpgradeDeckCard { idx: 1 },
            ],
        );
        // An out-of-range subset pick is rejected.
        assert_eq!(
            rm.take_action(RunAction::UpgradeDeckCard { idx: 2 }),
            ActionResult::InvalidForPhase
        );
        // Subset idx 1 maps to master-deck idx 2 (the 2nd non-upgraded card).
        assert_eq!(
            rm.take_action(RunAction::UpgradeDeckCard { idx: 1 }),
            ActionResult::Advanced
        );
        assert!(rm.run_state.master_deck[2].upgraded);
        assert_eq!(rm.run_state.pending_deck_upgrades, 0);
        assert!(!rm
            .get_available_actions()
            .iter()
            .any(|a| matches!(a, RunAction::UpgradeDeckCard { .. })));
    }

    #[test]
    fn rest_site_actions_enumerate_both_rest_and_smith() {
        // Bead `sts2-rs-7kl4f`: the base rest-site list is always
        // `[Rest, Smith{enabled:?}]`. With an upgradable card (the starter
        // deck) both slots are actions; a disabled Smith keeps its slot but
        // is not offered (see `rest_site_actions_skip_disabled_smith`).
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.push(crate::cards::Card {
            card_id: crate::cards::CardId::Bash,
            upgraded: false,
            ..crate::cards::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::RestOption { idx: 0 },
                RunAction::RestOption { idx: 1 },
            ],
            "got {actions:?}",
        );
    }

    #[test]
    fn rest_site_actions_skip_disabled_smith() {
        // C# `SmithRestSiteOption.IsEnabled => Deck.UpgradableCardCount != 0`
        // and a disabled button is unclickable (`NRestSiteButton.cs:229`).
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.push(crate::cards::Card {
            card_id: crate::cards::CardId::Bash,
            upgraded: true,
            ..crate::cards::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        assert_eq!(
            rm.get_available_actions(),
            vec![RunAction::RestOption { idx: 0 }]
        );
    }

    #[test]
    fn map_choice_actions_enumerate_row1_children() {
        // Bead `sts2-rs-7kl4f`: at run start (Phase::MapChoice, no
        // current room) the action list mirrors the row-1 node columns
        // of the generated act-1 map. RunOver still yields `[]`.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let actions = rm.get_available_actions();
        assert!(
            !actions.is_empty(),
            "MapChoice at run start must offer at least one Move action"
        );
        for a in &actions {
            assert!(matches!(a, RunAction::Move { .. }), "got {a:?}");
        }
        rm.set_phase(Phase::RunOver);
        assert!(rm.get_available_actions().is_empty());
    }

    #[test]
    fn combat_starts_none() {
        let rm = RunManager::new(0, CharacterId::Ironclad);
        assert!(rm.combat.is_none());
    }

    /// WingedBoots off-path map navigation (W9 Neow relic). While the
    /// relic has ignore-paths uses remaining, the map-choice surface
    /// offers EVERY grid-live next-row node (not just connected
    /// children), and moving to an off-path node spends one use.
    /// Mirrors C# `RunSimulator.MapSelectState` / `DoMapSelect`. This
    /// is the seed-1 lockstep divergence (run-RNG parity harness).
    #[test]
    fn winged_boots_offers_all_next_row_and_spends_a_use_off_path() {
        use crate::map::{ActMap, MapPointType};
        use crate::runstate::{Room, RoomType};

        // Build a controlled map: start (3,0) → only child (3,1); the
        // player sits at (3,1). Row 2 has three Event nodes at cols
        // 1/3/5, but only (3,2) is a connected child of (3,1).
        let build_map = || {
            let mut m = ActMap::new(3);
            let s = m.get_or_create(3, 0);
            let r1 = m.get_or_create(3, 1);
            let off_l = m.get_or_create(1, 2);
            let on = m.get_or_create(3, 2);
            let off_r = m.get_or_create(5, 2);
            let b = m.get_or_create(3, 3);
            for idx in [off_l, on, off_r] {
                m.points[idx as usize].point_type = MapPointType::Ancient; // Event
            }
            m.start = Some(s);
            m.boss = Some(b);
            m.add_child(s, r1);
            m.add_child(r1, on); // (3,1)'s only edge is to (3,2)
            m.add_child(on, b);
            m
        };

        // --- With WingedBoots: all three row-2 cols offered; off-path OK.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.current_act_map = Some(build_map());
        rm.run_state.relics.push(crate::RelicId::WingedBoots);
        rm.run_state.current_room = Some(Room::at(
            crate::map::MapCoord::new(3, 1),
            MapPointType::Monster,
            RoomType::Monster,
        ));
        rm.phase = Phase::MapChoice;

        let cols: Vec<i32> = rm
            .get_available_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Move { col } => Some(col),
                _ => None,
            })
            .collect();
        assert_eq!(
            cols,
            vec![1, 3, 5],
            "boots offers every grid-live row-2 node"
        );

        // Move off-path to col 1 → accepted, one use spent.
        let res = rm.do_map_move(1);
        assert_ne!(res, ActionResult::InvalidForPhase, "off-path move accepted");
        assert_eq!(rm.run_state.winged_boots_off_path_used, 1, "spent one use");
        assert_eq!(
            rm.run_state.current_room.and_then(|r| r.map_coord),
            Some(crate::map::MapCoord::new(1, 2)),
            "landed on the off-path node"
        );

        // --- Without WingedBoots: only the connected child is offered,
        // and an off-path move is rejected.
        let mut rm2 = RunManager::new(0, CharacterId::Ironclad);
        rm2.run_state.current_act_map = Some(build_map());
        rm2.run_state.current_room = Some(Room::at(
            crate::map::MapCoord::new(3, 1),
            MapPointType::Monster,
            RoomType::Monster,
        ));
        rm2.phase = Phase::MapChoice;
        let cols2: Vec<i32> = rm2
            .get_available_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Move { col } => Some(col),
                _ => None,
            })
            .collect();
        assert_eq!(cols2, vec![3], "no boots → only the connected child");
        assert_eq!(
            rm2.do_map_move(1),
            ActionResult::InvalidForPhase,
            "no boots → off-path move rejected"
        );
        assert_eq!(rm2.run_state.winged_boots_off_path_used, 0);
    }

    #[test]
    fn seed_round_trips() {
        let rm = RunManager::with_ascension(12345, CharacterId::Defect, 0);
        assert_eq!(rm.seed, 12345);
        assert_eq!(rm.character_id, CharacterId::Defect);
        assert_eq!(rm.ascension_level, 0);
    }

    // ── RunState.character_id wiring — bead sts2-rs-xbkhd ───────────

    /// `RunManager::with_ascension` threads `character_id` onto
    /// `run_state.character_id` so the run-side sampler walks
    /// can read the class directly. Mirrors the Python pin's
    /// `RunState.__init__(character_id=...)` wiring at
    /// `run_state.py:1383-1387`.
    #[test]
    fn run_state_character_id_set_from_constructor() {
        for c in [
            CharacterId::Ironclad,
            CharacterId::Silent,
            CharacterId::Defect,
            CharacterId::Necrobinder,
            CharacterId::Regent,
        ] {
            let rm = RunManager::new(0, c);
            assert_eq!(
                rm.run_state.character_id, c,
                "{c:?} not threaded to RunState",
            );
            // Also pinned on the RunManager itself for backwards
            // compat with the existing `seed_round_trips` shape.
            assert_eq!(rm.character_id, c, "{c:?} not on RunManager");
        }
    }

    /// `RunState::default()` defaults `character_id` to Ironclad,
    /// matching Python's `RunState.__init__(character_id="Ironclad")`
    /// default. Hand-built `RunState`s used in tests / scripted
    /// fixtures never see an "uninitialized" class.
    #[test]
    fn run_state_character_id_default_is_ironclad() {
        let rs = RunState::new();
        assert_eq!(rs.character_id, CharacterId::Ironclad);
    }

    // ── W5b: SmithCard sub-state — bead sts2-rs-5abnx ───────────────

    #[test]
    fn smith_with_multiple_upgradable_cards_enumerates_smith_card_actions() {
        // Two distinct upgradable cards in the deck → Smith opens a
        // CardSelect pending_choice; get_available_actions(Phase::RestSite)
        // must enumerate one SmithCard{idx} per option, not the base
        // Rest/Smith pair.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(1).expect("nz"),
            card_id: crate::cards::CardId::StrikeIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(2).expect("nz"),
            card_id: crate::cards::CardId::DefendIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let outcome =
            rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        assert_eq!(
            outcome,
            crate::runstate::RestSiteActionOutcome::SmithAwaitingChoice
        );
        assert_eq!(rm.phase(), Phase::RestSite, "phase stays at RestSite");
        let actions = rm.get_available_actions();
        assert_eq!(
            actions,
            vec![
                RunAction::SmithCard { idx: 0 },
                RunAction::SmithCard { idx: 1 },
            ],
            "smith sub-state enumerates one SmithCard per upgradable card",
        );
    }

    #[test]
    fn smith_card_pick_applies_upgrade_and_returns_to_map_choice() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(1).expect("nz"),
            card_id: crate::cards::CardId::StrikeIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(2).expect("nz"),
            card_id: crate::cards::CardId::DefendIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let _ = rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        let res = rm.take_action(RunAction::SmithCard { idx: 1 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice, "smith resolves → MapChoice");
        assert!(
            rm.run_state.pending_choice.is_none(),
            "pending choice cleared",
        );
        let upgraded: Vec<_> = rm
            .run_state
            .master_deck
            .iter()
            .filter(|c| c.upgraded)
            .map(|c| c.card_id)
            .collect();
        assert_eq!(upgraded, vec![crate::cards::CardId::DefendIronclad]);
    }

    /// Regression for `sts2-rs-smith-idx` (whole-run seed RP0): with several
    /// IDENTICAL non-upgraded cards in the deck, a Smith pick at index N must
    /// upgrade the N-th such card IN PLACE, not the first one by id. C#
    /// `FromDeckForUpgrade` lists upgradable cards in deck order and upgrades
    /// `list[N]` in place; the prior body upgraded the first id-match, landing
    /// the `+` at deck index 0 and diverging the deck ORDER from C#.
    #[test]
    fn smith_card_pick_upgrades_the_specific_indexed_instance_not_first_id_match() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        // Four identical Strikes (uids 1..=4) + one Defend.
        for uid in 1u32..=4 {
            rm.run_state.master_deck.push(crate::Card {
                uid: crate::CardUid::new(uid).expect("nz"),
                card_id: crate::cards::CardId::StrikeIronclad,
                ..crate::Card::pod_defaults()
            });
        }
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(5).expect("nz"),
            card_id: crate::cards::CardId::DefendIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let _ = rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        // Pick index 3 — the FOURTH Strike (deck index 3).
        let res = rm.take_action(RunAction::SmithCard { idx: 3 });
        assert_eq!(res, ActionResult::Advanced);
        // Exactly the card at deck index 3 (uid 4) is upgraded; indices 0–2 stay base.
        let upgraded_positions: Vec<usize> = rm
            .run_state
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| c.upgraded)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            upgraded_positions,
            vec![3],
            "the 4th Strike (deck index 3) is upgraded in place, not the first",
        );
    }

    #[test]
    fn smith_card_out_of_range_is_invalid_and_does_not_advance() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(1).expect("nz"),
            card_id: crate::cards::CardId::StrikeIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(2).expect("nz"),
            card_id: crate::cards::CardId::DefendIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let _ = rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        let res = rm.take_action(RunAction::SmithCard { idx: 99 });
        assert_eq!(res, ActionResult::InvalidForPhase);
        assert_eq!(
            rm.phase(),
            Phase::RestSite,
            "phase unchanged on invalid idx"
        );
        assert!(
            rm.run_state.pending_choice.is_some(),
            "pending choice preserved on invalid idx",
        );
        assert!(rm.run_state.master_deck.iter().all(|c| !c.upgraded));
    }

    /// SeaGlass's optional grid (`FromSimpleGridForRewards` with
    /// `CardSelectorPrefs(prompt, 0, list.Count)`, `SeaGlass.cs:89`): any
    /// 0..=15 of the cards may be taken. `GrantDeckCard { idx: options.len() }`
    /// confirms; a mandatory grid (Gorge) offers no such action.
    #[test]
    fn optional_card_grant_accepts_zero_some_or_all_picks() {
        let ids = [
            crate::cards::CardId::StrikeIronclad,
            crate::cards::CardId::DefendIronclad,
            crate::cards::CardId::Bash,
        ];
        let fresh = |min_pick: usize| {
            let mut rm = RunManager::new(0, CharacterId::Ironclad);
            rm.run_state.master_deck.clear();
            let options: Vec<crate::Card> = (0..15u32)
                .map(|i| crate::Card {
                    uid: crate::CardUid::new(200 + i).expect("nz"),
                    card_id: ids[i as usize % 3],
                    ..crate::Card::pod_defaults()
                })
                .collect();
            rm.run_state
                .pending_card_grants
                .push(crate::runstate::PendingCardGrant {
                    options,
                    pick: 15,
                    min_pick,
                 picked: Vec::new(), });
            rm
        };

        let mut mandatory = fresh(15);
        assert_eq!(mandatory.get_available_actions().len(), 15);
        assert_eq!(
            mandatory.take_action(RunAction::GrantDeckCard { idx: 15 }),
            ActionResult::InvalidForPhase
        );

        // 0 picks: confirm at once.
        let mut rm = fresh(0);
        assert_eq!(rm.get_available_actions().len(), 16);
        assert_eq!(
            rm.take_action(RunAction::GrantDeckCard { idx: 15 }),
            ActionResult::Advanced
        );
        assert!(rm.run_state.master_deck.is_empty());
        assert!(rm.run_state.pending_card_grants.is_empty());

        // 2 picks (original cards 4 then 0), then confirm.
        let mut rm = fresh(0);
        for idx in [4, 0] {
            assert_eq!(
                rm.take_action(RunAction::GrantDeckCard { idx }),
                ActionResult::Advanced
            );
        }
        assert_eq!(rm.get_available_actions().len(), 14, "13 cards + confirm");
        assert_eq!(
            rm.take_action(RunAction::GrantDeckCard { idx: 13 }),
            ActionResult::Advanced
        );
        let deck: Vec<_> = rm.run_state.master_deck.iter().map(|c| c.card_id).collect();
        assert_eq!(deck, vec![ids[1], ids[0]]);
        assert!(rm.run_state.pending_card_grants.is_empty());

        // 15 picks: the grid closes by itself after the last one.
        let mut rm = fresh(0);
        for _ in 0..15 {
            assert_eq!(
                rm.take_action(RunAction::GrantDeckCard { idx: 0 }),
                ActionResult::Advanced
            );
        }
        assert_eq!(rm.run_state.master_deck.len(), 15);
        assert!(rm.run_state.pending_card_grants.is_empty());
    }

    /// `sts2-rs-gorge-select`: a pending multi-pick card grant
    /// (RoomFullOfCheese Gorge) preempts the phase with one `GrantDeckCard`
    /// per option; resolving `pick` of them appends exactly those cards to the
    /// deck (in pick order) and discards the unpicked remainder. The backend
    /// drives an N-index `select_cards` as N sequential picks with the same
    /// `i - n` shift the transform fan-out uses (so picking original indices
    /// 0 then 2 = `GrantDeckCard{0}` then `GrantDeckCard{1}`).
    #[test]
    fn card_grant_pick_two_of_three_adds_picks_to_deck_in_order_and_consumes_grant() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        let mk = |uid: u32, id: crate::cards::CardId| crate::Card {
            uid: crate::CardUid::new(uid).expect("nz"),
            card_id: id,
            ..crate::Card::pod_defaults()
        };
        rm.run_state
            .pending_card_grants
            .push(crate::runstate::PendingCardGrant {
                options: vec![
                    mk(101, crate::cards::CardId::StrikeIronclad),
                    mk(102, crate::cards::CardId::DefendIronclad),
                    mk(103, crate::cards::CardId::Bash),
                ],
                pick: 2,
                min_pick: 2,
             picked: Vec::new(), });
        // Preempts the phase: one GrantDeckCard per current option.
        assert_eq!(
            rm.get_available_actions(),
            vec![
                RunAction::GrantDeckCard { idx: 0 },
                RunAction::GrantDeckCard { idx: 1 },
                RunAction::GrantDeckCard { idx: 2 },
            ],
        );
        // Pick original indices 0 and 2 (ascending → 0, then 2-1=1).
        assert_eq!(
            rm.take_action(RunAction::GrantDeckCard { idx: 0 }),
            ActionResult::Advanced,
        );
        assert_eq!(
            rm.run_state.pending_card_grants.len(),
            1,
            "grant stays open after the 1st of 2 picks",
        );
        assert_eq!(
            rm.take_action(RunAction::GrantDeckCard { idx: 1 }),
            ActionResult::Advanced,
        );
        assert!(
            rm.run_state.pending_card_grants.is_empty(),
            "grant consumed after `pick` picks",
        );
        // Deck got exactly the two picked cards, in pick order; Defend (the
        // un-picked original index 1) was discarded.
        let deck: Vec<_> = rm.run_state.master_deck.iter().map(|c| c.card_id).collect();
        assert_eq!(
            deck,
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::Bash
            ],
        );
    }

    #[test]
    fn smith_card_without_pending_choice_is_invalid() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::RestSite);
        let res = rm.take_action(RunAction::SmithCard { idx: 0 });
        assert_eq!(res, ActionResult::InvalidForPhase);
    }

    #[test]
    fn smith_single_upgradable_card_still_auto_resolves_no_sub_state() {
        // Only one upgradable card → auto-upgrades inside
        // do_rest_site_action, returns SmithUpgraded (terminal). The
        // SmithCard surface should never appear in this path.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.master_deck.clear();
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(1).expect("nz"),
            card_id: crate::cards::CardId::StrikeIronclad,
            ..crate::Card::pod_defaults()
        });
        rm.set_phase(Phase::RestSite);
        let outcome =
            rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        assert!(matches!(
            outcome,
            crate::runstate::RestSiteActionOutcome::SmithUpgraded { .. }
        ));
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(rm.run_state.pending_choice.is_none());
        assert!(rm.run_state.master_deck[0].upgraded);
    }

    // ── W3: Shop dispatch — bead sts2-rs-if6ry ──────────────────────

    /// Hand-build a minimal `ShopInventory` for engine-side tests
    /// (independent of the content-side payload roller, which is
    /// deferred). Has one affordable character card, one unaffordable
    /// rare card, one sold-out relic slot, one affordable potion, and
    /// a fresh removal slot. Card / relic_id / potion_kind payloads
    /// are concrete so `buy_*` doesn't return `SlotEmpty`.
    fn make_test_shop_inventory() -> crate::shop::ShopInventory {
        use crate::card_rewards::RewardRarity;
        use crate::shop::{ShopCardEntry, ShopPotionEntry, ShopRelicEntry, ShopRelicRarity};
        crate::shop::ShopInventory {
            cards: vec![
                ShopCardEntry {
                    rarity: RewardRarity::Common,
                    card_type: crate::cards::CardType::Attack,
                    card: Some(crate::Card {
                        uid: crate::CardUid::new(101).expect("nz"),
                        card_id: crate::cards::CardId::StrikeIronclad,
                        ..crate::Card::pod_defaults()
                    }),
                    is_colorless: false,
                    on_sale: false,
                    price: 50, // affordable on starter 99 gold
                },
                ShopCardEntry {
                    rarity: RewardRarity::Rare,
                    card_type: crate::cards::CardType::Attack,
                    card: Some(crate::Card {
                        uid: crate::CardUid::new(102).expect("nz"),
                        card_id: crate::cards::CardId::DefendIronclad,
                        ..crate::Card::pod_defaults()
                    }),
                    is_colorless: false,
                    on_sale: false,
                    price: 999, // unaffordable
                },
            ],
            colorless_cards: vec![],
            relics: vec![ShopRelicEntry {
                relic_rarity: ShopRelicRarity::Shop,
                relic_id: Some(crate::RelicId::Anchor),
                // Sold-out sentinel — must be filtered from enumeration.
                price: crate::shop::SHOP_ENTRY_SOLD_OUT_PRICE,
            }],
            potions: vec![ShopPotionEntry {
                potion_rarity: crate::shop::ShopPotionRarity::Common,
                potion_kind: Some(crate::potions::PotionKind::BlockPotion),
                price: 40,
            }],
            removal_cost: 75,
            removal_used: false,
            fake_merchant: false,
        }
    }

    fn make_rm_in_shop_phase_with_inventory(inv: crate::shop::ShopInventory) -> RunManager {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        // RunManager::new leaves master_deck empty (the starter loader
        // lives in sts2-content). Seed a small deck so the
        // ShopRemoveCard surface has something to enumerate (v0.107.1:
        // every non-Eternal card is offered, basics included).
        for uid in 200..208u32 {
            rm.run_state.master_deck.push(crate::Card {
                uid: crate::CardUid::new(uid).expect("nz"),
                card_id: crate::cards::CardId::Anger,
                ..crate::Card::pod_defaults()
            });
        }
        rm.set_phase(Phase::Shop);
        rm.shop_inventory = Some(inv);
        rm
    }

    #[test]
    fn shop_with_no_inventory_falls_back_to_leave_shop() {
        // Skip-only behavior preserved when the callback isn't wired.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::Shop);
        assert!(rm.shop_inventory().is_none());
        assert_eq!(rm.get_available_actions(), vec![RunAction::LeaveShop]);
    }

    #[test]
    fn shop_enumerates_only_affordable_in_stock_items_plus_leave() {
        let rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let actions = rm.get_available_actions();
        // Affordable card 0 ✓, card 1 (999 gold) ✗, relic (sold-out) ✗,
        // potion 0 (40 gold) ✓, removal slot for each master_deck idx
        // (starter Ironclad deck has 10 cards), then LeaveShop.
        let deck_len = rm.run_state.master_deck.len();
        let mut expected: Vec<RunAction> = vec![
            RunAction::ShopBuyCard { idx: 0 },
            RunAction::ShopBuyPotion { idx: 0 },
        ];
        for deck_idx in 0..deck_len {
            expected.push(RunAction::ShopRemoveCard { deck_idx });
        }
        expected.push(RunAction::LeaveShop);
        assert_eq!(actions, expected);
    }

    #[test]
    fn shop_potion_row_not_surfaced_when_belt_full() {
        // GH #270: `buy_potion` refuses on a full belt with zero state
        // change and `do_shop_buy_potion` maps that refusal to
        // `Advanced` — a surfaced action that no-ops livelocks
        // deterministic greedy policies. The surface must drop the
        // potion row when the purchase is guaranteed to refuse.
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.max_potion_slots = 2;
        rm.run_state.potions = vec![crate::potions::PotionKind::BlockPotion; 2];
        let actions = rm.get_available_actions();
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, RunAction::ShopBuyPotion { .. })),
            "full belt must not surface ShopBuyPotion: {actions:?}",
        );
        // Other rows are unaffected.
        assert!(actions.contains(&RunAction::ShopBuyCard { idx: 0 }));
        assert!(actions.contains(&RunAction::LeaveShop));
    }

    #[test]
    fn shop_potion_row_not_surfaced_under_procure_veto() {
        // GH #270: with Sozu held, `procure_potion` is vetoed via the
        // `should_procure_potion` channel, so every ShopBuyPotion is a
        // guaranteed no-op — PPO argmax repeated the identical buy until
        // the stall watchdog killed the run (8/999 corpus livelocks).
        // The real Sozu listener lives in sts2-content; register a
        // stand-in with the same shape (relic-keyed, self-guarded).
        fn veto(
            rs: &mut crate::runstate::RunState,
            cancel: &mut bool,
        ) -> crate::card_effects::EffectResult {
            if !rs.relics.contains(&crate::RelicId::Sozu) {
                return crate::card_effects::EffectResult::NotImplemented;
            }
            *cancel = true;
            crate::card_effects::EffectResult::Resolved
        }
        crate::run_effects::register_should_procure_potion(
            crate::RelicId::Sozu,
            veto as crate::run_effects::ShouldProcurePotionRunFn,
        );
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.relics.push(crate::RelicId::Sozu);
        let actions = rm.get_available_actions();
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, RunAction::ShopBuyPotion { .. })),
            "Sozu veto must not surface ShopBuyPotion: {actions:?}",
        );
        assert!(actions.contains(&RunAction::ShopBuyCard { idx: 0 }));
        assert!(actions.contains(&RunAction::LeaveShop));
        // Without the relic the same registered listener self-guards
        // and the row surfaces normally.
        let rm2 = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        assert!(rm2
            .get_available_actions()
            .contains(&RunAction::ShopBuyPotion { idx: 0 }));
    }

    #[test]
    fn shop_remove_card_action_offers_basics_in_offer_order() {
        // v0.107.1: shop removal is `FromDeckForRemoval` with no extra
        // filter — basic Strike / Defend ARE offered (the old
        // `sts2-rs-hrz2m` basic-card filter was a Python-pin rule; the
        // real DLL offers the whole deck, census seeds 1042/1045/1047/
        // 1055). Enumeration follows `removal_offer_order` (curse-front,
        // Eternal-excluded), which is plain deck order for this deck.
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.master_deck.clear();
        let layout = [
            crate::cards::CardId::StrikeIronclad,
            crate::cards::CardId::Anger,
            crate::cards::CardId::DefendIronclad,
            crate::cards::CardId::Anger,
            crate::cards::CardId::StrikeIronclad,
        ];
        for (i, cid) in layout.iter().enumerate() {
            rm.run_state.master_deck.push(crate::Card {
                uid: crate::CardUid::new((300 + i) as u32).expect("nz"),
                card_id: *cid,
                ..crate::Card::pod_defaults()
            });
        }
        let removal_actions: Vec<usize> = rm
            .get_available_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::ShopRemoveCard { deck_idx } => Some(deck_idx),
                _ => None,
            })
            .collect();
        assert_eq!(removal_actions, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn shop_purchase_card_removal_allows_basic_strike() {
        // v0.107.1: `OneOffSynchronizer.DoMerchantCardRemoval` applies no
        // basic-card filter — deleting a starter Strike at the shop is the
        // standard deck-thinning line and must succeed at the primitive too.
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.master_deck.clear();
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(400).expect("nz"),
            card_id: crate::cards::CardId::StrikeIronclad,
            ..crate::Card::pod_defaults()
        });
        let gold_before = rm.run_state.gold;
        let res = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert!(
            rm.run_state.master_deck.is_empty(),
            "the basic Strike is removed from the master deck"
        );
        assert!(rm.run_state.gold < gold_before, "removal cost debited");
        let inv = rm.shop_inventory().expect("inv present");
        assert!(inv.removal_used, "slot consumed");
    }

    #[test]
    fn shop_buy_card_debits_gold_and_marks_slot_sold_out() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let gold_before = rm.run_state.gold;
        let deck_len_before = rm.run_state.master_deck.len();
        let res = rm.take_action(RunAction::ShopBuyCard { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before - 50);
        assert_eq!(rm.run_state.master_deck.len(), deck_len_before + 1);
        // Slot 0 marked sold-out → no longer enumerated.
        let actions = rm.get_available_actions();
        assert!(!actions
            .iter()
            .any(|a| matches!(a, RunAction::ShopBuyCard { idx: 0 })));
    }

    /// With `TheCourier` owned, a card buy (1) charges the ×0.8-discounted
    /// price and (2) fires the restock callback for the bought slot instead
    /// of leaving it sold-out — mirroring C# `MerchantEntry.Cost` +
    /// `ShouldRefillMerchantEntry` → `RestockAfterPurchase`. The content-layer
    /// restock RNG re-roll is exercised by the `spec_index` tests; here a stub
    /// restock proves the engine plumbing (gating on ownership + callback
    /// dispatch + slot overwrite).
    #[test]
    fn shop_buy_card_with_courier_discounts_and_restocks_slot() {
        fn stub_restock(
            _rs: &mut RunState,
            inv: &mut crate::shop::ShopInventory,
            slot: crate::shop::ShopSlot,
        ) {
            // Marker: a re-stocked (available) price proves the callback ran
            // and overwrote the sold-out sentinel `buy_card` had just set.
            if let crate::shop::ShopSlot::Card(i) = slot {
                inv.cards[i].price = 42;
            }
        }
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.callbacks.restock_shop_entry = Some(stub_restock);
        rm.run_state.relics.push(crate::RelicId::TheCourier);
        let gold_before = rm.run_state.gold;

        let res = rm.take_action(RunAction::ShopBuyCard { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        // Courier 20% off the 50g base: `(int)(50 * 0.8m)` = 40.
        assert_eq!(
            rm.run_state.gold,
            gold_before - 40,
            "Courier discount applied at buy time",
        );
        let inv = rm.shop_inventory.as_ref().expect("shop inventory present");
        assert_eq!(
            inv.cards[0].price, 42,
            "restock callback re-stocked the slot"
        );
        assert!(
            crate::shop::is_shop_entry_available(inv.cards[0].price),
            "restocked slot is available, not the sold-out sentinel",
        );
    }

    #[test]
    fn shop_buy_card_unaffordable_returns_invalid_and_does_not_debit() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.gold = 30; // can't afford the 50-gold card
        let gold_before = rm.run_state.gold;
        let res = rm.take_action(RunAction::ShopBuyCard { idx: 0 });
        assert_eq!(
            res,
            ActionResult::ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome::CannotAfford),
        );
        assert_eq!(rm.run_state.gold, gold_before);
    }

    #[test]
    fn shop_buy_potion_adds_to_belt_and_debits_gold() {
        // `buy_potion` routes through `procure_potion` (queue on
        // `pending_rewards`), and `do_shop_buy_potion` then drains that
        // queue so the potion lands in the held belt immediately — a
        // shop never reaches a reward screen that would otherwise drain
        // it, so without the drain the purchase would be invisible.
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let gold_before = rm.run_state.gold;
        let pending_before = rm.run_state.pending_rewards.len();
        let res = rm.take_action(RunAction::ShopBuyPotion { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before - 40);
        // Drained into the belt — pending queue back to its baseline.
        assert_eq!(rm.run_state.pending_rewards.len(), pending_before);
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::BlockPotion],
        );
    }

    #[test]
    fn shop_buy_relic_drains_queued_upon_pickup_potions() {
        // A relic whose upon-pickup reward is potions (Cauldron) queues them on
        // `pending_rewards`; the purchase must land them on the belt while still
        // in the shop (act23 probe Silent:1004 shop/state/potions). The queued
        // potion stands in for Cauldron's content-side listener.
        use crate::runstate::{PotionReward, Reward};
        let mut inv = make_test_shop_inventory();
        inv.relics[0].price = 50;
        let mut rm = make_rm_in_shop_phase_with_inventory(inv);
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::with_kind(
                crate::potions::PotionKind::EnergyPotion,
            )));
        let res = rm.take_action(RunAction::ShopBuyRelic { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::EnergyPotion]
        );
        assert_eq!(rm.phase(), Phase::Shop);
    }

    #[test]
    fn shop_buy_relic_rolls_upon_pickup_rewards_before_courier_restock() {
        use crate::runstate::{PotionReward, Reward};
        fn stub_restock(
            rs: &mut RunState,
            inv: &mut crate::shop::ShopInventory,
            slot: crate::shop::ShopSlot,
        ) {
            // Record how many potions were already on the belt at restock time.
            if let crate::shop::ShopSlot::Relic(i) = slot {
                inv.relics[i].price = 100 + i32::try_from(rs.potions.len()).expect("small");
            }
        }
        let mut inv = make_test_shop_inventory();
        inv.relics[0].price = 50;
        let mut rm = make_rm_in_shop_phase_with_inventory(inv)
            .with_content_callbacks(drain_test_callbacks());
        rm.callbacks.restock_shop_entry = Some(stub_restock);
        rm.run_state.relics.push(crate::RelicId::TheCourier);
        for _ in 0..2 {
            rm.run_state
                .pending_rewards
                .push(Reward::Potion(PotionReward::empty()));
        }
        let res = rm.take_action(RunAction::ShopBuyRelic { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        let inv = rm.shop_inventory.as_ref().expect("shop inventory present");
        assert_eq!(
            inv.relics[0].price, 102,
            "both upon-pickup potions were rolled before the Courier restock"
        );
    }

    #[test]
    fn shop_buy_relic_surfaces_upon_pickup_card_reward_then_returns_to_shop() {
        // Orrery-style pickup: the relic's card offering is picked right there
        // and the player is back in the shop afterwards (act23 probe
        // Ironclad:1001 card_reward/state/phase cs=card_reward rs=shop).
        use crate::runstate::{CardReward, Reward};
        let mut inv = make_test_shop_inventory();
        inv.relics[0].price = 50;
        let mut rm = make_rm_in_shop_phase_with_inventory(inv)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state
            .pending_rewards
            .push(Reward::Card(CardReward::empty()));
        let res = rm.take_action(RunAction::ShopBuyRelic { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(rm.card_reward_options().len(), 3);
        let res = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::Shop);
        assert!(rm.shop_inventory().is_some());
    }

    /// `MerchantEntry.Cost` folds `Hook.ModifyMerchantPrice` over the rolled
    /// price and `EnoughGold => Cost <= Gold` (MerchantEntry.cs:19-32, both
    /// builds). With a MembershipCard (x0.5) at 45 gold the 80-gold card
    /// (40), the 40-gold potion (20) and the 75-gold removal (37) are all
    /// affordable and must be offered; the removal charges 37.
    #[test]
    fn shop_actions_use_the_discounted_price() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut inv = make_test_shop_inventory();
            inv.cards[0].price = 80;
            let mut rm = make_rm_in_shop_phase_with_inventory(inv);
            rm.run_state.game_version = version;
            rm.run_state.relics.push(crate::RelicId::MembershipCard);
            rm.run_state.gold = 45;
            let actions = rm.get_available_actions();
            assert!(
                actions.contains(&RunAction::ShopBuyCard { idx: 0 }),
                "{version:?}: 80g card costs 40"
            );
            assert!(
                !actions.contains(&RunAction::ShopBuyCard { idx: 1 }),
                "{version:?}: 999g card costs 499"
            );
            assert!(
                actions.contains(&RunAction::ShopBuyPotion { idx: 0 }),
                "{version:?}"
            );
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, RunAction::ShopRemoveCard { .. })),
                "{version:?}: 75g removal costs 37"
            );
            let res = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 0 });
            assert_eq!(res, ActionResult::Advanced);
            assert_eq!(rm.run_state.gold, 45 - 37, "{version:?}");
        }
    }

    fn upgrade_power_if_frozen_egg(
        rs: &mut crate::RunState,
        card: &mut crate::Card,
        _is_colorless: bool,
    ) -> crate::card_effects::EffectResult {
        if rs.relics.contains(&crate::RelicId::FrozenEgg)
            && card.card_type == crate::cards::CardType::Power
        {
            card.upgraded = true;
            return crate::card_effects::EffectResult::Resolved;
        }
        crate::card_effects::EffectResult::NotImplemented
    }

    /// Buying a relic completes a purchase, which re-runs
    /// `ModifyMerchantCardCreationResults` over every stocked card
    /// (MerchantInventory.cs:88,150; MerchantCardEntry.cs:96-110): an egg
    /// bought in the shop upgrades the cards still on offer.
    #[test]
    fn buying_an_egg_reapplies_the_merchant_card_hook() {
        crate::run_effects::register_modify_merchant_card_creation_results(
            crate::RelicId::FrozenEgg,
            upgrade_power_if_frozen_egg
                as crate::run_effects::ModifyMerchantCardCreationResultsRunFn,
        );
        let mut inv = make_test_shop_inventory();
        inv.cards[0].card.as_mut().expect("card").card_type = crate::cards::CardType::Power;
        inv.relics[0].relic_id = Some(crate::RelicId::FrozenEgg);
        inv.relics[0].price = 10;
        let mut rm = make_rm_in_shop_phase_with_inventory(inv);
        let res = rm.take_action(RunAction::ShopBuyRelic { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        let inv = rm.shop_inventory().expect("inv");
        assert!(inv.cards[0].card.as_ref().expect("card").upgraded);
        assert!(!inv.cards[1].card.as_ref().expect("card").upgraded);
    }

    fn upgrade_all_if_molten_egg(
        rs: &mut crate::RunState,
        cards: &mut Vec<crate::Card>,
    ) -> crate::card_effects::EffectResult {
        if !rs.relics.contains(&crate::RelicId::MoltenEgg) {
            return crate::card_effects::EffectResult::NotImplemented;
        }
        for c in cards.iter_mut() {
            c.upgraded = true;
        }
        crate::card_effects::EffectResult::Resolved
    }

    /// CardReward.cs:119,169-182: an egg obtained while a card reward is
    /// shown (the Elite relic, auto-collected after the slate is rolled)
    /// runs its late hook over the shown options.
    #[test]
    fn egg_obtained_after_the_card_roll_upgrades_the_shown_options() {
        crate::run_effects::register_modify_card_reward_options_late(
            crate::RelicId::MoltenEgg,
            upgrade_all_if_molten_egg as crate::run_effects::ModifyCardRewardOptionsLateRunFn,
        );
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.card_reward_options = vec![
            crate::cards::CardId::Anger,
            crate::cards::CardId::Anger,
            crate::cards::CardId::Anger,
        ];
        let before = rm.run_state.relics.len();
        rm.run_state.relics.push(crate::RelicId::Anchor);
        rm.apply_obtained_eggs_to_open_card_reward(before, &[]);
        assert!(rm.card_reward_upgraded.iter().all(|u| !u));
        rm.run_state.relics.push(crate::RelicId::MoltenEgg);
        rm.apply_obtained_eggs_to_open_card_reward(before, &[]);
        assert_eq!(rm.card_reward_upgraded, vec![true; 3]);
    }

    /// A card reward open with `relic` queued beside it.
    fn card_reward_with_queued_relic(relic: crate::RelicId) -> RunManager {
        crate::run_effects::register_modify_card_reward_options_late(
            crate::RelicId::MoltenEgg,
            upgrade_all_if_molten_egg as crate::run_effects::ModifyCardRewardOptionsLateRunFn,
        );
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.set_phase(Phase::CardReward);
        rm.card_reward_options = vec![crate::cards::CardId::Anger; 3];
        rm.card_reward_upgraded = vec![false; 3];
        rm.run_state.offer_relic_rewards(relic, 1);
        rm
    }

    /// GH #1094: an egg queued beside an open card reward is offered first,
    /// as its own relic decision (no new action on the card screen), and
    /// taking it upgrades the shown options before the card pick.
    #[test]
    fn a_queued_egg_is_offered_before_the_card_reward_and_upgrades_it() {
        let mut rm = card_reward_with_queued_relic(crate::RelicId::MoltenEgg);
        assert_eq!(
            rm.get_available_actions(),
            vec![RunAction::PickRelicReward, RunAction::SkipRelic]
        );
        assert_eq!(
            rm.take_action(RunAction::PickRelicReward),
            ActionResult::Advanced
        );
        assert!(rm.run_state.relics.contains(&crate::RelicId::MoltenEgg));
        assert_eq!(rm.phase, Phase::CardReward, "the card reward is still open");
        assert_eq!(rm.card_reward_upgraded, vec![true; 3]);
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(0) }));
        assert!(!actions.contains(&RunAction::PickRelicReward));
    }

    /// Skipping the egg leaves the card reward as it was.
    #[test]
    fn skipping_the_queued_egg_leaves_the_card_reward_unupgraded() {
        let mut rm = card_reward_with_queued_relic(crate::RelicId::MoltenEgg);
        assert_eq!(rm.take_action(RunAction::SkipRelic), ActionResult::Advanced);
        assert!(!rm.run_state.relics.contains(&crate::RelicId::MoltenEgg));
        assert_eq!(rm.card_reward_upgraded, vec![false; 3]);
        assert!(rm
            .get_available_actions()
            .contains(&RunAction::PickCardReward { idx: Some(0) }));
    }

    /// Any other relic keeps the old order: card reward first, then the
    /// relic decision.
    #[test]
    fn a_queued_non_egg_relic_still_comes_after_the_card_reward() {
        let mut rm = card_reward_with_queued_relic(crate::RelicId::Anchor);
        let actions = rm.get_available_actions();
        assert!(actions.contains(&RunAction::PickCardReward { idx: Some(0) }));
        assert!(!actions.contains(&RunAction::PickRelicReward));
        let _ = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(
            rm.get_available_actions(),
            vec![RunAction::PickRelicReward, RunAction::SkipRelic]
        );
    }

    /// A custom choose-a-card screen (HeftyTablet, Brain Leech) is not a C#
    /// `CardReward` and does not listen for `RelicObtained`: no reordering.
    #[test]
    fn a_choose_screen_does_not_put_the_egg_first() {
        let mut rm = card_reward_with_queued_relic(crate::RelicId::MoltenEgg);
        rm.card_offer_choose_screen = true;
        assert!(rm
            .get_available_actions()
            .contains(&RunAction::PickCardReward { idx: Some(0) }));
    }

    fn lords_parasol_shop_inventory() -> crate::shop::ShopInventory {
        let mut inv = make_test_shop_inventory();
        // A stocked, unaffordable relic: Parasol ignores cost.
        inv.relics[0].price = 300;
        inv.relics[0].relic_id = Some(crate::RelicId::BagOfPreparation);
        inv
    }

    /// C# `LordsParasol.PurchaseEverything` (decomp v0.111.0
    /// `LordsParasol.cs:56-111`): every stocked card, relic and potion is
    /// bought with `ignoreCost: true`, then a forced, free card removal
    /// opens (`cancelable: false`).
    #[test]
    fn lords_parasol_buys_everything_free_then_forces_a_removal() {
        let mut rm = make_rm_in_shop_phase_with_inventory(lords_parasol_shop_inventory());
        rm.run_state.relics.push(crate::RelicId::LordsParasol);
        let gold_before = rm.run_state.gold;
        let deck_before = rm.run_state.master_deck.len();

        rm.lords_parasol_purchase_everything();

        assert_eq!(rm.run_state.gold, gold_before, "ignoreCost: no gold spent");
        assert_eq!(
            rm.run_state.master_deck.len(),
            deck_before + 2,
            "both character cards bought, the 999-gold one included"
        );
        assert!(rm
            .run_state
            .relics
            .contains(&crate::RelicId::BagOfPreparation));
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::BlockPotion]
        );
        let inv = rm.shop_inventory().expect("inv");
        assert!(inv
            .cards
            .iter()
            .all(|c| c.price == crate::shop::SHOP_ENTRY_SOLD_OUT_PRICE));
        assert_eq!(inv.relics[0].price, crate::shop::SHOP_ENTRY_SOLD_OUT_PRICE);
        assert_eq!(inv.potions[0].price, crate::shop::SHOP_ENTRY_SOLD_OUT_PRICE);

        // The forced removal: only RemoveDeckCard picks, no LeaveShop.
        assert_eq!(rm.phase(), Phase::Shop);
        let actions = rm.get_available_actions();
        assert!(!actions.is_empty());
        assert!(actions
            .iter()
            .all(|a| matches!(a, RunAction::RemoveDeckCard { .. })));
        assert!(inv.removal_used, "the shop's removal slot is spent");
        assert_eq!(rm.run_state.card_shop_removals_used, 1);

        let res = rm.take_action(RunAction::RemoveDeckCard { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.run_state.master_deck.len(), deck_before + 1);
        assert_eq!(rm.run_state.gold, gold_before, "the removal is free");
        assert_eq!(rm.phase(), Phase::Shop);
        assert_eq!(rm.get_available_actions(), vec![RunAction::LeaveShop]);
    }

    /// A pick-style `AfterObtained` (Dolly's Mirror, `DollysMirror.cs:16-24`)
    /// suspends `PurchaseEverything` like any other await: the potion row and
    /// the forced removal wait for the player's card.
    #[test]
    fn lords_parasol_waits_for_a_card_grant_opened_by_a_bought_relic() {
        let mut rm = make_rm_in_shop_phase_with_inventory(lords_parasol_shop_inventory());
        rm.run_state.relics.push(crate::RelicId::LordsParasol);
        let option = rm.run_state.master_deck[0];
        rm.run_state
            .pending_card_grants
            .push(crate::runstate::PendingCardGrant {
                options: vec![option, option],
                pick: 1,
                min_pick: 1,
             picked: Vec::new(), });

        rm.lords_parasol_purchase_everything();

        assert!(
            rm.run_state.potions.is_empty(),
            "the potion row waits for the pick"
        );
        assert_eq!(rm.run_state.card_shop_removals_used, 0);
        assert_eq!(
            rm.take_action(RunAction::GrantDeckCard { idx: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::BlockPotion]
        );
        assert_eq!(rm.run_state.card_shop_removals_used, 1);
    }

    #[test]
    fn lords_parasol_is_inert_without_the_relic() {
        let mut rm = make_rm_in_shop_phase_with_inventory(lords_parasol_shop_inventory());
        let deck_before = rm.run_state.master_deck.len();
        rm.lords_parasol_purchase_everything();
        assert_eq!(rm.run_state.master_deck.len(), deck_before);
        assert_eq!(rm.run_state.pending_deck_removals, 0);
        assert!(!rm.shop_inventory().expect("inv").removal_used);
    }

    /// `MerchantPotionEntry.OnTryPurchase` procures before paying; a full
    /// belt fails the buy and leaves the slot stocked (decomp
    /// `MerchantPotionEntry.cs:79-84`), Parasol or not.
    #[test]
    fn lords_parasol_leaves_potion_stocked_on_a_full_belt() {
        let mut rm = make_rm_in_shop_phase_with_inventory(lords_parasol_shop_inventory());
        rm.run_state.relics.push(crate::RelicId::LordsParasol);
        let cap = rm.run_state.potion_belt_cap();
        rm.run_state.potions = vec![crate::potions::PotionKind::FirePotion; cap];

        rm.lords_parasol_purchase_everything();

        assert_eq!(rm.run_state.potions.len(), cap);
        assert_eq!(rm.shop_inventory().expect("inv").potions[0].price, 40);
    }

    fn stub_after_obtained_opens_removal(rs: &mut RunState) -> crate::EffectResult {
        if rs.last_obtained_relic != Some(crate::RelicId::Kifuda) {
            return crate::EffectResult::NotImplemented;
        }
        rs.pending_deck_removals += 1;
        crate::EffectResult::Resolved
    }

    /// C# awaits a bought relic's interactive `AfterObtained` before buying
    /// the next item (`LordsParasol.cs:81-103`): the potion row and the
    /// forced removal wait until the relic's pick resolves. Ironclad:1008
    /// v0.111.0 (Kifuda's enchant select) diverged on the potions here.
    #[test]
    #[serial_test::serial(global_registry)]
    fn lords_parasol_waits_for_a_bought_relics_pick_before_continuing() {
        crate::run_effects::register_after_obtained(
            crate::RelicId::Kifuda,
            stub_after_obtained_opens_removal as crate::run_effects::AfterObtainedRunFn,
        );
        let mut inv = lords_parasol_shop_inventory();
        inv.relics[0].relic_id = Some(crate::RelicId::Kifuda);
        let mut rm = make_rm_in_shop_phase_with_inventory(inv);
        rm.run_state.relics.push(crate::RelicId::LordsParasol);
        let deck_before = rm.run_state.master_deck.len();

        rm.lords_parasol_purchase_everything();

        assert!(rm.run_state.potions.is_empty(), "potions wait for the pick");
        assert_eq!(rm.run_state.pending_deck_removals, 1);
        assert!(!rm.shop_inventory().expect("inv").removal_used);

        // Resolving the relic's pick resumes the walk: the potion lands and
        // Parasol's own forced removal opens.
        let res = rm.take_action(RunAction::RemoveDeckCard { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::BlockPotion]
        );
        assert_eq!(rm.run_state.pending_deck_removals, 1);
        assert!(rm.shop_inventory().expect("inv").removal_used);
        let res = rm.take_action(RunAction::RemoveDeckCard { idx: 0 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.master_deck.len(),
            deck_before,
            "2 bought, 2 removed"
        );
        assert_eq!(rm.get_available_actions(), vec![RunAction::LeaveShop]);
    }

    /// No removable card: the C# select returns null, so nothing is bumped
    /// and the shop's paid removal stays available.
    #[test]
    fn lords_parasol_skips_removal_when_nothing_is_removable() {
        let mut inv = lords_parasol_shop_inventory();
        inv.cards.clear();
        let mut rm = make_rm_in_shop_phase_with_inventory(inv);
        rm.run_state.master_deck.clear();
        rm.run_state.relics.push(crate::RelicId::LordsParasol);

        rm.lords_parasol_purchase_everything();

        assert_eq!(rm.run_state.pending_deck_removals, 0);
        assert_eq!(rm.run_state.card_shop_removals_used, 0);
        assert!(!rm.shop_inventory().expect("inv").removal_used);
    }

    #[test]
    fn shop_remove_card_pops_master_deck_entry_and_consumes_slot() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let gold_before = rm.run_state.gold;
        let deck_before = rm.run_state.master_deck.clone();
        let removal_cost = rm.shop_inventory().expect("inv").removal_cost;
        let target_uid = deck_before[2].uid;
        let res = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 2 });
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before - removal_cost);
        assert_eq!(rm.run_state.master_deck.len(), deck_before.len() - 1);
        assert!(rm.run_state.master_deck.iter().all(|c| c.uid != target_uid));
        assert!(rm.shop_inventory().expect("inv").removal_used);
        // Second removal must be rejected.
        let res2 = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 0 });
        assert_eq!(
            res2,
            ActionResult::ShopRemoveCardFailed(crate::shop::PurchaseCardRemovalResult::AlreadyUsed),
        );
    }

    #[test]
    fn shop_leave_clears_inventory_and_transitions_to_map_choice() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let res = rm.take_action(RunAction::LeaveShop);
        assert_eq!(res, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice);
        assert!(rm.shop_inventory().is_none());
    }

    #[test]
    fn shop_buy_actions_invalid_outside_shop_phase() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.set_phase(Phase::MapChoice);
        assert_eq!(
            rm.take_action(RunAction::ShopBuyCard { idx: 0 }),
            ActionResult::InvalidForPhase,
        );
        assert_eq!(
            rm.take_action(RunAction::ShopBuyRelic { idx: 0 }),
            ActionResult::InvalidForPhase,
        );
        assert_eq!(
            rm.take_action(RunAction::ShopBuyPotion { idx: 0 }),
            ActionResult::InvalidForPhase,
        );
        assert_eq!(
            rm.take_action(RunAction::ShopRemoveCard { deck_idx: 0 }),
            ActionResult::InvalidForPhase,
        );
    }

    #[test]
    fn shop_buy_card_oob_idx_is_invalid() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let res = rm.take_action(RunAction::ShopBuyCard { idx: 99 });
        assert_eq!(
            res,
            ActionResult::ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome::IndexOutOfBounds),
        );
    }

    // ── sts2-rs-8he0t: shop failure-mode surfacing ──────────────────

    #[test]
    fn shop_buy_card_sold_out_returns_typed_failure() {
        // Slot 0 of a fresh inventory is in-stock; pre-poison its price
        // with the sold-out sentinel so the buy attempt mirrors the
        // post-first-purchase state.
        let mut inv = make_test_shop_inventory();
        inv.cards[0].price = crate::shop::SHOP_ENTRY_SOLD_OUT_PRICE;
        let mut rm = make_rm_in_shop_phase_with_inventory(inv);
        let gold_before = rm.run_state.gold;
        let res = rm.take_action(RunAction::ShopBuyCard { idx: 0 });
        assert_eq!(
            res,
            ActionResult::ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome::SoldOut),
        );
        assert_eq!(rm.run_state.gold, gold_before);
    }

    #[test]
    fn shop_buy_relic_oob_returns_typed_index_failure() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let res = rm.take_action(RunAction::ShopBuyRelic { idx: 99 });
        assert_eq!(
            res,
            ActionResult::ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome::IndexOutOfBounds),
        );
    }

    #[test]
    fn shop_buy_potion_oob_returns_typed_index_failure() {
        // Closes the last OOB-coverage gap flagged by code review of
        // 24b5cb9 — ShopBuyCard, ShopBuyRelic, and ShopRemoveCard
        // already have analogous OOB tests; this locks the same
        // contract for the potion variant. Bead `sts2-rs-faxtx`.
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let res = rm.take_action(RunAction::ShopBuyPotion { idx: 99 });
        assert_eq!(
            res,
            ActionResult::ShopPurchaseFailed(crate::shop::ShopPurchaseOutcome::IndexOutOfBounds),
        );
    }

    #[test]
    fn shop_remove_card_insufficient_gold_returns_typed_failure() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        rm.run_state.gold = 0; // can't afford the 75-gold removal
        let res = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 0 });
        assert_eq!(
            res,
            ActionResult::ShopRemoveCardFailed(
                crate::shop::PurchaseCardRemovalResult::InsufficientGold,
            ),
        );
    }

    #[test]
    fn shop_remove_card_oob_deck_idx_returns_typed_failure() {
        let mut rm = make_rm_in_shop_phase_with_inventory(make_test_shop_inventory());
        let res = rm.take_action(RunAction::ShopRemoveCard { deck_idx: 9999 });
        assert_eq!(
            res,
            ActionResult::ShopRemoveCardFailed(
                crate::shop::PurchaseCardRemovalResult::InvalidDeckIndex,
            ),
        );
    }

    // ── A3 Poverty — bead sts2-rs-6v9x1 ─────────────────────────────

    #[test]
    fn ascension_a2_keeps_full_starting_gold() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 2);
        assert_eq!(rm.run_state.gold, 99);
    }

    #[test]
    fn ascension_a3_poverty_keeps_starting_gold_at_99() {
        // C# starting gold is the flat `CharacterModel.StartingGold = 99`
        // (`Player.cs:226`); Poverty scales only REWARD gold
        // (`EncounterModel.cs:52-57`, `OneOffSynchronizer.cs:110-114`).
        // The old 74 expectation came from the fictional Python-pin
        // starting-gold multiply (2026-06-12 ascension audit).
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 3);
        assert_eq!(rm.run_state.gold, 99);
    }

    #[test]
    fn ascension_a10_starting_gold_still_99() {
        let rm = RunManager::with_ascension(0, CharacterId::Silent, 10);
        assert_eq!(rm.run_state.gold, 99);
    }

    #[test]
    fn ascension_a3_poverty_truncates_treasure_gold() {
        // C# `DoTreasureRoomRewards`: roll NextInt(42, 53) then × 0.75,
        // truncated — A3 chest gold lands in [31, 39]
        // (`OneOffSynchronizer.cs:104-117`).
        let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 3);
        let mut shared = std::collections::BTreeMap::new();
        shared.insert(
            crate::runstate::RelicRarity::Common,
            vec![RelicId::BurningBlood],
        );
        shared.insert(
            crate::runstate::RelicRarity::Uncommon,
            vec![RelicId::Nunchaku],
        );
        shared.insert(
            crate::runstate::RelicRarity::Rare,
            vec![RelicId::RoyalPoison],
        );
        rm.run_state.shared_relic_grab_bag_by_rarity = shared;
        let before = rm.run_state.gold;
        assert_eq!(rm.resolve_treasure_room(), ActionResult::Advanced);
        let gained = rm.run_state.gold - before;
        assert!(
            (31..=39).contains(&gained),
            "A3 chest gold {gained} outside C# truncated range [31, 39]"
        );
    }

    // ── A4 TightBelt — bead sts2-rs-dms9f ───────────────────────────

    #[test]
    fn ascension_a3_keeps_full_potion_slots() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 3);
        assert_eq!(rm.run_state.max_potion_slots, 3);
    }

    #[test]
    fn ascension_a4_tight_belt_drops_one_potion_slot() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 4);
        assert_eq!(rm.run_state.max_potion_slots, 2);
    }

    #[test]
    fn ascension_a10_potion_slots_floor_is_one_drop() {
        // -1 only, not a per-level decrement.
        let rm = RunManager::with_ascension(0, CharacterId::Defect, 10);
        assert_eq!(rm.run_state.max_potion_slots, 2);
    }

    // ── A5 AscendersBane — bead sts2-rs-9vypz ───────────────────────

    fn count_ascenders_bane(rm: &RunManager) -> usize {
        rm.run_state
            .master_deck
            .iter()
            .filter(|c| c.card_id == crate::cards::CardId::AscendersBane)
            .count()
    }

    #[test]
    fn ascension_a4_does_not_add_ascenders_bane() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 4);
        assert_eq!(count_ascenders_bane(&rm), 0);
    }

    #[test]
    fn ascension_a5_appends_one_ascenders_bane() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 5);
        assert_eq!(count_ascenders_bane(&rm), 1);
        let curse = rm
            .run_state
            .master_deck
            .iter()
            .find(|c| c.card_id == crate::cards::CardId::AscendersBane)
            .expect("curse present");
        // Spec fields land on the Card POD (rest come from the
        // CardId lookup in `sts2-content`).
        assert_eq!(curse.local_cost(), -1);
        assert_eq!(curse.card_type, crate::cards::CardType::Curse);
        assert_eq!(curse.target_type, crate::cards::TargetType::None);
        assert!(!curse.upgraded);
    }

    #[test]
    fn ascension_a10_appends_exactly_one_ascenders_bane() {
        // One curse only — not per-level.
        let rm = RunManager::with_ascension(0, CharacterId::Silent, 10);
        assert_eq!(count_ascenders_bane(&rm), 1);
    }

    // ── A7 Scarcity — bead sts2-rs-brq2l ────────────────────────────

    #[test]
    fn ascension_a6_card_rarity_odds_below_scarcity_threshold() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 6);
        assert_eq!(rm.run_state.card_rarity_odds.ascension_level, 6);
        // Below SCARCITY_ASCENSION_LEVEL=7: roller matches the
        // canonical base-level roller, not the scarcity one.
        assert_eq!(
            rm.run_state.card_rarity_odds,
            crate::card_rewards::CardRarityOdds::new(6)
        );
        assert_ne!(
            rm.run_state.card_rarity_odds,
            crate::card_rewards::CardRarityOdds::new(crate::card_rewards::SCARCITY_ASCENSION_LEVEL)
        );
    }

    #[test]
    fn ascension_a7_flips_card_rarity_odds_to_scarcity() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 7);
        assert_eq!(rm.run_state.card_rarity_odds.ascension_level, 7);
        // Whole-struct equality covers the scarcity-vs-base
        // *_ODDS_SCARCITY tables + rarity_growth swap.
        assert_eq!(
            rm.run_state.card_rarity_odds,
            crate::card_rewards::CardRarityOdds::new(7)
        );
        assert_ne!(
            rm.run_state.card_rarity_odds,
            crate::card_rewards::CardRarityOdds::new(0)
        );
    }

    #[test]
    fn ascension_a10_keeps_scarcity_ascension_level() {
        let rm = RunManager::with_ascension(0, CharacterId::Defect, 10);
        assert_eq!(rm.run_state.card_rarity_odds.ascension_level, 10);
    }

    // ── A10 DoubleBoss — bead sts2-rs-oyzw5 ─────────────────────────

    #[test]
    fn ascension_a9_does_not_set_double_boss() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 9);
        assert!(!rm.run_state.has_double_boss);
    }

    #[test]
    fn ascension_a10_sets_double_boss() {
        let rm = RunManager::with_ascension(0, CharacterId::Ironclad, 10);
        assert!(rm.run_state.has_double_boss);
    }

    #[test]
    fn ascension_base_does_not_set_double_boss() {
        let rm = RunManager::new(0, CharacterId::Silent);
        assert!(!rm.run_state.has_double_boss);
    }

    /// A10 map-gen: the FINAL act's map carries the second-boss node
    /// (Boss-typed, one row above the boss, the boss's only child —
    /// C# `StandardActMap.cs:79-82`/`:208-210`); act 1 never does.
    /// GH #1346: `with_game_mode(Dread)` marks an ascension-10 v0.113.0 run
    /// as Dread; everything A10 already set up stays.
    #[test]
    fn with_game_mode_dread_marks_an_a10_run() {
        let rm = RunManager::with_ascension(7, CharacterId::Ironclad, 10)
            .with_game_version(crate::GameVersion::V0_113_0)
            .with_game_mode(crate::GameMode::Dread);
        assert_eq!(rm.run_state.game_mode, crate::GameMode::Dread);
        assert!(rm.run_state.has_double_boss);
        let standard = RunManager::with_ascension(7, CharacterId::Ironclad, 10)
            .with_game_version(crate::GameVersion::V0_113_0);
        assert_eq!(standard.run_state.game_mode, crate::GameMode::Standard);
        assert_ne!(
            crate::hashing::run_hash(&rm),
            crate::hashing::run_hash(&standard),
            "the mode is part of the run digest"
        );
    }

    // ── Dread: one more Ascender's Bane per act entered (GH #1346) ──

    fn banes(rs: &RunState) -> usize {
        rs.master_deck
            .iter()
            .filter(|c| c.card_id == crate::cards::CardId::AscendersBane)
            .count()
    }

    /// An ascension-10 v0.113.0 run in `mode`, standing on a won boss fight
    /// of `act`, with a one-card boss reward and `pool` as the next act's
    /// Ancient offers.
    fn boss_won_in(
        mode: crate::GameMode,
        act: u8,
        pool: fn(&mut RunState) -> Vec<RelicId>,
    ) -> RunManager {
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash]
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(cards),
            generate_boss_relic_pool: Some(pool),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 10)
            .with_game_version(crate::GameVersion::V0_113_0)
            .with_game_mode(mode)
            .with_content_callbacks(cb);
        rm.run_state.act_index = act;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::CardReward);
        rm
    }

    /// C# `DreadRunModel.AfterActEntered` (`Models.Dread/DreadRunModel.cs:
    /// 17-29`): on entering acts 2 and 3 (`CurrentActIndex > 0`) each player
    /// gets one `AscendersBane` through `CardPileCmd.AddCursesToDeck`. A
    /// standard ascension-10 run keeps the single A5 bane (1); a Dread run
    /// has 2 in act 2 and 3 in act 3.
    ///
    /// `Hook.AfterActEntered` runs at the end of `EnterAct`
    /// (`Runs/RunManager.cs:1462-1491`), before the act's Ancient event
    /// starts, so the Ancient's option roll already reads a deck with the
    /// new bane, and the bane sits in the deck ahead of anything the Ancient
    /// then gives.
    #[test]
    fn dread_adds_an_ascenders_bane_on_entering_acts_two_and_three() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static BANES_AT_ANCIENT_ROLL: AtomicUsize = AtomicUsize::new(usize::MAX);
        fn pool(rs: &mut RunState) -> Vec<RelicId> {
            BANES_AT_ANCIENT_ROLL.store(banes(rs), Ordering::SeqCst);
            vec![RelicId::Anchor]
        }
        for (mode, act, at_roll, after) in [
            (crate::GameMode::Standard, 1, 1, 1),
            (crate::GameMode::Standard, 2, 1, 1),
            (crate::GameMode::Dread, 1, 2, 2),
            (crate::GameMode::Dread, 2, 2, 2),
        ] {
            let mut rm = boss_won_in(mode, act, pool);
            assert_eq!(banes(&rm.run_state), 1, "the A5 bane");
            let _ = rm.take_action(RunAction::PickCardReward { idx: Some(0) });
            assert_eq!(rm.phase(), Phase::BossRelic, "{mode} act {act}");
            assert_eq!(
                BANES_AT_ANCIENT_ROLL.load(Ordering::SeqCst),
                at_roll,
                "{mode} act {act}: the deck the Ancient reads"
            );
            let bane_at = rm
                .run_state
                .master_deck
                .iter()
                .rposition(|c| c.card_id == crate::cards::CardId::AscendersBane)
                .expect("a bane");
            let bash_at = rm
                .run_state
                .master_deck
                .iter()
                .rposition(|c| c.card_id == crate::cards::CardId::Bash)
                .expect("the boss reward pick");
            assert_eq!(
                bane_at > bash_at,
                mode.is_dread(),
                "{mode}: the new bane follows the boss reward card"
            );
            let _ = rm.take_action(RunAction::PickBossRelic { idx: 0 });
            assert_eq!(rm.run_state.act_index, act + 1);
            assert_eq!(banes(&rm.run_state), after, "{mode} into act {}", act + 1);
        }
    }

    /// The same add when the next act's Ancient offers nothing and the act
    /// advances straight from the boss rewards: once, not twice.
    #[test]
    fn dread_bane_is_added_once_when_the_ancient_offers_nothing() {
        fn empty(_rs: &mut RunState) -> Vec<RelicId> {
            Vec::new()
        }
        for (mode, want) in [(crate::GameMode::Standard, 1), (crate::GameMode::Dread, 2)] {
            let mut rm = boss_won_in(mode, 1, empty);
            let _ = rm.take_action(RunAction::PickCardReward { idx: None });
            assert_eq!(rm.run_state.act_index, 2);
            assert_eq!(banes(&rm.run_state), want, "{mode}");
        }
    }

    /// `CardPileCmd.AddCursesToDeck` -> `CardPileCmd.Add(card, PileType.Deck)`
    /// (`Commands/CardPileCmd.cs:1271-1285`): unlike the silent A5 bane of
    /// run start (`AscensionManager.cs:80-92`, `Deck.AddInternal`), the
    /// per-act one fires the deck-add hooks, once, as a Curse.
    #[test]
    fn dread_bane_fires_the_deck_add_hooks() {
        use crate::run_effects::{register_on_card_added_to_deck, CardAddedRunCtx};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CURSES_ADDED: AtomicUsize = AtomicUsize::new(0);
        fn listener(
            _rs: &mut RunState,
            ctx: &CardAddedRunCtx,
        ) -> crate::card_effects::EffectResult {
            if ctx.card_id == crate::cards::CardId::AscendersBane
                && ctx.card_type == crate::cards::CardType::Curse
            {
                CURSES_ADDED.fetch_add(1, Ordering::SeqCst);
            }
            crate::card_effects::EffectResult::Resolved
        }
        register_on_card_added_to_deck(RelicId::DarkstonePeriapt, listener);
        fn pool(_rs: &mut RunState) -> Vec<RelicId> {
            vec![RelicId::Anchor]
        }
        let mut rm = boss_won_in(crate::GameMode::Dread, 1, pool);
        assert_eq!(
            CURSES_ADDED.load(Ordering::SeqCst),
            0,
            "the A5 bane is silent"
        );
        let _ = rm.take_action(RunAction::PickCardReward { idx: None });
        let _ = rm.take_action(RunAction::PickBossRelic { idx: 0 });
        assert_eq!(CURSES_ADDED.load(Ordering::SeqCst), 1);
        let added = rm.run_state.master_deck.last().expect("deck");
        assert_eq!(added.card_id, crate::cards::CardId::AscendersBane);
        assert_eq!(added.card_type, crate::cards::CardType::Curse);
        assert_eq!(added.cost, crate::CardEnergyCost::new(-1));
    }

    /// [`RunManager::advance_act_on_boss_kill`], the direct act advance, runs
    /// the same `AfterActEntered`: standard A10 1 bane, Dread 2 then 3.
    #[test]
    fn dread_bane_on_the_direct_act_advance() {
        for (mode, want) in [
            (crate::GameMode::Standard, [1, 1]),
            (crate::GameMode::Dread, [2, 3]),
        ] {
            let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 10)
                .with_game_version(crate::GameVersion::V0_113_0)
                .with_game_mode(mode);
            for banes_after in want {
                enter_boss_room(&mut rm);
                let _ = rm
                    .advance_act_on_boss_kill(&combat_after_boss_win(), 10)
                    .expect("advances");
                assert_eq!(banes(&rm.run_state), banes_after, "{mode}");
            }
            assert_eq!(rm.run_state.act_index, 3);
        }
    }

    #[test]
    #[should_panic(expected = "ascension-10 run")]
    fn a_dread_run_below_ascension_10_is_refused() {
        let _ = RunManager::with_ascension(7, CharacterId::Ironclad, 9)
            .with_game_version(crate::GameVersion::V0_113_0)
            .with_game_mode(crate::GameMode::Dread);
    }

    #[test]
    #[should_panic(expected = "Dread exists from v0.113.0")]
    fn a_dread_run_before_v0113_is_refused() {
        let _ = RunManager::with_ascension(7, CharacterId::Ironclad, 10)
            .with_game_version(crate::GameVersion::V0_111_0)
            .with_game_mode(crate::GameMode::Dread);
    }

    #[test]
    fn ascension_a10_final_act_map_has_second_boss_node() {
        let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 10);
        let act1_map = rm.run_state.current_act_map.as_ref().expect("act-1 map");
        assert_eq!(
            act1_map.second_boss, None,
            "act 1 is not the final act — no second boss"
        );

        rm.run_state.act_index = 3;
        rm.run_state.generate_map();
        let map = rm.run_state.current_act_map.as_ref().expect("act-3 map");
        let sb = map.second_boss.expect("A10 act-3 map has a second boss");
        let boss = map.boss.expect("boss node");
        let boss_pt = map.point(boss);
        let sb_pt = map.point(sb);
        assert_eq!(sb_pt.point_type, crate::map::MapPointType::Boss);
        assert_eq!(sb_pt.coord.col, boss_pt.coord.col, "directly above");
        assert_eq!(sb_pt.coord.row, boss_pt.coord.row + 1, "one row up");
        assert!(
            boss_pt.children.contains(&sb),
            "second boss is the boss node's child (back-to-back fights)"
        );
    }

    #[test]
    fn ascension_a9_final_act_map_has_no_second_boss_node() {
        let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 9);
        rm.run_state.act_index = 3;
        rm.run_state.generate_map();
        let map = rm.run_state.current_act_map.as_ref().expect("act-3 map");
        assert_eq!(map.second_boss, None, "below A10 there is no second boss");
    }

    /// A10 run flow: winning the act-3 boss at the FIRST boss node does
    /// NOT end the run — no base rewards (C# `RewardsSet.WithRewardsFromRoom`
    /// returns an empty set for a last-act Boss room, `RewardsSet.cs:91-94`),
    /// then back toward the map so
    /// the player can walk boss → second boss (C#
    /// `NRewardsScreen.cs:449-456`); winning at the SECOND boss node
    /// stamps the victory (`CombatManager.cs:801-806`).
    #[test]
    fn double_boss_first_act3_boss_win_is_not_run_over() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            fn base_cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
                vec![crate::cards::CardId::Bash]
            }
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(base_cards),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::with_ascension(0, CharacterId::Ironclad, 10)
                .with_game_version(version)
                .with_content_callbacks(cb);
            rm.run_state.act_index = 3;
            rm.run_state.generate_map();
            let (boss_coord, second_coord) = {
                let map = rm.run_state.current_act_map.as_ref().expect("map");
                (
                    map.point(map.boss.expect("boss")).coord,
                    map.point(map.second_boss.expect("second boss")).coord,
                )
            };
            // Stand on the FIRST boss node with a won combat.
            let mut room = crate::runstate::Room::new(crate::runstate::RoomType::Boss);
            room.map_coord = Some(boss_coord);
            rm.run_state.current_room = Some(room);
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let gold_before = rm.run_state.gold;
            let rewards_before = rm.run_state.rng.rewards.counter();
            let _ = rm.exit_combat_and_transition();
            assert_ne!(rm.phase(), Phase::RunOver, "second boss still pending");
            assert_eq!(rm.phase(), Phase::MapChoice, "no reward screen");
            assert!(rm.card_reward_options.is_empty(), "no card reward");
            assert_eq!(rm.run_state.gold, gold_before, "no gold reward");
            assert_eq!(
                rm.run_state.rng.rewards.counter(),
                rewards_before,
                "an empty set draws nothing on Rewards"
            );
            assert!(!rm.run_state.is_over);
            assert_eq!(
                rm.run_state.act_index, 3,
                "no act advance between the two bosses"
            );

            // Now stand on the SECOND boss node with a won combat.
            let mut room = crate::runstate::Room::new(crate::runstate::RoomType::Boss);
            room.map_coord = Some(second_coord);
            rm.run_state.current_room = Some(room);
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let _ = rm.exit_combat_and_transition();
            assert_eq!(rm.phase(), Phase::RunOver, "second boss win ends the run");
            assert!(rm.run_state.is_over);
            assert!(rm.run_state.player_won);
        }
    }

    /// The first A10 final-act boss gives no rewards: C#
    /// `RewardsSet.WithRewardsFromRoom` returns an empty set for any boss
    /// room in the last act (`RewardsSet.cs:91-94`). The engine used to give
    /// it the full boss set (gold, potion roll, 3-rare card reward) right
    /// before the second boss.
    #[test]
    fn double_boss_first_act3_boss_win_gives_no_rewards() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
                vec![crate::cards::CardId::Bash; 3]
            }
            fn gold_and_potion(rs: &mut RunState, _room: crate::runstate::RoomType) -> bool {
                rs.gold += 1000;
                false
            }
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(cards),
                apply_combat_gold_and_potion: Some(gold_and_potion),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::with_ascension(0, CharacterId::Ironclad, 10)
                .with_game_version(version)
                .with_content_callbacks(cb);
            rm.run_state.act_index = 3;
            rm.run_state.generate_map();
            let boss_coord = {
                let map = rm.run_state.current_act_map.as_ref().expect("map");
                map.point(map.boss.expect("boss")).coord
            };
            let mut room = crate::runstate::Room::new(crate::runstate::RoomType::Boss);
            room.map_coord = Some(boss_coord);
            rm.run_state.current_room = Some(room);
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            let gold_before = rm.run_state.gold;
            let rewards_rng_before = rm.run_state.rng.rewards.clone();

            let result = rm.exit_combat_and_transition();
            assert_eq!(result, ActionResult::Advanced);
            assert_eq!(rm.phase(), Phase::MapChoice, "straight back to the map");
            assert!(rm.card_reward_options.is_empty(), "no card reward");
            assert_eq!(rm.run_state.gold, gold_before, "no gold or potion roll");
            assert_eq!(
                rm.run_state.rng.rewards, rewards_rng_before,
                "the Rewards stream is untouched"
            );
        }
    }

    /// v0.113.0 keeps a last-act boss room's `ExtraRewards`
    /// (`RewardsSet.cs:96-103`; v0.111.0 returned before the merge): the
    /// final boss pays the queued Royalties gold before the win is stamped
    /// (act23 Regent:1003 v0.113.0: Royalties+ 40 at the final boss).
    #[test]
    fn final_boss_win_collects_queued_extra_gold() {
        let mut rm =
            RunManager::new(0, CharacterId::Regent).with_game_version(crate::GameVersion::V0_113_0);
        rm.run_state.act_index = 3;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.run_state.pending_extra_reward_gold = vec![40];
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let gold_before = rm.run_state.gold;

        let _ = rm.exit_combat_and_transition();

        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.player_won);
        assert_eq!(rm.run_state.gold, gold_before + 40);
        assert!(rm.run_state.pending_extra_reward_gold.is_empty());
    }

    /// v0.113.0 offers the final boss room's `ExtraRewards`
    /// (`RewardsSet.cs:96-103`) before `WinRun`, so Forbidden Grimoire's
    /// `CardRemovalReward` still removes a card: the run ended at the kill
    /// with the removal queued (Dread act23 Necrobinder:1001 v0.113.0,
    /// deck 29 in C# against 30).
    #[test]
    fn final_boss_win_resolves_a_queued_card_removal_before_the_win() {
        let mut rm = RunManager::new(0, CharacterId::Necrobinder)
            .with_game_version(crate::GameVersion::V0_113_0);
        rm.run_state.act_index = 3;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.run_state.master_deck = (1..=3u32)
            .map(|i| crate::Card {
                uid: crate::CardUid::new(i).expect("nz"),
                card_id: crate::cards::CardId::StrikeNecrobinder,
                ..crate::Card::pod_defaults()
            })
            .collect();
        let deck_before = rm.run_state.master_deck.len();
        rm.run_state.add_card_removal_reward(1);
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let _ = rm.exit_combat_and_transition();

        assert_eq!(rm.run_state.master_deck.len(), deck_before - 1);
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.is_over && rm.run_state.player_won);
    }

    /// The interactive host picks the card: the final boss stays on the
    /// rewards step until the removal is chosen, then the win is stamped.
    #[test]
    fn final_boss_win_waits_for_an_interactive_card_removal() {
        let mut rm = RunManager::new(0, CharacterId::Necrobinder)
            .with_game_version(crate::GameVersion::V0_113_0);
        rm.run_state.interactive_card_removal = true;
        rm.run_state.act_index = 3;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.run_state.master_deck = (1..=3u32)
            .map(|i| crate::Card {
                uid: crate::CardUid::new(i).expect("nz"),
                card_id: crate::cards::CardId::StrikeNecrobinder,
                ..crate::Card::pod_defaults()
            })
            .collect();
        let deck_before = rm.run_state.master_deck.len();
        rm.run_state.add_card_removal_reward(1);
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);

        let _ = rm.exit_combat_and_transition();
        assert!(!rm.run_state.is_over, "the removal is still to pick");
        let pick = rm
            .get_available_actions()
            .into_iter()
            .find(|a| matches!(a, RunAction::RemoveDeckCard { .. }))
            .expect("a deck removal pick");
        let _ = rm.take_action(pick);

        assert_eq!(rm.run_state.master_deck.len(), deck_before - 1);
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.player_won);
    }

    /// v0.113.0's A10 first final-act boss offers only its `ExtraRewards`
    /// (`RewardsSet.cs:96-103`): Royalties gold is collected and its
    /// `GoldReward.Populate` reads one `Rewards` draw (`GoldReward.cs:70-74`),
    /// still with no default gold, potion or card reward.
    #[test]
    fn double_boss_first_act3_boss_win_pays_extras_on_v0113() {
        fn cards(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash; 3]
        }
        fn gold_and_potion(rs: &mut RunState, _room: crate::runstate::RoomType) -> bool {
            rs.gold += 1000;
            false
        }
        let cb = ContentCallbacks {
            generate_card_reward_options: Some(cards),
            apply_combat_gold_and_potion: Some(gold_and_potion),
            ..ContentCallbacks::default()
        };
        let mut rm = RunManager::with_ascension(0, CharacterId::Regent, 10)
            .with_game_version(crate::GameVersion::V0_113_0)
            .with_content_callbacks(cb);
        rm.run_state.act_index = 3;
        rm.run_state.generate_map();
        let boss_coord = {
            let map = rm.run_state.current_act_map.as_ref().expect("map");
            map.point(map.boss.expect("boss")).coord
        };
        let mut room = crate::runstate::Room::new(crate::runstate::RoomType::Boss);
        room.map_coord = Some(boss_coord);
        rm.run_state.current_room = Some(room);
        let mut combat = crate::CombatState {
            player_won: true,
            ..crate::CombatState::default()
        };
        combat.player.current_hp = 50;
        combat.player.max_hp = 50;
        let player = combat.init_player_creature();
        crate::card_effects::apply_power_to_creature(
            &mut combat,
            player,
            crate::PowerKind::Royalties,
            40,
        );
        combat.is_over = true;
        rm.combat = Some(combat);
        // What the exit callback queues for the Royalties stacks.
        rm.run_state.pending_extra_reward_gold = vec![40];
        rm.set_phase(Phase::Combat);
        let gold_before = rm.run_state.gold;
        let rewards_before = rm.run_state.rng.rewards.counter();

        let _ = rm.exit_combat_and_transition();

        assert_eq!(rm.phase(), Phase::MapChoice, "on to the second boss");
        assert!(rm.card_reward_options.is_empty(), "no card reward");
        assert_eq!(rm.run_state.gold, gold_before + 40, "Royalties only");
        assert_eq!(
            rm.run_state.rng.rewards.counter(),
            rewards_before + 1,
            "one GoldReward.Populate draw"
        );
    }

    /// Below A10 the act-3 boss win stays terminal even with a map
    /// coord attached (regression guard for the awaiting-second-boss
    /// gate).
    #[test]
    fn single_boss_act3_win_with_coord_is_run_over() {
        let mut rm = RunManager::with_ascension(0, CharacterId::Ironclad, 9);
        rm.run_state.act_index = 3;
        rm.run_state.generate_map();
        let boss_coord = {
            let map = rm.run_state.current_act_map.as_ref().expect("map");
            map.point(map.boss.expect("boss")).coord
        };
        let mut room = crate::runstate::Room::new(crate::runstate::RoomType::Boss);
        room.map_coord = Some(boss_coord);
        rm.run_state.current_room = Some(room);
        rm.combat = Some(crate::CombatState {
            is_over: true,
            player_won: true,
            ..crate::CombatState::default()
        });
        rm.set_phase(Phase::Combat);
        let _ = rm.exit_combat_and_transition();
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.run_state.player_won);
    }

    // ── enter_treasure — bead sts2-rs-ycria ─────────────────────────

    #[test]
    fn enter_treasure_sets_phase_to_treasure() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![RelicId::Akabeko];
        let mut uncommon = vec![];
        let mut rare = vec![];
        let _ = rm.enter_treasure(&mut common, &mut uncommon, &mut rare);
        assert_eq!(rm.phase(), Phase::Treasure);
    }

    /// Bead `sts2-rs-wt4w1`: picking a relic reward through the native
    /// run loop must fire the `after_obtained` channel (it previously
    /// did a raw `relics.push`, silently no-op'ing on-obtain listeners).
    /// Exercises both `do_relic_reward_pick` and `do_boss_relic_pick`.
    #[test]
    fn native_relic_picks_fire_after_obtained() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_after_obtained, AfterObtainedRunFn};
        use std::sync::atomic::{AtomicUsize, Ordering};

        // The `after_obtained` registry is a process-global keyed by
        // RelicId (register overwrites). Use relics that no other
        // sts2-core test registers a listener on or grants, so this test
        // is parallel-safe (DataDisk / FestivePopper appear only in enum
        // + name defs — never contended).
        static REWARD_HITS: AtomicUsize = AtomicUsize::new(0);
        static BOSS_HITS: AtomicUsize = AtomicUsize::new(0);
        fn reward_listener(rs: &mut RunState) -> EffectResult {
            if rs.last_obtained_relic == Some(RelicId::DataDisk) {
                REWARD_HITS.fetch_add(1, Ordering::SeqCst);
            }
            EffectResult::Resolved
        }
        fn boss_listener(rs: &mut RunState) -> EffectResult {
            if rs.last_obtained_relic == Some(RelicId::FestivePopper) {
                BOSS_HITS.fetch_add(1, Ordering::SeqCst);
            }
            EffectResult::Resolved
        }
        register_after_obtained(RelicId::DataDisk, reward_listener as AfterObtainedRunFn);
        register_after_obtained(RelicId::FestivePopper, boss_listener as AfterObtainedRunFn);

        // Relic-reward path.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state
            .relic_rewards
            .push(crate::RelicReward::new(RelicId::DataDisk));
        let before = REWARD_HITS.load(Ordering::SeqCst);
        let _ = rm.do_relic_reward_pick();
        assert!(rm.run_state.relics.contains(&RelicId::DataDisk));
        assert_eq!(
            REWARD_HITS.load(Ordering::SeqCst),
            before + 1,
            "do_relic_reward_pick must fire after_obtained"
        );

        // Boss-relic path.
        let mut rm2 = RunManager::new(0, CharacterId::Ironclad);
        rm2.boss_relic_options = vec![RelicId::FestivePopper];
        let before_boss = BOSS_HITS.load(Ordering::SeqCst);
        let _ = rm2.do_boss_relic_pick(0);
        assert!(rm2.run_state.relics.contains(&RelicId::FestivePopper));
        assert_eq!(
            BOSS_HITS.load(Ordering::SeqCst),
            before_boss + 1,
            "do_boss_relic_pick must fire after_obtained"
        );
    }

    /// Regression (Silent:1018, card_reward-vs-map): an Ancient boss relic
    /// whose `after_obtained` queues follow-up CARD rewards via
    /// `RewardsCmd.OfferCustom` (Glass Eye, `GlassEye.cs:15-33`) must SURFACE
    /// those rewards as a `Phase::CardReward` after the act advances — not
    /// silently drop them and jump to the map. `do_boss_relic_pick` used to
    /// drain only `relic_rewards` (Toy Box wax relics) and then unconditionally
    /// set `Phase::MapChoice`, orphaning the 5 queued `Reward::Card` sentinels.
    #[test]
    fn boss_relic_pick_surfaces_queued_card_rewards_from_after_obtained() {
        use crate::run_effects::{register_after_obtained, AfterObtainedRunFn};
        use crate::runstate::{CardReward, Reward};

        // GlassEye is otherwise unregistered/ungranted in sts2-core tests, so
        // overriding its process-global `after_obtained` listener here is
        // parallel-safe. The stub mirrors `listener_glass_eye` (sts2-content):
        // push empty Card sentinels onto `pending_rewards` on obtain.
        fn glass_eye_stub(rs: &mut RunState) -> crate::card_effects::EffectResult {
            if rs.last_obtained_relic == Some(RelicId::GlassEye) {
                for _ in 0..5 {
                    rs.pending_rewards.push(Reward::Card(CardReward::empty()));
                }
            }
            crate::card_effects::EffectResult::Resolved
        }
        register_after_obtained(RelicId::GlassEye, glass_eye_stub as AfterObtainedRunFn);

        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.boss_relic_options = vec![RelicId::GlassEye];

        let result = rm.do_boss_relic_pick(0);

        assert_eq!(result, ActionResult::Advanced);
        assert!(rm.run_state.relics.contains(&RelicId::GlassEye));
        assert_eq!(
            rm.phase(),
            Phase::CardReward,
            "queued card rewards must surface as a card-reward screen, not jump to the map"
        );
        // One sentinel materialized into a 3-card offering; the other four
        // remain queued for subsequent picks.
        assert_eq!(rm.card_reward_options.len(), 3);
        assert_eq!(rm.run_state.pending_rewards.len(), 4);
        assert!(
            rm.get_available_actions()
                .iter()
                .any(|a| matches!(a, RunAction::PickCardReward { .. })),
            "a PickCardReward action must be offered"
        );
    }

    #[test]
    fn boss_relic_act_snapshot_captures_the_new_act() {
        use crate::run_effects::{register_after_obtained, AfterObtainedRunFn};

        // Act-snapshot boss relics — FurCoat, GoldenCompass, SpoilsMap —
        // record `CurrentActIndex` in `after_obtained` and are active only
        // while `CurrentActIndex == snapshot`. C# obtains the boss relic via
        // the NEW act's opening Ancient event (`EnterAct` sets
        // `CurrentActIndex` before the grant), so the snapshot must name the
        // act we advance INTO, not the act we just cleared. Pre-fix, the obtain
        // dispatched before the advance and snapshotted the OLD act, so the
        // relic was dead the instant we entered the act it was obtained in
        // (a Regent A5 run-parity divergence). Stub mirrors sts2-content's
        // `listener_fur_coat` (which lives in a sibling crate, so it is
        // unregistered here): store `rs.act_index` into `relic_counters` on
        // obtain. Process-global registration is parallel-safe under nextest
        // (one process per test).
        //
        // (PumpkinCandle used to be in this act-snapshot family but its
        // v0.107.1 redesign replaced the act gate with a decaying KindleCount
        // — see `listener_pumpkin_candle`; it is no longer a valid example.)
        fn fur_coat_stub(rs: &mut RunState) -> crate::card_effects::EffectResult {
            if rs.last_obtained_relic == Some(RelicId::FurCoat) {
                rs.relic_counters
                    .insert(RelicId::FurCoat, i32::from(rs.act_index));
            }
            crate::card_effects::EffectResult::Resolved
        }
        register_after_obtained(RelicId::FurCoat, fur_coat_stub as AfterObtainedRunFn);

        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.act_index = 1;
        rm.run_state.current_room =
            Some(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
        rm.boss_relic_options = vec![RelicId::FurCoat];

        let result = rm.do_boss_relic_pick(0);

        assert_eq!(result, ActionResult::Advanced);
        assert!(rm.run_state.relics.contains(&RelicId::FurCoat));
        assert_eq!(
            rm.run_state.act_index, 2,
            "the act must have advanced 1 -> 2"
        );
        assert_eq!(
            rm.run_state.relic_counters.get(&RelicId::FurCoat),
            Some(&2),
            "boss-relic act snapshot must capture the act it is obtained in (the NEW act, 2)"
        );
    }

    #[test]
    fn enter_treasure_offers_picked_relic_via_relic_rewards() {
        // Populate every pool so any rolled rarity finds a candidate.
        // The starter relic (BurningBlood) is in rs.relics, so the
        // owned-skip path doesn't pollute.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![RelicId::Akabeko];
        let mut uncommon = vec![RelicId::BloodVial];
        let mut rare = vec![RelicId::Sozu];
        let picked = rm
            .enter_treasure(&mut common, &mut uncommon, &mut rare)
            .expect("at least one pool has a candidate");
        assert_eq!(rm.run_state.relic_rewards.len(), 1);
        assert_eq!(rm.run_state.relic_rewards[0].relic_id, picked);
    }

    #[test]
    fn collect_treasure_opens_relic_reward_screen_then_grants_on_take() {
        // Regression: CollectTreasure used to silently advance to the map,
        // either dropping the relic or auto-granting with no on-screen feedback.
        // It now opens the relic-reward screen (CardReward) so the player sees
        // the relic; taking it (PickRelicReward) grants it.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![RelicId::Akabeko];
        let mut uncommon = vec![RelicId::BloodVial];
        let mut rare = vec![RelicId::Sozu];
        let picked = rm
            .enter_treasure(&mut common, &mut uncommon, &mut rare)
            .expect("a candidate");
        assert_eq!(
            rm.take_action(RunAction::CollectTreasure),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.phase(),
            Phase::CardReward,
            "chest opens the relic-reward screen"
        );
        assert!(
            !rm.run_state.relics.contains(&picked),
            "not granted until taken"
        );
        // The reward screen offers taking the relic.
        assert!(rm
            .get_available_actions()
            .contains(&RunAction::PickRelicReward));
        assert_eq!(
            rm.take_action(RunAction::PickRelicReward),
            ActionResult::Advanced
        );
        assert!(
            rm.run_state.relics.contains(&picked),
            "relic granted on take"
        );
    }

    #[test]
    fn enter_treasure_drains_picked_relic_from_pool() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![RelicId::Akabeko];
        let mut uncommon = vec![RelicId::BloodVial];
        let mut rare = vec![RelicId::Sozu];
        let before_total = common.len() + uncommon.len() + rare.len();
        let _ = rm.enter_treasure(&mut common, &mut uncommon, &mut rare);
        let after_total = common.len() + uncommon.len() + rare.len();
        assert_eq!(
            after_total,
            before_total - 1,
            "exactly one pool entry drained"
        );
    }

    #[test]
    fn enter_treasure_returns_none_when_all_pools_exhausted() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![];
        let mut uncommon = vec![];
        let mut rare = vec![];
        let picked = rm.enter_treasure(&mut common, &mut uncommon, &mut rare);
        assert!(picked.is_none());
        assert!(rm.run_state.relic_rewards.is_empty());
        // Phase still transitions even on empty pools — matches
        // Python's `_current_reward = None` branch.
        assert_eq!(rm.phase(), Phase::Treasure);
    }

    #[test]
    fn enter_treasure_skips_already_owned_relics() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        // Ironclad already owns BurningBlood from the starter pack;
        // we additionally seed every pool with BurningBlood so the
        // skip-owned path is exercised. Akabeko is unowned and
        // should be the only candidate that can be returned.
        rm.run_state.relics.push(RelicId::Akabeko);
        let mut common = vec![RelicId::BurningBlood, RelicId::Akabeko];
        let mut uncommon = vec![RelicId::BurningBlood];
        let mut rare = vec![RelicId::BurningBlood];
        let picked = rm.enter_treasure(&mut common, &mut uncommon, &mut rare);
        // Akabeko is owned now too, so all candidates are owned. None.
        assert!(picked.is_none());
        assert!(rm.run_state.relic_rewards.is_empty());
    }

    #[test]
    fn enter_treasure_falls_through_to_higher_rarities_per_python_pin() {
        // Force the COMMON path by populating only Common, and verify
        // that on the rolls that land in Uncommon / Rare buckets the
        // pool walk still finds the Common entry as a fallback per
        // `_relic_grab_bag_order(Common) = [Common, Uncommon, Rare]`.
        // We don't control the roll, so we instead test the empty-
        // target case: Common pool empty + only Rare populated must
        // still return Some(Rare's entry) IF rolled was Common.
        //
        // The bounded version: with ONLY Rare populated, the picker
        // must return that entry no matter the roll — Rare's chain
        // is [Rare], Uncommon's is [Uncommon, Rare], Common's is
        // [Common, Uncommon, Rare]; all three include Rare.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let mut common = vec![];
        let mut uncommon = vec![];
        let mut rare = vec![RelicId::Akabeko];
        let picked = rm.enter_treasure(&mut common, &mut uncommon, &mut rare);
        assert_eq!(picked, Some(RelicId::Akabeko));
    }

    #[test]
    fn enter_treasure_is_deterministic_under_same_seed() {
        let mk = || {
            let mut rm = RunManager::new(7, CharacterId::Ironclad);
            // Reset the rng to a clean RunRngSet seed to avoid
            // CharacterStarter side effects on the rewards stream.
            rm.run_state.rng = crate::run_rng_set::RunRngSet::new(7);
            let common = vec![RelicId::Akabeko, RelicId::Anchor];
            let uncommon = vec![RelicId::BloodVial];
            let rare = vec![RelicId::Sozu];
            (rm, common, uncommon, rare)
        };
        let (mut rm_a, mut ca, mut ua, mut ra) = mk();
        let (mut rm_b, mut cb, mut ub, mut rb) = mk();
        let pa = rm_a.enter_treasure(&mut ca, &mut ua, &mut ra);
        let pb = rm_b.enter_treasure(&mut cb, &mut ub, &mut rb);
        assert_eq!(pa, pb, "same seed → same chosen relic");
        assert_eq!(ca, cb);
        assert_eq!(ua, ub);
        assert_eq!(ra, rb);
    }

    // ── roll_treasure_relic_rarity — bead sts2-rs-ycria ─────────────

    #[test]
    fn roll_treasure_relic_rarity_uses_treasure_room_stream_deterministically() {
        let mk = || crate::runstate::RunState {
            rng: crate::run_rng_set::RunRngSet::new(0x1234),
            ..crate::runstate::RunState::default()
        };
        let mut a = mk();
        let mut b = mk();
        let mut seq_a = Vec::new();
        let mut seq_b = Vec::new();
        for _ in 0..32 {
            seq_a.push(a.roll_treasure_relic_rarity());
            seq_b.push(b.roll_treasure_relic_rarity());
        }
        assert_eq!(seq_a, seq_b, "same seed → identical rarity sequence");
        // Sanity: across 32 rolls at seed 0x1234 we should see at
        // least one Common (50% bucket dominates). A purely random
        // distribution would yield Common ≥1 with prob ≈1.
        use crate::card_rewards::RewardRarity;
        assert!(seq_a.contains(&RewardRarity::Common));
    }

    // ── advance_act_on_boss_kill — bead sts2-rs-7uzk3 ───────────────

    /// Build a CombatState in the post-boss-kill shape: `is_over =
    /// true`, `player_won = true`. Everything else stays at the
    /// default sentinels.
    fn combat_after_boss_win() -> CombatState {
        CombatState {
            is_over: true,
            player_won: true,
            ..CombatState::default()
        }
    }

    /// Seed the run-side current room to Boss so the guard passes.
    fn enter_boss_room(rm: &mut RunManager) {
        rm.run_state
            .enter_room(crate::runstate::Room::new(crate::runstate::RoomType::Boss));
    }

    #[test]
    fn advance_act_on_boss_kill_advances_and_regens_map() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        assert_eq!(rm.run_state.act_index, 1, "default act = 1");
        let map = rm
            .advance_act_on_boss_kill(&combat_after_boss_win(), 0)
            .expect("guards pass → Some(map)");
        assert_eq!(rm.run_state.act_index, 2, "act 1 → 2");
        assert!(map.start.is_some(), "regenerated map has a start node");
        assert!(map.boss.is_some(), "regenerated map has a boss node");
    }

    #[test]
    fn advance_act_on_boss_kill_act_2_to_act_3() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 2;
        enter_boss_room(&mut rm);
        let map = rm
            .advance_act_on_boss_kill(&combat_after_boss_win(), 0)
            .expect("guards pass");
        assert_eq!(rm.run_state.act_index, 3);
        assert!(map.start.is_some());
    }

    #[test]
    fn advance_act_on_boss_kill_returns_none_at_act_3() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        enter_boss_room(&mut rm);
        let result = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert!(result.is_none(), "act 3 → final-boss handling in 8i1kn");
        assert_eq!(rm.run_state.act_index, 3, "act_index unchanged");
    }

    #[test]
    fn advance_act_on_boss_kill_returns_none_when_combat_not_over() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        let combat = CombatState {
            is_over: false,
            player_won: true,
            ..CombatState::default()
        };
        let result = rm.advance_act_on_boss_kill(&combat, 0);
        assert!(result.is_none(), "is_over=false blocks advance");
        assert_eq!(rm.run_state.act_index, 1);
    }

    #[test]
    fn advance_act_on_boss_kill_returns_none_when_player_lost() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        let combat = CombatState {
            is_over: true,
            player_won: false,
            ..CombatState::default()
        };
        let result = rm.advance_act_on_boss_kill(&combat, 0);
        assert!(result.is_none(), "player_won=false blocks advance");
        assert_eq!(rm.run_state.act_index, 1);
    }

    #[test]
    fn advance_act_on_boss_kill_returns_none_when_not_boss_room() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.enter_room(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        let result = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert!(result.is_none(), "Monster room blocks advance");
        assert_eq!(rm.run_state.act_index, 1);
    }

    #[test]
    fn advance_act_on_boss_kill_returns_none_when_no_current_room() {
        // Fresh RunManager has no current_room set.
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        assert!(rm.run_state.current_room.is_none());
        let result = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert!(result.is_none(), "no current_room blocks advance");
        assert_eq!(rm.run_state.act_index, 1);
    }

    #[test]
    fn advance_act_on_boss_kill_fires_after_act_entered_hook() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_after_act_entered, AfterActEnteredRunFn};
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

        static FIRED: AtomicUsize = AtomicUsize::new(0);
        static LAST_ACT: AtomicI32 = AtomicI32::new(0);
        fn listener(rs: &mut RunState, act_index: u8) -> EffectResult {
            // Ownership gate — without this, every sibling test that
            // fires `dispatch_after_act_entered` (act-advance flows,
            // map-regen tests, …) increments our COUNTER and races
            // the baseline+1 assertion.
            if !rs.relics.contains(&crate::RelicId::LavaRock) {
                return EffectResult::NotImplemented;
            }
            FIRED.fetch_add(1, Ordering::SeqCst);
            LAST_ACT.store(i32::from(act_index), Ordering::SeqCst);
            EffectResult::Resolved
        }
        register_after_act_entered(crate::RelicId::LavaRock, listener as AfterActEnteredRunFn);

        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.relics.push(crate::RelicId::LavaRock);
        enter_boss_room(&mut rm);
        let baseline = FIRED.load(Ordering::SeqCst);
        let _ = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert!(
            FIRED.load(Ordering::SeqCst) > baseline,
            "after_act_entered listener fired"
        );
        assert_eq!(
            LAST_ACT.load(Ordering::SeqCst),
            2,
            "listener received post-advance act_index"
        );
    }

    // ── carry_to_next_act — bead sts2-rs-oo78v ──────────────────────

    #[test]
    fn carry_to_next_act_preserves_run_persistent_state() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        // Seed run-persistent surfaces with non-default sentinel values
        // so we can assert they're untouched by carry_to_next_act.
        rm.run_state.current_hp = 42;
        rm.run_state.max_hp = 64;
        rm.run_state.gold = 137;
        rm.run_state.relics.push(RelicId::Akabeko);
        rm.run_state.relic_counters.insert(RelicId::Akabeko, 3);
        let mut card = crate::cards::Card::pod_defaults();
        card.card_id = crate::cards::CardId::DefendIronclad;
        rm.run_state.master_deck.push(card);
        let deck_before = rm.run_state.master_deck.clone();
        let relics_before = rm.run_state.relics.clone();
        let counters_before = rm.run_state.relic_counters.clone();

        rm.carry_to_next_act();

        assert_eq!(rm.run_state.current_hp, 42);
        assert_eq!(rm.run_state.max_hp, 64);
        assert_eq!(rm.run_state.gold, 137);
        assert_eq!(rm.run_state.master_deck, deck_before);
        assert_eq!(rm.run_state.relics, relics_before);
        assert_eq!(rm.run_state.relic_counters, counters_before);
    }

    #[test]
    fn carry_to_next_act_clears_combat_slot() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        rm.combat = Some(CombatState::default());
        assert!(rm.combat.is_some());
        rm.carry_to_next_act();
        assert!(rm.combat.is_none(), "combat-only state cleared");
    }

    #[test]
    fn carry_to_next_act_clears_current_room() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        assert!(rm.run_state.current_room.is_some());
        rm.carry_to_next_act();
        assert!(
            rm.run_state.current_room.is_none(),
            "boss room cleared; next-act start node landed by map driver"
        );
    }

    #[test]
    fn carry_to_next_act_resets_unknown_map_point_odds() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        let base_snapshot = rm.run_state.unknown_map_point_odds.clone();
        // Mutate `current` away from base via the public field so the
        // reset_to_base call has an observable effect.
        for odds in rm.run_state.unknown_map_point_odds.current.values_mut() {
            *odds += 99.0;
        }
        assert_ne!(
            rm.run_state.unknown_map_point_odds, base_snapshot,
            "mutation made odds drift from base"
        );
        rm.carry_to_next_act();
        assert_eq!(
            rm.run_state.unknown_map_point_odds, base_snapshot,
            "carry_to_next_act restored odds to base via reset_to_base"
        );
    }

    #[test]
    fn advance_act_on_boss_kill_clears_combat_and_current_room() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        rm.combat = Some(CombatState::default());
        let _ = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        // After act transition, combat slot is cleared and current_room
        // is None (waiting for the new-act map driver to place the
        // player on the start node).
        assert!(rm.combat.is_none(), "combat cleared post-act");
        assert!(
            rm.run_state.current_room.is_none(),
            "current_room cleared post-act"
        );
    }

    #[test]
    fn advance_act_on_boss_kill_heals_player_to_full_between_acts() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        // Arrive at the act boss badly hurt.
        rm.run_state.current_hp = 25;
        let max = rm.run_state.max_hp;
        let _ = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert_eq!(
            rm.run_state.current_hp, max,
            "entering the next act's Ancient event heals to full at base ascension"
        );
    }

    #[test]
    fn advance_act_on_boss_kill_weary_traveler_heals_80pct() {
        // A2 WearyTraveler run: only 80% of missing HP recovers between acts.
        let mut rm = RunManager::with_ascension(11, CharacterId::Ironclad, 2);
        enter_boss_room(&mut rm);
        rm.run_state.max_hp = 80;
        rm.run_state.current_hp = 30; // missing 50 → +floor(40) → 70.
        let _ = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 2);
        assert_eq!(rm.run_state.current_hp, 70);
    }

    #[test]
    fn with_ascension_weary_traveler_starts_run_at_80pct_hp() {
        // A2 Neow zeroes HP then heals 0.8*MaxHp → run begins at 80%.
        let base = RunManager::new(1, CharacterId::Ironclad);
        let max = base.run_state.max_hp;
        let a2 = RunManager::with_ascension(1, CharacterId::Ironclad, 2);
        assert_eq!(
            a2.run_state.current_hp,
            (f64::from(max) * 0.8).floor() as i32,
            "A2 starts at 80% max HP"
        );
        // Base ascension still starts at full.
        assert_eq!(base.run_state.current_hp, max);
    }

    #[test]
    fn advance_act_on_boss_kill_preserves_deck_and_relics() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        enter_boss_room(&mut rm);
        let mut card = crate::cards::Card::pod_defaults();
        card.card_id = crate::cards::CardId::DefendIronclad;
        rm.run_state.master_deck.push(card);
        rm.run_state.relics.push(RelicId::Akabeko);
        let deck_before = rm.run_state.master_deck.clone();
        let relics_before = rm.run_state.relics.clone();
        let _ = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert_eq!(rm.run_state.master_deck, deck_before);
        assert_eq!(rm.run_state.relics, relics_before);
    }

    #[test]
    fn advance_act_on_boss_kill_is_deterministic_under_same_seed() {
        let build = || {
            let mut rm = RunManager::new(99, CharacterId::Ironclad);
            // Reset the RNG bundle to a clean seed so the rewards
            // stream draws from the CharacterStarter don't desync.
            rm.run_state.rng = crate::run_rng_set::RunRngSet::new(99);
            enter_boss_room(&mut rm);
            rm
        };
        let mut rm_a = build();
        let mut rm_b = build();
        let map_a = rm_a
            .advance_act_on_boss_kill(&combat_after_boss_win(), 0)
            .expect("guards pass");
        let map_b = rm_b
            .advance_act_on_boss_kill(&combat_after_boss_win(), 0)
            .expect("guards pass");
        assert_eq!(map_a.points.len(), map_b.points.len());
        assert_eq!(map_a.start, map_b.start);
        assert_eq!(map_a.boss, map_b.boss);
        // Spot-check a few points are byte-identical.
        for (a, b) in map_a.points.iter().zip(map_b.points.iter()) {
            assert_eq!(a.coord, b.coord);
            assert_eq!(a.point_type, b.point_type);
            assert_eq!(a.children, b.children);
        }
    }

    // ── finish_run_on_final_boss_kill — bead sts2-rs-8i1kn ──────────

    #[test]
    fn finish_run_on_final_boss_kill_sets_terminal_flags_at_act_3() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        enter_boss_room(&mut rm);
        assert!(!rm.run_state.is_over, "run starts in-progress");
        assert!(!rm.run_state.player_won);
        assert_ne!(rm.phase(), Phase::RunOver);

        let finished = rm.finish_run_on_final_boss_kill(&combat_after_boss_win());
        assert!(finished, "act 3 boss-win → run terminates");
        assert!(rm.run_state.is_over);
        assert!(rm.run_state.player_won);
        assert_eq!(rm.phase(), Phase::RunOver);
        assert!(rm.is_over());
    }

    #[test]
    fn finish_run_on_final_boss_kill_no_op_at_act_1_or_2() {
        for act in [1u8, 2u8] {
            let mut rm = RunManager::new(7, CharacterId::Ironclad);
            rm.run_state.act_index = act;
            enter_boss_room(&mut rm);
            let finished = rm.finish_run_on_final_boss_kill(&combat_after_boss_win());
            assert!(
                !finished,
                "act {act} → advance_act_on_boss_kill handles it, not 8i1kn"
            );
            assert!(!rm.run_state.is_over);
            assert!(!rm.run_state.player_won);
            assert_ne!(rm.phase(), Phase::RunOver);
        }
    }

    #[test]
    fn finish_run_on_final_boss_kill_no_op_when_combat_not_over() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        enter_boss_room(&mut rm);
        let combat = CombatState {
            is_over: false,
            player_won: true,
            ..CombatState::default()
        };
        assert!(!rm.finish_run_on_final_boss_kill(&combat));
        assert!(!rm.run_state.is_over);
    }

    #[test]
    fn finish_run_on_final_boss_kill_no_op_when_player_lost() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        enter_boss_room(&mut rm);
        let combat = CombatState {
            is_over: true,
            player_won: false,
            ..CombatState::default()
        };
        assert!(!rm.finish_run_on_final_boss_kill(&combat));
        assert!(!rm.run_state.is_over);
        assert!(!rm.run_state.player_won);
    }

    #[test]
    fn finish_run_on_final_boss_kill_no_op_when_not_boss_room() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        rm.run_state.enter_room(crate::runstate::Room::new(
            crate::runstate::RoomType::Monster,
        ));
        assert!(!rm.finish_run_on_final_boss_kill(&combat_after_boss_win()));
        assert!(!rm.run_state.is_over);
    }

    #[test]
    fn finish_run_on_final_boss_kill_no_op_when_no_current_room() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        assert!(rm.run_state.current_room.is_none());
        assert!(!rm.finish_run_on_final_boss_kill(&combat_after_boss_win()));
        assert!(!rm.run_state.is_over);
    }

    #[test]
    fn finish_run_on_final_boss_kill_pairs_with_advance_act_on_boss_kill() {
        // The two methods partition the act-boss-clear space: act 1/2
        // → advance_act_on_boss_kill returns Some(map); act 3 →
        // finish_run_on_final_boss_kill returns true. Verify both
        // sides of the partition at act 3.
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.run_state.act_index = 3;
        enter_boss_room(&mut rm);
        // act 3 boss-win → advance_act_on_boss_kill is a no-op (None)
        // since the final-boss terminal lives in 8i1kn, not 7uzk3.
        let advance = rm.advance_act_on_boss_kill(&combat_after_boss_win(), 0);
        assert!(advance.is_none(), "act 3 → advance returns None");
        assert_eq!(rm.run_state.act_index, 3, "act_index unchanged");
        // …and finish_run_on_final_boss_kill picks up the slack.
        let finished = rm.finish_run_on_final_boss_kill(&combat_after_boss_win());
        assert!(finished, "act 3 → finish_run_on_final_boss_kill terminates");
    }

    // ── enter_rest_site / do_rest_site_action — bead sts2-rs-76mdy ──

    #[test]
    fn enter_rest_site_transitions_phase_and_offers_base_options() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        let options = rm.enter_rest_site();
        assert_eq!(rm.phase(), Phase::RestSite);
        // Base option list: Rest + Smith. Channel listeners may add
        // more, but the two canonical entries always lead.
        assert!(options
            .iter()
            .any(|o| matches!(o, crate::runstate::RestSiteOption::Rest)));
        assert!(options
            .iter()
            .any(|o| matches!(o, crate::runstate::RestSiteOption::Smith { .. })));
    }

    #[test]
    fn do_rest_site_action_rest_heals_and_returns_to_map_choice() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        // Bring HP below max so the heal has room to bind.
        rm.run_state.current_hp = 10;
        let options = rm.enter_rest_site();
        let rest = options
            .into_iter()
            .find(|o| matches!(o, crate::runstate::RestSiteOption::Rest))
            .expect("Rest offered");
        let outcome = rm.do_rest_site_action(rest);
        assert!(matches!(
            outcome,
            crate::runstate::RestSiteActionOutcome::Rested { healed } if healed > 0
        ));
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn do_rest_site_action_rest_grants_queued_heal_rewards_before_the_map() {
        // A rest-heal reward (Tiny Mailbox's potions, queued on
        // `pending_rewards` by `rest_site_heal`) must reach the belt while
        // leaving the rest site, not at the next combat's reward drain
        // (act23 probe Defect:1018 map/state/potions).
        use crate::runstate::{PotionReward, Reward};
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(drain_test_callbacks());
        rm.run_state.current_hp = 10;
        let options = rm.enter_rest_site();
        let rest = options
            .into_iter()
            .find(|o| matches!(o, crate::runstate::RestSiteOption::Rest))
            .expect("Rest offered");
        rm.run_state
            .pending_rewards
            .push(Reward::Potion(PotionReward::with_kind(
                crate::potions::PotionKind::EnergyPotion,
            )));
        let _ = rm.do_rest_site_action(rest);
        assert_eq!(
            rm.run_state.potions,
            vec![crate::potions::PotionKind::EnergyPotion]
        );
        assert!(rm.run_state.pending_rewards.is_empty());
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    /// A Dream Catcher rest-heal card reward is C#
    /// `CardReward(CardCreationOptions.ForRoom(player, Monster), 3)`
    /// (`DreamCatcher.cs:22`): an `Encounter`-source roll with
    /// RegularEncounter odds (pity, upgrade roll), i.e. the
    /// `roll_hook_card_reward` roller, not the base-odds non-combat one.
    #[test]
    fn rest_heal_for_room_card_reward_rolls_with_encounter_odds() {
        use crate::runstate::{CardReward, Reward, RoomType};
        fn hook(_rs: &mut RunState, room: RoomType) -> CardReward {
            assert_eq!(room, RoomType::Monster);
            CardReward::from_options(vec![crate::cards::CardId::Anger; 3])
        }
        fn noncombat(_rs: &mut RunState) -> Vec<crate::cards::CardId> {
            vec![crate::cards::CardId::Bash; 3]
        }
        let mut callbacks = drain_test_callbacks();
        callbacks.roll_hook_card_reward = Some(hook);
        callbacks.generate_noncombat_card_reward_options = Some(noncombat);
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state.current_hp = 10;
        let options = rm.enter_rest_site();
        let rest = options
            .into_iter()
            .find(|o| matches!(o, crate::runstate::RestSiteOption::Rest))
            .expect("Rest offered");
        rm.run_state
            .pending_rewards
            .push(Reward::Card(CardReward::for_room(RoomType::Monster)));
        let _ = rm.do_rest_site_action(rest);
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(
            rm.card_reward_options(),
            &[crate::cards::CardId::Anger; 3][..]
        );
    }

    #[test]
    fn do_rest_site_action_disabled_is_a_no_op() {
        // Smith with `enabled: false` resolves to Disabled. C# ignores the
        // click on an unclickable option (`NRestSiteButton.cs:229`), so the
        // rest site stays open — it is not a free skip.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::RestSite;
        let outcome =
            rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: false });
        assert_eq!(outcome, crate::runstate::RestSiteActionOutcome::Disabled);
        assert_eq!(rm.phase(), Phase::RestSite);
    }

    #[test]
    fn do_rest_site_action_unsupported_variant_advances_phase() {
        // Deferred variants (Mend) surface as Unsupported but still
        // complete the rest-site visit — the engine doesn't strand the
        // run on a partially-ported handler.
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.phase = Phase::RestSite;
        let outcome = rm.do_rest_site_action(crate::runstate::RestSiteOption::Mend);
        assert_eq!(outcome, crate::runstate::RestSiteActionOutcome::Unsupported);
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn do_rest_site_action_smith_awaiting_choice_keeps_rest_site_phase() {
        // With ≥2 upgradable cards Smith opens a pending_choice; the
        // phase stays at RestSite until the caller resolves the
        // upgrade out-of-band.
        use crate::cards::{Card, CardId};
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        // Replace the deck with a known-upgradable trio so the
        // assertion doesn't depend on the starter-deck pull's upgrade
        // flags.
        rm.run_state.master_deck.clear();
        for id in [CardId::Bash, CardId::PommelStrike, CardId::Anger] {
            rm.run_state.master_deck.push(Card {
                card_id: id,
                upgraded: false,
                ..Card::pod_defaults()
            });
        }
        rm.enter_rest_site();
        let outcome =
            rm.do_rest_site_action(crate::runstate::RestSiteOption::Smith { enabled: true });
        assert_eq!(
            outcome,
            crate::runstate::RestSiteActionOutcome::SmithAwaitingChoice
        );
        assert_eq!(rm.phase(), Phase::RestSite);
        assert!(rm.run_state.pending_choice.is_some());
    }

    // ----- 2h627: Unknown-room resolver at room entry -----

    #[test]
    fn enter_room_for_point_concrete_types_map_directly() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        for (pt, rt) in [
            (
                crate::map::MapPointType::Monster,
                crate::runstate::RoomType::Monster,
            ),
            (
                crate::map::MapPointType::Elite,
                crate::runstate::RoomType::Elite,
            ),
            (
                crate::map::MapPointType::Boss,
                crate::runstate::RoomType::Boss,
            ),
            (
                crate::map::MapPointType::Shop,
                crate::runstate::RoomType::Shop,
            ),
            (
                crate::map::MapPointType::RestSite,
                crate::runstate::RoomType::RestSite,
            ),
            (
                crate::map::MapPointType::Treasure,
                crate::runstate::RoomType::Treasure,
            ),
            (
                crate::map::MapPointType::Ancient,
                crate::runstate::RoomType::Event,
            ),
        ] {
            let got = rm.enter_room_for_point(pt);
            assert_eq!(got, rt, "{pt:?} → {rt:?}");
            assert_eq!(
                rm.run_state.current_room.map(|r| r.room_type),
                Some(rt),
                "current_room mirrors entered type"
            );
        }
    }

    #[test]
    fn treasure_room_auto_resolves_shared_bag_relic_plus_gold() {
        // C# (BUG-016-patched headless) treasure flow: rarity float on the
        // treasure stream + SHARED-bag front pull + Rewards gold int +
        // direct obtain — no decision surface, straight back to the map.
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        let mut shared = std::collections::BTreeMap::new();
        shared.insert(
            crate::runstate::RelicRarity::Common,
            vec![RelicId::BurningBlood],
        );
        shared.insert(
            crate::runstate::RelicRarity::Uncommon,
            vec![RelicId::Nunchaku],
        );
        shared.insert(
            crate::runstate::RelicRarity::Rare,
            vec![RelicId::RoyalPoison],
        );
        rm.run_state.shared_relic_grab_bag_by_rarity = shared;
        let gold_before = rm.run_state.gold;
        let relics_before = rm.run_state.relics.len();
        assert_eq!(rm.resolve_treasure_room(), ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::MapChoice, "no decision surface");
        assert_eq!(
            rm.run_state.relics.len(),
            relics_before + 1,
            "chest relic granted directly"
        );
        assert!(rm.run_state.relic_rewards.is_empty());
        let gained = rm.run_state.gold - gold_before;
        assert!(
            (42..=52).contains(&gained),
            "chest gold {gained} in [42,52]"
        );
        // The granted relic is drained from the shared bag.
        let granted = *rm.run_state.relics.last().expect("relic granted");
        assert!(!rm
            .run_state
            .shared_relic_grab_bag_by_rarity
            .values()
            .any(|b| b.contains(&granted)));
    }

    /// v0.113.0: a chest costs TWO TreasureRoomRelics draws (the rarity
    /// roll, then the award's empty `StableShuffle` seeding a child Rng);
    /// earlier builds cost one. Whole-run sweep seeds P113044 (Defect,
    /// Fool) and P113045 (Ironclad) got the wrong rarity at the SECOND
    /// chest when Rust drew only once.
    #[test]
    fn treasure_room_draws_twice_from_its_stream_on_v0113_only() {
        for (version, draws) in [
            (crate::GameVersion::V0_111_0, 1),
            (crate::GameVersion::V0_113_0, 2),
        ] {
            let mut rm = RunManager::new(7, CharacterId::Ironclad);
            rm.run_state.game_version = version;
            let mut shared = std::collections::BTreeMap::new();
            for (rarity, relic) in [
                (crate::runstate::RelicRarity::Common, RelicId::BurningBlood),
                (crate::runstate::RelicRarity::Uncommon, RelicId::Nunchaku),
                (crate::runstate::RelicRarity::Rare, RelicId::RoyalPoison),
            ] {
                shared.insert(rarity, vec![relic]);
            }
            rm.run_state.shared_relic_grab_bag_by_rarity = shared;
            let before = rm.run_state.rng.treasure_room.counter();
            assert_eq!(rm.resolve_treasure_room(), ActionResult::Advanced);
            assert_eq!(
                rm.run_state.rng.treasure_room.counter() - before,
                draws,
                "{version:?}"
            );
        }
    }

    #[test]
    fn treasure_room_without_shared_bag_falls_back_to_legacy_phase() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        assert_eq!(rm.resolve_treasure_room(), ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::Treasure);
    }

    #[test]
    fn enter_room_for_point_unknown_resolves_via_roller() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        let got = rm.enter_room_for_point(crate::map::MapPointType::Unknown);
        // Resolver yields one of the candidate set
        // (Monster/Treasure/Shop/Event) — never `RoomType::Unknown`
        // (that's the engine-side catch-all) and never `Elite` (base
        // odds -1, no modifier-boost path lands today).
        assert!(
            matches!(
                got,
                crate::runstate::RoomType::Monster
                    | crate::runstate::RoomType::Treasure
                    | crate::runstate::RoomType::Shop
                    | crate::runstate::RoomType::Event
            ),
            "resolved RoomType must be in candidate set, got {got:?}"
        );
        assert_eq!(rm.run_state.current_room.map(|r| r.room_type), Some(got));
    }

    #[test]
    fn enter_room_for_point_unknown_is_deterministic_under_seed() {
        // Two RunManagers with the same seed and no listeners
        // registered into the modify_unknown_map_point_room_types
        // channel between them should yield the same resolved type.
        // (The channel registry is global, so we can't assert
        // listener-set neutrality from inside a unit test; this test
        // tolerates contamination as long as it's stable across the
        // two adjacent calls.)
        let mut a = RunManager::new(91, CharacterId::Ironclad);
        let mut b = RunManager::new(91, CharacterId::Ironclad);
        let ra = a.enter_room_for_point(crate::map::MapPointType::Unknown);
        let rb = b.enter_room_for_point(crate::map::MapPointType::Unknown);
        assert_eq!(ra, rb, "same seed → same resolved room type");
    }

    #[test]
    fn enter_room_for_point_sets_current_room_via_enter_room() {
        // `enter_room` is the channel that fires `after_room_entered`.
        // Sanity-check the dispatcher path lands the right RoomType
        // payload: no current_room beforehand, entry returns a definite
        // type, current_room mirrors it.
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        assert!(rm.run_state.current_room.is_none());
        let got = rm.enter_room_for_point(crate::map::MapPointType::Shop);
        assert_eq!(got, crate::runstate::RoomType::Shop);
        assert_eq!(
            rm.run_state.current_room.map(|r| r.room_type),
            Some(crate::runstate::RoomType::Shop)
        );
    }

    // ----- otj0g: initialize_run orchestration -----

    #[test]
    fn initialize_run_populates_grab_bag_and_generates_map() {
        let mut rm = RunManager::new(42, CharacterId::Ironclad);
        let common = vec![crate::RelicId::Anchor];
        let uncommon: Vec<crate::RelicId> = vec![];
        let boss: Vec<crate::RelicId> = vec![];
        let act_map = rm.initialize_run(common.clone(), uncommon, boss);
        assert_eq!(rm.run_state.relic_grab_bag, common);
        assert!(rm.run_state.relic_grab_bag_fallback.is_empty());
        assert!(rm.run_state.boss_relic_pool.is_empty());
        assert!(act_map.start.is_some(), "map has a start node");
        assert!(act_map.boss.is_some(), "map has a boss node");
    }

    #[test]
    fn initialize_run_is_deterministic_under_seed() {
        let mut a = RunManager::new(91, CharacterId::Ironclad);
        let mut b = RunManager::new(91, CharacterId::Ironclad);
        let ma = a.initialize_run(Vec::new(), Vec::new(), Vec::new());
        let mb = b.initialize_run(Vec::new(), Vec::new(), Vec::new());
        // Map RNG is seeded from the master seed; same input → same map.
        assert_eq!(ma.start, mb.start);
        assert_eq!(ma.boss, mb.boss);
        assert_eq!(
            ma.points.iter().map(|p| p.point_type).collect::<Vec<_>>(),
            mb.points.iter().map(|p| p.point_type).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn initialize_run_fires_after_act_entered_with_starting_act_index() {
        use crate::card_effects::EffectResult;
        use crate::run_effects::{register_after_act_entered, AfterActEnteredRunFn};
        use std::sync::atomic::{AtomicU8, Ordering};
        static OBSERVED: AtomicU8 = AtomicU8::new(0);
        OBSERVED.store(0, Ordering::SeqCst);
        fn listener(_rs: &mut RunState, act_index: u8) -> EffectResult {
            OBSERVED.store(act_index, Ordering::SeqCst);
            EffectResult::Resolved
        }
        register_after_act_entered(crate::RelicId::LavaRock, listener as AfterActEnteredRunFn);

        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        // Ensure LavaRock is in the owner set so the listener actually
        // fires (the dispatcher only invokes listeners whose owner is
        // owned by the run).
        if !rm.run_state.relics.contains(&crate::RelicId::LavaRock) {
            rm.run_state.relics.push(crate::RelicId::LavaRock);
        }
        let starting_act = rm.run_state.act_index;
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        assert_eq!(
            OBSERVED.load(Ordering::SeqCst),
            starting_act,
            "after_act_entered fired with starting act_index"
        );
    }

    #[test]
    fn initialize_run_preserves_ascension_effects_from_constructor() {
        // Construction at asc=10 should set has_double_boss; initialize_run
        // must NOT clobber it (ascension effects are NOT re-applied here).
        let mut rm = RunManager::with_ascension(7, CharacterId::Ironclad, 10);
        assert!(rm.run_state.has_double_boss, "asc 10 → double boss at ctor");
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        assert!(
            rm.run_state.has_double_boss,
            "initialize_run preserves has_double_boss"
        );
    }

    // ----- wk1t6: _generate_rooms event_ids shuffle -----

    #[test]
    fn initialize_run_shuffles_event_ids_into_per_act_mirror() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        assert!(
            !rm.run_state.rooms_generated,
            "rooms_generated=false on a fresh RunState"
        );
        for act in &rm.run_state.acts {
            assert!(
                act.event_ids_shuffled.is_empty(),
                "fresh act has empty event_ids_shuffled"
            );
        }
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        assert!(rm.run_state.rooms_generated);
        for act in &rm.run_state.acts {
            assert_eq!(
                act.event_ids_shuffled.len(),
                act.event_ids.len(),
                "shuffle preserves length"
            );
            // Same multiset of event IDs (shuffle is a permutation).
            let mut got = act.event_ids_shuffled.clone();
            let mut want: Vec<&'static str> = act.event_ids.to_vec();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "shuffle preserves multiset");
            assert_eq!(act.events_visited, 0, "events_visited reset to 0");
        }
    }

    /// v0.113.0: the `!rooms_generated` fallback must shuffle the same
    /// version-aware `own ++ shared` pools as `run_room_gen` (PR #1319
    /// review) -- not the legacy static `acts.rs` lists, which lack every
    /// v0.113-only event (MuseumOfTorture, ShrineOfTheWarlord, ...).
    #[test]
    fn initialize_run_fallback_uses_v0113_event_pools() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad)
            .with_game_version(crate::GameVersion::V0_113_0);
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        for (i, act) in rm.run_state.acts.iter().enumerate() {
            let mut got = act.event_ids_shuffled.clone();
            let mut want = crate::run_room_gen::act_event_pool_for(
                crate::GameVersion::V0_113_0,
                rm.run_state.act1,
                i,
            );
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "act {} pool", i + 1);
        }
        assert!(rm.run_state.acts[1]
            .event_ids_shuffled
            .contains(&"MuseumOfTorture"));
        assert!(rm.run_state.acts[2]
            .event_ids_shuffled
            .contains(&"ShrineOfTheWarlord"));
    }

    #[test]
    fn initialize_run_shuffle_is_deterministic_under_seed() {
        let mut a = RunManager::new(91, CharacterId::Ironclad);
        let mut b = RunManager::new(91, CharacterId::Ironclad);
        let _ = a.initialize_run(Vec::new(), Vec::new(), Vec::new());
        let _ = b.initialize_run(Vec::new(), Vec::new(), Vec::new());
        for (act_a, act_b) in a.run_state.acts.iter().zip(b.run_state.acts.iter()) {
            assert_eq!(
                act_a.event_ids_shuffled, act_b.event_ids_shuffled,
                "same seed → same shuffled order"
            );
        }
    }

    #[test]
    fn initialize_run_event_shuffle_is_idempotent_under_rooms_generated_guard() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        let first: Vec<Vec<&'static str>> = rm
            .run_state
            .acts
            .iter()
            .map(|a| a.event_ids_shuffled.clone())
            .collect();
        // Simulate per-run mutable progress on events_visited; a
        // second initialize_run must NOT re-shuffle or zero
        // events_visited (the rooms_generated guard short-circuits).
        for act in &mut rm.run_state.acts {
            act.events_visited = 5;
        }
        let _ = rm.initialize_run(Vec::new(), Vec::new(), Vec::new());
        for (act, prev) in rm.run_state.acts.iter().zip(first.iter()) {
            assert_eq!(
                act.event_ids_shuffled, *prev,
                "shuffle untouched on re-init"
            );
            assert_eq!(act.events_visited, 5, "events_visited preserved on re-init");
        }
    }

    // -----------------------------------------------------------------
    // P10/sts2-rs-1jg54 — PAELS_WING sacrifice card reward → relic
    // every 2 sacrifices. Counter lives on RunState::pael_state.
    // -----------------------------------------------------------------

    #[test]
    fn paels_wing_sacrifice_action_only_surfaces_when_relic_owned() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        rm.phase = Phase::CardReward;
        rm.card_reward_options = vec![crate::cards::CardId::StrikeIronclad];
        // No PAELS_WING yet → no SacrificeCardReward in the menu.
        let acts = rm.get_available_actions();
        assert!(
            !acts.contains(&RunAction::SacrificeCardReward),
            "without PAELS_WING the sacrifice action must not surface"
        );
        // Give the relic → now it surfaces.
        rm.run_state.relics.push(RelicId::PaelsWing);
        let acts = rm.get_available_actions();
        assert!(
            acts.contains(&RunAction::SacrificeCardReward),
            "with PAELS_WING the sacrifice action surfaces in CardReward"
        );
    }

    #[test]
    fn paels_wing_sacrifice_every_second_pulls_relic_from_grab_bag() {
        let mut rm = RunManager::new(23, CharacterId::Ironclad);
        rm.phase = Phase::CardReward;
        rm.run_state.relics.push(RelicId::PaelsWing);
        // Seed a deterministic grab-bag — two common relics ready to
        // pop. The pop walks the common bucket first, so the order
        // observed here is the insertion order.
        rm.run_state.relic_grab_bag_by_rarity.insert(
            crate::RelicRarity::Common,
            vec![RelicId::Anchor, RelicId::BronzeScales],
        );
        let owned_at_start = rm.run_state.relics.len();
        // First sacrifice — counter goes 0→1, not divisible by 2; no
        // relic pull.
        rm.card_reward_options = vec![crate::cards::CardId::StrikeIronclad];
        assert_eq!(
            rm.take_action(RunAction::SacrificeCardReward),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.run_state.relics.len(),
            owned_at_start,
            "no relic on sac #1"
        );
        // Second sacrifice — counter goes 1→2; relic pulled.
        rm.phase = Phase::CardReward;
        rm.card_reward_options = vec![crate::cards::CardId::StrikeIronclad];
        assert_eq!(
            rm.take_action(RunAction::SacrificeCardReward),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.run_state.relics.len(),
            owned_at_start + 1,
            "relic pulled on sac #2"
        );
        // The added relic must be one of the seeded grab-bag entries
        // (and equal `last_obtained_relic`).
        let last = rm.run_state.last_obtained_relic.unwrap();
        assert!(
            matches!(last, RelicId::Anchor | RelicId::BronzeScales),
            "last_obtained_relic is one of the seeded grab-bag entries"
        );
    }

    #[test]
    fn paels_wing_sacrifice_clears_card_reward_options() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.phase = Phase::CardReward;
        rm.run_state.relics.push(RelicId::PaelsWing);
        rm.card_reward_options = vec![
            crate::cards::CardId::StrikeIronclad,
            crate::cards::CardId::DefendIronclad,
        ];
        let _ = rm.take_action(RunAction::SacrificeCardReward);
        assert!(
            rm.card_reward_options.is_empty(),
            "sacrifice consumes the offered cards"
        );
    }

    #[test]
    fn paels_wing_sacrifice_without_offered_cards_is_invalid() {
        let mut rm = RunManager::new(7, CharacterId::Ironclad);
        rm.phase = Phase::CardReward;
        rm.run_state.relics.push(RelicId::PaelsWing);
        // No card_reward_options set up.
        let r = rm.take_action(RunAction::SacrificeCardReward);
        assert_eq!(r, ActionResult::InvalidForPhase);
    }

    #[test]
    fn initialize_run_shuffle_uses_up_front_stream_not_map_stream() {
        // Determinism guarantee separate from map gen: shuffling
        // pulls from `rng.up_front` (per Python pin). To verify the
        // shuffle isn't accidentally bound to the map stream, two
        // runs with the same seed but differing map state should
        // still yield the same event order. We exercise this by
        // pre-rolling the map RNG between the two runs.
        let mut a = RunManager::new(13, CharacterId::Ironclad);
        let mut b = RunManager::new(13, CharacterId::Ironclad);
        // Burn some map RNG on `b` only. up_front must be untouched.
        let _ = b.run_state.rng.map_rng(0).next_float(1.0);
        let _ = b.run_state.rng.map_rng(0).next_float(1.0);
        let _ = a.initialize_run(Vec::new(), Vec::new(), Vec::new());
        let _ = b.initialize_run(Vec::new(), Vec::new(), Vec::new());
        for (act_a, act_b) in a.run_state.acts.iter().zip(b.run_state.acts.iter()) {
            assert_eq!(
                act_a.event_ids_shuffled, act_b.event_ids_shuffled,
                "shuffle isolated to up_front stream — map-stream churn doesn't affect it"
            );
        }
    }

    // ── Event→combat bridge routing (bead `sts2-rs-ck9z6`, GH #166) ──────
    //
    // These tests drive the engine-side routing (do_event_choice enters
    // Phase::Combat when an event handler stages `event_combat`;
    // exit_combat_and_transition resumes / grants the victory reward) with
    // lightweight test callbacks. The real content callbacks + the actual
    // BattleFriend fight are covered in sts2-content; the timer itself is
    // covered in `combat_loop::tests::battleworn_dummy_time_limit_expires_and_flees`.

    use crate::events::{BattlewornDummySetting, EventCombatRequest, EventEncounter, EventId};

    /// `resolve_event_at` test double: stages a resuming BattlewornDummy
    /// (Setting1) fight, leaving the event open (NOT finished).
    fn resolve_stages_resuming_dummy(rs: &mut RunState, _idx: usize) -> bool {
        rs.event_combat = Some(EventCombatRequest::resuming(
            EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting1),
            EventId::BattlewornDummy,
        ));
        true
    }

    /// `resolve_event_at` test double: stages a no-resume MysteriousKnight
    /// fight whose victory reward is a gold grant (a card reward would need
    /// a roller callback; gold keeps the assertion simple).
    fn resolve_stages_no_resume_knight(rs: &mut RunState, _idx: usize) -> bool {
        rs.event_combat = Some(EventCombatRequest::no_resume(
            EventEncounter::MysteriousKnight,
            EventId::TheLanternKey,
            vec![crate::runstate::Reward::Gold { amount: 0 }],
        ));
        true
    }

    /// `build_event_combat` test double: returns a trivially-resolvable
    /// combat (no enemies → already winnable). The routing tests mark the
    /// outcome by mutating `rm.combat` directly before calling
    /// `exit_combat_and_transition`, so the combat's internals don't matter.
    fn build_trivial_combat(rs: &mut RunState, _req: &EventCombatRequest) -> CombatState {
        CombatState {
            run_rng: rs.rng.clone(),
            ..CombatState::default()
        }
    }

    /// `resume_event_after_combat` test double: on a clean victory, grant a
    /// 7-gold marker so the test can observe that resume ran with the right
    /// `clean_victory` flag.
    fn resume_grants_marker_gold(
        rs: &mut RunState,
        encounter: &EventEncounter,
        clean_victory: bool,
    ) {
        assert!(matches!(
            encounter,
            EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting1)
        ));
        if clean_victory {
            rs.gain_gold(7);
        }
    }

    fn bridge_callbacks(resolve: fn(&mut RunState, usize) -> bool) -> ContentCallbacks {
        ContentCallbacks {
            resolve_event_at: Some(resolve),
            build_event_combat: Some(build_trivial_combat),
            resume_event_after_combat: Some(resume_grants_marker_gold),
            ..ContentCallbacks::default()
        }
    }

    #[test]
    fn event_choice_staging_combat_enters_combat_phase() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(bridge_callbacks(resolve_stages_resuming_dummy));
        rm.run_state.enter_event_room(EventId::BattlewornDummy);
        rm.set_phase(Phase::Event);

        let result = rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::Combat, "staged fight enters combat");
        assert!(rm.combat.is_some(), "combat built");
        assert!(
            rm.run_state.event_combat.is_some(),
            "request stays set across the fight for the resume path"
        );
        assert_eq!(
            rm.run_state.current_event,
            Some(EventId::BattlewornDummy),
            "parent event stays open across the nested combat"
        );
    }

    #[test]
    fn resuming_combat_victory_grants_reward_and_returns_to_map() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(bridge_callbacks(resolve_stages_resuming_dummy));
        rm.run_state.enter_event_room(EventId::BattlewornDummy);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;
        rm.take_action(RunAction::EventChoice { idx: 0 });

        // Simulate a clean victory and resolve the fight.
        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = true;
        combat.is_over = true;
        combat.event_combat_timed_out = false;
        let result = rm.exit_combat_and_transition();

        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.run_state.gold, gold_before + 7, "resume granted reward");
        assert!(rm.run_state.event_combat.is_none(), "request cleared");
        assert!(rm.run_state.current_event.is_none(), "event closed");
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    #[test]
    fn resuming_combat_timeout_grants_no_reward() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(bridge_callbacks(resolve_stages_resuming_dummy));
        rm.run_state.enter_event_room(EventId::BattlewornDummy);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;
        rm.take_action(RunAction::EventChoice { idx: 0 });

        // Timed-out dummy: player_won (it fled) BUT event_combat_timed_out.
        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = true;
        combat.is_over = true;
        combat.event_combat_timed_out = true;
        rm.exit_combat_and_transition();

        assert_eq!(
            rm.run_state.gold, gold_before,
            "RanOutOfTime grants no reward"
        );
        assert!(rm.run_state.event_combat.is_none());
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    /// `Rewards` draws a Battleworn fight's room extras cost on resume: a
    /// Heist gold-back on the dummy fight, resolved under `version`.
    fn battleworn_extra_gold_rewards_draws(version: crate::GameVersion, timed_out: bool) -> u32 {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(bridge_callbacks(resolve_stages_resuming_dummy));
        rm.run_state.game_version = version;
        rm.run_state.enter_event_room(EventId::BattlewornDummy);
        rm.set_phase(Phase::Event);
        rm.take_action(RunAction::EventChoice { idx: 0 });
        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = true;
        combat.is_over = true;
        combat.event_combat_timed_out = timed_out;
        combat.heist_recovered_gold = 42;
        let before = rm.run_state.rng.rewards.counter();
        rm.exit_combat_and_transition();
        rm.run_state.rng.rewards.counter() - before
    }

    /// v0.111.0 `BattlewornDummy.Resume` offers `combatRoom.ExtraRewards`
    /// through `RewardsCmd.OfferCustom` (`BattlewornDummy.cs:110-116`), whose
    /// `GenerateWithoutOffering` populates each reward
    /// (`RewardsSet.cs:135-138`): a fixed `GoldReward` still reads
    /// `Rewards.NextInt(min, max + 1)`. v0.107.1 never offers the extras, and
    /// a timed-out dummy returns before any reward. Parity seed Regent 6104
    /// v0.111.0 (`rng.rewards` one behind after the dummy).
    #[test]
    fn battleworn_extra_gold_reward_populates_on_the_rewards_stream_v0111() {
        assert_eq!(
            battleworn_extra_gold_rewards_draws(crate::GameVersion::V0_111_0, false),
            1
        );
        assert_eq!(
            battleworn_extra_gold_rewards_draws(crate::GameVersion::V0_111_0, true),
            0
        );
        assert_eq!(
            battleworn_extra_gold_rewards_draws(crate::GameVersion::V0_107_1, false),
            0
        );
    }

    /// `build_event_combat` test double: a fight that is already won when it
    /// is built, like the BattlewornDummy that died before the player's first
    /// decision on Ironclad A0 seed 132,010,135.
    fn build_combat_won_at_entry(rs: &mut RunState, _req: &EventCombatRequest) -> CombatState {
        CombatState {
            run_rng: rs.rng.clone(),
            is_over: true,
            player_won: true,
            ..CombatState::default()
        }
    }

    #[test]
    fn event_combat_won_at_entry_resumes_instead_of_stalling() {
        let mut rm =
            RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(ContentCallbacks {
                build_event_combat: Some(build_combat_won_at_entry),
                ..bridge_callbacks(resolve_stages_resuming_dummy)
            });
        rm.run_state.enter_event_room(EventId::BattlewornDummy);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;

        let result = rm.take_action(RunAction::EventChoice { idx: 0 });

        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.phase(),
            Phase::MapChoice,
            "the won fight is settled, not left open"
        );
        assert!(
            !rm.get_available_actions().is_empty(),
            "no empty action list"
        );
        assert_eq!(
            rm.run_state.gold,
            gold_before + 7,
            "resume granted the reward"
        );
        assert!(rm.run_state.event_combat.is_none(), "request cleared");
    }

    #[test]
    fn event_combat_player_death_ends_run() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(bridge_callbacks(resolve_stages_no_resume_knight));
        rm.run_state.enter_event_room(EventId::TheLanternKey);
        rm.set_phase(Phase::Event);
        rm.take_action(RunAction::EventChoice { idx: 0 });

        // The knight kills the player.
        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = false;
        combat.is_over = true;
        let result = rm.exit_combat_and_transition();

        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(rm.phase(), Phase::RunOver, "death in event combat ends run");
        assert!(!rm.run_state.player_won);
    }

    /// `resolve_event_at` test double: stages DenseVegetation's no-resume
    /// Wriggler fight (no extra rewards), as its page-1 FIGHT option does.
    fn resolve_stages_dense_vegetation(rs: &mut RunState, _idx: usize) -> bool {
        rs.event_combat = Some(EventCombatRequest::no_resume(
            EventEncounter::DenseVegetation,
            EventId::DenseVegetation,
            Vec::new(),
        ));
        true
    }

    /// `apply_combat_gold_and_potion` test double: grants a 13-gold marker
    /// and records the room type it was asked for in the gold's thousands
    /// (Monster → +1000), so a test can see both that it ran and for which
    /// room.
    fn apply_marker_gold(rs: &mut RunState, room_type: crate::runstate::RoomType) -> bool {
        let room_marker = if room_type == crate::runstate::RoomType::Monster {
            1000
        } else {
            0
        };
        rs.gain_gold(13 + room_marker);
        false
    }

    fn dense_vegetation_callbacks(resolve: fn(&mut RunState, usize) -> bool) -> ContentCallbacks {
        ContentCallbacks {
            apply_combat_gold_and_potion: Some(apply_marker_gold),
            generate_card_reward_options: drain_test_callbacks().generate_card_reward_options,
            ..bridge_callbacks(resolve)
        }
    }

    /// GH #817: C# runs an event fight in a real `CombatRoom` whose
    /// `RoomType` is the encounter's (`DenseVegetationEventEncounter` →
    /// `Monster`), so winning it grants the normal Monster-room rewards
    /// (`RewardsSet.WithRewardsFromRoom`): the gold + potion roll and a card
    /// reward, then the map.
    #[test]
    fn dense_vegetation_fight_victory_grants_monster_room_rewards() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(dense_vegetation_callbacks(resolve_stages_dense_vegetation));
        rm.run_state.enter_event_room(EventId::DenseVegetation);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;
        rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(
            rm.phase(),
            Phase::Combat,
            "FIGHT enters the Wriggler combat"
        );

        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = true;
        combat.is_over = true;
        let result = rm.exit_combat_and_transition();

        assert_eq!(result, ActionResult::Advanced);
        assert_eq!(
            rm.run_state.gold,
            gold_before + 1013,
            "gold + potion roll ran once, for a Monster room"
        );
        assert_eq!(
            rm.phase(),
            Phase::CardReward,
            "the combat card reward is offered"
        );
        assert_eq!(
            rm.card_reward_options(),
            &[
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::DefendIronclad,
                crate::cards::CardId::Bash,
            ],
            "the combat card roller supplied the offering"
        );
        assert!(rm.run_state.event_combat.is_none(), "request cleared");
        assert!(rm.run_state.current_event.is_none(), "event closed");

        rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(rm.phase(), Phase::MapChoice, "no resume: on to the map");
    }

    /// `resolve_event_at` test double: TheLanternKey's page-1 FIGHT, which
    /// stages the MysteriousKnight with its `SpecialCardReward(LanternKey)`
    /// extra (modelled as a pre-resolved one-card `CardReward`).
    fn resolve_stages_lantern_key_fight(rs: &mut RunState, _idx: usize) -> bool {
        rs.event_combat = Some(EventCombatRequest::no_resume(
            EventEncounter::MysteriousKnight,
            EventId::TheLanternKey,
            vec![crate::runstate::Reward::Card(
                crate::runstate::CardReward::from_options(vec![crate::cards::CardId::LanternKey]),
            )],
        ));
        true
    }

    /// `resolve_event_at` test double: FakeMerchant's foul-potion throw,
    /// which stages its fight with the Rug + stock as relic extras.
    fn resolve_stages_fake_merchant_fight(rs: &mut RunState, _idx: usize) -> bool {
        rs.event_combat = Some(EventCombatRequest::no_resume(
            EventEncounter::FakeMerchant,
            EventId::FakeMerchant,
            vec![
                crate::runstate::Reward::Relic(crate::runstate::RelicReward::new(
                    crate::RelicId::FakeMerchantsRug,
                )),
                crate::runstate::Reward::Relic(crate::runstate::RelicReward::new(
                    crate::RelicId::FakeAnchor,
                )),
            ],
        ));
        true
    }

    /// `apply_combat_gold_and_potion` test double that records the gold
    /// bounds override it saw as gold (`min + max`, or 0 without one).
    fn apply_override_marker_gold(
        rs: &mut RunState,
        _room_type: crate::runstate::RoomType,
    ) -> bool {
        let marker = rs.combat_gold_bounds_override.map_or(0, |(lo, hi)| lo + hi);
        rs.gain_gold(marker);
        false
    }

    /// Win the staged event fight from `Phase::Event` (option 0).
    fn win_event_fight(rm: &mut RunManager) {
        rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(rm.phase(), Phase::Combat, "the option enters the fight");
        let combat = rm.combat.as_mut().expect("combat set");
        combat.player_won = true;
        combat.is_over = true;
        let result = rm.exit_combat_and_transition();
        assert_eq!(result, ActionResult::Advanced);
    }

    /// GH #817: TheLanternKey's fight is a Monster `CombatRoom` too, so the
    /// win grants the room's gold + potion roll and card reward, and the
    /// `SpecialCardReward(LanternKey)` extra (RewardsSetIndex 4, before the
    /// CardReward's 5) is auto-collected into the deck before the card pick.
    #[test]
    fn mysterious_knight_victory_grants_room_rewards_and_lantern_key() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad)
            .with_content_callbacks(dense_vegetation_callbacks(resolve_stages_lantern_key_fight));
        rm.run_state.enter_event_room(EventId::TheLanternKey);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;
        let deck_before = rm.run_state.master_deck.len();
        win_event_fight(&mut rm);

        assert_eq!(
            rm.run_state.gold,
            gold_before + 1013,
            "Monster-room gold + potion roll ran once"
        );
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(rm.card_reward_options().len(), 3, "combat card reward");
        assert_eq!(
            rm.run_state.master_deck.len(),
            deck_before + 1,
            "LanternKey added before the card pick"
        );
        assert_eq!(
            rm.run_state.master_deck.last().map(|c| c.card_id),
            Some(crate::cards::CardId::LanternKey)
        );
        assert!(
            rm.run_state.pending_rewards.is_empty(),
            "no pick sentinel left behind"
        );
        assert!(rm.run_state.current_event.is_none(), "event closed");

        rm.take_action(RunAction::PickCardReward { idx: None });
        assert_eq!(rm.phase(), Phase::MapChoice);
    }

    /// GH #817: FakeMerchant's fight grants its room rewards with the
    /// encounter's flat 300-gold bounds, and its relic extras (RewardsSetIndex
    /// 3) are obtained before the card pick under `direct_event_relic_grant`.
    /// The bounds override is gone once the rewards are rolled.
    #[test]
    fn fake_merchant_victory_uses_its_gold_bounds_and_collects_relics() {
        let callbacks = ContentCallbacks {
            apply_combat_gold_and_potion: Some(apply_override_marker_gold),
            ..dense_vegetation_callbacks(resolve_stages_fake_merchant_fight)
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state.direct_event_relic_grant = true;
        rm.run_state.enter_event_room(EventId::FakeMerchant);
        rm.set_phase(Phase::Event);
        let gold_before = rm.run_state.gold;
        win_event_fight(&mut rm);

        assert_eq!(
            rm.run_state.gold,
            gold_before + 600,
            "the gold roll saw the (300, 300) override"
        );
        assert_eq!(rm.run_state.combat_gold_bounds_override, None, "cleared");
        assert!(rm
            .run_state
            .owns_active_relic(crate::RelicId::FakeMerchantsRug));
        assert!(rm.run_state.owns_active_relic(crate::RelicId::FakeAnchor));
        assert!(rm.run_state.relic_rewards.is_empty(), "both obtained");
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(rm.card_reward_options().len(), 3, "combat card reward");
    }

    /// Without `direct_event_relic_grant` the relic extras stay offered on
    /// the CardReward screen next to the card reward, as before.
    #[test]
    fn fake_merchant_victory_offers_relics_without_direct_grant() {
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(
            dense_vegetation_callbacks(resolve_stages_fake_merchant_fight),
        );
        rm.run_state.enter_event_room(EventId::FakeMerchant);
        rm.set_phase(Phase::Event);
        win_event_fight(&mut rm);

        let offered: Vec<crate::RelicId> = rm
            .run_state
            .relic_rewards
            .iter()
            .map(|r| r.relic_id)
            .collect();
        assert_eq!(
            offered,
            [crate::RelicId::FakeMerchantsRug, crate::RelicId::FakeAnchor]
        );
        assert_eq!(rm.phase(), Phase::CardReward);
        assert_eq!(rm.card_reward_options().len(), 3);
    }

    /// `resolve_event_at` test double for a two-page event: option 0 on page
    /// 0 queues a card-reward sentinel and opens page 1 (Dream Catcher on
    /// DenseVegetation's Rest heal); option 0 on page 1 finishes the event.
    fn resolve_rest_then_finish(rs: &mut RunState, _idx: usize) -> bool {
        if rs.event_state.page == 0 {
            rs.pending_rewards.push(crate::runstate::Reward::Card(
                crate::runstate::CardReward::empty(),
            ));
            rs.event_state.page = 1;
        } else {
            rs.exit_event_room();
        }
        true
    }

    /// GH #817: a reward an intermediate page offers (C# `RewardsCmd.
    /// OfferCustom` awaited inside the option) surfaces right away, before
    /// the next page, and the run then returns to the event, not the map.
    #[test]
    fn intermediate_event_page_rewards_surface_before_the_next_page() {
        let callbacks = ContentCallbacks {
            resolve_event_at: Some(resolve_rest_then_finish),
            ..drain_test_callbacks()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state.enter_event_room(EventId::DenseVegetation);
        rm.set_phase(Phase::Event);

        rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(rm.phase(), Phase::CardReward, "the card reward comes first");
        assert_eq!(rm.card_reward_options().len(), 3);
        assert!(rm.run_state.pending_rewards.is_empty());

        rm.take_action(RunAction::PickCardReward { idx: Some(0) });
        assert_eq!(rm.phase(), Phase::Event, "back to the event's next page");
        assert_eq!(rm.run_state.current_event, Some(EventId::DenseVegetation));

        rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(rm.phase(), Phase::MapChoice, "the last page leaves");
    }

    /// An intermediate page that queued nothing stays in `Phase::Event`.
    #[test]
    fn intermediate_event_page_without_rewards_stays_in_event() {
        fn next_page(rs: &mut RunState, _idx: usize) -> bool {
            rs.event_state.page = 1;
            true
        }
        let callbacks = ContentCallbacks {
            resolve_event_at: Some(next_page),
            ..drain_test_callbacks()
        };
        let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(callbacks);
        rm.run_state.enter_event_room(EventId::DenseVegetation);
        rm.set_phase(Phase::Event);
        rm.take_action(RunAction::EventChoice { idx: 0 });
        assert_eq!(rm.phase(), Phase::Event);
        assert!(!rm.resume_event_after_rewards);
    }

    // -----------------------------------------------------------------
    // Live-state import: `debug_place_on_map` positioning.
    // -----------------------------------------------------------------

    /// A grid-live node one row up from the start, for a run at act 1.
    fn a_row1_coord(rm: &RunManager) -> crate::map::MapCoord {
        let map = rm
            .run_state
            .current_act_map
            .as_ref()
            .expect("act-1 map generated at run start");
        map.points_in_row(1)
            .first()
            .expect("act-1 map has a row-1 node")
            .coord
    }

    #[test]
    fn debug_place_on_map_parks_at_the_node_with_its_children_offered() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        let coord = a_row1_coord(&rm);

        rm.debug_place_on_map(1, coord, vec![coord], coord.row + 1, 1)
            .expect("placement on a live node succeeds");

        assert_eq!(rm.phase(), Phase::MapChoice);
        assert_eq!(
            rm.run_state.current_room.and_then(|r| r.map_coord),
            Some(coord)
        );
        assert_eq!(rm.run_state.act_floor, coord.row + 1);
        assert_eq!(rm.run_state.total_floor, 1);
        // The whole point of placing rather than teleporting blind: the
        // moves offered are this node's own children.
        let want: Vec<i32> = {
            let map = rm.run_state.current_act_map.as_ref().unwrap();
            let mut cols: Vec<i32> = map
                .children_of(coord)
                .iter()
                .filter(|p| map.grid.contains_key(&p.coord))
                .map(|p| p.col())
                .collect();
            cols.sort_unstable();
            cols
        };
        let got: Vec<i32> = rm
            .get_available_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Move { col } => Some(col),
                _ => None,
            })
            .collect();
        assert_eq!(got, want, "placed run offers the node's own children");
    }

    #[test]
    fn debug_place_on_map_appends_the_node_to_visited() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        let coord = a_row1_coord(&rm);
        // Caller passed a visited list that does not name the node itself.
        rm.debug_place_on_map(1, coord, Vec::new(), coord.row + 1, 1)
            .expect("placement succeeds");
        assert_eq!(rm.run_state.visited_map_coords, vec![coord]);
    }

    #[test]
    fn debug_place_on_map_clears_a_skipped_event() {
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut rm = RunManager::new(11, CharacterId::Ironclad).with_game_version(version);
            rm.callbacks.bind_pending_event = Some(|rs| {
                rs.acts[0].events_visited += 1;
                rs.enter_event_room(crate::events::EventId::Bugslayer);
            });
            let coord = a_row1_coord(&rm);
            rm.run_state
                .enter_event_room(crate::events::EventId::CrystalSphere);
            rm.phase = Phase::Event;
            let cursor_before = rm.run_state.acts[0].events_visited;

            rm.debug_place_on_map(1, coord, vec![coord], coord.row + 1, 1)
                .expect("placement parks on the map");
            assert_eq!(rm.phase(), Phase::MapChoice);
            assert_eq!(rm.run_state.current_event, None);
            assert_eq!(rm.run_state.acts[0].events_visited, cursor_before);

            // The next event room draws from the act pool, exactly once.
            rm.phase = Phase::Event;
            rm.bind_pending_event();
            assert_eq!(
                rm.run_state.current_event,
                Some(crate::events::EventId::Bugslayer)
            );
            let cursor_after = rm.run_state.acts[0].events_visited;
            assert_eq!(cursor_after, cursor_before + 1);
            rm.bind_pending_event();
            assert_eq!(rm.run_state.acts[0].events_visited, cursor_after);
        }
    }

    #[test]
    fn debug_place_on_map_rejects_a_coord_that_is_not_on_the_map() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        let err = rm
            .debug_place_on_map(1, crate::map::MapCoord::new(99, 99), Vec::new(), 1, 1)
            .expect_err("a coord off the map is not a position");
        assert!(err.contains("not a live node"), "unexpected error: {err}");
    }

    #[test]
    fn debug_place_on_map_rejects_going_back_an_act() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        rm.run_state.advance_act();
        rm.run_state.generate_map();
        let err = rm
            .debug_place_on_map(1, crate::map::MapCoord::new(0, 1), Vec::new(), 1, 1)
            .expect_err("a run cannot be placed into an act it has left");
        assert!(err.contains("cannot go back"), "unexpected error: {err}");
    }

    #[test]
    fn debug_place_on_map_reaches_act_two_on_the_act_two_map() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        // The act-2 map is a pure function of (seed, act), so the node
        // placed onto must be one the run would itself have generated.
        let mut probe = RunManager::new(11, CharacterId::Ironclad);
        probe.run_state.advance_act();
        probe.run_state.generate_map();
        let coord = probe
            .run_state
            .current_act_map
            .as_ref()
            .unwrap()
            .points_in_row(1)
            .first()
            .unwrap()
            .coord;

        rm.debug_place_on_map(2, coord, vec![coord], coord.row + 1, 17)
            .expect("placement into act 2 succeeds");

        assert_eq!(rm.run_state.act_index, 2);
        assert_eq!(rm.run_state.total_floor, 17);
        assert_eq!(
            rm.run_state.current_room.and_then(|r| r.map_coord),
            Some(coord)
        );
    }

    /// The `(col, row, type)` of every grid node, for comparing two maps.
    fn map_nodes(map: &crate::map::ActMap) -> Vec<(i32, i32, crate::map::MapPointType)> {
        map.grid
            .iter()
            .map(|(c, &i)| (c.col, c.row, map.point(i).point_type))
            .collect()
    }

    /// The co-op act map, straight from the generator: one room fewer, the
    /// act's own fresh `act_N_map` stream.
    fn coop_map(rm: &RunManager, act: u8) -> crate::map::ActMap {
        let rooms = i32::from(rm.run_state.acts[usize::from(act) - 1].num_rooms);
        let mut rng = rm.run_state.rng.named(&format!("act_{act}_map"));
        crate::map_generator::generate_act_map_for(
            rm.run_state.game_version,
            rooms,
            &mut rng,
            i32::from(rm.run_state.ascension_level),
            false,
            i32::from(act),
            None,
        )
    }

    #[test]
    fn debug_use_coop_maps_rebuilds_the_act_one_room_shorter() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        let solo_rooms: Vec<u8> = rm.run_state.acts.iter().map(|a| a.num_rooms).collect();
        let solo_len = rm.run_state.current_act_map.as_ref().unwrap().map_length;

        rm.debug_use_coop_maps()
            .expect("a fresh run takes co-op maps");

        let rooms: Vec<u8> = rm.run_state.acts.iter().map(|a| a.num_rooms).collect();
        assert_eq!(rooms, solo_rooms.iter().map(|r| r - 1).collect::<Vec<_>>());
        let map = rm.run_state.current_act_map.as_ref().unwrap();
        assert_eq!(map.map_length, solo_len - 1);
        assert_eq!(map_nodes(map), map_nodes(&coop_map(&rm, 1)));
        assert!(
            rm.debug_use_coop_maps().is_err(),
            "shortening twice would drop two rooms"
        );
    }

    #[test]
    fn debug_use_coop_maps_reaches_later_acts_on_their_coop_maps() {
        let mut rm = RunManager::new(11, CharacterId::Ironclad);
        rm.debug_use_coop_maps().unwrap();
        let act2 = coop_map(&rm, 2);
        let coord = act2.points_in_row(1).first().unwrap().coord;

        rm.debug_place_on_map(2, coord, vec![coord], coord.row + 1, 16)
            .expect("placement onto the co-op act-2 map succeeds");

        let map = rm.run_state.current_act_map.as_ref().unwrap();
        assert_eq!(map_nodes(map), map_nodes(&act2));
    }

    /// GH #806 (PARITY149): a `TryModifyCardRewardOptionsLate` relic stamp
    /// on the offered card survives the pick. C# `SilkenTress` clones each
    /// option and `CardCmd.Enchant<Glam>`s it (v0.107.1 `SilkenTress.cs:61-70`);
    /// `CardReward` adds that enchanted clone to the deck. The bare-`CardId`
    /// callback used to drop the enchantment, so the Glam replay never fired.
    #[test]
    fn card_reward_pick_keeps_offer_time_enchantment() {
        fn cards(rs: &mut RunState) -> Vec<crate::cards::CardId> {
            let mut glam = crate::cards::CardEnchantments::default();
            glam.set(crate::cards::EnchantmentId::Glam, 1);
            rs.card_reward_enchantments =
                vec![crate::cards::CardEnchantments::default(), glam, glam];
            vec![
                crate::cards::CardId::StrikeIronclad,
                crate::cards::CardId::Bash,
                crate::cards::CardId::Anger,
            ]
        }
        let pick = |idx: usize| {
            let cb = ContentCallbacks {
                generate_card_reward_options: Some(cards),
                ..ContentCallbacks::default()
            };
            let mut rm = RunManager::new(0, CharacterId::Ironclad).with_content_callbacks(cb);
            rm.run_state.act_index = 1;
            rm.run_state.current_room = Some(crate::runstate::Room::new(
                crate::runstate::RoomType::Monster,
            ));
            rm.combat = Some(crate::CombatState {
                is_over: true,
                player_won: true,
                ..crate::CombatState::default()
            });
            rm.set_phase(Phase::Combat);
            assert_eq!(rm.exit_combat_and_transition(), ActionResult::Advanced);
            assert_eq!(rm.phase(), Phase::CardReward);
            // GH #947: the offer-time stamps are visible to a host BEFORE the
            // pick (the PPO obs reads them to tell a stamped option apart).
            let offered: Vec<i32> = rm
                .card_reward_enchantments()
                .iter()
                .map(|e| e.get(crate::cards::EnchantmentId::Glam))
                .collect();
            assert_eq!(offered, vec![0, 1, 1]);
            let result = rm.take_action(RunAction::PickCardReward { idx: Some(idx) });
            assert_eq!(result, ActionResult::Advanced);
            *rm.run_state.master_deck.last().expect("picked card")
        };
        let bash = pick(1);
        assert_eq!(bash.card_id, crate::cards::CardId::Bash);
        assert_eq!(bash.enchantment(crate::cards::EnchantmentId::Glam), 1);
        let strike = pick(0);
        assert_eq!(strike.card_id, crate::cards::CardId::StrikeIronclad);
        assert!(
            strike.enchantments.is_empty(),
            "unstamped option stays plain"
        );
    }

    /// GH #806: a pre-resolved `CardReward::from_cards` slate (BrainLeech Rip,
    /// ColorfulPhilosophers, CrystalSphere) keeps each option's enchantment
    /// through the drain to the pick. FresnelLens / Glitter / WingCharm stamp
    /// those slates (`TryModifyCardRewardOptionsLate`), and C# adds the
    /// stamped card itself (`CardReward.OnSelect`).
    #[test]
    fn pre_resolved_card_reward_keeps_enchantment_on_pick() {
        use crate::runstate::{CardReward, Reward};
        for version in [crate::GameVersion::V0_107_1, crate::GameVersion::V0_111_0] {
            let mut rm = RunManager::new(0, CharacterId::Ironclad);
            rm.run_state.game_version = version;
            let mut plain = crate::cards::Card::pod_defaults();
            plain.card_id = crate::cards::CardId::StrikeIronclad;
            let mut nimble = crate::cards::Card::pod_defaults();
            nimble.card_id = crate::cards::CardId::DefendIronclad;
            nimble
                .enchantments
                .set(crate::cards::EnchantmentId::Nimble, 2);
            let reward = CardReward::from_cards(&[plain, nimble]);
            assert_eq!(reward.enchantments.len(), 2);
            rm.run_state.pending_rewards.push(Reward::Card(reward));
            assert!(rm.drain_pending_rewards());
            rm.set_phase(Phase::CardReward);
            let result = rm.take_action(RunAction::PickCardReward { idx: Some(1) });
            assert_eq!(result, ActionResult::Advanced, "{version}");
            let picked = *rm.run_state.master_deck.last().expect("picked card");
            assert_eq!(picked.card_id, crate::cards::CardId::DefendIronclad);
            assert_eq!(
                picked.enchantment(crate::cards::EnchantmentId::Nimble),
                2,
                "{version}"
            );
        }
    }
}

/// GH #1606: the potion popup — out-of-combat Use, Discard in and out of
/// combat, Foul Potion at a merchant. Agent mode only.
#[cfg(test)]
mod potion_belt_tests {
    use super::*;
    use crate::potions::PotionKind;

    fn agent_rm(phase: Phase, belt: &[PotionKind]) -> RunManager {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.set_agent_decisions();
        rm.run_state.ooc_potion_actions = true;
        rm.run_state.max_potion_slots = 3;
        rm.run_state.potions = belt.to_vec();
        rm.run_state.potion_slot_indices.clear();
        rm.set_phase(phase);
        rm
    }

    fn belt_actions(rm: &RunManager) -> Vec<RunAction> {
        rm.get_available_actions()
            .into_iter()
            .filter(|a| {
                matches!(
                    a,
                    RunAction::UsePotionOutOfCombat { .. } | RunAction::DiscardPotion { .. }
                )
            })
            .collect()
    }

    fn shop_inventory(potion_price: i32) -> crate::shop::ShopInventory {
        let mut inv = crate::shop::ShopInventory::default();
        inv.potions.push(crate::shop::ShopPotionEntry {
            potion_rarity: crate::shop::ShopPotionRarity::Common,
            potion_kind: Some(PotionKind::BlockPotion),
            price: potion_price,
        });
        inv.removal_used = true;
        inv
    }

    #[test]
    fn parity_mode_offers_no_potion_popup() {
        let mut rm = agent_rm(Phase::MapChoice, &[PotionKind::BloodPotion]);
        rm.run_state = {
            let mut rs = rm.run_state.clone();
            rs.ooc_potion_actions = false;
            rs
        };
        assert!(belt_actions(&rm).is_empty());
    }

    #[test]
    fn map_offers_use_for_any_time_potions_and_discard_for_all() {
        let rm = agent_rm(
            Phase::MapChoice,
            &[
                PotionKind::BlockPotion,
                PotionKind::BloodPotion,
                PotionKind::FoulPotion,
            ],
        );
        assert_eq!(
            belt_actions(&rm),
            vec![
                RunAction::UsePotionOutOfCombat { potion_slot: 1 },
                RunAction::DiscardPotion { potion_slot: 0 },
                RunAction::DiscardPotion { potion_slot: 1 },
                RunAction::DiscardPotion { potion_slot: 2 },
            ],
            "Block Potion is combat-only; Foul Potion needs a merchant"
        );
    }

    #[test]
    fn potion_actions_come_after_the_phase_actions() {
        let mut rm = agent_rm(Phase::Shop, &[PotionKind::BloodPotion]);
        rm.shop_inventory = Some(shop_inventory(10));
        let actions = rm.get_available_actions();
        let leave = actions
            .iter()
            .position(|a| *a == RunAction::LeaveShop)
            .expect("leave");
        let first_belt = actions
            .iter()
            .position(|a| matches!(a, RunAction::UsePotionOutOfCombat { .. }))
            .expect("use");
        assert!(leave < first_belt, "{actions:?}");
    }

    #[test]
    fn blood_potion_heals_twenty_percent_out_of_combat() {
        let mut rm = agent_rm(Phase::MapChoice, &[PotionKind::BloodPotion]);
        rm.run_state.max_hp = 80;
        rm.run_state.current_hp = 30;
        assert_eq!(
            rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.current_hp, 46);
        assert!(rm.run_state.potions.is_empty());
    }

    #[test]
    fn ambergris_heals_half_and_fruit_juice_raises_max_hp() {
        let mut rm = agent_rm(
            Phase::RestSite,
            &[PotionKind::Ambergris, PotionKind::FruitJuice],
        );
        rm.run_state.max_hp = 75;
        rm.run_state.current_hp = 10;
        assert_eq!(
            rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.current_hp, 47, "37 = 75 * 50 / 100 truncated");
        assert_eq!(
            rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
            ActionResult::Advanced
        );
        assert_eq!((rm.run_state.current_hp, rm.run_state.max_hp), (52, 80));
    }

    #[test]
    fn foul_potion_is_thrown_at_the_merchant_for_100_gold() {
        let mut rm = agent_rm(Phase::Shop, &[PotionKind::FoulPotion]);
        rm.shop_inventory = Some(shop_inventory(10));
        rm.run_state.gold = 7;
        assert!(belt_actions(&rm).contains(&RunAction::UsePotionOutOfCombat { potion_slot: 0 }));
        assert_eq!(
            rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(rm.run_state.gold, 107);
        assert!(rm.run_state.potions.is_empty());
        assert_eq!(rm.phase(), Phase::Shop, "throwing does not leave the shop");
    }

    #[test]
    fn foul_potion_is_not_usable_away_from_a_merchant() {
        for phase in [Phase::MapChoice, Phase::Event, Phase::RestSite] {
            let mut rm = agent_rm(phase, &[PotionKind::FoulPotion]);
            assert_eq!(
                rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
                ActionResult::InvalidForPhase,
                "{phase:?}"
            );
            assert_eq!(rm.run_state.potions, vec![PotionKind::FoulPotion]);
        }
    }

    #[test]
    fn full_belt_shop_hides_buy_until_a_discard_frees_a_slot() {
        let mut rm = agent_rm(
            Phase::Shop,
            &[
                PotionKind::BlockPotion,
                PotionKind::FirePotion,
                PotionKind::WeakPotion,
            ],
        );
        rm.shop_inventory = Some(shop_inventory(10));
        rm.run_state.gold = 100;
        let actions = rm.get_available_actions();
        assert!(!actions.contains(&RunAction::ShopBuyPotion { idx: 0 }));
        assert!(actions.contains(&RunAction::DiscardPotion { potion_slot: 1 }));
        assert_eq!(
            rm.take_action(RunAction::DiscardPotion { potion_slot: 1 }),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.run_state.potions,
            vec![PotionKind::BlockPotion, PotionKind::WeakPotion]
        );
        assert!(rm
            .get_available_actions()
            .contains(&RunAction::ShopBuyPotion { idx: 0 }));
        assert_eq!(rm.phase(), Phase::Shop);
    }

    #[test]
    fn discard_keeps_the_emptied_slot_a_hole() {
        let mut rm = agent_rm(
            Phase::MapChoice,
            &[PotionKind::BlockPotion, PotionKind::FirePotion],
        );
        let _ = rm.take_action(RunAction::DiscardPotion { potion_slot: 0 });
        assert!(rm.run_state.add_potion_to_belt(PotionKind::WeakPotion));
        assert_eq!(
            rm.run_state.potions,
            vec![PotionKind::WeakPotion, PotionKind::FirePotion],
            "the next potion fills the discarded slot 0"
        );
    }

    #[test]
    fn three_events_lock_the_belt() {
        for event in [
            crate::events::EventId::TheFutureOfPotions,
            crate::events::EventId::StoneOfAllTime,
            crate::events::EventId::RanwidTheElder,
        ] {
            let mut rm = agent_rm(Phase::Event, &[PotionKind::BloodPotion]);
            rm.run_state.current_event = Some(event);
            assert!(belt_actions(&rm).is_empty(), "{event:?}");
        }
        let mut rm = agent_rm(Phase::Event, &[PotionKind::BloodPotion]);
        rm.run_state.current_event = Some(crate::events::EventId::FakeMerchant);
        assert_eq!(
            belt_actions(&rm),
            vec![
                RunAction::UsePotionOutOfCombat { potion_slot: 0 },
                RunAction::DiscardPotion { potion_slot: 0 },
            ]
        );
    }

    #[test]
    fn a_preempting_deck_pick_hides_the_belt() {
        let mut rm = agent_rm(Phase::MapChoice, &[PotionKind::BloodPotion]);
        rm.run_state.master_deck.push(crate::Card {
            uid: crate::CardUid::new(9).expect("nz"),
            card_id: crate::cards::CardId::Anger,
            ..crate::Card::pod_defaults()
        });
        rm.run_state.pending_deck_removals = 1;
        assert!(belt_actions(&rm).is_empty());
    }

    #[test]
    fn entropic_brew_fills_every_open_slot_out_of_combat() {
        #[allow(clippy::unnecessary_wraps)] // the callback's signature
        fn roll(_: &mut RunState) -> Option<PotionKind> {
            Some(PotionKind::FirePotion)
        }
        let mut rm = agent_rm(
            Phase::MapChoice,
            &[PotionKind::EntropicBrew, PotionKind::BlockPotion],
        );
        rm.callbacks.roll_entropic_brew_potion = Some(roll);
        assert_eq!(
            rm.take_action(RunAction::UsePotionOutOfCombat { potion_slot: 0 }),
            ActionResult::Advanced
        );
        assert_eq!(
            rm.run_state.potions,
            vec![
                PotionKind::FirePotion,
                PotionKind::BlockPotion,
                PotionKind::FirePotion
            ],
            "the Brew's own slot refills first"
        );
    }

    fn combat_rm(belt: &[PotionKind]) -> RunManager {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.set_agent_decisions();
        rm.run_state.ooc_potion_actions = true;
        rm.phase = Phase::Combat;
        let mut combat = crate::CombatState {
            phase: crate::CombatPhase::PlayerPlayPhase,
            ..crate::CombatState::default()
        };
        let _ = combat.init_player_creature();
        for &k in belt {
            combat.player.potions.push(k);
        }
        rm.combat = Some(combat);
        rm
    }

    #[test]
    fn combat_offers_discard_per_slot_and_no_out_of_combat_use() {
        let rm = combat_rm(&[PotionKind::BloodPotion, PotionKind::FairyInABottle]);
        assert_eq!(
            belt_actions(&rm),
            vec![
                RunAction::DiscardPotion { potion_slot: 0 },
                RunAction::DiscardPotion { potion_slot: 1 },
            ]
        );
        let mut parity = combat_rm(&[PotionKind::BloodPotion]);
        parity.run_state.ooc_potion_actions = false;
        assert!(belt_actions(&parity).is_empty());
    }
}

/// GH #1624: a deck select with no more eligible cards than it requires
/// takes them without a screen (C# `list.Count <= MinSelect &&
/// !RequireManualConfirmation`).
#[cfg(test)]
mod forced_deck_pick_tests {
    use super::*;
    use crate::cards::{Card, CardId};

    fn card(id: CardId) -> Card {
        let mut c = Card::pod_defaults();
        c.card_id = id;
        c
    }

    fn agent_rm(deck: &[CardId]) -> RunManager {
        let mut rm = RunManager::new(0, CharacterId::Ironclad);
        rm.run_state.set_agent_decisions();
        rm.run_state.master_deck = deck.iter().map(|&id| card(id)).collect();
        rm.set_phase(Phase::MapChoice);
        rm
    }

    fn ids(rm: &RunManager) -> Vec<CardId> {
        rm.run_state.master_deck.iter().map(|c| c.card_id).collect()
    }

    #[test]
    fn removal_with_no_more_cards_than_picks_takes_them() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad, CardId::DefendIronclad]);
        rm.run_state.pending_deck_removals = 2;
        assert!(rm.take_forced_deck_picks());
        assert!(rm.run_state.master_deck.is_empty());
        assert_eq!(rm.run_state.pending_deck_removals, 0);
        assert!(!rm.deck_pick_pending());
    }

    #[test]
    fn removal_with_a_real_choice_still_asks_through_the_batch() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad, CardId::DefendIronclad, CardId::Bash]);
        rm.run_state.pending_deck_removals = 2;
        assert!(!rm.take_forced_deck_picks());
        assert_eq!(
            rm.take_action(RunAction::RemoveDeckCard { idx: 2 }),
            ActionResult::Advanced
        );
        // One pick left over two cards: still the player's choice.
        assert_eq!(rm.run_state.pending_deck_removals, 1);
        assert_eq!(rm.get_available_actions().len(), 2);
    }

    #[test]
    fn manual_confirmation_keeps_asking_until_the_batch_drains() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad, CardId::DefendIronclad]);
        rm.run_state.pending_deck_removals = 2;
        rm.run_state.deck_pick_manual_confirm = true;
        assert!(!rm.take_forced_deck_picks());
        assert_eq!(rm.run_state.master_deck.len(), 2);
        for _ in 0..2 {
            assert_eq!(
                rm.take_action(RunAction::RemoveDeckCard { idx: 0 }),
                ActionResult::Advanced
            );
        }
        assert!(
            !rm.run_state.deck_pick_manual_confirm,
            "cleared once drained"
        );
    }

    #[test]
    fn cook_removal_asks_on_a_two_card_deck() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad, CardId::DefendIronclad]);
        rm.run_state.cook();
        assert!(!rm.take_forced_deck_picks());
        assert_eq!(rm.run_state.pending_deck_removals, 2);
    }

    #[test]
    fn upgrade_with_one_upgradable_card_takes_it() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad, CardId::Bash]);
        let version = rm.run_state.game_version;
        rm.run_state.master_deck[1].upgrade_for(version);
        assert_eq!(rm.run_state.upgrade_random_cards(1), 0);
        assert_eq!(rm.run_state.pending_deck_upgrades, 1);
        assert!(rm.take_forced_deck_picks());
        assert!(rm.run_state.master_deck[0].upgraded);
        assert_eq!(rm.run_state.pending_deck_upgrades, 0);
    }

    #[test]
    fn transform_of_the_one_transformable_card_takes_it() {
        #[allow(clippy::unnecessary_wraps)]
        fn fake_roll(
            _rs: &mut RunState,
            _original: CardId,
            _event_stream: Option<(&'static str, u32)>,
        ) -> Option<Card> {
            Some(card(CardId::Anger))
        }
        let mut rm = agent_rm(&[CardId::StrikeRegent]);
        rm.callbacks.roll_transform_replacement = Some(fake_roll);
        assert!(rm.run_state.offer_transform_cards_reward(1));
        assert!(rm.take_forced_deck_picks());
        assert!(rm.run_state.pending_deck_transforms.is_empty());
        assert_eq!(ids(&rm), vec![CardId::Anger]);
        assert!(rm
            .get_available_actions()
            .iter()
            .all(|a| !matches!(a, RunAction::TransformDeckCard { .. })));
    }

    #[test]
    fn transform_with_a_real_choice_still_asks() {
        let mut rm = agent_rm(&[CardId::StrikeRegent, CardId::DefendRegent]);
        assert!(rm.run_state.offer_transform_cards_reward(1));
        assert!(!rm.take_forced_deck_picks());
        assert_eq!(rm.run_state.pending_deck_transforms.len(), 1);
    }

    #[test]
    fn enchant_of_the_one_enchantable_card_takes_it() {
        let mut rm = agent_rm(&[CardId::StrikeIronclad]);
        rm.run_state
            .pending_deck_enchants
            .push(crate::runstate::PendingDeckEnchant {
                enchantment: crate::cards::EnchantmentId::Sharp,
                amount: 1,
                type_restriction: None,
                secondary_type: None,
                optional: false,
            });
        assert_eq!(rm.enchant_eligible_deck_indices().len(), 1);
        assert!(rm.take_forced_deck_picks());
        assert!(rm.run_state.pending_deck_enchants.is_empty());
        assert_eq!(
            rm.run_state.master_deck[0].enchantment(crate::cards::EnchantmentId::Sharp),
            1
        );
    }
}
