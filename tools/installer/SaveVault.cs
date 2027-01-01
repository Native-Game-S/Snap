using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

namespace GTA6Launcher {
    internal enum SaveSnapshotKind {
        Manual = 0,
        AutoExit = 1,
        AutoPreClean = 2,
        AutoPreRestore = 3
    }

    internal sealed class SaveFileEntry {
        public string RelPath = "";
        public long Size;
        public string Sha256 = "";
    }

    internal sealed class SaveSnapshotInfo {
        public string ZipPath = "";
        public string FileName = "";
        public SaveSnapshotKind Kind = SaveSnapshotKind.Manual;
        public DateTime CreatedUtc = DateTime.MinValue;
        public string LauncherVersion = "";
        public string SourceOutputDir = "";
        public int FileCount;
        public long TotalBytes;
        public string ContentFingerprint = "";
        public List<SaveFileEntry> Files = new List<SaveFileEntry>();
    }

    internal sealed class SaveBackupResult {
        public bool Success;
        public bool SkippedUnchanged;
        public bool EmptySource;
        public SaveSnapshotInfo Snapshot;
        public string Error = "";
    }

    internal enum SaveFormatKind {
        Unknown = 0,
        SnapNative = 1,
        SnapVaultZip = 2,
        UniversalDualZip = 3,
        XGameSave7952987A = 4,
        PlainContainerTree = 5,
        LooseRawBlobs = 6
    }

    internal enum UniversalExportFormat {
        UniversalDualZip = 0,
        OtherPorts7952987AZip = 1,
        SnapNativeZip = 2
    }

    internal sealed class NormalizedSaveContainer {
        public string Name = "";
        public string DisplayName = "";
        public Dictionary<string, byte[]> Blobs = new Dictionary<string, byte[]>(StringComparer.OrdinalIgnoreCase);
        public DateTime LastModifiedUtc = DateTime.MinValue;
    }

    internal sealed class DetectedExternalSaveSource {
        public string PortLabel = "";
        public string SourcePath = "";
        public SaveFormatKind Format = SaveFormatKind.Unknown;
        public int ContainerCount;
        public int SlotCount;
        public long TotalBytes;
        public DateTime LatestModifiedUtc = DateTime.MinValue;
    }

    internal sealed class SaveExportResult {
        public bool Success;
        public string OutputPath = "";
        public UniversalExportFormat Format = UniversalExportFormat.UniversalDualZip;
        public int ExportedContainers;
        public int ExportedFiles;
        public long ExportedBytes;
        public string Error = "";
    }

    internal sealed class SaveRestoreResult {
        public bool Success;
        public int RestoredFiles;
        public long RestoredBytes;
        public SaveSnapshotInfo PreRestoreBackup;
        public SaveFormatKind DetectedFormat = SaveFormatKind.Unknown;
        public int ImportedContainers;
        public string Error = "";
    }

    internal static class SaveVault {
        internal const int ManifestSchemaVersion = 1;
        internal const int MaxAutoSnapshotsPerKind = 10;

        static SaveVault() {
            EnableLongPathSwitchesStatic();
        }

        internal static void EnableLongPathSwitchesStatic() {
            try {
                AppContext.SetSwitch("Switch.System.IO.UseLegacyPathHandling", false);
                AppContext.SetSwitch("Switch.System.IO.BlockLongPaths", false);
            } catch { }
        }

        internal static string StripLongPathPrefixStatic(string path) {
            if (string.IsNullOrEmpty(path)) return path;
            if (path.StartsWith(@"\\?\UNC\", StringComparison.OrdinalIgnoreCase)) {
                return @"\\" + path.Substring(8);
            }
            if (path.StartsWith(@"\\?\", StringComparison.Ordinal)) {
                return path.Substring(4);
            }
            return path;
        }

        internal static string ToLongPathStatic(string path) {
            if (string.IsNullOrWhiteSpace(path)) return path;
            if (path.StartsWith(@"\\?\", StringComparison.Ordinal)) return path;
            if (path.Length < 235) return path;
            string full;
            try {
                full = Path.GetFullPath(path);
            } catch {
                full = path;
            }
            if (full.StartsWith(@"\\?\", StringComparison.Ordinal)) return full;
            if (full.StartsWith(@"\\", StringComparison.Ordinal)) {
                return @"\\?\UNC\" + full.Substring(2);
            }
            if (full.Length >= 2 && full[1] == ':') {
                return @"\\?\" + full;
            }
            return full;
        }

        private static string Lp(string path) {
            return ToLongPathStatic(path);
        }

        // FOLDERID_SavedGames = {4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}
        private static readonly Guid FolderIdSavedGames = new Guid("4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4");

        [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
        private static extern int SHGetKnownFolderPath(
            [MarshalAs(UnmanagedType.LPStruct)] Guid rfid,
            uint dwFlags,
            IntPtr hToken,
            out IntPtr ppszPath);

        [DllImport("ole32.dll")]
        private static extern void CoTaskMemFree(IntPtr pv);

        internal static string TryGetWindowsSavedGamesDirStatic() {
            IntPtr ptr = IntPtr.Zero;
            try {
                int hr = SHGetKnownFolderPath(FolderIdSavedGames, 0, IntPtr.Zero, out ptr);
                if (hr == 0 && ptr != IntPtr.Zero) {
                    string p = Marshal.PtrToStringUni(ptr);
                    if (!string.IsNullOrWhiteSpace(p)) {
                        return p.Trim();
                    }
                }
            } catch {
            } finally {
                if (ptr != IntPtr.Zero) {
                    try { CoTaskMemFree(ptr); } catch { }
                }
            }
            try {
                string prof = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
                if (!string.IsNullOrWhiteSpace(prof)) {
                    return Path.Combine(prof.Trim(), "Saved Games");
                }
            } catch { }
            return null;
        }

        internal static string ResolveVaultDirStatic() {
            try {
                string testOv = Environment.GetEnvironmentVariable("GTA6_TEST_SAVE_VAULT");
                if (!string.IsNullOrWhiteSpace(testOv)) {
                    return Path.GetFullPath(testOv.Trim());
                }
            } catch { }

            string savedGames = TryGetWindowsSavedGamesDirStatic();
            if (!string.IsNullOrWhiteSpace(savedGames)) {
                try {
                    return Path.GetFullPath(Path.Combine(savedGames, "Snap", "SaveVault"));
                } catch { }
            }

            string localApp = LauncherForm.GetLocalAppDataRootStatic();
            if (!string.IsNullOrWhiteSpace(localApp)) {
                try {
                    return Path.GetFullPath(Path.Combine(localApp, LauncherForm.UserPrefsFolderName, "SaveVault"));
                } catch { }
            }
            return Path.GetFullPath(Path.Combine(Path.GetTempPath(), "Snap", "SaveVault"));
        }

        internal static string KindToWireStatic(SaveSnapshotKind kind) {
            switch (kind) {
                case SaveSnapshotKind.AutoExit: return "auto_exit";
                case SaveSnapshotKind.AutoPreClean: return "auto_preclean";
                case SaveSnapshotKind.AutoPreRestore: return "auto_prerestore";
                default: return "manual";
            }
        }

        internal static SaveSnapshotKind ParseKindStatic(string raw) {
            if (string.Equals(raw, "auto_exit", StringComparison.OrdinalIgnoreCase)) return SaveSnapshotKind.AutoExit;
            if (string.Equals(raw, "auto_preclean", StringComparison.OrdinalIgnoreCase)) return SaveSnapshotKind.AutoPreClean;
            if (string.Equals(raw, "auto_prerestore", StringComparison.OrdinalIgnoreCase)) return SaveSnapshotKind.AutoPreRestore;
            return SaveSnapshotKind.Manual;
        }

        internal static bool IsSafeRelativeSavePathStatic(string rawRel, out string normalizedRel) {
            normalizedRel = null;
            if (string.IsNullOrWhiteSpace(rawRel)) return false;
            if (rawRel.StartsWith("/", StringComparison.Ordinal) ||
                rawRel.StartsWith("\\", StringComparison.Ordinal) ||
                rawRel.IndexOf(':') >= 0) {
                return false;
            }
            string[] segs = rawRel.Split(new[] { '/', '\\' }, StringSplitOptions.None);
            var clean = new List<string>();
            for (int i = 0; i < segs.Length; i++) {
                string s = segs[i];
                if (s.Length == 0 || s == "." || s == "..") return false;
                for (int c = 0; c < s.Length; c++) {
                    if (s[c] < 0x20) return false;
                }
                clean.Add(s);
            }
            if (clean.Count == 0) return false;
            string leaf = clean[clean.Count - 1];
            if (leaf.StartsWith(".tmp_", StringComparison.OrdinalIgnoreCase)) return false;
            normalizedRel = string.Join("/", clean.ToArray());
            return true;
        }

        private static string ComputeStreamSha256(Stream st) {
            using (var sha = SHA256.Create()) {
                byte[] hash = sha.ComputeHash(st);
                var sb = new StringBuilder(64);
                for (int i = 0; i < hash.Length; i++) {
                    sb.Append(hash[i].ToString("X2", CultureInfo.InvariantCulture));
                }
                return sb.ToString();
            }
        }

        private static string ComputeFileSha256ShareReadWrite(string path) {
            using (var fs = new FileStream(Lp(path), FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                return ComputeStreamSha256(fs);
            }
        }

        private static string ComputeFingerprintStatic(List<SaveFileEntry> sortedEntries) {
            var sb = new StringBuilder();
            for (int i = 0; i < sortedEntries.Count; i++) {
                var e = sortedEntries[i];
                sb.Append(e.RelPath.ToLowerInvariant());
                sb.Append('|');
                sb.Append(e.Size.ToString(CultureInfo.InvariantCulture));
                sb.Append('|');
                sb.Append(e.Sha256.ToUpperInvariant());
                sb.Append('\n');
            }
            byte[] raw = Encoding.UTF8.GetBytes(sb.ToString());
            using (var sha = SHA256.Create()) {
                byte[] hash = sha.ComputeHash(raw);
                var outSb = new StringBuilder(64);
                for (int i = 0; i < hash.Length; i++) {
                    outSb.Append(hash[i].ToString("X2", CultureInfo.InvariantCulture));
                }
                return outSb.ToString();
            }
        }

        internal static void ScanLiveSavesStatic(
            string savesDir,
            out List<SaveFileEntry> entries,
            out long totalBytes,
            out string fingerprint)
        {
            entries = new List<SaveFileEntry>();
            totalBytes = 0;
            fingerprint = "";
            if (string.IsNullOrWhiteSpace(savesDir) || !Directory.Exists(Lp(savesDir))) {
                return;
            }
            string rootFull = StripLongPathPrefixStatic(Path.GetFullPath(savesDir)).TrimEnd('\\', '/') + "\\";
            var files = new List<string>();
            CollectSaveFilesRecursive(rootFull, files);
            for (int i = 0; i < files.Count; i++) {
                string full = StripLongPathPrefixStatic(Path.GetFullPath(files[i]));
                if (!full.StartsWith(rootFull, StringComparison.OrdinalIgnoreCase)) continue;
                string relRaw = full.Substring(rootFull.Length).Replace('\\', '/');
                string normRel;
                if (!IsSafeRelativeSavePathStatic(relRaw, out normRel)) continue;
                var fi = new FileInfo(Lp(full));
                string sha = ComputeFileSha256ShareReadWrite(full);
                entries.Add(new SaveFileEntry {
                    RelPath = normRel,
                    Size = fi.Length,
                    Sha256 = sha
                });
                totalBytes += fi.Length;
            }
            entries.Sort(delegate(SaveFileEntry a, SaveFileEntry b) {
                return StringComparer.OrdinalIgnoreCase.Compare(a.RelPath, b.RelPath);
            });
            if (entries.Count > 0) {
                fingerprint = ComputeFingerprintStatic(entries);
            }
        }

        private static void CollectSaveFilesRecursive(string dir, List<string> outFiles) {
            try {
                string lpDir = Lp(dir);
                foreach (string f in Directory.GetFiles(lpDir, "*", SearchOption.TopDirectoryOnly)) {
                    string cleanF = StripLongPathPrefixStatic(f);
                    string fn = Path.GetFileName(cleanF);
                    if (string.IsNullOrEmpty(fn)) continue;
                    if (fn.StartsWith(".tmp_", StringComparison.OrdinalIgnoreCase)) continue;
                    outFiles.Add(cleanF);
                }
                foreach (string sub in Directory.GetDirectories(lpDir, "*", SearchOption.TopDirectoryOnly)) {
                    string cleanSub = StripLongPathPrefixStatic(sub);
                    string dn = Path.GetFileName(cleanSub);
                    if (string.IsNullOrEmpty(dn)) continue;
                    if (dn.StartsWith("saves.__restore_", StringComparison.OrdinalIgnoreCase) ||
                        dn.StartsWith("saves._rt_", StringComparison.OrdinalIgnoreCase) ||
                        dn.StartsWith("saves._ro_", StringComparison.OrdinalIgnoreCase)) continue;
                    CollectSaveFilesRecursive(cleanSub, outFiles);
                }
            } catch { }
        }

        internal static void CountLiveSavesFastStatic(string savesDir, out int fileCount, out long totalBytes) {
            fileCount = 0;
            totalBytes = 0;
            if (string.IsNullOrWhiteSpace(savesDir) || !Directory.Exists(Lp(savesDir))) return;
            var files = new List<string>();
            CollectSaveFilesRecursive(StripLongPathPrefixStatic(Path.GetFullPath(savesDir)), files);
            for (int i = 0; i < files.Count; i++) {
                try {
                    totalBytes += new FileInfo(Lp(files[i])).Length;
                    fileCount++;
                } catch { }
            }
        }

        /// Narrow a user-chosen shared/custom save folder (e.g. D:\WingVIn or D:\WingVIn\data or ...\7952987A)
        /// down to the actual save subtree so backup & live file counting never sweep executables/logs/caches.
        internal static void ResolveCustomSaveBackupSourceStatic(
            string customSaveDir,
            out string effectiveDir,
            out string relPrefix)
        {
            effectiveDir = customSaveDir ?? "";
            relPrefix = "";
            if (string.IsNullOrWhiteSpace(customSaveDir) || !Directory.Exists(Lp(customSaveDir))) return;
            string norm = StripLongPathPrefixStatic(Path.GetFullPath(customSaveDir)).TrimEnd('\\', '/');
            string leaf = Path.GetFileName(norm);

            if (string.Equals(leaf, "00000000-0000-0000-0000-00007952987a", StringComparison.OrdinalIgnoreCase)) {
                effectiveDir = norm;
                relPrefix = XGameSave7952SubPath + "/";
                return;
            }
            if (string.Equals(leaf, "0009000000000001", StringComparison.OrdinalIgnoreCase)) {
                effectiveDir = norm;
                relPrefix = "7952987A/saves/0009000000000001/";
                return;
            }
            if (string.Equals(leaf, "7952987A", StringComparison.OrdinalIgnoreCase)) {
                effectiveDir = norm;
                relPrefix = "7952987A/";
                return;
            }
            if (string.Equals(leaf, "xgamesave", StringComparison.OrdinalIgnoreCase)) {
                effectiveDir = norm;
                relPrefix = "xgamesave/";
                return;
            }
            string[] nested7952 = new string[] {
                Path.Combine(norm, "7952987A"),
                Path.Combine(norm, "data", "7952987A"),
                Path.Combine(norm, "app", "saves", "7952987A"),
                Path.Combine(norm, "build", "saves", "7952987A"),
                Path.Combine(norm, "saves", "7952987A")
            };
            for (int i = 0; i < nested7952.Length; i++) {
                if (Directory.Exists(Lp(nested7952[i]))) {
                    effectiveDir = nested7952[i];
                    relPrefix = "7952987A/";
                    return;
                }
            }
            string[] nestedXgs = new string[] {
                Path.Combine(norm, "build", "saves", "xgamesave"),
                Path.Combine(norm, "saves", "xgamesave"),
                Path.Combine(norm, "xgamesave")
            };
            for (int i = 0; i < nestedXgs.Length; i++) {
                if (Directory.Exists(Lp(nestedXgs[i]))) {
                    effectiveDir = nestedXgs[i];
                    relPrefix = "xgamesave/";
                    return;
                }
            }
            effectiveDir = norm;
            relPrefix = "";
        }

        /// Resolves a user-selected directory (which may be <output>, <output>\build, <output>\build\saves,
        /// or <output>\build\saves\xgamesave) into a normalized saves directory and optional relative prefix.
        internal static bool ResolveImportSavesFolderStatic(
            string selectedDir,
            out string effectiveRootDir,
            out string relPrefix)
        {
            effectiveRootDir = null;
            relPrefix = "";
            if (string.IsNullOrWhiteSpace(selectedDir) || !Directory.Exists(selectedDir)) return false;
            string norm = Path.GetFullPath(selectedDir).TrimEnd('\\', '/');

            // Case 1: User picked <output> containing build\saves
            string nestedBuildSaves = Path.Combine(norm, "build", "saves");
            if (Directory.Exists(nestedBuildSaves)) {
                int cnt; long sz;
                CountLiveSavesFastStatic(nestedBuildSaves, out cnt, out sz);
                if (cnt > 0) {
                    effectiveRootDir = nestedBuildSaves;
                    relPrefix = "";
                    return true;
                }
            }
            // Case 2: User picked <output>\build containing saves
            string nestedSaves = Path.Combine(norm, "saves");
            if (Directory.Exists(nestedSaves)) {
                int cnt; long sz;
                CountLiveSavesFastStatic(nestedSaves, out cnt, out sz);
                if (cnt > 0) {
                    effectiveRootDir = nestedSaves;
                    relPrefix = "";
                    return true;
                }
            }
            // Case 3: User picked ...\xgamesave directly -> wrap entries under xgamesave/
            string leaf = Path.GetFileName(norm);
            if (string.Equals(leaf, "xgamesave", StringComparison.OrdinalIgnoreCase)) {
                int cnt; long sz;
                CountLiveSavesFastStatic(norm, out cnt, out sz);
                if (cnt > 0) {
                    effectiveRootDir = norm;
                    relPrefix = "xgamesave/";
                    return true;
                }
            }
            // Case 4: User picked ...\saves directly (or custom saves folder)
            {
                int cnt; long sz;
                CountLiveSavesFastStatic(norm, out cnt, out sz);
                if (cnt > 0) {
                    effectiveRootDir = norm;
                    relPrefix = "";
                    return true;
                }
            }
            return false;
        }

        internal static SaveBackupResult CreateBackupStatic(
            string savesDir,
            string vaultDir,
            SaveSnapshotKind kind,
            string launcherVersion,
            string sourceOutputDir,
            bool skipIfSameFingerprint,
            Action<string> logFn,
            string relPrefix = "")
        {
            var res = new SaveBackupResult();
            try {
                if (string.IsNullOrWhiteSpace(vaultDir)) {
                    res.Error = LauncherStrings.T("vault.err.no_vault_dir");
                    return res;
                }
                List<SaveFileEntry> entries;
                long totalBytes;
                string rawFp;
                ScanLiveSavesStatic(savesDir, out entries, out totalBytes, out rawFp);
                if (entries.Count == 0) {
                    res.EmptySource = true;
                    res.Error = LauncherStrings.T("vault.err.no_saves");
                    return res;
                }

                if (!string.IsNullOrEmpty(relPrefix)) {
                    string pfx = relPrefix.Replace('\\', '/');
                    if (!pfx.EndsWith("/", StringComparison.Ordinal)) pfx += "/";
                    for (int i = 0; i < entries.Count; i++) {
                        entries[i].RelPath = pfx + entries[i].RelPath;
                    }
                    entries.Sort(delegate(SaveFileEntry a, SaveFileEntry b) {
                        return StringComparer.OrdinalIgnoreCase.Compare(a.RelPath, b.RelPath);
                    });
                    rawFp = ComputeFingerprintStatic(entries);
                }

                Directory.CreateDirectory(vaultDir);

                if (skipIfSameFingerprint) {
                    List<SaveSnapshotInfo> existing = ListSnapshotsStatic(vaultDir);
                    if (existing.Count > 0 &&
                        string.Equals(existing[0].ContentFingerprint, rawFp, StringComparison.OrdinalIgnoreCase)) {
                        res.Success = true;
                        res.SkippedUnchanged = true;
                        res.Snapshot = existing[0];
                        return res;
                    }
                }

                DateTime nowUtc = DateTime.UtcNow;
                string prefix = KindToWireStatic(kind);
                string baseName = prefix + "_" + nowUtc.ToLocalTime().ToString("yyyyMMdd_HHmmss", CultureInfo.InvariantCulture);
                string finalZip = Path.Combine(vaultDir, baseName + ".zip");
                int sfx = 1;
                while (File.Exists(finalZip) || File.Exists(finalZip + ".tmp")) {
                    finalZip = Path.Combine(vaultDir, baseName + "_" + (sfx++) + ".zip");
                }
                string tmpZip = finalZip + ".tmp";

                var info = new SaveSnapshotInfo {
                    ZipPath = finalZip,
                    FileName = Path.GetFileName(finalZip),
                    Kind = kind,
                    CreatedUtc = nowUtc,
                    LauncherVersion = launcherVersion ?? "",
                    SourceOutputDir = sourceOutputDir ?? "",
                    FileCount = entries.Count,
                    TotalBytes = totalBytes,
                    ContentFingerprint = rawFp,
                    Files = entries
                };

                string manifestJson = SerializeManifestJson(info);
                string savesFull = Path.GetFullPath(savesDir).TrimEnd('\\', '/');
                string stripPfx = string.IsNullOrEmpty(relPrefix) ? "" : (relPrefix.Replace('\\', '/').TrimEnd('/') + "/");

                try {
                    using (var arch = ZipFile.Open(tmpZip, ZipArchiveMode.Create)) {
                        var manEntry = arch.CreateEntry("manifest.json", CompressionLevel.Optimal);
                        byte[] manBytes = new UTF8Encoding(false).GetBytes(manifestJson);
                        using (var ms = manEntry.Open()) {
                            ms.Write(manBytes, 0, manBytes.Length);
                        }
                        for (int i = 0; i < entries.Count; i++) {
                            var fe = entries[i];
                            string diskRel = (!string.IsNullOrEmpty(stripPfx) && fe.RelPath.StartsWith(stripPfx, StringComparison.OrdinalIgnoreCase))
                                ? fe.RelPath.Substring(stripPfx.Length)
                                : fe.RelPath;
                            string srcFile = Path.Combine(savesFull, diskRel.Replace('/', Path.DirectorySeparatorChar));
                            var ze = arch.CreateEntry("saves/" + fe.RelPath, CompressionLevel.Optimal);
                            using (var src = new FileStream(Lp(srcFile), FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                            using (var dst = ze.Open()) {
                                src.CopyTo(dst);
                            }
                        }
                    }

                    SaveSnapshotInfo verified;
                    string verifyErr;
                    if (!VerifyBackupZipStatic(tmpZip, out verified, out verifyErr)) {
                        try { if (File.Exists(tmpZip)) File.Delete(tmpZip); } catch { }
                        res.Error = LauncherStrings.F("vault.err.verify_failed", verifyErr);
                        return res;
                    }

                    File.Move(tmpZip, finalZip);
                    verified.ZipPath = finalZip;
                    verified.FileName = Path.GetFileName(finalZip);

                    if (kind != SaveSnapshotKind.Manual) {
                        PruneAutoSnapshotsByKindStatic(vaultDir, kind, MaxAutoSnapshotsPerKind);
                    }

                    if (logFn != null) {
                        logFn(string.Format(CultureInfo.InvariantCulture,
                            "[SAVE_VAULT] BACKUP_OK kind={0} files={1} bytes={2} zip={3}",
                            KindToWireStatic(kind), verified.FileCount, verified.TotalBytes, finalZip));
                    }
                    res.Success = true;
                    res.Snapshot = verified;
                    return res;
                } catch (Exception ex) {
                    try { if (File.Exists(tmpZip)) File.Delete(tmpZip); } catch { }
                    res.Error = ex.Message;
                    return res;
                }
            } catch (Exception ex) {
                res.Error = ex.Message;
                return res;
            }
        }

        private static void PruneAutoSnapshotsByKindStatic(string vaultDir, SaveSnapshotKind kind, int keepMax) {
            if (kind == SaveSnapshotKind.Manual || keepMax <= 0) return;
            try {
                List<SaveSnapshotInfo> all = ListSnapshotsStatic(vaultDir);
                var sameKind = new List<SaveSnapshotInfo>();
                for (int i = 0; i < all.Count; i++) {
                    if (all[i].Kind == kind) sameKind.Add(all[i]);
                }
                for (int i = keepMax; i < sameKind.Count; i++) {
                    try {
                        if (File.Exists(sameKind[i].ZipPath)) File.Delete(sameKind[i].ZipPath);
                    } catch { }
                }
            } catch { }
        }

        internal static List<SaveSnapshotInfo> ListSnapshotsStatic(string vaultDir) {
            var list = new List<SaveSnapshotInfo>();
            if (string.IsNullOrWhiteSpace(vaultDir) || !Directory.Exists(vaultDir)) return list;

            // Clean up any stale interrupted .zip.tmp files older than 2 minutes
            try {
                DateTime cutoff = DateTime.UtcNow.AddMinutes(-2);
                foreach (string tmp in Directory.GetFiles(vaultDir, "*.zip.tmp", SearchOption.TopDirectoryOnly)) {
                    try {
                        if (File.GetLastWriteTimeUtc(tmp) < cutoff) File.Delete(tmp);
                    } catch { }
                }
            } catch { }

            try {
                foreach (string zip in Directory.GetFiles(vaultDir, "*.zip", SearchOption.TopDirectoryOnly)) {
                    SaveSnapshotInfo info;
                    string err;
                    if (TryReadSnapshotManifestStatic(zip, out info, out err) && info != null) {
                        list.Add(info);
                    }
                }
            } catch { }

            list.Sort(delegate(SaveSnapshotInfo a, SaveSnapshotInfo b) {
                int cmp = b.CreatedUtc.CompareTo(a.CreatedUtc);
                return cmp != 0 ? cmp : StringComparer.OrdinalIgnoreCase.Compare(b.FileName, a.FileName);
            });
            return list;
        }

        internal static bool TryReadSnapshotManifestStatic(string zipPath, out SaveSnapshotInfo info, out string error) {
            info = null;
            error = null;
            if (string.IsNullOrWhiteSpace(zipPath) || !File.Exists(zipPath)) {
                error = LauncherStrings.T("vault.err.zip_missing");
                return false;
            }
            try {
                using (var arch = ZipFile.OpenRead(zipPath)) {
                    var man = arch.GetEntry("manifest.json");
                    if (man == null) {
                        error = LauncherStrings.T("vault.err.missing_manifest");
                        return false;
                    }
                    string text;
                    using (var sr = new StreamReader(man.Open(), Encoding.UTF8)) {
                        text = sr.ReadToEnd();
                    }
                    if (!TryParseManifestJson(text, out info, out error)) {
                        return false;
                    }
                    info.ZipPath = Path.GetFullPath(zipPath);
                    info.FileName = Path.GetFileName(zipPath);
                    return true;
                }
            } catch (Exception ex) {
                error = ex.Message;
                return false;
            }
        }

        internal static bool VerifyBackupZipStatic(string zipPath, out SaveSnapshotInfo info, out string error) {
            info = null;
            error = null;
            if (!TryReadSnapshotManifestStatic(zipPath, out info, out error) || info == null) {
                return false;
            }
            if (info.Files == null || info.Files.Count == 0) {
                error = LauncherStrings.T("vault.err.empty_manifest");
                return false;
            }
            try {
                using (var arch = ZipFile.OpenRead(zipPath)) {
                    var entryMap = new Dictionary<string, ZipArchiveEntry>(StringComparer.OrdinalIgnoreCase);
                    foreach (var ze in arch.Entries) {
                        string fullName = ze.FullName ?? "";
                        bool isDir = fullName.EndsWith("/", StringComparison.Ordinal) || fullName.EndsWith("\\", StringComparison.Ordinal);
                        if (isDir) continue;
                        if (string.Equals(fullName, "manifest.json", StringComparison.OrdinalIgnoreCase)) continue;
                        if (!fullName.StartsWith("saves/", StringComparison.OrdinalIgnoreCase)) {
                            error = LauncherStrings.F("vault.err.unexpected_entry", fullName);
                            return false;
                        }
                        string relPart = fullName.Substring("saves/".Length);
                        string normRel;
                        if (!IsSafeRelativeSavePathStatic(relPart, out normRel)) {
                            error = LauncherStrings.F("vault.err.unsafe_path", fullName);
                            return false;
                        }
                        entryMap[normRel] = ze;
                    }

                    long sumBytes = 0;
                    for (int i = 0; i < info.Files.Count; i++) {
                        SaveFileEntry fe = info.Files[i];
                        string normRel;
                        if (!IsSafeRelativeSavePathStatic(fe.RelPath, out normRel)) {
                            error = LauncherStrings.F("vault.err.unsafe_path", fe.RelPath);
                            return false;
                        }
                        ZipArchiveEntry ze;
                        if (!entryMap.TryGetValue(normRel, out ze)) {
                            error = LauncherStrings.F("vault.err.missing_file", normRel);
                            return false;
                        }
                        long actualLen = 0;
                        string actualSha;
                        using (var st = ze.Open())
                        using (var sha = SHA256.Create()) {
                            byte[] buf = new byte[65536];
                            int n;
                            while ((n = st.Read(buf, 0, buf.Length)) > 0) {
                                sha.TransformBlock(buf, 0, n, null, 0);
                                actualLen += n;
                            }
                            sha.TransformFinalBlock(buf, 0, 0);
                            var sb = new StringBuilder(64);
                            byte[] h = sha.Hash;
                            for (int hi = 0; hi < h.Length; hi++) sb.Append(h[hi].ToString("X2", CultureInfo.InvariantCulture));
                            actualSha = sb.ToString();
                        }
                        if (actualLen != fe.Size) {
                            error = LauncherStrings.F("vault.err.size_mismatch", normRel, fe.Size, actualLen);
                            return false;
                        }
                        if (!string.Equals(actualSha, fe.Sha256, StringComparison.OrdinalIgnoreCase)) {
                            error = LauncherStrings.F("vault.err.hash_mismatch", normRel);
                            return false;
                        }
                        sumBytes += actualLen;
                    }
                    if (entryMap.Count != info.Files.Count) {
                        error = LauncherStrings.F("vault.err.count_mismatch", info.Files.Count, entryMap.Count);
                        return false;
                    }
                    info.FileCount = info.Files.Count;
                    info.TotalBytes = sumBytes;
                    return true;
                }
            } catch (Exception ex) {
                error = ex.Message;
                return false;
            }
        }

        internal static void RecoverInterruptedRestoreStatic(string buildDir, Action<string> logFn) {
            if (string.IsNullOrWhiteSpace(buildDir) || !Directory.Exists(Lp(buildDir))) return;
            try {
                string lpBuild = Lp(buildDir);
                string[] tmpPatterns = new string[] { "saves.__restore_tmp_*", "saves._rt_*" };
                for (int pi = 0; pi < tmpPatterns.Length; pi++) {
                    foreach (string tmp in Directory.GetDirectories(lpBuild, tmpPatterns[pi], SearchOption.TopDirectoryOnly)) {
                        try { Directory.Delete(Lp(tmp), true); } catch { }
                    }
                }
                string liveSaves = Path.Combine(buildDir, "saves");
                var oldList = new List<string>();
                string[] oldPatterns = new string[] { "saves.__restore_old_*", "saves._ro_*" };
                for (int pi = 0; pi < oldPatterns.Length; pi++) {
                    foreach (string o in Directory.GetDirectories(lpBuild, oldPatterns[pi], SearchOption.TopDirectoryOnly)) {
                        oldList.Add(StripLongPathPrefixStatic(o));
                    }
                }
                if (oldList.Count > 0) {
                    oldList.Sort(delegate(string a, string b) {
                        return Directory.GetLastWriteTimeUtc(Lp(b)).CompareTo(Directory.GetLastWriteTimeUtc(Lp(a)));
                    });
                    if (!Directory.Exists(Lp(liveSaves))) {
                        try {
                            Directory.Move(Lp(oldList[0]), Lp(liveSaves));
                            if (logFn != null) logFn("[SAVE_VAULT] AUTO_RECOVERED interrupted restore from " + oldList[0]);
                        } catch { }
                    }
                    for (int i = 0; i < oldList.Count; i++) {
                        if (Directory.Exists(Lp(oldList[i])) && Directory.Exists(Lp(liveSaves))) {
                            try { Directory.Delete(Lp(oldList[i]), true); } catch { }
                        }
                    }
                }
            } catch { }
        }

        internal static SaveRestoreResult RestoreFromZipStatic(
            string zipPath,
            string buildDir,
            string vaultDir,
            string launcherVersion,
            string sourceOutputDir,
            Action<string> logFn,
            Action<string> testFaultPoint = null)
        {
            var res = new SaveRestoreResult();
            if (string.IsNullOrWhiteSpace(buildDir)) {
                res.Error = LauncherStrings.T("err.select_valid_output");
                return res;
            }

            // Step 1: Verify full ZIP integrity BEFORE touching anything in build\saves\
            SaveSnapshotInfo info;
            string verifyErr;
            if (!VerifyBackupZipStatic(zipPath, out info, out verifyErr) || info == null) {
                res.Error = LauncherStrings.F("vault.err.verify_failed", verifyErr);
                return res;
            }

            Directory.CreateDirectory(Lp(buildDir));
            string liveSaves = Path.Combine(buildDir, "saves");

            // Step 2: Mandatory pre-restore safety backup if live saves currently contain files
            int liveCnt;
            long liveBytes;
            CountLiveSavesFastStatic(liveSaves, out liveCnt, out liveBytes);
            if (liveCnt > 0) {
                SaveBackupResult preBak = CreateBackupStatic(
                    liveSaves,
                    vaultDir,
                    SaveSnapshotKind.AutoPreRestore,
                    launcherVersion,
                    sourceOutputDir,
                    false,
                    logFn);
                if (!preBak.Success) {
                    res.Error = LauncherStrings.F("vault.err.prerestore_failed", preBak.Error);
                    return res;
                }
                res.PreRestoreBackup = preBak.Snapshot;
            }

            // Step 3: Stage into concise sibling temp directory on the same volume & re-verify on disk
            string tag = Guid.NewGuid().ToString("N").Substring(0, 8);
            string stageDir = Path.Combine(buildDir, "saves._rt_" + tag);
            string oldDir = Path.Combine(buildDir, "saves._ro_" + tag);
            bool movedOld = false;

            try {
                Directory.CreateDirectory(Lp(stageDir));
                string stageFull = StripLongPathPrefixStatic(Path.GetFullPath(stageDir)).TrimEnd('\\', '/') + "\\";
                using (var arch = ZipFile.OpenRead(Lp(zipPath))) {
                    for (int i = 0; i < info.Files.Count; i++) {
                        SaveFileEntry fe = info.Files[i];
                        var ze = arch.GetEntry("saves/" + fe.RelPath);
                        if (ze == null) {
                            throw new IOException(LauncherStrings.F("vault.err.missing_file", fe.RelPath));
                        }
                        string dest = StripLongPathPrefixStatic(Path.GetFullPath(Path.Combine(stageDir, fe.RelPath.Replace('/', Path.DirectorySeparatorChar))));
                        if (!dest.StartsWith(stageFull, StringComparison.OrdinalIgnoreCase)) {
                            throw new IOException(LauncherStrings.F("vault.err.unsafe_path", fe.RelPath));
                        }
                        string destParent = Path.GetDirectoryName(dest);
                        if (!string.IsNullOrEmpty(destParent)) Directory.CreateDirectory(Lp(destParent));
                        using (var src = ze.Open())
                        using (var dst = File.Create(Lp(dest))) {
                            src.CopyTo(dst);
                        }
                        string diskSha = ComputeFileSha256ShareReadWrite(dest);
                        if (!string.Equals(diskSha, fe.Sha256, StringComparison.OrdinalIgnoreCase)) {
                            throw new IOException(LauncherStrings.F("vault.err.hash_mismatch", fe.RelPath));
                        }
                    }
                }
                if (!Directory.Exists(Lp(Path.Combine(stageDir, "7952987A")))) {
                    Directory.CreateDirectory(Lp(Path.Combine(stageDir, "xgamesave")));
                }

                // Step 4: Atomic same-volume swap with rollback
                if (Directory.Exists(Lp(liveSaves))) {
                    Directory.Move(Lp(liveSaves), Lp(oldDir));
                    movedOld = true;
                }
                if (testFaultPoint != null) {
                    testFaultPoint("after_move_old");
                }
                Directory.Move(Lp(stageDir), Lp(liveSaves));

                if (movedOld && Directory.Exists(Lp(oldDir))) {
                    try { Directory.Delete(Lp(oldDir), true); } catch { }
                }

                res.Success = true;
                res.RestoredFiles = info.FileCount;
                res.RestoredBytes = info.TotalBytes;
                if (logFn != null) {
                    logFn(string.Format(CultureInfo.InvariantCulture,
                        "[SAVE_VAULT] RESTORE_OK files={0} bytes={1} from={2} to={3}",
                        res.RestoredFiles, res.RestoredBytes, zipPath, liveSaves));
                }
                return res;
            } catch (Exception ex) {
                if (movedOld && !Directory.Exists(Lp(liveSaves)) && Directory.Exists(Lp(oldDir))) {
                    try {
                        Directory.Move(Lp(oldDir), Lp(liveSaves));
                        if (logFn != null) logFn("[SAVE_VAULT] RESTORE_ROLLBACK_OK restored original saves");
                    } catch (Exception rex) {
                        if (logFn != null) logFn("[SAVE_VAULT] RESTORE_ROLLBACK_WARN: " + rex.Message);
                    }
                }
                try { if (Directory.Exists(Lp(stageDir))) Directory.Delete(Lp(stageDir), true); } catch { }
                res.Error = ex.Message;
                return res;
            }
        }

        internal static SaveRestoreResult ImportAndRestoreFolderStatic(
            string selectedFolder,
            string targetBuildDir,
            string vaultDir,
            string launcherVersion,
            string targetOutputDir,
            Action<string> logFn,
            out SaveSnapshotInfo importedBackup)
        {
            SaveFormatKind detectedFmt;
            int importedContainers;
            return ImportAndRestoreAnyFolderStatic(
                selectedFolder,
                targetBuildDir,
                vaultDir,
                launcherVersion,
                targetOutputDir,
                logFn,
                out importedBackup,
                out detectedFmt,
                out importedContainers);
        }

        // =========================================================================
        // Universal Cross-Port Save Codec (Snap <-> 7952987A / VIctory / WingVIn /
        // Suspect / mandy / Vodka / Clancy / Darner / Beddie / Loose Raw Blobs)
        // =========================================================================
        internal const string XGameSave7952SubPath = "7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a";
        private const int MaxUniversalZipEntries = 2000;
        private const long MaxUniversalZipBytes = 256L * 1024L * 1024L;
        private const int XGameSaveHeaderSizeBytes = 296;

        internal static ulong ComputeFnv1a64Static(string text) {
            ulong h = 0xcbf29ce484222325UL;
            byte[] bytes = Encoding.UTF8.GetBytes(text ?? "");
            for (int i = 0; i < bytes.Length; i++) {
                h ^= (ulong)bytes[i];
                h = unchecked(h * 0x100000001b3UL);
            }
            return h;
        }

        internal static string Encode7952ContainerPrefixStatic(string name) {
            byte[] bytes = Encoding.UTF8.GetBytes(name ?? "");
            var sb = new StringBuilder(bytes.Length);
            for (int i = 0; i < bytes.Length; i++) {
                byte b = bytes[i];
                if ((b >= (byte)'A' && b <= (byte)'Z') ||
                    (b >= (byte)'a' && b <= (byte)'z') ||
                    (b >= (byte)'0' && b <= (byte)'9') ||
                    b == (byte)'-' || b == (byte)'_') {
                    sb.Append((char)b);
                } else {
                    sb.AppendFormat(CultureInfo.InvariantCulture, "%{0:X2}", b);
                }
            }
            string s = sb.ToString();
            return s.Length > 100 ? s.Substring(0, 100) : s;
        }

        internal static string Compute7952ContainerFolderNameStatic(string containerName) {
            string pfx = Encode7952ContainerPrefixStatic(containerName);
            ulong hash = ComputeFnv1a64Static(containerName);
            return string.Format(CultureInfo.InvariantCulture, "{0}~{1:x16}", pfx, hash);
        }

        internal static bool TryDecodePercentEncodedNameStatic(string encoded, out string decoded) {
            decoded = null;
            if (string.IsNullOrEmpty(encoded)) return false;
            var bytes = new List<byte>(encoded.Length);
            for (int i = 0; i < encoded.Length; i++) {
                char c = encoded[i];
                if (c == '%') {
                    if (i + 2 >= encoded.Length) return false;
                    byte val;
                    if (!byte.TryParse(encoded.Substring(i + 1, 2), NumberStyles.HexNumber, CultureInfo.InvariantCulture, out val)) {
                        return false;
                    }
                    bytes.Add(val);
                    i += 2;
                } else if (c < 0x80) {
                    bytes.Add((byte)c);
                } else {
                    byte[] utf = Encoding.UTF8.GetBytes(new char[] { c });
                    for (int u = 0; u < utf.Length; u++) bytes.Add(utf[u]);
                }
            }
            decoded = Encoding.UTF8.GetString(bytes.ToArray());
            return true;
        }

        internal static byte[] Encode7952ManifestStatic(string containerName, string displayName, List<string> blobNames) {
            var list = new List<string>(2 + (blobNames != null ? blobNames.Count : 0));
            list.Add(containerName ?? "");
            list.Add(string.IsNullOrEmpty(displayName) ? (containerName ?? "") : displayName);
            if (blobNames != null) {
                for (int i = 0; i < blobNames.Count; i++) list.Add(blobNames[i] ?? "");
            }
            using (var ms = new MemoryStream()) {
                for (int i = 0; i < list.Count; i++) {
                    byte[] utf = Encoding.UTF8.GetBytes(list[i]);
                    byte[] lenBytes = BitConverter.GetBytes((uint)utf.Length);
                    if (!BitConverter.IsLittleEndian) Array.Reverse(lenBytes);
                    ms.Write(lenBytes, 0, 4);
                    ms.Write(utf, 0, utf.Length);
                }
                return ms.ToArray();
            }
        }

        internal static bool TryParse7952ManifestStatic(byte[] raw, out string containerName, out string displayName, out List<string> blobNames) {
            containerName = null;
            displayName = null;
            blobNames = null;
            if (raw == null || raw.Length < 8) return false;
            var strings = new List<string>();
            int off = 0;
            while (off < raw.Length) {
                if (off + 4 > raw.Length) return false;
                uint len = (uint)(raw[off] | (raw[off + 1] << 8) | (raw[off + 2] << 16) | (raw[off + 3] << 24));
                off += 4;
                if (len > 4096u || off + (int)len > raw.Length) return false;
                try {
                    string s = Encoding.UTF8.GetString(raw, off, (int)len);
                    strings.Add(s);
                } catch {
                    return false;
                }
                off += (int)len;
                if (strings.Count > 512) return false;
            }
            if (strings.Count < 2 || string.IsNullOrWhiteSpace(strings[0])) return false;
            containerName = strings[0];
            displayName = string.IsNullOrWhiteSpace(strings[1]) ? strings[0] : strings[1];
            blobNames = new List<string>();
            for (int i = 2; i < strings.Count; i++) {
                if (string.IsNullOrWhiteSpace(strings[i])) return false;
                blobNames.Add(strings[i]);
            }
            return true;
        }

        private static bool TryParseVersionDirNumberStatic(string dirName, out ulong versionNum) {
            versionNum = 0;
            if (string.IsNullOrEmpty(dirName) || dirName.Length < 2) return false;
            if (dirName[0] != 'v' && dirName[0] != 'V') return false;
            string digits = dirName.Substring(1);
            if (digits[0] == '0') return false;
            for (int i = 0; i < digits.Length; i++) {
                if (digits[i] < '0' || digits[i] > '9') return false;
            }
            return ulong.TryParse(digits, NumberStyles.None, CultureInfo.InvariantCulture, out versionNum) && versionNum >= 1UL;
        }

        internal static string SanitizeSaveSegmentStatic(string raw) {
            if (string.IsNullOrWhiteSpace(raw)) return "";
            var sb = new StringBuilder(raw.Length);
            for (int i = 0; i < raw.Length; i++) {
                char c = raw[i];
                if (c < 0x20) continue;
                switch (c) {
                    case '/':
                    case '\\':
                    case ':':
                    case '*':
                    case '?':
                    case '"':
                    case '<':
                    case '>':
                    case '|':
                        sb.Append('_');
                        break;
                    default:
                        sb.Append(c);
                        break;
                }
            }
            string s = sb.ToString().Replace("..", "__").Trim();
            if (s == "." || s == ".." || s.Length == 0) return "";
            return s;
        }

        private static bool IsKnownGtaContainerNameStatic(string name) {
            if (string.IsNullOrWhiteSpace(name)) return false;
            if (string.Equals(name, "Player", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(name, "SettingsProfileSettings", StringComparison.OrdinalIgnoreCase)) {
                return true;
            }
            if (name.Length >= 5 && name.StartsWith("SARC", StringComparison.OrdinalIgnoreCase)) {
                for (int i = 4; i < name.Length; i++) {
                    if (name[i] < '0' || name[i] > '9') return false;
                }
                return true;
            }
            return false;
        }

        private static bool IsTildeHashedContainerFolderNameStatic(string folderName, out string decodedPrefix) {
            decodedPrefix = null;
            if (string.IsNullOrEmpty(folderName)) return false;
            int tilde = folderName.LastIndexOf('~');
            if (tilde <= 0) return false;
            string hex = folderName.Substring(tilde + 1);
            if (hex.Length != 16) return false;
            for (int i = 0; i < 16; i++) {
                char c = hex[i];
                bool isHex = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
                if (!isHex) return false;
            }
            string rawPrefix = folderName.Substring(0, tilde);
            string dec;
            if (!TryDecodePercentEncodedNameStatic(rawPrefix, out dec) || string.IsNullOrWhiteSpace(dec)) {
                dec = rawPrefix;
            }
            decodedPrefix = dec;
            return true;
        }

        private static bool ShouldSkipScanDirNameStatic(string dirName) {
            if (string.IsNullOrEmpty(dirName)) return true;
            if (dirName.StartsWith(".", StringComparison.Ordinal)) return true;
            if (dirName.StartsWith("saves.__restore_", StringComparison.OrdinalIgnoreCase) ||
                dirName.StartsWith("saves._rt_", StringComparison.OrdinalIgnoreCase) ||
                dirName.StartsWith("saves._ro_", StringComparison.OrdinalIgnoreCase)) return true;
            if (dirName.EndsWith(".new", StringComparison.OrdinalIgnoreCase)) return true;
            string lo = dirName.ToLowerInvariant();
            return lo == "cache" || lo == "caches" || lo == "shaders" || lo == "shader-objects" ||
                   lo == "logs" || lo == "temp" || lo == "tmp" || lo == "movies_pc" || lo == "assets" ||
                   lo == "d3d12" || lo == "mods" || lo == "built-in" || lo == "playtests" || lo == "runs" ||
                   lo == "captures" || lo == "crash" || lo == "dumps" || lo == "node_modules";
        }

        private static byte[] ReadAllBytesShareReadWrite(string filePath) {
            using (var fs = new FileStream(Lp(filePath), FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                long len = fs.Length;
                if (len > MaxUniversalZipBytes) throw new IOException("Save file exceeds maximum allowed size.");
                byte[] buf = new byte[len];
                int off = 0;
                while (off < buf.Length) {
                    int n = fs.Read(buf, off, buf.Length - off);
                    if (n <= 0) break;
                    off += n;
                }
                if (off != buf.Length) {
                    byte[] trimmed = new byte[off];
                    Array.Copy(buf, trimmed, off);
                    return trimmed;
                }
                return buf;
            }
        }

        private static bool TryRead7952VersionDirStatic(string versionDir, string fallbackContainerName, out NormalizedSaveContainer container) {
            container = null;
            if (string.IsNullOrWhiteSpace(versionDir) || !Directory.Exists(Lp(versionDir))) return false;

            string manPath = Path.Combine(versionDir, "manifest");
            if (File.Exists(Lp(manPath))) {
                byte[] manBytes;
                try { manBytes = ReadAllBytesShareReadWrite(manPath); } catch { return false; }
                string cName, dName;
                List<string> bNames;
                if (!TryParse7952ManifestStatic(manBytes, out cName, out dName, out bNames)) return false;
                if (bNames.Count == 0) return false;
                string safeContainer = SanitizeSaveSegmentStatic(cName);
                if (string.IsNullOrEmpty(safeContainer)) return false;

                var blobs = new Dictionary<string, byte[]>(StringComparer.OrdinalIgnoreCase);
                DateTime latest = File.GetLastWriteTimeUtc(Lp(manPath));
                for (int i = 0; i < bNames.Count; i++) {
                    string blobFile = Path.Combine(versionDir, i.ToString(CultureInfo.InvariantCulture));
                    if (!File.Exists(Lp(blobFile))) return false;
                    string safeBlob = SanitizeSaveSegmentStatic(bNames[i]);
                    if (string.IsNullOrEmpty(safeBlob)) return false;
                    byte[] data;
                    try { data = ReadAllBytesShareReadWrite(blobFile); } catch { return false; }
                    DateTime wt = File.GetLastWriteTimeUtc(Lp(blobFile));
                    if (wt > latest) latest = wt;
                    blobs[safeBlob] = data;
                }
                if (blobs.Count == 0) return false;
                container = new NormalizedSaveContainer {
                    Name = safeContainer,
                    DisplayName = string.IsNullOrWhiteSpace(dName) ? safeContainer : dName.Trim(),
                    Blobs = blobs,
                    LastModifiedUtc = latest
                };
                return true;
            }

            // Fallback heuristic: user picked a stripped v1 folder with raw numbered files "0" & "1" but missing manifest
            string f0 = Path.Combine(versionDir, "0");
            string f1 = Path.Combine(versionDir, "1");
            if (File.Exists(Lp(f0)) && File.Exists(Lp(f1))) {
                try {
                    byte[] b0 = ReadAllBytesShareReadWrite(f0);
                    byte[] b1 = ReadAllBytesShareReadWrite(f1);
                    byte[] hdr = null;
                    byte[] dat = null;
                    if (b0.Length == XGameSaveHeaderSizeBytes && b1.Length > XGameSaveHeaderSizeBytes) {
                        hdr = b0; dat = b1;
                    } else if (b1.Length == XGameSaveHeaderSizeBytes && b0.Length > XGameSaveHeaderSizeBytes) {
                        hdr = b1; dat = b0;
                    }
                    if (hdr != null && dat != null) {
                        string safeName = SanitizeSaveSegmentStatic(string.IsNullOrWhiteSpace(fallbackContainerName) ? "SARC0000" : fallbackContainerName);
                        if (string.IsNullOrEmpty(safeName)) safeName = "SARC0000";
                        DateTime t0 = File.GetLastWriteTimeUtc(Lp(f0));
                        DateTime t1 = File.GetLastWriteTimeUtc(Lp(f1));
                        container = new NormalizedSaveContainer {
                            Name = safeName,
                            DisplayName = safeName,
                            LastModifiedUtc = t0 > t1 ? t0 : t1
                        };
                        container.Blobs["Save Game Data"] = dat;
                        container.Blobs["Save Game Header"] = hdr;
                        return true;
                    }
                } catch { }
            }
            return false;
        }

        private static bool TryRead7952ContainerDirStatic(string containerDir, out NormalizedSaveContainer container) {
            container = null;
            if (string.IsNullOrWhiteSpace(containerDir) || !Directory.Exists(Lp(containerDir))) return false;
            string leaf = Path.GetFileName(containerDir.TrimEnd('\\', '/'));
            string decodedPrefix;
            IsTildeHashedContainerFolderNameStatic(leaf, out decodedPrefix);

            var versions = new List<KeyValuePair<ulong, string>>();
            try {
                foreach (string sub in Directory.GetDirectories(Lp(containerDir), "*", SearchOption.TopDirectoryOnly)) {
                    string cleanSub = StripLongPathPrefixStatic(sub);
                    string dn = Path.GetFileName(cleanSub);
                    ulong vnum;
                    if (TryParseVersionDirNumberStatic(dn, out vnum)) {
                        versions.Add(new KeyValuePair<ulong, string>(vnum, cleanSub));
                    }
                }
            } catch {
                return false;
            }
            if (versions.Count == 0) return false;

            versions.Sort(delegate(KeyValuePair<ulong, string> a, KeyValuePair<ulong, string> b) {
                return b.Key.CompareTo(a.Key);
            });
            for (int i = 0; i < versions.Count; i++) {
                NormalizedSaveContainer cand;
                if (TryRead7952VersionDirStatic(versions[i].Value, decodedPrefix ?? leaf, out cand) && cand != null) {
                    container = cand;
                    return true;
                }
            }
            return false;
        }

        private static bool TryReadPlainContainerDirStatic(string dir, string selectedRootFull, out NormalizedSaveContainer container, out bool wasLooseRoot) {
            container = null;
            wasLooseRoot = false;
            if (string.IsNullOrWhiteSpace(dir) || !Directory.Exists(Lp(dir))) return false;

            string[] files;
            try { files = Directory.GetFiles(Lp(dir), "*", SearchOption.TopDirectoryOnly); } catch { return false; }
            if (files.Length == 0) return false;

            string fullDir = StripLongPathPrefixStatic(Path.GetFullPath(dir)).TrimEnd('\\', '/');
            string leaf = Path.GetFileName(fullDir);
            string parentLeaf = "";
            try {
                string parent = Path.GetDirectoryName(fullDir);
                if (!string.IsNullOrEmpty(parent)) parentLeaf = Path.GetFileName(parent.TrimEnd('\\', '/'));
            } catch { }

            bool hasSaveGameData = false;
            bool hasSaveGameHeader = false;
            var candidateBlobs = new List<KeyValuePair<string, string>>(); // (blobName, filePath)
            string displayName = "";
            DateTime latest = DateTime.MinValue;

            for (int i = 0; i < files.Length; i++) {
                string fn = Path.GetFileName(files[i]);
                if (string.IsNullOrEmpty(fn)) continue;
                if (string.Equals(fn, ".display_name", StringComparison.OrdinalIgnoreCase)) {
                    try { displayName = (File.ReadAllText(files[i], Encoding.UTF8) ?? "").Trim(); } catch { }
                    continue;
                }
                if (fn.StartsWith(".", StringComparison.Ordinal) || fn.StartsWith(".tmp_", StringComparison.OrdinalIgnoreCase)) continue;
                string lo = fn.ToLowerInvariant();
                if (lo == "manifest" || lo == "manifest.json" || lo == "blobs" || lo == "readme.txt" || lo == "readme_how_to_use.txt" ||
                    lo.EndsWith(".log", StringComparison.Ordinal) || lo.EndsWith(".lock", StringComparison.Ordinal) ||
                    lo.EndsWith(".owner", StringComparison.Ordinal) || lo.EndsWith(".zip", StringComparison.Ordinal)) {
                    continue;
                }
                string decodedName = fn;
                if (fn.IndexOf('%') >= 0) {
                    string dec;
                    if (TryDecodePercentEncodedNameStatic(fn, out dec) && !string.IsNullOrWhiteSpace(dec)) {
                        decodedName = dec;
                    }
                }
                string safeBlob = SanitizeSaveSegmentStatic(decodedName);
                if (string.IsNullOrEmpty(safeBlob)) continue;
                if (string.Equals(safeBlob, "Save Game Data", StringComparison.OrdinalIgnoreCase)) hasSaveGameData = true;
                if (string.Equals(safeBlob, "Save Game Header", StringComparison.OrdinalIgnoreCase)) hasSaveGameHeader = true;
                candidateBlobs.Add(new KeyValuePair<string, string>(safeBlob, files[i]));
            }

            if (candidateBlobs.Count == 0) return false;
            bool underXgamesave = string.Equals(parentLeaf, "xgamesave", StringComparison.OrdinalIgnoreCase);
            bool knownContainerLeaf = IsKnownGtaContainerNameStatic(leaf);
            string tildePrefix;
            bool tildeLeaf = IsTildeHashedContainerFolderNameStatic(leaf, out tildePrefix);

            if (!hasSaveGameData && !hasSaveGameHeader && !underXgamesave) {
                return false;
            }

            string containerName;
            if (tildeLeaf && !string.IsNullOrWhiteSpace(tildePrefix)) {
                containerName = SanitizeSaveSegmentStatic(tildePrefix);
            } else if (knownContainerLeaf || underXgamesave) {
                containerName = SanitizeSaveSegmentStatic(leaf);
            } else {
                // Loose files placed in an arbitrary user folder (e.g. Desktop\MySave\Save Game Data)
                containerName = "SARC0000";
                wasLooseRoot = string.Equals(fullDir, selectedRootFull, StringComparison.OrdinalIgnoreCase) || !knownContainerLeaf;
            }
            if (string.IsNullOrEmpty(containerName)) containerName = "SARC0000";

            var blobs = new Dictionary<string, byte[]>(StringComparer.OrdinalIgnoreCase);
            for (int i = 0; i < candidateBlobs.Count; i++) {
                try {
                    byte[] data = ReadAllBytesShareReadWrite(candidateBlobs[i].Value);
                    DateTime wt = File.GetLastWriteTimeUtc(candidateBlobs[i].Value);
                    if (wt > latest) latest = wt;
                    blobs[candidateBlobs[i].Key] = data;
                } catch { }
            }
            if (blobs.Count == 0) return false;

            container = new NormalizedSaveContainer {
                Name = containerName,
                DisplayName = string.IsNullOrWhiteSpace(displayName) ? containerName : displayName,
                Blobs = blobs,
                LastModifiedUtc = latest
            };
            return true;
        }

        private static void MergeNormalizedContainerStatic(
            Dictionary<string, NormalizedSaveContainer> map,
            NormalizedSaveContainer candidate)
        {
            if (candidate == null || string.IsNullOrWhiteSpace(candidate.Name) || candidate.Blobs == null || candidate.Blobs.Count == 0) return;
            NormalizedSaveContainer existing;
            if (!map.TryGetValue(candidate.Name, out existing)) {
                map[candidate.Name] = candidate;
                return;
            }
            if (candidate.LastModifiedUtc > existing.LastModifiedUtc ||
                (candidate.LastModifiedUtc == existing.LastModifiedUtc && candidate.Blobs.Count > existing.Blobs.Count)) {
                map[candidate.Name] = candidate;
            }
        }

        internal static bool DetectAndExtractContainersFromFolderStatic(
            string selectedFolder,
            out List<NormalizedSaveContainer> containers,
            out SaveFormatKind detectedFormat,
            out string snapLiveSavesRoot)
        {
            containers = new List<NormalizedSaveContainer>();
            detectedFormat = SaveFormatKind.Unknown;
            snapLiveSavesRoot = null;
            if (string.IsNullOrWhiteSpace(selectedFolder) || !Directory.Exists(selectedFolder)) return false;

            string rootFull = Path.GetFullPath(selectedFolder).TrimEnd('\\', '/');
            // Record whether user picked a genuine Snap build\saves layout so sibling dirs (settings/cloudcache) can also be preserved
            string nestedBuildSaves = Path.Combine(rootFull, "build", "saves");
            string nestedSaves = Path.Combine(rootFull, "saves");
            if (Directory.Exists(Path.Combine(nestedBuildSaves, "xgamesave"))) {
                snapLiveSavesRoot = nestedBuildSaves;
            } else if (Directory.Exists(Path.Combine(nestedSaves, "xgamesave"))) {
                snapLiveSavesRoot = nestedSaves;
            } else if (Directory.Exists(Path.Combine(rootFull, "xgamesave"))) {
                snapLiveSavesRoot = rootFull;
            }

            var map = new Dictionary<string, NormalizedSaveContainer>(StringComparer.OrdinalIgnoreCase);
            bool found7952 = false;
            bool foundSnapOrPlain = false;
            bool foundLoose = false;

            // Direct v<N> folder selection check (e.g. user clicked directly into ...\SARC0000~xxxx\v1)
            string rootLeaf = Path.GetFileName(rootFull);
            ulong directVer;
            if (TryParseVersionDirNumberStatic(rootLeaf, out directVer)) {
                string parentName = "";
                try {
                    string parent = Path.GetDirectoryName(rootFull);
                    if (!string.IsNullOrEmpty(parent)) {
                        string pLeaf = Path.GetFileName(parent.TrimEnd('\\', '/'));
                        string decPfx;
                        parentName = IsTildeHashedContainerFolderNameStatic(pLeaf, out decPfx) ? decPfx : pLeaf;
                    }
                } catch { }
                NormalizedSaveContainer directCont;
                if (TryRead7952VersionDirStatic(rootFull, parentName, out directCont)) {
                    MergeNormalizedContainerStatic(map, directCont);
                    found7952 = true;
                }
            }

            // Recursive bounded scan (depth <= 10) for 7952987A containers and plain/Snap XGameSave containers
            var stack = new Stack<KeyValuePair<string, int>>();
            stack.Push(new KeyValuePair<string, int>(rootFull, 0));
            var visited = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            int visitedDirs = 0;

            while (stack.Count > 0 && visitedDirs < 4000) {
                var cur = stack.Pop();
                string dir = cur.Key;
                int depth = cur.Value;
                if (!visited.Add(dir)) continue;
                visitedDirs++;

                // 1. Check if `dir` is a 7952987A versioned container (<name>~<hash> containing v<N>)
                NormalizedSaveContainer c7952;
                if (TryRead7952ContainerDirStatic(dir, out c7952)) {
                    MergeNormalizedContainerStatic(map, c7952);
                    found7952 = true;
                    continue; // Do not descend into old v1..vN subdirectories of the same container
                }

                // 2. Check if `dir` is a plain/Snap container folder (contains Save Game Data / Save Game Header)
                NormalizedSaveContainer cPlain;
                bool wasLoose;
                if (TryReadPlainContainerDirStatic(dir, rootFull, out cPlain, out wasLoose)) {
                    MergeNormalizedContainerStatic(map, cPlain);
                    if (wasLoose) foundLoose = true;
                    else foundSnapOrPlain = true;
                }

                if (depth >= 10) continue;
                try {
                    foreach (string sub in Directory.GetDirectories(Lp(dir), "*", SearchOption.TopDirectoryOnly)) {
                        string cleanSub = StripLongPathPrefixStatic(sub);
                        try {
                            FileAttributes attrs = File.GetAttributes(Lp(cleanSub));
                            if ((attrs & FileAttributes.ReparsePoint) != 0) continue;
                        } catch { continue; }
                        string dn = Path.GetFileName(cleanSub);
                        if (ShouldSkipScanDirNameStatic(dn)) continue;
                        stack.Push(new KeyValuePair<string, int>(cleanSub, depth + 1));
                    }
                } catch { }
            }

            if (map.Count == 0) return false;
            foreach (var kv in map) containers.Add(kv.Value);
            containers.Sort(delegate(NormalizedSaveContainer a, NormalizedSaveContainer b) {
                return StringComparer.OrdinalIgnoreCase.Compare(a.Name, b.Name);
            });

            if (found7952 && foundSnapOrPlain) detectedFormat = SaveFormatKind.UniversalDualZip;
            else if (found7952) detectedFormat = SaveFormatKind.XGameSave7952987A;
            else if (foundSnapOrPlain && snapLiveSavesRoot != null) detectedFormat = SaveFormatKind.SnapNative;
            else if (foundSnapOrPlain) detectedFormat = SaveFormatKind.PlainContainerTree;
            else if (foundLoose) detectedFormat = SaveFormatKind.LooseRawBlobs;
            else detectedFormat = SaveFormatKind.PlainContainerTree;

            return true;
        }

        private static void CopySnapSiblingDirsStatic(string snapSavesRoot, string stageSavesRoot) {
            if (string.IsNullOrWhiteSpace(snapSavesRoot) || !Directory.Exists(snapSavesRoot)) return;
            string[] siblingNames = new string[] { "settings", "cloudcache", "cloudpers" };
            for (int i = 0; i < siblingNames.Length; i++) {
                string srcSub = Path.Combine(snapSavesRoot, siblingNames[i]);
                if (!Directory.Exists(srcSub)) continue;
                var files = new List<string>();
                CollectSaveFilesRecursive(srcSub, files);
                string srcFull = Path.GetFullPath(srcSub).TrimEnd('\\', '/') + "\\";
                for (int fi = 0; fi < files.Count; fi++) {
                    string full = Path.GetFullPath(files[fi]);
                    if (!full.StartsWith(srcFull, StringComparison.OrdinalIgnoreCase)) continue;
                    string rel = full.Substring(srcFull.Length);
                    string dst = Path.Combine(stageSavesRoot, siblingNames[i], rel);
                    try {
                        Directory.CreateDirectory(Path.GetDirectoryName(dst));
                        File.Copy(full, dst, true);
                    } catch { }
                }
            }
        }

        internal static SaveRestoreResult ImportAndRestoreAnyFolderStatic(
            string selectedFolder,
            string targetBuildDir,
            string vaultDir,
            string launcherVersion,
            string targetOutputDir,
            Action<string> logFn,
            out SaveSnapshotInfo importedBackup,
            out SaveFormatKind detectedFormat,
            out int importedContainers)
        {
            importedBackup = null;
            detectedFormat = SaveFormatKind.Unknown;
            importedContainers = 0;
            var res = new SaveRestoreResult();

            if (string.IsNullOrWhiteSpace(selectedFolder) || !Directory.Exists(selectedFolder)) {
                res.Error = LauncherStrings.T("vault.err.import_folder_empty");
                return res;
            }

            List<NormalizedSaveContainer> containers;
            string snapLiveRoot;
            if (DetectAndExtractContainersFromFolderStatic(selectedFolder, out containers, out detectedFormat, out snapLiveRoot) &&
                containers.Count > 0) {
                string tempStage = Path.Combine(Path.GetTempPath(), "s79n_" + Guid.NewGuid().ToString("N").Substring(0, 8));
                try {
                    string root7952 = Path.Combine(tempStage, XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
                    Directory.CreateDirectory(Lp(root7952));
                    if (detectedFormat == SaveFormatKind.SnapNative && !string.IsNullOrEmpty(snapLiveRoot)) {
                        CopySnapSiblingDirsStatic(snapLiveRoot, tempStage);
                    }
                    for (int i = 0; i < containers.Count; i++) {
                        NormalizedSaveContainer c = containers[i];
                        string cDir = Path.Combine(root7952, Compute7952ContainerFolderNameStatic(c.Name), "v1");
                        Directory.CreateDirectory(Lp(cDir));
                        var sortedBlobNames = new List<string>(c.Blobs.Keys);
                        sortedBlobNames.Sort(StringComparer.OrdinalIgnoreCase);
                        byte[] manBytes = Encode7952ManifestStatic(c.Name, c.DisplayName, sortedBlobNames);
                        File.WriteAllBytes(Lp(Path.Combine(cDir, "manifest")), manBytes);
                        for (int bi = 0; bi < sortedBlobNames.Count; bi++) {
                            File.WriteAllBytes(Lp(Path.Combine(cDir, bi.ToString(CultureInfo.InvariantCulture))), c.Blobs[sortedBlobNames[bi]]);
                        }
                    }

                    SaveBackupResult bak = CreateBackupStatic(
                        tempStage,
                        vaultDir,
                        SaveSnapshotKind.Manual,
                        launcherVersion,
                        selectedFolder,
                        false,
                        logFn,
                        "");
                    if (!bak.Success || bak.Snapshot == null) {
                        res.Error = bak.Error;
                        return res;
                    }
                    importedBackup = bak.Snapshot;
                    importedContainers = containers.Count;
                    SaveRestoreResult rr = RestoreFromZipStatic(bak.Snapshot.ZipPath, targetBuildDir, vaultDir, launcherVersion, targetOutputDir, logFn);
                    rr.DetectedFormat = detectedFormat;
                    rr.ImportedContainers = containers.Count;
                    if (rr.Success && logFn != null) {
                        logFn(string.Format(CultureInfo.InvariantCulture,
                            "[SAVE_VAULT] UNIVERSAL_IMPORT_OK format={0} containers={1} files={2} from={3}",
                            detectedFormat, containers.Count, rr.RestoredFiles, selectedFolder));
                    }
                    return rr;
                } catch (Exception ex) {
                    res.Error = ex.Message;
                    return res;
                } finally {
                    try { if (Directory.Exists(Lp(tempStage))) Directory.Delete(Lp(tempStage), true); } catch { }
                }
            }

            // Backward-compatible fallback for legacy Snap folders without Save Game Data (e.g. custom xgamesave files)
            string effDir, relPrefix;
            if (!ResolveImportSavesFolderStatic(selectedFolder, out effDir, out relPrefix)) {
                res.Error = LauncherStrings.T("vault.err.import_folder_empty");
                return res;
            }
            SaveBackupResult fbBak = CreateBackupStatic(
                effDir,
                vaultDir,
                SaveSnapshotKind.Manual,
                launcherVersion,
                selectedFolder,
                false,
                logFn,
                relPrefix);
            if (!fbBak.Success || fbBak.Snapshot == null) {
                res.Error = fbBak.Error;
                return res;
            }
            importedBackup = fbBak.Snapshot;
            detectedFormat = SaveFormatKind.SnapNative;
            SaveRestoreResult fbRes = RestoreFromZipStatic(fbBak.Snapshot.ZipPath, targetBuildDir, vaultDir, launcherVersion, targetOutputDir, logFn);
            fbRes.DetectedFormat = detectedFormat;
            return fbRes;
        }

        internal static bool IsSnapVaultZipStatic(string zipPath) {
            if (string.IsNullOrWhiteSpace(zipPath) || !File.Exists(zipPath)) return false;
            try {
                using (var arch = ZipFile.OpenRead(zipPath)) {
                    return arch.GetEntry("manifest.json") != null;
                }
            } catch {
                return false;
            }
        }

        internal static SaveRestoreResult ImportAndRestoreAnyZipStatic(
            string zipPath,
            string targetBuildDir,
            string vaultDir,
            string launcherVersion,
            string targetOutputDir,
            Action<string> logFn,
            out SaveSnapshotInfo importedBackup,
            out SaveFormatKind detectedFormat,
            out int importedContainers)
        {
            importedBackup = null;
            detectedFormat = SaveFormatKind.Unknown;
            importedContainers = 0;
            var res = new SaveRestoreResult();

            if (string.IsNullOrWhiteSpace(zipPath) || !File.Exists(zipPath)) {
                res.Error = LauncherStrings.T("vault.err.zip_missing");
                return res;
            }

            // Security invariant: ZIPs with manifest.json MUST pass strict Snap SaveVault SHA-256 verification
            if (IsSnapVaultZipStatic(zipPath)) {
                detectedFormat = SaveFormatKind.SnapVaultZip;
                SaveRestoreResult rr = RestoreFromZipStatic(zipPath, targetBuildDir, vaultDir, launcherVersion, targetOutputDir, logFn);
                rr.DetectedFormat = SaveFormatKind.SnapVaultZip;
                return rr;
            }

            // Universal ZIP import (Universal Dual-Format ZIP, 7952987A ZIP, or any third-party/community save ZIP)
            string tempExtract = Path.Combine(Path.GetTempPath(), "s79z_" + Guid.NewGuid().ToString("N").Substring(0, 8));
            try {
                Directory.CreateDirectory(Lp(tempExtract));
                string extractFull = StripLongPathPrefixStatic(Path.GetFullPath(tempExtract)).TrimEnd('\\', '/') + "\\";
                int fileCount = 0;
                long totalBytes = 0;

                using (var arch = ZipFile.OpenRead(Lp(zipPath))) {
                    foreach (var ze in arch.Entries) {
                        string fullName = ze.FullName ?? "";
                        if (fullName.EndsWith("/", StringComparison.Ordinal) || fullName.EndsWith("\\", StringComparison.Ordinal)) {
                            continue;
                        }
                        if (fullName.StartsWith("./", StringComparison.Ordinal) || fullName.StartsWith(".\\", StringComparison.Ordinal)) {
                            fullName = fullName.Substring(2);
                        }
                        string normRel;
                        if (!IsSafeRelativeSavePathStatic(fullName, out normRel)) {
                            res.Error = LauncherStrings.F("vault.err.unsafe_path", ze.FullName ?? "");
                            return res;
                        }
                        fileCount++;
                        if (fileCount > MaxUniversalZipEntries) {
                            res.Error = LauncherStrings.T("vault.err.zip_too_many_files");
                            return res;
                        }
                        string dest = StripLongPathPrefixStatic(Path.GetFullPath(Path.Combine(tempExtract, normRel.Replace('/', Path.DirectorySeparatorChar))));
                        if (!dest.StartsWith(extractFull, StringComparison.OrdinalIgnoreCase)) {
                            res.Error = LauncherStrings.F("vault.err.unsafe_path", ze.FullName ?? "");
                            return res;
                        }
                        string destDir = Path.GetDirectoryName(dest);
                        if (!string.IsNullOrEmpty(destDir)) Directory.CreateDirectory(Lp(destDir));
                        using (var src = ze.Open())
                        using (var dst = File.Create(Lp(dest))) {
                            byte[] buf = new byte[65536];
                            int n;
                            while ((n = src.Read(buf, 0, buf.Length)) > 0) {
                                totalBytes += n;
                                if (totalBytes > MaxUniversalZipBytes) {
                                    res.Error = LauncherStrings.T("vault.err.zip_too_large");
                                    return res;
                                }
                                dst.Write(buf, 0, n);
                            }
                        }
                        try {
                            if (ze.LastWriteTime.UtcDateTime.Year >= 1980) {
                                File.SetLastWriteTimeUtc(Lp(dest), ze.LastWriteTime.UtcDateTime);
                            }
                        } catch { }
                    }
                }

                SaveRestoreResult rr = ImportAndRestoreAnyFolderStatic(
                    tempExtract,
                    targetBuildDir,
                    vaultDir,
                    launcherVersion,
                    targetOutputDir,
                    logFn,
                    out importedBackup,
                    out detectedFormat,
                    out importedContainers);
                if (!rr.Success && string.Equals(rr.Error, LauncherStrings.T("vault.err.import_folder_empty"), StringComparison.Ordinal)) {
                    rr.Error = LauncherStrings.T("vault.err.zip_no_saves");
                }
                return rr;
            } catch (Exception ex) {
                res.Error = ex.Message;
                return res;
            } finally {
                try { if (Directory.Exists(Lp(tempExtract))) Directory.Delete(Lp(tempExtract), true); } catch { }
            }
        }

        private static bool LoadContainersForExportStatic(
            string sourceSavesDirOrVaultZip,
            bool sourceIsVaultZip,
            out List<NormalizedSaveContainer> containers,
            out string error)
        {
            containers = new List<NormalizedSaveContainer>();
            error = null;
            if (string.IsNullOrWhiteSpace(sourceSavesDirOrVaultZip)) {
                error = LauncherStrings.T("vault.err.no_saves");
                return false;
            }

            if (!sourceIsVaultZip) {
                if (!Directory.Exists(sourceSavesDirOrVaultZip)) {
                    error = LauncherStrings.T("vault.err.no_saves");
                    return false;
                }
                SaveFormatKind fmt;
                string snapRoot;
                if (!DetectAndExtractContainersFromFolderStatic(sourceSavesDirOrVaultZip, out containers, out fmt, out snapRoot) || containers.Count == 0) {
                    error = LauncherStrings.T("vault.err.no_saves");
                    return false;
                }
                return true;
            }

            // Load from verified Snap SaveVault ZIP
            SaveSnapshotInfo info;
            string verifyErr;
            if (!VerifyBackupZipStatic(sourceSavesDirOrVaultZip, out info, out verifyErr)) {
                error = LauncherStrings.F("vault.err.verify_failed", verifyErr);
                return false;
            }
            string tempDir = Path.Combine(Path.GetTempPath(), "s79e_" + Guid.NewGuid().ToString("N").Substring(0, 8));
            try {
                Directory.CreateDirectory(Lp(tempDir));
                string tempFull = StripLongPathPrefixStatic(Path.GetFullPath(tempDir)).TrimEnd('\\', '/') + "\\";
                using (var arch = ZipFile.OpenRead(Lp(sourceSavesDirOrVaultZip))) {
                    for (int i = 0; i < info.Files.Count; i++) {
                        SaveFileEntry fe = info.Files[i];
                        var ze = arch.GetEntry("saves/" + fe.RelPath);
                        if (ze == null) continue;
                        string dest = StripLongPathPrefixStatic(Path.GetFullPath(Path.Combine(tempDir, fe.RelPath.Replace('/', Path.DirectorySeparatorChar))));
                        if (!dest.StartsWith(tempFull, StringComparison.OrdinalIgnoreCase)) continue;
                        string destParent = Path.GetDirectoryName(dest);
                        if (!string.IsNullOrEmpty(destParent)) Directory.CreateDirectory(Lp(destParent));
                        using (var src = ze.Open())
                        using (var dst = File.Create(Lp(dest))) {
                            src.CopyTo(dst);
                        }
                    }
                }
                SaveFormatKind fmt;
                string snapRoot;
                if (!DetectAndExtractContainersFromFolderStatic(tempDir, out containers, out fmt, out snapRoot) || containers.Count == 0) {
                    error = LauncherStrings.T("vault.err.no_saves");
                    return false;
                }
                return true;
            } catch (Exception ex) {
                error = ex.Message;
                return false;
            } finally {
                try { if (Directory.Exists(Lp(tempDir))) Directory.Delete(Lp(tempDir), true); } catch { }
            }
        }

        private static string BuildUniversalExportReadmeStatic(List<NormalizedSaveContainer> containers, UniversalExportFormat fmt) {
            var sb = new StringBuilder();
            sb.AppendLine("======================================================================");
            sb.AppendLine("  SNAP UNIVERSAL SAVE PACKAGE / Snap 通用跨启动器存档包");
            sb.AppendLine("======================================================================");
            sb.AppendLine();
            sb.Append("Containers included (").Append(containers.Count).Append("): ");
            for (int i = 0; i < containers.Count; i++) {
                if (i > 0) sb.Append(", ");
                sb.Append(containers[i].Name);
            }
            sb.AppendLine();
            sb.AppendLine();
            sb.AppendLine("[ENGLISH — HOW TO USE]");
            sb.AppendLine("Snap natively uses the exact same 7952987A save format as VIctory, larp, WingVIn,");
            sb.AppendLine("Suspect, mandy, Vodka, Clancy, Darner, and Beddie — zero conversion needed.");
            sb.AppendLine();
            sb.AppendLine("1. Use in Snap:");
            sb.AppendLine("   - Open SnapLauncher -> Saves -> Import ZIP... -> pick this .zip file, OR");
            sb.AppendLine("   - Extract the 7952987A folder anywhere and pick it via Saves -> Choose Folder...");
            sb.AppendLine();
            sb.AppendLine("2. Use in any other launcher (VIctory / WingVIn / Suspect / mandy / Vodka / etc.):");
            sb.AppendLine("   Extract the 7952987A folder into that launcher's saves/data directory.");
            sb.AppendLine();
            sb.AppendLine("[中文 — 使用方法]");
            sb.AppendLine("Snap 已原生统一使用全社区标准 7952987A 存档格式，与 VIctory / larp / WingVIn /");
            sb.AppendLine("Suspect / mandy / Vodka / Clancy / Darner / Beddie 完全一致，无需转换。");
            sb.AppendLine();
            sb.AppendLine("1. 在 Snap 中使用：");
            sb.AppendLine("   - 打开 SnapLauncher -> 存档管理 -> 导入 ZIP… 直接选中本文件，或");
            sb.AppendLine("   - 将压缩包内 7952987A 文件夹解压到任意位置，在「存档管理」点「选择目录…」直接共用。");
            sb.AppendLine();
            sb.AppendLine("2. 在其它启动器中使用（VIctory / WingVIn / Suspect / mandy / Vodka 等）：");
            sb.AppendLine("   将压缩包内 7952987A 文件夹解压放入对应启动器的存档/数据目录即可直接读取。");
            return sb.ToString();
        }

        private static void WriteZipEntryBytesStatic(ZipArchive arch, string entryName, byte[] data) {
            var ze = arch.CreateEntry(entryName, CompressionLevel.Optimal);
            using (var st = ze.Open()) {
                st.Write(data, 0, data.Length);
            }
        }

        private static void Write7952ContainersToZipStatic(ZipArchive arch, string basePrefix, List<NormalizedSaveContainer> containers, ref int fileCount, ref long totalBytes) {
            string pfx = string.IsNullOrEmpty(basePrefix) ? XGameSave7952SubPath : (basePrefix.TrimEnd('/') + "/" + XGameSave7952SubPath);
            for (int i = 0; i < containers.Count; i++) {
                NormalizedSaveContainer c = containers[i];
                string folderName = Compute7952ContainerFolderNameStatic(c.Name);
                string v1Prefix = pfx + "/" + folderName + "/v1/";

                var sortedBlobNames = new List<string>(c.Blobs.Keys);
                sortedBlobNames.Sort(StringComparer.OrdinalIgnoreCase);

                byte[] manifestBytes = Encode7952ManifestStatic(c.Name, c.DisplayName, sortedBlobNames);
                WriteZipEntryBytesStatic(arch, v1Prefix + "manifest", manifestBytes);
                fileCount++;
                totalBytes += manifestBytes.Length;

                for (int bi = 0; bi < sortedBlobNames.Count; bi++) {
                    byte[] blobBytes = c.Blobs[sortedBlobNames[bi]];
                    WriteZipEntryBytesStatic(arch, v1Prefix + bi.ToString(CultureInfo.InvariantCulture), blobBytes);
                    fileCount++;
                    totalBytes += blobBytes.Length;
                }
            }
        }

        internal static SaveExportResult ExportSavesToZipStatic(
            string sourceSavesDirOrVaultZip,
            bool sourceIsVaultZip,
            string destZipPath,
            UniversalExportFormat format,
            string launcherVersion,
            string sourceOutputDir,
            Action<string> logFn)
        {
            var res = new SaveExportResult { Format = format, OutputPath = destZipPath ?? "" };
            if (string.IsNullOrWhiteSpace(destZipPath)) {
                res.Error = LauncherStrings.T("vault.err.export_bad_path");
                return res;
            }

            List<NormalizedSaveContainer> containers;
            string loadErr;
            if (!LoadContainersForExportStatic(sourceSavesDirOrVaultZip, sourceIsVaultZip, out containers, out loadErr)) {
                res.Error = loadErr;
                return res;
            }

            string destFull = Path.GetFullPath(destZipPath);
            string destDir = Path.GetDirectoryName(destFull);
            if (!string.IsNullOrEmpty(destDir)) Directory.CreateDirectory(destDir);

            // Format 3: Pure verified Snap SaveVault ZIP
            if (format == UniversalExportFormat.SnapNativeZip) {
                if (sourceIsVaultZip) {
                    string tmpCopy = destFull + ".tmp";
                    try {
                        File.Copy(sourceSavesDirOrVaultZip, tmpCopy, true);
                        SaveSnapshotInfo verified;
                        string verr;
                        if (!VerifyBackupZipStatic(tmpCopy, out verified, out verr)) {
                            try { if (File.Exists(tmpCopy)) File.Delete(tmpCopy); } catch { }
                            res.Error = LauncherStrings.F("vault.err.verify_failed", verr);
                            return res;
                        }
                        if (File.Exists(destFull)) File.Delete(destFull);
                        File.Move(tmpCopy, destFull);
                        res.Success = true;
                        res.OutputPath = destFull;
                        res.ExportedContainers = containers.Count;
                        res.ExportedFiles = verified.FileCount;
                        res.ExportedBytes = verified.TotalBytes;
                        return res;
                    } catch (Exception ex) {
                        try { if (File.Exists(tmpCopy)) File.Delete(tmpCopy); } catch { }
                        res.Error = ex.Message;
                        return res;
                    }
                } else {
                    string tmpVault = Path.Combine(Path.GetTempPath(), "snap_exp_vault_" + Guid.NewGuid().ToString("N"));
                    try {
                        SaveBackupResult bak = CreateBackupStatic(
                            sourceSavesDirOrVaultZip, tmpVault, SaveSnapshotKind.Manual, launcherVersion, sourceOutputDir, false, null);
                        if (!bak.Success || bak.Snapshot == null) {
                            res.Error = bak.Error;
                            return res;
                        }
                        if (File.Exists(destFull)) File.Delete(destFull);
                        File.Move(bak.Snapshot.ZipPath, destFull);
                        res.Success = true;
                        res.OutputPath = destFull;
                        res.ExportedContainers = containers.Count;
                        res.ExportedFiles = bak.Snapshot.FileCount;
                        res.ExportedBytes = bak.Snapshot.TotalBytes;
                        return res;
                    } catch (Exception ex) {
                        res.Error = ex.Message;
                        return res;
                    } finally {
                        try { if (Directory.Exists(tmpVault)) Directory.Delete(tmpVault, true); } catch { }
                    }
                }
            }

            // Format 1 (UniversalDualZip) & Format 2 (OtherPorts7952987AZip)
            string tmpZip = destFull + ".tmp";
            try {
                if (File.Exists(tmpZip)) File.Delete(tmpZip);
                int fileCount = 0;
                long totalBytes = 0;
                using (var arch = ZipFile.Open(tmpZip, ZipArchiveMode.Create)) {
                    if (format == UniversalExportFormat.UniversalDualZip) {
                        // 1. Snap native plain XGameSave format
                        for (int i = 0; i < containers.Count; i++) {
                            NormalizedSaveContainer c = containers[i];
                            string cPfx = "Snap_Format/xgamesave/" + c.Name + "/";
                            byte[] dispBytes = new UTF8Encoding(false).GetBytes(string.IsNullOrWhiteSpace(c.DisplayName) ? c.Name : c.DisplayName);
                            WriteZipEntryBytesStatic(arch, cPfx + ".display_name", dispBytes);
                            fileCount++;
                            totalBytes += dispBytes.Length;

                            var sortedKeys = new List<string>(c.Blobs.Keys);
                            sortedKeys.Sort(StringComparer.OrdinalIgnoreCase);
                            for (int bi = 0; bi < sortedKeys.Count; bi++) {
                                byte[] data = c.Blobs[sortedKeys[bi]];
                                WriteZipEntryBytesStatic(arch, cPfx + sortedKeys[bi], data);
                                fileCount++;
                                totalBytes += data.Length;
                            }
                        }
                        // 2. Universal 7952987A format for VIctory / WingVIn / Suspect / mandy / Vodka / Clancy / Darner / Beddie
                        Write7952ContainersToZipStatic(arch, "Other_Ports_7952987A", containers, ref fileCount, ref totalBytes);
                    } else {
                        // Pure 7952987A format at ZIP root
                        Write7952ContainersToZipStatic(arch, "", containers, ref fileCount, ref totalBytes);
                    }

                    byte[] readmeBytes = new UTF8Encoding(false).GetBytes(BuildUniversalExportReadmeStatic(containers, format));
                    WriteZipEntryBytesStatic(arch, "README_HOW_TO_USE.txt", readmeBytes);
                }

                if (File.Exists(destFull)) File.Delete(destFull);
                File.Move(tmpZip, destFull);

                res.Success = true;
                res.OutputPath = destFull;
                res.ExportedContainers = containers.Count;
                res.ExportedFiles = fileCount;
                res.ExportedBytes = totalBytes;
                if (logFn != null) {
                    logFn(string.Format(CultureInfo.InvariantCulture,
                        "[SAVE_VAULT] EXPORT_ZIP_OK format={0} containers={1} files={2} bytes={3} path={4}",
                        format, res.ExportedContainers, res.ExportedFiles, res.ExportedBytes, destFull));
                }
                return res;
            } catch (Exception ex) {
                try { if (File.Exists(tmpZip)) File.Delete(tmpZip); } catch { }
                res.Error = ex.Message;
                return res;
            }
        }

        internal static SaveExportResult ExportSavesTo7952FolderStatic(
            string sourceSavesDirOrVaultZip,
            bool sourceIsVaultZip,
            string destFolder,
            Action<string> logFn)
        {
            var res = new SaveExportResult { Format = UniversalExportFormat.OtherPorts7952987AZip, OutputPath = destFolder ?? "" };
            if (string.IsNullOrWhiteSpace(destFolder)) {
                res.Error = LauncherStrings.T("vault.err.export_bad_path");
                return res;
            }

            List<NormalizedSaveContainer> containers;
            string loadErr;
            if (!LoadContainersForExportStatic(sourceSavesDirOrVaultZip, sourceIsVaultZip, out containers, out loadErr)) {
                res.Error = loadErr;
                return res;
            }

            try {
                // Smartly resolve where container folders (<name>~<hash>) belong inside destFolder
                string norm = Path.GetFullPath(destFolder).TrimEnd('\\', '/');
                string leaf = Path.GetFileName(norm);
                string containerRoot;
                if (string.Equals(leaf, "00000000-0000-0000-0000-00007952987a", StringComparison.OrdinalIgnoreCase)) {
                    containerRoot = norm;
                } else if (string.Equals(leaf, "0009000000000001", StringComparison.OrdinalIgnoreCase)) {
                    containerRoot = Path.Combine(norm, "00000000-0000-0000-0000-00007952987a");
                } else if (string.Equals(leaf, "saves", StringComparison.OrdinalIgnoreCase)) {
                    containerRoot = Path.Combine(norm, "0009000000000001", "00000000-0000-0000-0000-00007952987a");
                } else if (string.Equals(leaf, "7952987A", StringComparison.OrdinalIgnoreCase)) {
                    containerRoot = Path.Combine(norm, "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a");
                } else if (Directory.Exists(Path.Combine(norm, "7952987A"))) {
                    containerRoot = Path.Combine(norm, "7952987A", "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a");
                } else if (Directory.Exists(Path.Combine(norm, "data", "7952987A"))) {
                    containerRoot = Path.Combine(norm, "data", "7952987A", "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a");
                } else {
                    containerRoot = Path.Combine(norm, "7952987A", "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a");
                }
                Directory.CreateDirectory(Lp(containerRoot));

                int fileCount = 0;
                long totalBytes = 0;
                for (int i = 0; i < containers.Count; i++) {
                    NormalizedSaveContainer c = containers[i];
                    string cDir = Path.Combine(containerRoot, Compute7952ContainerFolderNameStatic(c.Name));
                    Directory.CreateDirectory(Lp(cDir));

                    // Find highest existing v<N> so we atomically publish v<N+1> (never clobbering in-place)
                    ulong highest = 0;
                    foreach (string sub in Directory.GetDirectories(Lp(cDir), "*", SearchOption.TopDirectoryOnly)) {
                        ulong vn;
                        if (TryParseVersionDirNumberStatic(Path.GetFileName(StripLongPathPrefixStatic(sub)), out vn) && vn > highest) highest = vn;
                    }
                    ulong nextVer = highest + 1UL;
                    string stageDir = Path.Combine(cDir, "v" + nextVer.ToString(CultureInfo.InvariantCulture) + ".new");
                    string finalDir = Path.Combine(cDir, "v" + nextVer.ToString(CultureInfo.InvariantCulture));
                    if (Directory.Exists(Lp(stageDir))) Directory.Delete(Lp(stageDir), true);
                    Directory.CreateDirectory(Lp(stageDir));

                    var sortedBlobNames = new List<string>(c.Blobs.Keys);
                    sortedBlobNames.Sort(StringComparer.OrdinalIgnoreCase);
                    byte[] manifestBytes = Encode7952ManifestStatic(c.Name, c.DisplayName, sortedBlobNames);
                    File.WriteAllBytes(Lp(Path.Combine(stageDir, "manifest")), manifestBytes);
                    fileCount++;
                    totalBytes += manifestBytes.Length;

                    for (int bi = 0; bi < sortedBlobNames.Count; bi++) {
                        byte[] data = c.Blobs[sortedBlobNames[bi]];
                        File.WriteAllBytes(Lp(Path.Combine(stageDir, bi.ToString(CultureInfo.InvariantCulture))), data);
                        fileCount++;
                        totalBytes += data.Length;
                    }
                    Directory.Move(Lp(stageDir), Lp(finalDir));
                }

                res.Success = true;
                res.OutputPath = containerRoot;
                res.ExportedContainers = containers.Count;
                res.ExportedFiles = fileCount;
                res.ExportedBytes = totalBytes;
                if (logFn != null) {
                    logFn(string.Format(CultureInfo.InvariantCulture,
                        "[SAVE_VAULT] EXPORT_7952_DIR_OK containers={0} files={1} bytes={2} path={3}",
                        res.ExportedContainers, res.ExportedFiles, res.ExportedBytes, containerRoot));
                }
                return res;
            } catch (Exception ex) {
                res.Error = ex.Message;
                return res;
            }
        }

        internal static List<DetectedExternalSaveSource> ScanOtherPortsSavesStatic(
            string excludeOutputDir,
            string[] extraRoots = null)
        {
            var results = new List<DetectedExternalSaveSource>();
            var candidates = new List<KeyValuePair<string, string>>(); // (label, path)

            string excludeFull = "";
            if (!string.IsNullOrWhiteSpace(excludeOutputDir)) {
                try { excludeFull = Path.GetFullPath(excludeOutputDir).TrimEnd('\\', '/') + "\\"; } catch { }
            }

            if (extraRoots != null && extraRoots.Length > 0) {
                for (int i = 0; i < extraRoots.Length; i++) {
                    if (!string.IsNullOrWhiteSpace(extraRoots[i]) && Directory.Exists(extraRoots[i])) {
                        candidates.Add(new KeyValuePair<string, string>(Path.GetFileName(extraRoots[i].TrimEnd('\\', '/')), extraRoots[i]));
                    }
                }
            } else {
                string localApp = LauncherForm.GetLocalAppDataRootStatic();
                string roamingApp = "";
                try { roamingApp = Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData) ?? ""; } catch { }

                string[][] knownDirs = new string[][] {
                    new string[] { "larp", "larp / VIctory" },
                    new string[] { "victory", "VIctory" },
                    new string[] { "WingVIn", "WingVIn" },
                    new string[] { "vodka", "Vodka" },
                    new string[] { "vodka-continued", "Vodka Continued" },
                    new string[] { "suspect-native", "Suspect" },
                    new string[] { "Leonida", "mandy / Leonida" },
                    new string[] { "darner", "Darner" },
                    new string[] { "beddie", "Beddie" },
                    new string[] { "clancy", "Clancy" },
                    new string[] { "jlvi", "JLVI" },
                    new string[] { LauncherForm.LegacyV010UserPrefsFolderName, "Legacy Snap" },
                    new string[] { "GTA6NativePC", "Legacy Snap" }
                };

                for (int i = 0; i < knownDirs.Length; i++) {
                    if (!string.IsNullOrEmpty(localApp)) {
                        string p = Path.Combine(localApp, knownDirs[i][0]);
                        if (Directory.Exists(p)) candidates.Add(new KeyValuePair<string, string>(knownDirs[i][1], p));
                    }
                    if (!string.IsNullOrEmpty(roamingApp)) {
                        string p = Path.Combine(roamingApp, knownDirs[i][0]);
                        if (Directory.Exists(p)) candidates.Add(new KeyValuePair<string, string>(knownDirs[i][1], p));
                    }
                }
            }

            var seenPaths = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            for (int i = 0; i < candidates.Count; i++) {
                string full;
                try { full = Path.GetFullPath(candidates[i].Value).TrimEnd('\\', '/'); } catch { continue; }
                if (!seenPaths.Add(full)) continue;
                if (!string.IsNullOrEmpty(excludeFull) &&
                    (full + "\\").StartsWith(excludeFull, StringComparison.OrdinalIgnoreCase)) {
                    continue;
                }

                List<NormalizedSaveContainer> conts;
                SaveFormatKind fmt;
                string snapRoot;
                if (!DetectAndExtractContainersFromFolderStatic(full, out conts, out fmt, out snapRoot) || conts.Count == 0) {
                    continue;
                }
                int slotCount = 0;
                long totalBytes = 0;
                DateTime latest = DateTime.MinValue;
                for (int ci = 0; ci < conts.Count; ci++) {
                    if (conts[ci].Name.StartsWith("SARC", StringComparison.OrdinalIgnoreCase)) slotCount++;
                    if (conts[ci].LastModifiedUtc > latest) latest = conts[ci].LastModifiedUtc;
                    foreach (var kv in conts[ci].Blobs) totalBytes += kv.Value.Length;
                }
                results.Add(new DetectedExternalSaveSource {
                    PortLabel = candidates[i].Key,
                    SourcePath = full,
                    Format = fmt,
                    ContainerCount = conts.Count,
                    SlotCount = slotCount,
                    TotalBytes = totalBytes,
                    LatestModifiedUtc = latest
                });
            }

            results.Sort(delegate(DetectedExternalSaveSource a, DetectedExternalSaveSource b) {
                return b.LatestModifiedUtc.CompareTo(a.LatestModifiedUtc);
            });
            return results;
        }

        internal static string FormatKindDisplayLabelStatic(SaveFormatKind kind) {
            switch (kind) {
                case SaveFormatKind.SnapVaultZip: return LauncherStrings.T("vault.fmt.snap_zip");
                case SaveFormatKind.SnapNative: return LauncherStrings.T("vault.fmt.snap_native");
                case SaveFormatKind.UniversalDualZip: return LauncherStrings.T("vault.fmt.universal_dual");
                case SaveFormatKind.XGameSave7952987A: return LauncherStrings.T("vault.fmt.other_7952");
                case SaveFormatKind.PlainContainerTree: return LauncherStrings.T("vault.fmt.plain_xgs");
                case SaveFormatKind.LooseRawBlobs: return LauncherStrings.T("vault.fmt.loose_raw");
                default: return LauncherStrings.T("vault.fmt.unknown");
            }
        }

        /// Used before cleaning an old cooked directory: backs up old saves into Vault and, if target saves
        /// are empty, transactionally copies them into targetBuildDir\saves so players never lose progress.
        internal static bool ProtectAndMigrateSavesBeforeCleanupStatic(
            string oldCookedDir,
            string newBuildDir,
            string vaultDir,
            string launcherVersion,
            string newOutputDir,
            Action<string> logFn,
            out SaveSnapshotInfo backupSnapshot,
            out bool migratedToNew,
            out string error)
        {
            backupSnapshot = null;
            migratedToNew = false;
            error = null;
            if (string.IsNullOrWhiteSpace(oldCookedDir)) return true;
            string oldSaves = Path.Combine(oldCookedDir, "build", "saves");
            int oldCnt;
            long oldBytes;
            CountLiveSavesFastStatic(oldSaves, out oldCnt, out oldBytes);
            if (oldCnt == 0) return true;

            SaveBackupResult bak = CreateBackupStatic(
                oldSaves,
                vaultDir,
                SaveSnapshotKind.AutoPreClean,
                launcherVersion,
                oldCookedDir,
                false,
                logFn);
            if (!bak.Success || bak.Snapshot == null) {
                error = LauncherStrings.F("vault.err.preclean_failed", bak.Error);
                return false;
            }
            backupSnapshot = bak.Snapshot;

            if (!string.IsNullOrWhiteSpace(newBuildDir)) {
                string newSaves = Path.Combine(newBuildDir, "saves");
                int newCnt;
                long newBytes;
                CountLiveSavesFastStatic(newSaves, out newCnt, out newBytes);
                if (newCnt == 0) {
                    SaveRestoreResult r = RestoreFromZipStatic(
                        bak.Snapshot.ZipPath,
                        newBuildDir,
                        vaultDir,
                        launcherVersion,
                        newOutputDir,
                        logFn);
                    if (!r.Success) {
                        error = LauncherStrings.F("vault.err.preclean_migrate_failed", r.Error);
                        return false;
                    }
                    migratedToNew = true;
                }
            }
            return true;
        }

        internal static string FormatBytesHumanStatic(long bytes) {
            if (bytes < 1024L) return string.Format(CultureInfo.InvariantCulture, "{0} B", bytes);
            if (bytes < 1024L * 1024L) return string.Format(CultureInfo.InvariantCulture, "{0:F1} KB", bytes / 1024.0);
            if (bytes < 1024L * 1024L * 1024L) return string.Format(CultureInfo.InvariantCulture, "{0:F2} MB", bytes / (1024.0 * 1024.0));
            return string.Format(CultureInfo.InvariantCulture, "{0:F2} GB", bytes / (1024.0 * 1024.0 * 1024.0));
        }

        // =========================================================================
        // Minimal Deterministic UTF-8 JSON Serializer & Parser for manifest.json
        // =========================================================================
        private static string EscapeJson(string s) {
            if (string.IsNullOrEmpty(s)) return "";
            var sb = new StringBuilder(s.Length + 8);
            for (int i = 0; i < s.Length; i++) {
                char c = s[i];
                switch (c) {
                    case '"': sb.Append("\\\""); break;
                    case '\\': sb.Append("\\\\"); break;
                    case '\b': sb.Append("\\b"); break;
                    case '\f': sb.Append("\\f"); break;
                    case '\n': sb.Append("\\n"); break;
                    case '\r': sb.Append("\\r"); break;
                    case '\t': sb.Append("\\t"); break;
                    default:
                        if (c < 0x20) sb.AppendFormat(CultureInfo.InvariantCulture, "\\u{0:x4}", (int)c);
                        else sb.Append(c);
                        break;
                }
            }
            return sb.ToString();
        }

        private static string SerializeManifestJson(SaveSnapshotInfo info) {
            var sb = new StringBuilder(1024);
            sb.Append("{\n");
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"schema\": {0},\n", ManifestSchemaVersion);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"kind\": \"{0}\",\n", EscapeJson(KindToWireStatic(info.Kind)));
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"created_utc\": \"{0}\",\n", info.CreatedUtc.ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ", CultureInfo.InvariantCulture));
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"launcher_version\": \"{0}\",\n", EscapeJson(info.LauncherVersion));
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"source_output_dir\": \"{0}\",\n", EscapeJson(info.SourceOutputDir));
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"file_count\": {0},\n", info.FileCount);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"total_bytes\": {0},\n", info.TotalBytes);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  \"content_fingerprint\": \"{0}\",\n", EscapeJson(info.ContentFingerprint));
            sb.Append("  \"files\": [\n");
            for (int i = 0; i < info.Files.Count; i++) {
                var f = info.Files[i];
                sb.AppendFormat(CultureInfo.InvariantCulture,
                    "    {{\"rel\": \"{0}\", \"size\": {1}, \"sha256\": \"{2}\"}}{3}\n",
                    EscapeJson(f.RelPath), f.Size, EscapeJson(f.Sha256), (i + 1 < info.Files.Count) ? "," : "");
            }
            sb.Append("  ]\n");
            sb.Append("}\n");
            return sb.ToString();
        }

        private sealed class MiniJsonReader {
            private readonly string _s;
            private int _i;
            public MiniJsonReader(string s) {
                _s = (s ?? "").TrimStart('\uFEFF');
                _i = 0;
            }
            private void SkipWs() {
                while (_i < _s.Length && char.IsWhiteSpace(_s[_i])) _i++;
            }
            public object ReadValue() {
                SkipWs();
                if (_i >= _s.Length) throw new FormatException("unexpected EOF");
                char c = _s[_i];
                if (c == '{') return ReadObject();
                if (c == '[') return ReadArray();
                if (c == '"') return ReadString();
                if (c == 't' && _s.IndexOf("true", _i, StringComparison.Ordinal) == _i) { _i += 4; return true; }
                if (c == 'f' && _s.IndexOf("false", _i, StringComparison.Ordinal) == _i) { _i += 5; return false; }
                if (c == 'n' && _s.IndexOf("null", _i, StringComparison.Ordinal) == _i) { _i += 4; return null; }
                if (c == '-' || (c >= '0' && c <= '9')) return ReadNumber();
                throw new FormatException("unexpected char '" + c + "'");
            }
            private Dictionary<string, object> ReadObject() {
                var d = new Dictionary<string, object>(StringComparer.Ordinal);
                _i++; // '{'
                SkipWs();
                if (_i < _s.Length && _s[_i] == '}') { _i++; return d; }
                while (true) {
                    SkipWs();
                    string k = ReadString();
                    SkipWs();
                    if (_i >= _s.Length || _s[_i] != ':') throw new FormatException("expected ':'");
                    _i++;
                    d[k] = ReadValue();
                    SkipWs();
                    if (_i >= _s.Length) throw new FormatException("unclosed object");
                    if (_s[_i] == '}') { _i++; return d; }
                    if (_s[_i] != ',') throw new FormatException("expected ','");
                    _i++;
                }
            }
            private List<object> ReadArray() {
                var a = new List<object>();
                _i++; // '['
                SkipWs();
                if (_i < _s.Length && _s[_i] == ']') { _i++; return a; }
                while (true) {
                    a.Add(ReadValue());
                    SkipWs();
                    if (_i >= _s.Length) throw new FormatException("unclosed array");
                    if (_s[_i] == ']') { _i++; return a; }
                    if (_s[_i] != ',') throw new FormatException("expected ','");
                    _i++;
                }
            }
            private string ReadString() {
                if (_i >= _s.Length || _s[_i] != '"') throw new FormatException("expected '\"'");
                _i++;
                var sb = new StringBuilder();
                while (_i < _s.Length) {
                    char c = _s[_i++];
                    if (c == '"') return sb.ToString();
                    if (c == '\\') {
                        if (_i >= _s.Length) throw new FormatException("bad escape");
                        char e = _s[_i++];
                        switch (e) {
                            case '"': sb.Append('"'); break;
                            case '\\': sb.Append('\\'); break;
                            case '/': sb.Append('/'); break;
                            case 'b': sb.Append('\b'); break;
                            case 'f': sb.Append('\f'); break;
                            case 'n': sb.Append('\n'); break;
                            case 'r': sb.Append('\r'); break;
                            case 't': sb.Append('\t'); break;
                            case 'u':
                                if (_i + 4 > _s.Length) throw new FormatException("bad \\u escape");
                                string hex = _s.Substring(_i, 4);
                                _i += 4;
                                sb.Append((char)Convert.ToInt32(hex, 16));
                                break;
                            default: throw new FormatException("unknown escape");
                        }
                    } else {
                        sb.Append(c);
                    }
                }
                throw new FormatException("unterminated string");
            }
            private long ReadNumber() {
                int start = _i;
                if (_s[_i] == '-') _i++;
                while (_i < _s.Length && _s[_i] >= '0' && _s[_i] <= '9') _i++;
                string tok = _s.Substring(start, _i - start);
                return long.Parse(tok, CultureInfo.InvariantCulture);
            }
        }

        private static string GetStr(Dictionary<string, object> obj, string key) {
            object v;
            return (obj != null && obj.TryGetValue(key, out v) && v is string) ? (string)v : "";
        }

        private static long GetLong(Dictionary<string, object> obj, string key) {
            object v;
            if (obj != null && obj.TryGetValue(key, out v) && v is long) return (long)v;
            return 0L;
        }

        private static bool TryParseManifestJson(string json, out SaveSnapshotInfo info, out string error) {
            info = null;
            error = null;
            try {
                var reader = new MiniJsonReader(json);
                var root = reader.ReadValue() as Dictionary<string, object>;
                if (root == null) {
                    error = "invalid JSON root";
                    return false;
                }
                long schema = GetLong(root, "schema");
                if (schema != ManifestSchemaVersion) {
                    error = "unsupported schema " + schema;
                    return false;
                }
                var snap = new SaveSnapshotInfo();
                snap.Kind = ParseKindStatic(GetStr(root, "kind"));
                string createdRaw = GetStr(root, "created_utc");
                DateTime parsedDt;
                if (!DateTime.TryParse(createdRaw, CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal | DateTimeStyles.AdjustToUniversal, out parsedDt)) {
                    error = "invalid created_utc";
                    return false;
                }
                snap.CreatedUtc = parsedDt;
                snap.LauncherVersion = GetStr(root, "launcher_version");
                snap.SourceOutputDir = GetStr(root, "source_output_dir");
                snap.FileCount = (int)GetLong(root, "file_count");
                snap.TotalBytes = GetLong(root, "total_bytes");
                snap.ContentFingerprint = GetStr(root, "content_fingerprint");

                object filesObj;
                var filesArr = (root.TryGetValue("files", out filesObj)) ? (filesObj as List<object>) : null;
                if (filesArr == null || filesArr.Count == 0) {
                    error = "empty files list";
                    return false;
                }
                for (int i = 0; i < filesArr.Count; i++) {
                    var fo = filesArr[i] as Dictionary<string, object>;
                    if (fo == null) {
                        error = "invalid file entry";
                        return false;
                    }
                    string rel = GetStr(fo, "rel");
                    long sz = GetLong(fo, "size");
                    string sha = GetStr(fo, "sha256");
                    if (string.IsNullOrEmpty(rel) || sz < 0 || string.IsNullOrEmpty(sha) || sha.Length != 64) {
                        error = "malformed file entry";
                        return false;
                    }
                    snap.Files.Add(new SaveFileEntry { RelPath = rel, Size = sz, Sha256 = sha.ToUpperInvariant() });
                }
                info = snap;
                return true;
            } catch (Exception ex) {
                error = ex.Message;
                return false;
            }
        }
    }
}
