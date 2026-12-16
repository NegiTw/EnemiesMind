using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Combat.History;
using MegaCrit.Sts2.Core.Combat.History.Entries;
using MegaCrit.Sts2.Core.Entities.Cards;
using MegaCrit.Sts2.Core.Entities.Creatures;
using MegaCrit.Sts2.Core.Entities.Orbs;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Entities.Potions;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.MonsterMoves.Intents;
using MegaCrit.Sts2.Core.MonsterMoves.MonsterMoveStateMachine;
using MegaCrit.Sts2.Core.Runs;

namespace EnemiesMind;

/// <summary>
/// Strictly 0-Cheat combat snapshot extractor for both:
///   1. Compact public combat state (`combat_public`) for Raw Neural (`~2 KB` JSON).
///   2. Bridge-format `bridge_combat_board` matching `sts2_rs_em.combat_wire_from_bridge`
///      for Stage 2C 1-ply Lookahead on Boss/Elite fights (unseen `draw_pile` uses dummy
///      placeholder entries matching ONLY the public pile count, `hand` is empty).
/// NEVER inspects card identities in `DrawPile` or unplayed `Hand`.
/// </summary>
public static class CombatSnapshotExtractor
{
    private static readonly FieldInfo? PainfulStabsExtraClawsField =
        typeof(MonsterModel).Assembly
            .GetType("MegaCrit.Sts2.Core.Models.Monsters.TestSubject")
            ?.GetField("_extraMultiClawCount", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly FieldInfo? KnowledgeDemonCurseField =
        typeof(MonsterModel).Assembly
            .GetType("MegaCrit.Sts2.Core.Models.Monsters.KnowledgeDemon")
            ?.GetField("_curseOfKnowledgeCounter", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly FieldInfo? FabricatorLastSpawnedField =
        typeof(MonsterModel).Assembly
            .GetType("MegaCrit.Sts2.Core.Models.Monsters.Fabricator")
            ?.GetField("_lastSpawned", BindingFlags.NonPublic | BindingFlags.Instance);

    public static string GetRoomTypeName(RunState? runState)
    {
        try
        {
            string? rt = runState?.CurrentRoom?.RoomType.ToString();
            if (!string.IsNullOrWhiteSpace(rt))
            {
                return rt;
            }
        }
        catch
        {
            // Ignore.
        }
        return "Monster";
    }

    public static bool IsBossOrEliteRoom(string roomType)
    {
        return string.Equals(roomType, "Boss", StringComparison.OrdinalIgnoreCase)
            || string.Equals(roomType, "Elite", StringComparison.OrdinalIgnoreCase);
    }

    public static bool IsLookaheadEligibleRoom(string roomType, bool isCurrentCombatAmbushed)
    {
        return IsLookaheadEligibleRoom(roomType, isCurrentCombatAmbushed, difficultyTier: 0);
    }

    public static bool IsLookaheadEligibleRoom(string roomType, bool isCurrentCombatAmbushed, int difficultyTier)
    {
        if (IsBossOrEliteRoom(roomType))
        {
            return true;
        }
        if (isCurrentCombatAmbushed
            && string.Equals(roomType, "Monster", StringComparison.OrdinalIgnoreCase))
        {
            return true;
        }
        return difficultyTier >= 2;
    }

    /// <summary>
    /// Convert a live `AbstractIntent` into the exact compact dict consumed by
    /// `runs/enemiesmind_v0_1_0/stage1c/obs_encoder.py`.
    /// </summary>
    public static Dictionary<string, object?> SerializeCompactIntent(
        AbstractIntent intent,
        Creature owner,
        IEnumerable<Creature> targets)
    {
        if (intent is DeathBlowIntent db)
        {
            int dmg = SafeIntentDamage(db, owner, targets);
            return new Dictionary<string, object?>
            {
                ["kind"] = "death_blow",
                ["damage"] = dmg,
                ["hits"] = 1,
            };
        }
        if (intent is MultiAttackIntent multi)
        {
            int dmg = SafeIntentDamage(multi, owner, targets);
            int hits = Math.Max(1, multi.Repeats);
            return new Dictionary<string, object?>
            {
                ["kind"] = "multi_attack",
                ["damage"] = dmg,
                ["hits"] = hits,
            };
        }
        if (intent is AttackIntent atk)
        {
            int dmg = SafeIntentDamage(atk, owner, targets);
            int hits = atk.Repeats > 1 ? atk.Repeats : 1;
            return new Dictionary<string, object?>
            {
                ["kind"] = hits > 1 ? "multi_attack" : "attack",
                ["damage"] = dmg,
                ["hits"] = hits,
            };
        }
        if (intent is DefendIntent)
        {
            return new Dictionary<string, object?>
            {
                ["kind"] = "defend",
                ["block"] = 10,
            };
        }
        if (intent is BuffIntent)
        {
            return new Dictionary<string, object?>
            {
                ["kind"] = "buff",
                ["amount"] = 1,
            };
        }
        if (intent is StatusIntent || intent is CardDebuffIntent)
        {
            return new Dictionary<string, object?>
            {
                ["kind"] = "status_card",
            };
        }
        if (intent is DebuffIntent)
        {
            bool isStrong = intent.IntentType.ToString().Contains("Strong", StringComparison.OrdinalIgnoreCase);
            return new Dictionary<string, object?>
            {
                ["kind"] = isStrong ? "debuff_strong" : "debuff",
                ["amount"] = 1,
            };
        }
        if (intent is SummonIntent)
        {
            return new Dictionary<string, object?> { ["kind"] = "summon" };
        }
        if (intent is HealIntent)
        {
            return new Dictionary<string, object?> { ["kind"] = "heal" };
        }
        if (intent is SleepIntent)
        {
            return new Dictionary<string, object?> { ["kind"] = "sleep" };
        }
        if (intent is StunIntent)
        {
            return new Dictionary<string, object?> { ["kind"] = "stun" };
        }
        if (intent is EscapeIntent)
        {
            return new Dictionary<string, object?> { ["kind"] = "escape" };
        }
        return new Dictionary<string, object?> { ["kind"] = "unknown" };
    }

    public static List<Dictionary<string, object?>> SerializeMoveCompactIntents(
        MoveState move,
        Creature owner,
        IEnumerable<Creature> targets)
    {
        var list = new List<Dictionary<string, object?>>();
        if (move.Intents == null)
        {
            return list;
        }
        foreach (AbstractIntent intent in move.Intents)
        {
            list.Add(SerializeCompactIntent(intent, owner, targets));
        }
        return list;
    }

    public static Dictionary<string, object?> BuildDecidePayload(
        CombatState combatState,
        Creature decidingOwner,
        int decidingEnemyIdx,
        List<Dictionary<string, object?>> candidates,
        bool isInitialRoll,
        IEnumerable<Creature> targets,
        bool isAmbushedCombat,
        out bool willRequestLookahead)
    {
        RunState? runState = RunManager.Instance?.DebugOnlyGetState();
        Player? player = FairIntelTracker.ResolveLocalPlayer(combatState);
        string roomType = GetRoomTypeName(runState);
        int round = Math.Max(1, combatState.RoundNumber);
        int effectiveTurn = isInitialRoll ? 1 : round + 1;
        int act = (runState?.CurrentActIndex ?? 0) + 1;
        int floor = Math.Max(1, runState?.TotalFloor ?? 1);
        int ascension = runState?.AscensionLevel ?? 0;
        string charEntry = player?.Character?.Id.Entry ?? "IRONCLAD";

        // Build committed intents for enemies earlier in `combatState.Enemies` (k < decidingEnemyIdx)
        var committed = new List<Dictionary<string, object?>>();
        IReadOnlyList<Creature> enemies = combatState.Enemies;
        for (int k = 0; k < Math.Min(decidingEnemyIdx, enemies.Count); k++)
        {
            Creature e = enemies[k];
            MoveState? nextMove = e.Monster?.NextMove;
            var eTargets = combatState.GetOpponentsOf(e) ?? targets;
            var intents = nextMove != null
                ? SerializeMoveCompactIntents(nextMove, e, eTargets)
                : new List<Dictionary<string, object?>>();
            committed.Add(new Dictionary<string, object?>
            {
                ["enemy_idx"] = k,
                ["enemy_kind"] = e.Monster?.Id.Entry ?? "UNKNOWN",
                ["is_dead"] = !e.IsAlive,
                ["move_id"] = nextMove?.Id,
                ["intents"] = intents,
            });
        }

        // Build compact enemy list (public HP, block, powers, previous/committed intent)
        var enemiesPublic = new List<Dictionary<string, object?>>();
        for (int k = 0; k < enemies.Count; k++)
        {
            Creature e = enemies[k];
            var ePowers = e.Powers
                .Select(p => (object)new object[] { p.Id.Entry, p.Amount })
                .ToList();
            Dictionary<string, object?>? primaryIntent = null;
            if (e.Monster?.NextMove?.Intents is { Count: > 0 } eIntents)
            {
                primaryIntent = SerializeCompactIntent(eIntents[0], e, combatState.GetOpponentsOf(e) ?? targets);
            }
            enemiesPublic.Add(new Dictionary<string, object?>
            {
                ["idx"] = k,
                ["kind"] = e.Monster?.Id.Entry ?? "UNKNOWN",
                ["hp"] = e.CurrentHp,
                ["max_hp"] = Math.Max(1, e.MaxHp),
                ["block"] = e.Block,
                ["is_dead"] = !e.IsAlive,
                ["powers"] = ePowers,
                ["intent"] = primaryIntent,
            });
        }

        // Player public state (ZERO access to draw_pile or hand!)
        var playerPowers = (player?.Creature?.Powers ?? Array.Empty<PowerModel>())
            .Select(p => (object)new object[] { p.Id.Entry, p.Amount })
            .ToList();
        var playerPotions = new List<string>();
        if (player?.PotionSlots != null)
        {
            foreach (PotionModel? pot in player.PotionSlots)
            {
                if (pot != null)
                {
                    playerPotions.Add(pot.Id.Entry);
                }
            }
        }

        var combatPublic = new Dictionary<string, object?>
        {
            ["turn"] = round,
            ["floor"] = floor,
            ["act"] = act,
            ["character"] = charEntry,
            ["player"] = new Dictionary<string, object?>
            {
                ["hp"] = player?.Creature?.CurrentHp ?? 50,
                ["max_hp"] = Math.Max(1, player?.Creature?.MaxHp ?? 80),
                ["block"] = player?.Creature?.Block ?? 0,
                ["energy"] = isInitialRoll ? (player?.PlayerCombatState?.MaxEnergy ?? 3) : 0,
                ["powers"] = playerPowers,
                ["potions"] = playerPotions,
            },
            ["enemies"] = enemiesPublic,
        };

        var fairIntel = FairIntelTracker.BuildPayload();
        bool isMultiplayer = MultiplayerGuard.IsMultiplayer(combatState);
        int livingEnemyCount = 0;
        for (int k = 0; k < enemies.Count; k++)
        {
            if (enemies[k].IsAlive)
            {
                livingEnemyCount++;
            }
        }

        int difficultyTier = ModConfig.DifficultyTier;
        int lookaheadK = MoveInterceptPatch.ResolveLookaheadK(
            ModConfig.Mode,
            ModConfig.UseFairIntel,
            isMultiplayer,
            difficultyTier,
            roomType,
            isAmbushedCombat,
            FairIntelTracker.UniqueCardsCount,
            candidates.Count,
            livingEnemyCount);
        bool lookaheadActive = lookaheadK > 0;
        willRequestLookahead = lookaheadActive;
        bool allowNormalLookahead = lookaheadActive && !IsBossOrEliteRoom(roomType);

        var payload = new Dictionary<string, object?>
        {
            ["mode"] = ModConfig.ModeApiName,
            ["temperature"] = ModConfig.Temperature,
            ["tau"] = ModConfig.Tau,
            ["lookahead_k"] = lookaheadK,
            ["allow_normal_lookahead"] = allowNormalLookahead,
            ["difficulty_tier"] = difficultyTier,
            ["living_enemy_count"] = livingEnemyCount,
            ["use_fair_intel"] = ModConfig.UseFairIntel,
            ["fair_intel_enabled"] = ModConfig.UseFairIntel,
            ["room_type"] = roomType,
            ["is_ambushed"] = isAmbushedCombat,
            ["ascension"] = ascension,
            ["effective_turn"] = effectiveTurn,
            ["is_initial_roll"] = isInitialRoll,
            ["potions_used"] = FairIntelTracker.PotionsUsedThisCombat,
            ["run_seed"] = runState?.Rng?.StringSeed ?? "0",
            ["deciding_enemy_idx"] = decidingEnemyIdx,
            ["enemy_kind"] = decidingOwner.Monster?.Id.Entry ?? "UNKNOWN",
            ["candidates"] = candidates,
            ["committed_intents"] = committed,
            ["combat_public"] = combatPublic,
            ["fair_intel"] = fairIntel,
        };

        if (lookaheadActive && player != null)
        {
            try
            {
                payload["bridge_combat_board"] = ExtractZeroCheatBridgeBoard(combatState, player, roomType);
            }
            catch (Exception ex)
            {
                EnemiesMindLog.Warn($"Bridge snapshot extraction skipped: {ex.Message}");
                willRequestLookahead = false;
            }
        }

        return payload;
    }

    /// <summary>
    /// Build a strictly 0-cheat `combat_action`-shaped bridge board for
    /// `sts2_rs_em.combat_wire_from_bridge`.
    ///   - `hand`: ALWAYS empty (`[]`) — never reads unplayed hand cards.
    ///   - `draw_pile`: dummy Strike placeholders matching ONLY the public draw-pile count
    ///     (`blindfold_fair_intel_combat` overwrites every slot from `FairIntelMemory`).
    ///   - `discard_pile` / `exhaust_pile`: publicly visible played/discarded piles.
    /// </summary>
    private static Dictionary<string, object?> ExtractZeroCheatBridgeBoard(
        CombatState combatState,
        Player player,
        string roomType)
    {
        PlayerCombatState? pcs = player.PlayerCombatState;
        string placeholderStrike = (player.Character?.Id.Entry ?? "IRONCLAD").ToUpperInvariant() switch
        {
            "SILENT" => "STRIKE_SILENT",
            "DEFECT" => "STRIKE_DEFECT",
            "REGENT" => "STRIKE_REGENT",
            "NECROBINDER" => "STRIKE_NECROBINDER",
            _ => "STRIKE_IRONCLAD",
        };

        // Read ONLY the public draw-pile count (never touch card identities in DrawPile or Hand!).
        int publicDrawCount = 0;
        try
        {
            publicDrawCount = pcs?.DrawPile?.Cards?.Count ?? 0;
        }
        catch
        {
            publicDrawCount = 0;
        }
        if (publicDrawCount < 5)
        {
            publicDrawCount = Math.Max(publicDrawCount, 10);
        }

        var dummyDrawPile = new List<Dictionary<string, object?>>(publicDrawCount);
        for (int i = 0; i < publicDrawCount; i++)
        {
            dummyDrawPile.Add(new Dictionary<string, object?>
            {
                ["id"] = placeholderStrike,
                ["upgrade_level"] = 0,
            });
        }

        var discardPile = SerializePublicPile(pcs?.DiscardPile);
        var exhaustPile = SerializePublicPile(pcs?.ExhaustPile);

        // Relics (Rust `blindfold_fair_intel_combat` filters these strictly against FairIntelMemory!)
        var relics = new List<Dictionary<string, object?>>();
        foreach (RelicModel r in player.Relics)
        {
            relics.Add(new Dictionary<string, object?>
            {
                ["id"] = r.Id.Entry,
                ["name"] = SafeString(() => r.Title.GetFormattedText()) ?? r.Id.Entry,
                ["counter"] = r.ShowCounter ? (object?)r.DisplayAmount : null,
                ["is_melted"] = r.IsMelted,
                ["status"] = r.Status.ToString().ToLowerInvariant(),
            });
        }

        // Potions
        var potions = new List<Dictionary<string, object?>>();
        int pSlot = 0;
        foreach (PotionModel? pot in player.PotionSlots)
        {
            if (pot == null)
            {
                potions.Add(new Dictionary<string, object?> { ["slot"] = pSlot, ["empty"] = true });
            }
            else
            {
                potions.Add(new Dictionary<string, object?>
                {
                    ["slot"] = pSlot,
                    ["empty"] = false,
                    ["id"] = pot.Id.Entry,
                });
            }
            pSlot++;
        }

        // Orbs (Defect)
        var orbs = new List<Dictionary<string, object?>>();
        int orbCap = 0;
        if (pcs?.OrbQueue != null)
        {
            orbCap = pcs.OrbQueue.Capacity;
            int idx = 0;
            foreach (OrbModel orb in pcs.OrbQueue.Orbs)
            {
                orbs.Add(new Dictionary<string, object?>
                {
                    ["index"] = idx++,
                    ["id"] = orb.Id.Entry,
                    ["passive_value"] = orb.PassiveVal,
                    ["evoke_value"] = orb.EvokeVal,
                });
            }
        }

        // Pets (Necrobinder Osty)
        var pets = new List<Dictionary<string, object?>>();
        if (pcs?.Pets != null)
        {
            foreach (Creature pet in pcs.Pets)
            {
                pets.Add(SerializeBridgeCreature(pet, combatState, includeIntents: false));
            }
        }

        // Enemies
        var enemies = new List<Dictionary<string, object?>>();
        foreach (Creature enemy in combatState.Enemies)
        {
            enemies.Add(SerializeBridgeCreature(enemy, combatState, includeIntents: true));
        }

        var playerPowers = player.Creature.Powers.Select(SerializeBridgePower).ToList();

        return new Dictionary<string, object?>
        {
            ["round"] = Math.Max(1, combatState.RoundNumber),
            ["room_type"] = roomType,
            ["game_version"] = "v0.111.0",
            ["player"] = new Dictionary<string, object?>
            {
                ["hp"] = player.Creature.CurrentHp,
                ["max_hp"] = Math.Max(1, player.Creature.MaxHp),
                ["block"] = player.Creature.Block,
                ["energy"] = 0,
                ["max_energy"] = pcs?.MaxEnergy ?? 3,
                ["stars"] = pcs?.Stars ?? 0,
                ["powers"] = playerPowers,
            },
            ["hand"] = new List<object>(),
            ["draw_pile"] = dummyDrawPile,
            ["discard_pile"] = discardPile,
            ["exhaust_pile"] = exhaustPile,
            ["orbs"] = orbs,
            ["orb_capacity"] = orbCap,
            ["pets"] = pets,
            ["potions"] = potions,
            ["relics"] = relics,
            ["enemies"] = enemies,
        };
    }

    private static List<Dictionary<string, object?>> SerializePublicPile(CardPile? pile)
    {
        var outList = new List<Dictionary<string, object?>>();
        if (pile?.Cards == null)
        {
            return outList;
        }
        foreach (CardModel c in pile.Cards)
        {
            var entry = new Dictionary<string, object?>
            {
                ["id"] = c.Id.Entry,
                ["upgrade_level"] = c.CurrentUpgradeLevel,
            };
            if (c.IsUpgraded)
            {
                entry["upgraded"] = true;
            }
            outList.Add(entry);
        }
        return outList;
    }

    private static Dictionary<string, object?> SerializeBridgePower(PowerModel power)
    {
        var d = new Dictionary<string, object?>
        {
            ["id"] = power.Id.Entry,
            ["amount"] = power.Amount,
            ["display_amount"] = power.DisplayAmount,
        };
        try
        {
            if (power.GetType().Name == "PainfulStabsPower"
                && power.Owner?.Monster is { } subject
                && subject.GetType().Name == "TestSubject"
                && PainfulStabsExtraClawsField?.GetValue(subject) is int extraClaws)
            {
                d["vars"] = new Dictionary<string, object?> { ["ExtraMultiClawCount"] = extraClaws };
            }
        }
        catch
        {
            // Optional fidelity var.
        }
        return d;
    }

    private static Dictionary<string, object?> SerializeBridgeCreature(
        Creature creature,
        CombatState combatState,
        bool includeIntents)
    {
        var d = new Dictionary<string, object?>
        {
            ["id"] = creature.IsMonster && creature.Monster != null ? creature.Monster.Id.Entry : "UNKNOWN",
            ["name"] = SafeString(() => creature.Name) ?? "UNKNOWN",
            ["hp"] = creature.CurrentHp,
            ["max_hp"] = Math.Max(1, creature.MaxHp),
            ["block"] = creature.Block,
            ["is_alive"] = creature.IsAlive,
            ["is_hittable"] = SafeBool(() => creature.IsHittable),
            ["slot_name"] = creature.SlotName,
            ["powers"] = creature.Powers.Select(SerializeBridgePower).ToList(),
        };

        if (includeIntents && creature.IsMonster && creature.Monster != null)
        {
            MoveState? nm = creature.Monster.NextMove;
            d["next_move_id"] = nm?.Id;
            var intents = new List<Dictionary<string, object?>>();
            if (nm?.Intents != null)
            {
                IEnumerable<Creature> opps = combatState.GetOpponentsOf(creature) ?? Array.Empty<Creature>();
                foreach (AbstractIntent intent in nm.Intents)
                {
                    var idict = new Dictionary<string, object?>
                    {
                        ["kind"] = intent.GetType().Name,
                        ["intent_type"] = intent.IntentType.ToString(),
                    };
                    if (intent is AttackIntent atk)
                    {
                        int dmg = SafeIntentDamage(atk, creature, opps);
                        int hits = atk.Repeats > 0 ? atk.Repeats : 1;
                        idict["damage"] = dmg;
                        idict["hits"] = hits;
                        idict["total_damage"] = dmg * hits;
                    }
                    intents.Add(idict);
                }
            }
            d["intents"] = intents;

            // Public move history
            var moveHist = new List<string>();
            try
            {
                CombatHistory? hist = CombatManager.Instance?.History;
                if (hist != null)
                {
                    moveHist = hist.Entries
                        .OfType<MonsterPerformedMoveEntry>()
                        .Where(e => ReferenceEquals(e.Monster, creature.Monster))
                        .Select(e => e.Move.Id)
                        .TakeLast(5)
                        .ToList();
                }
            }
            catch
            {
                // Optional.
            }
            d["move_history"] = moveHist;

            // Optional boss hidden counters matching SimStateExtractor allowlist
            try
            {
                MonsterModel m = creature.Monster;
                if (KnowledgeDemonCurseField?.DeclaringType?.IsInstanceOfType(m) == true
                    && KnowledgeDemonCurseField.GetValue(m) is int curseCnt)
                {
                    d["curse_of_knowledge_counter"] = curseCnt;
                }
                if (FabricatorLastSpawnedField?.DeclaringType?.IsInstanceOfType(m) == true
                    && FabricatorLastSpawnedField.GetValue(m) is MonsterModel lastSpawn)
                {
                    d["fabricator_last_spawned"] = lastSpawn.Id.Entry;
                }
            }
            catch
            {
                // Optional.
            }
        }

        return d;
    }

    private static int SafeIntentDamage(AttackIntent intent, Creature owner, IEnumerable<Creature> targets)
    {
        try
        {
            return Math.Max(0, intent.GetSingleDamage(targets, owner));
        }
        catch
        {
            return 0;
        }
    }

    private static string? SafeString(Func<string?> f)
    {
        try { return f(); } catch { return null; }
    }

    private static bool SafeBool(Func<bool> f)
    {
        try { return f(); } catch { return false; }
    }
}
