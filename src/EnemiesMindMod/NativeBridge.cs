using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading;
using System.Threading.Tasks;

namespace EnemiesMind;

public sealed class NativeEngineStatus
{
    public bool IsReady { get; init; }
    public bool IsInitializing { get; init; }
    public string Backend { get; init; } = "CPU Native";
    public string Version { get; init; } = ModConfig.ModVersion;
    public bool LookaheadReady { get; init; }
    public bool AmbushReady { get; init; }
    public bool EliteAmbushReady { get; init; }
    public double LastLatencyMs { get; init; }
    public bool LastUsedLookahead { get; init; }
    public int LastLookaheadK { get; init; }
    public string? InitError { get; init; }
}

public sealed class AmbushDecideResponse
{
    [JsonPropertyName("should_ambush")]
    public bool ShouldAmbush { get; set; }

    [JsonPropertyName("room_kind")]
    public int RoomKind { get; set; }

    [JsonPropertyName("target_slot")]
    public int TargetSlot { get; set; } = -1;

    [JsonPropertyName("target_encounter_id")]
    public string TargetEncounterId { get; set; } = "";

    [JsonPropertyName("advantage")]
    public double Advantage { get; set; }

    [JsonPropertyName("tau_hold")]
    public double TauHold { get; set; }

    [JsonPropertyName("latency_ms")]
    public double LatencyMs { get; set; }
}

public sealed class DecideResponse
{
    [JsonPropertyName("choice_index")]
    public int? ChoiceIndex { get; set; }

    [JsonPropertyName("chosen_idx")]
    public int? ChosenIdx { get; set; }

    [JsonPropertyName("move_id")]
    public string MoveId { get; set; } = "";

    [JsonPropertyName("used_lookahead")]
    public bool UsedLookahead { get; set; }

    [JsonPropertyName("lookahead_k")]
    public int LookaheadK { get; set; }

    [JsonPropertyName("latency_ms")]
    public double LatencyMs { get; set; }

    [JsonPropertyName("backend")]
    public string? Backend { get; set; }

    [JsonPropertyName("probs")]
    public List<double>? Probs { get; set; }

    [JsonPropertyName("warning")]
    public string? Warning { get; set; }

    [JsonIgnore]
    public int ResolvedChoiceIndex => ChoiceIndex ?? ChosenIdx ?? -1;
}

/// <summary>
/// Direct P/Invoke bridge to pure-Rust `enemiesmind_native.dll` loaded from the mod's own
/// directory (`Path.GetDirectoryName(Assembly.GetExecutingAssembly().Location)`).
///
/// Zero Python, zero `.bat`, zero local HTTP server.
/// Initializes asynchronously on a background thread so game launch never stalls,
/// and falls back cleanly to 100% Vanilla if native init or inference ever fails.
/// </summary>
public sealed unsafe class NativeBridge
{
    public static readonly NativeBridge Instance = new();

    private const int DefaultOutBufBytes = 16 * 1024;
    private const int LargeOutBufBytes = 64 * 1024;

    private readonly object _lifecycleLock = new();
    private readonly object _statusLock = new();

    private IntPtr _dllHandle;
    private delegate* unmanaged[Cdecl]<byte*, byte*, int> _emInit;
    private delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int> _emDecide;
    private delegate* unmanaged[Cdecl]<byte*, int> _emAmbushInit;
    private delegate* unmanaged[Cdecl]<int> _emAmbushSupportsElite;
    private delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int> _emAmbushDecide;
    private delegate* unmanaged[Cdecl]<void> _emShutdown;
    private delegate* unmanaged[Cdecl]<byte*, nuint, int> _emLastError;

    private bool _initStarted;
    private bool _isInitializing;
    private bool _isReady;
    private bool _lookaheadReady;
    private bool _ambushReady;
    private bool _eliteAmbushReady;
    private string _backend = "CPU Native";
    private string _version = ModConfig.ModVersion;
    private double _lastLatencyMs;
    private bool _lastUsedLookahead;
    private int _lastLookaheadK;
    private string? _initError;

    public event Action? StatusChanged;

    private NativeBridge()
    {
    }

    public bool IsReady
    {
        get { lock (_statusLock) return _isReady; }
    }

    public bool IsAmbushReady
    {
        get { lock (_statusLock) return _ambushReady; }
    }

    public bool IsEliteAmbushReady
    {
        get { lock (_statusLock) return _ambushReady && _eliteAmbushReady; }
    }

    public NativeEngineStatus GetStatus()
    {
        lock (_statusLock)
        {
            return new NativeEngineStatus
            {
                IsReady = _isReady,
                IsInitializing = _isInitializing,
                Backend = _backend,
                Version = _version,
                LookaheadReady = _lookaheadReady,
                AmbushReady = _ambushReady,
                EliteAmbushReady = _ambushReady && _eliteAmbushReady,
                LastLatencyMs = _lastLatencyMs,
                LastUsedLookahead = _lastUsedLookahead,
                LastLookaheadK = _lastLookaheadK,
                InitError = _initError,
            };
        }
    }

    /// <summary>
    /// Start asynchronous initialization of `enemiesmind_native.dll` + `.emw` + `.e2ew` weights
    /// on a background thread so game startup never freezes.
    /// </summary>
    public void StartInitializeAsync()
    {
        lock (_lifecycleLock)
        {
            if (_initStarted)
            {
                return;
            }
            _initStarted = true;
        }

        lock (_statusLock)
        {
            _isInitializing = true;
            _isReady = false;
            _initError = null;
        }
        RaiseStatusChanged();

        Task.Run(InitializeWorker);
    }

    private void InitializeWorker()
    {
        var sw = Stopwatch.StartNew();
        try
        {
            string? modDir = Path.GetDirectoryName(Assembly.GetExecutingAssembly().Location);
            if (string.IsNullOrWhiteSpace(modDir))
            {
                SetInitFailed("Unable to resolve EnemiesMind mod directory.");
                return;
            }

            string dllPath = Path.Combine(modDir, "enemiesmind_native.dll");
            string emwPath = Path.Combine(modDir, "weights", "enemiesmind_v0_1_0.emw");
            string e2ewPath = Path.Combine(modDir, "weights", "allchar.e2ew");
            string ambushV2Path = Path.Combine(modDir, "weights", "ambush_v0_2_0.emw");
            string ambushV1Path = Path.Combine(modDir, "weights", "ambush_v0_1_0.emw");
            string ambushEmwPath = File.Exists(ambushV2Path) ? ambushV2Path : ambushV1Path;
            bool usingAmbushV2 = File.Exists(ambushV2Path);

            if (!File.Exists(dllPath))
            {
                SetInitFailed($"Missing native DLL: {dllPath}");
                return;
            }
            if (!File.Exists(emwPath))
            {
                SetInitFailed($"Missing EMW weights: {emwPath}");
                return;
            }

            bool hasE2ew = File.Exists(e2ewPath);
            if (!hasE2ew)
            {
                EnemiesMindLog.Warn($"Optional allchar.e2ew not found at {e2ewPath}; Lookahead disabled (Raw Neural active).");
            }

            bool hasAmbushEmw = File.Exists(ambushEmwPath);
            if (!hasAmbushEmw)
            {
                EnemiesMindLog.Warn($"Optional ambush_v0_2_0.emw / ambush_v0_1_0.emw not found; Ambush Director disabled.");
            }
            else if (!usingAmbushV2)
            {
                EnemiesMindLog.Info($"ambush_v0_2_0.emw not found; falling back cleanly to ambush_v0_1_0.emw (Elite Ambush auto-disabled).");
            }

            IntPtr handle = NativeLibrary.Load(dllPath);
            IntPtr initPtr = NativeLibrary.GetExport(handle, "em_init");
            IntPtr decidePtr = NativeLibrary.GetExport(handle, "em_decide");
            IntPtr shutdownPtr = NativeLibrary.GetExport(handle, "em_shutdown");
            NativeLibrary.TryGetExport(handle, "em_last_error", out IntPtr errPtr);
            NativeLibrary.TryGetExport(handle, "em_ambush_init", out IntPtr ambushInitPtr);
            NativeLibrary.TryGetExport(handle, "em_ambush_supports_elite", out IntPtr ambushElitePtr);
            NativeLibrary.TryGetExport(handle, "em_ambush_decide", out IntPtr ambushDecidePtr);

            lock (_lifecycleLock)
            {
                _dllHandle = handle;
                _emInit = (delegate* unmanaged[Cdecl]<byte*, byte*, int>)initPtr;
                _emDecide = (delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int>)decidePtr;
                _emAmbushInit = ambushInitPtr != IntPtr.Zero
                    ? (delegate* unmanaged[Cdecl]<byte*, int>)ambushInitPtr
                    : null;
                _emAmbushSupportsElite = ambushElitePtr != IntPtr.Zero
                    ? (delegate* unmanaged[Cdecl]<int>)ambushElitePtr
                    : null;
                _emAmbushDecide = ambushDecidePtr != IntPtr.Zero
                    ? (delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int>)ambushDecidePtr
                    : null;
                _emShutdown = (delegate* unmanaged[Cdecl]<void>)shutdownPtr;
                _emLastError = errPtr != IntPtr.Zero
                    ? (delegate* unmanaged[Cdecl]<byte*, nuint, int>)errPtr
                    : null;
            }

            byte[] emwUtf8 = ToNullTerminatedUtf8(emwPath);
            byte[]? e2ewUtf8 = hasE2ew ? ToNullTerminatedUtf8(e2ewPath) : null;

            int rc;
            fixed (byte* pEmw = emwUtf8)
            fixed (byte* pE2ew = e2ewUtf8)
            {
                rc = _emInit(pEmw, pE2ew);
            }

            if (rc != 0)
            {
                string detail = ReadLastError();
                SetInitFailed($"em_init failed (code={rc}): {detail}");
                return;
            }

            bool ambushReady = false;
            bool eliteAmbushReady = false;
            if (hasAmbushEmw && _emAmbushInit != null && _emAmbushDecide != null)
            {
                byte[] ambushUtf8 = ToNullTerminatedUtf8(ambushEmwPath);
                int arc;
                fixed (byte* pAmbush = ambushUtf8)
                {
                    arc = _emAmbushInit(pAmbush);
                }
                if (arc == 0)
                {
                    ambushReady = true;
                    eliteAmbushReady = _emAmbushSupportsElite != null && _emAmbushSupportsElite() != 0;
                }
                else
                {
                    EnemiesMindLog.Warn($"em_ambush_init failed (code={arc}: {ReadLastError()}); Ambush Director disabled.");
                }
            }

            sw.Stop();
            lock (_statusLock)
            {
                _isInitializing = false;
                _isReady = true;
                _lookaheadReady = hasE2ew;
                _ambushReady = ambushReady;
                _eliteAmbushReady = eliteAmbushReady;
                _backend = "CPU Native";
                _version = ModConfig.ModVersion;
                _initError = null;
            }
            EnemiesMindLog.Info(
                $"Native CPU engine ready in {sw.Elapsed.TotalMilliseconds:0} ms " +
                $"(lookahead_ready={hasE2ew}, ambush_ready={ambushReady}, elite_ambush_ready={eliteAmbushReady}, model={Path.GetFileName(ambushEmwPath)}, dir={modDir}).");
            RaiseStatusChanged();
        }
        catch (Exception ex)
        {
            SetInitFailed($"Native init exception: {ex.Message}");
        }
    }

    private void SetInitFailed(string reason)
    {
        EnemiesMindLog.Warn($"{reason} — falling back cleanly to 100% Vanilla.");
        lock (_statusLock)
        {
            _isInitializing = false;
            _isReady = false;
            _lookaheadReady = false;
            _ambushReady = false;
            _eliteAmbushReady = false;
            _initError = reason;
        }
        RaiseStatusChanged();
    }

    /// <summary>
    /// Invoke native `em_decide` directly via P/Invoke. Returns `null` if native engine
    /// is not yet ready or on any error so gameplay cleanly falls back to Vanilla.
    /// </summary>
    public DecideResponse? Decide(Dictionary<string, object?> payload)
    {
        if (!IsReady)
        {
            return null;
        }

        delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int> decideFn;
        lock (_lifecycleLock)
        {
            decideFn = _emDecide;
        }
        if (decideFn == null)
        {
            return null;
        }

        var sw = Stopwatch.StartNew();
        try
        {
            string reqJson = JsonSerializer.Serialize(payload);
            byte[] reqBytes = ToNullTerminatedUtf8(reqJson);

            byte[] outBuf = new byte[DefaultOutBufBytes];
            int written;
            fixed (byte* pIn = reqBytes)
            fixed (byte* pOut = outBuf)
            {
                written = decideFn(pIn, pOut, (nuint)outBuf.Length);
            }

            if (written == -4)
            {
                outBuf = new byte[LargeOutBufBytes];
                fixed (byte* pIn = reqBytes)
                fixed (byte* pOut = outBuf)
                {
                    written = decideFn(pIn, pOut, (nuint)outBuf.Length);
                }
            }

            if (written <= 0)
            {
                string detail = ReadLastError();
                EnemiesMindLog.Warn($"em_decide failed (code={written}: {detail}); falling back to vanilla.");
                return null;
            }

            string respJson = Encoding.UTF8.GetString(outBuf, 0, written);
            DecideResponse? parsed = JsonSerializer.Deserialize<DecideResponse>(respJson);
            sw.Stop();

            if (parsed != null)
            {
                if (!string.IsNullOrEmpty(parsed.Warning))
                {
                    EnemiesMindLog.Warn($"em_decide warning: {parsed.Warning}");
                }
                double latency = parsed.LatencyMs > 0.0 ? parsed.LatencyMs : sw.Elapsed.TotalMilliseconds;
                string backend = !string.IsNullOrWhiteSpace(parsed.Backend) ? parsed.Backend : "CPU Native";
                lock (_statusLock)
                {
                    _lastLatencyMs = latency;
                    _lastUsedLookahead = parsed.UsedLookahead;
                    _lastLookaheadK = parsed.UsedLookahead ? (parsed.LookaheadK > 0 ? parsed.LookaheadK : 4) : 0;
                    _backend = backend;
                }
                RaiseStatusChanged();
            }

            return parsed;
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"NativeBridge.Decide exception ({ex.Message}); falling back to vanilla.");
            return null;
        }
    }

    /// <summary>
    /// Invoke native `em_ambush_decide` directly via P/Invoke. Returns `null` if ambush
    /// weights are unavailable or on any error so room entry stays 100% Vanilla.
    /// </summary>
    public AmbushDecideResponse? DecideAmbush(Dictionary<string, object?> payload)
    {
        if (!IsAmbushReady)
        {
            return null;
        }

        delegate* unmanaged[Cdecl]<byte*, byte*, nuint, int> ambushFn;
        lock (_lifecycleLock)
        {
            ambushFn = _emAmbushDecide;
        }
        if (ambushFn == null)
        {
            return null;
        }

        try
        {
            string reqJson = JsonSerializer.Serialize(payload);
            byte[] reqBytes = ToNullTerminatedUtf8(reqJson);

            byte[] outBuf = new byte[DefaultOutBufBytes];
            int written;
            fixed (byte* pIn = reqBytes)
            fixed (byte* pOut = outBuf)
            {
                written = ambushFn(pIn, pOut, (nuint)outBuf.Length);
            }

            if (written == -4)
            {
                outBuf = new byte[LargeOutBufBytes];
                fixed (byte* pIn = reqBytes)
                fixed (byte* pOut = outBuf)
                {
                    written = ambushFn(pIn, pOut, (nuint)outBuf.Length);
                }
            }

            if (written <= 0)
            {
                string detail = ReadLastError();
                EnemiesMindLog.Warn($"em_ambush_decide failed (code={written}: {detail}); skipping ambush.");
                return null;
            }

            string respJson = Encoding.UTF8.GetString(outBuf, 0, written);
            return JsonSerializer.Deserialize<AmbushDecideResponse>(respJson);
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"NativeBridge.DecideAmbush exception ({ex.Message}); skipping ambush.");
            return null;
        }
    }

    public void Shutdown()
    {
        try
        {
            delegate* unmanaged[Cdecl]<void> shutdownFn;
            lock (_lifecycleLock)
            {
                shutdownFn = _emShutdown;
                _emDecide = null;
                _emInit = null;
                _emAmbushInit = null;
                _emAmbushSupportsElite = null;
                _emAmbushDecide = null;
                _emShutdown = null;
                _emLastError = null;
            }
            lock (_statusLock)
            {
                _isReady = false;
                _isInitializing = false;
                _lookaheadReady = false;
                _ambushReady = false;
                _eliteAmbushReady = false;
            }
            if (shutdownFn != null)
            {
                shutdownFn();
            }
            IntPtr handle;
            lock (_lifecycleLock)
            {
                handle = _dllHandle;
                _dllHandle = IntPtr.Zero;
            }
            if (handle != IntPtr.Zero)
            {
                NativeLibrary.Free(handle);
            }
        }
        catch
        {
            // Never throw on process exit.
        }
    }

    private string ReadLastError()
    {
        try
        {
            delegate* unmanaged[Cdecl]<byte*, nuint, int> errFn;
            lock (_lifecycleLock)
            {
                errFn = _emLastError;
            }
            if (errFn == null)
            {
                return "";
            }
            byte[] buf = new byte[1024];
            int n;
            fixed (byte* p = buf)
            {
                n = errFn(p, (nuint)buf.Length);
            }
            return n > 0 ? Encoding.UTF8.GetString(buf, 0, n) : "";
        }
        catch
        {
            return "";
        }
    }

    private static byte[] ToNullTerminatedUtf8(string value)
    {
        int len = Encoding.UTF8.GetByteCount(value);
        byte[] buf = new byte[len + 1];
        Encoding.UTF8.GetBytes(value, 0, value.Length, buf, 0);
        buf[len] = 0;
        return buf;
    }

    private void RaiseStatusChanged()
    {
        try
        {
            StatusChanged?.Invoke();
        }
        catch
        {
            // Never throw into background or Harmony threads.
        }
    }
}
