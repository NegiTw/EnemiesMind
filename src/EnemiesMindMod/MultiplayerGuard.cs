using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Multiplayer.Game;
using MegaCrit.Sts2.Core.Runs;

namespace EnemiesMind;

/// <summary>
/// Safety Fix 3 — Multiplayer Desync Guardrail.
/// Detects co-op / multiplayer runs (`player_count > 1` or multiplayer NetService/RunLobby).
/// When active, `MoveInterceptPatch` bypasses completely (100% Vanilla, 0 desync)
/// and GUI #9 displays `CO-OP • Vanilla`.
/// </summary>
public static class MultiplayerGuard
{
    public static bool IsMultiplayer(ICombatState? combatState = null)
    {
        try
        {
            if (combatState?.Players is { Count: > 1 })
            {
                return true;
            }

            CombatState? activeCombat = CombatManager.Instance?.DebugOnlyGetState();
            if (activeCombat?.Players is { Count: > 1 })
            {
                return true;
            }

            RunManager? rm = RunManager.Instance;
            if (rm != null)
            {
                if (rm.RunLobby != null)
                {
                    return true;
                }

                RunState? rs = rm.DebugOnlyGetState();
                if (rs?.Players is { Count: > 1 })
                {
                    return true;
                }

                if (rm.IsInProgress && rm.NetService != null)
                {
                    if (rm.NetService.Type != NetGameType.Singleplayer)
                    {
                        return true;
                    }
                    if (!rm.IsSingleplayerOrFakeMultiplayer)
                    {
                        return true;
                    }
                }
            }
        }
        catch
        {
            // Fail-safe: never disrupt singleplayer or throw during state inspection.
        }

        return false;
    }
}
