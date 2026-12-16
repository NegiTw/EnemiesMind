using System;
using System.IO;
using System.Text.Json;
using Godot;

namespace EnemiesMind;

public enum EnemiesMindMode
{
    Off = 0,
    RawNeural = 1,
    Lookahead = 2,
}

public static class EnemiesMindLog
{
    public static void Info(string message)
    {
        try
        {
            GD.Print($"[EnemiesMind] {message}");
        }
        catch
        {
            // Never throw from logging.
        }
    }

    public static void Warn(string message)
    {
        try
        {
            GD.PushWarning($"[EnemiesMind] {message}");
        }
        catch
        {
            // Never throw from logging.
        }
    }
}

public sealed class ModConfigData
{
    public int ConfigVersion { get; set; } = 2;
    public int Mode { get; set; } = (int)EnemiesMindMode.RawNeural;
    public int DifficultyTier { get; set; } = 2; // 0=Kasual(3.0), 1=Normal(1.25), 2=Hardcore(0.0)
    public bool UseFairIntel { get; set; } = true;
    public bool AmbushEnabled { get; set; } = true;
    public bool BannerExpanded { get; set; } = false;
    public double Tau { get; set; } = 0.40;
}

public static class ModConfig
{
    public const string ModId = "EnemiesMind";
    public const string ModVersion = "0.2.0";
    private const string ConfigVirtualPath = "user://mod_configs/EnemiesMind.json";

    private static readonly object Sync = new();
    private static ModConfigData _data = new();

    public static string? ConfigFilePathOverride { get; set; }

    public static event Action? Changed;

    public static EnemiesMindMode Mode
    {
        get { lock (Sync) return (EnemiesMindMode)Math.Clamp(_data.Mode, 0, 2); }
        set
        {
            bool changed;
            lock (Sync)
            {
                int v = (int)value;
                changed = _data.Mode != v;
                _data.Mode = v;
            }
            if (changed)
            {
                Save();
                NotifyChanged();
            }
        }
    }

    /// <summary>0 = Kasual (T=3.0), 1 = Normal (T=1.25), 2 = Hardcore (T=0.0).</summary>
    public static int DifficultyTier
    {
        get { lock (Sync) return Math.Clamp(_data.DifficultyTier, 0, 2); }
        set
        {
            bool changed;
            lock (Sync)
            {
                int v = Math.Clamp(value, 0, 2);
                changed = _data.DifficultyTier != v;
                _data.DifficultyTier = v;
            }
            if (changed)
            {
                Save();
                NotifyChanged();
            }
        }
    }

    public static double Temperature => DifficultyTier switch
    {
        0 => 3.0,
        1 => 1.25,
        _ => 0.0,
    };

    public static string DifficultyLabel => DifficultyTier switch
    {
        0 => "Kasual (T=3.0)",
        1 => "Normal (T=1.25)",
        _ => "Hardcore (T=0.0)",
    };

    public static string ModeApiName => Mode switch
    {
        EnemiesMindMode.Lookahead => "lookahead",
        EnemiesMindMode.RawNeural => "raw",
        _ => "off",
    };

    public static string ModeShortTag => Mode switch
    {
        EnemiesMindMode.Lookahead => "LOOKAHEAD",
        EnemiesMindMode.RawNeural => "RAW",
        _ => "OFF",
    };

    public static bool UseFairIntel
    {
        get { lock (Sync) return _data.UseFairIntel; }
        set
        {
            bool changed;
            lock (Sync)
            {
                changed = _data.UseFairIntel != value;
                _data.UseFairIntel = value;
            }
            if (changed)
            {
                Save();
                NotifyChanged();
            }
        }
    }

    public static bool AmbushEnabled
    {
        get { lock (Sync) return _data.AmbushEnabled; }
        set
        {
            bool changed;
            lock (Sync)
            {
                changed = _data.AmbushEnabled != value;
                _data.AmbushEnabled = value;
            }
            if (changed)
            {
                Save();
                NotifyChanged();
            }
        }
    }

    /// <summary>3-tier Ambush max quota per Act: Kasual=1, Normal=2, Hardcore=3.</summary>
    public static int AmbushQuotaPerAct => DifficultyTier switch
    {
        0 => 1,
        1 => 2,
        _ => 3,
    };

    /// <summary>3-tier Ambush cooldown (Normal combats strictly between ambushes): Kasual=2, Normal=2, Hardcore=1.</summary>
    public static int AmbushCooldownNormalCombats => DifficultyTier switch
    {
        0 => 2,
        1 => 2,
        _ => 1,
    };

    /// <summary>3-tier balanced Normal Ambush margin floor: Kasual=0.12, Normal=0.08, Hardcore=0.055.</summary>
    public static double AmbushMarginMin => DifficultyTier switch
    {
        0 => 0.12,
        1 => 0.08,
        _ => 0.055,
    };

    /// <summary>3-tier balanced Normal Ambush HOLD tau multiplier: Kasual=1.25, Normal=1.05, Hardcore=0.78.</summary>
    public static double AmbushTauHoldScale => DifficultyTier switch
    {
        0 => 1.25,
        1 => 1.05,
        _ => 0.78,
    };

    /// <summary>1x Elite Ambush / Run ("Trump Card") is disabled on Kasual (0) and enabled on Normal (1) &amp; Hardcore (2).</summary>
    public static bool EliteAmbushEnabledForTier => DifficultyTier >= 1;

    /// <summary>Per-tier Act-scaled anti-premature-firing Elite margin floors (Normal: 0.28/0.20/0.12, Hardcore: 0.22/0.14/0.08).</summary>
    public static double EliteAmbushMarginMinForAct(int actIndex1) =>
        EliteAmbushMarginMinForAct(actIndex1, DifficultyTier);

    /// <summary>Per-tier Act-scaled anti-premature-firing Elite margin floors for an explicit difficulty tier.</summary>
    public static double EliteAmbushMarginMinForAct(int actIndex1, int difficultyTier) => difficultyTier switch
    {
        1 => actIndex1 switch
        {
            1 => 0.28,
            2 => 0.20,
            3 => 0.12,
            _ => 0.20,
        },
        _ => actIndex1 switch
        {
            1 => 0.22,
            2 => 0.14,
            3 => 0.08,
            _ => 0.14,
        },
    };

    /// <summary>Elite Ambush HOLD tau multiplier (calibrated directly by `hold_elite` head).</summary>
    public static double EliteAmbushTauHoldScale => 1.00;

    public static bool BannerExpanded
    {
        get { lock (Sync) return _data.BannerExpanded; }
        set
        {
            bool changed;
            lock (Sync)
            {
                changed = _data.BannerExpanded != value;
                _data.BannerExpanded = value;
            }
            if (changed)
            {
                Save();
                NotifyChanged();
            }
        }
    }

    public static double Tau
    {
        get { lock (Sync) return _data.Tau > 0.0 ? _data.Tau : 0.40; }
    }

    public static void Load()
    {
        try
        {
            string path = ResolveConfigPath();
            if (!File.Exists(path))
            {
                Save();
                return;
            }
            string json = File.ReadAllText(path);
            ModConfigData? loaded = JsonSerializer.Deserialize<ModConfigData>(json);
            bool migrated = false;
            if (loaded != null)
            {
                // Migrate legacy v1 configs where 0=Hardcore, 2=Kasual to flipped slider direction (0=Kasual, 2=Hardcore)
                if (loaded.ConfigVersion < 2)
                {
                    loaded.DifficultyTier = 2 - Math.Clamp(loaded.DifficultyTier, 0, 2);
                    loaded.ConfigVersion = 2;
                    migrated = true;
                }
                lock (Sync)
                {
                    _data = loaded;
                }
            }
            if (migrated)
            {
                Save();
            }
            EnemiesMindLog.Info($"Config loaded from {path} (mode={Mode}, tier={DifficultyTier} [{DifficultyLabel}], fairIntel={UseFairIntel}, ambush={AmbushEnabled} [{AmbushQuotaPerAct}/Act])");
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Config load failed (using defaults): {ex.Message}");
        }
    }

    public static void Save()
    {
        try
        {
            string path = ResolveConfigPath();
            string? dir = Path.GetDirectoryName(path);
            if (!string.IsNullOrEmpty(dir))
            {
                Directory.CreateDirectory(dir);
            }
            string json;
            lock (Sync)
            {
                json = JsonSerializer.Serialize(_data, new JsonSerializerOptions { WriteIndented = true });
            }
            File.WriteAllText(path, json);
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Config save failed: {ex.Message}");
        }
    }

    private static string ResolveConfigPath()
    {
        if (!string.IsNullOrWhiteSpace(ConfigFilePathOverride))
        {
            return ConfigFilePathOverride;
        }
        try
        {
            string global = ProjectSettings.GlobalizePath(ConfigVirtualPath);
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
        return Path.Combine(appData, "SlayTheSpire2", "mod_configs", "EnemiesMind.json");
    }

    private static void NotifyChanged()
    {
        try
        {
            Changed?.Invoke();
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"ModConfig.Changed listener threw: {ex.Message}");
        }
    }
}
