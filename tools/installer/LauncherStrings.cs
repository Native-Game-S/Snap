using System;
using System.Collections.Generic;
using System.Globalization;
using System.Text.RegularExpressions;

namespace GTA6Launcher {
    internal enum LauncherLanguage {
        ZhCn = 0,
        EnUs = 1
    }

    internal enum LauncherLanguagePref {
        Auto = 0,
        ZhCn = 1,
        EnUs = 2
    }

    internal enum UpdateUiStateKind {
        Idle = 0,
        Checking = 1,
        UpToDate = 2,
        DevOrOlder = 3,
        Downloading = 4,
        Verifying = 5,
        ReadyToApply = 6,
        OfflineOrFailed = 7,
        ManifestInvalid = 8,
        Error = 9,
        RelaunchManual = 10
    }

    /// <summary>
    /// Centralized bilingual (Simplified Chinese / English) resource table for snap launcher.
    /// Single-EXE self-contained (zero external satellite DLLs), C# 5.0 / .NET Framework 4.8 compatible.
    /// </summary>
    internal static class LauncherStrings {
        private static readonly Dictionary<string, string> Zh = new Dictionary<string, string>(StringComparer.Ordinal);
        private static readonly Dictionary<string, string> En = new Dictionary<string, string>(StringComparer.Ordinal);
        private static volatile int _currentLang;

        static LauncherStrings() {
            RegisterAll();
            _currentLang = (int)ResolveDefaultLanguageFromCulture(CultureInfo.CurrentUICulture);
        }

        internal static LauncherLanguage Current {
            get { return (LauncherLanguage)_currentLang; }
            set { _currentLang = (int)value; }
        }

        internal static bool IsEnglish {
            get { return Current == LauncherLanguage.EnUs; }
        }

        internal static LauncherLanguage ResolveDefaultLanguageFromCulture(CultureInfo culture) {
            if (culture != null) {
                string name = culture.Name ?? "";
                if (name.Equals("zh", StringComparison.OrdinalIgnoreCase) ||
                    name.StartsWith("zh-", StringComparison.OrdinalIgnoreCase)) {
                    return LauncherLanguage.ZhCn;
                }
                string two = culture.TwoLetterISOLanguageName ?? "";
                if (two.Equals("zh", StringComparison.OrdinalIgnoreCase)) {
                    return LauncherLanguage.ZhCn;
                }
            }
            return LauncherLanguage.EnUs;
        }

        internal static LauncherLanguagePref ParseLanguagePref(string raw) {
            if (string.IsNullOrWhiteSpace(raw)) return LauncherLanguagePref.Auto;
            string s = raw.Trim().ToLowerInvariant();
            if (s == "auto" || s == "system" || s == "default") return LauncherLanguagePref.Auto;
            if (s == "zh" || s == "zh-cn" || s == "zh-tw" || s == "zh-hk" || s == "zh-sg" ||
                s == "zh-hans" || s == "zh-hant" || s == "cn" || s == "chinese") {
                return LauncherLanguagePref.ZhCn;
            }
            if (s == "en" || s == "en-us" || s == "en-gb" || s == "english") {
                return LauncherLanguagePref.EnUs;
            }
            return LauncherLanguagePref.Auto;
        }

        internal static string FormatLanguagePref(LauncherLanguagePref pref) {
            switch (pref) {
                case LauncherLanguagePref.ZhCn: return "zh";
                case LauncherLanguagePref.EnUs: return "en";
                default: return "auto";
            }
        }

        internal static LauncherLanguage ResolveEffectiveLanguage(LauncherLanguagePref pref, CultureInfo systemUiCulture) {
            if (pref == LauncherLanguagePref.ZhCn) return LauncherLanguage.ZhCn;
            if (pref == LauncherLanguagePref.EnUs) return LauncherLanguage.EnUs;
            return ResolveDefaultLanguageFromCulture(systemUiCulture);
        }

        internal static string T(string key) {
            return T(Current, key);
        }

        internal static string T(LauncherLanguage lang, string key) {
            if (string.IsNullOrEmpty(key)) return "";
            Dictionary<string, string> table = (lang == LauncherLanguage.EnUs) ? En : Zh;
            string val;
            if (table.TryGetValue(key, out val)) return val;
            if (Zh.TryGetValue(key, out val)) return val;
            return key;
        }

        internal static string F(string key, params object[] args) {
            return F(Current, key, args);
        }

        internal static string F(LauncherLanguage lang, string key, params object[] args) {
            string fmt = T(lang, key);
            if (args == null || args.Length == 0) return fmt;
            return string.Format(CultureInfo.InvariantCulture, fmt, args);
        }

        /// <summary>
        /// Localizes missing-capability strings emitted by tools\adapter_probe.exe (which uses Chinese
        /// labels and ideographic comma separator) when running in English UI mode, without altering
        /// the Rust runtime probe binary.
        /// </summary>
        internal static string LocalizeProbeMissing(string raw) {
            return LocalizeProbeMissing(Current, raw);
        }

        internal static string LocalizeProbeMissing(LauncherLanguage lang, string raw) {
            if (string.IsNullOrEmpty(raw) || lang != LauncherLanguage.EnUs) return raw ?? "";
            string s = raw;
            s = s.Replace("100万级着色器可见视图堆(1M ViewHeap)", "1M Shader-Visible View Heap");
            s = s.Replace("网格着色器(Mesh Shader)", "Mesh Shaders");
            s = s.Replace("DXR 1.1 光线追踪", "DXR 1.1 Raytracing");
            s = s.Replace("增强屏障(Enhanced Barriers，需显卡驱动支持)", "Enhanced Barriers (GPU driver support required)");
            s = s.Replace("D3D12 增强屏障 (需显卡驱动支持)", "D3D12 Enhanced Barriers (GPU driver support required)");
            s = s.Replace("Wave32/Wave64 着色器波操作", "Wave32/Wave64 Wave Intrinsics");
            s = s.Replace("、", ", ");
            s = s.Replace("，", ", ");
            s = s.Replace("（", " (");
            s = s.Replace("）", ")");
            return s;
        }

        internal static bool ContainsCjk(string text) {
            if (string.IsNullOrEmpty(text)) return false;
            for (int i = 0; i < text.Length; i++) {
                char c = text[i];
                if ((c >= '\u4E00' && c <= '\u9FFF') ||
                    (c >= '\u3400' && c <= '\u4DBF') ||
                    (c >= '\u3001' && c <= '\u303F') ||
                    (c >= '\uFF01' && c <= '\uFF5E')) {
                    return true;
                }
            }
            return false;
        }

        internal static ICollection<string> AllKeys {
            get { return Zh.Keys; }
        }

        internal static void AuditStringTable(out List<string> issues) {
            issues = new List<string>();
            if (Zh.Count != En.Count) {
                issues.Add(string.Format(CultureInfo.InvariantCulture, "Key count mismatch: Zh={0}, En={1}", Zh.Count, En.Count));
            }
            var placeholderRx = new Regex(@"\{(\d+)(?:[^}]*)\}", RegexOptions.Compiled);
            string[] forbidden = new string[] { "GTA VI", "GTA6", "Rockstar", "dooms" + "day", "doomsdy" };

            foreach (var kv in Zh) {
                string key = kv.Key;
                string zv = kv.Value;
                string ev;
                if (!En.TryGetValue(key, out ev)) {
                    issues.Add("Missing EN key: " + key);
                    continue;
                }
                if (string.IsNullOrEmpty(zv)) issues.Add("Empty ZH value: " + key);
                if (string.IsNullOrEmpty(ev)) issues.Add("Empty EN value: " + key);
                if (ContainsCjk(ev)) {
                    issues.Add("CJK character found in EN value for key '" + key + "': " + ev);
                }
                var zMax = GetMaxPlaceholderIndex(placeholderRx, zv);
                var eMax = GetMaxPlaceholderIndex(placeholderRx, ev);
                if (zMax != eMax) {
                    issues.Add(string.Format(CultureInfo.InvariantCulture,
                        "Placeholder mismatch on key '{0}': ZhMax={1}, EnMax={2}", key, zMax, eMax));
                }
                for (int i = 0; i < forbidden.Length; i++) {
                    if (zv != null && zv.IndexOf(forbidden[i], StringComparison.OrdinalIgnoreCase) >= 0) {
                        issues.Add("Forbidden brand '" + forbidden[i] + "' in ZH key: " + key);
                    }
                    if (ev != null && ev.IndexOf(forbidden[i], StringComparison.OrdinalIgnoreCase) >= 0) {
                        issues.Add("Forbidden brand '" + forbidden[i] + "' in EN key: " + key);
                    }
                }
            }
            foreach (var kv in En) {
                if (!Zh.ContainsKey(kv.Key)) {
                    issues.Add("Missing ZH key: " + kv.Key);
                }
            }
        }

        private static int GetMaxPlaceholderIndex(Regex rx, string s) {
            if (string.IsNullOrEmpty(s)) return -1;
            int max = -1;
            foreach (Match m in rx.Matches(s)) {
                int idx;
                if (int.TryParse(m.Groups[1].Value, NumberStyles.Integer, CultureInfo.InvariantCulture, out idx)) {
                    if (idx > max) max = idx;
                }
            }
            return max;
        }

        private static void Add(string key, string zh, string en) {
            if (Zh.ContainsKey(key) || En.ContainsKey(key)) {
                throw new InvalidOperationException("Duplicate i18n key: " + key);
            }
            Zh[key] = zh;
            En[key] = en;
        }

        private static void RegisterAll() {
            // =========================================================================
            // Window Title & Top Navigation Bar
            // =========================================================================
            Add("win.title", "Snap — 安装与启动器 ({0})", "Snap — Installer & Launcher ({0})");
            Add("nav.home", "启动", "Launch");
            Add("nav.config", "配置与硬件", "Config & HW");
            Add("nav.log", "日志", "Logs");
            Add("top.help", "操作表", "Guide");
            Add("top.min.tooltip", "最小化", "Minimize");
            Add("top.close.tooltip", "关闭", "Close");
            Add("top.lang.btn", "EN", "ZH");
            Add("top.lang.tooltip", "切换为英文界面 (English)", "Switch language to Chinese (Simplified)");

            Add("top.upd.uptodate", "已是最新", "Up to date");
            Add("top.upd.checking", "检查更新中…", "Checking…");
            Add("top.upd.downloading", "下载更新中…", "Downloading…");
            Add("top.upd.verifying", "校验更新中…", "Verifying…");
            Add("top.upd.offline", "离线/未更新", "Offline");
            Add("top.upd.version", "版本 {0}", "v{0}");
            Add("top.upd.restart", "↻ 重启更新", "↻ Update");
            Add("top.upd.restart_ver", "↻ 重启更新 {0}", "↻ Update {0}");

            // =========================================================================
            // 8-Step Filament Labels
            // =========================================================================
            Add("fil.1", "01 校验", "01 Verify");
            Add("fil.2", "02 RPF9", "02 RPF9");
            Add("fil.3", "03 TTPF", "03 TTPF");
            Add("fil.4", "04 G6RG", "04 G6RG");
            Add("fil.5", "05 视频+声音", "05 Video + Audio");
            Add("fil.6", "06 着色器", "06 Shader");
            Add("fil.7", "07 重链接", "07 Relink");
            Add("fil.8", "08 PSO", "08 PSO");

            // =========================================================================
            // Home Stage
            // =========================================================================
            Add("home.subtitle.default",
                "原生本地转译 · 免手柄键鼠与 Xbox 手柄无缝共存",
                "Native local conversion · Controller-free KBM & Xbox gamepad coexist");
            Add("home.subtitle.all_done",
                "8/8 阶段全部就绪 · 原生本地执行 · 免手柄键鼠与 Xbox 手柄无缝共存",
                "8/8 stages ready · Native execution · KBM & Xbox gamepad coexist");
            Add("home.subtitle.pso_refresh",
                "检测到显卡或驱动变更 · 点击“开始游戏”将自动预编译 PSO 后进游戏",
                "GPU/driver change detected · Click Launch Game to auto-refresh PSO");
            Add("home.subtitle.resume",
                "已检测到上次断点（已完成 {0}/8 步），点击“继续转译”将从第 {1}/8 步接着做",
                "Checkpoint found ({0}/8 done) · Click Resume to continue from step {1}/8");
            Add("home.subtitle.game_running",
                "游戏运行中…（原生键鼠 / 手柄均可用；按 F9 标记异常、Alt+Enter 切窗；退出后恢复）",
                "Game running… (KBM & gamepad active; F9 mark issue, Alt+Enter window mode)");

            Add("home.step.init",
                "就绪：请选择 1.0.2.1 游戏本体位置后点击“转译”",
                "Ready: select your 1.0.2.1 source folder, then click Start Convert");
            Add("home.step.all_done",
                "转译已完成（8/8 步全部就绪），可以直接点击“开始游戏”",
                "Conversion complete (8/8 ready). Click Launch Game to play.");
            Add("home.step.pso_refresh",
                "检测到显卡或驱动变更：点击“开始游戏”将先自动预编译 PSO 缓存，编完自动进游戏",
                "GPU or driver changed: clicking Launch Game will auto-refresh PSO cache first");
            Add("home.step.need_output",
                "就绪：请先选择游戏转译目录（建议非系统盘 SSD，需 ≥ 320 GB 空间）",
                "Ready: select an output directory (non-system SSD with ≥ 320 GB free recommended)");
            Add("home.step.need_source",
                "就绪：请先选择 1.0.2.1 游戏本体位置",
                "Ready: select your 1.0.2.1 source game folder");
            Add("home.step.ready_convert",
                "就绪：点击“开始转译”开始本地转换（原件只读，支持断点续做）",
                "Ready: click Start Convert to begin local build (read-only source, resumable)");

            Add("home.err.fix_btn", "前往配置", "Open Config");
            Add("home.err.prefix", "出错了：{0}", "Error: {0}");
            Add("home.err.full",
                "出错了：{0}\n详细日志位置：{1}，可点击“导出日志”发回排查。",
                "Error: {0}\nDetailed log: {1} — click Export Logs to package diagnostics.");

            Add("home.tel.tooltip", "点击进入“配置与硬件”查看与修改详情", "Click to open Config & Hardware details");
            Add("home.tel.gpu_checking", "显卡检测中…", "Probing GPU…");
            Add("home.tel.gpu_err", "显卡异常", "GPU Error");
            Add("home.tel.cpu_checking", "CPU 检测中…", "Probing CPU…");
            Add("home.tel.cpu_unchecked", "CPU 未检", "CPU N/A");
            Add("home.tel.ram_checking", "内存检测中…", "Probing RAM…");
            Add("home.tel.ram_unchecked", "内存未检", "RAM N/A");
            Add("home.tel.disk_checking", "磁盘检测中…", "Probing Disk…");
            Add("home.tel.disk_unset", "待选转译目录", "Select Output");
            Add("home.tel.disk_unchecked", "磁盘未检", "Disk N/A");
            Add("home.tel.res_fmt", "{0}×{1} {2}", "{0}×{1} {2}");
            Add("home.tel.res_windowed", "窗口", "Windowed");
            Add("home.tel.res_borderless", "无边框", "Borderless");
            Add("home.res4k.title",
                "⚠ 开始游戏前请检查分辨率 — 默认：原生 4K (3840×2160 · 100% 渲染)",
                "⚠ CHECK RESOLUTION BEFORE PLAYING — Default: Native 4K (3840×2160 · 100%)");
            Add("home.res4k.body",
                "原生 4K 100% 渲染极耗显卡与显存，中低端显卡可能卡死或掉驱动，请先切换分辨率（当前桌面 {0}×{1}）。",
                "Native 4K (100% scale) heavily taxes GPU & VRAM and may hang mid/low-end GPUs — pick your resolution first (Desktop {0}×{1}).");
            Add("home.res4k.btn_quick", "切换为 {0}×{1}", "Switch to {0}×{1}");
            Add("home.res4k.btn_config", "选择分辨率…", "Pick Resolution…");
            Add("home.tel.kbm_fmt", "键鼠 {0:F2}°", "KBM {0:F2}°");
            Add("home.tel.cpu_zen2", " Zen 2+", " Zen 2+");
            Add("home.tel.cpu_compat", " 兼容版", " Compat");

            Add("home.timing.idle", "已用 --:-- · 剩余 --:--", "Elapsed --:-- · ETA --:--");
            Add("home.timing.all_done", "8/8 全部就绪", "8/8 All Ready");
            Add("home.timing.pso_pending", "7/8 已就绪 · 待刷新 PSO", "7/8 Ready · PSO Refresh");
            Add("home.timing.resume", "断点续做 · {0}/8 已完成", "Resumable · {0}/8 Done");
            Add("home.timing.eta_calc", "计算中…", "Estimating…");
            Add("home.timing.eta_approx", "约 {0}", "~{0}");
            Add("home.timing.active", "已用 {0} · 剩余 {1}", "Elapsed {0} · ETA {1}");

            Add("home.dock.meta.default", "原件只读 · 绝不触碰 290 GB 转译目录", "Read-only source · Never touches 290 GB output");
            Add("home.dock.meta.all_done", "自动更新仅更新启动器 · 绝不触碰转译目录", "Auto-update only updates launcher · Output untouched");
            Add("home.dock.meta.pso", "原件只读 · 支持增量续编 PSO", "Read-only source · Incremental PSO resume supported");
            Add("home.dock.meta.resumable", "支持中途退出后断点续做", "Safe to close anytime · Checkpoint resumable");

            Add("home.btn.convert", "开始转译", "Start Convert");
            Add("home.btn.resume", "继续转译", "Resume Convert");
            Add("home.btn.update_pso", "更新 PSO", "Update PSO");
            Add("home.btn.converted", "✓ 已完成转译", "✓ Converted");
            Add("home.btn.converting_pct", "正在转译 · {0}", "Converting · {0}");
            Add("home.btn.play", "开始游戏", "Launch Game");
            Add("home.btn.play_ready", "▶ 开始游戏", "▶ Launch Game");
            Add("home.btn.saves", "存档管理", "Saves");
            Add("home.btn.saves_tip",
                "打开通用存档管理器：随时切换备份、一键导入其它启动器存档（VIctory / WingVIn / Suspect / mandy / Vodka 等），或导出全启动器通用存档。",
                "Open Universal Save Manager: switch snapshots, import saves from any other launcher (VIctory, WingVIn, Suspect, mandy, Vodka, etc.), or export a universal save ZIP.");
            Add("home.btn.export_logs", "导出日志", "Export Logs");
            Add("home.btn.export_logs_tip",
                "导出反馈日志包（含最新会话日志、遥测、最近 2 张截屏及最近 F9 复现数据，剔除多日旧崩溃与大体积视频；如需视频请点“导出复现包”）",
                "Export feedback ZIP (latest session logs, telemetry, up to 2 screenshots & latest F9 repro data; excludes old crash backlog and large MP4 clips; use Export Repro for video)");
            Add("home.btn.export_repro", "导出复现包", "Export Repro");
            Add("home.btn.export_repro_tip",
                "手动选择单次 F9 标记导出完整复现包（视频 + 截屏 + 遥测 + 输入流 + 存档快照，本地留存、绝不自动外传）。反馈闪退/掉驱动请优先点【导出日志】；若最新场次有崩溃记录，复现包也会在 latest_session/ 一并附带。",
                "Manually pick one F9 mark to export a full repro ZIP (video + PNG + telemetry + input trace + save snapshot; local-only, never auto-uploaded). For crashes or GPU hangs/driver resets, prefer [Export Logs] first; if the latest session has crash records, they are also attached under latest_session/.");
            Add("home.btn.expand_log", "展开日志 ▼", "Show Logs ▼");
            Add("home.btn.collapse_log", "收起日志 ▲", "Hide Logs ▲");
            Add("home.snap.sub.convert", "点击开始转译", "Click to Convert");
            Add("home.snap.sub.resume", "点击继续转译", "Click to Resume");
            Add("home.snap.sub.pso", "点击更新 PSO", "Update PSO");
            Add("home.snap.sub.play", "▶ 点击开始游戏", "▶ Click to Play");
            Add("home.snap.sub.setup", "请先配置目录", "Configure Paths");
            Add("home.snap.sub.busy", "正在转译中…", "Converting…");
            Add("home.snap.tooltip", "点击打响指启动本地转译，就绪后点击直接进入游戏", "Click to snap & convert locally, or launch once ready");

            // =========================================================================
            // Config & Hardware View
            // =========================================================================
            Add("cfg.kicker.paths", "01 // 目录配置与原件校验", "01 // DIRECTORIES & SOURCE VERIFICATION");
            Add("cfg.source.title", "游戏本体位置", "Source Game Folder");
            Add("cfg.source.prompt", "请选择原版 1.0.2.1 游戏目录", "Select original 1.0.2.1 game folder");
            Add("cfg.source.prompt_files",
                "请选择原版 1.0.2.1 游戏目录（含 shaders.rpf 与 levels.rpf）",
                "Select original 1.0.2.1 folder (with shaders.rpf & levels.rpf)");
            Add("cfg.source.tag", "只读原件", "Read-only");
            Add("cfg.browse", "浏览…", "Browse…");

            Add("cfg.output.title", "游戏转译目录", "Output Directory");
            Add("cfg.output.prompt", "请选择转译产物存放目录（需 ≥ 320 GB）", "Select output folder (≥ 320 GB free required)");
            Add("cfg.output.prompt_reserve", "请选择转译产物存放目录（需预留 ≥ 320 GB）", "Select output directory (≥ 320 GB free required)");
            Add("cfg.output.tag", "分离存放", "Separate");
            Add("cfg.output.foot_hint",
                "产物约 290 GB（写入 assets\\ 与 build\\），切勿选在原件目录里",
                "Output is ~290 GB (writes assets\\ & build\\). Never place inside source folder.");

            Add("cfg.kicker.ctrl", "02 // 显示分辨率与原生键鼠", "02 // DISPLAY RESOLUTION & NATIVE KBM");
            Add("cfg.disp.title", "游戏分辨率", "Resolution");
            Add("cfg.disp.badge.borderless", "无边框全屏", "Borderless");
            Add("cfg.disp.badge.windowed", "窗口模式", "Windowed");
            Add("cfg.disp.res4k_pill", "⚠ 原生 4K 100% · 请检查分辨率", "⚠ NATIVE 4K 100% · CHECK RES");
            Add("cfg.disp.item.custom", "自定义…", "Custom…");
            Add("cfg.disp.apply", "应用", "Apply");
            Add("cfg.disp.custom_prompt",
                "请输入 宽x高（偶数，640×360 ~ 7680×4320）后点击“应用”；当前生效：{0}",
                "Enter WxH (even numbers, 640×360 – 7680×4320) and click Apply; active: {0}");
            Add("cfg.disp.custom_invalid",
                "自定义分辨率无效（{0}），已保持为：{1}",
                "Invalid custom resolution ({0}); kept: {1}");
            Add("cfg.disp.err.fmt", "格式无效，请使用 宽x高（例如 1920x1080）", "Invalid format; use WxH (e.g. 1920x1080)");
            Add("cfg.disp.err.posint", "宽高必须为正整数（例如 1920x1080）", "Width & height must be positive integers (e.g. 1920x1080)");
            Add("cfg.disp.err.min", "分辨率不能低于 {0}×{1}", "Resolution must be at least {0}×{1}");
            Add("cfg.disp.err.max", "分辨率不能超过 {0}×{1}", "Resolution cannot exceed {0}×{1}");
            Add("cfg.disp.err.even", "宽与高均须为偶数（例如 1920x1080）", "Width and height must both be even (e.g. 1920x1080)");

            Add("cfg.disp.hint.eq",
                "当前桌面 {0}×{1} | 所选 {2}×{3} = 桌面 → 无边框全屏（原生 100% 渲染，游戏内 Alt+Enter 可切换）",
                "Desktop {0}×{1} | Selected {2}×{3} = Desktop → Borderless Fullscreen (100% native; Alt+Enter toggles)");
            Add("cfg.disp.hint.ge",
                "⚠ 当前桌面 {0}×{1} | 所选 {2}×{3} 为高负荷原生 100% 渲染（无主机 2/3 降采样），中低端显卡可能卡死，请按需下调",
                "⚠ Desktop {0}×{1} | {2}×{3} renders at 100% native scale (no console 2/3 scaling) — heavy GPU/VRAM load; lower if needed");
            Add("cfg.disp.hint.lt",
                "当前桌面 {0}×{1} | 所选 {2}×{3} < 桌面 → 窗口模式（{2}×{3}，游戏内 Alt+Enter 可切换无边框全屏）",
                "Desktop {0}×{1} | Selected {2}×{3} < Desktop → Windowed ({2}×{3}; Alt+Enter toggles borderless)");

            Add("cfg.kbm.title", "原生键鼠（免手柄）", "Native KBM");
            Add("cfg.kbm.coexist", "共存手柄", "Gamepad OK");
            Add("cfg.kbm.sens", "鼠标灵敏度", "Sensitivity");
            Add("cfg.kbm.unit", " °/格", " °/ct");
            Add("cfg.kbm.inverty", "反转鼠标 Y 轴", "Invert Y-Axis");
            Add("cfg.f9.repro", "F9 复现数据录制（默认开）", "F9 Repro Trace (Default ON)");
            Add("cfg.f9.repro_tip",
                "默认开启（可随时关闭）。仅在游戏窗口获得焦点时记录必要游戏键鼠/手柄动作与帧步长（不录后台跨程序按键、F9/F10/Win/Alt+Tab、重绑定或聊天凭据），仅保存在本地 playtests 目录，绝不自动外传。",
                "Enabled by default (can be turned off anytime). Records gameplay KBM/gamepad actions and frame dt ONLY while the game window is focused (never background/cross-app keys, F9/F10/Win/Alt+Tab, rebind, or chat/credentials). Stored locally under playtests and never auto-uploaded.");
            Add("cfg.f9.include_save", "F9 附带内存存档快照（默认开）", "F9 Save Snapshot (Default ON)");
            Add("cfg.f9.include_save_tip",
                "默认开启（可随时关闭）。按 F9 时在内存中静默生成只读存档快照写入本地 mark 目录，绝不修改玩家存档槽位 SARC0000..SARC0015；任务中途快照重载仅回到检查点。",
                "Enabled by default (can be turned off anytime). Creates a silent in-memory read-only snapshot in the local mark folder with zero writes to player save slots SARC0000..SARC0015. Mission snapshots restore to checkpoint only.");
            Add("cfg.lang.title", "界面语言", "Language");
            Add("cfg.lang.auto", "跟随系统", "System Auto");
            Add("cfg.lang.zh", "简体中文", "Chinese (ZH)");
            Add("cfg.lang.en", "English", "English");
            Add("cfg.diag.crash_mode", "GPU 崩溃诊断模式（闪退排障）", "GPU Crash Diagnostics (Troubleshoot)");
            Add("cfg.diag.crash_mode_tip",
                "默认关闭（零额外开销）。遇到 0xDEAD6900 或显卡挂死闪退时可临时开启：仅在正式启动游戏时开启 GPU 指令面包屑、跨队列围栏环、DRED 与 12 秒 TDR 等待（不影响第 8 步预热）。复现后点击「导出日志」提交反馈，排查完毕请关闭。",
                "Off by default (zero overhead). Enable temporarily when reproducing GPU hangs (0xDEAD6900 / TDR): activates GPU breadcrumbs, cross-queue sync ring, DRED, and 12s TDR wait for gameplay only (never affects Step 8 prewarm). Click Export Logs after reproducing, then turn back off.");

            Add("cfg.upd.auto", "自动更新", "Auto-Update");
            Add("cfg.upd.check", "检查更新", "Check Updates");
            Add("cfg.upd.apply", "↻ 重启更新", "↻ Restart");
            Add("cfg.upd.cur_ver", "当前版本：{0}", "Version: {0}");
            Add("cfg.upd.disabled_ver", "当前版本：{0}（不自动更新，请点「检查更新」手动更新）", "Version: {0} (Auto-update off; click Check Updates to update)");

            Add("cfg.kicker.hw", "03 // 环境与硬件检测", "03 // ENVIRONMENT & HARDWARE");
            Add("cfg.hw.checking", "检测中…", "Checking…");
            Add("cfg.hw.gpu_key", "显卡信息", "GPU");
            Add("cfg.hw.gpu_init", "正在检测显卡与 D3D12 能力…", "Probing GPU & D3D12 capabilities…");
            Add("cfg.hw.cpu_key", "处理器", "CPU");
            Add("cfg.hw.cpu_init", "正在检测 CPU 型号与指令集…", "Probing CPU model & instruction sets…");
            Add("cfg.hw.ram_key", "系统内存", "RAM");
            Add("cfg.hw.ram_init", "正在检测…", "Checking…");
            Add("cfg.hw.disk_key", "磁盘空间", "Disk");
            Add("cfg.hw.disk_init", "正在检测…", "Checking…");
            Add("cfg.hw.summary.err", "{0}/4 异常", "{0}/4 ISSUE");
            Add("cfg.hw.summary.warn", "{0}/4 通过 · {1} 提醒", "{0}/4 OK · {1} WARN");
            Add("cfg.hw.summary.pass", "{0}/4 PASS", "{0}/4 PASS");

            Add("cfg.foot.saved", "配置自动保存至 launcher_prefs.txt", "Auto-saved to launcher_prefs.txt");
            Add("cfg.foot.back", "返回启动舞台", "Back to Launch");

            // =========================================================================
            // Hardware Status & Badges
            // =========================================================================
            Add("hw.badge.ok", "通过", "OK");
            Add("hw.badge.warn", "注意", "WARN");
            Add("hw.badge.fail", "不满足", "FAIL");
            Add("hw.badge.err", "异常", "ERR");
            Add("hw.badge.zen2", "Zen 2+", "Zen 2+");
            Add("hw.badge.compat", "兼容版", "Compat");
            Add("hw.badge.ram_rec", "推荐", "Rec.");
            Add("hw.badge.ram_tight", "偏紧", "Tight");
            Add("hw.badge.ram_low", "不足", "Low");
            Add("hw.badge.unchecked", "未检", "N/A");
            Add("hw.badge.disk_unset", "待选", "Unset");
            Add("hw.badge.disk_ready", "就绪", "Ready");
            Add("hw.badge.disk_ok", "充足", "OK");
            Add("hw.badge.disk_low", "不足", "Low");

            Add("cpu.profile.zen2", "AMD 专用版（Zen 2+ 原生指令）", "AMD Native (Zen 2+ instructions)");
            Add("cpu.profile.compat", "兼容版（Intel/通用 CPU）", "Compat (Intel / Generic x64)");
            Add("cpu.title.not_found", "CPU 未检出", "CPU Not Detected");
            Add("cpu.info.not_found",
                "未能检测 CPU 能力（请确认 tools\\adapter_probe.exe 完整）",
                "Failed to probe CPU (verify tools\\adapter_probe.exe is intact)");
            Add("cpu.info.ok", "执行文件：{0} | 满足要求", "Build: {0} | Requirements met");
            Add("cpu.info.missing_default", "缺少必需 CPU 指令集", "Missing required CPU instruction sets");
            Add("cpu.info.fail", "不满足要求（缺少：{0}）", "Unsupported (Missing: {0})");
            Add("cpu.unknown", "未知 CPU", "Unknown CPU");

            Add("gpu.title.err", "显卡检测异常", "GPU Probe Error");
            Add("gpu.unknown", "未知显卡", "Unknown GPU");
            Add("gpu.wave.unknown", "未知Wave", "Unknown Wave");
            Add("gpu.vram_fmt", "{0:F1} GB 显存", "{0:F1} GB VRAM");
            Add("gpu.info.ok", "驱动 {0} · {1} · {2}{3}", "Driver {0} · {1} · {2}{3}");
            Add("gpu.info.missing_default", "不支持必需的 D3D12 特性", "Missing required D3D12 features");
            Add("gpu.info.fail", "驱动 {0} · {1} | 缺少：{2}", "Driver {0} · {1} | Missing: {2}");
            Add("gpu.probe.missing_exe",
                "未找到 tools\\adapter_probe.exe，压缩包可能解压不完整。",
                "Missing tools\\adapter_probe.exe. Please re-extract the package completely.");
            Add("gpu.probe.exit_err",
                "显卡检测失败（退出码 {0}），请查看日志。",
                "GPU probe failed (exit code {0}). Check logs for details.");
            Add("gpu.probe.start_err", "无法启动硬件检测：{0}", "Unable to start hardware probe: {0}");
            Add("gpu.advisory.nv",
                " | 注意：N 卡 Wave32 死锁着色器修复已合入但当前仍无法正常进入游戏（实机待验证，可能卡顿/花屏，修复进行中）",
                " | Note: NVIDIA Wave32 deadlock fix merged; full hardware verification & perf fixes still in progress");
            Add("gpu.advisory.vram_low",
                " | 警告：低于最低配置（12 GB 显存），1440p 默认画质可能因显存/内存不足被终止，建议改用 1080p 或更高显存显卡",
                " | Warning: below 12 GB VRAM minimum; 1440p max may hit OOM guard — use 1080p or ≥ 12 GB GPU");

            Add("ram.title.fmt", "{0:F1} GB（可用 {1:F1} GB）", "{0:F1} GB ({1:F1} GB free)");
            Add("ram.title.unchecked", "未能检测", "Unavailable");
            Add("ram.status.unchecked",
                "系统内存：未能检测（最低 16 GB，推荐 32 GB）",
                "System RAM: Unavailable (Min 16 GB, Rec. 32 GB)");
            Add("ram.status.below_min",
                "系统内存：{0:F1} GB（当前可用 {1:F1} GB）| 低于 16 GB 最低要求（建议 ≥ 32 GB，否则可能保护退出）",
                "RAM: {0:F1} GB ({1:F1} GB free) | Below 16 GB min (32 GB+ recommended; may trigger OOM guard)");
            Add("ram.status.tight",
                "系统内存：{0:F1} GB（当前可用 {1:F1} GB）| 满足 16 GB 最低要求（推荐 32 GB；游玩前建议关闭高内存后台）",
                "RAM: {0:F1} GB ({1:F1} GB free) | Meets 16 GB min (32 GB rec.; close heavy background apps)");
            Add("ram.status.ok",
                "系统内存：{0:F1} GB（当前可用 {1:F1} GB）| 满足推荐要求（≥ 32 GB）",
                "RAM: {0:F1} GB ({1:F1} GB free) | Meets recommended spec (≥ 32 GB)");

            Add("disk.title.unset", "未选择转译目录", "Output Directory Not Set");
            Add("disk.info.unset",
                "请先选择游戏转译目录（需预留 ≥ 320 GB，建议非系统盘 SSD）",
                "Select an output folder (≥ 320 GB free; non-system SSD recommended)");
            Add("disk.title.fmt", "目标盘 {0} {1}· {2:F1} GB", "Drive {0} {1}· {2:F1} GB");
            Add("disk.info.done", "已完成转译，剩余空间充足", "Conversion complete; sufficient free space");
            Add("disk.info.ok", "需预留约 {0:F1} GB — 空间充足", "Requires ~{0:F1} GB — sufficient space");
            Add("disk.info.low",
                "不足所需的约 {0:F1} GB（还差 {1:F1} GB），请改选空间充足的硬盘！",
                "Needs ~{0:F1} GB ({1:F1} GB short) — choose a drive with more free space!");
            Add("disk.title.err", "磁盘检测失败", "Disk Check Failed");
            Add("disk.info.err", "检测失败（{0}）", "Check failed ({0})");

            // =========================================================================
            // Log View
            // =========================================================================
            Add("log.btn.compact", "折叠为精简日志", "Compact View");
            Add("log.btn.full", "展开完整日志", "Full Logs");
            Add("log.default_path", "转译目录\\build\\launcher.log", "<output>\\build\\launcher.log");
            Add("log.footer.ready", "就绪 · 实时日志自动落盘至 launcher.log", "Ready · Live logs auto-saved to launcher.log");

            // =========================================================================
            // Help Modal Overlay (Guide & Requirements)
            // =========================================================================
            Add("help.close", "关闭", "Close");
            Add("help.title", "操作表与配置要求 ({0})", "Controls & System Requirements ({0})");
            Add("help.subtitle",
                "snap · 全量原生键鼠（免手柄可玩，与 Xbox 手柄无缝共存）+ 当前版本实测硬件口径",
                "snap · Full native KBM (controller-free, coexists with Xbox gamepad) & hardware requirements");
            Add("help.footer",
                "键鼠灵敏度、反转 Y 轴、提示图标与全部自定义改键均已并入游戏原生“设置 → 控制方案 → 键盘鼠标”；完整说明见根目录 使用教程.txt（英文见 README.en.md）。",
                "Mouse sensitivity, Y-invert, button prompts & keybinds are in Settings → Controls → Keyboard & Mouse. Full guide: README.en.md");

            Add("help.kicker.req", "01 // 当前版本配置要求", "01 // SYSTEM REQUIREMENTS");
            Add("help.req.os.k", "操作系统", "OS");
            Add("help.req.os.v",
                "64 位 Windows 10 2004 (19041)+ / Windows 11（推荐 Win11 22H2+，随包附带 Agility SDK，需驱动支持增强屏障）",
                "64-bit Win 10 2004 (19041)+ / Win 11 (22H2+ rec.; Agility SDK bundled; driver must support Enhanced Barriers)");
            Add("help.req.cpu.k", "处理器", "CPU");
            Add("help.req.cpu.v",
                "AVX2/FMA/F16C/BMI1/2/ADX/AES-NI（Intel 6 代+ / Ryzen 1000+，Zen 2+ 原生优化）",
                "AVX2/FMA/F16C/BMI1/2/ADX/AES-NI (Intel 6th Gen+ / Ryzen 1000+; Zen 2+ native path)");
            Add("help.req.gpu.k", "显卡驱动", "GPU");
            Add("help.req.gpu.v",
                "AMD RX 6000/7000/9000（RX 9070 实测可玩）；N 卡当前仍无法正常进入游戏（可尝试但可能卡顿/花屏，修复进行中）",
                "AMD RX 6000/7000/9000 (verified playable on RX 9070); NVIDIA GPUs cannot reliably enter gameplay yet (stutter/artifacts possible; fix in progress)");
            Add("help.req.vram.k", "显存容量", "VRAM");
            Add("help.req.vram.v",
                "最低 12 GB，推荐 16 GB+（1440p 实测约 8.6–9.9 GiB；8 GB 显存低于最低配置，1440p 可能被保护性终止，建议 1080p 或更高显存显卡）",
                "Min 12 GB, Rec. 16 GB+ (~8.6–9.9 GiB at 1440p; 8 GB is below min & may OOM — use 1080p or ≥ 12 GB GPU)");
            Add("help.req.ram.k", "系统内存", "RAM");
            Add("help.req.ram.v",
                "最低 16 GB（需 ≥16 GB 页面文件），强烈推荐 32 GB",
                "Min 16 GB (with ≥ 16 GB pagefile); 32 GB strongly recommended");
            Add("help.req.disk.k", "磁盘与依赖", "Storage");
            Add("help.req.disk.v",
                "转译目标盘预留 ≥ 320 GB（推荐 SSD）；零额外运行库，自动更新不触碰转译目录",
                "≥ 320 GB free on target drive (SSD rec.); zero extra runtimes; auto-update never touches output");

            Add("help.kicker.kbm", "02 // 全量原生键鼠操作表（游戏内可改键）", "02 // NATIVE KBM CONTROLS (REBINDABLE)");
            Add("help.kbm.wasd", "步行移动 / 载具驾驶 / 菜单方向", "Move / Drive / Menu Nav");
            Add("help.kbm.shift_space", "奔跑 / 跳跃 / 载具手刹 / 长按跳播过场", "Sprint / Jump / Handbrake / Hold Skip");
            Add("help.kbm.lmb_key", "左键", "LMB");
            Add("help.kbm.rmb_key", "右键", "RMB");
            Add("help.kbm.mouse", "射击开火 / 瞄准（滚轮切武器、Tab 武器轮）", "Fire / Aim (Wheel Swap, Tab Wheel)");
            Add("help.kbm.efr", "交互 / 上下车 / 换弹（H 车灯/车顶）", "Interact / Vehicle / Reload (H Lights)");
            Add("help.kbm.qcv", "掩体 / 蹲伏 / 切换视角（M 大地图拖拽缩放）", "Cover / Crouch / Camera (M Map)");
            Add("help.kbm.escp", "暂停菜单（设置 → 控制方案 → 键盘鼠标改键）", "Pause Menu (Settings → Controls)");
            Add("help.kbm.altenter", "无边框全屏 ↔ 窗口切换", "Toggle Borderless ↔ Windowed");
            Add("help.kbm.f9", "问题标记（默认 15 秒回放 + 截屏 + 遥测；复现输入/存档需在设置手动开启）", "Issue Marker (Default: 15s Clip + PNG + Stats; opt-in repro in Settings)");
            Add("help.kbm.f10", "性能监控 OSD 开关", "Toggle Performance OSD");
            Add("help.kbm.altf4", "安全退出并归档日志", "Safe Exit & Archive Logs");

            // =========================================================================
            // Path Validation, Risky Locations & Folder Browser Dialogs
            // =========================================================================
            Add("risk.desktop", "桌面目录", "Desktop folder");
            Add("risk.public_desktop", "公共桌面目录", "Public Desktop folder");
            Add("risk.downloads", "下载目录", "Downloads folder");
            Add("risk.onedrive", "OneDrive 同步目录", "OneDrive sync folder");
            Add("risk.temp", "系统临时目录", "System Temp folder");
            Add("risk.sysdrive", "系统盘 ({0})", "System drive ({0})");
            Add("risk.fallback", "空间或路径受限目录", "space- or path-restricted folder");
            Add("risk.sysdrive_or_desktop", "系统盘/桌面", "system drive/Desktop");

            Add("dlg.browse_source",
                "请选择 1.0.2.1 原始游戏目录（包含 shaders.rpf 与 levels.rpf）",
                "Select the original 1.0.2.1 game directory (containing shaders.rpf & levels.rpf)");
            Add("dlg.browse_output",
                "请选择游戏转译输出目录（将在此目录创建 assets\\ 与 build\\，建议选非系统盘 SSD 且剩余空间 ≥ 320 GB）",
                "Select the conversion output directory (creates assets\\ & build\\; non-system SSD with ≥ 320 GB free recommended)");

            Add("badge.unset", "未选择", "Unset");
            Add("badge.bad_path", "路径无效", "Invalid");
            Add("badge.no_root", "禁选根目录", "No Root");
            Add("badge.drive_not_ready", "盘符未就绪", "Not Ready");
            Add("badge.bad_drive", "盘符无效", "Bad Drive");
            Add("badge.no_nest", "禁止嵌套", "No Nesting");
            Add("badge.overlap", "目录重叠", "Overlap");
            Add("badge.too_long", "路径过长", "Too Long");

            Add("val.err_prefix", "错误：{0}", "Error: {0}");
            Add("val.out.hint_risky_launcher",
                "提示：启动器位于{0}，请点“浏览…”选独立转译目录",
                "Tip: Launcher is in {0}; click Browse… to pick a separate output folder");
            Add("val.out.invalid_fmt",
                "转译目录格式无效，请选择本地磁盘上的完整目录路径（例如 E:\\Snap）。",
                "Invalid output path. Select a full local folder path (e.g. E:\\Snap).");
            Add("val.out.no_drive_root",
                "请不要直接选择磁盘根目录（例如 {0}），请新建或选择一个子文件夹（例如 {1}）。",
                "Do not select a bare drive root (e.g. {0}). Choose a subfolder instead (e.g. {1}).");
            Add("val.out.drive_not_ready",
                "磁盘 {0} 尚未就绪或不存在，请选择可用的本地硬盘。",
                "Drive {0} is not ready or missing. Select an available local drive.");
            Add("val.out.drive_invalid",
                "磁盘 {0} 不存在或不可访问，请重新选择游戏转译目录。",
                "Drive {0} does not exist or is inaccessible. Choose another output directory.");
            Add("val.out.no_nested",
                "转译目录不能放在启动器内部子目录（tools/scripts/assets/build）中，请另选独立文件夹。",
                "Output directory cannot be inside launcher subfolders (tools/scripts/assets/build). Choose a separate folder.");
            Add("val.out.overlap",
                "游戏转译目录与原件目录重叠！请选择独立目录，避免污染 1.0.2.1 游戏原件。",
                "Output directory overlaps source folder! Choose a separate directory to keep 1.0.2.1 source files untouched.");
            Add("val.out.path_too_long",
                "当前游戏转译目录路径过长（assets 路径 {0} 字节，上限 119 字节），请点击“浏览…”改选更短的目录（例如 E:\\Game）。",
                "Output path is too long (assets path is {0} bytes, limit 119 bytes). Click Browse… to pick a shorter folder (e.g. E:\\Game).");
            Add("val.out.existing",
                "✓ 已有转译目录（{0}，{1}/{2} 步就绪）",
                "✓ Existing output ({0}, {1}/{2} steps ready)");
            Add("val.out.risky_warn",
                "注意：位于{0}，建议改到其他空间充足的硬盘",
                "Note: located on {0}; a spacious secondary drive is recommended");
            Add("val.out.recommended",
                "✓ 已推荐 {0} 独立转译目录",
                "✓ Recommended {0} separate output directory");
            Add("val.out.same_dir", "与启动器同目录", "Same folder as launcher");
            Add("val.out.separate_dir", "独立转译目录", "Separate output directory");
            Add("val.out.ok_fmt", "✓ {0} [{1}]", "✓ {0} [{1}]");

            Add("val.src.not_exist",
                "目录不存在，请重新选择 1.0.2.1 原版游戏目录。",
                "Directory does not exist. Please select a valid 1.0.2.1 source folder.");
            Add("val.src.overlap_launcher",
                "原件目录与启动器所在目录重叠！请将本测试包解压到独立目录，不要放在原件目录里面。",
                "Source folder overlaps launcher folder! Extract the launcher into its own separate directory.");
            Add("val.src.overlap_output",
                "原件目录与游戏转译目录重叠！请将游戏转译目录选为独立文件夹，避免污染原件目录。",
                "Source folder overlaps output directory! Choose a separate output folder so source files stay clean.");
            Add("val.src.missing_inputs",
                "缺少 scripts\\inputs.csv 清单文件，请重新完整解压测试包。",
                "Missing scripts\\inputs.csv manifest. Please re-extract the launcher archive.");
            Add("val.src.not_valid_1021",
                "该目录不是有效的 1.0.2.1 原件目录（缺少 game_scarlett_master.exe / shaders.rpf / levels.rpf）。",
                "Not a valid 1.0.2.1 source folder (missing game_scarlett_master.exe / shaders.rpf / levels.rpf).");
            Add("val.src.mismatch_item",
                "{0}（期望 {1:N0} 字节，实际 {2:N0} 字节）",
                "{0} (expected {1:N0} bytes, actual {2:N0} bytes)");
            Add("val.src.missing_files",
                "原件目录缺少 {0} 个文件（例如：{1}），请确认 1.0.2.1 原版文件完整。",
                "Source folder is missing {0} file(s) (e.g. {1}). Verify your 1.0.2.1 files are complete.");
            Add("val.src.size_mismatch",
                "有 {0} 个文件大小与 1.0.2.1 原版不符，可能不是 1.0.2.1 版本：{1}",
                "{0} file(s) do not match 1.0.2.1 expected sizes (may be wrong version): {1}");
            Add("val.src.ok",
                "✓ 已通过 {0}/{0} 项 1.0.2.1 预检（只读）",
                "✓ Passed {0}/{0} 1.0.2.1 pre-check (read-only)");

            // =========================================================================
            // Auto-Update & JSON Manifest Messages
            // =========================================================================
            Add("json.root_brace", "清单 JSON 必须以对象 '{' 开头", "Manifest JSON must start with object '{'");
            Add("json.trailing", "清单 JSON 末尾存在多余内容", "Unexpected trailing content after manifest JSON");
            Add("json.colon", "JSON 缺少冒号", "JSON missing ':'");
            Add("json.obj_unclosed", "JSON 对象未闭合", "Unterminated JSON object");
            Add("json.obj_sep", "JSON 对象分隔符非法", "Invalid JSON object separator");
            Add("json.arr_unclosed", "JSON 数组未闭合", "Unterminated JSON array");
            Add("json.arr_sep", "JSON 数组分隔符非法", "Invalid JSON array separator");
            Add("json.eof", "JSON 意外结束", "Unexpected end of JSON");
            Add("json.num", "JSON 数字格式无效", "Invalid JSON number");
            Add("json.frac", "JSON 小数格式无效", "Invalid JSON fraction");
            Add("json.exp", "JSON 指数格式无效", "Invalid JSON exponent");
            Add("json.num_overflow", "JSON 数值溢出或无效", "JSON number overflow or invalid");
            Add("json.unexpected_char", "JSON 遇到意外字符 '{0}'", "Unexpected JSON character '{0}'");
            Add("json.expect_str", "JSON 期望字符串", "JSON expected string");
            Add("json.ctrl_char", "JSON 字符串含未转义控制字符", "Unescaped control character in JSON string");
            Add("json.esc_unclosed", "JSON 转义未闭合", "Unterminated JSON escape");
            Add("json.u_short", "JSON \\u 转义长度不足", "Short JSON \\u escape");
            Add("json.u_hex", "JSON \\u 转义非十六进制", "Non-hex JSON \\u escape");
            Add("json.esc_unknown", "JSON 未知转义字符", "Unknown JSON escape sequence");
            Add("json.str_unclosed", "JSON 字符串未闭合", "Unterminated JSON string");

            Add("upd.manifest.empty", "清单内容为空", "Update manifest is empty");
            Add("upd.manifest.no_version", "清单缺少有效 version 字段", "Manifest missing valid 'version' field");
            Add("upd.manifest.no_seq", "清单缺少有效正整数 seq 字段", "Manifest missing positive integer 'seq' field");
            Add("upd.manifest.no_url", "清单缺少有效 url 字段", "Manifest missing valid 'url' field");
            Add("upd.manifest.url_scheme", "清单 url 必须以 https:// 或 http:// 开头", "Manifest 'url' must start with https:// or http://");
            Add("upd.manifest.no_sha", "清单缺少有效 64 位 SHA-256 字段", "Manifest missing valid 64-char 'sha256' field");
            Add("upd.manifest.no_size", "清单缺少有效 size 字段（须在 1B..512MB 内）", "Manifest missing valid 'size' field (1B..512MB)");
            Add("upd.manifest.bad_published", "清单 published 字段不是有效 ISO 时间", "Manifest 'published' is not a valid ISO timestamp");

            Add("upd.cmp.invalid", "远端清单版本信息无效", "Invalid remote manifest version info");
            Add("upd.cmp.same_ver", "版本号一致", "Same version");
            Add("upd.cmp.same_seq", "seq 相同 ({0})", "Same seq ({0})");
            Add("upd.cmp.older_seq", "远端 seq ({0}) 低于本地 ({1})，不回退", "Remote seq ({0}) < local ({1}); skipping downgrade");
            Add("upd.cmp.dev_skip", "开发版本无 build_meta，跳过自动更新", "Dev build without build_meta; auto-update skipped");
            Add("upd.cmp.semver", "语义版本 {0} -> {1}", "SemVer {0} -> {1}");
            Add("upd.cmp.older_ver", "远端版本 ({0}) 低于本地 ({1})，不回退", "Remote version ({0}) < local ({1}); skipping downgrade");
            Add("upd.cmp.legacy_no_seq", "旧版无 seq（{0} -> {1}, seq={2}）", "Legacy build without seq ({0} -> {1}, seq={2})");

            Add("upd.fetch.empty_url", "更新源 URL 为空", "Update feed URL is empty");
            Add("upd.fetch.too_large", "清单文件超过 1 MB 上限", "Manifest exceeds 1 MB limit");
            Add("upd.fetch.timeout", "连接或请求超时", "Connection or request timed out");
            Add("upd.fetch.req_timeout", "请求超时", "Request timed out");

            Add("upd.dl.http_err", "下载返回 HTTP {0}", "Download returned HTTP {0}");
            Add("upd.dl.size_mismatch", "下载文件大小不符（服务器={0}, 清单={1}）", "Download size mismatch (server={0}, manifest={1})");
            Add("upd.dl.canceled", "用户取消下载", "Download canceled by user");
            Add("upd.dl.size_exceeded", "下载字节数超过清单声明大小", "Downloaded bytes exceeded manifest size");
            Add("upd.dl.incomplete", "校验失败：文件不完整（{0}/{1} B）", "Verification failed: incomplete file ({0}/{1} B)");
            Add("upd.dl.sha_mismatch", "校验失败：SHA-256 不匹配（实际 {0}）", "Verification failed: SHA-256 mismatch (got {0})");
            Add("upd.dl.failed", "下载失败：{0}", "Download failed: {0}");

            Add("upd.zip.empty_path", "ZIP 条目路径为空", "Empty ZIP entry path");
            Add("upd.zip.abs_path", "ZIP 条目包含绝对路径或盘符: {0}", "ZIP entry has absolute path or drive letter: {0}");
            Add("upd.zip.empty_seg", "ZIP 条目含非法空路径段: {0}", "ZIP entry has empty path segment: {0}");
            Add("upd.zip.traversal", "ZIP 条目存在路径穿越（zip-slip）: {0}", "ZIP entry path traversal (zip-slip): {0}");
            Add("upd.zip.invalid_path", "ZIP 条目路径无效: {0}", "Invalid ZIP entry path: {0}");
            Add("upd.stage.missing_dir", "暂存目录不存在", "Staging directory does not exist");
            Add("upd.stage.missing_file", "包结构不完整，缺少必要文件: {0}", "Incomplete package; missing required file: {0}");
            Add("upd.stage.ver_mismatch", "包内 version.txt ({0}) 与清单 ({1}) 不一致", "Package version.txt ({0}) mismatches manifest ({1})");
            Add("upd.stage.disallowed", "包内包含不允许的条目或路径: {0}", "Package contains disallowed entry: {0}");
            Add("upd.stage.zipslip_dest", "ZIP 条目目标越界（zip-slip）: {0}", "ZIP entry escapes target dir (zip-slip): {0}");
            Add("upd.stage.extract_err", "解包或校验失败：{0}", "Extract or validation failed: {0}");
            Add("upd.apply.busy", "转译进行中或游戏运行中，暂不应用更新（待空闲或下次启动后再应用）", "Conversion or game is running; update deferred until idle");
            Add("upd.apply.disallowed", "暂存目录包含不允许替换的文件: {0}", "Staging contains disallowed file: {0}");
            Add("upd.apply.rollback", "替换失败并已回滚：{0}", "Replace failed and rolled back: {0}");

            Add("upd.ui.checking", "检查更新中…", "Checking for updates…");
            Add("upd.ui.check_fail_manual", "检查失败：{0}", "Check failed: {0}");
            Add("upd.ui.check_fail_auto", "当前版本：{0}（离线/检查失败）", "Version: {0} (Offline / check failed)");
            Add("upd.ui.manifest_fail_manual", "清单无效：{0}", "Invalid manifest: {0}");
            Add("upd.ui.manifest_fail_auto", "当前版本：{0}（清单解析失败）", "Version: {0} (Manifest parse error)");
            Add("upd.ui.uptodate", "已是最新（{0}）", "Up to date ({0})");
            Add("upd.ui.ver_reason", "当前版本：{0}（{1}）", "Version: {0} ({1})");
            Add("upd.ui.downloading", "发现新版本 {0} → {1}，下载中 {2}%…", "Update {0} → {1}, downloading {2}%…");
            Add("upd.ui.failed", "更新失败：{0}", "Update failed: {0}");
            Add("upd.ui.verifying", "正在校验并解包 {0}…", "Verifying & unpacking {0}…");
            Add("upd.ui.ready", "更新就绪（{0} → {1}），点“重启更新”生效", "Update ready ({0} → {1}) — click Restart");
            Add("upd.ui.no_staged", "未找到已就绪的更新包，请重新检查更新", "No staged update found; please check again");
            Add("upd.ui.relaunch_manual", "更新已替换完成，请手动重新打开启动器", "Update installed; please reopen the launcher");

            // =========================================================================
            // Modal MessageBoxes
            // =========================================================================
            Add("msg.close_busy.title", "确认中断", "Confirm Exit");
            Add("msg.close_busy.body",
                "正在执行转译或管线预编译，确定要停止并关闭窗口吗？\n已完成的步骤会保留断点，下次打开可继续。",
                "Conversion or pipeline prewarm is in progress. Stop and close now?\nCompleted steps are checkpointed and can be resumed later.");

            Add("msg.upd_apply.title", "应用更新", "Apply Update");
            Add("msg.upd_apply.notes", "\n更新内容：{0}", "\nRelease notes: {0}");
            Add("msg.upd_apply.body",
                "已下载并校验通过新版本：{0} → {1}{2}\n\n仅替换启动器目录小文件，绝不触碰您的游戏转译目录。\n是否立即应用更新并重启启动器？",
                "New version downloaded & verified: {0} → {1}{2}\n\nOnly small launcher files will be replaced; your game output folder is never touched.\nApply update and restart launcher now?");

            Add("msg.upd_busy.title", "暂不可更新", "Update Deferred");
            Add("msg.upd_busy.body",
                "当前正在转译或运行游戏，暂不可应用更新。\n请等待结束后再点击“重启更新”。",
                "Cannot apply update while converting or running the game.\nPlease wait until finished, then click Restart.");

            Add("msg.upd_fail.title", "更新失败", "Update Failed");
            Add("msg.upd_fail.body",
                "应用更新失败（已自动回滚保留原版本）：\n{0}",
                "Failed to apply update (automatically rolled back to previous version):\n{0}");

            Add("msg.risky_out.title", "确认转译目录", "Confirm Output Directory");
            Add("msg.risky_out.body",
                "当前游戏转译目录位于{0}：\n{1}\n\n完整转译将写入约 290 GB 文件，强烈建议先点“浏览…”换到其他空间充足的固态硬盘（例如 E:\\Snap）。\n\n确定仍要转译到当前目录吗？",
                "Output directory is on {0}:\n{1}\n\nFull conversion writes ~290 GB. A secondary SSD with plenty of free space (e.g. E:\\Snap) is strongly recommended.\n\nContinue converting to this folder anyway?");

            Add("msg.dup_cooked.title", "检测到本机已有旧转译目录", "Existing Converted Folder Detected");
            Add("msg.dup_cooked.body",
                "检测到本机已存在另一个转译目录（已占约 {0:F1} GB）：\n{1}\n\n如果直接转译到新目录：\n{2}\n会导致本机同时存在两份文件（约 580 GB）并可能耗尽硬盘空间！\n\n• 点【是 (Yes)】：自动先把旧目录存档备份到安全保险箱并迁移到新目录，再清理旧目录转译文件\n• 点【否 (No)】：直接切换到旧目录复用已有转译文件（推荐，省空间省时间）\n• 点【取消 (Cancel)】：取消操作",
                "Another converted folder already exists on this PC (~{0:F1} GB):\n{1}\n\nConverting into the new folder:\n{2}\nwill keep TWO full copies (~580 GB) and may run out of disk space!\n\n• Click [Yes]: Automatically back up & migrate old saves to the Save Vault and new folder, then clean old converted files\n• Click [No]: Switch to the existing folder and reuse it (Recommended, saves space & time)\n• Click [Cancel]: Cancel");

            Add("msg.export.title", "导出日志", "Export Logs");
            Add("msg.export.empty", "当前还没有可导出的运行日志。", "There are no logs available to export yet.");
            Add("msg.export.ok_title", "导出日志成功", "Logs Exported");
            Add("msg.export.ok_body",
                "反馈日志已导出到：\n{0}\n\n请私下发送此压缩包，并附显卡型号、驱动版本和复现步骤。\n（日志可能含本机路径，请勿公开发布；切勿发送游戏文件或存档。）",
                "Feedback logs exported to:\n{0}\n\nPlease share this ZIP privately with your GPU model, driver version, and repro steps.\n(Logs may contain local paths; do not post publicly and never share game files or saves.)");
            Add("msg.export.lite_ok_body",
                "反馈日志已导出到：\n{0}\n（共 {1} 个文件，约 {2:F1} MB）\n\n已包含最新会话日志、遥测、最近截屏与最近 F9 复现数据（输入流、replay.json 与标记快照，剔除历史积压旧崩溃与大体积 MP4 视频）。\n如需附带完整回放视频，请使用“导出复现包”选择对应 F9 标记。\n（仅保存在本地，不自动外传；请私下发送，切勿公开发布。）",
                "Feedback logs exported to:\n{0}\n({1} files, ~{2:F1} MB)\n\nIncludes latest session logs, telemetry, recent screenshots, and latest F9 repro data (input trace, replay.json & mark snapshot; excludes old crash backlog and large MP4 clips).\nFor full replay video clips, use \"Export Repro\" to select a specific F9 mark.\n(Saved locally only, never auto-uploaded; share privately and do not post publicly.)");
            Add("msg.export.fail", "导出日志失败：{0}", "Failed to export logs: {0}");

            Add("msg.export_repro.title", "导出单个 F9 完整复现包", "Export Single F9 Repro Bundle");
            Add("msg.export_repro.empty",
                "当前还没有可导出的 F9 标记目录（游戏内按 F9 后会生成 playtests\\session_*\\mark_*）。",
                "No F9 mark folders found yet (press F9 in-game to create playtests\\session_*\\mark_*).");
            Add("msg.export_repro.desc",
                "请选择要导出的单次 F9 标记（仅生成本地 ZIP，绝不自动上传）。反馈闪退/掉驱动请优先点【导出日志】；若最新场次有崩溃记录，复现包也会在 latest_session/ 一并附带。",
                "Choose one F9 mark to export (creates a local ZIP file only and never uploads automatically). For crashes or GPU hangs/driver resets, prefer [Export Logs] first; if the latest session has crash records, they are also attached under latest_session/.");
            Add("msg.export_repro.select_label",
                "选择 F9 标记（标明所属会话时间，按最新排序）：",
                "Select F9 Mark (with session timestamp, newest first):");
            Add("msg.export_repro.item_fmt",
                "会话 {0} · {1}  ({2:F1} MB, {3})",
                "Session {0} · {1}  ({2:F1} MB, {3})");
            Add("msg.export_repro.item_fmt_earlier",
                "会话 {0} [较早场次] · {1}  ({2:F1} MB, {3})",
                "Session {0} [Earlier] · {1}  ({2:F1} MB, {3})");
            Add("msg.export_repro.session_latest_note",
                "该 F9 标记属于最新场次（{0}），场次日志将直接打包在压缩包顶层。",
                "This F9 mark belongs to the latest session ({0}); its session logs will be packed at the ZIP root.");
            Add("msg.export_repro.session_mismatch_note",
                "提示：该 F9 标记属于较早场次（{0}）。导出时两场次日志将严格分开：该标记场次日志放在 marks/{1}/logs/，最新场次日志与崩溃记录（如有）附带在 latest_session/。",
                "Note: This F9 mark is from an earlier session ({0}). Both sessions' logs are kept separate: this mark's session logs go under marks/{1}/logs/, and the latest session's logs & crash records (if any) are attached under latest_session/.");
            Add("msg.export_repro.chk_save",
                "附带该标记的本地存档快照（save/slot*.sav，默认勾选；仅用于开发端隔离重放，不修改玩家存档）",
                "Include this mark's local save snapshot (save/slot*.sav, checked by default; used only for isolated dev replay, never modifies player saves)");
            Add("msg.export_repro.chk_save_unavail",
                "该标记未录制存档快照（未在设置中开启“F9 附带本地存档快照”）",
                "No save snapshot recorded in this mark (\"F9 Attach Save Snapshot\" was OFF)");
            Add("msg.export_repro.privacy_note",
                "数据保护提示：输入流仅含游戏获焦期间的必要游戏动作（无跨程序按键/聊天/凭据）；任务中快照仅能回到检查点。导出后仅保存在本地，由你自行决定是否私下发送。",
                "Privacy notice: Input traces contain focused gameplay actions only (no cross-app keys/chat/credentials). Mission snapshots restore to checkpoint only. Exported locally only; you decide whether to share privately.");
            Add("msg.export_repro.btn_export", "导出复现 ZIP", "Export Repro ZIP");
            Add("msg.export_repro.btn_cancel", "取消", "Cancel");
            Add("msg.export_repro.ok_title", "F9 复现包导出成功", "F9 Repro Bundle Exported");
            Add("msg.export_repro.ok_body",
                "F9 复现包已导出到：\n{0}\n（共 {1} 个文件，约 {2:F1} MB；未附带存档快照）\n\n仅保存在本地，不自动外传。请私下发送此压缩包并说明复现步骤。",
                "F9 repro bundle exported to:\n{0}\n({1} files, ~{2:F1} MB; save snapshot NOT included)\n\nSaved locally only and never auto-uploaded. Please share privately with repro steps.");
            Add("msg.export_repro.ok_body_with_save",
                "F9 完整复现包已导出到：\n{0}\n（共 {1} 个文件，约 {2:F1} MB；已按你的勾选附带该标记的本地存档快照）\n\n仅保存在本地，不自动外传。压缩包含存档快照与本机路径，请仅私下发送给开发者排查，切勿公开发布。",
                "Full F9 repro bundle exported to:\n{0}\n({1} files, ~{2:F1} MB; local save snapshot included per your opt-in)\n\nSaved locally only and never auto-uploaded. Contains save snapshot and local paths; share privately with developers only and do not post publicly.");
            Add("msg.export_repro.ok_latest_session_note",
                "\n\n注：所选标记来自较早场次（{0}），该场次日志已放入 marks/{0}/logs/，最新场次日志与崩溃记录（如有）已单独附带在 latest_session/。",
                "\n\nNote: The selected mark is from an earlier session ({0}). Its logs are under marks/{0}/logs/, and the latest session's logs & crash records (if any) are attached separately under latest_session/.");
            Add("msg.export_repro.fail", "导出 F9 复现包失败：{0}", "Failed to export F9 repro bundle: {0}");

            // =========================================================================
            // Pipeline, Checkpoints, Errors & Progress
            // =========================================================================
            Add("err.file_verify_failed", "文件校验失败", "File verification failed");
            Add("err.select_valid_output", "请先选择有效的游戏转译目录。", "Please select a valid output directory first.");
            Add("err.output_not_set", "未设置游戏转译目录。", "Output directory is not set.");
            Add("err.missing_agility",
                "缺少 D3D12 Agility SDK 运行库 d3d12\\D3D12Core.dll，请重新完整解压测试包。",
                "Missing D3D12 Agility SDK runtime d3d12\\D3D12Core.dll. Please re-extract the package completely.");
            Add("err.missing_core_dll",
                "缺少核心运行库 assets\\{0}，请重新完整解压测试包。",
                "Missing core runtime assets\\{0}. Please re-extract the package completely.");
            Add("err.gpu_not_supported",
                "当前显卡不满足运行要求，缺少：{0}。请升级显卡驱动或更换支持的显卡。",
                "GPU does not meet requirements (Missing: {0}). Please update your GPU driver or use a supported GPU.");
            Add("err.cpu_not_supported",
                "当前处理器不满足最低指令集要求，缺少：{0}（需要支持 AVX2/FMA/BMI1/BMI2/ADX 的处理器）。",
                "CPU does not meet minimum instruction set requirements (Missing: {0}; AVX2/FMA/BMI1/BMI2/ADX required).");
            Add("err.cpu_unverified", "未能确认 CPU 指令集支持", "Unable to verify CPU instruction set support");
            Add("err.pso_need_source",
                "更新 PSO v6 缓存需要只读访问 1.0.2.1 原件目录中的 shaders.rpf 与 game_scarlett_master.exe，请先选择有效的游戏本体位置。",
                "Refreshing PSO v6 cache requires read-only access to shaders.rpf and game_scarlett_master.exe in your 1.0.2.1 source folder.");
            Add("err.pso_missing_source_files",
                "原件目录缺少 shaders.rpf 或 game_scarlett_master.exe(.bak)，无法执行 PSO v6 预编译，请重新选择 1.0.2.1 游戏本体位置。",
                "Source folder is missing shaders.rpf or game_scarlett_master.exe(.bak). Please select a valid 1.0.2.1 source folder.");
            Add("err.core_steps_incomplete",
                "核心转译步骤尚未完成（或检测到 CPU 变更需重新生成执行文件），请先点击“转译”/“继续转译”。",
                "Core conversion steps are not complete (or CPU changed and relink is required). Click Start/Resume Convert first.");
            Add("err.cannot_access_output", "无法创建或访问游戏转译目录：{0}", "Cannot create or access output directory: {0}");
            Add("err.missing_pso_manifest",
                "缺少 PSO 清单文件 scripts\\gfx_pso_manifest.tsv.gz，请重新解压测试包。",
                "Missing PSO manifest scripts\\gfx_pso_manifest.tsv.gz. Please re-extract the package.");
            Add("err.missing_emb_sh",
                "缺少第 6 步生成的内嵌着色器 embedded_sh0_w64.bin / embedded_sh1_w64.bin，请重新执行第 6 步。",
                "Missing Step 6 embedded shaders embedded_sh0_w64.bin / embedded_sh1_w64.bin. Please re-run Step 6.");
            Add("err.nv_drs_write", "NVIDIA 驱动配置 (0x001ABC0F) 写入失败：{0}", "NVIDIA DRS profile (0x001ABC0F) write failed: {0}");
            Add("err.nv_drs_elev_fail", "NVIDIA 驱动配置 (0x001ABC0F) 提权写入失败：{0}", "Elevated NVIDIA DRS profile (0x001ABC0F) write failed: {0}");
            Add("err.nv_drs_exit_code", "退出码 {0}", "exit code {0}");
            Add("err.nv_drs_uac_cancel",
                "已取消管理员权限授权，无法写入 NVIDIA 驱动配置 (0x001ABC0F)。请重新点击并允许提权。",
                "Administrator UAC prompt canceled; cannot write NVIDIA DRS profile (0x001ABC0F). Click again and allow elevation.");
            Add("err.nv_drs_start_elev", "启动提权进程失败：{0}", "Failed to start elevated helper: {0}");
            Add("err.pso_prewarm_failed",
                "游戏进程内 PSO v6 预编译失败（退出码 0x{0:X8}）。{1}",
                "In-process PSO v6 prewarm failed (exit code 0x{0:X8}).{1}");
            Add("err.reason_line", "\n原因：{0}", "\nReason: {0}");
            Add("err.missing_snap_exe_s7",
                "未找到 assets\\snap.exe，请先完成第 7 步生成原生执行文件。",
                "Missing assets\\snap.exe. Please complete Step 7 first.");
            Add("err.missing_cooked_shaders_s6",
                "缺少已烘焙的 G6PR assets\\shaders.rpf，请先完成第 6 步。",
                "Missing cooked G6PR assets\\shaders.rpf. Please complete Step 6 first.");
            Add("err.pso_readonly_src",
                "更新 PSO v6 缓存需要只读访问 1.0.2.1 原件中的 shaders.rpf 与 game_scarlett_master.exe(.bak)。",
                "Updating PSO v6 cache requires read-only access to shaders.rpf and game_scarlett_master.exe(.bak) in your 1.0.2.1 source folder.");
            Add("err.missing_snap_exe",
                "未找到 assets\\snap.exe，请先完成转译。",
                "Missing assets\\snap.exe. Please complete conversion first.");
            Add("err.missing_tool",
                "缺少工具文件：tools\\{0}，请重新解压测试包。",
                "Missing tool: tools\\{0}. Please re-extract the package.");
            Add("err.tool_failed",
                "工具 {0} 执行失败（退出码 {1}）。{2}",
                "Tool {0} failed (exit code {1}).{2}");

            Add("err.game_exit_oom",
                "游戏因系统可用内存或虚拟内存（页面文件）持续严重不足触发安全保护退出（退出码 0xDEAD0001）。\n\n建议排查：\n1. 关闭浏览器、录像软件等高内存后台程序后重试；\n2. 打开 Windows「系统属性 → 高级 → 性能设置 → 高级 → 虚拟内存」，勾选“自动管理所有驱动器的分页文件大小”（或将页面文件设为 ≥ 24 GB），并确保系统盘留足剩余空间；\n3. 若仍复现，请点击“导出日志”并将生成的压缩包发回排查。",
                "The game exited via the memory safety guard due to sustained low RAM / virtual memory (exit code 0xDEAD0001).\n\nSuggested steps:\n1. Close memory-heavy apps (browsers, recorders) and retry;\n2. Open Windows System Properties -> Advanced -> Performance Settings -> Advanced -> Virtual Memory, enable \"Automatically manage paging file size\" (or set ≥ 24 GB) with free space on the system drive;\n3. If this persists, click Export Logs and send the ZIP for diagnostics.");
            Add("err.game_exit_other",
                "游戏异常退出（退出码 {0}）。请先不要重启，直接点击“导出日志”并将生成的压缩包发回排查。",
                "Game exited unexpectedly (exit code {0}). Do not relaunch yet — click Export Logs and share the ZIP for diagnostics.");

            Add("err.sw_flag_dir_collision",
                "无法创建视频软件协同唤醒信号文件（路径被同名目录占用）：{0}",
                "Cannot create video SW wake-signal file (path occupied by directory): {0}");
            Add("err.sw_flag_write",
                "无法创建视频软件协同唤醒信号文件（{0}）：{1}",
                "Cannot create video SW wake-signal file ({0}): {1}");
            Add("err.sw_flag_missing",
                "视频软件协同唤醒信号文件写入后不存在：{0}",
                "Video SW wake-signal file missing after write: {0}");

            // =========================================================================
            // Step 3 TTPF Validation & Checkpoint Reasons
            // =========================================================================
            Add("ttpf.missing", "文件缺失", "file missing");
            Add("ttpf.empty", "空文件或明显截断", "empty or truncated file");
            Add("ttpf.rds5_read", "读取 RDS5 头失败", "failed to read RDS5 header");
            Add("ttpf.rds5_magic", "非 RDS5 贴图包头", "invalid RDS5 header magic");
            Add("ttpf.rds5_cnt", "RDS5 索引计数无效", "invalid RDS5 index count");
            Add("ttpf.rds5_uncomp", "RDS5 未压缩总长无效", "invalid RDS5 uncompressed total length");
            Add("ttpf.trunc_c0", "文件在块 0 之前截断", "truncated before chunk 0");
            Add("ttpf.idx01_read", "读取块 0/1 索引失败", "failed to read chunk 0/1 index");
            Add("ttpf.c0_meta", "块 0 偏移、长度或编码标记无效", "invalid chunk 0 offset, length, or codec");
            Add("ttpf.sentinel_read", "读取索引哨兵与 ETPF 摘要失败", "failed to read sentinel and ETPF digest");
            Add("ttpf.sentinel_mismatch", "文件明显截断或长度与索引哨兵不符", "truncated or length mismatches sentinel");
            Add("ttpf.no_etpf", "缺少 ETPF 贴图库标记", "missing ETPF marker");
            Add("ttpf.legacy_0x50", "旧版 0x50 贴图库需升级为 PC Native v2 (0x52)", "legacy 0x50 pack needs upgrade to PC Native v2 (0x52)");
            Add("ttpf.no_etpf52", "缺少 PC Native v2 ETPF(0x52) 标记", "missing PC Native v2 ETPF(0x52) marker");
            Add("ttpf.c0_etpf_read", "读取块 0 ETPF 头失败", "failed to read chunk 0 ETPF header");
            Add("ttpf.c0_etpf_mismatch", "块 0 ETPF 头与索引尾摘要不一致", "chunk 0 ETPF header mismatches trailer digest");
            Add("ttpf.c0_g6t2_space", "块 0 空间不足以容纳 G6T2 v2 元数据", "chunk 0 too small for G6T2 v2 metadata");
            Add("ttpf.g6t2_read", "读取 G6T2 v2 元数据头失败", "failed to read G6T2 v2 metadata header");
            Add("ttpf.g6t2_magic", "缺少 G6T2 v2 元数据魔数", "missing G6T2 v2 magic");
            Add("ttpf.g6t2_invalid", "G6T2 版本、贴图计数或标志位无效", "invalid G6T2 version, texture count, or flags");
            Add("ttpf.read_ex", "读取失败({0})", "read error ({0})");
            Add("ttpf.no_inputs", "inputs.csv 未列出任何 .ttpf 贴图包", "inputs.csv lists no .ttpf texture packs");
            Add("ttpf.dirs_uninit", "转译输出或断点目录未初始化", "output or checkpoint directory uninitialized");
            Add("ttpf.bad_token", "第 3 步断点令牌无效", "invalid Step 3 checkpoint token");
            Add("ttpf.empty_rel", "inputs.csv 含空 .ttpf 路径", "inputs.csv contains empty .ttpf path");
            Add("ttpf.pack_bad", "{0}（{1}）", "{0} ({1})");
            Add("ttpf.pack_marker_bad", "{0}（逐包断点缺失或令牌不匹配）", "{0} (per-pack marker missing or token mismatch)");
            Add("ttpf.ck_uninit", "断点目录未初始化", "checkpoint directory uninitialized");
            Add("ttpf.s3_token_mismatch", "step3.done 令牌不匹配", "step3.done token mismatch");
            Add("ttpf.s3_missing", "step3.done 缺失", "step3.done missing");
            Add("ttpf.s3_refuse_mark",
                "第 3 步预期 .ttpf 贴图包不齐全或校验未通过，拒绝写入 step3.done：{0}",
                "Step 3 .ttpf packs incomplete or invalid; refusing to write step3.done: {0}");

            Add("ck.no_output", "未设置转译目录", "output dir not set");
            Add("ck.no_file", "无断点文件(step{0}.done缺失)", "no checkpoint (step{0}.done missing)");
            Add("ck.s3_bad", "贴图库缺失/截断或逐包断点不匹配：{0}", "TTPF missing/truncated or marker mismatch: {0}");
            Add("ck.pso_missing", "PSO v6 缓存文件缺失", "PSO v6 cache file missing");
            Add("ck.outputs_missing", "产物文件/G6PR 尾或签名清单缺失", "output files, G6PR footer, or signature manifest missing");
            Add("ck.pso_changed", "PSO v6 指纹变更(G6PR shaders.rpf/清单/工具/驱动更新)", "PSO v6 fingerprint changed (shaders/manifest/tool/driver updated)");
            Add("ck.token_changed", "工具或输入指纹更新(old={0}, new={1})", "tool or input fingerprint updated (old={0}, new={1})");
            Add("ck.read_fail", "断点文件读取失败", "failed to read checkpoint file");

            // =========================================================================
            // Step Progress Labels & Runtime Logs
            // =========================================================================
            Add("prog.active_step", "第{0}步({1})", "Step {0} ({1})");
            Add("prog.parallel", "并行转译中：{0}", "Parallel converting: {0}");
            Add("prog.step_counts", "第 {0}/{1} 步：{2} {3:N0} / {4:N0} ({5:F1}%)", "Step {0}/{1}: {2} {3:N0} / {4:N0} ({5:F1}%)");
            Add("prog.step_only", "第 {0}/{1} 步：{2}", "Step {0}/{1}: {2}");
            Add("prog.running_one", "正在执行：{0}", "Running: {0}");
            Add("prog.done_pct", "已完成进度：{0:F1}%", "Progress: {0:F1}%");
            Add("prog.footer_full", "{0} · 总进度 {1:F1}% · {2}", "{0} · Total {1:F1}% · {2}");

            Add("step.1.verify", "校验原版文件 SHA-256", "Verifying source SHA-256");
            Add("step.2.copy", "复制基础文件", "Copying base files");
            Add("step.2.copy_file", "复制基础文件（{0}）", "Copying base file ({0})");
            Add("step.2.rpf9", "转换游戏主包（RPF9）", "Cooking RPF9 archives");
            Add("step.2.rpf9_file", "转换游戏主包（{0}）", "Cooking RPF9 ({0})");
            Add("step.2.fused", "融合转换（{0}）", "Fused cook ({0})");
            Add("step.2.sigs", "生成 RPF9 签名校验清单", "Building RPF9 signature manifest");
            Add("step.3.ttpf", "转换贴图库（PC Native v2 TTPF）", "Cooking textures (PC Native v2 TTPF)");
            Add("step.4.g6rg", "生成光追几何数据（G6RG）", "Building RT geometry (G6RG)");
            Add("step.4.g6rg_file", "生成光追几何数据（{0}）", "Building RT geometry ({0})");
            Add("step.4.fused", "融合几何（{0}）", "Fused geometry ({0})");
            Add("step.4.sigs", "生成光追几何签名清单（SHA-NI）", "Building RT geometry signatures (SHA-NI)");
            Add("step.5.hwsw", "转换游戏视频（D3D12 硬件编码 HW+SW）", "Converting videos (D3D12 HW+SW)");
            Add("step.5.sw", "转换游戏视频（MF H.264 软件编码）", "Converting videos (MF H.264 SW)");
            Add("step.5.audio", "提取游戏视频声音（AAC）", "Extracting video audio (AAC)");
            Add("step.6.compile", "着色器编译（Wave{0}）", "Compiling shaders (Wave{0})");
            Add("step.6.hlsl", "编译源码化 HLSL 着色器（Wave{0}）", "Compiling HLSL source shaders (Wave{0})");
            Add("step.6.cook", "烘焙 G6PR shaders.rpf 与内嵌 Sh#1/Sh#2", "Cooking G6PR shaders.rpf & embedded Sh#1/Sh#2");
            Add("step.6.verify", "校验已烘焙 G6PR shaders.rpf", "Verifying cooked G6PR shaders.rpf");
            Add("step.6.done", "着色器编译与 G6PR 烘焙（Wave{0}）", "Shaders & G6PR cook (Wave{0})");
            Add("step.7.relink", "生成 PC 原生执行文件（{0}）", "Relinking native PC executable ({0})");
            Add("step.7.driver", "配置显卡驱动参数", "Configuring GPU driver profile");
            Add("step.7.done", "生成 PC 原生执行文件与驱动配置", "Native PC executable & driver profile");
            Add("step.8.prewarm", "PSO v6 预编译（真 exe）", "Prewarming PSO v6 (snap.exe)");
            Add("step.8.selfcheck", "校验 PSO 跨进程缓存（独立进程）", "Verifying PSO cross-process cache");

            // Runtime log messages
            Add("log.startup.banner", "=== snap 安装与启动器启动 (版本 {0}) ===", "=== snap Installer & Launcher started (version {0}) ===");
            Add("log.startup.root", "启动器目录: {0}", "Launcher dir: {0}");
            Add("log.prefs.migrated_file", "[PREFS] 已从旧偏好目录迁移 {0} -> {1}", "[PREFS] Migrated {0} from legacy prefs folder -> {1}");
            Add("log.prefs.migrated_dir", "[PREFS] 已从旧偏好目录一次性迁移配置到 {0} (来源={1})", "[PREFS] Migrated legacy preferences to {0} (source={1})");
            Add("log.ux.restored_output", "[UX] 已恢复本启动器上次使用的转译目录: {0}", "[UX] Restored last output directory for this launcher: {0}");
            Add("log.ux.linked_output", "[UX] 已自动关联上次使用的游戏转译目录: {0}", "[UX] Auto-linked previously used output directory: {0}");
            Add("log.ux.detected_output", "[UX] 已自动探测到本机已有转译目录并复用（避免重复转译两份）: {0}", "[UX] Auto-detected and reused existing converted folder (preventing duplicate copy): {0}");
            Add("log.cleanup.stale", "[CLEANUP] 已清理旧转译残留/临时文件: 数量={0}，释放空间={1:F2} GB", "[CLEANUP] Cleaned stale/temp conversion files: count={0}, freed={1:F2} GB");
            Add("log.cleanup.old_dir", "[CLEANUP] 已清理旧转译目录（保留存档与录像）: {0}，释放空间={1:F2} GB", "[CLEANUP] Cleaned old converted folder (kept saves & recordings): {0}, freed={1:F2} GB");
            Add("log.cleanup.step3_obsolete", "[CLEANUP] 第 3 步前已清理旧版/未完成纹理包 {0} 个，释放空间 {1:F2} GB", "[CLEANUP] Cleaned {0} obsolete/incomplete TTPF files before Step 3, freed {1:F2} GB");
            Add("cfg.disk.space_saving", "低峰值/写时复制模式（可选）", "Low-Peak / CoW Mode (Opt-in)");
            Add("cfg.disk.space_saving_tip",
                "默认关闭。开启后：同卷 ReFS/Dev Drive 上对 21 个未改静态文件启用独立写时复制（约省 57.5 GiB，不改原包、非硬链接），NTFS/跨卷自动安全退回常规复制；同时将大包/侧车与静态复制串行分批、校验后再原子替换，显著降低更新/修复峰值并保留回滚能力。对已有完整转译目录不会自动迁移。",
                "Off by default. When enabled: uses independent Copy-on-Write block cloning on same-volume ReFS/Dev Drive for 21 unmodified static files (~57.5 GiB saved, read-only source, no hardlinks) with safe copy fallback on NTFS/cross-volume; serializes large stages with verify-before-replace to cut update/repair peak and preserve rollback. Never auto-migrates existing installs.");
            Add("disk.info.budget_ok", "需约 {0:F1} GiB（净增 {1:F1} GiB · {2}）— 空间充足", "Needs ~{0:F1} GiB (net +{1:F1} GiB · {2}) — sufficient");
            Add("disk.info.budget_low", "多卷空间不足：{0} 需 {1:F1} GiB，仅剩 {2:F1} GiB（差 {3:F1} GiB）", "Low space on {0}: needs {1:F1} GiB, {2:F1} GiB free ({3:F1} GiB short)");
            Add("disk.mode.default", "默认独立", "Standard");
            Add("disk.mode.saving_cow", "省空间·写时复制", "Space-Saving · CoW");
            Add("disk.mode.saving_serial", "低峰值·串行暂存", "Low-Peak · Serial");
            Add("disk.mode.ro_reuse", "只读复用·新装省57.5G", "RO Reuse · Save 57.5G");
            Add("cfg.disk.ro_reuse", "只读复用原件（新装省 ~57.5 GB）", "Read-Only Reuse (New, -57.5 GB)");
            Add("cfg.disk.ro_reuse_tip",
                "默认关闭。仅限全新安装生效（不迁移/不删除已有安装）：不重复复制 14 个未改原版 RPF9（~57.50 GiB），游戏以纯只读方式直接读取原件（不改原件属性/权限/内容，不建链接）。\n• 默认独立安装：PC 新增 291.19 GiB，合计 500.11 GiB；可选只读复用：PC 新增 233.69 GiB，合计 442.61 GiB（同盘/跨盘 NTFS 均适用）。\n• 运行依赖原件目录持续在线；原件在机械硬盘/慢速 USB 上可能增加流式加载耗时；随时可点「恢复独立副本」补齐（需额外约 62.50 GiB）。",
                "Off by default. Applies to NEW installs only (never migrates or deletes existing installs): skips duplicating the 14 unmodified original RPF9s (~57.50 GiB) and reads them strictly read-only from the permanent source folder (never alters source attributes/ACLs/bytes, zero links).\n• Default Independent: PC +291.19 GiB, total 500.11 GiB | Opt-In RO Reuse: PC +233.69 GiB, total 442.61 GiB (works on same-volume & cross-volume NTFS).\n• Source drive must remain online while playing; HDD or slow USB source drives may increase streaming load time; revert to independent copy anytime (~62.50 GiB extra free space needed).");
            Add("cfg.disk.ro_revert_btn", "恢复独立副本", "Revert to Independent");
            Add("cfg.disk.ro_revert_tip",
                "仅在当前安装启用只读复用时可用：将 14 个原版 RPF9 逐个校验复制到 PC 输出目录，恢复完全独立运行（绝不改动原件，需目标盘约 62.50 GiB 空闲空间）。",
                "Available when RO reuse is active: copies & verifies the 14 unmodified RPF9s into the PC output folder to restore full standalone operation (source untouched; needs ~62.50 GiB free).");
            Add("log.ro_reuse.enabled", "[RO_REUSE] 已启用新装只读复用（仅 14 个原版 RPF9，约 57.50 GiB；原件目录永久只读，零写入/零属性修改/零链接）", "[RO_REUSE] Opt-in new-install RO reuse active (14 unmodified RPF9s, ~57.50 GiB; source strictly read-only, zero writes/attr edits/links)");
            Add("log.ro_reuse.skip_existing", "[RO_REUSE] 检测到已有转译目录：只读复用仅限全新安装，不会自动迁移或删除现有 PC 副本", "[RO_REUSE] Existing install detected: RO reuse applies to fresh installs only; existing PC copies will NOT be migrated or deleted");
            Add("log.ro_reuse.preflight_ok", "[RO_REUSE] 启动前只读预检通过：已验证 {0} 个原版 RPF9（原件目录只读未改动）", "[RO_REUSE] Launch RO preflight PASS: verified {0} unmodified RPF9s (source strictly read-only)");
            Add("log.ro_reuse.slow_drive_warn", "[RO_REUSE] 提示：原件目录位于 {0}（{1}），只读复用流式读取可能增加加载/场景切换耗时；如需最佳体验可随时恢复独立副本。", "[RO_REUSE] Advisory: source folder is on {0} ({1}); RO-reuse streaming may increase load times. You can revert to independent copy anytime.");
            Add("err.ro_reuse.isolation", "只读复用隔离校验失败（未写入任何文件）：{0}", "RO reuse root isolation check failed (0 bytes written): {0}");
            Add("err.ro_reuse.preflight_fail", "只读复用启动前预检失败（已阻止启动，未改动原件目录）：{0}\n\n请确认原件盘在线且文件完整，或在设置中点击「恢复独立副本」补齐。", "RO reuse launch preflight failed (launch blocked, source untouched): {0}\n\nEnsure the source drive is online and intact, or click Revert to Independent in Settings.");
            Add("msg.ro_revert.title", "确认恢复独立模式", "Confirm Revert to Independent Mode");
            Add("msg.ro_revert.body", "即将把 {0} 个只读复用原版 RPF9（约 {1:F2} GiB）逐个校验复制到 PC 输出目录，恢复完全独立运行：\n• 原件目录仅以只读方式读取，绝不修改或删除原件\n• 需目标盘至少预留约 {2:F2} GiB 可用空间（含安全余量）\n\n确定现在开始恢复吗？", "Copy and verify {0} read-only reused RPF9 files (~{1:F2} GiB) into your PC output folder to restore full standalone mode?\n• Source folder is read-only and never modified or deleted\n• Requires ~{2:F2} GiB free space on the target volume (incl. safety margin)\n\nProceed now?");
            Add("msg.ro_revert.done", "已恢复为完全独立模式：补齐 {0} 个原版 RPF9（{1:F2} GiB），原件目录只读未改动。", "Reverted to independent mode: copied & verified {0} RPF9 files ({1:F2} GiB); source folder remained untouched.");
            Add("msg.ro_revert.fail", "恢复独立模式未完成（原件未改动，当前配置已安全保留）：\n{0}", "Revert to independent mode did not complete (source untouched, existing config preserved):\n{0}");
            Add("log.disk.mode", "[DISK_POLICY] mode={0} cow={1}({2}) scenario={3} out_need={4:F2}GiB(net={5:F2}GiB,peak={6:F2}GiB) legacy_gate={7:F1}GiB", "[DISK_POLICY] mode={0} cow={1}({2}) scenario={3} out_need={4:F2}GiB(net={5:F2}GiB,peak={6:F2}GiB) legacy_gate={7:F1}GiB");
            Add("log.disk.cow_fallback", "[DISK_POLICY] 写时复制不可用或回退（{0}），已安全切换常规复制并重算目标盘空间", "[DISK_POLICY] CoW block clone unavailable/fallback ({0}); falling back to regular copy and re-checking volume");
            Add("log.disk.cow_ok", "[DISK_POLICY] 静态只读文件独立写时复制完成：{0} ({1:F2} GiB，源文件只读未改动、独立文件 ID)", "[DISK_POLICY] Independent CoW block clone complete: {0} ({1:F2} GiB, read-only source untouched, distinct File ID)");
            Add("log.disk.serial_stage", "[DISK_POLICY] 低峰值模式已启用：串行分批暂存与校验后原子替换（大包与光追侧车不并行，不预删旧版有效包）", "[DISK_POLICY] Low-peak mode active: serialized staging & verify-before-replace (unfused RPF/G6RG, preserves existing packs until verified)");
            Add("err.disk.multi_vol_short", "磁盘空间不足（{0} 需 {1:F1} GiB，当前可用 {2:F1} GiB，还差 {3:F1} GiB；场景={4}，模式={5}）。请清理该卷空间或更换目录后重试。", "Insufficient disk space on {0} (needs {1:F1} GiB, {2:F1} GiB free, {3:F1} GiB short; scenario={4}, mode={5}). Free space on that volume or choose another folder.");
            Add("err.disk.safe_replace_short", "安全校验替换 {0} 需临时空闲 {1:F2} GiB，但目标盘仅剩 {2:F2} GiB；已中止写入以保留旧版可用文件并避免写满磁盘。", "Safe verify-before-replace for {0} needs {1:F2} GiB temporary free space, but only {2:F2} GiB is free; aborted to preserve existing working files.");
            Add("log.ux.recommended_output", "[UX] 检测到启动器位于 {0}，已自动推荐独立转译目录: {1}", "[UX] Launcher in {0}; auto-recommended separate output dir: {1}");
            Add("log.ux.wait_output", "[UX] 检测到启动器位于 {0} 且无其他 >=320 GB 非系统盘，等待用户手动选择转译目录", "[UX] Launcher in {0} with no other >=320 GB non-system drive; waiting for user selection");
            Add("log.ux.restored_source", "[UX] 已自动恢复上次使用的原件目录", "[UX] Restored last used source directory");
            Add("log.ux.detected_source", "[UX] 已自动探测到本机 1.0.2.1 原件目录", "[UX] Auto-detected local 1.0.2.1 source directory");
            Add("log.output_dir", "转译输出目录: {0} (TargetDrive={1} {2})", "Output dir: {0} (TargetDrive={1} {2})");
            Add("log.sync_dll", "[SYNC_DLL] 已同步运行库至转译目录: {0} -> {1}", "[SYNC_DLL] Synced runtime DLL to output: {0} -> {1}");
            Add("log.gpu.missing_agility", "[GPU] 警告：缺少 d3d12\\D3D12Core.dll（D3D12 Agility SDK），请重新完整解压测试包。", "[GPU] WARN: missing d3d12\\D3D12Core.dll (D3D12 Agility SDK); re-extract package completely.");
            Add("log.cpu.summary", "[CPU] 型号={0} | 版本选择={1} ({2}) | 签名={3}", "[CPU] Model={0} | Profile={1} ({2}) | Sig={3}");
            Add("log.upd.toggle", "[UPDATE] 自动更新开关变更: auto_update={0}", "[UPDATE] Auto-update toggled: auto_update={0}");
            Add("log.lang.changed", "[UI] 界面语言切换: pref={0} effective={1}", "[UI] UI language changed: pref={0} effective={1}");
            Add("log.user_canceled", "用户中断了当前操作，已完成步骤的断点已保留。", "Operation canceled by user; completed step checkpoints are preserved.");

            Add("log.dag.sw_woke", "[DAG] CPU/磁盘主转换阶段已结束，已唤醒视频编码 SW 协同线程（HW+SW 全速收尾）", "[DAG] CPU/disk stages finished; woke video SW worker threads (HW+SW full speed)");
            Add("log.dag.s5_exited_0", "[DAG] 第 5 步视频编码子进程已以退出码 0 结束，无需再发布 SW 唤醒信号", "[DAG] Step 5 video worker already exited with code 0; skipping SW wake signal");
            Add("log.dag.s5_exited_nz", "[DAG] 第 5 步视频编码子进程已非零退出，跳过唤醒信号以保留工具真实退出错误", "[DAG] Step 5 video worker exited non-zero; skipping wake signal to preserve real exit error");
            Add("log.dag.sw_flag_fail", "ERROR [DAG] 视频软件协同唤醒信号发布失败：{0}", "ERROR [DAG] Failed to publish video SW wake signal: {0}");

            Add("log.ck.plan_skip", "S{0}=跳过", "S{0}=skip");
            Add("log.ck.plan_run", "S{0}=执行[{1}]", "S{0}=run[{1}]");
            Add("log.ck.diag", "[断点诊断] {0}", "[CHECKPOINT] {0}");
            Add("log.step.skipped", "[第 {0}/8 步] 已完成，跳过（断点续做）", "[Step {0}/8] Already done, skipping (checkpoint)");
            Add("log.step.done_sec", "=== [第 {0}/8 步] 完成，耗时 {1:F1}s ===", "=== [Step {0}/8] Complete in {1:F1}s ===");
            Add("log.step.exec_done_sec", "=== [第 {0}/8 步] 执行完成，耗时 {1:F1}s ===", "=== [Step {0}/8] Completed in {1:F1}s ===");
            Add("log.s1.start", "=== [第 1/8 步] 开始并行核对 88 项原版文件 SHA-256（SHA-NI，{0} 线程） ===", "=== [Step 1/8] Verifying 88 source files SHA-256 in parallel (SHA-NI, {0} threads) ===");
            Add("log.s2.start", "=== [第 2/8 步] 开始转换 RPF9 归档与复制基础文件（与 Step 4 几何侧车单遍融合） ===", "=== [Step 2/8] Cooking RPF9 archives & copying base files (single-pass fused with Step 4) ===");
            Add("log.s3.start", "=== [第 3/8 步] 开始单进程流式转换 57 个 PC Native v2 TTPF 贴图库（{0} 线程） ===", "=== [Step 3/8] Streaming conversion of 57 PC Native v2 TTPF packs ({0} threads) ===");
            Add("log.s3.verify_fail", "第 3 步 PC Native v2 贴图库转换后校验未通过，拒绝写入 step3.done：{0}", "Step 3 PC Native v2 TTPF post-check failed; refusing to write step3.done: {0}");
            Add("log.s4.start", "=== [第 4/8 步] 开始生成光追几何侧车（G6RG，共享 RPF 单遍融合） ===", "=== [Step 4/8] Generating RT geometry sidecars (G6RG, single-pass fused) ===");
            Add("log.s5.start_hwsw", "=== [第 5/8 步] 开始全盘扫描并转换游戏视频（--scan-dir，D3D12 硬件编码混合模式 [自动回退 MF HW/SW]：{0} HW + {1} SW，待 CPU/磁盘阶段完成后唤醒低优先级 SW） ===", "=== [Step 5/8] Scanning & converting videos (--scan-dir, D3D12 HW+SW [MF fallback]: {0} HW + {1} SW) ===");
            Add("log.s5.start_sw", "=== [第 5/8 步] 开始全盘扫描并转换游戏视频（--scan-dir，MF H.264 纯软件模式：{0} SW，qvs=65，无需磁盘唤醒信号） ===", "=== [Step 5/8] Scanning & converting videos (--scan-dir, MF H.264 SW-only: {0} SW, qvs=65) ===");
            Add("log.s6.start", "=== [第 6/8 步] 开始编译 Wave{0} 着色器并烘焙 G6PR shaders.rpf + 内嵌 Sh#1/Sh#2（{1} 线程） ===", "=== [Step 6/8] Compiling Wave{0} shaders & cooking G6PR shaders.rpf + embedded Sh#1/Sh#2 ({1} threads) ===");
            Add("log.s7.start", "=== [第 7/8 步] 开始生成 PC 原生执行文件（嵌入 Sh#1/Sh#2）、同步运行库与驱动配置 ===", "=== [Step 7/8] Relinking native PC executable (embedding Sh#1/Sh#2), syncing DLLs & driver profile ===");
            Add("log.s7.cpuid", "第 7/8 步：按本机 CPUID 功能位生成执行文件 -> {0} (--cpu-profile {1}, sig={2}, emb_dir={3})", "Step 7/8: Relinking native executable by CPUID -> {0} (--cpu-profile {1}, sig={2}, emb_dir={3})");
            Add("log.s7.ui_skip", "[PC_UI_PREFABS] assets\\data.rpf 已包含 PC 原生设置页布局模板，跳过秒级增量烘焙", "[PC_UI_PREFABS] assets\\data.rpf already has PC UI layout prefabs; skipping fast cook");
            Add("log.s7.ui_cook", "[PC_UI_PREFABS] 检测到旧版 assets\\data.rpf，正在秒级原位烘焙 PC 设置页 RBF0 布局模板（~1.3s，不重跑大文件）...", "[PC_UI_PREFABS] Legacy assets\\data.rpf detected; fast in-place cooking PC UI RBF0 prefabs (~1.3s)...");
            Add("log.s7.ui_done", "[PC_UI_PREFABS] assets\\data.rpf 与 pc_rpf9_signatures.tsv 秒级增量更新完成", "[PC_UI_PREFABS] assets\\data.rpf & pc_rpf9_signatures.tsv updated");
            Add("log.s7.icons_skip", "[INPUT_ICONS_V2] assets\\data.rpf 已包含键帽图标 v2（含独立 LALT/RALT），跳过秒级增量烘焙", "[INPUT_ICONS_V2] assets\\data.rpf already has v2 keycap icons (LALT/RALT); skipping fast cook");
            Add("log.s7.icons_cook", "[INPUT_ICONS_V2] 检测到旧版 assets\\data.rpf（v1 键帽），正在秒级原位升级键帽图标 v2（~0.8s，不重跑 250 GB 大文件）...", "[INPUT_ICONS_V2] Legacy assets\\data.rpf (v1 icons) detected; fast in-place upgrading to v2 icons (~0.8s)...");
            Add("log.s7.icons_done", "[INPUT_ICONS_V2] assets\\data.rpf 与 pc_rpf9_signatures.tsv 键帽图标 v2 秒级增量更新完成", "[INPUT_ICONS_V2] assets\\data.rpf & pc_rpf9_signatures.tsv upgraded to v2 keycap icons");
            Add("log.s7.nv_start", "检测到 NVIDIA 显卡与 nvapi64.dll，正在写入并读回 snap.exe 专属 DRS 配置 (0x001ABC0F = 0x80000000)...", "NVIDIA GPU & nvapi64.dll detected; writing & verifying per-app DRS profile for snap.exe (0x001ABC0F = 0x80000000)...");
            Add("log.s7.nv_elev", "非管理员模式写入 NVAPI DRS 失败 ({0})，尝试仅对此步骤请求管理员权限…", "Non-admin NVAPI DRS write failed ({0}); requesting elevation for this step only…");
            Add("log.s8.start", "=== [第 8/8 步] 开始预编译 Wave{0} PSO v6 管线缓存 ===", "=== [Step 8/8] Prewarming Wave{0} PSO v6 pipeline cache ===");
            Add("log.s8.start_threads", "=== [第 8/8 步] 开始预编译 Wave{0} PSO v6 管线缓存（{1} 线程） ===", "=== [Step 8/8] Prewarming Wave{0} PSO v6 pipeline cache ({1} threads) ===");
            Add("log.s8.start_hdd", "=== [第 8/8 步] 开始预编译 Wave{0} PSO v6 管线缓存（{1} 线程，与 HDD 写盘重叠） ===", "=== [Step 8/8] Prewarming Wave{0} PSO v6 pipeline cache ({1} threads, overlapped with HDD) ===");
            Add("log.s8.skip", "[第 8/8 步] PSO v6 缓存已就绪，跳过", "[Step 8/8] PSO v6 cache already ready, skipping");
            Add("log.s8.resume_cache", "检测到同显卡/同驱动中断的 PSO v6 缓存，将从断点增量续编（不重编已缓存项）", "Resuming interrupted PSO v6 cache for same GPU/driver (incremental; cached entries preserved)");
            Add("log.s8.selfcheck_warn", "WARN: 独立进程 PSO 跨进程自检返回非零退出码 0x{0:X8}（详情见 {1}；不阻断已完成缓存）", "WARN: Standalone PSO cross-process self-check exited 0x{0:X8} (see {1}; non-blocking)");
            Add("log.s8.selfcheck_ok", "独立进程 PSO 跨进程自检完成，耗时 {0:F1}s（详情已写入 pso_prewarm.log 与 pso_selfcheck_standalone.log）", "Standalone PSO cross-process self-check finished in {0:F1}s (details in pso_prewarm.log & pso_selfcheck_standalone.log)");
            Add("log.game.launch", "=== 启动游戏: {0} | 分辨率={1} (桌面={2}) | 鼠标灵敏度={3:F2}°/格 | 反转Y={4} | 会话目录={5} ===", "=== Launching game: {0} | Res={1} (Desktop={2}) | MouseSens={3:F2}°/ct | InvertY={4} | Session={5} ===");
            Add("log.game.crash_diag_on", "[崩溃诊断] GPU 崩溃诊断模式已开启：启用 GPU 面包屑 / 跨队列围栏环 / DRED / 12s TDR 等待（仅本次游戏生效，不影响第 8 步预热；排查完毕请在配置页关闭）", "[CRASH_DIAG] GPU Crash Diagnostics enabled: GPU breadcrumbs / cross-queue sync ring / DRED / 12s TDR wait (gameplay only, Step 8 unaffected; turn off in Config after reproducing)");
            Add("log.game.exit", "=== 游戏已退出，退出码={0} ({1}) | CPU版本={2} | 本次崩溃转储={3} ===", "=== Game exited, code={0} ({1}) | CPU={2} | NewDumps={3} ===");
            Add("log.wer.ok", "已收集 Windows TDR / WER LiveKernelEvent 记录: {0}", "Collected Windows TDR / WER LiveKernelEvent records: {0}");
            Add("log.wer.fail", "WARN: 写入 wer_events.txt 失败: {0}", "WARN: failed to write wer_events.txt: {0}");
            Add("log.export.ok", "已导出反馈日志压缩包: {0}", "Exported feedback log archive: {0}");

            // =========================================================================
            // Demo Verification States (Default OFF; used by GTA6_LAUNCHER_CAPTURE_DIR & tests)
            // =========================================================================
            Add("demo.ram.ok_title", "32.0 GB（可用 21.4 GB）", "32.0 GB (21.4 GB free)");
            Add("demo.ram.ok_info", "满足推荐要求（≥ 32 GB）", "Meets recommended spec (≥ 32 GB)");
            Add("demo.disk.ok_title", "目标盘 E:\\ [NVMe] · 642.8 GB", "Drive E:\\ [NVMe] · 642.8 GB");
            Add("demo.disk.ok_info", "需预留 ≥ 320.0 GB — 空间充足", "Requires ≥ 320.0 GB — sufficient space");
            Add("demo.src.ok", "✓ 已通过 88/88 项 1.0.2.1 预检（只读）", "✓ Passed 88/88 1.0.2.1 pre-check (read-only)");
            Add("demo.out.ok", "✓ 独立转译目录 [NVMe]", "✓ Separate output directory [NVMe]");
            Add("demo.conv.status", "DAG 并行转译中 · 第2步 (levels.rpf 68.6%) + 第4步 (levels.g6rg 44.2%)", "DAG parallel converting · Step 2 (levels.rpf 68.6%) + Step 4 (levels.g6rg 44.2%)");
            Add("demo.conv.timing", "已用 08:42 · 剩余 约 05:18", "Elapsed 08:42 · ETA ~05:18");
            Add("demo.conv.log1", "[15:21:04] [STEP 1] 校验 88 项 1.0.2.1 原件 SHA-256 全部通过 (151.4 GB, 42.6s)", "[15:21:04] [STEP 1] Verified 88/88 1.0.2.1 source files SHA-256 PASS (151.4 GB, 42.6s)");
            Add("demo.conv.log2", "[15:24:11] [DAG] 并行管线激活：第 2 步 (RPF9 融合转换) + 第 4 步 (G6RG 光追几何)", "[15:24:11] [DAG] Parallel pipeline active: Step 2 (RPF9 fused cook) + Step 4 (G6RG RT geometry)");
            Add("demo.conv.log3", "[15:25:38] [RPF9] levels.rpf (5/7) — 31,420 / 45,800 MB (68.6%) · NVMe 1.65 GB/s", "[15:25:38] [RPF9] levels.rpf (5/7) — 31,420 / 45,800 MB (68.6%) · NVMe 1.65 GB/s");
            Add("demo.done.timing", "8/8 全部就绪 · 上次耗时 14:06", "8/8 All Ready · Last 14:06");
            Add("demo.log.gpu", "[15:20:22] [GPU] AMD Radeon RX 9070 | 驱动 26.12.1 | Wave64 | 16.0 GB | 增强屏障 OK", "[15:20:22] [GPU] AMD Radeon RX 9070 | Driver 26.12.1 | Wave64 | 16.0 GB | Enhanced Barriers OK");
            Add("demo.log.cpu", "[15:20:22] [CPU] AMD Ryzen 7 7800X3D | 执行文件：AMD 专用版 (native-zen2)", "[15:20:22] [CPU] AMD Ryzen 7 7800X3D | Build: AMD Native (native-zen2)");
            Add("demo.log.s1", "[15:21:04] [STEP 1] SHA-256 校验 88/88 项 1.0.2.1 原件全部通过 (151.4 GB, 42.6s)", "[15:21:04] [STEP 1] SHA-256 verified 88/88 1.0.2.1 source files PASS (151.4 GB, 42.6s)");
            Add("demo.log.s3", "[15:23:18] [STEP 3] TTPF 贴图库 57/57 包转换并校验通过", "[15:23:18] [STEP 3] TTPF texture packs 57/57 cooked & verified PASS");
            Add("demo.log.rpf9", "[15:25:38] [RPF9] levels.rpf (5/7) — 已写入 31,420 / 45,800 MB (68.6%) · NVMe 1.65 GB/s", "[15:25:38] [RPF9] levels.rpf (5/7) — wrote 31,420 / 45,800 MB (68.6%) · NVMe 1.65 GB/s");
            Add("demo.log.g6rg", "[15:25:42] [G6RG] levels.g6rg (4/7) — BLAS 索引构建 44.2%", "[15:25:42] [G6RG] levels.g6rg (4/7) — BLAS index build 44.2%");
            Add("demo.log.footer", "DAG 并行转译中 · 总进度 62.4% · 已用 08:42 · 预计剩余 约 05:18", "DAG parallel converting · Total 62.4% · Elapsed 08:42 · ETA ~05:18");
            Add("demo.alert.gpu_missing", "D3D12 增强屏障 (需显卡驱动支持)", "D3D12 Enhanced Barriers (GPU driver support required)");
            Add("demo.alert.ram_title", "16.0 GB（可用 7.8 GB）", "16.0 GB (7.8 GB free)");
            Add("demo.alert.ram_info", "满足 16 GB 最低要求（推荐 32 GB；游玩前建议关闭高内存后台）", "Meets 16 GB min (32 GB rec.; close heavy background apps)");
            Add("demo.alert.disk_title", "目标盘 D:\\ [SSD] · 仅 142.5 GB", "Drive D:\\ [SSD] · Only 142.5 GB");
            Add("demo.alert.disk_info", "不足所需的约 320.0 GB（还差 177.5 GB），请改选空间充足的硬盘！", "Needs ~320.0 GB (177.5 GB short) — choose a drive with more free space!");
            Add("demo.alert.out_status", "错误：游戏转译目录与原件目录重叠！切勿选在原件目录里", "Error: Output directory overlaps source folder! Never place inside source.");
            Add("demo.alert.disp_hint", "自定义分辨率无效（宽与高均须为偶数，例如 1920x1080），已保持为：3840x2160", "Invalid custom resolution (width & height must both be even, e.g. 1920x1080); kept: 3840x2160");
            Add("demo.alert.error",
                "游戏转译目录与原件目录重叠！请选择独立目录；且当前显卡缺少 D3D12 增强屏障（请更新显卡驱动并确认系统为 Windows 10 2004+）。",
                "Output directory overlaps source folder! Choose a separate folder; GPU is also missing D3D12 Enhanced Barriers (update driver & ensure Win 10 2004+).");

            // =========================================================================
            // Save Vault (Universal Cross-Port Import / Switch / Export & Protection)
            // =========================================================================
            Add("cfg.kicker.vault", "04 // 通用存档 (统一 7952987A 格式)", "04 // UNIVERSAL SAVES (NATIVE 7952987A)");
            Add("cfg.vault.badge_count", "{0} 个快照", "{0} SNAPSHOTS");
            Add("cfg.vault.badge_empty", "暂无备份", "EMPTY");
            Add("cfg.vault.status_fmt", "当前存档：{0} 个文件 ({1}) · 保险箱：{2} 份 · 最近：{3}", "Live: {0} files ({1}) · Vault: {2} · Last: {3}");
            Add("cfg.vault.status_shared_fmt", "共用目录：{0}（{1} 文件，{2}）· 保险箱：{3} 份", "Shared: {0} ({1} files, {2}) · Vault: {3}");
            Add("cfg.vault.status_no_live", "当前目录尚无存档 · 保险箱已有 {0} 份快照可随时一键恢复", "No live saves here · {0} Vault snapshot(s) ready to restore");
            Add("cfg.vault.status_empty_both", "当前目录尚无存档 · 可直接选其它启动器目录共用，或进游戏保存", "No live saves yet · Pick any launcher's save folder to share directly");
            Add("cfg.vault.status_no_out", "请先在左侧选择游戏转译目录（保险箱路径已独立就绪）", "Select an output folder on the left (Save Vault is ready)");
            Add("cfg.vault.btn_backup", "备份存档", "Backup");
            Add("cfg.vault.btn_restore", "选择存档", "Select Saves");
            Add("cfg.vault.btn_export", "导出通用 ZIP", "Export ZIP");
            Add("cfg.vault.btn_open", "打开目录", "Open Folder");
            Add("cfg.vault.btn_backup_tip", "将当前生效存档打包并做 SHA-256 校验，永久保存到独立安全保险箱。", "Zip & SHA-256 verify active saves into Windows Saved Games\\Snap\\SaveVault.");
            Add("cfg.vault.btn_restore_tip", "直接选择任意启动器的存档目录共用（零转换、进度实时互通），或恢复历史快照 / 导入存档 ZIP。", "Pick any launcher's save folder to share directly (zero conversion), or restore snapshots / import ZIP.");
            Add("cfg.vault.btn_export_tip", "导出标准单一 7952987A 通用存档 ZIP，Snap 与所有其它启动器（VIctory / WingVIn / Suspect / mandy / Vodka 等）直接通用。", "Export a single standard 7952987A ZIP — directly usable in Snap and all other launchers.");
            Add("cfg.vault.btn_open_tip", "在文件资源管理器中打开当前生效的存档目录。", "Open the active save directory in Explorer.");
            Add("cfg.vault.auto_exit", "退出游戏后自动备份存档", "Auto-backup saves after game exit");
            Add("cfg.vault.auto_exit_tip", "默认开启。每次关闭游戏后自动检测存档是否有变化；若有变化则原子归档到独立保险箱（自动快照滚动保留最近 10 份，手动备份永久保留）。", "Enabled by default. Automatically archives changed saves after exiting the game (keeps 10 rolling auto-exit snapshots; manual backups are never pruned).");

            Add("home.vault.hint_fmt", "当前目录暂无存档，但安全保险箱中检测到 {0} 份历史存档快照（最近：{1}）", "No live saves here, but {0} snapshot(s) found in Save Vault (latest: {1})");
            Add("home.vault.restore_btn", "一键恢复存档", "Restore Saves");

            Add("modal.vault.title", "通用存档管理 · 统一 7952987A 格式", "Universal Save Manager · Native 7952987A");
            Add("modal.vault.subtitle", "Snap 已与 VIctory / WingVIn / Suspect / mandy / Vodka 统一为同一种 7952987A 存档格式：可直接选任意启动器目录共用（零转换、进度互通），也支持一键备份与导出。", "Snap natively shares the exact same 7952987A save format as VIctory, WingVIn, Suspect, mandy & Vodka: pick any launcher's save folder to share live with zero conversion.");
            Add("modal.vault.path_fmt", "当前存档目录：{0}", "Active Saves: {0}");
            Add("modal.vault.path_shared_fmt", "共用存档目录：{0}", "Shared Saves: {0}");
            Add("modal.vault.btn_choose_dir", "选择目录…", "Choose Folder…");
            Add("modal.vault.btn_reset_dir", "默认", "Default");
            Add("modal.vault.empty", "保险箱暂无快照。可点上方「选择目录…」直接共用其它启动器存档，或点下方导入/导出。", "No snapshots yet. Click Choose Folder… above to share any launcher's save folder directly, or import a ZIP below.");
            Add("modal.vault.detected_hdr", "发现本机其它启动器存档（可直接共用）：", "Other launcher saves found (share directly):");
            Add("modal.vault.detected_item_fmt", "{0} · {1} 项 ({2}) — {3}", "{0} · {1} item(s) ({2}) — {3}");
            Add("modal.vault.btn_import_detected", "直接共用", "Use Directly");
            Add("modal.vault.btn_import_folder", "复制导入…", "Copy From…");
            Add("modal.vault.btn_import_zip", "导入 ZIP…", "Import ZIP…");
            Add("modal.vault.btn_export", "导出 ZIP…", "Export ZIP…");
            Add("modal.vault.btn_open", "打开保险箱", "Open Vault");
            Add("modal.vault.btn_restore", "恢复所选快照", "Restore Selected");
            Add("modal.vault.kind.manual", "手动备份", "MANUAL");
            Add("modal.vault.kind.auto_exit", "退出自动", "AUTO EXIT");
            Add("modal.vault.kind.auto_preclean", "清理保护", "PRE-CLEAN");
            Add("modal.vault.kind.auto_prerestore", "恢复前保护", "PRE-RESTORE");
            Add("modal.vault.item_meta_fmt", "{0} · {1} 个文件 · {2}", "{0} · {1} files · {2}");
            Add("modal.vault.item_ver_fmt", "版本 {0}", "v{0}");

            Add("vault.fmt.snap_zip", "Snap 保险箱备份 ZIP", "Snap Vault Backup ZIP");
            Add("vault.fmt.snap_native", "Snap 原生存档", "Snap Native Saves");
            Add("vault.fmt.universal_dual", "Snap 通用双格式存档包", "Universal Dual-Format Save Package");
            Add("vault.fmt.other_7952", "7952987A 通用格式（VIctory / WingVIn / Suspect / mandy / Vodka）", "7952987A Format (VIctory / WingVIn / Suspect / mandy / Vodka)");
            Add("vault.fmt.plain_xgs", "标准 XGameSave 存档目录", "Plain XGameSave Container Folder");
            Add("vault.fmt.loose_raw", "裸存档文件（Save Game Data / Header）", "Raw Save Files (Save Game Data / Header)");
            Add("vault.fmt.unknown", "自动识别存档", "Auto-Detected Saves");

            Add("vault.err.no_vault_dir", "无法确定存档保险箱安全目录。", "Unable to resolve Save Vault directory.");
            Add("vault.err.no_saves", "当前转译目录 build\\saves 中尚未找到任何存档文件。", "No save files were found in build\\saves.");
            Add("vault.err.verify_failed", "备份压缩包校验未通过：{0}", "Backup archive verification failed: {0}");
            Add("vault.err.zip_missing", "找不到指定的备份压缩包。", "Backup ZIP file not found.");
            Add("vault.err.missing_manifest", "压缩包缺少 manifest.json 校验清单，非有效的 Snap 存档备份。", "Archive is missing manifest.json (not a valid Snap save backup).");
            Add("vault.err.empty_manifest", "备份清单为空，拒绝恢复以免清空当前存档。", "Backup manifest is empty; refusing restore to protect live saves.");
            Add("vault.err.unexpected_entry", "压缩包包含非法条目：{0}", "Archive contains unexpected entry: {0}");
            Add("vault.err.unsafe_path", "检测到不安全的相对路径，已拦截：{0}", "Blocked unsafe relative path: {0}");
            Add("vault.err.missing_file", "压缩包缺少清单中的存档文件：{0}", "Archive is missing listed save file: {0}");
            Add("vault.err.size_mismatch", "文件大小不匹配：{0}（期望 {1} 字节，实际 {2} 字节）", "File size mismatch for {0} (expected {1} B, got {2} B)");
            Add("vault.err.hash_mismatch", "SHA-256 校验失败（文件可能已损坏）：{0}", "SHA-256 mismatch (file may be corrupted): {0}");
            Add("vault.err.count_mismatch", "归档文件数量不匹配（清单 {0} 个，实际 {1} 个）。", "Archive file count mismatch (manifest {0}, actual {1}).");
            Add("vault.err.prerestore_failed", "恢复前自动备份当前存档失败，已中止恢复以确保安全：{0}", "Pre-restore safety backup failed; restore aborted to protect live saves: {0}");
            Add("vault.err.import_folder_empty", "所选目录中未找到可识别的存档（已检查 Snap build\\saves、xgamesave、7952987A/vN 及 Save Game Data）。", "No recognized saves found in the selected folder (checked Snap build\\saves, xgamesave, 7952987A/vN, and Save Game Data).");
            Add("vault.err.zip_too_many_files", "压缩包内文件过多（上限 2,000 个），已拦截以确保安全。", "Archive contains too many entries (limit: 2,000); blocked for safety.");
            Add("vault.err.zip_too_large", "压缩包解压体积超过 256 MB 安全上限，已拦截。", "Archive exceeds the 256 MB uncompressed safety limit; blocked.");
            Add("vault.err.zip_no_saves", "该 ZIP 压缩包中未检测到任何 Snap、7952987A 或 Save Game Data 存档文件。", "No Snap, 7952987A, or Save Game Data save files were found inside this ZIP.");
            Add("vault.err.export_bad_path", "导出路径无效，请选择有效的目标文件路径。", "Invalid export path; please select a valid destination file.");
            Add("vault.err.preclean_failed", "清理旧目录前自动备份旧存档失败，已中止清理以防丢失存档：{0}", "Failed to back up old saves before cleanup; cleanup aborted to prevent save loss: {0}");
            Add("vault.err.preclean_migrate_failed", "旧存档已备份至保险箱，但自动迁移到新目录失败，已中止清理：{0}", "Old saves were backed up to Vault, but migrating them to the new folder failed; cleanup aborted: {0}");

            Add("msg.vault.title", "通用存档管理", "Universal Save Manager");
            Add("msg.vault.backup_ok", "存档已校验并安全备份！\n\n文件数：{0} 个（{1}）\n快照文件：{2}\n存放目录：{3}", "Saves verified and backed up safely!\n\nFiles: {0} ({1})\nSnapshot: {2}\nVault: {3}");
            Add("msg.vault.backup_empty_found_old", "当前转译目录 build\\saves 暂无存档，但在旧目录中检测到 {0} 个存档文件：\n{1}\n\n是否立即将该旧目录存档导入安全保险箱并恢复到当前目录？", "No saves exist in the current build\\saves, but {0} save file(s) were found in an older folder:\n{1}\n\nImport those saves into the Save Vault and restore them to your current folder now?");
            Add("msg.vault.backup_empty", "当前生效存档目录暂无存档文件。\n可点击「选择存档」直接共用其它启动器存档目录，或导入存档 ZIP。", "No save files exist in the active save folder yet.\nClick Select Saves to share another launcher's folder directly or import a save ZIP.");
            Add("msg.vault.backup_fail", "备份存档失败：{0}", "Save backup failed: {0}");
            Add("msg.vault.restore_confirm", "确定要切换到以下存档快照吗？\n\n快照：{0}\n时间：{1}（{2} 个文件，{3}）\n目标：{4}\n\n• 切换前会自动把当前目录已有存档再备份一份到保险箱（防误覆盖）\n• 全程 SHA-256 校验通过后才会原子切换", "Switch active saves to this snapshot?\n\nSnapshot: {0}\nTime: {1} ({2} files, {3})\nTarget: {4}\n\n• Existing live saves will be automatically backed up to the Vault first\n• Files are verified via SHA-256 before atomic swap");
            Add("msg.vault.restore_ok", "存档已校验并成功恢复！\n\n已恢复：{0} 个文件（{1}）\n目标目录：{2}{3}", "Saves verified and restored!\n\nRestored: {0} files ({1})\nTarget: {2}{3}");
            Add("msg.vault.import_universal_ok", "存档已自动识别转换并安全导入！\n\n识别格式：{0}\n导入存档项：{1} 个容器 · {2} 个文件（{3}）\n生效目录：{4}{5}", "Saves auto-converted and imported safely!\n\nDetected Format: {0}\nImported: {1} container(s) · {2} files ({3})\nActive Folder: {4}{5}");
            Add("msg.vault.restore_ok_prebak", "\n切换前旧存档已自动另存为：{0}", "\nPrevious live saves were auto-backed up as: {0}");
            Add("msg.vault.restore_fail", "存档操作未完成（原有存档已保持完好）：\n{0}", "Save operation did not complete (existing live saves remain intact):\n{0}");
            Add("msg.vault.import_folder_dlg", "选择任意存档目录（兼容 Snap、VIctory、WingVIn、Suspect、mandy、Vodka、7952987A、SARC0000 或裸存档文件所在目录）", "Select any save folder (Snap, VIctory, WingVIn, Suspect, mandy, Vodka, 7952987A, SARC0000, or raw Save Game Data folder)");
            Add("msg.vault.import_zip_filter", "所有存档压缩包 (*.zip)|*.zip", "All Save Archives (*.zip)|*.zip");
            Add("msg.vault.import_zip_title", "选择要导入的存档 ZIP（兼容 Snap、通用包及所有其它启动器存档）", "Select Save ZIP to Import (Snap, Universal, or Any Other Launcher)");
            Add("msg.vault.import_ext_zip_confirm", "检测到外部存档压缩包：\n{0}\n\n启动器将自动提取并写入 Snap 统一 7952987A 存档目录：\n{1}\n\n• 切换前会自动把当前已有存档备份到安全保险箱\n• 是否立即导入并使用该存档？", "External save ZIP detected:\n{0}\n\nSnap will extract it cleanly into the unified 7952987A save folder:\n{1}\n\n• Existing live saves will be auto-backed up to the Save Vault first\n• Import and use this save now?");
            Add("msg.vault.choose_dir_dlg", "选择任意存档目录（可选 WingVIn / Suspect / mandy / Vodka / VIctory 的存档目录或自定义目录；Snap 将直接读写该目录，无需转换）", "Select any save folder (WingVIn, Suspect, mandy, Vodka, VIctory, or any custom folder; Snap reads & writes it directly with zero conversion)");
            Add("msg.vault.choose_dir_ok", "已直接关联存档目录！\n\n当前生效目录：{0}\n\n• 无需导入或转换，下次启动游戏将直接读写此目录（7952987A 通用格式）\n• 与其它启动器指向同一目录时，游戏进度实时互通\n• 随时可点「默认」切回 Snap 自带目录", "Active save folder linked!\n\nActive Folder: {0}\n\n• Zero conversion or copying — Snap will read & write this 7952987A folder directly\n• Pointing Snap and other launchers to the same folder keeps progress live-synced\n• Click Default anytime to return to Snap's built-in save folder");
            Add("msg.vault.use_detected_confirm", "确定直接共用以下启动器的存档目录吗？\n\n来源：{0}\n目录：{1}\n内容：{2} 个存档容器（{3}）\n\n• 无需复制或转换，Snap 与该启动器将直接读写同一份 7952987A 存档，进度实时互通\n• 每次退出游戏后 Snap 仍会自动为你备份一份到安全保险箱", "Share this launcher's save folder directly?\n\nSource: {0}\nFolder: {1}\nContents: {2} container(s) ({3})\n\n• Zero copying or conversion — Snap and this launcher share the exact same 7952987A saves live\n• Snap still auto-backs up your saves to Save Vault on exit");
            Add("msg.vault.export_zip_title", "导出标准 7952987A 通用存档 ZIP（全启动器直接通用）", "Export Standard 7952987A Universal Save ZIP (Works in All Launchers)");
            Add("msg.vault.export_zip_filter",
                "标准 7952987A 通用存档包 — Snap + 所有其它启动器通用 (*.zip)|*.zip|Snap 校验备份快照 (*.zip)|*.zip",
                "Standard 7952987A Universal Save — Snap + All Other Launchers (*.zip)|*.zip|Snap Verified Vault Snapshot (*.zip)|*.zip");
            Add("msg.vault.export_ok", "标准通用存档已成功导出！\n\n导出格式：{0}\n包含内容：{1} 个存档容器 · {2} 个文件（{3}）\n保存位置：{4}\n\n• 单一标准 7952987A 格式：导回 Snap 或给 VIctory / WingVIn / Suspect / mandy / Vodka 都能直接用\n\n是否在资源管理器中打开导出位置？", "Universal save exported!\n\nFormat: {0}\nIncluded: {1} container(s) · {2} files ({3})\nSaved to: {4}\n\n• Single standard 7952987A format: works directly in Snap, VIctory, WingVIn, Suspect, mandy & Vodka\n\nOpen the exported file location in Explorer?");
            Add("msg.vault.export_fail", "导出存档失败：{0}", "Save export failed: {0}");
            Add("msg.vault.select_first", "请先在列表中选择一份快照。", "Please select a snapshot from the list first.");
            Add("msg.vault.busy", "转译或游戏运行期间禁止操作存档，请先等待完成或关闭游戏。", "Cannot modify saves while converting or while the game is running.");
            Add("log.vault.auto_exit_ok", "[SAVE_VAULT] 游戏退出后已自动备份存档：{0}（{1} 个文件，{2}）", "[SAVE_VAULT] Auto-backed up saves after game exit: {0} ({1} files, {2})");
            Add("log.vault.auto_exit_skip", "[SAVE_VAULT] 游戏退出检测：存档内容无变化，跳过重复自动备份", "[SAVE_VAULT] Game exit check: saves unchanged, skipped duplicate auto-backup");
            Add("log.vault.auto_exit_warn", "[SAVE_VAULT] 警告：游戏退出自动备份失败（不影响现有存档）：{0}", "[SAVE_VAULT] WARN: Post-exit auto-backup failed (live saves unaffected): {0}");
            Add("log.vault.preclean_ok", "[SAVE_VAULT] 清理旧目录前已自动保护旧存档 -> 保险箱={0}，已迁移到新目录={1}", "[SAVE_VAULT] Protected old saves before cleanup -> vault={0}, migrated_to_new={1}");
            Add("demo.vault.status", "当前存档：4 个文件 (1.84 MB) · 保险箱：3 份 · 最近：今天 21:40", "Live: 4 files (1.84 MB) · Vault: 3 · Last: Today 21:40");
            Add("demo.vault.path", "安全目录：%UserProfile%\\Saved Games\\Snap\\SaveVault", "Vault: %UserProfile%\\Saved Games\\Snap\\SaveVault");
            Add("demo.vault.t1", "2026-12-30 21:40:12", "2026-12-30 21:40:12");
            Add("demo.vault.t2", "2026-12-30 19:15:08", "2026-12-30 19:15:08");
            Add("demo.vault.t3", "2026-12-29 23:02:45", "2026-12-29 23:02:45");

            Add("msg.proxy_dll.title",
                "检测到第三方注入 / 代理 DLL",
                "Third-Party Proxy / Injector DLL Detected");
            Add("msg.proxy_dll.body",
                "在游戏目录中检测到非官方第三方代理或注入文件：\n{0}\n\n目录：{1}\n\n• Snap 已原生内置 AMD FSR 4、Intel XeSS 3、NVIDIA DLSS 与帧生成，无需外挂 OptiScaler 或其它代理 DLL\n• 第三方代理 DLL（如 winmm.dll / dxgi.dll）会劫持系统库或伪造显卡厂商，极易导致画面异常与显卡挂死闪退\n\n建议点击「否」先移除上述文件后再启动；是否仍要强制启动游戏？",
                "Unofficial third-party proxy or injector file(s) were detected in the game folder:\n{0}\n\nFolder: {1}\n\n- Snap already includes native AMD FSR 4, Intel XeSS 3, NVIDIA DLSS, and Frame Generation; external injectors such as OptiScaler are not needed\n- Proxy DLLs (e.g. winmm.dll / dxgi.dll) hijack system libraries or spoof GPU vendors and frequently cause visual glitches or GPU hang crashes\n\nClick No to cancel and remove these files first, or Yes to launch anyway.");
            Add("log.proxy_dll.detected",
                "[3P_PROXY_DETECTED] 在游戏目录检测到第三方代理/注入文件：{0}（目录：{1}）",
                "[3P_PROXY_DETECTED] Third-party proxy/injector file(s) detected: {0} (dir: {1})");
            Add("log.proxy_dll.user_continued",
                "[3P_PROXY_DETECTED] 用户忽略警告继续启动（文件：{0}）",
                "[3P_PROXY_DETECTED] User chose to launch anyway despite detected file(s): {0}");

            // One-click GUI Disk Shrink & .pc_ovl-aware Revert (Zero CLI)
            Add("home.btn.shrink", "释放空间", "Free Space");
            Add("home.btn.shrink_tip",
                "老用户无损释放硬盘空间（免重转）：支持无损重压几何与贴图包（省约 40 GB、流送解压更快）及只读复用原版目录（最高可省 ~155 GB），原版目录严格只读 0 修改。",
                "Losslessly free disk space for existing installs (no recook): recompress geometry & textures (~40 GB saved, faster streaming) and/or read-only reuse original folder (up to ~155 GB saved). Original folder is strictly read-only.");
            Add("cfg.disk.shrink_btn", "释放硬盘空间（无损瘦身）", "Free Disk Space (Shrink)");
            Add("cfg.disk.shrink_tip",
                "免重转、无损清理已有 PC 安装的磁盘空间：可选无损高压重压几何与贴图（无需原版目录，且流送解压提速）或只读复用原版 Xbox 目录（最高可省 ~155 GB），原版目录 0 修改，随时可一键还原。",
                "Shrink an existing PC installation losslessly without recooking: recompress geometry & textures (no source folder needed, faster streaming) and/or read-only reuse the original Xbox folder (up to ~155 GB saved). Source stays untouched; revert anytime.");
            Add("msg.ro_revert.body_v2",
                "即将把 {0} 个只读复用原版 RPF9 与 {1} 个差分映射包（合计约 {2:F2} GiB）逐个校验恢复为完全独立的本地文件：\n• 原件目录仅以只读方式读取，绝不修改或删除原件\n• 需目标盘至少预留约 {3:F2} GiB 可用空间（含安全余量）\n\n确定现在开始恢复吗？",
                "Restore {0} read-only reused RPF9 archive(s) and expand {1} overlay package(s) (~{2:F2} GiB total) back into full standalone local files?\n• Source folder is strictly read-only and never modified or deleted\n• Requires ~{3:F2} GiB free space on the target volume (incl. safety margin)\n\nProceed now?");
            Add("msg.ro_revert.done_v2",
                "已恢复为完全独立模式：补齐 {0} 个原版 RPF9 并还原 {1} 个差分包（合计 {2:F2} GiB），原件目录只读未改动。",
                "Reverted to standalone mode: restored {0} RPF9 archive(s) and expanded {1} overlay package(s) ({2:F2} GiB total); source folder remained untouched.");

            Add("modal.shrink.title", "释放硬盘空间 · 无损瘦身", "Free Disk Space · Lossless Shrink");
            Add("modal.shrink.subtitle",
                "专为已有安装的免重转空间清理工具：勾选下方选项后点击「开始瘦身」，无需输入任何命令。",
                "Zero-recook lossless disk cleanup for existing installations: pick your options below and click Start Shrink. No commands required.");
            Add("modal.shrink.safety_banner",
                "安全承诺：原版 Xbox 目录全程严格只读（0 写入 / 0 删除 / 0 硬链接）；所有替换均先校验临时文件再原子生效，支持中断续跑，并可随时一键恢复独立副本。",
                "Safety guarantee: Original Xbox folder is strictly READ-ONLY (0 writes / 0 deletes / 0 hardlinks). Every file is verified before atomic swap, crash-resumable, and 1-click revertible.");
            Add("modal.shrink.summary_fmt",
                "当前安装：{0:F1} GB  ·  所在盘剩余：{1:F1} GB  ·  已选预计释放：约 {2:F1} GB",
                "Installed: {0:F1} GB  ·  Volume Free: {1:F1} GB  ·  Selected Savings: ~{2:F1} GB");
            Add("modal.shrink.summary_none",
                "当前安装：{0:F1} GB  ·  所在盘剩余：{1:F1} GB  ·  当前已处于最优精简状态",
                "Installed: {0:F1} GB  ·  Volume Free: {1:F1} GB  ·  Already fully optimized");
            Add("modal.shrink.opt1_title",
                "无损重压几何与贴图包（推荐 · 无需原版目录）",
                "Lossless Geometry & Texture Recompression (Recommended · No Source Needed)");
            Add("modal.shrink.opt1_desc_fmt",
                "检测到 {0} 个旧版几何包 + {1} 个旧版贴图包，预计省约 {2:F1} GB；同时游戏流送解压提速 ~39%，画质与帧率零损失。",
                "Detected {0} legacy geometry + {1} legacy texture pack(s): saves ~{2:F1} GB and speeds up streaming decode by ~39% with zero visual or FPS loss.");
            Add("modal.shrink.opt1_done",
                "所有几何包与贴图包均已是最新高速压缩格式，无需重复处理。",
                "All geometry and texture packs are already in the latest fast compressed format.");
            Add("modal.shrink.opt2_title",
                "只读复用原版 Xbox 目录（省空间最大 · 不改动原版文件）",
                "Read-Only Reuse Original Xbox Folder (Maximum Savings · Source Untouched)");
            Add("modal.shrink.opt2_desc_fmt",
                "清理 {0} 个重复原版大包（立省 {1:F1} GB）+ 转换 {2} 个差分映射包（再省约 {3:F1} GB）；运行游戏时需保持原版目录在线。",
                "Deduplicate {0} unmodified RPF9(s) ({1:F1} GB) + convert {2} cooked RPF9(s) to overlays (~{3:F1} GB); original folder must remain online while playing.");
            Add("modal.shrink.opt2_done",
                "当前安装已启用只读复用与差分映射，无额外重复大包可清理。",
                "Read-only reuse and overlays are already active; no duplicate archives remain.");
            Add("modal.shrink.opt2_src_lbl", "原版 Xbox 目录（只读）：", "Original Xbox Folder (Read-Only):");
            Add("modal.shrink.opt2_src_hint", "请选择原版 1.0.2.1 游戏文件夹（仅只读验证，绝不写入）", "Select original 1.0.2.1 folder (strictly read-only, never modified)");
            Add("modal.shrink.opt2_src_browse", "浏览...", "Browse...");
            Add("modal.shrink.opt2_hdd_warn",
                "提示：所选原版目录位于机械硬盘/慢速盘，开启只读复用可能略微增加加载耗时（不影响原盘安全）。",
                "Note: Selected source folder is on an HDD/slow drive; RO reuse may slightly increase load times.");
            Add("modal.shrink.opt3_title",
                "深度压缩贴图 RPF9（可选 · 额外再省约 {0:F1} GB，耗时较长）",
                "Deep Deflate Texture RPF9s (Optional · Extra ~{0:F1} GB, Slower)");
            Add("modal.shrink.opt3_desc",
                "需先勾选上方「只读复用原版 Xbox 目录」：对剩余已改贴图包启用标准高压缩率重打包（约耗时 40–60 分钟，挂机可选，0 帧率/画质回退）。",
                "Requires Read-Only Reuse above: repacks modified RPF9 textures with high standard Deflate (~40-60 min, optional idle task, zero FPS/visual regression).");
            Add("modal.shrink.btn_start", "开始瘦身", "Start Shrink");
            Add("modal.shrink.btn_start_est", "开始瘦身（约省 {0:F1} GB）", "Start Shrink (~{0:F1} GB)");
            Add("modal.shrink.btn_stop", "安全停止", "Stop Safely");
            Add("modal.shrink.btn_revert", "恢复独立副本", "Revert to Standalone");
            Add("modal.shrink.status_idle", "就绪：点击「开始瘦身」后将自动校验并逐个安全替换，过程可随时停止。", "Ready: click Start Shrink to verify and replace files safely. You may stop between files anytime.");
            Add("modal.shrink.status_canceling", "正在等待当前文件校验完成后安全停止（不会损坏任何文件）...", "Waiting for current file verification to finish before stopping safely...");
            Add("modal.shrink.confirm_title", "确认开始无损瘦身", "Confirm Lossless Disk Shrink");
            Add("modal.shrink.confirm_body",
                "即将对当前 PC 安装执行无损空间清理：\n• 预计释放空间：约 {0:F1} GB\n• 选定项目：{1}\n• 原版 Xbox 目录全程严格只读（0 修改 / 0 删除 / 0 硬链接）\n• 瘦身期间请勿启动游戏，过程可随时安全停止或中断续跑\n\n确认立即开始吗？",
                "Start lossless disk shrink on your PC installation?\n• Estimated space freed: ~{0:F1} GB\n• Selected actions: {1}\n• Original Xbox folder stays strictly READ-ONLY (0 writes / 0 deletes / 0 hardlinks)\n• Do not launch the game while shrinking; safe to stop and resume anytime\n\nProceed now?");
            Add("modal.shrink.done_title", "无损瘦身完成", "Lossless Shrink Complete");
            Add("modal.shrink.done_body",
                "硬盘空间清理已完成！\n\n清理前：{0:F2} GB\n清理后：{1:F2} GB\n实际释放：{2:F2} GB\n\n处理明细：只读复用 {3} 个原版大包 · 几何包 {4} 个 · 贴图包 {5} 个 · 差分映射 {6} 个。\n原版 Xbox 目录严格只读 0 修改；如需恢复完全独立安装，随时可点击「恢复独立副本」。",
                "Disk shrink completed!\n\nBefore: {0:F2} GB\nAfter: {1:F2} GB\nActual space freed: {2:F2} GB\n\nDetails: {3} RO-reused archive(s) · {4} geometry pack(s) · {5} texture pack(s) · {6} overlay(s).\nOriginal Xbox folder remained untouched (0 writes). Revert to standalone anytime.");
            Add("modal.shrink.canceled_body",
                "已安全停止瘦身！已完成的文件已保留生效（已释放 {0:F2} GB），未处理的文件保持原样，下次打开点击「开始瘦身」即可断点续跑。",
                "Shrink stopped safely! Already-completed files remain active ({0:F2} GB freed) and remaining files are untouched. Click Start Shrink again anytime to resume.");
            Add("modal.shrink.fail_body",
                "瘦身未能全部完成（已完成文件有效，原版目录与剩余文件均完好无损）：\n{0}",
                "Shrink did not fully complete (completed files remain valid; source and remaining files are intact):\n{0}");
            Add("modal.shrink.err_no_option", "请至少勾选一项可清理的项目。", "Please select at least one shrink option with eligible files.");
            Add("modal.shrink.err_need_source", "已勾选「只读复用原版 Xbox 目录」，请先点击「浏览...」选择原版 1.0.2.1 文件夹。", "Read-Only Reuse is checked: please click Browse... to select your original 1.0.2.1 folder first.");
            Add("modal.shrink.err_busy", "当前正在执行转译、更新或游戏运行中，请先等待完成或关闭游戏后再清理空间。", "Cannot shrink disk while converting, updating, or while the game is running.");
            Add("modal.shrink.browse_dlg", "选择原版 Xbox 1.0.2.1 文件夹（仅只读验证与读取，绝不修改或删除任何原版文件）", "Select original Xbox 1.0.2.1 folder (strictly read-only, never modified or deleted)");
            Add("modal.shrink.prog_ro14", "正在只读校验原版大包 ({0}/{1})：{2}", "Verifying original archive read-only ({0}/{1}): {2}");
            Add("modal.shrink.prog_ttpf", "正在无损重压贴图包 ({0}/{1})：{2}", "Recompressing texture pack ({0}/{1}): {2}");
            Add("modal.shrink.prog_g6rg", "正在无损重压几何包 ({0}/{1})：{2}", "Recompressing geometry sidecar ({0}/{1}): {2}");
            Add("modal.shrink.prog_ovl", "正在生成只读差分包 ({0}/{1})：{2}", "Building read-only overlay ({0}/{1}): {2}");
            Add("modal.shrink.prog_sigs", "正在更新完整性校验清单...", "Updating integrity signature manifest...");
            Add("modal.shrink.tag_recomp", "无损重压几何与贴图", "Geometry & Texture Recompress");
            Add("modal.shrink.tag_ro", "只读复用与差分映射", "Read-Only Reuse & Overlays");
            Add("modal.shrink.tag_l12", "深度压缩 RPF9 贴图", "Deep Deflate RPF9");

            // =========================================================================
            // Mod Asset Converter (PC Native Offline Cook)
            // =========================================================================
            Add("cfg.kicker.mods", "05 // MOD 资产转换", "05 // MOD CONVERTER");
            Add("cfg.mods.badge_empty", "0 个 MOD", "0 MODS");
            Add("cfg.mods.badge_count", "{0} 个 MOD", "{0} MODS");
            Add("cfg.mods.status_no_out", "请先选择有效游戏目录后使用 Mod 转换。", "Select a valid game folder to manage & convert mods.");
            Add("cfg.mods.status_fmt", "Mods 目录：{0} 个 · PC v2 纹理缓存：{1} 份", "Mods folder: {0} · PC v2 texture cache: {1}");
            Add("cfg.mods.btn_import", "导入 Mod (.zip)", "Import Mod (.zip)");
            Add("cfg.mods.btn_import_tip", "解压第三方 Mod 压缩包到 Mods 目录并自动离线转换为 PC 原生纹理格式", "Extract a mod ZIP into Mods/ and offline-convert its textures to PC Native v2");
            Add("cfg.mods.btn_cook", "转换全部 Mod", "Convert All Mods");
            Add("cfg.mods.btn_cook_tip", "扫描 Mods 目录中的 .ttpf、独立 RSC8、Add-on 扩展包与 RPF9 并离线转换为 PC 原生格式（原版资产自动备份到 _vanilla_backup）", "Scan Mods/ for .ttpf, standalone RSC8, Add-on packs & RPF9 overrides and offline-cook to PC native (vanilla assets auto-backed up to _vanilla_backup)");
            Add("cfg.mods.btn_open", "打开 Mods 目录", "Open Mods Folder");
            Add("cfg.mods.btn_open_tip", "在资源管理器中打开游戏根目录下的 Mods 文件夹", "Open the Mods folder inside your game directory in Explorer");
            Add("cfg.mods.btn_restore", "还原原版资产", "Restore Vanilla");
            Add("cfg.mods.btn_restore_tip", "从 _vanilla_backup 无损恢复被 Mod 修改的原版 RPF9，并移除通过转换器导入的 Add-on 扩展包", "Losslessly restore vanilla RPF9 assets from _vanilla_backup and remove imported Add-on packs");
            Add("msg.mods.title", "Mod 资产转换（PC 原生）", "Mod Asset Converter (PC Native)");
            Add("msg.mods.busy", "当前正在安装、转换或运行游戏，请稍后再操作 Mod。", "Cannot convert mods while installing, converting, or running the game.");
            Add("msg.mods.no_cooker", "未找到 tools\\rpf9_cooker.exe，请确保启动器工具目录完整。", "tools\\rpf9_cooker.exe was not found; please ensure the launcher tools folder is intact.");
            Add("msg.mods.zip_title", "选择要导入并转换的 Mod 压缩包 (.zip)", "Select Mod Archive (.zip) to Import & Convert");
            Add("msg.mods.zip_filter", "Mod 压缩包 (*.zip)|*.zip", "Mod Archives (*.zip)|*.zip");
            Add("msg.mods.empty_mods", "Mods 目录暂无任何 Mod，请先点击「导入 Mod (.zip)」或将 Mod 文件夹放入：\n{0}", "No mods found in Mods/. Click Import Mod (.zip) or place a mod folder into:\n{0}");
            Add("msg.mods.cooking", "正在离线转换 Mod 资产（.ttpf / RSC8 / Add-on Pack / RPF9 -> PC 原生）…", "Offline-converting mod assets (.ttpf / RSC8 / Add-on Pack / RPF9 -> PC native)...");
            Add("msg.mods.cook_ok", "Mod 资产转换完成！\n\n目标目录：{0}\n.ttpf 总计：{1} 个（新转换 {2} · 缓存命中 {3} · 已是 PC v2 {4}）\n独立 RSC8 扫描：{5} 个（已转换内嵌纹理 {6} 个）{7}", "Mod asset conversion complete!\n\nTarget: {0}\n.ttpf total: {1} (cooked {2} · cached {3} · already v2 {4})\nStandalone RSC8 scanned: {5} (embedded textures cooked: {6}){7}");
            Add("msg.mods.cook_addon_line", "\nAdd-on 扩展包已烘焙：{0} 个 · 原版 RPF9 重烘焙：{1} 个（原版已备份至 _vanilla_backup）", "\nAdd-on packs cooked: {0} · Root RPF9 recooked: {1} (originals backed up in _vanilla_backup)");
            Add("msg.mods.cook_warn_hdr", "\n\n兼容性提示：\n", "\n\nCompatibility notices:\n");
            Add("msg.mods.cook_fail", "Mod 资产转换失败：{0}", "Mod asset conversion failed: {0}");
            Add("msg.mods.import_bad_zip", "导入失败：压缩包无效或包含不安全路径（{0}）。", "Import failed: archive is invalid or contains unsafe paths ({0}).");
            Add("msg.mods.restore_none", "当前游戏目录未检测到已烘焙的 Add-on 扩展包或 _vanilla_backup 原版备份，无需还原。", "No cooked Add-on packs or _vanilla_backup snapshots were found in this game directory.");
            Add("msg.mods.restore_confirm", "确定要还原原版 PC 资产吗？\n\n目标目录：{0}\n\n• 将从 _vanilla_backup 无损恢复原版 RPF9 与关联文件\n• 将移除通过转换器导入的 Add-on 扩展包并重建签名清单\n• 不会删除存档或 Mods\\ 目录中的原始文件", "Restore vanilla PC assets now?\n\nTarget: {0}\n\n- Restores original RPF9 files and sidecars from _vanilla_backup\n- Removes imported Add-on packs and rebuilds signature manifests\n- Your saves and original files inside Mods\\ will not be deleted");
            Add("msg.mods.restoring", "正在从 _vanilla_backup 无损还原原版资产…", "Restoring vanilla assets from _vanilla_backup...");
            Add("msg.mods.restore_ok", "原版资产已无损还原！\n\n已恢复原版文件：{0} 个\n已移除 Add-on 扩展包：{1} 个\n签名清单已自动重建。", "Vanilla assets restored losslessly!\n\nVanilla files restored: {0}\nAdd-on packs removed: {1}\nSignature manifests rebuilt automatically.");
            Add("msg.mods.restore_fail", "还原原版资产失败：{0}", "Failed to restore vanilla assets: {0}");

            // =========================================================================
            // Opt-in External PC NGX Upscaler Channel (Point-and-Click Product UX)
            // =========================================================================
            Add("cfg.kicker.extngx", "06 // 第三方超分插件（可选）", "06 // EXTERNAL UPSCALER (OPT-IN)");
            Add("cfg.extngx.badge_off", "已关闭 · 原生", "OFF · NATIVE");
            Add("cfg.extngx.badge_found_off", "发现插件 · 未启用", "FOUND · OFF");
            Add("cfg.extngx.badge_no_dll", "已开启 · 未导入", "ON · NO PLUGIN");
            Add("cfg.extngx.badge_ready", "已就绪 · {0}", "READY · {0}");
            Add("cfg.extngx.status_no_out", "请先选择有效游戏目录后管理第三方超分插件。", "Select a valid game folder to manage external upscaler plugins.");
            Add("cfg.extngx.status_off", "默认关闭（零开销）。如需使用 OptiScaler 等外部超分或 NGX 摄影 Mod，点下方一键导入即可。", "Off by default (zero overhead). Import OptiScaler or an NGX plugin below to enable on any GPU.");
            Add("cfg.extngx.status_found_off", "检测到已有插件（{0}），当前未启用；打开下方开关即可生效。", "Existing plugin detected ({0}), currently disabled; flip the toggle below to enable.");
            Add("cfg.extngx.status_on_missing", "外部超分通道已开启，请点击「导入插件 (ZIP / DLL)…」选择您下载的 OptiScaler 压缩包或 nvngx.dll。", "Channel enabled. Click Import Plugin (ZIP / DLL)... to select your OptiScaler ZIP or nvngx.dll.");
            Add("cfg.extngx.status_ready", "已就绪：{0}（{1}）。点击「开始游戏」后即可在游戏内画质菜单切换或自动生效。", "Ready: {0} ({1}). Launch the game to switch in Graphics Settings or auto-activate.");
            Add("cfg.extngx.toggle_enable", "启用外部超分通道（OptiScaler / NGX）", "Enable External Upscaler (OptiScaler / NGX)");
            Add("cfg.extngx.toggle_enable_tip", "默认关闭。开启后允许加载您自行导入的外部 nvngx.dll（如 OptiScaler），支持 AMD/Intel/NVIDIA 全系显卡且不伪造显卡型号，绝不附带任何第三方文件。", "Off by default. Lets Snap load your own imported nvngx.dll (such as OptiScaler) on AMD/Intel/NVIDIA GPUs without spoofing GPU vendor IDs. No third-party binaries are bundled.");
            Add("cfg.extngx.toggle_autoselect", "启动游戏时默认切换到外部 NGX", "Auto-select External NGX on Launch");
            Add("cfg.extngx.toggle_autoselect_tip", "开启后每次启动游戏将直接激活外部 NGX 超分（进游戏后仍可在「设置 → 画质 → 超分辨率」随时实时切换回 FSR / XeSS / TAA2）。", "Automatically activates External NGX when launching the game (you can still switch live to FSR / XeSS / TAA2 anytime in Settings -> Graphics -> Upscaling).");
            Add("cfg.extngx.btn_import", "导入插件 (ZIP / DLL)…", "Import Plugin (ZIP / DLL)...");
            Add("cfg.extngx.btn_import_tip", "选择您下载的 OptiScaler 压缩包 (.zip) 或 nvngx.dll / OptiScaler.dll，自动解压配置并开启外部超分通道，无需手动改名或编辑配置文件。", "Pick a downloaded OptiScaler .zip archive or nvngx.dll / OptiScaler.dll to extract, configure, and enable automatically with zero manual renaming or config editing.");
            Add("cfg.extngx.btn_open", "打开插件目录", "Open Plugin Folder");
            Add("cfg.extngx.btn_open_tip", "在资源管理器中打开游戏目录下的 assets\\ngx 插件文件夹（便于查看或微调 OptiScaler.ini）。", "Open the assets\\ngx plugin folder in Explorer (handy for viewing or tweaking OptiScaler.ini).");
            Add("cfg.extngx.btn_remove", "移除插件", "Remove Plugin");
            Add("cfg.extngx.btn_remove_tip", "一键清理 assets\\ngx 中的外部超分插件并关闭通道，恢复 100% 原生默认模式。", "Remove imported external upscaler files from assets\\ngx and turn off the channel to restore 100% stock native mode.");
            Add("msg.extngx.title", "第三方超分插件（OptiScaler / NGX）", "External Upscaler Plugin (OptiScaler / NGX)");
            Add("msg.extngx.busy", "当前正在安装、转换或运行游戏，请先等待完成或关闭游戏后再管理插件。", "Cannot manage external upscaler plugins while installing, converting, or running the game.");
            Add("msg.extngx.pick_title", "选择 OptiScaler 压缩包 (.zip) 或外部 NGX 插件 (.dll)", "Select OptiScaler Archive (.zip) or External NGX Plugin (.dll)");
            Add("msg.extngx.pick_filter", "超分插件 (*.zip;*.dll)|*.zip;*.dll|ZIP 压缩包 (*.zip)|*.zip|DLL 插件 (*.dll)|*.dll", "Upscaler Plugins (*.zip;*.dll)|*.zip;*.dll|ZIP Archives (*.zip)|*.zip|DLL Plugins (*.dll)|*.dll");
            Add("msg.extngx.import_ok", "外部超分插件已导入并自动启用！\n\n已就绪文件：{0}\n存放目录：{1}{2}\n\n• 现在直接点击「开始游戏」即可自动生效\n• 进游戏后也可随时在「设置 → 画质 → 超分辨率」实时切换\n• 如需恢复纯原生模式，点「移除插件」即可一键还原", "External upscaler plugin imported and enabled!\n\nReady file: {0}\nFolder: {1}{2}\n\n- Click Play Now to use it automatically\n- You can also switch upscalers live anytime in Settings -> Graphics -> Upscaling\n- Click Remove Plugin anytime to return to 100% stock native mode");
            Add("msg.extngx.import_renamed_note", "\n（已自动将 OptiScaler.dll 配置为 nvngx.dll，无需运行 bat 脚本或手动改名）", "\n(Automatically configured OptiScaler.dll as nvngx.dll; no bat script or manual renaming needed)");
            Add("msg.extngx.import_fail", "导入外部超分插件失败：\n{0}", "Failed to import external upscaler plugin:\n{0}");
            Add("msg.extngx.err_no_dll_in_zip", "该压缩包中未找到 nvngx.dll、_nvngx.dll 或 OptiScaler.dll，请确认选择的是正确的 OptiScaler / NGX 插件压缩包。", "No nvngx.dll, _nvngx.dll, or OptiScaler.dll was found inside this archive. Please select a valid OptiScaler or NGX plugin ZIP.");
            Add("msg.extngx.err_bad_ext", "仅支持导入 .zip 压缩包或 .dll 文件。", "Only .zip archives and .dll files are supported.");
            Add("msg.extngx.remove_confirm", "确定要移除已导入的外部超分插件并关闭外部超分通道吗？\n\n将清理目录：{0}\n\n• 不会影响游戏原版文件、存档或 Mods\\ 目录\n• 移除后游戏自动恢复 100% 原生默认模式", "Remove the imported external upscaler plugin and disable the channel?\n\nFolder to clean: {0}\n\n- Your game files, saves, and Mods\\ folder will not be touched\n- The game immediately returns to 100% stock native mode");
            Add("msg.extngx.remove_ok", "已移除外部超分插件并关闭外部超分通道，游戏已恢复纯原生模式。", "External upscaler plugin removed and channel disabled. Stock native mode restored.");
            Add("msg.extngx.remove_fail", "移除插件失败：{0}", "Failed to remove plugin: {0}");
            Add("log.extngx.imported", "[EXT_NGX] 已一键导入外部超分插件：{0} -> {1}（自动启用通道与启动默认切换）", "[EXT_NGX] Imported external upscaler plugin: {0} -> {1} (channel and launch auto-select enabled)");
            Add("log.extngx.removed", "[EXT_NGX] 已一键移除外部超分插件并关闭外部 NGX 通道（{0}）", "[EXT_NGX] Removed external upscaler plugin and disabled External NGX channel ({0})");
            Add("log.extngx.launch_on", "[EXT_NGX] 已按用户配置启用外部 NGX 通道（auto_select={0}，plugin={1}）", "[EXT_NGX] Launching with user opt-in External NGX channel (auto_select={0}, plugin={1})");
            Add("cfg.foot.extngx_btn", "超分插件", "Upscaler Plugin");
            Add("cfg.foot.extngx_tip", "打开第三方超分插件管理（OptiScaler / 外部 NGX）：一键导入压缩包或 DLL，零配置文件操作。", "Open External Upscaler Plugin Manager (OptiScaler / NGX): one-click ZIP/DLL import with zero manual config editing.");
            Add("modal.extngx.title", "第三方超分插件 · OptiScaler / 外部 NGX", "External Upscaler Plugin · OptiScaler / NGX");
            Add("modal.extngx.subtitle", "专为 AMD / Intel / NVIDIA 显卡准备的零命令插件管理：点一下导入压缩包或 DLL 即可开箱使用，绝不附带第三方文件，默认关闭零开销。", "Zero-CLI plugin manager for AMD / Intel / NVIDIA GPUs: import an OptiScaler ZIP or nvngx.dll in one click. Off by default with zero overhead and zero bundled third-party binaries.");
            Add("modal.extngx.card1_desc", "允许加载您自行导入的外部 nvngx.dll（如 OptiScaler），并兼容摄影类 NGX 扩展；始终保持真实物理显卡型号，绝不伪造 N 卡，AMD Wave64 着色器零影响。", "Allows Snap to load your own imported nvngx.dll (such as OptiScaler) and NGX photography extensions while keeping your true physical GPU vendor ID intact (zero AMD Wave64 shader corruption).");
            Add("modal.extngx.card2_desc", "启动游戏后自动切换至外部 NGX 超分；进游戏后仍可在「设置 → 画质 → 超分辨率」随时实时切回 AMD FSR 4 / Intel XeSS 3 / 原生 TAA2，无需重启。", "Automatically activates External NGX on launch; you can still switch live back to AMD FSR 4 / Intel XeSS 3 / Native TAA2 anytime inside Settings -> Graphics -> Upscaling without restarting.");
            Add("modal.extngx.btn_import", "一键导入插件 (ZIP / DLL)…", "Import Plugin (ZIP / DLL)...");
        }
    }
}
