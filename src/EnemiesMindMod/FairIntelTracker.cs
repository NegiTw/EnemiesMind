using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text.Json;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Cards;
using MegaCrit.Sts2.Core.Entities.Creatures;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Hooks;
using MegaCrit.Sts2.Core.Map;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;
using MegaCrit.Sts2.Core.Saves;

namespace EnemiesMind;

public sealed class PersistedSeenCard
{
    public string CardId { get; set; } = "";
    public bool Upgraded { get; set; }
    public int Count { get; set; }
    public List<string>? Enchantments { get; set; }
    public int EnchantedPlays { get; set; }
}

public sealed class PersistedSeenRelic
{
    public string RelicId { get; set; } = "";
    public int Count { get; set; }
}

public sealed class PersistedFairIntelState
{
    public int Version { get; set; } = 2;
    public string Seed { get; set; } = "";
    public string CharacterId { get; set; } = "";
    public int LastTotalFloor { get; set; }
    public int TotalCardPlays { get; set; }
    public int TotalEnchantedCardPlays { get; set; }
    public int TotalRelicTriggers { get; set; }
    public List<PersistedSeenCard> SeenCards { get; set; } = new();
    public List<PersistedSeenRelic> SeenRelics { get; set; } = new();
}

/// <summary>
/// Strictly 0-Cheat FairIntelMemory tracker accumulated across a single STS 2 run.
/// Records ONLY cards actually played by the local player (`Hook.AfterCardPlayed`)
/// and relics that visibly flashed/triggered (`RelicModel.Flash`).
/// NEVER reads `DrawPile`, unplayed `Hand`, or unseen `MasterDeck` / `Relics`.
/// Persists only those genuinely observed records atomically to
/// `user://mod_configs/enemiesmind_fairintel_state.json` so Save &amp; Quit / crash + Continue
/// preserves exact prior-floor intel without ever inspecting unseen deck/relic state.
/// </summary>
public static class FairIntelTracker
{
    private const string StateVirtualPath = "user://mod_configs/enemiesmind_fairintel_state.json";

    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        WriteIndented = true,
        PropertyNameCaseInsensitive = true,
    };

    private static readonly object Sync = new();
    private static readonly object DiskSync = new();
    private static readonly Dictionary<(string CardId, bool Upgraded), int> SeenCards = new();
    private static readonly Dictionary<(string CardId, bool Upgraded), HashSet<string>> SeenCardEnchantments = new();
    private static readonly Dictionary<(string CardId, bool Upgraded), int> SeenEnchantedCardPlays = new();
    private static readonly Dictionary<string, int> SeenRelics = new(StringComparer.OrdinalIgnoreCase);

    private static int _totalCardPlays;
    private static int _totalEnchantedCardPlays;
    private static int _totalRelicTriggers;
    private static string? _activeSeed;
    private static string? _activeCharacterId;
    private static int _lastTotalFloor;
    private static int _persistedFloor = -1;
    private static int _potionsUsedThisCombat;
    private static volatile bool _hydratedForRun;
    private static bool _isFreshNewRun;
    private static bool _dirty;

    /// <summary>Optional path override for unit verification outside Godot runtime.</summary>
    public static string? StateFilePathOverride { get; set; }

    public static event Action? Changed;

    public static int UniqueCardsCount
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return SeenCards.Count;
        }
    }

    public static int UniqueRelicsCount
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return SeenRelics.Count;
        }
    }

    public static int TotalCardPlays
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return _totalCardPlays;
        }
    }

    public static int UniqueEnchantedCardsCount
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return SeenCardEnchantments.Count;
        }
    }

    public static int TotalEnchantedCardPlays
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return _totalEnchantedCardPlays;
        }
    }

    public static int TotalRelicTriggers
    {
        get
        {
            EnsureHydratedIfNeeded();
            lock (Sync) return _totalRelicTriggers;
        }
    }

    public static int PotionsUsedThisCombat
    {
        get { lock (Sync) return _potionsUsedThisCombat; }
    }

    public static void ResetRun(string? newSeed = null, string? characterId = null, int totalFloor = 0)
    {
        string normSeed = NormalizeSeed(newSeed);
        string normChar = NormalizeCharacterId(characterId);
        PersistedFairIntelState? toPersist = null;
        bool deleteDisk = string.IsNullOrEmpty(normSeed);

        lock (Sync)
        {
            ClearInMemoryLocked();
            if (!deleteDisk)
            {
                _activeSeed = normSeed;
                _activeCharacterId = normChar;
                _lastTotalFloor = Math.Max(0, totalFloor);
                _hydratedForRun = true;
                _isFreshNewRun = _lastTotalFloor <= 1;
                _dirty = false;
                _persistedFloor = _lastTotalFloor;
                toPersist = BuildPersistedSnapshotLocked();
            }
        }

        if (deleteDisk)
        {
            DeletePersistedStateSafe();
        }
        else if (toPersist != null)
        {
            WriteStateAtomic(toPersist);
        }

        MoveInterceptPatch.ClearCombatRuntime();
        AmbushDirectorPatch.OnRunReset(normSeed);
        NotifyChanged();
    }

    /// <summary>
    /// Called on `RunManager.CleanUp` (Save &amp; Quit, exit to menu, or shutdown).
    /// Flushes any dirty observed intel to disk, then clears ONLY in-memory state
    /// so a subsequent Continue can cleanly restore the saved record.
    /// </summary>
    public static void OnRunCleanUp()
    {
        try
        {
            FlushIfDirty();
        }
        catch
        {
            // Never disrupt run cleanup.
        }

        lock (Sync)
        {
            ClearInMemoryLocked();
        }

        MoveInterceptPatch.ClearCombatRuntime();
        AmbushDirectorPatch.OnRunCleanUp();
        NotifyChanged();
    }

    public static void OnNewRunStarted(RunState? state)
    {
        try
        {
            string seed = NormalizeSeed(state?.Rng?.StringSeed);
            string charId = ResolveCharacterId(state, null);
            int floor = state?.TotalFloor ?? 0;
            SyncRunIdentity(seed, charId, floor, isExplicitNewRun: true);
        }
        catch (Exception ex)
        {
            LogWarn($"FairIntel OnNewRunStarted error: {ex.Message}");
        }
    }

    public static void EnsureSyncedWithActiveRun(RunState? state = null, ICombatState? combatState = null)
    {
        try
        {
            RunState? rs = state ?? RunManager.Instance?.DebugOnlyGetState();
            if (rs == null)
            {
                return;
            }
            string seed = NormalizeSeed(rs.Rng?.StringSeed);
            if (string.IsNullOrEmpty(seed))
            {
                return;
            }
            string charId = ResolveCharacterId(rs, combatState);
            int floor = rs.TotalFloor;
            SyncRunIdentity(seed, charId, floor, isExplicitNewRun: false);
        }
        catch (Exception ex)
        {
            LogWarn($"FairIntel EnsureSyncedWithActiveRun error: {ex.Message}");
        }
    }

    /// <summary>
    /// Core pure-C# run identity sync / Continue auto-restore / reset state machine.
    /// </summary>
    public static bool SyncRunIdentity(string? seed, string? characterId, int currentTotalFloor, bool isExplicitNewRun)
    {
        string normSeed = NormalizeSeed(seed);
        string normChar = NormalizeCharacterId(characterId);
        int floor = Math.Max(0, currentTotalFloor);

        if (isExplicitNewRun)
        {
            ResetRun(normSeed, normChar, floor);
            return false;
        }

        if (string.IsNullOrEmpty(normSeed))
        {
            return false;
        }

        bool needDiskLoad = false;
        bool needReset = false;

        lock (Sync)
        {
            bool sameSeed = !string.IsNullOrEmpty(_activeSeed)
                && string.Equals(_activeSeed, normSeed, StringComparison.Ordinal);
            bool sameChar = string.IsNullOrEmpty(_activeCharacterId)
                || string.IsNullOrEmpty(normChar)
                || string.Equals(_activeCharacterId, normChar, StringComparison.OrdinalIgnoreCase);

            if (_hydratedForRun && sameSeed && sameChar)
            {
                if (string.IsNullOrEmpty(_activeCharacterId) && !string.IsNullOrEmpty(normChar))
                {
                    _activeCharacterId = normChar;
                    _dirty = true;
                }

                if (floor < _lastTotalFloor)
                {
                    // Same custom seed restarted at a lower floor -> clean reset.
                    needReset = true;
                }
                else
                {
                    if (floor > _lastTotalFloor)
                    {
                        _lastTotalFloor = floor;
                        if (floor > 1)
                        {
                            _isFreshNewRun = false;
                        }
                    }
                    return false;
                }
            }
            else if (_hydratedForRun && !sameSeed)
            {
                // Switched to a different run seed -> check disk or start fresh.
                needDiskLoad = true;
            }
            else
            {
                needDiskLoad = true;
            }
        }

        if (needReset)
        {
            LogInfo($"FairIntel reset on lower floor (floor={floor}, seed={normSeed}).");
            ResetRun(normSeed, normChar, floor);
            return false;
        }

        if (!needDiskLoad)
        {
            return false;
        }

        PersistedFairIntelState? saved = LoadStateSafe();
        bool restored = false;
        bool overwriteEmpty = false;
        PersistedFairIntelState? emptySnapshot = null;

        lock (Sync)
        {
            bool seedMatch = saved != null
                && !string.IsNullOrEmpty(saved.Seed)
                && string.Equals(saved.Seed, normSeed, StringComparison.Ordinal);
            bool charMatch = saved != null
                && (string.IsNullOrEmpty(saved.CharacterId)
                    || string.IsNullOrEmpty(normChar)
                    || string.Equals(saved.CharacterId, normChar, StringComparison.OrdinalIgnoreCase));
            bool floorValid = saved != null
                && floor >= 1
                && floor >= saved.LastTotalFloor;

            if (saved != null && !_isFreshNewRun && seedMatch && charMatch && floorValid)
            {
                SeenCards.Clear();
                SeenCardEnchantments.Clear();
                SeenEnchantedCardPlays.Clear();
                SeenRelics.Clear();
                int cardPlaysSum = 0;
                int enchantedPlaysSum = 0;
                int relicTriggersSum = 0;

                if (saved.SeenCards != null)
                {
                    foreach (PersistedSeenCard entry in saved.SeenCards)
                    {
                        if (entry == null || string.IsNullOrWhiteSpace(entry.CardId) || entry.Count <= 0)
                        {
                            continue;
                        }
                        var key = (entry.CardId.Trim().ToUpperInvariant(), entry.Upgraded);
                        SeenCards.TryGetValue(key, out int prev);
                        SeenCards[key] = prev + entry.Count;
                        cardPlaysSum += entry.Count;

                        if (entry.Enchantments != null && entry.Enchantments.Count > 0)
                        {
                            if (!SeenCardEnchantments.TryGetValue(key, out HashSet<string>? enchSet))
                            {
                                enchSet = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                                SeenCardEnchantments[key] = enchSet;
                            }
                            foreach (string rawEnch in entry.Enchantments)
                            {
                                string normEnch = NormalizeEnchantmentId(rawEnch);
                                if (!string.IsNullOrEmpty(normEnch))
                                {
                                    enchSet.Add(normEnch);
                                }
                            }
                            if (enchSet.Count == 0)
                            {
                                SeenCardEnchantments.Remove(key);
                            }
                            else
                            {
                                int ep = entry.EnchantedPlays > 0 ? entry.EnchantedPlays : 1;
                                SeenEnchantedCardPlays.TryGetValue(key, out int prevEp);
                                SeenEnchantedCardPlays[key] = prevEp + ep;
                                enchantedPlaysSum += ep;
                            }
                        }
                    }
                }

                if (saved.SeenRelics != null)
                {
                    foreach (PersistedSeenRelic entry in saved.SeenRelics)
                    {
                        if (entry == null || string.IsNullOrWhiteSpace(entry.RelicId) || entry.Count <= 0)
                        {
                            continue;
                        }
                        string key = entry.RelicId.Trim().ToUpperInvariant();
                        SeenRelics.TryGetValue(key, out int prev);
                        SeenRelics[key] = prev + entry.Count;
                        relicTriggersSum += entry.Count;
                    }
                }

                _totalCardPlays = Math.Max(saved.TotalCardPlays, cardPlaysSum);
                _totalEnchantedCardPlays = Math.Max(saved.TotalEnchantedCardPlays, enchantedPlaysSum);
                _totalRelicTriggers = Math.Max(saved.TotalRelicTriggers, relicTriggersSum);
                _activeSeed = normSeed;
                _activeCharacterId = !string.IsNullOrEmpty(normChar)
                    ? normChar
                    : NormalizeCharacterId(saved.CharacterId);
                _lastTotalFloor = Math.Max(floor, saved.LastTotalFloor);
                _persistedFloor = saved.LastTotalFloor;
                _hydratedForRun = true;
                _isFreshNewRun = false;
                _dirty = false;
                restored = SeenCards.Count > 0 || SeenRelics.Count > 0;
            }
            else
            {
                bool hadDataOrMismatch = SeenCards.Count > 0
                    || SeenRelics.Count > 0
                    || (saved != null && seedMatch && floor < saved.LastTotalFloor);

                ClearInMemoryLocked();
                _activeSeed = normSeed;
                _activeCharacterId = normChar;
                _lastTotalFloor = floor;
                _persistedFloor = floor;
                _hydratedForRun = true;
                _isFreshNewRun = floor <= 1;
                _dirty = false;

                if (hadDataOrMismatch)
                {
                    overwriteEmpty = true;
                    emptySnapshot = BuildPersistedSnapshotLocked();
                }
            }
        }

        if (overwriteEmpty && emptySnapshot != null)
        {
            WriteStateAtomic(emptySnapshot);
        }

        if (restored)
        {
            LogInfo(
                $"FairIntel restored on Continue (seed={normSeed}, char={_activeCharacterId}, floor={floor}): " +
                $"{UniqueCardsCount}C / {UniqueRelicsCount}R ({TotalCardPlays} plays, {TotalRelicTriggers} relic triggers).");
            NotifyChanged();
        }
        else if (overwriteEmpty)
        {
            NotifyChanged();
        }

        return restored;
    }

    public static void OnCombatSetUp(CombatState? combatState)
    {
        try
        {
            MoveInterceptPatch.ClearCombatRuntime();
            lock (Sync)
            {
                _potionsUsedThisCombat = 0;
            }

            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            if (rs != null)
            {
                EnsureSyncedWithActiveRun(rs, combatState);
            }

            AmbushBannerInfo? ambushBanner = AmbushDirectorPatch.OnCombatSetUp(combatState);
            if (ambushBanner != null)
            {
                CasualGuiOverlay.Instance.ShowAmbushBanner(ambushBanner);
            }
        }
        catch (Exception ex)
        {
            LogWarn($"FairIntel OnCombatSetUp error: {ex.Message}");
        }
    }

    public static void OnCombatEnd()
    {
        try
        {
            AmbushDirectorPatch.OnCombatReset();
            UpdateFloorFromActiveRun();
            FlushIfDirty();
        }
        catch
        {
            // Never disrupt combat teardown.
        }
    }

    public static void OnSaveRun()
    {
        try
        {
            UpdateFloorFromActiveRun();
            FlushIfDirty();
        }
        catch
        {
            // Never disrupt run save.
        }
    }

    public static void RecordCardPlay(CardModel? card)
    {
        if (card == null)
        {
            return;
        }
        try
        {
            Player? local = ResolveLocalPlayer(card.CombatState);
            if (local != null && card.Owner != null && !ReferenceEquals(card.Owner, local))
            {
                return;
            }
            string id = card.Id.Entry;
            if (string.IsNullOrWhiteSpace(id))
            {
                return;
            }
            EnsureHydratedIfNeeded(card.CombatState);
            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            string? seed = rs?.Rng?.StringSeed;
            string? charId = local?.Character?.Id?.Entry ?? ResolveCharacterId(rs, card.CombatState);
            int? floor = rs?.TotalFloor;
            // Strictly 0-cheat: read enchantment ONLY on this card that was just played in combat.
            string? enchId = card.Enchantment?.Id?.Entry;
            RecordObservedCard(id, card.CurrentUpgradeLevel > 0, seed, charId, floor, enchId);
        }
        catch
        {
            // Never disrupt gameplay.
        }
    }

    public static void RecordObservedCard(
        string cardId,
        bool upgraded,
        string? seed = null,
        string? characterId = null,
        int? totalFloor = null,
        string? enchantmentId = null)
    {
        if (string.IsNullOrWhiteSpace(cardId))
        {
            return;
        }

        var key = (cardId.Trim().ToUpperInvariant(), upgraded);
        string normEnch = NormalizeEnchantmentId(enchantmentId);
        PersistedFairIntelState? snapshot = null;

        lock (Sync)
        {
            ApplyRunMetaLocked(seed, characterId, totalFloor);
            SeenCards.TryGetValue(key, out int prev);
            SeenCards[key] = prev + 1;
            _totalCardPlays++;
            if (!string.IsNullOrEmpty(normEnch))
            {
                if (!SeenCardEnchantments.TryGetValue(key, out HashSet<string>? enchSet))
                {
                    enchSet = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                    SeenCardEnchantments[key] = enchSet;
                }
                enchSet.Add(normEnch);
                SeenEnchantedCardPlays.TryGetValue(key, out int prevEp);
                SeenEnchantedCardPlays[key] = prevEp + 1;
                _totalEnchantedCardPlays++;
            }
            _dirty = true;
            if (!string.IsNullOrEmpty(_activeSeed))
            {
                snapshot = BuildPersistedSnapshotLocked();
                _dirty = false;
                _persistedFloor = _lastTotalFloor;
            }
        }

        if (snapshot != null)
        {
            WriteStateAtomic(snapshot);
        }

        NotifyChanged();
    }

    public static void RecordRelicTrigger(RelicModel? relic)
    {
        if (relic == null)
        {
            return;
        }
        try
        {
            // Only record in-combat / owned triggers for the local player.
            CombatState? cs = CombatManager.Instance?.DebugOnlyGetState();
            Player? local = ResolveLocalPlayer(cs);
            if (local != null && relic.Owner != null && !ReferenceEquals(relic.Owner, local))
            {
                return;
            }
            string id = relic.Id.Entry;
            if (string.IsNullOrWhiteSpace(id))
            {
                return;
            }
            EnsureHydratedIfNeeded(cs);
            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            string? seed = rs?.Rng?.StringSeed;
            string? charId = local?.Character?.Id?.Entry ?? ResolveCharacterId(rs, cs);
            int? floor = rs?.TotalFloor;
            RecordObservedRelic(id, seed, charId, floor);
        }
        catch
        {
            // Never disrupt gameplay.
        }
    }

    public static void RecordObservedRelic(
        string relicId,
        string? seed = null,
        string? characterId = null,
        int? totalFloor = null)
    {
        if (string.IsNullOrWhiteSpace(relicId))
        {
            return;
        }

        string key = relicId.Trim().ToUpperInvariant();
        PersistedFairIntelState? snapshot = null;

        lock (Sync)
        {
            ApplyRunMetaLocked(seed, characterId, totalFloor);
            SeenRelics.TryGetValue(key, out int prev);
            SeenRelics[key] = prev + 1;
            _totalRelicTriggers++;
            _dirty = true;
            if (!string.IsNullOrEmpty(_activeSeed))
            {
                snapshot = BuildPersistedSnapshotLocked();
                _dirty = false;
                _persistedFloor = _lastTotalFloor;
            }
        }

        if (snapshot != null)
        {
            WriteStateAtomic(snapshot);
        }

        NotifyChanged();
    }

    public static void RecordPotionUsed()
    {
        lock (Sync)
        {
            _potionsUsedThisCombat++;
        }
    }

    public static void FlushIfDirty()
    {
        PersistedFairIntelState? snapshot = null;
        lock (Sync)
        {
            bool floorAdvancedWithData = _lastTotalFloor > _persistedFloor
                && (SeenCards.Count > 0 || SeenRelics.Count > 0);
            if ((!_dirty && !floorAdvancedWithData) || string.IsNullOrEmpty(_activeSeed))
            {
                return;
            }
            snapshot = BuildPersistedSnapshotLocked();
            _dirty = false;
            _persistedFloor = _lastTotalFloor;
        }

        if (snapshot != null)
        {
            WriteStateAtomic(snapshot);
        }
    }

    public static Dictionary<string, object?> BuildPayload()
    {
        EnsureHydratedIfNeeded();
        lock (Sync)
        {
            var cards = SeenCards
                .Select(kv => (object)new object[] { kv.Key.CardId, kv.Key.Upgraded, kv.Value })
                .ToList();
            var enchantments = SeenCardEnchantments
                .Where(kv => kv.Value.Count > 0)
                .Select(kv =>
                {
                    SeenEnchantedCardPlays.TryGetValue(kv.Key, out int ep);
                    var names = kv.Value.OrderBy(s => s, StringComparer.Ordinal).ToList();
                    return (object)new object[] { kv.Key.CardId, kv.Key.Upgraded, names, ep > 0 ? ep : 1 };
                })
                .ToList();
            var relics = SeenRelics
                .Select(kv => (object)new object[] { kv.Key, kv.Value })
                .ToList();
            return new Dictionary<string, object?>
            {
                ["seen_cards"] = cards,
                ["seen_enchantments"] = enchantments,
                ["seen_relics"] = relics,
                ["n_unique_cards"] = SeenCards.Count,
                ["n_unique_enchanted_cards"] = SeenCardEnchantments.Count,
                ["n_unique_relics"] = SeenRelics.Count,
                ["total_card_plays"] = _totalCardPlays,
                ["total_enchanted_card_plays"] = _totalEnchantedCardPlays,
                ["total_relic_triggers"] = _totalRelicTriggers,
            };
        }
    }

    public static Player? ResolveLocalPlayer(ICombatState? combatState)
    {
        try
        {
            if (combatState != null)
            {
                Player? me = LocalContext.GetMe(combatState);
                if (me != null) return me;
                if (combatState.Players is { Count: > 0 } players) return players[0];
            }
            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            if (rs != null)
            {
                Player? me = LocalContext.GetMe(rs);
                if (me != null) return me;
                if (rs.Players is { Count: > 0 } players) return players[0];
            }
        }
        catch
        {
            // Ignore.
        }
        return null;
    }

    public static string ResolveCharacterId(RunState? runState, ICombatState? combatState = null)
    {
        try
        {
            Player? player = null;
            if (runState != null)
            {
                player = LocalContext.GetMe(runState);
                if (player == null && runState.Players is { Count: > 0 } players)
                {
                    player = players[0];
                }
            }
            player ??= ResolveLocalPlayer(combatState);
            return NormalizeCharacterId(player?.Character?.Id?.Entry);
        }
        catch
        {
            return "";
        }
    }

    private static void EnsureHydratedIfNeeded(ICombatState? combatState = null)
    {
        if (_hydratedForRun)
        {
            return;
        }
        try
        {
            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            if (rs != null)
            {
                EnsureSyncedWithActiveRun(rs, combatState);
            }
        }
        catch
        {
            // Ignore outside live run.
        }
    }

    private static void UpdateFloorFromActiveRun()
    {
        try
        {
            RunState? rs = RunManager.Instance?.DebugOnlyGetState();
            if (rs == null)
            {
                return;
            }
            string seed = NormalizeSeed(rs.Rng?.StringSeed);
            if (string.IsNullOrEmpty(seed))
            {
                return;
            }
            int floor = Math.Max(0, rs.TotalFloor);
            string charId = ResolveCharacterId(rs, null);
            lock (Sync)
            {
                if (!string.IsNullOrEmpty(_activeSeed)
                    && string.Equals(_activeSeed, seed, StringComparison.Ordinal))
                {
                    if (floor > _lastTotalFloor)
                    {
                        _lastTotalFloor = floor;
                    }
                    if (string.IsNullOrEmpty(_activeCharacterId) && !string.IsNullOrEmpty(charId))
                    {
                        _activeCharacterId = charId;
                        _dirty = true;
                    }
                }
            }
        }
        catch
        {
            // Ignore.
        }
    }

    private static void ApplyRunMetaLocked(string? seed, string? characterId, int? totalFloor)
    {
        string normSeed = NormalizeSeed(seed);
        string normChar = NormalizeCharacterId(characterId);
        if (string.IsNullOrEmpty(_activeSeed) && !string.IsNullOrEmpty(normSeed))
        {
            _activeSeed = normSeed;
            _hydratedForRun = true;
        }
        if (string.IsNullOrEmpty(_activeCharacterId) && !string.IsNullOrEmpty(normChar))
        {
            _activeCharacterId = normChar;
        }
        if (totalFloor.HasValue)
        {
            int floor = Math.Max(0, totalFloor.Value);
            if (floor > _lastTotalFloor)
            {
                _lastTotalFloor = floor;
            }
            if (floor > 1)
            {
                _isFreshNewRun = false;
            }
        }
    }

    private static void ClearInMemoryLocked()
    {
        SeenCards.Clear();
        SeenCardEnchantments.Clear();
        SeenEnchantedCardPlays.Clear();
        SeenRelics.Clear();
        _totalCardPlays = 0;
        _totalEnchantedCardPlays = 0;
        _totalRelicTriggers = 0;
        _potionsUsedThisCombat = 0;
        _activeSeed = null;
        _activeCharacterId = null;
        _lastTotalFloor = 0;
        _persistedFloor = -1;
        _hydratedForRun = false;
        _isFreshNewRun = false;
        _dirty = false;
    }

    private static PersistedFairIntelState BuildPersistedSnapshotLocked()
    {
        var cards = new List<PersistedSeenCard>(SeenCards.Count);
        foreach (KeyValuePair<(string CardId, bool Upgraded), int> kv in SeenCards)
        {
            List<string>? enchList = null;
            int enchPlays = 0;
            if (SeenCardEnchantments.TryGetValue(kv.Key, out HashSet<string>? enchSet) && enchSet.Count > 0)
            {
                enchList = enchSet.OrderBy(s => s, StringComparer.Ordinal).ToList();
                SeenEnchantedCardPlays.TryGetValue(kv.Key, out enchPlays);
                if (enchPlays <= 0)
                {
                    enchPlays = 1;
                }
            }
            cards.Add(new PersistedSeenCard
            {
                CardId = kv.Key.CardId,
                Upgraded = kv.Key.Upgraded,
                Count = kv.Value,
                Enchantments = enchList,
                EnchantedPlays = enchPlays,
            });
        }

        var relics = new List<PersistedSeenRelic>(SeenRelics.Count);
        foreach (KeyValuePair<string, int> kv in SeenRelics)
        {
            relics.Add(new PersistedSeenRelic
            {
                RelicId = kv.Key,
                Count = kv.Value,
            });
        }

        return new PersistedFairIntelState
        {
            Version = 2,
            Seed = _activeSeed ?? "",
            CharacterId = _activeCharacterId ?? "",
            LastTotalFloor = _lastTotalFloor,
            TotalCardPlays = _totalCardPlays,
            TotalEnchantedCardPlays = _totalEnchantedCardPlays,
            TotalRelicTriggers = _totalRelicTriggers,
            SeenCards = cards,
            SeenRelics = relics,
        };
    }

    private static PersistedFairIntelState? LoadStateSafe()
    {
        lock (DiskSync)
        {
            try
            {
                string path = ResolveStatePath();
                if (!File.Exists(path))
                {
                    return null;
                }
                string json = File.ReadAllText(path);
                if (string.IsNullOrWhiteSpace(json))
                {
                    return null;
                }
                return JsonSerializer.Deserialize<PersistedFairIntelState>(json, JsonOptions);
            }
            catch (Exception ex)
            {
                LogWarn($"FairIntel state load failed (using fresh state): {ex.Message}");
                return null;
            }
        }
    }

    private static void WriteStateAtomic(PersistedFairIntelState state)
    {
        lock (DiskSync)
        {
            string? tmpPath = null;
            try
            {
                string path = ResolveStatePath();
                string? dir = Path.GetDirectoryName(path);
                if (!string.IsNullOrEmpty(dir))
                {
                    Directory.CreateDirectory(dir);
                }
                string json = JsonSerializer.Serialize(state, JsonOptions);
                tmpPath = path + ".tmp." + System.Environment.ProcessId;
                File.WriteAllText(tmpPath, json);
                File.Move(tmpPath, path, overwrite: true);
                tmpPath = null;
            }
            catch (Exception ex)
            {
                LogWarn($"FairIntel state save failed: {ex.Message}");
            }
            finally
            {
                if (tmpPath != null)
                {
                    try
                    {
                        if (File.Exists(tmpPath))
                        {
                            File.Delete(tmpPath);
                        }
                    }
                    catch
                    {
                        // Ignore cleanup error.
                    }
                }
            }
        }
    }

    private static void DeletePersistedStateSafe()
    {
        lock (DiskSync)
        {
            try
            {
                string path = ResolveStatePath();
                if (File.Exists(path))
                {
                    File.Delete(path);
                }
            }
            catch (Exception ex)
            {
                LogWarn($"FairIntel state delete failed: {ex.Message}");
            }
        }
    }

    public static string ResolveStatePath()
    {
        if (!string.IsNullOrWhiteSpace(StateFilePathOverride))
        {
            return StateFilePathOverride;
        }
        try
        {
            string global = ProjectSettings.GlobalizePath(StateVirtualPath);
            if (!string.IsNullOrWhiteSpace(global))
            {
                return global;
            }
        }
        catch
        {
            // Fallback outside Godot runtime.
        }
        string appData = System.Environment.GetFolderPath(System.Environment.SpecialFolder.ApplicationData);
        return Path.Combine(appData, "SlayTheSpire2", "mod_configs", "enemiesmind_fairintel_state.json");
    }

    private static string NormalizeSeed(string? raw)
    {
        return string.IsNullOrWhiteSpace(raw) ? "" : raw.Trim();
    }

    private static string NormalizeCharacterId(string? raw)
    {
        return string.IsNullOrWhiteSpace(raw) ? "" : raw.Trim().ToUpperInvariant();
    }

    private static string NormalizeEnchantmentId(string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
        {
            return "";
        }
        string s = raw.Trim().ToUpperInvariant();
        if (s.StartsWith("ENCHANTMENT.", StringComparison.Ordinal))
        {
            s = s.Substring("ENCHANTMENT.".Length);
        }
        return s;
    }

    private static void LogInfo(string msg)
    {
        if (string.IsNullOrEmpty(StateFilePathOverride))
        {
            EnemiesMindLog.Info(msg);
        }
    }

    private static void LogWarn(string msg)
    {
        if (string.IsNullOrEmpty(StateFilePathOverride))
        {
            EnemiesMindLog.Warn(msg);
        }
    }

    private static void NotifyChanged()
    {
        try
        {
            Changed?.Invoke();
        }
        catch
        {
            // Ignore.
        }
    }
}

[HarmonyPatch(typeof(Hook), nameof(Hook.AfterCardPlayed))]
public static class FairIntelCardPlayPatch
{
    [HarmonyPostfix]
    static void Postfix(CardPlay cardPlay)
    {
        try
        {
            FairIntelTracker.RecordCardPlay(cardPlay?.Card);
        }
        catch
        {
            // Never break card resolution.
        }
    }
}

[HarmonyPatch(typeof(RelicModel), nameof(RelicModel.Flash), new[] { typeof(IEnumerable<Creature>) })]
public static class FairIntelRelicFlashPatch
{
    [HarmonyPostfix]
    static void Postfix(RelicModel __instance)
    {
        try
        {
            FairIntelTracker.RecordRelicTrigger(__instance);
        }
        catch
        {
            // Never break relic visuals.
        }
    }
}

[HarmonyPatch(typeof(RunManager))]
public static class FairIntelRunLifecyclePatches
{
    [HarmonyPostfix]
    [HarmonyPatch(nameof(RunManager.SetUpNewSingleplayer))]
    static void PostfixNewSingleplayer(RunState state)
    {
        FairIntelTracker.OnNewRunStarted(state);
    }

    [HarmonyPostfix]
    [HarmonyPatch(nameof(RunManager.SetUpNewMultiplayer))]
    static void PostfixNewMultiplayer(RunState state)
    {
        FairIntelTracker.OnNewRunStarted(state);
    }

    [HarmonyPostfix]
    [HarmonyPatch(nameof(RunManager.SetUpSavedSingleplayer))]
    static void PostfixSavedSingleplayer(RunState state)
    {
        FairIntelTracker.EnsureSyncedWithActiveRun(state);
    }

    [HarmonyPostfix]
    [HarmonyPatch(nameof(RunManager.SetUpSavedMultiplayer))]
    static void PostfixSavedMultiplayer(RunState state)
    {
        FairIntelTracker.EnsureSyncedWithActiveRun(state);
    }

    [HarmonyPrefix]
    [HarmonyPatch(nameof(RunManager.LoadIntoLatestMapCoord))]
    static void PrefixLoadIntoLatestMapCoord(RunManager __instance)
    {
        FairIntelTracker.EnsureSyncedWithActiveRun(__instance?.DebugOnlyGetState());
    }

    [HarmonyPrefix]
    [HarmonyPriority(Priority.First)]
    [HarmonyPatch(nameof(RunManager.EnterMapPointInternal))]
    static void PrefixEnterMapPointInternal(RunManager __instance)
    {
        FairIntelTracker.EnsureSyncedWithActiveRun(__instance?.DebugOnlyGetState());
    }

    [HarmonyPostfix]
    [HarmonyPatch(nameof(RunManager.CleanUp))]
    static void PostfixCleanUp()
    {
        FairIntelTracker.OnRunCleanUp();
    }
}

[HarmonyPatch(typeof(CombatManager))]
public static class FairIntelCombatLifecyclePatches
{
    [HarmonyPostfix]
    [HarmonyPatch(nameof(CombatManager.SetUpCombat))]
    static void PostfixSetUpCombat(CombatState state)
    {
        FairIntelTracker.OnCombatSetUp(state);
    }

    [HarmonyPostfix]
    [HarmonyPatch(nameof(CombatManager.Reset))]
    static void PostfixReset()
    {
        FairIntelTracker.OnCombatEnd();
    }
}

[HarmonyPatch(typeof(SaveManager), nameof(SaveManager.SaveRun))]
public static class FairIntelSaveRunPatch
{
    [HarmonyPrefix]
    static void Prefix()
    {
        FairIntelTracker.OnSaveRun();
    }
}
