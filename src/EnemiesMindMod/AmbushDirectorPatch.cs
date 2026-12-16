using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Localization;
using MegaCrit.Sts2.Core.Map;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;

namespace EnemiesMind;

public sealed record AmbushBannerInfo(
    int SeenCards,
    int SeenRelics,
    string EncounterId,
    string OriginalEncounterName);

public sealed class PersistedAmbushState
{
    public int Version { get; set; } = 2;
    public string Seed { get; set; } = "";
    public int ActIndex { get; set; } = -1;
    public int LastTotalFloor { get; set; } = 0;
    public int AmbushesUsed { get; set; } = 0;
    public int LastAmbushNormalIdx { get; set; } = -100;
    public bool EliteAmbushUsedInRun { get; set; } = false;
    public int EliteAmbushActIndex { get; set; } = -1;
    public string ActiveAmbushRoomType { get; set; } = "";
    public int ActiveAmbushNormalIdx { get; set; } = -1;
    public string ActiveAmbushEncounterId { get; set; } = "";
}

/// <summary>
/// Unified Normal + `1x Elite Ambush / Run` ("Trump Card") Ambush Director (`ambush_v0_2_0.emw`,
/// with clean fallback to `ambush_v0_1_0.emw` where Elite Ambush is auto-disabled).
///
/// Hooks `RunManager.EnterMapPointInternal` via Harmony Prefix strictly BEFORE
/// `SaveManager.Instance.SaveRun(null)` and `CreateRoom(...)`:
///   - Gated on `saveGame == true && preFinishedRoom == null && (pointType == Monster || Elite)`.
///   - Gated on `!MultiplayerGuard.IsMultiplayer()` (0 Co-op desync).
///   - Gated on `ModConfig.AmbushEnabled && ModConfig.Mode != Off`.
///   - Normal Monster rooms: enforces `FairIntel >= 5C`, `Atas ↛ Bawah` (`!currentEnc.IsWeak`),
///     0 duplicates, 0 already-fought, 0 modded/unknown encounters, and balanced 3-tier quota &amp; cooldown.
///   - Elite rooms (`1x Elite Ambush / Run` Trump Card): disabled on Kasual (0) &amp; Multiplayer;
///     enabled on Normal (1) &amp; Hardcore (2); enforces `FairIntel >= 10C`, per-tier Act-scaled
///     margin floors (`Normal: 0.28 / 0.20 / 0.12`, `Hardcore: 0.22 / 0.14 / 0.08`), 0 duplicates,
///     0 Bosses, 0 already-fought Elites, exact 1-for-1 swap
///     `eliteEncounters[cur] &lt;-&gt; eliteEncounters[targetSlot]`, and immediate same-Act Normal quota
///     forfeit (no cross-Act debt: next Act resets Normal quota cleanly while preserving
///     `EliteAmbushUsedInRun = true` across Acts).
///   - Tracks `IsCurrentCombatAmbushed` across active Normal or Elite ambushed combats (including
///     Save &amp; Quit + Continue into that exact room) so 1-Ply Lookahead and GUI #9's `◆ AMBUSHED ◆`
///     badge stay synchronized and clear cleanly on combat end / run cleanup.
/// </summary>
[HarmonyPatch(typeof(RunManager), nameof(RunManager.EnterMapPointInternal))]
public static class AmbushDirectorPatch
{
    private const string StateVirtualPath = "user://mod_configs/enemiesmind_ambush_state.json";
    public const int NormalFairIntelMinCards = 5;
    public const int EliteFairIntelMinCards = 10;

    private static readonly Regex BbCodeRegex = new(@"\[[^\]]+\]", RegexOptions.Compiled);

    private static readonly FieldInfo? ActRoomsField =
        typeof(ActModel).GetField("_rooms", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly object Sync = new();
    private static PersistedAmbushState? _cachedState;
    private static AmbushBannerInfo? _pendingBanner;
    private static volatile bool _isCurrentCombatAmbushed;
    private static bool _combatEndedHooked;

    /// <summary>Optional path override for deterministic verification outside Godot runtime.</summary>
    public static string? StateFilePathOverride { get; set; }

    /// <summary>True while the currently active combat is an Ambushed Normal or Elite encounter.</summary>
    public static bool IsCurrentCombatAmbushed => _isCurrentCombatAmbushed;

    public static event Action? StateChanged;

    /// <summary>Canonical 41 Regular Normal encounters recognized by `ambush_v0_2_0.emw` &amp; `ambush_v0_1_0.emw`.</summary>
    private static readonly HashSet<string> KnownRegularEncounters = new(StringComparer.OrdinalIgnoreCase)
    {
        // Act 1 Overgrowth (12)
        "CUBEX_CONSTRUCT_NORMAL",
        "FLYCONID_NORMAL",
        "FOGMOG_NORMAL",
        "INKLETS_NORMAL",
        "MAWLER_NORMAL",
        "NIBBITS_NORMAL",
        "OVERGROWTH_CRAWLERS",
        "RUBY_RAIDERS_NORMAL",
        "SLIMES_NORMAL",
        "SLITHERING_STRANGLER_NORMAL",
        "SNAPPING_JAXFRUIT_NORMAL",
        "VINE_SHAMBLER_NORMAL",
        // Act 1 Underdocks (10)
        "CORPSE_SLUGS_NORMAL",
        "CULTISTS_NORMAL",
        "FOSSIL_STALKER_NORMAL",
        "GREMLIN_MERC_NORMAL",
        "HAUNTED_SHIP_NORMAL",
        "LIVING_FOG_NORMAL",
        "PUNCH_CONSTRUCT_NORMAL",
        "SEAPUNK_NORMAL",
        "SEWER_CLAM_NORMAL",
        "TWO_TAILED_RATS_NORMAL",
        // Act 2 Hive (10)
        "BOWLBUGS_NORMAL",
        "CHOMPERS_NORMAL",
        "EXOSKELETONS_NORMAL",
        "HUNTER_KILLER_NORMAL",
        "LOUSE_PROGENITOR_NORMAL",
        "MYTES_NORMAL",
        "OVICOPTER_NORMAL",
        "SLUMBERING_BEETLE_NORMAL",
        "SPINY_TOAD_NORMAL",
        "THE_OBSCURA_NORMAL",
        // Act 3 Glory (9)
        "AXEBOTS_NORMAL",
        "CONSTRUCT_MENAGERIE_NORMAL",
        "FABRICATOR_NORMAL",
        "FROG_KNIGHT_NORMAL",
        "GLOBE_HEAD_NORMAL",
        "OWL_MAGISTRATE_NORMAL",
        "SCROLLS_OF_BITING_NORMAL",
        "SLIMED_BERSERKER_NORMAL",
        "THE_LOST_AND_FORGOTTEN_NORMAL",
    };

    /// <summary>Canonical 12 Elite encounters recognized by `ambush_v0_2_0.emw` (EMAMB2).</summary>
    private static readonly HashSet<string> KnownEliteEncounters = new(StringComparer.OrdinalIgnoreCase)
    {
        // Act 1 Overgrowth (3)
        "BYGONE_EFFIGY_ELITE",
        "BYRDONIS_ELITE",
        "PHROG_PARASITE_ELITE",
        // Act 1 Underdocks (3)
        "PHANTASMAL_GARDENERS_ELITE",
        "SKULKING_COLONY_ELITE",
        "TERROR_EEL_ELITE",
        // Act 2 Hive (3)
        "DECIMILLIPEDE_ELITE",
        "ENTOMANCER_ELITE",
        "INFESTED_PRISMS_ELITE",
        // Act 3 Glory (3)
        "KNIGHTS_ELITE",
        "MECHA_KNIGHT_ELITE",
        "SOUL_NEXUS_ELITE",
    };

    public static void ClearPendingBanner()
    {
        lock (Sync)
        {
            _pendingBanner = null;
        }
    }

    public static AmbushBannerInfo? ConsumePendingBanner()
    {
        lock (Sync)
        {
            AmbushBannerInfo? info = _pendingBanner;
            _pendingBanner = null;
            return info;
        }
    }

    /// <summary>
    /// Synchronizes `IsCurrentCombatAmbushed` at `CombatManager.SetUpCombat`.
    /// Returns a non-null `AmbushBannerInfo` only for a freshly triggered Ambush combat.
    /// On Save &amp; Quit + Continue into the exact ambushed Normal or Elite room, restores
    /// `IsCurrentCombatAmbushed = true` silently without replaying the banner.
    /// </summary>
    public static AmbushBannerInfo? OnCombatSetUp(CombatState? combatState)
    {
        EnsureCombatEndedSubscribed();

        bool isMultiplayer = MultiplayerGuard.IsMultiplayer(combatState);
        AmbushBannerInfo? pending = ConsumePendingBanner();
        if (pending != null)
        {
            bool active = !isMultiplayer;
            SetCurrentCombatAmbushed(active);
            return active ? pending : null;
        }

        bool restored = false;
        if (!isMultiplayer && combatState != null)
        {
            try
            {
                EncounterModel? enc = combatState.Encounter;
                RunState? rs = RunManager.Instance?.DebugOnlyGetState();
                if (enc != null
                    && (enc.RoomType == RoomType.Monster || enc.RoomType == RoomType.Elite)
                    && rs != null
                    && rs.Act != null
                    && ActRoomsField?.GetValue(rs.Act) is RoomSet rooms)
                {
                    string seed = rs.Rng?.StringSeed ?? "0";
                    int actIdx0 = rs.CurrentActIndex;
                    bool isElite = enc.RoomType == RoomType.Elite;
                    int cur = isElite ? rooms.eliteEncountersVisited : rooms.normalEncountersVisited;
                    string roomTag = isElite ? "Elite" : "Monster";
                    string encId = NormalizeEncounterId(enc.Id?.Entry);
                    restored = CheckPersistedActiveAmbush(seed, actIdx0, cur, roomTag, encId);
                    if (restored)
                    {
                        EnemiesMindLog.Info(
                            $"Restored active AMBUSHED state on Continue (room={roomTag}, act={actIdx0 + 1}, slot={cur}, enc={encId}).");
                    }
                }
            }
            catch (Exception ex)
            {
                EnemiesMindLog.Warn($"Ambush active-room Continue check skipped: {ex.Message}");
            }
        }

        SetCurrentCombatAmbushed(restored);
        return null;
    }

    /// <summary>
    /// Pure-C# helper for verifying Save &amp; Quit / Continue active-ambush persistence.
    /// </summary>
    public static void RecordActiveAmbushForTest(
        string seed,
        int actIndex,
        int slotIdx,
        string encounterId,
        int ambushesUsed = 1,
        string roomType = "Monster",
        bool eliteAmbushUsedInRun = false,
        int totalFloor = 6)
    {
        bool isElite = string.Equals(roomType, "Elite", StringComparison.OrdinalIgnoreCase);
        lock (Sync)
        {
            _cachedState = new PersistedAmbushState
            {
                Version = 2,
                Seed = seed ?? "",
                ActIndex = actIndex,
                LastTotalFloor = Math.Max(0, totalFloor),
                AmbushesUsed = ambushesUsed,
                LastAmbushNormalIdx = isElite ? -100 : slotIdx,
                EliteAmbushUsedInRun = eliteAmbushUsedInRun || isElite,
                EliteAmbushActIndex = (eliteAmbushUsedInRun || isElite) ? actIndex : -1,
                ActiveAmbushRoomType = isElite ? "Elite" : "Monster",
                ActiveAmbushNormalIdx = slotIdx,
                ActiveAmbushEncounterId = NormalizeEncounterId(encounterId),
            };
            SaveStateLocked(_cachedState);
        }
        SetCurrentCombatAmbushed(true);
    }

    /// <summary>
    /// Pure-C# helper for verifying 1x Elite Ambush / Run Trump Card trigger, same-Act Normal
    /// quota forfeit, next-Act reset (no cross-Act debt), Save &amp; Quit persistence, and New Run reset.
    /// </summary>
    public static bool TryTriggerEliteAmbushForTest(
        string seed,
        int actIdx0,
        int totalFloor,
        int eliteSlotIdx,
        int currentNormalIdx,
        string encounterId,
        int difficultyTier,
        int seenUniqueCards,
        bool isMultiplayer,
        bool modelSupportsElite,
        int maxNormalQuotaForTier)
    {
        if (isMultiplayer || !modelSupportsElite || difficultyTier < 1 || seenUniqueCards < EliteFairIntelMinCards)
        {
            return false;
        }
        PersistedAmbushState state = GetOrSyncState(seed, actIdx0, currentNormalIdx, totalFloor);
        lock (Sync)
        {
            if (state.EliteAmbushUsedInRun)
            {
                return false;
            }
            state.EliteAmbushUsedInRun = true;
            state.EliteAmbushActIndex = actIdx0;
            // Same-Act Normal Quota Forfeit (zero cross-Act debt)
            state.AmbushesUsed = Math.Max(state.AmbushesUsed, maxNormalQuotaForTier);
            state.ActiveAmbushRoomType = "Elite";
            state.ActiveAmbushNormalIdx = eliteSlotIdx;
            state.ActiveAmbushEncounterId = NormalizeEncounterId(encounterId);
            state.LastTotalFloor = Math.Max(state.LastTotalFloor, totalFloor);
            SaveStateLocked(state);
        }
        SetCurrentCombatAmbushed(true);
        return true;
    }

    /// <summary>Pure-C# helper returning remaining Normal Ambush quota for the synced run/act state.</summary>
    public static int GetRemainingNormalQuotaForTest(
        string seed,
        int actIdx0,
        int currentNormalIdx,
        int totalFloor,
        int maxNormalQuotaForTier)
    {
        PersistedAmbushState state = GetOrSyncState(seed, actIdx0, currentNormalIdx, totalFloor);
        lock (Sync)
        {
            return Math.Max(0, maxNormalQuotaForTier - state.AmbushesUsed);
        }
    }

    /// <summary>Pure-C# helper returning whether the 1x Elite Trump Card is still available in this run.</summary>
    public static bool IsEliteTrumpAvailableForTest(
        string seed,
        int actIdx0,
        int currentNormalIdx,
        int totalFloor)
    {
        PersistedAmbushState state = GetOrSyncState(seed, actIdx0, currentNormalIdx, totalFloor);
        lock (Sync)
        {
            return !state.EliteAmbushUsedInRun;
        }
    }

    /// <summary>
    /// Pure-C# helper for verifying active-ambush restoration against persisted state.
    /// </summary>
    public static bool TrySyncActiveAmbushOnContinue(
        string seed,
        int actIndex,
        int currentSlotIdx,
        string roomType,
        string encounterId,
        bool isMultiplayer)
    {
        bool validType = string.Equals(roomType, "Monster", StringComparison.OrdinalIgnoreCase)
            || string.Equals(roomType, "Elite", StringComparison.OrdinalIgnoreCase);
        bool active = !isMultiplayer
            && validType
            && CheckPersistedActiveAmbush(seed, actIndex, currentSlotIdx, roomType, NormalizeEncounterId(encounterId));
        SetCurrentCombatAmbushed(active);
        return active;
    }

    /// <summary>
    /// Called when combat genuinely finishes (victory/defeat). Clears both in-memory
    /// `IsCurrentCombatAmbushed` and persisted active-room marker.
    /// </summary>
    public static void OnCombatEnded(bool clearPersistedActiveRoom = true)
    {
        lock (Sync)
        {
            _pendingBanner = null;
            if (clearPersistedActiveRoom)
            {
                _cachedState ??= LoadStateLocked();
                if (_cachedState.ActiveAmbushNormalIdx >= 0
                    || !string.IsNullOrEmpty(_cachedState.ActiveAmbushEncounterId)
                    || !string.IsNullOrEmpty(_cachedState.ActiveAmbushRoomType))
                {
                    _cachedState.ActiveAmbushRoomType = "";
                    _cachedState.ActiveAmbushNormalIdx = -1;
                    _cachedState.ActiveAmbushEncounterId = "";
                    SaveStateLocked(_cachedState);
                }
            }
        }
        SetCurrentCombatAmbushed(false);
    }

    /// <summary>
    /// Called on `CombatManager.Reset` (exiting room OR Save &amp; Quit mid-combat).
    /// Clears in-memory `IsCurrentCombatAmbushed` while preserving disk active-room marker
    /// so Save &amp; Quit + Continue can restore it if combat had not ended.
    /// </summary>
    public static void OnCombatReset()
    {
        SetCurrentCombatAmbushed(false);
    }

    /// <summary>
    /// Called on `RunManager.CleanUp` (Save &amp; Quit, exit to menu, or shutdown).
    /// Clears in-memory active combat state &amp; cached state so Continue cleanly reloads from disk.
    /// </summary>
    public static void OnRunCleanUp()
    {
        lock (Sync)
        {
            _pendingBanner = null;
            _cachedState = null;
        }
        SetCurrentCombatAmbushed(false);
    }

    /// <summary>
    /// Called on explicit New Run or same-seed lower-floor restart.
    /// Resets ALL run-scoped and act-scoped ambush state (including `EliteAmbushUsedInRun = false`)
    /// both in memory and atomically on disk.
    /// </summary>
    public static void OnRunReset(string? newSeed = null)
    {
        string normSeed = string.IsNullOrWhiteSpace(newSeed) ? "" : newSeed.Trim();
        lock (Sync)
        {
            _pendingBanner = null;
            if (string.IsNullOrEmpty(normSeed))
            {
                _cachedState = null;
                DeleteStateSafeLocked();
            }
            else
            {
                _cachedState = new PersistedAmbushState
                {
                    Version = 2,
                    Seed = normSeed,
                    ActIndex = 0,
                    LastTotalFloor = 0,
                    AmbushesUsed = 0,
                    LastAmbushNormalIdx = -100,
                    EliteAmbushUsedInRun = false,
                    EliteAmbushActIndex = -1,
                    ActiveAmbushRoomType = "",
                    ActiveAmbushNormalIdx = -1,
                    ActiveAmbushEncounterId = "",
                };
                SaveStateLocked(_cachedState);
            }
        }
        SetCurrentCombatAmbushed(false);
    }

    private static bool CheckPersistedActiveAmbush(
        string seed,
        int actIndex,
        int currentSlotIdx,
        string roomType,
        string encounterId)
    {
        if (string.IsNullOrEmpty(seed) || string.IsNullOrEmpty(encounterId) || currentSlotIdx < 0)
        {
            return false;
        }
        lock (Sync)
        {
            _cachedState ??= LoadStateLocked();
            string savedRoom = string.IsNullOrEmpty(_cachedState.ActiveAmbushRoomType)
                ? "Monster"
                : _cachedState.ActiveAmbushRoomType;
            return string.Equals(_cachedState.Seed, seed, StringComparison.Ordinal)
                && _cachedState.ActIndex == actIndex
                && string.Equals(savedRoom, roomType, StringComparison.OrdinalIgnoreCase)
                && _cachedState.ActiveAmbushNormalIdx == currentSlotIdx
                && string.Equals(_cachedState.ActiveAmbushEncounterId, encounterId, StringComparison.OrdinalIgnoreCase);
        }
    }

    private static void SetCurrentCombatAmbushed(bool active)
    {
        bool changed = _isCurrentCombatAmbushed != active;
        _isCurrentCombatAmbushed = active;
        if (changed)
        {
            NotifyStateChanged();
        }
    }

    private static void EnsureCombatEndedSubscribed()
    {
        if (_combatEndedHooked)
        {
            return;
        }
        try
        {
            CombatManager? cm = CombatManager.Instance;
            if (cm != null)
            {
                cm.CombatEnded += OnCombatManagerEnded;
                _combatEndedHooked = true;
            }
        }
        catch
        {
            // Ignore outside live runtime.
        }
    }

    private static void OnCombatManagerEnded(CombatRoom _)
    {
        OnCombatEnded(clearPersistedActiveRoom: true);
    }

    private static void NotifyStateChanged()
    {
        try
        {
            StateChanged?.Invoke();
        }
        catch
        {
            // Never throw from state notifications.
        }
    }

    [HarmonyPrefix]
    static void Prefix(
        RunManager __instance,
        int actFloor,
        MapPointType pointType,
        AbstractRoom? preFinishedRoom,
        bool saveGame)
    {
        try
        {
            // 1. Strict Save & Quit / Continue safety + room type gate (Normal Monster & Elite nodes ONLY).
            if (!saveGame || preFinishedRoom != null)
            {
                return;
            }
            bool isMonsterNode = pointType == MapPointType.Monster;
            bool isEliteNode = pointType == MapPointType.Elite;
            if (!isMonsterNode && !isEliteNode)
            {
                return;
            }

            // 2. Mode, Ambush toggle, Multiplayer & Native availability gates.
            if (ModConfig.Mode == EnemiesMindMode.Off || !ModConfig.AmbushEnabled)
            {
                return;
            }
            if (MultiplayerGuard.IsMultiplayer())
            {
                return;
            }
            if (!NativeBridge.Instance.IsAmbushReady)
            {
                return;
            }

            RunState? runState = __instance.DebugOnlyGetState();
            if (runState == null || runState.Act == null)
            {
                return;
            }
            if (ActRoomsField?.GetValue(runState.Act) is not RoomSet rooms)
            {
                return;
            }

            if (isMonsterNode)
            {
                TryHandleNormalAmbush(runState, rooms, actFloor);
            }
            else if (isEliteNode)
            {
                TryHandleEliteAmbush(runState, rooms, actFloor);
            }
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"AmbushDirectorPatch bypassed safely: {ex.Message}");
        }
    }

    private static void TryHandleNormalAmbush(RunState runState, RoomSet rooms, int actFloor)
    {
        // FairIntel >= 5C minimum evidence gate.
        int seenUniqueCards = FairIntelTracker.UniqueCardsCount;
        if (seenUniqueCards < NormalFairIntelMinCards)
        {
            return;
        }

        List<EncounterModel> normals = rooms.normalEncounters;
        int cur = rooms.normalEncountersVisited;
        if (normals == null || normals.Count == 0 || cur < 0 || cur >= normals.Count)
        {
            return;
        }

        // Strict Atas ↛ Bawah guard: never ambush Weak starter floors, non-Monster, or modded encounters.
        EncounterModel? currentEnc = normals[cur];
        if (currentEnc == null || currentEnc.IsWeak || currentEnc.RoomType != RoomType.Monster)
        {
            return;
        }
        string defaultId = NormalizeEncounterId(currentEnc.Id?.Entry);
        if (string.IsNullOrEmpty(defaultId) || !KnownRegularEncounters.Contains(defaultId))
        {
            return;
        }

        // 3-tier Quota & Cooldown enforcement (persisted across Save & Quit / Continue).
        string seed = runState.Rng?.StringSeed ?? "0";
        int actIdx0 = runState.CurrentActIndex;
        int totalFloor = Math.Max(1, runState.TotalFloor + 1);
        int maxQuota = ModConfig.AmbushQuotaPerAct;
        int minGap = ModConfig.AmbushCooldownNormalCombats + 1; // Kasual=3, Normal=3, Hardcore=2

        PersistedAmbushState state = GetOrSyncState(seed, actIdx0, cur, totalFloor);
        int quotaRem = maxQuota - state.AmbushesUsed;
        if (quotaRem <= 0)
        {
            return;
        }
        if (state.LastAmbushNormalIdx >= 0 && (cur - state.LastAmbushNormalIdx) < minGap)
        {
            return;
        }

        // Build deduplicated future candidates strictly in `normalEncounters[cur + 1 .. N - 1]`.
        var alreadyFought = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { defaultId };
        for (int i = 0; i < cur; i++)
        {
            string prevId = NormalizeEncounterId(normals[i]?.Id?.Entry);
            if (!string.IsNullOrEmpty(prevId))
            {
                alreadyFought.Add(prevId);
            }
        }

        var seenCandIds = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var candidateObjs = new List<Dictionary<string, object?>>();
        var candidateSlotToId = new Dictionary<int, string>();

        for (int slot = cur + 1; slot < normals.Count; slot++)
        {
            EncounterModel? cand = normals[slot];
            if (cand == null || cand.IsWeak || cand.RoomType != RoomType.Monster)
            {
                continue;
            }
            string cid = NormalizeEncounterId(cand.Id?.Entry);
            if (string.IsNullOrEmpty(cid)
                || !KnownRegularEncounters.Contains(cid)
                || alreadyFought.Contains(cid)
                || !seenCandIds.Add(cid))
            {
                continue;
            }
            candidateObjs.Add(new Dictionary<string, object?>
            {
                ["slot"] = slot,
                ["encounter_id"] = cid,
            });
            candidateSlotToId[slot] = cid;
        }

        if (candidateObjs.Count == 0)
        {
            return;
        }

        bool eliteTrumpAvail = !state.EliteAmbushUsedInRun
            && ModConfig.EliteAmbushEnabledForTier
            && NativeBridge.Instance.IsEliteAmbushReady;

        Dictionary<string, object?> payload = BuildAmbushPayload(
            runState: runState,
            actIdx0: actIdx0,
            actFloor: actFloor,
            totalFloor: totalFloor,
            seed: seed,
            roomKind: 0,
            quotaRem: quotaRem,
            maxQuota: maxQuota,
            combatsDoneThisAct: cur,
            eliteTrumpAvail: eliteTrumpAvail,
            marginMin: ModConfig.AmbushMarginMin,
            tauHoldScale: ModConfig.AmbushTauHoldScale,
            defaultId: defaultId,
            candidateObjs: candidateObjs);

        AmbushDecideResponse? resp = NativeBridge.Instance.DecideAmbush(payload);
        if (resp == null || !resp.ShouldAmbush)
        {
            return;
        }

        int targetSlot = resp.TargetSlot;
        if (targetSlot <= cur || targetSlot >= normals.Count)
        {
            return;
        }
        if (!candidateSlotToId.TryGetValue(targetSlot, out string? expectedId))
        {
            return;
        }
        EncounterModel? targetEnc = normals[targetSlot];
        if (targetEnc == null || targetEnc.IsWeak || targetEnc.RoomType != RoomType.Monster)
        {
            return;
        }
        string actualTargetId = NormalizeEncounterId(targetEnc.Id?.Entry);
        if (!string.Equals(actualTargetId, expectedId, StringComparison.OrdinalIgnoreCase))
        {
            return;
        }

        string originalEncounterName = ResolveEncounterDisplayName(currentEnc, defaultId);
        (normals[cur], normals[targetSlot]) = (normals[targetSlot], normals[cur]);

        int newUsed;
        lock (Sync)
        {
            state.AmbushesUsed++;
            state.LastAmbushNormalIdx = cur;
            state.ActiveAmbushRoomType = "Monster";
            state.ActiveAmbushNormalIdx = cur;
            state.ActiveAmbushEncounterId = actualTargetId;
            state.LastTotalFloor = Math.Max(state.LastTotalFloor, totalFloor);
            newUsed = state.AmbushesUsed;
            SaveStateLocked(state);
            _pendingBanner = new AmbushBannerInfo(
                SeenCards: seenUniqueCards,
                SeenRelics: FairIntelTracker.UniqueRelicsCount,
                EncounterId: actualTargetId,
                OriginalEncounterName: originalEncounterName);
        }

        EnemiesMindLog.Info(
            $"AMBUSH! Swapped normal slot {cur} ({defaultId} [{originalEncounterName}]) <-> slot {targetSlot} ({actualTargetId}) | " +
            $"adv={resp.Advantage:0.000}, tau={resp.TauHold:0.000}, tier={ModConfig.DifficultyTier}, " +
            $"quota={newUsed}/{maxQuota}, {resp.LatencyMs:0.00} ms");
    }

    private static void TryHandleEliteAmbush(RunState runState, RoomSet rooms, int actFloor)
    {
        // 1. 1x Elite Ambush / Run ("Trump Card") eligibility gates:
        //    Disabled on Kasual (0) & when EMAMB2 is unavailable (e.g., ambush_v0_1_0.emw fallback).
        if (!ModConfig.EliteAmbushEnabledForTier || !NativeBridge.Instance.IsEliteAmbushReady)
        {
            return;
        }

        // Anti-premature-firing FairIntel >= 10C gate.
        int seenUniqueCards = FairIntelTracker.UniqueCardsCount;
        if (seenUniqueCards < EliteFairIntelMinCards)
        {
            return;
        }

        List<EncounterModel> elites = rooms.eliteEncounters;
        int cur = rooms.eliteEncountersVisited;
        if (elites == null || elites.Count == 0 || cur < 0 || cur >= elites.Count)
        {
            return;
        }

        // Strictly Elite encounters only (zero Bosses, zero modded/unknown Elites).
        EncounterModel? currentEnc = elites[cur];
        if (currentEnc == null || currentEnc.RoomType != RoomType.Elite)
        {
            return;
        }
        string defaultId = NormalizeEncounterId(currentEnc.Id?.Entry);
        if (string.IsNullOrEmpty(defaultId) || !KnownEliteEncounters.Contains(defaultId))
        {
            return;
        }

        string seed = runState.Rng?.StringSeed ?? "0";
        int actIdx0 = runState.CurrentActIndex;
        int actIndex1 = Math.Clamp(actIdx0 + 1, 1, 3);
        int totalFloor = Math.Max(1, runState.TotalFloor + 1);
        int maxQuota = ModConfig.AmbushQuotaPerAct;
        int normalCur = rooms.normalEncountersVisited;

        PersistedAmbushState state = GetOrSyncState(seed, actIdx0, normalCur, totalFloor);
        if (state.EliteAmbushUsedInRun)
        {
            return;
        }

        // Build deduplicated un-fought Elite candidates strictly in `eliteEncounters[cur + 1 .. N - 1]`.
        var alreadyFought = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { defaultId };
        for (int i = 0; i < cur; i++)
        {
            string prevId = NormalizeEncounterId(elites[i]?.Id?.Entry);
            if (!string.IsNullOrEmpty(prevId))
            {
                alreadyFought.Add(prevId);
            }
        }

        var seenCandIds = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var candidateObjs = new List<Dictionary<string, object?>>();
        var candidateSlotToId = new Dictionary<int, string>();

        for (int slot = cur + 1; slot < elites.Count; slot++)
        {
            EncounterModel? cand = elites[slot];
            if (cand == null || cand.RoomType != RoomType.Elite)
            {
                continue;
            }
            string cid = NormalizeEncounterId(cand.Id?.Entry);
            if (string.IsNullOrEmpty(cid)
                || !KnownEliteEncounters.Contains(cid)
                || alreadyFought.Contains(cid)
                || !seenCandIds.Add(cid))
            {
                continue;
            }
            candidateObjs.Add(new Dictionary<string, object?>
            {
                ["slot"] = slot,
                ["encounter_id"] = cid,
            });
            candidateSlotToId[slot] = cid;
        }

        if (candidateObjs.Count == 0)
        {
            return;
        }

        int quotaRem = Math.Max(0, maxQuota - state.AmbushesUsed);
        double eliteMarginMin = ModConfig.EliteAmbushMarginMinForAct(actIndex1, ModConfig.DifficultyTier);

        Dictionary<string, object?> payload = BuildAmbushPayload(
            runState: runState,
            actIdx0: actIdx0,
            actFloor: actFloor,
            totalFloor: totalFloor,
            seed: seed,
            roomKind: 1,
            quotaRem: quotaRem,
            maxQuota: maxQuota,
            combatsDoneThisAct: normalCur,
            eliteTrumpAvail: true,
            marginMin: eliteMarginMin,
            tauHoldScale: ModConfig.EliteAmbushTauHoldScale,
            defaultId: defaultId,
            candidateObjs: candidateObjs);

        AmbushDecideResponse? resp = NativeBridge.Instance.DecideAmbush(payload);
        if (resp == null || !resp.ShouldAmbush)
        {
            return;
        }

        int targetSlot = resp.TargetSlot;
        if (targetSlot <= cur || targetSlot >= elites.Count)
        {
            return;
        }
        if (!candidateSlotToId.TryGetValue(targetSlot, out string? expectedId))
        {
            return;
        }
        EncounterModel? targetEnc = elites[targetSlot];
        if (targetEnc == null || targetEnc.RoomType != RoomType.Elite)
        {
            return;
        }
        string actualTargetId = NormalizeEncounterId(targetEnc.Id?.Entry);
        if (!string.Equals(actualTargetId, expectedId, StringComparison.OrdinalIgnoreCase))
        {
            return;
        }

        // Exact 1-for-1 swap in RoomSet.eliteEncounters BEFORE SaveRun(null) & CreateRoom(...)
        string originalEncounterName = ResolveEncounterDisplayName(currentEnc, defaultId);
        (elites[cur], elites[targetSlot]) = (elites[targetSlot], elites[cur]);

        lock (Sync)
        {
            state.EliteAmbushUsedInRun = true;
            state.EliteAmbushActIndex = actIdx0;
            // Same-Act Normal Quota Forfeit (zero cross-Act debt: next Act resets cleanly)
            state.AmbushesUsed = Math.Max(state.AmbushesUsed, maxQuota);
            state.ActiveAmbushRoomType = "Elite";
            state.ActiveAmbushNormalIdx = cur;
            state.ActiveAmbushEncounterId = actualTargetId;
            state.LastTotalFloor = Math.Max(state.LastTotalFloor, totalFloor);
            SaveStateLocked(state);
            _pendingBanner = new AmbushBannerInfo(
                SeenCards: seenUniqueCards,
                SeenRelics: FairIntelTracker.UniqueRelicsCount,
                EncounterId: actualTargetId,
                OriginalEncounterName: originalEncounterName);
        }

        EnemiesMindLog.Info(
            $"ELITE AMBUSH! (1x/Run Trump Card) Swapped elite slot {cur} ({defaultId} [{originalEncounterName}]) <-> slot {targetSlot} ({actualTargetId}) | " +
            $"adv={resp.Advantage:0.000}, tau={resp.TauHold:0.000}, act={actIndex1}, tier={ModConfig.DifficultyTier}, " +
            $"same-act Normal quota forfeited, {resp.LatencyMs:0.00} ms");
    }

    private static Dictionary<string, object?> BuildAmbushPayload(
        RunState runState,
        int actIdx0,
        int actFloor,
        int totalFloor,
        string seed,
        int roomKind,
        int quotaRem,
        int maxQuota,
        int combatsDoneThisAct,
        bool eliteTrumpAvail,
        double marginMin,
        double tauHoldScale,
        string defaultId,
        List<Dictionary<string, object?>> candidateObjs)
    {
        Player? player = FairIntelTracker.ResolveLocalPlayer(null);
        int actIndex1 = Math.Clamp(actIdx0 + 1, 1, 3);
        int hp = player?.Creature?.CurrentHp ?? 50;
        int maxHp = Math.Max(1, player?.Creature?.MaxHp ?? 80);
        int nPotions = 0;
        int maxPotions = 3;
        if (player?.PotionSlots != null)
        {
            maxPotions = Math.Max(1, player.PotionSlots.Count);
            foreach (PotionModel? pot in player.PotionSlots)
            {
                if (pot != null)
                {
                    nPotions++;
                }
            }
        }
        string charEntry = player?.Character?.Id?.Entry ?? "IRONCLAD";
        double estNormRem = EstimateRemainingRoomsByType(runState, actIndex1, actFloor, MapPointType.Monster);
        double estEliteRem = EstimateRemainingRoomsByType(runState, actIndex1, actFloor, MapPointType.Elite);

        return new Dictionary<string, object?>
        {
            ["character"] = charEntry,
            ["room_kind"] = roomKind,
            ["act_index"] = actIndex1,
            ["act_floor"] = actFloor,
            ["total_floor"] = totalFloor,
            ["hp"] = hp,
            ["max_hp"] = maxHp,
            ["n_potions"] = nPotions,
            ["max_potions"] = maxPotions,
            ["quota_rem"] = quotaRem,
            ["max_quota"] = maxQuota,
            ["est_normal_floors_rem"] = estNormRem,
            ["est_elite_floors_rem"] = estEliteRem,
            ["elite_trump_avail"] = eliteTrumpAvail,
            ["ascension"] = runState.AscensionLevel,
            ["combats_done_this_act"] = combatsDoneThisAct,
            ["normal_combats_done"] = combatsDoneThisAct,
            ["run_seed"] = seed,
            ["difficulty_tier"] = ModConfig.DifficultyTier,
            ["margin_min"] = marginMin,
            ["tau_hold_scale"] = tauHoldScale,
            ["default_encounter_id"] = defaultId,
            ["candidates"] = candidateObjs,
            ["fair_intel"] = FairIntelTracker.BuildPayload(),
        };
    }

    /// <summary>
    /// Exact DAG average of remaining rooms of `targetType` strictly AFTER
    /// `runState.CurrentMapPoint` (matching `ambush_common_v0_2_0.py::estimate_remaining_rooms_by_type`).
    /// </summary>
    private static double EstimateRemainingRoomsByType(
        RunState runState,
        int actIndex1,
        int actFloor,
        MapPointType targetType)
    {
        try
        {
            MapPoint? curPoint = runState.CurrentMapPoint;
            if (curPoint != null && curPoint.Children != null && curPoint.Children.Count > 0)
            {
                var memo = new Dictionary<MapPoint, double>();
                var visiting = new HashSet<MapPoint>();
                return ExpectedRoomsFrom(curPoint, targetType, includeSelf: false, memo, visiting);
            }
        }
        catch
        {
            // Fallback below.
        }

        double baseRooms = actIndex1 switch
        {
            1 => 15.0,
            2 => 14.0,
            3 => 13.0,
            _ => 14.0,
        };
        double fallbackRate = targetType == MapPointType.Elite ? 0.16 : 0.45;
        return Math.Max(0.0, (baseRooms - 1.0 - actFloor) * fallbackRate);
    }

    private static double ExpectedRoomsFrom(
        MapPoint node,
        MapPointType targetType,
        bool includeSelf,
        Dictionary<MapPoint, double> memo,
        HashSet<MapPoint> visiting)
    {
        if (includeSelf && memo.TryGetValue(node, out double cached))
        {
            return cached;
        }
        if (!visiting.Add(node))
        {
            return 0.0;
        }

        double childAvg = 0.0;
        if (node.Children != null && node.Children.Count > 0)
        {
            double sum = 0.0;
            int cnt = 0;
            foreach (MapPoint child in node.Children)
            {
                if (child != null)
                {
                    sum += ExpectedRoomsFrom(child, targetType, includeSelf: true, memo, visiting);
                    cnt++;
                }
            }
            if (cnt > 0)
            {
                childAvg = sum / cnt;
            }
        }

        visiting.Remove(node);
        double selfVal = node.PointType == targetType ? 1.0 : 0.0;
        if (includeSelf)
        {
            double val = selfVal + childAvg;
            memo[node] = val;
            return val;
        }
        return childAvg;
    }

    private static PersistedAmbushState GetOrSyncState(
        string seed,
        int actIndex,
        int currentNormalIdx,
        int totalFloor)
    {
        lock (Sync)
        {
            _cachedState ??= LoadStateLocked();
            bool sameSeed = string.Equals(_cachedState.Seed, seed, StringComparison.Ordinal);
            bool lowerAct = actIndex < _cachedState.ActIndex;
            bool lowerFloor = totalFloor > 0 && _cachedState.LastTotalFloor > 0 && totalFloor < _cachedState.LastTotalFloor;
            bool lowerNormalInSameAct = _cachedState.ActIndex == actIndex
                && _cachedState.LastAmbushNormalIdx >= 0
                && currentNormalIdx < _cachedState.LastAmbushNormalIdx;

            if (!sameSeed || lowerAct || lowerFloor || lowerNormalInSameAct)
            {
                // Different seed OR restarted same seed at an earlier Act/Floor -> full clean reset.
                _cachedState = new PersistedAmbushState
                {
                    Version = 2,
                    Seed = seed,
                    ActIndex = actIndex,
                    LastTotalFloor = Math.Max(0, totalFloor),
                    AmbushesUsed = 0,
                    LastAmbushNormalIdx = -100,
                    EliteAmbushUsedInRun = false,
                    EliteAmbushActIndex = -1,
                    ActiveAmbushRoomType = "",
                    ActiveAmbushNormalIdx = -1,
                    ActiveAmbushEncounterId = "",
                };
                SaveStateLocked(_cachedState);
            }
            else if (actIndex > _cachedState.ActIndex)
            {
                // Advanced to next Act in the SAME run:
                // Reset per-Act Normal Ambush quota/cooldown cleanly (NO cross-Act debt),
                // while preserving run-wide `EliteAmbushUsedInRun`!
                _cachedState.ActIndex = actIndex;
                _cachedState.LastTotalFloor = Math.Max(_cachedState.LastTotalFloor, totalFloor);
                _cachedState.AmbushesUsed = 0;
                _cachedState.LastAmbushNormalIdx = -100;
                _cachedState.ActiveAmbushRoomType = "";
                _cachedState.ActiveAmbushNormalIdx = -1;
                _cachedState.ActiveAmbushEncounterId = "";
                SaveStateLocked(_cachedState);
            }
            else if (totalFloor > _cachedState.LastTotalFloor)
            {
                _cachedState.LastTotalFloor = totalFloor;
            }

            return _cachedState;
        }
    }

    private static PersistedAmbushState LoadStateLocked()
    {
        try
        {
            string path = ResolveStatePath();
            if (File.Exists(path))
            {
                string json = File.ReadAllText(path);
                PersistedAmbushState? loaded = JsonSerializer.Deserialize<PersistedAmbushState>(json);
                if (loaded != null)
                {
                    return loaded;
                }
            }
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Ambush state load failed (using fresh state): {ex.Message}");
        }
        return new PersistedAmbushState();
    }

    private static void SaveStateLocked(PersistedAmbushState state)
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
            string json = JsonSerializer.Serialize(state, new JsonSerializerOptions { WriteIndented = true });
            tmpPath = path + ".tmp." + System.Environment.ProcessId;
            File.WriteAllText(tmpPath, json);
            File.Move(tmpPath, path, overwrite: true);
            tmpPath = null;
        }
        catch (Exception ex)
        {
            if (string.IsNullOrEmpty(StateFilePathOverride))
            {
                EnemiesMindLog.Warn($"Ambush state save failed: {ex.Message}");
            }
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
                    // Ignore temp cleanup failure.
                }
            }
        }
    }

    private static void DeleteStateSafeLocked()
    {
        try
        {
            string path = ResolveStatePath();
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch
        {
            // Ignore cleanup failure.
        }
    }

    private static string ResolveStatePath()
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
        return Path.Combine(appData, "SlayTheSpire2", "mod_configs", "enemiesmind_ambush_state.json");
    }

    public static string ResolveEncounterDisplayName(EncounterModel? enc, string fallbackNormalizedId)
    {
        try
        {
            LocString? title = enc?.Title;
            if (title != null && title.Exists())
            {
                string raw = title.GetFormattedText();
                if (!string.IsNullOrWhiteSpace(raw))
                {
                    string clean = BbCodeRegex.Replace(raw, "").Trim();
                    if (!string.IsNullOrWhiteSpace(clean)
                        && !clean.EndsWith(".title", StringComparison.OrdinalIgnoreCase))
                    {
                        return clean;
                    }
                }
            }
        }
        catch
        {
            // Fall back to clean Title Case formatting below.
        }
        return FormatEncounterIdDisplayName(fallbackNormalizedId);
    }

    public static string FormatEncounterIdDisplayName(string? rawId)
    {
        string norm = NormalizeEncounterId(rawId);
        if (string.IsNullOrEmpty(norm))
        {
            return "Unknown Encounter";
        }
        string[] suffixes = { "_NORMAL", "_WEAK", "_ELITE", "_BOSS" };
        foreach (string suffix in suffixes)
        {
            if (norm.EndsWith(suffix, StringComparison.Ordinal) && norm.Length > suffix.Length)
            {
                norm = norm[..^suffix.Length];
                break;
            }
        }
        string[] parts = norm.Split('_', StringSplitOptions.RemoveEmptyEntries);
        if (parts.Length == 0)
        {
            return "Unknown Encounter";
        }
        var sb = new StringBuilder(norm.Length + 4);
        for (int i = 0; i < parts.Length; i++)
        {
            if (i > 0) sb.Append(' ');
            string p = parts[i].ToLowerInvariant();
            sb.Append(char.ToUpper(p[0], CultureInfo.InvariantCulture));
            if (p.Length > 1)
            {
                sb.Append(p.AsSpan(1));
            }
        }
        return sb.ToString();
    }

    private static string NormalizeEncounterId(string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
        {
            return "";
        }
        string u = raw.Trim().ToUpperInvariant();
        return u.StartsWith("ENCOUNTER.", StringComparison.Ordinal) ? u.Substring("ENCOUNTER.".Length) : u;
    }
}

[HarmonyPatch(typeof(CombatRoom), nameof(CombatRoom.OnCombatEnded))]
public static class AmbushCombatRoomEndedPatch
{
    [HarmonyPostfix]
    static void Postfix()
    {
        try
        {
            AmbushDirectorPatch.OnCombatEnded(clearPersistedActiveRoom: true);
        }
        catch
        {
            // Never disrupt combat end teardown.
        }
    }
}
