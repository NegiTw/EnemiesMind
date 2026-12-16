//! Stage 1B automated integrity tests for `EnemiesMind v0.1.0`:
//! 1. All 6 coupled `FIXED_CYCLE` monsters (`Toadpole`, `SpinyToad`, `OwlMagistrate`,
//!    `Rocket`, `Rocket v0.113`, `WaterfallGiant`) atomic-block & power/hook invariants.
//! 2. `TerrorEel` strictly fixed (`ThrashMove` never repeats consecutively).
//! 3. Phase-gated / external-hook bosses (`CeremonialBeast`, `LagavulinMatriarch`,
//!    `Queen`, `Queen (Dread)`, `TestSubject`, `KnowledgeDemon`, `FrogKnight`, `Ovicopter`).
//! 4. `FairIntelMemory` (Option 1 — Strictly 0 Cheat) isolation, persistence, and hard reset.
//! 5. `forecast_after_current` honesty under Mode B.
//! 6. `FairCycleBagExternal` sequential multi-monster stepping.

use std::num::NonZeroU32;

use smallvec::SmallVec;
use sts2_content::monsters::{
    act1_overgrowth::create_ceremonial_beast_ai,
    act1_underdocks::{
        create_lagavulin_matriarch_ai, create_terror_eel_ai, create_toadpole_ai,
        create_waterfall_giant_ai, ToadpoleSlot,
    },
    act1_weak::create_nibbit_ai,
    act2_hive::{
        create_knowledge_demon_ai, create_ovicopter_ai, create_rocket_ai, create_rocket_v0113_ai,
        create_spiny_toad_ai,
    },
    act3_glory::{
        create_frog_knight_ai, create_owl_magistrate_ai, create_queen_ai, create_queen_dread_ai,
        create_test_subject_ai,
    },
    shared::create_torch_head_amalgam_ai,
};
use sts2_core::{
    apply,
    cards::{Card, CardId, CardType, TargetType},
    combat_loop::{self, apply_enemy_decision, end_turn_dispatch, start_combat, start_player_turn},
    hooks::{CreatureRef, ValueProps},
    monster_ai::{EnemyAiMode, MonsterAi},
    monsters::Intent,
    potions::CharacterId,
    powers::PowerKind,
    run_manager::RunManager,
    Action, CardEnergyCost, CardUid, CombatPhase, CombatState, Creature, CreatureUid, IntentHistory, MonsterId,
    MonsterKind, PlayerCombatState, Power, PowerUid, Relic, RelicId, RelicKind, RunState,
};

fn ensure_registries() {
    sts2_content::cards::dispatch::install_default_registry();
    sts2_content::relics::dispatch::ensure_installed();
    sts2_content::potions::dispatch::ensure_installed();
}

fn make_enemy(id: u32, species: MonsterKind, hp: i32, ai: MonsterAi) -> Creature {
    Creature {
        id: NonZeroU32::new(id).unwrap(),
        current_hp: hp,
        max_hp: hp,
        block: 0,
        powers: SmallVec::new(),
        species: Some(species),
        monster_id: MonsterId("TEST"),
        intent: None,
        intent_history: IntentHistory::default(),
        ai: Some(ai),
    }
}

/// Build a single-enemy combat fixture with huge player HP/block so the monster can
/// execute many turns cleanly under the requested [`EnemyAiMode`].
fn single_enemy_combat(
    seed: i32,
    species: MonsterKind,
    hp: i32,
    ai: MonsterAi,
    mode: EnemyAiMode,
) -> (CombatState, CreatureUid) {
    ensure_registries();
    let mut state = CombatState::default();
    state.rng = sts2_core::dotnet_rng::Rng::new(seed);
    state.run_rng = sts2_core::run_rng_set::RunRngSet::new(seed);
    state.enemy_ai_mode = mode;
    state.player = PlayerCombatState {
        current_hp: 9999,
        max_hp: 9999,
        block: 0,
        energy: 3,
        max_energy: 3,
        character: Some(CharacterId::Ironclad),
        ..PlayerCombatState::default()
    };
    let _ = state.init_player_creature();

    let enemy_id = NonZeroU32::new(2).unwrap();
    let enemy_uid = CreatureUid(enemy_id);
    state.creatures.push(make_enemy(2, species, hp, ai));
    state.enemy_uids.push(enemy_uid);

    let _ = start_combat(&mut state);
    if !state.has_pending_enemy_decision() {
        let _ = start_player_turn(&mut state);
    }
    (state, enemy_uid)
}

fn enemy_move_id(state: &CombatState, uid: CreatureUid) -> &'static str {
    state
        .creatures
        .iter()
        .find(|c| c.id == uid.0)
        .and_then(|c| c.ai.as_ref())
        .map(|ai| ai.current_state_id())
        .expect("enemy AI present")
}

fn enemy_power_amount(state: &CombatState, uid: CreatureUid, kind: PowerKind) -> i32 {
    let Some(c) = state.creatures.iter().find(|c| c.id == uid.0) else {
        return 0;
    };
    c.powers
        .iter()
        .filter_map(|pu| state.powers.iter().find(|p| p.id == pu.0))
        .find(|p| p.kind == kind)
        .map_or(0, |p| p.amount)
}

fn add_enemy_power(state: &mut CombatState, uid: CreatureUid, kind: PowerKind, amount: i32) {
    let next_id = NonZeroU32::new(state.powers.len() as u32 + 100).unwrap();
    state.powers.push(Power::new(next_id, kind, amount));
    let c = state
        .creatures
        .iter_mut()
        .find(|c| c.id == uid.0)
        .expect("enemy exists");
    c.powers.push(PowerUid(next_id));
}

fn step_turn_giving_player_hp(state: &mut CombatState) {
    state.player.current_hp = 9999;
    if let Some(puid) = state.player.creature_uid {
        if let Some(pc) = state.creatures.iter_mut().find(|c| c.id == puid.0) {
            pc.current_hp = 9999;
        }
    }
    let _ = end_turn_dispatch(state);
    // Resolve any KnowledgeDemon curse choice automatically so the enemy turn finishes cleanly.
    while state.pending_choice.is_some() {
        let mut sel = SmallVec::new();
        sel.push(0u8);
        let _ = apply(state, Action::ResolveChoice { selection: sel });
    }
}

// ---------------------------------------------------------------------------
// 1. All 6 coupled FIXED_CYCLE monsters
// ---------------------------------------------------------------------------

#[test]
fn mode_b_toadpole_atomic_spiken_spike_spit_and_thorns_invariant() {
    let mut saw_both_orderings = [false, false];
    for seed in 1..=25 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::Toadpole,
            500,
            create_toadpole_ai(ToadpoleSlot::First),
            EnemyAiMode::FairCycleBagRandom,
        );
        let mut seq = Vec::new();
        for _ in 0..14 {
            let mv = enemy_move_id(&state, uid);
            seq.push(mv);
            if mv == "SPIKEN_MOVE" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns),
                    0,
                    "seed={seed}: Toadpole Thorns leaked before SPIKEN_MOVE: {seq:?}"
                );
            }
            step_turn_giving_player_hp(&mut state);
            if mv == "SPIKEN_MOVE" {
                assert!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns) > 0,
                    "seed={seed}: SPIKEN_MOVE must apply Thorns"
                );
                assert_eq!(
                    enemy_move_id(&state, uid),
                    "SPIKE_SPIT_MOVE",
                    "seed={seed}: SPIKEN_MOVE must ALWAYS be followed by SPIKE_SPIT_MOVE"
                );
            }
            if mv == "SPIKE_SPIT_MOVE" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns),
                    0,
                    "seed={seed}: SPIKE_SPIT_MOVE must clear Thorns"
                );
            }
        }
        if seq[0] == "SPIKEN_MOVE" {
            saw_both_orderings[0] = true;
        }
        if seq[0] == "WHIRL_MOVE" {
            saw_both_orderings[1] = true;
        }
        for i in 0..seq.len() {
            if seq[i] == "SPIKEN_MOVE" && i + 1 < seq.len() {
                assert_eq!(seq[i + 1], "SPIKE_SPIT_MOVE", "split block: {seq:?}");
            }
            if seq[i] == "SPIKE_SPIT_MOVE" {
                assert!(i > 0 && seq[i - 1] == "SPIKEN_MOVE", "orphan spit: {seq:?}");
            }
        }
    }
    assert!(
        saw_both_orderings[0] && saw_both_orderings[1],
        "Expected Mode B to shuffle Toadpole opener across seeds: {saw_both_orderings:?}"
    );
}

#[test]
fn mode_b_spiny_toad_atomic_spines_explosion_and_thorns_invariant() {
    let mut saw_both = [false, false];
    for seed in 1..=25 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::SpinyToad,
            500,
            create_spiny_toad_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        let mut seq = Vec::new();
        for _ in 0..14 {
            let mv = enemy_move_id(&state, uid);
            seq.push(mv);
            if mv == "SPINES" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns),
                    0,
                    "seed={seed}: SpinyToad Thorns leaked before SPINES"
                );
            }
            step_turn_giving_player_hp(&mut state);
            if mv == "SPINES" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns),
                    5,
                    "seed={seed}: SPINES must grant 5 Thorns"
                );
                assert_eq!(enemy_move_id(&state, uid), "EXPLOSION");
            }
            if mv == "EXPLOSION" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Thorns),
                    0,
                    "seed={seed}: EXPLOSION must consume all 5 Thorns"
                );
            }
        }
        if seq[0] == "SPINES" {
            saw_both[0] = true;
        }
        if seq[0] == "LASH" {
            saw_both[1] = true;
        }
    }
    assert!(saw_both[0] && saw_both[1]);
}

#[test]
fn mode_b_owl_magistrate_atomic_judicial_flight_verdict_and_soar_invariant() {
    for seed in 1..=25 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::OwlMagistrate,
            500,
            create_owl_magistrate_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        let mut seq = Vec::new();
        for _ in 0..16 {
            let mv = enemy_move_id(&state, uid);
            seq.push(mv);
            if mv == "JUDICIAL_FLIGHT" {
                assert_eq!(enemy_power_amount(&state, uid, PowerKind::Soar), 0);
            }
            step_turn_giving_player_hp(&mut state);
            if mv == "JUDICIAL_FLIGHT" {
                assert!(
                    enemy_power_amount(&state, uid, PowerKind::Soar) > 0,
                    "seed={seed}: JUDICIAL_FLIGHT must apply Soar"
                );
                assert_eq!(
                    enemy_move_id(&state, uid),
                    "VERDICT",
                    "seed={seed}: JUDICIAL_FLIGHT must always be followed by VERDICT"
                );
            }
            if mv == "VERDICT" {
                assert_eq!(
                    enemy_power_amount(&state, uid, PowerKind::Soar),
                    0,
                    "seed={seed}: VERDICT must strip Soar"
                );
            }
        }
        for i in 0..seq.len() {
            if seq[i] == "VERDICT" {
                assert!(i > 0 && seq[i - 1] == "JUDICIAL_FLIGHT", "orphan VERDICT: {seq:?}");
            }
        }
    }
}

#[test]
fn mode_b_rocket_and_v0113_atomic_laser_recharge_sleep_invariant() {
    for (label, builder, attack_id) in [
        ("Rocket", create_rocket_ai as fn() -> MonsterAi, "LASER_MOVE"),
        (
            "Rocket v0.113",
            create_rocket_v0113_ai as fn() -> MonsterAi,
            "ROCKET_CLAW_MOVE",
        ),
    ] {
        for seed in 1..=25 {
            let (mut state, uid) = single_enemy_combat(
                seed,
                MonsterKind::Rocket,
                800,
                builder(),
                EnemyAiMode::FairCycleBagRandom,
            );
            let mut seq = Vec::new();
            for _ in 0..16 {
                let mv = enemy_move_id(&state, uid);
                seq.push(mv);
                step_turn_giving_player_hp(&mut state);
                if mv == attack_id {
                    assert_eq!(
                        enemy_move_id(&state, uid),
                        "RECHARGE_MOVE",
                        "{label} seed={seed}: {attack_id} must be followed by RECHARGE_MOVE"
                    );
                    let intent = state
                        .creatures
                        .iter()
                        .find(|c| c.id == uid.0)
                        .and_then(|c| c.intent);
                    assert_eq!(
                        intent,
                        Some(Intent::Sleep),
                        "{label} RECHARGE_MOVE must telegraph Sleep"
                    );
                }
            }
            for i in 0..seq.len() {
                if seq[i] == "RECHARGE_MOVE" {
                    assert!(
                        i > 0 && seq[i - 1] == attack_id,
                        "{label} orphan RECHARGE_MOVE: {seq:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn mode_b_waterfall_giant_opener_bag_and_steam_eruption_death_interrupt() {
    let mut first_bag_moves = std::collections::BTreeSet::new();
    for seed in 1..=20 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::WaterfallGiant,
            1000,
            create_waterfall_giant_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        assert_eq!(enemy_move_id(&state, uid), "PRESSURIZE");
        step_turn_giving_player_hp(&mut state);

        let mut cycle1 = Vec::new();
        for _ in 0..5 {
            cycle1.push(enemy_move_id(&state, uid));
            step_turn_giving_player_hp(&mut state);
        }
        first_bag_moves.insert(cycle1[0]);
        let mut sorted = cycle1.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec!["PRESSURE_GUN", "PRESSURE_UP", "RAM", "SIPHON", "STOMP"],
            "seed={seed}: main cycle must be exact 5-move fair permutation"
        );
        let cycle2_first = enemy_move_id(&state, uid);
        assert_ne!(
            cycle2_first, cycle1[4],
            "seed={seed}: anti-back-to-back violated across bag boundary"
        );
    }
    assert!(
        first_bag_moves.len() >= 3,
        "Expected WaterfallGiant main cycle to shuffle across seeds: {first_bag_moves:?}"
    );

    // Verify SteamEruption death interrupt forces ABOUT_TO_BLOW -> EXPLODE even under Mode B.
    let (mut state, uid) = single_enemy_combat(
        42,
        MonsterKind::WaterfallGiant,
        50,
        create_waterfall_giant_ai(),
        EnemyAiMode::FairCycleBagRandom,
    );
    step_turn_giving_player_hp(&mut state);
    assert!(enemy_power_amount(&state, uid, PowerKind::SteamEruption) > 0);
    let _ = sts2_core::damage::apply_damage_full(
        &mut state,
        CreatureRef::Player,
        uid,
        100,
        ValueProps::MOVE,
        None,
    );
    assert_eq!(
        enemy_move_id(&state, uid),
        "ABOUT_TO_BLOW",
        "SteamEruption lethal hit must force ABOUT_TO_BLOW"
    );
    step_turn_giving_player_hp(&mut state);
    assert_eq!(
        enemy_move_id(&state, uid),
        "EXPLODE",
        "ABOUT_TO_BLOW must always transition to EXPLODE"
    );
}

// ---------------------------------------------------------------------------
// 2. TerrorEel strictly fixed
// ---------------------------------------------------------------------------

#[test]
fn mode_b_terror_eel_remains_strictly_fixed() {
    let ai = create_terror_eel_ai();
    assert!(
        ai.cycle_bags().is_none(),
        "TerrorEel must have NO Fair Cycle-Bag attached"
    );
    for seed in 1..=20 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::TerrorEel,
            800,
            create_terror_eel_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        let mut prev = None;
        for turn in 0..16 {
            let mv = enemy_move_id(&state, uid);
            if turn % 2 == 0 {
                assert_eq!(mv, "CRASH_MOVE", "seed={seed} turn={turn}");
            } else {
                assert_eq!(mv, "ThrashMove", "seed={seed} turn={turn}");
            }
            if let Some(p) = prev {
                assert!(
                    !(p == "ThrashMove" && mv == "ThrashMove"),
                    "ThrashMove must never repeat consecutively"
                );
            }
            prev = Some(mv);
            step_turn_giving_player_hp(&mut state);
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Phase-gated / external-hook bosses
// ---------------------------------------------------------------------------

#[test]
fn mode_b_ceremonial_beast_plow_stun_and_phase2_bag() {
    let mut p2_firsts = std::collections::BTreeSet::new();
    for seed in 1..=20 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::CeremonialBeast,
            300,
            create_ceremonial_beast_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        assert_eq!(enemy_move_id(&state, uid), "STAMP");
        step_turn_giving_player_hp(&mut state);
        assert_eq!(enemy_move_id(&state, uid), "PLOW");
        step_turn_giving_player_hp(&mut state);
        assert_eq!(enemy_move_id(&state, uid), "PLOW");

        let _ = sts2_core::damage::apply_damage_full(
            &mut state,
            CreatureRef::Player,
            uid,
            160,
            ValueProps::MOVE,
            None,
        );
        assert_eq!(enemy_move_id(&state, uid), "STUN");
        step_turn_giving_player_hp(&mut state);

        let mut p2 = Vec::new();
        for _ in 0..3 {
            p2.push(enemy_move_id(&state, uid));
            step_turn_giving_player_hp(&mut state);
        }
        p2_firsts.insert(p2[0]);
        let mut sorted = p2.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec!["BEAST_CRY", "CRUSH", "STOMP"]);
        assert_ne!(enemy_move_id(&state, uid), p2[2]);
    }
    assert!(
        p2_firsts.len() >= 2,
        "CeremonialBeast Phase 2 should shuffle across seeds: {p2_firsts:?}"
    );
}

#[test]
fn mode_b_lagavulin_matriarch_sleep_wake_and_phase2_bag() {
    for seed in 1..=15 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::LagavulinMatriarch,
            400,
            create_lagavulin_matriarch_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        add_enemy_power(&mut state, uid, PowerKind::Asleep, 3);
        assert_eq!(enemy_move_id(&state, uid), "SLEEP");
        step_turn_giving_player_hp(&mut state);
        assert_eq!(enemy_move_id(&state, uid), "SLEEP");

        let _ = sts2_core::damage::apply_damage_full(
            &mut state,
            CreatureRef::Player,
            uid,
            10,
            ValueProps::MOVE,
            None,
        );
        assert_eq!(enemy_move_id(&state, uid), "WAKE_UP_MOVE");
        step_turn_giving_player_hp(&mut state);

        let mut bag1 = Vec::new();
        for _ in 0..4 {
            bag1.push(enemy_move_id(&state, uid));
            step_turn_giving_player_hp(&mut state);
        }
        let mut sorted = bag1.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec!["DISEMBOWEL", "SLASH", "SLASH2", "SOUL_SIPHON"]);
        assert_ne!(enemy_move_id(&state, uid), bag1[3]);
    }
}

#[test]
fn mode_b_queen_and_dread_opener_partner_death_and_phase2_bag() {
    for (is_dread, builder, expected_openers) in [
        (
            false,
            create_queen_ai as fn() -> MonsterAi,
            vec!["PUPPET_STRINGS_MOVE", "YOURE_MINE_MOVE", "BURN_BRIGHT_FOR_ME_MOVE"],
        ),
        (
            true,
            create_queen_dread_ai as fn() -> MonsterAi,
            vec!["DREAD_INITIAL_MOVE", "BURN_BRIGHT_FOR_ME_MOVE"],
        ),
    ] {
        let (mut state, queen_uid) = single_enemy_combat(
            7,
            MonsterKind::Queen,
            500,
            builder(),
            EnemyAiMode::FairCycleBagRandom,
        );
        let amalgam_id = NonZeroU32::new(3).unwrap();
        let amalgam_uid = CreatureUid(amalgam_id);
        state.creatures.push(make_enemy(
            3,
            MonsterKind::TorchHeadAmalgam,
            100,
            create_torch_head_amalgam_ai(),
        ));
        state.enemy_uids.push(amalgam_uid);

        for &exp in &expected_openers {
            assert_eq!(enemy_move_id(&state, queen_uid), exp, "dread={is_dread}");
            step_turn_giving_player_hp(&mut state);
        }
        assert_eq!(enemy_move_id(&state, queen_uid), "BURN_BRIGHT_FOR_ME_MOVE");

        let _ = sts2_core::damage::apply_damage_full(
            &mut state,
            CreatureRef::Player,
            amalgam_uid,
            200,
            ValueProps::MOVE,
            None,
        );
        if let Some(cb) = state
            .creatures
            .iter()
            .find(|c| c.id == queen_uid.0)
            .and_then(|c| c.ai.as_ref())
            .and_then(|ai| ai.after_death)
        {
            cb(&mut state, amalgam_uid, queen_uid);
        }
        assert_eq!(enemy_move_id(&state, queen_uid), "ENRAGE_MOVE");
        step_turn_giving_player_hp(&mut state);

        let p2_first = enemy_move_id(&state, queen_uid);
        assert_ne!(p2_first, "ENRAGE_MOVE");
        let mut bag = vec![p2_first];
        for _ in 0..2 {
            step_turn_giving_player_hp(&mut state);
            bag.push(enemy_move_id(&state, queen_uid));
        }
        bag.sort_unstable();
        assert_eq!(
            bag,
            vec!["ENRAGE_MOVE", "EXECUTION_MOVE", "OFF_WITH_YOUR_HEAD_MOVE"]
        );
    }
}

#[test]
fn mode_b_test_subject_phase1_bag_phase2_native_spam_phase3_bag() {
    let (mut state, uid) = single_enemy_combat(
        11,
        MonsterKind::TestSubject,
        200,
        create_test_subject_ai(),
        EnemyAiMode::FairCycleBagRandom,
    );
    let m0 = enemy_move_id(&state, uid);
    step_turn_giving_player_hp(&mut state);
    let m1 = enemy_move_id(&state, uid);
    let mut p1 = vec![m0, m1];
    p1.sort_unstable();
    assert_eq!(p1, vec!["BITE", "SKULL_BASH"]);

    // Death 1 -> RESPAWN -> Phase 2 native MULTI_CLAW spam.
    {
        let ai = state
            .creatures
            .iter_mut()
            .find(|c| c.id == uid.0)
            .unwrap()
            .ai
            .as_mut()
            .unwrap();
        ai.set_counter(1);
        ai.force_current_state_unlogged("RESPAWN");
    }
    assert_eq!(enemy_move_id(&state, uid), "RESPAWN");
    step_turn_giving_player_hp(&mut state);
    for _ in 0..4 {
        assert_eq!(
            enemy_move_id(&state, uid),
            "MULTI_CLAW",
            "Phase 2 must remain native MULTI_CLAW spam"
        );
        step_turn_giving_player_hp(&mut state);
    }

    // Death 2 -> RESPAWN -> Phase 3 Fair Cycle-Bag!
    {
        let ai = state
            .creatures
            .iter_mut()
            .find(|c| c.id == uid.0)
            .unwrap()
            .ai
            .as_mut()
            .unwrap();
        ai.set_counter(2);
        ai.force_current_state_unlogged("RESPAWN");
    }
    assert_eq!(enemy_move_id(&state, uid), "RESPAWN");
    step_turn_giving_player_hp(&mut state);

    let mut p3 = Vec::new();
    for _ in 0..3 {
        p3.push(enemy_move_id(&state, uid));
        step_turn_giving_player_hp(&mut state);
    }
    let mut sorted = p3.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        vec!["BIG_POUNCE", "BURNING_GROWL", "PHASE3_LACERATE"]
    );
    assert_ne!(enemy_move_id(&state, uid), p3[2]);
}

#[test]
fn mode_b_knowledge_demon_curse_cap_and_cycle_bag() {
    for seed in 1..=10 {
        let (mut state, uid) = single_enemy_combat(
            seed,
            MonsterKind::KnowledgeDemon,
            1000,
            create_knowledge_demon_ai(),
            EnemyAiMode::FairCycleBagRandom,
        );
        let mut seq = Vec::new();
        for _ in 0..16 {
            seq.push(enemy_move_id(&state, uid));
            step_turn_giving_player_hp(&mut state);
        }
        assert_eq!(seq[0], "CURSE_OF_KNOWLEDGE", "seed={seed}: {seq:?}");
        assert_eq!(seq[4], "CURSE_OF_KNOWLEDGE", "seed={seed}: {seq:?}");
        assert_eq!(seq[8], "CURSE_OF_KNOWLEDGE", "seed={seed}: {seq:?}");
        let curse_count = seq.iter().filter(|&&m| m == "CURSE_OF_KNOWLEDGE").count();
        assert_eq!(
            curse_count, 3,
            "seed={seed}: CURSE_OF_KNOWLEDGE must fire exactly 3 times: {seq:?}"
        );
        for slice in [&seq[1..4], &seq[5..8], &seq[9..12], &seq[12..15]] {
            let mut s = slice.to_vec();
            s.sort_unstable();
            assert_eq!(
                s,
                vec!["KNOWLEDGE_OVERWHELMING", "PONDER", "SLAP"],
                "seed={seed}: {seq:?}"
            );
        }
        assert_ne!(seq[11], seq[12], "seed={seed}: {seq:?}");
    }
}

#[test]
fn mode_b_frog_knight_beetle_charge_once_gate_and_ovicopter_summon_slot() {
    let (mut state, uid) = single_enemy_combat(
        3,
        MonsterKind::FrogKnight,
        200,
        create_frog_knight_ai(),
        EnemyAiMode::FairCycleBagRandom,
    );
    state
        .creatures
        .iter_mut()
        .find(|c| c.id == uid.0)
        .unwrap()
        .current_hp = 80;
    let mut seq = Vec::new();
    for _ in 0..10 {
        seq.push(enemy_move_id(&state, uid));
        step_turn_giving_player_hp(&mut state);
    }
    let charges: Vec<usize> = seq
        .iter()
        .enumerate()
        .filter_map(|(i, &m)| (m == "BEETLE_CHARGE").then_some(i))
        .collect();
    assert_eq!(charges.len(), 1, "BEETLE_CHARGE must fire once: {seq:?}");
    assert_eq!(
        seq[charges[0] - 1],
        "FOR_THE_QUEEN",
        "BEETLE_CHARGE must follow FOR_THE_QUEEN: {seq:?}"
    );

    let (mut state, uid) = single_enemy_combat(
        5,
        MonsterKind::Ovicopter,
        400,
        create_ovicopter_ai(),
        EnemyAiMode::FairCycleBagRandom,
    );
    assert_eq!(enemy_move_id(&state, uid), "LAY_EGGS_MOVE");
    step_turn_giving_player_hp(&mut state);
    let mut bag = Vec::new();
    for _ in 0..3 {
        bag.push(enemy_move_id(&state, uid));
        step_turn_giving_player_hp(&mut state);
    }
    assert!(bag.contains(&"SMASH_MOVE"));
    assert!(bag.contains(&"TENDERIZER_MOVE"));
    assert!(
        bag.contains(&"LAY_EGGS_MOVE") || bag.contains(&"NUTRITIONAL_PASTE_MOVE"),
        "Ovicopter SUMMON_BRANCH slot must resolve dynamically: {bag:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. FairIntelMemory (Option 1 — Strictly 0 Cheat)
// ---------------------------------------------------------------------------

#[test]
fn fair_intel_memory_zero_cheat_persistence_and_hard_reset() {
    ensure_registries();
    let mut rs = RunState::new();
    rs.character_id = CharacterId::Ironclad;
    rs.current_hp = 70;
    rs.max_hp = 80;
    rs.relics.push(RelicId::Vajra);
    rs.relics.push(RelicId::BurningBlood);
    rs.relics.push(RelicId::RedSkull);
    assert!(rs.fair_intel.is_empty(), "Fresh RunState starts empty");

    let mut cs = CombatState::default();
    cs.player = PlayerCombatState {
        current_hp: 70,
        max_hp: 80,
        energy: 3,
        max_energy: 3,
        character: Some(CharacterId::Ironclad),
        ..PlayerCombatState::default()
    };
    let _ = cs.init_player_creature();
    for (i, kind) in [RelicKind::Vajra, RelicKind::BurningBlood, RelicKind::RedSkull]
        .into_iter()
        .enumerate()
    {
        cs.relics.push(Relic {
            id: NonZeroU32::new(i as u32 + 1).unwrap(),
            kind,
            counter: 0,
            is_wax: false,
            is_melted: false,
        });
    }

    let bash_uid = CardUid(NonZeroU32::new(1).unwrap());
    let strike_uid = CardUid(NonZeroU32::new(2).unwrap());
    let def1_uid = CardUid(NonZeroU32::new(3).unwrap());
    let def2_uid = CardUid(NonZeroU32::new(4).unwrap());

    cs.cards.push(Card {
        uid: bash_uid,
        card_id: CardId::Bash,
        cost: CardEnergyCost::new(2),
        card_type: CardType::Attack,
        target_type: TargetType::Enemy,
        upgraded: true,
        base_damage: 10,
        base_block: 0,
        ..Card::pod_defaults()
    });
    cs.cards.push(Card {
        uid: strike_uid,
        card_id: CardId::StrikeIronclad,
        cost: CardEnergyCost::new(1),
        card_type: CardType::Attack,
        target_type: TargetType::Enemy,
        upgraded: false,
        base_damage: 6,
        base_block: 0,
        ..Card::pod_defaults()
    });
    cs.cards.push(Card {
        uid: def1_uid,
        card_id: CardId::DefendIronclad,
        cost: CardEnergyCost::new(1),
        card_type: CardType::Skill,
        target_type: TargetType::Self_,
        upgraded: false,
        base_damage: 0,
        base_block: 5,
        ..Card::pod_defaults()
    });
    cs.cards.push(Card {
        uid: def2_uid,
        card_id: CardId::DefendIronclad,
        cost: CardEnergyCost::new(1),
        card_type: CardType::Skill,
        target_type: TargetType::Self_,
        upgraded: false,
        base_damage: 0,
        base_block: 5,
        ..Card::pod_defaults()
    });

    let enemy_uid = CreatureUid(NonZeroU32::new(2).unwrap());
    cs.creatures
        .push(make_enemy(2, MonsterKind::Nibbit, 15, create_nibbit_ai(true, true)));
    cs.enemy_uids.push(enemy_uid);

    let _ = start_combat(&mut cs);
    let _ = start_player_turn(&mut cs);
    cs.player.hand.clear();
    cs.player.draw.clear();
    cs.player.hand.push(bash_uid);
    cs.player.hand.push(strike_uid);
    cs.player.hand.push(def1_uid); // unplayed in hand!
    cs.player.draw.push(def2_uid); // unseen in draw pile!

    // BEFORE playing any cards:
    // - Zero cards seen (unplayed hand + draw pile MUST NOT leak!)
    // - Vajra IS seen (triggered in BeforeCombatStart)
    // - BurningBlood & RedSkull MUST NOT be seen (haven't triggered!)
    let fi = cs.fair_intel().expect("Vajra trigger allocated fair_intel");
    assert_eq!(fi.unique_cards_seen(), 0, "Unplayed hand/draw must not leak");
    assert!(fi.has_seen_relic(RelicId::Vajra), "Vajra triggered at start");
    assert!(
        !fi.has_seen_relic(RelicId::BurningBlood),
        "BurningBlood has not triggered yet"
    );
    assert!(
        !fi.has_seen_relic(RelicId::RedSkull),
        "RedSkull has not triggered at 70/80 HP"
    );

    // Play Bash(+) (index 0, target 0) -> deals 11 dmg (with Vajra +1 Str), leaves enemy at 4 HP.
    let _ = combat_loop::play_card(&mut cs, 0, Some(0));
    {
        let fi = cs.fair_intel().unwrap();
        assert_eq!(fi.card_count(CardId::Bash, true), 1);
        assert_eq!(fi.card_count(CardId::Bash, false), 0);
        assert!(!fi.has_seen_card(CardId::StrikeIronclad));
        assert!(!fi.has_seen_card(CardId::DefendIronclad));
    }

    // Play Strike (now index 0, target 0) -> kills enemy -> triggers BurningBlood!
    let _ = combat_loop::play_card(&mut cs, 0, Some(0));
    assert!(cs.is_over && cs.player_won);
    {
        let fi = cs.fair_intel().unwrap();
        assert_eq!(fi.card_count(CardId::Bash, true), 1);
        assert_eq!(fi.card_count(CardId::StrikeIronclad, false), 1);
        assert!(
            !fi.has_seen_card(CardId::DefendIronclad),
            "Unplayed Defend in hand & draw MUST NEVER appear in FairIntelMemory"
        );
        assert!(
            fi.has_seen_relic(RelicId::BurningBlood),
            "BurningBlood triggered on combat victory"
        );
        assert!(
            !fi.has_seen_relic(RelicId::RedSkull),
            "Untriggered RedSkull must remain absent"
        );
    }

    // Persist through exit_combat -> RunState -> enter Combat 2!
    sts2_content::run_bridge::exit_combat(&mut rs, &cs);
    assert_eq!(rs.fair_intel.card_count(CardId::Bash, true), 1);
    assert_eq!(rs.fair_intel.card_count(CardId::StrikeIronclad, false), 1);
    assert!(rs.fair_intel.has_seen_relic(RelicId::Vajra));
    assert!(rs.fair_intel.has_seen_relic(RelicId::BurningBlood));
    assert!(!rs.fair_intel.has_seen_relic(RelicId::RedSkull));

    let combat2 = sts2_content::run_bridge::enter_combat(
        &rs,
        &sts2_core::encounters::EncounterSpec {
            name: "nibbit_test",
            members: &[sts2_core::encounters::EncounterMember {
                kind: MonsterKind::Nibbit,
                hp: 40,
            }],
        },
    );
    let fi2 = combat2.fair_intel().expect("persisted into combat 2");
    assert_eq!(fi2.card_count(CardId::Bash, true), 1);
    assert_eq!(fi2.card_count(CardId::StrikeIronclad, false), 1);
    assert!(fi2.has_seen_relic(RelicId::BurningBlood));
    assert!(!fi2.has_seen_card(CardId::DefendIronclad));

    // Hard reset on a brand new RunManager!
    let new_rm = RunManager::with_ascension(999, CharacterId::Ironclad, 10);
    assert!(
        new_rm.run_state.fair_intel.is_empty(),
        "New run MUST hard-reset FairIntelMemory to empty"
    );
}

// ---------------------------------------------------------------------------
// 5. Honest `forecast_after_current` under Mode B
// ---------------------------------------------------------------------------

#[test]
fn mode_b_forecast_after_current_is_honest_probability_distribution() {
    let (vanilla_state, v_uid) = single_enemy_combat(
        1,
        MonsterKind::Nibbit,
        200,
        create_nibbit_ai(true, true),
        EnemyAiMode::Vanilla,
    );
    let v_fc = vanilla_state
        .creatures
        .iter()
        .find(|c| c.id == v_uid.0)
        .unwrap()
        .ai
        .as_ref()
        .unwrap()
        .forecast_after_current(3, &vanilla_state);
    assert_eq!(v_fc.len(), 3);
    assert!((v_fc[0].certainty - 1.0).abs() < 1e-6);
    assert!((v_fc[1].certainty - 1.0).abs() < 1e-6);
    assert!((v_fc[2].certainty - 1.0).abs() < 1e-6);

    let (mut mb_state, mb_uid) = single_enemy_combat(
        1,
        MonsterKind::Nibbit,
        200,
        create_nibbit_ai(true, true),
        EnemyAiMode::FairCycleBagRandom,
    );
    let fc1 = mb_state
        .creatures
        .iter()
        .find(|c| c.id == mb_uid.0)
        .unwrap()
        .ai
        .as_ref()
        .unwrap()
        .forecast_after_current(3, &mb_state);
    assert_eq!(fc1.len(), 3);
    assert!(
        (fc1[0].certainty - 0.5).abs() < 1e-6,
        "Expected 0.5 with 2 blocks remaining, got {}",
        fc1[0].certainty
    );
    assert!((fc1[1].certainty - 0.5).abs() < 1e-6);
    assert!((fc1[2].certainty - 0.25).abs() < 1e-6);

    step_turn_giving_player_hp(&mut mb_state);
    let fc2 = mb_state
        .creatures
        .iter()
        .find(|c| c.id == mb_uid.0)
        .unwrap()
        .ai
        .as_ref()
        .unwrap()
        .forecast_after_current(2, &mb_state);
    assert!(
        (fc2[0].certainty - 1.0).abs() < 1e-6,
        "Last move in bag is guaranteed (certainty=1.0), got {}",
        fc2[0].certainty
    );
    assert!(
        (fc2[1].certainty - 0.5).abs() < 1e-6,
        "Refilled 3-move bag has 2 legal options (certainty=0.5), got {}",
        fc2[1].certainty
    );

    let (mut tp_state, tp_uid) = single_enemy_combat(
        1,
        MonsterKind::Toadpole,
        200,
        create_toadpole_ai(ToadpoleSlot::First),
        EnemyAiMode::FairCycleBagExternal,
    );
    let spiken_opt = tp_state
        .pending_enemy_decision()
        .unwrap()
        .candidates
        .iter()
        .position(|c| c.move_id == "SPIKEN_MOVE")
        .unwrap();
    let _ = apply_enemy_decision(&mut tp_state, spiken_opt).unwrap();
    let tp_fc = tp_state
        .creatures
        .iter()
        .find(|c| c.id == tp_uid.0)
        .unwrap()
        .ai
        .as_ref()
        .unwrap()
        .forecast_after_current(2, &tp_state);
    assert_eq!(tp_fc[0].move_id, "SPIKE_SPIT_MOVE");
    assert!((tp_fc[0].certainty - 1.0).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// 6. Sequential Multi-Monster External Decision Hook
// ---------------------------------------------------------------------------

#[test]
fn mode_b_external_sequential_multi_monster_stepping() {
    ensure_registries();
    let mut state = CombatState::default();
    state.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;
    state.player = PlayerCombatState {
        current_hp: 999,
        max_hp: 999,
        energy: 3,
        max_energy: 3,
        character: Some(CharacterId::Ironclad),
        ..PlayerCombatState::default()
    };
    let _ = state.init_player_creature();

    for id_num in [2u32, 3u32] {
        let cid = NonZeroU32::new(id_num).unwrap();
        state.creatures.push(make_enemy(
            id_num,
            MonsterKind::Nibbit,
            100,
            create_nibbit_ai(false, id_num == 2),
        ));
        state.enemy_uids.push(CreatureUid(cid));
    }

    let _ = start_combat(&mut state);
    {
        let p = state.pending_enemy_decision().expect("paused on enemy 0");
        assert_eq!(p.enemy_idx, 0);
        assert_eq!(p.candidates.len(), 3);
    }
    let chosen_0 = state.pending_enemy_decision().unwrap().candidates[1].move_id;
    let _ = apply_enemy_decision(&mut state, 1).unwrap();

    {
        let p = state.pending_enemy_decision().expect("paused on enemy 1");
        assert_eq!(p.enemy_idx, 1);
        assert_eq!(p.candidates.len(), 3);
        assert_eq!(enemy_move_id(&state, state.enemy_uids[0]), chosen_0);
    }
    let chosen_1 = state.pending_enemy_decision().unwrap().candidates[2].move_id;
    let _ = apply_enemy_decision(&mut state, 2).unwrap();

    assert!(!state.has_pending_enemy_decision());
    assert_eq!(state.phase, CombatPhase::PlayerTurnStart);
    assert_eq!(enemy_move_id(&state, state.enemy_uids[1]), chosen_1);
    assert_eq!(state.enemy_decisions_this_combat(), 2);

    let _ = start_player_turn(&mut state);
    let _ = end_turn_dispatch(&mut state);
    assert_eq!(state.pending_enemy_decision().unwrap().enemy_idx, 0);
    assert_eq!(state.pending_enemy_decision().unwrap().candidates.len(), 2);
    let _ = apply_enemy_decision(&mut state, 0).unwrap();
    assert_eq!(state.pending_enemy_decision().unwrap().enemy_idx, 1);
    assert_eq!(state.pending_enemy_decision().unwrap().candidates.len(), 2);
    let _ = apply_enemy_decision(&mut state, 0).unwrap();
    assert!(!state.has_pending_enemy_decision());
    assert_eq!(state.phase, CombatPhase::PlayerPlayPhase);
    assert_eq!(state.enemy_decisions_this_combat(), 4);

    // Turn 3: only 1 block remains in each Nibbit's bag -> ZERO pauses!
    let _ = end_turn_dispatch(&mut state);
    assert!(
        !state.has_pending_enemy_decision(),
        "1-option turns must NOT pause in FairCycleBagExternal"
    );
    assert_eq!(state.phase, CombatPhase::PlayerPlayPhase);
    assert_eq!(state.enemy_decisions_this_combat(), 4);
}

// ---------------------------------------------------------------------------
// 7. Stage 2B Mandatory Zero-Cheat Lookahead Audit & State Immutability Tests
// ---------------------------------------------------------------------------

#[test]
fn lookahead_zero_cheat_sentinel_card_never_leaks() {
    ensure_registries();
    let mut rm = RunManager::with_ascension(2026, CharacterId::Ironclad, 10)
        .with_content_callbacks(sts2_content::run_callbacks::ironclad_content_callbacks());
    rm.set_enemy_ai_mode(EnemyAiMode::FairCycleBagExternal);

    // Populate FairIntelMemory ONLY with basic observed cards (NEVER DemonForm / Bludgeon)
    // and only 1 observed relic (Vajra; NEVER untriggered RedSkull).
    rm.run_state.fair_intel.record_card_play(CardId::StrikeIronclad, false);
    rm.run_state.fair_intel.record_card_play(CardId::StrikeIronclad, false);
    rm.run_state.fair_intel.record_card_play(CardId::StrikeIronclad, false);
    rm.run_state.fair_intel.record_card_play(CardId::DefendIronclad, false);
    rm.run_state.fair_intel.record_card_play(CardId::DefendIronclad, false);
    rm.run_state.fair_intel.record_card_play(CardId::Bash, true);
    rm.run_state.fair_intel.record_relic_trigger(RelicId::Vajra);

    // Add rare sentinel cards ONLY to unseen master_deck / draw_pile (never played!).
    let ver = rm.game_version;
    let demon_form = sts2_core::build_card_for_version(CardId::DemonFormCard, false, ver)
        .expect("DemonForm card spec");
    let bludgeon = sts2_core::build_card_for_version(CardId::Bludgeon, true, ver)
        .expect("Bludgeon+ card spec");
    rm.run_state.master_deck.push(demon_form);
    rm.run_state.master_deck.push(bludgeon);
    rm.run_state.relics.push(RelicId::Vajra);
    rm.run_state.relics.push(RelicId::RedSkull); // untriggered sentinel relic!

    // Enter combat paused at Turn 1 open enemy decision (Nibbit has 3 options).
    let mut cs = sts2_content::run_bridge::enter_combat(
        &rm.run_state,
        &sts2_core::encounters::EncounterSpec {
            name: "nibbit_zero_cheat",
            members: &[sts2_core::encounters::EncounterMember {
                kind: MonsterKind::Nibbit,
                hp: 80,
            }],
        },
    );
    cs.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;
    let _ = start_combat(&mut cs);
    assert!(
        cs.has_pending_enemy_decision(),
        "Nibbit must pause at Turn 1 CombatStart enemy decision"
    );

    // Confirm sentinel cards ARE genuinely present in the real unseen draw pile.
    let real_draw_ids: Vec<CardId> = cs
        .player
        .draw
        .iter()
        .map(|u| cs.cards[u.0.get() as usize - 1].card_id)
        .collect();
    assert!(real_draw_ids.contains(&CardId::DemonFormCard));
    assert!(real_draw_ids.contains(&CardId::Bludgeon));
    let real_draw_len = cs.player.draw.len();

    rm.combat = Some(cs);

    // Spawn K=8 independent belief clones and verify ZERO sentinel leakage in draw piles,
    // drawn hands, master_deck, and untriggered relics!
    let mut sentinel_draw_hits = 0usize;
    let mut sentinel_hand_hits = 0usize;
    let mut sentinel_master_hits = 0usize;
    let mut sentinel_relic_hits = 0usize;

    for det_idx in 0u64..8 {
        let mut belief_rm = rm.clone();
        let det_seed = 0x51A7_0000_0000u64 + det_idx;
        sts2_core::fair_intel::blindfold_fair_intel_run(&mut belief_rm, det_seed);

        {
            let bcs = belief_rm.combat.as_ref().expect("belief combat present");
            assert_eq!(
                bcs.player.draw.len(),
                real_draw_len,
                "belief draw pile must match public unknown draw count"
            );
            for &uid in &bcs.player.draw {
                let cid = bcs.cards[uid.0.get() as usize - 1].card_id;
                if cid == CardId::DemonFormCard || cid == CardId::Bludgeon {
                    sentinel_draw_hits += 1;
                }
                assert!(
                    rm.run_state.fair_intel.has_seen_card(cid),
                    "belief draw card {cid:?} must come strictly from FairIntelMemory"
                );
            }
            for c in &belief_rm.run_state.master_deck {
                if c.card_id == CardId::DemonFormCard || c.card_id == CardId::Bludgeon {
                    sentinel_master_hits += 1;
                }
            }
            if bcs.relics.iter().any(|r| r.kind == RelicKind::RedSkull)
                || belief_rm.run_state.relics.contains(&RelicId::RedSkull)
            {
                sentinel_relic_hits += 1;
            }
        }

        // Commit enemy decision and draw the player's opening hand from the belief draw pile.
        let _ = belief_rm.step_enemy_decision(0).expect("step enemy 0");
        {
            let bcs = belief_rm.combat.as_mut().expect("belief combat");
            if bcs.phase == CombatPhase::PlayerTurnStart {
                let _ = start_player_turn(bcs);
            }
            assert!(
                !bcs.player.hand.is_empty(),
                "player must draw a hand on Turn 1 in belief clone {det_idx}"
            );
            for &uid in &bcs.player.hand {
                let cid = bcs.cards[uid.0.get() as usize - 1].card_id;
                if cid == CardId::DemonFormCard || cid == CardId::Bludgeon {
                    sentinel_hand_hits += 1;
                }
                assert!(
                    rm.run_state.fair_intel.has_seen_card(cid),
                    "drawn belief hand card {cid:?} must come strictly from FairIntelMemory"
                );
            }
        }
    }

    assert_eq!(sentinel_draw_hits, 0, "Zero-cheat violation: sentinel leaked into belief draw pile!");
    assert_eq!(sentinel_hand_hits, 0, "Zero-cheat violation: sentinel leaked into drawn belief hand!");
    assert_eq!(sentinel_master_hits, 0, "Zero-cheat violation: sentinel leaked into belief master_deck!");
    assert_eq!(sentinel_relic_hits, 0, "Zero-cheat violation: untriggered sentinel relic leaked!");
}

#[test]
fn lookahead_branches_never_mutate_real_env_or_rng() {
    ensure_registries();
    let mut rm = RunManager::with_ascension(7777, CharacterId::Ironclad, 10)
        .with_content_callbacks(sts2_content::run_callbacks::ironclad_content_callbacks());
    rm.set_enemy_ai_mode(EnemyAiMode::FairCycleBagExternal);
    for _ in 0..4 {
        rm.run_state.fair_intel.record_card_play(CardId::StrikeIronclad, false);
        rm.run_state.fair_intel.record_card_play(CardId::DefendIronclad, false);
    }
    rm.run_state.fair_intel.record_card_play(CardId::Bash, false);

    let mut cs = sts2_content::run_bridge::enter_combat(
        &rm.run_state,
        &sts2_core::encounters::EncounterSpec {
            name: "nibbit_immut",
            members: &[sts2_core::encounters::EncounterMember {
                kind: MonsterKind::Nibbit,
                hp: 60,
            }],
        },
    );
    cs.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;
    let _ = start_combat(&mut cs);
    let n_options = cs
        .pending_enemy_decision()
        .expect("paused at Turn 1")
        .candidates
        .len();
    assert!(n_options >= 2);
    rm.combat = Some(cs);

    // Snapshot every observable and hidden field of the real RunManager before lookahead.
    let snap_cs = rm.combat.as_ref().unwrap().clone();
    let snap_rng_fp = snap_cs.run_rng.combat_counter_fingerprint();
    let snap_legacy_rng = snap_cs.rng.clone();
    let snap_run_rng_fp = rm.run_state.rng.combat_counter_fingerprint();
    let snap_master_deck = rm.run_state.master_deck.clone();
    let snap_relics = rm.run_state.relics.clone();
    let snap_fair_intel = rm.run_state.fair_intel.clone();
    let snap_draw_cards: Vec<(CardId, bool)> = snap_cs
        .player
        .draw
        .iter()
        .map(|u| {
            let c = &snap_cs.cards[u.0.get() as usize - 1];
            (c.card_id, c.upgraded)
        })
        .collect();

    // Spawn and step M * K (K=4) lookahead branches through full player + enemy turns.
    for det_idx in 0u64..4 {
        let mut belief_root = rm.clone();
        sts2_core::fair_intel::blindfold_fair_intel_run(&mut belief_root, 10_000 + det_idx);
        for cand_idx in 0..n_options {
            let mut branch = belief_root.clone();
            let _ = branch.step_enemy_decision(cand_idx).expect("commit cand");
            let bcs = branch.combat.as_mut().expect("combat active");
            if bcs.phase == CombatPhase::PlayerTurnStart {
                let _ = start_player_turn(bcs);
            }
            let _ = end_turn_dispatch(bcs);
        }
    }

    // Assert real RunManager / CombatState and RNG streams are 100% untouched.
    let after_cs = rm.combat.as_ref().unwrap();
    assert_eq!(after_cs, &snap_cs, "Real CombatState mutated during lookahead!");
    assert_eq!(after_cs.run_rng.combat_counter_fingerprint(), snap_rng_fp);
    assert_eq!(after_cs.rng, snap_legacy_rng);
    assert_eq!(rm.run_state.rng.combat_counter_fingerprint(), snap_run_rng_fp);
    assert_eq!(rm.run_state.master_deck, snap_master_deck);
    assert_eq!(rm.run_state.relics, snap_relics);
    assert_eq!(rm.run_state.fair_intel, snap_fair_intel);
    assert!(after_cs.has_pending_enemy_decision());
    assert_eq!(
        after_cs.pending_enemy_decision().unwrap().candidates.len(),
        n_options
    );
    let after_draw_cards: Vec<(CardId, bool)> = after_cs
        .player
        .draw
        .iter()
        .map(|u| {
            let c = &after_cs.cards[u.0.get() as usize - 1];
            (c.card_id, c.upgraded)
        })
        .collect();
    assert_eq!(after_draw_cards, snap_draw_cards);
}
