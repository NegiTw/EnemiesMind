// Auto-generated from runs/enemiesmind_v0_1_0/stage1a/cycle_bag_audit.json (64+1=65 verified baggable specs).
using System;
using System.Collections.Generic;
using System.Linq;
using MegaCrit.Sts2.Core.MonsterMoves.MonsterMoveStateMachine;

namespace EnemiesMind;

public sealed record CycleBagPhaseSpec(
    string[][] Blocks,
    bool BagOnInitial,
    string? GateOnBagEmpty = null,
    string? GateAfterStateTrigger = null,
    string? GateAfterStateTarget = null);

public sealed record CycleBagMonsterSpec(
    string MonsterKey,
    string BuilderName,
    string ModeBAction,
    string[] OpenerLocked,
    string[] LockedHookStates,
    CycleBagPhaseSpec[] Phases);

public static class CycleBagData
{
    /// <summary>Monsters explicitly kept strictly vanilla/fixed (e.g. TerrorEel).</summary>
    public static readonly HashSet<string> KeepFixedMonsters = new(StringComparer.OrdinalIgnoreCase)
    {
        "TERROR_EEL",
    };

    /// <summary>All verified Stage 1A Fair Cycle-Bag monster specs keyed by UPPER_SNAKE ModelId.Entry.</summary>
    public static readonly Dictionary<string, CycleBagMonsterSpec[]> SpecsByMonster = BuildSpecs();

    public static string NormalizeMoveId(string? id)
    {
        if (string.IsNullOrEmpty(id)) return "";
        string u = id.Trim().ToUpperInvariant();
        if (u.EndsWith("_MOVE", StringComparison.Ordinal))
            u = u[..^5];
        return u.Replace("_MOVE_", "_", StringComparison.Ordinal);
    }

    public static bool MoveIdsMatch(string? a, string? b)
    {
        if (string.IsNullOrEmpty(a) || string.IsNullOrEmpty(b)) return false;
        if (string.Equals(a, b, StringComparison.OrdinalIgnoreCase)) return true;
        return string.Equals(NormalizeMoveId(a), NormalizeMoveId(b), StringComparison.Ordinal);
    }

    public static MonsterState? ResolveState(MonsterMoveStateMachine sm, string specStateId)
    {
        if (sm.States.TryGetValue(specStateId, out MonsterState? exact))
            return exact;
        string norm = NormalizeMoveId(specStateId);
        foreach (var kv in sm.States)
        {
            if (string.Equals(NormalizeMoveId(kv.Key), norm, StringComparison.Ordinal))
                return kv.Value;
        }
        return null;
    }

    /// <summary>Resolve the active spec variant matching this live MoveStateMachine (handles v0.111 vs v0.113).</summary>
    public static CycleBagMonsterSpec? FindMatchingSpec(string monsterEntry, MonsterMoveStateMachine sm)
    {
        string key = monsterEntry.Trim().ToUpperInvariant();
        if (KeepFixedMonsters.Contains(key)) return null;
        if (!SpecsByMonster.TryGetValue(key, out CycleBagMonsterSpec[]? variants))
            return null;
        foreach (CycleBagMonsterSpec spec in variants)
        {
            if (spec.Phases.Length == 0) continue;
            var firstPhase = spec.Phases[0];
            int matched = 0;
            foreach (string[] blk in firstPhase.Blocks)
            {
                if (blk.Length > 0 && ResolveState(sm, blk[0]) != null)
                    matched++;
            }
            if (matched == firstPhase.Blocks.Length)
                return spec;
        }
        return null;
    }

    private static Dictionary<string, CycleBagMonsterSpec[]> BuildSpecs()
    {
        var list = new List<CycleBagMonsterSpec>
        {
            new CycleBagMonsterSpec("SHRINKER_BEETLE", "create_shrinker_beetle_ai", "BAG_ALL_CYCLE_MOVES", new[] { "SHRINK" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "CHOMP" }, new[] { "STOMP" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("FUZZY_WURM_CRAWLER", "create_fuzzy_wurm_crawler_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "FIRST_ACID_GOOP" }, new[] { "INHALE" }, new[] { "ACID_GOOP" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("NIBBIT", "create_nibbit_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BUTT" }, new[] { "SLICE" }, new[] { "HISS" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("LEAF_SLIME_M", "create_leaf_slime_m_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "STICKY_SHOT" }, new[] { "CLUMP_SHOT" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("CUBEX_CONSTRUCT", "create_cubex_construct_ai", "BAG_ALL_CYCLE_MOVES", new[] { "CHARGE_UP" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "REPEATER" }, new[] { "REPEATER_2" }, new[] { "EXPEL_BLAST" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("VINE_SHAMBLER", "create_vine_shambler_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SWIPE" }, new[] { "GRASPING_VINES" }, new[] { "CHOMP" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("AXE_RUBY_RAIDER", "create_axe_ruby_raider_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SWING_1" }, new[] { "SWING_2" }, new[] { "BIG_SWING" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("BRUTE_RUBY_RAIDER", "create_brute_ruby_raider_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BEAT" }, new[] { "ROAR" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("CROSSBOW_RUBY_RAIDER", "create_crossbow_ruby_raider_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "RELOAD" }, new[] { "FIRE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("BYRDONIS", "create_byrdonis_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SWOOP" }, new[] { "PECK" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("PHROG_PARASITE", "create_phrog_parasite_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "INFECT" }, new[] { "LASH" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("VANTOM", "create_vantom_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "INK_BLOT" }, new[] { "INKY_LANCE" }, new[] { "DISMEMBER" }, new[] { "PREPARE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("CEREMONIAL_BEAST", "create_ceremonial_beast_ai", "BAG_PHASE2_ONLY", new[] { "STAMP", "PLOW" }, new[] { "STUN" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "BEAST_CRY" }, new[] { "STOMP" }, new[] { "CRUSH" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("KIN_PRIEST", "create_kin_priest_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "ORB_OF_FRAILTY_MOVE" }, new[] { "ORB_OF_WEAKNESS_MOVE" }, new[] { "BEAM_MOVE" }, new[] { "RITUAL_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("KIN_FOLLOWER", "create_kin_follower_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "POWER_DANCE" }, new[] { "QUICK_SLASH" }, new[] { "BOOMERANG" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("CORPSE_SLUG", "create_corpse_slug_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), new[] { "STUNNED" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "GLOMP" }, new[] { "GOOP" }, new[] { "WHIP_SLAP" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("SEAPUNK", "create_seapunk_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SEA_KICK" }, new[] { "SPINNING_KICK" }, new[] { "BUBBLE_BURP" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("TOADPOLE", "create_toadpole_ai", "BAG_WITH_ATOMIC_BLOCK", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SPIKEN_MOVE", "SPIKE_SPIT_MOVE" }, new[] { "WHIRL_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("GREMLIN_MERC", "create_gremlin_merc_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "GIMME" }, new[] { "DOUBLE_SMASH" }, new[] { "HEHE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("HAUNTED_SHIP", "create_haunted_ship_ai", "BAG_ALL_CYCLE_MOVES", new[] { "HAUNT_MOVE" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SWIPE_MOVE" }, new[] { "STOMP_MOVE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("LIVING_FOG", "create_living_fog_ai", "BAG_ALL_CYCLE_MOVES", new[] { "ADVANCED_GAS" }, new[] { "BLOAT" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "BLOAT" }, new[] { "SUPER_GAS_BLAST" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("PUNCH_CONSTRUCT", "create_punch_construct_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "FAST_PUNCH" }, new[] { "STRONG_PUNCH" }, new[] { "READY" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("SEWER_CLAM", "create_sewer_clam_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "JET" }, new[] { "PRESSURIZE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("PHANTASMAL_GARDENER", "create_phantasmal_gardener_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "FLAIL" }, new[] { "ENLARGE" }, new[] { "BITE" }, new[] { "LASH" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("SKULKING_COLONY", "create_skulking_colony_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "ZOOM_MOVE" }, new[] { "ZOOM_MOVE_2" }, new[] { "INERTIA_MOVE" }, new[] { "PIERCING_STABS_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("WATERFALL_GIANT", "create_waterfall_giant_ai", "BAG_MAIN_CYCLE_LOCK_HOOK", new[] { "PRESSURIZE" }, new[] { "ABOUT_TO_BLOW", "EXPLODE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "STOMP" }, new[] { "RAM" }, new[] { "SIPHON" }, new[] { "PRESSURE_GUN" }, new[] { "PRESSURE_UP" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("SOUL_FYSH", "create_soul_fysh_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BECKON" }, new[] { "DE_GAS" }, new[] { "GAZE" }, new[] { "FADE" }, new[] { "SCREAM" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("LAGAVULIN_MATRIARCH", "create_lagavulin_matriarch_ai", "BAG_PHASE2_ONLY", new[] { "SLEEP" }, new[] { "SLEEP", "WAKE_UP_MOVE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "SLASH" }, new[] { "DISEMBOWEL" }, new[] { "SLASH2" }, new[] { "SOUL_SIPHON" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("BOWLBUG_SILK", "create_bowlbug_silk_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "TOXIC_SPIT" }, new[] { "THRASH" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("CHOMPER", "create_chomper_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SCREECH" }, new[] { "CLAMP" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("WRIGGLER", "create_wriggler_ai", "BAG_ALL_CYCLE_MOVES", new[] { "SPAWNED_MOVE" }, new[] { "SPAWNED_MOVE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "NASTY_BITE" }, new[] { "WRIGGLE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("LOUSE_PROGENITOR", "create_louse_progenitor_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "WEB_CANNON_MOVE" }, new[] { "CURL_AND_GROW_MOVE" }, new[] { "POUNCE_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("MYTE", "create_myte_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "TOXIC_MOVE" }, new[] { "BITE_MOVE" }, new[] { "SUCK_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("OVICOPTER", "create_ovicopter_ai", "BAG_WITH_CONDITIONAL_SLOT", new[] { "LAY_EGGS_MOVE" }, new[] { "LAY_EGGS_MOVE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "SMASH_MOVE" }, new[] { "TENDERIZER_MOVE" }, new[] { "SUMMON_BRANCH" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("SPINY_TOAD", "create_spiny_toad_ai", "BAG_WITH_ATOMIC_BLOCK", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SPINES", "EXPLOSION" }, new[] { "LASH" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("ENTOMANCER", "create_entomancer_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BEES" }, new[] { "SPEAR" }, new[] { "PHEROMONE_SPIT" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("INFESTED_PRISM", "create_infested_prism_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "JAB" }, new[] { "RADIATE" }, new[] { "WHIRLWIND" }, new[] { "PULSATE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("INFESTED_PRISM", "create_infested_prism_v0113_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "JAB" }, new[] { "JAB_2" }, new[] { "WHIRLWIND" }, new[] { "PULSATE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("THE_INSATIABLE", "create_the_insatiable_ai", "BAG_ALL_CYCLE_MOVES", new[] { "LIQUIFY_GROUND" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "THRASH_1" }, new[] { "LUNGING_BITE" }, new[] { "SALIVATE" }, new[] { "THRASH_2" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("KNOWLEDGE_DEMON", "create_knowledge_demon_ai", "BAG_WITH_CONDITIONAL_SLOT", new[] { "CURSE_OF_KNOWLEDGE" }, new[] { "CURSE_CHECK" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "SLAP" }, new[] { "KNOWLEDGE_OVERWHELMING" }, new[] { "PONDER" } }, false, "CURSE_CHECK", null, null) }),
            new CycleBagMonsterSpec("CRUSHER", "create_crusher_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "THRASH" }, new[] { "ENLARGING_STRIKE" }, new[] { "BUG_STING" }, new[] { "ADAPT" }, new[] { "GUARDED_STRIKE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("ROCKET", "create_rocket_ai", "BAG_WITH_ATOMIC_BLOCK", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "TARGETING_RETICLE_MOVE" }, new[] { "PRECISION_BEAM_MOVE" }, new[] { "CHARGE_UP_MOVE" }, new[] { "LASER_MOVE", "RECHARGE_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("ROCKET", "create_rocket_v0113_ai", "BAG_WITH_ATOMIC_BLOCK", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "CALCULATING_MOVE" }, new[] { "PRECISE_SMASH_MOVE" }, new[] { "CHARGE_UP_MOVE" }, new[] { "ROCKET_CLAW_MOVE", "RECHARGE_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("TURRET_OPERATOR", "create_turret_operator_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "UNLOAD_MOVE_1" }, new[] { "UNLOAD_MOVE_2" }, new[] { "RELOAD_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("AXEBOT", "create_axebot_ai", "BAG_ALL_CYCLE_MOVES", new[] { "BOOT_UP" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "HAMMER_UPPERCUT" }, new[] { "ONE_TWO" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("FROG_KNIGHT", "create_frog_knight_ai", "BAG_BASE_CYCLE_PRESERVE_GATE", Array.Empty<string>(), new[] { "CHARGE_CHECK", "BEETLE_CHARGE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "TONGUE_LASH" }, new[] { "STRIKE_DOWN_EVIL" }, new[] { "FOR_THE_QUEEN" } }, true, null, "FOR_THE_QUEEN", "CHARGE_CHECK") }),
            new CycleBagMonsterSpec("GLOBE_HEAD", "create_globe_head_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SHOCKING_SLAP" }, new[] { "THUNDER_STRIKE" }, new[] { "GALVANIC_BURST" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("OWL_MAGISTRATE", "create_owl_magistrate_ai", "BAG_WITH_ATOMIC_BLOCK", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "MAGISTRATE_SCRUTINY" }, new[] { "PECK_ASSAULT" }, new[] { "JUDICIAL_FLIGHT", "VERDICT" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("SLIMED_BERSERKER", "create_slimed_berserker_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "VOMIT_ICHOR_MOVE" }, new[] { "FURIOUS_PUMMELING_MOVE" }, new[] { "LEECHING_HUG_MOVE" }, new[] { "SMOTHER_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("THE_LOST", "create_the_lost_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "DEBILITATING_SMOG" }, new[] { "EYE_LASERS" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("THE_FORGOTTEN", "create_the_forgotten_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "MIASMA" }, new[] { "DREAD" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("MAGI_KNIGHT", "create_magi_knight_ai", "BAG_ALL_CYCLE_MOVES", new[] { "FIRST_POWER_SHIELD", "DAMPEN" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "RAM" }, new[] { "PREP" }, new[] { "BOMB" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("MECHA_KNIGHT", "create_mecha_knight_ai", "BAG_ALL_CYCLE_MOVES", new[] { "CHARGE" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "FLAMETHROWER" }, new[] { "WINDUP" }, new[] { "HEAVY_CLEAVE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("MECHA_KNIGHT", "create_mecha_knight_v0111_ai", "BAG_ALL_CYCLE_MOVES", new[] { "CHARGE" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "FLAMETHROWER" }, new[] { "WINDUP" }, new[] { "HEAVY_CLEAVE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("AEONGLASS", "create_aeonglass_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "EBB_MOVE" }, new[] { "EYE_LASERS_MOVE" }, new[] { "INCREASING_INTENSITY_MOVE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("QUEEN", "create_queen_ai", "BAG_PHASE2_ONLY", new[] { "PUPPET_STRINGS_MOVE", "YOURE_MINE_MOVE", "BURN_BRIGHT_FOR_ME_MOVE" }, new[] { "ENRAGE_MOVE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "OFF_WITH_YOUR_HEAD_MOVE" }, new[] { "EXECUTION_MOVE" }, new[] { "ENRAGE_MOVE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("QUEEN", "create_queen_dread_ai", "BAG_PHASE2_ONLY", new[] { "DREAD_INITIAL_MOVE", "BURN_BRIGHT_FOR_ME_MOVE" }, new[] { "ENRAGE_MOVE" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "OFF_WITH_YOUR_HEAD_MOVE" }, new[] { "EXECUTION_MOVE" }, new[] { "ENRAGE_MOVE" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("TEST_SUBJECT", "create_test_subject_ai", "BAG_PHASE1_AND_PHASE3", Array.Empty<string>(), new[] { "RESPAWN", "REVIVE_BRANCH" }, new[] { new CycleBagPhaseSpec(new[] { new[] { "BITE" }, new[] { "SKULL_BASH" } }, true), new CycleBagPhaseSpec(new[] { new[] { "PHASE3_LACERATE" }, new[] { "BIG_POUNCE" }, new[] { "BURNING_GROWL" } }, false) }),
            new CycleBagMonsterSpec("DENSE_VEGETATION_WRIGGLER", "create_dense_vegetation_wriggler_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "WRIGGLE" }, new[] { "NASTY_BITE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("TORCH_HEAD_AMALGAM", "create_torch_head_amalgam_ai", "BAG_ALL_CYCLE_MOVES", new[] { "TACKLE_1", "TACKLE_2" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BEAM" }, new[] { "TACKLE_3" }, new[] { "TACKLE_4" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("TORCH_HEAD_AMALGAM", "create_torch_head_amalgam_v0111_ai", "BAG_ALL_CYCLE_MOVES", new[] { "STRONG_TACKLE", "TACKLE_2" }, Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BEAM" }, new[] { "TACKLE_3" }, new[] { "TACKLE_4" } }, false, null, null, null) }),
            new CycleBagMonsterSpec("THE_ADVERSARY_MK_ONE", "create_the_adversary_mk_one_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "SMASH" }, new[] { "BEAM" }, new[] { "BARRAGE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("THE_ADVERSARY_MK_TWO", "create_the_adversary_mk_two_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "BASH" }, new[] { "FLAME_BEAM" }, new[] { "BARRAGE" } }, true, null, null, null) }),
            new CycleBagMonsterSpec("THE_ADVERSARY_MK_THREE", "create_the_adversary_mk_three_ai", "BAG_ALL_CYCLE_MOVES", Array.Empty<string>(), Array.Empty<string>(), new[] { new CycleBagPhaseSpec(new[] { new[] { "CRASH" }, new[] { "FLAME_BEAM" }, new[] { "BARRAGE" } }, true, null, null, null) }),
        };
        return list.GroupBy(x => x.MonsterKey, StringComparer.OrdinalIgnoreCase)
                   .ToDictionary(g => g.Key, g => g.ToArray(), StringComparer.OrdinalIgnoreCase);
    }
}
