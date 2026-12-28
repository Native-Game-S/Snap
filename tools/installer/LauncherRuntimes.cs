using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Threading;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;

namespace GTA6Launcher {
    /// <summary>One DLL taken out of a runtime package; Size and Sha256 identify the pinned version.</summary>
    internal sealed class RuntimeFile {
        internal readonly string Entry;
        internal readonly string Name;
        internal readonly long Size;
        internal readonly string Sha256;

        internal RuntimeFile(string entry, long size, string sha256) {
            Entry = entry;
            Name = entry.Substring(entry.LastIndexOf('/') + 1);
            Size = size;
            Sha256 = sha256;
        }
    }

    /// <summary>A third-party download with pinned URL, size and SHA-256, installed to assets\{Folder}.</summary>
    internal sealed class RuntimePackage {
        internal readonly string Folder;
        internal readonly string Version;
        internal readonly string Url;
        internal readonly long ZipSize;
        internal readonly string ZipSha256;
        internal readonly RuntimeFile[] Files;

        internal RuntimePackage(string folder, string version, string url, long zipSize, string zipSha256, params RuntimeFile[] files) {
            Folder = folder;
            Version = version;
            Url = url;
            ZipSize = zipSize;
            ZipSha256 = zipSha256;
            Files = files;
        }
    }

    internal enum RuntimeState {
        NotInstalled = 0,
        Incomplete = 1,
        CheckFailed = 2,
        Installed = 3
    }

    internal sealed partial class LauncherForm {
        // The folders and file names are the ones runtime/native/src/streamline.rs looks for next to doomsday.exe.
        internal static readonly RuntimePackage StreamlinePackage = new RuntimePackage(
            "streamline", "2.14.16",
            "https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip",
            276016170L, "32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b",
            new RuntimeFile("bin/x64/sl.interposer.dll", 652928L, "b1d7395aebd7b9722841d64dcf7433680020b6a8e421f851c16d5ba0c2182edf"),
            new RuntimeFile("bin/x64/sl.common.dll", 843904L, "38eea3b4209afc455636ea372b5933d65fcc13becec6c84d101dcfc4d8648f75"),
            new RuntimeFile("bin/x64/sl.pcl.dll", 360064L, "5698c38e722318681f215c9fe68e45b9bedd51378acc699d8eee26e961e57770"),
            new RuntimeFile("bin/x64/sl.dlss.dll", 422016L, "18871eea87c90345da97d8109faa81ea7d5840e8d99b51b55b0e46cfa177f84e"),
            new RuntimeFile("bin/x64/nvngx_dlss.dll", 58956912L, "d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e"),
            new RuntimeFile("bin/x64/sl.dlss_g.dll", 637056L, "3ed9538df724993bea8a050195a6a78b9c8c8a566d5b05ade477aab3c390e90f"),
            new RuntimeFile("bin/x64/nvngx_dlssg.dll", 7506544L, "8d59d49b36410dd6b62fef2503a5871d347415bd85d943fa0848563a95dd50c7"),
            new RuntimeFile("bin/x64/sl.reflex.dll", 388736L, "443577e869352436ff7ec8f4d9c90418d3e95368436ce219261e0f4f07a38122"));

        internal static readonly RuntimePackage MfgUnlockerPackage = new RuntimePackage(
            "mfg", "1.8.2",
            "https://github.com/dashdogy/MFG-Unlocker/releases/download/v1.8.2/MFGUnlocker-v1.8.2.zip",
            7198261L, "b8cd74e4aed75478e0a93e81e66c26fcb3e4ee22ea4533e3d95df4b2f16c1a35",
            new RuntimeFile("MFGUnlocker.dll", 20100096L, "b61d7f8441a369b2b2c795b73ed4a17d2ca379ed26ab48f45bd31c50a442089a"));

        private static readonly RuntimePackage[] RuntimePackages = new RuntimePackage[] { StreamlinePackage, MfgUnlockerPackage };

        /// <summary>Everything a download writes before the DLLs are in place lives here, on the same drive as assets.</summary>
        internal static string RuntimeTempDirStatic(RuntimePackage pkg, string assetsDir) {
            return Path.Combine(assetsDir, ".runtime_tmp_" + pkg.Folder);
        }

        private static bool DeleteRuntimeTempStatic(string tmpDir) {
            // A virus scanner can hold a freshly written DLL for a moment.
            for (int attempt = 0; attempt < 10; attempt++) {
                try {
                    if (!Directory.Exists(tmpDir)) return true;
                    Directory.Delete(tmpDir, true);
                } catch {
                    Thread.Sleep(100);
                }
            }
            return !Directory.Exists(tmpDir);
        }

        /// <summary>Removes what a killed launcher or a power cut left behind.</summary>
        internal static void CleanupRuntimeTempStatic(string assetsDir) {
            if (string.IsNullOrEmpty(assetsDir)) return;
            foreach (RuntimePackage pkg in RuntimePackages) {
                string tmp = RuntimeTempDirStatic(pkg, assetsDir);
                try { if (Directory.Exists(tmp)) Directory.Delete(tmp, true); } catch { }
            }
        }

        /// <summary>Compares the installed DLLs with the pinned SHA-256; problem names the missing or differing ones.</summary>
        internal static RuntimeState InspectRuntimeStatic(RuntimePackage pkg, string assetsDir, out string problem) {
            var missing = new List<string>();
            var bad = new List<string>();
            foreach (RuntimeFile f in pkg.Files) {
                var fi = new FileInfo(Path.Combine(assetsDir, pkg.Folder, f.Name));
                if (!fi.Exists) {
                    missing.Add(f.Name);
                    continue;
                }
                bool ok = false;
                try {
                    ok = fi.Length == f.Size
                        && string.Equals(ComputeFileSha256(fi.FullName, null), f.Sha256, StringComparison.OrdinalIgnoreCase);
                } catch { }
                if (!ok) bad.Add(f.Name);
            }
            problem = string.Join(", ", (missing.Count > 0 ? missing : bad).ToArray());
            if (missing.Count == pkg.Files.Length) return RuntimeState.NotInstalled;
            if (missing.Count > 0) return RuntimeState.Incomplete;
            return bad.Count == 0 ? RuntimeState.Installed : RuntimeState.CheckFailed;
        }

        /// <summary>Windows refuses write access to a DLL that a running game has loaded.</summary>
        private static bool AnyRuntimeFileInUseStatic(RuntimePackage pkg, string assetsDir) {
            foreach (RuntimeFile f in pkg.Files) {
                string path = Path.Combine(assetsDir, pkg.Folder, f.Name);
                if (!File.Exists(path)) continue;
                try {
                    using (new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None)) { }
                } catch (IOException) {
                    return true;
                }
            }
            return false;
        }

        /// <summary>
        /// Downloads and verifies the package, then puts only its listed DLLs into assets\{Folder}. The previous DLLs
        /// come back if that fails, and the temporary folder is removed on every path.
        /// </summary>
        internal static bool InstallRuntimePackageStatic(
            RuntimePackage pkg,
            string assetsDir,
            Action<int, long, long> onProgress,
            Action onInstalling,
            Func<bool> isCancelled,
            out string error)
        {
            error = null;
            string tmp = RuntimeTempDirStatic(pkg, assetsDir);
            try {
                if (!DeleteRuntimeTempStatic(tmp)) {
                    error = LauncherStrings.F("rt.err.temp", tmp);
                    return false;
                }
                if (AnyRuntimeFileInUseStatic(pkg, assetsDir)) {
                    error = LauncherStrings.T("rt.err.in_use");
                    return false;
                }

                string zip = Path.Combine(tmp, "package.zip");
                if (!DownloadAndVerifyPackageStatic(pkg.Url, zip, pkg.ZipSize, pkg.ZipSha256, 15000, 30000, onProgress, isCancelled, null, out error)) {
                    return false;
                }
                if (onInstalling != null) onInstalling();

                using (ZipArchive archive = ZipFile.OpenRead(zip)) {
                    foreach (RuntimeFile f in pkg.Files) {
                        ZipArchiveEntry entry = archive.GetEntry(f.Entry);
                        if (entry == null || entry.Length != f.Size) {
                            error = LauncherStrings.F("rt.err.entry", f.Name);
                            return false;
                        }
                        entry.ExtractToFile(Path.Combine(tmp, f.Name));
                    }
                }
                if (isCancelled != null && isCancelled()) {
                    error = LauncherStrings.T("upd.dl.canceled");
                    return false;
                }
                if (AnyRuntimeFileInUseStatic(pkg, assetsDir)) {
                    error = LauncherStrings.T("rt.err.in_use");
                    return false;
                }
                ReplaceRuntimeFilesStatic(pkg, tmp, Path.Combine(assetsDir, pkg.Folder));
                return true;
            } catch (Exception ex) {
                error = LauncherStrings.F("rt.err.failed", ex.Message);
                return false;
            } finally {
                if (!DeleteRuntimeTempStatic(tmp) && error == null) {
                    error = LauncherStrings.F("rt.err.temp", tmp);
                }
            }
        }

        private static void ReplaceRuntimeFilesStatic(RuntimePackage pkg, string tmp, string target) {
            Directory.CreateDirectory(target);
            string oldDir = Path.Combine(tmp, "old");
            Directory.CreateDirectory(oldDir);
            var touched = new List<RuntimeFile>();
            try {
                foreach (RuntimeFile f in pkg.Files) {
                    string dst = Path.Combine(target, f.Name);
                    touched.Add(f);
                    if (File.Exists(dst)) File.Move(dst, Path.Combine(oldDir, f.Name));
                    File.Move(Path.Combine(tmp, f.Name), dst);
                }
            } catch {
                foreach (RuntimeFile f in touched) {
                    string dst = Path.Combine(target, f.Name);
                    string old = Path.Combine(oldDir, f.Name);
                    try {
                        if (File.Exists(old)) {
                            if (File.Exists(dst)) File.Delete(dst);
                            File.Move(old, dst);
                        } else if (!File.Exists(Path.Combine(tmp, f.Name))) {
                            File.Delete(dst);
                        }
                    } catch { }
                }
                throw;
            }
        }

        // =========================================================================
        // Runtime page
        // =========================================================================
        private sealed class RuntimeRow {
            internal RuntimePackage Package;
            internal string TextKey;
            internal TextBlock Title;
            internal TextBlock Description;
            internal TextBlock Details;
            internal TextBlock Status;
            internal Button Action;
            internal Grid ProgressTrack;
            internal ScaleTransform ProgressScale;
            internal RuntimeState State;
            internal string Problem;
            internal bool Checked;
            internal string LastError;
        }

        private TextBlock _lblNavRuntime;
        private Button _btnNavRuntime;
        private Grid _viewRuntime;
        private TextBlock _lblRuntimeKicker;
        private TextBlock _lblRuntimeIntro;
        private TextBlock _lblRuntimeFoot;
        private Button _btnRuntimeBack;
        private readonly RuntimeRow[] _runtimeRows = new RuntimeRow[] {
            new RuntimeRow { Package = StreamlinePackage, TextKey = "rt.sl" },
            new RuntimeRow { Package = MfgUnlockerPackage, TextKey = "rt.mfg" }
        };
        private RuntimeRow _runtimeActive;
        private bool _runtimeInstalling;
        private int _runtimePct;
        private int _runtimeCheckSeq;
        private volatile bool _runtimeCancelRequested;
        private Thread _runtimeThread;

        internal bool IsRuntimeBusy { get { return _runtimeActive != null; } }

        internal string RuntimeRowTextForTest(int index) {
            RuntimeRow row = _runtimeRows[index];
            return row.Title.Text + "\n" + row.Details.Text + "\n" + row.Status.Text + "\n" + Convert.ToString(row.Action.Content);
        }

        private Grid BuildRuntimeView() {
            var wrap = new Grid { Margin = new Thickness(24, 6, 24, 18) };
            var sheet = CreateObsidianGlassCard(22, new Thickness(26, 20, 26, 16));
            var dock = new DockPanel { LastChildFill = true };

            var head = new StackPanel { Margin = new Thickness(0, 0, 0, 4) };
            _lblRuntimeKicker = CreateKickerText("", 8);
            _lblRuntimeIntro = CreateRuntimeText(12, ColPlat2);
            head.Children.Add(_lblRuntimeKicker);
            head.Children.Add(_lblRuntimeIntro);
            DockPanel.SetDock(head, Dock.Top);
            dock.Children.Add(head);

            var foot = new DockPanel { Margin = new Thickness(0, 11, 0, 0) };
            _btnRuntimeBack = CreatePrimaryCtaButton("", false);
            _btnRuntimeBack.Height = 33;
            _btnRuntimeBack.Padding = new Thickness(15, 0, 15, 0);
            _btnRuntimeBack.FontSize = 12;
            _btnRuntimeBack.Click += delegate { SwitchTab(LauncherTab.Home, true); };
            DockPanel.SetDock(_btnRuntimeBack, Dock.Right);
            foot.Children.Add(_btnRuntimeBack);
            _lblRuntimeFoot = CreateRuntimeText(10.5, ColPlat3);
            _lblRuntimeFoot.VerticalAlignment = VerticalAlignment.Center;
            _lblRuntimeFoot.Margin = new Thickness(0, 0, 16, 0);
            foot.Children.Add(_lblRuntimeFoot);
            DockPanel.SetDock(foot, Dock.Bottom);
            dock.Children.Add(foot);

            var rows = new StackPanel();
            foreach (RuntimeRow row in _runtimeRows) rows.Children.Add(BuildRuntimeRow(row));
            dock.Children.Add(rows);

            SetGlassCardContent(sheet, dock);
            wrap.Children.Add(sheet);
            ApplyRuntimeTexts();
            return wrap;
        }

        private static TextBlock CreateRuntimeText(double size, Color color) {
            return new TextBlock { FontSize = size, Foreground = FreezeBrush(color), TextWrapping = TextWrapping.Wrap };
        }

        private Border BuildRuntimeRow(RuntimeRow row) {
            var body = new DockPanel { LastChildFill = true };

            row.Action = CreateObsidianRectButton("", 34, 16);
            row.Action.MinWidth = 128;
            row.Action.VerticalAlignment = VerticalAlignment.Center;
            row.Action.Margin = new Thickness(22, 0, 0, 0);
            row.Action.Click += delegate { OnRuntimeActionClicked(row); };
            DockPanel.SetDock(row.Action, Dock.Right);
            body.Children.Add(row.Action);

            var text = new StackPanel();
            row.Title = CreateRuntimeText(14, ColPlat1);
            row.Title.FontWeight = FontWeights.SemiBold;
            row.Description = CreateRuntimeText(12, ColPlat2);
            row.Description.Margin = new Thickness(0, 5, 0, 0);
            row.Details = CreateRuntimeText(10.5, ColPlat3);
            row.Details.FontFamily = FontMono;
            row.Details.Margin = new Thickness(0, 6, 0, 0);
            row.Status = CreateRuntimeText(12, ColPlat2);
            row.Status.FontWeight = FontWeights.SemiBold;
            row.Status.Margin = new Thickness(0, 8, 0, 0);
            text.Children.Add(row.Title);
            text.Children.Add(row.Description);
            text.Children.Add(row.Details);
            text.Children.Add(row.Status);

            row.ProgressScale = new ScaleTransform(0, 1);
            row.ProgressTrack = new Grid { Height = 4, Margin = new Thickness(0, 7, 0, 0), Visibility = Visibility.Hidden };
            row.ProgressTrack.Children.Add(new Border { CornerRadius = new CornerRadius(2), Background = FreezeBrush(Color.FromArgb(36, 210, 240, 228)) });
            row.ProgressTrack.Children.Add(new Border {
                CornerRadius = new CornerRadius(2),
                Background = FreezeBrush(ColEmeraldBright),
                RenderTransform = row.ProgressScale
            });
            text.Children.Add(row.ProgressTrack);
            body.Children.Add(text);

            return new Border {
                BorderBrush = FreezeBrush(Color.FromArgb(26, 210, 240, 228)),
                BorderThickness = new Thickness(0, 1, 0, 0),
                Padding = new Thickness(0, 14, 0, 12),
                Margin = new Thickness(0, 10, 0, 0),
                Child = body
            };
        }

        private void ApplyRuntimeTexts() {
            if (_lblNavRuntime != null) _lblNavRuntime.Text = LauncherStrings.T("nav.runtime");
            if (_lblRuntimeKicker == null) return;
            _lblRuntimeKicker.Text = LauncherStrings.T("rt.kicker");
            _lblRuntimeIntro.Text = LauncherStrings.T("rt.intro");
            _lblRuntimeFoot.Text = LauncherStrings.T("rt.foot");
            _btnRuntimeBack.Content = LauncherStrings.T("cfg.foot.back");
            foreach (RuntimeRow row in _runtimeRows) {
                RuntimePackage pkg = row.Package;
                row.Title.Text = LauncherStrings.F(row.TextKey + ".title", pkg.Version);
                row.Description.Text = LauncherStrings.T(row.TextKey + ".desc");
                row.Details.Text = LauncherStrings.F("rt.details", new Uri(pkg.Url).Host,
                    Math.Round(pkg.ZipSize / 1048576.0), pkg.Files.Length, "assets\\" + pkg.Folder);
            }
            RenderRuntimeRows();
        }

        private void RenderRuntimeRows() {
            if (_lblRuntimeKicker == null) return;
            foreach (RuntimeRow row in _runtimeRows) {
                bool active = ReferenceEquals(row, _runtimeActive);
                string status;
                Color color = ColPlat2;
                if (active) {
                    long totalMb = (long)Math.Round(row.Package.ZipSize / 1048576.0);
                    status = _runtimeCancelRequested ? LauncherStrings.T("rt.st.canceling")
                        : _runtimeInstalling ? LauncherStrings.T("rt.st.installing")
                        : LauncherStrings.F("rt.st.downloading", _runtimePct, totalMb * _runtimePct / 100, totalMb);
                    color = ColInfo;
                } else if (!_outputValid && string.IsNullOrEmpty(_activeDemoMode)) {
                    status = LauncherStrings.T("rt.st.no_output");
                    color = ColWarn;
                } else if (!string.IsNullOrEmpty(row.LastError)) {
                    status = row.LastError;
                    color = ColErr;
                } else if (!row.Checked) {
                    status = LauncherStrings.T("rt.st.checking");
                } else {
                    switch (row.State) {
                        case RuntimeState.Installed: status = LauncherStrings.F("rt.st.installed", row.Package.Version); color = ColEmeraldBright; break;
                        case RuntimeState.CheckFailed: status = LauncherStrings.F("rt.st.bad", row.Problem); color = ColErr; break;
                        case RuntimeState.Incomplete: status = LauncherStrings.F("rt.st.incomplete", row.Problem); color = ColErr; break;
                        default: status = LauncherStrings.T("rt.st.none"); break;
                    }
                }
                row.Status.Text = status;
                row.Status.Foreground = FreezeBrush(color);
                row.ProgressTrack.Visibility = active ? Visibility.Visible : Visibility.Hidden;
                row.ProgressScale.ScaleX = _runtimePct / 100.0;
                bool verified = row.Checked && row.State == RuntimeState.Installed;
                row.Action.Content = LauncherStrings.T(active ? "rt.btn.cancel"
                    : verified ? "rt.btn.installed"
                    : row.Checked && row.State != RuntimeState.NotInstalled ? "rt.btn.reinstall" : "rt.btn.download");
                row.Action.IsEnabled = active
                    ? !_runtimeInstalling && !_runtimeCancelRequested
                    : row.Checked && !verified && _outputValid && !_busy && !IsRuntimeBusy;
                row.Action.Opacity = row.Action.IsEnabled ? 1.0 : 0.45;
            }
        }

        /// <summary>Checks the installed DLLs off the UI thread; hashing them reads about 90 MB.</summary>
        private void RefreshRuntimeStatus() {
            int seq = ++_runtimeCheckSeq;
            foreach (RuntimeRow row in _runtimeRows) row.Checked = false;
            RenderRuntimeRows();
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) return;
            string assets = _assetsDir;
            ThreadPool.QueueUserWorkItem(delegate {
                foreach (RuntimeRow r in _runtimeRows) {
                    RuntimeRow row = r;
                    string problem;
                    RuntimeState state = InspectRuntimeStatic(row.Package, assets, out problem);
                    if (state == RuntimeState.CheckFailed || state == RuntimeState.Incomplete) {
                        AppendLog(LauncherStrings.F("rt.log.check", row.Package.Folder, problem));
                    }
                    RunOnUi(delegate {
                        if (seq != _runtimeCheckSeq) return;
                        row.State = state;
                        row.Problem = problem;
                        row.Checked = true;
                        RenderRuntimeRows();
                    });
                }
            });
        }

        private void OnRuntimeActionClicked(RuntimeRow row) {
            if (ReferenceEquals(row, _runtimeActive)) {
                _runtimeCancelRequested = true;
                RenderRuntimeRows();
                return;
            }
            if (IsRuntimeBusy || _busy) return;
            ValidateOutputFolder();
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) {
                RenderRuntimeRows();
                return;
            }

            string assets = _assetsDir;
            _runtimeActive = row;
            _runtimeInstalling = false;
            _runtimeCancelRequested = false;
            _runtimePct = 0;
            foreach (RuntimeRow r in _runtimeRows) r.LastError = null;
            AppendLog(LauncherStrings.F("rt.log.start", row.Package.Url, Path.Combine(assets, row.Package.Folder)));
            RefreshUiState();

            _runtimeThread = new Thread(delegate() {
                string error;
                bool ok = InstallRuntimePackageStatic(row.Package, assets,
                    delegate(int pct, long got, long total) { RunOnUi(delegate { _runtimePct = pct; RenderRuntimeRows(); }); },
                    delegate { RunOnUi(delegate { _runtimeInstalling = true; RenderRuntimeRows(); }); },
                    delegate { return _runtimeCancelRequested; },
                    out error);
                bool canceled = !ok && _runtimeCancelRequested;
                AppendLog(ok ? LauncherStrings.F("rt.log.done", row.Package.Folder, row.Package.Version)
                    : LauncherStrings.F("rt.log.failed", row.Package.Folder, error));
                if (ok && error != null) AppendLog(error);
                RunOnUi(delegate {
                    row.LastError = canceled ? null : error;
                    _runtimeActive = null;
                    RefreshUiState();
                    RefreshRuntimeStatus();
                });
            });
            _runtimeThread.IsBackground = true;
            _runtimeThread.Start();
        }

        /// <summary>
        /// Lets a running download remove its temporary files before the process exits. If the network does not answer
        /// in time, CleanupRuntimeTempStatic does it at the next start.
        /// </summary>
        private void StopRuntimeDownloadForExit() {
            _runtimeCancelRequested = true;
            Thread t = _runtimeThread;
            if (t != null && t.IsAlive) t.Join(4000);
        }
    }
}
