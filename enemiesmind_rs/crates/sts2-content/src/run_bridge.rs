//! Combat ↔ Run bridge — P9.0.c (bead `sts2-rs-tjn0v`).
//!
//! [`enter_combat`] materializes a fresh [`CombatState`] from the
//! per-run [`RunState`] + an [`EncounterSpec`] (the run-side identity
//! of a fight, see `sts2-rs-5mfyd`). [`exit_combat`] writes the
//! post-combat scalars that the run-side cares about (current HP,
//! per-relic counters) back into [`RunState`].
//!
//! The bridge lives in `sts2-content` (not `sts2-core`) because it
//! consumes the content-side [`build_ai`] dispatch — the dep direction
//! is `content → core`, so core can't reference content-side AI
//! factories directly. The encounter spec itself lives in
//! `sts2-core::encounters` (POD only: `kind` + `hp`), so this module
//! is the natural seam.
//!
//! Mirrors a thin slice of the Python pin
//! `sts2-rl-agent@01c094d:sts2_env/run/run_manager.py::enter_combat /
//! _setup_combat`. Out of scope at this pin (deferred to later P9
//! beads):
//!
//! - **Reward generation** on combat clear — that's P9.1.e
//!   (`sts2-rs-jyfvu`); `exit_combat` does not push any rewards.
//! - **Potion belt transfer** — `RunState` has no `potions`
//!   inventory field at the current pin; the combat-side
//!   [`sts2_core::PlayerCombatState::potions`] starts empty and is
//!   populated by potion-rewards once that lands.
//! - **`apply_pending_combat_gold_loss` drain** — obsolete/dead. It is
//!   exposed on `RunState` but has NO production caller (only its own
//!   unit tests reference it). DEBT's turn-end gold loss now mutates the
//!   live `state.gold` directly (C# `Debt.OnTurnEndInHand` ->
//!   `PlayerCmd.LoseGold`), and `exit_combat` reconciles run gold via
//!   `rs.gold = combat.gold`. The accumulator and this drain are dead
//!   and slated for removal.
//! - **RNG stream init** — [`enter_combat_from_roster`] clones the run's
//!   `rs.rng` ([`sts2_core::run_rng_set::RunRngSet`]) into the combat and
//!   [`exit_combat`] writes the advanced cursors back, so the combat reads
//!   the run's cumulative `MonsterAi` / `Shuffle` / `Niche` streams exactly
//!   as C#'s single persistent `RunState.Rng` does (bead `sts2-rs-jenwp`,
//!   M3b monster_ai). The legacy non-stream `CombatState::rng` is seeded
//!   deterministically from the run's master seed.
//! - **Relic mirror (`rs.relics` → `state.relics`)** — wired (bead
//!   `sts2-rs-pfiwm`). `RunState` tracks relics by
//!   [`sts2_core::RelicId`] (the generated Python-pin enum, 294
//!   variants) while [`sts2_core::Relic::kind`] is typed
//!   [`sts2_core::RelicKind`] (the combat-side enum, 290 variants).
//!   The two enums share variant names 1-to-1, so
//!   [`sts2_core::RelicId::to_relic_kind`] is a pure name projection
//!   (the only `None` arms are the five W9 Neow reward relics with no
//!   combat behavior — bead `sts2-rs-4rwv4`). `enter_combat`
//!   materializes one combat-side `Relic` row per run relic, in
//!   pickup order, seeding `counter` from `rs.relic_counters` (falling
//!   back to [`sts2_core::RelicKind::initial_counter`]); listeners
//!   self-guard on `state.relics`, so no per-relic wiring is needed.
//!   `exit_combat` flushes each combat relic's `counter` back into
//!   `rs.relic_counters`.

use std::num::NonZeroU32;

use smallvec::SmallVec;

use sts2_core::encounters::EncounterSpec;
use sts2_core::monsters::MonsterKind;
use sts2_core::runstate::RunState;
use sts2_core::{CombatState, Creature, CreatureUid, IntentHistory, MonsterId};

use crate::monster_dispatch::{build_ai_for_mode, MonsterSpawnArgs, SpawnPosition};

/// Build a fresh combat from `rs` + `encounter`.
///
/// What's wired:
/// 1. **Player HP / max HP**: copied from `rs.current_hp` /
///    `rs.max_hp` into `state.player`, then `init_player_creature`
///    mirrors them onto the player-Creature row.
/// 2. **Master deck → draw pile**: each card in `rs.master_deck` is
///    cloned and pushed via [`CombatState::add_card_to_draw_pile`],
///    which assigns a fresh [`sts2_core::CardUid`]. The draw pile is
///    LIFO at insert time (matches Python `insert(0, …)`); the
///    P9.1 shuffle bead reshuffles before turn 1.
/// 3. **Relics**: each `rs.relics` entry is mirrored into a combat-side
///    `Relic` row via [`sts2_core::RelicId::to_relic_kind`], in pickup
///    order, with `counter` seeded from `rs.relic_counters` (see the
///    module-level relic-mirror note). Bead `sts2-rs-pfiwm`.
/// 4. **Act snapshot**: `state.act_index` is set from `rs.act_index`
///    so listeners gated on act (LavaRock, FurCoat) see the right
///    value (`sts2-rs-mi67e`).
/// 5. **Enemies**: each [`encounter.members`] entry is spawned with
///    its declared `hp` (no RNG roll — the spec carries the resolved
///    value), tagged with its [`MonsterKind`], and wired with an AI
///    from [`build_ai`] using a derived [`SpawnPosition`]. On-spawn
///    self-buffs (`apply_creature_spawn_buffs`) fire per push.
/// Build the [`CombatState`] for an event-nested combat
/// ([`sts2_core::events::EventCombatRequest`]). Maps the request's
/// [`sts2_core::events::EventEncounter`] to its monster, rolls the
/// monster's starting HP off the run's shared `niche` stream, and runs the
/// shared [`enter_combat_from_roster`] assembly path — the spawn buffs
/// (`apply_creature_spawn_buffs`) apply each dummy's
/// `BattlewornDummyTimeLimit(3)` and MysteriousKnight's
/// `Strength(6)`/`Plating(6)` automatically.
///
/// **RNG parity:** C# `CombatState.CreateCreature` rolls each enemy's HP via
/// `creature.SetUniqueMonsterHpValue(side, RunState.Rng.Niche)` — one
/// `Niche` draw per enemy, even when `MinInitialHp == MaxInitialHp`
/// (BattleFriend V1/V2/V3 = 75/150/300, MysteriousKnight = 101 from
/// FlailKnight, FakeMerchantMonster = 165). [`roll_unique_max_hps`] is the
/// faithful mirror (same stream, same two-pass uniqueness), so this advances
/// the shared cursor exactly like a normal encounter entry and keeps the
/// event→combat path parity-aligned.
///
/// The room type is `Monster`: every event encounter's C# `RoomType` is
/// `RoomType.Monster`, and the nested `CombatRoom` reports its encounter's
/// type. (In combat it only drives the elite/boss flags, both false for
/// either value.) Bead `sts2-rs-ck9z6` (GH #166).
///
/// `DenseVegetation` spawns four Wrigglers, C# `DenseVegetationEventEncounter`
/// (slots `wriggler1..4`, `StartStunned = false`), so each opens on its
/// slot's move with no spawn-turn stun. The HP roll covers the whole roster
/// in slot order, one `Niche` draw per Wriggler (GH #817).
#[must_use]
pub fn build_event_combat(
    rs: &mut RunState,
    req: &sts2_core::events::EventCombatRequest,
) -> CombatState {
    use crate::monsters::shared::DenseVegetationWrigglerSlot as Slot;
    use sts2_core::events::{BattlewornDummySetting, EventEncounter};
    use sts2_core::runstate::RoomType;
    // `(kind, spawn args)` per slot, in C# `Slots` / `GenerateMonsters` order.
    let members: Vec<(MonsterKind, MonsterSpawnArgs)> = match req.encounter {
        EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting1) => {
            vec![(MonsterKind::BattleFriendV1, MonsterSpawnArgs::None)]
        }
        EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting2) => {
            vec![(MonsterKind::BattleFriendV2, MonsterSpawnArgs::None)]
        }
        EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting3) => {
            vec![(MonsterKind::BattleFriendV3, MonsterSpawnArgs::None)]
        }
        EventEncounter::MysteriousKnight => {
            vec![(MonsterKind::MysteriousKnight, MonsterSpawnArgs::None)]
        }
        EventEncounter::FakeMerchant => {
            vec![(MonsterKind::FakeMerchantMonster, MonsterSpawnArgs::None)]
        }
        EventEncounter::PunchOff => punch_off_roster(rs),
        EventEncounter::DenseVegetation => [Slot::First, Slot::Second, Slot::Third, Slot::Fourth]
            .into_iter()
            .map(|slot| {
                (
                    MonsterKind::DenseVegetationWriggler,
                    MonsterSpawnArgs::DenseVegetationWriggler { slot },
                )
            })
            .collect(),
    };
    let kinds: Vec<MonsterKind> = members.iter().map(|&(kind, _)| kind).collect();
    // A Combat-layout event (TheLanternKey's MysteriousKnight) already rolled
    // these creatures' HP when its room was entered
    // (`EventId::combat_layout_monsters`) and the fight reuses them, so roll
    // on a copy and leave the run's niche cursor where entry left it.
    let combat_ascension = rs.combat_ascension();
    let mut prerolled = rs.rng.niche.clone();
    let niche = if matches!(
        req.encounter,
        EventEncounter::MysteriousKnight | EventEncounter::PunchOff
    ) {
        &mut prerolled
    } else {
        &mut rs.rng.niche
    };
    let hps = sts2_core::monsters::roll_unique_max_hps_in(
        &kinds,
        niche,
        combat_ascension,
        rs.game_version,
        rs.game_mode,
    );
    let roster: Vec<(MonsterKind, MonsterSpawnArgs, i32)> = members
        .into_iter()
        .zip(hps)
        .map(|((kind, args), hp)| (kind, args, hp))
        .collect();
    enter_combat_from_roster(rs, &roster, RoomType::Monster)
}

/// `PunchOffEventEncounter.GenerateMonsters`: two `PunchConstruct`s, the
/// first opening on FAST_PUNCH, each `StartingHpReduction =
/// Rng.NextInt(2, 10)` (2..=9) off the encounter's own `Rng`, first construct
/// first. The event builds them when its Combat-layout room is entered
/// (`EventCombatSynchronizer.GenerateInternalCombatState`), so the stream is
/// seeded like a map fight's at this room's floor
/// (`run_callbacks::build_combat_for_room`: `named_at(total_floor +
/// act_index, id)`), and the Fight that reuses them replays the same draws.
fn punch_off_roster(rs: &RunState) -> Vec<(MonsterKind, MonsterSpawnArgs)> {
    let mut rng = rs.rng.named_at(
        i64::from(rs.total_floor + i32::from(rs.act_index)),
        "PUNCH_OFF_EVENT_ENCOUNTER",
    );
    let mut reduction = || u8::try_from(rng.next_int_exclusive(2, 10)).unwrap_or(2);
    let first = reduction();
    let second = reduction();
    [(true, first), (false, second)]
        .into_iter()
        .map(|(starts_with_fast_punch, starting_hp_reduction)| {
            (
                MonsterKind::PunchConstruct,
                MonsterSpawnArgs::PunchConstruct {
                    starts_with_fast_punch,
                    starting_hp_reduction,
                },
            )
        })
        .collect()
}

#[must_use]
pub fn enter_combat(rs: &RunState, encounter: &EncounterSpec) -> CombatState {
    // Legacy [`EncounterSpec`] path: members carry pinned HP and no
    // spawn args. The EncounterDef-based run-loop builder
    // (`run_callbacks::build_combat_for_room_act1`) calls
    // [`enter_combat_from_roster`] directly with rolled HP + real
    // [`MonsterSpawnArgs`]; this wrapper keeps the spec-driven callers
    // (scenario fixtures, the `select_encounter` fallback for Acts 2–3)
    // working unchanged.
    let roster: Vec<(MonsterKind, MonsterSpawnArgs, i32)> = encounter
        .members
        .iter()
        .map(|m| (m.kind, MonsterSpawnArgs::None, m.hp))
        .collect();
    // Spec-driven path has no map/room context, so the room-type flags stay
    // unset (the prior `..default()` behavior). The live full-run builder
    // (`run_callbacks::build_combat_for_room`) carries the real `RoomType`.
    enter_combat_from_roster(rs, &roster, sts2_core::runstate::RoomType::Unknown)
}

/// The [`SpawnPosition`] of roster entry `index` in a roster of `len`
/// monsters: entry 0 is the front, the last entry of a multi-monster roster is
/// the back, and `index` is the roster index. Encounters hand C# monsters in
/// this order (`EncounterModel.GenerateMonsters`), and per-slot openers key on
/// it, e.g. `ToadpolesWeak` makes its first toad `IsFront` (SPIKEN) and the
/// second the back one (WHIRL), `Toadpole.cs:79-80`.
#[must_use]
pub fn spawn_position(index: usize, len: usize) -> SpawnPosition {
    SpawnPosition {
        alone: len == 1,
        front: index == 0,
        back: len > 1 && index == len - 1,
        index: u8::try_from(index).unwrap_or(u8::MAX),
    }
}

/// Spawn a resolved `roster` of `(kind, spawn_args, max_hp)` triples into
/// `state` as its enemies, in roster order: each monster's AI is built from
/// its spawn args and [`spawn_position`] at `state.ascension`,
/// `state.game_version` and `state.game_mode`, then every
/// monster's on-spawn powers are applied
/// ([`CombatState::apply_creature_spawn_buffs`]). Returns the new enemies'
/// uids in roster order.
///
/// The ONE place a fight's opening roster becomes creatures. The run path
/// ([`enter_combat_from_roster`]), the `sts2-cli` scenario builder and the
/// C#-oracle scenario builder (`sts2-wire`) all call it, so they cannot drift
/// apart again: the scenario builder used to give every monster slot 0's
/// position and drop the spawn args (GH #762).
///
/// Ordering follows C#. `CombatRoom.EnterInternal` adds the player before
/// `StartCombat` creates and adds every monster, and each monster's
/// `AfterAddedToRoom` runs only once all of them are in the room. So the
/// on-spawn powers go on after the whole roster is pushed, and the player's
/// mirror creature is wired first if the caller has not done it yet
/// ([`CombatState::init_player_creature`], which reads the player's HP, block
/// and powers at that moment): a monster that debuffs its opponents on spawn
/// (Rocket's Surrounded, `Rocket.cs:76`) needs the player there to land on.
///
/// HP is NOT rolled here. Callers roll it with
/// [`sts2_core::monsters::roll_unique_max_hps`] off the run's `niche` stream
/// (C# `Creature.SetUniqueMonsterHpValue`), which is the stream the combat
/// carries forward for a mid-fight summon's HP.
pub fn spawn_roster(
    state: &mut CombatState,
    roster: &[(MonsterKind, MonsterSpawnArgs, i32)],
) -> SmallVec<[CreatureUid; 8]> {
    let n = roster.len();
    let mut uids: SmallVec<[CreatureUid; 8]> = SmallVec::with_capacity(n);
    for (i, &(kind, args, hp)) in roster.iter().enumerate() {
        // C# `CreateCreature` → `ScaleMonsterHpForMultiplayer` (identity solo).
        let hp = sts2_core::coop::scale_for_players(state, hp);
        let raw = u32::try_from(state.creatures.len() + 1).expect("creature arena fits in u32");
        let id = NonZeroU32::new(raw).expect("non-zero");
        state.creatures.push(Creature {
            id,
            current_hp: hp,
            max_hp: hp,
            block: 0,
            powers: SmallVec::new(),
            species: Some(kind),
            monster_id: MonsterId(python_name(kind)),
            intent: None,
            intent_history: IntentHistory::default(),
            ai: Some(build_ai_for_mode(
                kind,
                args,
                spawn_position(i, n),
                state.ascension,
                state.game_version,
                state.game_mode,
            )),
        });
        let uid = CreatureUid(id);
        state.enemy_uids.push(uid);
        uids.push(uid);
    }
    if state.player.creature_uid.is_none() {
        let _ = state.init_player_creature();
    }
    for &uid in &uids {
        state.apply_creature_spawn_buffs(uid);
    }
    // C# `PunchConstruct.AfterAddedToRoom` (PunchConstruct.cs:71-79): after
    // its Artifact, a PunchOff construct drops `StartingHpReduction` current
    // HP, never below 1; max HP stays.
    for (&uid, &(_, args, _)) in uids.iter().zip(roster) {
        if let MonsterSpawnArgs::PunchConstruct {
            starting_hp_reduction,
            ..
        } = args
        {
            if let Some(c) = state.creatures.iter_mut().find(|c| c.id == uid.0) {
                c.current_hp = (c.current_hp - i32::from(starting_hp_reduction)).max(1);
            }
        }
    }
    uids
}

/// Build a fresh combat from `rs` + a resolved `roster` of
/// `(kind, spawn_args, hp)` triples.
///
/// Identical run-side setup to [`enter_combat`] (player HP, master-deck →
/// draw pile, relic mirror, act snapshot, Setup→PlayerTurnStart advance);
/// the only difference is that each enemy's HP and [`MonsterSpawnArgs`]
/// come pre-resolved from the caller rather than from a pinned
/// [`EncounterSpec`]. This lets the run loop roll roster randomizers +
/// per-monster starting HP from the content [`crate::encounters::EncounterDef`]
/// table while reusing one combat-assembly path.
#[must_use]
pub fn enter_combat_from_roster(
    rs: &RunState,
    roster: &[(MonsterKind, MonsterSpawnArgs, i32)],
    room_type: sts2_core::runstate::RoomType,
) -> CombatState {
    enter_combat_from_roster_in_slots(rs, roster, &[], room_type)
}

/// [`enter_combat_from_roster`] for an encounter with a slot model:
/// `member_slots` (an [`crate::encounters::EncounterDef::member_slots`]) is
/// stamped onto the roster right after it spawns, BEFORE `start_combat`.
///
/// C# names every slot in `GenerateMonstersWithSlots`, before the combat
/// starts, so a summon that happens inside combat entry already sees them:
/// Whispering Earring auto-plays turn 1 inside `start_player_turn`, and a
/// Void Form among those plays runs the whole enemy turn there too — a
/// Fabricator's opening spawn then lands at `Encounter.GetNextSlot`
/// (Fabricator.cs:115) and `CombatManager.AddCreature` re-sorts by slot
/// (CombatState.cs:678). Stamping after entry left the summoner slot-less at
/// that moment, so its bots were appended behind it (Regent seed 6673,
/// v0.107.1). An empty `member_slots` is the slot-less entry.
#[must_use]
pub fn enter_combat_from_roster_in_slots(
    rs: &RunState,
    roster: &[(MonsterKind, MonsterSpawnArgs, i32)],
    member_slots: &[u8],
    room_type: sts2_core::runstate::RoomType,
) -> CombatState {
    enter_combat_from_roster_for_encounter(rs, roster, member_slots, room_type, false)
}

/// [`enter_combat_from_roster_in_slots`] for a known encounter:
/// `encounter_is_weak` is its C# `EncounterModel.IsWeak`
/// ([`sts2_core::run_room_gen::encounter_is_weak`]), which a Dread combat
/// under `WaterfallGiantDominion` reads for its Explosive amount
/// (`WaterfallGiantDominion.cs:44-59`, GH #1346). It changes nothing else.
#[must_use]
pub fn enter_combat_from_roster_for_encounter(
    rs: &RunState,
    roster: &[(MonsterKind, MonsterSpawnArgs, i32)],
    member_slots: &[u8],
    room_type: sts2_core::runstate::RoomType,
    encounter_is_weak: bool,
) -> CombatState {
    use sts2_core::runstate::RoomType;
    // Carry the run's ascension level into combat so monster HP
    // (ToughEnemies, >= A8) and attack damage (DeadlyEnemies, >= A9)
    // scale per the C# `GetValueIfAscension` branches. Without this the
    // combat-side `state.ascension` stayed 0 and every enemy was spawned
    // at non-ascension stats regardless of the run's ascension.
    // Carry the run's RNG into the combat. C# has ONE persistent
    // `RunState.Rng` (a `RunRngSet`) for the whole run; combat reads its
    // named sub-streams cumulatively — enemy intents off `RunRng.MonsterAi`
    // (`MonsterModel.RollMove` → `RunRng.MonsterAi`), the deck shuffle off
    // `RunRng.Shuffle` (`PopulateCombatState(RunState.Rng.Shuffle, …)`), HP
    // off `RunRng.Niche`. Cloning `rs.rng` in (and writing it back in
    // [`exit_combat`]) makes the combat advance those same streams instead of
    // the default seed-0 set the builder used to leave in place — the latter
    // gave every full-run combat wrong enemy intents / draw order (the
    // `monster_ai` half of bead `sts2-rs-jenwp` M3b; the run_parity lockstep
    // diverged on enemy damage at the first combat). `rs.rng.niche` was
    // already advanced by the caller's per-monster HP roll, so the clone
    // captures the post-HP cursor. `state.rng` (the legacy non-stream combat
    // RNG, no C# analog) is seeded deterministically from the run's master
    // seed to match the combat-parity builder (`sts2-py` lib.rs).
    let mut state = CombatState {
        // What the fight thresholds: the run's level, or in Blitz the
        // ToughEnemies / DeadlyEnemies part of its level set (GH #1347).
        ascension: rs.combat_ascension(),
        // The run's game build rides into combat beside ascension (GH #787).
        game_version: rs.game_version,
        // So does its game mode (GH #1346).
        game_mode: rs.game_mode,
        // No C# analog; seeded from the master seed as-is (a `uint` in
        // v0.107.1, so `from_seed` == the old `Rng::new(seed as i32)`).
        rng: sts2_core::dotnet_rng::Rng::from_seed(rs.rng.seed),
        run_rng: rs.rng.clone(),
        // Agent mode plays the game's real turn-start screens (GH #1642).
        interactive_turn_start_picks: rs.has_agent_decisions() || (rs.headless_test_mode && rs.interactive_card_transform),
        pending_loss_revived: false,
        ..CombatState::default()
    };

    // Carry the run's character class into combat. C# combats know the
    // player's `Character`; the Rust full-run combat builder left
    // `player.character == None` (the `CombatState::default()` value),
    // which silently broke character-gated combat-start setup. The most
    // load-bearing case is the Defect orb belt: `orbs::channel_orb` only
    // grants the canonical 3-slot belt when
    // `player.character == Some(Defect)` — otherwise a zero-capacity belt
    // gets the Ironclad-style TEMPORARY 1-slot belt (`AddSlots(1)`), so the
    // Defect's second channel (Cracked Core's combat-start Lightning, then
    // a Zap) overflow-EVOKES the first orb instead of holding both. That
    // surfaced in run_parity as an early "enemies_hp" divergence
    // (e.g. RP40 Nibbit `cs=[42] rs=[33]`: Rust evoked a Lightning on the
    // 2nd channel for 9 immediate damage C# never dealt). The combat-from-
    // dict builder (`sts2-py` lib.rs) already sets `character: Some(..)`;
    // mirror it here. Bead `sts2-rs-jenwp` (M3b combat-RNG / Defect orbs).
    state.player.character = Some(rs.character_id);

    state.player.current_hp = rs.current_hp;
    state.player.max_hp = rs.max_hp;
    // Bead `sts2-rs-RP17`: snapshot the run gold into the combat so combat-side
    // relics (`SealOfGold`) can read/spend it; `exit_combat` writes it back.
    state.gold = rs.gold;
    let _ = state.init_player_creature();

    // C# `Player.PopulateCombatState` appends the deck to the draw pile in
    // `Deck.Cards` (master-deck) order via `DrawPile.AddInternal` and THEN
    // `RandomizeOrderInternal` shuffles it. `add_card_to_draw_pile` inserts
    // at the FRONT (top-of-draw semantics for mid-combat card generation),
    // so iterating the deck forward would build a *reversed* pre-shuffle
    // pile — and the same Fisher-Yates (`run_rng.shuffle`, same cursor)
    // applied to a reversed list yields a different opening hand than C#.
    // Feed the deck in REVERSE so the front-inserts land the pre-shuffle
    // pile in forward master-deck order, matching C#'s append. Bead
    // `sts2-rs-jenwp` (M3b — first-combat draw parity).
    // Each combat copy's master card (C# `cardModel.DeckVersion = item`,
    // `Player.cs:811`) is recorded as a `DeckLink` over the contiguous uids
    // this loop allocates, so a stolen or scaled card finds its permanent card
    // by identity, not by its (possibly combat-upgraded) state.
    let first_uid = u32::try_from(state.cards.len() + 1).expect("cards arena fits in u32");
    for card in rs.master_deck.iter().rev() {
        let _ = state.add_card_to_draw_pile(*card);
    }
    state.deck_link = Some(sts2_core::DeckLink {
        first_uid,
        len: u32::try_from(rs.master_deck.len()).expect("deck fits in u32"),
    });

    // Bead `sts2-rs-01o`: seed the combat-side potion belt from the
    // run-level belt so potions procured out of combat (Lost Coffer,
    // PhialHolster, Tiny Mailbox …) are drinkable this fight; `exit_combat`
    // writes the survivors back.
    state.player.potions.clear();
    state.player.potions.extend(rs.potions.iter().copied());
    // Physical slot mapping rides along (C# `_potionSlots` hole
    // semantics) so a mid-combat drink + later drop keeps slot order.
    // A desynced run-level mapping (fixture pushed `rs.potions` raw)
    // falls back to the compact 0..len identity.
    state.player.potion_slot_indices.clear();
    if rs.potion_slot_indices.len() == rs.potions.len() {
        state
            .player
            .potion_slot_indices
            .extend(rs.potion_slot_indices.iter().copied());
    } else {
        for i in 0..state.player.potions.len() {
            state.player.potion_slot_indices.push(i as u8);
        }
    }
    // Bead `sts2-rs-eysmt`: carry the run's potion-slot cap (C#
    // `Player.MaxPotionCount`, default `initialMaxPotionSlotCount == 3`)
    // into combat so slot-filling potions (EntropicBrew / Alchemize /
    // DelicateFrond) fill only up to the player's real slot count rather
    // than the `MAX_POTIONS` = 5 fallback. Not clamped to five: C#
    // `MaxPotionCount` is the slot list length (Player.cs:42-43).
    state.player.potion_slots = u8::try_from(rs.potion_belt_cap()).unwrap_or(u8::MAX);

    // Relic mirror (bead `sts2-rs-pfiwm`): materialize every
    // run-carried relic into a combat-side [`sts2_core::Relic`] row so
    // its registered listeners fire. The per-relic listeners self-guard
    // via `player_owns_relic(state, kind)` and the global dispatch
    // registry is installed once, so a non-empty `state.relics` keyed
    // by [`sts2_core::RelicKind`] is all that is required — no per-relic
    // wiring here.
    //
    // - **Order** is preserved from `rs.relics`: relic trigger order is
    //   observable (C# iterates the owned list in pickup order; see
    //   `sts2-rs-m4jaj` for the owned-list dispatch order).
    // - **Counter** is seeded from the run-side `relic_counters`
    //   (cross-combat countdown / accumulator state — EmberTea,
    //   Nunchaku, LavaLamp's took-damage flag …), falling back to
    //   [`sts2_core::RelicKind::initial_counter`] for a relic that has
    //   never been through a combat (the run side starts
    //   `relic_counters` empty and does not initialize at pickup).
    // - The five W9 Neow reward relics map to `None` via
    //   [`sts2_core::RelicId::to_relic_kind`] (no combat behavior) and
    //   are skipped (bead `sts2-rs-4rwv4`).
    //
    // This subsumes the former LavaLamp-only shim; LavaLamp now flows
    // through the general path (its `reset_lava_lamp_flag` run-side
    // reset before combat still applies).
    //
    // The rows are collected first and handed over in one `extend`: every
    // `RelicStore` write rebuilds its per-combat relic plan (M01).
    let mut relics = Vec::with_capacity(rs.relics.len());
    for (i, &relic_id) in rs.relics.iter().enumerate() {
        let Some(kind) = relic_id.to_relic_kind() else {
            continue;
        };
        let counter = rs
            .relic_counters
            .get(&relic_id)
            .copied()
            .unwrap_or_else(|| kind.initial_counter());
        let raw = u32::try_from(i + 1).expect("relic count fits in u32");
        relics.push(sts2_core::Relic {
            id: NonZeroU32::new(raw).expect("non-zero"),
            kind,
            counter,
            // ToyBox wax/melt state rides along so the combat-side hook
            // filter (C# `CombatState.cs:130-137`) sees the same disabled
            // relics the run does. A melted relic still occupies its slot.
            is_wax: rs.wax_relics.contains(&relic_id),
            is_melted: rs.melted_relics.contains(&relic_id),
        });
    }
    state.relics.extend(relics);

    state.act_index = rs.act_index;
    state.total_floor = u16::try_from(rs.csharp_total_floor().max(0)).unwrap_or(u16::MAX);

    spawn_roster(&mut state, roster);
    // Slot model before anything can summon (see the doc comment). Inert for
    // an empty `member_slots`; every shipped roster is already slot-ascending,
    // so this only informs a later add.
    state.assign_encounter_slots(member_slots);

    // `FurCoat.BeforeCombatStart` (FurCoat.cs:130-149): on one of the relic's
    // marked map points every hittable (living) enemy is set to 1 HP
    // (`CreatureCmd.SetCurrentHp(item, 1)`, max HP untouched).
    let fur_coat_room = fur_coat_marks_current_room(rs);
    if fur_coat_room {
        for &uid in &state.enemy_uids {
            if let Some(c) = state.creatures.iter_mut().find(|c| c.id == uid.0) {
                if c.current_hp > 0 {
                    c.current_hp = c.current_hp.min(1);
                }
            }
        }
    }

    // Bead `sts2-rs-9i1c2`: advance through Setup → PlayerTurnStart →
    // PlayerPlayPhase so the returned state is in the resting phase the
    // dispatch table's `play_card` / `end_turn_dispatch` callers expect.
    // Mirrors Python's `enter_combat` which calls `start_combat` +
    // `start_player_turn` before returning to the agent. Without this,
    // the first `combat_loop::play_card` debug-asserts on
    // `state.phase == PlayerPlayPhase` (combat_loop.rs:619-ish family).
    // Plumb the room-type flags onto the combat BEFORE the opening hand is
    // drawn inside `start_player_turn` (→ `dispatch_modify_hand_draw`). C#
    // gates these off `RunState.CurrentRoom.RoomType` directly; this Rust
    // two-layer split snapshots the flag onto `CombatState` at setup. Setting
    // them on the RETURNED state would be too late for round-1 draw modifiers
    // — BoomingConch's Ancient relic adds +2 cards on round 1 of an Elite
    // fight via `ModifyHandDraw` (C#
    // `MegaCrit.Sts2.Core.Models.Relics/BoomingConch.cs`: `RoundNumber > 1`
    // OR `CurrentRoom.RoomType != RoomType.Elite` → no bonus). `is_boss`
    // likewise gates SwordOfStone's elite-victory counter and the
    // StoneCracker boss draw-pile-upgrade.
    state.is_elite = room_type == RoomType::Elite;
    state.is_boss = room_type == RoomType::Boss;
    // GH #1346: the Dread dominion acts on every combat of the act but the
    // act's boss fights (`DreadRunModel.BeforeRoomEntered` clears it there).
    state.dominion = if room_type == RoomType::Boss {
        None
    } else {
        rs.act_dominion()
    };
    // `start_combat` keeps this note across its log reset; only a dominion
    // reads it.
    state.combat_log.dread_weak_encounter = encounter_is_weak && state.dominion.is_some();

    // EnemiesMind: propagate `EnemyAiMode` and carry run-level `FairIntelMemory`
    // into combat BEFORE `start_combat` (so Turn-1 initial rolls & BeforeCombatStart
    // relic triggers observe/update them).
    state.enemy_ai_mode = rs.enemy_ai_mode;
    if !rs.fair_intel.is_empty() {
        state.em_mut().fair_intel = rs.fair_intel.clone();
    }

    let _ = sts2_core::combat_loop::start_combat(&mut state);
    // v0.113.0 Wuppy: its `BeforeCombatStart` summon (inside `start_combat`)
    // gives the pet a placeholder max HP, because the relic's saved `MaxHp`
    // is run state the combat does not carry; set the real one here
    // (`Wuppy.SummonPet` → `CreatureCmd.SetMaxHp(pet, MaxHp)`, which clamps
    // the current HP).
    set_wuppy_max_hp(&mut state, rs);
    // `start_combat` resets the combat log, so the summon clamp
    // (`FurCoat.AfterCreatureAddedToCombat`) is armed after it.
    state.combat_log.fur_coat_one_hp = fur_coat_room;
    if let Some(em) = state.em.0.as_mut() {
        if let Some(pending) = em.pending_enemy_decision.as_mut() {
            if let sts2_core::EnemyRollStage::CombatStart {
                needs_start_player_turn,
                ..
            } = &mut pending.stage
            {
                *needs_start_player_turn = true;
            }
            return state;
        }
    }
    let _ = sts2_core::combat_loop::start_player_turn(&mut state);

    state
}

/// Give a summoned Wuppy pet the run's saved `MaxHp`
/// ([`RunState::wuppy_max_hp`]), clamping its current HP to it. No-op without
/// a Wuppy in the fight.
fn set_wuppy_max_hp(state: &mut CombatState, rs: &RunState) {
    let max_hp = rs.wuppy_max_hp();
    let Some(pet) = state
        .creatures
        .iter_mut()
        .find(|c| c.species == Some(MonsterKind::Wuppy))
    else {
        return;
    };
    pet.max_hp = max_hp;
    pet.current_hp = pet.current_hp.min(max_hp);
    let hp = pet.current_hp;
    sts2_core::combat_loop::sync_wuppy_relic_counter(state, hp);
}

/// `true` when the room being entered is one of Fur Coat's marked map points
/// (C# `GetMarkedCoords().Contains(CurrentMapPoint.coord)`, FurCoat.cs:133).
/// A melted relic's hooks do not fire.
fn fur_coat_marks_current_room(rs: &RunState) -> bool {
    if !rs.owns_active_relic(sts2_core::RelicId::FurCoat) {
        return false;
    }
    let (Some(map), Some(coord)) = (
        rs.current_act_map.as_ref(),
        rs.current_room.as_ref().and_then(|r| r.map_coord),
    ) else {
        return false;
    };
    map.is_marked_by(coord, sts2_core::RelicId::FurCoat)
}

/// Write combat results back to `rs`.
///
/// What's wired (thin slice):
/// - `rs.current_hp ← state.player.current_hp` (clamped to
///   `rs.max_hp` defensively — combat-side healing shouldn't exceed
///   max_hp, but the floor is what we read back regardless).
///
/// What is **not** wired here (per module docs):
/// - Gold drops (no Reward layer at this pin).
/// - Reward queueing (`offer_card_reward` etc. — P9.1.e).
/// - `pending_combat_gold_loss` drain — already a `RunState` method
///   and called explicitly by the DEBT-relic flow.
///
/// What IS wired:
/// - Relic-counter flushback — each run-carried relic's combat-side
///   `counter` is written back into `rs.relic_counters` keyed by
///   `RelicId` (symmetric with the `enter_combat` mirror). Bead
///   `sts2-rs-pfiwm`.
/// - FishingRod every-3rd-combat deck upgrade (bead
///   `sts2-rs-v0107-content-port-wb8lk.6`).
///
/// FishingRod's `Combats` DynamicVar period (v0.107.1 `FishingRod.cs:40`,
/// `new DynamicVar("Combats", 3m)`).
const FISHING_ROD_COMBATS: i32 = 3;

pub fn exit_combat(rs: &mut RunState, combat: &CombatState) {
    // EnemiesMind: persist observed `FairIntelMemory` across combats within this run.
    if let Some(fi) = combat.fair_intel() {
        rs.fair_intel = fi.clone();
    }
    // Write the combat-side max_hp back to the run BEFORE clamping current_hp.
    // C# shares one Player object across CombatManager/RunState, so in-combat
    // max-HP gains (Feed kill -> CreatureCmd.GainMaxHp, FruitJuice potion, etc.)
    // persist run-wide with no writeback. Rust's two-layer split copies max_hp
    // IN at enter_combat but previously never copied it OUT, silently dropping
    // every combat-side max-HP change and even clamping current_hp to the stale
    // value. `combat.player.max_hp` is kept in sync by `creature_gain_max_hp`.
    rs.max_hp = combat.player.max_hp;
    rs.current_hp = combat.player.current_hp.min(rs.max_hp);

    // Bead `sts2-rs-01o`: write the combat-side potion belt back to the
    // run-level belt, so potions drunk this fight are gone and any kept
    // ones persist to the next room. Combat-only potions added at fight
    // start (e.g. PetrifiedToad's Potion-Shaped Rock) currently round-
    // trip too — a faithfulness nuance left for a follow-up.
    rs.potions = combat.player.potions.iter().copied().collect();
    // Carry the physical slot mapping back too — holes drunk this fight
    // must keep steering where the next reward-claim drop lands.
    rs.potion_slot_indices =
        if combat.player.potion_slot_indices.len() == combat.player.potions.len() {
            combat.player.potion_slot_indices.iter().copied().collect()
        } else {
            (0..rs.potions.len() as u8).collect()
        };

    // Relic-counter flushback (bead `sts2-rs-pfiwm`): write each
    // run-carried relic's combat-side `counter` back into
    // `rs.relic_counters` keyed by [`sts2_core::RelicId`], so
    // cross-combat countdown / accumulator state persists to the next
    // room. This is the symmetric inverse of the `enter_combat` mirror
    // and subsumes the former LavaLamp-only flushback — e.g. the
    // run-side `modify_card_reward_options_late` listener (bead
    // `sts2-rs-67co3`) reads LavaLamp's post-combat "took damage" flag,
    // and EmberTea / Nunchaku persist their decremented countdowns.
    //
    // Keyed by walking `rs.relics` (the run's own owned list): each
    // `RelicKind` maps back to a unique `RelicId`, and combat-only rows
    // not carried by the run are ignored. Disjoint-field borrow of
    // `rs.relics` (read) and `rs.relic_counters` (write).
    for &relic_id in &rs.relics {
        let Some(kind) = relic_id.to_relic_kind() else {
            continue;
        };
        if let Some(r) = combat.relics.iter().find(|r| r.kind == kind) {
            // Belt Buckle's counter is its `DexterityApplied` latch, which
            // C# `BeltBuckle.AfterCombatVictory` clears (both builds).
            let counter = if kind == sts2_core::RelicKind::BeltBuckle {
                0
            } else {
                r.counter
            };
            rs.relic_counters.insert(relic_id, counter);
        }
    }

    // Bead `sts2-rs-run-rest-option`: PumpkinCandle (v0.107.1)
    // `AfterCombatEnd` decrements its `KindleCount` by 1, floored at 0
    // (C# `MegaCrit.Sts2.Core.Models.Relics/PumpkinCandle.cs:71-75`:
    // `KindleCount = Math.Max(KindleCount - 1, 0)`). The count lives in
    // `rs.relic_counters[PumpkinCandle]` (mirrored into combat by
    // `enter_combat` and flushed back above); apply the per-combat
    // decay here so the +1-max-energy window lasts exactly 5 combats
    // per Rekindle. Owner-gated. Runs before post-combat reward
    // fan-out, so the pickup-combat's Rekindle (a post-combat reward)
    // isn't clobbered.
    if rs.owns_active_relic(sts2_core::RelicId::PumpkinCandle) {
        if let Some(c) = rs
            .relic_counters
            .get_mut(&sts2_core::RelicId::PumpkinCandle)
        {
            *c = (*c - 1).max(0);
        }
    }

    // Bead `sts2-rs-nfoh0`: ForbiddenGrimoirePower.AfterCombatEnd. C#
    // `ForbiddenGrimoirePower.cs` loops `Amount` times calling
    // `room.AddExtraReward(player, new CardRemovalReward(player))` — i.e. each
    // stack adds one "remove a card from your deck" reward to the post-combat
    // reward set. In this codebase's two-layer split the combat-side
    // `after_combat_end` power hook is read-only (`&CombatState`) and cannot
    // reach the run-level reward queue, so the `exit_combat` seam — the
    // designated place combat-end state becomes run effects — is where the
    // translation belongs (mirroring C#'s `CombatRoom` bridging combat + its
    // rewards). Read the player's stacks via the mirror+legacy union and stage
    // that many card-removal picks; `RunManager::drain_pending_rewards`
    // resolves them through `remove_cards_from_deck`. This generalizes to the
    // other `AddExtraReward` powers (Heist / Swipe / Royalties / TheHunt) as
    // they are ported — each adds its own arm here.
    //
    // A fight whose encounter gives no rewards (Battleworn Dummy,
    // `ShouldGiveRewards => false`) offers an empty set
    // (`RewardsCmd.OfferForRoomEnd` → `EmptyForRoom`, `RewardsCmd.cs:26-29`),
    // so none of the room's extras below (Grimoire, Royalties, Heist) are
    // offered on v0.107.1. Ported from manojnuthakki/spire-mentor 9262b2d6e.
    // v0.111.0's `BattlewornDummy.Resume` instead concatenates
    // `combatRoom.ExtraRewards` after its own setting reward and offers the
    // lot (`BattlewornDummy.cs:110-116`) — unless the dummy ran out of time,
    // which returns before any reward (`:76-79`).
    //
    // A Boss room in the last act is empty too before v0.113.0:
    // `RewardsSet.WithRewardsFromRoom` returns before the `ExtraRewards`
    // merge (`RewardsSet.cs:91-94` in v0.107.1 and v0.111.0). That covers the
    // final boss and the A10 first boss. v0.113.0 only skips the room's
    // default rewards there and still merges `combatRoom.ExtraRewards`
    // (`RewardsSet.cs:96-103`), so Royalties / Heist / Grimoire pay out at
    // the last-act boss too. Rust's `act_index` is 1-based, so the last act
    // is `>= 3`, the same predicate `RunManager::exit_combat_and_transition`
    // uses.
    let last_act_boss = rs.act_index >= 3
        && rs.current_room.map(|r| r.room_type) == Some(sts2_core::runstate::RoomType::Boss)
        && rs.game_version < sts2_core::GameVersion::V0_113_0;
    let room_gives_rewards = !last_act_boss
        && match &rs.event_combat {
            Some(req) => {
                req.encounter.grants_base_room_rewards()
                    || (rs.game_version >= sts2_core::GameVersion::V0_111_0
                        && matches!(
                            req.encounter,
                            sts2_core::events::EventEncounter::BattlewornDummy(_)
                        )
                        && !combat.event_combat_timed_out)
            }
            None => true,
        };
    let grimoire_stacks = combat.player_power_amount(sts2_core::PowerKind::ForbiddenGrimoire);
    if room_gives_rewards && grimoire_stacks > 0 {
        rs.add_card_removal_reward(grimoire_stacks as u32);
    }

    // Bead `sts2-rs-RP15`: combat gold-reward proportion. C#
    // `CombatRoom.cs:216` `GoldProportion = 1 - EscapedCreatures.Count /
    // Encounter.MonstersWithSlots.Count` — every monster that FLEES
    // (`Intent::Escape`, e.g. a ThievingHopper after a steal) shrinks the gold
    // reward; all fled ⇒ 0 gold. Total = the spawned enemy roster
    // (`enemy_uids`; mid-combat summons aren't in C#'s `MonstersWithSlots`, but
    // an escaping summon is a non-issue here). The gold roll
    // (`apply_combat_gold_and_potion` → `roll_encounter_gold`) reads this.
    //
    // v0.107.1 GremlinMercNormal override (bead `…wb8lk.12`):
    // `GremlinMercNormal.CalculateGoldProportion` (`GremlinMercNormal.cs:50-68`)
    // replaces the base `1 - escaped/total` for that ONE encounter — 1.0 if no
    // FatGremlin escaped, 0.5 if a FatGremlin escaped WITHOUT stealing (was 0%
    // under the base formula), 0.0 if it escaped WITH stolen gold. STILL NOT
    // wired here, but the reason has narrowed: bead
    // `sts2-rs-surprise-death-spawn` ported `SurprisePower.AfterDeath`
    // (`monsters::act1_underdocks::surprise_after_death_spawn`), so the
    // SneakyGremlin + FatGremlin now spawn and the FatGremlin's `Intent::Escape`
    // can fire — the `fat_gremlin_escaped` branch is REACHABLE from here on.
    // What is still missing is a per-creature escape record (the engine only
    // counts `combat.escaped_creatures`), which is what the 0.5-vs-0.0 split
    // keys off; `ThieveryPower.Steal` accumulation IS ported now (GH #368.4,
    // and GH #604 wired its `HeistPower` gold-back below).
    // Follow-up; the base formula below is what actually runs.
    let total_monsters = combat.enemy_uids.len();
    rs.last_combat_gold_proportion = if let Some(p) = gremlin_merc_proportion(combat) {
        p
    } else if total_monsters == 0 {
        1.0
    } else {
        1.0 - f64::from(combat.escaped_creatures) / total_monsters as f64
    };

    // Bead `sts2-rs-RP17`: write back the combat-time gold (SealOfGold's
    // per-turn `-5` spends). `enter_combat` snapshotted `rs.gold` in and nothing
    // outside combat touched it meanwhile, so this applies exactly the in-combat
    // delta (a no-op for combats with no gold-spending relic). Runs BEFORE the
    // reward gold (`apply_combat_gold_and_potion`), matching C# (gold spent
    // during the fight, rewards added after).
    rs.gold = combat.gold;

    // Run-master propagation for scaling cards (C# `DeckVersion.BuffFromPlay`).
    // The Scythe and Genetic Algorithm `OnPlay` buff BOTH the combat copy AND
    // the run-master deck card (`(base.DeckVersion as TheScythe)?.BuffFromPlay`,
    // `TheScythe.cs:73`; `GeneticAlgorithm.cs:69`) — the increase is a
    // `[SavedProperty]`, so the growth persists for the whole run. In this
    // two-layer split the combat copy's run-persistent stat carries the
    // accumulated value; fold it back onto the corresponding master-deck card
    // so the next combat starts boosted. Bead `sts2-rs-RP114`, GH #838.
    propagate_scaling_cards_to_master_deck(rs, combat);
    // Goopy bumps the deck copy's enchantment amount on every play
    // (`Goopy.AfterCardPlayed`: `DeckVersion.Enchantment.Amount++`), GH #952.
    propagate_goopy_to_master_deck(rs, combat);
    // ShowOff's kill raises the deck copy's Aim too (`ShowOff.IncreaseAim`:
    // `(base.DeckVersion as ShowOff)?.IncreaseAim(amount)`), GH #1337.
    propagate_show_off_to_master_deck(rs, combat);

    // Bead `sts2-rs-RP13`: ThievingHopper / SwipePower run-deck steal. C#
    // `SwipePower.Steal` permanently removes the stolen card from the run deck
    // (`CardPileCmd.RemoveFromDeck(card.DeckVersion)`); a thief that DIES
    // restores it (`SwipePower.BeforeDeath`), which the combat already recorded
    // as `reclaimed`. Drop each stolen card from `master_deck`; the
    // reclaimed ones wait on `pending_swipe_returns` for the reward claim.
    // Runs AFTER the folds above, which pair combat cards with master-deck
    // cards by index: removing first would shift those indices.
    remove_swiped_cards_from_master_deck(rs, combat);

    // Flush the combat's RNG streams back to the run. C# uses ONE
    // `RunState.Rng` for the whole run, so a combat's advances to
    // `MonsterAi` / `Shuffle` / `Niche` (intents, draws, mid-combat summon
    // HP) persist to the next room. [`enter_combat_from_roster`] cloned
    // `rs.rng` in; this writes the post-combat cursors back. Streams the
    // combat never touched (`run_manager`, `up_front`, the player reward
    // streams, …) round-trip unchanged, so this is the exact symmetric
    // inverse of the carry-in. Bead `sts2-rs-jenwp` (M3b monster_ai).
    rs.rng = combat.run_rng.clone();

    // `ImprovementPower.AfterCombatEnd` (Mad Science's Improvement rider,
    // `ImprovementPower.cs`): upgrade `Amount` random upgradable DECK cards,
    // each drawn by `Rng.CombatCardSelection.NextItem` off a list built once
    // and shrunk per pick. The combat side applied the power but nothing read
    // it, so the deck card stayed unupgraded (act23 Necrobinder:1003, GH #1054
    // item 6). After the flushback for the same reason as FishingRod.
    //
    // MUST run BEFORE FishingRod: C# `Hook.AfterCombatEnd` walks
    // `runState.IterateHookListeners(combatState)`, whose combat half yields
    // each creature's Powers and THEN its player's Relics
    // (`CombatState.cs:116-131`, both builds). The streams differ, but each
    // builds its upgradable list after the other has upgraded, so the order
    // changes which cards get picked.
    let improvement = combat.player_power_amount(sts2_core::PowerKind::Improvement);
    if combat.player_won && improvement > 0 {
        let mut upgradable: Vec<usize> = rs
            .master_deck
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_upgradable())
            .map(|(i, _)| i)
            .collect();
        for _ in 0..improvement {
            if upgradable.is_empty() {
                break;
            }
            let last = i32::try_from(upgradable.len() - 1).unwrap_or(i32::MAX);
            let idx = rs.rng.combat_card_selection.next_int(0, last) as usize;
            let deck_idx = upgradable.remove(idx);
            let version = rs.game_version;
            rs.master_deck[deck_idx].upgrade_for(version);
        }
    }

    // Bead `sts2-rs-v0107-content-port-wb8lk.6`: FishingRod.AfterCombatEnd
    // (v0.107.1 `FishingRod.cs:42-60`). On every normal (`RoomType.Monster`)
    // combat the relic's `CombatsSeen` counter ticks; on every 3rd one it
    // upgrades a random upgradable deck card via the `Niche` stream
    // (`Rng.Niche.NextItem(Deck.Cards.Where(IsUpgradable))`). Elite/Boss
    // rooms are excluded (C# early-returns when `RoomType != Monster`).
    // Run-side because it mutates the master deck (combat-end → run effect),
    // mirroring the Grimoire/Swipe arms above.
    //
    // MUST run AFTER the `rs.rng = combat.run_rng.clone()` flushback above:
    // C# reads the single persistent `RunState.Rng.Niche` in `AfterCombatEnd`,
    // i.e. the cursor AS ADVANCED by the just-finished combat (mid-combat
    // niche draws — summon HP, etc.). Pre-flushback `rs.rng.niche` is still the
    // stale pre-combat cursor (in-combat draws advanced `combat.run_rng`, the
    // clone). Drawing here, after the flushback, both (a) reads the correct
    // post-combat cursor and (b) lets the FishingRod advance persist into the
    // run stream — pre-flushback it would have been clobbered by line 509.
    // C# reaches `Hook.AfterCombatEnd` (where FishingRod ticks) only via
    // `CombatManager.EndCombatInternal`, which fires on a WON combat.
    // `ProcessPendingLoss` (defeat) never calls it, so a lost combat neither
    // advances `CombatsSeen` nor rolls the Niche upgrade. Gate on `player_won`
    // (run-starter-upgrade-flip, part B).
    if combat.player_won
        && rs.owns_active_relic(sts2_core::RelicId::FishingRod)
        && !combat.is_elite
        && !combat.is_boss
    {
        let combats_seen = {
            let counter = rs
                .relic_counters
                .entry(sts2_core::RelicId::FishingRod)
                .or_insert(0);
            *counter = counter.saturating_add(1);
            *counter
        };
        if combats_seen % FISHING_ROD_COMBATS == 0 {
            // `PileType.Deck.GetPile(Owner).Cards.Where(IsUpgradable)` — deck
            // order preserved so the Niche index maps to the same card C#
            // would pick. `NextItem` is `NextInt(0, count)` (maxExclusive),
            // i.e. `next_int(0, count - 1)` inclusive (see `dotnet_rng`).
            let upgradable: Vec<usize> = rs
                .master_deck
                .iter()
                .enumerate()
                .filter(|(_, c)| c.is_upgradable())
                .map(|(i, _)| i)
                .collect();
            if let Ok(last) = i32::try_from(upgradable.len().wrapping_sub(1)) {
                if !upgradable.is_empty() {
                    // v0.113.0: `PlayerRng.NonCombatGeneration.NextItem`.
                    let idx = rs.rng.non_combat_or_niche().next_int(0, last) as usize;
                    let deck_idx = upgradable[idx];
                    let version = rs.game_version;
                    rs.master_deck[deck_idx].upgrade_for(version);
                }
            }
        }
    }

    // `ToyBox.AfterCombatEnd` (`MegaCrit.Sts2.Core.Models.Relics/ToyBox.cs:99-112`):
    //
    // ```
    // CombatsSeen++;
    // if (CombatsSeen % DynamicVars["Combats"] == 0) {
    //     var r = Owner.Relics.FirstOrDefault(r => r != null && r.IsWax && !r.IsMelted);
    //     if (r != null) await RelicCmd.Melt(r);
    // }
    // ```
    //
    // Increment FIRST, then the modulo test — so the first melt lands on the
    // 3rd combat, not the 4th. `CombatsSeen` rides in `rs.relic_counters`
    // (mirrored into / out of combat like every other run-carried counter).
    // Same `player_won` gate as FishingRod above: `Hook.AfterCombatEnd` is
    // reached only from `CombatManager.EndCombatInternal`, which a defeat
    // (`ProcessPendingLoss`) never calls.
    // v0.111.0: `if (IsUsedUp) return;` at the top of `AfterCombatEnd`
    // (decomp ToyBox.cs:101): once `CombatsSeen >= Combats * Relics` the
    // counter stops. v0.107.1 keeps counting (and finds no wax relic left
    // to melt).
    let toy_box_used_up = rs.game_version >= sts2_core::GameVersion::V0_111_0
        && rs
            .relic_counters
            .get(&sts2_core::RelicId::ToyBox)
            .copied()
            .unwrap_or(0)
            >= crate::relics::shop_event::TOY_BOX_COMBATS
                * i32::try_from(crate::relics::shop_event::toy_box_relics(rs.game_version))
                    .unwrap_or(i32::MAX);
    if combat.player_won && !toy_box_used_up && rs.owns_active_relic(sts2_core::RelicId::ToyBox) {
        let combats_seen = {
            let counter = rs
                .relic_counters
                .entry(sts2_core::RelicId::ToyBox)
                .or_insert(0);
            *counter = counter.saturating_add(1);
            *counter
        };
        if combats_seen % crate::relics::shop_event::TOY_BOX_COMBATS == 0 {
            // Melting does NOT remove the relic — it stays in `rs.relics`
            // (and so keeps counting for relic-count effects and the shop's
            // already-owned exclusion); it only drops out of every hook
            // listener list. `None` once all 4 wax relics are gone.
            let _ = rs.melt_next_wax_relic();
        }
    }

    // The extra rewards below are collected off the reward screen, after
    // every `AfterCombatEnd` hook above has run: a Toy Box melt has already
    // taken a wax Bowler Hat out of `ModifyGoldGained` (Regent loadout
    // v0.111.0 seed 7135: Royalties paid 30, not 37).
    //
    // They are fixed-amount `GoldReward`s the fight added to its room (C#
    // `CombatRoom.AddExtraReward`), queued here in insertion order and
    // collected by `RunState::grant_extra_reward_gold` right after the room's
    // base gold and before its potion (`RewardsSet` sorts the set by
    // `RewardsSetIndex`: gold 1, potion 2). Victory-gated: a lost combat
    // never shows the rewards screen. Queued AFTER the RP17
    // `rs.gold = combat.gold` writeback, so nothing clobbers them.
    //
    // GH #604: `HeistPower.BeforeDeath` gold-back (`HeistPower.cs`) adds a
    // `GoldReward(Amount, wasGoldStolenBack: true)` when the gremlin CARRYING
    // the merc's stolen gold is killed; a gremlin that flees keeps it. The
    // engine banks the amount on `CombatState::heist_recovered_gold` at the
    // damage-death chokepoint. Added mid-combat, so ahead of Royalties.
    if combat.player_won && room_gives_rewards && combat.heist_recovered_gold > 0 {
        rs.pending_extra_reward_gold
            .push(combat.heist_recovered_gold);
    }
    // Royalties (`RoyaltiesPower.AfterCombatEnd` ->
    // `room.AddExtraReward(player, new GoldReward(Amount))`): each stack the
    // Regent's `RoyaltiesCard` applied is worth 1 gold on a won combat.
    if combat.player_won && room_gives_rewards {
        let royalties_stacks = combat.player_power_amount(sts2_core::PowerKind::Royalties);
        if royalties_stacks > 0 {
            rs.pending_extra_reward_gold.push(
                sts2_core::powers::regent::royalties_gold_on_victory(royalties_stacks),
            );
        }
    }
}

/// Remove each card stolen by a surviving/escaped `SwipePower` thief
/// (`ThievingHopper`) from the run `master_deck`, mirroring C#
/// `SwipePower.Steal` → `CardPileCmd.RemoveFromDeck(card.DeckVersion)`. Entries
/// the combat flagged `reclaimed` (the thief died → `SwipePower.BeforeDeath`
/// restored the card) are skipped, so a killed thief leaves the deck unchanged.
///
/// Each entry is paired to its `master_deck` card by its deck link
/// ([`sts2_core::SwipeStolen::deck_index`], C# `DeckVersion`), so a card
/// upgraded only in this fight (Armaments) still removes its unupgraded
/// permanent card; a combat built without a run deck falls back to the first
/// `(card_id, upgraded)` match ([`sts2_core::resolve_stolen_deck_index`]). A
/// stolen card with no master-deck match is silently skipped (defensive; the
/// steal's `DeckVersion != null` filter guarantees a match in practice). Bead
/// `sts2-rs-RP13`.
///
/// A reclaimed card does not keep its old slot: C# removed it from the deck at
/// the steal, and the thief's death hands it back as a `SpecialCardReward`
/// (SwipePower.cs:51-53) whose `OnSelect` is `CardPileCmd.Add(_card,
/// PileType.Deck)` (SpecialCardReward.cs:79) — an append. So it leaves its
/// slot and is stashed on [`RunState::pending_swipe_returns`];
/// `RunManager::exit_combat_and_transition` appends it with the deck-add hooks
/// after the run-side `AfterCombatEnd` / `AfterCombatVictory` hooks. The deck
/// order seeds every later combat's shuffle (Defect act23 seed 1005: the next
/// fight's opening hand differed).
fn remove_swiped_cards_from_master_deck(rs: &mut RunState, combat: &CombatState) {
    let mut taken = combat.unreclaimed_stolen_deck_indices(&rs.master_deck);
    let mut reclaimed: Vec<usize> = Vec::new();
    for stolen in combat.swipe_stolen.iter().filter(|s| s.reclaimed) {
        let mut excluded = taken.clone();
        excluded.extend_from_slice(&reclaimed);
        if let Some(i) = sts2_core::resolve_stolen_deck_index(&rs.master_deck, stolen, &excluded) {
            reclaimed.push(i);
        }
    }
    let returned: Vec<_> = reclaimed.iter().map(|&i| rs.master_deck[i]).collect();
    taken.extend_from_slice(&reclaimed);
    taken.sort_unstable();
    for idx in taken.into_iter().rev() {
        rs.master_deck.remove(idx);
    }
    // Not appended here: the `SpecialCardReward` is claimed on the reward
    // screen, after the run-side `AfterCombatEnd` / `AfterCombatVictory`
    // hooks (Pael's Tooth's return lands first, Ironclad seed 2151 act 2).
    // `RunManager::exit_combat_and_transition` adds these through the hooked
    // deck add.
    rs.pending_swipe_returns.extend(returned);
}

/// Fold each combat-side scaling card's accumulated run-persistent stat (`base_damage` or
/// `base_block`, per
/// [`sts2_core::cards::run_persistent_scaled_stat`])
/// back onto its master-deck source (C# `DeckVersion.BuffFromPlay`).
///
/// A run combat pairs each master card with its own combat copy through
/// [`CombatState::deck_link`] (C# `DeckVersion`), so a copy upgraded only in
/// the fight still feeds its unupgraded master. Without a link (a combat
/// built without the run deck) instances are paired by `(card_id, upgraded)`
/// in master-deck order. The
/// combat arena (`combat.cards`) holds the original deck cards reversed (the
/// deck is fed to the draw pile via `.rev()` front-inserts — see
/// [`enter_combat_from_roster`]), and mid-combat-generated cards are appended
/// after; pairing same-`(id, upgraded)` instances by their respective stable
/// orders matches the combat copy back to its master row. For each pair the
/// master card's stat is set to the combat copy's accumulated value
/// (which started equal to the master's at `enter_combat` and only grew),
/// guarded by `max` so a never-played scaler can't shrink the master value.
fn propagate_scaling_cards_to_master_deck(rs: &mut RunState, combat: &CombatState) {
    use sts2_core::cards::CardId;

    // Distinct scaler ids present in the master deck (tiny set; usually 0–1).
    let mut scaler_ids: SmallVec<[(CardId, sts2_core::cards::RunScaledStat); 2]> = SmallVec::new();
    for c in &rs.master_deck {
        if let Some(stat) = sts2_core::cards::run_persistent_scaled_stat(c.card_id) {
            if !scaler_ids.iter().any(|&(id, _)| id == c.card_id) {
                scaler_ids.push((c.card_id, stat));
            }
        }
    }

    // With the combat's deck link, each master card takes its OWN combat
    // copy's value (C# `DeckVersion.BuffFromPlay`), whatever combat-only change
    // (an Armaments upgrade) that copy went through.
    if let Some(link) = combat
        .deck_link
        .filter(|l| l.len as usize == rs.master_deck.len())
    {
        for (i, m) in rs.master_deck.iter_mut().enumerate() {
            let Some(stat) = sts2_core::cards::run_persistent_scaled_stat(m.card_id) else {
                continue;
            };
            let Some(c) = link
                .uid_of(i)
                .and_then(|uid| combat.cards.get(uid.get() as usize - 1))
            else {
                continue;
            };
            if c.card_id == m.card_id {
                let master = stat.get_mut(m);
                *master = (*master).max(stat.get(c));
            }
        }
        return;
    }

    for (id, stat) in scaler_ids {
        // Combat copies of this id, in combat-arena (reverse master) order,
        // bucketed by upgrade flag so an upgraded and non-upgraded scaler in
        // the same deck pair to their own kind.
        let mut combat_base_up: SmallVec<[i32; 2]> = SmallVec::new();
        let mut combat_base_down: SmallVec<[i32; 2]> = SmallVec::new();
        for c in combat.cards.iter().rev() {
            if c.card_id != id {
                continue;
            }
            if c.upgraded {
                combat_base_up.push(stat.get(c));
            } else {
                combat_base_down.push(stat.get(c));
            }
        }

        let (mut next_up, mut next_down) = (0usize, 0usize);
        for m in &mut rs.master_deck {
            if m.card_id != id {
                continue;
            }
            let combat_base = if m.upgraded {
                let v = combat_base_up.get(next_up).copied();
                next_up += 1;
                v
            } else {
                let v = combat_base_down.get(next_down).copied();
                next_down += 1;
                v
            };
            if let Some(combat_base) = combat_base {
                // Only grow — never shrink. The combat copy started at the
                // master value and accumulated; a missing/unplayed copy leaves
                // the master untouched.
                let master = stat.get_mut(m);
                *master = (*master).max(combat_base);
            }
        }
    }
}

/// Fold each Goopy deck card's combat-grown enchantment amount back onto its
/// master-deck source (C# `Goopy.AfterCardPlayed` bumps `DeckVersion`'s
/// amount too). GH #952.
///
/// Pairing follows [`propagate_scaling_cards_to_master_deck`]: no back-link,
/// so instances pair by `card_id`. The arena starts with the master deck in
/// reverse order, so the arena's Goopy cards read forward pair with the
/// master's read backward. Clones generated mid-combat sit after the deck
/// cards and stay unpaired, which matches C#: a clone has no `DeckVersion`.
/// Only grows, like the scaler fold-back.
fn propagate_goopy_to_master_deck(rs: &mut RunState, combat: &CombatState) {
    use sts2_core::cards::{CardId, EnchantmentId};

    let mut ids: SmallVec<[CardId; 2]> = SmallVec::new();
    for c in &rs.master_deck {
        if c.has_enchantment(EnchantmentId::Goopy) && !ids.contains(&c.card_id) {
            ids.push(c.card_id);
        }
    }
    for id in ids {
        let mut grown = combat
            .cards
            .iter()
            .filter(|c| c.card_id == id && c.has_enchantment(EnchantmentId::Goopy))
            .map(|c| c.enchantment(EnchantmentId::Goopy));
        for m in rs.master_deck.iter_mut().rev() {
            if m.card_id != id || !m.has_enchantment(EnchantmentId::Goopy) {
                continue;
            }
            let Some(amount) = grown.next() else {
                break;
            };
            let master = m.enchantment(EnchantmentId::Goopy);
            m.set_enchantment(EnchantmentId::Goopy, master.max(amount));
        }
    }
}

/// Fold each deck ShowOff's `IncreasedAim` back onto its master-deck card
/// (C# `ShowOff.IncreaseAim` raises `DeckVersion` too; `IncreasedAim` is a
/// `[SavedProperty]`). GH #1337.
///
/// The value lives in the card's [`sts2_core::cards::VarKey::Generic`] var
/// (`sts2_core::fool::show_off_after_death`). Each master card reads its own
/// combat copy through [`CombatState::deck_link`] (C# `DeckVersion`), so a
/// ShowOff generated in the fight, which has no deck card, feeds nothing.
/// Without a link there is no identity to follow and nothing is folded.
/// Only grows, like the scaler fold-back.
fn propagate_show_off_to_master_deck(rs: &mut RunState, combat: &CombatState) {
    use sts2_core::cards::{CardId, VarKey};

    let Some(link) = combat
        .deck_link
        .filter(|l| l.len as usize == rs.master_deck.len())
    else {
        return;
    };
    for (i, m) in rs.master_deck.iter_mut().enumerate() {
        if m.card_id != CardId::ShowOffCard {
            continue;
        }
        let Some(c) = link
            .uid_of(i)
            .and_then(|uid| combat.cards.get(uid.get() as usize - 1))
            .filter(|c| c.card_id == CardId::ShowOffCard)
        else {
            continue;
        };
        let grown = c.combat_var(VarKey::Generic);
        if grown > m.combat_var(VarKey::Generic) {
            m.set_combat_var(VarKey::Generic, grown);
        }
    }
}

/// Reset the LavaLamp per-combat-flag. Mirrors Python
/// `LavaLamp.before_combat_start` (`shop_event.py:451-452`):
/// `self._took_damage = False` at the start of each combat.
///
/// Call this before [`enter_combat`] when constructing a run-loop
/// driver that hasn't routed `after_room_entered` through the
/// existing run-side reset hook. Idempotent: a no-op when the run
/// doesn't carry LavaLamp.
///
/// Bead `sts2-rs-o62e7`.
pub fn reset_lava_lamp_flag(rs: &mut RunState) {
    if rs.owns_active_relic(sts2_core::RelicId::LavaLamp) {
        rs.relic_counters.insert(sts2_core::RelicId::LavaLamp, 0);
    }
}

/// Map a [`MonsterKind`] to the Python-pin stable name string used by
/// `MonsterId`. Wraps the existing `MonsterKind::python_name` so the
/// bridge has a single seam if the mapping ever needs to diverge.
#[inline]
fn python_name(kind: MonsterKind) -> &'static str {
    kind.python_name()
}

/// The Gremlin Merc fight's gold proportion (C#
/// `GremlinMercNormal.CalculateGoldProportion`), `None` for any other fight.
/// The merc appears in that encounter only. Its Thievery counters are the
/// gold `SurprisePower.AfterDeath` sums for `MarkGoldStolen`; a fled
/// creature's last move is its escape (GH #1766).
fn gremlin_merc_proportion(combat: &CombatState) -> Option<f64> {
    use sts2_core::MonsterKind;
    if !combat
        .creatures
        .iter()
        .any(|c| c.species == Some(MonsterKind::GremlinMerc))
    {
        return None;
    }
    let fat_fled = combat.creatures.iter().any(|c| {
        c.species == Some(MonsterKind::FatGremlin)
            && c.current_hp <= 0
            && c.intent_history.last_kind == Some(sts2_core::monsters::IntentKindTag::Escape)
    });
    let stolen = combat
        .powers
        .iter()
        .any(|p| p.kind == sts2_core::PowerKind::Thievery && p.counter > 0);
    Some(gremlin_merc_gold_proportion(fat_fled, stolen))
}

/// v0.107.1 `GremlinMercNormal.CalculateGoldProportion`
/// (`GremlinMercNormal.cs:50-68`): the per-encounter override of the base
/// `1 - escaped/total` gold-reward proportion.
///
/// - No FatGremlin escaped ⇒ `1.0` (full gold).
/// - FatGremlin escaped, gold NOT stolen ⇒ `0.5` (v0.107.1 change — the base
///   formula previously gave 0% here).
/// - FatGremlin escaped WITH stolen gold ⇒ `0.0`.
///
/// Read at `exit_combat` through [`gremlin_merc_proportion`] (GH #1766).
#[must_use]
pub fn gremlin_merc_gold_proportion(fat_gremlin_escaped: bool, gold_was_stolen: bool) -> f64 {
    if !fat_gremlin_escaped {
        return 1.0;
    }
    if gold_was_stolen {
        0.0
    } else {
        0.5
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use sts2_core::encounters::{act1_boss_pool, act1_normal_pool, select_first};

    fn fresh_run() -> RunState {
        RunState {
            current_hp: 72,
            max_hp: 80,
            ..RunState::default()
        }
    }

    #[test]
    fn gremlin_merc_gold_proportion_v0107_branches() {
        // v0.107.1 `GremlinMercNormal.CalculateGoldProportion`. Returned values
        // are exact constants, but clippy's `float_cmp` lint forbids `==`.
        let close = |a: f64, b: f64| (a - b).abs() < f64::EPSILON;
        // No FatGremlin escape ⇒ full gold (gold-stolen flag is irrelevant).
        assert!(close(gremlin_merc_gold_proportion(false, false), 1.0));
        assert!(close(gremlin_merc_gold_proportion(false, true), 1.0));
        // Escaped without stealing ⇒ 50% (was 0% under the base formula).
        assert!(close(gremlin_merc_gold_proportion(true, false), 0.5));
        // Escaped with stolen gold ⇒ 0%.
        assert!(close(gremlin_merc_gold_proportion(true, true), 0.0));
    }

    /// `Player.MaxPotionCount => _potionSlots.Count` (Player.cs:42-43, both
    /// builds): a seven-slot belt carries all six held potions into combat
    /// and the combat-side cap is seven, not the five-potion fallback.
    #[test]
    fn enter_combat_carries_a_belt_past_five_slots() {
        let mut rs = fresh_run();
        rs.max_potion_slots = 7;
        for _ in 0..6 {
            assert!(rs.add_potion_to_belt(sts2_core::potions::PotionKind::BlockPotion));
        }
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert_eq!(state.player.potions.len(), 6);
        assert_eq!(state.player.potion_slot_indices.len(), 6);
        assert_eq!(state.player.effective_potion_slots(), 7);
    }

    #[test]
    fn enter_combat_returns_state_in_player_play_phase() {
        // Bead `sts2-rs-9i1c2`: enter_combat must advance Setup →
        // PlayerTurnStart → PlayerPlayPhase before returning so the
        // first `combat_loop::play_card` from the dispatch table
        // doesn't trip the `debug_assert_eq!(state.phase ==
        // PlayerPlayPhase)` guard. Mirrors Python's
        // `enter_combat → start_combat → start_player_turn` sequence.
        let rs = fresh_run();
        let encounter = select_first(act1_normal_pool());
        let state = enter_combat(&rs, encounter);
        assert_eq!(state.phase, sts2_core::CombatPhase::PlayerPlayPhase);
        assert!(state.round >= 1, "start_combat sets round=1");
    }

    /// GH #1642: agent mode's combats play the real turn-start screens;
    /// parity mode's do not.
    #[test]
    fn enter_combat_carries_agent_mode_turn_start_picks() {
        let mut rs = fresh_run();
        let encounter = select_first(act1_normal_pool());
        assert!(!enter_combat(&rs, encounter).interactive_turn_start_picks);
        rs.set_agent_decisions();
        assert!(enter_combat(&rs, encounter).interactive_turn_start_picks);
    }

    /// GitHub issue #215 regression: against TheInsatiable, with the Sandpit
    /// countdown at 1 (the next enemy turn eats the player) and a
    /// `FranticEscape` status in hand, the deployed combat MCTS was NOT
    /// playing FranticEscape and losing. Root cause: in an observed-lost
    /// position the `lost_position_override` swung for maximum 1-ply damage
    /// (`FranticEscape` deals 0, so a Strike always outscored it) and the
    /// player was eaten that very turn — even though playing FranticEscape
    /// (Sandpit +1) survives.
    ///
    /// Re-scoped by the 2026-08-09 A8 audit (FINDINGS §3): this position is
    /// observed-lost but NOT solver-proven, so the override no longer
    /// engages at all — the old every-child-`wins==0` trigger was firing on
    /// depth-capped boss plies that were demonstrably winnable. The #215
    /// user-visible guarantee ("play FranticEscape, don't get eaten") is
    /// now carried by two layers, both pinned here:
    ///
    /// 1. **Unproven (the real search):** `pick_root_action` — the
    ///    `loss_gradient` backup orders the loss band by turns survived /
    ///    damage dealt, so the surviving FranticEscape line outranks the
    ///    lines the Sandpit eats this very turn.
    /// 2. **Proven (rigged):** the override fires and its GH #215
    ///    survival-dominant key still picks FranticEscape over the
    ///    chip-damage Strike.
    #[test]
    fn insatiable_sandpit_lost_position_plays_frantic_escape_not_damage() {
        use sts2_core::card_effects::apply_power_to_creature;
        use sts2_core::cards::CardId;
        use sts2_core::encounters::{EncounterMember, EncounterSpec};
        use sts2_core::potions::CharacterId;
        use sts2_core::powers::PowerKind;
        use sts2_core::{Action, MonsterKind};
        use sts2_mcts::{Mcts, MctsConfig};

        // Process-global registries: the override's survival probe plays
        // FranticEscape (Sandpit +1) and drives an enemy turn, so card
        // dispatch + relic listeners must be installed. All idempotent.
        crate::cards::dispatch::ensure_installed();
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();

        // Enter the TheInsatiable boss fight with the Ironclad starter deck.
        static INSATIABLE_MEMBERS: &[EncounterMember] = &[EncounterMember {
            kind: MonsterKind::TheInsatiable,
            hp: 321,
        }];
        static INSATIABLE_SPEC: EncounterSpec = EncounterSpec {
            name: "the_insatiable_boss",
            members: INSATIABLE_MEMBERS,
        };
        let mut rs = fresh_run();
        crate::run_callbacks::populate_starter_deck(&mut rs, CharacterId::Ironclad);
        let mut state = enter_combat(&rs, &INSATIABLE_SPEC);

        // The Insatiable has liquified and the Sandpit is down to 1: the
        // NEXT enemy turn eats the player unless FranticEscape buys a turn.
        let boss = state.enemy_uids[0];
        apply_power_to_creature(&mut state, boss, PowerKind::Sandpit, 1);

        // Isolate Sandpit as the ONLY lethal source: keep the player well
        // above the boss's attack so only the countdown can kill them, and
        // keep the boss far above lethal so no rollout finds a win (⇒ the
        // position is observed-lost and the override engages).
        state.player.current_hp = 200;
        state.player.max_hp = 200;
        state.sync_creature_current_hp_from_player();

        // Deterministic two-card hand: FranticEscape at index 0, a Strike at
        // index 1; 1 energy makes both individually playable. (Overwrites
        // the drawn starter hand — root actions become exactly Play(FE) /
        // Play(Strike) / EndTurn.)
        let push_card = |state: &mut CombatState, id: CardId| -> sts2_core::CardUid {
            let mut card = crate::cards::spec_index::card_pod_from_id(id, false).expect("spec");
            let uid = sts2_core::CardUid::new(state.cards.len() as u32 + 1).expect("nz");
            card.uid = uid;
            state.cards.push(card);
            uid
        };
        let fe = push_card(&mut state, CardId::FranticEscape);
        let strike = push_card(&mut state, CardId::StrikeIronclad);
        state.player.hand = smallvec::smallvec![fe, strike];
        state.player.energy = 1;

        // Sanity: FranticEscape (survives) vs Strike (eaten) is exactly the
        // survival split the override must resolve.
        let mut fe_line = state.clone();
        let _ = sts2_core::apply(
            &mut fe_line,
            Action::PlayCard {
                hand_index: 0,
                target: None,
            },
        );
        let _ = sts2_core::apply(&mut fe_line, Action::EndTurn);
        assert!(
            !fe_line.is_over || fe_line.player_won,
            "playing FranticEscape must survive the Sandpit turn"
        );
        let mut strike_line = state.clone();
        let _ = sts2_core::apply(
            &mut strike_line,
            Action::PlayCard {
                hand_index: 1,
                target: Some(0),
            },
        );
        let _ = sts2_core::apply(&mut strike_line, Action::EndTurn);
        assert!(
            strike_line.is_over && !strike_line.player_won,
            "playing a Strike must be eaten by the Sandpit countdown"
        );

        // Run the real combat MCTS. The boss is unkillable within this
        // budget and the Sandpit eats the player on the very next enemy turn
        // in nearly every rollout (the heuristic rollout won't reliably keep
        // escaping), so the root is observed-lost — but NOT solver-proven.
        let cfg = MctsConfig {
            max_simulations: 2000,
            seed: 7,
            use_transposition_table: false,
            ..MctsConfig::default()
        };
        let mut mcts = Mcts::new(state, cfg);
        // Layer 1 — the deployed pick (`try_search_n` → `pick_root_action`):
        // no proof ⇒ no override; the loss-gradient-ordered Q must surface
        // the surviving FranticEscape line on its own.
        let pick = mcts.search();
        assert!(
            !mcts.root_proven_loss(),
            "rollout-observed losses must not constitute a solver proof"
        );
        assert!(
            mcts.lost_position_override().is_none(),
            "A8 trigger: the override must not engage on an unproven loss"
        );
        assert!(
            matches!(pick, Action::PlayCard { hand_index: 0, .. }),
            "the search itself must play FranticEscape (hand index 0) to \
             survive the Sandpit, not swing for chip damage — got {pick:?}"
        );

        // Layer 2 — with a (rigged) solver proof, the override engages and
        // its GH #215 survival-dominant key must make the same pick.
        let root_idx = mcts.tree.root.0 as usize;
        mcts.tree.arena[root_idx].proven_loss = true;
        let rescued = mcts
            .lost_position_override()
            .expect("a proven-loss root with children must fire the override");
        assert!(
            matches!(rescued, Action::PlayCard { hand_index: 0, .. }),
            "the override's survival key must play FranticEscape — got {rescued:?}"
        );
    }

    #[test]
    fn enter_combat_copies_player_hp_and_max_hp() {
        let rs = fresh_run();
        let encounter = select_first(act1_normal_pool());
        let state = enter_combat(&rs, encounter);
        assert_eq!(state.player.current_hp, 72);
        assert_eq!(state.player.max_hp, 80);
        // Player-Creature mirror also reflects HP.
        let uid = state
            .player
            .creature_uid
            .expect("player-Creature initialized");
        let pc = state
            .creatures
            .iter()
            .find(|c| c.id == uid.0)
            .expect("player-Creature row");
        assert_eq!(pc.current_hp, 72);
        assert_eq!(pc.max_hp, 80);
    }

    #[test]
    fn enter_combat_spawns_encounter_members_with_declared_hp_and_ai() {
        let rs = fresh_run();
        let encounter = select_first(act1_normal_pool());
        let state = enter_combat(&rs, encounter);
        assert_eq!(state.enemy_uids.len(), 1);
        let enemy_uid = state.enemy_uids[0];
        let enemy = state
            .creatures
            .iter()
            .find(|c| c.id == enemy_uid.0)
            .expect("Nibbit row");
        assert_eq!(enemy.species, Some(MonsterKind::Nibbit));
        assert_eq!(enemy.current_hp, 45);
        assert_eq!(enemy.max_hp, 45);
        assert!(enemy.ai.is_some(), "Nibbit AI wired");
    }

    /// End-to-end ascension plumbing (FuzzyWurmCrawler vertical slice).
    /// The run's `ascension_level` must reach combat: `state.ascension`
    /// is populated, and the enemy's attack damage scales via
    /// `build_ai_with_ascension` (C# `AcidGoopDamage` 4 → 6 at A9+).
    /// Before this slice `state.ascension` stayed 0 and the wurm always
    /// telegraphed its non-ascension 4 damage regardless of the run.
    #[test]
    fn enter_combat_from_roster_propagates_ascension_to_state_and_attack_damage() {
        use sts2_core::Intent;

        let acid_goop_damage = |state: &CombatState| {
            let enemy = state
                .creatures
                .iter()
                .find(|c| c.id == state.enemy_uids[0].0)
                .expect("wurm row");
            match enemy
                .ai
                .as_ref()
                .expect("wurm AI wired")
                .current_move()
                .intents[0]
            {
                Intent::Attack { damage } => damage,
                other => panic!("FIRST_ACID_GOOP must be an Attack, got {other:?}"),
            }
        };

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];

        let base = enter_combat_from_roster(
            &fresh_run(),
            &roster,
            sts2_core::runstate::RoomType::Monster,
        );
        assert_eq!(base.ascension, 0, "A0 run carries ascension 0 into combat");
        assert_eq!(
            acid_goop_damage(&base),
            4,
            "A0 AcidGoop damage is the base 4"
        );

        let rs9 = RunState {
            ascension_level: 9,
            ..fresh_run()
        };
        let deadly =
            enter_combat_from_roster(&rs9, &roster, sts2_core::runstate::RoomType::Monster);
        assert_eq!(
            deadly.ascension, 9,
            "A9 run carries ascension 9 into combat"
        );
        assert_eq!(
            acid_goop_damage(&deadly),
            6,
            "A9 (DeadlyEnemies) scales AcidGoop damage to 6"
        );
    }

    /// GH #858 on the run path: a run at A8+ enters combat with the
    /// ToughEnemies / DeadlyEnemies `AfterAddedToRoom` amounts. C#
    /// `TerrorEel.cs:39` Shriek (ToughEnemies, 75, 70), `FrogKnight.cs:43`
    /// Plating (.., 19, 15), `InfestedPrism.cs:40` VitalSpark
    /// (DeadlyEnemies, 3, 2). FrogKnight's Plating also sets its round-1
    /// opening block (`PlatingPower.cs:41-56`), so the block moves with it.
    #[test]
    fn enter_combat_from_roster_scales_on_spawn_powers_858() {
        use sts2_core::powers::PowerKind;

        fn enemy_power(state: &CombatState, power: PowerKind) -> i32 {
            let uid = state.enemy_uids[0];
            let c = state.creatures.iter().find(|c| c.id == uid.0).unwrap();
            c.powers
                .iter()
                .filter_map(|pu| state.powers.get_by_id(pu.0))
                .filter(|p| p.kind == power)
                .map(|p| p.amount)
                .sum()
        }

        let cases: [(MonsterKind, i32, PowerKind, [i32; 3]); 3] = [
            (MonsterKind::TerrorEel, 150, PowerKind::Shriek, [70, 75, 75]),
            (
                MonsterKind::FrogKnight,
                199,
                PowerKind::Plating,
                [15, 19, 19],
            ),
            (
                MonsterKind::InfestedPrism,
                171,
                PowerKind::VitalSpark,
                [2, 2, 3],
            ),
        ];
        for (kind, hp, power, wants) in cases {
            for (asc, want) in [7u8, 8, 10].into_iter().zip(wants) {
                let rs = RunState {
                    ascension_level: asc,
                    ..fresh_run()
                };
                let state = enter_combat_from_roster(
                    &rs,
                    &[(kind, MonsterSpawnArgs::None, hp)],
                    sts2_core::runstate::RoomType::Monster,
                );
                assert_eq!(
                    enemy_power(&state, power),
                    want,
                    "{kind:?} {power:?} at A{asc}"
                );
                if kind == MonsterKind::FrogKnight {
                    let uid = state.enemy_uids[0];
                    let block = state
                        .creatures
                        .iter()
                        .find(|c| c.id == uid.0)
                        .unwrap()
                        .block;
                    assert_eq!(block, want, "FrogKnight opening block at A{asc}");
                }
            }
        }
    }

    /// Room-type flags are plumbed onto the combat from the entering room's
    /// `RoomType`. `is_elite`/`is_boss` are set at combat setup (before the
    /// opening draw) so round-1 draw modifiers like BoomingConch's elite +2
    /// (`MegaCrit.Sts2.Core.Models.Relics/BoomingConch.cs`) and the
    /// boss-gated SwordOfStone / StoneCracker hooks see the right value.
    #[test]
    fn enter_combat_from_roster_plumbs_room_type_flags() {
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];

        let elite = enter_combat_from_roster(&fresh_run(), &roster, RoomType::Elite);
        assert!(elite.is_elite, "Elite room sets is_elite");
        assert!(!elite.is_boss, "Elite room leaves is_boss false");

        let boss = enter_combat_from_roster(&fresh_run(), &roster, RoomType::Boss);
        assert!(boss.is_boss, "Boss room sets is_boss");
        assert!(!boss.is_elite, "Boss room leaves is_elite false");

        let normal = enter_combat_from_roster(&fresh_run(), &roster, RoomType::Monster);
        assert!(!normal.is_elite, "Monster room leaves is_elite false");
        assert!(!normal.is_boss, "Monster room leaves is_boss false");
    }

    /// GH #1346: `WaterfallGiantDominion.GetExplosiveAmount`
    /// (`WaterfallGiantDominion.cs:44-59`) reads `encounter.IsWeak`, which
    /// the run layer hands the combat: Explosive 4 in a weak solo encounter,
    /// 5 in a normal one, on top of the monster's own start powers
    /// (`AfterRoomEntered` precedes `AfterAddedToRoom`), and nothing in the
    /// act's boss fight.
    #[test]
    fn a_dread_combat_knows_a_weak_encounter() {
        use sts2_core::run_room_gen::{encounter_is_weak, GeneratedActRooms};
        use sts2_core::runstate::RoomType;
        use sts2_core::{GameMode, PowerKind};

        assert!(encounter_is_weak("SEAPUNK_WEAK"));
        assert!(!encounter_is_weak("CULTISTS_NORMAL"));
        assert!(!encounter_is_weak("WATERFALL_GIANT_BOSS"));

        let roster = [(MonsterKind::Seapunk, MonsterSpawnArgs::None, 44)];
        let mut rs = fresh_run();
        rs.game_mode = GameMode::Dread;
        rs.game_version = sts2_core::GameVersion::V0_113_0;
        rs.act_index = 1;
        rs.generated_rooms = vec![GeneratedActRooms {
            boss_id: "WATERFALL_GIANT_BOSS",
            ..GeneratedActRooms::default()
        }];
        let explosive = |room, weak| {
            let c = enter_combat_from_roster_for_encounter(&rs, &roster, &[], room, weak);
            let enemy = &c.creatures[1];
            enemy
                .powers
                .iter()
                .filter_map(|p| c.powers.get_by_id(p.0))
                .map(|p| (p.kind, p.amount))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            explosive(RoomType::Monster, true),
            [(PowerKind::Explosive, 4)]
        );
        assert_eq!(
            explosive(RoomType::Monster, false),
            [(PowerKind::Explosive, 5)]
        );
        assert_eq!(
            explosive(RoomType::Elite, false),
            [(PowerKind::Explosive, 7)]
        );
        assert_eq!(explosive(RoomType::Boss, false), []);
    }

    /// GH #1346: a Dread run's combats carry the mode and the act's dominion
    /// (C# `new CombatState(..., runState.Dominion)`, `Rooms/CombatRoom.cs:
    /// 83-87`), taken from the act's boss, or its second boss when it has one
    /// (`DreadRunModel.ApplyCurrentDominion`). `DreadRunModel.
    /// BeforeRoomEntered` removes it for the act's boss fights, which stay
    /// Dread fights (`AscensionHelper.IsDread()`).
    #[test]
    fn a_dread_combat_carries_the_acts_dominion_except_at_the_boss() {
        use sts2_core::run_room_gen::GeneratedActRooms;
        use sts2_core::runstate::RoomType;
        use sts2_core::{Dominion, GameMode};

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let act = |boss_id, second_boss_id| GeneratedActRooms {
            boss_id,
            second_boss_id,
            ..GeneratedActRooms::default()
        };
        let mut rs = fresh_run();
        rs.game_mode = GameMode::Dread;
        rs.generated_rooms = vec![
            act("VANTOM_BOSS", None),
            act("KAISER_CRAB_BOSS", None),
            act("QUEEN_BOSS", Some("TEST_SUBJECT_BOSS")),
        ];

        rs.act_index = 1;
        for room in [RoomType::Monster, RoomType::Elite] {
            let c = enter_combat_from_roster(&rs, &roster, room);
            assert_eq!(c.game_mode, GameMode::Dread);
            assert_eq!(c.dominion, Some(Dominion::Vantom), "{room:?}");
        }
        let boss = enter_combat_from_roster(&rs, &roster, RoomType::Boss);
        assert_eq!(boss.game_mode, GameMode::Dread, "still a Dread fight");
        assert_eq!(boss.dominion, None, "removed on entering the act's boss");

        rs.act_index = 3;
        let c = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        assert_eq!(
            c.dominion,
            Some(Dominion::TestSubject),
            "the second boss's dominion"
        );

        // A standard run has neither.
        rs.game_mode = GameMode::Standard;
        let c = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        assert_eq!((c.game_mode, c.dominion), (GameMode::Standard, None));
    }

    #[test]
    fn enter_combat_boss_pool_spawns_vantom_at_173() {
        let rs = fresh_run();
        let encounter = select_first(act1_boss_pool());
        let state = enter_combat(&rs, encounter);
        assert_eq!(state.enemy_uids.len(), 1);
        let enemy = state
            .creatures
            .iter()
            .find(|c| c.id == state.enemy_uids[0].0)
            .expect("Vantom row");
        assert_eq!(enemy.species, Some(MonsterKind::Vantom));
        assert_eq!(enemy.current_hp, 173);
        assert!(enemy.ai.is_some(), "Vantom AI wired");
    }

    #[test]
    fn enter_combat_mirrors_run_relics_into_combat() {
        // Bead `sts2-rs-pfiwm`: every run-carried relic is
        // materialized into a combat-side `Relic` row (keyed by
        // `RelicKind`) so its listeners fire.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::BurningBlood);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert!(
            state
                .relics
                .iter()
                .any(|r| r.kind == sts2_core::RelicKind::BurningBlood),
            "BurningBlood mirrored into combat"
        );
    }

    #[test]
    fn enter_combat_preserves_relic_order() {
        // Relic trigger order is observable — the mirror must keep
        // `rs.relics` pickup order.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::BurningBlood);
        rs.relics.push(sts2_core::RelicId::Anchor);
        rs.relics.push(sts2_core::RelicId::Vajra);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        let kinds: Vec<_> = state.relics.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                sts2_core::RelicKind::BurningBlood,
                sts2_core::RelicKind::Anchor,
                sts2_core::RelicKind::Vajra,
            ]
        );
    }

    /// TinkerTime grants a MadScience whose `(type, rider)` morph is packed
    /// into the master_deck card's `VarKey::Generic` slot. That morph must
    /// (1) flow into combat — `enter_combat` clones the deck card — and
    /// (2) survive a combat boundary: after `exit_combat`, a SECOND combat
    /// still sees the moded card. This is the run-persistent storage the
    /// TinkerTime port relies on (no end-of-combat reset on the run side).
    /// Bead `sts2-rs-2guyj`.
    #[test]
    fn mad_science_morph_survives_combat_boundary() {
        use crate::cards::colorless::helpers::{
            pack_tinker_time, set_mad_science_variant, TinkerTimeRider,
        };
        use sts2_core::cards::{CardId, CardType, VarKey};

        let mut rs = fresh_run();
        // Grant a moded MadScience exactly as the TinkerTime rider handler does.
        let mut card = crate::cards::spec_index::card_pod_from_id(CardId::MadScience, false)
            .expect("MadScience registered in COLORLESS_SPECS");
        set_mad_science_variant(&mut card, CardType::Power, TinkerTimeRider::Expertise);
        rs.master_deck.push(card);
        let expected = pack_tinker_time(CardType::Power, TinkerTimeRider::Expertise);

        // (1) The morph flows into the first combat's card store.
        let combat1 = enter_combat(&rs, select_first(act1_normal_pool()));
        let in_combat1 = combat1
            .cards
            .iter()
            .find(|c| c.card_id == CardId::MadScience)
            .expect("MadScience cloned into combat");
        assert_eq!(in_combat1.combat_var(VarKey::Generic), expected);

        // Boundary: leave combat.
        exit_combat(&mut rs, &combat1);

        // The run-side deck card still carries the morph...
        let deck_card = rs
            .master_deck
            .iter()
            .find(|c| c.card_id == CardId::MadScience)
            .expect("MadScience still in the deck");
        assert_eq!(
            deck_card.combat_var(VarKey::Generic),
            expected,
            "morph survives exit_combat",
        );

        // (2) ...and a SECOND combat still sees the moded card.
        let combat2 = enter_combat(&rs, select_first(act1_normal_pool()));
        let in_combat2 = combat2
            .cards
            .iter()
            .find(|c| c.card_id == CardId::MadScience)
            .expect("MadScience cloned into the second combat");
        assert_eq!(
            in_combat2.combat_var(VarKey::Generic),
            expected,
            "morph survives the combat boundary",
        );
    }

    #[test]
    fn enter_combat_mirrors_neow_relics_as_inert_markers() {
        // 2026-07-17 soft-drop census wave 3: the last W9 Neow reward
        // deferrals (PhialHolster / NeowsBones / HeftyTablet) gained
        // combat-inert marker kinds (following WingedBoots /
        // NeowsTalisman from wave 2), so `RelicId::to_relic_kind` is
        // now total and EVERY run-side relic materializes a combat row.
        // The markers have zero combat listeners — the row is a no-op —
        // but its presence keeps the state-dict registry, the pycli
        // adapter, and run-bridged combat consistent.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::BurningBlood);
        rs.relics.push(sts2_core::RelicId::PhialHolster); // inert marker (wave 3)
        rs.relics.push(sts2_core::RelicId::WingedBoots); // inert marker (wave 2)
        rs.relics.push(sts2_core::RelicId::Anchor);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        let kinds: Vec<_> = state.relics.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                sts2_core::RelicKind::BurningBlood,
                sts2_core::RelicKind::PhialHolster,
                sts2_core::RelicKind::WingedBoots,
                sts2_core::RelicKind::Anchor,
            ],
            "every relic mirrors into combat; inert markers are no-op rows"
        );
    }

    #[test]
    fn enter_combat_seeds_counter_from_initial_counter_when_uncounted() {
        // A countdown relic the run has never recorded a counter for
        // seeds from `RelicKind::initial_counter()` (EmberTea = 5), not 0.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::EmberTea);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        let ember = state
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::EmberTea)
            .expect("EmberTea mirrored");
        assert_eq!(ember.counter, 5, "seeds from initial_counter, not 0");
    }

    #[test]
    fn enter_combat_prefers_recorded_counter_over_initial() {
        // Once a relic has been through a combat, the run-side
        // `relic_counters` value (e.g. EmberTea decremented to 3) wins
        // over the fresh `initial_counter`.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::EmberTea);
        rs.relic_counters.insert(sts2_core::RelicId::EmberTea, 3);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        let ember = state
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::EmberTea)
            .expect("EmberTea mirrored");
        assert_eq!(ember.counter, 3, "recorded counter wins");
    }

    /// Relic-parity gate (bead `sts2-rs-pfiwm`): a relic-bearing run,
    /// entered into combat through the new mirror, reproduces the C#
    /// decompilation's combat-start grants for a sampled handful of
    /// relics. This is the end-to-end proof the bridge actually makes
    /// relics *fire* in run-bridged combat — not merely that rows
    /// exist — with magnitudes pinned to the authoritative C# values
    /// (`../sts2-wiki/decompiled/v0.103.2/.../Relics/<Relic>.cs`), not
    /// the Python pin. The full live C# console-harness A/B
    /// (`feedback_csharp_console_harness_beats_python_pin`) lives in
    /// the sister `sts2-pycli` repo; this in-repo gate pins the same
    /// source-of-truth values without the cross-repo .NET round-trip.
    ///
    /// Each relic's `before_combat_start` listener fires from
    /// `enter_combat`'s `start_combat` call; the assertion reads the
    /// post-`enter_combat` (turn-1 PlayerPlayPhase) observable.
    #[test]
    fn relic_parity_gate_combat_start_grants_match_csharp() {
        use sts2_core::PowerKind;

        // Install the process-global relic dispatch registries so the
        // per-relic `before_combat_start` listeners actually fire.
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();

        // Power grants (Owner = player). C# `PowerCmd.Apply<…>` at
        // `BeforeCombatStart` with the relic's `CanonicalVars` amount.
        let power_cases = [
            // Vajra.cs:16,25 — PowerVar<StrengthPower>(1m).
            (sts2_core::RelicId::Vajra, PowerKind::Strength, 1),
            // BronzeScales.cs:16,25 — PowerVar<ThornsPower>(3m).
            (sts2_core::RelicId::BronzeScales, PowerKind::Thorns, 3),
            // OddlySmoothStone.cs:16,25 — PowerVar<DexterityPower>(1m).
            (
                sts2_core::RelicId::OddlySmoothStone,
                PowerKind::Dexterity,
                1,
            ),
        ];
        for (relic, power, expected) in power_cases {
            let mut rs = fresh_run();
            rs.relics.push(relic);
            let state = enter_combat(&rs, select_first(act1_normal_pool()));
            assert_eq!(
                state.player_power_amount(power),
                expected,
                "{relic:?}: expected {expected} {power:?} at combat start (C# value)"
            );
            // Control: the same combat without the relic grants nothing.
            let bare = enter_combat(&fresh_run(), select_first(act1_normal_pool()));
            assert_eq!(
                bare.player_power_amount(power),
                0,
                "{power:?} only present because {relic:?} fired"
            );
        }

        // Anchor.cs:15,22 — GainBlock(10, Unpowered) at BeforeCombatStart.
        // The block must survive into turn 1 (Anchor's entire purpose).
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::Anchor);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert_eq!(
            state.player.block, 10,
            "Anchor grants 10 block at combat start (C# value)"
        );
        let bare = enter_combat(&fresh_run(), select_first(act1_normal_pool()));
        assert_eq!(
            bare.player.block, 0,
            "block only present because Anchor fired"
        );
    }

    #[test]
    fn exit_combat_flushes_relic_counters_back_to_run() {
        // The combat-side counter (e.g. EmberTea decremented this
        // fight) is written back keyed by RelicId for the next room.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::EmberTea);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Simulate the relic's per-combat decrement.
        for r in &mut state.relics {
            if r.kind == sts2_core::RelicKind::EmberTea {
                r.counter = 4;
            }
        }
        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.relic_counters.get(&sts2_core::RelicId::EmberTea),
            Some(&4),
            "decremented counter flushed back to run"
        );
    }

    #[test]
    fn exit_combat_clears_belt_buckle_dexterity_latch() {
        // C# `BeltBuckle.AfterCombatVictory` resets `DexterityApplied`
        // (same in v0.107.1 and v0.111.0). A latch carried into the next
        // combat let an early `BeforeCombatStart` procure (Delicate Frond,
        // Petrified Toad) retract Dexterity that was never applied there,
        // starting the fight at Dexterity -2.
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::BeltBuckle);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        for r in &mut state.relics {
            if r.kind == sts2_core::RelicKind::BeltBuckle {
                r.counter = 1; // +2 Dexterity applied, belt ended empty
            }
        }
        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.relic_counters.get(&sts2_core::RelicId::BeltBuckle),
            Some(&0),
            "the applied latch does not survive the fight"
        );
    }

    #[test]
    fn enter_combat_seeds_potion_belt_from_run_state() {
        // Bead `sts2-rs-01o`: potions held at the run level are seeded
        // into the combat-side belt so they're drinkable this fight.
        let mut rs = fresh_run();
        rs.potions.push(sts2_core::potions::PotionKind::FirePotion);
        rs.potions
            .push(sts2_core::potions::PotionKind::EnergyPotion);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert_eq!(
            state.player.potions.as_slice(),
            &[
                sts2_core::potions::PotionKind::FirePotion,
                sts2_core::potions::PotionKind::EnergyPotion,
            ]
        );
    }

    #[test]
    fn exit_combat_writes_potion_belt_back_to_run_state() {
        // Bead `sts2-rs-01o`: potions drunk in combat are gone; kept
        // ones persist to the next room.
        let mut rs = fresh_run();
        rs.potions.push(sts2_core::potions::PotionKind::FirePotion);
        rs.potions
            .push(sts2_core::potions::PotionKind::EnergyPotion);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Simulate drinking the Fire Potion (remove first slot).
        state.player.potions.remove(0);

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.potions,
            vec![sts2_core::potions::PotionKind::EnergyPotion],
            "drunk potion removed; remaining potion persists"
        );
    }

    #[test]
    fn belt_slot_hole_from_combat_drink_steers_next_reward_claim() {
        // C# `Player._potionSlots` keeps a null HOLE where a potion was
        // drunk; the next add fills the FIRST hole and the visible belt
        // lists non-empty slots in slot order. So: hold [A@0, B@1], drink
        // A in combat, claim drop C after → belt reads [C, B], not [B, C]
        // (shadow census v8 seeds 1012/1013/1028/1035/1044/1051 — every
        // pair reversed at the post-combat reward).
        use sts2_core::potions::PotionKind;
        let mut rs = fresh_run();
        assert!(rs.add_potion_to_belt(PotionKind::FirePotion));
        assert!(rs.add_potion_to_belt(PotionKind::EnergyPotion));
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Drink the Fire Potion (visible index 0) via the slot-aware
        // helper the use_potion path calls.
        assert_eq!(state.player.remove_potion_at(0), PotionKind::FirePotion);
        exit_combat(&mut rs, &state);
        assert_eq!(rs.potions, vec![PotionKind::EnergyPotion]);
        // The post-combat drop fills the emptied slot 0 → lists FIRST.
        assert!(rs.claim_potion_reward(PotionKind::BlockPotion));
        assert_eq!(
            rs.potions,
            vec![PotionKind::BlockPotion, PotionKind::EnergyPotion],
            "reward potion fills the drunk slot 0 and lists before the held potion"
        );
    }

    #[test]
    fn enter_combat_propagates_act_index() {
        let mut rs = fresh_run();
        rs.act_index = 3;
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert_eq!(state.act_index, 3);
    }

    #[test]
    fn exit_combat_writes_back_current_hp() {
        let mut rs = fresh_run();
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Simulate damage during combat.
        state.player.current_hp = 41;

        exit_combat(&mut rs, &state);
        assert_eq!(rs.current_hp, 41);
    }

    #[test]
    fn exit_combat_writes_back_max_hp_gain() {
        // Combat-side max-HP gains (Feed kill, FruitJuice, …) must persist to the
        // run. enter_combat carries max_hp IN; exit_combat must carry it back OUT,
        // and clamp current_hp to the FRESH max — not the stale pre-combat value.
        let mut rs = fresh_run();
        let before = rs.max_hp;
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Simulate an in-combat +3 max-HP gain that also raises current_hp.
        state.player.max_hp = before + 3;
        state.player.current_hp = before + 3;

        exit_combat(&mut rs, &state);
        assert_eq!(rs.max_hp, before + 3, "in-combat +3 max_hp persists to run");
        assert_eq!(
            rs.current_hp,
            before + 3,
            "current_hp clamps to the fresh (raised) max, not the stale one"
        );
    }

    #[test]
    fn exit_combat_clamps_current_hp_to_max_hp() {
        let mut rs = fresh_run();
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Hypothetical over-heal beyond max_hp — bridge clamps.
        state.player.current_hp = 999;
        exit_combat(&mut rs, &state);
        assert_eq!(rs.current_hp, rs.max_hp);
    }

    // ─── sts2-rs-o62e7: LavaLamp firing-site shim ─────────────────────

    #[test]
    fn enter_combat_seeds_lava_lamp_mirror_when_run_carries_it() {
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        let lava_lamp = state
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::LavaLamp)
            .expect("LavaLamp mirror row pushed by enter_combat");
        assert_eq!(lava_lamp.counter, 0, "fresh combat starts clean");
    }

    #[test]
    fn enter_combat_skips_lava_lamp_mirror_when_run_lacks_it() {
        let rs = fresh_run();
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        assert!(
            !state
                .relics
                .iter()
                .any(|r| r.kind == sts2_core::RelicKind::LavaLamp),
            "no LavaLamp ownership → no mirror row"
        );
    }

    #[test]
    fn exit_combat_flushes_lava_lamp_flag_back_to_run_state() {
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Simulate the combat-side listener firing on a damage event:
        // the dispatcher routes through `on_after_damage_received_lava_lamp`,
        // which latches `Relic.counter = 1`.
        let ctx = sts2_core::hooks::DamageCtx {
            // LavaLamp gates on `target == Player`; dealer is
            // unused so any variant is fine. Mirror the "unknown
            // dealer" shape from the Phase-2 fixture: `Player`.
            dealer: sts2_core::hooks::CreatureRef::Player,
            target: sts2_core::hooks::CreatureRef::Player,
            props: sts2_core::hooks::ValueProps::NONE,
        };
        let _ = sts2_core::relic_effects::dispatch_after_damage_received(&mut state, &ctx, 5);
        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.relic_counters[&sts2_core::RelicId::LavaLamp],
            1,
            "damage taken → counter mirrored to run state"
        );
    }

    #[test]
    fn exit_combat_writes_zero_for_clean_combat() {
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        // No damage dispatched — counter stays at 0.
        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.relic_counters[&sts2_core::RelicId::LavaLamp],
            0,
            "clean combat → counter is 0"
        );
    }

    /// **Full chain (real damage)** — a real combat damage event routed
    /// through `apply_damage_to_player` auto-fires the registered
    /// `after_damage_received` listener (no manual dispatch), latching the
    /// combat-side flag; `exit_combat` mirrors it to the run state; and the
    /// run-side `modify_card_reward_options_late` listener then leaves the
    /// reward cards un-upgraded. Locks in the end-to-end o62e7 wiring.
    #[test]
    fn lava_lamp_full_chain_real_damage_blocks_reward_upgrade() {
        use sts2_core::cards::CardId;
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Real (non-unblockable) damage through the combat pipeline — the
        // pipeline calls dispatch_after_damage_received itself.
        let _ = sts2_core::combat_loop::apply_damage_to_player(
            &mut state,
            sts2_core::hooks::CreatureRef::Player,
            5,
            sts2_core::hooks::ValueProps::MOVE,
            None,
        );
        let counter = state
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::LavaLamp)
            .expect("mirror row present")
            .counter;
        assert_eq!(counter, 1, "real damage auto-latches the LavaLamp flag");
        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.relic_counters[&sts2_core::RelicId::LavaLamp],
            1,
            "flag flushed to run state"
        );
        // Reward path: took damage → cards NOT upgraded.
        let mut cards =
            vec![
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("strike pod"),
            ];
        let _ =
            sts2_core::run_effects::dispatch_modify_card_reward_options_late(&mut rs, &mut cards);
        assert!(
            !cards[0].upgraded,
            "took damage → reward cards stay un-upgraded"
        );
    }

    /// **Full chain (clean combat)** — no damage taken leaves the flag at
    /// 0 through `exit_combat`, and the reward listener upgrades the
    /// upgradable reward cards.
    #[test]
    fn lava_lamp_full_chain_clean_combat_upgrades_reward() {
        use sts2_core::cards::CardId;
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        // No damage dispatched.
        exit_combat(&mut rs, &state);
        assert_eq!(rs.relic_counters[&sts2_core::RelicId::LavaLamp], 0);
        let mut cards =
            vec![
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("strike pod"),
            ];
        let _ =
            sts2_core::run_effects::dispatch_modify_card_reward_options_late(&mut rs, &mut cards);
        assert!(
            cards[0].upgraded,
            "no damage → reward cards upgraded by LavaLamp"
        );
    }

    #[test]
    fn after_damage_received_lava_lamp_gates_on_unblockable() {
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let player_uid = state
            .player
            .creature_uid
            .expect("player-Creature initialized");
        // UNBLOCKABLE damage must NOT trip the flag (Python parity).
        let ctx = sts2_core::hooks::DamageCtx {
            dealer: sts2_core::hooks::CreatureRef::Enemy(player_uid),
            target: sts2_core::hooks::CreatureRef::Player,
            props: sts2_core::hooks::ValueProps::UNBLOCKABLE,
        };
        let _ = sts2_core::relic_effects::dispatch_after_damage_received(&mut state, &ctx, 5);
        let lava_lamp = state
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::LavaLamp)
            .expect("mirror row present");
        assert_eq!(
            lava_lamp.counter, 0,
            "UNBLOCKABLE damage must not latch the flag"
        );
    }

    #[test]
    fn reset_lava_lamp_flag_clears_run_state_slot_when_owned() {
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);
        rs.relic_counters.insert(sts2_core::RelicId::LavaLamp, 1);
        reset_lava_lamp_flag(&mut rs);
        assert_eq!(rs.relic_counters[&sts2_core::RelicId::LavaLamp], 0);
    }

    #[test]
    fn reset_lava_lamp_flag_is_noop_when_unowned() {
        let mut rs = fresh_run();
        // No LavaLamp in rs.relics.
        reset_lava_lamp_flag(&mut rs);
        assert!(!rs
            .relic_counters
            .contains_key(&sts2_core::RelicId::LavaLamp));
    }

    /// End-to-end: combat damage on LavaLamp owner → exit_combat
    /// flushes the flag → run-side modify_card_reward_options_late
    /// listener SUPPRESSES upgrades (damage taken). Then a clean
    /// combat → upgrades fire. Exercises both o62e7 (firing site) +
    /// 67co3 (consumer) in one flow.
    #[test]
    fn lava_lamp_end_to_end_dirty_then_clean_combat() {
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();

        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::LavaLamp);

        // === Combat 1: dirty (player takes damage) ===
        reset_lava_lamp_flag(&mut rs);
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let ctx = sts2_core::hooks::DamageCtx {
            dealer: sts2_core::hooks::CreatureRef::Player,
            target: sts2_core::hooks::CreatureRef::Player,
            props: sts2_core::hooks::ValueProps::NONE,
        };
        let _ = sts2_core::relic_effects::dispatch_after_damage_received(&mut state, &ctx, 3);
        exit_combat(&mut rs, &state);
        let mut cards = vec![sts2_core::cards::Card {
            card_id: sts2_core::cards::CardId::StrikeIronclad,
            upgraded: false,
            ..sts2_core::cards::Card::pod_defaults()
        }];
        let _ =
            sts2_core::run_effects::dispatch_modify_card_reward_options_late(&mut rs, &mut cards);
        assert!(
            !cards[0].upgraded,
            "dirty combat → card reward NOT upgraded"
        );

        // === Combat 2: clean (no damage) ===
        reset_lava_lamp_flag(&mut rs);
        let state = enter_combat(&rs, select_first(act1_normal_pool()));
        // No damage dispatched.
        exit_combat(&mut rs, &state);
        let mut cards = vec![sts2_core::cards::Card {
            card_id: sts2_core::cards::CardId::StrikeIronclad,
            upgraded: false,
            ..sts2_core::cards::Card::pod_defaults()
        }];
        let _ =
            sts2_core::run_effects::dispatch_modify_card_reward_options_late(&mut rs, &mut cards);
        assert!(cards[0].upgraded, "clean combat → card reward upgraded");
    }

    /// A Scythe upgraded only in this fight (Armaments) still grows its
    /// permanent card: C# `TheScythe.OnPlay` calls
    /// `(base.DeckVersion as TheScythe)?.BuffFromPlay(intValue)` with the
    /// combat copy's upgraded `Increase` (`TheScythe.cs:71-73`, 4 → 5 on
    /// upgrade), and `DeckVersion` is the master card the copy was cloned from
    /// (`Player.cs:811`). Pairing combat copies to master cards by upgrade flag
    /// dropped the growth: the upgraded copy found no upgraded master.
    #[test]
    fn the_scythe_upgraded_in_combat_still_grows_its_master_card() {
        use crate::cards::necrobinder::the_scythe::play_the_scythe;
        use sts2_core::cards::CardId;

        crate::cards::dispatch::ensure_installed();

        let mut rs = fresh_run();
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::TheScythe, false)
                .expect("scythe spec"),
        );
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let scythe_idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::TheScythe)
            .expect("scythe cloned into combat");
        let uid = state.cards[scythe_idx].uid;
        assert!(sts2_core::card_effects::upgrade_card_uid(&mut state, uid));
        let enemy = state.enemy_uids[0];
        for _ in 0..2 {
            state.player.play.push(uid);
            play_the_scythe(&mut state, Some(enemy));
            state.player.play.pop();
        }
        assert_eq!(
            state.cards[scythe_idx].base_damage, 23,
            "two upgraded plays: 13 → 18 → 23 (Increase 5)"
        );

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].base_damage, 23,
            "the growth reaches the unupgraded master Scythe"
        );
        assert!(!rs.master_deck[0].upgraded, "the upgrade stays combat-only");
    }

    /// Bead `sts2-rs-RP114`: The Scythe's `IncreasedDamage` is run-persistent
    /// (C# `[SavedProperty]` + `DeckVersion.BuffFromPlay`). Playing it in
    /// combat grows its `base_damage`; `exit_combat` must fold that growth back
    /// onto the master-deck card so a subsequent `enter_combat` starts boosted.
    #[test]
    fn the_scythe_growth_persists_across_combat_round_trip() {
        use crate::cards::necrobinder::the_scythe::play_the_scythe;
        use sts2_core::cards::CardId;

        crate::cards::dispatch::ensure_installed();

        let mut rs = fresh_run();
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::TheScythe, false)
                .expect("scythe spec"),
        );
        // Sanity: master starts at the spec base.
        assert_eq!(rs.master_deck[0].base_damage, 13);

        // === Combat 1 ===
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // The combat copy starts at the master's base.
        let scythe_idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::TheScythe)
            .expect("scythe cloned into combat");
        assert_eq!(state.cards[scythe_idx].base_damage, 13);

        // Drive two plays through the real handler.
        let enemy = state.enemy_uids[0];
        let uid = state.cards[scythe_idx].uid;
        state.player.play.push(uid);
        play_the_scythe(&mut state, Some(enemy));
        state.player.play.pop();
        state.player.play.push(uid);
        play_the_scythe(&mut state, Some(enemy));
        state.player.play.pop();
        assert_eq!(
            state.cards[scythe_idx].base_damage, 21,
            "two plays: 13 → 17 → 21 (v0.107.1 Increase 4)"
        );

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].base_damage, 21,
            "growth folded back onto the master-deck Scythe"
        );

        // === Combat 2 starts boosted ===
        let state2 = enter_combat(&rs, select_first(act1_normal_pool()));
        let scythe2 = state2
            .cards
            .iter()
            .find(|c| c.card_id == CardId::TheScythe)
            .expect("scythe cloned into combat 2");
        assert_eq!(
            scythe2.base_damage, 21,
            "next combat's Scythe copy starts from the accumulated value"
        );
    }

    /// GH #838: Genetic Algorithm's `IncreasedBlock` is run-persistent (C#
    /// `[SavedProperty]` + `(base.DeckVersion as GeneticAlgorithm)?.BuffFromPlay`,
    /// `GeneticAlgorithm.cs:69`). Its growth lives in `base_block`, not
    /// `base_damage`, so the fold-back must copy the block stat; before the fix
    /// every combat restarted GA at 1 block.
    #[test]
    fn genetic_algorithm_growth_persists_across_combat_round_trip() {
        use crate::cards::defect::genetic_algorithm::play_genetic_algorithm;
        use sts2_core::cards::CardId;

        crate::cards::dispatch::ensure_installed();

        let mut rs = fresh_run();
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::GeneticAlgorithm, false)
                .expect("genetic algorithm spec"),
        );
        assert_eq!(
            rs.master_deck[0].base_block, 1,
            "C# CurrentBlock starts at 1"
        );

        // === Combat 1: two plays, 1 -> 4 -> 7 ===
        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let ga_idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::GeneticAlgorithm)
            .expect("GA cloned into combat");
        assert_eq!(state.cards[ga_idx].base_block, 1);
        let uid = state.cards[ga_idx].uid;
        for _ in 0..2 {
            state.player.play.push(uid);
            play_genetic_algorithm(&mut state, None);
            state.player.play.pop();
        }
        assert_eq!(state.cards[ga_idx].base_block, 7, "two plays: 1 -> 4 -> 7");

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].base_block, 7,
            "growth folded back onto the master-deck GA"
        );
        assert_eq!(rs.master_deck[0].base_damage, 0, "damage stat untouched");

        // === Combat 2 starts boosted ===
        let state2 = enter_combat(&rs, select_first(act1_normal_pool()));
        let ga2 = state2
            .cards
            .iter()
            .find(|c| c.card_id == CardId::GeneticAlgorithm)
            .expect("GA cloned into combat 2");
        assert_eq!(
            ga2.base_block, 7,
            "next combat's GA starts from the accumulated value"
        );
    }

    /// GH #1337: `ShowOff.IncreaseAim` also raises the deck copy
    /// (`(base.DeckVersion as ShowOff)?.IncreaseAim(amount)`, `ShowOff.cs`,
    /// `IncreasedAim` is a `[SavedProperty]`), so a kill's Aim outlasts the
    /// fight. A ShowOff generated mid-combat has no `DeckVersion`: its growth
    /// stays in the fight.
    #[test]
    fn show_off_aim_persists_across_combat_round_trip() {
        use sts2_core::cards::{CardId, VarKey};

        crate::cards::dispatch::ensure_installed();

        let show_off = || {
            crate::cards::spec_index::card_pod_from_id(CardId::ShowOffCard, false)
                .expect("show off spec")
        };
        let mut rs = fresh_run();
        rs.master_deck.push(show_off());
        rs.master_deck.push(show_off());

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let link = state.deck_link.expect("a run combat links its deck");
        let first = link.uid_of(0).expect("master[0] has a combat copy");
        state.cards[first.get() as usize - 1].set_combat_var(VarKey::Generic, 4);
        // A ShowOff generated in the fight, grown past both deck copies.
        let mut generated = show_off();
        generated.uid = sts2_core::CardUid::new(u32::try_from(state.cards.len() + 1).expect("u32"))
            .expect("nz");
        generated.set_combat_var(VarKey::Generic, 9);
        state.cards.push(generated);

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].combat_var(VarKey::Generic),
            4,
            "the kill's IncreasedAim reaches the deck ShowOff"
        );
        assert_eq!(
            rs.master_deck[1].combat_var(VarKey::Generic),
            0,
            "the other ShowOff keeps its own; the generated one has no deck card"
        );

        let state2 = enter_combat(&rs, select_first(act1_normal_pool()));
        let link2 = state2.deck_link.expect("link");
        let copy = &state2.cards[link2.uid_of(0).expect("copy").get() as usize - 1];
        assert_eq!(
            copy.combat_var(VarKey::Generic),
            4,
            "the next combat's ShowOff starts from the raised Aim"
        );
    }

    /// GH #952: Goopy's `AfterCardPlayed` also bumps the deck copy's amount
    /// (`base.Card.DeckVersion.Enchantment.Amount++`, `Goopy.cs`), so the growth
    /// outlasts the fight. Only the combat copies of master-deck cards fold
    /// back: a clone generated mid-combat has no `DeckVersion`, so its own
    /// growth stays in the fight.
    #[test]
    fn goopy_growth_persists_across_combat_round_trip() {
        use sts2_core::cards::{CardId, EnchantmentId};

        crate::cards::dispatch::ensure_installed();

        let defend = || {
            let mut c = crate::cards::spec_index::card_pod_from_id(CardId::DefendIronclad, false)
                .expect("defend spec");
            c.set_enchantment(EnchantmentId::Goopy, 1);
            c
        };
        let mut rs = fresh_run();
        rs.master_deck.push(defend());
        rs.master_deck.push(defend());

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let goopy: Vec<usize> = state
            .cards
            .iter()
            .enumerate()
            .filter(|(_, c)| c.has_enchantment(EnchantmentId::Goopy))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(goopy.len(), 2, "both Goopy Defends cloned into combat");
        // The arena holds the deck reversed: arena[goopy[1]] is master[0].
        let first_deck_card = state.cards[goopy[1]].uid;
        for _ in 0..2 {
            sts2_core::enchantment_hooks::dispatch_after_card_played(&mut state, first_deck_card);
        }
        // A mid-combat clone of a Goopy card, grown far past both deck copies.
        let mut clone = state.cards[goopy[0]];
        clone.uid = sts2_core::CardUid::new(u32::try_from(state.cards.len() + 1).expect("u32"))
            .expect("nz");
        clone.set_enchantment(EnchantmentId::Goopy, 9);
        state.cards.push(clone);

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].enchantment(EnchantmentId::Goopy),
            3,
            "two plays: 1 -> 3"
        );
        assert_eq!(
            rs.master_deck[1].enchantment(EnchantmentId::Goopy),
            1,
            "the unplayed Defend keeps its amount; the clone's growth is not its own"
        );

        let state2 = enter_combat(&rs, select_first(act1_normal_pool()));
        let mut amounts: Vec<i32> = state2
            .cards
            .iter()
            .map(|c| c.enchantment(EnchantmentId::Goopy))
            .filter(|&a| a > 0)
            .collect();
        amounts.sort_unstable();
        assert_eq!(amounts, [1, 3], "combat 2 starts from the grown deck copy");
    }

    /// Bead `sts2-rs-nfoh0`: ForbiddenGrimoirePower.AfterCombatEnd. A player
    /// carrying ForbiddenGrimoire(N) at combat end stages N card-removal picks
    /// on the run-state reward queue via the `exit_combat` seam.
    #[test]
    fn exit_combat_stages_forbidden_grimoire_card_removals() {
        let mut rs = fresh_run();
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let player_uid = combat
            .player
            .creature_uid
            .expect("player-Creature initialized");
        sts2_core::card_effects::apply_power_to_creature(
            &mut combat,
            player_uid,
            sts2_core::PowerKind::ForbiddenGrimoire,
            2,
        );

        exit_combat(&mut rs, &combat);

        assert_eq!(
            rs.pending_rewards,
            vec![sts2_core::runstate::Reward::RemoveCard { count: 2 }],
            "ForbiddenGrimoire(2) stages 2 card-removal picks at combat end"
        );
    }

    /// No ForbiddenGrimoire → no card-removal reward staged.
    #[test]
    fn exit_combat_stages_no_removal_without_grimoire() {
        let mut rs = fresh_run();
        let combat = enter_combat(&rs, select_first(act1_normal_pool()));
        exit_combat(&mut rs, &combat);
        assert!(
            !rs.pending_rewards
                .iter()
                .any(|r| matches!(r, sts2_core::runstate::Reward::RemoveCard { .. })),
            "no Grimoire → no card-removal reward"
        );
    }

    /// `RoyaltiesPower.AfterCombatEnd` grants `Amount` gold on a WON combat
    /// (Regent's `RoyaltiesCard` stacks 30 → +30 gold). C# `RoyaltiesPower.cs`.
    #[test]
    fn exit_combat_grants_royalties_gold_on_victory() {
        let mut rs = fresh_run();
        let gold_before = rs.gold;
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        combat.player_won = true;
        let player_uid = combat
            .player
            .creature_uid
            .expect("player-Creature initialized");
        sts2_core::card_effects::apply_power_to_creature(
            &mut combat,
            player_uid,
            sts2_core::PowerKind::Royalties,
            30,
        );

        exit_combat(&mut rs, &combat);

        // The reward screen collects the queued extra gold.

        rs.grant_extra_reward_gold();

        assert_eq!(
            rs.gold,
            gold_before + 30,
            "Royalties(30) on victory grants 30 gold"
        );
    }

    /// C# collects the Royalties extra reward from the reward screen, after
    /// every `AfterCombatEnd` hook has run, so a Toy Box melt in that walk
    /// already took a wax Bowler Hat out of `ModifyGoldGained`: the 30 gold
    /// arrives unscaled. Rust granted it inside `exit_combat` before the melt,
    /// at x1.25 (Regent loadout v0.111.0 seed 7135: 37 instead of 30).
    #[test]
    fn exit_combat_royalties_gold_misses_a_bowler_hat_toy_box_melts() {
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::ToyBox);
        rs.relics.push(sts2_core::RelicId::BowlerHat);
        rs.wax_relics.insert(sts2_core::RelicId::BowlerHat);
        rs.relic_counters.insert(
            sts2_core::RelicId::ToyBox,
            crate::relics::shop_event::TOY_BOX_COMBATS - 1,
        );
        let gold_before = rs.gold;
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        combat.player_won = true;
        let player_uid = combat
            .player
            .creature_uid
            .expect("player-Creature initialized");
        sts2_core::card_effects::apply_power_to_creature(
            &mut combat,
            player_uid,
            sts2_core::PowerKind::Royalties,
            30,
        );

        exit_combat(&mut rs, &combat);

        // The reward screen collects the queued extra gold.

        rs.grant_extra_reward_gold();

        assert!(
            !rs.owns_active_relic(sts2_core::RelicId::BowlerHat),
            "melted"
        );
        assert_eq!(
            rs.gold,
            gold_before + 30,
            "the melted hat no longer scales it"
        );
    }

    /// A Boss room in the last act offers an EMPTY reward set before
    /// v0.113.0: C# `RewardsSet.WithRewardsFromRoom` returns before the
    /// `ExtraRewards` merge (`RewardsSet.cs:91-94` in v0.107.1 / v0.111.0),
    /// so Royalties gold, Grimoire removals and Heist gold-back are never
    /// offered there (Ironclad seed 2164, v0.111.0: Royalties 40 paid at the
    /// final boss). An earlier act's boss still pays them. v0.113.0 skips only
    /// the default rewards and merges the extras (`RewardsSet.cs:96-103`;
    /// act23 Regent:1003: Royalties+ paid 40 at the final boss).
    #[test]
    fn exit_combat_no_extra_rewards_on_last_act_boss() {
        use sts2_core::GameVersion::{V0_111_0, V0_113_0};
        for (act, version, expect_extras) in [
            (2, V0_111_0, true),
            (3, V0_111_0, false),
            (2, V0_113_0, true),
            (3, V0_113_0, true),
        ] {
            let mut rs = fresh_run();
            rs.game_version = version;
            rs.act_index = act;
            rs.current_room = Some(sts2_core::runstate::Room::new(
                sts2_core::runstate::RoomType::Boss,
            ));
            let gold_before = rs.gold;
            let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
            combat.player_won = true;
            combat.heist_recovered_gold = 15;
            let player_uid = combat
                .player
                .creature_uid
                .expect("player-Creature initialized");
            for (power, amount) in [
                (sts2_core::PowerKind::Royalties, 40),
                (sts2_core::PowerKind::ForbiddenGrimoire, 1),
            ] {
                sts2_core::card_effects::apply_power_to_creature(
                    &mut combat,
                    player_uid,
                    power,
                    amount,
                );
            }

            exit_combat(&mut rs, &combat);

            // The reward screen collects the queued extra gold.

            rs.grant_extra_reward_gold();

            let (gold, removals) = if expect_extras {
                (
                    gold_before + 55,
                    vec![sts2_core::runstate::Reward::RemoveCard { count: 1 }],
                )
            } else {
                (gold_before, vec![])
            };
            assert_eq!(rs.gold, gold, "act {act} {version:?} boss gold");
            assert_eq!(
                rs.pending_rewards, removals,
                "act {act} {version:?} boss removals"
            );
        }
    }

    /// Royalties gold is NOT granted on a LOST combat (no rewards screen) —
    /// mirrors C# (the extra `GoldReward` is never collected) and the
    /// `royalties_gold_on_victory` helper's `_on_victory` contract.
    #[test]
    fn exit_combat_no_royalties_gold_on_loss() {
        let mut rs = fresh_run();
        let gold_before = rs.gold;
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        combat.player_won = false;
        let player_uid = combat
            .player
            .creature_uid
            .expect("player-Creature initialized");
        sts2_core::card_effects::apply_power_to_creature(
            &mut combat,
            player_uid,
            sts2_core::PowerKind::Royalties,
            30,
        );

        exit_combat(&mut rs, &combat);

        assert_eq!(rs.gold, gold_before, "no Royalties gold on a lost combat");
    }

    /// Bead `sts2-rs-RP13`: a SwipePower thief that escapes/survives keeps the
    /// stolen card — `exit_combat` removes it from the run `master_deck`
    /// (mirroring C# `SwipePower.Steal` → `RemoveFromDeck`, never restored).
    #[test]
    fn exit_combat_removes_escaped_swiped_card_from_master_deck() {
        use sts2_core::cards::CardId;
        let mut rs = fresh_run();
        for _ in 0..2 {
            rs.master_deck.push(
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("strike spec"),
            );
        }
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let before = rs.master_deck.len();
        let victim = rs.master_deck[0].card_id;
        let victim_up = rs.master_deck[0].upgraded;
        let same = |c: &sts2_core::cards::Card| c.card_id == victim && c.upgraded == victim_up;
        let count_before = rs.master_deck.iter().filter(|c| same(c)).count();
        let thief = *combat.enemy_uids.first().expect("combat has an enemy");

        combat.record_swipe_steal(thief, victim, victim_up);
        exit_combat(&mut rs, &combat);

        assert_eq!(
            rs.master_deck.len(),
            before - 1,
            "an escaped thief's stolen card is removed from the run deck"
        );
        assert_eq!(
            rs.master_deck.iter().filter(|c| same(c)).count(),
            count_before - 1,
            "exactly one matching (card_id, upgraded) card is removed"
        );
    }

    /// A SwipePower thief that DIES hands the stolen card back as a
    /// `SpecialCardReward` (SwipePower.cs:51-53), whose `CardPileCmd.Add`
    /// appends it (SpecialCardReward.cs:79) on the reward screen: the exit
    /// write-back takes it out of its slot and stashes it for the run loop to
    /// append (Defect act23 seed 1005, Ironclad seed 2151 act 2).
    #[test]
    fn exit_combat_stashes_reclaimed_swiped_card_for_the_reward_claim() {
        use sts2_core::cards::CardId;
        let mut rs = fresh_run();
        for id in [CardId::StrikeIronclad, CardId::Zap] {
            rs.master_deck
                .push(crate::cards::spec_index::card_pod_from_id(id, false).expect("card spec"));
        }
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let before: Vec<_> = rs.master_deck.iter().map(|c| c.card_id).collect();
        let victim = rs.master_deck[0].card_id;
        let victim_up = rs.master_deck[0].upgraded;
        assert_ne!(
            before.last(),
            Some(&victim),
            "fixture: victim not already last"
        );
        let thief = *combat.enemy_uids.first().expect("combat has an enemy");

        combat.record_swipe_steal(thief, victim, victim_up);
        combat.reclaim_swipe_on_death(thief);
        exit_combat(&mut rs, &combat);

        let after: Vec<_> = rs.master_deck.iter().map(|c| c.card_id).collect();
        assert_eq!(after, before[1..].to_vec());
        let stashed: Vec<_> = rs.pending_swipe_returns.iter().map(|c| c.card_id).collect();
        assert_eq!(stashed, vec![victim]);
    }

    /// GH #1766: a FatGremlin that fled with the merc's stolen gold leaves
    /// the fight no gold reward.
    #[test]
    fn a_fat_gremlin_fled_with_stolen_gold_leaves_no_gold() {
        use sts2_core::MonsterKind;
        let mut rs = fresh_run();
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let merc = combat.spawn_enemy(MonsterKind::GremlinMerc);
        sts2_core::card_effects::apply_power_to_creature(
            &mut combat,
            merc,
            sts2_core::PowerKind::Thievery,
            20,
        );
        for p in &mut combat.powers {
            if p.kind == sts2_core::PowerKind::Thievery {
                p.counter = 15;
            }
        }
        let fat = combat.spawn_enemy(MonsterKind::FatGremlin);
        for c in &mut combat.creatures {
            if c.id == merc.0 {
                c.current_hp = 0;
            }
            if c.id == fat.0 {
                c.intent_history.record(sts2_core::Intent::Escape);
                c.current_hp = 0;
            }
        }
        combat.escaped_creatures = 1;
        exit_combat(&mut rs, &combat);
        assert!(
            rs.last_combat_gold_proportion.abs() < 1e-9,
            "got {}",
            rs.last_combat_gold_proportion
        );
    }

    #[test]
    fn exit_combat_sets_gold_proportion_from_escaped_creatures() {
        // C# `CombatRoom.GoldProportion = 1 - escaped / total` (`CombatRoom.cs:216`).
        // Bead `sts2-rs-RP15`.
        let mut rs = fresh_run();
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let total = combat.enemy_uids.len();
        assert!(total >= 1, "fixture combat has at least one enemy");

        // No escapes → full gold.
        combat.escaped_creatures = 0;
        exit_combat(&mut rs, &combat);
        assert!((rs.last_combat_gold_proportion - 1.0).abs() < 1e-9);

        // Every monster fled → 0 proportion (no gold).
        combat.escaped_creatures = total as u32;
        exit_combat(&mut rs, &combat);
        assert!(
            rs.last_combat_gold_proportion.abs() < 1e-9,
            "all fled ⇒ GoldProportion 0, got {}",
            rs.last_combat_gold_proportion
        );
        // And the gold roll yields nothing (no Rewards read) at proportion 0.
        assert_eq!(
            rs.roll_encounter_gold(sts2_core::runstate::RoomType::Monster, 0.0),
            None
        );
    }

    /// Exit a won Battleworn Dummy fight carrying 30 Royalties, Forbidden
    /// Grimoire and 42 Heist gold; returns (gold gained, rewards staged).
    fn battleworn_extras_after_exit(
        version: sts2_core::GameVersion,
        timed_out: bool,
    ) -> (i32, usize) {
        use sts2_core::events::{BattlewornDummySetting, EventCombatRequest, EventEncounter};
        let mut rs = fresh_run();
        rs.game_version = version;
        rs.event_combat = Some(EventCombatRequest::resuming(
            EventEncounter::BattlewornDummy(BattlewornDummySetting::Setting1),
            sts2_core::events::EventId::BattlewornDummy,
        ));
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let player = combat.player.creature_uid.expect("player creature");
        for kind in [
            sts2_core::PowerKind::Royalties,
            sts2_core::PowerKind::ForbiddenGrimoire,
        ] {
            sts2_core::card_effects::apply_power_to_creature(&mut combat, player, kind, 30);
        }
        combat.gold = rs.gold;
        combat.heist_recovered_gold = 42;
        combat.player_won = true;
        combat.event_combat_timed_out = timed_out;
        let gold = rs.gold;
        let pending = rs.pending_rewards.len();

        exit_combat(&mut rs, &combat);

        // The reward screen collects the queued extra gold.

        rs.grant_extra_reward_gold();

        (rs.gold - gold, rs.pending_rewards.len() - pending)
    }

    /// v0.107.1: a fight whose encounter gives no rewards (Battleworn Dummy,
    /// `ShouldGiveRewards => false`, `BattlewornDummyEventEncounter.cs:28`)
    /// offers an EMPTY set (`RewardsCmd.OfferForRoomEnd` →
    /// `EmptyForRoom`, `RewardsCmd.cs:26-29`; `CombatRoom.cs:255` skips
    /// `OfferRoomEndRewards` outright) and `BattlewornDummy.Resume` never
    /// reads the room's `ExtraRewards`, so Royalties' gold, Forbidden
    /// Grimoire's removals and Heist's gold are never offered.
    #[test]
    fn a_no_rewards_event_fight_grants_none_of_its_extras_v0107() {
        assert_eq!(
            battleworn_extras_after_exit(sts2_core::GameVersion::V0_107_1, false),
            (0, 0)
        );
    }

    /// v0.111.0 `BattlewornDummy.Resume` (`BattlewornDummy.cs:110-116`)
    /// concatenates `combatRoom.ExtraRewards` onto its own reward list and
    /// offers them, unless the dummy ran out of time (the early `DEFEAT`
    /// return at `:76-79`). Parity seed Regent 6104 v0.111.0.
    #[test]
    fn battleworn_fight_offers_its_extras_on_v0111_unless_timed_out() {
        assert_eq!(
            battleworn_extras_after_exit(sts2_core::GameVersion::V0_111_0, false),
            (30 + 42, 1),
            "Royalties + Heist gold and one Grimoire removal reward"
        );
        assert_eq!(
            battleworn_extras_after_exit(sts2_core::GameVersion::V0_111_0, true),
            (0, 0),
            "RanOutOfTime offers nothing"
        );
    }

    /// GH #604: C# `HeistPower.BeforeDeath` hands the merc's stolen gold back
    /// as a `GoldReward` when the carrier is killed. `exit_combat` queues the
    /// engine-side ledger as reward gold — on a WON combat only, since an extra
    /// reward is collected off a rewards screen a lost combat never shows.
    #[test]
    fn exit_combat_returns_heist_gold_on_victory_only() {
        let mut rs = fresh_run();
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        combat.gold = rs.gold;
        combat.heist_recovered_gold = 42;

        let before = rs.gold;
        combat.player_won = false;
        exit_combat(&mut rs, &combat);
        // The reward screen collects the queued extra gold.
        rs.grant_extra_reward_gold();
        assert_eq!(
            rs.gold, before,
            "a lost combat never reaches the rewards screen"
        );

        let mut rs = fresh_run();
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        combat.gold = rs.gold;
        combat.heist_recovered_gold = 42;
        let before = rs.gold;
        combat.player_won = true;
        exit_combat(&mut rs, &combat);
        // The reward screen collects the queued extra gold.
        rs.grant_extra_reward_gold();
        assert_eq!(
            rs.gold,
            before + 42,
            "killing the carrier returns exactly the gold it was holding"
        );
    }

    /// A card upgraded only in this fight (Armaments) and then stolen by a
    /// thief that escapes leaves the deck as its PERMANENT card: C#
    /// `SwipePower.Steal` removes `card.DeckVersion` (`SwipePower.cs:73-75`),
    /// the master card the combat copy was cloned from
    /// (`Player.PopulateCombatState`, `Player.cs:811`), whatever the copy's
    /// combat-only upgrade. Pairing by the copy's `(card_id, upgraded)` took
    /// the deck's permanently upgraded Uppercut+ instead.
    #[test]
    fn exit_combat_removes_the_stolen_cards_deck_version_after_a_combat_upgrade() {
        use sts2_core::cards::CardId;
        crate::cards::dispatch::ensure_installed();
        let mut rs = fresh_run();
        rs.master_deck = vec![
            crate::cards::spec_index::card_pod_from_id(CardId::Uppercut, false).expect("spec"),
            crate::cards::spec_index::card_pod_from_id(CardId::Uppercut, true).expect("spec"),
        ];
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let piles: Vec<sts2_core::CardUid> = combat
            .player
            .draw
            .iter()
            .chain(combat.player.discard.iter())
            .chain(combat.player.hand.iter())
            .copied()
            .collect();
        let target = piles
            .iter()
            .copied()
            .find(|u| !combat.cards[u.get() as usize - 1].upgraded)
            .expect("the unupgraded Uppercut is in the fight");
        // Armaments-style in-combat upgrade, then leave it the only stealable card.
        assert!(sts2_core::card_effects::upgrade_card_uid(
            &mut combat,
            target
        ));
        combat.player.draw = smallvec::smallvec![target];
        combat.player.discard.clear();
        combat.player.hand = piles.into_iter().filter(|u| *u != target).collect();
        let thief = *combat.enemy_uids.first().expect("combat has an enemy");
        crate::monsters::act2_hive::thieving_hopper_thievery_effect(&mut combat, thief);
        assert_eq!(combat.swipe_stolen.len(), 1, "one card stolen");

        exit_combat(&mut rs, &combat);

        assert_eq!(rs.master_deck.len(), 1, "the escaped thief keeps one card");
        assert!(
            rs.master_deck[0].upgraded,
            "the deck keeps its permanent Uppercut+; the stolen card was the unupgraded one"
        );
    }

    /// BurningSticks' once-per-combat latch rides `Relic.counter`, which the
    /// run carries between combats; C# re-arms it on every combat room
    /// (`BurningSticks.cs:33-42`), so a new combat starts un-used.
    #[test]
    fn burning_sticks_rearms_each_combat() {
        crate::relics::dispatch::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::BurningSticks);
        rs.relic_counters
            .insert(sts2_core::RelicId::BurningSticks, 1);
        let combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let sticks = combat
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::BurningSticks)
            .expect("BurningSticks carried into combat");
        assert_eq!(sticks.counter, 0, "a fresh combat re-arms BurningSticks");
    }

    /// PaelsEye's `UsedThisCombat` (bit 0 of `Relic.counter`) is cleared at
    /// combat end in C# (`PaelsEye.cs:142-147`); the run must not carry it
    /// into the next combat.
    #[test]
    fn paels_eye_rearms_each_combat() {
        crate::relics::dispatch::ensure_installed();
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::PaelsEye);
        rs.relic_counters.insert(sts2_core::RelicId::PaelsEye, 0b01);
        let combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let eye = combat
            .relics
            .iter()
            .find(|r| r.kind == sts2_core::RelicKind::PaelsEye)
            .expect("PaelsEye carried into combat");
        assert_eq!(eye.counter & 0b01, 0, "a fresh combat re-arms PaelsEye");
    }

    #[test]
    fn exit_combat_keeps_reclaimed_swiped_card_in_master_deck() {
        use sts2_core::cards::CardId;
        let mut rs = fresh_run();
        for _ in 0..2 {
            rs.master_deck.push(
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("strike spec"),
            );
        }
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let before = rs.master_deck.len();
        let victim = rs.master_deck[0].card_id;
        let victim_up = rs.master_deck[0].upgraded;
        let thief = *combat.enemy_uids.first().expect("combat has an enemy");

        combat.record_swipe_steal(thief, victim, victim_up);
        // Thief died → SwipePower.BeforeDeath restored the card.
        combat.reclaim_swipe_on_death(thief);
        exit_combat(&mut rs, &combat);

        assert_eq!(
            rs.master_deck.len() + rs.pending_swipe_returns.len(),
            before,
            "a killed thief's stolen card stays in the run (deck or pending return)"
        );
    }

    /// Phase-0 combat-redesign gate (`docs/plans/2026-06-09-combat-phase0-foundations-implementation.md`,
    /// Task 1): the `relic_parity_gate_*` test above proves relics fire
    /// at `enter_combat`. This one proves the relic-bearing
    /// `CombatState` carries that difference *into a real MCTS search* —
    /// i.e. the cloned state searched in rollouts reflects the relic's
    /// effect — which is the Phase-0 acceptance for "combat-relic
    /// effects surface in MCTS rollouts." Same encounter + seed; the
    /// only difference is Vajra (+1 Strength at combat start), so the
    /// root value must differ from the bare control.
    #[test]
    #[serial_test::serial(relic_registry)]
    fn vajra_changes_search_root_value_vs_bare() {
        use sts2_core::potions::CharacterId;
        use sts2_mcts::{Mcts, MctsConfig};

        // Process-global channels: the search clones the state and
        // plays cards / fires relic listeners during rollouts, so the
        // card-dispatch and relic registries must be installed before
        // the search runs. All idempotent.
        crate::cards::dispatch::ensure_installed();
        crate::relics::dispatch::ensure_installed();
        sts2_core::relic_effects::ensure_installed();

        let cfg = MctsConfig {
            max_simulations: 2000,
            seed: 7,
            use_transposition_table: false,
            ..MctsConfig::default()
        };

        // Both arms get the real 10-card Ironclad starter deck so the
        // search has meaningful card-play actions (with an empty deck
        // the only legal move is EndTurn and every rollout is a forced
        // loss — relics cannot change a no-offense outcome). The arms
        // differ ONLY by the Vajra relic (+1 Strength at combat start),
        // which raises Strike/Bash damage and must shift the search's
        // root value.
        let mut rs = fresh_run();
        crate::run_callbacks::populate_starter_deck(&mut rs, CharacterId::Ironclad);
        let mut bare_rs = fresh_run();
        crate::run_callbacks::populate_starter_deck(&mut bare_rs, CharacterId::Ironclad);
        rs.relics.push(sts2_core::RelicId::Vajra);

        let with_relic = enter_combat(&rs, select_first(act1_normal_pool()));
        let bare = enter_combat(&bare_rs, select_first(act1_normal_pool()));

        // Sanity: the relic actually applied at combat start, and both
        // arms have a non-empty deck (so the search is non-trivial).
        assert_eq!(
            with_relic.player_power_amount(sts2_core::PowerKind::Strength),
            1
        );
        assert_eq!(bare.player_power_amount(sts2_core::PowerKind::Strength), 0);
        assert!(
            !with_relic.player.draw.is_empty() || !with_relic.player.hand.is_empty(),
            "starter deck must populate the combat draw pile/hand"
        );

        // The search must see the difference: root value with
        // +Strength should differ from bare. `Mcts::new` consumes the
        // state, so the sanity reads above happen first.
        let mut search_relic = Mcts::new(with_relic, cfg);
        search_relic.search();
        let q_relic = search_relic
            .root_q()
            .expect("relic-arm search produced a root value");

        let mut search_bare = Mcts::new(bare, cfg);
        search_bare.search();
        let q_bare = search_bare
            .root_q()
            .expect("bare-arm search produced a root value");

        assert!(
            (q_relic - q_bare).abs() > 1e-4,
            "search root value identical with vs without Vajra ({q_relic} vs {q_bare}) — relics not surfacing in search"
        );
    }

    // ─── cargo-mutants coverage: enter_combat_from_roster field/op kills ──

    /// The run's RNG streams must be carried into the combat verbatim:
    /// `state.run_rng` is a clone of `rs.rng` (same master seed) and the
    /// legacy `state.rng` is `Rng::new(rs.rng.seed)`. With a non-default run
    /// seed, deleting either field from the `CombatState { … }` expression
    /// (which falls back to the `..default()` seed-0 RNGs) is observable.
    /// Bead `sts2-rs-jenwp` (M3b combat-RNG carry-in).
    #[test]
    fn enter_combat_from_roster_carries_run_rng_streams() {
        const SEED: i32 = 0x5EED;
        let rs = RunState {
            rng: sts2_core::run_rng_set::RunRngSet::new(SEED),
            ..fresh_run()
        };
        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let state = enter_combat_from_roster(&rs, &roster, sts2_core::runstate::RoomType::Monster);

        // `run_rng` field present → clone of rs.rng, NOT the default seed-0 set.
        assert_eq!(
            state.run_rng.seed,
            u64::from(SEED as u32),
            "run_rng must be the run's RNG bundle (seed carried in), not the default seed-0 set"
        );
        // `rng` field present → `Rng::new(rs.rng.seed)`, NOT the default seed-0.
        assert_eq!(
            state.rng.seed(),
            u64::from(SEED as u32),
            "legacy combat rng must be seeded from the run's master seed, not 0"
        );
    }

    /// `FurCoat.BeforeCombatStart` (FurCoat.cs:130-149): a fight on a marked
    /// map point starts every enemy at 1 HP (max HP untouched), and
    /// `AfterCreatureAddedToCombat` (FurCoat.cs:151-163) does the same to a
    /// later summon. An unmarked room, or a run without the relic, is
    /// untouched. Same code in both builds.
    #[test]
    fn fur_coat_marked_room_starts_enemies_at_one_hp() {
        use sts2_core::map::{ActMap, MapCoord, MapPointType};
        use sts2_core::runstate::{Room, RoomType};
        use sts2_core::{GameVersion, RelicId};
        let marked = MapCoord::new(1, 2);
        let unmarked = MapCoord::new(0, 2);
        for version in [GameVersion::V0_107_1, GameVersion::V0_111_0] {
            for (coord, owns, want_one) in [
                (marked, true, true),
                (unmarked, true, false),
                (marked, false, false),
            ] {
                let mut rs = fresh_run();
                rs.game_version = version;
                if owns {
                    rs.relics.push(RelicId::FurCoat);
                }
                let mut map = ActMap::new(15);
                for c in [marked, unmarked] {
                    let idx = map.get_or_create(c.col, c.row);
                    map.point_mut(idx).point_type = MapPointType::Monster;
                }
                map.mark_room(marked, RelicId::FurCoat);
                rs.current_act_map = Some(map);
                rs.current_room = Some(Room {
                    room_type: RoomType::Monster,
                    map_coord: Some(coord),
                    map_point_type: Some(MapPointType::Monster),
                });
                let roster = [
                    (MonsterKind::Nibbit, MonsterSpawnArgs::None, 45),
                    (MonsterKind::Nibbit, MonsterSpawnArgs::None, 44),
                ];
                let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
                let label = format!("{version:?} {coord:?} owns={owns}");
                for uid in state.enemy_uids.clone() {
                    let c = state
                        .creatures
                        .iter()
                        .find(|c| c.id == uid.0)
                        .expect("enemy");
                    assert_eq!(c.current_hp == 1, want_one, "{label}");
                    assert!(c.max_hp >= 44, "{label}: max HP untouched");
                }
                let summon = state.spawn_enemy(MonsterKind::Nibbit);
                let c = state
                    .creatures
                    .iter()
                    .find(|c| c.id == summon.0)
                    .expect("summon");
                assert_eq!(c.current_hp == 1, want_one, "{label} summon");
            }
        }
    }

    /// `SpawnPosition.alone = (n == 1)` drives the Nibbit AI's opening move:
    /// a SOLO Nibbit opens on BUTT; a Nibbit in a pair does not. Flipping the
    /// `==` (to `!=`) inverts `alone` and shifts the opening state, so the move
    /// id distinguishes original from mutant.
    #[test]
    fn enter_combat_from_roster_spawn_position_alone_drives_nibbit_opener() {
        let solo = [(MonsterKind::Nibbit, MonsterSpawnArgs::None, 45)];
        let state =
            enter_combat_from_roster(&fresh_run(), &solo, sts2_core::runstate::RoomType::Monster);
        let move_id = nibbit_opening_move(&state, 0);
        assert_eq!(
            move_id, "BUTT",
            "a SOLO Nibbit (alone == true) opens on BUTT"
        );
    }

    /// `SpawnPosition.front = (i == 0)` drives the (non-alone) Nibbit opener:
    /// the FRONT (index 0) Nibbit of a pair opens on SLICE, the back one on
    /// HISS. Flipping the `==` inverts which index counts as front.
    #[test]
    fn enter_combat_from_roster_spawn_position_front_drives_nibbit_opener() {
        let pair = [
            (MonsterKind::Nibbit, MonsterSpawnArgs::None, 45),
            (MonsterKind::Nibbit, MonsterSpawnArgs::None, 45),
        ];
        let state =
            enter_combat_from_roster(&fresh_run(), &pair, sts2_core::runstate::RoomType::Monster);
        // front (alone == false, front == true) → SLICE
        assert_eq!(
            nibbit_opening_move(&state, 0),
            "SLICE",
            "the front Nibbit (i == 0, not alone) opens on SLICE"
        );
        // back (alone == false, front == false) → HISS
        assert_eq!(
            nibbit_opening_move(&state, 1),
            "HISS",
            "a non-front, non-alone Nibbit opens on HISS"
        );
    }

    /// Read the opening move id of the `slot`-th spawned enemy, assuming it's a
    /// Nibbit (whose initial DSL state is chosen by alone/front).
    fn nibbit_opening_move(state: &CombatState, slot: usize) -> &'static str {
        let uid = state.enemy_uids[slot];
        state
            .creatures
            .iter()
            .find(|c| c.id == uid.0)
            .expect("nibbit row")
            .ai
            .as_ref()
            .expect("nibbit AI wired")
            .current_move()
            .id
    }

    /// `monster_id` is set from `python_name(kind)` — the stable Python-pin
    /// name string. Replacing `python_name` with a constant ("xyzzy" / "")
    /// changes the spawned creature's `monster_id`, so pinning it to the real
    /// name kills both constant-return mutants.
    #[test]
    fn enter_combat_from_roster_sets_monster_id_from_python_name() {
        let roster = [(MonsterKind::Nibbit, MonsterSpawnArgs::None, 45)];
        let state = enter_combat_from_roster(
            &fresh_run(),
            &roster,
            sts2_core::runstate::RoomType::Monster,
        );
        let uid = state.enemy_uids[0];
        let enemy = state
            .creatures
            .iter()
            .find(|c| c.id == uid.0)
            .expect("nibbit row");
        assert_eq!(
            enemy.monster_id,
            MonsterId("Nibbit"),
            "monster_id must come from MonsterKind::python_name, not a placeholder"
        );
    }

    /// `exit_combat`'s gold-proportion is `1 - escaped / total`. A multi-monster
    /// roster with a PARTIAL escape (1 of 2 fled) makes the division load-bearing:
    /// `1 - 1/2 = 0.5`, where swapping `/` for `*` would give `1 - 1*2 = -1`. The
    /// existing single-enemy test can't see this (`1/1 == 1*1`). Bead
    /// `sts2-rs-RP15`.
    #[test]
    fn exit_combat_gold_proportion_partial_escape_two_monsters() {
        let mut rs = fresh_run();
        let roster = [
            (MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57),
            (MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57),
        ];
        let mut combat =
            enter_combat_from_roster(&rs, &roster, sts2_core::runstate::RoomType::Monster);
        assert_eq!(combat.enemy_uids.len(), 2, "two-monster roster");

        combat.escaped_creatures = 1;
        exit_combat(&mut rs, &combat);
        assert!(
            (rs.last_combat_gold_proportion - 0.5).abs() < 1e-9,
            "1 of 2 fled ⇒ proportion 0.5, got {}",
            rs.last_combat_gold_proportion
        );
    }

    /// `run_persistent_scaled_stat` must return `Some` ONLY for the
    /// `DeckVersion` scalers. A catch-all mutant would treat every card as a scaler and propagate any
    /// combat-side `base_damage` growth onto the master deck. Seed a NON-scaler
    /// card (Strike), bump its combat copy's `base_damage`, and assert the
    /// master row is left untouched. Bead `sts2-rs-RP114`.
    #[test]
    fn non_scaler_card_growth_not_propagated_to_master_deck() {
        use sts2_core::cards::CardId;
        let mut rs = fresh_run();
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("strike spec"),
        );
        let master_base = rs.master_deck[0].base_damage;

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::StrikeIronclad)
            .expect("strike cloned into combat");
        // Simulate combat-side growth that MUST NOT leak to the master deck for
        // a non-scaler card.
        state.cards[idx].base_damage = master_base + 99;

        exit_combat(&mut rs, &state);
        assert_eq!(
            rs.master_deck[0].base_damage, master_base,
            "a non-scaler (Strike) must NOT propagate base_damage growth to the master deck"
        );
    }

    /// `remove_swiped_cards_from_master_deck` matches the stolen card by
    /// `(card_id && upgraded)`. With two same-id cards differing only by upgrade,
    /// stealing the UPGRADED one must remove the upgraded copy — never the
    /// un-upgraded one. An `&&`→`||` mutant matches on id alone and would strip
    /// the wrong (first-found) copy. Bead `sts2-rs-RP13`.
    #[test]
    fn exit_combat_swipe_removes_exact_upgraded_match_not_just_id() {
        use sts2_core::cards::CardId;
        let mut rs = fresh_run();
        // index 0: un-upgraded Strike, index 1: upgraded Strike.
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("strike spec"),
        );
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, true)
                .expect("strike+ spec"),
        );
        let mut combat = enter_combat(&rs, select_first(act1_normal_pool()));
        let thief = *combat.enemy_uids.first().expect("combat has an enemy");

        // Steal the UPGRADED Strike.
        combat.record_swipe_steal(thief, CardId::StrikeIronclad, true);
        exit_combat(&mut rs, &combat);

        assert_eq!(rs.master_deck.len(), 1, "exactly one card removed");
        assert!(
            !rs.master_deck[0].upgraded,
            "the upgraded Strike was stolen → only the un-upgraded copy remains"
        );
    }

    /// `propagate_scaling_cards_to_master_deck` only collects ids for which
    /// `run_persistent_scaled_stat(id).is_some() && !already_seen`. If the guard is dropped,
    /// EVERY distinct master-deck id would be collected as a "scaler"; the loop
    /// then pairs a non-scaler's combat copy onto its master row and would leak
    /// its growth. A deck of {Scythe, Strike} where the Strike copy grew lets the
    /// Strike leak under the mutant but stay put under the original.
    #[test]
    fn propagate_only_collects_actual_scaler_ids() {
        use crate::cards::necrobinder::the_scythe::play_the_scythe;
        use sts2_core::cards::CardId;
        crate::cards::dispatch::ensure_installed();

        let mut rs = fresh_run();
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::TheScythe, false)
                .expect("scythe spec"),
        );
        rs.master_deck.push(
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("strike spec"),
        );
        let strike_master_base = rs
            .master_deck
            .iter()
            .find(|c| c.card_id == CardId::StrikeIronclad)
            .unwrap()
            .base_damage;

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Grow the Strike combat copy (a NON-scaler) — must NOT propagate.
        let strike_idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::StrikeIronclad)
            .expect("strike in combat");
        state.cards[strike_idx].base_damage = strike_master_base + 50;
        // Also actually play the Scythe so the scaler path has real work.
        let scythe_idx = state
            .cards
            .iter()
            .position(|c| c.card_id == CardId::TheScythe)
            .expect("scythe in combat");
        let enemy = state.enemy_uids[0];
        let uid = state.cards[scythe_idx].uid;
        state.player.play.push(uid);
        play_the_scythe(&mut state, Some(enemy));
        state.player.play.pop();

        exit_combat(&mut rs, &state);

        let strike_master_after = rs
            .master_deck
            .iter()
            .find(|c| c.card_id == CardId::StrikeIronclad)
            .unwrap()
            .base_damage;
        assert_eq!(
            strike_master_after, strike_master_base,
            "Strike is not a scaler → its combat growth must not reach the master deck"
        );
        let scythe_master = rs
            .master_deck
            .iter()
            .find(|c| c.card_id == CardId::TheScythe)
            .unwrap()
            .base_damage;
        assert!(
            scythe_master > 13,
            "the Scythe (real scaler) still propagated its growth"
        );
    }

    /// Pairing index advance in `propagate_scaling_cards_to_master_deck`:
    /// two same-bucket (un-upgraded) Scythes are paired to their own combat
    /// copies positionally via `next_down += 1`. Give the two combat copies
    /// DIFFERENT accumulated values; the per-master pairing must advance the
    /// cursor so each master gets its own copy's value (and `max`-guarded so
    /// neither shrinks). An `+=`→`-=`/`*=` mutant stalls/garbles the cursor and
    /// mis-pairs (both masters read combat copy 0). Bead `sts2-rs-RP114`.
    #[test]
    fn propagate_pairs_two_scythes_positionally() {
        use sts2_core::cards::CardId;

        let mut rs = fresh_run();
        // Two un-upgraded Scythes in the master deck.
        for _ in 0..2 {
            rs.master_deck.push(
                crate::cards::spec_index::card_pod_from_id(CardId::TheScythe, false)
                    .expect("scythe spec"),
            );
        }

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        // Combat-arena order is reverse master order; both copies are
        // un-upgraded so they bucket together. Assign distinct grown values.
        let scythe_idxs: Vec<usize> = state
            .cards
            .iter()
            .enumerate()
            .filter(|(_, c)| c.card_id == CardId::TheScythe)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(scythe_idxs.len(), 2, "two Scythe combat copies");
        // Give them clearly different accumulated values, both above base (13).
        state.cards[scythe_idxs[0]].base_damage = 40;
        state.cards[scythe_idxs[1]].base_damage = 25;

        exit_combat(&mut rs, &state);

        // The two master Scythes must receive the two distinct combat values
        // (as a multiset) — proving the pairing cursor advanced. A stalled
        // cursor would give {40, 40}; the original gives {40, 25}.
        let mut master_vals: Vec<i32> = rs
            .master_deck
            .iter()
            .filter(|c| c.card_id == CardId::TheScythe)
            .map(|c| c.base_damage)
            .collect();
        master_vals.sort_unstable();
        assert_eq!(
            master_vals,
            vec![25, 40],
            "each master Scythe paired to its own combat copy's value (cursor advanced)"
        );
    }

    /// Same positional-pairing proof for the UPGRADED bucket (`next_up += 1`,
    /// the other arm of the if/else). Two upgraded Scythes with distinct grown
    /// combat values must each pair to their own copy; a stalled/garbled
    /// `next_up` cursor (`+=`→`-=`/`*=`) collapses both to combat copy 0.
    #[test]
    fn propagate_pairs_two_upgraded_scythes_positionally() {
        use sts2_core::cards::CardId;

        let mut rs = fresh_run();
        for _ in 0..2 {
            rs.master_deck.push(
                crate::cards::spec_index::card_pod_from_id(CardId::TheScythe, true)
                    .expect("scythe+ spec"),
            );
        }

        let mut state = enter_combat(&rs, select_first(act1_normal_pool()));
        let scythe_idxs: Vec<usize> = state
            .cards
            .iter()
            .enumerate()
            .filter(|(_, c)| c.card_id == CardId::TheScythe && c.upgraded)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(scythe_idxs.len(), 2, "two upgraded Scythe combat copies");
        let upgraded_base = state.cards[scythe_idxs[0]].base_damage;
        state.cards[scythe_idxs[0]].base_damage = upgraded_base + 30;
        state.cards[scythe_idxs[1]].base_damage = upgraded_base + 10;

        exit_combat(&mut rs, &state);

        let mut master_vals: Vec<i32> = rs
            .master_deck
            .iter()
            .filter(|c| c.card_id == CardId::TheScythe)
            .map(|c| c.base_damage)
            .collect();
        master_vals.sort_unstable();
        assert_eq!(
            master_vals,
            vec![upgraded_base + 10, upgraded_base + 30],
            "each upgraded master Scythe paired to its own combat copy (next_up advanced)"
        );
    }

    /// FishingRod (v0.107.1): every 3rd *normal* combat upgrades a random
    /// upgradable deck card. The first two combats must NOT upgrade; the
    /// third must. Bead `sts2-rs-v0107-content-port-wb8lk.6`.
    #[test]
    fn fishing_rod_upgrades_a_card_only_on_the_third_normal_combat() {
        use sts2_core::cards::CardId;
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::FishingRod);
        rs.master_deck =
            vec![
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("Strike POD"),
            ];
        assert!(
            rs.master_deck[0].is_upgradable(),
            "starting Strike is upgradable"
        );

        // Combats 1 and 2: counter ticks but no upgrade fires. FishingRod's
        // C# hook fires via EndCombatInternal (a WON combat) only, so each
        // fixture combat is marked won.
        for combat_n in 1i32..=2 {
            let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
            state.player_won = true;
            exit_combat(&mut rs, &state);
            assert!(
                !rs.master_deck[0].upgraded,
                "no upgrade after normal combat #{combat_n}"
            );
            assert_eq!(
                rs.relic_counters.get(&sts2_core::RelicId::FishingRod),
                Some(&combat_n),
                "CombatsSeen ticks each normal combat"
            );
        }

        // Combat 3: CombatsSeen % 3 == 0 -> upgrade the (only) upgradable card.
        let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        state.player_won = true;
        exit_combat(&mut rs, &state);
        assert!(
            rs.master_deck[0].upgraded,
            "FishingRod upgrades a deck card on the 3rd normal combat"
        );

        // A LOST combat must NOT tick CombatsSeen nor upgrade (C#
        // ProcessPendingLoss never reaches Hook.AfterCombatEnd). Reset the
        // upgrade flag and run a 4th combat as a loss: counter stays at 3.
        rs.master_deck[0] =
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("Strike POD");
        let mut lost = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        lost.player_won = false;
        exit_combat(&mut rs, &lost);
        assert!(
            !rs.master_deck[0].upgraded,
            "a lost combat leaves the deck untouched"
        );
        assert_eq!(
            rs.relic_counters.get(&sts2_core::RelicId::FishingRod),
            Some(&3),
            "CombatsSeen does not tick on a lost combat"
        );
    }

    /// GH #1054 item 6: Mad Science's Improvement(N) upgrades N distinct
    /// random deck cards at a won combat's end, drawn off the run's
    /// `combat_card_selection` stream exactly as `ImprovementPower.cs` does.
    #[test]
    fn improvement_power_upgrades_distinct_deck_cards_on_victory() {
        use sts2_core::cards::CardId;
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let strike = || {
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("Strike POD")
        };
        let mut rs = fresh_run();
        rs.master_deck = vec![strike(), strike(), strike(), strike()];

        let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        let player_uid = state.player.creature_uid.expect("player creature");
        sts2_core::card_effects::apply_power_to_creature(
            &mut state,
            player_uid,
            sts2_core::PowerKind::Improvement,
            2,
        );
        // Expected picks: replay the stream from the combat's own cursor.
        let mut rng = state.run_rng.combat_card_selection.clone();
        let mut pool: Vec<usize> = (0..4).collect();
        let first = pool.remove(rng.next_int(0, 3) as usize);
        let second = pool.remove(rng.next_int(0, 2) as usize);

        let mut lost = state.clone();
        lost.player_won = false;
        let mut rs_lost = rs.clone();
        exit_combat(&mut rs_lost, &lost);
        assert!(
            rs_lost.master_deck.iter().all(|c| !c.upgraded),
            "a loss upgrades nothing"
        );

        state.player_won = true;
        exit_combat(&mut rs, &state);
        let upgraded: Vec<usize> = (0..4).filter(|&i| rs.master_deck[i].upgraded).collect();
        let mut expected = vec![first, second];
        expected.sort_unstable();
        assert_eq!(upgraded, expected);
        assert_eq!(
            rs.rng.combat_card_selection.counter(),
            rng.counter(),
            "the two draws persist into the run stream"
        );
    }

    /// Improvement (a POWER) upgrades before FishingRod (a RELIC): C#
    /// `Hook.AfterCombatEnd` walks `runState.IterateHookListeners`, whose
    /// combat half yields each creature's Powers and THEN its player's Relics
    /// (`CombatState.cs:116-131`, both builds). Each builds its upgradable
    /// list after the other has upgraded, so the order picks different cards
    /// even though the two draw from different streams (Ironclad-2065 act3).
    #[test]
    fn improvement_upgrades_before_fishing_rod() {
        use sts2_core::cards::CardId;
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let strike = || {
            crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                .expect("Strike POD")
        };
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::FishingRod);
        // The next normal combat is FishingRod's 3rd.
        rs.relic_counters.insert(sts2_core::RelicId::FishingRod, 2);
        rs.master_deck = (0..6).map(|_| strike()).collect();

        let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        let player_uid = state.player.creature_uid.expect("player creature");
        sts2_core::card_effects::apply_power_to_creature(
            &mut state,
            player_uid,
            sts2_core::PowerKind::Improvement,
            1,
        );
        state.player_won = true;

        let pick = |imp_first: bool| -> Vec<usize> {
            let mut ccs = state.run_rng.combat_card_selection.clone();
            let mut niche = state.run_rng.niche.clone();
            let mut pool: Vec<usize> = (0..6).collect();
            let mut out = Vec::new();
            for step in 0..2 {
                let last = i32::try_from(pool.len() - 1).unwrap();
                let rng = if (step == 0) == imp_first {
                    &mut ccs
                } else {
                    &mut niche
                };
                out.push(pool.remove(rng.next_int(0, last) as usize));
            }
            out.sort_unstable();
            out
        };
        let expected = pick(true);
        assert_ne!(expected, pick(false), "fixture must tell the orders apart");

        exit_combat(&mut rs, &state);
        let upgraded: Vec<usize> = (0..6).filter(|&i| rs.master_deck[i].upgraded).collect();
        assert_eq!(
            upgraded, expected,
            "Improvement picks first, then FishingRod"
        );
    }

    /// FishingRod's Niche pick must read the POST-combat cursor and PERSIST
    /// its advance into the run stream (regression for the
    /// `…wb8lk.6` blocker: the draw was placed BEFORE the
    /// `rs.rng = combat.run_rng.clone()` flushback, so it read the stale
    /// pre-combat cursor AND was clobbered by the flushback — desyncing the
    /// run-wide niche stream after every firing). A multi-card upgradable deck
    /// makes the picked index non-trivial; the assertions hold regardless of
    /// whether this particular combat advanced niche.
    #[test]
    fn fishing_rod_niche_draw_reads_post_combat_cursor_and_persists() {
        use sts2_core::cards::CardId;
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::FishingRod);
        // Four distinct upgradable cards so the Niche index 0..=3 selects a
        // specific, identifiable card.
        rs.master_deck = [
            CardId::StrikeIronclad,
            CardId::DefendIronclad,
            CardId::Bash,
            CardId::Anger,
        ]
        .into_iter()
        .map(|id| crate::cards::spec_index::card_pod_from_id(id, false).expect("upgradable POD"))
        .collect();
        assert!(
            rs.master_deck.iter().all(sts2_core::Card::is_upgradable),
            "all four seed cards are upgradable"
        );

        // Combats 1 and 2: counter ticks, no upgrade. Each marked won so
        // FishingRod's win-gated hook fires.
        for _ in 1i32..=2 {
            let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
            state.player_won = true;
            exit_combat(&mut rs, &state);
        }

        // Combat 3 triggers. Capture the post-combat niche cursor and the index
        // the FIXED code must pick (probe a clone of the flushed-in stream).
        let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
        state.player_won = true;
        let post_combat_counter = state.run_rng.niche.counter();
        let last = i32::try_from(rs.master_deck.len() - 1).unwrap();
        let expected_idx = state.run_rng.clone().niche.next_int(0, last) as usize;
        exit_combat(&mut rs, &state);

        // (a) the card the POST-combat cursor selects is the one upgraded.
        for (i, card) in rs.master_deck.iter().enumerate() {
            assert_eq!(
                card.upgraded,
                i == expected_idx,
                "only deck card {expected_idx} (post-combat Niche pick) is upgraded; card {i} mismatch"
            );
        }
        // (b) the FishingRod draw advanced the RUN niche stream by exactly one
        // past the flushback value — i.e. the advance persisted (pre-fix it was
        // discarded, leaving the counter at the flushback value).
        assert_eq!(
            rs.rng.niche.counter(),
            post_combat_counter + 1,
            "FishingRod's niche advance persists into the run stream"
        );
    }

    /// FishingRod ignores Elite/Boss combats (`RoomType != Monster`): the
    /// counter never ticks and no card is upgraded across 3 elite fights.
    #[test]
    fn fishing_rod_does_not_count_elite_or_boss_combats() {
        use sts2_core::cards::CardId;
        use sts2_core::runstate::RoomType;

        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let mut rs = fresh_run();
        rs.relics.push(sts2_core::RelicId::FishingRod);
        rs.master_deck =
            vec![
                crate::cards::spec_index::card_pod_from_id(CardId::StrikeIronclad, false)
                    .expect("Strike POD"),
            ];

        for room in [RoomType::Elite, RoomType::Boss, RoomType::Elite] {
            let state = enter_combat_from_roster(&rs, &roster, room);
            exit_combat(&mut rs, &state);
        }
        assert!(
            !rs.master_deck[0].upgraded,
            "Elite/Boss combats never trigger FishingRod"
        );
        assert_eq!(
            rs.relic_counters
                .get(&sts2_core::RelicId::FishingRod)
                .copied()
                .unwrap_or(0),
            0,
            "CombatsSeen does not tick on Elite/Boss rooms"
        );
    }

    /// v0.111.0 `ToyBox.AfterCombatEnd` returns while `IsUsedUp` (decomp
    /// ToyBox.cs:101): with 5 relics the counter stops at `3 * 5 = 15`,
    /// where v0.107.1 keeps counting past its own `3 * 4`.
    #[test]
    fn toy_box_melts_wax_relics_in_inventory_order_every_third_combat_v0111() {
        use sts2_core::runstate::RoomType;
        use sts2_core::RelicId;
        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        for (version, expect) in [
            (sts2_core::GameVersion::V0_107_1, 17),
            (sts2_core::GameVersion::V0_111_0, 15),
        ] {
            let mut rs = fresh_run();
            rs.game_version = version;
            rs.relics.push(RelicId::ToyBox);
            for _ in 0..17 {
                let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
                state.player_won = true;
                exit_combat(&mut rs, &state);
            }
            assert_eq!(
                rs.relic_counters.get(&RelicId::ToyBox),
                Some(&expect),
                "{version}: CombatsSeen after 17 won combats"
            );
        }
    }

    /// `ToyBox.AfterCombatEnd` (`MegaCrit.Sts2.Core.Models.Relics/ToyBox.cs:99-112`)
    /// increments `CombatsSeen` FIRST, then melts on `% Combats == 0` — so the
    /// melts land on combats 3/6/9/12, and each one takes the FIRST still-unmelted
    /// wax relic in INVENTORY order (`Owner.Relics.FirstOrDefault(...)`), skipping
    /// the non-wax relic in the middle. Melting never removes anything from the
    /// inventory.
    #[test]
    fn toy_box_melts_wax_relics_in_inventory_order_every_third_combat() {
        use sts2_core::runstate::RoomType;
        use sts2_core::RelicId;
        let roster = [(MonsterKind::FuzzyWurmCrawler, MonsterSpawnArgs::None, 57)];
        let mut rs = fresh_run();
        rs.relics.push(RelicId::ToyBox);
        // [A wax, B wax, C not-wax, D wax, E wax] in pickup order.
        let wax_a = RelicId::Akabeko;
        let wax_b = RelicId::Vajra;
        let plain_c = RelicId::Anchor;
        let wax_d = RelicId::Lantern;
        let wax_e = RelicId::PenNib;
        for id in [wax_a, wax_b, plain_c, wax_d, wax_e] {
            rs.relics.push(id);
        }
        for id in [wax_a, wax_b, wax_d, wax_e] {
            rs.wax_relics.insert(id);
        }

        let mut order: Vec<RelicId> = Vec::new();
        for combat_n in 1i32..=12 {
            let mut state = enter_combat_from_roster(&rs, &roster, RoomType::Monster);
            // The relic mirror must carry wax/melt state INTO combat.
            for (id, expect_wax) in [(wax_a, true), (plain_c, false)] {
                let kind = id.to_relic_kind().expect("mapped");
                let r = state
                    .relics
                    .iter()
                    .find(|r| r.kind == kind)
                    .expect("mirrored");
                assert_eq!(r.is_wax, expect_wax, "wax mirrored for {id:?}");
                assert_eq!(
                    r.is_melted,
                    rs.melted_relics.contains(&id),
                    "melt mirrored for {id:?}"
                );
            }
            state.player_won = true;
            let before = rs.melted_relics.len();
            exit_combat(&mut rs, &state);
            assert_eq!(
                rs.relic_counters.get(&RelicId::ToyBox),
                Some(&combat_n),
                "CombatsSeen ticks every won combat"
            );
            if rs.melted_relics.len() > before {
                let fresh = *rs
                    .melted_relics
                    .iter()
                    .find(|id| !order.contains(id))
                    .expect("newly melted");
                order.push(fresh);
                assert_eq!(combat_n % 3, 0, "melts only on every 3rd combat");
            }
        }

        assert_eq!(
            order,
            vec![wax_a, wax_b, wax_d, wax_e],
            "inventory order, non-wax skipped"
        );
        assert!(
            !rs.melted_relics.contains(&plain_c),
            "non-wax relic never melts"
        );
        assert_eq!(rs.relics.len(), 6, "melting keeps every relic equipped");
        assert!(
            !rs.owns_active_relic(wax_a) && rs.owns_active_relic(plain_c),
            "melted relics drop out of the run-side hook guard only"
        );
    }
}
