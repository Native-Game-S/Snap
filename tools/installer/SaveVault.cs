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

    internal sealed class SaveRestoreResult {
        public bool Success;
        public int RestoredFiles;
        public long RestoredBytes;
        public SaveSnapshotInfo PreRestoreBackup;
        public string Error = "";
    }

    internal static class SaveVault {
        internal const int ManifestSchemaVersion = 1;
        internal const int MaxAutoSnapshotsPerKind = 10;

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
            using (var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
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
            if (string.IsNullOrWhiteSpace(savesDir) || !Directory.Exists(savesDir)) {
                return;
            }
            string rootFull = Path.GetFullPath(savesDir).TrimEnd('\\', '/') + "\\";
            var files = new List<string>();
            CollectSaveFilesRecursive(rootFull, files);
            for (int i = 0; i < files.Count; i++) {
                string full = Path.GetFullPath(files[i]);
                if (!full.StartsWith(rootFull, StringComparison.OrdinalIgnoreCase)) continue;
                string relRaw = full.Substring(rootFull.Length).Replace('\\', '/');
                string normRel;
                if (!IsSafeRelativeSavePathStatic(relRaw, out normRel)) continue;
                var fi = new FileInfo(full);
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
                foreach (string f in Directory.GetFiles(dir, "*", SearchOption.TopDirectoryOnly)) {
                    string fn = Path.GetFileName(f);
                    if (string.IsNullOrEmpty(fn)) continue;
                    if (fn.StartsWith(".tmp_", StringComparison.OrdinalIgnoreCase)) continue;
                    outFiles.Add(f);
                }
                foreach (string sub in Directory.GetDirectories(dir, "*", SearchOption.TopDirectoryOnly)) {
                    string dn = Path.GetFileName(sub);
                    if (string.IsNullOrEmpty(dn)) continue;
                    if (dn.StartsWith("saves.__restore_", StringComparison.OrdinalIgnoreCase)) continue;
                    CollectSaveFilesRecursive(sub, outFiles);
                }
            } catch { }
        }

        internal static void CountLiveSavesFastStatic(string savesDir, out int fileCount, out long totalBytes) {
            fileCount = 0;
            totalBytes = 0;
            if (string.IsNullOrWhiteSpace(savesDir) || !Directory.Exists(savesDir)) return;
            var files = new List<string>();
            CollectSaveFilesRecursive(Path.GetFullPath(savesDir), files);
            for (int i = 0; i < files.Count; i++) {
                try {
                    totalBytes += new FileInfo(files[i]).Length;
                    fileCount++;
                } catch { }
            }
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
                            using (var src = new FileStream(srcFile, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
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
            if (string.IsNullOrWhiteSpace(buildDir) || !Directory.Exists(buildDir)) return;
            try {
                foreach (string tmp in Directory.GetDirectories(buildDir, "saves.__restore_tmp_*", SearchOption.TopDirectoryOnly)) {
                    try { Directory.Delete(tmp, true); } catch { }
                }
                string liveSaves = Path.Combine(buildDir, "saves");
                string[] olds = Directory.GetDirectories(buildDir, "saves.__restore_old_*", SearchOption.TopDirectoryOnly);
                if (olds.Length > 0) {
                    Array.Sort(olds, delegate(string a, string b) {
                        return Directory.GetLastWriteTimeUtc(b).CompareTo(Directory.GetLastWriteTimeUtc(a));
                    });
                    if (!Directory.Exists(liveSaves)) {
                        try {
                            Directory.Move(olds[0], liveSaves);
                            if (logFn != null) logFn("[SAVE_VAULT] AUTO_RECOVERED interrupted restore from " + olds[0]);
                        } catch { }
                    }
                    for (int i = 0; i < olds.Length; i++) {
                        if (Directory.Exists(olds[i]) && Directory.Exists(liveSaves)) {
                            try { Directory.Delete(olds[i], true); } catch { }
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

            Directory.CreateDirectory(buildDir);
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

            // Step 3: Stage into sibling temp directory on the same volume & re-verify on disk
            string guid = Guid.NewGuid().ToString("N");
            string stageDir = Path.Combine(buildDir, "saves.__restore_tmp_" + guid);
            string oldDir = Path.Combine(buildDir, "saves.__restore_old_" + guid);
            bool movedOld = false;

            try {
                Directory.CreateDirectory(stageDir);
                string stageFull = Path.GetFullPath(stageDir).TrimEnd('\\', '/') + "\\";
                using (var arch = ZipFile.OpenRead(zipPath)) {
                    for (int i = 0; i < info.Files.Count; i++) {
                        SaveFileEntry fe = info.Files[i];
                        var ze = arch.GetEntry("saves/" + fe.RelPath);
                        if (ze == null) {
                            throw new IOException(LauncherStrings.F("vault.err.missing_file", fe.RelPath));
                        }
                        string dest = Path.GetFullPath(Path.Combine(stageDir, fe.RelPath.Replace('/', Path.DirectorySeparatorChar)));
                        if (!dest.StartsWith(stageFull, StringComparison.OrdinalIgnoreCase)) {
                            throw new IOException(LauncherStrings.F("vault.err.unsafe_path", fe.RelPath));
                        }
                        Directory.CreateDirectory(Path.GetDirectoryName(dest));
                        using (var src = ze.Open())
                        using (var dst = File.Create(dest)) {
                            src.CopyTo(dst);
                        }
                        string diskSha = ComputeFileSha256ShareReadWrite(dest);
                        if (!string.Equals(diskSha, fe.Sha256, StringComparison.OrdinalIgnoreCase)) {
                            throw new IOException(LauncherStrings.F("vault.err.hash_mismatch", fe.RelPath));
                        }
                    }
                }
                Directory.CreateDirectory(Path.Combine(stageDir, "xgamesave"));

                // Step 4: Atomic same-volume swap with rollback
                if (Directory.Exists(liveSaves)) {
                    Directory.Move(liveSaves, oldDir);
                    movedOld = true;
                }
                if (testFaultPoint != null) {
                    testFaultPoint("after_move_old");
                }
                Directory.Move(stageDir, liveSaves);

                if (movedOld && Directory.Exists(oldDir)) {
                    try { Directory.Delete(oldDir, true); } catch { }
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
                if (movedOld && !Directory.Exists(liveSaves) && Directory.Exists(oldDir)) {
                    try {
                        Directory.Move(oldDir, liveSaves);
                        if (logFn != null) logFn("[SAVE_VAULT] RESTORE_ROLLBACK_OK restored original saves");
                    } catch (Exception rex) {
                        if (logFn != null) logFn("[SAVE_VAULT] RESTORE_ROLLBACK_WARN: " + rex.Message);
                    }
                }
                try { if (Directory.Exists(stageDir)) Directory.Delete(stageDir, true); } catch { }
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
            importedBackup = null;
            var res = new SaveRestoreResult();
            string effDir, relPrefix;
            if (!ResolveImportSavesFolderStatic(selectedFolder, out effDir, out relPrefix)) {
                res.Error = LauncherStrings.T("vault.err.import_folder_empty");
                return res;
            }
            // First archive the imported folder into the Vault as a verified manual backup
            SaveBackupResult bak = CreateBackupStatic(
                effDir,
                vaultDir,
                SaveSnapshotKind.Manual,
                launcherVersion,
                selectedFolder,
                false,
                logFn,
                relPrefix);
            if (!bak.Success || bak.Snapshot == null) {
                res.Error = bak.Error;
                return res;
            }
            importedBackup = bak.Snapshot;
            return RestoreFromZipStatic(bak.Snapshot.ZipPath, targetBuildDir, vaultDir, launcherVersion, targetOutputDir, logFn);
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
