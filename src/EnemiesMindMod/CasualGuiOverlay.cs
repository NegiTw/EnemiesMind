using System;
using System.Diagnostics;
using System.Threading;
using System.Threading.Tasks;
using Godot;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.Nodes;

namespace EnemiesMind;

/// <summary>
/// GUI #9 ("Heraldic Hanging Banner") — pure-code Godot 4 CanvasLayer (Layer = 97,
/// non-overlapping with SpireMentor's 98..101).
///
/// Strict input-safety contract (matching SimUiKit.cs):
///   - Containers, labels, spacers, and polygon backdrops: MouseFilter.Ignore
///   - Interactive buttons &amp; HSlider: MouseFilter.Stop, FocusMode.None
///   - Zero native TooltipText; zero _Process/_Draw overrides (plain Microsoft.NET.Sdk safe)
///   - Driven by Godot.Timer (500 ms) + event callbacks.
/// </summary>
public sealed class CasualGuiOverlay
{
    public static readonly CasualGuiOverlay Instance = new();

    private const int CanvasLayerIndex = 97;
    private const float RightMargin = 14f;
    private const float TopOffset = 98f;
    private const float CollapsedWidth = 172f;
    private const float CollapsedHeight = 30f;
    private const float ExpandedWidth = 218f;
    private const float PennantTailDepth = 34f;

    // Medieval Heraldic Crimson & Gold Palette (GUI #9 Spec)
    private static readonly Color CrimsonBody = new(0.169f, 0.059f, 0.078f, 0.95f);      // #2B0F14
    private static readonly Color CrimsonDeep = new(0.106f, 0.035f, 0.047f, 0.96f);      // #1B090C
    private static readonly Color CrimsonCollapsed = new(0.149f, 0.051f, 0.071f, 0.95f); // #260D12
    private static readonly Color CrimsonActive = new(0.369f, 0.094f, 0.133f, 0.97f);    // #5E1822
    private static readonly Color CrimsonHover = new(0.255f, 0.078f, 0.106f, 0.96f);
    private static readonly Color CrimsonActiveHover = new(0.45f, 0.12f, 0.17f, 0.98f);
    private static readonly Color BurgundyIdle = new(0.141f, 0.051f, 0.067f, 0.94f);     // #240D11

    private static readonly Color GoldOuter = new(0.784f, 0.608f, 0.235f, 1.0f);         // #C89B3C
    private static readonly Color GoldInner = new(0.478f, 0.357f, 0.133f, 0.95f);        // #7A5B22
    private static readonly Color GoldActive = new(0.941f, 0.780f, 0.369f, 1.0f);        // #F0C75E
    private static readonly Color GoldMutedBorder = new(0.420f, 0.306f, 0.137f, 0.95f);  // #6B4E23
    private static readonly Color GoldCreamText = new(1.0f, 0.949f, 0.800f, 1.0f);       // #FFF2CC
    private static readonly Color GoldParchment = new(0.749f, 0.659f, 0.510f, 1.0f);     // #BFA882
    private static readonly Color GoldDimText = new(0.620f, 0.540f, 0.420f, 0.95f);

    private static readonly Color FairIntelOnBorder = new(0.220f, 0.698f, 0.424f, 1.0f); // #38B26C
    private static readonly Color FairIntelOnFill = new(0.071f, 0.169f, 0.118f, 0.95f);  // #122B1E
    private static readonly Color FairIntelOnHover = new(0.102f, 0.235f, 0.165f, 0.98f);
    private static readonly Color FairIntelOnText = new(0.431f, 0.906f, 0.659f, 1.0f);   // #6EE7A8

    private static readonly Color FairIntelOffFill = new(0.118f, 0.078f, 0.086f, 0.94f); // #1E1416
    private static readonly Color FairIntelOffBorder = new(0.353f, 0.290f, 0.302f, 0.95f); // #5A4A4D
    private static readonly Color FairIntelOffText = new(0.541f, 0.478f, 0.490f, 1.0f);  // #8A7A7D

    private static readonly Color StatusOnline = new(0.290f, 0.871f, 0.502f, 1.0f);      // #4ADE80
    private static readonly Color StatusCoop = new(0.980f, 0.749f, 0.141f, 1.0f);        // #FBBF24
    private static readonly Color StatusOffline = new(0.937f, 0.267f, 0.267f, 1.0f);     // #EF4444
    private static readonly Color AmbushedBadgeFill = new(0.420f, 0.063f, 0.098f, 0.96f);   // #6B1019
    private static readonly Color AmbushedBadgeBorder = new(0.937f, 0.267f, 0.267f, 0.98f); // #EF4444
    private static readonly Color AmbushedBadgeText = new(1.0f, 0.875f, 0.850f, 1.0f);      // #FFDFD9

    private CanvasLayer? _layer;
    private Control? _rootControl;

    // Collapsed tab nodes
    private Control? _collapsedRoot;
    private Button? _collapsedButton;
    private Label? _collapsedDot;
    private Label? _collapsedText;
    private Polygon2D? _collapsedTailPoly;
    private Line2D? _collapsedTailBorder;

    // Expanded heraldic pennant banner nodes
    private Control? _expandedRoot;
    private Control? _backdropHolder;
    private Polygon2D? _bannerBodyPoly;
    private Polygon2D? _bannerLowerShadePoly;
    private Line2D? _outerGoldBorder;
    private Line2D? _innerGoldBorder;
    private Polygon2D? _topRodPoly;
    private Line2D? _topRodHighlight;
    private Node2D? _fringeContainer;
    private MarginContainer? _contentMargin;

    private Label? _statusDot;
    private Label? _telemetryLine;
    private Button? _btnOff;
    private Button? _btnRaw;
    private Button? _btnLookahead;
    private Label? _diffValueLabel;
    private HSlider? _diffSlider;
    private Button? _btnFairIntel;
    private Button? _btnAmbush;
    private PanelContainer? _ambushedBadgePanel;
    private Label? _ambushedBadgeLabel;
    private Godot.Timer? _refreshTimer;

    // Banner #6 + Animation #9 ("Peripheral Ambush Vignette", 2.1s, CanvasLayer 97, MouseFilter.Ignore)
    private const float AmbushAnimDurationSec = 2.10f;
    private const float AmbushEntryDelaySec = 0.30f;
    private const float AmbushShakeStartSec = 0.05f;
    private const float AmbushShakeDurationSec = 0.18f;
    private const float AmbushShakeAmplitudePx = 5.5f;
    private const int AmbushEmberCount = 34;

    private struct AmbushEmberParticle
    {
        public TextureRect Sprite;
        public float X;
        public float Y;
        public float Vx;
        public float Vy;
        public float Size;
        public float DelaySec;
        public float BaseAlpha;
        public Color Tint;
    }

    private Control? _ambushOverlayRoot;
    private TextureRect? _ambushEdgeVignette;
    private TextureRect? _ambushSmokeBand;
    private Control? _ambushEmberLayer;
    private Control? _ambushTitlePivot;
    private Label? _ambushTitleGlowLabel;
    private Label? _ambushTitleLabel;
    private TextureRect? _ambushDividerRect;
    private Label? _ambushSubtitleLabel;
    private FontVariation? _ambushTitleFontVar;
    private FontVariation? _ambushSubtitleFontVar;
    private SystemFont? _ambushSerifBold;
    private SystemFont? _ambushSerifSub;
    private ImageTexture? _ambushEdgeVignetteTex;
    private ImageTexture? _ambushSmokeBandTex;
    private ImageTexture? _ambushDividerTex;
    private ImageTexture? _ambushEmberTex;
    private AudioStreamWav? _ambushSfxStream;
    private AudioStreamPlayer? _ambushSfxPlayer;
    private AmbushEmberParticle[] _ambushEmbers = Array.Empty<AmbushEmberParticle>();
    private readonly System.Random _ambushRng = new();
    private readonly Stopwatch _ambushStopwatch = new();
    private bool _ambushAnimActive;
    private bool _processFrameConnected;
    private float _ambushEntryDelaySec;
    private bool _ambushSfxPlayed;
    private float _ambushLastSec;
    private float _ambushTitleFontPx = 88f;
    private int _ambushLastTitlePx = -1;
    private int _ambushLastSubPx = -1;
    private int _ambushLastGlyphSpacing = -1;
    private Vector2 _ambushTitleBasePos;
    private Vector2 _ambushDividerBasePos;
    private Callable _processFrameCallable;
    private Godot.Timer? _hotkeyTimer;
    private bool _altF8WasDown;

    // Pre-allocated reusable StyleBox cache (zero per-tick RefCounted allocations in Refresh())
    private StyleBoxEmpty? _styleEmpty;
    private StyleBoxFlat? _modeActiveNormal;
    private StyleBoxFlat? _modeActiveHover;
    private StyleBoxFlat? _modeActivePressed;
    private StyleBoxFlat? _modeIdleNormal;
    private StyleBoxFlat? _modeIdleHover;
    private StyleBoxFlat? _modeIdlePressed;
    private StyleBoxFlat? _fairOnNormal;
    private StyleBoxFlat? _fairOnHover;
    private StyleBoxFlat? _fairOnPressed;
    private StyleBoxFlat? _toggleOffNormal;
    private StyleBoxFlat? _toggleOffHover;
    private StyleBoxFlat? _ambushOnNormal;
    private StyleBoxFlat? _ambushOnHover;
    private StyleBoxFlat? _ambushOnPressed;
    private StyleBoxFlat? _ambushedBadgeStyle;

    // Dirty-check state for steady-state zero-churn Refresh()
    private EnemiesMindMode? _lastStyledMode;
    private bool? _lastFairIntelOn;
    private bool? _lastAmbushOn;
    private bool? _lastCombatAmbushed;
    private Color? _lastDotColor;

    private bool _syncingSlider;
    private float _lastBannerHeight = -1f;
    private float _lastViewportWidth = -1f;

    private CasualGuiOverlay()
    {
        ModConfig.Changed += () => RunOnMainThread(Refresh);
        NativeBridge.Instance.StatusChanged += () => RunOnMainThread(Refresh);
        FairIntelTracker.Changed += () => RunOnMainThread(Refresh);
        AmbushDirectorPatch.StateChanged += () => RunOnMainThread(Refresh);
    }

    public async Task InstallWhenReadyAsync()
    {
        try
        {
            using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(60));
            await WaitHelper.Until(() => NGame.Instance != null, cts.Token, TimeSpan.FromSeconds(60),
                "NGame.Instance did not appear for EnemiesMind GUI");
            Callable.From(BuildOverlay).CallDeferred();
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"GUI #9 install aborted: {ex.Message}");
        }
    }

    private void BuildOverlay()
    {
        if (_layer != null)
        {
            return;
        }
        try
        {
            Window root = ((SceneTree)Engine.GetMainLoop()).Root;
            _layer = new CanvasLayer
            {
                Name = "EnemiesMindHeraldicBannerLayer",
                Layer = CanvasLayerIndex,
            };

            _rootControl = new Control
            {
                Name = "EnemiesMindBannerAnchor",
                MouseFilter = Control.MouseFilterEnum.Ignore,
            };
            _layer.AddChild(_rootControl);

            EnsureCachedStyles();
            BuildCollapsedTab(_rootControl);
            BuildExpandedBanner(_rootControl);
            BuildAmbushBanner(_layer);

            _refreshTimer = new Godot.Timer
            {
                WaitTime = 0.5,
                OneShot = false,
                Autostart = true,
            };
            _refreshTimer.Connect(Godot.Timer.SignalName.Timeout, Callable.From(OnTimerTick));
            _layer.AddChild(_refreshTimer);

            // Lightweight non-intrusive Alt+F8 live preview hotkey poller (no _Input override needed)
            _hotkeyTimer = new Godot.Timer
            {
                WaitTime = 0.06,
                OneShot = false,
                Autostart = true,
            };
            _hotkeyTimer.Connect(Godot.Timer.SignalName.Timeout, Callable.From(PollPreviewHotkey));
            _layer.AddChild(_hotkeyTimer);

            root.AddChild(_layer);
            Refresh();
            EnemiesMindLog.Info("GUI #9 (Heraldic Hanging Banner) + AMBUSH! Banner #6 (Anim #9, Alt+F8 preview) installed on CanvasLayer 97.");
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Failed to build GUI #9 overlay: {ex}");
        }
    }

    // ------------------------------------------------------------------
    // Collapsed Compact Hanging Tab (~172 x 30 px)
    // ------------------------------------------------------------------

    private void BuildCollapsedTab(Control parent)
    {
        _collapsedRoot = new Control
        {
            Name = "CollapsedBannerTab",
            CustomMinimumSize = new Vector2(CollapsedWidth, CollapsedHeight + 8f),
            Size = new Vector2(CollapsedWidth, CollapsedHeight + 8f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };

        // Subtle heraldic pointed bottom notch behind the collapsed tab
        _collapsedTailPoly = new Polygon2D
        {
            Color = CrimsonCollapsed,
            Polygon = new[]
            {
                new Vector2(0f, 0f),
                new Vector2(CollapsedWidth, 0f),
                new Vector2(CollapsedWidth, CollapsedHeight),
                new Vector2(CollapsedWidth * 0.5f, CollapsedHeight + 7f),
                new Vector2(0f, CollapsedHeight),
            },
        };
        _collapsedTailBorder = new Line2D
        {
            DefaultColor = GoldOuter,
            Width = 1.6f,
            Closed = true,
            Points = new[]
            {
                new Vector2(0f, 0f),
                new Vector2(CollapsedWidth, 0f),
                new Vector2(CollapsedWidth, CollapsedHeight),
                new Vector2(CollapsedWidth * 0.5f, CollapsedHeight + 7f),
                new Vector2(0f, CollapsedHeight),
            },
        };
        _collapsedRoot.AddChild(_collapsedTailPoly);
        _collapsedRoot.AddChild(_collapsedTailBorder);

        _collapsedButton = new Button
        {
            Position = Vector2.Zero,
            CustomMinimumSize = new Vector2(CollapsedWidth, CollapsedHeight),
            Size = new Vector2(CollapsedWidth, CollapsedHeight),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
            Flat = true,
        };
        _collapsedButton.AddThemeStyleboxOverride("normal", _styleEmpty!);
        _collapsedButton.AddThemeStyleboxOverride("hover", MakeFlatBox(new Color(0.32f, 0.11f, 0.14f, 0.35f), Colors.Transparent, 0, 2));
        _collapsedButton.AddThemeStyleboxOverride("pressed", MakeFlatBox(new Color(0.10f, 0.03f, 0.04f, 0.45f), Colors.Transparent, 0, 2));
        _collapsedButton.AddThemeStyleboxOverride("focus", _styleEmpty!);
        _collapsedButton.Connect(BaseButton.SignalName.Pressed, Callable.From(() =>
        {
            ModConfig.BannerExpanded = true;
        }));
        _collapsedRoot.AddChild(_collapsedButton);

        var row = new HBoxContainer
        {
            Position = new Vector2(8f, 0f),
            CustomMinimumSize = new Vector2(CollapsedWidth - 16f, CollapsedHeight),
            Size = new Vector2(CollapsedWidth - 16f, CollapsedHeight),
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Alignment = BoxContainer.AlignmentMode.Center,
        };
        row.AddThemeConstantOverride("separation", 6);

        _collapsedDot = MakeLabel("●", StatusOffline, 12);
        _collapsedText = MakeLabel("EM • RAW", GoldActive, 12);
        _collapsedText.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        _collapsedText.HorizontalAlignment = HorizontalAlignment.Center;
        Label chevron = MakeLabel("▾", GoldOuter, 13);

        row.AddChild(_collapsedDot);
        row.AddChild(_collapsedText);
        row.AddChild(chevron);
        _collapsedRoot.AddChild(row);

        parent.AddChild(_collapsedRoot);
    }

    // ------------------------------------------------------------------
    // Expanded Heraldic Hanging Pennant Banner (~206 px wide)
    // ------------------------------------------------------------------

    private void BuildExpandedBanner(Control parent)
    {
        _expandedRoot = new Control
        {
            Name = "ExpandedHeraldicBanner",
            CustomMinimumSize = new Vector2(ExpandedWidth, 260f),
            Size = new Vector2(ExpandedWidth, 260f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };

        // Backdrop polygon/line holder (pure Node2D children: zero _Draw override needed!)
        _backdropHolder = new Control
        {
            Name = "PennantBackdrop",
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _bannerBodyPoly = new Polygon2D { Color = CrimsonBody };
        _bannerLowerShadePoly = new Polygon2D { Color = CrimsonDeep };
        _outerGoldBorder = new Line2D { DefaultColor = GoldOuter, Width = 2.2f, Closed = true };
        _innerGoldBorder = new Line2D { DefaultColor = GoldInner, Width = 1.1f, Closed = true };
        _topRodPoly = new Polygon2D { Color = GoldOuter };
        _topRodHighlight = new Line2D { DefaultColor = GoldActive, Width = 1.2f, Closed = false };
        _fringeContainer = new Node2D { Name = "GoldFringe" };

        _backdropHolder.AddChild(_bannerBodyPoly);
        _backdropHolder.AddChild(_bannerLowerShadePoly);
        _backdropHolder.AddChild(_fringeContainer);
        _backdropHolder.AddChild(_outerGoldBorder);
        _backdropHolder.AddChild(_innerGoldBorder);
        _backdropHolder.AddChild(_topRodPoly);
        _backdropHolder.AddChild(_topRodHighlight);
        _expandedRoot.AddChild(_backdropHolder);

        // Foreground content container
        _contentMargin = new MarginContainer
        {
            Position = new Vector2(0f, 6f),
            CustomMinimumSize = new Vector2(ExpandedWidth, 0f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _contentMargin.AddThemeConstantOverride("margin_left", 12);
        _contentMargin.AddThemeConstantOverride("margin_right", 12);
        _contentMargin.AddThemeConstantOverride("margin_top", 8);
        _contentMargin.AddThemeConstantOverride("margin_bottom", 10);

        var vbox = new VBoxContainer
        {
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        vbox.AddThemeConstantOverride("separation", 6);
        _contentMargin.AddChild(vbox);

        // 1. Header Row: mini gold shield + ENEMIESMIND + collapse button (▴)
        var headerRow = new HBoxContainer { MouseFilter = Control.MouseFilterEnum.Ignore };
        headerRow.AddThemeConstantOverride("separation", 5);

        Control shieldIcon = BuildMiniShieldIcon();
        Label title = MakeLabel("ENEMIESMIND", GoldActive, 13);
        title.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        title.HorizontalAlignment = HorizontalAlignment.Center;

        Button collapseBtn = new()
        {
            Text = "▴",
            CustomMinimumSize = new Vector2(22f, 22f),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
        };
        collapseBtn.AddThemeStyleboxOverride("normal", MakeFlatBox(Colors.Transparent, Colors.Transparent, 0, 3));
        collapseBtn.AddThemeStyleboxOverride("hover", MakeFlatBox(CrimsonHover, GoldOuter, 1, 3));
        collapseBtn.AddThemeStyleboxOverride("pressed", MakeFlatBox(CrimsonDeep, GoldActive, 1, 3));
        collapseBtn.AddThemeStyleboxOverride("focus", _styleEmpty!);
        collapseBtn.AddThemeColorOverride("font_color", GoldActive);
        collapseBtn.AddThemeColorOverride("font_hover_color", GoldCreamText);
        collapseBtn.AddThemeFontSizeOverride("font_size", 13);
        collapseBtn.Connect(BaseButton.SignalName.Pressed, Callable.From(() =>
        {
            ModConfig.BannerExpanded = false;
        }));

        headerRow.AddChild(shieldIcon);
        headerRow.AddChild(title);
        headerRow.AddChild(collapseBtn);
        vbox.AddChild(headerRow);

        // 2. Thin Gold Divider + Live Telemetry Row
        vbox.AddChild(MakeGoldDivider());

        var telemRow = new HBoxContainer { MouseFilter = Control.MouseFilterEnum.Ignore };
        telemRow.AddThemeConstantOverride("separation", 4);

        _statusDot = MakeLabel("●", StatusCoop, 10);
        _telemetryLine = MakeLabel($"Loading Native... | v{ModConfig.ModVersion}", GoldParchment, 10);
        _telemetryLine.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;

        telemRow.AddChild(_statusDot);
        telemRow.AddChild(_telemetryLine);
        vbox.AddChild(telemRow);

        vbox.AddChild(MakeGoldDivider());

        // 3. 3 Stacked Mode Buttons (height 28px each)
        _btnOff = MakeModeButton("OFF (VANILLA)", () => ModConfig.Mode = EnemiesMindMode.Off);
        _btnRaw = MakeModeButton("RAW NEURAL", () => ModConfig.Mode = EnemiesMindMode.RawNeural);
        _btnLookahead = MakeModeButton("LOOKAHEAD", () => ModConfig.Mode = EnemiesMindMode.Lookahead);
        vbox.AddChild(_btnOff);
        vbox.AddChild(_btnRaw);
        vbox.AddChild(_btnLookahead);

        // 4. Difficulty Slider Section
        var diffHeader = new HBoxContainer { MouseFilter = Control.MouseFilterEnum.Ignore };
        diffHeader.AddThemeConstantOverride("separation", 4);
        Label diffCaption = MakeLabel("Difficulty:", GoldParchment, 11);
        _diffValueLabel = MakeLabel(ModConfig.DifficultyLabel, GoldActive, 11);
        _diffValueLabel.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        _diffValueLabel.HorizontalAlignment = HorizontalAlignment.Right;
        diffHeader.AddChild(diffCaption);
        diffHeader.AddChild(_diffValueLabel);
        vbox.AddChild(diffHeader);

        _diffSlider = new HSlider
        {
            MinValue = 0,
            MaxValue = 2,
            Step = 1,
            Value = ModConfig.DifficultyTier,
            TickCount = 3,
            TicksOnBorders = true,
            CustomMinimumSize = new Vector2(0f, 18f),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
        };
        _diffSlider.AddThemeStyleboxOverride("slider", MakeFlatBox(new Color(0.10f, 0.04f, 0.05f, 0.95f), GoldInner, 1, 3));
        _diffSlider.AddThemeStyleboxOverride("grabber_area", MakeFlatBox(GoldOuter, GoldActive, 1, 3));
        _diffSlider.AddThemeStyleboxOverride("grabber_area_highlight", MakeFlatBox(GoldActive, GoldCreamText, 1, 3));
        _diffSlider.Connect(Godot.Range.SignalName.ValueChanged, Callable.From((double v) =>
        {
            if (_syncingSlider) return;
            ModConfig.DifficultyTier = (int)Math.Round(v);
        }));
        vbox.AddChild(_diffSlider);

        // Compact 3-tier tick captions underneath slider (UX Fix 1: Left=Kasual, Center=Normal, Right=Hardcore)
        var tickRow = new HBoxContainer { MouseFilter = Control.MouseFilterEnum.Ignore };
        tickRow.AddThemeConstantOverride("separation", 2);
        Label t0 = MakeLabel("Kasual\nT=0.8", GoldDimText, 9);
        t0.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        t0.HorizontalAlignment = HorizontalAlignment.Left;
        Label t1 = MakeLabel("Normal\nT=0.4", GoldDimText, 9);
        t1.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        t1.HorizontalAlignment = HorizontalAlignment.Center;
        Label t2 = MakeLabel("Hardcore\nT=0.0", GoldDimText, 9);
        t2.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        t2.HorizontalAlignment = HorizontalAlignment.Right;
        tickRow.AddChild(t0);
        tickRow.AddChild(t1);
        tickRow.AddChild(t2);
        vbox.AddChild(tickRow);

        // 5. FairIntel Memory Toggle Button right above pointed pennant tail
        _btnFairIntel = new Button
        {
            Text = "FairIntel: ON (0C / 0R)",
            CustomMinimumSize = new Vector2(0f, 30f),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
        };
        _btnFairIntel.AddThemeFontSizeOverride("font_size", 11);
        _btnFairIntel.AddThemeStyleboxOverride("focus", _styleEmpty!);
        _btnFairIntel.Connect(BaseButton.SignalName.Pressed, Callable.From(() =>
        {
            ModConfig.UseFairIntel = !ModConfig.UseFairIntel;
        }));
        vbox.AddChild(_btnFairIntel);

        // 6. Independent Ambush Director Toggle Button directly below FairIntel (zero-spoiler: no quota/pt numbers)
        _btnAmbush = new Button
        {
            Text = ModConfig.AmbushEnabled ? "AMBUSH: ON" : "AMBUSH: OFF",
            CustomMinimumSize = new Vector2(0f, 30f),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
        };
        _btnAmbush.AddThemeFontSizeOverride("font_size", 11);
        _btnAmbush.AddThemeStyleboxOverride("focus", _styleEmpty!);
        _btnAmbush.AddThemeColorOverride("font_outline_color", Colors.Black);
        _btnAmbush.AddThemeConstantOverride("outline_size", 2);
        _btnAmbush.Connect(BaseButton.SignalName.Pressed, Callable.From(() =>
        {
            ModConfig.AmbushEnabled = !ModConfig.AmbushEnabled;
        }));
        vbox.AddChild(_btnAmbush);

        // 7. Persistent In-Combat AMBUSHED Badge (pre-cached StyleBoxFlat, dirty-checked visibility)
        _ambushedBadgePanel = new PanelContainer
        {
            Name = "AmbushedStatusBadge",
            Visible = false,
            CustomMinimumSize = new Vector2(0f, 24f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _ambushedBadgePanel.AddThemeStyleboxOverride("panel", _ambushedBadgeStyle!);
        _ambushedBadgeLabel = MakeLabel("◆  AMBUSHED  ◆", AmbushedBadgeText, 10);
        _ambushedBadgeLabel.HorizontalAlignment = HorizontalAlignment.Center;
        _ambushedBadgeLabel.VerticalAlignment = VerticalAlignment.Center;
        _ambushedBadgeLabel.SizeFlagsHorizontal = Control.SizeFlags.ExpandFill;
        _ambushedBadgePanel.AddChild(_ambushedBadgeLabel);
        vbox.AddChild(_ambushedBadgePanel);

        _expandedRoot.AddChild(_contentMargin);
        parent.AddChild(_expandedRoot);
    }

    // ------------------------------------------------------------------
    // Combat-Start "AMBUSH!" Overlay — Banner #6 + Animation #9 (2.10s)
    // Ported from tools/ambust_banner_6_animations.html (Non-Blocking, 60fps)
    // ------------------------------------------------------------------

    private void BuildAmbushBanner(CanvasLayer layer)
    {
        _processFrameCallable = Callable.From(OnAmbushProcessFrame);

        _ambushOverlayRoot = new Control
        {
            Name = "EnemiesMindAmbushBanner6",
            Position = Vector2.Zero,
            Size = new Vector2(1920f, 1080f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
            ClipContents = true,
            Visible = false,
        };

        // 1. Peripheral Crimson Vignette (.b6-edge-vignette — Animation #9 signature pulse)
        _ambushEdgeVignetteTex ??= BuildEdgeVignetteTexture(128, 128);
        _ambushEdgeVignette = new TextureRect
        {
            Name = "B6EdgeVignette",
            Texture = _ambushEdgeVignetteTex,
            ExpandMode = TextureRect.ExpandModeEnum.IgnoreSize,
            StretchMode = TextureRect.StretchModeEnum.Scale,
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Modulate = new Color(1f, 1f, 1f, 0f),
        };
        _ambushOverlayRoot.AddChild(_ambushEdgeVignette);

        // 2. Boxless Pitch-Black Smoky Horizontal Mist Band (.b6-smoke-band + wisps)
        _ambushSmokeBandTex ??= BuildSmokeBandTexture(256, 128);
        _ambushSmokeBand = new TextureRect
        {
            Name = "B6SmokeBand",
            Texture = _ambushSmokeBandTex,
            ExpandMode = TextureRect.ExpandModeEnum.IgnoreSize,
            StretchMode = TextureRect.StretchModeEnum.Scale,
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Modulate = new Color(1f, 1f, 1f, 0f),
        };
        _ambushOverlayRoot.AddChild(_ambushSmokeBand);

        // 3. Drifting Crimson/Orange Embers Pool (34 sprites, zero per-frame allocations)
        _ambushEmberLayer = new Control
        {
            Name = "B6Embers",
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _ambushEmberTex ??= BuildEmberDotTexture(16);
        _ambushEmbers = new AmbushEmberParticle[AmbushEmberCount];
        for (int i = 0; i < AmbushEmberCount; i++)
        {
            var sprite = new TextureRect
            {
                Texture = _ambushEmberTex,
                ExpandMode = TextureRect.ExpandModeEnum.IgnoreSize,
                StretchMode = TextureRect.StretchModeEnum.Scale,
                MouseFilter = Control.MouseFilterEnum.Ignore,
                Visible = false,
            };
            _ambushEmberLayer.AddChild(sprite);
            _ambushEmbers[i].Sprite = sprite;
        }
        _ambushOverlayRoot.AddChild(_ambushEmberLayer);

        // 4. Crimson Serif Fonts (Cinzel / Georgia serif fallback — zero external assets)
        _ambushSerifBold ??= new SystemFont
        {
            FontNames = new[] { "Cinzel", "Georgia", "Palatino Linotype", "Book Antiqua", "Times New Roman", "serif" },
            FontWeight = 900,
        };
        _ambushSerifSub ??= new SystemFont
        {
            FontNames = new[] { "Cinzel", "Georgia", "Palatino Linotype", "Book Antiqua", "Times New Roman", "serif" },
            FontWeight = 700,
        };
        _ambushTitleFontVar ??= new FontVariation
        {
            BaseFont = _ambushSerifBold,
            SpacingGlyph = 6,
        };
        _ambushSubtitleFontVar ??= new FontVariation
        {
            BaseFont = _ambushSerifSub,
            SpacingGlyph = 2,
        };

        // 5. Razor-Sharp Crimson Serif Title Pivot (.b6-title-wrap)
        _ambushTitlePivot = new Control
        {
            Name = "B6TitlePivot",
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Modulate = new Color(1f, 1f, 1f, 0f),
        };

        // Outer crimson glow aura behind main title (enhanced contrast on bright arenas)
        _ambushTitleGlowLabel = new Label
        {
            Text = "AMBUSH!",
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _ambushTitleGlowLabel.AddThemeFontOverride("font", _ambushTitleFontVar);
        _ambushTitleGlowLabel.AddThemeFontSizeOverride("font_size", 88);
        _ambushTitleGlowLabel.AddThemeColorOverride("font_color", new Color(0.90f, 0.14f, 0.16f, 0.50f));
        _ambushTitleGlowLabel.AddThemeColorOverride("font_outline_color", new Color(0.76f, 0.10f, 0.12f, 0.44f));
        _ambushTitleGlowLabel.AddThemeConstantOverride("outline_size", 13);
        _ambushTitlePivot.AddChild(_ambushTitleGlowLabel);

        // Primary razor-sharp blood-crimson serif title (#EF233C .. #7F1D1D, chiseled #230305 bevel + black drop shadow)
        _ambushTitleLabel = new Label
        {
            Text = "AMBUSH!",
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        _ambushTitleLabel.AddThemeFontOverride("font", _ambushTitleFontVar);
        _ambushTitleLabel.AddThemeFontSizeOverride("font_size", 88);
        _ambushTitleLabel.AddThemeColorOverride("font_color", new Color(0.92f, 0.13f, 0.21f, 1.0f)); // vivid blood crimson
        _ambushTitleLabel.AddThemeColorOverride("font_outline_color", new Color(0.11f, 0.01f, 0.02f, 0.99f));
        _ambushTitleLabel.AddThemeConstantOverride("outline_size", 5);
        _ambushTitleLabel.AddThemeColorOverride("font_shadow_color", new Color(0f, 0f, 0f, 0.98f));
        _ambushTitleLabel.AddThemeConstantOverride("shadow_offset_x", 0);
        _ambushTitleLabel.AddThemeConstantOverride("shadow_offset_y", 6);
        _ambushTitleLabel.AddThemeConstantOverride("shadow_outline_size", 8);
        _ambushTitlePivot.AddChild(_ambushTitleLabel);
        _ambushOverlayRoot.AddChild(_ambushTitlePivot);

        // 6. Razor-Thin Glowing Blood-Red Horizontal Divider Line (.b6-divider)
        _ambushDividerTex ??= BuildCrimsonDividerTexture(256, 18);
        _ambushDividerRect = new TextureRect
        {
            Name = "B6CrimsonDivider",
            Texture = _ambushDividerTex,
            ExpandMode = TextureRect.ExpandModeEnum.IgnoreSize,
            StretchMode = TextureRect.StretchModeEnum.Scale,
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Modulate = new Color(1f, 1f, 1f, 0f),
        };
        _ambushOverlayRoot.AddChild(_ambushDividerRect);

        // 7. Pale-Ivory Serif Subtitle (.b6-subtitle: #E5DCCB, zero-spoiler swap reveal)
        _ambushSubtitleLabel = new Label
        {
            Name = "B6Subtitle",
            Text = "Swapped Out Preview Encounter • FairIntel 14C / 5R",
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Modulate = new Color(1f, 1f, 1f, 0f),
        };
        _ambushSubtitleLabel.AddThemeFontOverride("font", _ambushSubtitleFontVar);
        _ambushSubtitleLabel.AddThemeFontSizeOverride("font_size", 21);
        _ambushSubtitleLabel.AddThemeColorOverride("font_color", new Color(0.91f, 0.87f, 0.80f, 1.0f));
        _ambushSubtitleLabel.AddThemeColorOverride("font_outline_color", new Color(0f, 0f, 0f, 0.98f));
        _ambushSubtitleLabel.AddThemeConstantOverride("outline_size", 4);
        _ambushSubtitleLabel.AddThemeColorOverride("font_shadow_color", new Color(0f, 0f, 0f, 0.96f));
        _ambushSubtitleLabel.AddThemeConstantOverride("shadow_offset_x", 0);
        _ambushSubtitleLabel.AddThemeConstantOverride("shadow_offset_y", 3);
        _ambushOverlayRoot.AddChild(_ambushSubtitleLabel);

        // 8. Layered Procedural Dark-Impact SFX Player (cached ONCE — zero per-trigger allocation)
        try
        {
            _ambushSfxStream ??= BuildDarkImpactAudioStream();
            _ambushSfxPlayer = new AudioStreamPlayer
            {
                Name = "B6DarkImpactSfx",
                Stream = _ambushSfxStream,
                VolumeDb = 0.5f,
            };
            layer.AddChild(_ambushSfxPlayer);
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Ambush SFX init skipped: {ex.Message}");
            _ambushSfxPlayer = null;
        }

        layer.AddChild(_ambushOverlayRoot);
    }

    private void PollPreviewHotkey()
    {
        try
        {
            bool down = Input.IsKeyPressed(Key.Alt) && Input.IsKeyPressed(Key.F8);
            if (down && !_altF8WasDown)
            {
                int seenC = FairIntelTracker.UniqueCardsCount;
                int seenR = FairIntelTracker.UniqueRelicsCount;
                var previewInfo = (seenC > 0 || seenR > 0)
                    ? new AmbushBannerInfo(seenC, seenR, "PREVIEW", "Preview Encounter")
                    : new AmbushBannerInfo(14, 5, "PREVIEW", "Preview Encounter");
                EnemiesMindLog.Info(
                    $"Previewing AMBUSH! Banner #6 + Animation #9 (Alt+F8): " +
                    $"Swapped Out {previewInfo.OriginalEncounterName} • FairIntel {previewInfo.SeenCards}C / {previewInfo.SeenRelics}R");
                ShowAmbushBanner(previewInfo, entryDelaySec: 0f);
            }
            _altF8WasDown = down;
        }
        catch
        {
            // Never throw from hotkey poller.
        }
    }

    public void ShowAmbushBanner(AmbushBannerInfo info, float entryDelaySec = AmbushEntryDelaySec)
    {
        RunOnMainThread(() =>
        {
            if (_ambushOverlayRoot == null || _ambushSubtitleLabel == null || _layer == null
                || _ambushEdgeVignette == null || _ambushSmokeBand == null || _ambushTitlePivot == null
                || _ambushTitleLabel == null || _ambushTitleGlowLabel == null || _ambushDividerRect == null
                || _ambushEmberLayer == null)
            {
                return;
            }
            try
            {
                Viewport? vp = _layer.GetViewport();
                Vector2 vpSize = vp != null ? vp.GetVisibleRect().Size : new Vector2(1920f, 1080f);
                if (vpSize.X < 100f || vpSize.Y < 100f)
                {
                    vpSize = new Vector2(1920f, 1080f);
                }

                // Layout full-viewport Banner #6 cleanly above screen center (34% height) to avoid "Battle Start" overlap
                float w = vpSize.X;
                float h = vpSize.Y;
                float centerY = h * 0.34f;

                _ambushOverlayRoot.Position = Vector2.Zero;
                _ambushOverlayRoot.Size = vpSize;

                _ambushEdgeVignette.Position = Vector2.Zero;
                _ambushEdgeVignette.Size = vpSize;

                // Smoke band: left -8%..108%, height 48% centered at centerY
                float smokeW = w * 1.16f;
                float smokeH = Math.Clamp(h * 0.48f, 240f, 540f);
                _ambushSmokeBand.Position = new Vector2(-w * 0.08f, centerY - smokeH * 0.5f);
                _ambushSmokeBand.Size = new Vector2(smokeW, smokeH);
                _ambushSmokeBand.PivotOffset = new Vector2(smokeW * 0.5f, smokeH * 0.5f);

                _ambushEmberLayer.Position = Vector2.Zero;
                _ambushEmberLayer.Size = vpSize;

                // Higher-impact responsive font sizing (~+28% larger AMBUSH! title)
                int titlePx = (int)Math.Round(Math.Clamp(w * 0.059f, 56f, 100f));
                int subPx = (int)Math.Round(Math.Clamp(w * 0.013f, 16f, 23f));
                _ambushTitleFontPx = titlePx;
                _ambushLastGlyphSpacing = -1;

                if (titlePx != _ambushLastTitlePx)
                {
                    _ambushTitleLabel.AddThemeFontSizeOverride("font_size", titlePx);
                    _ambushTitleGlowLabel.AddThemeFontSizeOverride("font_size", titlePx);
                    _ambushLastTitlePx = titlePx;
                }
                if (subPx != _ambushLastSubPx)
                {
                    _ambushSubtitleLabel.AddThemeFontSizeOverride("font_size", subPx);
                    _ambushLastSubPx = subPx;
                }

                string origName = string.IsNullOrWhiteSpace(info.OriginalEncounterName)
                    ? "Unknown Encounter"
                    : info.OriginalEncounterName.Trim();
                _ambushSubtitleLabel.Text = $"Swapped Out {origName} • FairIntel {info.SeenCards}C / {info.SeenRelics}R";

                float titleBoxW = w * 0.90f;
                float titleBoxH = titlePx * 1.42f;
                _ambushTitleBasePos = new Vector2((w - titleBoxW) * 0.5f, centerY - titleBoxH * 0.66f);
                _ambushTitlePivot.Position = _ambushTitleBasePos;
                _ambushTitlePivot.Size = new Vector2(titleBoxW, titleBoxH);
                _ambushTitlePivot.PivotOffset = new Vector2(titleBoxW * 0.5f, titleBoxH * 0.5f);
                _ambushTitleLabel.Position = Vector2.Zero;
                _ambushTitleLabel.Size = new Vector2(titleBoxW, titleBoxH);
                _ambushTitleGlowLabel.Position = Vector2.Zero;
                _ambushTitleGlowLabel.Size = new Vector2(titleBoxW, titleBoxH);

                // Divider centered directly below title
                float divW = Math.Min(w * 0.58f, 620f);
                float divH = 18f;
                float divY = _ambushTitleBasePos.Y + titleBoxH * 0.86f;
                _ambushDividerBasePos = new Vector2((w - divW) * 0.5f, divY);
                _ambushDividerRect.Position = _ambushDividerBasePos;
                _ambushDividerRect.Size = new Vector2(divW, divH);
                _ambushDividerRect.PivotOffset = new Vector2(divW * 0.5f, divH * 0.5f);

                // Subtitle centered directly below divider
                float subW = w * 0.86f;
                float subH = subPx * 1.85f;
                _ambushSubtitleLabel.Position = new Vector2((w - subW) * 0.5f, divY + divH + 4f);
                _ambushSubtitleLabel.Size = new Vector2(subW, subH);

                // Seed 34 drifting embers across upper-center band
                float spreadX = w * 0.56f;
                float spreadY = h * 0.14f;
                for (int i = 0; i < _ambushEmbers.Length; i++)
                {
                    ref AmbushEmberParticle p = ref _ambushEmbers[i];
                    p.X = w * 0.5f + ((float)_ambushRng.NextDouble() - 0.5f) * spreadX;
                    p.Y = (centerY + h * 0.03f) + ((float)_ambushRng.NextDouble() - 0.5f) * spreadY;
                    p.Vx = ((float)_ambushRng.NextDouble() - 0.5f) * 28f;
                    p.Vy = -(16f + (float)_ambushRng.NextDouble() * 64f);
                    p.Size = (3.8f + (float)_ambushRng.NextDouble() * 5.6f);
                    p.DelaySec = (float)_ambushRng.NextDouble() * 0.26f;
                    p.BaseAlpha = 0.50f + (float)_ambushRng.NextDouble() * 0.48f;
                    bool isOrange = _ambushRng.NextDouble() > 0.55;
                    p.Tint = isOrange
                        ? new Color(0.984f, 0.573f, 0.235f, 1f) // rgb(251,146,60)
                        : new Color(0.937f, 0.137f, 0.235f, 1f); // rgb(239,35,60)
                    p.Sprite.Size = new Vector2(p.Size, p.Size);
                    p.Sprite.Position = new Vector2(p.X - p.Size * 0.5f, p.Y - p.Size * 0.5f);
                    p.Sprite.Modulate = new Color(p.Tint.R, p.Tint.G, p.Tint.B, 0f);
                    p.Sprite.Visible = true;
                }

                // Start Animation #9 cleanly (after optional 0.30s entry delay on live combat start)
                _ambushEntryDelaySec = Math.Max(0f, entryDelaySec);
                _ambushSfxPlayed = false;
                _ambushStopwatch.Restart();
                _ambushLastSec = 0f;
                _ambushAnimActive = true;
                _ambushOverlayRoot.Visible = true;
                ApplyAmbushAnim9Frame(0f, 0f);
                EnsureProcessFrameConnected(true);

                if (_ambushEntryDelaySec <= 0f)
                {
                    TriggerAmbushSfxOnce();
                }
            }
            catch (Exception ex)
            {
                EnemiesMindLog.Warn($"ShowAmbushBanner error: {ex.Message}");
            }
        });
    }

    private void TriggerAmbushSfxOnce()
    {
        if (_ambushSfxPlayed)
        {
            return;
        }
        _ambushSfxPlayed = true;
        try
        {
            _ambushSfxPlayer?.Play();
        }
        catch
        {
            // Ignore audio errors cleanly.
        }
    }

    private void OnAmbushProcessFrame()
    {
        if (!_ambushAnimActive)
        {
            EnsureProcessFrameConnected(false);
            return;
        }
        try
        {
            float rawElapsed = (float)_ambushStopwatch.Elapsed.TotalSeconds;
            if (rawElapsed < _ambushEntryDelaySec)
            {
                return;
            }
            TriggerAmbushSfxOnce();

            float elapsed = rawElapsed - _ambushEntryDelaySec;
            float dt = Math.Clamp(elapsed - _ambushLastSec, 0f, 0.05f);
            _ambushLastSec = elapsed;

            if (elapsed >= AmbushAnimDurationSec)
            {
                HideAmbushBanner();
                return;
            }
            ApplyAmbushAnim9Frame(elapsed, dt);
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"Ambush Anim #9 frame error: {ex.Message}");
            HideAmbushBanner();
        }
    }

    /// <summary>
    /// Keyframe evaluator for Animation #9 ("Peripheral Ambush Vignette", 2.10s)
    /// with deepened dark backdrop/crimson vignette and crisp 0.18s impact micro-shake.
    /// </summary>
    private void ApplyAmbushAnim9Frame(float elapsed, float dt)
    {
        float p = Math.Clamp(elapsed / AmbushAnimDurationSec, 0f, 1f);

        // 1. a9-edge (deepened ease-out piecewise peripheral crimson pulse)
        float edgeAlpha;
        if (p < 0.10f)
            edgeAlpha = Lerp(0f, 1.00f, EaseOutQuad(p / 0.10f));
        else if (p < 0.24f)
            edgeAlpha = Lerp(1.00f, 0.55f, EaseOutQuad((p - 0.10f) / 0.14f));
        else if (p < 0.38f)
            edgeAlpha = Lerp(0.55f, 0.92f, EaseOutQuad((p - 0.24f) / 0.14f));
        else if (p < 0.78f)
            edgeAlpha = Lerp(0.92f, 0.42f, EaseOutQuad((p - 0.38f) / 0.40f));
        else
            edgeAlpha = Lerp(0.42f, 0f, EaseOutQuad((p - 0.78f) / 0.22f));
        if (_ambushEdgeVignette != null)
        {
            _ambushEdgeVignette.Modulate = new Color(1f, 1f, 1f, edgeAlpha);
        }

        // 2. a9-smoke (deepened dark smoky horizontal backdrop for crisp readability on bright arenas)
        float smokeAlpha;
        float smokeScaleY;
        if (p < 0.12f)
        {
            float t = EaseOutQuad(p / 0.12f);
            smokeAlpha = Lerp(0f, 1.00f, t);
            smokeScaleY = Lerp(0.85f, 1.00f, t);
        }
        else if (p < 0.80f)
        {
            float t = (p - 0.12f) / 0.68f;
            smokeAlpha = Lerp(1.00f, 0.97f, t);
            smokeScaleY = 1.00f;
        }
        else
        {
            float t = EaseOutQuad((p - 0.80f) / 0.20f);
            smokeAlpha = Lerp(0.97f, 0f, t);
            smokeScaleY = 1.00f;
        }
        if (_ambushSmokeBand != null)
        {
            _ambushSmokeBand.Modulate = new Color(1f, 1f, 1f, smokeAlpha);
            _ambushSmokeBand.Scale = new Vector2(1f, smokeScaleY);
        }

        // Crisp, damped 0.18s impact micro-shake (±5.5 px peak, non-nauseating)
        Vector2 shakeOffset = Vector2.Zero;
        if (elapsed >= AmbushShakeStartSec && elapsed <= AmbushShakeStartSec + AmbushShakeDurationSec)
        {
            float u = (elapsed - AmbushShakeStartSec) / AmbushShakeDurationSec;
            float decay = (1f - u) * (1f - u);
            float amp = AmbushShakeAmplitudePx * decay;
            float sx = MathF.Sin(u * MathF.PI * 5.0f) * amp;
            float sy = MathF.Cos(u * MathF.PI * 7.0f) * (amp * 0.42f);
            shakeOffset = new Vector2(sx, sy);
        }

        // 3. a9-title (cubic-bezier(0.22, 1, 0.36, 1) ease-out: scale 0.90->0.96->1.07->1.11, tracking 0.08->0.12->0.21->0.25em)
        float titleAlpha;
        float titleScale;
        float letterSpacingEm;
        if (p < 0.16f)
        {
            float t = EaseOutCubic(p / 0.16f);
            titleAlpha = Lerp(0f, 1f, t);
            titleScale = Lerp(0.90f, 0.96f, t);
            letterSpacingEm = Lerp(0.08f, 0.12f, t);
        }
        else if (p < 0.80f)
        {
            float t = EaseOutCubic((p - 0.16f) / 0.64f);
            titleAlpha = 1f;
            titleScale = Lerp(0.96f, 1.07f, t);
            letterSpacingEm = Lerp(0.12f, 0.21f, t);
        }
        else
        {
            float t = EaseOutCubic((p - 0.80f) / 0.20f);
            titleAlpha = Lerp(1f, 0f, t);
            titleScale = Lerp(1.07f, 1.11f, t);
            letterSpacingEm = Lerp(0.21f, 0.25f, t);
        }
        if (_ambushTitlePivot != null)
        {
            _ambushTitlePivot.Position = _ambushTitleBasePos + shakeOffset;
            _ambushTitlePivot.Modulate = new Color(1f, 1f, 1f, titleAlpha);
            _ambushTitlePivot.Scale = new Vector2(titleScale, titleScale);
        }
        if (_ambushTitleFontVar != null)
        {
            int spacingPx = (int)Math.Round(letterSpacingEm * _ambushTitleFontPx);
            if (spacingPx != _ambushLastGlyphSpacing)
            {
                _ambushTitleFontVar.SpacingGlyph = spacingPx;
                _ambushLastGlyphSpacing = spacingPx;
            }
        }

        // 4. a9-line (0..8% hidden, 8..22% ignite scaleX 0->1, 22..80% creep 1->1.06, 80..100% fade)
        float lineAlpha;
        float lineScaleX;
        if (p < 0.08f)
        {
            lineAlpha = 0f;
            lineScaleX = 0f;
        }
        else if (p < 0.22f)
        {
            float t = EaseOutQuad((p - 0.08f) / 0.14f);
            lineAlpha = Lerp(0f, 1f, t);
            lineScaleX = Lerp(0f, 1.00f, t);
        }
        else if (p < 0.80f)
        {
            float t = (p - 0.22f) / 0.58f;
            lineAlpha = 1f;
            lineScaleX = Lerp(1.00f, 1.06f, t);
        }
        else
        {
            float t = EaseOutQuad((p - 0.80f) / 0.20f);
            lineAlpha = Lerp(1f, 0f, t);
            lineScaleX = 1.06f;
        }
        if (_ambushDividerRect != null)
        {
            _ambushDividerRect.Position = _ambushDividerBasePos + shakeOffset * 0.5f;
            _ambushDividerRect.Modulate = new Color(1f, 1f, 1f, lineAlpha);
            _ambushDividerRect.Scale = new Vector2(Math.Max(0.001f, lineScaleX), 1f);
        }

        // 5. a9-sub (0..14% hidden, 14..28% fade to 0.98, 28..80% hold 0.98, 80..100% fade out)
        float subAlpha;
        if (p < 0.14f)
            subAlpha = 0f;
        else if (p < 0.28f)
            subAlpha = Lerp(0f, 0.98f, EaseOutQuad((p - 0.14f) / 0.14f));
        else if (p < 0.80f)
            subAlpha = 0.98f;
        else
            subAlpha = Lerp(0.98f, 0f, EaseOutQuad((p - 0.80f) / 0.20f));
        if (_ambushSubtitleLabel != null)
        {
            _ambushSubtitleLabel.Modulate = new Color(1f, 1f, 1f, subAlpha);
        }

        // 6. Drifting Embers (fade smoothly over final 25% of animation)
        float globalEmberFade = p > 0.75f ? Math.Max(0f, 1f - (p - 0.75f) / 0.25f) : 1f;
        float damp = dt > 0f ? MathF.Pow(0.99f, dt * 60f) : 1f;
        for (int i = 0; i < _ambushEmbers.Length; i++)
        {
            ref AmbushEmberParticle e = ref _ambushEmbers[i];
            if (elapsed < e.DelaySec)
            {
                e.Sprite.Modulate = new Color(e.Tint.R, e.Tint.G, e.Tint.B, 0f);
                continue;
            }
            if (dt > 0f)
            {
                e.X += e.Vx * dt;
                e.Y += e.Vy * dt;
                e.Vx *= damp;
            }
            float lifeFade = Math.Min(1f, (elapsed - e.DelaySec) / 0.18f) * globalEmberFade;
            float a = e.BaseAlpha * lifeFade;
            e.Sprite.Position = new Vector2(e.X - e.Size * 0.5f, e.Y - e.Size * 0.5f);
            e.Sprite.Modulate = new Color(e.Tint.R, e.Tint.G, e.Tint.B, a);
        }
    }

    private void HideAmbushBanner()
    {
        _ambushAnimActive = false;
        _ambushStopwatch.Stop();
        EnsureProcessFrameConnected(false);
        if (_ambushOverlayRoot != null)
        {
            _ambushOverlayRoot.Visible = false;
        }
        for (int i = 0; i < _ambushEmbers.Length; i++)
        {
            if (_ambushEmbers[i].Sprite != null)
            {
                _ambushEmbers[i].Sprite.Visible = false;
            }
        }
    }

    private void EnsureProcessFrameConnected(bool connect)
    {
        try
        {
            if (Engine.GetMainLoop() is not SceneTree tree)
            {
                return;
            }
            if (connect && !_processFrameConnected)
            {
                tree.Connect(SceneTree.SignalName.ProcessFrame, _processFrameCallable);
                _processFrameConnected = true;
            }
            else if (!connect && _processFrameConnected)
            {
                if (tree.IsConnected(SceneTree.SignalName.ProcessFrame, _processFrameCallable))
                {
                    tree.Disconnect(SceneTree.SignalName.ProcessFrame, _processFrameCallable);
                }
                _processFrameConnected = false;
            }
        }
        catch
        {
            _processFrameConnected = false;
        }
    }

    // ------------------------------------------------------------------
    // Procedural Textures & Sub-Bass SFX for Banner #6 + Animation #9
    // ------------------------------------------------------------------

    private static ImageTexture BuildEdgeVignetteTexture(int width, int height)
    {
        byte[] data = new byte[width * height * 4];
        for (int y = 0; y < height; y++)
        {
            float ny = (y + 0.5f) / height;
            float dy = Math.Min(ny, 1f - ny); // 0 at top/bottom edge, 0.5 at center
            for (int x = 0; x < width; x++)
            {
                float nx = (x + 0.5f) / width;
                float dx = Math.Min(nx, 1f - nx); // 0 at left/right edge, 0.5 at center
                // Deepened crimson peripheral vignette (~19% horizontal, 25% vertical falloff)
                float ex = Math.Clamp(1f - dx / 0.19f, 0f, 1f);
                float ey = Math.Clamp(1f - dy / 0.25f, 0f, 1f);
                float edge = 1f - (1f - ex * ex) * (1f - ey * ey);
                float alpha = Math.Clamp(edge * 0.88f, 0f, 0.92f);

                int idx = (y * width + x) * 4;
                data[idx] = 165;     // #A5141E
                data[idx + 1] = 20;
                data[idx + 2] = 30;
                data[idx + 3] = (byte)Math.Round(alpha * 255f);
            }
        }
        using Image img = Image.CreateFromData(width, height, false, Image.Format.Rgba8, data);
        return ImageTexture.CreateFromImage(img);
    }

    private static ImageTexture BuildSmokeBandTexture(int width, int height)
    {
        byte[] data = new byte[width * height * 4];
        for (int y = 0; y < height; y++)
        {
            float ny = ((y + 0.5f) / height - 0.5f) * 2f; // -1..1
            for (int x = 0; x < width; x++)
            {
                float nx = ((x + 0.5f) / width - 0.5f) * 2f; // -1..1
                // Deepened pitch-black horizontal smoky backdrop for high contrast on bright arenas
                float rx = nx / 0.98f;
                float ry = ny / 0.92f;
                float d = MathF.Sqrt(rx * rx + ry * ry);
                float baseAlpha;
                if (d <= 0.48f)
                    baseAlpha = Lerp(0.99f, 0.94f, d / 0.48f);
                else if (d <= 0.74f)
                    baseAlpha = Lerp(0.94f, 0.62f, (d - 0.48f) / 0.26f);
                else if (d < 1.0f)
                {
                    float t = (d - 0.74f) / 0.26f;
                    baseAlpha = 0.62f * (1f - t) * (1f - t);
                }
                else
                {
                    baseAlpha = 0f;
                }

                // Subtle crimson smoke wisp right of center matching .b6-smoke-wisp
                float wx = (nx - 0.28f) / 0.52f;
                float wy = (ny - 0.04f) / 0.48f;
                float wd = MathF.Sqrt(wx * wx + wy * wy);
                float wisp = wd < 1f ? (1f - wd) * (1f - wd) * 0.36f : 0f;

                int idx = (y * width + x) * 4;
                data[idx] = (byte)Math.Clamp(Math.Round(2f + wisp * 42f), 0, 255);
                data[idx + 1] = (byte)Math.Clamp(Math.Round(1f + wisp * 3f), 0, 255);
                data[idx + 2] = (byte)Math.Clamp(Math.Round(2f + wisp * 6f), 0, 255);
                data[idx + 3] = (byte)Math.Clamp(Math.Round(Math.Min(1f, baseAlpha + wisp * 0.26f) * 255f), 0, 255);
            }
        }
        using Image img = Image.CreateFromData(width, height, false, Image.Format.Rgba8, data);
        return ImageTexture.CreateFromImage(img);
    }

    private static ImageTexture BuildCrimsonDividerTexture(int width, int height)
    {
        byte[] data = new byte[width * height * 4];
        float midY = (height - 1) * 0.5f;
        for (int y = 0; y < height; y++)
        {
            float dy = MathF.Abs(y - midY);
            // Sharp 2px core beam + soft vertical crimson glow halo
            float coreY = dy <= 1.0f ? 1f : Math.Max(0f, 1f - (dy - 1.0f) * 0.85f);
            float haloY = MathF.Exp(-dy * dy / 16f);
            for (int x = 0; x < width; x++)
            {
                float u = x / (float)(width - 1); // 0..1
                float distCenter = MathF.Abs(u - 0.5f) * 2f; // 0 at center, 1 at ends
                float horizAlpha;
                float r, g, b;
                if (distCenter <= 0.56f)
                {
                    float t = distCenter / 0.56f;
                    horizAlpha = Lerp(1.0f, 0.65f, t);
                    r = Lerp(239f, 185f, t);
                    g = Lerp(35f, 28f, t);
                    b = Lerp(60f, 28f, t);
                }
                else
                {
                    float t = (distCenter - 0.56f) / 0.44f;
                    horizAlpha = Lerp(0.65f, 0f, t * t);
                    r = Lerp(185f, 110f, t);
                    g = Lerp(28f, 15f, t);
                    b = Lerp(28f, 15f, t);
                }
                float alpha = Math.Clamp((coreY * 0.95f + haloY * 0.45f) * horizAlpha, 0f, 1f);
                int idx = (y * width + x) * 4;
                data[idx] = (byte)Math.Round(r);
                data[idx + 1] = (byte)Math.Round(g);
                data[idx + 2] = (byte)Math.Round(b);
                data[idx + 3] = (byte)Math.Round(alpha * 255f);
            }
        }
        using Image img = Image.CreateFromData(width, height, false, Image.Format.Rgba8, data);
        return ImageTexture.CreateFromImage(img);
    }

    private static ImageTexture BuildEmberDotTexture(int size)
    {
        byte[] data = new byte[size * size * 4];
        float half = (size - 1) * 0.5f;
        for (int y = 0; y < size; y++)
        {
            for (int x = 0; x < size; x++)
            {
                float dx = (x - half) / half;
                float dy = (y - half) / half;
                float d = MathF.Sqrt(dx * dx + dy * dy);
                float a = d >= 1f ? 0f : MathF.Pow(1f - d, 1.85f);
                int idx = (y * size + x) * 4;
                data[idx] = 255;
                data[idx + 1] = 255;
                data[idx + 2] = 255;
                data[idx + 3] = (byte)Math.Clamp(Math.Round(a * 255f), 0, 255);
            }
        }
        using Image img = Image.CreateFromData(size, size, false, Image.Format.Rgba8, data);
        return ImageTexture.CreateFromImage(img);
    }

    private static AudioStreamWav BuildDarkImpactAudioStream()
    {
        // Punchy 2-layer procedural dark-impact SFX (cached ONCE at startup, zero per-trigger allocation):
        //   Layer 1: Sub-bass drop (95 Hz -> 32 Hz exponential sweep + 2nd-harmonic warmth)
        //   Layer 2: Dissonant low-mid war-horn / metallic sting (240..820 Hz decaying transient)
        // Soft-saturated via tanh so it cuts cleanly through STS2's "Battle Start" SFX without clipping.
        const int sampleRate = 44100;
        const float durationSec = 0.72f;
        int nSamples = (int)(sampleRate * durationSec);
        byte[] pcm = new byte[nSamples * 2];

        const double twoPi = 2.0 * Math.PI;
        const double subF0 = 95.0;
        const double subF1 = 32.0;
        const double subSweepDur = 0.42;

        double subPhase = 0.0;
        double horn1Phase = 0.0;
        double horn2Phase = 0.0;
        double metal1Phase = 0.0;
        double metal2Phase = 0.0;
        double metal3Phase = 0.0;

        for (int i = 0; i < nSamples; i++)
        {
            double t = i / (double)sampleRate;

            // Layer 1: Sub-bass drop (95 Hz -> 32 Hz)
            double subFreq = t < subSweepDur
                ? subF0 * Math.Pow(subF1 / subF0, t / subSweepDur)
                : subF1;
            subPhase += twoPi * subFreq / sampleRate;

            double subEnv;
            if (t < 0.012)
                subEnv = t / 0.012;
            else if (t < 0.68)
                subEnv = Math.Exp(-(t - 0.012) * 5.2);
            else
                subEnv = Math.Max(0.0, (0.72 - t) / 0.04) * Math.Exp(-(0.68 - 0.012) * 5.2);

            double subLayer = (Math.Sin(subPhase) + 0.24 * Math.Sin(2.0 * subPhase)) * subEnv * 0.72;

            // Layer 2A: Dissonant low-mid war-horn tritone (248 -> 233 Hz & 350 -> 330 Hz)
            double bend = Math.Min(1.0, t / 0.48);
            double h1Freq = 248.0 - 15.0 * bend;
            double h2Freq = 350.0 - 20.0 * bend;
            horn1Phase += twoPi * h1Freq / sampleRate;
            horn2Phase += twoPi * h2Freq / sampleRate;

            double hornEnv;
            if (t < 0.010)
                hornEnv = t / 0.010;
            else if (t < 0.62)
                hornEnv = Math.Exp(-(t - 0.010) * 6.0);
            else
                hornEnv = 0.0;

            double h1Wave = Math.Sin(horn1Phase) + 0.42 * Math.Sin(2.0 * horn1Phase) + 0.18 * Math.Sin(3.0 * horn1Phase);
            double h2Wave = Math.Sin(horn2Phase) + 0.32 * Math.Sin(2.0 * horn2Phase);
            double hornLayer = (0.56 * h1Wave + 0.44 * h2Wave) * hornEnv * 0.46;

            // Layer 2B: Sharp metallic/blade impact transient (518 Hz, 684 Hz, 812 Hz)
            metal1Phase += twoPi * 518.0 / sampleRate;
            metal2Phase += twoPi * 684.0 / sampleRate;
            metal3Phase += twoPi * 812.0 / sampleRate;

            double metalEnv = t < 0.004
                ? (t / 0.004)
                : (t < 0.34 ? Math.Exp(-(t - 0.004) * 14.5) : 0.0);

            double metalLayer = (0.45 * Math.Sin(metal1Phase)
                + 0.35 * Math.Sin(metal2Phase)
                + 0.25 * Math.Sin(metal3Phase)) * metalEnv * 0.42;

            // Clean soft-saturation master (peaks ~0.92, strictly zero hard clipping)
            double mixed = subLayer + hornLayer + metalLayer;
            double sample = Math.Tanh(mixed * 1.15) * 0.92;
            short s16 = (short)Math.Clamp((int)Math.Round(sample * 32767.0), short.MinValue, short.MaxValue);
            pcm[i * 2] = (byte)(s16 & 0xFF);
            pcm[i * 2 + 1] = (byte)((s16 >> 8) & 0xFF);
        }

        return new AudioStreamWav
        {
            Format = AudioStreamWav.FormatEnum.Format16Bits,
            MixRate = sampleRate,
            Stereo = false,
            Data = pcm,
        };
    }

    private static float Lerp(float a, float b, float t) => a + (b - a) * Math.Clamp(t, 0f, 1f);

    private static float EaseOutQuad(float t)
    {
        float u = 1f - Math.Clamp(t, 0f, 1f);
        return 1f - u * u;
    }

    private static float EaseOutCubic(float t)
    {
        float u = 1f - Math.Clamp(t, 0f, 1f);
        return 1f - u * u * u;
    }

    private Control BuildMiniShieldIcon()
    {
        var holder = new Control
        {
            CustomMinimumSize = new Vector2(16f, 18f),
            Size = new Vector2(16f, 18f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        var shieldFill = new Polygon2D
        {
            Color = GoldOuter,
            Polygon = new[]
            {
                new Vector2(2f, 2f),
                new Vector2(14f, 2f),
                new Vector2(14f, 10f),
                new Vector2(8f, 16f),
                new Vector2(2f, 10f),
            },
        };
        var shieldCore = new Polygon2D
        {
            Color = CrimsonActive,
            Polygon = new[]
            {
                new Vector2(4f, 4f),
                new Vector2(12f, 4f),
                new Vector2(12f, 9.5f),
                new Vector2(8f, 13.5f),
                new Vector2(4f, 9.5f),
            },
        };
        var shieldRim = new Line2D
        {
            DefaultColor = GoldActive,
            Width = 1.2f,
            Closed = true,
            Points = shieldFill.Polygon,
        };
        holder.AddChild(shieldFill);
        holder.AddChild(shieldCore);
        holder.AddChild(shieldRim);
        return holder;
    }

    private void RebuildPennantGeometry(float bodyHeight)
    {
        if (_bannerBodyPoly == null || _outerGoldBorder == null || _innerGoldBorder == null
            || _topRodPoly == null || _topRodHighlight == null || _bannerLowerShadePoly == null
            || _fringeContainer == null)
        {
            return;
        }
        float w = ExpandedWidth;
        float topY = 4f;
        float shoulderY = Math.Max(bodyHeight + 12f, 228f);
        float tipY = shoulderY + PennantTailDepth;
        float midX = w * 0.5f;

        // Main crimson vertical pennant polygon with pointed V-tail
        Vector2[] outerPts =
        {
            new(0f, topY),
            new(w, topY),
            new(w, shoulderY),
            new(midX, tipY),
            new(0f, shoulderY),
        };
        _bannerBodyPoly.Polygon = outerPts;
        _outerGoldBorder.Points = outerPts;

        // Darker crimson lower-half shade for rich medieval banner depth
        float shadeStartY = topY + (shoulderY - topY) * 0.52f;
        _bannerLowerShadePoly.Polygon = new[]
        {
            new Vector2(2f, shadeStartY),
            new Vector2(w - 2f, shadeStartY),
            new Vector2(w - 2f, shoulderY - 1f),
            new Vector2(midX, tipY - 2f),
            new Vector2(2f, shoulderY - 1f),
        };

        // Inner inset gold border (1px)
        const float inset = 5f;
        _innerGoldBorder.Points = new[]
        {
            new Vector2(inset, topY + inset),
            new Vector2(w - inset, topY + inset),
            new Vector2(w - inset, shoulderY - 2.5f),
            new Vector2(midX, tipY - inset - 2f),
            new Vector2(inset, shoulderY - 2.5f),
        };

        // Top ornate antique gold hanging crossbar rod with pointed finial tips
        _topRodPoly.Polygon = new[]
        {
            new Vector2(-10f, topY),
            new Vector2(-4f, topY - 4f),
            new Vector2(w + 4f, topY - 4f),
            new Vector2(w + 10f, topY),
            new Vector2(w + 4f, topY + 4f),
            new Vector2(-4f, topY + 4f),
        };
        _topRodHighlight.Points = new[]
        {
            new Vector2(-6f, topY - 1.5f),
            new Vector2(w + 6f, topY - 1.5f),
        };

        // Gold tassel fringe along the pointed V-tail edge
        foreach (Node child in _fringeContainer.GetChildren())
        {
            child.QueueFree();
        }
        const int fringeHalfSteps = 14;
        for (int i = 0; i <= fringeHalfSteps; i++)
        {
            float t = i / (float)fringeHalfSteps;
            // Left diagonal edge -> tip
            float lx = t * midX;
            float ly = shoulderY + t * PennantTailDepth;
            AddFringeStrand(lx, ly);
            // Right diagonal edge -> tip
            if (i < fringeHalfSteps)
            {
                float rx = w - t * midX;
                float ry = shoulderY + t * PennantTailDepth;
                AddFringeStrand(rx, ry);
            }
        }

        if (_expandedRoot != null)
        {
            _expandedRoot.CustomMinimumSize = new Vector2(w, tipY + 10f);
            _expandedRoot.Size = new Vector2(w, tipY + 10f);
        }
    }

    private void AddFringeStrand(float x, float y)
    {
        if (_fringeContainer == null) return;
        var strand = new Line2D
        {
            DefaultColor = GoldOuter,
            Width = 1.1f,
            Points = new[] { new Vector2(x, y + 1f), new Vector2(x, y + 8f) },
        };
        _fringeContainer.AddChild(strand);
    }

    // ------------------------------------------------------------------
    // Refresh & Positioning
    // ------------------------------------------------------------------

    private void OnTimerTick()
    {
        Refresh();
    }

    public void Refresh()
    {
        if (_rootControl == null || _collapsedRoot == null || _expandedRoot == null)
        {
            return;
        }
        try
        {
            NativeEngineStatus status = NativeBridge.Instance.GetStatus();
            bool isCoop = MultiplayerGuard.IsMultiplayer();
            EnemiesMindMode mode = ModConfig.Mode;
            bool expanded = ModConfig.BannerExpanded;
            bool fairIntelOn = ModConfig.UseFairIntel;
            bool isCombatAmbushed = !isCoop && AmbushDirectorPatch.IsCurrentCombatAmbushed;
            int seenC = FairIntelTracker.UniqueCardsCount;
            int seenR = FairIntelTracker.UniqueRelicsCount;

            _collapsedRoot.Visible = !expanded;
            _expandedRoot.Visible = expanded;

            Color dotColor = isCoop
                ? StatusCoop
                : (status.IsReady ? StatusOnline : (status.IsInitializing ? StatusCoop : StatusOffline));

            // Collapsed tab & telemetry dot color (dirty-checked)
            if (!_lastDotColor.HasValue || _lastDotColor.Value != dotColor)
            {
                _collapsedDot?.AddThemeColorOverride("font_color", dotColor);
                _statusDot?.AddThemeColorOverride("font_color", dotColor);
                _lastDotColor = dotColor;
            }
            if (_collapsedText != null)
            {
                string collapsedLabel = isCoop
                    ? "EM • CO-OP"
                    : (isCombatAmbushed ? "EM • AMBUSHED" : $"EM • {ModConfig.ModeShortTag}");
                if (_collapsedText.Text != collapsedLabel)
                {
                    _collapsedText.Text = collapsedLabel;
                }
            }

            // Telemetry update
            if (_telemetryLine != null)
            {
                string verTag = status.Version.StartsWith("v", StringComparison.OrdinalIgnoreCase)
                    ? status.Version
                    : $"v{status.Version}";
                string telemText;
                if (isCoop)
                {
                    telemText = $"CO-OP • Vanilla | {verTag}";
                }
                else if (status.IsReady)
                {
                    telemText = $"{status.Backend} • {status.LastLatencyMs:0.0} ms | {verTag}";
                }
                else if (status.IsInitializing)
                {
                    telemText = $"Loading Native... | {verTag}";
                }
                else
                {
                    telemText = $"Vanilla Fallback | {verTag}";
                }
                if (_telemetryLine.Text != telemText)
                {
                    _telemetryLine.Text = telemText;
                }
            }

            // Mode buttons update (dirty-checked, cached StyleBoxFlat — zero RefCounted allocations)
            if (!_lastStyledMode.HasValue || _lastStyledMode.Value != mode)
            {
                ApplyModeButtonStyle(_btnOff, "OFF (VANILLA)", mode == EnemiesMindMode.Off);
                ApplyModeButtonStyle(_btnRaw, "RAW NEURAL", mode == EnemiesMindMode.RawNeural);
                ApplyModeButtonStyle(_btnLookahead, "LOOKAHEAD", mode == EnemiesMindMode.Lookahead);
                _lastStyledMode = mode;
            }

            // Difficulty slider update
            if (_diffValueLabel != null)
            {
                string diffLabel = ModConfig.DifficultyLabel;
                if (_diffValueLabel.Text != diffLabel)
                {
                    _diffValueLabel.Text = diffLabel;
                }
            }
            if (_diffSlider != null && (int)Math.Round(_diffSlider.Value) != ModConfig.DifficultyTier)
            {
                _syncingSlider = true;
                _diffSlider.Value = ModConfig.DifficultyTier;
                _syncingSlider = false;
            }

            // FairIntel button update (dirty-checked style swap, cached StyleBoxFlat)
            if (_btnFairIntel != null)
            {
                string fairText = fairIntelOn ? $"FairIntel: ON ({seenC}C / {seenR}R)" : "FairIntel: OFF";
                if (_btnFairIntel.Text != fairText)
                {
                    _btnFairIntel.Text = fairText;
                }
                if (!_lastFairIntelOn.HasValue || _lastFairIntelOn.Value != fairIntelOn)
                {
                    if (fairIntelOn)
                    {
                        _btnFairIntel.AddThemeStyleboxOverride("normal", _fairOnNormal!);
                        _btnFairIntel.AddThemeStyleboxOverride("hover", _fairOnHover!);
                        _btnFairIntel.AddThemeStyleboxOverride("pressed", _fairOnPressed!);
                        _btnFairIntel.AddThemeColorOverride("font_color", FairIntelOnText);
                        _btnFairIntel.AddThemeColorOverride("font_hover_color", Colors.White);
                    }
                    else
                    {
                        _btnFairIntel.AddThemeStyleboxOverride("normal", _toggleOffNormal!);
                        _btnFairIntel.AddThemeStyleboxOverride("hover", _toggleOffHover!);
                        _btnFairIntel.AddThemeStyleboxOverride("pressed", _toggleOffNormal!);
                        _btnFairIntel.AddThemeColorOverride("font_color", FairIntelOffText);
                        _btnFairIntel.AddThemeColorOverride("font_hover_color", GoldParchment);
                    }
                    _lastFairIntelOn = fairIntelOn;
                }
            }

            // Ambush Director toggle button update (zero-spoiler text, dirty-checked style swap, cached StyleBoxFlat)
            if (_btnAmbush != null)
            {
                bool ambushOn = ModConfig.AmbushEnabled;
                string ambushText = ambushOn ? "AMBUSH: ON" : "AMBUSH: OFF";
                if (_btnAmbush.Text != ambushText)
                {
                    _btnAmbush.Text = ambushText;
                }
                if (!_lastAmbushOn.HasValue || _lastAmbushOn.Value != ambushOn)
                {
                    if (ambushOn)
                    {
                        _btnAmbush.AddThemeStyleboxOverride("normal", _ambushOnNormal!);
                        _btnAmbush.AddThemeStyleboxOverride("hover", _ambushOnHover!);
                        _btnAmbush.AddThemeStyleboxOverride("pressed", _ambushOnPressed!);
                        _btnAmbush.AddThemeColorOverride("font_color", GoldCreamText);
                        _btnAmbush.AddThemeColorOverride("font_hover_color", Colors.White);
                    }
                    else
                    {
                        _btnAmbush.AddThemeStyleboxOverride("normal", _toggleOffNormal!);
                        _btnAmbush.AddThemeStyleboxOverride("hover", _toggleOffHover!);
                        _btnAmbush.AddThemeStyleboxOverride("pressed", _toggleOffNormal!);
                        _btnAmbush.AddThemeColorOverride("font_color", FairIntelOffText);
                        _btnAmbush.AddThemeColorOverride("font_hover_color", GoldParchment);
                    }
                    _lastAmbushOn = ambushOn;
                }
            }

            // Persistent in-combat AMBUSHED indicator (dirty-checked, pre-cached StyleBoxFlat — 0 RefCounted allocs/tick)
            if (!_lastCombatAmbushed.HasValue || _lastCombatAmbushed.Value != isCombatAmbushed)
            {
                if (_ambushedBadgePanel != null)
                {
                    _ambushedBadgePanel.Visible = isCombatAmbushed;
                }
                if (_collapsedTailBorder != null)
                {
                    _collapsedTailBorder.DefaultColor = isCombatAmbushed ? AmbushedBadgeBorder : GoldOuter;
                }
                _lastCombatAmbushed = isCombatAmbushed;
            }

            // Sync banner pennant geometry with actual content height (handles both expand & shrink on badge toggle)
            if (expanded && _contentMargin != null)
            {
                float contentH = _contentMargin.GetCombinedMinimumSize().Y;
                if (Math.Abs(contentH - _lastBannerHeight) > 1f)
                {
                    _lastBannerHeight = contentH;
                    _contentMargin.Size = new Vector2(ExpandedWidth, contentH);
                    RebuildPennantGeometry(contentH);
                }
            }

            PositionTopRight(expanded);
        }
        catch (Exception ex)
        {
            EnemiesMindLog.Warn($"GUI #9 Refresh error: {ex.Message}");
        }
    }

    private void PositionTopRight(bool expanded)
    {
        if (_rootControl == null || _layer == null) return;
        Viewport? vp = _layer.GetViewport();
        if (vp == null) return;
        float vpW = vp.GetVisibleRect().Size.X;
        if (vpW <= 100f) return;

        float activeWidth = expanded ? ExpandedWidth : CollapsedWidth;
        float x = Math.Max(8f, vpW - activeWidth - RightMargin);
        _rootControl.Position = new Vector2(x, TopOffset);
        _lastViewportWidth = vpW;
    }

    // ------------------------------------------------------------------
    // Styling Helpers
    // ------------------------------------------------------------------

    private void EnsureCachedStyles()
    {
        if (_styleEmpty != null) return;
        _styleEmpty = new StyleBoxEmpty();

        _modeActiveNormal = MakeFlatBox(CrimsonActive, GoldActive, 2, 4);
        _modeActiveHover = MakeFlatBox(CrimsonActiveHover, GoldActive, 2, 4);
        _modeActivePressed = MakeFlatBox(CrimsonActive, GoldCreamText, 2, 4);

        _modeIdleNormal = MakeFlatBox(BurgundyIdle, GoldMutedBorder, 1, 4);
        _modeIdleHover = MakeFlatBox(CrimsonHover, GoldOuter, 1, 4);
        _modeIdlePressed = MakeFlatBox(CrimsonDeep, GoldOuter, 1, 4);

        _fairOnNormal = MakeFlatBox(FairIntelOnFill, FairIntelOnBorder, 1, 5);
        _fairOnHover = MakeFlatBox(FairIntelOnHover, FairIntelOnBorder, 2, 5);
        _fairOnPressed = MakeFlatBox(FairIntelOnFill, FairIntelOnText, 2, 5);

        _toggleOffNormal = MakeFlatBox(FairIntelOffFill, FairIntelOffBorder, 1, 5);
        _toggleOffHover = MakeFlatBox(CrimsonHover, GoldMutedBorder, 1, 5);

        _ambushOnNormal = MakeFlatBox(CrimsonActive, GoldActive, 1, 5);
        _ambushOnHover = MakeFlatBox(CrimsonActiveHover, GoldActive, 2, 5);
        _ambushOnPressed = MakeFlatBox(CrimsonActive, GoldCreamText, 2, 5);

        _ambushedBadgeStyle = MakeFlatBox(AmbushedBadgeFill, AmbushedBadgeBorder, 1, 4);
    }

    private Button MakeModeButton(string label, Action onPressed)
    {
        var btn = new Button
        {
            Text = label,
            CustomMinimumSize = new Vector2(0f, 28f),
            FocusMode = Control.FocusModeEnum.None,
            MouseFilter = Control.MouseFilterEnum.Stop,
            MouseDefaultCursorShape = Control.CursorShape.PointingHand,
        };
        btn.AddThemeFontSizeOverride("font_size", 11);
        btn.AddThemeStyleboxOverride("focus", _styleEmpty!);
        btn.AddThemeColorOverride("font_outline_color", Colors.Black);
        btn.AddThemeConstantOverride("outline_size", 2);
        btn.Connect(BaseButton.SignalName.Pressed, Callable.From(() =>
        {
            try { onPressed(); } catch (Exception ex) { EnemiesMindLog.Warn($"Mode button error: {ex.Message}"); }
        }));
        return btn;
    }

    private void ApplyModeButtonStyle(Button? btn, string baseLabel, bool active)
    {
        if (btn == null) return;
        btn.Text = active ? $"◉  {baseLabel}" : baseLabel;
        if (active)
        {
            btn.AddThemeStyleboxOverride("normal", _modeActiveNormal!);
            btn.AddThemeStyleboxOverride("hover", _modeActiveHover!);
            btn.AddThemeStyleboxOverride("pressed", _modeActivePressed!);
            btn.AddThemeColorOverride("font_color", GoldCreamText);
            btn.AddThemeColorOverride("font_hover_color", Colors.White);
        }
        else
        {
            btn.AddThemeStyleboxOverride("normal", _modeIdleNormal!);
            btn.AddThemeStyleboxOverride("hover", _modeIdleHover!);
            btn.AddThemeStyleboxOverride("pressed", _modeIdlePressed!);
            btn.AddThemeColorOverride("font_color", GoldParchment);
            btn.AddThemeColorOverride("font_hover_color", GoldCreamText);
        }
    }

    private static Label MakeLabel(string text, Color color, int fontSize)
    {
        var lbl = new Label
        {
            Text = text,
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
        lbl.AddThemeColorOverride("font_color", color);
        lbl.AddThemeColorOverride("font_outline_color", Colors.Black);
        lbl.AddThemeConstantOverride("outline_size", 2);
        lbl.AddThemeFontSizeOverride("font_size", fontSize);
        return lbl;
    }

    private static ColorRect MakeGoldDivider()
    {
        return new ColorRect
        {
            Color = GoldInner,
            CustomMinimumSize = new Vector2(0f, 1f),
            MouseFilter = Control.MouseFilterEnum.Ignore,
        };
    }

    private static StyleBoxFlat MakeFlatBox(Color bg, Color border, int borderWidth, int radius)
    {
        return new StyleBoxFlat
        {
            BgColor = bg,
            BorderColor = border,
            BorderWidthLeft = borderWidth,
            BorderWidthRight = borderWidth,
            BorderWidthTop = borderWidth,
            BorderWidthBottom = borderWidth,
            CornerRadiusTopLeft = radius,
            CornerRadiusTopRight = radius,
            CornerRadiusBottomLeft = radius,
            CornerRadiusBottomRight = radius,
            ContentMarginLeft = 8f,
            ContentMarginRight = 8f,
            ContentMarginTop = 3f,
            ContentMarginBottom = 3f,
        };
    }

    private static void RunOnMainThread(Action action)
    {
        try
        {
            Callable.From(action).CallDeferred();
        }
        catch
        {
            // Ignore before Godot scene tree is live.
        }
    }
}
