using System;
using HarmonyLib;
using MegaCrit.Sts2.Core.Helpers;
using MegaCrit.Sts2.Core.Modding;

namespace EnemiesMind;

[ModInitializer(nameof(Initialize))]
public static class MainFile
{
    private static Harmony? _harmony;

    public static void Initialize()
    {
        EnemiesMindLog.Info($"=== {ModConfig.ModId} v{ModConfig.ModVersion} initializing ===");
        ModConfig.Load();

        try
        {
            _harmony = new Harmony(ModConfig.ModId);
            ApplyPatch(typeof(MoveInterceptPatch));
            ApplyPatch(typeof(AmbushDirectorPatch));
            ApplyPatch(typeof(AmbushCombatRoomEndedPatch));
            ApplyPatch(typeof(FairIntelCardPlayPatch));
            ApplyPatch(typeof(FairIntelRelicFlashPatch));
            ApplyPatch(typeof(FairIntelRunLifecyclePatches));
            ApplyPatch(typeof(FairIntelCombatLifecyclePatches));
            ApplyPatch(typeof(FairIntelSaveRunPatch));
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Harmony initialization error: {ex}");
        }

        NativeBridge.Instance.StartInitializeAsync();
        TaskHelper.RunSafely(CasualGuiOverlay.Instance.InstallWhenReadyAsync());

        AppDomain.CurrentDomain.ProcessExit += (_, _) => NativeBridge.Instance.Shutdown();
        EnemiesMindLog.Info($"=== {ModConfig.ModId} v{ModConfig.ModVersion} ready (mode={ModConfig.Mode}, {ModConfig.DifficultyLabel}, standalone native) ===");
    }

    private static void ApplyPatch(Type patchType)
    {
        try
        {
            _harmony!.CreateClassProcessor(patchType).Patch();
            EnemiesMindLog.Info($"  Harmony patch applied: {patchType.Name}");
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"  Harmony patch skipped: {patchType.Name} ({ex.Message})");
        }
    }
}
