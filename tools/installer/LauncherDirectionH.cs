using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Media.Animation;
using System.Windows.Media.Effects;
using System.Windows.Media.Imaging;
using System.Windows.Shapes;

namespace GTA6Launcher {
    internal enum LauncherTab {
        Home = 0,
        Config = 1,
        Log = 2
    }

    internal enum UiSemanticTone {
        Neutral = 0,
        Success = 1,
        Info = 2,
        Warning = 3,
        Error = 4
    }

    internal sealed partial class LauncherForm {
        internal const int WindowLogicalWidth = 960;
        internal const int WindowLogicalHeight = 580;

        // Snap — Obsidian × Brushed Titanium Gold × Cosmic Violet Palette
        private static readonly Color ColVoid = Color.FromRgb(6, 7, 10);
        private static readonly Color ColEclipseDisc = Color.FromRgb(5, 6, 9);
        private static readonly Color ColGoldDeep = Color.FromRgb(120, 85, 27);
        private static readonly Color ColGoldMid = Color.FromRgb(201, 150, 58);
        private static readonly Color ColGoldBright = Color.FromRgb(245, 196, 81);
        private static readonly Color ColGoldPale = Color.FromRgb(252, 231, 174);
        private static readonly Color ColVioletMid = Color.FromRgb(124, 58, 237);
        private static readonly Color ColVioletBright = Color.FromRgb(168, 85, 247);
        // Semantic aliases kept for Program.cs color calls (zero green remnants)
        private static readonly Color ColEmeraldDeep = ColGoldDeep;
        private static readonly Color ColEmeraldMid = ColGoldMid;
        private static readonly Color ColEmeraldBright = ColGoldBright;
        private static readonly Color ColEmeraldPale = ColGoldPale;
        private static readonly Color ColPlat1 = Color.FromRgb(243, 240, 235);
        private static readonly Color ColPlat2 = Color.FromRgb(166, 162, 175);
        private static readonly Color ColPlat3 = Color.FromRgb(106, 102, 118);
        private static readonly Color ColWarn = Color.FromRgb(245, 176, 20);
        private static readonly Color ColErr = Color.FromRgb(248, 113, 113);
        private static readonly Color ColInfo = Color.FromRgb(192, 132, 252);

        // Exact Eclipse / Center Snap Medallion geometry inside 960x580 logical canvas
        private const double EclipseCenterX = 480.0;
        private const double EclipseCenterY = 228.0;
        private const double SnapButtonDiameter = 196.0;
        private const double SnapButtonRadius = 98.0;

        private static readonly FontFamily FontUiZh = new FontFamily("Microsoft YaHei UI, Segoe UI Variable, Segoe UI");
        private static readonly FontFamily FontUiEn = new FontFamily("Segoe UI Variable, Segoe UI, Microsoft YaHei UI");
        private static readonly FontFamily FontDisp = new FontFamily("Bahnschrift, Segoe UI Variable, Microsoft YaHei UI");
        private static readonly FontFamily FontMono = new FontFamily("Consolas, Cascadia Mono, Courier New");

        private static string GetFilamentShortName(int step1Based) {
            return LauncherStrings.T("fil." + step1Based.ToString(CultureInfo.InvariantCulture));
        }

        // Native Win11 DWM rounded corner & window shadow interop
        [DllImport("dwmapi.dll")]
        private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

        private const int DWMWA_WINDOW_CORNER_PREFERENCE = 33;
        private const int DWMWCP_ROUND = 2;

        // Direction H visual tree fields
        private Grid _rootGrid;
        private Grid _eclipseLayer;
        private BlurEffect _eclipseBlur;
        private ScaleTransform _eclipseScale;
        private Rectangle _goldWashRect;
        private Rectangle _violetWashRect;
        private Ellipse _coronaOuter;
        private ScaleTransform _coronaScale;
        private Ellipse _fineGlow;
        private Ellipse _snapCenterBreathAura;
        private ScaleTransform _snapCenterBreathScale;
        private Ellipse _rimEllipse;
        private RotateTransform _rimRotate;
        private System.Windows.Shapes.Path _eclipseProgArc;
        private Ellipse _eclipseFullRing;

        // Ambient animation controller
        private Storyboard _sbAmbientBreath;
        private Storyboard _sbAmbientSpin;
        private Storyboard _sbResAlertPulse;
        private bool _ambientStarted;
        private bool _ambientPaused;
        private bool _resAlertPulseStarted;
        private bool _resAlertPulsePaused;
        private bool _isWindowActive = true;
        private bool _isGameRunning;
        private bool _uiAnimationsAllowed = true;
        private bool _isClosingOrClosed;

        // Top bar & segmented nav
        private LauncherTab _currentTab = LauncherTab.Home;
        private TextBlock _lblWinTitle;
        private TextBlock _lblNavHome;
        private TextBlock _lblNavConfig;
        private TextBlock _lblNavLog;
        private Button _btnNavHome;
        private Button _btnNavConfig;
        private Button _btnNavLog;
        private Ellipse _navHomeDot;
        private Button _btnTopUpdatePill;
        private Button _btnHelpInfo;
        private Button _btnLangToggle;
        private Button _btnMin;
        private Button _btnClose;

        // Views & overlays
        private Grid _viewHome;
        private Grid _viewConfig;
        private Grid _viewLog;
        private Grid _helpModalOverlay;
        private Border _helpModalCard;
        private ScaleTransform _helpModalScale;

        // Home stage monument elements + Unified Snap Centerpiece & Shatter Particle FX
        private BitmapImage _snapIconBmp;
        private BitmapImage _snapHandBmp;
        private SnapDisintegrationHost _snapFxHost;
        private Button _btnSnapCenter;
        private Border _snapCenterOuterRing;
        private ScaleTransform _snapCenterScale;
        private Ellipse _snapHandFlareGlow;
        private ScaleTransform _snapHandFlareScale;
        private TextBlock _lblSnapCenterTitle;
        private TextBlock _lblSnapCenterSub;
        private TextBlock _lblHomeEyebrow;
        private FrameworkElement _titleHeroLarge;
        private FrameworkElement _titleHeroCompact;
        private TextBlock _lblHomeSubtitle;
        private StackPanel _pnlConvertingReadout;
        private TextBlock _lblConvertingPct;
        private TextBlock _lblStepStatus;
        private Border _telemetryStrip;
        private Ellipse _telemetryDot;
        private TextBlock _lblTelGpu;
        private TextBlock _lblTelCpu;
        private TextBlock _lblTelRam;
        private TextBlock _lblTelDisk;
        private TextBlock _lblTelRes;
        private TextBlock _lblTelKbm;
        private Border _pnlInlineLog;
        private TextBlock _lblInlineLog1;
        private TextBlock _lblInlineLog2;
        private TextBlock _lblInlineLog3;
        private Border _pnlHomeError;
        private TextBlock _lblHomeError;
        private Button _btnErrFix;
        private Border _pnlHome4kAlert;
        private Border _home4kPulseBorder;
        private Ellipse _home4kBeaconDot;
        private TextBlock _lblHome4kTitle;
        private TextBlock _lblHome4kBody;
        private Button _btnHome4kQuickSwitch;
        private Button _btnHome4kChangeRes;
        private TextBlock _lblDockMeta;

        // 8-step hairline filaments & timing
        private readonly ColumnDefinition[] _filFillCols = new ColumnDefinition[TotalSteps + 1];
        private readonly ColumnDefinition[] _filRestCols = new ColumnDefinition[TotalSteps + 1];
        private readonly TextBlock[] _filNames = new TextBlock[TotalSteps + 1];
        private readonly TextBlock[] _filTags = new TextBlock[TotalSteps + 1];
        private TextBlock _lblTiming;

        // Primary & action buttons
        private Button _btnConvert;
        private Button _btnPlay;
        private Button _btnHomeSaves;
        private Button _btnHomeShrink;
        private Button _btnExportLogs;
        private Button _btnExportRepro;
        private Button _btnToggleLog;

        // Config & Hardware page controls (100% parity with original Program.cs)
        private TextBlock _lblKickerPaths;
        private TextBlock _lblSourceTitle;
        private TextBlock _lblSourceTag;
        private TextBlock _lblOutputTitle;
        private TextBlock _lblOutputFootHint;
        private TextBlock _lblKickerCtrl;
        private TextBlock _lblDisplayTitle;
        private TextBlock _lblKbmTitle;
        private TextBlock _lblKbmCoexist;
        private TextBlock _lblMouseSensTitle;
        private TextBlock _lblMouseSensUnit;
        private TextBlock _lblInvertYTitle;
        private TextBlock _lblLangTitle;
        private ComboBox _cmbLanguage;
        private TextBlock _lblAutoUpdateTitle;
        private TextBlock _lblKickerHw;
        private TextBlock _lblHwKeyGpu;
        private TextBlock _lblHwKeyCpu;
        private TextBlock _lblHwKeyRam;
        private TextBlock _lblHwKeyDisk;
        private TextBlock _lblConfigFootHint;
        private TextBox _txtSource;
        private Button _btnBrowse;
        private TextBlock _lblSourceStatus;
        private TextBox _txtOutput;
        private Button _btnBrowseOutput;
        private TextBlock _lblOutputStatus;
        private TextBlock _lblOutputDriveBadge;
        private TextBlock _lblHwSummaryBadge;
        private TextBlock _lblGpuTitle;
        private TextBlock _lblGpuInfo;
        private TextBlock _lblGpuBadge;
        private TextBlock _lblCpuTitle;
        private TextBlock _lblCpuInfo;
        private TextBlock _lblCpuBadge;
        private TextBlock _lblRamTitle;
        private TextBlock _lblRamInfo;
        private TextBlock _lblRamBadge;
        private TextBlock _lblDiskTitle;
        private TextBlock _lblDiskInfo;
        private TextBlock _lblDiskBadge;

        private Border _pnlConfigResHighlight;
        private Border _pnlConfigRes4kPill;
        private TextBlock _lblConfigRes4kPill;
        private ComboBox _cmbDisplayMode;
        private Border _pnlCustomResWrap;
        private TextBox _txtCustomRes;
        private Button _btnApplyCustomRes;
        private TextBlock _lblDisplayHint;
        private TextBlock _lblDisplayModeBadge;
        private Slider _sldMouseSens;
        private TextBox _txtMouseSens;
        private CheckBox _chkInvertY;
        private CheckBox _chkF9Repro;
        private TextBlock _lblF9ReproTitle;
        private CheckBox _chkF9IncludeSave;
        private TextBlock _lblF9IncludeSaveTitle;
        private CheckBox _chkSpaceSaving;
        private TextBlock _lblSpaceSavingTitle;
        private CheckBox _chkRoReuse;
        private TextBlock _lblRoReuseTitle;
        private Button _btnShrinkDisk;
        private Button _btnRoRevert;
        private CheckBox _chkCrashDiagMode;
        private TextBlock _lblCrashDiagTitle;
        private CheckBox _chkAutoUpdate;
        private Button _btnCheckUpdate;
        private Button _btnApplyUpdate;
        private TextBlock _lblUpdateStatus;
        // Save Vault card controls (Config right column) & Home hint banner
        private Border _pnlSaveVault;
        private TextBlock _lblKickerVault;
        private TextBlock _lblVaultCountBadge;
        private TextBlock _lblVaultStatus;
        private Button _btnBackupSaves;
        private Button _btnRestoreSaves;
        private Button _btnExportSaves;
        private Button _btnOpenVault;
        private CheckBox _chkAutoBackupSaves;
        private TextBlock _lblAutoBackupSavesTitle;

        // Mod Asset Converter card controls (Config right column, below Save Vault)
        private Border _pnlModCompat;
        private TextBlock _lblKickerMods;
        private TextBlock _lblModCountBadge;
        private TextBlock _lblModCompatStatus;
        private Button _btnImportModZip;
        private Button _btnCookMods;
        private Button _btnOpenModsDir;
        private Button _btnRestoreVanillaAssets;

        // Opt-in External PC NGX Upscaler card controls (Config right column, below Mod Converter)
        private Border _pnlExtNgx;
        private TextBlock _lblKickerExtNgx;
        private TextBlock _lblExtNgxBadge;
        private TextBlock _lblExtNgxStatus;
        private CheckBox _chkExtNgxEnabled;
        private TextBlock _lblExtNgxEnabledTitle;
        private CheckBox _chkExtNgxAutoSelect;
        private TextBlock _lblExtNgxAutoSelectTitle;
        private Button _btnImportExtNgx;
        private Button _btnOpenExtNgxDir;
        private Button _btnRemoveExtNgx;
        private Button _btnConfigExtNgx;
        // Layer 3.7: Frosted External Upscaler (OptiScaler / NGX) Modal
        private Grid _extNgxModalOverlay;
        private Border _extNgxModalCard;
        private ScaleTransform _extNgxModalScale;
        private Button _btnExtNgxModalClose;
        private TextBlock _lblExtNgxModalTitle;
        private TextBlock _lblExtNgxModalSubtitle;
        private Border _pnlExtNgxModalBanner;
        private TextBlock _lblExtNgxModalBanner;
        private CheckBox _chkModalExtNgxEnabled;
        private TextBlock _lblModalExtNgxCard1Title;
        private TextBlock _lblModalExtNgxCard1Desc;
        private CheckBox _chkModalExtNgxAutoSelect;
        private TextBlock _lblModalExtNgxCard2Title;
        private TextBlock _lblModalExtNgxCard2Desc;
        private Button _btnModalExtNgxImport;
        private Button _btnModalExtNgxOpen;
        private Button _btnModalExtNgxRemove;

        internal bool IsExtNgxModalOpen { get { return _extNgxModalOverlay != null && _extNgxModalOverlay.Visibility == Visibility.Visible; } }
        private Border _pnlHomeSaveHint;
        private TextBlock _lblHomeSaveHint;
        private Button _btnHomeRestoreSaves;
        // Layer 3.5: Save Vault Restore Modal
        private Grid _saveVaultModalOverlay;
        private Border _saveVaultModalCard;
        private ScaleTransform _saveVaultModalScale;
        private Button _btnVaultModalClose;
        private TextBlock _lblVaultModalTitle;
        private TextBlock _lblVaultModalSubtitle;
        private TextBlock _lblVaultModalPath;
        private Button _btnVaultChooseSaveDir;
        private Button _btnVaultResetSaveDir;
        private Border _pnlVaultDetectedOther;
        private TextBlock _lblVaultDetectedHdr;
        private ComboBox _cmbVaultDetectedOther;
        private Button _btnVaultImportDetected;
        private ListBox _lstVaultSnapshots;
        private TextBlock _lblVaultModalEmpty;
        private Button _btnVaultImportFolder;
        private Button _btnVaultImportZip;
        private Button _btnVaultExportUniversal;
        private Button _btnVaultModalOpen;
        // Layer 3.6: Frosted Lossless Disk Shrink Modal (Zero CLI)
        private Grid _shrinkModalOverlay;
        private Border _shrinkModalCard;
        private ScaleTransform _shrinkModalScale;
        private Button _btnShrinkModalClose;
        private TextBlock _lblShrinkModalTitle;
        private TextBlock _lblShrinkModalSubtitle;
        private TextBlock _lblShrinkSafetyBanner;
        private TextBlock _lblShrinkSummary;
        private CheckBox _chkShrinkRecomp;
        private TextBlock _lblShrinkOpt1Title;
        private TextBlock _lblShrinkOpt1Desc;
        private CheckBox _chkShrinkRoReuse;
        private TextBlock _lblShrinkOpt2Title;
        private TextBlock _lblShrinkOpt2Desc;
        private TextBlock _lblShrinkSrcLbl;
        private TextBox _txtShrinkSource;
        private Button _btnShrinkBrowseSrc;
        private TextBlock _lblShrinkHddWarn;
        private CheckBox _chkShrinkL12;
        private TextBlock _lblShrinkOpt3Title;
        private TextBlock _lblShrinkOpt3Desc;
        private Border _pnlShrinkProgress;
        private ColumnDefinition _shrinkProgFillCol;
        private ColumnDefinition _shrinkProgRestCol;
        private TextBlock _lblShrinkProgress;
        private Button _btnShrinkRevert;
        private Button _btnShrinkStop;
        private Button _btnShrinkStart;
        private Button _btnVaultRestoreSelected;
        private readonly List<SaveSnapshotInfo> _modalSnapshots = new List<SaveSnapshotInfo>();
        private readonly List<DetectedExternalSaveSource> _modalDetectedOtherPorts = new List<DetectedExternalSaveSource>();
        private Border _pnlConfigError;
        private TextBlock _lblError;
        private Button _btnConfigBack;

        // Log page controls
        private TextBlock _lblLogPathHeader;
        private TextBox _txtLog;
        private Button _btnLogFoldToggle;
        private Button _btnLogExport;
        private Button _btnLogExportRepro;
        private Button _btnLogBack;
        private TextBlock _lblLogFooterStatus;
        private bool _logCompactTail;

        // Help modal localized elements
        private Button _btnHelpClose;
        private TextBlock _lblHelpTitle;
        private TextBlock _lblHelpSubtitle;
        private TextBlock _lblHelpFooter;
        private TextBlock _lblHelpKickerReq;
        private TextBlock _lblHelpKickerKbm;
        private readonly TextBlock[] _helpReqKeys = new TextBlock[6];
        private readonly TextBlock[] _helpReqVals = new TextBlock[6];
        private readonly TextBlock[] _helpKbmDescs = new TextBlock[10];
        private TextBlock _helpKeyCapLmb;
        private TextBlock _helpKeyCapRmb;

        // Semantic state cache for telemetry strip, live i18n refresh & tests
        private bool _hasActiveError;
        private string _activeErrorText = "";
        private string _activeDemoMode;
        private bool _demoFxInteractiveMode;
        private System.Windows.Threading.DispatcherTimer _demoFxTimer;
        private long _demoFxStartTick;
        private bool _isApplyingLanguage;
        private UiSemanticTone _gpuTone = UiSemanticTone.Neutral;
        private UiSemanticTone _cpuTone = UiSemanticTone.Neutral;
        private UiSemanticTone _ramTone = UiSemanticTone.Neutral;
        private UiSemanticTone _diskTone = UiSemanticTone.Neutral;
        private double _currentProgressPermille;
        private bool _isConvertingVisualMode;
        private bool _hasStagedUpdateVisual;
        private string _stagedVersionVisual = "";
        private UpdateUiStateKind _lastUpdateUiKind = UpdateUiStateKind.Idle;
        private UiSemanticTone _lastUpdateUiTone = UiSemanticTone.Neutral;
        private bool _lastUpdateUiManual;
        private string _lastUpdateUiTargetVer = "";
        private int _lastUpdateUiPct;
        private string _lastUpdateUiDetail = "";
        private bool _lastRamProbed;
        private ulong _lastRamTotalPhys;
        private ulong _lastRamAvailPhys;

        // Internal inspection properties for unit tests
        internal LauncherTab CurrentTab { get { return _currentTab; } }
        internal bool IsHelpModalOpen { get { return _helpModalOverlay != null && _helpModalOverlay.Visibility == Visibility.Visible; } }
        internal bool IsSaveVaultModalOpen { get { return _saveVaultModalOverlay != null && _saveVaultModalOverlay.Visibility == Visibility.Visible; } }
        internal bool IsShrinkModalOpen { get { return _shrinkModalOverlay != null && _shrinkModalOverlay.Visibility == Visibility.Visible; } }
        internal string VaultStatusText { get { return _lblVaultStatus != null ? _lblVaultStatus.Text : ""; } }
        internal bool IsHomeSaveHintVisible { get { return _pnlHomeSaveHint != null && _pnlHomeSaveHint.Visibility == Visibility.Visible; } }
        internal int VaultModalItemCount { get { return _lstVaultSnapshots != null ? _lstVaultSnapshots.Items.Count : 0; } }
        internal bool HasActiveError { get { return _hasActiveError; } }
        internal string CurrentErrorText { get { return _activeErrorText ?? ""; } }
        internal bool IsAmbientAnimationRunning { get { return _ambientStarted && !_ambientPaused; } }
        internal bool IsGameRunningState { get { return _isGameRunning; } }
        internal bool IsInlineLogVisible { get { return _pnlInlineLog != null && _pnlInlineLog.Visibility == Visibility.Visible; } }
        internal bool IsCustomResInputVisible { get { return _pnlCustomResWrap != null && _pnlCustomResWrap.Visibility == Visibility.Visible; } }
        internal bool IsApplyUpdateVisible { get { return _btnApplyUpdate != null && _btnApplyUpdate.Visibility == Visibility.Visible; } }
        internal bool IsCheckUpdateVisible { get { return _btnCheckUpdate != null && _btnCheckUpdate.Visibility == Visibility.Visible && _btnCheckUpdate.IsEnabled; } }
        internal bool IsTopUpdatePillVisible { get { return _btnTopUpdatePill != null && _btnTopUpdatePill.Visibility == Visibility.Visible && _btnTopUpdatePill.IsEnabled; } }
        internal bool IsAutoUpdateToggleVisible { get { return _chkAutoUpdate != null && _chkAutoUpdate.IsEnabled && _chkAutoUpdate.Visibility == Visibility.Visible; } }
        internal string StepStatusText { get { return _lblStepStatus != null ? _lblStepStatus.Text : ""; } }
        internal string TimingText { get { return _lblTiming != null ? _lblTiming.Text : ""; } }
        internal string ConvertButtonText { get { return _btnConvert != null ? Convert.ToString(_btnConvert.Content) : ""; } }
        internal string PlayButtonText { get { return _btnPlay != null ? Convert.ToString(_btnPlay.Content) : ""; } }
        internal string DisplayHintText { get { return _lblDisplayHint != null ? _lblDisplayHint.Text : ""; } }
        internal bool IsHome4kAlertVisible { get { return _pnlHome4kAlert != null && _pnlHome4kAlert.Visibility == Visibility.Visible; } }
        internal bool IsConfigRes4kHighlightActive { get { return _pnlConfigRes4kPill != null && _pnlConfigRes4kPill.Visibility == Visibility.Visible; } }
        internal string DisplayModeValue { get { return _displayMode; } }
        internal void ClickQuickSwitchNon4kForTest() { OnQuickSwitchNon4kResClicked(this, EventArgs.Empty); }
        internal void LoadLauncherPrefsForTest() { LoadLauncherPrefs(); }
        internal string UpdateStatusText { get { return _lblUpdateStatus != null ? _lblUpdateStatus.Text : ""; } }
        internal string SourcePathText { get { return _txtSource != null ? _txtSource.Text : ""; } set { if (_txtSource != null) _txtSource.Text = value ?? ""; } }
        internal string OutputPathText { get { return _txtOutput != null ? _txtOutput.Text : ""; } set { if (_txtOutput != null) _txtOutput.Text = value ?? ""; } }
        internal string GpuInfoText { get { return _lblGpuInfo != null ? _lblGpuInfo.Text : ""; } }
        internal string CpuInfoText { get { return _lblCpuInfo != null ? _lblCpuInfo.Text : ""; } }
        internal string RamInfoText { get { return _lblRamInfo != null ? _lblRamInfo.Text : ""; } }
        internal string DiskInfoText { get { return _lblDiskInfo != null ? _lblDiskInfo.Text : ""; } }
        internal string LogText { get { return _txtLog != null ? _txtLog.Text : ""; } }
        internal int DisplayModeComboCount { get { return _cmbDisplayMode != null ? _cmbDisplayMode.Items.Count : 0; } }
        internal double MouseSensValue { get { return _mouseSensDegPerCount; } }
        internal bool MouseInvertYValue { get { return _mouseInvertY; } }
        internal bool AutoUpdateValue { get { return _autoUpdateEnabled; } }
        internal double CurrentProgressPermille { get { return _currentProgressPermille; } }
        internal LauncherLanguage EffectiveLanguage { get { return LauncherStrings.Current; } }
        internal LauncherLanguagePref LanguagePrefValue { get { return _languagePref; } }
        internal string LanguageToggleButtonText { get { return _btnLangToggle != null ? Convert.ToString(_btnLangToggle.Content) : ""; } }
        internal bool HasEmbeddedSnapAssets { get { return _snapIconBmp != null && _snapHandBmp != null; } }
        internal bool IsSnapCenterButtonVisible { get { return _btnSnapCenter != null && _btnSnapCenter.Visibility == Visibility.Visible; } }

        private static BitmapImage LoadEmbeddedPng(string resourceName) {
            try {
                Assembly asm = Assembly.GetExecutingAssembly();
                using (Stream st = asm.GetManifestResourceStream(resourceName)) {
                    if (st == null) return null;
                    var bmp = new BitmapImage();
                    bmp.BeginInit();
                    bmp.CacheOption = BitmapCacheOption.OnLoad;
                    bmp.StreamSource = st;
                    bmp.EndInit();
                    bmp.Freeze();
                    return bmp;
                }
            } catch {
                return null;
            }
        }

        internal static bool ShouldRunAmbientAnimationStatic(bool isWindowActive, bool isMinimized, bool isGameRunning, bool uiAnimationsAllowed) {
            return isWindowActive && !isMinimized && !isGameRunning && uiAnimationsAllowed;
        }

        private static SolidColorBrush FreezeBrush(Color c) {
            var b = new SolidColorBrush(c);
            b.Freeze();
            return b;
        }

        private static Color ToneToColor(UiSemanticTone tone) {
            switch (tone) {
                case UiSemanticTone.Success: return ColEmeraldBright;
                case UiSemanticTone.Info: return ColInfo;
                case UiSemanticTone.Warning: return ColWarn;
                case UiSemanticTone.Error: return ColErr;
                default: return ColPlat2;
            }
        }

        private void InitializeUi() {
            this.Title = LauncherStrings.F("win.title", _version);
            this.Width = WindowLogicalWidth;
            this.Height = WindowLogicalHeight;
            this.MinWidth = WindowLogicalWidth;
            this.MaxWidth = WindowLogicalWidth;
            this.MinHeight = WindowLogicalHeight;
            this.MaxHeight = WindowLogicalHeight;
            this.WindowStyle = WindowStyle.None;
            this.ResizeMode = ResizeMode.NoResize;
            this.WindowStartupLocation = WindowStartupLocation.CenterScreen;
            this.Background = FreezeBrush(ColVoid);
            this.Foreground = FreezeBrush(ColPlat1);
            this.FontFamily = LauncherStrings.IsEnglish ? FontUiEn : FontUiZh;
            this.FontSize = 12.5;
            this.SnapsToDevicePixels = true;
            this.UseLayoutRounding = true;
            TextOptions.SetTextFormattingMode(this, TextFormattingMode.Display);
            TextOptions.SetTextRenderingMode(this, TextRenderingMode.ClearType);

            // Load unified static Snap gauntlet icon & centerpiece hand from single-EXE manifest resources
            _snapIconBmp = LoadEmbeddedPng("snap_icon_128.png");
            _snapHandBmp = LoadEmbeddedPng("snap_hand.png");
            if (_snapIconBmp != null) {
                this.Icon = _snapIconBmp;
            }

            try {
                _uiAnimationsAllowed = SystemParameters.ClientAreaAnimation;
            } catch {
                _uiAnimationsAllowed = true;
            }

            _rootGrid = new Grid {
                Width = WindowLogicalWidth,
                Height = WindowLogicalHeight,
                Background = FreezeBrush(ColVoid),
                ClipToBounds = true
            };

            // Layer 0: Monumental Snap Emerald Eclipse backdrop
            _eclipseLayer = BuildEclipseLayer();
            _rootGrid.Children.Add(_eclipseLayer);

            // Outer chrome container (top bar + view host)
            var chromeDock = new DockPanel { LastChildFill = true };

            // Layer 1: Minimal Floating Header with 3-Segment Frosted Nav
            Grid topBar = BuildTopBar();
            DockPanel.SetDock(topBar, Dock.Top);
            chromeDock.Children.Add(topBar);

            // Layer 2: Fixed-size View Host (Home / Config / Log)
            var viewHost = new Grid { ClipToBounds = true };
            _viewHome = BuildHomeView();
            _viewConfig = BuildConfigView();
            _viewLog = BuildLogView();

            _viewConfig.Visibility = Visibility.Collapsed;
            _viewConfig.Opacity = 0.0;
            _viewLog.Visibility = Visibility.Collapsed;
            _viewLog.Opacity = 0.0;

            viewHost.Children.Add(_viewHome);
            viewHost.Children.Add(_viewConfig);
            viewHost.Children.Add(_viewLog);
            chromeDock.Children.Add(viewHost);
            _rootGrid.Children.Add(chromeDock);

            // Layer 2.5: Hardware-composited Thanos-Snap Shatter & Cosmic Dust Disintegration Particle Host
            _snapFxHost = new SnapDisintegrationHost {
                Width = WindowLogicalWidth,
                Height = WindowLogicalHeight,
                IsHitTestVisible = false
            };
            _rootGrid.Children.Add(_snapFxHost);

            // Layer 3: Frosted Modal Overlay (操作表与配置要求)
            _helpModalOverlay = BuildHelpModalOverlay();
            _rootGrid.Children.Add(_helpModalOverlay);

            // Layer 3.5: Frosted Save Vault Restore Modal
            _saveVaultModalOverlay = BuildSaveVaultModalOverlay();
            _rootGrid.Children.Add(_saveVaultModalOverlay);

            // Layer 3.6: Frosted Lossless Disk Shrink Modal
            _shrinkModalOverlay = BuildShrinkModalOverlay();
            _rootGrid.Children.Add(_shrinkModalOverlay);

            // Layer 3.7: Frosted External Upscaler (OptiScaler / NGX) Modal
            _extNgxModalOverlay = BuildExtNgxModalOverlay();
            _rootGrid.Children.Add(_extNgxModalOverlay);

            // Subtle 1px outer obsidian-gold platinum frame
            var outerFrame = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                IsHitTestVisible = false
            };
            _rootGrid.Children.Add(outerFrame);

            this.Content = _rootGrid;

            // Keyboard shortcut: Esc closes active modal or returns to Home
            this.PreviewKeyDown += delegate(object s, KeyEventArgs ke) {
                if (ke.Key == Key.Escape) {
                    if (IsExtNgxModalOpen) {
                        SetExtNgxModalVisible(false, true);
                        ke.Handled = true;
                    } else if (IsShrinkModalOpen) {
                        if (!_shrinkRunning) SetShrinkModalVisible(false, true);
                        ke.Handled = true;
                    } else if (IsSaveVaultModalOpen) {
                        SetSaveVaultModalVisible(false, true);
                        ke.Handled = true;
                    } else if (IsHelpModalOpen) {
                        SetHelpModalVisible(false, true);
                        ke.Handled = true;
                    } else if (_currentTab != LauncherTab.Home) {
                        SwitchTab(LauncherTab.Home, true);
                        ke.Handled = true;
                    }
                }
            };

            // Win11 native rounded corners + shadow on window handle creation
            this.SourceInitialized += delegate {
                try {
                    IntPtr hwnd = new WindowInteropHelper(this).Handle;
                    if (hwnd != IntPtr.Zero) {
                        int pref = DWMWCP_ROUND;
                        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, ref pref, sizeof(int));
                    }
                } catch { }
            };

            // Ambient animation pause/resume on focus/minimize changes
            this.Activated += delegate {
                _isWindowActive = true;
                UpdateAmbientAnimationState();
            };
            this.Deactivated += delegate {
                _isWindowActive = false;
                UpdateAmbientAnimationState();
            };
            this.StateChanged += delegate {
                UpdateAmbientAnimationState();
            };

            BuildAmbientStoryboards();
            UpdateStepFilamentsUi(new double[TotalSteps + 1], null);
        }

        // =========================================================================
        // Layer 0: Monumental Snap Gold-Violet Cosmic Eclipse
        // =========================================================================
        private Grid BuildEclipseLayer() {
            var layer = new Grid {
                Width = WindowLogicalWidth,
                Height = WindowLogicalHeight,
                IsHitTestVisible = false,
                RenderTransformOrigin = new Point(0.5, EclipseCenterY / WindowLogicalHeight)
            };
            _eclipseScale = new ScaleTransform(1.0, 1.0);
            layer.RenderTransform = _eclipseScale;
            _eclipseBlur = new BlurEffect { Radius = 0.0, RenderingBias = RenderingBias.Performance };
            layer.Effect = _eclipseBlur;

            // Deep obsidian abyssal backdrop with centered subtle warm charcoal vignette
            var coronaBg = new RadialGradientBrush {
                GradientOrigin = new Point(0.5, 0.39),
                Center = new Point(0.5, 0.39),
                RadiusX = 0.52,
                RadiusY = 0.58
            };
            coronaBg.GradientStops.Add(new GradientStop(Color.FromRgb(22, 18, 28), 0.0));
            coronaBg.GradientStops.Add(new GradientStop(Color.FromRgb(13, 12, 19), 0.36));
            coronaBg.GradientStops.Add(new GradientStop(Color.FromRgb(8, 8, 12), 0.64));
            coronaBg.GradientStops.Add(new GradientStop(Color.FromRgb(4, 4, 7), 1.0));
            coronaBg.Freeze();
            layer.Children.Add(new Rectangle { Fill = coronaBg });

            // Left warm metallic gold atmospheric glow
            var goldWash = new RadialGradientBrush {
                GradientOrigin = new Point(0.36, 0.38),
                Center = new Point(0.36, 0.38),
                RadiusX = 0.34,
                RadiusY = 0.44
            };
            goldWash.GradientStops.Add(new GradientStop(Color.FromArgb(78, 245, 196, 81), 0.0));
            goldWash.GradientStops.Add(new GradientStop(Color.FromArgb(32, 201, 150, 58), 0.46));
            goldWash.GradientStops.Add(new GradientStop(Color.FromArgb(0, 6, 7, 10), 1.0));
            goldWash.Freeze();
            _goldWashRect = new Rectangle { Fill = goldWash, Opacity = 0.72 };
            layer.Children.Add(_goldWashRect);

            // Right cosmic infinity-violet atmospheric glow
            var violetWash = new RadialGradientBrush {
                GradientOrigin = new Point(0.64, 0.40),
                Center = new Point(0.64, 0.40),
                RadiusX = 0.36,
                RadiusY = 0.46
            };
            violetWash.GradientStops.Add(new GradientStop(Color.FromArgb(88, 147, 51, 234), 0.0));
            violetWash.GradientStops.Add(new GradientStop(Color.FromArgb(34, 124, 58, 237), 0.48));
            violetWash.GradientStops.Add(new GradientStop(Color.FromArgb(0, 6, 7, 10), 1.0));
            violetWash.Freeze();
            _violetWashRect = new Rectangle { Fill = violetWash, Opacity = 0.72 };
            layer.Children.Add(_violetWashRect);

            // Canvas for exact 960x580 architectural geometry centered at (480, 228)
            var canvas = new Canvas { Width = WindowLogicalWidth, Height = WindowLogicalHeight };

            // Architectural subtle gold-pewter axis hairlines
            var axisBrush = FreezeBrush(Color.FromArgb(14, 245, 212, 148));
            canvas.Children.Add(new Line { X1 = EclipseCenterX, Y1 = 0, X2 = EclipseCenterX, Y2 = WindowLogicalHeight, Stroke = axisBrush, StrokeThickness = 1 });
            canvas.Children.Add(new Line { X1 = 0, Y1 = EclipseCenterY, X2 = WindowLogicalWidth, Y2 = EclipseCenterY, Stroke = axisBrush, StrokeThickness = 1 });

            // Horizon dual gold-to-violet light bleed beneath eclipse
            var bleedGrad = new LinearGradientBrush { StartPoint = new Point(0, 0.5), EndPoint = new Point(1, 0.5) };
            bleedGrad.GradientStops.Add(new GradientStop(Color.FromArgb(0, 245, 196, 81), 0.0));
            bleedGrad.GradientStops.Add(new GradientStop(Color.FromArgb(30, 245, 196, 81), 0.36));
            bleedGrad.GradientStops.Add(new GradientStop(Color.FromArgb(34, 168, 85, 247), 0.66));
            bleedGrad.GradientStops.Add(new GradientStop(Color.FromArgb(0, 124, 58, 237), 1.0));
            bleedGrad.Freeze();
            var bleed = new Ellipse {
                Width = 680,
                Height = 56,
                Fill = bleedGrad,
                Effect = new BlurEffect { Radius = 30, RenderingBias = RenderingBias.Performance }
            };
            Canvas.SetLeft(bleed, EclipseCenterX - 340);
            Canvas.SetTop(bleed, EclipseCenterY - 28);
            canvas.Children.Add(bleed);

            // Outer breathing soft gold->violet corona halo
            var coronaStroke = CreateLinearBrush(ColGoldBright, ColVioletBright, 25);
            _coronaScale = new ScaleTransform(1.0, 1.0);
            _coronaOuter = new Ellipse {
                Width = 278,
                Height = 278,
                Stroke = coronaStroke,
                StrokeThickness = 18,
                Opacity = 0.28,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _coronaScale,
                Effect = new BlurEffect { Radius = 28, RenderingBias = RenderingBias.Performance }
            };
            Canvas.SetLeft(_coronaOuter, EclipseCenterX - 139);
            Canvas.SetTop(_coronaOuter, EclipseCenterY - 139);
            canvas.Children.Add(_coronaOuter);

            // Fine inner dual gold->violet glow ring
            _fineGlow = new Ellipse {
                Width = 266,
                Height = 266,
                Stroke = CreateLinearBrush(ColGoldBright, ColVioletBright, 35),
                StrokeThickness = 3.2,
                Opacity = 0.56,
                Effect = new BlurEffect { Radius = 10, RenderingBias = RenderingBias.Performance }
            };
            Canvas.SetLeft(_fineGlow, EclipseCenterX - 133);
            Canvas.SetTop(_fineGlow, EclipseCenterY - 133);
            canvas.Children.Add(_fineGlow);

            // Pitch-black obsidian eclipse inner disc
            var disc = new Ellipse {
                Width = 260,
                Height = 260,
                Fill = FreezeBrush(ColEclipseDisc)
            };
            Canvas.SetLeft(disc, EclipseCenterX - 130);
            Canvas.SetTop(disc, EclipseCenterY - 130);
            canvas.Children.Add(disc);

            // Dedicated concentric breathing halo immediately framing the 196x196 center SNAP button
            _snapCenterBreathScale = new ScaleTransform(1.0, 1.0);
            _snapCenterBreathAura = new Ellipse {
                Width = 208,
                Height = 208,
                Stroke = CreateLinearBrush(ColGoldBright, ColVioletBright, 35),
                StrokeThickness = 11,
                Opacity = 0.34,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _snapCenterBreathScale,
                Effect = new BlurEffect { Radius = 18, RenderingBias = RenderingBias.Performance }
            };
            Canvas.SetLeft(_snapCenterBreathAura, EclipseCenterX - 104);
            Canvas.SetTop(_snapCenterBreathAura, EclipseCenterY - 104);
            canvas.Children.Add(_snapCenterBreathAura);

            // Razor-crisp rotating gold / champagne / violet specular rim
            var rimBrush = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(1, 1) };
            rimBrush.GradientStops.Add(new GradientStop(Color.FromArgb(245, 255, 240, 194), 0.0));
            rimBrush.GradientStops.Add(new GradientStop(Color.FromArgb(215, 245, 196, 81), 0.34));
            rimBrush.GradientStops.Add(new GradientStop(Color.FromArgb(195, 168, 85, 247), 0.70));
            rimBrush.GradientStops.Add(new GradientStop(Color.FromArgb(30, 16, 12, 26), 1.0));
            rimBrush.Freeze();
            _rimRotate = new RotateTransform(0);
            _rimEllipse = new Ellipse {
                Width = 264,
                Height = 264,
                Stroke = rimBrush,
                StrokeThickness = 1.6,
                Opacity = 0.94,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _rimRotate
            };
            Canvas.SetLeft(_rimEllipse, EclipseCenterX - 132);
            Canvas.SetTop(_rimEllipse, EclipseCenterY - 132);
            canvas.Children.Add(_rimEllipse);

            // Converting perimeter reactor progress arc (radius 138 around 480,228) in Gold -> Violet
            var progStroke = CreateLinearBrush(ColGoldBright, ColVioletBright, 40);
            _eclipseProgArc = new System.Windows.Shapes.Path {
                Stroke = progStroke,
                StrokeThickness = 3.4,
                StrokeStartLineCap = PenLineCap.Round,
                StrokeEndLineCap = PenLineCap.Round,
                Opacity = 0.0,
                Effect = new DropShadowEffect {
                    Color = ColGoldBright,
                    BlurRadius = 16,
                    ShadowDepth = 0,
                    Opacity = 0.78
                }
            };
            canvas.Children.Add(_eclipseProgArc);

            // Closed ring used at 100% completion (avoids degenerate 360-deg ArcSegment)
            _eclipseFullRing = new Ellipse {
                Width = 276,
                Height = 276,
                Stroke = progStroke,
                StrokeThickness = 3.0,
                Opacity = 0.0,
                Effect = new DropShadowEffect {
                    Color = ColGoldBright,
                    BlurRadius = 16,
                    ShadowDepth = 0,
                    Opacity = 0.72
                }
            };
            Canvas.SetLeft(_eclipseFullRing, EclipseCenterX - 138);
            Canvas.SetTop(_eclipseFullRing, EclipseCenterY - 138);
            canvas.Children.Add(_eclipseFullRing);

            layer.Children.Add(canvas);
            return layer;
        }

        private void UpdateEclipseProgressArc(double permille, bool showRing) {
            if (_eclipseProgArc == null || _eclipseFullRing == null) return;
            double frac = Math.Max(0.0, Math.Min(1.0, permille / 1000.0));
            if (!showRing || frac <= 0.001) {
                _eclipseProgArc.Data = null;
                _eclipseProgArc.Opacity = 0.0;
                _eclipseFullRing.Opacity = 0.0;
                return;
            }
            if (frac >= 0.998) {
                _eclipseProgArc.Data = null;
                _eclipseProgArc.Opacity = 0.0;
                _eclipseFullRing.Opacity = 0.92;
                return;
            }
            _eclipseFullRing.Opacity = 0.0;
            const double cx = EclipseCenterX;
            const double cy = EclipseCenterY;
            const double r = 138.0;
            double angleRad = (frac * 360.0 - 90.0) * Math.PI / 180.0;
            Point startPt = new Point(cx, cy - r);
            Point endPt = new Point(cx + r * Math.Cos(angleRad), cy + r * Math.Sin(angleRad));
            bool isLarge = frac > 0.5;
            var fig = new PathFigure { StartPoint = startPt, IsClosed = false };
            fig.Segments.Add(new ArcSegment(endPt, new Size(r, r), 0, isLarge, SweepDirection.Clockwise, true));
            var geo = new PathGeometry();
            geo.Figures.Add(fig);
            geo.Freeze();
            _eclipseProgArc.Data = geo;
            _eclipseProgArc.Opacity = 0.98;
        }

        // =========================================================================
        // Layer 1: Minimal Top Bar + Floating 3-Segment Frosted Capsule
        // =========================================================================
        private Grid BuildTopBar() {
            var bar = new Grid {
                Height = 54,
                Background = Brushes.Transparent
            };
            bar.MouseLeftButtonDown += delegate(object s, MouseButtonEventArgs e) {
                if (e.ButtonState == MouseButtonState.Pressed) {
                    try { this.DragMove(); } catch { }
                }
            };

            // Left: Unified Static Snap Gauntlet Icon + Title
            var leftStack = new StackPanel {
                Orientation = Orientation.Horizontal,
                VerticalAlignment = VerticalAlignment.Center,
                HorizontalAlignment = HorizontalAlignment.Left,
                Margin = new Thickness(20, 0, 0, 0)
            };

            if (_snapIconBmp != null) {
                var badgeImg = new Image {
                    Source = _snapIconBmp,
                    Width = 26,
                    Height = 26,
                    Margin = new Thickness(0, 0, 10, 0),
                    VerticalAlignment = VerticalAlignment.Center
                };
                RenderOptions.SetBitmapScalingMode(badgeImg, BitmapScalingMode.HighQuality);
                leftStack.Children.Add(badgeImg);
            } else {
                var sealBorder = new Border {
                    Width = 24,
                    Height = 24,
                    CornerRadius = new CornerRadius(7),
                    BorderBrush = FreezeBrush(Color.FromArgb(115, 245, 196, 81)),
                    BorderThickness = new Thickness(1),
                    Margin = new Thickness(0, 0, 10, 0),
                    Background = CreateLinearBrush(Color.FromRgb(42, 34, 22), Color.FromRgb(12, 11, 16), 145)
                };
                sealBorder.Child = new TextBlock {
                    Text = "S",
                    FontFamily = FontDisp,
                    FontSize = 13,
                    FontWeight = FontWeights.Bold,
                    Foreground = FreezeBrush(ColGoldPale),
                    HorizontalAlignment = HorizontalAlignment.Center,
                    VerticalAlignment = VerticalAlignment.Center
                };
                leftStack.Children.Add(sealBorder);
            }

            _lblWinTitle = new TextBlock {
                Text = LauncherStrings.F("win.title", _version),
                FontSize = 12,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(Color.FromArgb(228, 243, 240, 235)),
                VerticalAlignment = VerticalAlignment.Center
            };
            leftStack.Children.Add(_lblWinTitle);
            bar.Children.Add(leftStack);

            // Center: Floating iOS Frosted 3-Segment Nav Capsule
            var segOuter = new Border {
                Height = 32,
                CornerRadius = new CornerRadius(16),
                Padding = new Thickness(3),
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center,
                Background = FreezeBrush(Color.FromArgb(196, 10, 10, 16)),
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1)
            };
            var segPanel = new StackPanel { Orientation = Orientation.Horizontal };

            _navHomeDot = new Ellipse {
                Width = 5,
                Height = 5,
                Fill = FreezeBrush(ColEmeraldBright),
                Margin = new Thickness(0, 0, 6, 0),
                VerticalAlignment = VerticalAlignment.Center
            };
            var homeContent = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            homeContent.Children.Add(_navHomeDot);
            _lblNavHome = new TextBlock { Text = LauncherStrings.T("nav.home"), VerticalAlignment = VerticalAlignment.Center };
            homeContent.Children.Add(_lblNavHome);

            _btnNavHome = CreateSegButton(homeContent, true);
            _btnNavHome.Click += delegate { SwitchTab(LauncherTab.Home, true); };

            _lblNavConfig = new TextBlock { Text = LauncherStrings.T("nav.config"), VerticalAlignment = VerticalAlignment.Center };
            _btnNavConfig = CreateSegButton(_lblNavConfig, false);
            _btnNavConfig.Margin = new Thickness(2, 0, 0, 0);
            _btnNavConfig.Click += delegate { SwitchTab(LauncherTab.Config, true); };

            _lblNavLog = new TextBlock { Text = LauncherStrings.T("nav.log"), VerticalAlignment = VerticalAlignment.Center };
            _btnNavLog = CreateSegButton(_lblNavLog, false);
            _btnNavLog.Margin = new Thickness(2, 0, 0, 0);
            _btnNavLog.Click += delegate { SwitchTab(LauncherTab.Log, true); };

            segPanel.Children.Add(_btnNavHome);
            segPanel.Children.Add(_btnNavConfig);
            segPanel.Children.Add(_btnNavLog);
            segOuter.Child = segPanel;
            bar.Children.Add(segOuter);

            // Right: Update Status Pill + Help Pill + Language Switch Pill + Min/Close Circular Buttons
            var rightStack = new StackPanel {
                Orientation = Orientation.Horizontal,
                VerticalAlignment = VerticalAlignment.Center,
                HorizontalAlignment = HorizontalAlignment.Right,
                Margin = new Thickness(0, 0, 18, 0)
            };

            _btnTopUpdatePill = CreateGhostPillButton(LauncherStrings.T("cfg.upd.check"), 28, 11);
            _btnTopUpdatePill.Padding = new Thickness(10, 0, 10, 0);
            _btnTopUpdatePill.Margin = new Thickness(0, 0, 6, 0);
            _btnTopUpdatePill.Click += delegate {
                if (_hasStagedUpdateVisual) {
                    ApplyStagedUpdateAndRestart(true);
                } else {
                    StartUpdateCheck(true, false);
                }
            };

            _btnHelpInfo = CreateGhostPillButton(LauncherStrings.T("top.help"), 28, 11);
            _btnHelpInfo.Padding = new Thickness(10, 0, 10, 0);
            _btnHelpInfo.Margin = new Thickness(0, 0, 6, 0);
            _btnHelpInfo.Click += delegate { SetHelpModalVisible(true, true); };

            _btnLangToggle = CreateGhostPillButton(LauncherStrings.T("top.lang.btn"), 28, 11);
            _btnLangToggle.Padding = new Thickness(9, 0, 9, 0);
            _btnLangToggle.Margin = new Thickness(0, 0, 8, 0);
            _btnLangToggle.ToolTip = LauncherStrings.T("top.lang.tooltip");
            _btnLangToggle.Click += OnLanguageToggleClicked;

            _btnMin = CreateCircularWinButton("—", false);
            _btnMin.ToolTip = LauncherStrings.T("top.min.tooltip");
            _btnMin.Margin = new Thickness(0, 0, 6, 0);
            _btnMin.Click += delegate { this.WindowState = WindowState.Minimized; };

            _btnClose = CreateCircularWinButton("✕", true);
            _btnClose.ToolTip = LauncherStrings.T("top.close.tooltip");
            _btnClose.Click += delegate { this.Close(); };

            rightStack.Children.Add(_btnTopUpdatePill);
            rightStack.Children.Add(_btnHelpInfo);
            rightStack.Children.Add(_btnLangToggle);
            rightStack.Children.Add(_btnMin);
            rightStack.Children.Add(_btnClose);
            bar.Children.Add(rightStack);

            return bar;
        }

        // =========================================================================
        // Layer 2A: Home Monument Stage (Zero Bloat)
        // =========================================================================
        private Grid BuildHomeView() {
            var root = new Grid {
                Margin = new Thickness(26, 0, 26, 20)
            };
            root.RowDefinitions.Add(new RowDefinition { Height = new GridLength(1, GridUnitType.Star) });
            root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto }); // Alert / Telemetry / Inline Log
            root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto }); // Bottom Action Dock

            // Row 0: Center Monument Stage (Exact alignment over Gold-Violet Eclipse at 480, 228)
            var monumentHost = new Grid {
                HorizontalAlignment = HorizontalAlignment.Stretch,
                VerticalAlignment = VerticalAlignment.Stretch
            };

            _lblHomeEyebrow = new TextBlock {
                Text = "LOCAL NATIVE BUILD · CHECKING HARDWARE",
                FontFamily = FontMono,
                FontSize = 10.5,
                Foreground = FreezeBrush(Color.FromArgb(204, 252, 231, 174)),
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Top,
                Margin = new Thickness(0, 18, 0, 0)
            };

            // Center circular SNAP button (same golden gauntlet snapping hand as the app icon)
            _btnSnapCenter = BuildSnapCenterButton();
            _btnSnapCenter.HorizontalAlignment = HorizontalAlignment.Center;
            _btnSnapCenter.VerticalAlignment = VerticalAlignment.Top;
            // TopBar height = 54, EclipseCenterY = 228 -> center in Row 0 is y = 174 -> top = 174 - 98 = 76
            _btnSnapCenter.Margin = new Thickness(0, EclipseCenterY - 54.0 - SnapButtonRadius, 0, 0);

            // Hidden legacy wordmark ref (kept compact for converting readout above percentage)
            _titleHeroLarge = CreateTrackedTitaniumWordmark("SNAP", 20, 4.0);
            _titleHeroLarge.Visibility = Visibility.Collapsed;

            _titleHeroCompact = CreateTrackedTitaniumWordmark("SNAP", 24, 7.0);
            _titleHeroCompact.Opacity = 0.88;
            _titleHeroCompact.Visibility = Visibility.Collapsed;

            _pnlConvertingReadout = new StackPanel {
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Top,
                Visibility = Visibility.Collapsed,
                Margin = new Thickness(0, EclipseCenterY - 54.0 - 52.0, 0, 0)
            };
            _lblConvertingPct = new TextBlock {
                Text = "0.0%",
                FontFamily = FontDisp,
                FontSize = 46,
                FontWeight = FontWeights.Light,
                Foreground = FreezeBrush(Colors.White),
                HorizontalAlignment = HorizontalAlignment.Center,
                Margin = new Thickness(0, 2, 0, 0),
                Effect = new DropShadowEffect { Color = ColGoldBright, BlurRadius = 26, ShadowDepth = 0, Opacity = 0.48 }
            };
            _lblStepStatus = new TextBlock {
                Text = LauncherStrings.T("home.step.init"),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColGoldPale),
                HorizontalAlignment = HorizontalAlignment.Center,
                TextAlignment = TextAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                MaxWidth = 680,
                Margin = new Thickness(0, 26, 0, 0)
            };
            _pnlConvertingReadout.Children.Add(_titleHeroCompact);
            _pnlConvertingReadout.Children.Add(_lblConvertingPct);
            _pnlConvertingReadout.Children.Add(_lblStepStatus);

            _lblHomeSubtitle = new TextBlock {
                Text = LauncherStrings.T("home.subtitle.default"),
                FontSize = 12,
                Foreground = FreezeBrush(ColPlat2),
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Bottom,
                TextAlignment = TextAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                MaxWidth = 820,
                Margin = new Thickness(0, 0, 0, 14)
            };

            monumentHost.Children.Add(_lblHomeEyebrow);
            monumentHost.Children.Add(_btnSnapCenter);
            monumentHost.Children.Add(_pnlConvertingReadout);
            monumentHost.Children.Add(_lblHomeSubtitle);
            Grid.SetRow(monumentHost, 0);
            root.Children.Add(monumentHost);

            // Row 1: Slot holding Error Banner / Telemetry Strip / Inline 3-Line Log
            var midSlot = new StackPanel {
                HorizontalAlignment = HorizontalAlignment.Stretch,
                Margin = new Thickness(0, 0, 0, 11)
            };

            // Alert / Error Banner on Home Stage (collapsed unless error)
            _pnlHomeError = new Border {
                Visibility = Visibility.Collapsed,
                CornerRadius = new CornerRadius(12),
                Padding = new Thickness(14, 8, 12, 8),
                Margin = new Thickness(0, 0, 0, 8),
                Background = FreezeBrush(Color.FromArgb(208, 56, 13, 19)),
                BorderBrush = FreezeBrush(Color.FromArgb(140, 248, 113, 113)),
                BorderThickness = new Thickness(1)
            };
            var errGrid = new DockPanel { LastChildFill = true };
            _btnErrFix = CreateGhostPillButton(LauncherStrings.T("home.err.fix_btn"), 24, 10.5);
            _btnErrFix.Margin = new Thickness(10, 0, 0, 0);
            _btnErrFix.Click += delegate { SwitchTab(LauncherTab.Config, true); };
            DockPanel.SetDock(_btnErrFix, Dock.Right);
            errGrid.Children.Add(_btnErrFix);

            _lblHomeError = new TextBlock {
                Foreground = FreezeBrush(Color.FromRgb(254, 215, 215)),
                FontSize = 11.5,
                TextWrapping = TextWrapping.Wrap,
                VerticalAlignment = VerticalAlignment.Center
            };
            errGrid.Children.Add(_lblHomeError);
            _pnlHomeError.Child = errGrid;
            midSlot.Children.Add(_pnlHomeError);

            // Non-intrusive Save Recovery Hint on Home Stage (collapsed unless live saves == 0 & Vault has backups)
            _pnlHomeSaveHint = new Border {
                Visibility = Visibility.Collapsed,
                CornerRadius = new CornerRadius(12),
                Padding = new Thickness(14, 7, 12, 7),
                Margin = new Thickness(0, 0, 0, 8),
                Background = FreezeBrush(Color.FromArgb(202, 26, 21, 14)),
                BorderBrush = FreezeBrush(Color.FromArgb(132, 245, 196, 81)),
                BorderThickness = new Thickness(1)
            };
            var hintGrid = new DockPanel { LastChildFill = true };
            _btnHomeRestoreSaves = CreateGhostPillButton(LauncherStrings.T("home.vault.restore_btn"), 24, 10.5);
            _btnHomeRestoreSaves.Margin = new Thickness(10, 0, 0, 0);
            _btnHomeRestoreSaves.BorderBrush = FreezeBrush(Color.FromArgb(148, 245, 196, 81));
            _btnHomeRestoreSaves.Foreground = FreezeBrush(ColGoldBright);
            _btnHomeRestoreSaves.Click += OnOpenRestoreModalClicked;
            DockPanel.SetDock(_btnHomeRestoreSaves, Dock.Right);
            hintGrid.Children.Add(_btnHomeRestoreSaves);

            _lblHomeSaveHint = new TextBlock {
                Foreground = FreezeBrush(ColGoldPale),
                FontSize = 11.5,
                TextTrimming = TextTrimming.CharacterEllipsis,
                VerticalAlignment = VerticalAlignment.Center
            };
            hintGrid.Children.Add(_lblHomeSaveHint);
            _pnlHomeSaveHint.Child = hintGrid;
            midSlot.Children.Add(_pnlHomeSaveHint);

            // High-Visibility Glowing / Pulsing Native 4K Resolution Check Banner (visible whenever 4K+ selected)
            int initQw, initQh;
            ComputeQuickNon4kTargetStatic(_deskWidth, _deskHeight, out initQw, out initQh);
            _pnlHome4kAlert = new Border {
                Visibility = Visibility.Visible,
                HorizontalAlignment = HorizontalAlignment.Center,
                Width = 900,
                CornerRadius = new CornerRadius(12),
                Margin = new Thickness(0, 2, 0, 6),
                Background = CreateLinearBrush(Color.FromArgb(236, 74, 24, 6), Color.FromArgb(232, 42, 14, 7), 0),
                BorderBrush = FreezeBrush(Color.FromArgb(235, 255, 190, 48)),
                BorderThickness = new Thickness(1.6),
                Effect = new DropShadowEffect {
                    Color = Color.FromRgb(255, 172, 12),
                    BlurRadius = 20,
                    ShadowDepth = 0,
                    Opacity = 0.72
                }
            };
            var alertHost = new Grid();
            _home4kPulseBorder = new Border {
                CornerRadius = new CornerRadius(11),
                BorderBrush = FreezeBrush(Color.FromRgb(255, 232, 132)),
                BorderThickness = new Thickness(2.0),
                Background = CreateLinearBrush(Color.FromArgb(44, 255, 200, 56), Color.FromArgb(12, 255, 148, 24), 90),
                IsHitTestVisible = false,
                Opacity = 0.85
            };
            alertHost.Children.Add(_home4kPulseBorder);

            var alertDock = new DockPanel {
                LastChildFill = true,
                Margin = new Thickness(13, 6, 11, 6)
            };

            var alertBtnRow = new StackPanel {
                Orientation = Orientation.Horizontal,
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(10, 0, 0, 0)
            };
            _btnHome4kQuickSwitch = CreateObsidianRectButton(LauncherStrings.F("home.res4k.btn_quick", initQw, initQh), 26, 11);
            _btnHome4kQuickSwitch.Background = CreateLinearBrush(Color.FromRgb(255, 196, 54), Color.FromRgb(218, 126, 16), 90);
            _btnHome4kQuickSwitch.BorderBrush = FreezeBrush(Color.FromRgb(255, 242, 186));
            _btnHome4kQuickSwitch.Foreground = FreezeBrush(Color.FromRgb(20, 12, 4));
            _btnHome4kQuickSwitch.FontWeight = FontWeights.Bold;
            _btnHome4kQuickSwitch.Padding = new Thickness(11, 0, 11, 0);
            _btnHome4kQuickSwitch.Margin = new Thickness(0, 0, 6, 0);
            _btnHome4kQuickSwitch.Click += OnQuickSwitchNon4kResClicked;
            alertBtnRow.Children.Add(_btnHome4kQuickSwitch);

            _btnHome4kChangeRes = CreateGhostPillButton(LauncherStrings.T("home.res4k.btn_config"), 26, 10.5);
            _btnHome4kChangeRes.BorderBrush = FreezeBrush(Color.FromArgb(200, 255, 204, 88));
            _btnHome4kChangeRes.Foreground = FreezeBrush(Color.FromRgb(255, 236, 178));
            _btnHome4kChangeRes.Click += OnJumpToResolutionConfigClicked;
            alertBtnRow.Children.Add(_btnHome4kChangeRes);

            DockPanel.SetDock(alertBtnRow, Dock.Right);
            alertDock.Children.Add(alertBtnRow);

            var alertTextRow = new DockPanel { LastChildFill = true, VerticalAlignment = VerticalAlignment.Center };
            _home4kBeaconDot = new Ellipse {
                Width = 10,
                Height = 10,
                Fill = FreezeBrush(Color.FromRgb(255, 214, 64)),
                Margin = new Thickness(0, 0, 10, 0),
                VerticalAlignment = VerticalAlignment.Center,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = new ScaleTransform(1.0, 1.0),
                Effect = new DropShadowEffect {
                    Color = Color.FromRgb(255, 196, 36),
                    BlurRadius = 10,
                    ShadowDepth = 0,
                    Opacity = 0.95
                }
            };
            DockPanel.SetDock(_home4kBeaconDot, Dock.Left);
            alertTextRow.Children.Add(_home4kBeaconDot);

            var alertCopyStack = new StackPanel { VerticalAlignment = VerticalAlignment.Center };
            _lblHome4kTitle = new TextBlock {
                Text = LauncherStrings.T("home.res4k.title"),
                FontSize = 11.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(Color.FromRgb(255, 232, 138)),
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            _lblHome4kBody = new TextBlock {
                Text = LauncherStrings.F("home.res4k.body", _deskWidth, _deskHeight),
                FontSize = 10.2,
                Foreground = FreezeBrush(Color.FromRgb(255, 240, 214)),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 1, 0, 0)
            };
            alertCopyStack.Children.Add(_lblHome4kTitle);
            alertCopyStack.Children.Add(_lblHome4kBody);
            alertTextRow.Children.Add(alertCopyStack);

            alertDock.Children.Add(alertTextRow);
            alertHost.Children.Add(alertDock);
            _pnlHome4kAlert.Child = alertHost;
            midSlot.Children.Add(_pnlHome4kAlert);

            // Single-line Telemetry Summary Pill (clickable -> Config page)
            _telemetryStrip = new Border {
                HorizontalAlignment = HorizontalAlignment.Center,
                MaxWidth = 900,
                CornerRadius = new CornerRadius(99),
                Padding = new Thickness(14, 7, 14, 7),
                Background = FreezeBrush(Color.FromArgb(166, 11, 11, 17)),
                BorderBrush = FreezeBrush(Color.FromArgb(42, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                ToolTip = LauncherStrings.T("home.tel.tooltip")
            };
            _telemetryStrip.MouseLeftButtonUp += delegate { SwitchTab(LauncherTab.Config, true); };
            var telRow = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _telemetryDot = new Ellipse {
                Width = 6,
                Height = 6,
                Fill = FreezeBrush(ColEmeraldBright),
                Margin = new Thickness(0, 0, 7, 0),
                VerticalAlignment = VerticalAlignment.Center
            };
            _lblTelGpu = CreateTelText(LauncherStrings.T("home.tel.gpu_checking"));
            _lblTelCpu = CreateTelText(LauncherStrings.T("home.tel.cpu_checking"));
            _lblTelRam = CreateTelText(LauncherStrings.T("home.tel.ram_checking"));
            _lblTelDisk = CreateTelText(LauncherStrings.T("home.tel.disk_checking"));
            _lblTelRes = CreateTelText(LauncherStrings.F("home.tel.res_fmt", DefaultDisplayWidth, DefaultDisplayHeight, LauncherStrings.T("home.tel.res_borderless")));
            _lblTelKbm = CreateTelText(LauncherStrings.F("home.tel.kbm_fmt", 0.07));

            telRow.Children.Add(_telemetryDot);
            telRow.Children.Add(_lblTelGpu);
            telRow.Children.Add(CreateTelDivider());
            telRow.Children.Add(_lblTelCpu);
            telRow.Children.Add(CreateTelDivider());
            telRow.Children.Add(_lblTelRam);
            telRow.Children.Add(CreateTelDivider());
            telRow.Children.Add(_lblTelDisk);
            telRow.Children.Add(CreateTelDivider());
            telRow.Children.Add(_lblTelRes);
            telRow.Children.Add(CreateTelDivider());
            telRow.Children.Add(_lblTelKbm);
            _telemetryStrip.Child = telRow;
            midSlot.Children.Add(_telemetryStrip);

            // Inline 3-Line Translucent Live Log (shown during conversion)
            _pnlInlineLog = new Border {
                Visibility = Visibility.Collapsed,
                CornerRadius = new CornerRadius(14),
                Padding = new Thickness(14, 8, 14, 8),
                Background = FreezeBrush(Color.FromArgb(202, 7, 7, 12)),
                BorderBrush = FreezeBrush(Color.FromArgb(42, 245, 212, 148)),
                BorderThickness = new Thickness(1)
            };
            var ilStack = new StackPanel();
            _lblInlineLog1 = CreateInlineLogLine();
            _lblInlineLog2 = CreateInlineLogLine();
            _lblInlineLog3 = CreateInlineLogLine();
            ilStack.Children.Add(_lblInlineLog1);
            ilStack.Children.Add(_lblInlineLog2);
            ilStack.Children.Add(_lblInlineLog3);
            _pnlInlineLog.Child = ilStack;
            midSlot.Children.Add(_pnlInlineLog);

            Grid.SetRow(midSlot, 1);
            root.Children.Add(midSlot);

            // Row 2: Floating Bottom Smoked Obsidian Action Dock
            var dock = CreateObsidianGlassCard(20, new Thickness(18, 13, 18, 13));
            var dockStack = new StackPanel();

            // Top sub-row: 8-Segment Hairline Filaments + Right Clock
            var filDock = new DockPanel { LastChildFill = true, Margin = new Thickness(0, 0, 0, 11) };
            _lblTiming = new TextBlock {
                Text = LauncherStrings.T("home.timing.idle"),
                FontFamily = FontMono,
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(14, 0, 0, 0)
            };
            DockPanel.SetDock(_lblTiming, Dock.Right);
            filDock.Children.Add(_lblTiming);

            var filGrid = new Grid();
            for (int s = 1; s <= TotalSteps; s++) {
                filGrid.ColumnDefinitions.Add(new ColumnDefinition {
                    Width = new GridLength(s == 5 ? 1.5 : 1.0, GridUnitType.Star)
                });
            }
            for (int s = 1; s <= TotalSteps; s++) {
                var cell = new StackPanel { Margin = new Thickness(s == 1 ? 0 : 3, 0, s == TotalSteps ? 0 : 3, 0) };
                var track = new Border {
                    Height = 3.5,
                    CornerRadius = new CornerRadius(2),
                    Background = FreezeBrush(Color.FromArgb(34, 245, 212, 148)),
                    ClipToBounds = true,
                    Margin = new Thickness(0, 0, 0, 4)
                };
                var fillGrid = new Grid();
                var cFill = new ColumnDefinition { Width = new GridLength(0.0, GridUnitType.Star) };
                var cRest = new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) };
                fillGrid.ColumnDefinitions.Add(cFill);
                fillGrid.ColumnDefinitions.Add(cRest);
                var fill = new Border {
                    Height = 3.5,
                    CornerRadius = new CornerRadius(2),
                    Background = CreateLinearBrush(ColGoldBright, ColVioletBright, 0)
                };
                Grid.SetColumn(fill, 0);
                fillGrid.Children.Add(fill);
                track.Child = fillGrid;
                _filFillCols[s] = cFill;
                _filRestCols[s] = cRest;

                var lblRow = new DockPanel { LastChildFill = true };
                var tag = new TextBlock {
                    Text = "",
                    FontFamily = FontMono,
                    FontSize = 9.5,
                    Foreground = FreezeBrush(ColPlat3),
                    VerticalAlignment = VerticalAlignment.Center
                };
                DockPanel.SetDock(tag, Dock.Right);
                lblRow.Children.Add(tag);
                var name = new TextBlock {
                    Text = GetFilamentShortName(s),
                    FontSize = 10,
                    Foreground = FreezeBrush(ColPlat3),
                    TextTrimming = TextTrimming.CharacterEllipsis
                };
                lblRow.Children.Add(name);
                _filTags[s] = tag;
                _filNames[s] = name;

                cell.Children.Add(track);
                cell.Children.Add(lblRow);
                Grid.SetColumn(cell, s - 1);
                filGrid.Children.Add(cell);
            }
            filDock.Children.Add(filGrid);
            dockStack.Children.Add(filDock);

            // Bottom sub-row: Utility pills left, meta fills middle, Forged CTA pair right
            var actDock = new DockPanel { LastChildFill = true };

            var rightActs = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnConvert = CreatePrimaryCtaButton(LauncherStrings.T("home.btn.convert"), true);
            _btnConvert.Margin = new Thickness(0, 0, 9, 0);
            _btnConvert.Click += OnConvertClicked;

            _btnPlay = CreateSecondaryCtaButton(LauncherStrings.T("home.btn.play"));
            _btnPlay.IsEnabled = false;
            _btnPlay.Click += OnPlayClicked;

            rightActs.Children.Add(_btnConvert);
            rightActs.Children.Add(_btnPlay);
            DockPanel.SetDock(rightActs, Dock.Right);
            actDock.Children.Add(rightActs);

            var leftBtns = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnHomeSaves = CreateGhostPillButton(LauncherStrings.T("home.btn.saves"), 32, 11.5);
            _btnHomeSaves.BorderBrush = FreezeBrush(Color.FromArgb(145, 245, 196, 81));
            _btnHomeSaves.Foreground = FreezeBrush(ColGoldPale);
            _btnHomeSaves.Margin = new Thickness(0, 0, 6, 0);
            _btnHomeSaves.ToolTip = LauncherStrings.T("home.btn.saves_tip");
            _btnHomeSaves.Click += OnOpenRestoreModalClicked;

            _btnHomeShrink = CreateGhostPillButton(LauncherStrings.T("home.btn.shrink"), 32, 11.5);
            _btnHomeShrink.BorderBrush = FreezeBrush(Color.FromArgb(132, 52, 211, 153));
            _btnHomeShrink.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
            _btnHomeShrink.Margin = new Thickness(0, 0, 6, 0);
            _btnHomeShrink.ToolTip = LauncherStrings.T("home.btn.shrink_tip");
            _btnHomeShrink.Visibility = Visibility.Collapsed;
            _btnHomeShrink.Click += OnOpenShrinkModalClicked;

            _btnExportLogs = CreateGhostPillButton(LauncherStrings.T("home.btn.export_logs"), 32, 11.5);
            _btnExportLogs.Margin = new Thickness(0, 0, 6, 0);
            _btnExportLogs.ToolTip = LauncherStrings.T("home.btn.export_logs_tip");
            _btnExportLogs.Click += OnExportLogsClicked;

            _btnExportRepro = CreateGhostPillButton(LauncherStrings.T("home.btn.export_repro"), 32, 11.5);
            _btnExportRepro.Margin = new Thickness(0, 0, 6, 0);
            _btnExportRepro.ToolTip = LauncherStrings.T("home.btn.export_repro_tip");
            _btnExportRepro.Click += OnExportF9ReproClicked;

            _btnToggleLog = CreateGhostPillButton(LauncherStrings.T("home.btn.expand_log"), 32, 11.5);
            _btnToggleLog.Margin = new Thickness(0, 0, 10, 0);
            _btnToggleLog.Click += OnToggleLogClicked;

            leftBtns.Children.Add(_btnHomeSaves);
            leftBtns.Children.Add(_btnHomeShrink);
            leftBtns.Children.Add(_btnExportLogs);
            leftBtns.Children.Add(_btnExportRepro);
            leftBtns.Children.Add(_btnToggleLog);
            DockPanel.SetDock(leftBtns, Dock.Left);
            actDock.Children.Add(leftBtns);

            _lblDockMeta = new TextBlock {
                Text = LauncherStrings.T("home.dock.meta.default"),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 12, 0)
            };
            actDock.Children.Add(_lblDockMeta);

            dockStack.Children.Add(actDock);
            SetGlassCardContent(dock, dockStack);

            Grid.SetRow(dock, 2);
            root.Children.Add(dock);
            return root;
        }

        private Button BuildSnapCenterButton() {
            var ringBrush = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(1, 1) };
            ringBrush.GradientStops.Add(new GradientStop(Color.FromRgb(255, 236, 178), 0.0));
            ringBrush.GradientStops.Add(new GradientStop(ColGoldBright, 0.42));
            ringBrush.GradientStops.Add(new GradientStop(ColVioletBright, 0.82));
            ringBrush.GradientStops.Add(new GradientStop(ColGoldMid, 1.0));
            ringBrush.Freeze();

            var discBg = new RadialGradientBrush {
                GradientOrigin = new Point(0.36, 0.28),
                Center = new Point(0.5, 0.5),
                RadiusX = 0.62,
                RadiusY = 0.62
            };
            discBg.GradientStops.Add(new GradientStop(Color.FromRgb(42, 39, 48), 0.0));
            discBg.GradientStops.Add(new GradientStop(Color.FromRgb(22, 21, 28), 0.54));
            discBg.GradientStops.Add(new GradientStop(Color.FromRgb(11, 11, 16), 0.86));
            discBg.GradientStops.Add(new GradientStop(Color.FromRgb(7, 7, 11), 1.0));
            discBg.Freeze();

            var innerContent = new StackPanel {
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center
            };

            if (_snapHandBmp != null) {
                var handHost = new Grid {
                    Width = 104,
                    Height = 98,
                    HorizontalAlignment = HorizontalAlignment.Center,
                    Margin = new Thickness(0, -4, 0, -2)
                };

                // Living breathing golden star-flare aura behind the snapping gauntlet fingertips
                var flareGrad = new RadialGradientBrush {
                    GradientOrigin = new Point(0.5, 0.5),
                    Center = new Point(0.5, 0.5),
                    RadiusX = 0.5,
                    RadiusY = 0.5
                };
                flareGrad.GradientStops.Add(new GradientStop(Color.FromArgb(220, 255, 248, 212), 0.0));
                flareGrad.GradientStops.Add(new GradientStop(Color.FromArgb(145, 245, 196, 81), 0.36));
                flareGrad.GradientStops.Add(new GradientStop(Color.FromArgb(56, 168, 85, 247), 0.68));
                flareGrad.GradientStops.Add(new GradientStop(Color.FromArgb(0, 10, 10, 16), 1.0));
                flareGrad.Freeze();

                _snapHandFlareScale = new ScaleTransform(1.0, 1.0);
                _snapHandFlareGlow = new Ellipse {
                    Width = 54,
                    Height = 54,
                    Fill = flareGrad,
                    Opacity = 0.55,
                    HorizontalAlignment = HorizontalAlignment.Right,
                    VerticalAlignment = VerticalAlignment.Top,
                    Margin = new Thickness(0, 2, 10, 0),
                    IsHitTestVisible = false,
                    RenderTransformOrigin = new Point(0.5, 0.5),
                    RenderTransform = _snapHandFlareScale
                };
                handHost.Children.Add(_snapHandFlareGlow);

                var handImg = new Image {
                    Source = _snapHandBmp,
                    Width = 98,
                    Height = 98,
                    HorizontalAlignment = HorizontalAlignment.Center,
                    VerticalAlignment = VerticalAlignment.Center,
                    Effect = new DropShadowEffect {
                        Color = ColGoldBright,
                        BlurRadius = 18,
                        ShadowDepth = 0,
                        Opacity = 0.52
                    }
                };
                RenderOptions.SetBitmapScalingMode(handImg, BitmapScalingMode.HighQuality);
                handHost.Children.Add(handImg);
                innerContent.Children.Add(handHost);
            }

            var titleGrad = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(0, 1) };
            titleGrad.GradientStops.Add(new GradientStop(Color.FromRgb(255, 248, 224), 0.0));
            titleGrad.GradientStops.Add(new GradientStop(ColGoldBright, 0.58));
            titleGrad.GradientStops.Add(new GradientStop(ColGoldMid, 1.0));
            titleGrad.Freeze();

            _lblSnapCenterTitle = new TextBlock {
                Text = "S N A P",
                FontFamily = FontDisp,
                FontSize = 18.5,
                FontWeight = FontWeights.Bold,
                Foreground = titleGrad,
                HorizontalAlignment = HorizontalAlignment.Center,
                Margin = new Thickness(0, 1, 0, 2)
            };
            innerContent.Children.Add(_lblSnapCenterTitle);

            _lblSnapCenterSub = new TextBlock {
                Text = LauncherStrings.T("home.snap.sub.convert"),
                FontSize = 11.5,
                FontWeight = FontWeights.Normal,
                Foreground = FreezeBrush(Color.FromArgb(232, 252, 231, 174)),
                HorizontalAlignment = HorizontalAlignment.Center,
                Margin = new Thickness(0, 1, 0, 0)
            };
            innerContent.Children.Add(_lblSnapCenterSub);

            var innerBevel = new Border {
                CornerRadius = new CornerRadius(SnapButtonRadius - 2),
                Background = discBg,
                BorderBrush = FreezeBrush(Color.FromArgb(52, 255, 240, 198)),
                BorderThickness = new Thickness(1),
                Margin = new Thickness(2),
                Child = innerContent
            };

            _snapCenterOuterRing = new Border {
                Width = SnapButtonDiameter,
                Height = SnapButtonDiameter,
                CornerRadius = new CornerRadius(SnapButtonRadius),
                Background = FreezeBrush(Color.FromRgb(9, 9, 14)),
                BorderBrush = ringBrush,
                BorderThickness = new Thickness(2.2),
                Child = innerBevel,
                Effect = new DropShadowEffect {
                    Color = ColGoldBright,
                    BlurRadius = 26,
                    ShadowDepth = 0,
                    Opacity = 0.42
                }
            };

            // Minimal transparent Button wrapping our custom circular medallion
            var tmpl = new ControlTemplate(typeof(Button));
            var cp = new FrameworkElementFactory(typeof(ContentPresenter));
            cp.SetValue(ContentPresenter.HorizontalAlignmentProperty, HorizontalAlignment.Center);
            cp.SetValue(ContentPresenter.VerticalAlignmentProperty, VerticalAlignment.Center);
            tmpl.VisualTree = cp;

            _snapCenterScale = new ScaleTransform(1.0, 1.0);
            var btn = new Button {
                Width = SnapButtonDiameter,
                Height = SnapButtonDiameter,
                Content = _snapCenterOuterRing,
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                Cursor = Cursors.Hand,
                Template = tmpl,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _snapCenterScale,
                ToolTip = LauncherStrings.T("home.snap.tooltip")
            };

            btn.MouseEnter += delegate {
                if (!_uiAnimationsAllowed || _isConvertingVisualMode) return;
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.045, 200));
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.045, 200));
                if (_snapCenterOuterRing != null) {
                    _snapCenterOuterRing.Effect = new DropShadowEffect {
                        Color = ColGoldBright,
                        BlurRadius = 34,
                        ShadowDepth = 0,
                        Opacity = 0.68
                    };
                }
            };
            btn.MouseLeave += delegate {
                if (!_uiAnimationsAllowed) return;
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.0, 240));
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.0, 240));
                if (_snapCenterOuterRing != null) {
                    _snapCenterOuterRing.Effect = new DropShadowEffect {
                        Color = ColGoldBright,
                        BlurRadius = 26,
                        ShadowDepth = 0,
                        Opacity = 0.42
                    };
                }
            };
            btn.PreviewMouseLeftButtonDown += delegate {
                if (!_uiAnimationsAllowed || _isConvertingVisualMode) return;
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(0.96, 90));
                _snapCenterScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(0.96, 90));
            };
            btn.Click += OnSnapCenterClicked;
            return btn;
        }

        private void OnSnapCenterClicked(object sender, RoutedEventArgs e) {
            if (_demoFxInteractiveMode) {
                if (_demoFxTimer != null && _demoFxTimer.IsEnabled) return;
                StartInteractiveSnapFxDemo();
                return;
            }
            if (_busy) return;
            if (_btnConvert != null && _btnConvert.IsEnabled) {
                OnConvertClicked(sender, EventArgs.Empty);
                return;
            }
            if (_btnPlay != null && _btnPlay.IsEnabled) {
                OnPlayClicked(sender, EventArgs.Empty);
                return;
            }
            SwitchTab(LauncherTab.Config, true);
        }

        internal void EnableInteractiveSnapFxDemoMode() {
            _demoFxInteractiveMode = true;
            InjectDemoUiStateForVerification("ready");
            if (_btnConvert != null) {
                _btnConvert.Click -= OnConvertClicked;
                _btnConvert.Click += delegate {
                    if (_demoFxTimer != null && _demoFxTimer.IsEnabled) return;
                    StartInteractiveSnapFxDemo();
                };
            }
            if (_btnPlay != null) {
                _btnPlay.Click -= OnPlayClicked;
                _btnPlay.Click += delegate {
                    if (_demoFxTimer != null && _demoFxTimer.IsEnabled) return;
                    StartInteractiveSnapFxDemo();
                };
            }
        }

        private void StartInteractiveSnapFxDemo() {
            if (_demoFxTimer != null) {
                _demoFxTimer.Stop();
            }
            SwitchTab(LauncherTab.Home, false);
            InjectDemoUiStateForVerification("ready");
            TriggerSnapDisintegration();
            _busy = true;
            SetConvertingVisualMode(true);
            _lblHomeEyebrow.Text = "SNAP DISINTEGRATION · DAG PARALLEL PIPELINE DEMO";
            _lblStepStatus.Text = LauncherStrings.T("demo.conv.status");
            _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.resumable");
            _btnConvert.IsEnabled = false;
            _btnPlay.IsEnabled = false;
            StylePrimaryActionButtons(false, false, false, true);
            _recentLogs.Clear();
            _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log1"));
            _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log2"));
            _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log3"));
            RefreshInlineLogPreview();

            _demoFxStartTick = Stopwatch.GetTimestamp();
            _demoFxTimer = new System.Windows.Threading.DispatcherTimer();
            _demoFxTimer.Interval = TimeSpan.FromMilliseconds(24);
            _demoFxTimer.Tick += delegate {
                if (_isClosingOrClosed) {
                    _demoFxTimer.Stop();
                    return;
                }
                double elapsed = (double)(Stopwatch.GetTimestamp() - _demoFxStartTick) / (double)Stopwatch.Frequency;
                const double totalSec = 3.8;
                double frac = Math.Max(0.0, Math.Min(1.0, elapsed / totalSec));
                double eased = 1.0 - Math.Pow(1.0 - frac, 1.45);
                double pct = eased * 100.0;
                _currentProgressPermille = eased * 1000.0;
                if (_lblConvertingPct != null) _lblConvertingPct.Text = string.Format(CultureInfo.InvariantCulture, "{0:F1}%", pct);
                if (_btnConvert != null) _btnConvert.Content = LauncherStrings.F("home.btn.converting_pct", string.Format(CultureInfo.InvariantCulture, "{0:F1}%", pct));
                UpdateEclipseProgressArc(_currentProgressPermille, true);

                double[] st = new double[TotalSteps + 1];
                string[] act = new string[TotalSteps + 1];
                double scaled = eased * TotalSteps;
                for (int s = 1; s <= TotalSteps; s++) {
                    double local = Math.Max(0.0, Math.Min(1.0, scaled - (s - 1)));
                    st[s] = local;
                    if (local > 0.0 && local < 1.0) act[s] = "RUN";
                }
                UpdateStepFilamentsUi(st, act);
                if (_lblTiming != null) {
                    int remSec = Math.Max(0, (int)Math.Ceiling((1.0 - frac) * totalSec));
                    _lblTiming.Text = string.Format(CultureInfo.InvariantCulture, "DEMO {0:F1}s · ETA 00:0{1}", elapsed, remSec);
                }

                if (frac >= 1.0) {
                    _demoFxTimer.Stop();
                    _busy = false;
                    InjectDemoUiStateForVerification("complete");
                }
            };
            _demoFxTimer.Start();
        }

        internal void TriggerSnapDisintegration() {
            if (_snapFxHost == null) return;
            double cx = EclipseCenterX;
            double cy = EclipseCenterY;
            try {
                if (_btnSnapCenter != null && _btnSnapCenter.IsVisible && _btnSnapCenter.ActualWidth > 10.0) {
                    Point pt = _btnSnapCenter.TranslatePoint(new Point(_btnSnapCenter.ActualWidth * 0.5, _btnSnapCenter.ActualHeight * 0.5), _rootGrid);
                    if (pt.X > 40.0 && pt.X < WindowLogicalWidth - 40.0 && pt.Y > 40.0 && pt.Y < WindowLogicalHeight - 40.0) {
                        cx = pt.X;
                        cy = pt.Y;
                    }
                }
            } catch { }
            _snapFxHost.Play(cx, cy, SnapButtonRadius);
        }

        private void UpdateSnapCenterButtonVisual(bool convertEnabled, bool playReady, bool allDone, bool busy) {
            if (_btnSnapCenter == null || _lblSnapCenterSub == null || _lblSnapCenterTitle == null) return;
            if (busy) {
                _lblSnapCenterTitle.Text = "S N A P";
                _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.busy");
                return;
            }
            if (playReady) {
                _lblSnapCenterTitle.Text = "S N A P";
                _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.play");
                _lblSnapCenterSub.Foreground = FreezeBrush(Colors.White);
                return;
            }
            _lblSnapCenterTitle.Text = "S N A P";
            if (convertEnabled) {
                string cText = _btnConvert != null ? (Convert.ToString(_btnConvert.Content) ?? "") : "";
                if (string.Equals(cText, LauncherStrings.T("home.btn.resume"), StringComparison.Ordinal)) {
                    _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.resume");
                } else if (string.Equals(cText, LauncherStrings.T("home.btn.update_pso"), StringComparison.Ordinal)) {
                    _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.pso");
                } else {
                    _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.convert");
                }
                _lblSnapCenterSub.Foreground = FreezeBrush(ColGoldPale);
            } else {
                _lblSnapCenterSub.Text = LauncherStrings.T("home.snap.sub.setup");
                _lblSnapCenterSub.Foreground = FreezeBrush(ColPlat2);
            }
        }

        // =========================================================================
        // Layer 2B: Configuration & Hardware Single-Sheet Obsidian Glass Cabin
        // =========================================================================
        private Grid BuildConfigView() {
            var wrap = new Grid { Margin = new Thickness(24, 6, 24, 18) };
            var sheet = CreateObsidianGlassCard(22, new Thickness(0));

            var cols = new Grid();
            cols.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.16, GridUnitType.Star) });
            cols.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(0.84, GridUnitType.Star) });

            // LEFT COLUMN: Paths + Display & Native KBM + Auto-Update
            var leftDock = new DockPanel { Margin = new Thickness(24, 14, 22, 12), LastChildFill = false };

            // 01 // Paths
            var secPaths = new StackPanel();
            _lblKickerPaths = CreateKickerText(LauncherStrings.T("cfg.kicker.paths"));
            secPaths.Children.Add(_lblKickerPaths);

            // Source row
            var srcHdr = new DockPanel { LastChildFill = true, Margin = new Thickness(0, 0, 0, 5) };
            _lblSourceTitle = new TextBlock { Text = LauncherStrings.T("cfg.source.title"), FontSize = 12, FontWeight = FontWeights.SemiBold, Foreground = FreezeBrush(ColPlat1) };
            DockPanel.SetDock(_lblSourceTitle, Dock.Left);
            srcHdr.Children.Add(_lblSourceTitle);
            _lblSourceStatus = new TextBlock {
                Text = LauncherStrings.T("cfg.source.prompt"),
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                TextAlignment = TextAlignment.Right,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(10, 0, 0, 0)
            };
            srcHdr.Children.Add(_lblSourceStatus);
            secPaths.Children.Add(srcHdr);

            var srcRow = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            _btnBrowse = CreateObsidianRectButton(LauncherStrings.T("cfg.browse"), 33, 14);
            _btnBrowse.Margin = new Thickness(8, 0, 0, 0);
            _btnBrowse.Click += OnBrowseClicked;
            DockPanel.SetDock(_btnBrowse, Dock.Right);
            srcRow.Children.Add(_btnBrowse);
            var srcInputWrap = CreateObsidianInputContainer(LauncherStrings.T("cfg.source.tag"), out _txtSource, out _lblSourceTag);
            _txtSource.TextChanged += delegate { OnSourcePathChanged(); };
            srcRow.Children.Add(srcInputWrap);
            secPaths.Children.Add(srcRow);

            // Output row
            var outHdr = new DockPanel { LastChildFill = true, Margin = new Thickness(0, 0, 0, 5) };
            _lblOutputTitle = new TextBlock { Text = LauncherStrings.T("cfg.output.title"), FontSize = 12, FontWeight = FontWeights.SemiBold, Foreground = FreezeBrush(ColPlat1) };
            DockPanel.SetDock(_lblOutputTitle, Dock.Left);
            outHdr.Children.Add(_lblOutputTitle);
            _lblOutputStatus = new TextBlock {
                Text = LauncherStrings.T("cfg.output.prompt"),
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                TextAlignment = TextAlignment.Right,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(10, 0, 0, 0)
            };
            outHdr.Children.Add(_lblOutputStatus);
            secPaths.Children.Add(outHdr);

            var outRow = new DockPanel { Margin = new Thickness(0, 0, 0, 4) };
            _btnBrowseOutput = CreateObsidianRectButton(LauncherStrings.T("cfg.browse"), 33, 14);
            _btnBrowseOutput.Margin = new Thickness(8, 0, 0, 0);
            _btnBrowseOutput.Click += OnBrowseOutputClicked;
            DockPanel.SetDock(_btnBrowseOutput, Dock.Right);
            outRow.Children.Add(_btnBrowseOutput);
            var outInputWrap = CreateObsidianInputContainer(LauncherStrings.T("cfg.output.tag"), out _txtOutput, out _lblOutputDriveBadge);
            _txtOutput.TextChanged += delegate { OnOutputPathChanged(); };
            outRow.Children.Add(outInputWrap);
            secPaths.Children.Add(outRow);

            _lblOutputFootHint = new TextBlock {
                Text = LauncherStrings.T("cfg.output.foot_hint"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 0, 0, 7)
            };
            secPaths.Children.Add(_lblOutputFootHint);

            DockPanel.SetDock(secPaths, Dock.Top);
            leftDock.Children.Add(secPaths);

            // Hairline divider
            var hr1 = new Border { Height = 1, Background = CreateFadeHairline(), Margin = new Thickness(0, 0, 0, 8) };
            DockPanel.SetDock(hr1, Dock.Top);
            leftDock.Children.Add(hr1);

            // 02 // Display Resolution + Native KBM + Language
            var secCtrl = new StackPanel();
            _lblKickerCtrl = CreateKickerText(LauncherStrings.T("cfg.kicker.ctrl"));
            secCtrl.Children.Add(_lblKickerCtrl);

            var ctrlGrid = new Grid();
            ctrlGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.06, GridUnitType.Star) });
            ctrlGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(0.94, GridUnitType.Star) });

            // Left sub-col: Display resolution (wrapped in glowing amber-gold frame when native 4K+ is active)
            var dispCol = new StackPanel { Margin = new Thickness(0, 0, 12, 0) };
            _pnlConfigResHighlight = new Border {
                CornerRadius = new CornerRadius(10),
                Padding = new Thickness(8, 6, 8, 7),
                Margin = new Thickness(-8, -4, -4, 0),
                Background = FreezeBrush(Color.FromArgb(156, 66, 22, 8)),
                BorderBrush = FreezeBrush(Color.FromArgb(228, 255, 190, 48)),
                BorderThickness = new Thickness(1.4)
            };
            var dispHighlightStack = new StackPanel();
            var dispHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 5) };
            _lblDisplayModeBadge = new TextBlock { Text = LauncherStrings.T("cfg.disp.badge.borderless"), FontSize = 10.5, Foreground = FreezeBrush(ColEmeraldBright), VerticalAlignment = VerticalAlignment.Center };
            DockPanel.SetDock(_lblDisplayModeBadge, Dock.Right);
            dispHdr.Children.Add(_lblDisplayModeBadge);

            _lblDisplayTitle = new TextBlock { Text = LauncherStrings.T("cfg.disp.title"), FontSize = 12, FontWeight = FontWeights.SemiBold, Foreground = FreezeBrush(ColPlat1), VerticalAlignment = VerticalAlignment.Center };
            dispHdr.Children.Add(_lblDisplayTitle);
            dispHighlightStack.Children.Add(dispHdr);

            _pnlConfigRes4kPill = new Border {
                CornerRadius = new CornerRadius(6),
                Padding = new Thickness(8, 2.5, 8, 2.5),
                Margin = new Thickness(0, 0, 0, 5),
                HorizontalAlignment = HorizontalAlignment.Stretch,
                Background = CreateLinearBrush(Color.FromRgb(255, 198, 56), Color.FromRgb(224, 134, 18), 0),
                BorderBrush = FreezeBrush(Color.FromRgb(255, 244, 192)),
                BorderThickness = new Thickness(1)
            };
            _lblConfigRes4kPill = new TextBlock {
                Text = LauncherStrings.T("cfg.disp.res4k_pill"),
                FontSize = 10.0,
                FontWeight = FontWeights.Bold,
                HorizontalAlignment = HorizontalAlignment.Center,
                Foreground = FreezeBrush(Color.FromRgb(24, 12, 2))
            };
            _pnlConfigRes4kPill.Child = _lblConfigRes4kPill;
            dispHighlightStack.Children.Add(_pnlConfigRes4kPill);

            _cmbDisplayMode = CreateObsidianComboBox();
            _cmbDisplayMode.Items.Add("1280×720 (720p)");
            _cmbDisplayMode.Items.Add("1600×900 (900p)");
            _cmbDisplayMode.Items.Add("1920×1080 (1080p)");
            _cmbDisplayMode.Items.Add("2560×1440 (1440p)");
            _cmbDisplayMode.Items.Add("3840×2160 (4K)");
            _cmbDisplayMode.Items.Add(LauncherStrings.T("cfg.disp.item.custom"));
            _cmbDisplayMode.SelectedIndex = 4;
            _cmbDisplayMode.SelectionChanged += OnDisplayModeComboChanged;
            dispHighlightStack.Children.Add(_cmbDisplayMode);

            // Custom resolution inline input + apply button (shown when "Custom..." active)
            var customRow = new DockPanel { Margin = new Thickness(0, 6, 0, 0) };
            _btnApplyCustomRes = CreateObsidianRectButton(LauncherStrings.T("cfg.disp.apply"), 28, 12);
            _btnApplyCustomRes.Background = CreateLinearBrush(ColGoldMid, ColGoldDeep, 90);
            _btnApplyCustomRes.BorderBrush = FreezeBrush(Color.FromArgb(145, 252, 231, 174));
            _btnApplyCustomRes.Margin = new Thickness(6, 0, 0, 0);
            _btnApplyCustomRes.Visibility = Visibility.Collapsed;
            _btnApplyCustomRes.Click += OnApplyCustomResClicked;
            DockPanel.SetDock(_btnApplyCustomRes, Dock.Right);
            customRow.Children.Add(_btnApplyCustomRes);

            var customResWrap = new Border {
                Height = 28,
                CornerRadius = new CornerRadius(8),
                Background = FreezeBrush(Color.FromArgb(164, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(115, 245, 196, 81)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(8, 0, 8, 0),
                Visibility = Visibility.Collapsed
            };
            _txtCustomRes = new TextBox {
                FontFamily = FontMono,
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat1),
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                CaretBrush = FreezeBrush(ColGoldBright),
                SelectionBrush = FreezeBrush(Color.FromArgb(120, 201, 150, 58)),
                VerticalContentAlignment = VerticalAlignment.Center,
                Text = DefaultDisplayMode
            };
            _txtCustomRes.IsVisibleChanged += delegate {
                // Keep wrapper synced if _txtCustomRes visibility is toggled directly
            };
            _txtCustomRes.KeyDown += delegate(object s, KeyEventArgs ke) {
                if (ke.Key == Key.Enter) {
                    ke.Handled = true;
                    OnApplyCustomResClicked(s, EventArgs.Empty);
                }
            };
            customResWrap.Child = _txtCustomRes;
            _pnlCustomResWrap = customResWrap;
            customRow.Children.Add(customResWrap);
            dispHighlightStack.Children.Add(customRow);

            _lblDisplayHint = new TextBlock {
                Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight),
                FontSize = 10.5,
                Foreground = FreezeBrush(Color.FromRgb(255, 222, 130)),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 6, 0, 0)
            };
            dispHighlightStack.Children.Add(_lblDisplayHint);
            _pnlConfigResHighlight.Child = dispHighlightStack;
            dispCol.Children.Add(_pnlConfigResHighlight);

            // Opt-in Low-Peak / CoW Space-Saving Install toggle (default OFF; never auto-migrates existing installs)
            var spaceSaveRow = new DockPanel { Margin = new Thickness(0, 5, 0, 0) };
            _chkSpaceSaving = CreateIosToggleSwitch(false);
            _chkSpaceSaving.Checked += OnSpaceSavingUiChanged;
            _chkSpaceSaving.Unchecked += OnSpaceSavingUiChanged;
            _chkSpaceSaving.ToolTip = LauncherStrings.T("cfg.disk.space_saving_tip");
            DockPanel.SetDock(_chkSpaceSaving, Dock.Right);
            spaceSaveRow.Children.Add(_chkSpaceSaving);
            _lblSpaceSavingTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.disk.space_saving"),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                ToolTip = LauncherStrings.T("cfg.disk.space_saving_tip")
            };
            spaceSaveRow.Children.Add(_lblSpaceSavingTitle);
            dispCol.Children.Add(spaceSaveRow);

            // Opt-in NTFS Read-Only Reuse toggle (default OFF; fresh installs only; permanent read-only source)
            var roReuseRow = new DockPanel { Margin = new Thickness(0, 4, 0, 0) };
            _chkRoReuse = CreateIosToggleSwitch(false);
            _chkRoReuse.Checked += OnRoReuseUiChanged;
            _chkRoReuse.Unchecked += OnRoReuseUiChanged;
            _chkRoReuse.ToolTip = LauncherStrings.T("cfg.disk.ro_reuse_tip");
            DockPanel.SetDock(_chkRoReuse, Dock.Right);
            roReuseRow.Children.Add(_chkRoReuse);
            _lblRoReuseTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.disk.ro_reuse"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                ToolTip = LauncherStrings.T("cfg.disk.ro_reuse_tip")
            };
            roReuseRow.Children.Add(_lblRoReuseTitle);
            dispCol.Children.Add(roReuseRow);

            var diskBtnsRow = new StackPanel { Orientation = Orientation.Horizontal, Margin = new Thickness(0, 5, 0, 0) };
            _btnShrinkDisk = CreateGhostPillButton(LauncherStrings.T("cfg.disk.shrink_btn"), 22, 10.0);
            _btnShrinkDisk.BorderBrush = FreezeBrush(Color.FromArgb(132, 52, 211, 153));
            _btnShrinkDisk.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
            _btnShrinkDisk.Margin = new Thickness(0, 0, 6, 0);
            _btnShrinkDisk.ToolTip = LauncherStrings.T("cfg.disk.shrink_tip");
            _btnShrinkDisk.Visibility = Visibility.Collapsed;
            _btnShrinkDisk.Click += OnOpenShrinkModalClicked;

            _btnRoRevert = CreateGhostPillButton(LauncherStrings.T("cfg.disk.ro_revert_btn"), 22, 10.0);
            _btnRoRevert.HorizontalAlignment = HorizontalAlignment.Left;
            _btnRoRevert.ToolTip = LauncherStrings.T("cfg.disk.ro_revert_tip");
            _btnRoRevert.Visibility = Visibility.Collapsed;
            _btnRoRevert.Click += OnRoRevertClicked;

            diskBtnsRow.Children.Add(_btnShrinkDisk);
            diskBtnsRow.Children.Add(_btnRoRevert);
            dispCol.Children.Add(diskBtnsRow);

            Grid.SetColumn(dispCol, 0);
            ctrlGrid.Children.Add(dispCol);

            // Right sub-col: Native KBM
            var kbmWrap = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 245, 212, 148)),
                BorderThickness = new Thickness(1, 0, 0, 0),
                Padding = new Thickness(14, 0, 0, 0)
            };
            var kbmCol = new StackPanel();
            var kbmHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            _lblKbmCoexist = new TextBlock { Text = LauncherStrings.T("cfg.kbm.coexist"), FontSize = 10, Foreground = FreezeBrush(ColPlat3), VerticalAlignment = VerticalAlignment.Center };
            DockPanel.SetDock(_lblKbmCoexist, Dock.Right);
            kbmHdr.Children.Add(_lblKbmCoexist);
            _lblKbmTitle = new TextBlock { Text = LauncherStrings.T("cfg.kbm.title"), FontSize = 12, FontWeight = FontWeights.SemiBold, Foreground = FreezeBrush(ColPlat1) };
            kbmHdr.Children.Add(_lblKbmTitle);
            kbmCol.Children.Add(kbmHdr);

            // Mouse sensitivity numeric + slider
            var sensTop = new DockPanel { Margin = new Thickness(0, 0, 0, 5) };
            var sensValWrap = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            var sensBoxWrap = new Border {
                Width = 52,
                Height = 24,
                CornerRadius = new CornerRadius(7),
                Background = FreezeBrush(Color.FromArgb(164, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(52, 245, 212, 148)),
                BorderThickness = new Thickness(1)
            };
            _txtMouseSens = new TextBox {
                FontFamily = FontMono,
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat1),
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                CaretBrush = FreezeBrush(ColGoldBright),
                SelectionBrush = FreezeBrush(Color.FromArgb(120, 201, 150, 58)),
                TextAlignment = TextAlignment.Center,
                VerticalContentAlignment = VerticalAlignment.Center,
                Text = "0.07"
            };
            _txtMouseSens.LostFocus += OnMouseSensTextCommitted;
            _txtMouseSens.KeyDown += delegate(object s, KeyEventArgs ke) {
                if (ke.Key == Key.Enter) {
                    OnMouseSensTextCommitted(s, EventArgs.Empty);
                    ke.Handled = true;
                }
            };
            sensBoxWrap.Child = _txtMouseSens;
            sensValWrap.Children.Add(sensBoxWrap);
            _lblMouseSensUnit = new TextBlock {
                Text = LauncherStrings.T("cfg.kbm.unit"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                VerticalAlignment = VerticalAlignment.Center
            };
            sensValWrap.Children.Add(_lblMouseSensUnit);
            DockPanel.SetDock(sensValWrap, Dock.Right);
            sensTop.Children.Add(sensValWrap);
            _lblMouseSensTitle = new TextBlock { Text = LauncherStrings.T("cfg.kbm.sens"), FontSize = 11.5, Foreground = FreezeBrush(ColPlat2), VerticalAlignment = VerticalAlignment.Center };
            sensTop.Children.Add(_lblMouseSensTitle);
            kbmCol.Children.Add(sensTop);

            _sldMouseSens = CreateEmeraldSlider(0.01, 1.00, 0.07);
            _sldMouseSens.Margin = new Thickness(0, 0, 0, 9);
            _sldMouseSens.ValueChanged += OnMouseSensSliderChanged;
            kbmCol.Children.Add(_sldMouseSens);

            // Invert Y iOS toggle
            var invRow = new DockPanel { Margin = new Thickness(0, 0, 0, 10) };
            _chkInvertY = CreateIosToggleSwitch(false);
            _chkInvertY.Checked += OnKbmPrefsUiChanged;
            _chkInvertY.Unchecked += OnKbmPrefsUiChanged;
            DockPanel.SetDock(_chkInvertY, Dock.Right);
            invRow.Children.Add(_chkInvertY);
            _lblInvertYTitle = new TextBlock { Text = LauncherStrings.T("cfg.kbm.inverty"), FontSize = 11.5, Foreground = FreezeBrush(ColPlat2), VerticalAlignment = VerticalAlignment.Center };
            invRow.Children.Add(_lblInvertYTitle);
            kbmCol.Children.Add(invRow);

            // UI Language selector (System Auto / Chinese / English — instant switch, persisted)
            var langRow = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            _cmbLanguage = CreateObsidianComboBox();
            _cmbLanguage.Height = 26;
            _cmbLanguage.Width = 118;
            _cmbLanguage.FontSize = 11;
            _cmbLanguage.Items.Add(LauncherStrings.T("cfg.lang.auto"));
            _cmbLanguage.Items.Add(LauncherStrings.T("cfg.lang.zh"));
            _cmbLanguage.Items.Add(LauncherStrings.T("cfg.lang.en"));
            _cmbLanguage.SelectedIndex = (int)_languagePref;
            _cmbLanguage.SelectionChanged += OnLanguageComboChanged;
            DockPanel.SetDock(_cmbLanguage, Dock.Right);
            langRow.Children.Add(_cmbLanguage);
            _lblLangTitle = new TextBlock { Text = LauncherStrings.T("cfg.lang.title"), FontSize = 11.5, Foreground = FreezeBrush(ColPlat2), VerticalAlignment = VerticalAlignment.Center };
            langRow.Children.Add(_lblLangTitle);
            kbmCol.Children.Add(langRow);

            // Opt-in GPU Crash Diagnostic Mode toggle (default OFF; gameplay only, never affects Step 8 prewarm)
            var crashDiagRow = new DockPanel();
            _chkCrashDiagMode = CreateIosToggleSwitch(false);
            _chkCrashDiagMode.Checked += OnCrashDiagModeUiChanged;
            _chkCrashDiagMode.Unchecked += OnCrashDiagModeUiChanged;
            _chkCrashDiagMode.ToolTip = LauncherStrings.T("cfg.diag.crash_mode_tip");
            DockPanel.SetDock(_chkCrashDiagMode, Dock.Right);
            crashDiagRow.Children.Add(_chkCrashDiagMode);
            _lblCrashDiagTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.diag.crash_mode"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 6, 0),
                ToolTip = LauncherStrings.T("cfg.diag.crash_mode_tip")
            };
            crashDiagRow.Children.Add(_lblCrashDiagTitle);
            kbmCol.Children.Add(crashDiagRow);

            // F9 Repro Input Trace toggle (default ON; focus-gated gameplay actions only, local-only)
            var f9ReproRow = new DockPanel { Margin = new Thickness(0, 6, 0, 0) };
            _chkF9Repro = CreateIosToggleSwitch(true);
            _chkF9Repro.Checked += OnF9ReproUiChanged;
            _chkF9Repro.Unchecked += OnF9ReproUiChanged;
            _chkF9Repro.ToolTip = LauncherStrings.T("cfg.f9.repro_tip");
            DockPanel.SetDock(_chkF9Repro, Dock.Right);
            f9ReproRow.Children.Add(_chkF9Repro);
            _lblF9ReproTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.f9.repro"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 6, 0),
                ToolTip = LauncherStrings.T("cfg.f9.repro_tip")
            };
            f9ReproRow.Children.Add(_lblF9ReproTitle);
            kbmCol.Children.Add(f9ReproRow);

            // Secondary F9 Save Snapshot toggle (default ON; disabled unless F9 Repro is ON)
            var f9SaveRow = new DockPanel { Margin = new Thickness(0, 6, 0, 0) };
            _chkF9IncludeSave = CreateIosToggleSwitch(true);
            _chkF9IncludeSave.IsEnabled = true;
            _chkF9IncludeSave.Checked += OnF9ReproUiChanged;
            _chkF9IncludeSave.Unchecked += OnF9ReproUiChanged;
            _chkF9IncludeSave.ToolTip = LauncherStrings.T("cfg.f9.include_save_tip");
            DockPanel.SetDock(_chkF9IncludeSave, Dock.Right);
            f9SaveRow.Children.Add(_chkF9IncludeSave);
            _lblF9IncludeSaveTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.f9.include_save"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 6, 0),
                ToolTip = LauncherStrings.T("cfg.f9.include_save_tip")
            };
            f9SaveRow.Children.Add(_lblF9IncludeSaveTitle);
            kbmCol.Children.Add(f9SaveRow);

            kbmWrap.Child = kbmCol;
            Grid.SetColumn(kbmWrap, 1);
            ctrlGrid.Children.Add(kbmWrap);
            secCtrl.Children.Add(ctrlGrid);

            DockPanel.SetDock(secCtrl, Dock.Top);
            leftDock.Children.Add(secCtrl);

            // Bottom Auto-Update Strip
            var updWrap = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 7, 0, 0)
            };
            var updRow = new DockPanel { LastChildFill = true };

            var updBtns = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnApplyUpdate = CreateObsidianRectButton(LauncherStrings.T("cfg.upd.apply"), 28, 11);
            _btnApplyUpdate.Background = CreateLinearBrush(ColGoldMid, ColGoldDeep, 90);
            _btnApplyUpdate.BorderBrush = FreezeBrush(Color.FromArgb(150, 252, 231, 174));
            _btnApplyUpdate.Foreground = FreezeBrush(Colors.White);
            _btnApplyUpdate.Margin = new Thickness(0, 0, 6, 0);
            _btnApplyUpdate.Visibility = Visibility.Collapsed;
            _btnApplyUpdate.Click += OnApplyUpdateClicked;

            _btnCheckUpdate = CreateObsidianRectButton(LauncherStrings.T("cfg.upd.check"), 28, 11);
            _btnCheckUpdate.Click += OnCheckUpdateClicked;

            updBtns.Children.Add(_btnApplyUpdate);
            updBtns.Children.Add(_btnCheckUpdate);
            DockPanel.SetDock(updBtns, Dock.Right);
            updRow.Children.Add(updBtns);

            var updToggleWrap = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center, Visibility = Visibility.Collapsed };
            _chkAutoUpdate = CreateIosToggleSwitch(false);
            _chkAutoUpdate.Margin = new Thickness(0, 0, 8, 0);
            _chkAutoUpdate.IsEnabled = false;
            _chkAutoUpdate.Checked += OnAutoUpdateCheckedChanged;
            _chkAutoUpdate.Unchecked += OnAutoUpdateCheckedChanged;
            updToggleWrap.Children.Add(_chkAutoUpdate);
            _lblAutoUpdateTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.upd.auto"),
                FontSize = 12,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1),
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(0, 0, 9, 0)
            };
            updToggleWrap.Children.Add(_lblAutoUpdateTitle);
            DockPanel.SetDock(updToggleWrap, Dock.Left);
            updRow.Children.Add(updToggleWrap);

            _lblUpdateStatus = new TextBlock {
                Text = LauncherStrings.F("cfg.upd.disabled_ver", _version),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 10, 0)
            };
            updRow.Children.Add(_lblUpdateStatus);
            updWrap.Child = updRow;

            DockPanel.SetDock(updWrap, Dock.Bottom);
            leftDock.Children.Add(updWrap);

            Grid.SetColumn(leftDock, 0);
            cols.Children.Add(leftDock);

            // RIGHT COLUMN: 4-Row Hardware Diagnostics + Save Vault + Pinned Error Banner & Footer
            var rightBorder = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(30, 245, 212, 148)),
                BorderThickness = new Thickness(1, 0, 0, 0),
                Background = FreezeBrush(Color.FromArgb(78, 8, 8, 13)),
                Padding = new Thickness(22, 16, 22, 14)
            };
            var rightDock = new DockPanel { LastChildFill = true };

            // Right Footer (docked FIRST so it is always pinned and never clipped even in multi-error alert state)
            var rFoot = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 10, 0, 0),
                Margin = new Thickness(0, 6, 0, 0)
            };
            var rfRow = new DockPanel();
            _btnConfigBack = CreatePrimaryCtaButton(LauncherStrings.T("cfg.foot.back"), false);
            _btnConfigBack.Height = 33;
            _btnConfigBack.Padding = new Thickness(15, 0, 15, 0);
            _btnConfigBack.FontSize = 12;
            _btnConfigBack.Click += delegate { SwitchTab(LauncherTab.Home, true); };
            DockPanel.SetDock(_btnConfigBack, Dock.Right);
            rfRow.Children.Add(_btnConfigBack);

            _btnConfigExtNgx = CreateObsidianRectButton(LauncherStrings.T("cfg.foot.extngx_btn"), 33, 11.5);
            _btnConfigExtNgx.BorderBrush = FreezeBrush(Color.FromArgb(128, 192, 132, 252));
            _btnConfigExtNgx.Foreground = FreezeBrush(Color.FromRgb(233, 213, 255));
            _btnConfigExtNgx.Padding = new Thickness(12, 0, 12, 0);
            _btnConfigExtNgx.Margin = new Thickness(0, 0, 8, 0);
            _btnConfigExtNgx.ToolTip = LauncherStrings.T("cfg.foot.extngx_tip");
            _btnConfigExtNgx.Click += delegate { RefreshExtNgxUi(); SetExtNgxModalVisible(true, true); };
            DockPanel.SetDock(_btnConfigExtNgx, Dock.Right);
            rfRow.Children.Add(_btnConfigExtNgx);

            _lblConfigFootHint = new TextBlock {
                Text = LauncherStrings.T("cfg.foot.saved"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 8, 0)
            };
            rfRow.Children.Add(_lblConfigFootHint);
            rFoot.Child = rfRow;
            DockPanel.SetDock(rFoot, Dock.Bottom);
            rightDock.Children.Add(rFoot);

            // Error banner inside Config page (docked above footer so it is 100% readable & unclipped)
            _pnlConfigError = new Border {
                Visibility = Visibility.Collapsed,
                CornerRadius = new CornerRadius(10),
                Padding = new Thickness(10, 7, 10, 7),
                Margin = new Thickness(0, 6, 0, 2),
                Background = FreezeBrush(Color.FromArgb(204, 56, 13, 19)),
                BorderBrush = FreezeBrush(Color.FromArgb(145, 248, 113, 113)),
                BorderThickness = new Thickness(1)
            };
            _lblError = new TextBlock {
                Foreground = FreezeBrush(Color.FromRgb(254, 215, 215)),
                FontSize = 10.5,
                TextWrapping = TextWrapping.Wrap
            };
            _pnlConfigError.Child = _lblError;
            DockPanel.SetDock(_pnlConfigError, Dock.Bottom);
            rightDock.Children.Add(_pnlConfigError);

            // Hardware Header + 4 Clean Hairline Rows + Save Vault (ScrollViewer activates only in extreme multi-line alert state)
            var hwScroll = new ScrollViewer {
                VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
                HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled,
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0)
            };
            ApplyDarkScrollBarResources(hwScroll);
            var hwStack = new StackPanel();
            var hwHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 4) };
            _lblHwSummaryBadge = new TextBlock {
                Text = LauncherStrings.T("cfg.hw.checking"),
                FontFamily = FontMono,
                FontSize = 10.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat2)
            };
            DockPanel.SetDock(_lblHwSummaryBadge, Dock.Right);
            hwHdr.Children.Add(_lblHwSummaryBadge);
            _lblKickerHw = CreateKickerText(LauncherStrings.T("cfg.kicker.hw"), 0);
            hwHdr.Children.Add(_lblKickerHw);
            hwStack.Children.Add(hwHdr);

            hwStack.Children.Add(CreateHardwareRow(LauncherStrings.T("cfg.hw.gpu_key"), LauncherStrings.T("cfg.hw.gpu_init"), out _lblHwKeyGpu, out _lblGpuTitle, out _lblGpuInfo, out _lblGpuBadge, true));
            hwStack.Children.Add(CreateHardwareRow(LauncherStrings.T("cfg.hw.cpu_key"), LauncherStrings.T("cfg.hw.cpu_init"), out _lblHwKeyCpu, out _lblCpuTitle, out _lblCpuInfo, out _lblCpuBadge, true));
            hwStack.Children.Add(CreateHardwareRow(LauncherStrings.T("cfg.hw.ram_key"), LauncherStrings.T("cfg.hw.ram_init"), out _lblHwKeyRam, out _lblRamTitle, out _lblRamInfo, out _lblRamBadge, true));
            hwStack.Children.Add(CreateHardwareRow(LauncherStrings.T("cfg.hw.disk_key"), LauncherStrings.T("cfg.hw.disk_init"), out _lblHwKeyDisk, out _lblDiskTitle, out _lblDiskInfo, out _lblDiskBadge, false));

            // 04 // Save Vault Card (Isolated Safe Zone below hardware rows)
            _pnlSaveVault = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(30, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Margin = new Thickness(0, 7, 0, 0),
                Padding = new Thickness(0, 8, 0, 0)
            };
            var vaultStack = new StackPanel();
            var vaultHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 4) };
            _lblVaultCountBadge = new TextBlock {
                Text = LauncherStrings.T("cfg.vault.badge_empty"),
                FontFamily = FontMono,
                FontSize = 10.0,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColGoldBright),
                VerticalAlignment = VerticalAlignment.Center
            };
            DockPanel.SetDock(_lblVaultCountBadge, Dock.Right);
            vaultHdr.Children.Add(_lblVaultCountBadge);
            _lblKickerVault = CreateKickerText(LauncherStrings.T("cfg.kicker.vault"), 0);
            vaultHdr.Children.Add(_lblKickerVault);
            vaultStack.Children.Add(vaultHdr);

            _lblVaultStatus = new TextBlock {
                Text = LauncherStrings.T("cfg.vault.status_no_out"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 0, 6)
            };
            vaultStack.Children.Add(_lblVaultStatus);

            var vaultBtnGrid = new Grid { Margin = new Thickness(0, 0, 0, 6) };
            vaultBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            vaultBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(6) });
            vaultBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            vaultBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
            vaultBtnGrid.RowDefinitions.Add(new RowDefinition { Height = new GridLength(5) });
            vaultBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });

            _btnBackupSaves = CreateObsidianRectButton(LauncherStrings.T("cfg.vault.btn_backup"), 27, 11.0);
            _btnBackupSaves.BorderBrush = FreezeBrush(Color.FromArgb(120, 245, 196, 81));
            _btnBackupSaves.Foreground = FreezeBrush(ColGoldBright);
            _btnBackupSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_backup_tip");
            _btnBackupSaves.Click += OnBackupSavesClicked;
            Grid.SetRow(_btnBackupSaves, 0);
            Grid.SetColumn(_btnBackupSaves, 0);
            vaultBtnGrid.Children.Add(_btnBackupSaves);

            _btnRestoreSaves = CreateObsidianRectButton(LauncherStrings.T("cfg.vault.btn_restore"), 27, 11.0);
            _btnRestoreSaves.BorderBrush = FreezeBrush(Color.FromArgb(110, 192, 132, 252));
            _btnRestoreSaves.Foreground = FreezeBrush(Color.FromRgb(233, 213, 255));
            _btnRestoreSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_restore_tip");
            _btnRestoreSaves.Click += OnOpenRestoreModalClicked;
            Grid.SetRow(_btnRestoreSaves, 0);
            Grid.SetColumn(_btnRestoreSaves, 2);
            vaultBtnGrid.Children.Add(_btnRestoreSaves);

            _btnExportSaves = CreateObsidianRectButton(LauncherStrings.T("cfg.vault.btn_export"), 27, 11.0);
            _btnExportSaves.BorderBrush = FreezeBrush(Color.FromArgb(115, 52, 211, 153));
            _btnExportSaves.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
            _btnExportSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_export_tip");
            _btnExportSaves.Click += OnExportLiveSavesClicked;
            Grid.SetRow(_btnExportSaves, 2);
            Grid.SetColumn(_btnExportSaves, 0);
            vaultBtnGrid.Children.Add(_btnExportSaves);

            _btnOpenVault = CreateObsidianRectButton(LauncherStrings.T("cfg.vault.btn_open"), 27, 11.0);
            _btnOpenVault.ToolTip = LauncherStrings.T("cfg.vault.btn_open_tip");
            _btnOpenVault.Click += OnOpenActiveSavesFolderClicked;
            Grid.SetRow(_btnOpenVault, 2);
            Grid.SetColumn(_btnOpenVault, 2);
            vaultBtnGrid.Children.Add(_btnOpenVault);
            vaultStack.Children.Add(vaultBtnGrid);

            var autoBakRow = new DockPanel();
            _chkAutoBackupSaves = CreateIosToggleSwitch(true);
            _chkAutoBackupSaves.ToolTip = LauncherStrings.T("cfg.vault.auto_exit_tip");
            _chkAutoBackupSaves.Checked += OnAutoBackupSavesUiChanged;
            _chkAutoBackupSaves.Unchecked += OnAutoBackupSavesUiChanged;
            DockPanel.SetDock(_chkAutoBackupSaves, Dock.Right);
            autoBakRow.Children.Add(_chkAutoBackupSaves);
            _lblAutoBackupSavesTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.vault.auto_exit"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                ToolTip = LauncherStrings.T("cfg.vault.auto_exit_tip")
            };
            autoBakRow.Children.Add(_lblAutoBackupSavesTitle);
            vaultStack.Children.Add(autoBakRow);

            _pnlSaveVault.Child = vaultStack;
            hwStack.Children.Add(_pnlSaveVault);

            // 05 // Mod Asset Converter Card (Universal PC Native Offline Cook)
            _pnlModCompat = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(30, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Margin = new Thickness(0, 7, 0, 0),
                Padding = new Thickness(0, 8, 0, 0)
            };
            var modStack = new StackPanel();
            var modHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 4) };
            _lblModCountBadge = new TextBlock {
                Text = LauncherStrings.T("cfg.mods.badge_empty"),
                FontFamily = FontMono,
                FontSize = 10.0,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat3),
                VerticalAlignment = VerticalAlignment.Center
            };
            DockPanel.SetDock(_lblModCountBadge, Dock.Right);
            modHdr.Children.Add(_lblModCountBadge);
            _lblKickerMods = CreateKickerText(LauncherStrings.T("cfg.kicker.mods"), 0);
            modHdr.Children.Add(_lblKickerMods);
            modStack.Children.Add(modHdr);

            _lblModCompatStatus = new TextBlock {
                Text = LauncherStrings.T("cfg.mods.status_no_out"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 0, 6)
            };
            modStack.Children.Add(_lblModCompatStatus);

            var modBtnGrid = new Grid();
            modBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            modBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(6) });
            modBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            modBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
            modBtnGrid.RowDefinitions.Add(new RowDefinition { Height = new GridLength(5) });
            modBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });

            _btnImportModZip = CreateObsidianRectButton(LauncherStrings.T("cfg.mods.btn_import"), 27, 11.0);
            _btnImportModZip.BorderBrush = FreezeBrush(Color.FromArgb(120, 245, 196, 81));
            _btnImportModZip.Foreground = FreezeBrush(ColGoldBright);
            _btnImportModZip.ToolTip = LauncherStrings.T("cfg.mods.btn_import_tip");
            _btnImportModZip.Click += OnImportModZipClicked;
            Grid.SetRow(_btnImportModZip, 0);
            Grid.SetColumn(_btnImportModZip, 0);
            modBtnGrid.Children.Add(_btnImportModZip);

            _btnCookMods = CreateObsidianRectButton(LauncherStrings.T("cfg.mods.btn_cook"), 27, 11.0);
            _btnCookMods.BorderBrush = FreezeBrush(Color.FromArgb(115, 52, 211, 153));
            _btnCookMods.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
            _btnCookMods.ToolTip = LauncherStrings.T("cfg.mods.btn_cook_tip");
            _btnCookMods.Click += OnCookAllModsClicked;
            Grid.SetRow(_btnCookMods, 0);
            Grid.SetColumn(_btnCookMods, 2);
            modBtnGrid.Children.Add(_btnCookMods);

            _btnOpenModsDir = CreateObsidianRectButton(LauncherStrings.T("cfg.mods.btn_open"), 27, 11.0);
            _btnOpenModsDir.ToolTip = LauncherStrings.T("cfg.mods.btn_open_tip");
            _btnOpenModsDir.Click += OnOpenModsFolderClicked;
            Grid.SetRow(_btnOpenModsDir, 2);
            Grid.SetColumn(_btnOpenModsDir, 0);
            modBtnGrid.Children.Add(_btnOpenModsDir);

            _btnRestoreVanillaAssets = CreateObsidianRectButton(LauncherStrings.T("cfg.mods.btn_restore"), 27, 11.0);
            _btnRestoreVanillaAssets.BorderBrush = FreezeBrush(Color.FromArgb(110, 248, 113, 113));
            _btnRestoreVanillaAssets.Foreground = FreezeBrush(Color.FromRgb(254, 202, 202));
            _btnRestoreVanillaAssets.ToolTip = LauncherStrings.T("cfg.mods.btn_restore_tip");
            _btnRestoreVanillaAssets.Click += OnRestoreVanillaAssetsClicked;
            Grid.SetRow(_btnRestoreVanillaAssets, 2);
            Grid.SetColumn(_btnRestoreVanillaAssets, 2);
            modBtnGrid.Children.Add(_btnRestoreVanillaAssets);

            modStack.Children.Add(modBtnGrid);
            _pnlModCompat.Child = modStack;
            hwStack.Children.Add(_pnlModCompat);

            // 06 // Opt-in External PC NGX Upscaler Card (Point-and-Click Import & Toggle)
            _pnlExtNgx = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(30, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Margin = new Thickness(0, 7, 0, 0),
                Padding = new Thickness(0, 8, 0, 4)
            };
            var ngxStack = new StackPanel();
            var ngxHdr = new DockPanel { Margin = new Thickness(0, 0, 0, 4) };
            _lblExtNgxBadge = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.badge_off"),
                FontFamily = FontMono,
                FontSize = 10.0,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat3),
                VerticalAlignment = VerticalAlignment.Center
            };
            DockPanel.SetDock(_lblExtNgxBadge, Dock.Right);
            ngxHdr.Children.Add(_lblExtNgxBadge);
            _lblKickerExtNgx = CreateKickerText(LauncherStrings.T("cfg.kicker.extngx"), 0);
            ngxHdr.Children.Add(_lblKickerExtNgx);
            ngxStack.Children.Add(ngxHdr);

            _lblExtNgxStatus = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.status_off"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 0, 0, 6)
            };
            ngxStack.Children.Add(_lblExtNgxStatus);

            var ngxEnableRow = new DockPanel { Margin = new Thickness(0, 0, 0, 5) };
            _chkExtNgxEnabled = CreateIosToggleSwitch(false);
            _chkExtNgxEnabled.ToolTip = LauncherStrings.T("cfg.extngx.toggle_enable_tip");
            _chkExtNgxEnabled.Checked += OnExtNgxUiChanged;
            _chkExtNgxEnabled.Unchecked += OnExtNgxUiChanged;
            DockPanel.SetDock(_chkExtNgxEnabled, Dock.Right);
            ngxEnableRow.Children.Add(_chkExtNgxEnabled);
            _lblExtNgxEnabledTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.toggle_enable"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 6, 0),
                ToolTip = LauncherStrings.T("cfg.extngx.toggle_enable_tip")
            };
            ngxEnableRow.Children.Add(_lblExtNgxEnabledTitle);
            ngxStack.Children.Add(ngxEnableRow);

            var ngxAutoRow = new DockPanel { Margin = new Thickness(0, 0, 0, 6) };
            _chkExtNgxAutoSelect = CreateIosToggleSwitch(false);
            _chkExtNgxAutoSelect.IsEnabled = false;
            _chkExtNgxAutoSelect.ToolTip = LauncherStrings.T("cfg.extngx.toggle_autoselect_tip");
            _chkExtNgxAutoSelect.Checked += OnExtNgxUiChanged;
            _chkExtNgxAutoSelect.Unchecked += OnExtNgxUiChanged;
            DockPanel.SetDock(_chkExtNgxAutoSelect, Dock.Right);
            ngxAutoRow.Children.Add(_chkExtNgxAutoSelect);
            _lblExtNgxAutoSelectTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.toggle_autoselect"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat3),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 6, 0),
                ToolTip = LauncherStrings.T("cfg.extngx.toggle_autoselect_tip")
            };
            ngxAutoRow.Children.Add(_lblExtNgxAutoSelectTitle);
            ngxStack.Children.Add(ngxAutoRow);

            var ngxBtnGrid = new Grid();
            ngxBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            ngxBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(6) });
            ngxBtnGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) });
            ngxBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
            ngxBtnGrid.RowDefinitions.Add(new RowDefinition { Height = new GridLength(5) });
            ngxBtnGrid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });

            _btnImportExtNgx = CreateObsidianRectButton(LauncherStrings.T("cfg.extngx.btn_import"), 27, 11.0);
            _btnImportExtNgx.BorderBrush = FreezeBrush(Color.FromArgb(120, 245, 196, 81));
            _btnImportExtNgx.Foreground = FreezeBrush(ColGoldBright);
            _btnImportExtNgx.ToolTip = LauncherStrings.T("cfg.extngx.btn_import_tip");
            _btnImportExtNgx.Click += OnImportExtNgxClicked;
            Grid.SetRow(_btnImportExtNgx, 0);
            Grid.SetColumn(_btnImportExtNgx, 0);
            Grid.SetColumnSpan(_btnImportExtNgx, 3);
            ngxBtnGrid.Children.Add(_btnImportExtNgx);

            _btnOpenExtNgxDir = CreateObsidianRectButton(LauncherStrings.T("cfg.extngx.btn_open"), 27, 11.0);
            _btnOpenExtNgxDir.ToolTip = LauncherStrings.T("cfg.extngx.btn_open_tip");
            _btnOpenExtNgxDir.Click += OnOpenExtNgxDirClicked;
            Grid.SetRow(_btnOpenExtNgxDir, 2);
            Grid.SetColumn(_btnOpenExtNgxDir, 0);
            ngxBtnGrid.Children.Add(_btnOpenExtNgxDir);

            _btnRemoveExtNgx = CreateObsidianRectButton(LauncherStrings.T("cfg.extngx.btn_remove"), 27, 11.0);
            _btnRemoveExtNgx.BorderBrush = FreezeBrush(Color.FromArgb(110, 248, 113, 113));
            _btnRemoveExtNgx.Foreground = FreezeBrush(Color.FromRgb(254, 202, 202));
            _btnRemoveExtNgx.ToolTip = LauncherStrings.T("cfg.extngx.btn_remove_tip");
            _btnRemoveExtNgx.Click += OnRemoveExtNgxClicked;
            Grid.SetRow(_btnRemoveExtNgx, 2);
            Grid.SetColumn(_btnRemoveExtNgx, 2);
            ngxBtnGrid.Children.Add(_btnRemoveExtNgx);

            ngxStack.Children.Add(ngxBtnGrid);
            _pnlExtNgx.Child = ngxStack;
            hwStack.Children.Add(_pnlExtNgx);

            hwScroll.Content = hwStack;
            rightDock.Children.Add(hwScroll);

            rightBorder.Child = rightDock;
            Grid.SetColumn(rightBorder, 1);
            cols.Children.Add(rightBorder);

            SetGlassCardContent(sheet, cols);
            wrap.Children.Add(sheet);
            return wrap;
        }

        // =========================================================================
        // Layer 2C: Full Monospace Log Cabin
        // =========================================================================
        private Grid BuildLogView() {
            var wrap = new Grid { Margin = new Thickness(24, 6, 24, 18) };
            var sheet = CreateObsidianGlassCard(22, new Thickness(22, 16, 22, 16));
            var dock = new DockPanel { LastChildFill = true };

            // Top bar
            var hdr = new DockPanel { Margin = new Thickness(0, 0, 0, 10) };
            var rightBtns = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };

            _btnLogFoldToggle = CreateGhostPillButton(LauncherStrings.T("log.btn.compact"), 28, 11);
            _btnLogFoldToggle.Margin = new Thickness(0, 0, 7, 0);
            _btnLogFoldToggle.Click += delegate {
                _logCompactTail = !_logCompactTail;
                _btnLogFoldToggle.Content = LauncherStrings.T(_logCompactTail ? "log.btn.full" : "log.btn.compact");
                RefreshLogTextBoxDisplay();
            };

            _btnLogExport = CreateGhostPillButton(LauncherStrings.T("home.btn.export_logs"), 28, 11);
            _btnLogExport.Margin = new Thickness(0, 0, 7, 0);
            _btnLogExport.ToolTip = LauncherStrings.T("home.btn.export_logs_tip");
            _btnLogExport.Click += OnExportLogsClicked;

            _btnLogExportRepro = CreateGhostPillButton(LauncherStrings.T("home.btn.export_repro"), 28, 11);
            _btnLogExportRepro.Margin = new Thickness(0, 0, 7, 0);
            _btnLogExportRepro.ToolTip = LauncherStrings.T("home.btn.export_repro_tip");
            _btnLogExportRepro.Click += OnExportF9ReproClicked;

            _btnLogBack = CreateGhostPillButton(LauncherStrings.T("cfg.foot.back"), 28, 11);
            _btnLogBack.Click += delegate { SwitchTab(LauncherTab.Home, true); };

            rightBtns.Children.Add(_btnLogFoldToggle);
            rightBtns.Children.Add(_btnLogExport);
            rightBtns.Children.Add(_btnLogExportRepro);
            rightBtns.Children.Add(_btnLogBack);
            DockPanel.SetDock(rightBtns, Dock.Right);
            hdr.Children.Add(rightBtns);

            _lblLogPathHeader = new TextBlock {
                Text = "LIVE TELEMETRY // " + LauncherStrings.T("log.default_path"),
                FontFamily = FontMono,
                FontSize = 11,
                Foreground = FreezeBrush(ColEmeraldPale),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            hdr.Children.Add(_lblLogPathHeader);
            DockPanel.SetDock(hdr, Dock.Top);
            dock.Children.Add(hdr);

            // Footer strip
            var foot = new DockPanel { Margin = new Thickness(0, 10, 0, 0) };
            _lblLogFooterStatus = new TextBlock {
                Text = LauncherStrings.T("log.footer.ready"),
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            foot.Children.Add(_lblLogFooterStatus);
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            // Monospace read-only scrollable log box
            var logFrame = new Border {
                CornerRadius = new CornerRadius(12),
                Background = FreezeBrush(Color.FromArgb(204, 6, 6, 10)),
                BorderBrush = FreezeBrush(Color.FromArgb(34, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(4)
            };
            _txtLog = new TextBox {
                IsReadOnly = true,
                AcceptsReturn = true,
                TextWrapping = TextWrapping.NoWrap,
                VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
                HorizontalScrollBarVisibility = ScrollBarVisibility.Auto,
                FontFamily = FontMono,
                FontSize = 11.5,
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                Foreground = FreezeBrush(Color.FromRgb(234, 230, 222)),
                CaretBrush = FreezeBrush(ColGoldBright),
                SelectionBrush = FreezeBrush(Color.FromArgb(120, 201, 150, 58)),
                Padding = new Thickness(10, 8, 10, 8)
            };
            ApplyDarkScrollBarResources(_txtLog);
            logFrame.Child = _txtLog;
            dock.Children.Add(logFrame);

            SetGlassCardContent(sheet, dock);
            wrap.Children.Add(sheet);
            return wrap;
        }

        // =========================================================================
        // Layer 3: Frosted Modal Overlay (操作表与配置要求)
        // =========================================================================
        private Grid BuildHelpModalOverlay() {
            var backdrop = new Grid {
                Visibility = Visibility.Collapsed,
                Opacity = 0.0,
                Background = FreezeBrush(Color.FromArgb(204, 5, 5, 9))
            };
            backdrop.MouseLeftButtonDown += delegate(object s, MouseButtonEventArgs e) {
                if (e.OriginalSource == backdrop) {
                    SetHelpModalVisible(false, true);
                }
            };

            _helpModalScale = new ScaleTransform(0.94, 0.94);
            _helpModalCard = new Border {
                Width = 786,
                Height = 492,
                CornerRadius = new CornerRadius(20),
                Padding = new Thickness(24, 18, 24, 16),
                Background = CreateLinearBrush(Color.FromArgb(244, 21, 19, 29), Color.FromArgb(250, 9, 9, 14), 160),
                BorderBrush = FreezeBrush(Color.FromArgb(66, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _helpModalScale,
                Effect = new DropShadowEffect { Color = Colors.Black, BlurRadius = 48, ShadowDepth = 16, Opacity = 0.72 }
            };

            var dock = new DockPanel { LastChildFill = true };

            // Modal Header
            var head = new DockPanel { Margin = new Thickness(0, 0, 0, 12) };
            _btnHelpClose = CreateGhostPillButton(LauncherStrings.T("help.close"), 28, 14);
            _btnHelpClose.Click += delegate { SetHelpModalVisible(false, true); };
            DockPanel.SetDock(_btnHelpClose, Dock.Right);
            head.Children.Add(_btnHelpClose);

            var titleStack = new StackPanel();
            _lblHelpTitle = new TextBlock {
                Text = LauncherStrings.F("help.title", _version),
                FontSize = 15.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblHelpSubtitle = new TextBlock {
                Text = LauncherStrings.T("help.subtitle"),
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 2, 10, 0)
            };
            titleStack.Children.Add(_lblHelpTitle);
            titleStack.Children.Add(_lblHelpSubtitle);
            head.Children.Add(titleStack);
            DockPanel.SetDock(head, Dock.Top);
            dock.Children.Add(head);

            // Footer note
            var foot = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 9, 0, 0),
                Margin = new Thickness(0, 10, 0, 0)
            };
            _lblHelpFooter = new TextBlock {
                Text = LauncherStrings.T("help.footer"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                TextWrapping = TextWrapping.Wrap
            };
            foot.Child = _lblHelpFooter;
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            // Dual-column body
            var body = new Grid();
            body.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1.04, GridUnitType.Star) });
            body.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(0.96, GridUnitType.Star) });

            var leftCol = new StackPanel { Margin = new Thickness(0, 0, 16, 0) };
            _lblHelpKickerReq = CreateKickerText(LauncherStrings.T("help.kicker.req"), 6);
            leftCol.Children.Add(_lblHelpKickerReq);
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.os.k"), LauncherStrings.T("help.req.os.v"), out _helpReqKeys[0], out _helpReqVals[0]));
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.cpu.k"), LauncherStrings.T("help.req.cpu.v"), out _helpReqKeys[1], out _helpReqVals[1]));
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.gpu.k"), LauncherStrings.T("help.req.gpu.v"), out _helpReqKeys[2], out _helpReqVals[2]));
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.vram.k"), LauncherStrings.T("help.req.vram.v"), out _helpReqKeys[3], out _helpReqVals[3]));
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.ram.k"), LauncherStrings.T("help.req.ram.v"), out _helpReqKeys[4], out _helpReqVals[4]));
            leftCol.Children.Add(CreateReqRow(LauncherStrings.T("help.req.disk.k"), LauncherStrings.T("help.req.disk.v"), out _helpReqKeys[5], out _helpReqVals[5]));
            Grid.SetColumn(leftCol, 0);
            body.Children.Add(leftCol);

            var rightWrap = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 245, 212, 148)),
                BorderThickness = new Thickness(1, 0, 0, 0),
                Padding = new Thickness(16, 0, 0, 0)
            };
            var rightCol = new StackPanel();
            _lblHelpKickerKbm = CreateKickerText(LauncherStrings.T("help.kicker.kbm"), 6);
            rightCol.Children.Add(_lblHelpKickerKbm);
            TextBlock[] mouseCaps;
            rightCol.Children.Add(CreateKeycapRow(new[] { "W", "A", "S", "D" }, LauncherStrings.T("help.kbm.wasd"), out _helpKbmDescs[0]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "Shift", "Space" }, LauncherStrings.T("help.kbm.shift_space"), out _helpKbmDescs[1]));
            rightCol.Children.Add(CreateKeycapRow(new[] { LauncherStrings.T("help.kbm.lmb_key"), LauncherStrings.T("help.kbm.rmb_key") }, LauncherStrings.T("help.kbm.mouse"), out _helpKbmDescs[2], out mouseCaps));
            _helpKeyCapLmb = mouseCaps[0];
            _helpKeyCapRmb = mouseCaps[1];
            rightCol.Children.Add(CreateKeycapRow(new[] { "E", "F", "R" }, LauncherStrings.T("help.kbm.efr"), out _helpKbmDescs[3]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "Q", "C", "V" }, LauncherStrings.T("help.kbm.qcv"), out _helpKbmDescs[4]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "Esc", "P" }, LauncherStrings.T("help.kbm.escp"), out _helpKbmDescs[5]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "Alt", "Enter" }, LauncherStrings.T("help.kbm.altenter"), out _helpKbmDescs[6]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "F9" }, LauncherStrings.T("help.kbm.f9"), out _helpKbmDescs[7]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "F10" }, LauncherStrings.T("help.kbm.f10"), out _helpKbmDescs[8]));
            rightCol.Children.Add(CreateKeycapRow(new[] { "Alt", "F4" }, LauncherStrings.T("help.kbm.altf4"), out _helpKbmDescs[9]));
            rightWrap.Child = rightCol;
            Grid.SetColumn(rightWrap, 1);
            body.Children.Add(rightWrap);

            dock.Children.Add(body);
            _helpModalCard.Child = dock;
            backdrop.Children.Add(_helpModalCard);
            return backdrop;
        }

        // =========================================================================
        // Layer 3.5: Frosted Save Vault Restore Modal
        // =========================================================================
        private Grid BuildSaveVaultModalOverlay() {
            var backdrop = new Grid {
                Visibility = Visibility.Collapsed,
                Opacity = 0.0,
                Background = FreezeBrush(Color.FromArgb(208, 5, 5, 9))
            };
            backdrop.MouseLeftButtonDown += delegate(object s, MouseButtonEventArgs e) {
                if (e.OriginalSource == backdrop) {
                    SetSaveVaultModalVisible(false, true);
                }
            };

            _saveVaultModalScale = new ScaleTransform(0.94, 0.94);
            _saveVaultModalCard = new Border {
                Width = 716,
                Height = 504,
                CornerRadius = new CornerRadius(20),
                Padding = new Thickness(24, 18, 24, 16),
                Background = CreateLinearBrush(Color.FromArgb(246, 21, 19, 29), Color.FromArgb(252, 9, 9, 14), 160),
                BorderBrush = FreezeBrush(Color.FromArgb(72, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _saveVaultModalScale,
                Effect = new DropShadowEffect { Color = Colors.Black, BlurRadius = 48, ShadowDepth = 16, Opacity = 0.74 }
            };

            var dock = new DockPanel { LastChildFill = true };

            // Modal Header
            var head = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            _btnVaultModalClose = CreateGhostPillButton(LauncherStrings.T("help.close"), 28, 14);
            _btnVaultModalClose.Click += delegate { SetSaveVaultModalVisible(false, true); };
            DockPanel.SetDock(_btnVaultModalClose, Dock.Right);
            head.Children.Add(_btnVaultModalClose);

            var titleStack = new StackPanel();
            _lblVaultModalTitle = new TextBlock {
                Text = LauncherStrings.T("modal.vault.title"),
                FontSize = 15.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblVaultModalSubtitle = new TextBlock {
                Text = LauncherStrings.T("modal.vault.subtitle"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 12, 0)
            };
            titleStack.Children.Add(_lblVaultModalTitle);
            titleStack.Children.Add(_lblVaultModalSubtitle);
            head.Children.Add(titleStack);
            DockPanel.SetDock(head, Dock.Top);
            dock.Children.Add(head);

            // Active Save Folder Strip (direct folder picker for zero-conversion cross-launcher sharing!)
            var pathStrip = new Border {
                CornerRadius = new CornerRadius(9),
                Background = FreezeBrush(Color.FromArgb(156, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(10, 5, 8, 5),
                Margin = new Thickness(0, 0, 0, 9)
            };
            var pathDock = new DockPanel { LastChildFill = true };
            var pathBtns = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center, Margin = new Thickness(8, 0, 0, 0) };
            _btnVaultChooseSaveDir = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_choose_dir"), 24, 10.5);
            _btnVaultChooseSaveDir.BorderBrush = FreezeBrush(Color.FromArgb(132, 245, 196, 81));
            _btnVaultChooseSaveDir.Foreground = FreezeBrush(ColGoldBright);
            _btnVaultChooseSaveDir.Padding = new Thickness(9, 0, 9, 0);
            _btnVaultChooseSaveDir.Click += OnChooseCustomSaveDirClicked;
            _btnVaultResetSaveDir = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_reset_dir"), 24, 10.5);
            _btnVaultResetSaveDir.Padding = new Thickness(8, 0, 8, 0);
            _btnVaultResetSaveDir.Margin = new Thickness(5, 0, 0, 0);
            _btnVaultResetSaveDir.Visibility = Visibility.Collapsed;
            _btnVaultResetSaveDir.Click += OnResetCustomSaveDirClicked;
            pathBtns.Children.Add(_btnVaultChooseSaveDir);
            pathBtns.Children.Add(_btnVaultResetSaveDir);
            DockPanel.SetDock(pathBtns, Dock.Right);
            pathDock.Children.Add(pathBtns);

            _lblVaultModalPath = new TextBlock {
                Text = LauncherStrings.F("modal.vault.path_fmt", SaveVault.ResolveVaultDirStatic()),
                FontFamily = FontMono,
                FontSize = 10.5,
                Foreground = FreezeBrush(ColGoldPale),
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            pathDock.Children.Add(_lblVaultModalPath);
            pathStrip.Child = pathDock;
            DockPanel.SetDock(pathStrip, Dock.Top);
            dock.Children.Add(pathStrip);

            // Auto-Detected Other Launchers Quick-Import Strip (hidden unless other ports' saves exist)
            _pnlVaultDetectedOther = new Border {
                Visibility = Visibility.Collapsed,
                CornerRadius = new CornerRadius(10),
                Background = FreezeBrush(Color.FromArgb(178, 28, 22, 14)),
                BorderBrush = FreezeBrush(Color.FromArgb(132, 245, 196, 81)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(10, 6, 10, 6),
                Margin = new Thickness(0, 0, 0, 9)
            };
            var detDock = new DockPanel { LastChildFill = true };
            _btnVaultImportDetected = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_import_detected"), 26, 10.5);
            _btnVaultImportDetected.BorderBrush = FreezeBrush(Color.FromArgb(168, 245, 196, 81));
            _btnVaultImportDetected.Foreground = FreezeBrush(ColGoldBright);
            _btnVaultImportDetected.Padding = new Thickness(10, 0, 10, 0);
            _btnVaultImportDetected.Margin = new Thickness(8, 0, 0, 0);
            _btnVaultImportDetected.Click += OnImportDetectedPortSaveClicked;
            DockPanel.SetDock(_btnVaultImportDetected, Dock.Right);
            detDock.Children.Add(_btnVaultImportDetected);

            _lblVaultDetectedHdr = new TextBlock {
                Text = LauncherStrings.T("modal.vault.detected_hdr"),
                FontSize = 10.5,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColGoldBright),
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(0, 0, 8, 0)
            };
            DockPanel.SetDock(_lblVaultDetectedHdr, Dock.Left);
            detDock.Children.Add(_lblVaultDetectedHdr);

            _cmbVaultDetectedOther = CreateObsidianComboBox();
            _cmbVaultDetectedOther.Height = 26;
            _cmbVaultDetectedOther.FontSize = 10.5;
            detDock.Children.Add(_cmbVaultDetectedOther);
            _pnlVaultDetectedOther.Child = detDock;
            DockPanel.SetDock(_pnlVaultDetectedOther, Dock.Top);
            dock.Children.Add(_pnlVaultDetectedOther);

            // Footer Actions
            var foot = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(28, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 11, 0, 0),
                Margin = new Thickness(0, 10, 0, 0)
            };
            var footRow = new DockPanel();
            _btnVaultRestoreSelected = CreatePrimaryCtaButton(LauncherStrings.T("modal.vault.btn_restore"), false);
            _btnVaultRestoreSelected.Height = 32;
            _btnVaultRestoreSelected.Padding = new Thickness(16, 0, 16, 0);
            _btnVaultRestoreSelected.FontSize = 12.0;
            _btnVaultRestoreSelected.Click += OnRestoreSelectedSnapshotClicked;
            DockPanel.SetDock(_btnVaultRestoreSelected, Dock.Right);
            footRow.Children.Add(_btnVaultRestoreSelected);

            var leftBtns = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnVaultImportFolder = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_import_folder"), 30, 11.0);
            _btnVaultImportFolder.Margin = new Thickness(0, 0, 6, 0);
            _btnVaultImportFolder.Click += OnImportExternalFolderClicked;
            _btnVaultImportZip = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_import_zip"), 30, 11.0);
            _btnVaultImportZip.Margin = new Thickness(0, 0, 6, 0);
            _btnVaultImportZip.Click += OnImportExternalZipClicked;
            _btnVaultExportUniversal = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_export"), 30, 11.0);
            _btnVaultExportUniversal.BorderBrush = FreezeBrush(Color.FromArgb(115, 52, 211, 153));
            _btnVaultExportUniversal.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
            _btnVaultExportUniversal.Margin = new Thickness(0, 0, 6, 0);
            _btnVaultExportUniversal.Click += OnExportSelectedOrLiveSavesClicked;
            _btnVaultModalOpen = CreateObsidianRectButton(LauncherStrings.T("modal.vault.btn_open"), 30, 11.0);
            _btnVaultModalOpen.Click += OnOpenSaveVaultFolderClicked;
            leftBtns.Children.Add(_btnVaultImportFolder);
            leftBtns.Children.Add(_btnVaultImportZip);
            leftBtns.Children.Add(_btnVaultExportUniversal);
            leftBtns.Children.Add(_btnVaultModalOpen);
            footRow.Children.Add(leftBtns);
            foot.Child = footRow;
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            // Snapshot List Container
            var listFrame = new Border {
                CornerRadius = new CornerRadius(12),
                Background = FreezeBrush(Color.FromArgb(196, 7, 7, 12)),
                BorderBrush = FreezeBrush(Color.FromArgb(38, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(6)
            };
            var listGrid = new Grid();
            _lstVaultSnapshots = new ListBox {
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                Foreground = FreezeBrush(ColPlat1),
                HorizontalContentAlignment = HorizontalAlignment.Stretch,
                SelectionMode = SelectionMode.Single
            };
            ScrollViewer.SetHorizontalScrollBarVisibility(_lstVaultSnapshots, ScrollBarVisibility.Disabled);
            ApplyDarkScrollBarResources(_lstVaultSnapshots);

            // Dark obsidian ListBoxItem style with gold selected rim (zero Win32 blue/white chrome)
            var itemStyle = new Style(typeof(ListBoxItem));
            var itemTmpl = new ControlTemplate(typeof(ListBoxItem));
            var ibd = new FrameworkElementFactory(typeof(Border));
            ibd.Name = "sbd";
            ibd.SetValue(Border.CornerRadiusProperty, new CornerRadius(9));
            ibd.SetValue(Border.MarginProperty, new Thickness(0, 0, 0, 5));
            ibd.SetValue(Border.PaddingProperty, new Thickness(11, 8, 11, 8));
            ibd.SetValue(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(128, 18, 17, 26)));
            ibd.SetValue(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(26, 245, 212, 148)));
            ibd.SetValue(Border.BorderThicknessProperty, new Thickness(1));
            var icp = new FrameworkElementFactory(typeof(ContentPresenter));
            ibd.AppendChild(icp);
            itemTmpl.VisualTree = ibd;

            var hov = new Trigger { Property = UIElement.IsMouseOverProperty, Value = true };
            hov.Setters.Add(new Setter(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(178, 30, 26, 40)), "sbd"));
            hov.Setters.Add(new Setter(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(78, 245, 212, 148)), "sbd"));
            itemTmpl.Triggers.Add(hov);

            var sel = new Trigger { Property = ListBoxItem.IsSelectedProperty, Value = true };
            sel.Setters.Add(new Setter(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(210, 42, 33, 22)), "sbd"));
            sel.Setters.Add(new Setter(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(186, 245, 196, 81)), "sbd"));
            itemTmpl.Triggers.Add(sel);

            itemStyle.Setters.Add(new Setter(Control.TemplateProperty, itemTmpl));
            itemStyle.Setters.Add(new Setter(FrameworkElement.CursorProperty, Cursors.Hand));
            _lstVaultSnapshots.ItemContainerStyle = itemStyle;
            _lstVaultSnapshots.SelectionChanged += delegate {
                if (_btnVaultRestoreSelected != null) {
                    _btnVaultRestoreSelected.IsEnabled = !_busy && _outputValid && _lstVaultSnapshots.SelectedIndex >= 0 && _lstVaultSnapshots.SelectedIndex < _modalSnapshots.Count;
                }
            };

            _lblVaultModalEmpty = new TextBlock {
                Text = LauncherStrings.T("modal.vault.empty"),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat3),
                TextWrapping = TextWrapping.Wrap,
                TextAlignment = TextAlignment.Center,
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(28),
                Visibility = Visibility.Collapsed
            };
            listGrid.Children.Add(_lstVaultSnapshots);
            listGrid.Children.Add(_lblVaultModalEmpty);
            listFrame.Child = listGrid;
            dock.Children.Add(listFrame);

            _saveVaultModalCard.Child = dock;
            backdrop.Children.Add(_saveVaultModalCard);
            return backdrop;
        }

        internal void SetSaveVaultModalVisible(bool visible, bool animate) {
            if (_saveVaultModalOverlay == null) return;
            if (visible) {
                if (IsHelpModalOpen) SetHelpModalVisible(false, false);
                if (IsShrinkModalOpen) SetShrinkModalVisible(false, false);
                _saveVaultModalOverlay.Visibility = Visibility.Visible;
                if (animate && _uiAnimationsAllowed) {
                    _saveVaultModalOverlay.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(1.0, 260));
                    _saveVaultModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.0, 320));
                    _saveVaultModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.0, 320));
                } else {
                    _saveVaultModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                    _saveVaultModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
                    _saveVaultModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
                    _saveVaultModalOverlay.Opacity = 1.0;
                    _saveVaultModalScale.ScaleX = 1.0;
                    _saveVaultModalScale.ScaleY = 1.0;
                }
            } else {
                _saveVaultModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                _saveVaultModalOverlay.Opacity = 0.0;
                _saveVaultModalOverlay.Visibility = Visibility.Collapsed;
            }
        }

        // =========================================================================
        // Layer 3.6: Frosted Lossless Disk Shrink Modal (Zero-CLI Existing-Player UX)
        // =========================================================================
        private Grid BuildShrinkModalOverlay() {
            var backdrop = new Grid {
                Background = FreezeBrush(Color.FromArgb(198, 4, 4, 8)),
                Visibility = Visibility.Collapsed,
                Opacity = 0.0
            };
            backdrop.MouseLeftButtonDown += delegate(object s, MouseButtonEventArgs e) {
                if (e.OriginalSource == backdrop && !_shrinkRunning) {
                    SetShrinkModalVisible(false, true);
                }
            };

            _shrinkModalScale = new ScaleTransform(0.94, 0.94);
            _shrinkModalCard = new Border {
                Width = 716,
                Height = 520,
                CornerRadius = new CornerRadius(20),
                Padding = new Thickness(24, 16, 24, 16),
                Background = CreateLinearBrush(Color.FromArgb(246, 21, 19, 29), Color.FromArgb(252, 9, 9, 14), 160),
                BorderBrush = FreezeBrush(Color.FromArgb(88, 52, 211, 153)),
                BorderThickness = new Thickness(1),
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _shrinkModalScale,
                Effect = new DropShadowEffect { Color = Colors.Black, BlurRadius = 48, ShadowDepth = 16, Opacity = 0.74 }
            };

            var dock = new DockPanel { LastChildFill = true };

            // Header
            var head = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            _btnShrinkModalClose = CreateGhostPillButton(LauncherStrings.T("help.close"), 28, 14);
            _btnShrinkModalClose.Click += delegate { if (!_shrinkRunning) SetShrinkModalVisible(false, true); };
            DockPanel.SetDock(_btnShrinkModalClose, Dock.Right);
            head.Children.Add(_btnShrinkModalClose);

            var titleStack = new StackPanel();
            _lblShrinkModalTitle = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.title"),
                FontSize = 15.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblShrinkModalSubtitle = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.subtitle"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 2, 12, 0)
            };
            titleStack.Children.Add(_lblShrinkModalTitle);
            titleStack.Children.Add(_lblShrinkModalSubtitle);
            head.Children.Add(titleStack);
            DockPanel.SetDock(head, Dock.Top);
            dock.Children.Add(head);

            // Green Safety Guarantee Banner
            var safeBox = new Border {
                CornerRadius = new CornerRadius(10),
                Background = FreezeBrush(Color.FromArgb(168, 12, 34, 28)),
                BorderBrush = FreezeBrush(Color.FromArgb(118, 52, 211, 153)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(11, 7, 11, 7),
                Margin = new Thickness(0, 0, 0, 8)
            };
            _lblShrinkSafetyBanner = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.safety_banner"),
                FontSize = 10.5,
                Foreground = FreezeBrush(Color.FromRgb(167, 243, 208)),
                TextWrapping = TextWrapping.Wrap
            };
            safeBox.Child = _lblShrinkSafetyBanner;
            DockPanel.SetDock(safeBox, Dock.Top);
            dock.Children.Add(safeBox);

            // Live Summary Strip
            var sumStrip = new Border {
                CornerRadius = new CornerRadius(9),
                Background = FreezeBrush(Color.FromArgb(156, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(11, 6, 11, 6),
                Margin = new Thickness(0, 0, 0, 9)
            };
            _lblShrinkSummary = new TextBlock {
                Text = LauncherStrings.F("modal.shrink.summary_fmt", 0.0, 0.0, 0.0),
                FontFamily = FontMono,
                FontSize = 11.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColGoldPale),
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            sumStrip.Child = _lblShrinkSummary;
            DockPanel.SetDock(sumStrip, Dock.Top);
            dock.Children.Add(sumStrip);

            // Footer
            var foot = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(28, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 10, 0, 0),
                Margin = new Thickness(0, 8, 0, 0)
            };
            var footRow = new DockPanel();
            _btnShrinkStart = CreatePrimaryCtaButton(LauncherStrings.T("modal.shrink.btn_start"), false);
            _btnShrinkStart.Height = 32;
            _btnShrinkStart.Padding = new Thickness(16, 0, 16, 0);
            _btnShrinkStart.FontSize = 12.0;
            _btnShrinkStart.Click += OnShrinkStartClicked;
            DockPanel.SetDock(_btnShrinkStart, Dock.Right);
            footRow.Children.Add(_btnShrinkStart);

            var leftFoot = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnShrinkStop = CreateObsidianRectButton(LauncherStrings.T("modal.shrink.btn_stop"), 30, 11.0);
            _btnShrinkStop.BorderBrush = FreezeBrush(Color.FromArgb(148, 248, 113, 113));
            _btnShrinkStop.Foreground = FreezeBrush(Color.FromRgb(254, 202, 202));
            _btnShrinkStop.Margin = new Thickness(0, 0, 8, 0);
            _btnShrinkStop.Visibility = Visibility.Collapsed;
            _btnShrinkStop.Click += OnShrinkCancelClicked;

            _btnShrinkRevert = CreateObsidianRectButton(LauncherStrings.T("modal.shrink.btn_revert"), 30, 11.0);
            _btnShrinkRevert.Visibility = Visibility.Collapsed;
            _btnShrinkRevert.Click += OnShrinkModalRevertClicked;

            leftFoot.Children.Add(_btnShrinkStop);
            leftFoot.Children.Add(_btnShrinkRevert);
            footRow.Children.Add(leftFoot);
            foot.Child = footRow;
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            // Progress Bar Strip (above footer)
            _pnlShrinkProgress = new Border {
                CornerRadius = new CornerRadius(9),
                Background = FreezeBrush(Color.FromArgb(156, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(36, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(10, 7, 10, 7),
                Margin = new Thickness(0, 8, 0, 0)
            };
            var progStack = new StackPanel();
            _lblShrinkProgress = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.status_idle"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 0, 0, 5)
            };
            var progTrack = new Border {
                Height = 5,
                CornerRadius = new CornerRadius(2.5),
                Background = FreezeBrush(Color.FromArgb(36, 245, 212, 148)),
                ClipToBounds = true
            };
            var progGrid = new Grid();
            _shrinkProgFillCol = new ColumnDefinition { Width = new GridLength(0.0, GridUnitType.Star) };
            _shrinkProgRestCol = new ColumnDefinition { Width = new GridLength(1.0, GridUnitType.Star) };
            progGrid.ColumnDefinitions.Add(_shrinkProgFillCol);
            progGrid.ColumnDefinitions.Add(_shrinkProgRestCol);
            var progFill = new Border {
                CornerRadius = new CornerRadius(2.5),
                Background = CreateLinearBrush(Color.FromRgb(52, 211, 153), ColGoldBright, 0)
            };
            Grid.SetColumn(progFill, 0);
            progGrid.Children.Add(progFill);
            progTrack.Child = progGrid;
            progStack.Children.Add(_lblShrinkProgress);
            progStack.Children.Add(progTrack);
            _pnlShrinkProgress.Child = progStack;
            DockPanel.SetDock(_pnlShrinkProgress, Dock.Bottom);
            dock.Children.Add(_pnlShrinkProgress);

            // Center Scrollable Option Cards
            var sv = new ScrollViewer {
                VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
                HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled
            };
            ApplyDarkScrollBarResources(sv);
            var opts = new StackPanel();

            // Option 1: Lossless Geometry + Texture Recompress (no source dir required)
            var card1 = new Border {
                CornerRadius = new CornerRadius(11),
                Background = FreezeBrush(Color.FromArgb(148, 17, 17, 26)),
                BorderBrush = FreezeBrush(Color.FromArgb(42, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(12, 9, 12, 9),
                Margin = new Thickness(0, 0, 0, 8)
            };
            var c1Dock = new DockPanel();
            _chkShrinkRecomp = CreateIosToggleSwitch(true);
            _chkShrinkRecomp.Checked += OnShrinkOptionToggled;
            _chkShrinkRecomp.Unchecked += OnShrinkOptionToggled;
            DockPanel.SetDock(_chkShrinkRecomp, Dock.Right);
            c1Dock.Children.Add(_chkShrinkRecomp);
            var c1Txt = new StackPanel { Margin = new Thickness(0, 0, 12, 0) };
            _lblShrinkOpt1Title = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt1_title"),
                FontSize = 12.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblShrinkOpt1Desc = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt1_done"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 0, 0)
            };
            c1Txt.Children.Add(_lblShrinkOpt1Title);
            c1Txt.Children.Add(_lblShrinkOpt1Desc);
            c1Dock.Children.Add(c1Txt);
            card1.Child = c1Dock;
            opts.Children.Add(card1);

            // Option 2: Read-Only Reuse Original Xbox Folder (14 RPF9s + B-1 Overlays)
            var card2 = new Border {
                CornerRadius = new CornerRadius(11),
                Background = FreezeBrush(Color.FromArgb(148, 17, 17, 26)),
                BorderBrush = FreezeBrush(Color.FromArgb(42, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(12, 9, 12, 9),
                Margin = new Thickness(0, 0, 0, 8)
            };
            var c2Stack = new StackPanel();
            var c2Dock = new DockPanel();
            _chkShrinkRoReuse = CreateIosToggleSwitch(false);
            _chkShrinkRoReuse.Checked += OnShrinkOptionToggled;
            _chkShrinkRoReuse.Unchecked += OnShrinkOptionToggled;
            DockPanel.SetDock(_chkShrinkRoReuse, Dock.Right);
            c2Dock.Children.Add(_chkShrinkRoReuse);
            var c2Txt = new StackPanel { Margin = new Thickness(0, 0, 12, 0) };
            _lblShrinkOpt2Title = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt2_title"),
                FontSize = 12.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblShrinkOpt2Desc = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt2_done"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 0, 0)
            };
            c2Txt.Children.Add(_lblShrinkOpt2Title);
            c2Txt.Children.Add(_lblShrinkOpt2Desc);
            c2Dock.Children.Add(c2Txt);
            c2Stack.Children.Add(c2Dock);

            // Inline source folder picker
            var srcPickRow = new DockPanel { Margin = new Thickness(0, 7, 0, 0) };
            _lblShrinkSrcLbl = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt2_src_lbl"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(0, 0, 6, 0)
            };
            DockPanel.SetDock(_lblShrinkSrcLbl, Dock.Left);
            srcPickRow.Children.Add(_lblShrinkSrcLbl);
            _btnShrinkBrowseSrc = CreateObsidianRectButton(LauncherStrings.T("modal.shrink.opt2_src_browse"), 26, 10.5);
            _btnShrinkBrowseSrc.Padding = new Thickness(10, 0, 10, 0);
            _btnShrinkBrowseSrc.Margin = new Thickness(6, 0, 0, 0);
            _btnShrinkBrowseSrc.Click += OnShrinkBrowseSourceClicked;
            DockPanel.SetDock(_btnShrinkBrowseSrc, Dock.Right);
            srcPickRow.Children.Add(_btnShrinkBrowseSrc);

            var srcBoxWrap = new Border {
                Height = 26,
                CornerRadius = new CornerRadius(7),
                Background = FreezeBrush(Color.FromArgb(172, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(7, 0, 7, 0)
            };
            _txtShrinkSource = new TextBox {
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                Foreground = FreezeBrush(ColPlat1),
                CaretBrush = FreezeBrush(ColGoldBright),
                FontFamily = FontMono,
                FontSize = 10.5,
                VerticalContentAlignment = VerticalAlignment.Center,
                ToolTip = LauncherStrings.T("modal.shrink.opt2_src_hint")
            };
            _txtShrinkSource.TextChanged += delegate { if (!_shrinkRunning) UpdateShrinkModalEstimatesOnly(); };
            srcBoxWrap.Child = _txtShrinkSource;
            srcPickRow.Children.Add(srcBoxWrap);
            c2Stack.Children.Add(srcPickRow);

            _lblShrinkHddWarn = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt2_hdd_warn"),
                FontSize = 10.0,
                Foreground = FreezeBrush(Color.FromRgb(255, 222, 130)),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 5, 0, 0),
                Visibility = Visibility.Collapsed
            };
            c2Stack.Children.Add(_lblShrinkHddWarn);
            card2.Child = c2Stack;
            opts.Children.Add(card2);

            // Option 3: Optional Deep Deflate L12 on Overlaid RPF9s
            var card3 = new Border {
                CornerRadius = new CornerRadius(11),
                Background = FreezeBrush(Color.FromArgb(132, 15, 15, 23)),
                BorderBrush = FreezeBrush(Color.FromArgb(32, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(12, 9, 12, 9)
            };
            var c3Dock = new DockPanel();
            _chkShrinkL12 = CreateIosToggleSwitch(false);
            _chkShrinkL12.Checked += OnShrinkOptionToggled;
            _chkShrinkL12.Unchecked += OnShrinkOptionToggled;
            DockPanel.SetDock(_chkShrinkL12, Dock.Right);
            c3Dock.Children.Add(_chkShrinkL12);
            var c3Txt = new StackPanel { Margin = new Thickness(0, 0, 12, 0) };
            _lblShrinkOpt3Title = new TextBlock {
                Text = LauncherStrings.F("modal.shrink.opt3_title", 11.7),
                FontSize = 11.5,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblShrinkOpt3Desc = new TextBlock {
                Text = LauncherStrings.T("modal.shrink.opt3_desc"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 0, 0)
            };
            c3Txt.Children.Add(_lblShrinkOpt3Title);
            c3Txt.Children.Add(_lblShrinkOpt3Desc);
            c3Dock.Children.Add(c3Txt);
            card3.Child = c3Dock;
            opts.Children.Add(card3);

            sv.Content = opts;
            dock.Children.Add(sv);

            _shrinkModalCard.Child = dock;
            backdrop.Children.Add(_shrinkModalCard);
            return backdrop;
        }

        internal void SetShrinkModalVisible(bool visible, bool animate) {
            if (_shrinkModalOverlay == null) return;
            if (visible) {
                if (IsHelpModalOpen) SetHelpModalVisible(false, false);
                if (IsSaveVaultModalOpen) SetSaveVaultModalVisible(false, false);
                _shrinkModalOverlay.Visibility = Visibility.Visible;
                if (animate && _uiAnimationsAllowed) {
                    _shrinkModalOverlay.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(1.0, 260));
                    _shrinkModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.0, 320));
                    _shrinkModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.0, 320));
                } else {
                    _shrinkModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                    _shrinkModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
                    _shrinkModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
                    _shrinkModalOverlay.Opacity = 1.0;
                    _shrinkModalScale.ScaleX = 1.0;
                    _shrinkModalScale.ScaleY = 1.0;
                }
            } else {
                _shrinkModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                _shrinkModalOverlay.Opacity = 0.0;
                _shrinkModalOverlay.Visibility = Visibility.Collapsed;
            }
        }

        // =========================================================================
        // Layer 3.7: Frosted External PC NGX Upscaler Modal (Zero-CLI Point-and-Click)
        // =========================================================================
        private Grid BuildExtNgxModalOverlay() {
            var backdrop = new Grid {
                Background = FreezeBrush(Color.FromArgb(198, 4, 4, 8)),
                Visibility = Visibility.Collapsed,
                Opacity = 0.0
            };
            backdrop.MouseLeftButtonDown += delegate(object s, MouseButtonEventArgs e) {
                if (e.OriginalSource == backdrop) {
                    SetExtNgxModalVisible(false, true);
                }
            };

            _extNgxModalScale = new ScaleTransform(0.94, 0.94);
            _extNgxModalCard = new Border {
                Width = 680,
                Height = 420,
                CornerRadius = new CornerRadius(20),
                Padding = new Thickness(24, 18, 24, 18),
                Background = CreateLinearBrush(Color.FromArgb(246, 21, 19, 29), Color.FromArgb(252, 9, 9, 14), 160),
                BorderBrush = FreezeBrush(Color.FromArgb(118, 192, 132, 252)),
                BorderThickness = new Thickness(1),
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _extNgxModalScale,
                Effect = new DropShadowEffect { Color = Colors.Black, BlurRadius = 48, ShadowDepth = 16, Opacity = 0.74 }
            };

            var dock = new DockPanel { LastChildFill = true };

            // Header
            var head = new DockPanel { Margin = new Thickness(0, 0, 0, 10) };
            _btnExtNgxModalClose = CreateGhostPillButton(LauncherStrings.T("help.close"), 28, 14);
            _btnExtNgxModalClose.Click += delegate { SetExtNgxModalVisible(false, true); };
            DockPanel.SetDock(_btnExtNgxModalClose, Dock.Right);
            head.Children.Add(_btnExtNgxModalClose);

            var titleStack = new StackPanel();
            _lblExtNgxModalTitle = new TextBlock {
                Text = LauncherStrings.T("modal.extngx.title"),
                FontSize = 15.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblExtNgxModalSubtitle = new TextBlock {
                Text = LauncherStrings.T("modal.extngx.subtitle"),
                FontSize = 11.0,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 12, 0)
            };
            titleStack.Children.Add(_lblExtNgxModalTitle);
            titleStack.Children.Add(_lblExtNgxModalSubtitle);
            head.Children.Add(titleStack);
            DockPanel.SetDock(head, Dock.Top);
            dock.Children.Add(head);

            // Status Banner
            _pnlExtNgxModalBanner = new Border {
                CornerRadius = new CornerRadius(10),
                Background = FreezeBrush(Color.FromArgb(156, 14, 14, 22)),
                BorderBrush = FreezeBrush(Color.FromArgb(64, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(12, 8, 12, 8),
                Margin = new Thickness(0, 0, 0, 12)
            };
            _lblExtNgxModalBanner = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.status_off"),
                FontSize = 11.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap
            };
            _pnlExtNgxModalBanner.Child = _lblExtNgxModalBanner;
            DockPanel.SetDock(_pnlExtNgxModalBanner, Dock.Top);
            dock.Children.Add(_pnlExtNgxModalBanner);

            // Footer Action Bar
            var foot = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(28, 245, 212, 148)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 12, 0, 0),
                Margin = new Thickness(0, 10, 0, 0)
            };
            var footRow = new DockPanel();
            _btnModalExtNgxImport = CreatePrimaryCtaButton(LauncherStrings.T("modal.extngx.btn_import"), false);
            _btnModalExtNgxImport.Height = 34;
            _btnModalExtNgxImport.Padding = new Thickness(18, 0, 18, 0);
            _btnModalExtNgxImport.FontSize = 12.0;
            _btnModalExtNgxImport.ToolTip = LauncherStrings.T("cfg.extngx.btn_import_tip");
            _btnModalExtNgxImport.Click += OnImportExtNgxClicked;
            DockPanel.SetDock(_btnModalExtNgxImport, Dock.Right);
            footRow.Children.Add(_btnModalExtNgxImport);

            var leftFoot = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            _btnModalExtNgxOpen = CreateObsidianRectButton(LauncherStrings.T("cfg.extngx.btn_open"), 31, 11.5);
            _btnModalExtNgxOpen.Padding = new Thickness(12, 0, 12, 0);
            _btnModalExtNgxOpen.Margin = new Thickness(0, 0, 8, 0);
            _btnModalExtNgxOpen.ToolTip = LauncherStrings.T("cfg.extngx.btn_open_tip");
            _btnModalExtNgxOpen.Click += OnOpenExtNgxDirClicked;

            _btnModalExtNgxRemove = CreateObsidianRectButton(LauncherStrings.T("cfg.extngx.btn_remove"), 31, 11.5);
            _btnModalExtNgxRemove.BorderBrush = FreezeBrush(Color.FromArgb(128, 248, 113, 113));
            _btnModalExtNgxRemove.Foreground = FreezeBrush(Color.FromRgb(254, 202, 202));
            _btnModalExtNgxRemove.Padding = new Thickness(12, 0, 12, 0);
            _btnModalExtNgxRemove.ToolTip = LauncherStrings.T("cfg.extngx.btn_remove_tip");
            _btnModalExtNgxRemove.Click += OnRemoveExtNgxClicked;

            leftFoot.Children.Add(_btnModalExtNgxOpen);
            leftFoot.Children.Add(_btnModalExtNgxRemove);
            footRow.Children.Add(leftFoot);
            foot.Child = footRow;
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            // Center Toggle Cards
            var cards = new StackPanel();

            var card1 = new Border {
                CornerRadius = new CornerRadius(11),
                Background = FreezeBrush(Color.FromArgb(148, 17, 17, 26)),
                BorderBrush = FreezeBrush(Color.FromArgb(46, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(14, 11, 14, 11),
                Margin = new Thickness(0, 0, 0, 10)
            };
            var c1Dock = new DockPanel();
            _chkModalExtNgxEnabled = CreateIosToggleSwitch(false);
            _chkModalExtNgxEnabled.Checked += OnModalExtNgxUiChanged;
            _chkModalExtNgxEnabled.Unchecked += OnModalExtNgxUiChanged;
            DockPanel.SetDock(_chkModalExtNgxEnabled, Dock.Right);
            c1Dock.Children.Add(_chkModalExtNgxEnabled);
            var c1Txt = new StackPanel { Margin = new Thickness(0, 0, 14, 0) };
            _lblModalExtNgxCard1Title = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.toggle_enable"),
                FontSize = 12.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblModalExtNgxCard1Desc = new TextBlock {
                Text = LauncherStrings.T("modal.extngx.card1_desc"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 0, 0)
            };
            c1Txt.Children.Add(_lblModalExtNgxCard1Title);
            c1Txt.Children.Add(_lblModalExtNgxCard1Desc);
            c1Dock.Children.Add(c1Txt);
            card1.Child = c1Dock;
            cards.Children.Add(card1);

            var card2 = new Border {
                CornerRadius = new CornerRadius(11),
                Background = FreezeBrush(Color.FromArgb(148, 17, 17, 26)),
                BorderBrush = FreezeBrush(Color.FromArgb(38, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(14, 11, 14, 11)
            };
            var c2Dock = new DockPanel();
            _chkModalExtNgxAutoSelect = CreateIosToggleSwitch(false);
            _chkModalExtNgxAutoSelect.IsEnabled = false;
            _chkModalExtNgxAutoSelect.Checked += OnModalExtNgxUiChanged;
            _chkModalExtNgxAutoSelect.Unchecked += OnModalExtNgxUiChanged;
            DockPanel.SetDock(_chkModalExtNgxAutoSelect, Dock.Right);
            c2Dock.Children.Add(_chkModalExtNgxAutoSelect);
            var c2Txt = new StackPanel { Margin = new Thickness(0, 0, 14, 0) };
            _lblModalExtNgxCard2Title = new TextBlock {
                Text = LauncherStrings.T("cfg.extngx.toggle_autoselect"),
                FontSize = 12.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1)
            };
            _lblModalExtNgxCard2Desc = new TextBlock {
                Text = LauncherStrings.T("modal.extngx.card2_desc"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 3, 0, 0)
            };
            c2Txt.Children.Add(_lblModalExtNgxCard2Title);
            c2Txt.Children.Add(_lblModalExtNgxCard2Desc);
            c2Dock.Children.Add(c2Txt);
            card2.Child = c2Dock;
            cards.Children.Add(card2);

            dock.Children.Add(cards);
            _extNgxModalCard.Child = dock;
            backdrop.Children.Add(_extNgxModalCard);
            return backdrop;
        }

        internal void SetExtNgxModalVisible(bool visible, bool animate) {
            if (_extNgxModalOverlay == null) return;
            if (visible) {
                if (IsHelpModalOpen) SetHelpModalVisible(false, false);
                if (IsSaveVaultModalOpen) SetSaveVaultModalVisible(false, false);
                if (IsShrinkModalOpen && !_shrinkRunning) SetShrinkModalVisible(false, false);
                _extNgxModalOverlay.Visibility = Visibility.Visible;
                if (animate && _uiAnimationsAllowed) {
                    _extNgxModalOverlay.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(1.0, 260));
                    _extNgxModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.0, 320));
                    _extNgxModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.0, 320));
                } else {
                    _extNgxModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                    _extNgxModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
                    _extNgxModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
                    _extNgxModalOverlay.Opacity = 1.0;
                    _extNgxModalScale.ScaleX = 1.0;
                    _extNgxModalScale.ScaleY = 1.0;
                }
            } else {
                _extNgxModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                _extNgxModalOverlay.Opacity = 0.0;
                _extNgxModalOverlay.Visibility = Visibility.Collapsed;
            }
        }

        private void ApplyShrinkScanToModalUi(ShrinkScanSummary scan, bool resetChecks) {
            if (scan == null || _shrinkModalOverlay == null) return;
            const double gb = (double)DiskSpaceBudgeter.GiB;
            if (resetChecks) {
                if (_chkShrinkRecomp != null) {
                    _chkShrinkRecomp.IsChecked = scan.HasRecompWork;
                    _chkShrinkRecomp.IsEnabled = scan.HasRecompWork && !_shrinkRunning;
                }
                if (_chkShrinkRoReuse != null) {
                    bool autoRo = scan.HasRoWork && (scan.HasActiveRoReuse || !string.IsNullOrEmpty(scan.DetectedSourceRoDir));
                    _chkShrinkRoReuse.IsChecked = autoRo;
                    _chkShrinkRoReuse.IsEnabled = scan.HasRoWork && !_shrinkRunning;
                }
                if (_chkShrinkL12 != null) {
                    _chkShrinkL12.IsChecked = false;
                }
                if (_txtShrinkSource != null && string.IsNullOrWhiteSpace(_txtShrinkSource.Text) && !string.IsNullOrEmpty(scan.DetectedSourceRoDir)) {
                    _txtShrinkSource.Text = scan.DetectedSourceRoDir;
                }
            }
            if (_lblShrinkOpt1Desc != null) {
                if (scan.HasRecompWork) {
                    _lblShrinkOpt1Desc.Text = LauncherStrings.F("modal.shrink.opt1_desc_fmt",
                        scan.G6rgV1Count, scan.TtpfZlibCount, (scan.G6rgEstSaveBytes + scan.TtpfEstSaveBytes) / gb);
                } else {
                    _lblShrinkOpt1Desc.Text = LauncherStrings.T("modal.shrink.opt1_done");
                }
            }
            if (_lblShrinkOpt2Desc != null) {
                if (scan.HasRoWork) {
                    _lblShrinkOpt2Desc.Text = LauncherStrings.F("modal.shrink.opt2_desc_fmt",
                        scan.Reused14LocalCount, scan.Reused14LocalBytes / gb,
                        scan.Overlaid6LocalCount, scan.Overlaid6EstSaveBytes / gb);
                } else {
                    _lblShrinkOpt2Desc.Text = LauncherStrings.T("modal.shrink.opt2_done");
                }
            }
            if (_lblShrinkOpt3Title != null) {
                double l12Est = scan.Overlaid6L12ExtraSaveBytes > 0 ? (scan.Overlaid6L12ExtraSaveBytes / gb) : 11.7;
                _lblShrinkOpt3Title.Text = LauncherStrings.F("modal.shrink.opt3_title", l12Est);
            }
            if (_btnShrinkRevert != null) {
                bool showRev = !_shrinkRunning && (scan.HasActiveRoReuse || (!string.IsNullOrEmpty(_buildDir) && HasActiveRoReuseManifestStatic(_buildDir)));
                _btnShrinkRevert.Visibility = showRev ? Visibility.Visible : Visibility.Collapsed;
                _btnShrinkRevert.IsEnabled = showRev && !_busy;
            }
            UpdateShrinkModalEstimatesOnly();
        }

        private void UpdateShrinkModalEstimatesOnly() {
            var scan = _lastShrinkScan;
            if (scan == null) return;
            const double gb = (double)DiskSpaceBudgeter.GiB;
            bool optRecomp = (_chkShrinkRecomp != null && _chkShrinkRecomp.IsChecked == true && scan.HasRecompWork);
            bool optRo = (_chkShrinkRoReuse != null && _chkShrinkRoReuse.IsChecked == true && scan.HasRoWork);
            if (_chkShrinkL12 != null) {
                bool canL12 = optRo && scan.Overlaid6LocalCount > 0 && !_shrinkRunning;
                _chkShrinkL12.IsEnabled = canL12;
                if (!canL12 && _chkShrinkL12.IsChecked == true) _chkShrinkL12.IsChecked = false;
            }
            bool optL12 = optRo && (_chkShrinkL12 != null && _chkShrinkL12.IsChecked == true && scan.Overlaid6LocalCount > 0);

            long estSave = 0;
            if (optRecomp) estSave += scan.G6rgEstSaveBytes + scan.TtpfEstSaveBytes;
            if (optRo) estSave += scan.Reused14LocalBytes + scan.Overlaid6EstSaveBytes;
            if (optL12) estSave += scan.Overlaid6L12ExtraSaveBytes;

            if (_lblShrinkSummary != null) {
                if (!scan.HasRecompWork && !scan.HasRoWork) {
                    _lblShrinkSummary.Text = LauncherStrings.F("modal.shrink.summary_none", scan.CurrentAssetsBytes / gb, Math.Max(0L, scan.VolumeFreeBytes) / gb);
                } else {
                    _lblShrinkSummary.Text = LauncherStrings.F("modal.shrink.summary_fmt", scan.CurrentAssetsBytes / gb, Math.Max(0L, scan.VolumeFreeBytes) / gb, estSave / gb);
                }
            }
            if (_btnShrinkStart != null) {
                bool canStart = !_shrinkRunning && !_busy && (optRecomp || optRo);
                _btnShrinkStart.IsEnabled = canStart;
                _btnShrinkStart.Content = estSave > 0
                    ? LauncherStrings.F("modal.shrink.btn_start_est", estSave / gb)
                    : LauncherStrings.T("modal.shrink.btn_start");
            }
            if (_lblShrinkHddWarn != null && _txtShrinkSource != null) {
                bool showHdd = false;
                string p = (_txtShrinkSource.Text ?? "").Trim();
                if (optRo && !string.IsNullOrEmpty(p) && Directory.Exists(p)) {
                    try {
                        string drvKind, drvDetail;
                        bool isHdd;
                        NativeWin32.ProbeDriveStorageKind(p, out drvKind, out isHdd, out drvDetail);
                        string root = System.IO.Path.GetPathRoot(p) ?? "";
                        bool isRem = false;
                        if (!string.IsNullOrEmpty(root)) {
                            try { isRem = (new DriveInfo(root).DriveType == DriveType.Removable); } catch { }
                        }
                        showHdd = isHdd || isRem;
                    } catch { }
                }
                _lblShrinkHddWarn.Visibility = showHdd ? Visibility.Visible : Visibility.Collapsed;
            }
        }

        private void SetShrinkModalRunningState(bool running, double frac, string statusText) {
            if (_shrinkModalOverlay == null) return;
            double clamped = Math.Max(0.0, Math.Min(1.0, frac));
            if (_shrinkProgFillCol != null && _shrinkProgRestCol != null) {
                _shrinkProgFillCol.Width = new GridLength(clamped, GridUnitType.Star);
                _shrinkProgRestCol.Width = new GridLength(Math.Max(0.0001, 1.0 - clamped), GridUnitType.Star);
            }
            if (_lblShrinkProgress != null) {
                _lblShrinkProgress.Text = !string.IsNullOrEmpty(statusText) ? statusText : LauncherStrings.T("modal.shrink.status_idle");
            }
            if (_btnShrinkModalClose != null) _btnShrinkModalClose.IsEnabled = !running;
            if (_btnShrinkStop != null) {
                _btnShrinkStop.Visibility = running ? Visibility.Visible : Visibility.Collapsed;
                _btnShrinkStop.IsEnabled = running && !_shrinkCancelRequested;
            }
            if (_btnShrinkStart != null) _btnShrinkStart.IsEnabled = !running;
            if (_btnShrinkBrowseSrc != null) _btnShrinkBrowseSrc.IsEnabled = !running;
            if (_txtShrinkSource != null) _txtShrinkSource.IsEnabled = !running;
            if (_chkShrinkRecomp != null) _chkShrinkRecomp.IsEnabled = !running && (_lastShrinkScan != null && _lastShrinkScan.HasRecompWork);
            if (_chkShrinkRoReuse != null) _chkShrinkRoReuse.IsEnabled = !running && (_lastShrinkScan != null && _lastShrinkScan.HasRoWork);
            if (_chkShrinkL12 != null) _chkShrinkL12.IsEnabled = !running && _chkShrinkRoReuse != null && _chkShrinkRoReuse.IsChecked == true;
            if (_btnShrinkRevert != null) _btnShrinkRevert.IsEnabled = !running;
        }

        private static string FormatSnapshotKindLabel(SaveSnapshotKind kind, out Color badgeColor) {
            switch (kind) {
                case SaveSnapshotKind.AutoExit:
                    badgeColor = Color.FromRgb(110, 231, 183);
                    return LauncherStrings.T("modal.vault.kind.auto_exit");
                case SaveSnapshotKind.AutoPreClean:
                    badgeColor = ColVioletBright;
                    return LauncherStrings.T("modal.vault.kind.auto_preclean");
                case SaveSnapshotKind.AutoPreRestore:
                    badgeColor = ColWarn;
                    return LauncherStrings.T("modal.vault.kind.auto_prerestore");
                default:
                    badgeColor = ColGoldBright;
                    return LauncherStrings.T("modal.vault.kind.manual");
            }
        }

        private UIElement BuildVaultSnapshotRowElement(SaveSnapshotInfo snap, string timeDisplayOverride = null) {
            Color kindCol;
            string kindLbl = FormatSnapshotKindLabel(snap.Kind, out kindCol);
            var row = new Grid();
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

            var pill = new Border {
                CornerRadius = new CornerRadius(6),
                Padding = new Thickness(7, 2, 7, 2),
                Margin = new Thickness(0, 0, 10, 0),
                VerticalAlignment = VerticalAlignment.Center,
                Background = FreezeBrush(Color.FromArgb(34, kindCol.R, kindCol.G, kindCol.B)),
                BorderBrush = FreezeBrush(Color.FromArgb(128, kindCol.R, kindCol.G, kindCol.B)),
                BorderThickness = new Thickness(1)
            };
            pill.Child = new TextBlock {
                Text = kindLbl,
                FontFamily = FontMono,
                FontSize = 9.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(kindCol)
            };
            Grid.SetColumn(pill, 0);
            row.Children.Add(pill);

            var mid = new StackPanel { VerticalAlignment = VerticalAlignment.Center };
            string timeText = !string.IsNullOrEmpty(timeDisplayOverride)
                ? timeDisplayOverride
                : snap.CreatedUtc.ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss", CultureInfo.InvariantCulture);
            mid.Children.Add(new TextBlock {
                Text = LauncherStrings.F("modal.vault.item_meta_fmt", timeText, snap.FileCount, SaveVault.FormatBytesHumanStatic(snap.TotalBytes)),
                FontSize = 12.0,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1),
                TextTrimming = TextTrimming.CharacterEllipsis
            });
            mid.Children.Add(new TextBlock {
                Text = snap.FileName,
                FontFamily = FontMono,
                FontSize = 10.0,
                Foreground = FreezeBrush(ColPlat3),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 2, 0, 0)
            });
            Grid.SetColumn(mid, 1);
            row.Children.Add(mid);

            if (!string.IsNullOrEmpty(snap.LauncherVersion)) {
                var verTb = new TextBlock {
                    Text = LauncherStrings.F("modal.vault.item_ver_fmt", snap.LauncherVersion),
                    FontFamily = FontMono,
                    FontSize = 10.0,
                    Foreground = FreezeBrush(ColPlat2),
                    VerticalAlignment = VerticalAlignment.Center,
                    Margin = new Thickness(10, 0, 0, 0)
                };
                Grid.SetColumn(verTb, 2);
                row.Children.Add(verTb);
            }
            return row;
        }

        private void PopulateSaveVaultModalList() {
            if (_lstVaultSnapshots == null) return;
            string vaultDir = SaveVault.ResolveVaultDirStatic();
            RefreshModalActiveSavePathHeader();
            _modalSnapshots.Clear();
            _lstVaultSnapshots.Items.Clear();
            List<SaveSnapshotInfo> snaps = SaveVault.ListSnapshotsStatic(vaultDir);
            for (int i = 0; i < snaps.Count; i++) {
                _modalSnapshots.Add(snaps[i]);
                _lstVaultSnapshots.Items.Add(BuildVaultSnapshotRowElement(snaps[i]));
            }
            bool empty = _modalSnapshots.Count == 0;
            if (_lblVaultModalEmpty != null) _lblVaultModalEmpty.Visibility = empty ? Visibility.Visible : Visibility.Collapsed;
            if (!empty) {
                _lstVaultSnapshots.SelectedIndex = 0;
            }
            if (_btnVaultRestoreSelected != null) {
                _btnVaultRestoreSelected.IsEnabled = !_busy && _outputValid && !empty;
            }
            if (_btnVaultExportUniversal != null) {
                int liveCnt = 0;
                long liveBytes = 0;
                if ((_outputValid && !string.IsNullOrEmpty(_buildDir)) || !string.IsNullOrWhiteSpace(_customSaveDir)) {
                    string cntDir, cntPfx;
                    GetActiveBackupSourceDir(out cntDir, out cntPfx);
                    SaveVault.CountLiveSavesFastStatic(cntDir, out liveCnt, out liveBytes);
                }
                _btnVaultExportUniversal.IsEnabled = !_busy && (!empty || liveCnt > 0);
            }
            PopulateDetectedOtherPortsInModal();
        }

        private void RefreshModalActiveSavePathHeader() {
            if (_lblVaultModalPath == null || !string.IsNullOrEmpty(_activeDemoMode)) return;
            bool isCustom = !string.IsNullOrWhiteSpace(_customSaveDir);
            string displayPath = isCustom
                ? _customSaveDir
                : (!string.IsNullOrEmpty(_buildDir)
                    ? System.IO.Path.Combine(_buildDir, "saves", "7952987A")
                    : SaveVault.ResolveVaultDirStatic());
            _lblVaultModalPath.Text = LauncherStrings.F(isCustom ? "modal.vault.path_shared_fmt" : "modal.vault.path_fmt", displayPath);
            if (_btnVaultResetSaveDir != null) {
                _btnVaultResetSaveDir.Visibility = isCustom ? Visibility.Visible : Visibility.Collapsed;
            }
            if (_btnVaultChooseSaveDir != null) {
                _btnVaultChooseSaveDir.IsEnabled = !_busy;
            }
        }

        private void PopulateDetectedOtherPortsInModal() {
            if (_pnlVaultDetectedOther == null || _cmbVaultDetectedOther == null) return;
            _modalDetectedOtherPorts.Clear();
            _cmbVaultDetectedOther.Items.Clear();
            if (!string.IsNullOrEmpty(_activeDemoMode)) {
                _pnlVaultDetectedOther.Visibility = Visibility.Collapsed;
                return;
            }
            try {
                List<DetectedExternalSaveSource> found = SaveVault.ScanOtherPortsSavesStatic(_outputDir);
                for (int i = 0; i < found.Count; i++) {
                    _modalDetectedOtherPorts.Add(found[i]);
                    _cmbVaultDetectedOther.Items.Add(LauncherStrings.F(
                        "modal.vault.detected_item_fmt",
                        found[i].PortLabel,
                        found[i].ContainerCount,
                        SaveVault.FormatBytesHumanStatic(found[i].TotalBytes),
                        found[i].SourcePath));
                }
                if (_modalDetectedOtherPorts.Count > 0) {
                    _cmbVaultDetectedOther.SelectedIndex = 0;
                    _pnlVaultDetectedOther.Visibility = Visibility.Visible;
                    if (_btnVaultImportDetected != null) {
                        _btnVaultImportDetected.IsEnabled = !_busy;
                    }
                } else {
                    _pnlVaultDetectedOther.Visibility = Visibility.Collapsed;
                }
            } catch {
                _pnlVaultDetectedOther.Visibility = Visibility.Collapsed;
            }
        }

        private SaveSnapshotInfo GetSelectedVaultSnapshotFromModal() {
            if (_lstVaultSnapshots == null) return null;
            int idx = _lstVaultSnapshots.SelectedIndex;
            if (idx < 0 || idx >= _modalSnapshots.Count) return null;
            return _modalSnapshots[idx];
        }

        internal void RefreshSaveVaultUi() {
            if (_lblVaultStatus == null || !string.IsNullOrEmpty(_activeDemoMode)) return;
            try {
                string vaultDir = SaveVault.ResolveVaultDirStatic();
                List<SaveSnapshotInfo> snaps = SaveVault.ListSnapshotsStatic(vaultDir);
                int vaultCnt = snaps.Count;
                string latestStr = vaultCnt > 0
                    ? snaps[0].CreatedUtc.ToLocalTime().ToString("MM-dd HH:mm", CultureInfo.InvariantCulture)
                    : "";

                if (_lblVaultCountBadge != null) {
                    _lblVaultCountBadge.Text = vaultCnt > 0
                        ? LauncherStrings.F("cfg.vault.badge_count", vaultCnt)
                        : LauncherStrings.T("cfg.vault.badge_empty");
                    _lblVaultCountBadge.Foreground = FreezeBrush(vaultCnt > 0 ? ColGoldBright : ColPlat3);
                }

                if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                    _lblVaultStatus.Text = LauncherStrings.T("cfg.vault.status_no_out");
                    _lblVaultStatus.Foreground = FreezeBrush(ColPlat3);
                    if (_pnlHomeSaveHint != null) _pnlHomeSaveHint.Visibility = Visibility.Collapsed;
                    return;
                }

                int liveCnt;
                long liveBytes;
                string cntDir, cntPfx;
                GetActiveBackupSourceDir(out cntDir, out cntPfx);
                SaveVault.CountLiveSavesFastStatic(cntDir, out liveCnt, out liveBytes);

                if (!string.IsNullOrWhiteSpace(_customSaveDir)) {
                    _lblVaultStatus.Text = LauncherStrings.F(
                        "cfg.vault.status_shared_fmt",
                        _customSaveDir,
                        liveCnt,
                        SaveVault.FormatBytesHumanStatic(liveBytes),
                        vaultCnt);
                    _lblVaultStatus.Foreground = FreezeBrush(ColGoldPale);
                } else if (liveCnt > 0) {
                    _lblVaultStatus.Text = LauncherStrings.F(
                        "cfg.vault.status_fmt",
                        liveCnt,
                        SaveVault.FormatBytesHumanStatic(liveBytes),
                        vaultCnt,
                        vaultCnt > 0 ? latestStr : "—");
                    _lblVaultStatus.Foreground = FreezeBrush(ColPlat2);
                } else if (vaultCnt > 0) {
                    _lblVaultStatus.Text = LauncherStrings.F("cfg.vault.status_no_live", vaultCnt);
                    _lblVaultStatus.Foreground = FreezeBrush(ColGoldBright);
                } else {
                    _lblVaultStatus.Text = LauncherStrings.T("cfg.vault.status_empty_both");
                    _lblVaultStatus.Foreground = FreezeBrush(ColPlat3);
                }

                if (_pnlHomeSaveHint != null) {
                    bool showHint = !_busy && _outputValid && liveCnt == 0 && vaultCnt > 0;
                    _pnlHomeSaveHint.Visibility = showHint ? Visibility.Visible : Visibility.Collapsed;
                    if (showHint && _lblHomeSaveHint != null) {
                        _lblHomeSaveHint.Text = LauncherStrings.F("home.vault.hint_fmt", vaultCnt, latestStr);
                    }
                }
            } catch { }
            RefreshModCompatUi();
        }

        internal void RefreshModCompatUi() {
            if (_lblModCompatStatus == null || !string.IsNullOrEmpty(_activeDemoMode)) return;
            try {
                if (!_outputValid || string.IsNullOrEmpty(_outputDir)) {
                    if (_lblModCountBadge != null) {
                        _lblModCountBadge.Text = LauncherStrings.T("cfg.mods.badge_empty");
                        _lblModCountBadge.Foreground = FreezeBrush(ColPlat3);
                    }
                    _lblModCompatStatus.Text = LauncherStrings.T("cfg.mods.status_no_out");
                    _lblModCompatStatus.Foreground = FreezeBrush(ColPlat3);
                    return;
                }
                string modsDir = System.IO.Path.Combine(_outputDir, "Mods");
                int modCnt = 0;
                if (Directory.Exists(modsDir)) {
                    string[] subDirs = Directory.GetDirectories(modsDir);
                    for (int i = 0; i < subDirs.Length; i++) {
                        string nm = System.IO.Path.GetFileName(subDirs[i]);
                        if (!string.IsNullOrEmpty(nm) && !nm.StartsWith("_", StringComparison.Ordinal)) {
                            modCnt++;
                        }
                    }
                }
                int cacheCnt = 0;
                string cacheDir = string.IsNullOrEmpty(_assetsDir) ? "" : System.IO.Path.Combine(_assetsDir, "_mod_ttpf_v2_cache");
                if (!string.IsNullOrEmpty(cacheDir) && Directory.Exists(cacheDir)) {
                    cacheCnt = Directory.GetFiles(cacheDir, "*.ttpf").Length;
                }
                if (_lblModCountBadge != null) {
                    _lblModCountBadge.Text = modCnt > 0
                        ? LauncherStrings.F("cfg.mods.badge_count", modCnt)
                        : LauncherStrings.T("cfg.mods.badge_empty");
                    _lblModCountBadge.Foreground = FreezeBrush(modCnt > 0 ? ColGoldBright : ColPlat3);
                }
                _lblModCompatStatus.Text = LauncherStrings.F("cfg.mods.status_fmt", modCnt, cacheCnt);
                _lblModCompatStatus.Foreground = FreezeBrush(modCnt > 0 ? ColPlat2 : ColPlat3);
                if (_btnRestoreVanillaAssets != null) {
                    _btnRestoreVanillaAssets.IsEnabled = !_busy && _outputValid && HasModAssetOverridesStatic(_assetsDir);
                }
            } catch { }
            RefreshExtNgxUi();
        }

        internal void RefreshExtNgxUi() {
            if (_lblExtNgxStatus == null || !string.IsNullOrEmpty(_activeDemoMode)) return;
            try {
                if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) {
                    if (_lblExtNgxBadge != null) {
                        _lblExtNgxBadge.Text = LauncherStrings.T("cfg.extngx.badge_off");
                        _lblExtNgxBadge.Foreground = FreezeBrush(ColPlat3);
                    }
                    _lblExtNgxStatus.Text = LauncherStrings.T("cfg.extngx.status_no_out");
                    _lblExtNgxStatus.Foreground = FreezeBrush(ColPlat3);
                    if (_btnRemoveExtNgx != null) _btnRemoveExtNgx.IsEnabled = false;
                    return;
                }
                string foundName;
                string foundLocation;
                bool hasPlugin = DetectExternalNgxPluginStatic(_assetsDir, out foundName, out foundLocation);
                bool hasNgxDirFiles = HasImportedExternalNgxFilesStatic(_assetsDir);

                if (_allowExternalNgx) {
                    if (hasPlugin) {
                        if (_lblExtNgxBadge != null) {
                            _lblExtNgxBadge.Text = LauncherStrings.F("cfg.extngx.badge_ready", foundName);
                            _lblExtNgxBadge.Foreground = FreezeBrush(ColEmeraldBright);
                        }
                        _lblExtNgxStatus.Text = LauncherStrings.F("cfg.extngx.status_ready", foundName, foundLocation);
                        _lblExtNgxStatus.Foreground = FreezeBrush(ColPlat2);
                    } else {
                        if (_lblExtNgxBadge != null) {
                            _lblExtNgxBadge.Text = LauncherStrings.T("cfg.extngx.badge_no_dll");
                            _lblExtNgxBadge.Foreground = FreezeBrush(ColGoldBright);
                        }
                        _lblExtNgxStatus.Text = LauncherStrings.T("cfg.extngx.status_on_missing");
                        _lblExtNgxStatus.Foreground = FreezeBrush(ColGoldBright);
                    }
                } else {
                    if (hasPlugin) {
                        if (_lblExtNgxBadge != null) {
                            _lblExtNgxBadge.Text = LauncherStrings.T("cfg.extngx.badge_found_off");
                            _lblExtNgxBadge.Foreground = FreezeBrush(ColGoldBright);
                        }
                        _lblExtNgxStatus.Text = LauncherStrings.F("cfg.extngx.status_found_off", foundName);
                        _lblExtNgxStatus.Foreground = FreezeBrush(ColPlat2);
                    } else {
                        if (_lblExtNgxBadge != null) {
                            _lblExtNgxBadge.Text = LauncherStrings.T("cfg.extngx.badge_off");
                            _lblExtNgxBadge.Foreground = FreezeBrush(ColPlat3);
                        }
                        _lblExtNgxStatus.Text = LauncherStrings.T("cfg.extngx.status_off");
                        _lblExtNgxStatus.Foreground = FreezeBrush(ColPlat3);
                    }
                }
                if (_lblExtNgxAutoSelectTitle != null) {
                    _lblExtNgxAutoSelectTitle.Foreground = FreezeBrush(_allowExternalNgx ? ColPlat2 : ColPlat3);
                }
                if (_chkExtNgxAutoSelect != null) {
                    _chkExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
                }
                if (_btnRemoveExtNgx != null) {
                    _btnRemoveExtNgx.IsEnabled = !_busy && _outputValid && hasNgxDirFiles;
                }
                SyncExtNgxModalFromState(hasPlugin, hasNgxDirFiles, foundName, foundLocation);
            } catch { }
        }

        private void SyncExtNgxModalFromState(bool hasPlugin, bool hasNgxDirFiles, string foundName, string foundLocation) {
            bool prev = _loadingKbmPrefs;
            _loadingKbmPrefs = true;
            try {
                if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsChecked = _allowExternalNgx;
                if (_chkExtNgxAutoSelect != null) {
                    _chkExtNgxAutoSelect.IsChecked = _allowExternalNgx && _autoSelectExternalNgx;
                    _chkExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
                }
                if (_chkModalExtNgxEnabled != null) {
                    _chkModalExtNgxEnabled.IsChecked = _allowExternalNgx;
                    _chkModalExtNgxEnabled.IsEnabled = !_busy;
                }
                if (_chkModalExtNgxAutoSelect != null) {
                    _chkModalExtNgxAutoSelect.IsChecked = _allowExternalNgx && _autoSelectExternalNgx;
                    _chkModalExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
                }
            } finally {
                _loadingKbmPrefs = prev;
            }
            if (_lblExtNgxModalBanner != null && _pnlExtNgxModalBanner != null) {
                if (_allowExternalNgx && hasPlugin) {
                    _lblExtNgxModalBanner.Text = LauncherStrings.F("cfg.extngx.status_ready", foundName, foundLocation);
                    _lblExtNgxModalBanner.Foreground = FreezeBrush(Color.FromRgb(167, 243, 208));
                    _pnlExtNgxModalBanner.Background = FreezeBrush(Color.FromArgb(168, 12, 34, 28));
                    _pnlExtNgxModalBanner.BorderBrush = FreezeBrush(Color.FromArgb(120, 52, 211, 153));
                } else if (_allowExternalNgx) {
                    _lblExtNgxModalBanner.Text = LauncherStrings.T("cfg.extngx.status_on_missing");
                    _lblExtNgxModalBanner.Foreground = FreezeBrush(ColGoldBright);
                    _pnlExtNgxModalBanner.Background = FreezeBrush(Color.FromArgb(156, 48, 28, 10));
                    _pnlExtNgxModalBanner.BorderBrush = FreezeBrush(Color.FromArgb(120, 245, 196, 81));
                } else if (hasPlugin) {
                    _lblExtNgxModalBanner.Text = LauncherStrings.F("cfg.extngx.status_found_off", foundName);
                    _lblExtNgxModalBanner.Foreground = FreezeBrush(ColGoldBright);
                    _pnlExtNgxModalBanner.Background = FreezeBrush(Color.FromArgb(156, 48, 28, 10));
                    _pnlExtNgxModalBanner.BorderBrush = FreezeBrush(Color.FromArgb(120, 245, 196, 81));
                } else {
                    _lblExtNgxModalBanner.Text = LauncherStrings.T("cfg.extngx.status_off");
                    _lblExtNgxModalBanner.Foreground = FreezeBrush(ColPlat2);
                    _pnlExtNgxModalBanner.Background = FreezeBrush(Color.FromArgb(156, 14, 14, 22));
                    _pnlExtNgxModalBanner.BorderBrush = FreezeBrush(Color.FromArgb(64, 245, 212, 148));
                }
            }
            if (_btnModalExtNgxImport != null) _btnModalExtNgxImport.IsEnabled = !_busy && _outputValid;
            if (_btnModalExtNgxOpen != null) _btnModalExtNgxOpen.IsEnabled = _outputValid;
            if (_btnModalExtNgxRemove != null) _btnModalExtNgxRemove.IsEnabled = !_busy && _outputValid && hasNgxDirFiles;
        }

        // =========================================================================
        // Cinema-Grade Heavy-Damped Animations & Pause Controller
        // =========================================================================
        private void BuildAmbientStoryboards() {
            // 1. 5.2-second synchronized cosmic idle breathing glow (30fps capped, auto-paused at 0% idle CPU when unfocused/minimized/in-game)
            _sbAmbientBreath = new Storyboard { RepeatBehavior = RepeatBehavior.Forever, AutoReverse = true };
            Timeline.SetDesiredFrameRate(_sbAmbientBreath, 30);
            var breathDur = new Duration(TimeSpan.FromSeconds(2.6));
            var sineEase = new SineEase { EasingMode = EasingMode.EaseInOut };

            // Outer gold->violet cosmic corona halo
            var opAnim = new DoubleAnimation(0.20, 0.72, breathDur) { EasingFunction = sineEase };
            Storyboard.SetTarget(opAnim, _coronaOuter);
            Storyboard.SetTargetProperty(opAnim, new PropertyPath(UIElement.OpacityProperty));
            _sbAmbientBreath.Children.Add(opAnim);

            var sxAnim = new DoubleAnimation(0.955, 1.095, breathDur) { EasingFunction = sineEase };
            Storyboard.SetTarget(sxAnim, _coronaOuter);
            Storyboard.SetTargetProperty(sxAnim, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleX)"));
            _sbAmbientBreath.Children.Add(sxAnim);

            var syAnim = new DoubleAnimation(0.955, 1.095, breathDur) { EasingFunction = sineEase };
            Storyboard.SetTarget(syAnim, _coronaOuter);
            Storyboard.SetTargetProperty(syAnim, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleY)"));
            _sbAmbientBreath.Children.Add(syAnim);

            // Fine inner halo ring pulse
            if (_fineGlow != null) {
                var fineOp = new DoubleAnimation(0.32, 0.96, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(fineOp, _fineGlow);
                Storyboard.SetTargetProperty(fineOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(fineOp);
            }

            // Left gold & right violet atmospheric backdrop glow swell
            if (_goldWashRect != null) {
                var gOp = new DoubleAnimation(0.55, 1.00, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(gOp, _goldWashRect);
                Storyboard.SetTargetProperty(gOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(gOp);
            }
            if (_violetWashRect != null) {
                var vOp = new DoubleAnimation(0.55, 1.00, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(vOp, _violetWashRect);
                Storyboard.SetTargetProperty(vOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(vOp);
            }

            // Dedicated concentric breathing aura framing the 196x196 center SNAP button
            if (_snapCenterBreathAura != null) {
                var auraOp = new DoubleAnimation(0.16, 0.86, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(auraOp, _snapCenterBreathAura);
                Storyboard.SetTargetProperty(auraOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(auraOp);

                var auraSx = new DoubleAnimation(0.975, 1.07, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(auraSx, _snapCenterBreathAura);
                Storyboard.SetTargetProperty(auraSx, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleX)"));
                _sbAmbientBreath.Children.Add(auraSx);

                var auraSy = new DoubleAnimation(0.975, 1.07, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(auraSy, _snapCenterBreathAura);
                Storyboard.SetTargetProperty(auraSy, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleY)"));
                _sbAmbientBreath.Children.Add(auraSy);
            }

            // Snapping gauntlet fingertip star-flare golden pulse
            if (_snapHandFlareGlow != null) {
                var flareOp = new DoubleAnimation(0.24, 0.98, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(flareOp, _snapHandFlareGlow);
                Storyboard.SetTargetProperty(flareOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(flareOp);

                var flareSx = new DoubleAnimation(0.80, 1.28, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(flareSx, _snapHandFlareGlow);
                Storyboard.SetTargetProperty(flareSx, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleX)"));
                _sbAmbientBreath.Children.Add(flareSx);

                var flareSy = new DoubleAnimation(0.80, 1.28, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(flareSy, _snapHandFlareGlow);
                Storyboard.SetTargetProperty(flareSy, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleY)"));
                _sbAmbientBreath.Children.Add(flareSy);
            }

            // Subtle idle pulse on center CTA subtitle
            if (_lblSnapCenterSub != null) {
                var subOp = new DoubleAnimation(0.70, 1.00, breathDur) { EasingFunction = sineEase };
                Storyboard.SetTarget(subOp, _lblSnapCenterSub);
                Storyboard.SetTargetProperty(subOp, new PropertyPath(UIElement.OpacityProperty));
                _sbAmbientBreath.Children.Add(subOp);
            }

            // 2. 28-second smooth specular gold->violet rim rotation
            _sbAmbientSpin = new Storyboard { RepeatBehavior = RepeatBehavior.Forever };
            Timeline.SetDesiredFrameRate(_sbAmbientSpin, 30);
            var spinAnim = new DoubleAnimation(0.0, 360.0, new Duration(TimeSpan.FromSeconds(28.0)));
            Storyboard.SetTarget(spinAnim, _rimEllipse);
            Storyboard.SetTargetProperty(spinAnim, new PropertyPath("(UIElement.RenderTransform).(RotateTransform.Angle)"));
            _sbAmbientSpin.Children.Add(spinAnim);

            // 3. High-visibility 0.65s pulsing amber-gold beacon for the default Native 4K resolution alert
            _sbResAlertPulse = new Storyboard { RepeatBehavior = RepeatBehavior.Forever, AutoReverse = true };
            Timeline.SetDesiredFrameRate(_sbResAlertPulse, 30);
            var alertDur = new Duration(TimeSpan.FromSeconds(0.65));
            var alertEase = new SineEase { EasingMode = EasingMode.EaseInOut };
            if (_home4kPulseBorder != null) {
                var borderPulse = new DoubleAnimation(0.22, 1.00, alertDur) { EasingFunction = alertEase };
                Storyboard.SetTarget(borderPulse, _home4kPulseBorder);
                Storyboard.SetTargetProperty(borderPulse, new PropertyPath(UIElement.OpacityProperty));
                _sbResAlertPulse.Children.Add(borderPulse);
            }
            if (_home4kBeaconDot != null) {
                var dotOp = new DoubleAnimation(0.32, 1.00, alertDur) { EasingFunction = alertEase };
                Storyboard.SetTarget(dotOp, _home4kBeaconDot);
                Storyboard.SetTargetProperty(dotOp, new PropertyPath(UIElement.OpacityProperty));
                _sbResAlertPulse.Children.Add(dotOp);

                var dotSx = new DoubleAnimation(0.86, 1.32, alertDur) { EasingFunction = alertEase };
                Storyboard.SetTarget(dotSx, _home4kBeaconDot);
                Storyboard.SetTargetProperty(dotSx, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleX)"));
                _sbResAlertPulse.Children.Add(dotSx);

                var dotSy = new DoubleAnimation(0.86, 1.32, alertDur) { EasingFunction = alertEase };
                Storyboard.SetTarget(dotSy, _home4kBeaconDot);
                Storyboard.SetTargetProperty(dotSy, new PropertyPath("(UIElement.RenderTransform).(ScaleTransform.ScaleY)"));
                _sbResAlertPulse.Children.Add(dotSy);
            }
            if (_pnlConfigRes4kPill != null) {
                var pillOp = new DoubleAnimation(0.58, 1.00, alertDur) { EasingFunction = alertEase };
                Storyboard.SetTarget(pillOp, _pnlConfigRes4kPill);
                Storyboard.SetTargetProperty(pillOp, new PropertyPath(UIElement.OpacityProperty));
                _sbResAlertPulse.Children.Add(pillOp);
            }
        }

        internal void SetWindowActiveForTest(bool active) {
            _isWindowActive = active;
            UpdateAmbientAnimationState();
        }

        internal void SetGameRunningState(bool running) {
            _isGameRunning = running;
            RunOnUi(UpdateAmbientAnimationState);
        }

        internal void UpdateAmbientAnimationState() {
            if (_sbAmbientBreath == null || _sbAmbientSpin == null || _isClosingOrClosed) return;
            bool isMin = (this.WindowState == WindowState.Minimized);
            bool shouldRun = ShouldRunAmbientAnimationStatic(_isWindowActive, isMin, _isGameRunning, _uiAnimationsAllowed);
            if (shouldRun) {
                if (!_ambientStarted) {
                    _sbAmbientBreath.Begin(this, true);
                    _sbAmbientSpin.Begin(this, true);
                    _ambientStarted = true;
                    _ambientPaused = false;
                } else if (_ambientPaused) {
                    _sbAmbientBreath.Resume(this);
                    _sbAmbientSpin.Resume(this);
                    _ambientPaused = false;
                }
            } else {
                if (_ambientStarted && !_ambientPaused) {
                    _sbAmbientBreath.Pause(this);
                    _sbAmbientSpin.Pause(this);
                    _ambientPaused = true;
                }
            }

            if (_sbResAlertPulse != null) {
                bool shouldPulseAlert = shouldRun && !_isConvertingVisualMode && IsHighRes4kWarningActiveStatic(_displayMode);
                if (shouldPulseAlert) {
                    if (!_resAlertPulseStarted) {
                        _sbResAlertPulse.Begin(this, true);
                        _resAlertPulseStarted = true;
                        _resAlertPulsePaused = false;
                    } else if (_resAlertPulsePaused) {
                        _sbResAlertPulse.Resume(this);
                        _resAlertPulsePaused = false;
                    }
                } else {
                    if (_resAlertPulseStarted && !_resAlertPulsePaused) {
                        _sbResAlertPulse.Pause(this);
                        _resAlertPulsePaused = true;
                    }
                }
            }
        }

        private static DoubleAnimationUsingKeyFrames MakeCinemaAnim(double toValue, int ms) {
            var anim = new DoubleAnimationUsingKeyFrames();
            anim.KeyFrames.Add(new SplineDoubleKeyFrame(toValue, KeyTime.FromTimeSpan(TimeSpan.FromMilliseconds(ms)), new KeySpline(0.16, 1.0, 0.30, 1.0)));
            return anim;
        }

        internal void SwitchTab(LauncherTab tab, bool animate) {
            _currentTab = tab;
            _logExpanded = (tab == LauncherTab.Log);
            if (_btnToggleLog != null) {
                _btnToggleLog.Content = LauncherStrings.T(_logExpanded ? "home.btn.collapse_log" : "home.btn.expand_log");
            }

            StyleSegButton(_btnNavHome, tab == LauncherTab.Home);
            StyleSegButton(_btnNavConfig, tab == LauncherTab.Config);
            StyleSegButton(_btnNavLog, tab == LauncherTab.Log);

            // Background Eclipse depth-of-field blur & subtle zoom when leaving Home Stage
            bool blurBg = (tab != LauncherTab.Home);
            double targetBlur = blurBg ? 22.0 : 0.0;
            double targetOp = blurBg ? 0.54 : 1.0;
            double targetScale = blurBg ? 1.05 : 1.0;

            if (animate && _uiAnimationsAllowed) {
                _eclipseBlur.BeginAnimation(BlurEffect.RadiusProperty, MakeCinemaAnim(targetBlur, 420));
                _eclipseLayer.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(targetOp, 420));
                _eclipseScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(targetScale, 460));
                _eclipseScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(targetScale, 460));
            } else {
                _eclipseBlur.BeginAnimation(BlurEffect.RadiusProperty, null);
                _eclipseLayer.BeginAnimation(UIElement.OpacityProperty, null);
                _eclipseScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
                _eclipseScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
                _eclipseBlur.Radius = targetBlur;
                _eclipseLayer.Opacity = targetOp;
                _eclipseScale.ScaleX = targetScale;
                _eclipseScale.ScaleY = targetScale;
            }

            SetViewVisible(_viewHome, tab == LauncherTab.Home, animate);
            SetViewVisible(_viewConfig, tab == LauncherTab.Config, animate);
            SetViewVisible(_viewLog, tab == LauncherTab.Log, animate);

            if (tab == LauncherTab.Log && _txtLog != null) {
                RefreshLogTextBoxDisplay();
                _txtLog.ScrollToEnd();
            }
        }

        private void SetViewVisible(Grid view, bool visible, bool animate) {
            if (view == null) return;
            if (visible) {
                view.Visibility = Visibility.Visible;
                if (animate && _uiAnimationsAllowed) {
                    view.Opacity = 0.0;
                    view.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(1.0, 320));
                } else {
                    view.BeginAnimation(UIElement.OpacityProperty, null);
                    view.Opacity = 1.0;
                }
            } else {
                view.BeginAnimation(UIElement.OpacityProperty, null);
                view.Opacity = 0.0;
                view.Visibility = Visibility.Collapsed;
            }
        }

        internal void SetHelpModalVisible(bool visible, bool animate) {
            if (_helpModalOverlay == null) return;
            if (visible) {
                if (IsSaveVaultModalOpen) SetSaveVaultModalVisible(false, false);
                if (IsShrinkModalOpen && !_shrinkRunning) SetShrinkModalVisible(false, false);
                _helpModalOverlay.Visibility = Visibility.Visible;
                if (animate && _uiAnimationsAllowed) {
                    _helpModalOverlay.BeginAnimation(UIElement.OpacityProperty, MakeCinemaAnim(1.0, 280));
                    _helpModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, MakeCinemaAnim(1.0, 340));
                    _helpModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, MakeCinemaAnim(1.0, 340));
                } else {
                    _helpModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                    _helpModalScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
                    _helpModalScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
                    _helpModalOverlay.Opacity = 1.0;
                    _helpModalScale.ScaleX = 1.0;
                    _helpModalScale.ScaleY = 1.0;
                }
            } else {
                _helpModalOverlay.BeginAnimation(UIElement.OpacityProperty, null);
                _helpModalOverlay.Opacity = 0.0;
                _helpModalOverlay.Visibility = Visibility.Collapsed;
            }
        }

        // =========================================================================
        // Visual State Synchronization Helpers
        // =========================================================================
        private void SetConvertingVisualMode(bool active) {
            _isConvertingVisualMode = active;
            if (_btnSnapCenter != null) {
                _btnSnapCenter.OpacityMask = null;
                _btnSnapCenter.Opacity = 1.0;
                _btnSnapCenter.Visibility = active ? Visibility.Collapsed : Visibility.Visible;
            }
            if (_snapCenterBreathAura != null) {
                _snapCenterBreathAura.Visibility = active ? Visibility.Collapsed : Visibility.Visible;
            }
            if (_lblSnapCenterTitle != null) _lblSnapCenterTitle.Visibility = Visibility.Visible;
            if (_lblSnapCenterSub != null) _lblSnapCenterSub.Visibility = Visibility.Visible;
            if (_titleHeroLarge != null) _titleHeroLarge.Visibility = Visibility.Collapsed;
            if (_titleHeroCompact != null) _titleHeroCompact.Visibility = active ? Visibility.Visible : Visibility.Collapsed;
            if (_pnlConvertingReadout != null) _pnlConvertingReadout.Visibility = active ? Visibility.Visible : Visibility.Collapsed;
            if (_lblHomeSubtitle != null) _lblHomeSubtitle.Visibility = active ? Visibility.Collapsed : Visibility.Visible;
            if (_telemetryStrip != null) _telemetryStrip.Visibility = active ? Visibility.Collapsed : Visibility.Visible;
            if (_pnlInlineLog != null) _pnlInlineLog.Visibility = active ? Visibility.Visible : Visibility.Collapsed;
            Refresh4kResolutionWarningUi();
        }

        private void Refresh4kResolutionWarningUi() {
            bool warn4k = IsHighRes4kWarningActiveStatic(_displayMode);
            int qw, qh;
            ComputeQuickNon4kTargetStatic(_deskWidth, _deskHeight, out qw, out qh);
            if (_pnlHome4kAlert != null) {
                _pnlHome4kAlert.Visibility = (warn4k && !_isConvertingVisualMode) ? Visibility.Visible : Visibility.Collapsed;
            }
            if (_lblHome4kTitle != null) {
                _lblHome4kTitle.Text = LauncherStrings.T("home.res4k.title");
            }
            if (_lblHome4kBody != null) {
                _lblHome4kBody.Text = LauncherStrings.F("home.res4k.body", _deskWidth, _deskHeight);
            }
            if (_btnHome4kQuickSwitch != null) {
                _btnHome4kQuickSwitch.Content = LauncherStrings.F("home.res4k.btn_quick", qw, qh);
                _btnHome4kQuickSwitch.IsEnabled = !_busy;
            }
            if (_btnHome4kChangeRes != null) {
                _btnHome4kChangeRes.Content = LauncherStrings.T("home.res4k.btn_config");
            }
            if (_pnlConfigRes4kPill != null) {
                _pnlConfigRes4kPill.Visibility = warn4k ? Visibility.Visible : Visibility.Collapsed;
            }
            if (_lblConfigRes4kPill != null) {
                _lblConfigRes4kPill.Text = LauncherStrings.T("cfg.disp.res4k_pill");
            }
            if (_pnlConfigResHighlight != null) {
                if (warn4k) {
                    _pnlConfigResHighlight.Background = FreezeBrush(Color.FromArgb(156, 66, 22, 8));
                    _pnlConfigResHighlight.BorderBrush = FreezeBrush(Color.FromArgb(228, 255, 190, 48));
                    _pnlConfigResHighlight.BorderThickness = new Thickness(1.4);
                    _pnlConfigResHighlight.Effect = new DropShadowEffect {
                        Color = Color.FromRgb(255, 168, 0),
                        BlurRadius = 16,
                        ShadowDepth = 0,
                        Opacity = 0.65
                    };
                } else {
                    _pnlConfigResHighlight.Background = Brushes.Transparent;
                    _pnlConfigResHighlight.BorderBrush = Brushes.Transparent;
                    _pnlConfigResHighlight.BorderThickness = new Thickness(0);
                    _pnlConfigResHighlight.Effect = null;
                }
            }
            if (_lblDisplayHint != null) {
                _lblDisplayHint.Foreground = FreezeBrush(warn4k ? Color.FromRgb(255, 222, 130) : ColPlat3);
            }
            if (_lblTelRes != null) {
                _lblTelRes.Foreground = FreezeBrush(warn4k ? Color.FromRgb(255, 214, 102) : ColPlat2);
                _lblTelRes.FontWeight = warn4k ? FontWeights.SemiBold : FontWeights.Normal;
            }
            UpdateAmbientAnimationState();
        }

        private void UpdateStepFilamentsUi(double[] stepProgressSnapshot, string[] activeLabelsSnapshot) {
            for (int s = 1; s <= TotalSteps; s++) {
                double frac = 0.0;
                if (stepProgressSnapshot != null && s < stepProgressSnapshot.Length) {
                    frac = Math.Max(0.0, Math.Min(1.0, stepProgressSnapshot[s]));
                }
                bool active = activeLabelsSnapshot != null && s < activeLabelsSnapshot.Length && !string.IsNullOrEmpty(activeLabelsSnapshot[s]);
                bool done = frac >= 0.999;

                ColumnDefinition cFill = _filFillCols[s];
                ColumnDefinition cRest = _filRestCols[s];
                TextBlock lbl = _filNames[s];
                TextBlock tag = _filTags[s];
                if (cFill == null || cRest == null || lbl == null || tag == null) continue;

                cFill.Width = new GridLength(frac, GridUnitType.Star);
                cRest.Width = new GridLength(Math.Max(0.0, 1.0 - frac), GridUnitType.Star);

                if (done) {
                    lbl.Foreground = FreezeBrush(Color.FromArgb(215, 252, 231, 174));
                    lbl.FontWeight = FontWeights.Normal;
                    tag.Text = "✓";
                    tag.Foreground = FreezeBrush(ColGoldBright);
                } else if (active || frac > 0.005) {
                    lbl.Foreground = FreezeBrush(ColGoldBright);
                    lbl.FontWeight = FontWeights.Bold;
                    tag.Text = string.Format(CultureInfo.InvariantCulture, "{0:F0}%", frac * 100.0);
                    tag.Foreground = FreezeBrush(ColVioletBright);
                } else {
                    lbl.Foreground = FreezeBrush(ColPlat3);
                    lbl.FontWeight = FontWeights.Normal;
                    tag.Text = "";
                }
            }
        }

        private void RefreshHomeTelemetryStrip() {
            if (_lblTelGpu == null) return;
            // GPU short summary
            if (_adapter == null) {
                _lblTelGpu.Text = LauncherStrings.T("home.tel.gpu_checking");
            } else if (!string.IsNullOrEmpty(_adapter.ProbeError)) {
                _lblTelGpu.Text = LauncherStrings.T("home.tel.gpu_err");
            } else {
                string shortGpu = ShortenGpuName(_adapter.Name);
                string vram = _adapter.VramMb > 0 ? string.Format(CultureInfo.InvariantCulture, " {0:F0}GB", _adapter.VramMb / 1024.0) : "";
                string wave = _adapter.Wave > 0 ? (" Wave" + _adapter.Wave) : "";
                _lblTelGpu.Text = shortGpu + vram + wave;
            }
            // CPU short summary
            if (_cpu == null || !_cpu.Parsed) {
                _lblTelCpu.Text = LauncherStrings.T("home.tel.cpu_unchecked");
            } else {
                string shortCpu = ShortenCpuName(string.IsNullOrEmpty(_cpu.Brand) ? _cpu.Vendor : _cpu.Brand);
                string prof = string.Equals(_cpu.Profile, "native-zen2", StringComparison.OrdinalIgnoreCase)
                    ? LauncherStrings.T("home.tel.cpu_zen2")
                    : LauncherStrings.T("home.tel.cpu_compat");
                _lblTelCpu.Text = shortCpu + prof;
            }
            // RAM short summary
            ulong tp, ap, tpf, apf;
            if (NativeWin32.ProbeSystemMemory(out tp, out ap, out tpf, out apf) && tp > 0) {
                _lblTelRam.Text = string.Format(CultureInfo.InvariantCulture, "{0:F0} GB RAM", tp / (1024.0 * 1024.0 * 1024.0));
            } else {
                _lblTelRam.Text = LauncherStrings.T("home.tel.ram_unchecked");
            }
            // Disk short summary
            if (!_outputValid || string.IsNullOrEmpty(_outputDir)) {
                _lblTelDisk.Text = LauncherStrings.T("home.tel.disk_unset");
            } else {
                try {
                    string rootP = System.IO.Path.GetPathRoot(_outputDir);
                    double freeGb = new DriveInfo(rootP).AvailableFreeSpace / (1024.0 * 1024.0 * 1024.0);
                    string k = (!string.IsNullOrEmpty(_targetDriveKind) && _targetDriveKind != "Unknown") ? (" " + _targetDriveKind) : "";
                    _lblTelDisk.Text = string.Format(CultureInfo.InvariantCulture, "{0}{1} {2:F1} GB", rootP, k, freeGb);
                } catch {
                    _lblTelDisk.Text = LauncherStrings.T("home.tel.disk_unchecked");
                }
            }
            // Resolution & KBM short summary (explicit WxH only, no auto)
            string canon;
            int rw, rh;
            string rerr;
            if (!TryParseDisplayModeStatic(_displayMode, out canon, out rw, out rh, out rerr)) {
                rw = DefaultDisplayWidth;
                rh = DefaultDisplayHeight;
            }
            bool isWin = rw < _deskWidth || rh < _deskHeight;
            _lblTelRes.Text = LauncherStrings.F("home.tel.res_fmt", rw, rh, LauncherStrings.T(isWin ? "home.tel.res_windowed" : "home.tel.res_borderless"));
            if (_lblDisplayModeBadge != null) _lblDisplayModeBadge.Text = LauncherStrings.T(isWin ? "cfg.disp.badge.windowed" : "cfg.disp.badge.borderless");
            _lblTelKbm.Text = LauncherStrings.F("home.tel.kbm_fmt", _mouseSensDegPerCount);
            Refresh4kResolutionWarningUi();

            // Overall hardware dot & Config summary badge
            int errs = 0, warns = 0, oks = 0;
            UiSemanticTone[] tones = new UiSemanticTone[] { _gpuTone, _cpuTone, _ramTone, _diskTone };
            for (int i = 0; i < tones.Length; i++) {
                if (tones[i] == UiSemanticTone.Error) errs++;
                else if (tones[i] == UiSemanticTone.Warning) warns++;
                else if (tones[i] == UiSemanticTone.Success) oks++;
            }
            Color dotCol = errs > 0 ? ColErr : (warns > 0 ? ColWarn : ColEmeraldBright);
            if (_telemetryDot != null) _telemetryDot.Fill = FreezeBrush(dotCol);
            if (_navHomeDot != null) _navHomeDot.Fill = FreezeBrush(_hasActiveError ? ColErr : dotCol);
            if (_lblHwSummaryBadge != null) {
                if (errs > 0) {
                    _lblHwSummaryBadge.Text = LauncherStrings.F("cfg.hw.summary.err", errs);
                    _lblHwSummaryBadge.Foreground = FreezeBrush(ColErr);
                } else if (warns > 0) {
                    _lblHwSummaryBadge.Text = LauncherStrings.F("cfg.hw.summary.warn", oks + warns, warns);
                    _lblHwSummaryBadge.Foreground = FreezeBrush(ColWarn);
                } else {
                    _lblHwSummaryBadge.Text = LauncherStrings.F("cfg.hw.summary.pass", oks);
                    _lblHwSummaryBadge.Foreground = FreezeBrush(ColEmeraldBright);
                }
            }
        }

        private static string ShortenGpuName(string name) {
            if (string.IsNullOrEmpty(name)) return LauncherStrings.T("gpu.unknown");
            string s = name.Replace("AMD Radeon ", "").Replace("NVIDIA GeForce ", "").Replace("(TM)", "").Replace("(R)", "").Trim();
            return s.Length > 18 ? s.Substring(0, 18) : s;
        }

        private static string ShortenCpuName(string name) {
            if (string.IsNullOrEmpty(name)) return LauncherStrings.T("cpu.unknown");
            string s = name.Replace("AMD Ryzen ", "Ryzen ").Replace("Intel(R) Core(TM) ", "").Replace(" Processor", "").Replace(" 8-Core", "").Replace(" 12-Core", "").Replace(" 16-Core", "").Trim();
            return s.Length > 16 ? s.Substring(0, 16) : s;
        }

        private void RefreshInlineLogPreview() {
            if (_lblInlineLog1 == null) return;
            string[] lines = _recentLogs.ToArray();
            int n = lines.Length;
            SetStyledInlineLogLine(_lblInlineLog1, n >= 3 ? lines[n - 3] : "");
            SetStyledInlineLogLine(_lblInlineLog2, n >= 2 ? lines[n - 2] : "");
            SetStyledInlineLogLine(_lblInlineLog3, n >= 1 ? lines[n - 1] : "");
        }

        private static void SetStyledInlineLogLine(TextBlock tb, string line) {
            if (tb == null) return;
            tb.Inlines.Clear();
            if (string.IsNullOrEmpty(line)) return;
            int idx = 0;
            // Highlight leading timestamp [HH:mm:ss] in muted titanium
            if (line.Length >= 10 && line[0] == '[' && line[9] == ']') {
                tb.Inlines.Add(new System.Windows.Documents.Run(line.Substring(0, 10)) {
                    Foreground = FreezeBrush(ColPlat3)
                });
                idx = 10;
                if (idx < line.Length && line[idx] == ' ') {
                    tb.Inlines.Add(new System.Windows.Documents.Run(" "));
                    idx++;
                }
            }
            // Highlight stage tag [STEP 1] / [DAG] / [RPF9] / [ERR]
            if (idx < line.Length && line[idx] == '[') {
                int close = line.IndexOf(']', idx + 1);
                if (close > idx && close - idx <= 20) {
                    string tag = line.Substring(idx, close - idx + 1);
                    bool isErr = tag.IndexOf("ERR", StringComparison.OrdinalIgnoreCase) >= 0;
                    tb.Inlines.Add(new System.Windows.Documents.Run(tag) {
                        Foreground = FreezeBrush(isErr ? ColErr : ColEmeraldBright),
                        FontWeight = FontWeights.SemiBold
                    });
                    idx = close + 1;
                }
            }
            if (idx < line.Length) {
                tb.Inlines.Add(new System.Windows.Documents.Run(line.Substring(idx)) {
                    Foreground = FreezeBrush(Color.FromArgb(232, 236, 231, 224))
                });
            }
        }

        private void RefreshLogTextBoxDisplay() {
            if (_txtLog == null) return;
            string[] arr = _recentLogs.ToArray();
            if (_logCompactTail && arr.Length > 12) {
                string[] tail = new string[12];
                Array.Copy(arr, arr.Length - 12, tail, 0, 12);
                _txtLog.Text = string.Join(Environment.NewLine, tail);
            } else {
                _txtLog.Text = string.Join(Environment.NewLine, arr);
            }
            if (_lblLogPathHeader != null) {
                string p = !string.IsNullOrEmpty(_launcherLogPath) ? _launcherLogPath : LauncherStrings.T("log.default_path");
                _lblLogPathHeader.Text = "LIVE TELEMETRY // " + p;
            }
            _txtLog.ScrollToEnd();
        }

        private void StylePrimaryActionButtons(bool convertEnabled, bool playReady, bool allDone, bool busy) {
            if (_btnConvert == null || _btnPlay == null) return;
            UpdateSnapCenterButtonVisual(convertEnabled, playReady, allDone, busy);
            if (busy) {
                ApplyButtonPalette(_btnConvert,
                    FreezeBrush(Color.FromArgb(204, 24, 21, 32)),
                    FreezeBrush(Color.FromArgb(115, 245, 196, 81)),
                    FreezeBrush(ColGoldPale), false);
                ApplyButtonPalette(_btnPlay,
                    FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                    FreezeBrush(Color.FromArgb(40, 245, 212, 148)),
                    FreezeBrush(Color.FromArgb(95, 245, 212, 148)), false);
                return;
            }
            if (playReady) {
                // Hero flips to Brushed Champagne-Platinum "▶ 开始游戏"!
                ApplyButtonPalette(_btnPlay,
                    CreateLinearBrush(Color.FromRgb(255, 243, 212), Color.FromRgb(226, 189, 108), 90),
                    FreezeBrush(Color.FromRgb(255, 249, 232)),
                    FreezeBrush(Color.FromRgb(12, 10, 8)), true);
                if (convertEnabled) {
                    ApplyButtonPalette(_btnConvert,
                        CreateLinearBrush(Color.FromRgb(158, 112, 36), Color.FromRgb(88, 59, 16), 90),
                        FreezeBrush(Color.FromArgb(145, 252, 231, 174)),
                        FreezeBrush(Color.FromRgb(255, 248, 232)), false);
                } else {
                    ApplyButtonPalette(_btnConvert,
                        FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                        FreezeBrush(Color.FromArgb(40, 245, 212, 148)),
                        FreezeBrush(Color.FromArgb(135, 245, 212, 148)), false);
                }
            } else {
                // Primary is Forged Obsidian-Gold "开始转译" / "继续转译"
                if (convertEnabled) {
                    ApplyButtonPalette(_btnConvert,
                        CreateLinearBrush(Color.FromRgb(166, 118, 38), Color.FromRgb(92, 62, 18), 90),
                        FreezeBrush(Color.FromArgb(155, 252, 231, 174)),
                        FreezeBrush(Color.FromRgb(255, 250, 238)), true);
                } else {
                    ApplyButtonPalette(_btnConvert,
                        FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                        FreezeBrush(Color.FromArgb(38, 245, 212, 148)),
                        FreezeBrush(Color.FromArgb(95, 245, 212, 148)), false);
                }
                ApplyButtonPalette(_btnPlay,
                    FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                    FreezeBrush(Color.FromArgb(38, 245, 212, 148)),
                    FreezeBrush(Color.FromArgb(92, 245, 212, 148)), false);
            }
        }

        private void UpdateTopUpdatePillVisual(UpdateUiStateKind kind, UiSemanticTone tone, bool showApplyBtn) {
            _hasStagedUpdateVisual = showApplyBtn;
            if (_btnTopUpdatePill == null) return;
            if (showApplyBtn) {
                string ver = "";
                lock (_updateStateLock) {
                    if (_stagedManifest != null) ver = _stagedManifest.Version ?? "";
                }
                if (string.IsNullOrEmpty(ver)) ver = _stagedVersionVisual;
                _btnTopUpdatePill.Content = string.IsNullOrEmpty(ver)
                    ? LauncherStrings.T("top.upd.restart")
                    : LauncherStrings.F("top.upd.restart_ver", ver);
                _btnTopUpdatePill.Background = FreezeBrush(Color.FromArgb(172, 66, 46, 16));
                _btnTopUpdatePill.BorderBrush = FreezeBrush(Color.FromArgb(145, 245, 196, 81));
                _btnTopUpdatePill.Foreground = FreezeBrush(ColGoldPale);
            } else {
                string shortText;
                switch (kind) {
                    case UpdateUiStateKind.Checking:
                        shortText = LauncherStrings.T("top.upd.checking");
                        break;
                    case UpdateUiStateKind.Downloading:
                        shortText = LauncherStrings.T("top.upd.downloading");
                        break;
                    case UpdateUiStateKind.Verifying:
                        shortText = LauncherStrings.T("top.upd.verifying");
                        break;
                    case UpdateUiStateKind.OfflineOrFailed:
                    case UpdateUiStateKind.ManifestInvalid:
                    case UpdateUiStateKind.Error:
                        shortText = LauncherStrings.T("top.upd.offline");
                        break;
                    case UpdateUiStateKind.DevOrOlder:
                        shortText = LauncherStrings.F("top.upd.version", _version);
                        break;
                    case UpdateUiStateKind.UpToDate:
                    case UpdateUiStateKind.RelaunchManual:
                        shortText = LauncherStrings.T("top.upd.uptodate");
                        break;
                    case UpdateUiStateKind.Idle:
                    default:
                        shortText = LauncherStrings.T("cfg.upd.check");
                        break;
                }
                _btnTopUpdatePill.Content = shortText;
                _btnTopUpdatePill.Background = FreezeBrush(Color.FromArgb(158, 16, 15, 24));
                _btnTopUpdatePill.BorderBrush = FreezeBrush(Color.FromArgb(42, 245, 212, 148));
                _btnTopUpdatePill.Foreground = FreezeBrush(tone == UiSemanticTone.Success ? ColGoldPale : ColPlat2);
            }
        }

        private void RefreshUpdateStatusTextFromState() {
            if (_lblUpdateStatus == null) return;
            string msg;
            switch (_lastUpdateUiKind) {
                case UpdateUiStateKind.Checking:
                    msg = LauncherStrings.T("upd.ui.checking");
                    break;
                case UpdateUiStateKind.UpToDate:
                    msg = LauncherStrings.F("upd.ui.uptodate", _version);
                    break;
                case UpdateUiStateKind.DevOrOlder:
                    msg = LauncherStrings.F("upd.ui.ver_reason", _version, _lastUpdateUiDetail);
                    break;
                case UpdateUiStateKind.Downloading:
                    msg = LauncherStrings.F("upd.ui.downloading", _version, _lastUpdateUiTargetVer, _lastUpdateUiPct);
                    break;
                case UpdateUiStateKind.Verifying:
                    msg = LauncherStrings.F("upd.ui.verifying", _lastUpdateUiTargetVer);
                    break;
                case UpdateUiStateKind.ReadyToApply:
                    msg = LauncherStrings.F("upd.ui.ready", _version, _lastUpdateUiTargetVer);
                    break;
                case UpdateUiStateKind.OfflineOrFailed:
                    msg = _lastUpdateUiManual
                        ? LauncherStrings.F("upd.ui.check_fail_manual", _lastUpdateUiDetail)
                        : LauncherStrings.F("upd.ui.check_fail_auto", _version);
                    break;
                case UpdateUiStateKind.ManifestInvalid:
                    msg = _lastUpdateUiManual
                        ? LauncherStrings.F("upd.ui.manifest_fail_manual", _lastUpdateUiDetail)
                        : LauncherStrings.F("upd.ui.manifest_fail_auto", _version);
                    break;
                case UpdateUiStateKind.Error:
                    msg = string.IsNullOrEmpty(_lastUpdateUiDetail)
                        ? LauncherStrings.T("upd.ui.no_staged")
                        : LauncherStrings.F("upd.ui.failed", _lastUpdateUiDetail);
                    break;
                case UpdateUiStateKind.RelaunchManual:
                    msg = LauncherStrings.T("upd.ui.relaunch_manual");
                    break;
                case UpdateUiStateKind.Idle:
                default:
                    msg = LauncherStrings.F("cfg.upd.disabled_ver", _version);
                    break;
            }
            _lblUpdateStatus.Text = msg;
            _lblUpdateStatus.Foreground = FreezeBrush(ToneToColor(_lastUpdateUiTone));
            UpdateTopUpdatePillVisual(_lastUpdateUiKind, _lastUpdateUiTone, _hasStagedUpdateVisual);
        }

        // =========================================================================
        // Live Language Switching (Zero Restart)
        // =========================================================================
        private void OnLanguageToggleClicked(object sender, EventArgs e) {
            LauncherLanguagePref nextPref = LauncherStrings.IsEnglish
                ? LauncherLanguagePref.ZhCn
                : LauncherLanguagePref.EnUs;
            SetLanguagePreference(nextPref, true);
        }

        private void OnLanguageComboChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs || _isApplyingLanguage || _cmbLanguage == null) return;
            int idx = _cmbLanguage.SelectedIndex;
            if (idx < 0 || idx > 2) return;
            SetLanguagePreference((LauncherLanguagePref)idx, true);
        }

        private void SetLanguagePreference(LauncherLanguagePref pref, bool persist) {
            _languagePref = pref;
            LauncherLanguage eff = LauncherStrings.ResolveEffectiveLanguage(pref, _systemUiCultureForResolve ?? CultureInfo.CurrentUICulture);
            LauncherStrings.Current = eff;
            if (persist) {
                SaveLauncherPrefs();
                AppendLog(LauncherStrings.F("log.lang.changed", LauncherStrings.FormatLanguagePref(pref), eff == LauncherLanguage.EnUs ? "en" : "zh"));
            }
            ApplyLanguageToUi();
        }

        internal void ApplyLanguageToUi() {
            if (_rootGrid == null) return;
            _isApplyingLanguage = true;
            bool prevLoading = _loadingKbmPrefs;
            _loadingKbmPrefs = true;
            try {
                // Window font & title
                this.FontFamily = LauncherStrings.IsEnglish ? FontUiEn : FontUiZh;
                this.Title = LauncherStrings.F("win.title", _version);
                if (_lblWinTitle != null) _lblWinTitle.Text = LauncherStrings.F("win.title", _version);

                // Top bar nav & pills
                if (_lblNavHome != null) _lblNavHome.Text = LauncherStrings.T("nav.home");
                if (_lblNavConfig != null) _lblNavConfig.Text = LauncherStrings.T("nav.config");
                if (_lblNavLog != null) _lblNavLog.Text = LauncherStrings.T("nav.log");
                if (_btnHelpInfo != null) _btnHelpInfo.Content = LauncherStrings.T("top.help");
                if (_btnLangToggle != null) {
                    _btnLangToggle.Content = LauncherStrings.T("top.lang.btn");
                    _btnLangToggle.ToolTip = LauncherStrings.T("top.lang.tooltip");
                }
                if (_btnMin != null) _btnMin.ToolTip = LauncherStrings.T("top.min.tooltip");
                if (_btnClose != null) _btnClose.ToolTip = LauncherStrings.T("top.close.tooltip");

                // Home stage static elements & filaments
                if (_btnSnapCenter != null) _btnSnapCenter.ToolTip = LauncherStrings.T("home.snap.tooltip");
                if (_btnErrFix != null) _btnErrFix.Content = LauncherStrings.T("home.err.fix_btn");
                if (_telemetryStrip != null) _telemetryStrip.ToolTip = LauncherStrings.T("home.tel.tooltip");
                for (int s = 1; s <= TotalSteps; s++) {
                    if (_filNames[s] != null) _filNames[s].Text = GetFilamentShortName(s);
                }
                if (_btnHomeSaves != null) {
                    _btnHomeSaves.Content = LauncherStrings.T("home.btn.saves");
                    _btnHomeSaves.ToolTip = LauncherStrings.T("home.btn.saves_tip");
                }
                if (_btnHomeShrink != null) {
                    _btnHomeShrink.Content = LauncherStrings.T("home.btn.shrink");
                    _btnHomeShrink.ToolTip = LauncherStrings.T("home.btn.shrink_tip");
                }
                if (_btnExportLogs != null) {
                    _btnExportLogs.Content = LauncherStrings.T("home.btn.export_logs");
                    _btnExportLogs.ToolTip = LauncherStrings.T("home.btn.export_logs_tip");
                }
                if (_btnExportRepro != null) {
                    _btnExportRepro.Content = LauncherStrings.T("home.btn.export_repro");
                    _btnExportRepro.ToolTip = LauncherStrings.T("home.btn.export_repro_tip");
                }
                if (_btnToggleLog != null) _btnToggleLog.Content = LauncherStrings.T(_logExpanded ? "home.btn.collapse_log" : "home.btn.expand_log");

                // Config page static elements & combo items
                if (_lblKickerPaths != null) _lblKickerPaths.Text = LauncherStrings.T("cfg.kicker.paths");
                if (_lblSourceTitle != null) _lblSourceTitle.Text = LauncherStrings.T("cfg.source.title");
                if (_lblSourceTag != null) _lblSourceTag.Text = LauncherStrings.T("cfg.source.tag");
                if (_btnBrowse != null) _btnBrowse.Content = LauncherStrings.T("cfg.browse");
                if (_lblOutputTitle != null) _lblOutputTitle.Text = LauncherStrings.T("cfg.output.title");
                if (_btnBrowseOutput != null) _btnBrowseOutput.Content = LauncherStrings.T("cfg.browse");
                if (_lblOutputFootHint != null) _lblOutputFootHint.Text = LauncherStrings.T("cfg.output.foot_hint");

                if (_lblKickerCtrl != null) _lblKickerCtrl.Text = LauncherStrings.T("cfg.kicker.ctrl");
                if (_lblDisplayTitle != null) _lblDisplayTitle.Text = LauncherStrings.T("cfg.disp.title");
                if (_cmbDisplayMode != null && _cmbDisplayMode.Items.Count >= 6) {
                    int prevDispIdx = _cmbDisplayMode.SelectedIndex;
                    _cmbDisplayMode.Items[5] = LauncherStrings.T("cfg.disp.item.custom");
                    _cmbDisplayMode.SelectedIndex = prevDispIdx;
                }
                if (_btnApplyCustomRes != null) _btnApplyCustomRes.Content = LauncherStrings.T("cfg.disp.apply");
                if (_lblDisplayHint != null) {
                    _lblDisplayHint.Foreground = FreezeBrush(IsHighRes4kWarningActiveStatic(_displayMode) ? Color.FromRgb(255, 222, 130) : ColPlat3);
                    _lblDisplayHint.Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight);
                }
                Refresh4kResolutionWarningUi();

                if (_lblKbmTitle != null) _lblKbmTitle.Text = LauncherStrings.T("cfg.kbm.title");
                if (_lblKbmCoexist != null) _lblKbmCoexist.Text = LauncherStrings.T("cfg.kbm.coexist");
                if (_lblMouseSensTitle != null) _lblMouseSensTitle.Text = LauncherStrings.T("cfg.kbm.sens");
                if (_lblMouseSensUnit != null) _lblMouseSensUnit.Text = LauncherStrings.T("cfg.kbm.unit");
                if (_lblInvertYTitle != null) _lblInvertYTitle.Text = LauncherStrings.T("cfg.kbm.inverty");
                if (_lblF9ReproTitle != null) {
                    _lblF9ReproTitle.Text = LauncherStrings.T("cfg.f9.repro");
                    _lblF9ReproTitle.ToolTip = LauncherStrings.T("cfg.f9.repro_tip");
                }
                if (_chkF9Repro != null) _chkF9Repro.ToolTip = LauncherStrings.T("cfg.f9.repro_tip");
                if (_lblF9IncludeSaveTitle != null) {
                    _lblF9IncludeSaveTitle.Text = LauncherStrings.T("cfg.f9.include_save");
                    _lblF9IncludeSaveTitle.ToolTip = LauncherStrings.T("cfg.f9.include_save_tip");
                }
                if (_chkF9IncludeSave != null) _chkF9IncludeSave.ToolTip = LauncherStrings.T("cfg.f9.include_save_tip");
                if (_lblSpaceSavingTitle != null) {
                    _lblSpaceSavingTitle.Text = LauncherStrings.T("cfg.disk.space_saving");
                    _lblSpaceSavingTitle.ToolTip = LauncherStrings.T("cfg.disk.space_saving_tip");
                }
                if (_chkSpaceSaving != null) {
                    _chkSpaceSaving.ToolTip = LauncherStrings.T("cfg.disk.space_saving_tip");
                }
                if (_lblRoReuseTitle != null) {
                    _lblRoReuseTitle.Text = LauncherStrings.T("cfg.disk.ro_reuse");
                    _lblRoReuseTitle.ToolTip = LauncherStrings.T("cfg.disk.ro_reuse_tip");
                }
                if (_chkRoReuse != null) {
                    _chkRoReuse.ToolTip = LauncherStrings.T("cfg.disk.ro_reuse_tip");
                }
                if (_btnShrinkDisk != null) {
                    _btnShrinkDisk.Content = LauncherStrings.T("cfg.disk.shrink_btn");
                    _btnShrinkDisk.ToolTip = LauncherStrings.T("cfg.disk.shrink_tip");
                }
                if (_btnRoRevert != null) {
                    _btnRoRevert.Content = LauncherStrings.T("cfg.disk.ro_revert_btn");
                    _btnRoRevert.ToolTip = LauncherStrings.T("cfg.disk.ro_revert_tip");
                }

                if (_lblLangTitle != null) _lblLangTitle.Text = LauncherStrings.T("cfg.lang.title");
                if (_cmbLanguage != null && _cmbLanguage.Items.Count >= 3) {
                    _cmbLanguage.Items[0] = LauncherStrings.T("cfg.lang.auto");
                    _cmbLanguage.Items[1] = LauncherStrings.T("cfg.lang.zh");
                    _cmbLanguage.Items[2] = LauncherStrings.T("cfg.lang.en");
                    _cmbLanguage.SelectedIndex = (int)_languagePref;
                }
                if (_lblCrashDiagTitle != null) {
                    _lblCrashDiagTitle.Text = LauncherStrings.T("cfg.diag.crash_mode");
                    _lblCrashDiagTitle.ToolTip = LauncherStrings.T("cfg.diag.crash_mode_tip");
                    _lblCrashDiagTitle.Foreground = FreezeBrush(_crashDiagMode ? ColGoldBright : ColPlat2);
                }
                if (_chkCrashDiagMode != null) {
                    _chkCrashDiagMode.ToolTip = LauncherStrings.T("cfg.diag.crash_mode_tip");
                }

                if (_lblAutoUpdateTitle != null) _lblAutoUpdateTitle.Text = LauncherStrings.T("cfg.upd.auto");
                if (_btnCheckUpdate != null) _btnCheckUpdate.Content = LauncherStrings.T("cfg.upd.check");
                if (_btnApplyUpdate != null) _btnApplyUpdate.Content = LauncherStrings.T("cfg.upd.apply");

                if (_lblKickerHw != null) _lblKickerHw.Text = LauncherStrings.T("cfg.kicker.hw");
                if (_lblHwKeyGpu != null) _lblHwKeyGpu.Text = LauncherStrings.T("cfg.hw.gpu_key");
                if (_lblHwKeyCpu != null) _lblHwKeyCpu.Text = LauncherStrings.T("cfg.hw.cpu_key");
                if (_lblHwKeyRam != null) _lblHwKeyRam.Text = LauncherStrings.T("cfg.hw.ram_key");
                if (_lblHwKeyDisk != null) _lblHwKeyDisk.Text = LauncherStrings.T("cfg.hw.disk_key");
                if (_lblKickerVault != null) _lblKickerVault.Text = LauncherStrings.T("cfg.kicker.vault");
                if (_btnBackupSaves != null) {
                    _btnBackupSaves.Content = LauncherStrings.T("cfg.vault.btn_backup");
                    _btnBackupSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_backup_tip");
                }
                if (_btnRestoreSaves != null) {
                    _btnRestoreSaves.Content = LauncherStrings.T("cfg.vault.btn_restore");
                    _btnRestoreSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_restore_tip");
                }
                if (_btnExportSaves != null) {
                    _btnExportSaves.Content = LauncherStrings.T("cfg.vault.btn_export");
                    _btnExportSaves.ToolTip = LauncherStrings.T("cfg.vault.btn_export_tip");
                }
                if (_btnOpenVault != null) {
                    _btnOpenVault.Content = LauncherStrings.T("cfg.vault.btn_open");
                    _btnOpenVault.ToolTip = LauncherStrings.T("cfg.vault.btn_open_tip");
                }
                if (_lblAutoBackupSavesTitle != null) {
                    _lblAutoBackupSavesTitle.Text = LauncherStrings.T("cfg.vault.auto_exit");
                    _lblAutoBackupSavesTitle.ToolTip = LauncherStrings.T("cfg.vault.auto_exit_tip");
                }
                if (_chkAutoBackupSaves != null) {
                    _chkAutoBackupSaves.ToolTip = LauncherStrings.T("cfg.vault.auto_exit_tip");
                }
                if (_lblKickerMods != null) _lblKickerMods.Text = LauncherStrings.T("cfg.kicker.mods");
                if (_btnImportModZip != null) {
                    _btnImportModZip.Content = LauncherStrings.T("cfg.mods.btn_import");
                    _btnImportModZip.ToolTip = LauncherStrings.T("cfg.mods.btn_import_tip");
                }
                if (_btnCookMods != null) {
                    _btnCookMods.Content = LauncherStrings.T("cfg.mods.btn_cook");
                    _btnCookMods.ToolTip = LauncherStrings.T("cfg.mods.btn_cook_tip");
                }
                if (_btnOpenModsDir != null) {
                    _btnOpenModsDir.Content = LauncherStrings.T("cfg.mods.btn_open");
                    _btnOpenModsDir.ToolTip = LauncherStrings.T("cfg.mods.btn_open_tip");
                }
                if (_btnRestoreVanillaAssets != null) {
                    _btnRestoreVanillaAssets.Content = LauncherStrings.T("cfg.mods.btn_restore");
                    _btnRestoreVanillaAssets.ToolTip = LauncherStrings.T("cfg.mods.btn_restore_tip");
                }
                if (_lblKickerExtNgx != null) _lblKickerExtNgx.Text = LauncherStrings.T("cfg.kicker.extngx");
                if (_lblExtNgxEnabledTitle != null) {
                    _lblExtNgxEnabledTitle.Text = LauncherStrings.T("cfg.extngx.toggle_enable");
                    _lblExtNgxEnabledTitle.ToolTip = LauncherStrings.T("cfg.extngx.toggle_enable_tip");
                }
                if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.ToolTip = LauncherStrings.T("cfg.extngx.toggle_enable_tip");
                if (_lblExtNgxAutoSelectTitle != null) {
                    _lblExtNgxAutoSelectTitle.Text = LauncherStrings.T("cfg.extngx.toggle_autoselect");
                    _lblExtNgxAutoSelectTitle.ToolTip = LauncherStrings.T("cfg.extngx.toggle_autoselect_tip");
                }
                if (_chkExtNgxAutoSelect != null) _chkExtNgxAutoSelect.ToolTip = LauncherStrings.T("cfg.extngx.toggle_autoselect_tip");
                if (_btnImportExtNgx != null) {
                    _btnImportExtNgx.Content = LauncherStrings.T("cfg.extngx.btn_import");
                    _btnImportExtNgx.ToolTip = LauncherStrings.T("cfg.extngx.btn_import_tip");
                }
                if (_btnOpenExtNgxDir != null) {
                    _btnOpenExtNgxDir.Content = LauncherStrings.T("cfg.extngx.btn_open");
                    _btnOpenExtNgxDir.ToolTip = LauncherStrings.T("cfg.extngx.btn_open_tip");
                }
                if (_btnRemoveExtNgx != null) {
                    _btnRemoveExtNgx.Content = LauncherStrings.T("cfg.extngx.btn_remove");
                    _btnRemoveExtNgx.ToolTip = LauncherStrings.T("cfg.extngx.btn_remove_tip");
                }
                if (_btnConfigExtNgx != null) {
                    _btnConfigExtNgx.Content = LauncherStrings.T("cfg.foot.extngx_btn");
                    _btnConfigExtNgx.ToolTip = LauncherStrings.T("cfg.foot.extngx_tip");
                }
                if (_btnExtNgxModalClose != null) _btnExtNgxModalClose.Content = LauncherStrings.T("help.close");
                if (_lblExtNgxModalTitle != null) _lblExtNgxModalTitle.Text = LauncherStrings.T("modal.extngx.title");
                if (_lblExtNgxModalSubtitle != null) _lblExtNgxModalSubtitle.Text = LauncherStrings.T("modal.extngx.subtitle");
                if (_lblExtNgxModalBanner != null && !string.IsNullOrEmpty(_activeDemoMode)) {
                    _lblExtNgxModalBanner.Text = LauncherStrings.T("cfg.extngx.status_off");
                }
                if (_lblExtNgxStatus != null && !string.IsNullOrEmpty(_activeDemoMode)) {
                    _lblExtNgxStatus.Text = LauncherStrings.T("cfg.extngx.status_off");
                }
                if (_lblExtNgxBadge != null && !string.IsNullOrEmpty(_activeDemoMode)) {
                    _lblExtNgxBadge.Text = LauncherStrings.T("cfg.extngx.badge_off");
                }
                if (_lblModalExtNgxCard1Title != null) _lblModalExtNgxCard1Title.Text = LauncherStrings.T("cfg.extngx.toggle_enable");
                if (_lblModalExtNgxCard1Desc != null) _lblModalExtNgxCard1Desc.Text = LauncherStrings.T("modal.extngx.card1_desc");
                if (_lblModalExtNgxCard2Title != null) _lblModalExtNgxCard2Title.Text = LauncherStrings.T("cfg.extngx.toggle_autoselect");
                if (_lblModalExtNgxCard2Desc != null) _lblModalExtNgxCard2Desc.Text = LauncherStrings.T("modal.extngx.card2_desc");
                if (_btnModalExtNgxImport != null) {
                    _btnModalExtNgxImport.Content = LauncherStrings.T("modal.extngx.btn_import");
                    _btnModalExtNgxImport.ToolTip = LauncherStrings.T("cfg.extngx.btn_import_tip");
                }
                if (_btnModalExtNgxOpen != null) {
                    _btnModalExtNgxOpen.Content = LauncherStrings.T("cfg.extngx.btn_open");
                    _btnModalExtNgxOpen.ToolTip = LauncherStrings.T("cfg.extngx.btn_open_tip");
                }
                if (_btnModalExtNgxRemove != null) {
                    _btnModalExtNgxRemove.Content = LauncherStrings.T("cfg.extngx.btn_remove");
                    _btnModalExtNgxRemove.ToolTip = LauncherStrings.T("cfg.extngx.btn_remove_tip");
                }
                RefreshModCompatUi();
                if (_btnHomeRestoreSaves != null) _btnHomeRestoreSaves.Content = LauncherStrings.T("home.vault.restore_btn");
                if (_btnVaultModalClose != null) _btnVaultModalClose.Content = LauncherStrings.T("help.close");
                if (_lblVaultModalTitle != null) _lblVaultModalTitle.Text = LauncherStrings.T("modal.vault.title");
                if (_lblVaultModalSubtitle != null) _lblVaultModalSubtitle.Text = LauncherStrings.T("modal.vault.subtitle");
                if (_lblVaultModalEmpty != null) _lblVaultModalEmpty.Text = LauncherStrings.T("modal.vault.empty");
                if (_btnVaultChooseSaveDir != null) _btnVaultChooseSaveDir.Content = LauncherStrings.T("modal.vault.btn_choose_dir");
                if (_btnVaultResetSaveDir != null) _btnVaultResetSaveDir.Content = LauncherStrings.T("modal.vault.btn_reset_dir");
                if (_lblVaultDetectedHdr != null) _lblVaultDetectedHdr.Text = LauncherStrings.T("modal.vault.detected_hdr");
                if (_btnVaultImportDetected != null) _btnVaultImportDetected.Content = LauncherStrings.T("modal.vault.btn_import_detected");
                if (_btnVaultImportFolder != null) _btnVaultImportFolder.Content = LauncherStrings.T("modal.vault.btn_import_folder");
                if (_btnVaultImportZip != null) _btnVaultImportZip.Content = LauncherStrings.T("modal.vault.btn_import_zip");
                if (_btnVaultExportUniversal != null) _btnVaultExportUniversal.Content = LauncherStrings.T("modal.vault.btn_export");
                if (_btnVaultModalOpen != null) _btnVaultModalOpen.Content = LauncherStrings.T("modal.vault.btn_open");
                if (_btnVaultRestoreSelected != null) _btnVaultRestoreSelected.Content = LauncherStrings.T("modal.vault.btn_restore");
                if (string.IsNullOrEmpty(_activeDemoMode) && _lblVaultModalPath != null) {
                    RefreshModalActiveSavePathHeader();
                }
                if (_btnShrinkModalClose != null) _btnShrinkModalClose.Content = LauncherStrings.T("help.close");
                if (_lblShrinkModalTitle != null) _lblShrinkModalTitle.Text = LauncherStrings.T("modal.shrink.title");
                if (_lblShrinkModalSubtitle != null) _lblShrinkModalSubtitle.Text = LauncherStrings.T("modal.shrink.subtitle");
                if (_lblShrinkSafetyBanner != null) _lblShrinkSafetyBanner.Text = LauncherStrings.T("modal.shrink.safety_banner");
                if (_lblShrinkOpt1Title != null) _lblShrinkOpt1Title.Text = LauncherStrings.T("modal.shrink.opt1_title");
                if (_lblShrinkOpt2Title != null) _lblShrinkOpt2Title.Text = LauncherStrings.T("modal.shrink.opt2_title");
                if (_lblShrinkSrcLbl != null) _lblShrinkSrcLbl.Text = LauncherStrings.T("modal.shrink.opt2_src_lbl");
                if (_txtShrinkSource != null) _txtShrinkSource.ToolTip = LauncherStrings.T("modal.shrink.opt2_src_hint");
                if (_btnShrinkBrowseSrc != null) _btnShrinkBrowseSrc.Content = LauncherStrings.T("modal.shrink.opt2_src_browse");
                if (_lblShrinkHddWarn != null) _lblShrinkHddWarn.Text = LauncherStrings.T("modal.shrink.opt2_hdd_warn");
                if (_lblShrinkOpt3Desc != null) _lblShrinkOpt3Desc.Text = LauncherStrings.T("modal.shrink.opt3_desc");
                if (_btnShrinkStop != null) _btnShrinkStop.Content = LauncherStrings.T("modal.shrink.btn_stop");
                if (_btnShrinkRevert != null) _btnShrinkRevert.Content = LauncherStrings.T("modal.shrink.btn_revert");
                if (!_shrinkRunning && _lblShrinkProgress != null) _lblShrinkProgress.Text = LauncherStrings.T("modal.shrink.status_idle");
                if (_lastShrinkScan != null) {
                    ApplyShrinkScanToModalUi(_lastShrinkScan, false);
                } else {
                    if (_lblShrinkSummary != null) _lblShrinkSummary.Text = LauncherStrings.F("modal.shrink.summary_fmt", 0.0, 0.0, 0.0);
                    if (_lblShrinkOpt1Desc != null) _lblShrinkOpt1Desc.Text = LauncherStrings.T("modal.shrink.opt1_done");
                    if (_lblShrinkOpt2Desc != null) _lblShrinkOpt2Desc.Text = LauncherStrings.T("modal.shrink.opt2_done");
                    if (_lblShrinkOpt3Title != null) _lblShrinkOpt3Title.Text = LauncherStrings.F("modal.shrink.opt3_title", 11.7);
                    if (_btnShrinkStart != null) _btnShrinkStart.Content = LauncherStrings.T("modal.shrink.btn_start");
                }
                if (_lblConfigFootHint != null) _lblConfigFootHint.Text = LauncherStrings.T("cfg.foot.saved");
                if (_btnConfigBack != null) _btnConfigBack.Content = LauncherStrings.T("cfg.foot.back");

                // Log view static elements
                if (_btnLogFoldToggle != null) _btnLogFoldToggle.Content = LauncherStrings.T(_logCompactTail ? "log.btn.full" : "log.btn.compact");
                if (_btnLogExport != null) {
                    _btnLogExport.Content = LauncherStrings.T("home.btn.export_logs");
                    _btnLogExport.ToolTip = LauncherStrings.T("home.btn.export_logs_tip");
                }
                if (_btnLogExportRepro != null) {
                    _btnLogExportRepro.Content = LauncherStrings.T("home.btn.export_repro");
                    _btnLogExportRepro.ToolTip = LauncherStrings.T("home.btn.export_repro_tip");
                }
                if (_btnLogBack != null) _btnLogBack.Content = LauncherStrings.T("cfg.foot.back");
                if (_lblLogPathHeader != null) {
                    string p = !string.IsNullOrEmpty(_launcherLogPath) ? _launcherLogPath : LauncherStrings.T("log.default_path");
                    _lblLogPathHeader.Text = "LIVE TELEMETRY // " + p;
                }
                if (_lblLogFooterStatus != null && !_busy && string.IsNullOrEmpty(_activeDemoMode)) {
                    _lblLogFooterStatus.Text = LauncherStrings.T("log.footer.ready");
                }

                // Help modal overlay
                if (_btnHelpClose != null) _btnHelpClose.Content = LauncherStrings.T("help.close");
                if (_lblHelpTitle != null) _lblHelpTitle.Text = LauncherStrings.F("help.title", _version);
                if (_lblHelpSubtitle != null) _lblHelpSubtitle.Text = LauncherStrings.T("help.subtitle");
                if (_lblHelpFooter != null) _lblHelpFooter.Text = LauncherStrings.T("help.footer");
                if (_lblHelpKickerReq != null) _lblHelpKickerReq.Text = LauncherStrings.T("help.kicker.req");
                if (_lblHelpKickerKbm != null) _lblHelpKickerKbm.Text = LauncherStrings.T("help.kicker.kbm");
                string[] reqKeyIds = new string[] { "os", "cpu", "gpu", "vram", "ram", "disk" };
                for (int i = 0; i < reqKeyIds.Length; i++) {
                    if (_helpReqKeys[i] != null) _helpReqKeys[i].Text = LauncherStrings.T("help.req." + reqKeyIds[i] + ".k");
                    if (_helpReqVals[i] != null) _helpReqVals[i].Text = LauncherStrings.T("help.req." + reqKeyIds[i] + ".v");
                }
                string[] kbmIds = new string[] { "wasd", "shift_space", "mouse", "efr", "qcv", "escp", "altenter", "f9", "f10", "altf4" };
                for (int i = 0; i < kbmIds.Length; i++) {
                    if (_helpKbmDescs[i] != null) _helpKbmDescs[i].Text = LauncherStrings.T("help.kbm." + kbmIds[i]);
                }
                if (_helpKeyCapLmb != null) _helpKeyCapLmb.Text = LauncherStrings.T("help.kbm.lmb_key");
                if (_helpKeyCapRmb != null) _helpKeyCapRmb.Text = LauncherStrings.T("help.kbm.rmb_key");

                // Re-render dynamic hardware / validation / update / demo state in the new language
                if (!string.IsNullOrEmpty(_activeDemoMode)) {
                    LauncherTab savedTab = _currentTab;
                    bool savedHelp = IsHelpModalOpen;
                    bool savedVault = IsSaveVaultModalOpen;
                    bool savedShrink = IsShrinkModalOpen;
                    InjectDemoUiStateForVerification(_activeDemoMode);
                    SwitchTab(savedTab, false);
                    if (savedHelp) SetHelpModalVisible(true, false);
                    if (savedVault) SetSaveVaultModalVisible(true, false);
                    if (savedShrink) SetShrinkModalVisible(true, false);
                } else {
                    if (_adapter != null) UpdateGpuLabel();
                    else {
                        if (_lblGpuTitle != null) _lblGpuTitle.Text = LauncherStrings.T("cfg.hw.checking");
                        if (_lblGpuInfo != null) _lblGpuInfo.Text = LauncherStrings.T("cfg.hw.gpu_init");
                    }
                    if (_cpu != null) UpdateCpuLabel();
                    else {
                        if (_lblCpuTitle != null) _lblCpuTitle.Text = LauncherStrings.T("cfg.hw.checking");
                        if (_lblCpuInfo != null) _lblCpuInfo.Text = LauncherStrings.T("cfg.hw.cpu_init");
                    }
                    RefreshRamDisplayFromCache();
                    if (_txtOutput != null) ValidateOutputFolder();
                    if (_txtSource != null) ValidateSourceFolder();
                    RefreshUpdateStatusTextFromState();
                    RefreshUiState();
                    if (IsSaveVaultModalOpen) PopulateSaveVaultModalList();
                    if (_busy && _isGameRunning) {
                        if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.game_running");
                        if (_lblStepStatus != null) _lblStepStatus.Text = LauncherStrings.T("home.subtitle.game_running");
                    }
                }
            } finally {
                _loadingKbmPrefs = prevLoading;
                _isApplyingLanguage = false;
            }
        }

        private bool ShowF9ReproExportDialog(
            List<F9MarkCandidate> candidates,
            out F9MarkCandidate chosen,
            out bool includeSave)
        {
            chosen = null;
            includeSave = false;
            if (candidates == null || candidates.Count == 0) return false;

            var dlg = new Window {
                Title = LauncherStrings.T("msg.export_repro.title"),
                Width = 600,
                SizeToContent = SizeToContent.Height,
                MinHeight = 380,
                MaxHeight = 560,
                WindowStartupLocation = WindowStartupLocation.CenterOwner,
                Owner = this,
                ResizeMode = ResizeMode.NoResize,
                Background = FreezeBrush(Color.FromRgb(10, 16, 14)),
                Foreground = FreezeBrush(ColPlat1),
                FontFamily = LauncherStrings.Current == LauncherLanguage.EnUs ? FontUiEn : FontUiZh
            };

            var root = new DockPanel { Margin = new Thickness(18), LastChildFill = true };

            var btnRow = new StackPanel {
                Orientation = Orientation.Horizontal,
                HorizontalAlignment = HorizontalAlignment.Right,
                Margin = new Thickness(0, 14, 0, 0)
            };
            var btnCancel = CreateGhostPillButton(LauncherStrings.T("msg.export_repro.btn_cancel"), 30, 11.5);
            btnCancel.Margin = new Thickness(0, 0, 8, 0);
            btnCancel.Click += delegate { dlg.DialogResult = false; dlg.Close(); };

            var btnOk = CreateObsidianRectButton(LauncherStrings.T("msg.export_repro.btn_export"), 30, 11.5);
            btnOk.Background = CreateLinearBrush(ColEmeraldMid, ColEmeraldDeep, 90);
            btnOk.BorderBrush = FreezeBrush(Color.FromArgb(140, 130, 245, 198));
            btnOk.Foreground = FreezeBrush(Colors.White);
            btnOk.Click += delegate { dlg.DialogResult = true; dlg.Close(); };

            btnRow.Children.Add(btnCancel);
            btnRow.Children.Add(btnOk);
            DockPanel.SetDock(btnRow, Dock.Bottom);
            root.Children.Add(btnRow);

            var body = new StackPanel();
            body.Children.Add(new TextBlock {
                Text = LauncherStrings.T("msg.export_repro.desc"),
                FontSize = 12,
                Foreground = FreezeBrush(ColPlat1),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 0, 0, 10)
            });
            body.Children.Add(new TextBlock {
                Text = LauncherStrings.T("msg.export_repro.select_label"),
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat2),
                Margin = new Thickness(0, 0, 0, 5)
            });

            var cmb = CreateObsidianComboBox();
            cmb.Height = 30;
            cmb.FontSize = 11.5;
            foreach (var c in candidates) {
                cmb.Items.Add(c.DisplayLabel);
            }
            cmb.SelectedIndex = 0;
            body.Children.Add(cmb);

            var lblSessionNote = new TextBlock {
                FontSize = 11,
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 8, 0, 0)
            };
            body.Children.Add(lblSessionNote);

            // Secondary save snapshot checkbox — checked by default when save snapshot exists!
            var chkSave = new CheckBox {
                IsChecked = true,
                Foreground = FreezeBrush(ColPlat1),
                FontSize = 11.5,
                Margin = new Thickness(0, 12, 0, 0),
                Content = new TextBlock {
                    Text = LauncherStrings.T("msg.export_repro.chk_save"),
                    Foreground = FreezeBrush(ColPlat1),
                    TextWrapping = TextWrapping.Wrap,
                    FontSize = 11.5
                }
            };
            Action syncSelectionUi = delegate {
                int idx = cmb.SelectedIndex;
                F9MarkCandidate sel = (idx >= 0 && idx < candidates.Count) ? candidates[idx] : null;
                bool hasSav = sel != null && sel.HasSaveSnapshot;
                chkSave.IsChecked = hasSav;
                chkSave.IsEnabled = hasSav;
                var tb = chkSave.Content as TextBlock;
                if (tb != null) {
                    tb.Text = LauncherStrings.T(hasSav ? "msg.export_repro.chk_save" : "msg.export_repro.chk_save_unavail");
                    tb.Foreground = FreezeBrush(hasSav ? ColPlat1 : ColPlat3);
                }
                if (sel != null) {
                    if (sel.IsFromLatestSession) {
                        lblSessionNote.Text = LauncherStrings.F("msg.export_repro.session_latest_note", sel.SessionTimeDisplay);
                        lblSessionNote.Foreground = FreezeBrush(ColPlat2);
                    } else {
                        lblSessionNote.Text = LauncherStrings.F("msg.export_repro.session_mismatch_note", sel.SessionTimeDisplay, sel.SessionName);
                        lblSessionNote.Foreground = FreezeBrush(Color.FromRgb(245, 206, 128));
                    }
                }
            };
            cmb.SelectionChanged += delegate { syncSelectionUi(); };
            syncSelectionUi();
            body.Children.Add(chkSave);

            body.Children.Add(new TextBlock {
                Text = LauncherStrings.T("msg.export_repro.privacy_note"),
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat3),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 12, 0, 0)
            });

            root.Children.Add(body);
            dlg.Content = root;

            if (dlg.ShowDialog() == true && cmb.SelectedIndex >= 0 && cmb.SelectedIndex < candidates.Count) {
                chosen = candidates[cmb.SelectedIndex];
                includeSave = chosen.HasSaveSnapshot && (chkSave.IsChecked == true);
                return true;
            }
            return false;
        }

        // =========================================================================
        // Reusable WPF Direction H Obsidian Control Builders
        // =========================================================================
        private Border CreateObsidianGlassCard(double radius, Thickness padding) {
            var outer = new Border {
                CornerRadius = new CornerRadius(radius),
                BorderBrush = FreezeBrush(Color.FromArgb(44, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Background = CreateLinearBrush(Color.FromArgb(178, 22, 20, 31), Color.FromArgb(208, 10, 10, 16), 160),
                ClipToBounds = true,
                Effect = new DropShadowEffect { Color = Colors.Black, BlurRadius = 36, ShadowDepth = 12, Opacity = 0.60 }
            };

            var host = new Grid();
            // Subtle cursor-tracked warm gold specular sheen overlay
            var sheenBrush = new RadialGradientBrush {
                RadiusX = 0.32,
                RadiusY = 0.60,
                Center = new Point(-1, -1),
                GradientOrigin = new Point(-1, -1)
            };
            sheenBrush.GradientStops.Add(new GradientStop(Color.FromArgb(32, 252, 231, 174), 0.0));
            sheenBrush.GradientStops.Add(new GradientStop(Color.FromArgb(0, 252, 231, 174), 1.0));
            var sheenRect = new Rectangle { Fill = sheenBrush, IsHitTestVisible = false, Opacity = 0.0 };
            host.Children.Add(sheenRect);

            // Top 1px inner champagne-gold specular highlight rim with faded edges
            var specGrad = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(1, 0) };
            specGrad.GradientStops.Add(new GradientStop(Color.FromArgb(0, 255, 240, 200), 0.0));
            specGrad.GradientStops.Add(new GradientStop(Color.FromArgb(84, 255, 240, 200), 0.14));
            specGrad.GradientStops.Add(new GradientStop(Color.FromArgb(84, 212, 168, 255), 0.86));
            specGrad.GradientStops.Add(new GradientStop(Color.FromArgb(0, 212, 168, 255), 1.0));
            specGrad.Freeze();
            var topSpec = new Border {
                Height = 1,
                VerticalAlignment = VerticalAlignment.Top,
                Margin = new Thickness(radius * 0.6, 0, radius * 0.6, 0),
                Background = specGrad,
                IsHitTestVisible = false
            };
            host.Children.Add(topSpec);

            var contentSlot = new ContentPresenter { Margin = padding };
            host.Children.Add(contentSlot);
            outer.Child = host;
            outer.Tag = contentSlot;

            outer.MouseMove += delegate(object s, MouseEventArgs e) {
                if (outer.ActualWidth <= 1 || outer.ActualHeight <= 1) return;
                Point pt = e.GetPosition(outer);
                Point rel = new Point(pt.X / outer.ActualWidth, pt.Y / outer.ActualHeight);
                sheenBrush.Center = rel;
                sheenBrush.GradientOrigin = rel;
                sheenRect.Opacity = 1.0;
            };
            outer.MouseLeave += delegate { sheenRect.Opacity = 0.0; };
            return outer;
        }

        private static void SetGlassCardContent(Border card, UIElement content) {
            var cp = card.Tag as ContentPresenter;
            if (cp != null) cp.Content = content;
        }

        private static FrameworkElement CreateTrackedTitaniumWordmark(string text, double fontSize, double trackingPx) {
            var sp = new StackPanel { Orientation = Orientation.Horizontal, HorizontalAlignment = HorizontalAlignment.Center };
            var brush = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(0, 1) };
            brush.GradientStops.Add(new GradientStop(Color.FromRgb(255, 248, 226), 0.0));
            brush.GradientStops.Add(new GradientStop(ColGoldBright, 0.54));
            brush.GradientStops.Add(new GradientStop(ColGoldMid, 1.0));
            brush.Freeze();

            var shadow = new DropShadowEffect { Color = Colors.Black, BlurRadius = 24, ShadowDepth = 8, Opacity = 0.85 };
            for (int i = 0; i < text.Length; i++) {
                var tb = new TextBlock {
                    Text = text[i].ToString(),
                    FontFamily = FontDisp,
                    FontSize = fontSize,
                    FontWeight = FontWeights.Bold,
                    Foreground = brush,
                    Effect = shadow,
                    Margin = new Thickness(i == 0 ? 0 : trackingPx * 0.5, 0, i == text.Length - 1 ? 0 : trackingPx * 0.5, 0)
                };
                sp.Children.Add(tb);
            }
            return sp;
        }

        private static LinearGradientBrush CreateLinearBrush(Color c1, Color c2, double angleDeg) {
            var b = new LinearGradientBrush(c1, c2, angleDeg);
            b.Freeze();
            return b;
        }

        private static LinearGradientBrush CreateFadeHairline() {
            var b = new LinearGradientBrush { StartPoint = new Point(0, 0), EndPoint = new Point(1, 0) };
            b.GradientStops.Add(new GradientStop(Color.FromArgb(44, 245, 212, 148), 0.0));
            b.GradientStops.Add(new GradientStop(Color.FromArgb(12, 168, 85, 247), 1.0));
            b.Freeze();
            return b;
        }

        private static TextBlock CreateKickerText(string text, double bottomMargin = 9) {
            return new TextBlock {
                Text = text,
                FontFamily = FontMono,
                FontSize = 10.5,
                Foreground = FreezeBrush(Color.FromArgb(182, 252, 231, 174)),
                Margin = new Thickness(0, 0, 0, bottomMargin)
            };
        }

        private static TextBlock CreateTelText(string text) {
            return new TextBlock {
                Text = text,
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat1),
                VerticalAlignment = VerticalAlignment.Center
            };
        }

        private static Border CreateTelDivider() {
            return new Border {
                Width = 1,
                Height = 11,
                Background = FreezeBrush(Color.FromArgb(48, 245, 212, 148)),
                Margin = new Thickness(9, 0, 9, 0),
                VerticalAlignment = VerticalAlignment.Center
            };
        }

        private static TextBlock CreateInlineLogLine() {
            return new TextBlock {
                Text = "",
                FontFamily = FontMono,
                FontSize = 11,
                Foreground = FreezeBrush(Color.FromArgb(228, 236, 230, 222)),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 1, 0, 1)
            };
        }

        private static Border CreateObsidianInputContainer(string tagText, out TextBox box) {
            TextBlock dummy;
            return CreateObsidianInputContainer(tagText, out box, out dummy);
        }

        private static Border CreateObsidianInputContainer(string tagText, out TextBox box, out TextBlock badgeLabel) {
            var wrap = new Border {
                Height = 33,
                CornerRadius = new CornerRadius(9),
                Background = FreezeBrush(Color.FromArgb(164, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(44, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Padding = new Thickness(10, 0, 10, 0)
            };
            var dock = new DockPanel { LastChildFill = true };
            badgeLabel = new TextBlock {
                Text = tagText,
                FontSize = 10,
                Foreground = FreezeBrush(Color.FromArgb(215, 252, 231, 174)),
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(8, 0, 0, 0)
            };
            DockPanel.SetDock(badgeLabel, Dock.Right);
            dock.Children.Add(badgeLabel);

            box = new TextBox {
                FontFamily = FontMono,
                FontSize = 11.5,
                Foreground = FreezeBrush(ColPlat1),
                Background = Brushes.Transparent,
                BorderThickness = new Thickness(0),
                CaretBrush = FreezeBrush(ColGoldBright),
                SelectionBrush = FreezeBrush(Color.FromArgb(120, 201, 150, 58)),
                VerticalContentAlignment = VerticalAlignment.Center
            };
            dock.Children.Add(box);
            wrap.Child = dock;
            return wrap;
        }

        private static Border CreateHardwareRow(string keyLabel, string initInfo, out TextBlock lblKey, out TextBlock lblTitle, out TextBlock lblSub, out TextBlock lblBadge, bool bottomLine) {
            var row = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(bottomLine ? (byte)24 : (byte)0, 245, 212, 148)),
                BorderThickness = new Thickness(0, 0, 0, bottomLine ? 1 : 0),
                Padding = new Thickness(0, 6, 0, 6)
            };
            var grid = new Grid();
            grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(54) });
            grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

            lblKey = new TextBlock {
                Text = keyLabel,
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat3),
                Margin = new Thickness(0, 2, 0, 0)
            };
            Grid.SetColumn(lblKey, 0);
            grid.Children.Add(lblKey);

            var body = new StackPanel { Margin = new Thickness(4, 0, 8, 0) };
            lblTitle = new TextBlock {
                Text = LauncherStrings.T("cfg.hw.checking"),
                FontSize = 12,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1),
                TextTrimming = TextTrimming.CharacterEllipsis
            };
            lblSub = new TextBlock {
                Text = initInfo,
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                TextWrapping = TextWrapping.Wrap,
                Margin = new Thickness(0, 2, 0, 0)
            };
            body.Children.Add(lblTitle);
            body.Children.Add(lblSub);
            Grid.SetColumn(body, 1);
            grid.Children.Add(body);

            lblBadge = new TextBlock {
                Text = "…",
                FontSize = 10.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(ColPlat2),
                Margin = new Thickness(0, 2, 0, 0)
            };
            Grid.SetColumn(lblBadge, 2);
            grid.Children.Add(lblBadge);

            row.Child = grid;
            return row;
        }

        private static Border CreateReqRow(string key, string val, out TextBlock tk, out TextBlock tv) {
            var b = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(20, 245, 212, 148)),
                BorderThickness = new Thickness(0, 0, 0, 1),
                Padding = new Thickness(0, 5, 0, 5)
            };
            var g = new Grid();
            g.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(68) });
            g.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            tk = new TextBlock { Text = key, FontSize = 11.5, FontWeight = FontWeights.SemiBold, Foreground = FreezeBrush(ColPlat1) };
            tv = new TextBlock { Text = val, FontSize = 11, Foreground = FreezeBrush(ColPlat2), TextWrapping = TextWrapping.Wrap };
            Grid.SetColumn(tk, 0);
            Grid.SetColumn(tv, 1);
            g.Children.Add(tk);
            g.Children.Add(tv);
            b.Child = g;
            return b;
        }

        private static Border CreateKeycapRow(string[] keys, string desc, out TextBlock descBlock) {
            TextBlock[] unusedCaps;
            return CreateKeycapRow(keys, desc, out descBlock, out unusedCaps);
        }

        private static Border CreateKeycapRow(string[] keys, string desc, out TextBlock descBlock, out TextBlock[] capBlocks) {
            var b = new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(20, 245, 212, 148)),
                BorderThickness = new Thickness(0, 0, 0, 1),
                Padding = new Thickness(0, 5, 0, 5)
            };
            var dock = new DockPanel { LastChildFill = true };
            var kp = new StackPanel { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Center };
            capBlocks = new TextBlock[keys.Length];
            for (int i = 0; i < keys.Length; i++) {
                var cap = new Border {
                    CornerRadius = new CornerRadius(5),
                    Padding = new Thickness(6, 2, 6, 2),
                    Margin = new Thickness(0, 0, 4, 0),
                    Background = FreezeBrush(Color.FromArgb(24, 255, 255, 255)),
                    BorderBrush = FreezeBrush(Color.FromArgb(52, 245, 212, 148)),
                    BorderThickness = new Thickness(1)
                };
                var capTb = new TextBlock {
                    Text = keys[i],
                    FontFamily = FontMono,
                    FontSize = 10.5,
                    FontWeight = FontWeights.Bold,
                    Foreground = FreezeBrush(ColPlat1)
                };
                capBlocks[i] = capTb;
                cap.Child = capTb;
                kp.Children.Add(cap);
            }
            DockPanel.SetDock(kp, Dock.Left);
            dock.Children.Add(kp);

            descBlock = new TextBlock {
                Text = desc,
                FontSize = 11,
                Foreground = FreezeBrush(ColPlat2),
                VerticalAlignment = VerticalAlignment.Center,
                TextAlignment = TextAlignment.Right,
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(8, 0, 0, 0)
            };
            dock.Children.Add(descBlock);
            b.Child = dock;
            return b;
        }

        private static ControlTemplate CreateRoundedButtonTemplate(double radius) {
            var tmpl = new ControlTemplate(typeof(Button));
            var border = new FrameworkElementFactory(typeof(Border));
            border.Name = "bd";
            border.SetValue(Border.CornerRadiusProperty, new CornerRadius(radius));
            border.SetBinding(Border.BackgroundProperty, new System.Windows.Data.Binding("Background") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });
            border.SetBinding(Border.BorderBrushProperty, new System.Windows.Data.Binding("BorderBrush") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });
            border.SetBinding(Border.BorderThicknessProperty, new System.Windows.Data.Binding("BorderThickness") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });
            border.SetBinding(Border.PaddingProperty, new System.Windows.Data.Binding("Padding") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });

            var cp = new FrameworkElementFactory(typeof(ContentPresenter));
            cp.SetValue(ContentPresenter.HorizontalAlignmentProperty, HorizontalAlignment.Center);
            cp.SetValue(ContentPresenter.VerticalAlignmentProperty, VerticalAlignment.Center);
            border.AppendChild(cp);
            tmpl.VisualTree = border;

            var hoverTrig = new Trigger { Property = UIElement.IsMouseOverProperty, Value = true };
            hoverTrig.Setters.Add(new Setter(UIElement.OpacityProperty, 0.92, "bd"));
            tmpl.Triggers.Add(hoverTrig);

            var pressTrig = new Trigger { Property = ButtonBase.IsPressedProperty, Value = true };
            pressTrig.Setters.Add(new Setter(UIElement.OpacityProperty, 0.78, "bd"));
            tmpl.Triggers.Add(pressTrig);

            var disTrig = new Trigger { Property = UIElement.IsEnabledProperty, Value = false };
            disTrig.Setters.Add(new Setter(UIElement.OpacityProperty, 0.58, "bd"));
            tmpl.Triggers.Add(disTrig);

            return tmpl;
        }

        private static Button CreateSegButton(object content, bool active) {
            var b = new Button {
                Content = content,
                Height = 24,
                Padding = new Thickness(13, 0, 13, 0),
                FontSize = 11.5,
                FontWeight = FontWeights.SemiBold,
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(12)
            };
            StyleSegButton(b, active);
            return b;
        }

        private static void StyleSegButton(Button b, bool active) {
            if (b == null) return;
            if (active) {
                b.Background = CreateLinearBrush(Color.FromArgb(56, 245, 196, 81), Color.FromArgb(24, 168, 85, 247), 90);
                b.BorderBrush = FreezeBrush(Color.FromArgb(84, 252, 231, 174));
                b.Foreground = FreezeBrush(Colors.White);
            } else {
                b.Background = Brushes.Transparent;
                b.BorderBrush = Brushes.Transparent;
                b.Foreground = FreezeBrush(ColPlat2);
            }
        }

        private static Button CreateGhostPillButton(string text, double height, double fontSize) {
            return new Button {
                Content = text,
                Height = height,
                Padding = new Thickness(12, 0, 12, 0),
                FontSize = fontSize,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat2),
                Background = FreezeBrush(Color.FromArgb(158, 16, 15, 24)),
                BorderBrush = FreezeBrush(Color.FromArgb(44, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(height * 0.5)
            };
        }

        private static Button CreateCircularWinButton(string glyph, bool isClose) {
            var b = new Button {
                Content = glyph,
                Width = 26,
                Height = 26,
                FontSize = 10.5,
                Foreground = FreezeBrush(ColPlat2),
                Background = FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                BorderBrush = FreezeBrush(Color.FromArgb(26, 255, 255, 255)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(13)
            };
            if (isClose) {
                b.MouseEnter += delegate { b.Background = FreezeBrush(Color.FromArgb(180, 185, 28, 28)); b.Foreground = FreezeBrush(Colors.White); };
                b.MouseLeave += delegate { b.Background = FreezeBrush(Color.FromArgb(14, 255, 255, 255)); b.Foreground = FreezeBrush(ColPlat2); };
            }
            return b;
        }

        private static Button CreateObsidianRectButton(string text, double height, double hPad) {
            return new Button {
                Content = text,
                Height = height,
                Padding = new Thickness(hPad, 0, hPad, 0),
                FontSize = 11.5,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(ColPlat1),
                Background = FreezeBrush(Color.FromArgb(22, 255, 255, 255)),
                BorderBrush = FreezeBrush(Color.FromArgb(52, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(9)
            };
        }

        private static Button CreatePrimaryCtaButton(string text, bool glow) {
            var b = new Button {
                Content = text,
                Height = 40,
                Padding = new Thickness(28, 0, 28, 0),
                FontSize = 13.5,
                FontWeight = FontWeights.Bold,
                Foreground = FreezeBrush(Color.FromRgb(255, 250, 238)),
                Background = CreateLinearBrush(Color.FromRgb(166, 118, 38), Color.FromRgb(92, 62, 18), 90),
                BorderBrush = FreezeBrush(Color.FromArgb(155, 252, 231, 174)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(20)
            };
            if (glow) {
                b.Effect = new DropShadowEffect { Color = Color.FromRgb(215, 160, 56), BlurRadius = 22, ShadowDepth = 4, Opacity = 0.52 };
            }
            return b;
        }

        private static Button CreateSecondaryCtaButton(string text) {
            return new Button {
                Content = text,
                Height = 40,
                Padding = new Thickness(22, 0, 22, 0),
                FontSize = 13,
                FontWeight = FontWeights.SemiBold,
                Foreground = FreezeBrush(Color.FromArgb(100, 245, 212, 148)),
                Background = FreezeBrush(Color.FromArgb(14, 255, 255, 255)),
                BorderBrush = FreezeBrush(Color.FromArgb(40, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand,
                Template = CreateRoundedButtonTemplate(20)
            };
        }

        private static void ApplyButtonPalette(Button b, Brush bg, Brush border, Brush fg, bool glow) {
            if (b == null) return;
            b.Background = bg;
            b.BorderBrush = border;
            b.Foreground = fg;
            b.Effect = glow
                ? new DropShadowEffect { Color = ColGoldMid, BlurRadius = 22, ShadowDepth = 4, Opacity = 0.48 }
                : null;
        }

        private static CheckBox CreateIosToggleSwitch(bool initialChecked) {
            var tmpl = new ControlTemplate(typeof(CheckBox));
            var track = new FrameworkElementFactory(typeof(Border));
            track.Name = "trk";
            track.SetValue(Border.WidthProperty, 38.0);
            track.SetValue(Border.HeightProperty, 20.0);
            track.SetValue(Border.CornerRadiusProperty, new CornerRadius(10));
            track.SetValue(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(36, 255, 255, 255)));
            track.SetValue(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(52, 245, 212, 148)));
            track.SetValue(Border.BorderThicknessProperty, new Thickness(1));

            var thumb = new FrameworkElementFactory(typeof(Border));
            thumb.Name = "th";
            thumb.SetValue(Border.WidthProperty, 14.0);
            thumb.SetValue(Border.HeightProperty, 14.0);
            thumb.SetValue(Border.CornerRadiusProperty, new CornerRadius(7));
            thumb.SetValue(Border.BackgroundProperty, FreezeBrush(Color.FromRgb(245, 240, 232)));
            thumb.SetValue(FrameworkElement.HorizontalAlignmentProperty, HorizontalAlignment.Left);
            thumb.SetValue(FrameworkElement.VerticalAlignmentProperty, VerticalAlignment.Center);
            thumb.SetValue(FrameworkElement.MarginProperty, new Thickness(2, 0, 0, 0));
            track.AppendChild(thumb);
            tmpl.VisualTree = track;

            var chkTrig = new Trigger { Property = ToggleButton.IsCheckedProperty, Value = true };
            chkTrig.Setters.Add(new Setter(Border.BackgroundProperty, FreezeBrush(ColGoldMid), "trk"));
            chkTrig.Setters.Add(new Setter(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(165, 245, 196, 81)), "trk"));
            chkTrig.Setters.Add(new Setter(FrameworkElement.MarginProperty, new Thickness(20, 0, 0, 0), "th"));
            tmpl.Triggers.Add(chkTrig);

            return new CheckBox {
                IsChecked = initialChecked,
                Cursor = Cursors.Hand,
                VerticalAlignment = VerticalAlignment.Center,
                Template = tmpl
            };
        }

        private static Slider CreateEmeraldSlider(double min, double max, double val) {
            var sld = new Slider {
                Minimum = min,
                Maximum = max,
                Value = val,
                SmallChange = 0.01,
                LargeChange = 0.05,
                TickFrequency = 0.01,
                IsSnapToTickEnabled = true,
                Height = 20,
                VerticalAlignment = VerticalAlignment.Center,
                Cursor = Cursors.Hand
            };

            const string xaml =
                "<ControlTemplate xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' TargetType='Slider'>" +
                "  <Grid VerticalAlignment='Center'>" +
                "    <Border Height='4' CornerRadius='2' Background='#2EF5D494' VerticalAlignment='Center'/>" +
                "    <Track x:Name='PART_Track' xmlns:x='http://schemas.microsoft.com/winfx/2006/xaml'>" +
                "      <Track.DecreaseRepeatButton>" +
                "        <RepeatButton Command='Slider.DecreaseLarge' Focusable='False'>" +
                "          <RepeatButton.Template>" +
                "            <ControlTemplate TargetType='RepeatButton'>" +
                "              <Border Height='4' CornerRadius='2' VerticalAlignment='Center'>" +
                "                <Border.Background>" +
                "                  <LinearGradientBrush StartPoint='0,0' EndPoint='1,0'>" +
                "                    <GradientStop Color='#C9963A' Offset='0'/>" +
                "                    <GradientStop Color='#F5C451' Offset='0.65'/>" +
                "                    <GradientStop Color='#A855F7' Offset='1'/>" +
                "                  </LinearGradientBrush>" +
                "                </Border.Background>" +
                "              </Border>" +
                "            </ControlTemplate>" +
                "          </RepeatButton.Template>" +
                "        </RepeatButton>" +
                "      </Track.DecreaseRepeatButton>" +
                "      <Track.IncreaseRepeatButton>" +
                "        <RepeatButton Command='Slider.IncreaseLarge' Focusable='False'>" +
                "          <RepeatButton.Template>" +
                "            <ControlTemplate TargetType='RepeatButton'>" +
                "              <Border Height='4' Background='Transparent'/>" +
                "            </ControlTemplate>" +
                "          </RepeatButton.Template>" +
                "        </RepeatButton>" +
                "      </Track.IncreaseRepeatButton>" +
                "      <Track.Thumb>" +
                "        <Thumb Width='14' Height='14' Focusable='False'>" +
                "          <Thumb.Template>" +
                "            <ControlTemplate TargetType='Thumb'>" +
                "              <Border Width='14' Height='14' CornerRadius='7' Background='#FFF6DE' BorderBrush='#F5C451' BorderThickness='2'/>" +
                "            </ControlTemplate>" +
                "          </Thumb.Template>" +
                "        </Thumb>" +
                "      </Track.Thumb>" +
                "    </Track>" +
                "  </Grid>" +
                "</ControlTemplate>";
            sld.Template = (ControlTemplate)System.Windows.Markup.XamlReader.Parse(xaml);
            return sld;
        }

        private static void ApplyDarkScrollBarResources(FrameworkElement target) {
            try {
                const string sbXaml =
                    "<Style xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' xmlns:x='http://schemas.microsoft.com/winfx/2006/xaml' TargetType='ScrollBar'>" +
                    "  <Setter Property='Background' Value='Transparent'/>" +
                    "  <Setter Property='Width' Value='8'/>" +
                    "  <Setter Property='Template'>" +
                    "    <Setter.Value>" +
                    "      <ControlTemplate TargetType='ScrollBar'>" +
                    "        <Grid Background='Transparent'>" +
                    "          <Track x:Name='PART_Track' IsDirectionReversed='True'>" +
                    "            <Track.Thumb>" +
                    "              <Thumb>" +
                    "                <Thumb.Template>" +
                    "                  <ControlTemplate TargetType='Thumb'>" +
                    "                    <Border CornerRadius='4' Margin='1,2,1,2' Background='#40F5D494'/>" +
                    "                  </ControlTemplate>" +
                    "                </Thumb.Template>" +
                    "              </Thumb>" +
                    "            </Track.Thumb>" +
                    "          </Track>" +
                    "        </Grid>" +
                    "      </ControlTemplate>" +
                    "    </Setter.Value>" +
                    "  </Setter>" +
                    "</Style>";
                var style = (Style)System.Windows.Markup.XamlReader.Parse(sbXaml);
                target.Resources.Add(typeof(ScrollBar), style);
            } catch { }
        }

        private void SetCustomResVisible(bool visible) {
            Visibility v = visible ? Visibility.Visible : Visibility.Collapsed;
            if (_pnlCustomResWrap != null) _pnlCustomResWrap.Visibility = v;
            if (_txtCustomRes != null) _txtCustomRes.Visibility = v;
            if (_btnApplyCustomRes != null) _btnApplyCustomRes.Visibility = v;
        }

        private static ComboBox CreateObsidianComboBox() {
            var cmb = new ComboBox {
                Height = 32,
                FontSize = 12,
                Foreground = FreezeBrush(ColPlat1),
                Background = FreezeBrush(Color.FromArgb(164, 8, 8, 13)),
                BorderBrush = FreezeBrush(Color.FromArgb(48, 245, 212, 148)),
                BorderThickness = new Thickness(1),
                Cursor = Cursors.Hand
            };

            // Custom dark obsidian ComboBox template (zero Win32 white chrome!)
            var tmpl = new ControlTemplate(typeof(ComboBox));
            var root = new FrameworkElementFactory(typeof(Grid));

            var toggle = new FrameworkElementFactory(typeof(ToggleButton));
            toggle.Name = "ToggleButton";
            toggle.SetValue(ToggleButton.FocusableProperty, false);
            toggle.SetValue(ToggleButton.ClickModeProperty, ClickMode.Press);
            toggle.SetBinding(ToggleButton.IsCheckedProperty, new System.Windows.Data.Binding("IsDropDownOpen") {
                Mode = System.Windows.Data.BindingMode.TwoWay,
                RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent
            });

            var tgTmpl = new ControlTemplate(typeof(ToggleButton));
            var tgBd = new FrameworkElementFactory(typeof(Border));
            tgBd.SetValue(Border.CornerRadiusProperty, new CornerRadius(9));
            tgBd.SetValue(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(164, 8, 8, 13)));
            tgBd.SetValue(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(48, 245, 212, 148)));
            tgBd.SetValue(Border.BorderThicknessProperty, new Thickness(1));
            var arrow = new FrameworkElementFactory(typeof(TextBlock));
            arrow.SetValue(TextBlock.TextProperty, "▼");
            arrow.SetValue(TextBlock.FontSizeProperty, 9.5);
            arrow.SetValue(TextBlock.ForegroundProperty, FreezeBrush(ColPlat2));
            arrow.SetValue(FrameworkElement.HorizontalAlignmentProperty, HorizontalAlignment.Right);
            arrow.SetValue(FrameworkElement.VerticalAlignmentProperty, VerticalAlignment.Center);
            arrow.SetValue(FrameworkElement.MarginProperty, new Thickness(0, 0, 11, 0));
            tgBd.AppendChild(arrow);
            tgTmpl.VisualTree = tgBd;
            toggle.SetValue(Control.TemplateProperty, tgTmpl);
            root.AppendChild(toggle);

            var contentSite = new FrameworkElementFactory(typeof(ContentPresenter));
            contentSite.SetValue(UIElement.IsHitTestVisibleProperty, false);
            contentSite.SetValue(FrameworkElement.HorizontalAlignmentProperty, HorizontalAlignment.Left);
            contentSite.SetValue(FrameworkElement.VerticalAlignmentProperty, VerticalAlignment.Center);
            contentSite.SetValue(FrameworkElement.MarginProperty, new Thickness(11, 0, 26, 0));
            contentSite.SetBinding(ContentPresenter.ContentProperty, new System.Windows.Data.Binding("SelectionBoxItem") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });
            root.AppendChild(contentSite);

            var popup = new FrameworkElementFactory(typeof(Popup));
            popup.Name = "Popup";
            popup.SetValue(Popup.PlacementProperty, PlacementMode.Bottom);
            popup.SetValue(Popup.AllowsTransparencyProperty, true);
            popup.SetValue(Popup.FocusableProperty, false);
            popup.SetValue(Popup.PopupAnimationProperty, PopupAnimation.Fade);
            popup.SetBinding(Popup.IsOpenProperty, new System.Windows.Data.Binding("IsDropDownOpen") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });

            var dropBd = new FrameworkElementFactory(typeof(Border));
            dropBd.SetValue(Border.CornerRadiusProperty, new CornerRadius(10));
            dropBd.SetValue(Border.MarginProperty, new Thickness(0, 4, 0, 0));
            dropBd.SetValue(Border.PaddingProperty, new Thickness(4));
            dropBd.SetValue(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(248, 13, 12, 20)));
            dropBd.SetValue(Border.BorderBrushProperty, FreezeBrush(Color.FromArgb(68, 245, 212, 148)));
            dropBd.SetValue(Border.BorderThicknessProperty, new Thickness(1));
            dropBd.SetBinding(FrameworkElement.MinWidthProperty, new System.Windows.Data.Binding("ActualWidth") { RelativeSource = System.Windows.Data.RelativeSource.TemplatedParent });

            var sv = new FrameworkElementFactory(typeof(ScrollViewer));
            var items = new FrameworkElementFactory(typeof(StackPanel));
            items.SetValue(Panel.IsItemsHostProperty, true);
            sv.AppendChild(items);
            dropBd.AppendChild(sv);
            popup.AppendChild(dropBd);
            root.AppendChild(popup);
            tmpl.VisualTree = root;
            cmb.Template = tmpl;

            // Dark obsidian ComboBoxItem style
            var itemStyle = new Style(typeof(ComboBoxItem));
            var itemTmpl = new ControlTemplate(typeof(ComboBoxItem));
            var ibd = new FrameworkElementFactory(typeof(Border));
            ibd.Name = "ibd";
            ibd.SetValue(Border.CornerRadiusProperty, new CornerRadius(6));
            ibd.SetValue(Border.PaddingProperty, new Thickness(9, 6, 9, 6));
            ibd.SetValue(Border.BackgroundProperty, Brushes.Transparent);
            var icp = new FrameworkElementFactory(typeof(ContentPresenter));
            ibd.AppendChild(icp);
            itemTmpl.VisualTree = ibd;

            var hi = new Trigger { Property = ComboBoxItem.IsHighlightedProperty, Value = true };
            hi.Setters.Add(new Setter(Border.BackgroundProperty, FreezeBrush(Color.FromArgb(48, 245, 196, 81)), "ibd"));
            itemTmpl.Triggers.Add(hi);

            var sel = new Trigger { Property = ComboBoxItem.IsSelectedProperty, Value = true };
            sel.Setters.Add(new Setter(Control.ForegroundProperty, FreezeBrush(ColGoldBright)));
            itemStyle.Triggers.Add(sel);

            itemStyle.Setters.Add(new Setter(Control.ForegroundProperty, FreezeBrush(ColPlat1)));
            itemStyle.Setters.Add(new Setter(Control.TemplateProperty, itemTmpl));
            cmb.ItemContainerStyle = itemStyle;

            return cmb;
        }

        // =========================================================================
        // Diagnostic Verification Capture & Demo State Injection (Default OFF)
        // =========================================================================
        internal void InjectDemoUiStateForVerification(string mode) {
            _activeDemoMode = mode;
            if (_snapFxHost != null) _snapFxHost.Clear();
            if (string.Equals(mode, "ready", StringComparison.OrdinalIgnoreCase)) {
                _hasActiveError = false;
                _activeErrorText = "";
                _pnlHomeError.Visibility = Visibility.Collapsed;
                _pnlConfigError.Visibility = Visibility.Collapsed;
                if (_pnlHomeSaveHint != null) _pnlHomeSaveHint.Visibility = Visibility.Collapsed;
                SetSaveVaultModalVisible(false, false);
                SetShrinkModalVisible(false, false);
                if (_btnHomeShrink != null) _btnHomeShrink.Visibility = Visibility.Collapsed;
                if (_btnShrinkDisk != null) _btnShrinkDisk.Visibility = Visibility.Collapsed;
                if (_btnRoRevert != null) _btnRoRevert.Visibility = Visibility.Collapsed;
                if (_lblVaultCountBadge != null) {
                    _lblVaultCountBadge.Text = LauncherStrings.F("cfg.vault.badge_count", 3);
                    _lblVaultCountBadge.Foreground = FreezeBrush(ColGoldBright);
                }
                if (_lblVaultStatus != null) {
                    _lblVaultStatus.Text = LauncherStrings.T("demo.vault.status");
                    _lblVaultStatus.Foreground = FreezeBrush(ColPlat2);
                }
                if (_lblVaultModalPath != null) {
                    _lblVaultModalPath.Text = LauncherStrings.T("demo.vault.path");
                }
                if (_btnBackupSaves != null) _btnBackupSaves.IsEnabled = true;
                if (_btnRestoreSaves != null) _btnRestoreSaves.IsEnabled = true;
                if (_btnExportSaves != null) _btnExportSaves.IsEnabled = true;
                if (_btnOpenVault != null) _btnOpenVault.IsEnabled = true;
                _adapter = new AdapterInfo { Ok = true, Name = "AMD Radeon RX 9070", VendorHex = "0x1002", DriverVersion = "26.12.1", Wave = 64, VramMb = 16384, Rebar = true };
                _cpu = new CpuInfo { Parsed = true, Ok = true, Brand = "AMD Ryzen 7 7800X3D", Vendor = "AuthenticAMD", Profile = "native-zen2", Sig = "zen2" };
                UpdateGpuLabel();
                UpdateCpuLabel();
                _lblRamTitle.Text = LauncherStrings.T("demo.ram.ok_title");
                _lblRamInfo.Text = LauncherStrings.T("demo.ram.ok_info");
                _lblRamBadge.Text = LauncherStrings.T("hw.badge.ram_rec");
                _lblRamBadge.Foreground = FreezeBrush(ColEmeraldBright);
                _ramTone = UiSemanticTone.Success;
                _lblDiskTitle.Text = LauncherStrings.T("demo.disk.ok_title");
                _lblDiskInfo.Text = LauncherStrings.T("demo.disk.ok_info");
                _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_ok");
                _lblDiskBadge.Foreground = FreezeBrush(ColEmeraldBright);
                _diskTone = UiSemanticTone.Success;
                _updatingPaths = true;
                _txtSource.Text = @"D:\Games\Origin_1.0.2.1";
                _txtOutput.Text = @"E:\Snap";
                _updatingPaths = false;
                _lblSourceStatus.Text = LauncherStrings.T("demo.src.ok");
                _lblSourceStatus.Foreground = FreezeBrush(ColEmeraldBright);
                _lblOutputStatus.Text = LauncherStrings.T("demo.out.ok");
                _lblOutputStatus.Foreground = FreezeBrush(ColEmeraldBright);
                _lblOutputDriveBadge.Text = "NVMe";
                _lastUpdateUiKind = UpdateUiStateKind.Idle;
                _lastUpdateUiTone = UiSemanticTone.Neutral;
                _hasStagedUpdateVisual = false;
                _lblUpdateStatus.Text = LauncherStrings.F("cfg.upd.disabled_ver", _version);
                _lblUpdateStatus.Foreground = FreezeBrush(ColPlat2);
                _btnApplyUpdate.Visibility = Visibility.Collapsed;
                _btnApplyUpdate.IsEnabled = false;
                UpdateTopUpdatePillVisual(UpdateUiStateKind.Idle, UiSemanticTone.Neutral, false);
                _sourceValid = true;
                _outputValid = true;
                _diskOk = true;
                _busy = false;
                SetConvertingVisualMode(false);
                _lblHomeEyebrow.Text = "LOCAL NATIVE BUILD · 88/88 VERIFIED · 4/4 HARDWARE READY";
                _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.default");
                _lblStepStatus.Text = LauncherStrings.T("home.step.ready_convert");
                _lblTiming.Text = LauncherStrings.T("home.timing.idle");
                _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.default");
                _btnConvert.Content = LauncherStrings.T("home.btn.convert");
                _btnConvert.IsEnabled = true;
                _btnPlay.Content = LauncherStrings.T("home.btn.play");
                _btnPlay.IsEnabled = false;
                StylePrimaryActionButtons(true, false, false, false);
                UpdateStepFilamentsUi(new double[TotalSteps + 1], null);
                UpdateEclipseProgressArc(0, false);
                RefreshHomeTelemetryStrip();
                _lblTelRam.Text = "32 GB RAM";
                _lblTelDisk.Text = @"E:\ NVMe 642.8 GB";
                SwitchTab(LauncherTab.Home, false);
            } else if (string.Equals(mode, "shatter", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("ready");
                _activeDemoMode = "shatter";
                _busy = true;
                SetConvertingVisualMode(true);
                // Show right-to-left fracturing medallion dissolving into shards as the glowing progress ring emerges
                if (_btnSnapCenter != null) {
                    _btnSnapCenter.Visibility = Visibility.Visible;
                    _btnSnapCenter.Opacity = 0.56;
                    var dissolveMask = new LinearGradientBrush { StartPoint = new Point(0.0, 0.72), EndPoint = new Point(0.88, 0.22) };
                    dissolveMask.GradientStops.Add(new GradientStop(Color.FromArgb(215, 255, 255, 255), 0.0));
                    dissolveMask.GradientStops.Add(new GradientStop(Color.FromArgb(135, 255, 255, 255), 0.42));
                    dissolveMask.GradientStops.Add(new GradientStop(Color.FromArgb(16, 255, 255, 255), 0.70));
                    dissolveMask.GradientStops.Add(new GradientStop(Color.FromArgb(0, 255, 255, 255), 1.0));
                    dissolveMask.Freeze();
                    _btnSnapCenter.OpacityMask = dissolveMask;
                }
                if (_lblSnapCenterTitle != null) _lblSnapCenterTitle.Visibility = Visibility.Hidden;
                if (_lblSnapCenterSub != null) _lblSnapCenterSub.Visibility = Visibility.Hidden;
                _lblHomeEyebrow.Text = "SNAP DISINTEGRATION · DAG PARALLEL PIPELINE ACTIVE";
                _lblConvertingPct.Text = "38.0%";
                _lblStepStatus.Text = LauncherStrings.T("demo.conv.status");
                _lblTiming.Text = LauncherStrings.T("demo.conv.timing");
                _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.resumable");
                _btnConvert.Content = LauncherStrings.F("home.btn.converting_pct", "38.0%");
                _btnConvert.IsEnabled = false;
                _btnPlay.IsEnabled = false;
                StylePrimaryActionButtons(false, false, false, true);
                double[] prog = new double[] { 0, 1.0, 0.48, 0.65, 0.18, 0.0, 0.0, 0.0, 0.0 };
                string[] act = new string[] { null, null, "RPF9", "TTPF", "G6RG", null, null, null, null };
                _currentProgressPermille = 380;
                UpdateStepFilamentsUi(prog, act);
                UpdateEclipseProgressArc(380, true);
                _recentLogs.Clear();
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log1"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log2"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log3"));
                RefreshInlineLogPreview();
                SwitchTab(LauncherTab.Home, false);
                if (_snapFxHost != null) {
                    _snapFxHost.RenderStaticFrame(EclipseCenterX, EclipseCenterY, SnapButtonRadius, 0.34);
                }
            } else if (string.Equals(mode, "converting", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("ready");
                _activeDemoMode = "converting";
                _busy = true;
                SetConvertingVisualMode(true);
                _lblHomeEyebrow.Text = "DAG PARALLEL PIPELINE · 3/8 COMPLETE · CHECKPOINT PROTECTED";
                _lblConvertingPct.Text = "62.4%";
                _lblStepStatus.Text = LauncherStrings.T("demo.conv.status");
                _lblTiming.Text = LauncherStrings.T("demo.conv.timing");
                _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.resumable");
                _btnConvert.Content = LauncherStrings.F("home.btn.converting_pct", "62.4%");
                _btnConvert.IsEnabled = false;
                _btnPlay.IsEnabled = false;
                StylePrimaryActionButtons(false, false, false, true);
                double[] prog = new double[] { 0, 1.0, 0.686, 1.0, 0.442, 1.0, 0.0, 0.0, 0.0 };
                string[] act = new string[] { null, null, "RPF9", null, "G6RG", null, null, null, null };
                _currentProgressPermille = 624;
                UpdateStepFilamentsUi(prog, act);
                UpdateEclipseProgressArc(624, true);
                _recentLogs.Clear();
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log1"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log2"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log3"));
                RefreshInlineLogPreview();
                SwitchTab(LauncherTab.Home, false);
            } else if (string.Equals(mode, "complete", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("ready");
                _activeDemoMode = "complete";
                _lblHomeEyebrow.Text = "8/8 STAGES COMPLETE · PSO v6 WAVE64 READY";
                _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.all_done");
                _lblTiming.Text = LauncherStrings.T("demo.done.timing");
                _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.all_done");
                _btnConvert.Content = LauncherStrings.T("home.btn.converted");
                _btnConvert.IsEnabled = false;
                _btnPlay.Content = LauncherStrings.T("home.btn.play_ready");
                _btnPlay.IsEnabled = true;
                StylePrimaryActionButtons(false, true, true, false);
                double[] done = new double[] { 0, 1, 1, 1, 1, 1, 1, 1, 1 };
                _currentProgressPermille = 1000;
                UpdateStepFilamentsUi(done, null);
                UpdateEclipseProgressArc(1000, true);
                _stagedVersionVisual = "c9d4a02";
                _lastUpdateUiKind = UpdateUiStateKind.ReadyToApply;
                _lastUpdateUiTone = UiSemanticTone.Success;
                _lastUpdateUiTargetVer = "c9d4a02";
                _lblUpdateStatus.Text = LauncherStrings.F("upd.ui.ready", _version, "c9d4a02");
                _lblUpdateStatus.Foreground = FreezeBrush(ColEmeraldBright);
                _btnApplyUpdate.Visibility = Visibility.Visible;
                _btnApplyUpdate.IsEnabled = true;
                UpdateTopUpdatePillVisual(UpdateUiStateKind.ReadyToApply, UiSemanticTone.Success, true);
                if (_btnHomeShrink != null) {
                    _btnHomeShrink.Visibility = Visibility.Visible;
                    _btnHomeShrink.IsEnabled = true;
                }
                SwitchTab(LauncherTab.Home, false);
            } else if (string.Equals(mode, "config", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("ready");
                _activeDemoMode = "config";
                if (_btnShrinkDisk != null) {
                    _btnShrinkDisk.Visibility = Visibility.Visible;
                    _btnShrinkDisk.IsEnabled = true;
                }
                if (_btnRoRevert != null) {
                    _btnRoRevert.Visibility = Visibility.Visible;
                    _btnRoRevert.IsEnabled = true;
                }
                SwitchTab(LauncherTab.Config, false);
            } else if (string.Equals(mode, "vault_modal", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("config");
                _activeDemoMode = "vault_modal";
                if (_lblVaultModalPath != null) _lblVaultModalPath.Text = LauncherStrings.T("demo.vault.path");
                if (_lstVaultSnapshots != null) {
                    _modalSnapshots.Clear();
                    _lstVaultSnapshots.Items.Clear();
                    var d1 = new SaveSnapshotInfo {
                        FileName = "manual_20261230_214012.zip",
                        Kind = SaveSnapshotKind.Manual,
                        FileCount = 4,
                        TotalBytes = 1929380L,
                        LauncherVersion = _version
                    };
                    var d2 = new SaveSnapshotInfo {
                        FileName = "auto_exit_20261230_191508.zip",
                        Kind = SaveSnapshotKind.AutoExit,
                        FileCount = 4,
                        TotalBytes = 1884160L,
                        LauncherVersion = _version
                    };
                    var d3 = new SaveSnapshotInfo {
                        FileName = "auto_preclean_20261229_230245.zip",
                        Kind = SaveSnapshotKind.AutoPreClean,
                        FileCount = 3,
                        TotalBytes = 1421312L,
                        LauncherVersion = "0.1.4c"
                    };
                    _modalSnapshots.Add(d1);
                    _modalSnapshots.Add(d2);
                    _modalSnapshots.Add(d3);
                    _lstVaultSnapshots.Items.Add(BuildVaultSnapshotRowElement(d1, LauncherStrings.T("demo.vault.t1")));
                    _lstVaultSnapshots.Items.Add(BuildVaultSnapshotRowElement(d2, LauncherStrings.T("demo.vault.t2")));
                    _lstVaultSnapshots.Items.Add(BuildVaultSnapshotRowElement(d3, LauncherStrings.T("demo.vault.t3")));
                    _lstVaultSnapshots.SelectedIndex = 0;
                    if (_lblVaultModalEmpty != null) _lblVaultModalEmpty.Visibility = Visibility.Collapsed;
                    if (_btnVaultRestoreSelected != null) _btnVaultRestoreSelected.IsEnabled = true;
                }
                SetSaveVaultModalVisible(true, false);
            } else if (string.Equals(mode, "shrink_modal", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("config");
                _activeDemoMode = "shrink_modal";
                const long GiB = DiskSpaceBudgeter.GiB;
                _lastShrinkScan = new ShrinkScanSummary {
                    CurrentAssetsBytes = (long)(291.7 * GiB),
                    VolumeFreeBytes = 120L * GiB,
                    G6rgV1Count = 7,
                    G6rgV1Bytes = (long)(44.95 * GiB),
                    G6rgEstSaveBytes = (long)(24.0 * GiB),
                    TtpfZlibCount = 57,
                    TtpfZlibBytes = (long)(72.73 * GiB),
                    TtpfEstSaveBytes = (long)(16.4 * GiB),
                    Reused14LocalCount = 14,
                    Reused14LocalBytes = (long)(57.5 * GiB),
                    Overlaid6LocalCount = 6,
                    Overlaid6LocalBytes = (long)(102.5 * GiB),
                    Overlaid6EstSaveBytes = (long)(39.85 * GiB),
                    Overlaid6L12ExtraSaveBytes = (long)(11.7 * GiB),
                    HasActiveRoReuse = true,
                    DetectedSourceRoDir = @"E:\Xbox_1.0.2.1"
                };
                if (_txtShrinkSource != null) _txtShrinkSource.Text = @"E:\Xbox_1.0.2.1";
                SetShrinkModalRunningState(false, 0.0, LauncherStrings.T("modal.shrink.status_idle"));
                ApplyShrinkScanToModalUi(_lastShrinkScan, true);
                if (_chkShrinkRoReuse != null) _chkShrinkRoReuse.IsChecked = true;
                UpdateShrinkModalEstimatesOnly();
                SetShrinkModalVisible(true, false);
            } else if (string.Equals(mode, "shrink_running", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("shrink_modal");
                _activeDemoMode = "shrink_running";
                SetShrinkModalRunningState(true, 0.62, LauncherStrings.F("modal.shrink.prog_ttpf", 35, 57, "ttdb_maps_3_4.ttpf"));
            } else if (string.Equals(mode, "extngx_modal", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("config");
                _activeDemoMode = "extngx_modal";
                _allowExternalNgx = true;
                _autoSelectExternalNgx = true;
                SyncExtNgxModalFromState(true, true, "nvngx.dll", "assets\\ngx");
                SetExtNgxModalVisible(true, false);
            } else if (string.Equals(mode, "log", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("converting");
                _activeDemoMode = "log";
                _recentLogs.Clear();
                _recentLogs.Enqueue("[15:20:21] " + LauncherStrings.F("log.startup.banner", _version));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.gpu"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.cpu"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.s1"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.s3"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.conv.log2"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.rpf9"));
                _recentLogs.Enqueue(LauncherStrings.T("demo.log.g6rg"));
                _lblLogFooterStatus.Text = LauncherStrings.T("demo.log.footer");
                SwitchTab(LauncherTab.Log, false);
            } else if (string.Equals(mode, "alert", StringComparison.OrdinalIgnoreCase)) {
                InjectDemoUiStateForVerification("ready");
                _activeDemoMode = "alert";
                _adapter = new AdapterInfo { Ok = false, Name = "NVIDIA GeForce RTX 4080", VendorHex = "0x10de", DriverVersion = "555.85", Wave = 32, VramMb = 16384, Missing = LauncherStrings.T("demo.alert.gpu_missing") };
                UpdateGpuLabel();
                _lblRamTitle.Text = LauncherStrings.T("demo.alert.ram_title");
                _lblRamInfo.Text = LauncherStrings.T("demo.alert.ram_info");
                _lblRamBadge.Text = LauncherStrings.T("hw.badge.ram_tight");
                _lblRamBadge.Foreground = FreezeBrush(ColWarn);
                _ramTone = UiSemanticTone.Warning;
                _lblDiskTitle.Text = LauncherStrings.T("demo.alert.disk_title");
                _lblDiskInfo.Text = LauncherStrings.T("demo.alert.disk_info");
                _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_low");
                _lblDiskBadge.Foreground = FreezeBrush(ColErr);
                _diskTone = UiSemanticTone.Error;
                _updatingPaths = true;
                _txtOutput.Text = @"D:\Games\Origin_1.0.2.1\out";
                _updatingPaths = false;
                _lblOutputStatus.Text = LauncherStrings.T("demo.alert.out_status");
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                _lblOutputDriveBadge.Text = LauncherStrings.T("badge.overlap");
                _loadingKbmPrefs = true;
                try {
                    _cmbDisplayMode.SelectedIndex = PresetDisplayModes.Length;
                } finally {
                    _loadingKbmPrefs = false;
                }
                SetCustomResVisible(true);
                _txtCustomRes.Text = "1921x1080";
                _lblDisplayHint.Text = LauncherStrings.T("demo.alert.disp_hint");
                _lblDisplayHint.Foreground = FreezeBrush(ColErr);
                _btnConvert.IsEnabled = false;
                StylePrimaryActionButtons(false, false, false, false);
                ShowErrorImmediate(LauncherStrings.T("demo.alert.error"));
                RefreshHomeTelemetryStrip();
                _lblTelRam.Text = "16 GB RAM";
                _lblTelDisk.Text = @"D:\ SSD 142.5 GB";
                SwitchTab(LauncherTab.Config, false);
            }
        }

        internal void CaptureCurrentVisualToPng(string outPath) {
            CaptureCurrentVisualToPng(outPath, 1.0);
        }

        internal void CaptureCurrentVisualToPng(string outPath, double dpiScale) {
            if (dpiScale <= 0.25 || dpiScale > 4.0) dpiScale = 1.0;
            Directory.CreateDirectory(System.IO.Path.GetDirectoryName(System.IO.Path.GetFullPath(outPath)));
            _rootGrid.Measure(new Size(WindowLogicalWidth, WindowLogicalHeight));
            _rootGrid.Arrange(new Rect(0, 0, WindowLogicalWidth, WindowLogicalHeight));
            _rootGrid.UpdateLayout();
            int pxW = (int)Math.Round(WindowLogicalWidth * dpiScale);
            int pxH = (int)Math.Round(WindowLogicalHeight * dpiScale);
            double dpi = 96.0 * dpiScale;
            var rtb = new RenderTargetBitmap(pxW, pxH, dpi, dpi, PixelFormats.Pbgra32);
            rtb.Render(_rootGrid);
            var enc = new PngBitmapEncoder();
            enc.Frames.Add(BitmapFrame.Create(rtb));
            using (var fs = File.Create(outPath)) {
                enc.Save(fs);
            }
        }

        private void ShowErrorImmediate(string msg) {
            _hasActiveError = true;
            _activeErrorText = msg ?? "";
            string logHint = !string.IsNullOrEmpty(_launcherLogPath) ? _launcherLogPath : LauncherStrings.T("log.default_path");
            string full = LauncherStrings.F("home.err.full", _activeErrorText, logHint);
            if (_lblError != null) _lblError.Text = full;
            if (_pnlConfigError != null) _pnlConfigError.Visibility = Visibility.Visible;
            if (_lblHomeError != null) _lblHomeError.Text = LauncherStrings.F("home.err.prefix", _activeErrorText);
            if (_pnlHomeError != null) _pnlHomeError.Visibility = Visibility.Visible;
            if (_navHomeDot != null) _navHomeDot.Fill = FreezeBrush(ColErr);
        }

        private void HideErrorImmediate() {
            _hasActiveError = false;
            _activeErrorText = "";
            if (_pnlConfigError != null) _pnlConfigError.Visibility = Visibility.Collapsed;
            if (_pnlHomeError != null) _pnlHomeError.Visibility = Visibility.Collapsed;
        }

        // Internal test hooks used strictly by LauncherRegressionTests.cs (never invoked in production)
        internal void SelectDisplayModeIndexForTest(int index) {
            if (_cmbDisplayMode != null && index >= 0 && index < _cmbDisplayMode.Items.Count) {
                _cmbDisplayMode.SelectedIndex = index;
            }
        }

        internal void ApplyCustomResTextForTest(string raw) {
            if (_txtCustomRes != null) _txtCustomRes.Text = raw ?? "";
            OnApplyCustomResClicked(this, EventArgs.Empty);
        }

        internal void SetMouseSensTextForTest(string raw) {
            if (_txtMouseSens != null) _txtMouseSens.Text = raw ?? "";
            OnMouseSensTextCommitted(this, EventArgs.Empty);
        }

        internal void SetInvertYForTest(bool invert) {
            if (_chkInvertY != null) _chkInvertY.IsChecked = invert;
        }

        internal void SetAutoUpdateForTest(bool enabled) {
            if (_chkAutoUpdate != null) _chkAutoUpdate.IsChecked = enabled;
        }

        internal int LanguageComboCount { get { return _cmbLanguage != null ? _cmbLanguage.Items.Count : 0; } }

        internal void SelectLanguageComboIndexForTest(int idx) {
            if (_cmbLanguage != null && idx >= 0 && idx < _cmbLanguage.Items.Count) {
                _cmbLanguage.SelectedIndex = idx;
            }
        }

        internal void SetLanguagePrefForTest(LauncherLanguagePref pref, bool persist) {
            SetLanguagePreference(pref, persist);
        }

        internal void ClickLanguageToggleForTest() {
            OnLanguageToggleClicked(this, EventArgs.Empty);
        }

        internal void SetDesktopSizeForTest(int width, int height) {
            _deskWidth = width;
            _deskHeight = height;
            RefreshHomeTelemetryStrip();
            if (_lblDisplayHint != null) {
                _lblDisplayHint.Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight);
            }
        }

        internal string GetDisplayModeStateForTest() {
            return _displayMode ?? "";
        }

        internal string CollectAllUiVisibleTextForAudit() {
            var sb = new StringBuilder();
            sb.AppendLine(this.Title ?? "");
            CollectTextRecursive(_rootGrid, sb, _pnlInlineLog);
            return sb.ToString();
        }

        private static void CollectTextRecursive(DependencyObject node, StringBuilder sb, Border inlineLogPanel) {
            if (node == null) return;
            // Skip collapsed inline log preview (which holds startup working-directory paths such as repo root).
            if (inlineLogPanel != null && ReferenceEquals(node, inlineLogPanel) && inlineLogPanel.Visibility != Visibility.Visible) {
                return;
            }
            var fe = node as FrameworkElement;
            if (fe != null && fe.ToolTip is string && !string.IsNullOrEmpty((string)fe.ToolTip)) {
                sb.AppendLine((string)fe.ToolTip);
            }
            var tb = node as TextBlock;
            if (tb != null) {
                if (!string.IsNullOrEmpty(tb.Text)) {
                    sb.AppendLine(tb.Text);
                } else if (tb.Inlines != null && tb.Inlines.Count > 0) {
                    foreach (var inl in tb.Inlines) {
                        var run = inl as System.Windows.Documents.Run;
                        if (run != null && !string.IsNullOrEmpty(run.Text)) sb.AppendLine(run.Text);
                    }
                }
            }
            var btn = node as Button;
            if (btn != null && btn.Content is string) sb.AppendLine((string)btn.Content);
            var cmb = node as ComboBox;
            if (cmb != null) {
                foreach (object item in cmb.Items) {
                    if (item != null) sb.AppendLine(item.ToString());
                }
            }
            foreach (object child in LogicalTreeHelper.GetChildren(node)) {
                var dep = child as DependencyObject;
                if (dep != null) CollectTextRecursive(dep, sb, inlineLogPanel);
            }
        }
    }
}
