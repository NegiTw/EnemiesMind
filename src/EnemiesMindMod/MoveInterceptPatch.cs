using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Text;
using HarmonyLib;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Entities.Creatures;
using MegaCrit.Sts2.Core.MonsterMoves;
using MegaCrit.Sts2.Core.MonsterMoves.Intents;
using MegaCrit.Sts2.Core.MonsterMoves.MonsterMoveStateMachine;
using MegaCrit.Sts2.Core.Random;

namespace EnemiesMind;

/// <summary>
/// Per-RandomBranchState weighted Fair Cycle-Bag runtime cursor:
///   - Quantizes Vanilla positive branch weights into minimal integer slot budgets so
///     rare deadly attacks (e.g. Fogmog 0.4/0.6, TwoTailedRat 1/12 vs 0.75) are never
///     over-represented and `CanRepeatForever` / `CanRepeatXTimes` moves cannot be spammed.
///   - Enforces Cross-Cycle Anti-Back-to-Back Guard on refill whenever &gt;= 2 other
///     legal moves exist.
/// </summary>
internal sealed class RandomBranchBagRuntime
{
    public int[] FullCounts = Array.Empty<int>();
    public int[] RemainingCounts = Array.Empty<int>();
    public string WeightSignature = "";
    public int LastBranchIdx = -1;
    public string? LastMoveFamily;
}

/// <summary>
/// Per-monster Fair Cycle-Bag runtime state:
///   - Tracks remaining unspent block bitmask per phase.
///   - Enforces atomic multi-move linked blocks (e.g. `SPIKEN_MOVE -> SPIKE_SPIT_MOVE`,
///     `LASER_MOVE -> RECHARGE_MOVE`) deterministically without querying the AI mid-block.
///   - Enforces Cross-Cycle Anti-Back-to-Back Guard (with canonical move-family check)
///     on bag refill whenever &gt;= 2 other legal moves exist.
///   - Tracks weighted Fair Cycle-Bags for native `RandomBranchState` monsters.
/// </summary>
internal sealed class CycleBagRuntime
{
    public int ActivePhaseIdx = -1;
    public int RemainingMask;
    public int LastBlockIdx = -1;
    public string? LastBlockFamily;

    // Active multi-move atomic block continuation
    public int ActiveBlockPhaseIdx = -1;
    public int ActiveBlockIdx = -1;
    public int ActiveBlockStepIdx = -1;

    // Weighted Fair Cycle-Bags for native RandomBranchState nodes keyed by RandomBranchState.Id
    public readonly Dictionary<string, RandomBranchBagRuntime> BranchBags = new(StringComparer.Ordinal);
}

internal sealed record CandidateOption(
    string Source,
    string CanonicalMoveId,
    MoveState TargetMove,
    float Weight,
    int PhaseIdx,
    int BlockIdx,
    bool Refilled,
    int RemainingMaskAfter);

/// <summary>
/// Pure, game-independent fairness helpers shared between live Harmony patching and
/// deterministic verification checks (zero per-monster hardcoded overrides).
/// </summary>
public static class CycleBagFairnessRules
{
    /// <summary>
    /// Extracts the canonical move family by normalizing the move ID and stripping trailing
    /// duplicate-variant numbering (e.g. `ZOOM_MOVE` / `ZOOM_MOVE_2` -> `ZOOM`,
    /// `SLASH` / `SLASH2` -> `SLASH`, `SWING_1` / `SWING_2` -> `SWING`).
    /// </summary>
    public static string CanonicalMoveFamily(string? moveId)
    {
        string norm = CycleBagData.NormalizeMoveId(moveId);
        if (norm.Length <= 2)
        {
            return norm;
        }
        int end = norm.Length;
        while (end > 0 && char.IsDigit(norm[end - 1]))
        {
            end--;
        }
        if (end < norm.Length)
        {
            int trimmed = end;
            while (trimmed > 0 && norm[trimmed - 1] == '_')
            {
                trimmed--;
            }
            if (trimmed >= 2)
            {
                return norm[..trimmed];
            }
        }
        return norm;
    }

    /// <summary>
    /// Quantizes positive Vanilla branch weights into minimal coprime integer bag slot counts
    /// (capped at `maxTotalSlots`) so relative Vanilla probabilities are faithfully preserved.
    /// Zero or negative weights receive 0 slots.
    /// </summary>
    public static int[] QuantizeRelativeWeights(IReadOnlyList<float> weights, int maxTotalSlots = 16)
    {
        int n = weights.Count;
        int[] counts = new int[n];
        if (n == 0)
        {
            return counts;
        }

        float minPos = float.PositiveInfinity;
        int positiveCount = 0;
        for (int i = 0; i < n; i++)
        {
            float w = weights[i];
            if (w > 1e-6f && !float.IsNaN(w) && !float.IsInfinity(w))
            {
                positiveCount++;
                if (w < minPos)
                {
                    minPos = w;
                }
            }
        }
        if (positiveCount == 0)
        {
            return counts;
        }

        float[] ratios = new float[n];
        for (int i = 0; i < n; i++)
        {
            float w = weights[i];
            ratios[i] = (w > 1e-6f && !float.IsNaN(w) && !float.IsInfinity(w)) ? (w / minPos) : 0f;
        }

        // Find smallest integer multiplier S in 1..5 that best represents ratios as exact integers.
        int bestScale = 1;
        float bestErr = float.PositiveInfinity;
        for (int s = 1; s <= 5; s++)
        {
            float maxErr = 0f;
            int total = 0;
            for (int i = 0; i < n; i++)
            {
                if (ratios[i] <= 0f) continue;
                float scaled = ratios[i] * s;
                int rounded = Math.Max(1, (int)Math.Round(scaled));
                total += rounded;
                float err = Math.Abs(scaled - rounded) / Math.Max(1f, scaled);
                if (err > maxErr) maxErr = err;
            }
            if (total <= maxTotalSlots && maxErr + 1e-4f < bestErr)
            {
                bestErr = maxErr;
                bestScale = s;
                if (bestErr < 0.02f)
                {
                    break;
                }
            }
        }

        int sum = 0;
        for (int i = 0; i < n; i++)
        {
            if (ratios[i] <= 0f)
            {
                counts[i] = 0;
                continue;
            }
            counts[i] = Math.Max(1, (int)Math.Round(ratios[i] * bestScale));
            sum += counts[i];
        }

        // Cap extreme total slot counts proportionally while keeping at least 1 slot per positive weight.
        if (sum > maxTotalSlots && maxTotalSlots >= positiveCount)
        {
            float compress = maxTotalSlots / (float)sum;
            for (int i = 0; i < n; i++)
            {
                if (counts[i] > 0)
                {
                    counts[i] = Math.Max(1, (int)Math.Round(counts[i] * compress));
                }
            }
        }

        // Reduce by GCD so bag cycles stay as tight and faithful as possible.
        int g = 0;
        for (int i = 0; i < n; i++)
        {
            if (counts[i] > 0)
            {
                g = g == 0 ? counts[i] : Gcd(g, counts[i]);
            }
        }
        if (g > 1)
        {
            for (int i = 0; i < n; i++)
            {
                counts[i] /= g;
            }
        }

        return counts;
    }

    /// <summary>
    /// Cross-Cycle Anti-Back-to-Back Guard:
    /// When refilling a bag, excludes the immediately preceding move (and its canonical
    /// numbered twin family when &gt;= 2 other legal moves remain) from Turn 1 of the new cycle
    /// whenever &gt;= 2 other legal moves exist in the refilled bag.
    /// </summary>
    public static List<T> ApplyCrossCycleGuard<T>(
        IReadOnlyList<T> refilledCandidates,
        int lastIndex,
        string? lastFamily,
        Func<T, int> getIndex,
        Func<T, string> getFamily)
    {
        if (refilledCandidates.Count <= 2)
        {
            // Fewer than 2 other legal moves exist if any move is excluded.
            return new List<T>(refilledCandidates);
        }

        // 1. Prefer excluding the entire canonical numbered twin family (e.g. ZOOM_MOVE / ZOOM_MOVE_2)
        //    if at least 2 other legal moves remain.
        if (!string.IsNullOrEmpty(lastFamily))
        {
            var withoutFamily = new List<T>(refilledCandidates.Count);
            for (int i = 0; i < refilledCandidates.Count; i++)
            {
                T item = refilledCandidates[i];
                if (!string.Equals(getFamily(item), lastFamily, StringComparison.Ordinal))
                {
                    withoutFamily.Add(item);
                }
            }
            if (withoutFamily.Count >= 2)
            {
                return withoutFamily;
            }
        }

        // 2. Fall back to excluding only the exact last index if at least 2 other legal moves remain.
        if (lastIndex >= 0)
        {
            var withoutExact = new List<T>(refilledCandidates.Count);
            for (int i = 0; i < refilledCandidates.Count; i++)
            {
                T item = refilledCandidates[i];
                if (getIndex(item) != lastIndex)
                {
                    withoutExact.Add(item);
                }
            }
            if (withoutExact.Count >= 2)
            {
                return withoutExact;
            }
        }

        return new List<T>(refilledCandidates);
    }

    private static int Gcd(int a, int b)
    {
        a = Math.Abs(a);
        b = Math.Abs(b);
        while (b != 0)
        {
            int t = a % b;
            a = b;
            b = t;
        }
        return a;
    }
}

[HarmonyPatch(typeof(MonsterMoveStateMachine), nameof(MonsterMoveStateMachine.RollMove))]
public static class MoveInterceptPatch
{
    private static readonly FieldInfo? CurrentStateField =
        typeof(MonsterMoveStateMachine).GetField("_currentState", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly FieldInfo? InitialStateField =
        typeof(MonsterMoveStateMachine).GetField("_initialState", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly FieldInfo? PerformedFirstMoveField =
        typeof(MonsterMoveStateMachine).GetField("_performedFirstMove", BindingFlags.NonPublic | BindingFlags.Instance);

    private static readonly ConditionalWeakTable<MonsterMoveStateMachine, CycleBagRuntime> BagRuntimes = new();

    public static void ClearCombatRuntime()
    {
        BagRuntimes.Clear();
    }

    public const int FullLookaheadK = 4;
    public const int SwarmGuardLookaheadK = 2;
    public const int SwarmGuardEnemyThreshold = 3;

    /// <summary>
    /// Pure-C# Tier-Scaled 1-Ply Lookahead gate and rollout budget (`K`) selector shared
    /// between live combat interception and deterministic verification:
    ///   - Preconditions: `Mode == Lookahead`, `UseFairIntel`, `!isMultiplayer`,
    ///     `difficultyTier >= 1`, `FairIntel >= 5C`, and `>= 2` legal candidate moves.
    ///   - `Kasual` (0): Lookahead OFF (`0`) on ALL rooms (pure lightweight Raw Neural).
    ///   - `Normal` (1): `K = 4` (`tau = 0.40`) on Elite, Boss, and Ambushed Normal
    ///     (`IsCurrentCombatAmbushed`) rooms; `0` (Raw Neural) on regular non-ambushed Normal rooms.
    ///   - `Hardcore` (2): Lookahead on ALL rooms (`FairIntel >= 5C`), with Swarm Micro-Hitch
    ///     Guard using `K = 2` (`tau = 0.40`) on regular non-ambushed Normal/non-Boss-Elite
    ///     rooms with `>= 3` living enemies, and full `K = 4` on `1-2` living enemies,
    ///     `AMBUSH!` rooms, Elite, and Boss.
    /// Returns `0` when Lookahead should be bypassed (use Raw Neural).
    /// </summary>
    public static int ResolveLookaheadK(
        EnemiesMindMode mode,
        bool useFairIntel,
        bool isMultiplayer,
        int difficultyTier,
        string roomType,
        bool isCurrentCombatAmbushed,
        int uniqueFairIntelCards,
        int candidateCount,
        int livingEnemyCount)
    {
        if (mode != EnemiesMindMode.Lookahead
            || !useFairIntel
            || isMultiplayer
            || difficultyTier <= 0
            || uniqueFairIntelCards < 5
            || candidateCount < 2)
        {
            return 0;
        }

        if (CombatSnapshotExtractor.IsBossOrEliteRoom(roomType))
        {
            return FullLookaheadK;
        }

        if (isCurrentCombatAmbushed
            && string.Equals(roomType, "Monster", StringComparison.OrdinalIgnoreCase))
        {
            return FullLookaheadK;
        }

        // Normal (1): regular non-ambushed Normal rooms stay Raw Neural.
        if (difficultyTier < 2)
        {
            return 0;
        }

        // Hardcore (2): all rooms use 1-Ply Lookahead; apply K=2 Swarm Micro-Hitch Guard
        // when >= 3 living enemies are active in a regular non-ambushed room.
        return livingEnemyCount >= SwarmGuardEnemyThreshold ? SwarmGuardLookaheadK : FullLookaheadK;
    }

    /// <summary>
    /// Tier-aware boolean Lookahead gate delegating to <see cref="ResolveLookaheadK"/>.
    /// </summary>
    public static bool ShouldUseLookahead(
        EnemiesMindMode mode,
        bool useFairIntel,
        bool isMultiplayer,
        int difficultyTier,
        string roomType,
        bool isCurrentCombatAmbushed,
        int uniqueFairIntelCards,
        int candidateCount,
        int livingEnemyCount = 1)
    {
        return ResolveLookaheadK(
            mode,
            useFairIntel,
            isMultiplayer,
            difficultyTier,
            roomType,
            isCurrentCombatAmbushed,
            uniqueFairIntelCards,
            candidateCount,
            livingEnemyCount) > 0;
    }

    /// <summary>
    /// Backward-compatible 7-argument Lookahead gate using current <see cref="ModConfig.DifficultyTier"/>.
    /// </summary>
    public static bool ShouldUseLookahead(
        EnemiesMindMode mode,
        bool useFairIntel,
        bool isMultiplayer,
        string roomType,
        bool isCurrentCombatAmbushed,
        int uniqueFairIntelCards,
        int candidateCount)
    {
        return ResolveLookaheadK(
            mode,
            useFairIntel,
            isMultiplayer,
            ModConfig.DifficultyTier,
            roomType,
            isCurrentCombatAmbushed,
            uniqueFairIntelCards,
            candidateCount,
            livingEnemyCount: 1) > 0;
    }

    [HarmonyPrefix]
    static bool Prefix(
        MonsterMoveStateMachine __instance,
        IEnumerable<Creature> targets,
        Creature owner,
        Rng rng,
        ref MoveState __result)
    {
        // 1. Mode == OFF -> 100% vanilla untouched.
        if (ModConfig.Mode == EnemiesMindMode.Off)
        {
            return true;
        }

        // Safety Fix 3 — Multiplayer Desync Guardrail: bypass completely in co-op (100% vanilla, 0 desync).
        if (MultiplayerGuard.IsMultiplayer(owner?.CombatState))
        {
            return true;
        }

        // If native engine is not initialized / failed init, do not intercept (100% vanilla fail-safe).
        if (!NativeBridge.Instance.IsReady)
        {
            return true;
        }

        try
        {
            if (owner?.Monster == null || owner.CombatState == null || __instance.States == null || __instance.States.Count == 0)
            {
                return true;
            }

            if (CurrentStateField?.GetValue(__instance) is not MonsterState currentState)
            {
                return true;
            }
            bool performedFirstMove = PerformedFirstMoveField?.GetValue(__instance) is true;
            MonsterState? initialState = InitialStateField?.GetValue(__instance) as MonsterState;

            // 2. Respect vanilla locked-opener / stun / MustPerformOnceBeforeTransitioning guard (MonsterMoveStateMachine.cs:60).
            if (!currentState.CanTransitionAway)
            {
                return true;
            }

            string? monsterEntry = owner.Monster.Id?.Entry;
            if (string.IsNullOrWhiteSpace(monsterEntry) || CycleBagData.KeepFixedMonsters.Contains(monsterEntry))
            {
                return true;
            }

            bool isInitialRoll = !performedFirstMove;
            CycleBagMonsterSpec? bagSpec = CycleBagData.FindMatchingSpec(monsterEntry, __instance);

            // If we are on initial roll and the monster is NOT a bag-on-initial cycle monster,
            // respect `(!_performedFirstMove && _currentState.IsMove)` exactly like vanilla.
            bool isInitialMoveOverride = false;
            if (isInitialRoll && currentState.IsMove)
            {
                bool allowInitialBag = bagSpec != null
                    && bagSpec.Phases.Length > 0
                    && bagSpec.Phases[0].BagOnInitial
                    && IsStateInPhase(bagSpec.Phases[0], currentState.Id);
                if (!allowInitialBag)
                {
                    return true;
                }
                isInitialMoveOverride = true;
            }

            // Protect hard-locked gimmick/external hook states (Sleep, Stun, Escape, DeathBlow, Heal, Summon, phase locks).
            if (currentState is MoveState curMove && IsHardLockedGimmickState(curMove, bagSpec))
            {
                // Still allow leaving a locked state ONLY via vanilla if it's outside any bag phase.
                if (bagSpec == null || FindPhaseContaining(bagSpec, curMove.Id) < 0)
                {
                    return true;
                }
            }

            // 3. Try Fair Cycle-Bag path first (for matched Stage 1A baggable monster specs).
            if (bagSpec != null)
            {
                if (TryHandleCycleBag(__instance, bagSpec, currentState, isInitialRoll, targets, owner, rng, out MoveState? chosenBagMove))
                {
                    if (chosenBagMove != null)
                    {
                        CommitMove(__instance, currentState, chosenBagMove, isInitialMoveOverride);
                        __result = chosenBagMove;
                        return false;
                    }
                }
                // Any non-baggable phase / locked hook / timeout cleanly falls back to vanilla.
                return true;
            }

            // 4. Native RandomBranchState path (strict Vanilla legality + Weighted Fair Cycle-Bag + Cross-Cycle Guard).
            if (TryHandleRandomBranch(__instance, currentState, initialState, isInitialRoll, targets, owner, rng, out MoveState? chosenBranchMove))
            {
                if (chosenBranchMove != null)
                {
                    CommitMove(__instance, currentState, chosenBranchMove, isInitialOverride: false);
                    __result = chosenBranchMove;
                    return false;
                }
            }

            return true;
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"RollMove intercept fell back to vanilla: {ex.Message}");
            return true;
        }
    }

    private static bool TryHandleCycleBag(
        MonsterMoveStateMachine sm,
        CycleBagMonsterSpec spec,
        MonsterState currentState,
        bool isInitialRoll,
        IEnumerable<Creature> targets,
        Creature owner,
        Rng rng,
        out MoveState? chosenMove)
    {
        chosenMove = null;
        CycleBagRuntime rt = BagRuntimes.GetOrCreateValue(sm);

        // A. Atomic multi-move block continuation (execute deterministically without querying AI).
        if (rt.ActiveBlockPhaseIdx >= 0 && rt.ActiveBlockPhaseIdx < spec.Phases.Length)
        {
            CycleBagPhaseSpec activePhase = spec.Phases[rt.ActiveBlockPhaseIdx];
            if (rt.ActiveBlockIdx >= 0 && rt.ActiveBlockIdx < activePhase.Blocks.Length)
            {
                string[] blk = activePhase.Blocks[rt.ActiveBlockIdx];
                if (rt.ActiveBlockStepIdx >= 0 && rt.ActiveBlockStepIdx < blk.Length
                    && CycleBagData.MoveIdsMatch(currentState.Id, blk[rt.ActiveBlockStepIdx]))
                {
                    int nextStep = rt.ActiveBlockStepIdx + 1;
                    if (nextStep < blk.Length)
                    {
                        if (ResolveToMove(sm, blk[nextStep], owner, rng) is MoveState forcedNext)
                        {
                            rt.ActiveBlockStepIdx = nextStep;
                            if (nextStep == blk.Length - 1)
                            {
                                // Completed final step of atomic block on this roll.
                                rt.ActiveBlockPhaseIdx = -1;
                                rt.ActiveBlockIdx = -1;
                                rt.ActiveBlockStepIdx = -1;
                            }
                            chosenMove = forcedNext;
                            return true;
                        }
                    }
                }
            }
            // Interrupted externally (e.g. stun/respawn): suspend atomic continuation safely.
            rt.ActiveBlockPhaseIdx = -1;
            rt.ActiveBlockIdx = -1;
            rt.ActiveBlockStepIdx = -1;
        }

        // B. Determine which cycle phase applies on this roll.
        int phaseIdx = -1;
        if (isInitialRoll)
        {
            if (spec.Phases.Length > 0 && spec.Phases[0].BagOnInitial && IsStateInPhase(spec.Phases[0], currentState.Id))
            {
                phaseIdx = 0;
            }
            else
            {
                return false; // Keep locked opener strictly vanilla.
            }
        }
        else
        {
            // First check if currentState itself is inside a bag phase.
            int curPhase = FindPhaseContaining(spec, currentState.Id);
            if (curPhase >= 0)
            {
                CycleBagPhaseSpec p = spec.Phases[curPhase];

                // Check AfterState boundary gate (configured OR live ConditionalBranchState follow-up in Vanilla sm.States).
                if (!string.IsNullOrEmpty(p.GateAfterStateTrigger)
                    && !string.IsNullOrEmpty(p.GateAfterStateTarget)
                    && CycleBagData.MoveIdsMatch(currentState.Id, p.GateAfterStateTrigger))
                {
                    if (EvaluateGateLeavesPhase(sm, p, p.GateAfterStateTarget, owner, rng))
                    {
                        return false; // Let vanilla execute the gate move (e.g. BEETLE_CHARGE).
                    }
                }
                if (LiveConditionalFollowUpLeavesPhase(sm, p, currentState, owner, rng))
                {
                    return false; // Generic live Vanilla ConditionalBranchState phase exit (e.g. FrogKnight HALF_HEALTH).
                }

                // Check OnBagEmpty boundary gate (configured OR live ConditionalBranchState on any phase move).
                if (rt.ActivePhaseIdx == curPhase && rt.RemainingMask == 0)
                {
                    bool leavesOnEmpty = (!string.IsNullOrEmpty(p.GateOnBagEmpty)
                            && EvaluateGateLeavesPhase(sm, p, p.GateOnBagEmpty, owner, rng))
                        || AnyPhaseConditionalGateLeavesPhase(sm, p, owner, rng);
                    if (leavesOnEmpty)
                    {
                        rt.ActivePhaseIdx = -1;
                        rt.RemainingMask = 0;
                        rt.LastBlockIdx = -1;
                        rt.LastBlockFamily = null;
                        return false; // Let vanilla execute phase gate (e.g. KnowledgeDemon CurseOfKnowledgeBranch).
                    }
                }

                phaseIdx = curPhase;
            }
            else
            {
                // Not currently inside a bag phase (e.g. finishing a locked opener or Phase 1/respawn):
                // Peek at vanilla's next state to see if we are entering a bag phase now!
                string? nextId = SafePeekNextStateId(currentState, owner, rng);
                if (string.IsNullOrEmpty(nextId))
                {
                    return false;
                }
                int nextPhase = FindPhaseContaining(spec, nextId);
                if (nextPhase < 0)
                {
                    return false; // Still in native phase (e.g. CeremonialBeast Phase 1, TestSubject Phase 2).
                }
                phaseIdx = nextPhase;
            }
        }

        CycleBagPhaseSpec phase = spec.Phases[phaseIdx];
        int nBlocks = phase.Blocks.Length;
        if (nBlocks < 2)
        {
            return false;
        }

        int fullMask = (1 << nBlocks) - 1;
        bool refilled = false;
        int mask;
        if (rt.ActivePhaseIdx != phaseIdx || rt.RemainingMask == 0)
        {
            mask = fullMask;
            if (rt.ActivePhaseIdx == phaseIdx && rt.RemainingMask == 0)
            {
                refilled = true;
            }
        }
        else
        {
            mask = rt.RemainingMask;
        }

        // Resolve all unspent legal blocks in `mask`.
        var rawOptions = new List<CandidateOption>(nBlocks);
        for (int bi = 0; bi < nBlocks; bi++)
        {
            if ((mask & (1 << bi)) == 0)
            {
                continue;
            }
            string[] blk = phase.Blocks[bi];
            if (blk.Length == 0)
            {
                continue;
            }
            MoveState? move = ResolveToMove(sm, blk[0], owner, rng);
            if (move == null)
            {
                continue;
            }
            int nextMask = (refilled ? fullMask : mask) & ~(1 << bi);
            rawOptions.Add(new CandidateOption(
                Source: "cycle_bag",
                CanonicalMoveId: blk[0],
                TargetMove: move,
                Weight: 0f,
                PhaseIdx: phaseIdx,
                BlockIdx: bi,
                Refilled: refilled,
                RemainingMaskAfter: nextMask));
        }

        if (rawOptions.Count == 0)
        {
            return false;
        }

        // Generic Cross-Cycle Anti-Back-to-Back Guard on refill:
        // Exclude the immediately preceding move (and numbered twin family e.g. ZOOM_MOVE / ZOOM_MOVE_2)
        // whenever >= 2 other legal moves exist in the refilled bag.
        List<CandidateOption> options = refilled
            ? CycleBagFairnessRules.ApplyCrossCycleGuard(
                rawOptions,
                rt.LastBlockIdx,
                rt.LastBlockFamily,
                o => o.BlockIdx,
                o => CycleBagFairnessRules.CanonicalMoveFamily(o.TargetMove.Id))
            : rawOptions;

        CandidateOption picked;
        if (options.Count == 1)
        {
            picked = options[0];
        }
        else
        {
            int? chosenIdx = QueryServer(owner, targets, options, isInitialRoll);
            if (!chosenIdx.HasValue || chosenIdx.Value < 0 || chosenIdx.Value >= options.Count)
            {
                return false; // Fail-safe fallback to vanilla!
            }
            picked = options[chosenIdx.Value];
        }

        // Update Fair Cycle-Bag runtime state.
        rt.ActivePhaseIdx = phaseIdx;
        rt.RemainingMask = picked.RemainingMaskAfter;
        rt.LastBlockIdx = picked.BlockIdx;
        rt.LastBlockFamily = CycleBagFairnessRules.CanonicalMoveFamily(picked.TargetMove.Id);

        string[] chosenBlock = phase.Blocks[picked.BlockIdx];
        if (chosenBlock.Length > 1)
        {
            rt.ActiveBlockPhaseIdx = phaseIdx;
            rt.ActiveBlockIdx = picked.BlockIdx;
            rt.ActiveBlockStepIdx = 0;
        }
        else
        {
            rt.ActiveBlockPhaseIdx = -1;
            rt.ActiveBlockIdx = -1;
            rt.ActiveBlockStepIdx = -1;
        }

        chosenMove = picked.TargetMove;
        return true;
    }

    private static bool TryHandleRandomBranch(
        MonsterMoveStateMachine sm,
        MonsterState currentState,
        MonsterState? initialState,
        bool isInitialRoll,
        IEnumerable<Creature> targets,
        Creature owner,
        Rng rng,
        out MoveState? chosenMove)
    {
        chosenMove = null;
        MonsterState cursor = currentState;

        // Walk up to 6 deterministic transitions until hitting a RandomBranchState or a MoveState.
        RandomBranchState? branch = cursor as RandomBranchState;
        for (int hops = 0; branch == null && hops < 6; hops++)
        {
            string? nextId = SafePeekNextStateId(cursor, owner, rng);
            MonsterState? nextState = string.IsNullOrEmpty(nextId)
                ? initialState
                : (sm.States.TryGetValue(nextId, out MonsterState? found) ? found : null);
            if (nextState == null)
            {
                return false;
            }
            if (nextState is RandomBranchState rbs)
            {
                branch = rbs;
                break;
            }
            if (nextState.IsMove)
            {
                return false; // Deterministic non-bagged move -> let vanilla run.
            }
            cursor = nextState;
        }

        if (branch == null || branch.States == null || branch.States.Count < 2)
        {
            return false;
        }

        int nBranches = branch.States.Count;
        float[] activeBaseWeights = new float[nBranches];
        float[] vanillaLegalWeights = new float[nBranches];
        MoveState?[] resolvedMoves = new MoveState?[nBranches];
        int totalVanillaLegal = 0;

        for (int i = 0; i < nBranches; i++)
        {
            RandomBranchState.StateWeight sw = branch.States[i];
            if (string.IsNullOrEmpty(sw.stateId))
            {
                continue;
            }

            float rawWeight = SafeGetRawWeight(sw);
            // Permanently exhausted UseOnlyOnce entries or currently 0-weight dynamic branches get 0 bag slots.
            bool permanentlySpent = sw.repeatType == MoveRepeatType.UseOnlyOnce
                && sm.States.TryGetValue(sw.stateId, out MonsterState? targetSt)
                && sm.StateLog != null
                && sm.StateLog.Contains(targetSt);

            activeBaseWeights[i] = (!permanentlySpent && rawWeight > 1e-6f) ? rawWeight : 0f;

            // Strictly enforce ALL Vanilla constraints (UseOnlyOnce, CannotRepeat, CanRepeatXTimes, cooldown, weight).
            float legalW = ComputeVanillaBranchWeight(sm, sw);
            if (legalW > 1e-6f)
            {
                MoveState? targetMove = ResolveToMove(sm, sw.stateId, owner, rng);
                if (targetMove != null)
                {
                    vanillaLegalWeights[i] = legalW;
                    resolvedMoves[i] = targetMove;
                    totalVanillaLegal++;
                }
            }
        }

        // Guard against 0 legal moves or custom/modded monsters with >6 branch moves (MAX_CANDIDATES=6).
        if (totalVanillaLegal == 0 || totalVanillaLegal > 6)
        {
            return false;
        }

        // Build / synchronize Weighted Fair Cycle-Bag for this RandomBranchState.
        CycleBagRuntime monsterRt = BagRuntimes.GetOrCreateValue(sm);
        string branchKey = branch.Id ?? "";
        if (!monsterRt.BranchBags.TryGetValue(branchKey, out RandomBranchBagRuntime? bagRt))
        {
            bagRt = new RandomBranchBagRuntime();
            monsterRt.BranchBags[branchKey] = bagRt;
        }

        string sig = BuildWeightSignature(activeBaseWeights);
        bool refilled = false;
        if (!string.Equals(bagRt.WeightSignature, sig, StringComparison.Ordinal)
            || bagRt.FullCounts.Length != nBranches)
        {
            bagRt.FullCounts = CycleBagFairnessRules.QuantizeRelativeWeights(activeBaseWeights);
            bagRt.RemainingCounts = (int[])bagRt.FullCounts.Clone();
            bagRt.WeightSignature = sig;
        }
        else
        {
            int remainingTotal = 0;
            for (int i = 0; i < nBranches; i++)
            {
                if (bagRt.RemainingCounts[i] > 0 && bagRt.FullCounts[i] > 0)
                {
                    remainingTotal += bagRt.RemainingCounts[i];
                }
            }
            if (remainingTotal == 0)
            {
                bagRt.RemainingCounts = (int[])bagRt.FullCounts.Clone();
                refilled = true;
            }
        }

        // Build candidate options strictly intersecting:
        //   (1) Vanilla legality (`vanillaLegalWeights[i] > 0`) AND
        //   (2) Remaining Weighted Fair Cycle-Bag slots (`bagRt.RemainingCounts[i] > 0`).
        var bagOptions = new List<CandidateOption>(nBranches);
        for (int i = 0; i < nBranches; i++)
        {
            if (resolvedMoves[i] == null || vanillaLegalWeights[i] <= 0f || bagRt.RemainingCounts[i] <= 0)
            {
                continue;
            }
            MoveState move = resolvedMoves[i]!;
            bagOptions.Add(new CandidateOption(
                Source: "random_branch",
                CanonicalMoveId: CycleBagData.NormalizeMoveId(move.Id),
                TargetMove: move,
                Weight: vanillaLegalWeights[i],
                PhaseIdx: 0,
                BlockIdx: i,
                Refilled: refilled,
                RemainingMaskAfter: 0));
        }

        // If all remaining bag slots are temporarily locked by Vanilla CannotRepeat / cooldown / maxTimes,
        // NEVER emit an illegal move — refill/fall back cleanly to all currently Vanilla-legal moves.
        bool usedVanillaFallback = false;
        if (bagOptions.Count == 0)
        {
            usedVanillaFallback = true;
            for (int i = 0; i < nBranches; i++)
            {
                if (resolvedMoves[i] == null || vanillaLegalWeights[i] <= 0f)
                {
                    continue;
                }
                MoveState move = resolvedMoves[i]!;
                bagOptions.Add(new CandidateOption(
                    Source: "random_branch",
                    CanonicalMoveId: CycleBagData.NormalizeMoveId(move.Id),
                    TargetMove: move,
                    Weight: vanillaLegalWeights[i],
                    PhaseIdx: 0,
                    BlockIdx: i,
                    Refilled: refilled,
                    RemainingMaskAfter: 0));
            }
        }

        if (bagOptions.Count == 0 || bagOptions.Count > 6)
        {
            return false;
        }

        // Cross-Cycle Anti-Back-to-Back Guard on RandomBranch bag refill:
        // Exclude the immediately preceding branch move whenever >= 2 other legal moves exist.
        List<CandidateOption> options = refilled
            ? CycleBagFairnessRules.ApplyCrossCycleGuard(
                bagOptions,
                bagRt.LastBranchIdx,
                bagRt.LastMoveFamily,
                o => o.BlockIdx,
                o => CycleBagFairnessRules.CanonicalMoveFamily(o.TargetMove.Id))
            : bagOptions;

        CandidateOption picked;
        if (options.Count == 1)
        {
            picked = options[0];
        }
        else
        {
            int? chosenIdx = QueryServer(owner, targets, options, isInitialRoll);
            if (!chosenIdx.HasValue || chosenIdx.Value < 0 || chosenIdx.Value >= options.Count)
            {
                return false;
            }
            picked = options[chosenIdx.Value];
        }

        // Consume one slot from the Weighted Fair Cycle-Bag and record last move for Cross-Cycle Guard.
        if (!usedVanillaFallback && picked.BlockIdx >= 0 && picked.BlockIdx < bagRt.RemainingCounts.Length && bagRt.RemainingCounts[picked.BlockIdx] > 0)
        {
            bagRt.RemainingCounts[picked.BlockIdx]--;
        }
        bagRt.LastBranchIdx = picked.BlockIdx;
        bagRt.LastMoveFamily = CycleBagFairnessRules.CanonicalMoveFamily(picked.TargetMove.Id);

        chosenMove = picked.TargetMove;
        return true;
    }

    private static float SafeGetRawWeight(RandomBranchState.StateWeight sw)
    {
        try
        {
            float w = sw.GetWeight();
            return (float.IsNaN(w) || float.IsInfinity(w) || w < 0f) ? 0f : w;
        }
        catch
        {
            return 0f;
        }
    }

    private static string BuildWeightSignature(float[] weights)
    {
        var sb = new StringBuilder(weights.Length * 8);
        for (int i = 0; i < weights.Length; i++)
        {
            if (i > 0) sb.Append('|');
            // Round to 3 decimals to avoid floating-point noise while reacting to real dynamic changes (e.g. CanSummon).
            int milli = (int)Math.Round(weights[i] * 1000f);
            sb.Append(milli.ToString(CultureInfo.InvariantCulture));
        }
        return sb.ToString();
    }

    /// <summary>
    /// Exact replica of `RandomBranchState.GetStateWeight(StateWeight, Creature)`
    /// (`RandomBranchState.cs:130-167`) enforcing `UseOnlyOnce`, `CannotRepeat`,
    /// `CanRepeatXTimes`, and `cooldown` against `sm.StateLog`.
    /// </summary>
    private static float ComputeVanillaBranchWeight(MonsterMoveStateMachine sm, RandomBranchState.StateWeight sw)
    {
        if (sm.States == null || string.IsNullOrEmpty(sw.stateId)
            || !sm.States.TryGetValue(sw.stateId, out MonsterState? targetState))
        {
            return 0f;
        }
        IList<MonsterState>? log = sm.StateLog;
        int logCount = log?.Count ?? 0;
        float mult = 1f;
        if (sw.repeatType == MoveRepeatType.UseOnlyOnce)
        {
            if (log != null && log.Contains(targetState))
            {
                mult = 0f;
            }
        }
        else if (sw.repeatType != MoveRepeatType.CanRepeatForever)
        {
            int limit = sw.repeatType == MoveRepeatType.CannotRepeat ? 1 : sw.maxTimes;
            if (limit <= 0)
            {
                return 0f;
            }
            mult = logCount < limit ? 1f : 0f;
            int k = 0;
            while (log != null && logCount >= limit && k < limit && logCount - k > 0)
            {
                if (!ReferenceEquals(log[logCount - 1 - k], targetState))
                {
                    mult = 1f;
                    break;
                }
                k++;
            }
        }
        if (sw.cooldown > 0 && log != null)
        {
            bool onCooldown = log
                .Where(s => s != null && s.IsMove)
                .Reverse()
                .Take(sw.cooldown)
                .Any(m => string.Equals(m.Id, sw.stateId, StringComparison.Ordinal));
            if (onCooldown)
            {
                return 0f;
            }
        }
        return mult * SafeGetRawWeight(sw);
    }

    private static int? QueryServer(
        Creature owner,
        IEnumerable<Creature> targets,
        List<CandidateOption> options,
        bool isInitialRoll)
    {
        CombatState? cs = owner.CombatState as CombatState ?? CombatManager.Instance?.DebugOnlyGetState();
        if (cs == null)
        {
            return null;
        }
        int enemyIdx = 0;
        for (int i = 0; i < cs.Enemies.Count; i++)
        {
            if (ReferenceEquals(cs.Enemies[i], owner))
            {
                enemyIdx = i;
                break;
            }
        }

        var candList = new List<Dictionary<string, object?>>(options.Count);
        for (int i = 0; i < options.Count; i++)
        {
            CandidateOption opt = options[i];
            candList.Add(new Dictionary<string, object?>
            {
                ["option_idx"] = i,
                ["source"] = opt.Source,
                ["move_id"] = opt.CanonicalMoveId,
                ["weight"] = opt.Weight,
                ["phase_idx"] = opt.PhaseIdx,
                ["block_idx"] = opt.BlockIdx,
                ["refilled"] = opt.Refilled,
                ["intents"] = CombatSnapshotExtractor.SerializeMoveCompactIntents(opt.TargetMove, owner, targets),
            });
        }

        bool isAmbushedCombat = AmbushDirectorPatch.IsCurrentCombatAmbushed;
        Dictionary<string, object?> payload = CombatSnapshotExtractor.BuildDecidePayload(
            cs,
            owner,
            enemyIdx,
            candList,
            isInitialRoll,
            targets,
            isAmbushedCombat,
            out _);

        DecideResponse? resp = NativeBridge.Instance.Decide(payload);
        if (resp == null || resp.ResolvedChoiceIndex < 0)
        {
            return null;
        }
        return resp.ResolvedChoiceIndex;
    }

    private static void CommitMove(
        MonsterMoveStateMachine sm,
        MonsterState previousState,
        MoveState move,
        bool isInitialOverride)
    {
        sm.ForceCurrentState(move);
        if (!move.ShouldAppearInLogs || sm.StateLog == null)
        {
            return;
        }
        // On a BagOnInitial Turn 1 override, replace the unperformed constructor-logged initial move
        // instead of leaving a phantom move in StateLog.
        if (isInitialOverride && sm.StateLog.Count == 1 && ReferenceEquals(sm.StateLog[0], previousState))
        {
            sm.StateLog[0] = move;
            return;
        }
        sm.StateLog.Add(move);
    }

    private static bool IsHardLockedGimmickState(MoveState move, CycleBagMonsterSpec? spec)
    {
        if (spec != null)
        {
            foreach (string locked in spec.LockedHookStates)
            {
                if (CycleBagData.MoveIdsMatch(move.Id, locked))
                {
                    return true;
                }
            }
        }
        if (move.Intents != null)
        {
            foreach (AbstractIntent intent in move.Intents)
            {
                if (intent is SleepIntent or StunIntent or EscapeIntent or DeathBlowIntent)
                {
                    return true;
                }
            }
        }
        return false;
    }

    private static bool IsStateInPhase(CycleBagPhaseSpec phase, string stateId)
    {
        foreach (string[] blk in phase.Blocks)
        {
            foreach (string s in blk)
            {
                if (CycleBagData.MoveIdsMatch(s, stateId))
                {
                    return true;
                }
            }
        }
        return false;
    }

    private static int FindPhaseContaining(CycleBagMonsterSpec spec, string stateId)
    {
        for (int pi = 0; pi < spec.Phases.Length; pi++)
        {
            if (IsStateInPhase(spec.Phases[pi], stateId))
            {
                return pi;
            }
        }
        return -1;
    }

    private static bool EvaluateGateLeavesPhase(
        MonsterMoveStateMachine sm,
        CycleBagPhaseSpec phase,
        string gateStateId,
        Creature owner,
        Rng rng)
    {
        MonsterState? gateState = CycleBagData.ResolveState(sm, gateStateId);
        if (gateState == null)
        {
            return false;
        }
        string? targetId = SafePeekNextStateId(gateState, owner, rng);
        if (string.IsNullOrEmpty(targetId))
        {
            return false;
        }
        return !IsStateInPhase(phase, targetId);
    }

    /// <summary>
    /// Generic live ConditionalBranchState inspection: if `currentState` directly follows up
    /// into a Vanilla `ConditionalBranchState` whose live condition routes OUTSIDE `phase`
    /// (e.g. FrogKnight `FOR_THE_QUEEN -> HALF_HEALTH -> BEETLE_CHARGE`), honor the Vanilla gate.
    /// </summary>
    private static bool LiveConditionalFollowUpLeavesPhase(
        MonsterMoveStateMachine sm,
        CycleBagPhaseSpec phase,
        MonsterState currentState,
        Creature owner,
        Rng rng)
    {
        if (currentState is not MoveState ms)
        {
            return false;
        }
        MonsterState? followUp = ms.FollowUpState;
        if (followUp == null && !string.IsNullOrEmpty(ms.FollowUpStateId))
        {
            sm.States.TryGetValue(ms.FollowUpStateId, out followUp);
        }
        if (followUp is not ConditionalBranchState cb)
        {
            return false;
        }
        string? targetId = SafePeekNextStateId(cb, owner, rng);
        return !string.IsNullOrEmpty(targetId) && !IsStateInPhase(phase, targetId);
    }

    /// <summary>
    /// Generic live ConditionalBranchState inspection on bag empty: checks if any move in `phase`
    /// transitions to a Vanilla `ConditionalBranchState` whose live condition routes OUTSIDE `phase`
    /// (e.g. KnowledgeDemon `PONDER_MOVE -> CurseOfKnowledgeBranch -> CURSE_OF_KNOWLEDGE_MOVE`).
    /// </summary>
    private static bool AnyPhaseConditionalGateLeavesPhase(
        MonsterMoveStateMachine sm,
        CycleBagPhaseSpec phase,
        Creature owner,
        Rng rng)
    {
        foreach (string[] blk in phase.Blocks)
        {
            foreach (string stateId in blk)
            {
                if (CycleBagData.ResolveState(sm, stateId) is MoveState ms
                    && LiveConditionalFollowUpLeavesPhase(sm, phase, ms, owner, rng))
                {
                    return true;
                }
            }
        }
        return false;
    }

    private static MoveState? ResolveToMove(
        MonsterMoveStateMachine sm,
        string stateId,
        Creature owner,
        Rng rng)
    {
        MonsterState? st = CycleBagData.ResolveState(sm, stateId);
        for (int hops = 0; st != null && !st.IsMove && hops < 5; hops++)
        {
            if (st is RandomBranchState)
            {
                return null;
            }
            string? nextId = SafePeekNextStateId(st, owner, rng);
            if (string.IsNullOrEmpty(nextId))
            {
                return null;
            }
            st = sm.States.TryGetValue(nextId, out MonsterState? next) ? next : null;
        }
        return st as MoveState;
    }

    private static string? SafePeekNextStateId(MonsterState state, Creature owner, Rng rng)
    {
        try
        {
            if (state is MoveState ms)
            {
                return ms.FollowUpState?.Id ?? ms.FollowUpStateId;
            }
            if (state is RandomBranchState)
            {
                return null;
            }
            return state.GetNextState(owner, rng);
        }
        catch
        {
            return null;
        }
    }
}
