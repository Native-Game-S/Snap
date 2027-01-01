// Committed repeatable regression test suite for GTA VI PC Launcher (tools/installer/Program.cs).
// Compiled directly against tools/installer/Program.cs + scripts/portable/NvProfile.cs with /main:GTA6Launcher.LauncherRegressionTests.
// Never compiled into SnapLauncher.exe (scripts/package_playtest.ps1 only compiles Program.cs + NvProfile.cs).
//
// Usage:
//   LauncherRegressionTests.exe --rpf9-cooker <path> --inputs-csv <path> --work-dir <isolated_dir>
//   LauncherRegressionTests.exe --step5-worker-double --mode <hybrid-wait|pure-sw|cancel-wait> [--flag <path>] --workers <N> --out <path>

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Net.Sockets;
using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Text;
using System.Threading;

namespace GTA6Launcher
{
    public static class LauncherRegressionTests
    {
        private static int _passed = 0;
        private static int _failed = 0;

        private static void Assert(bool cond, string name, string detail = null) {
            if (cond) {
                _passed++;
                Console.WriteLine("PASS " + name + (string.IsNullOrEmpty(detail) ? "" : (" :: " + detail)));
            } else {
                _failed++;
                Console.Error.WriteLine("FAIL " + name + (string.IsNullOrEmpty(detail) ? "" : (" :: " + detail)));
            }
        }

        private static string Sha256File(string path) {
            using (var sha = SHA256.Create())
            using (var fs = File.OpenRead(path)) {
                return BitConverter.ToString(sha.ComputeHash(fs)).Replace("-", "").ToUpperInvariant();
            }
        }

        private static void WriteMinimalValidRawXboxTtpf(string path) {
            Directory.CreateDirectory(Path.GetDirectoryName(path));
            byte[] raw = new byte[256 + 4096];
            // RDS5 header: magic + cnt=2 (chunk 0 + sentinel) + uncomp_total=4096
            Encoding.ASCII.GetBytes("RDS5").CopyTo(raw, 0);
            BitConverter.GetBytes((uint)2).CopyTo(raw, 4);
            BitConverter.GetBytes((ulong)4096).CopyTo(raw, 8);
            // idx[0]: off=256 (1*256), codec4=0 (raw), u0=0, pad=0 -> full 4096B uncompressed chunk
            ulong idx0 = (256UL / 256UL) | (0UL << 26) | (0UL << 30) | (0UL << 52);
            // idx[1] sentinel: end=4352 (17*256), u1=4096
            ulong idx1 = ((256UL + 4096UL) / 256UL) | ((4096UL / 4096UL) << 30);
            BitConverter.GetBytes(idx0).CopyTo(raw, 16);
            BitConverter.GetBytes(idx1).CopyTo(raw, 24);
            // ETPF header (16B): raw Xbox marker byte[7] == 0x00, tex_count == 0
            byte[] etpf = new byte[16];
            Encoding.ASCII.GetBytes("ETPF").CopyTo(etpf, 0);
            BitConverter.GetBytes((uint)0x0000027A).CopyTo(etpf, 4);
            // trailer16 at offset 32..48 and chunk 0 at offset 256..272
            etpf.CopyTo(raw, 32);
            etpf.CopyTo(raw, 256);
            File.WriteAllBytes(path, raw);
        }

        // Builds a ~27 KiB zero-key synthetic PE containing empty sections at the 4 TFIT2 table RVAs
        // plus one all-zero placeholder entry for key 0x10000001 (zero proprietary key material)
        // so rpf9_cooker's Tfit2Context::load_from_exe succeeds without touching any real game binary,
        // allowing verify-shaders to proceed directly to std::fs::read(rpf_path).
        private static void WriteSyntheticTfitPe(string path) {
            Directory.CreateDirectory(Path.GetDirectoryName(path));
            byte[] pe = new byte[0x6A00];
            // DOS header
            pe[0] = (byte)'M';
            pe[1] = (byte)'Z';
            BitConverter.GetBytes((uint)0x80).CopyTo(pe, 0x3C); // e_lfanew = 0x80
            // PE signature + COFF header at 0x80
            pe[0x80] = (byte)'P';
            pe[0x81] = (byte)'E';
            BitConverter.GetBytes((ushort)0x8664).CopyTo(pe, 0x84); // Machine = AMD64
            BitConverter.GetBytes((ushort)5).CopyTo(pe, 0x86);      // NumberOfSections = 5
            BitConverter.GetBytes((ushort)0).CopyTo(pe, 0x94);      // SizeOfOptionalHeader = 0
            // 5 section headers starting at 0x80 + 24 = 0x98 (each 40 bytes -> ends at 0x160 <= 0x200)
            uint[,] secs = new uint[,] {
                // { vsize, vaddr, raw_size, raw_ptr }
                { 0x1000u, 0x06036F30u, 0x1000u, 0x0200u }, // INIT_TABLES_RVA (4096 B)
                { 0x4000u, 0x06037F30u, 0x4000u, 0x1200u }, // ROUND_TABLES_RVA (16384 B)
                { 0x0200u, 0x062FD470u, 0x0200u, 0x5200u }, // IV4_RVA (16 B)
                { 0x0400u, 0x066E5900u, 0x0400u, 0x5400u }, // KEY_DIR_RVA (576 B)
                { 0x1200u, 0x066E6000u, 0x1200u, 0x5800u }, // Dummy all-zero key blob (0x10f4 B)
            };
            for (int i = 0; i < 5; i++) {
                int o = 0x98 + i * 40;
                Encoding.ASCII.GetBytes(".s" + i).CopyTo(pe, o);
                BitConverter.GetBytes(secs[i, 0]).CopyTo(pe, o + 8);
                BitConverter.GetBytes(secs[i, 1]).CopyTo(pe, o + 12);
                BitConverter.GetBytes(secs[i, 2]).CopyTo(pe, o + 16);
                BitConverter.GetBytes(secs[i, 3]).CopyTo(pe, o + 20);
            }
            // KEY_DIR[0] at raw 0x5400: key_id=0x10000001, mode_tag=2, va=0x140000000+0x066E6000, sz=0x10f4
            ulong dirA = (0x10000001UL << 32) | (2UL << 24);
            ulong dirVa = 0x140000000UL + 0x066E6000UL;
            ulong dirSz = 0x10F4UL;
            BitConverter.GetBytes(dirA).CopyTo(pe, 0x5400);
            BitConverter.GetBytes(dirVa).CopyTo(pe, 0x5408);
            BitConverter.GetBytes(dirSz).CopyTo(pe, 0x5410);
            // TFIT2_DEC_MAGIC (0x4e3b9b8e) at raw 0x5800; all round keys/tables remain zero
            BitConverter.GetBytes((uint)0x4E3B9B8Eu).CopyTo(pe, 0x5800);
            File.WriteAllBytes(path, pe);
        }

        private static int RunProcessUsingLauncherPsi(
            string exePath,
            string arguments,
            string workDir,
            out string stdout,
            out string stderr)
        {
            var psi = LauncherForm.CreateToolStartInfoStatic(exePath, arguments, workDir, null, null, null);
            var outSb = new StringBuilder();
            var errSb = new StringBuilder();
            using (var proc = new Process()) {
                proc.StartInfo = psi;
                proc.OutputDataReceived += delegate(object s, DataReceivedEventArgs e) {
                    if (e.Data != null) outSb.AppendLine(e.Data);
                };
                proc.ErrorDataReceived += delegate(object s, DataReceivedEventArgs e) {
                    if (e.Data != null) errSb.AppendLine(e.Data);
                };
                proc.Start();
                proc.BeginOutputReadLine();
                proc.BeginErrorReadLine();
                proc.WaitForExit();
                stdout = outSb.ToString();
                stderr = errSb.ToString();
                return proc.ExitCode;
            }
        }

        // Child process mode for Issue 2 tests: real OS process with real multi-threaded workers,
        // NEVER touches GPU or hardware VCN encoding and NEVER writes large files.
        private static int RunStep5WorkerDouble(string[] args) {
            string mode = "hybrid-wait";
            string flagPath = null;
            int workers = 2;
            string outPath = null;
            for (int i = 0; i < args.Length; i++) {
                if (args[i] == "--mode" && i + 1 < args.Length) mode = args[++i];
                else if (args[i] == "--flag" && i + 1 < args.Length) flagPath = args[++i];
                else if (args[i] == "--workers" && i + 1 < args.Length) int.TryParse(args[++i], out workers);
                else if (args[i] == "--out" && i + 1 < args.Length) outPath = args[++i];
            }
            if (workers < 1) workers = 1;

            if (mode == "immediate-ok") {
                if (!string.IsNullOrEmpty(outPath)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(outPath));
                    File.WriteAllText(outPath, "immediate-ok", new UTF8Encoding(false));
                }
                Console.WriteLine("@@DOUBLE_DONE mode=immediate-ok");
                return 0;
            }
            if (mode == "fail-fast") {
                Console.Error.WriteLine("simulated bink_cooker failure (exit 7)");
                return 7;
            }

            int completed = 0;
            var threads = new List<Thread>();
            if (mode == "pure-sw") {
                for (int w = 0; w < workers; w++) {
                    var th = new Thread(delegate() {
                        Thread.Sleep(60);
                        Interlocked.Increment(ref completed);
                    });
                    threads.Add(th);
                    th.Start();
                }
                foreach (var th in threads) th.Join();
                if (!string.IsNullOrEmpty(outPath)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(outPath));
                    File.WriteAllText(outPath, "pure-sw-ok workers=" + completed, new UTF8Encoding(false));
                }
                Console.WriteLine("@@DOUBLE_DONE mode=pure-sw workers=" + completed);
                return 0;
            }

            // hybrid-wait or cancel-wait: SW workers poll File.Exists(flagPath) just like bink_cooker/src/main.rs:1915
            int waitingReady = 0;
            for (int w = 0; w < workers; w++) {
                var th = new Thread(delegate() {
                    Interlocked.Increment(ref waitingReady);
                    while (string.IsNullOrEmpty(flagPath) || !File.Exists(flagPath)) {
                        Thread.Sleep(50);
                    }
                    Interlocked.Increment(ref completed);
                });
                threads.Add(th);
                th.Start();
            }
            while (Volatile.Read(ref waitingReady) < workers) {
                Thread.Sleep(10);
            }
            Console.WriteLine("@@DOUBLE_WAITING pid=" + Process.GetCurrentProcess().Id + " workers=" + workers);
            Console.Out.Flush();

            foreach (var th in threads) th.Join();
            if (!string.IsNullOrEmpty(outPath)) {
                Directory.CreateDirectory(Path.GetDirectoryName(outPath));
                File.WriteAllText(outPath, "woken-ok workers=" + completed, new UTF8Encoding(false));
            }
            Console.WriteLine("@@DOUBLE_DONE mode=" + mode + " workers=" + completed);
            return 0;
        }

        // =========================================================================
        // ISSUE 1 (P0): Step 6 verify-shaders CLI args & failure-path atomicity
        // =========================================================================
        private static void TestIssue1VerifyShaders(string rpf9CookerExe, string workDir) {
            Console.WriteLine("=== [ISSUE 1] Step 6 verify-shaders CLI & fail-closed atomicity (NOT full shader cook) ===");
            string dir = Path.Combine(workDir, "issue1_verify_shaders", "测试 目录 空格");
            Directory.CreateDirectory(dir);

            string synthExe = Path.Combine(dir, "合成 假程序.exe");
            WriteSyntheticTfitPe(synthExe);
            string missingExe = Path.Combine(dir, "不存在 假程序.exe");
            string missingRpf = Path.Combine(dir, "缺失 着色器包.rpf.pc_tmp");

            // 1A: Control — old buggy args with --rpf MUST fail at clap parsing with exit code 2
            string oldBuggyArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe \"{0}\" verify-shaders --rpf \"{1}\"", synthExe, missingRpf);
            string o1, e1;
            int rcOld = RunProcessUsingLauncherPsi(rpf9CookerExe, oldBuggyArgs, workDir, out o1, out e1);
            Console.WriteLine("  [1A OLD_ARGS] cmd=" + oldBuggyArgs + " rc=" + rcOld + " stderr=" + e1.Replace("\r", " ").Replace("\n", " | ").Trim());
            Assert(rcOld == 2 && e1.IndexOf("unexpected argument '--rpf' found", StringComparison.OrdinalIgnoreCase) >= 0,
                "issue1_old_buggy_args_exit2_clap_reject",
                "rc=" + rcOld);

            // 1B: Real BuildStep6VerifyShadersArgs with spaces & Chinese
            string newArgsMissingExe = LauncherForm.BuildStep6VerifyShadersArgs(missingExe, missingRpf);
            Assert(newArgsMissingExe.IndexOf("--rpf", StringComparison.OrdinalIgnoreCase) < 0
                && newArgsMissingExe.Contains("--exe ") && newArgsMissingExe.Contains(" verify-shaders "),
                "issue1_new_args_positional_shape",
                "args=" + newArgsMissingExe);

            string o2, e2;
            int rcMissingExe = RunProcessUsingLauncherPsi(rpf9CookerExe, newArgsMissingExe, workDir, out o2, out e2);
            Console.WriteLine("  [1B NEW_ARGS_MISSING_EXE] cmd=" + newArgsMissingExe + " rc=" + rcMissingExe + " stderr=" + e2.Replace("\r", " ").Replace("\n", " | ").Trim());
            Assert(rcMissingExe == 1
                && e2.IndexOf("unexpected argument", StringComparison.OrdinalIgnoreCase) < 0
                && e2.IndexOf("opening", StringComparison.OrdinalIgnoreCase) >= 0
                && e2.IndexOf(missingExe, StringComparison.OrdinalIgnoreCase) >= 0,
                "issue1_new_args_reaches_exe_file_open",
                "rc=" + rcMissingExe);

            // 1C: Real BuildStep6VerifyShadersArgs with valid synthetic PE + missing RPF (spaces + Chinese)
            // Proves rpf9_cooker parsed BOTH global --exe AND positional <RPF> and entered std::fs::read(rpf)!
            string newArgsMissingRpf = LauncherForm.BuildStep6VerifyShadersArgs(synthExe, missingRpf);
            string o3, e3;
            int rcMissingRpf = RunProcessUsingLauncherPsi(rpf9CookerExe, newArgsMissingRpf, workDir, out o3, out e3);
            Console.WriteLine("  [1C NEW_ARGS_MISSING_RPF] cmd=" + newArgsMissingRpf + " rc=" + rcMissingRpf + " stderr=" + e3.Replace("\r", " ").Replace("\n", " | ").Trim());
            Assert(rcMissingRpf == 1
                && e3.IndexOf("unexpected argument", StringComparison.OrdinalIgnoreCase) < 0
                && e3.IndexOf("reading", StringComparison.OrdinalIgnoreCase) >= 0
                && e3.IndexOf(missingRpf, StringComparison.OrdinalIgnoreCase) >= 0,
                "issue1_new_args_reaches_rpf_file_read",
                "rc=" + rcMissingRpf);

            // 1D: Failure-path atomicity via real VerifyAndPublishCookedShadersStatic:
            // Must NOT overwrite old dst shaders.rpf / embedded_sh{0,1}, and must NOT write step6.done!
            string assetsDir = Path.Combine(dir, "assets");
            string embDir = Path.Combine(dir, "emb_shaders");
            string cpDir = Path.Combine(dir, "checkpoints");
            Directory.CreateDirectory(assetsDir);
            Directory.CreateDirectory(embDir);
            Directory.CreateDirectory(cpDir);

            string dstRpf = Path.Combine(assetsDir, "shaders.rpf");
            string dstSh0 = Path.Combine(embDir, "embedded_sh0_w64.bin");
            string dstSh1 = Path.Combine(embDir, "embedded_sh1_w64.bin");
            File.WriteAllText(dstRpf, "OLD_PUBLISHED_SHADERS_RPF_BYTES_0123456789", new UTF8Encoding(false));
            File.WriteAllText(dstSh0, "OLD_PUBLISHED_SH0_BYTES", new UTF8Encoding(false));
            File.WriteAllText(dstSh1, "OLD_PUBLISHED_SH1_BYTES", new UTF8Encoding(false));
            string hashRpfBefore = Sha256File(dstRpf);
            string hashSh0Before = Sha256File(dstSh0);
            string hashSh1Before = Sha256File(dstSh1);

            string tmpRpfMissing = dstRpf + ".pc_tmp"; // intentionally missing
            string tmpSh0 = dstSh0 + ".pc_tmp";
            string tmpSh1 = dstSh1 + ".pc_tmp";
            File.WriteAllText(tmpSh0, "NEW_UNVERIFIED_SH0_MUST_NOT_PUBLISH", new UTF8Encoding(false));
            File.WriteAllText(tmpSh1, "NEW_UNVERIFIED_SH1_MUST_NOT_PUBLISH", new UTF8Encoding(false));
            string step6Done = Path.Combine(cpDir, "step6.done");
            if (File.Exists(step6Done)) File.Delete(step6Done);

            bool threw = false;
            string verifyErrMsg = "";
            int verifyExitCode = 0;
            try {
                LauncherForm.VerifyAndPublishCookedShadersStatic(
                    synthExe,
                    tmpRpfMissing,
                    tmpSh0,
                    tmpSh1,
                    dstRpf,
                    dstSh0,
                    dstSh1,
                    delegate(string verifyArgs) {
                        string so, se;
                        verifyExitCode = RunProcessUsingLauncherPsi(rpf9CookerExe, verifyArgs, workDir, out so, out se);
                        if (verifyExitCode != 0) {
                            throw new InvalidOperationException("verify-shaders failed rc=" + verifyExitCode + ": " + se.Trim());
                        }
                    });
                // Caller would only write step6.done here on success
                File.WriteAllText(step6Done, "v3:s6:should-never-be-written", new UTF8Encoding(false));
            } catch (Exception ex) {
                threw = true;
                verifyErrMsg = ex.Message;
            }
            string hashRpfAfter = Sha256File(dstRpf);
            string hashSh0After = Sha256File(dstSh0);
            string hashSh1After = Sha256File(dstSh1);
            Console.WriteLine("  [1D FAIL_ATOMICITY] threw=" + threw + " rc=" + verifyExitCode
                + " dst_rpf_unchanged=" + (hashRpfBefore == hashRpfAfter)
                + " step6_done_exists=" + File.Exists(step6Done));
            Assert(threw && verifyExitCode == 1 && verifyErrMsg.IndexOf(tmpRpfMissing, StringComparison.OrdinalIgnoreCase) >= 0,
                "issue1_verify_fail_stops_with_exact_missing_tmp_rpf",
                "rc=" + verifyExitCode);
            Assert(hashRpfBefore == hashRpfAfter && hashSh0Before == hashSh0After && hashSh1Before == hashSh1After,
                "issue1_verify_fail_preserves_old_published_artifacts",
                "rpf_sha=" + hashRpfAfter.Substring(0, 12));
            Assert(!File.Exists(step6Done),
                "issue1_verify_fail_does_not_write_step6_done");
        }

        // =========================================================================
        // ISSUE 2 (P1): Step 5 SW wait elimination, signal failure propagation, cancel
        // =========================================================================
        private static bool IsPidAlive(int pid) {
            if (pid <= 0) return false;
            try {
                using (var p = Process.GetProcessById(pid)) {
                    return !p.HasExited;
                }
            } catch {
                return false;
            }
        }

        private static int RunTrackedChildDouble(
            string selfExe,
            string args,
            string workDir,
            object procLock,
            List<IntPtr> activeJobs,
            List<Process> activeChildren,
            Func<bool> isCanceled,
            Action killAll,
            out int childPid,
            ManualResetEventSlim onWaiting = null,
            LauncherForm.Step5SignalState lifecycleState = null,
            Action onAfterWaitBeforeDetach = null)
        {
            childPid = 0;
            if (isCanceled()) throw new OperationCanceledException();

            var psi = LauncherForm.CreateToolStartInfoStatic(selfExe, args, workDir, null, null, null);
            LauncherForm.TrackedProcessRunResult r = LauncherForm.RunTrackedProcessWithLifecycleStatic(
                psi,
                procLock,
                activeJobs,
                activeChildren,
                isCanceled,
                killAll,
                null,
                delegate(string line) {
                    if (line != null && line.StartsWith("@@DOUBLE_WAITING", StringComparison.Ordinal)) {
                        if (onWaiting != null) onWaiting.Set();
                    }
                },
                null,
                lifecycleState,
                onAfterWaitBeforeDetach);
            childPid = r.Pid;
            if (isCanceled()) throw new OperationCanceledException();
            return r.ExitCode;
        }

        private static void TestIssue2Step5Coordination(string workDir) {
            Console.WriteLine("=== [ISSUE 2] Step 5 SW wait elimination, signal publish failure & user cancel ===");
            string selfExe = typeof(LauncherRegressionTests).Assembly.Location;
            string dir = Path.Combine(workDir, "issue2_step5_dag");
            Directory.CreateDirectory(dir);

            // Verify ResolveStep5SwStartFlag contract (preserves hybrid HW+SW, eliminates pure-SW disk wait)
            string dummyFlag = Path.Combine(dir, "bink_sw_go.flag");
            Assert(LauncherForm.ResolveStep5SwStartFlag(2, dummyFlag) == dummyFlag,
                "issue2_hybrid_keeps_sw_start_flag");
            Assert(LauncherForm.ResolveStep5SwStartFlag(0, dummyFlag) == null,
                "issue2_pure_sw_eliminates_sw_start_flag");

            // Verify BuildStep5BinkArgs with ResolveStep5SwStartFlag(0, ...) has NO --sw-start-flag
            string pureSwArgs = LauncherForm.BuildStep5BinkArgs(
                @"X:\src\exe", @"X:\src", @"Y:\out\movies_pc", @"Y:\out\tmp", 4, 0,
                LauncherForm.ResolveStep5SwStartFlag(0, dummyFlag));
            Assert(pureSwArgs.Contains("--hw-encoder off") && pureSwArgs.Contains("--hw-workers 0")
                && !pureSwArgs.Contains("--sw-start-flag"),
                "issue2_pure_sw_args_omit_sw_start_flag");

            // --- Scenario 2A: Normal wake-up on signal-using path (hybrid test double, NO real HW encoder) ---
            {
                string caseDir = Path.Combine(dir, "2a_normal_wake");
                Directory.CreateDirectory(caseDir);
                string flag = Path.Combine(caseDir, "bink_sw_go.flag");
                string outMarker = Path.Combine(caseDir, "double_out.txt");
                string step5Done = Path.Combine(caseDir, "step5.done");
                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int childPid = 0;
                int childExit = -1;
                var waitingEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);
                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var thCpu = new Thread(delegate() {
                    waitingEv.Wait(5000); // wait until child SW threads are genuinely waiting on flag
                    Thread.Sleep(100);
                });
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode hybrid-wait --flag \"{0}\" --workers 3 --out \"{1}\"", flag, outMarker);
                        childExit = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, waitingEv);
                        if (childExit != 0) throw new InvalidOperationException("double exit " + childExit);
                        lock (errLock) { if (firstErr != null) throw new OperationCanceledException(); }
                        if (!canceled) File.WriteAllText(step5Done, "v3:s5:ok", new UTF8Encoding(false));
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });
                thCpu.Start();
                th5.Start();
                LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, flag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null);
                sw.Stop();
                waitingEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [2A NORMAL_WAKE] wall={0}ms child_pid={1} child_rc={2} alive={3} step5_done={4} err={5}",
                    sw.ElapsedMilliseconds, childPid, childExit, IsPidAlive(childPid), File.Exists(step5Done), firstErr == null ? "none" : firstErr.Message));
                Assert(firstErr == null && !canceled && childExit == 0 && !IsPidAlive(childPid)
                    && File.Exists(step5Done) && File.Exists(outMarker) && sw.ElapsedMilliseconds < 10000,
                    "issue2_2a_normal_signal_wakeup",
                    "wall=" + sw.ElapsedMilliseconds + "ms rc=" + childExit);
            }

            // --- Scenario 2B: Pure-SW multi-worker when signal path is blocked by a directory (cannot create flag!) ---
            {
                string caseDir = Path.Combine(dir, "2b_pure_sw_blocked_flag");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag); // obstruct flag path so file creation would fail
                string outMarker = Path.Combine(caseDir, "pure_sw_out.txt");
                string step5Done = Path.Combine(caseDir, "step5.done");
                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int childPid = 0;
                int childExit = -1;
                var cpuDone = new ManualResetEventSlim(false);
                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                string effFlag = LauncherForm.ResolveStep5SwStartFlag(0, blockedFlag); // null!
                var sw = Stopwatch.StartNew();
                var thCpu = new Thread(delegate() { Thread.Sleep(120); });
                var th5 = new Thread(delegate() {
                    try {
                        while (!cpuDone.Wait(50)) {
                            if (canceled) throw new OperationCanceledException();
                        }
                        if (canceled) throw new OperationCanceledException();
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode pure-sw --workers 4 --out \"{0}\"", outMarker);
                        childExit = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, null);
                        if (childExit != 0) throw new InvalidOperationException("double exit " + childExit);
                        if (!canceled) File.WriteAllText(step5Done, "v3:s5:pure-sw-ok", new UTF8Encoding(false));
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });
                thCpu.Start();
                th5.Start();
                LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    effFlag,
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null);
                sw.Stop();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [2B PURE_SW_NO_SIGNAL] wall={0}ms eff_flag={1} child_pid={2} child_rc={3} alive={4} step5_done={5}",
                    sw.ElapsedMilliseconds, effFlag ?? "null", childPid, childExit, IsPidAlive(childPid), File.Exists(step5Done)));
                Assert(effFlag == null && firstErr == null && !canceled && childExit == 0 && !IsPidAlive(childPid)
                    && File.Exists(step5Done) && File.Exists(outMarker) && sw.ElapsedMilliseconds < 10000,
                    "issue2_2b_pure_sw_completes_without_signal_even_when_flag_blocked",
                    "wall=" + sw.ElapsedMilliseconds + "ms rc=" + childExit);
            }

            // --- Scenario 2C: Signal-using path when signal creation fails (both missing parent dir OS error & directory collision) ---
            string[] failKinds = new string[] { "missing_parent_dir", "dir_collision" };
            foreach (string kind in failKinds) {
                string caseDir = Path.Combine(dir, "2c_signal_fail_" + kind);
                Directory.CreateDirectory(caseDir);
                string blockedFlag;
                if (kind == "missing_parent_dir") {
                    blockedFlag = Path.Combine(caseDir, "nonexistent_parent_dir", "bink_sw_go.flag");
                } else {
                    blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                    Directory.CreateDirectory(blockedFlag);
                }
                string outMarker = Path.Combine(caseDir, "never_written.txt");
                string step5Done = Path.Combine(caseDir, "step5.done");
                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int childPid = 0;
                var waitingEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);
                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var thCpu = new Thread(delegate() {
                    waitingEv.Wait(5000); // wait until child process is actively waiting on signal
                });
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode hybrid-wait --flag \"{0}\" --workers 3 --out \"{1}\"", blockedFlag, outMarker);
                        int rc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, waitingEv);
                        if (rc != 0) throw new InvalidOperationException("double exit " + rc);
                        lock (errLock) { if (firstErr != null) throw new OperationCanceledException(); }
                        if (!canceled) File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false));
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });
                thCpu.Start();
                th5.Start();
                LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null);
                sw.Stop();
                waitingEv.Dispose();
                cpuDone.Dispose();

                string errMsg = firstErr != null ? firstErr.Message : "";
                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [2C SIGNAL_FAIL:{0}] wall={1}ms child_pid={2} alive={3} th5_alive={4} step5_done={5} err='{6}'",
                    kind, sw.ElapsedMilliseconds, childPid, IsPidAlive(childPid), th5.IsAlive, File.Exists(step5Done), errMsg));
                Assert(firstErr != null
                    && errMsg.IndexOf("唤醒信号", StringComparison.Ordinal) >= 0
                    && errMsg.IndexOf(blockedFlag, StringComparison.OrdinalIgnoreCase) >= 0
                    && canceled
                    && childPid > 0 && !IsPidAlive(childPid)
                    && !th5.IsAlive
                    && !File.Exists(step5Done)
                    && !File.Exists(outMarker)
                    && sw.ElapsedMilliseconds < 10000,
                    "issue2_2c_signal_fail_" + kind + "_propagates_kills_child_bounded_no_done",
                    "wall=" + sw.ElapsedMilliseconds + "ms pid=" + childPid);
            }

            // --- Scenario 2D: User cancellation while Step 5 child is waiting on signal ---
            {
                string caseDir = Path.Combine(dir, "2d_user_cancel");
                Directory.CreateDirectory(caseDir);
                string flag = Path.Combine(caseDir, "bink_sw_go.flag");
                string outMarker = Path.Combine(caseDir, "never_written.txt");
                string step5Done = Path.Combine(caseDir, "step5.done");
                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int childPid = 0;
                var waitingEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);
                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var thCpu = new Thread(delegate() {
                    while (!canceled) Thread.Sleep(40);
                });
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode cancel-wait --flag \"{0}\" --workers 3 --out \"{1}\"", flag, outMarker);
                        int rc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, waitingEv);
                        if (rc != 0) throw new InvalidOperationException("double exit " + rc);
                        if (!canceled) File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false));
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });
                var thUserCancel = new Thread(delegate() {
                    waitingEv.Wait(5000);
                    Thread.Sleep(80);
                    canceled = true;
                    killAll();
                });
                thCpu.Start();
                th5.Start();
                thUserCancel.Start();
                LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, flag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null);
                thUserCancel.Join();
                sw.Stop();
                waitingEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [2D USER_CANCEL] wall={0}ms child_pid={1} alive={2} th5_alive={3} flag_exists={4} step5_done={5}",
                    sw.ElapsedMilliseconds, childPid, IsPidAlive(childPid), th5.IsAlive, File.Exists(flag), File.Exists(step5Done)));
                Assert(canceled && firstErr == null
                    && childPid > 0 && !IsPidAlive(childPid)
                    && !th5.IsAlive && !thCpu.IsAlive
                    && !File.Exists(flag)
                    && !File.Exists(step5Done)
                    && !File.Exists(outMarker)
                    && sw.ElapsedMilliseconds < 10000,
                    "issue2_2d_user_cancel_kills_waiting_child_bounded_no_done",
                    "wall=" + sw.ElapsedMilliseconds + "ms pid=" + childPid);
            }
        }

        // =========================================================================
        // ISSUE 3 (P1): Step 3 TTPF completeness & per-pack checkpoint consistency
        // =========================================================================
        private static void TestIssue3TtpfCompleteness(string rpf9CookerExe, string realInputsCsv, string workDir) {
            Console.WriteLine("=== [ISSUE 3] Step 3 TTPF completeness & selective resume (3-pack mini fixture, NOT 57-pack full cook) ===");

            // 3.0: Verify real scripts/portable/inputs.csv parses to 57 .ttpf entries including pack/
            var realEntries = LauncherForm.LoadInputsCsvFromFile(realInputsCsv);
            var realTtpfs = LauncherForm.GetExpectedTtpfRelPathsStatic(realEntries);
            int packTtpfCount = 0;
            foreach (string rel in realTtpfs) {
                if (rel.StartsWith("pack/", StringComparison.OrdinalIgnoreCase)) packTtpfCount++;
            }
            Console.WriteLine("  [3.0 REAL_INPUTS_CSV] total_entries=" + realEntries.Count + " ttpf_count=" + realTtpfs.Count + " pack_ttpf_count=" + packTtpfCount);
            Assert(realTtpfs.Count == 57 && packTtpfCount > 0,
                "issue3_real_inputs_csv_has_57_ttpfs_including_pack",
                "total=" + realTtpfs.Count + " pack=" + packTtpfCount);

            // Isolated 3-pack fixture: 2 normal data/ packs + 1 pack/ nested pack
            string dir = Path.Combine(workDir, "issue3_ttpf_fixture");
            string srcDir = Path.Combine(dir, "src");
            string assetsDir = Path.Combine(dir, "assets");
            string cpDir = Path.Combine(dir, "checkpoints");
            Directory.CreateDirectory(srcDir);
            Directory.CreateDirectory(assetsDir);
            Directory.CreateDirectory(cpDir);

            string relA = "data/ttdb/ui/platform.ttpf";
            string relB = "data/ttdb/vfx/ttdb_vfx.ttpf";
            string relP = "pack/core_restofworld001/data/ttdb/ui/ttdb_ui.ttpf";
            var expectedList = new List<string> { relA, relB, relP };

            WriteMinimalValidRawXboxTtpf(Path.Combine(srcDir, relA.Replace('/', '\\')));
            WriteMinimalValidRawXboxTtpf(Path.Combine(srcDir, relB.Replace('/', '\\')));
            WriteMinimalValidRawXboxTtpf(Path.Combine(srcDir, relP.Replace('/', '\\')));

            string fakeExe = Path.Combine(srcDir, "dummy.exe");
            File.WriteAllBytes(fakeExe, new byte[] { 0x4D, 0x5A });
            string token = "v4-pcv2:s3:fixture_inputs:fixture_rpf9";
            string step3DonePath = Path.Combine(cpDir, "step3.done");

            string dstA = Path.Combine(assetsDir, relA.Replace('/', '\\'));
            string dstB = Path.Combine(assetsDir, relB.Replace('/', '\\'));
            string dstP = Path.Combine(assetsDir, relP.Replace('/', '\\'));

            Func<int> runCookAllTtpf = delegate {
                string args = string.Format(CultureInfo.InvariantCulture,
                    "--exe \"{0}\" cook-all-ttpf-v2 \"{1}\" \"{2}\" --level 1 --threads 2 --checkpoint-dir \"{3}\" --checkpoint-token \"{4}\"",
                    fakeExe, srcDir, assetsDir, cpDir, token);
                string so, se;
                int rc = RunProcessUsingLauncherPsi(rpf9CookerExe, args, workDir, out so, out se);
                Console.WriteLine("  [COOK_ALL_TTPF_V2] rc=" + rc + " lines=" + so.Split('\n').Length + (rc != 0 ? (" stderr=" + se.Trim()) : ""));
                return rc;
            };

            // Initial cook of all 3 packs by real rpf9_cooker.exe
            int rcInit = runCookAllTtpf();
            Assert(rcInit == 0, "issue3_initial_cook_3_mini_packs_rc0");
            File.WriteAllText(step3DonePath, token, new UTF8Encoding(false));

            // 3A: All 3 present & valid -> skippable
            string detail;
            Assert(LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3a_all_present_can_skip",
                "detail=" + (detail ?? "ok"));

            // Pin distinct past mtime on all 3 cooked files so we can prove untouched packs are NEVER rewritten
            DateTime pinnedTime = new DateTime(2025, 1, 2, 3, 4, 5, DateTimeKind.Utc);
            Action pinAll = delegate {
                File.SetLastWriteTimeUtc(dstA, pinnedTime);
                File.SetLastWriteTimeUtc(dstB, pinnedTime);
                File.SetLastWriteTimeUtc(dstP, pinnedTime);
            };
            pinAll();

            // 3B: Delete normal pack (data/...) while keeping valid step3.done -> MUST NOT skip; recook ONLY A
            File.Delete(dstA);
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail)
                && detail != null && detail.Contains(relA),
                "issue3_3b_missing_normal_pack_rejected",
                detail);
            Assert(runCookAllTtpf() == 0, "issue3_3b_selective_recook_rc0");
            Assert(File.GetLastWriteTimeUtc(dstA) != pinnedTime
                && File.GetLastWriteTimeUtc(dstB) == pinnedTime
                && File.GetLastWriteTimeUtc(dstP) == pinnedTime
                && LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3b_recooks_only_missing_normal_pack_preserves_others");

            // 3C: Delete pack/ nested pack while keeping valid step3.done -> MUST NOT skip; recook ONLY P
            pinAll();
            File.Delete(dstP);
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail)
                && detail != null && detail.Contains(relP),
                "issue3_3c_missing_pack_subdir_rejected",
                detail);
            // Also stuff an unrelated extra .ttpf file so total .ttpf count is still 3!
            string extraFake = Path.Combine(assetsDir, "data", "ttdb", "extra_fake.ttpf");
            File.Copy(dstA, extraFake, true);
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail)
                && detail != null && detail.Contains(relP),
                "issue3_3c_extra_file_stuffing_same_count_still_rejected",
                detail);
            File.Delete(extraFake);
            Assert(runCookAllTtpf() == 0, "issue3_3c_selective_recook_rc0");
            Assert(File.GetLastWriteTimeUtc(dstP) != pinnedTime
                && File.GetLastWriteTimeUtc(dstA) == pinnedTime
                && File.GetLastWriteTimeUtc(dstB) == pinnedTime
                && LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3c_recooks_only_missing_pack_preserves_others");

            // 3D: Stuff non-TTPF >256B file at dstB while keeping valid step3.done AND valid per-pack marker!
            pinAll();
            File.WriteAllBytes(dstB, new byte[1024]); // 1024B zero stuffing (>256B!)
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail)
                && detail != null && detail.Contains(relB),
                "issue3_3d_non_ttpf_stuffing_rejected_by_launcher",
                detail);
            // Lower layer rpf9_cooker MUST also refuse to skip dstB and recook ONLY dstB!
            Assert(runCookAllTtpf() == 0, "issue3_3d_cooker_does_not_skip_stuffed_file_rc0");
            Assert(File.GetLastWriteTimeUtc(dstB) != pinnedTime
                && File.GetLastWriteTimeUtc(dstA) == pinnedTime
                && File.GetLastWriteTimeUtc(dstP) == pinnedTime
                && LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3d_cooker_recooks_only_stuffed_pack_preserves_others");

            // 3E: Empty 0B pack (dstA) + truncated pack (dstB cut by 64B -> still 448B > 256B with valid RDS5 magic!)
            pinAll();
            byte[] validBBytes = File.ReadAllBytes(dstB);
            File.WriteAllBytes(dstA, new byte[0]); // 0B empty
            byte[] truncB = new byte[validBBytes.Length - 64];
            Array.Copy(validBBytes, truncB, truncB.Length);
            File.WriteAllBytes(dstB, truncB); // 448B truncated (>256B!)
            string badReasonA, badReasonB;
            Assert(!LauncherForm.IsValidCookedTtpfFile(dstA, out badReasonA),
                "issue3_3e_empty_0b_rejected", badReasonA);
            Assert(!LauncherForm.IsValidCookedTtpfFile(dstB, out badReasonB),
                "issue3_3e_truncated_448b_rejected", badReasonB);
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3e_empty_and_truncated_not_complete", detail);
            // Also verify raw unconverted Xbox 0x00 .ttpf is rejected
            string rawReason;
            Assert(!LauncherForm.IsValidCookedTtpfFile(Path.Combine(srcDir, relA.Replace('/', '\\')), out rawReason),
                "issue3_3e_raw_xbox_0x00_rejected", rawReason);
            // Re-run real rpf9_cooker -> MUST recook dstA and dstB, MUST NOT rewrite dstP!
            Assert(runCookAllTtpf() == 0, "issue3_3e_selective_recook_rc0");
            Assert(File.GetLastWriteTimeUtc(dstA) != pinnedTime
                && File.GetLastWriteTimeUtc(dstB) != pinnedTime
                && File.GetLastWriteTimeUtc(dstP) == pinnedTime
                && LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3e_recooks_only_empty_and_truncated_preserves_valid_pack");

            // 3F: Stale per-pack checkpoint token (keep valid step3.done AND valid cooked files!)
            pinAll();
            string markerP = LauncherForm.GetTtpfPackMarkerPath(cpDir, relP);
            File.WriteAllText(markerP, "v3:s3:stale_old_token", new UTF8Encoding(false));
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail)
                && detail != null && detail.Contains(relP),
                "issue3_3f_stale_per_pack_token_rejected", detail);
            // Also verify pre-step3.done write guard refuses when per-pack marker is stale
            Assert(!LauncherForm.CheckStep3OutputsCompleteStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3f_pre_step3_done_guard_blocks_write", detail);
            Assert(runCookAllTtpf() == 0, "issue3_3f_selective_recook_rc0");
            Assert(File.GetLastWriteTimeUtc(dstP) != pinnedTime
                && File.GetLastWriteTimeUtc(dstA) == pinnedTime
                && File.GetLastWriteTimeUtc(dstB) == pinnedTime
                && LauncherForm.IsStep3DoneStatic(expectedList, assetsDir, cpDir, token, out detail),
                "issue3_3f_recooks_only_stale_token_pack_preserves_others");

            // 3G: Empty expected list fails closed
            Assert(!LauncherForm.CheckStep3OutputsCompleteStatic(new List<string>(), assetsDir, cpDir, token, out detail),
                "issue3_3g_empty_expected_list_fails_closed", detail);

            // 3H: 0.1.0 legacy 0x50 -> PC Native v2 (0x52 + G6T2 v2) incremental upgrade test
            string upgDir = Path.Combine(workDir, "issue3_010_to_v2_upgrade");
            string upgAssets = Path.Combine(upgDir, "assets");
            string upgCp = Path.Combine(upgDir, "checkpoints");
            Directory.CreateDirectory(upgAssets);
            Directory.CreateDirectory(upgCp);
            string legacy010Token = "v3:s3:fixture_inputs:fixture_rpf9";
            {
                string soLeg, seLeg;
                string legArgs = string.Format(CultureInfo.InvariantCulture,
                    "--exe \"{0}\" cook-all-ttpf \"{1}\" \"{2}\" --level 1 --threads 2 --checkpoint-dir \"{3}\" --checkpoint-token \"{4}\"",
                    fakeExe, srcDir, upgAssets, upgCp, legacy010Token);
                int rcLeg = RunProcessUsingLauncherPsi(rpf9CookerExe, legArgs, workDir, out soLeg, out seLeg);
                Assert(rcLeg == 0, "issue3_3h_seed_010_legacy_0x50_rc0", seLeg);
            }
            File.WriteAllText(Path.Combine(upgCp, "step3.done"), legacy010Token, new UTF8Encoding(false));
            string upgDstA = Path.Combine(upgAssets, relA.Replace('/', '\\'));
            string legacyReason;
            Assert(!LauncherForm.IsValidCookedTtpfFile(upgDstA, out legacyReason)
                && legacyReason != null && legacyReason.Contains("0x50"),
                "issue3_3h_rejects_010_legacy_0x50_pack", legacyReason);
            Assert(!LauncherForm.IsStep3DoneStatic(expectedList, upgAssets, upgCp, token, out detail),
                "issue3_3h_010_step3_done_invalidated_by_v4_pcv2", detail);
            // Run cook-all-ttpf-v2 -> upgrades all 3 packs in-place from 0x50 -> 0x52 + G6T2 v2!
            {
                string soV2, seV2;
                string v2Args = string.Format(CultureInfo.InvariantCulture,
                    "--exe \"{0}\" cook-all-ttpf-v2 \"{1}\" \"{2}\" --level 1 --threads 2 --checkpoint-dir \"{3}\" --checkpoint-token \"{4}\"",
                    fakeExe, srcDir, upgAssets, upgCp, token);
                int rcV2 = RunProcessUsingLauncherPsi(rpf9CookerExe, v2Args, workDir, out soV2, out seV2);
                Assert(rcV2 == 0, "issue3_3h_upgrade_0x50_to_v2_rc0", seV2);
            }
            File.WriteAllText(Path.Combine(upgCp, "step3.done"), token, new UTF8Encoding(false));
            Assert(LauncherForm.IsStep3DoneStatic(expectedList, upgAssets, upgCp, token, out detail),
                "issue3_3h_upgraded_v2_passes_step3_check", detail);
        }

        // =========================================================================
        // CORE R48 REGRESSION GUARDRAILS (path guard, DLL sync, G6PR, tokens, vendor gate)
        // =========================================================================
        private static void TestCoreLauncherGuardrails(string workDir) {
            Console.WriteLine("=== [CORE] Path guard, DLL sync, G6PR footer, token isolation & vendor gate ===");
            string dir = Path.Combine(workDir, "core_guardrails");
            Directory.CreateDirectory(dir);

            string reason;
            Assert(LauncherForm.IsRiskyOutputLocation(Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory), out reason), "core_risky_desktop");
            Assert(LauncherForm.IsRiskyOutputLocation(@"C:\snap", out reason), "core_risky_system_drive");
            Assert(!LauncherForm.IsRiskyOutputLocation(@"E:\Snap", out reason), "core_safe_non_system_E_drive");
            Assert(LauncherForm.IsPathOverlapping(@"E:\Snap\src", @"E:\Snap\src\out"), "core_overlap_child_rejected");
            Assert(!LauncherForm.IsPathOverlapping(@"E:\Snap\src", @"E:\Snap\src2"), "core_non_overlap_sibling_allowed");

            string pkgRoot = Path.Combine(dir, "pkg_root");
            string pkgAssets = Path.Combine(pkgRoot, "assets");
            string pkgD3d12 = Path.Combine(pkgRoot, "d3d12");
            string dstAssets = Path.Combine(dir, "dst_assets");
            Directory.CreateDirectory(pkgAssets);
            Directory.CreateDirectory(pkgD3d12);
            Directory.CreateDirectory(dstAssets);
            File.WriteAllText(Path.Combine(pkgAssets, "snap_native.dll"), "native_v1");
            File.WriteAllText(Path.Combine(pkgAssets, "snap_platform.dll"), "platform_v1");
            File.WriteAllText(Path.Combine(pkgD3d12, "D3D12Core.dll"), "agility_621_v1");
            int logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(logs == 3 && File.Exists(Path.Combine(dstAssets, "d3d12", "D3D12Core.dll")), "core_dll_sync_initial_copy_with_agility");
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(logs == 0, "core_dll_sync_idempotent");
            // Optional AMD FidelityFX SDK 2.0 DLLs must sync when present and remain idempotent
            File.WriteAllText(Path.Combine(pkgAssets, "amd_fidelityfx_loader_dx12.dll"), "ffx_loader_v2");
            File.WriteAllText(Path.Combine(pkgAssets, "amd_fidelityfx_upscaler_dx12.dll"), "ffx_upscaler_v2");
            File.WriteAllText(Path.Combine(pkgAssets, "amd_fidelityfx_framegeneration_dx12.dll"), "ffx_fg_v2");
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(
                logs == 3 &&
                File.Exists(Path.Combine(dstAssets, "amd_fidelityfx_loader_dx12.dll")) &&
                File.Exists(Path.Combine(dstAssets, "amd_fidelityfx_upscaler_dx12.dll")) &&
                File.Exists(Path.Combine(dstAssets, "amd_fidelityfx_framegeneration_dx12.dll")),
                "core_dll_sync_optional_ffx_sdk2"
            );
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(logs == 0, "core_dll_sync_optional_ffx_sdk2_idempotent");
            // Optional NVIDIA Streamline v2.14.16 DLLs + license notices must sync into assets\streamline\ and remain idempotent
            string pkgStreamline = Path.Combine(pkgAssets, "streamline");
            Directory.CreateDirectory(pkgStreamline);
            File.WriteAllText(Path.Combine(pkgStreamline, "sl.interposer.dll"), "sl_interposer_v21416");
            File.WriteAllText(Path.Combine(pkgStreamline, "nvngx_dlss.dll"), "nvngx_dlss_310");
            File.WriteAllText(Path.Combine(pkgStreamline, "nvngx_dlss.license.txt"), "nv_rtx_license");
            File.WriteAllText(Path.Combine(pkgStreamline, "reflex.license.txt"), "nv_reflex_license");
            File.WriteAllText(Path.Combine(pkgStreamline, "LICENSE_MIT.txt"), "sl_mit_license");
            File.WriteAllText(Path.Combine(pkgStreamline, "3rd-party-licenses.txt"), "sl_3p_notices");
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(
                logs == 6 &&
                File.Exists(Path.Combine(dstAssets, "streamline", "sl.interposer.dll")) &&
                File.Exists(Path.Combine(dstAssets, "streamline", "nvngx_dlss.dll")) &&
                File.Exists(Path.Combine(dstAssets, "streamline", "nvngx_dlss.license.txt")) &&
                File.Exists(Path.Combine(dstAssets, "streamline", "reflex.license.txt")) &&
                File.Exists(Path.Combine(dstAssets, "streamline", "LICENSE_MIT.txt")) &&
                File.Exists(Path.Combine(dstAssets, "streamline", "3rd-party-licenses.txt")),
                "core_dll_sync_optional_streamline"
            );
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, dstAssets, delegate { logs++; });
            Assert(logs == 0, "core_dll_sync_optional_streamline_idempotent");
            // Same-dir output (pkgAssets == dstAssets) must still sync d3d12\D3D12Core.dll into assets\d3d12\
            logs = 0;
            LauncherForm.SyncRuntimeDllsStatic(pkgAssets, pkgAssets, delegate { logs++; });
            Assert(logs == 1 && File.Exists(Path.Combine(pkgAssets, "d3d12", "D3D12Core.dll")), "core_dll_sync_same_dir_agility");
            // Missing d3d12\D3D12Core.dll must throw an explicit error
            string pkgMissingAgility = Path.Combine(dir, "pkg_missing_agility", "assets");
            Directory.CreateDirectory(pkgMissingAgility);
            File.WriteAllText(Path.Combine(pkgMissingAgility, "snap_native.dll"), "native_v1");
            File.WriteAllText(Path.Combine(pkgMissingAgility, "snap_platform.dll"), "platform_v1");
            bool threwMissingAgility = false;
            try {
                LauncherForm.SyncRuntimeDllsStatic(pkgMissingAgility, dstAssets, delegate { });
            } catch (InvalidOperationException ex) {
                threwMissingAgility = ex.Message.Contains(@"d3d12\D3D12Core.dll");
            }
            Assert(threwMissingAgility, "core_dll_sync_missing_agility_throws_clear_error");

            string rawRpf = Path.Combine(dir, "raw.rpf");
            File.WriteAllBytes(rawRpf, new byte[64]);
            Assert(!LauncherForm.HasG6prFooter(rawRpf), "core_g6pr_rejects_raw");
            byte[] g6prBytes = new byte[64];
            Encoding.ASCII.GetBytes("G6PRFT01").CopyTo(g6prBytes, 56);
            string cookedRpf = Path.Combine(dir, "cooked.rpf");
            File.WriteAllBytes(cookedRpf, g6prBytes);
            Assert(LauncherForm.HasG6prFooter(cookedRpf), "core_g6pr_accepts_footer");

            string effV; bool allowHw; int hwW, swW;
            LauncherForm.ResolveBinkHwGate("0x1002", null, 16, out effV, out allowHw, out hwW, out swW);
            Assert(allowHw && hwW == 2 && swW == 2, "core_bink_gate_amd_0x1002_d3d12_hw");
            LauncherForm.ResolveBinkHwGate("0x10de", null, 12, out effV, out allowHw, out hwW, out swW);
            Assert(allowHw && hwW == 2 && swW == 2, "core_bink_gate_nvidia_0x10de_d3d12_hw");
            LauncherForm.ResolveBinkHwGate("0x8086", null, 24, out effV, out allowHw, out hwW, out swW);
            Assert(allowHw && hwW == 2 && swW == 3, "core_bink_gate_intel_0x8086_d3d12_hw_24t");
            LauncherForm.ResolveBinkHwGate("0x10de", null, 6, out effV, out allowHw, out hwW, out swW);
            Assert(allowHw && hwW == 2 && swW == 1, "core_bink_gate_low_core_sw_cap_1");
            LauncherForm.ResolveBinkHwGate("0x1414", null, 16, out effV, out allowHw, out hwW, out swW);
            Assert(!allowHw && hwW == 0 && swW == 2, "core_bink_gate_warp_0x1414_sw_only");
            LauncherForm.ResolveBinkHwGate("0x10de", "off", 16, out effV, out allowHw, out hwW, out swW);
            Assert(!allowHw && hwW == 0 && effV == "off", "core_bink_gate_sim_override_off");

            string hybArgs = LauncherForm.BuildStep5BinkArgs(
                @"X:\src\exe", @"X:\src", @"Y:\out\movies_pc", @"Y:\out\tmp", 4, 2, @"Y:\out\bink_sw_go.flag");
            Assert(hybArgs.Contains("--hw-encoder auto") && hybArgs.Contains("--hw-workers 2")
                && hybArgs.Contains("--sw-below-normal") && hybArgs.Contains("--sw-start-flag"),
                "core_bink_hybrid_args_include_d3d12_auto_and_sw_below_normal");

            string pStep; long pDone, pTotal, pWd, pWt;
            Assert(LauncherForm.TryParseProgressLineStatic("@@PROGRESS step=movies done=12 total=789 work_done=142000 work_total=601518",
                    out pStep, out pDone, out pTotal, out pWd, out pWt)
                && pStep == "movies" && pDone == 12 && pTotal == 789 && pWd == 142000 && pWt == 601518,
                "core_progress_parse_weighted_work_units");
            Assert(LauncherForm.TryParseProgressLineStatic("@@PROGRESS step=rpf done=5 total=10",
                    out pStep, out pDone, out pTotal, out pWd, out pWt)
                && pStep == "rpf" && pDone == 5 && pTotal == 10 && pWd == 0 && pWt == 0,
                "core_progress_parse_legacy_unweighted");

            string s8 = LauncherForm.BuildStep8PsoArgs(@"Y:\a", @"Y:\a\shaders.rpf", @"X:\shaders.rpf", @"X:\exe", @"Y:\emb", 64, @"P:\m.gz", @"Y:\pso_cache_w64_v6.bin", @"Y:\pso.log", 8, true);
            Assert(s8.StartsWith("--prewarm-pso ", StringComparison.Ordinal)
                && s8.Contains("--cooked-shaders-rpf")
                && s8.Contains("--orig-shaders-rpf")
                && s8.Contains("--emb-dir")
                && s8.Contains("pso_cache_w64_v6.bin")
                && !s8.Contains("pso_prewarm_host")
                && !s8.Contains("--no-reexec"),
                "core_step8_pso_v6_real_exe_args");

            string s8sc = LauncherForm.BuildStep8SelfcheckArgs(@"Y:\a", @"Y:\a\shaders.rpf", @"X:\shaders.rpf", @"X:\exe", @"Y:\emb", 32, @"P:\m.gz", @"Y:\pso_cache_w32_v6.bin", @"Y:\pso_selfcheck_standalone.log", 40);
            Assert(s8sc.StartsWith("--prewarm-selfcheck ", StringComparison.Ordinal)
                && s8sc.Contains("--selfcheck-samples 40")
                && s8sc.Contains("pso_selfcheck_standalone.log")
                && !s8sc.Contains("--fresh"),
                "core_step8_standalone_selfcheck_args");

            const ulong GiB = 1024UL * 1024UL * 1024UL;
            Assert(LauncherForm.ComputePsoThreadsStatic(12, 5UL * GiB) == 2
                && LauncherForm.ComputePsoThreadsStatic(12, 8UL * GiB) == 4
                && LauncherForm.ComputePsoThreadsStatic(12, 12UL * GiB) == 6
                && LauncherForm.ComputePsoThreadsStatic(12, 20UL * GiB) == 12
                && LauncherForm.ComputePsoThreadsStatic(12, 0UL) == 6,
                "core_step8_ram_adaptive_pso_threads");

            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.AgilityOnlyRebuildRpf9CookerSha256)
                    == LauncherForm.LegacyByteIdenticalRpf9CookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.PcUiPrefabs0019Rpf9CookerSha256)
                    == LauncherForm.Legacy0018Rpf9CookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.InputIconsV2010Rpf9CookerSha256)
                    == LauncherForm.Legacy0018Rpf9CookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.PcNativeV2Rpf9CookerSha256)
                    == LauncherForm.Legacy0018Rpf9CookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", "OTHER_SHA") == "OTHER_SHA"
                && LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.AgilityOnlyRebuildRpf9CookerSha256)
                    == LauncherForm.AgilityOnlyRebuildRpf9CookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.D3d12HwRebuildBinkCookerSha256)
                    == LauncherForm.LegacyByteIdenticalBinkCookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Rebuild010BinkCookerSha256)
                    == LauncherForm.LegacyByteIdenticalBinkCookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Rebuild011BinkCookerSha256)
                    == LauncherForm.LegacyByteIdenticalBinkCookerSha256
                && LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", "OTHER_BINK_SHA") == "OTHER_BINK_SHA",
                "core_rpf9_and_bink_token_equivalence");

            // 0.1.0 -> PC Native v2 (0.1.1) incremental upgrade guard: Step 2/4/5 tokens MUST stay identical
            // (zero 250 GB RPF9 / 45 GB G6RG / 789-movie re-cook) while Step 3 cleanly switches v3:s3 -> v4-pcv2:s3!
            string canon010 = LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.InputIconsV2010Rpf9CookerSha256);
            string canonV2 = LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.PcNativeV2Rpf9CookerSha256);
            string canonB010 = LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Rebuild010BinkCookerSha256);
            string canonB011 = LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Rebuild011BinkCookerSha256);
            string tok2_010_u = LauncherForm.ComputeStepTokenStatic(2, "in", 64, canon010, canonB010, "s1", "d", "p0", "", "man", "cpu", "", "", "", "", "");
            string tok2_v2_u = LauncherForm.ComputeStepTokenStatic(2, "in", 64, canonV2, canonB011, "s1", "d", "p1", "", "man", "cpu", "", "", "", "", "");
            string tok4_010_u = LauncherForm.ComputeStepTokenStatic(4, "in", 64, canon010, canonB010, "s1", "d", "p0", "", "man", "cpu", "", "", "", "", "");
            string tok4_v2_u = LauncherForm.ComputeStepTokenStatic(4, "in", 64, canonV2, canonB011, "s1", "d", "p1", "", "man", "cpu", "", "", "", "", "");
            string tok5_010_u = LauncherForm.ComputeStepTokenStatic(5, "in", 64, canon010, canonB010, "s1", "d", "p0", "", "man", "cpu", "", "", "", "", "");
            string tok5_v2_u = LauncherForm.ComputeStepTokenStatic(5, "in", 64, canonV2, canonB011, "s1", "d", "p1", "", "man", "cpu", "", "", "", "", "");
            string tok3_v2_u = LauncherForm.ComputeStepTokenStatic(3, "in", 64, canonV2, canonB011, "s1", "d", "p1", "", "man", "cpu", "", "", "", "", "");
            Assert(tok2_010_u == tok2_v2_u
                && tok4_010_u == tok4_v2_u
                && tok5_010_u == tok5_v2_u
                && tok3_v2_u.StartsWith("v4-pcv2:s3:", StringComparison.Ordinal),
                "core_010_to_v2_skips_step2_step4_and_invalidates_only_step3");

            // 0.1.0 incremental upgrade guard: 0.0.19 -> 0.1.0 Step 2/3/4/5 tokens MUST remain identical
            // (zero 250 GB / 789-movie re-cook) while Step 6 cleanly invalidates on shader_compiler or HLSL src override.
            string tok2_019 = LauncherForm.ComputeStepTokenStatic(2, "in", 64,
                LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.PcUiPrefabs0019Rpf9CookerSha256),
                "b", "s0", "d", "p", "", "man", "cpu", "", "", "", "", "");
            string tok2_010 = LauncherForm.ComputeStepTokenStatic(2, "in", 64,
                LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.InputIconsV2010Rpf9CookerSha256),
                "b", "s1", "d", "p", "", "man", "cpu", "", "", "", "", "");
            string tok6_noSrc = LauncherForm.ComputeStepTokenStatic(6, "in", 64, "r", "b", "s1", "d", "p", "", "man", "cpu", "", "", "", "", "", "");
            string tok6_srcA = LauncherForm.ComputeStepTokenStatic(6, "in", 64, "r", "b", "s1", "d", "p", "", "man", "cpu", "", "", "", "", "", "SRC_A");
            string tok6_srcB = LauncherForm.ComputeStepTokenStatic(6, "in", 64, "r", "b", "s1", "d", "p", "", "man", "cpu", "", "", "", "", "", "SRC_B");
            string s6SrcArgs = LauncherForm.BuildStep6ShaderSrcCompilerArgs(@"P:\tools\shaders_src\manifest.toml", @"Y:\tmp\ora.pak", 32, @"P:\tools", @"Y:\tmp\cache", @"Y:\tmp\src.pak");
            string s6CookOvr = LauncherForm.BuildStep6CookShadersArgs(@"X:\exe", @"X:\sh.rpf", @"Y:\ora.pak", @"Y:\src.pak", @"P:\m.gz", @"Y:\out.rpf", @"Y:\sh0", @"Y:\sh1");
            Assert(tok2_019 == tok2_010
                && tok6_noSrc != tok6_srcA && tok6_srcA != tok6_srcB && tok6_srcA.Contains(":src:SRC_A")
                && s6SrcArgs.Contains("--oracle-pak") && s6SrcArgs.Contains("--wave 32") && s6SrcArgs.Contains("--out-pak")
                && s6CookOvr.Contains("--override-pak"),
                "core_010_incremental_step2_skip_and_step6_src_override");

            // 0.1.0 EnsureInputIconsV2CookedStatic: simulates 0.0.19 v1 data.rpf -> upgrades in-place to v2 + refreshes signatures,
            // and skips cleanly on second pass when verify-input-icons returns 0.
            string iconsUpgradeDir = Path.Combine(dir, "icons_v2_upgrade");
            Directory.CreateDirectory(iconsUpgradeDir);
            string fakeDataRpf = Path.Combine(iconsUpgradeDir, "data.rpf");
            File.WriteAllText(fakeDataRpf, "V1_DATA_RPF", new UTF8Encoding(false));
            var iconCalls = new List<string>();
            bool didUpgrade1 = LauncherForm.EnsureInputIconsV2CookedStatic(
                @"X:\exe",
                fakeDataRpf,
                iconsUpgradeDir,
                delegate(string vArgs) {
                    Assert(vArgs.Contains("verify-input-icons"), "icons_v2_verify_arg");
                    return 1; // simulate 0.0.19 v1 data.rpf missing Key_LAlt
                },
                delegate(string label, string tArgs) {
                    iconCalls.Add(label);
                    if (label == "rpf9_cooker:cook-input-icons") {
                        File.WriteAllText(fakeDataRpf + ".input_icons_v2_tmp", "V2_DATA_RPF", new UTF8Encoding(false));
                    } else if (label == "build-signature-manifest:input-icons-v2") {
                        File.WriteAllText(Path.Combine(iconsUpgradeDir, "pc_rpf9_signatures.tsv"), "data.rpf@0x1e1aa000\tv2sig\n", new UTF8Encoding(false));
                    }
                },
                null);
            bool didUpgrade2 = LauncherForm.EnsureInputIconsV2CookedStatic(
                @"X:\exe",
                fakeDataRpf,
                iconsUpgradeDir,
                delegate(string vArgs) { return 0; }, // already v2
                delegate(string label, string tArgs) { iconCalls.Add("UNEXPECTED:" + label); },
                null);
            Assert(didUpgrade1 && !didUpgrade2
                && File.ReadAllText(fakeDataRpf) == "V2_DATA_RPF"
                && File.Exists(Path.Combine(iconsUpgradeDir, "pc_rpf9_signatures.tsv"))
                && iconCalls.Count == 3
                && iconCalls[0] == "rpf9_cooker:cook-input-icons"
                && iconCalls[1] == "rpf9_cooker:verify-input-icons"
                && iconCalls[2] == "build-signature-manifest:input-icons-v2",
                "core_010_ensure_input_icons_v2_inplace_upgrade_and_idempotency");

            var prewarmEnv = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            var gameEnv = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { prewarmEnv[k] = v; }, @"Y:\a", @"Y:\b", true, "1920x1080", 0.07, false, @"Y:\sess");
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { gameEnv[k] = v; }, @"Y:\a", @"Y:\b", false, "1920x1080", 0.07, false, @"Y:\sess");
            foreach (string sharedKey in new[] { "GTA6_ASSETS_DIR", "GTA6_BUILD_DIR", "GTA6_D3D12_DEBUG", "GTA6_CRASH_LOG", "GTA6_MINIDUMP", "GTA6_DRED", "GTA6_DIAG_HANG", "GTA6_DIAG_SYNC_RING", "GTA6_TDR_WAIT_MS", "GTA6_LOG_PSO_COMPILE" }) {
                Assert(prewarmEnv.ContainsKey(sharedKey) && gameEnv.ContainsKey(sharedKey) && prewarmEnv[sharedKey] == gameEnv[sharedKey],
                    "core_step8_diag_env_parity_" + sharedKey);
            }
            Assert(prewarmEnv["GTA6_NO_MODS"] == "1" && prewarmEnv["VISE_XINPUT_NO_BOOTSTRAP"] == "1"
                && prewarmEnv["GTA6_USER_MARK"] == "0" && prewarmEnv["GTA6_STUTTER_LOG"] == "0" && prewarmEnv["GTA6_RECORD_PSO_MANIFEST"] == "0"
                && !prewarmEnv.ContainsKey("GTA6_USER_MARK_DIR") && !prewarmEnv.ContainsKey("GTA6_DISPLAY_MODE"),
                "core_step8_prewarm_env_isolated");
            Assert(gameEnv["GTA6_USER_MARK"] == "1" && gameEnv["GTA6_USER_MARK_DIR"] == @"Y:\sess" && gameEnv["GTA6_STUTTER_LOG"] == "1"
                && !gameEnv.ContainsKey("GTA6_NO_MODS") && !gameEnv.ContainsKey("VISE_XINPUT_NO_BOOTSTRAP"),
                "core_step8_game_env_full");

            string tok8a = LauncherForm.ComputeStepTokenStatic(8, "in", 32, "r", "b", "s", "d", "p", "coreA", "man", "cpu", "10de:2783", "0020", "sh", "e0", "e1");
            string tok8b = LauncherForm.ComputeStepTokenStatic(8, "in", 32, "r", "b", "s", "d", "p", "coreB", "man", "cpu", "10de:2783", "0020", "sh", "e0", "e1");
            Assert(tok8a.StartsWith("v5-ingame:s8:", StringComparison.Ordinal) && tok8a != tok8b,
                "core_step8_token_v5_ingame_and_agility_bound");

            string fbDir = Path.Combine(dir, "fb_prewarm_logs");
            Directory.CreateDirectory(fbDir);
            File.WriteAllText(Path.Combine(fbDir, "launcher.log"), "launcher\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "snap_native_prewarm.log"), "prewarm native\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "snap_native_selfcheck.log"), "selfcheck native\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "pso_prewarm.log"), "PREWARM v6 DONE\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "pso_selfcheck_standalone.log"), "PREWARM_SELFCHECK_VERDICT mode=standalone verdict=PASS_FAST\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "env_snapshot_prewarm-20261222-235959-1234.txt"), "Mode : prewarm\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fbDir, "env_snapshot_selfcheck-20261222-235959-5678.txt"), "Mode : prewarm-selfcheck\n", new UTF8Encoding(false));
            string fbZip = Path.Combine(dir, "fb_prewarm_test.zip");
            int fbCount = LauncherForm.ExportFeedbackZipFiles(fbDir, fbZip, false, null, null);
            Assert(fbCount == 7 && File.Exists(fbZip), "core_step8_feedback_packs_prewarm_logs_count");
            using (var za = ZipFile.OpenRead(fbZip)) {
                Assert(za.GetEntry("snap_native_prewarm.log") != null
                    && za.GetEntry("snap_native_selfcheck.log") != null
                    && za.GetEntry("pso_prewarm.log") != null
                    && za.GetEntry("pso_selfcheck_standalone.log") != null
                    && za.GetEntry("env_snapshot_prewarm-20261222-235959-1234.txt") != null
                    && za.GetEntry("env_snapshot_selfcheck-20261222-235959-5678.txt") != null,
                    "core_step8_feedback_packs_prewarm_log_entries");
            }

            // Verify feedback zip automatically packs F9 gpu_pass_top.txt, frame.png, clip.mp4,
            // and auto_lowfps_*.txt while honoring the 80 MiB media budget.
            string fbMediaDir = Path.Combine(dir, "fb_media_marks");
            string sessDir = Path.Combine(fbMediaDir, "playtests", "session_20261223_160000");
            string m1Dir = Path.Combine(sessDir, "mark_001_t10.0s_f100");
            string m2Dir = Path.Combine(sessDir, "mark_002_t20.0s_f200");
            Directory.CreateDirectory(m1Dir);
            Directory.CreateDirectory(m2Dir);
            File.WriteAllText(Path.Combine(fbMediaDir, "launcher.log"), "ok\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(sessDir, "auto_lowfps_01_t45s_gpu_pass_top.txt"), "AUTO_LOW_FPS\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(m1Dir, "mark.json"), "{}\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(m1Dir, "gpu_pass_top.txt"), "PASS TOP 1\n", new UTF8Encoding(false));
            File.WriteAllBytes(Path.Combine(m1Dir, "frame.png"), new byte[1024]);
            File.WriteAllBytes(Path.Combine(m1Dir, "clip.mp4"), new byte[4096]);
            File.WriteAllText(Path.Combine(m2Dir, "mark.json"), "{}\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(m2Dir, "gpu_pass_top.txt"), "PASS TOP 2\n", new UTF8Encoding(false));
            File.WriteAllBytes(Path.Combine(m2Dir, "frame.png"), new byte[2048]);
            File.WriteAllBytes(Path.Combine(m2Dir, "clip.mp4"), new byte[8192]);
            Directory.SetLastWriteTimeUtc(m1Dir, new DateTime(2026, 12, 23, 16, 1, 0, DateTimeKind.Utc));
            Directory.SetLastWriteTimeUtc(m2Dir, new DateTime(2026, 12, 23, 16, 2, 0, DateTimeKind.Utc));
            string fbMediaZip = Path.Combine(dir, "fb_media_test.zip");
            int fbMediaCount = LauncherForm.ExportFeedbackZipFiles(fbMediaDir, fbMediaZip, false, null, null);
            Assert(fbMediaCount == 10 && File.Exists(fbMediaZip),
                "core_feedback_packs_f9_media_and_pass_top_count",
                "count=" + fbMediaCount);
            using (var za = ZipFile.OpenRead(fbMediaZip)) {
                Assert(za.GetEntry("marks/session_20261223_160000/auto_lowfps_01_t45s_gpu_pass_top.txt") != null
                    && za.GetEntry("marks/session_20261223_160000/mark_002_t20.0s_f200/gpu_pass_top.txt") != null
                    && za.GetEntry("marks/session_20261223_160000/mark_002_t20.0s_f200/frame.png") != null
                    && za.GetEntry("marks/session_20261223_160000/mark_002_t20.0s_f200/clip.mp4") != null
                    && za.GetEntry("marks/session_20261223_160000/mark_001_t10.0s_f100/frame.png") != null
                    && za.GetEntry("marks/session_20261223_160000/mark_001_t10.0s_f100/clip.mp4") != null,
                    "core_feedback_packs_f9_media_and_pass_top_entries");
            }

            string oomMsg = LauncherForm.FormatGameExitErrorStatic(unchecked((int)0xDEAD0001u));
            Assert(oomMsg.Contains("0xDEAD0001") && oomMsg.Contains("页面文件") && oomMsg.Contains("自动管理"),
                "core_exit_0xdead0001_actionable_pagefile_guidance");
            string otherMsg = LauncherForm.FormatGameExitErrorStatic(unchecked((int)0xC0000005u));
            Assert(otherMsg.Contains("0xC0000005") && !otherMsg.Contains("页面文件"),
                "core_exit_other_code_generic_message");
        }

        private static string outcomeOrTag(string msg) {
            if (string.IsNullOrEmpty(msg)) return "empty";
            if (msg.Contains("退出码 0 结束")) return "skip_exited_rc0";
            if (msg.Contains("已非零退出")) return "skip_exited_nonzero";
            if (msg.Contains("已唤醒")) return "published";
            if (msg.Contains("发布失败")) return "publish_failed";
            return msg;
        }

        // =========================================================================
        // R50/R51 DETERMINISTIC COORDINATION REGRESSIONS: Step 5 process lifecycle vs wake-signal
        // Zero fixed-sleep luck: all orderings are enforced by ManualResetEventSlim barriers.
        // =========================================================================
        private static void TestR50Step5EarlySuccessAndInterleaving(string workDir) {
            Console.WriteLine("=== [R50] Step 5 early-success, finalizing window & adjacent interleavings ===");
            string selfExe = typeof(LauncherRegressionTests).Assembly.Location;
            string dir = Path.Combine(workDir, "r50_step5_coordination");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            // --- R50-A: Video exits 0, writes step5.done, th5 terminates BEFORE CPU lane finishes; flag path is a directory ---
            {
                string caseDir = Path.Combine(dir, "50a_video_exited_before_cpu");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");
                string outMarker = Path.Combine(caseDir, "immediate_ok.txt");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int publishCalls = 0;
                int childPid = 0;
                int childRc = -1;
                var gate = new VerifiedGate();
                gate.MarkAllDone();
                var signalState = new LauncherForm.Step5SignalState();
                var cpuDone = new ManualResetEventSlim(false);
                var th5FinishedEv = new ManualResetEventSlim(false);

                Action killAll = delegate {
                    cancelCalled = true;
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode immediate-ok --out \"{0}\"", outMarker);
                        childRc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, null, signalState);
                        if (childRc != 0) throw new InvalidOperationException("double rc=" + childRc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) {
                            throw new OperationCanceledException();
                        }
                        gate.WaitForAll(delegate { return canceled; });
                        if (!LauncherForm.TryFinalizeStep5CheckpointStatic(
                            signalState,
                            delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:ok-50a", new UTF8Encoding(false)); })) {
                            throw new OperationCanceledException();
                        }
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    } finally {
                        th5FinishedEv.Set();
                    }
                });

                var thCpu = new Thread(delegate() {
                    th5FinishedEv.Wait(5000);
                    // Wait until th5 OS thread genuinely exited so video_alive_before == False
                    th5.Join(5000);
                });

                th5.Start();
                thCpu.Start();
                thCpu.Join();
                bool videoAliveBefore = th5.IsAlive;

                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread>(),
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });

                bool nextStepAllowed = (firstErr == null && !canceled);
                sw.Stop();
                cpuDone.Dispose();
                th5FinishedEv.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50A VIDEO_EXITED_EARLY] wall={0}ms video_alive_before={1} outcome={2} publish_calls={3} cancel_called={4} child_pid={5} child_rc={6} alive={7} step5_done={8} next_ok={9} err={10}",
                    sw.ElapsedMilliseconds, videoAliveBefore, outcome, publishCalls, cancelCalled,
                    childPid, childRc, IsPidAlive(childPid), File.Exists(step5Done), nextStepAllowed,
                    firstErr == null ? "none" : firstErr.Message));

                Assert(!videoAliveBefore
                    && outcome == LauncherForm.Step5WakeOutcome.SkippedToolAlreadySucceeded
                    && publishCalls == 0
                    && firstErr == null && !canceled && !cancelCalled
                    && childRc == 0 && !IsPidAlive(childPid)
                    && File.Exists(step5Done) && File.ReadAllText(step5Done, Encoding.UTF8) == "v3:s5:ok-50a"
                    && nextStepAllowed,
                    "r50_50a_video_exited_early_skips_obstructed_signal_preserves_done",
                    "wall=" + sw.ElapsedMilliseconds + "ms outcome=" + outcome);
            }

            // --- R50-B: Tool returned 0 & marked succeeded, th5 STILL ALIVE finalizing (waiting gate/checkpoint); flag path is a directory ---
            {
                string caseDir = Path.Combine(dir, "50b_tool_done_th5_finalizing");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");
                string outMarker = Path.Combine(caseDir, "immediate_ok.txt");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int publishCalls = 0;
                int childPid = 0;
                int childRc = -1;
                bool th5AliveAtDecision = false;
                var gate = new VerifiedGate();
                var signalState = new LauncherForm.Step5SignalState();
                var cpuDone = new ManualResetEventSlim(false);
                var toolMarkedEv = new ManualResetEventSlim(false);
                var allowFinalizeEv = new ManualResetEventSlim(false);

                Action killAll = delegate {
                    cancelCalled = true;
                    allowFinalizeEv.Set();
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode immediate-ok --out \"{0}\"", outMarker);
                        childRc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, null, signalState);
                        if (childRc != 0) throw new InvalidOperationException("double rc=" + childRc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) {
                            throw new OperationCanceledException();
                        }
                        toolMarkedEv.Set();
                        // Stay deterministically alive inside finalization until Coordinator completes wake decision
                        allowFinalizeEv.Wait(5000);
                        gate.WaitForAll(delegate { return canceled; });
                        if (!LauncherForm.TryFinalizeStep5CheckpointStatic(
                            signalState,
                            delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:ok-50b", new UTF8Encoding(false)); })) {
                            throw new OperationCanceledException();
                        }
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });

                var thCpu = new Thread(delegate() {
                    toolMarkedEv.Wait(5000);
                    gate.MarkAllDone();
                });

                th5.Start();
                thCpu.Start();

                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    delegate(string msg) {
                        if (msg != null && msg.Contains("无需再发布")) {
                            th5AliveAtDecision = th5.IsAlive;
                            allowFinalizeEv.Set();
                        }
                    },
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });

                bool nextStepAllowed = (firstErr == null && !canceled);
                sw.Stop();
                cpuDone.Dispose();
                toolMarkedEv.Dispose();
                allowFinalizeEv.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50B TOOL_DONE_FINALIZING] wall={0}ms th5_alive_at_decision={1} outcome={2} publish_calls={3} cancel_called={4} th5_alive_after={5} step5_done={6} next_ok={7}",
                    sw.ElapsedMilliseconds, th5AliveAtDecision, outcome, publishCalls, cancelCalled,
                    th5.IsAlive, File.Exists(step5Done), nextStepAllowed));

                Assert(th5AliveAtDecision
                    && outcome == LauncherForm.Step5WakeOutcome.SkippedToolAlreadySucceeded
                    && publishCalls == 0
                    && firstErr == null && !canceled && !cancelCalled
                    && !th5.IsAlive && !IsPidAlive(childPid)
                    && File.Exists(step5Done) && File.ReadAllText(step5Done, Encoding.UTF8) == "v3:s5:ok-50b"
                    && nextStepAllowed,
                    "r50_50b_tool_done_while_th5_still_finalizing_skips_signal_and_persists_done",
                    "wall=" + sw.ElapsedMilliseconds + "ms th5_alive_at_decision=" + th5AliveAtDecision);
            }

            // --- R50-C1: Adjacent interleaving #1 — tool marks succeeded immediately before Coordinator enters wake decision ---
            {
                string caseDir = Path.Combine(dir, "50c1_interleave_tool_wins");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int publishCalls = 0;
                int childPid = 0;
                var signalState = new LauncherForm.Step5SignalState();
                var cpuDone = new ManualResetEventSlim(false);
                var childExitedEv = new ManualResetEventSlim(false);
                var allowMarkEv = new ManualResetEventSlim(false);
                var markedEv = new ManualResetEventSlim(false);

                Action killAll = delegate {
                    cancelCalled = true;
                    allowMarkEv.Set();
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        int rc = RunTrackedChildDouble(selfExe, "--step5-worker-double --mode immediate-ok", caseDir,
                            procLock, activeJobs, activeChildren, delegate { return canceled; }, killAll, out childPid, null, signalState);
                        if (rc != 0) throw new InvalidOperationException("rc=" + rc);
                        childExitedEv.Set();
                        allowMarkEv.Wait(5000);
                        bool ok = signalState.TryMarkToolSucceeded(delegate { return canceled; });
                        markedEv.Set();
                        if (!ok) throw new OperationCanceledException();
                        if (!LauncherForm.TryFinalizeStep5CheckpointStatic(
                            signalState,
                            delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:ok-50c1", new UTF8Encoding(false)); })) {
                            throw new OperationCanceledException();
                        }
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });

                var thCpu = new Thread(delegate() {
                    childExitedEv.Wait(5000);
                    allowMarkEv.Set();
                    markedEv.Wait(5000);
                });

                th5.Start();
                thCpu.Start();

                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });
                sw.Stop();
                cpuDone.Dispose();
                childExitedEv.Dispose();
                allowMarkEv.Dispose();
                markedEv.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50C1 INTERLEAVE_TOOL_WINS] wall={0}ms outcome={1} publish_calls={2} cancel_called={3} step5_done={4} err={5}",
                    sw.ElapsedMilliseconds, outcome, publishCalls, cancelCalled, File.Exists(step5Done),
                    firstErr == null ? "none" : firstErr.Message));
                Assert(outcome == LauncherForm.Step5WakeOutcome.SkippedToolAlreadySucceeded
                    && publishCalls == 0 && firstErr == null && !canceled && !cancelCalled
                    && File.Exists(step5Done) && !th5.IsAlive,
                    "r50_50c1_adjacent_interleave_tool_wins_consistent_success",
                    "wall=" + sw.ElapsedMilliseconds + "ms");
            }

            // --- R51 CORRECTED 50C2a & 50C2b: Real child already exited rc=0, success registration DELAYED ---
            // Tests BOTH real post-exit windows using production RunTrackedProcessWithLifecycleStatic + Step5SignalState:
            //   50C2a: paused AFTER proc.WaitForExit() and BEFORE DetachAndCaptureProcessExit / proc.Dispose() (stats/logging window)
            //   50C2b: paused AFTER DetachAndCaptureProcessExit / proc.Dispose() and BEFORE TryMarkToolSucceeded (SetProgress/return window)
            // NEVER waits on publishAction (correct implementation MUST NOT call publish); any event wait timeout FAILS the test.
            string[] delayWindows = new string[] { "before_detach_live_handle", "after_detach_disposed_handle" };
            foreach (string window in delayWindows) {
                string caseDir = Path.Combine(dir, "50c2_" + window);
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int publishCalls = 0;
                int childPid = 0;
                int childRc = -1;
                bool markResult = false;
                bool waitTimedOut = false;
                var gate = new VerifiedGate();
                var signalState = new LauncherForm.Step5SignalState();
                var cpuDone = new ManualResetEventSlim(false);
                var childExitedEv = new ManualResetEventSlim(false);
                var afterCoordEv = new ManualResetEventSlim(false);
                var order = new List<string>();
                var orderLock = new object();
                Action<string> recOrder = delegate(string ev) { lock (orderLock) { order.Add(ev); } };

                Action killAll = delegate {
                    cancelCalled = true;
                    afterCoordEv.Set();
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                Action pauseBeforeDetach = null;
                if (window == "before_detach_live_handle") {
                    pauseBeforeDetach = delegate {
                        recOrder("1:child_exited_rc0_before_detach");
                        childExitedEv.Set();
                        if (!afterCoordEv.Wait(5000)) {
                            waitTimedOut = true;
                            throw new TimeoutException("50C2a timed out waiting for coordinator skip decision");
                        }
                    };
                }

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        childRc = RunTrackedChildDouble(selfExe, "--step5-worker-double --mode immediate-ok", caseDir,
                            procLock, activeJobs, activeChildren, delegate { return canceled; }, killAll, out childPid,
                            null, signalState, pauseBeforeDetach);
                        if (childRc != 0) throw new InvalidOperationException("rc=" + childRc);
                        if (window == "after_detach_disposed_handle") {
                            recOrder("1:child_exited_and_disposed_rc0");
                            childExitedEv.Set();
                            if (!afterCoordEv.Wait(5000)) {
                                waitTimedOut = true;
                                throw new TimeoutException("50C2b timed out waiting for coordinator skip decision");
                            }
                        }
                        markResult = signalState.TryMarkToolSucceeded(delegate { return canceled; });
                        recOrder("3:try_mark_ok=" + markResult);
                        if (!markResult) throw new OperationCanceledException();
                        gate.WaitForAll(delegate { return canceled; });
                        if (!LauncherForm.TryFinalizeStep5CheckpointStatic(
                            signalState,
                            delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate {
                                File.WriteAllText(step5Done, "v3:s5:ok-" + window, new UTF8Encoding(false));
                                recOrder("4:step5_done_written");
                            })) {
                            throw new OperationCanceledException();
                        }
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });

                var thCpu = new Thread(delegate() {
                    if (!childExitedEv.Wait(5000)) {
                        waitTimedOut = true;
                        throw new TimeoutException("50C2 thCpu timed out waiting for childExitedEv");
                    }
                    gate.MarkAllDone();
                });

                th5.Start();
                thCpu.Start();

                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    delegate(string msg) {
                        recOrder("2:coord_decision:" + outcomeOrTag(msg));
                        afterCoordEv.Set();
                    },
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        recOrder("2:UNEXPECTED_PUBLISH_CALLED");
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });

                bool nextStepAllowed = (firstErr == null && !canceled);
                sw.Stop();
                cpuDone.Dispose();
                childExitedEv.Dispose();
                afterCoordEv.Dispose();

                string orderStr = string.Join(" -> ", order.ToArray());
                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50C2:{0}] wall={1}ms child_pid={2} child_rc={3} outcome={4} publish_calls={5} mark_ok={6} cancel_called={7} step5_done={8} next_ok={9} timeout={10} err={11} order=[{12}]",
                    window, sw.ElapsedMilliseconds, childPid, childRc, outcome, publishCalls, markResult,
                    cancelCalled, File.Exists(step5Done), nextStepAllowed, waitTimedOut,
                    firstErr == null ? "none" : firstErr.Message, orderStr));
                Assert(!waitTimedOut
                    && childRc == 0
                    && outcome == LauncherForm.Step5WakeOutcome.SkippedProcessExitedZero
                    && publishCalls == 0
                    && markResult
                    && firstErr == null && !canceled && !cancelCalled
                    && File.Exists(step5Done) && File.ReadAllText(step5Done, Encoding.UTF8) == "v3:s5:ok-" + window
                    && nextStepAllowed
                    && !th5.IsAlive && !IsPidAlive(childPid)
                    && order.Count == 4 && order[0].StartsWith("1:") && order[1].StartsWith("2:") && order[2] == "3:try_mark_ok=True" && order[3] == "4:step5_done_written",
                    "r51_50c2_" + window + "_exited_rc0_skips_publish_and_persists_done",
                    "wall=" + sw.ElapsedMilliseconds + "ms outcome=" + outcome);
            }

            // --- R51 50C3: Real child exited NON-ZERO (rc=7), error registration DELAYED -> must NOT publish/overwrite real error ---
            {
                string caseDir = Path.Combine(dir, "50c3_delayed_nonzero_exit");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int publishCalls = 0;
                int childPid = 0;
                int childRc = -1;
                bool waitTimedOut = false;
                var signalState = new LauncherForm.Step5SignalState();
                var cpuDone = new ManualResetEventSlim(false);
                var childExitedEv = new ManualResetEventSlim(false);
                var afterCoordEv = new ManualResetEventSlim(false);
                var order = new List<string>();
                var orderLock = new object();
                Action<string> recOrder = delegate(string ev) { lock (orderLock) { order.Add(ev); } };

                Action killAll = delegate {
                    cancelCalled = true;
                    afterCoordEv.Set();
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        childRc = RunTrackedChildDouble(selfExe, "--step5-worker-double --mode fail-fast", caseDir,
                            procLock, activeJobs, activeChildren, delegate { return canceled; }, killAll, out childPid,
                            null, signalState, delegate {
                                recOrder("1:child_exited_rc7_before_detach");
                                childExitedEv.Set();
                                if (!afterCoordEv.Wait(5000)) {
                                    waitTimedOut = true;
                                    throw new TimeoutException("50C3 timed out waiting for coordinator skip decision");
                                }
                            });
                        if (childRc != 0) {
                            recOrder("3:th5_throwing_real_rc_" + childRc);
                            throw new InvalidOperationException("BINK_FAIL_RC_" + childRc);
                        }
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) throw new OperationCanceledException();
                        LauncherForm.TryFinalizeStep5CheckpointStatic(signalState, delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false)); });
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });
                var thCpu = new Thread(delegate() {
                    if (!childExitedEv.Wait(5000)) {
                        waitTimedOut = true;
                        throw new TimeoutException("50C3 thCpu timed out waiting for childExitedEv");
                    }
                });

                th5.Start();
                thCpu.Start();
                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    delegate(string msg) {
                        recOrder("2:coord_decision:" + outcomeOrTag(msg));
                        afterCoordEv.Set();
                    },
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        recOrder("2:UNEXPECTED_PUBLISH_CALLED");
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });
                sw.Stop();
                cpuDone.Dispose();
                childExitedEv.Dispose();
                afterCoordEv.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50C3 DELAYED_NONZERO] wall={0}ms child_pid={1} child_rc={2} outcome={3} publish_calls={4} cancel_called={5} step5_done={6} timeout={7} first_err='{8}' order=[{9}]",
                    sw.ElapsedMilliseconds, childPid, childRc, outcome, publishCalls, cancelCalled, File.Exists(step5Done),
                    waitTimedOut, firstErr == null ? "none" : firstErr.Message, string.Join(" -> ", order.ToArray())));
                Assert(!waitTimedOut
                    && childRc == 7
                    && outcome == LauncherForm.Step5WakeOutcome.SkippedProcessExitedNonZero
                    && publishCalls == 0
                    && firstErr != null && firstErr.Message == "BINK_FAIL_RC_7"
                    && !File.Exists(step5Done)
                    && !th5.IsAlive && !IsPidAlive(childPid),
                    "r51_50c3_delayed_nonzero_exit_preserves_real_tool_error_without_signal_overwrite",
                    "wall=" + sw.ElapsedMilliseconds + "ms");
            }

            // --- R51 50C4: Safety guard — unstarted process or released/unknown handle NEVER guessed as rc=0 ---
            {
                string caseDir = Path.Combine(dir, "50c4_unknown_exit_never_guessed_ok");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);

                // Subcase A: tool not started yet (no attached process, no observed exit)
                var unstarted = new LauncherForm.Step5SignalState();
                int unstartedRc;
                Exception pubErrA;
                int pubCallsA = 0;
                LauncherForm.Step5WakeOutcome outA = unstarted.TryPublishWakeSignalIfNeeded(
                    blockedFlag,
                    delegate { return false; },
                    delegate { return null; },
                    delegate(string p) { pubCallsA++; LauncherForm.PublishSwStartFlagOrFail(p); },
                    out pubErrA);
                Assert(!unstarted.TryGetObservedExitCode(out unstartedRc)
                    && outA == LauncherForm.Step5WakeOutcome.PublishFailed
                    && pubCallsA == 1 && pubErrA is IOException,
                    "r51_50c4a_unstarted_process_never_guessed_success",
                    "outcome=" + outA);

                // Subcase B: externally disposed/unstarted Process passed to AttachLiveProcess -> exit code unknown -> NEVER guessed as 0
                var disposedState = new LauncherForm.Step5SignalState();
                var dummyProc = new Process();
                bool attachedDummy = disposedState.AttachLiveProcess(dummyProc);
                dummyProc.Dispose();
                int disposedRc;
                Exception pubErrB;
                int pubCallsB = 0;
                LauncherForm.Step5WakeOutcome outB = disposedState.TryPublishWakeSignalIfNeeded(
                    blockedFlag,
                    delegate { return false; },
                    delegate { return null; },
                    delegate(string p) { pubCallsB++; LauncherForm.PublishSwStartFlagOrFail(p); },
                    out pubErrB);
                Assert(!attachedDummy && !disposedState.TryGetObservedExitCode(out disposedRc)
                    && outB == LauncherForm.Step5WakeOutcome.PublishFailed
                    && pubCallsB == 1 && pubErrB is IOException,
                    "r51_50c4b_disposed_unknown_handle_never_guessed_success",
                    "outcome=" + outB);

                // Subcase C: live running child attached, then detached BEFORE it exited (handle released without observing exit) -> NEVER guessed as 0
                var releasedEarlyState = new LauncherForm.Step5SignalState();
                var psiLive = LauncherForm.CreateToolStartInfoStatic(
                    selfExe,
                    string.Format(CultureInfo.InvariantCulture, "--step5-worker-double --mode hybrid-wait --flag \"{0}\" --workers 1", blockedFlag),
                    caseDir, null, null, null);
                int livePid = 0;
                bool attachedLive = false;
                bool capturedBeforeExit = true;
                int releasedRc;
                Exception pubErrC = null;
                int pubCallsC = 0;
                LauncherForm.Step5WakeOutcome outC = LauncherForm.Step5WakeOutcome.SkippedNoSignalConfigured;
                using (var liveProc = Process.Start(psiLive)) {
                    try {
                        livePid = liveProc.Id;
                        attachedLive = releasedEarlyState.AttachLiveProcess(liveProc);
                        // Detach while child is STILL running (blocked on directory collision)
                        capturedBeforeExit = releasedEarlyState.DetachAndCaptureProcessExit(liveProc);
                        outC = releasedEarlyState.TryPublishWakeSignalIfNeeded(
                            blockedFlag,
                            delegate { return false; },
                            delegate { return null; },
                            delegate(string p) { pubCallsC++; LauncherForm.PublishSwStartFlagOrFail(p); },
                            out pubErrC);
                    } finally {
                        try { if (!liveProc.HasExited) liveProc.Kill(); } catch { }
                        try { liveProc.WaitForExit(3000); } catch { }
                    }
                }
                Assert(attachedLive && !capturedBeforeExit
                    && !releasedEarlyState.TryGetObservedExitCode(out releasedRc)
                    && outC == LauncherForm.Step5WakeOutcome.PublishFailed
                    && pubCallsC == 1 && pubErrC is IOException
                    && livePid > 0 && !IsPidAlive(livePid),
                    "r51_50c4c_handle_released_while_running_never_guessed_success",
                    "outcome=" + outC + " pid=" + livePid);
            }

            // --- R50-D: Video genuinely waiting on signal (live attached process, HasExited==False) + directory collision -> must fail, kill child, no step5.done ---
            {
                string caseDir = Path.Combine(dir, "50d_waiting_dir_collision");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                bool cancelCalled = false;
                int childPid = 0;
                var signalState = new LauncherForm.Step5SignalState();
                var waitingEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);

                Action killAll = delegate {
                    cancelCalled = true;
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode hybrid-wait --flag \"{0}\" --workers 3", blockedFlag);
                        int rc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, waitingEv, signalState);
                        if (rc != 0) throw new InvalidOperationException("rc=" + rc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) throw new OperationCanceledException();
                        LauncherForm.TryFinalizeStep5CheckpointStatic(signalState, delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false)); });
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });
                var thCpu = new Thread(delegate() {
                    waitingEv.Wait(5000);
                });

                th5.Start();
                thCpu.Start();
                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    null);
                sw.Stop();
                waitingEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50D WAITING_DIR_COLLISION] wall={0}ms outcome={1} child_pid={2} alive={3} th5_alive={4} cancel_called={5} step5_done={6}",
                    sw.ElapsedMilliseconds, outcome, childPid, IsPidAlive(childPid), th5.IsAlive, cancelCalled, File.Exists(step5Done)));
                Assert(outcome == LauncherForm.Step5WakeOutcome.PublishFailed
                    && firstErr is IOException && firstErr.Message.IndexOf(blockedFlag, StringComparison.OrdinalIgnoreCase) >= 0
                    && canceled && cancelCalled
                    && childPid > 0 && !IsPidAlive(childPid)
                    && !th5.IsAlive && !File.Exists(step5Done)
                    && sw.ElapsedMilliseconds < 10000,
                    "r50_50d_waiting_video_still_fails_and_reaps_on_dir_collision",
                    "wall=" + sw.ElapsedMilliseconds + "ms pid=" + childPid);
            }

            // --- R50-E1 & R50-E2: Another CPU lane fails first (both while video is waiting AND while video is waiting on gate.WaitForAll) ---
            {
                string caseDir = Path.Combine(dir, "50e1_other_lane_fails_while_waiting");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int publishCalls = 0;
                int childPid = 0;
                var signalState = new LauncherForm.Step5SignalState();
                var waitingEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);

                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        string doubleArgs = string.Format(CultureInfo.InvariantCulture,
                            "--step5-worker-double --mode hybrid-wait --flag \"{0}\" --workers 2", blockedFlag);
                        int rc = RunTrackedChildDouble(selfExe, doubleArgs, caseDir, procLock, activeJobs, activeChildren,
                            delegate { return canceled; }, killAll, out childPid, waitingEv, signalState);
                        if (rc != 0) throw new InvalidOperationException("rc=" + rc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) throw new OperationCanceledException();
                        LauncherForm.TryFinalizeStep5CheckpointStatic(signalState, delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false)); });
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });
                var thCpu = new Thread(delegate() {
                    try {
                        waitingEv.Wait(5000);
                        throw new InvalidOperationException("OTHER_LANE_FIRST_ERROR");
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });

                th5.Start();
                thCpu.Start();
                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });
                sw.Stop();
                waitingEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50E1 OTHER_LANE_FAIL_WAITING] wall={0}ms outcome={1} publish_calls={2} child_pid={3} alive={4} step5_done={5} first_err='{6}'",
                    sw.ElapsedMilliseconds, outcome, publishCalls, childPid, IsPidAlive(childPid), File.Exists(step5Done),
                    firstErr == null ? "none" : firstErr.Message));
                Assert(outcome == LauncherForm.Step5WakeOutcome.SkippedFailedOrCanceled
                    && publishCalls == 0
                    && firstErr != null && firstErr.Message == "OTHER_LANE_FIRST_ERROR"
                    && canceled && !IsPidAlive(childPid) && !th5.IsAlive && !File.Exists(step5Done),
                    "r50_50e1_other_lane_first_error_preserved_and_waiting_child_reaped",
                    "wall=" + sw.ElapsedMilliseconds + "ms");
            }

            {
                string caseDir = Path.Combine(dir, "50e2_other_lane_fails_while_waiting_gate");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int publishCalls = 0;
                int childPid = 0;
                var gate = new VerifiedGate();
                var signalState = new LauncherForm.Step5SignalState();
                var toolMarkedEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);

                Action killAll = delegate {
                    gate.PulseCancel();
                    LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren);
                };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    gate.MarkFailed(ex);
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        int rc = RunTrackedChildDouble(selfExe, "--step5-worker-double --mode immediate-ok", caseDir,
                            procLock, activeJobs, activeChildren, delegate { return canceled; }, killAll, out childPid, null, signalState);
                        if (rc != 0) throw new InvalidOperationException("rc=" + rc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) throw new OperationCanceledException();
                        toolMarkedEv.Set();
                        // Wait on VerifiedGate (Step 1 verification incomplete!)
                        gate.WaitForAll(delegate { return canceled; });
                        if (!LauncherForm.TryFinalizeStep5CheckpointStatic(signalState, delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false)); })) {
                            throw new OperationCanceledException();
                        }
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    }
                });
                var thCpu = new Thread(delegate() {
                    try {
                        toolMarkedEv.Wait(5000);
                        throw new InvalidOperationException("STEP1_INPUT_VERIFY_FAILED");
                    } catch (Exception ex) {
                        recErr(ex);
                    }
                });

                th5.Start();
                thCpu.Start();
                LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });
                sw.Stop();
                toolMarkedEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50E2 OTHER_LANE_FAIL_WAIT_GATE] wall={0}ms publish_calls={1} step5_done={2} first_err='{3}'",
                    sw.ElapsedMilliseconds, publishCalls, File.Exists(step5Done),
                    firstErr == null ? "none" : firstErr.Message));
                Assert(publishCalls == 0
                    && firstErr != null && firstErr.Message == "STEP1_INPUT_VERIFY_FAILED"
                    && !File.Exists(step5Done) && !th5.IsAlive,
                    "r50_50e2_input_verify_fail_blocks_step5_done_even_after_tool_ok",
                    "wall=" + sw.ElapsedMilliseconds + "ms");
            }

            // --- R50-F: Video itself fails (exit 7) before CPU finishes -> NEVER treated as success, firstErr preserved ---
            {
                string caseDir = Path.Combine(dir, "50f_video_failed_early");
                Directory.CreateDirectory(caseDir);
                string blockedFlag = Path.Combine(caseDir, "bink_sw_go.flag");
                Directory.CreateDirectory(blockedFlag);
                string step5Done = Path.Combine(caseDir, "step5.done");

                var procLock = new object();
                var activeJobs = new List<IntPtr>();
                var activeChildren = new List<Process>();
                var errLock = new object();
                Exception firstErr = null;
                bool canceled = false;
                int publishCalls = 0;
                int childPid = 0;
                var signalState = new LauncherForm.Step5SignalState();
                var th5FailedEv = new ManualResetEventSlim(false);
                var cpuDone = new ManualResetEventSlim(false);

                Action killAll = delegate { LauncherForm.TerminateTrackedChildrenStatic(procLock, activeJobs, activeChildren); };
                Action<Exception> recErr = delegate(Exception ex) {
                    if (ex == null || ex is OperationCanceledException) return;
                    lock (errLock) { if (firstErr == null) firstErr = ex; }
                    canceled = true;
                    killAll();
                };

                var sw = Stopwatch.StartNew();
                var th5 = new Thread(delegate() {
                    try {
                        int rc = RunTrackedChildDouble(selfExe, "--step5-worker-double --mode fail-fast", caseDir,
                            procLock, activeJobs, activeChildren, delegate { return canceled; }, killAll, out childPid, null, signalState);
                        if (rc != 0) throw new InvalidOperationException("BINK_FAIL_RC_" + rc);
                        if (!signalState.TryMarkToolSucceeded(delegate { return canceled; })) throw new OperationCanceledException();
                        LauncherForm.TryFinalizeStep5CheckpointStatic(signalState, delegate { return canceled; },
                            delegate { lock (errLock) { return firstErr; } },
                            delegate { File.WriteAllText(step5Done, "v3:s5:must-not-write", new UTF8Encoding(false)); });
                    } catch (Exception ex) {
                        signalState.MarkFailedOrCanceled();
                        recErr(ex);
                    } finally {
                        th5FailedEv.Set();
                    }
                });
                var thCpu = new Thread(delegate() {
                    th5FailedEv.Wait(5000);
                });

                th5.Start();
                thCpu.Start();
                LauncherForm.Step5WakeOutcome outcome = LauncherForm.CoordinateStep5AfterCpuHeavyStatic(
                    new List<Thread> { thCpu },
                    cpuDone,
                    th5,
                    LauncherForm.ResolveStep5SwStartFlag(2, blockedFlag),
                    delegate { return canceled; },
                    delegate { lock (errLock) { return firstErr; } },
                    recErr,
                    killAll,
                    null,
                    signalState,
                    delegate(string p) {
                        Interlocked.Increment(ref publishCalls);
                        LauncherForm.PublishSwStartFlagOrFail(p);
                    });
                sw.Stop();
                th5FailedEv.Dispose();
                cpuDone.Dispose();

                Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                    "  [50F VIDEO_FAILED_EARLY] wall={0}ms outcome={1} state={2} publish_calls={3} step5_done={4} first_err='{5}'",
                    sw.ElapsedMilliseconds, outcome, signalState.State, publishCalls, File.Exists(step5Done),
                    firstErr == null ? "none" : firstErr.Message));
                Assert(outcome == LauncherForm.Step5WakeOutcome.SkippedFailedOrCanceled
                    && signalState.State == LauncherForm.Step5WakeState.FailedOrCanceled
                    && publishCalls == 0
                    && firstErr != null && firstErr.Message == "BINK_FAIL_RC_7"
                    && !File.Exists(step5Done) && !th5.IsAlive,
                    "r50_50f_failed_video_never_treated_as_success_and_preserves_bink_error",
                    "wall=" + sw.ElapsedMilliseconds + "ms");
            }
        }

        private static void TestKbmPrefsAndRamStatus() {
            Console.WriteLine("=== [KBM & RAM] Prefs Parsing/Clamping + System RAM Advisory ===");
            double sens;
            bool inv;

            LauncherForm.ParseKbmPrefsStatic(null, out sens, out inv);
            Assert(Math.Abs(sens - 0.07) < 1e-6 && !inv, "kbm_prefs_default_when_null");

            LauncherForm.ParseKbmPrefsStatic("# comment\nsens=0.12\ninvert_y=1\n", out sens, out inv);
            Assert(Math.Abs(sens - 0.12) < 1e-6 && inv, "kbm_prefs_valid_parse");

            string formatted = LauncherForm.FormatKbmPrefsStatic(sens, inv);
            double sens2;
            bool inv2;
            LauncherForm.ParseKbmPrefsStatic(formatted, out sens2, out inv2);
            Assert(Math.Abs(sens2 - 0.12) < 1e-6 && inv2, "kbm_prefs_roundtrip");

            LauncherForm.ParseKbmPrefsStatic("sens=0.001\ninvert_y=true", out sens, out inv);
            Assert(Math.Abs(sens - 0.01) < 1e-6 && inv, "kbm_prefs_clamp_low");

            LauncherForm.ParseKbmPrefsStatic("sens=9.5\ninvert_y=0", out sens, out inv);
            Assert(Math.Abs(sens - 1.00) < 1e-6 && !inv, "kbm_prefs_clamp_high");

            LauncherForm.ParseKbmPrefsStatic("sens=abc\ninvert_y=0", out sens, out inv);
            Assert(Math.Abs(sens - 0.07) < 1e-6 && !inv, "kbm_prefs_invalid_fallback");

            var envMap = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyKbmLaunchEnvStatic(delegate(string k, string v) { envMap[k] = v; }, 0.15, true);
            Assert(envMap.ContainsKey("GTA6_MOUSE_SENS") && envMap["GTA6_MOUSE_SENS"] == "0.15"
                && envMap.ContainsKey("GTA6_MOUSE_INVERT_Y") && envMap["GTA6_MOUSE_INVERT_Y"] == "1",
                "kbm_launch_env_applied");

            bool belowMin, tightWarn;
            string s8 = LauncherForm.FormatRamStatusStatic(8UL * 1024 * 1024 * 1024, 4UL * 1024 * 1024 * 1024, out belowMin, out tightWarn);
            Assert(belowMin && !tightWarn && s8.Contains("低于 16 GB"), "ram_status_8gb_below_min");

            string s16 = LauncherForm.FormatRamStatusStatic(16UL * 1024 * 1024 * 1024, 10UL * 1024 * 1024 * 1024, out belowMin, out tightWarn);
            Assert(!belowMin && tightWarn && s16.Contains("最低要求"), "ram_status_16gb_tight");

            string s32 = LauncherForm.FormatRamStatusStatic(32UL * 1024 * 1024 * 1024, 22UL * 1024 * 1024 * 1024, out belowMin, out tightWarn);
            Assert(!belowMin && !tightWarn && s32.Contains("满足推荐要求"), "ram_status_32gb_ok");

            bool gpuWarn;
            string gAmd8 = LauncherForm.FormatGpuAdvisoryNoteStatic(false, 8192, out gpuWarn);
            Assert(gpuWarn && gAmd8.Contains("低于最低配置") && gAmd8.Contains("1080p") && !gAmd8.Contains("N 卡"), "gpu_advisory_amd_8gb_warn");

            string gAmd10 = LauncherForm.FormatGpuAdvisoryNoteStatic(false, 10240, out gpuWarn);
            Assert(gpuWarn && gAmd10.Contains("低于最低配置"), "gpu_advisory_amd_10gb_warn");

            string gAmd12 = LauncherForm.FormatGpuAdvisoryNoteStatic(false, 12288, out gpuWarn);
            Assert(!gpuWarn && string.IsNullOrEmpty(gAmd12), "gpu_advisory_amd_12gb_ok");

            string gAmd16 = LauncherForm.FormatGpuAdvisoryNoteStatic(false, 16384, out gpuWarn);
            Assert(!gpuWarn && string.IsNullOrEmpty(gAmd16), "gpu_advisory_amd_16gb_ok");

            string gNv12 = LauncherForm.FormatGpuAdvisoryNoteStatic(true, 12288, out gpuWarn);
            Assert(gpuWarn && gNv12.Contains("Wave32") && gNv12.Contains("待验证") && !gNv12.Contains("低于最低配置"), "gpu_advisory_nv_12gb_wave32_note");

            string gNv8 = LauncherForm.FormatGpuAdvisoryNoteStatic(true, 8192, out gpuWarn);
            Assert(gpuWarn && gNv8.Contains("Wave32") && gNv8.Contains("低于最低配置") && gNv8.Contains("1080p"), "gpu_advisory_nv_8gb_both_warnings");
        }

        private static void TestDisplayModeAndUnifiedPrefs() {
            Console.WriteLine("=== [DISPLAY & PREFS] Resolution Parsing/Env + Unified launcher_prefs.txt ===");
            string canon, err;
            int w, h;

            Assert(LauncherForm.TryParseDisplayModeStatic(null, out canon, out w, out h, out err) && canon == "3840x2160" && w == 3840 && h == 2160, "disp_null_default_4k");
            Assert(LauncherForm.TryParseDisplayModeStatic("", out canon, out w, out h, out err) && canon == "3840x2160" && w == 3840 && h == 2160, "disp_empty_default_4k");
            Assert(!LauncherForm.TryParseDisplayModeStatic("AUTO", out canon, out w, out h, out err), "disp_auto_removed_rejected");
            Assert(!LauncherForm.TryParseDisplayModeStatic("desktop", out canon, out w, out h, out err), "disp_desktop_removed_rejected");
            Assert(!LauncherForm.TryParseDisplayModeStatic("跟随桌面（自动）", out canon, out w, out h, out err), "disp_cn_auto_removed_rejected");
            Assert(LauncherForm.TryParseDisplayModeStatic("720p", out canon, out w, out h, out err) && canon == "1280x720" && w == 1280 && h == 720, "disp_720p");
            Assert(LauncherForm.TryParseDisplayModeStatic("900p", out canon, out w, out h, out err) && canon == "1600x900" && w == 1600 && h == 900, "disp_900p");
            Assert(LauncherForm.TryParseDisplayModeStatic("1080p", out canon, out w, out h, out err) && canon == "1920x1080" && w == 1920 && h == 1080, "disp_1080p");
            Assert(LauncherForm.TryParseDisplayModeStatic("1440p", out canon, out w, out h, out err) && canon == "2560x1440" && w == 2560 && h == 1440, "disp_1440p");
            Assert(LauncherForm.TryParseDisplayModeStatic("4k", out canon, out w, out h, out err) && canon == "3840x2160" && w == 3840 && h == 2160, "disp_4k");
            Assert(LauncherForm.TryParseDisplayModeStatic("2160p", out canon, out w, out h, out err) && canon == "3840x2160" && w == 3840 && h == 2160, "disp_2160p");
            Assert(LauncherForm.TryParseDisplayModeStatic("2560\u00D71440", out canon, out w, out h, out err) && canon == "2560x1440", "disp_unicode_times");
            Assert(LauncherForm.TryParseDisplayModeStatic(" 1600 * 900 ", out canon, out w, out h, out err) && canon == "1600x900", "disp_star_spaces");
            Assert(LauncherForm.TryParseDisplayModeStatic("640x360", out canon, out w, out h, out err) && canon == "640x360", "disp_min_bound");
            Assert(LauncherForm.TryParseDisplayModeStatic("7680x4320", out canon, out w, out h, out err) && canon == "7680x4320", "disp_max_bound");

            // Invalid cases rejected
            Assert(!LauncherForm.TryParseDisplayModeStatic("320x240", out canon, out w, out h, out err) && !string.IsNullOrEmpty(err), "disp_reject_below_min");
            Assert(!LauncherForm.TryParseDisplayModeStatic("640x358", out canon, out w, out h, out err), "disp_reject_h_below_min");
            Assert(!LauncherForm.TryParseDisplayModeStatic("7682x4320", out canon, out w, out h, out err), "disp_reject_above_max");
            Assert(!LauncherForm.TryParseDisplayModeStatic("1921x1080", out canon, out w, out h, out err), "disp_reject_odd_w");
            Assert(!LauncherForm.TryParseDisplayModeStatic("1920x1081", out canon, out w, out h, out err), "disp_reject_odd_h");
            Assert(!LauncherForm.TryParseDisplayModeStatic("-1920x1080", out canon, out w, out h, out err), "disp_reject_negative");
            Assert(!LauncherForm.TryParseDisplayModeStatic("notares", out canon, out w, out h, out err), "disp_reject_garbage");
            Assert(!LauncherForm.TryParseDisplayModeStatic("1920", out canon, out w, out h, out err), "disp_reject_single_num");

            Assert(LauncherForm.NormalizeDisplayModeOrFallbackStatic("4k", "1920x1080") == "3840x2160", "disp_norm_valid");
            Assert(LauncherForm.NormalizeDisplayModeOrFallbackStatic("1921x1080", "1920x1080") == "1920x1080", "disp_norm_fallback");
            Assert(LauncherForm.NormalizeDisplayModeOrFallbackStatic("bad", "also_bad") == "3840x2160", "disp_norm_default_4k");
            Assert(LauncherForm.NormalizeDisplayModeOrFallbackStatic("auto", "3840x2160") == "3840x2160", "disp_norm_legacy_auto_to_4k");
            Assert(LauncherForm.IsHighRes4kWarningActiveStatic("3840x2160")
                && LauncherForm.IsHighRes4kWarningActiveStatic("")
                && LauncherForm.IsHighRes4kWarningActiveStatic("auto")
                && !LauncherForm.IsHighRes4kWarningActiveStatic("2560x1440")
                && !LauncherForm.IsHighRes4kWarningActiveStatic("1920x1080"),
                "disp_4k_warning_predicate_exact");
            int qw1, qh1, qw2, qh2;
            LauncherForm.ComputeQuickNon4kTargetStatic(1920, 1080, out qw1, out qh1);
            LauncherForm.ComputeQuickNon4kTargetStatic(3840, 2160, out qw2, out qh2);
            Assert(qw1 == 1920 && qh1 == 1080 && qw2 == 2560 && qh2 == 1440, "disp_quick_non4k_target_logic");

            string hintWin = LauncherForm.FormatDisplayModeHintStatic("1920x1080", 2560, 1440);
            Assert(hintWin.Contains("窗口模式") && hintWin.Contains("1920\u00D71080"), "disp_hint_windowed");
            string hintEq = LauncherForm.FormatDisplayModeHintStatic("2560x1440", 2560, 1440);
            Assert(hintEq.Contains("无边框全屏") && hintEq.Contains("= 桌面"), "disp_hint_equal_desktop");
            string hint4k = LauncherForm.FormatDisplayModeHintStatic("3840x2160", 2560, 1440);
            Assert(hint4k.Contains("3840\u00D72160") && hint4k.Contains("100%"), "disp_hint_above_desktop_4k");

            var envMap = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyDisplayLaunchEnvStatic(delegate(string k, string v) { envMap[k] = v; }, "auto");
            Assert(envMap["GTA6_DISPLAY_MODE"] == "3840x2160", "disp_env_legacy_auto_normalizes_to_4k");
            LauncherForm.ApplyDisplayLaunchEnvStatic(delegate(string k, string v) { envMap[k] = v; }, "1920x1080");
            Assert(envMap["GTA6_DISPLAY_MODE"] == "1920x1080", "disp_env_1080p");
            LauncherForm.ApplyDisplayLaunchEnvStatic(delegate(string k, string v) { envMap[k] = v; }, "4k");
            Assert(envMap["GTA6_DISPLAY_MODE"] == "3840x2160", "disp_env_4k_canonical");
            LauncherForm.ApplyDisplayLaunchEnvStatic(delegate(string k, string v) { envMap[k] = v; }, "1921x1080");
            Assert(envMap["GTA6_DISPLAY_MODE"] == "3840x2160", "disp_env_invalid_fallback_4k");

            // Unified launcher_prefs.txt parsing & roundtrip (default pinned to explicit 3840x2160, no auto)
            var pDef = LauncherForm.ParseLauncherPrefsStatic(null);
            Assert(Math.Abs(pDef.MouseSens - 0.07) < 1e-6 && !pDef.InvertY && pDef.DisplayMode == "3840x2160" && !pDef.AutoUpdate && pDef.UpdateFeed == "",
                "prefs_defaults");

            var pLegacyAuto = LauncherForm.ParseLauncherPrefsStatic("display_mode=auto\n");
            Assert(pLegacyAuto.DisplayMode == "3840x2160", "prefs_legacy_auto_migrates_to_explicit_4k");

            var pCustom = new LauncherForm.LauncherPrefsData {
                MouseSens = 0.14,
                InvertY = true,
                DisplayMode = "1920x1080",
                AutoUpdate = false,
                UpdateFeed = "https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json"
            };
            string prefsTxt = LauncherForm.FormatLauncherPrefsStatic(pCustom);
            var pRt = LauncherForm.ParseLauncherPrefsStatic(prefsTxt);
            Assert(Math.Abs(pRt.MouseSens - 0.14) < 1e-6 && pRt.InvertY && pRt.DisplayMode == "1920x1080" && !pRt.AutoUpdate && pRt.UpdateFeed == pCustom.UpdateFeed,
                "prefs_roundtrip");

            var pCorrupt = LauncherForm.ParseLauncherPrefsStatic("display_mode=1921x999\nauto_update=off\nupdate_feed=file:///C:/evil\n");
            Assert(pCorrupt.DisplayMode == "3840x2160" && !pCorrupt.AutoUpdate && pCorrupt.UpdateFeed == "",
                "prefs_corrupt_display_fallback_and_safe_feed");

            // Legacy %LocalAppData%\{doomsdy,GTA6NativePC} -> %LocalAppData%\snap one-time migration (launcher_prefs + kbm_prefs + last_source/output)
            {
                string migWork = Path.Combine(Path.GetTempPath(), "snap_mig_test_" + Guid.NewGuid().ToString("N"));
                try {
                    // Case 1: Only legacy GTA6NativePC\launcher_prefs.txt exists (including retired gta6-update default URL -> cleared)
                    string localApp1 = Path.Combine(migWork, "la1");
                    string root1 = Path.Combine(migWork, "root1");
                    string build1 = Path.Combine(migWork, "build1");
                    Directory.CreateDirectory(Path.Combine(localApp1, "GTA6NativePC"));
                    Directory.CreateDirectory(root1);
                    Directory.CreateDirectory(build1);
                    string legPrefsPath = Path.Combine(localApp1, "GTA6NativePC", "launcher_prefs.txt");
                    string legPrefsContent = "sens=0.23\ninvert_y=1\ndisplay_mode=1920x1080\nauto_update=0\n";
                    File.WriteAllText(legPrefsPath, legPrefsContent, new UTF8Encoding(false));

                    bool mig1;
                    var pMig1 = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root1, build1, localApp1, out mig1, null);
                    string newPrefsPath = Path.Combine(localApp1, "snap", "launcher_prefs.txt");
                    Assert(mig1 && Math.Abs(pMig1.MouseSens - 0.23) < 1e-6 && pMig1.InvertY
                        && pMig1.DisplayMode == "1920x1080" && !pMig1.AutoUpdate && pMig1.UpdateFeed == ""
                        && File.Exists(newPrefsPath) && File.ReadAllText(legPrefsPath, Encoding.UTF8) == legPrefsContent,
                        "prefs_migrate_legacy_gta6nativepc_once_and_clear_retired_feed");

                    // Second load reads from snap without migrating again
                    bool mig1b;
                    var pMig1b = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root1, build1, localApp1, out mig1b, null);
                    Assert(!mig1b && Math.Abs(pMig1b.MouseSens - 0.23) < 1e-6 && pMig1b.DisplayMode == "1920x1080" && !pMig1b.AutoUpdate,
                        "prefs_migrate_second_load_uses_new_dir_without_remigrating");

                    // Case 2: Only legacy kbm_prefs.txt exists in GTA6NativePC
                    string localApp2 = Path.Combine(migWork, "la2");
                    string root2 = Path.Combine(migWork, "root2");
                    string build2 = Path.Combine(migWork, "build2");
                    Directory.CreateDirectory(Path.Combine(localApp2, "GTA6NativePC"));
                    Directory.CreateDirectory(root2);
                    Directory.CreateDirectory(build2);
                    File.WriteAllText(Path.Combine(localApp2, "GTA6NativePC", "kbm_prefs.txt"), "sens=0.19\ninvert_y=1\n", new UTF8Encoding(false));
                    bool mig2;
                    var pMig2 = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root2, build2, localApp2, out mig2, null);
                    Assert(mig2 && Math.Abs(pMig2.MouseSens - 0.19) < 1e-6 && pMig2.InvertY
                        && File.Exists(Path.Combine(localApp2, "snap", "launcher_prefs.txt")),
                        "prefs_migrate_legacy_gta6nativepc_kbm_prefs_compat");

                    // Case 3: Root launcher_prefs.txt takes priority over legacy dirs
                    string localApp3 = Path.Combine(migWork, "la3");
                    string root3 = Path.Combine(migWork, "root3");
                    Directory.CreateDirectory(Path.Combine(localApp3, "doomsdy"));
                    Directory.CreateDirectory(Path.Combine(localApp3, "GTA6NativePC"));
                    Directory.CreateDirectory(root3);
                    File.WriteAllText(Path.Combine(localApp3, "doomsdy", "launcher_prefs.txt"), "sens=0.41\ndisplay_mode=1600x900\n", new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(localApp3, "GTA6NativePC", "launcher_prefs.txt"), "sens=0.33\ndisplay_mode=1280x720\n", new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(root3, "launcher_prefs.txt"), "sens=0.09\ndisplay_mode=2560x1440\n", new UTF8Encoding(false));
                    bool mig3;
                    var pMig3 = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root3, "", localApp3, out mig3, null);
                    Assert(!mig3 && Math.Abs(pMig3.MouseSens - 0.09) < 1e-6 && pMig3.DisplayMode == "2560x1440",
                        "prefs_root_dir_takes_precedence_over_legacy");

                    // Case 4: Legacy doomsdy\launcher_prefs.txt -> snap (retired doomsdy-update URL cleared) & takes priority over GTA6NativePC
                    string localApp4 = Path.Combine(migWork, "la4");
                    string root4 = Path.Combine(migWork, "root4");
                    Directory.CreateDirectory(Path.Combine(localApp4, "doomsdy"));
                    Directory.CreateDirectory(Path.Combine(localApp4, "GTA6NativePC"));
                    Directory.CreateDirectory(root4);
                    string doomsdyPrefsPath = Path.Combine(localApp4, "doomsdy", "launcher_prefs.txt");
                    string doomsdyPrefsTxt = "sens=0.27\ninvert_y=1\ndisplay_mode=1600x900\nauto_update=1\n";
                    File.WriteAllText(doomsdyPrefsPath, doomsdyPrefsTxt, new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(localApp4, "GTA6NativePC", "launcher_prefs.txt"), "sens=0.11\ndisplay_mode=1280x720\n", new UTF8Encoding(false));
                    bool mig4;
                    var pMig4 = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root4, "", localApp4, out mig4, null);
                    string newPrefs4 = Path.Combine(localApp4, "snap", "launcher_prefs.txt");
                    Assert(mig4 && Math.Abs(pMig4.MouseSens - 0.27) < 1e-6 && pMig4.InvertY
                        && pMig4.DisplayMode == "1600x900" && pMig4.AutoUpdate && pMig4.UpdateFeed == ""
                        && File.Exists(newPrefs4) && File.ReadAllText(doomsdyPrefsPath, Encoding.UTF8) == doomsdyPrefsTxt,
                        "prefs_migrate_doomsdy_over_gta6nativepc_and_clear_retired_doomsdy_feed");

                    // Case 5: Legacy doomsdy\kbm_prefs.txt -> snap\launcher_prefs.txt
                    string localApp5 = Path.Combine(migWork, "la5");
                    string root5 = Path.Combine(migWork, "root5");
                    Directory.CreateDirectory(Path.Combine(localApp5, "doomsdy"));
                    Directory.CreateDirectory(root5);
                    File.WriteAllText(Path.Combine(localApp5, "doomsdy", "kbm_prefs.txt"), "sens=0.17\ninvert_y=1\n", new UTF8Encoding(false));
                    bool mig5;
                    var pMig5 = LauncherForm.LoadLauncherPrefsWithMigrationStatic(root5, "", localApp5, out mig5, null);
                    Assert(mig5 && Math.Abs(pMig5.MouseSens - 0.17) < 1e-6 && pMig5.InvertY
                        && File.Exists(Path.Combine(localApp5, "snap", "launcher_prefs.txt")),
                        "prefs_migrate_doomsdy_kbm_prefs_compat");

                    // Case 6: Legacy last_output.txt migrates once (GTA6NativePC fallback & doomsdy priority)
                    File.WriteAllText(Path.Combine(localApp1, "GTA6NativePC", "last_output.txt"), @"E:\Snap", new UTF8Encoding(false));
                    string outMigrated = LauncherForm.ReadUserConfigWithLegacyMigrationStatic(localApp1, "last_output.txt", null);
                    Assert(outMigrated == @"E:\Snap" && File.Exists(Path.Combine(localApp1, "snap", "last_output.txt")),
                        "prefs_migrate_legacy_gta6nativepc_last_output");

                    File.WriteAllText(Path.Combine(localApp4, "doomsdy", "last_output.txt"), @"F:\snap_from_doomsdy", new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(localApp4, "GTA6NativePC", "last_output.txt"), @"G:\old_gta6", new UTF8Encoding(false));
                    string outMigrated4 = LauncherForm.ReadUserConfigWithLegacyMigrationStatic(localApp4, "last_output.txt", null);
                    Assert(outMigrated4 == @"F:\snap_from_doomsdy" && File.Exists(Path.Combine(localApp4, "snap", "last_output.txt")),
                        "prefs_migrate_doomsdy_last_output_priority");
                } finally {
                    try { if (Directory.Exists(migWork)) Directory.Delete(migWork, true); } catch { }
                }
            }
        }

        private static readonly string[] SyntheticRequiredFiles = new string[] {
            "SnapLauncher.exe",
            "version.txt",
            "使用教程.txt",
            "assets/snap_native.dll",
            "assets/snap_platform.dll",
            "d3d12/D3D12Core.dll",
            "scripts/inputs.csv",
            "scripts/gfx_pso_manifest.tsv.gz",
            "tools/adapter_probe.exe",
            "tools/pe_relinker.exe",
            "tools/pso_prewarm.exe",
            "tools/shader_compiler.exe",
            "tools/rpf9_cooker.exe",
            "tools/bink_cooker.exe",
            "tools/xm_c.dll",
            "tools/dxil.dll"
        };

        private static void PopulateSyntheticPackageDir(string dir, string version, int seq, string payloadTag) {
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);
            foreach (string rel in SyntheticRequiredFiles) {
                string full = Path.Combine(dir, rel.Replace('/', Path.DirectorySeparatorChar));
                Directory.CreateDirectory(Path.GetDirectoryName(full));
                string content = (rel == "version.txt") ? (version + "\n") : (payloadTag + ":" + rel + ":" + version);
                File.WriteAllText(full, content, new UTF8Encoding(false));
            }
            if (seq > 0) {
                string meta = string.Format(CultureInfo.InvariantCulture, "seq={0}\nversion={1}\ncommit_ts=1766000000\n", seq, version);
                File.WriteAllText(Path.Combine(dir, "scripts", "build_meta.txt"), meta, new UTF8Encoding(false));
            }
        }

        private static void BuildZipFromDir(string srcDir, string zipPath, Dictionary<string, string> extraEntries) {
            if (File.Exists(zipPath)) File.Delete(zipPath);
            string srcFull = Path.GetFullPath(srcDir).TrimEnd('\\', '/');
            using (var fs = new FileStream(zipPath, FileMode.Create, FileAccess.ReadWrite))
            using (var arch = new ZipArchive(fs, ZipArchiveMode.Create, false, Encoding.UTF8)) {
                if (Directory.Exists(srcFull)) {
                    foreach (string f in Directory.GetFiles(srcFull, "*", SearchOption.AllDirectories)) {
                        string rel = f.Substring(srcFull.Length + 1).Replace('\\', '/');
                        var e = arch.CreateEntry(rel, CompressionLevel.Fastest);
                        using (var es = e.Open())
                        using (var rf = File.OpenRead(f)) {
                            rf.CopyTo(es);
                        }
                    }
                }
                if (extraEntries != null) {
                    foreach (var kv in extraEntries) {
                        var e = arch.CreateEntry(kv.Key, CompressionLevel.Fastest);
                        byte[] b = Encoding.UTF8.GetBytes(kv.Value ?? "");
                        using (var es = e.Open()) {
                            es.Write(b, 0, b.Length);
                        }
                    }
                }
            }
        }

        private sealed class LoopbackHttpTestServer : IDisposable {
            private readonly TcpListener _listener;
            private readonly Thread _thread;
            private volatile bool _stopped;
            private readonly Dictionary<string, Func<byte[]>> _routes;
            public int Port { get; private set; }

            public LoopbackHttpTestServer(Dictionary<string, Func<byte[]>> routes) {
                _routes = routes;
                _listener = new TcpListener(IPAddress.Loopback, 0);
                _listener.Start();
                Port = ((IPEndPoint)_listener.LocalEndpoint).Port;
                _thread = new Thread(ServeLoop);
                _thread.IsBackground = true;
                _thread.Start();
            }

            private void ServeLoop() {
                while (!_stopped) {
                    TcpClient client = null;
                    try {
                        client = _listener.AcceptTcpClient();
                    } catch {
                        break;
                    }
                    TcpClient c = client;
                    ThreadPool.QueueUserWorkItem(delegate { HandleClient(c); });
                }
            }

            private void HandleClient(TcpClient client) {
                using (client) {
                    try {
                        client.ReceiveTimeout = 5000;
                        client.SendTimeout = 5000;
                        using (var ns = client.GetStream())
                        using (var sr = new StreamReader(ns, Encoding.ASCII, false, 1024, true)) {
                            string reqLine = sr.ReadLine();
                            if (string.IsNullOrEmpty(reqLine)) return;
                            string line;
                            while (!string.IsNullOrEmpty(line = sr.ReadLine())) { }
                            string[] parts = reqLine.Split(' ');
                            string rawPath = parts.Length >= 2 ? parts[1] : "/";
                            int q = rawPath.IndexOf('?');
                            string path = q >= 0 ? rawPath.Substring(0, q) : rawPath;
                            Func<byte[]> handler;
                            byte[] rawResp;
                            if (_routes.TryGetValue(path, out handler)) {
                                rawResp = handler();
                            } else {
                                rawResp = MakeResponse("404 Not Found", "text/plain", Encoding.UTF8.GetBytes("not found"));
                            }
                            if (rawResp != null && rawResp.Length > 0) {
                                ns.Write(rawResp, 0, rawResp.Length);
                                ns.Flush();
                            }
                        }
                    } catch { }
                }
            }

            public static byte[] MakeResponse(string status, string contentType, byte[] body, long? overrideContentLength = null) {
                long cl = overrideContentLength.HasValue ? overrideContentLength.Value : (body != null ? body.Length : 0);
                string hdr = string.Format(CultureInfo.InvariantCulture,
                    "HTTP/1.1 {0}\r\nContent-Type: {1}\r\nContent-Length: {2}\r\nConnection: close\r\n\r\n",
                    status, contentType, cl);
                byte[] hb = Encoding.ASCII.GetBytes(hdr);
                if (body == null || body.Length == 0) return hb;
                byte[] all = new byte[hb.Length + body.Length];
                Buffer.BlockCopy(hb, 0, all, 0, hb.Length);
                Buffer.BlockCopy(body, 0, all, hb.Length, body.Length);
                return all;
            }

            public void Dispose() {
                _stopped = true;
                try { _listener.Stop(); } catch { }
            }
        }

        private static void TestAutoUpdateCoreAndSecurity(string workDir) {
            Console.WriteLine("=== [AUTO-UPDATE] Manifest, Compare, HTTP/SHA256, Zip-Slip, 2-Phase Apply & Rollback ===");
            string updWork = Path.Combine(workDir, "autoupdate_tests");
            if (Directory.Exists(updWork)) Directory.Delete(updWork, true);
            Directory.CreateDirectory(updWork);

            string dummySha = "F76B314C0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF81A5FF20";
            string validJson = "\uFEFF{\n"
                + "  \"schema\": 1,\n"
                + "  \"channel\": \"main\",\n"
                + "  \"seq\": 660,\n"
                + "  \"version\": \"abc1234\",\n"
                + "  \"commit_ts\": 1766390000,\n"
                + "  \"published\": \"2026-12-22T09:00:00Z\",\n"
                + "  \"filename\": \"snap-abc1234.zip\",\n"
                + "  \"url\": \"https://github.com/Native-Game-S/Snap/releases/latest/download/snap-abc1234.zip\",\n"
                + "  \"sha256\": \"" + dummySha.ToLowerInvariant() + "\",\n"
                + "  \"size\": 11106685,\n"
                + "  \"notes\": \"分辨率选择 + 自动更新\",\n"
                + "  \"future_ext\": [1, true, null, {\"nested\": \"ignored\"}]\n"
                + "}";

            LauncherForm.UpdateManifest m;
            string err;
            Assert(LauncherForm.TryParseUpdateManifestJsonStatic(validJson, out m, out err)
                && m != null && m.Seq == 660 && m.Version == "abc1234" && m.Sha256 == dummySha
                && m.Size == 11106685 && m.Channel == "main" && m.Notes.Contains("自动更新"),
                "upd_manifest_valid_with_bom_and_unknown_fields", err);

            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{broken", out m, out err), "upd_manifest_reject_malformed_json");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"seq\":660,\"url\":\"https://x/a.zip\",\"sha256\":\"" + dummySha + "\",\"size\":10}", out m, out err),
                "upd_manifest_reject_missing_version");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"version\":\"abc\",\"seq\":0,\"url\":\"https://x/a.zip\",\"sha256\":\"" + dummySha + "\",\"size\":10}", out m, out err),
                "upd_manifest_reject_zero_seq");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"version\":\"abc\",\"seq\":10,\"url\":\"ftp://x/a.zip\",\"sha256\":\"" + dummySha + "\",\"size\":10}", out m, out err),
                "upd_manifest_reject_non_http_url");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"version\":\"abc\",\"seq\":10,\"url\":\"https://x/a.zip\",\"sha256\":\"short\",\"size\":10}", out m, out err),
                "upd_manifest_reject_bad_sha256");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"version\":\"abc\",\"seq\":10,\"url\":\"https://x/a.zip\",\"sha256\":\"" + dummySha + "\",\"size\":0}", out m, out err),
                "upd_manifest_reject_zero_size");
            Assert(!LauncherForm.TryParseUpdateManifestJsonStatic("{\"version\":\"abc\",\"seq\":10,\"url\":\"https://x/a.zip\",\"sha256\":\"" + dummySha + "\",\"size\":10,\"published\":\"not-a-date\"}", out m, out err),
                "upd_manifest_reject_bad_published_iso");

            // ReadLocalBuildSeqStatic
            string metaDir = Path.Combine(updWork, "meta_test");
            PopulateSyntheticPackageDir(metaDir, "33ea277", 654, "old");
            Assert(LauncherForm.ReadLocalBuildSeqStatic(metaDir, "33ea277") == 654, "upd_read_local_seq_match");
            Assert(LauncherForm.ReadLocalBuildSeqStatic(metaDir, "other99") == 0, "upd_read_local_seq_mismatch_ignored");
            Assert(LauncherForm.ReadLocalBuildSeqStatic(Path.Combine(updWork, "nonexistent"), "33ea277") == 0, "upd_read_local_seq_missing");

            // Feed URL resolution priority
            Assert(LauncherForm.ResolveUpdateFeedUrlStatic("http://cli", "http://env", "http://pref") == "http://cli", "upd_feed_prio_cli");
            Assert(LauncherForm.ResolveUpdateFeedUrlStatic("", "http://env", "http://pref") == "http://env", "upd_feed_prio_env");
            Assert(LauncherForm.ResolveUpdateFeedUrlStatic("", "", "http://pref") == "http://pref", "upd_feed_prio_pref");
            Assert(LauncherForm.ResolveUpdateFeedUrlStatic("", "", "") == LauncherForm.DefaultUpdateFeedUrl, "upd_feed_prio_default");

            // Version comparison rules
            var remote660 = new LauncherForm.UpdateManifest { Version = "abc1234", Seq = 660 };
            string cmpReason;
            Assert(LauncherForm.CompareUpdateVersionStatic("33ea277", 654, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.UpdateAvailable,
                "upd_cmp_newer_seq_available", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("abc1234", 660, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.UpToDate,
                "upd_cmp_same_hash_uptodate", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("other99", 660, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.UpToDate,
                "upd_cmp_same_seq_uptodate", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("newer99", 661, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.OlderThanLocal,
                "upd_cmp_older_remote_no_downgrade", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("33ea277", 0, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.UpdateAvailable,
                "upd_cmp_legacy_no_seq_upgrades", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("dev", 0, remote660, out cmpReason) == LauncherForm.UpdateCompareResult.DevSkip,
                "upd_cmp_dev_build_skips", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("33ea277", 654, null, out cmpReason) == LauncherForm.UpdateCompareResult.Invalid,
                "upd_cmp_null_invalid", cmpReason);

            // Pure numeric semantic version (0.0.1+) & legacy hash (bf4b935 seq=695) -> 0.0.1 transition
            var remoteSemver001 = new LauncherForm.UpdateManifest { Version = "0.0.1", Seq = 720 };
            var remoteSemver002 = new LauncherForm.UpdateManifest { Version = "0.0.2", Seq = 725 };
            Assert(LauncherForm.CompareUpdateVersionStatic("bf4b935", 695, remoteSemver001, out cmpReason) == LauncherForm.UpdateCompareResult.UpdateAvailable,
                "upd_cmp_legacy_bf4b935_to_semver_001", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("0.0.1", 720, remoteSemver001, out cmpReason) == LauncherForm.UpdateCompareResult.UpToDate,
                "upd_cmp_semver_001_same_uptodate", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("0.0.1", 720, remoteSemver002, out cmpReason) == LauncherForm.UpdateCompareResult.UpdateAvailable,
                "upd_cmp_semver_001_to_002_available", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("0.0.2", 725, remoteSemver001, out cmpReason) == LauncherForm.UpdateCompareResult.OlderThanLocal,
                "upd_cmp_semver_002_no_downgrade_to_001", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("0.0.1", 0, remoteSemver002, out cmpReason) == LauncherForm.UpdateCompareResult.UpdateAvailable,
                "upd_cmp_semver_fallback_no_seq_upgrades", cmpReason);
            Assert(LauncherForm.CompareUpdateVersionStatic("0.0.2", 0, remoteSemver001, out cmpReason) == LauncherForm.UpdateCompareResult.OlderThanLocal,
                "upd_cmp_semver_fallback_no_seq_no_downgrade", cmpReason);
            string semMetaDir = Path.Combine(updWork, "meta_semver_test");
            Directory.CreateDirectory(Path.Combine(semMetaDir, "scripts"));
            File.WriteAllText(Path.Combine(semMetaDir, "scripts", "build_meta.txt"),
                "seq=720\nversion=0.0.1\ncommit_rev=6ba3549\ncommit_ts=1798000000\n", new UTF8Encoding(false));
            Assert(LauncherForm.ReadLocalBuildSeqStatic(semMetaDir, "0.0.1") == 720, "upd_read_local_seq_semver_with_commit_rev");

            // Prepare valid & tampered ZIPs for HTTP + extraction tests
            string newPkgSrc = Path.Combine(updWork, "new_pkg_src");
            PopulateSyntheticPackageDir(newPkgSrc, "new9999", 999, "NEW_PAYLOAD");
            string goodZipPath = Path.Combine(updWork, "good.zip");
            BuildZipFromDir(newPkgSrc, goodZipPath, null);
            byte[] goodZipBytes = File.ReadAllBytes(goodZipPath);
            string goodZipSha = Sha256File(goodZipPath);

            byte[] tamperedZipBytes = (byte[])goodZipBytes.Clone();
            tamperedZipBytes[tamperedZipBytes.Length / 2] ^= 0xFF;

            // Loopback HTTP tests (200 OK, 404, malformed JSON, timeout, unreachable, SHA-256 verify & tamper reject)
            var routes = new Dictionary<string, Func<byte[]>>(StringComparer.OrdinalIgnoreCase);
            routes["/latest.json"] = delegate {
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/json", Encoding.UTF8.GetBytes(validJson));
            };
            routes["/bad.json"] = delegate {
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/json", Encoding.UTF8.GetBytes("{not_json"));
            };
            routes["/slow.json"] = delegate {
                Thread.Sleep(3500);
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/json", Encoding.UTF8.GetBytes(validJson));
            };
            routes["/good.zip"] = delegate {
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/zip", goodZipBytes);
            };
            routes["/tampered.zip"] = delegate {
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/zip", tamperedZipBytes);
            };
            routes["/trunc.zip"] = delegate {
                byte[] half = new byte[Math.Max(1, goodZipBytes.Length / 2)];
                Buffer.BlockCopy(goodZipBytes, 0, half, 0, half.Length);
                return LoopbackHttpTestServer.MakeResponse("200 OK", "application/zip", half, goodZipBytes.Length);
            };

            using (var srv = new LoopbackHttpTestServer(routes)) {
                string baseUrl = "http://127.0.0.1:" + srv.Port.ToString(CultureInfo.InvariantCulture);
                string body;
                Assert(LauncherForm.FetchManifestJsonStatic(baseUrl + "/latest.json", 2000, 5000, out body, out err)
                    && LauncherForm.TryParseUpdateManifestJsonStatic(body, out m, out err),
                    "upd_http_fetch_valid_manifest", err);
                Assert(!LauncherForm.FetchManifestJsonStatic(baseUrl + "/missing404.json", 2000, 5000, out body, out err)
                    && err != null && err.Contains("404"),
                    "upd_http_fetch_404_handled", err);
                Assert(LauncherForm.FetchManifestJsonStatic(baseUrl + "/bad.json", 2000, 5000, out body, out err)
                    && !LauncherForm.TryParseUpdateManifestJsonStatic(body, out m, out err),
                    "upd_http_fetch_bad_json_rejected", err);

                var swTo = Stopwatch.StartNew();
                bool slowOk = LauncherForm.FetchManifestJsonStatic(baseUrl + "/slow.json", 1000, 1200, out body, out err);
                swTo.Stop();
                Assert(!slowOk && swTo.ElapsedMilliseconds < 3200,
                    "upd_http_fetch_timeout_aborts_cleanly", "ms=" + swTo.ElapsedMilliseconds + " err=" + err);

                string partGood = Path.Combine(updWork, "dl_good.part");
                Assert(LauncherForm.DownloadAndVerifyPackageStatic(baseUrl + "/good.zip", partGood, goodZipBytes.Length, goodZipSha, 2000, 5000, null, null, null, out err)
                    && File.Exists(partGood) && Sha256File(partGood) == goodZipSha,
                    "upd_http_download_sha256_ok", err);

                string partTamper = Path.Combine(updWork, "dl_tamper.part");
                Assert(!LauncherForm.DownloadAndVerifyPackageStatic(baseUrl + "/tampered.zip", partTamper, goodZipBytes.Length, goodZipSha, 2000, 5000, null, null, null, out err)
                    && err != null && err.Contains("SHA-256") && !File.Exists(partTamper),
                    "upd_http_download_tampered_rejected_and_part_deleted", err);

                string partTrunc = Path.Combine(updWork, "dl_trunc.part");
                Assert(!LauncherForm.DownloadAndVerifyPackageStatic(baseUrl + "/trunc.zip", partTrunc, goodZipBytes.Length, goodZipSha, 2000, 5000, null, null, null, out err)
                    && !File.Exists(partTrunc),
                    "upd_http_download_truncated_rejected_and_part_deleted", err);
            }

            // Closed port / offline test
            {
                string body;
                var tmpL = new TcpListener(IPAddress.Loopback, 0);
                tmpL.Start();
                int deadPort = ((IPEndPoint)tmpL.LocalEndpoint).Port;
                tmpL.Stop();
                Assert(!LauncherForm.FetchManifestJsonStatic("http://127.0.0.1:" + deadPort + "/latest.json", 1000, 2000, out body, out err),
                    "upd_http_offline_closed_port_fails_cleanly", err);
            }

            // Zip-slip, forbidden extensions, allowlist & package shape checks
            {
                string normRel;
                Assert(!LauncherForm.IsSafeUpdateRelativePathStatic("../evil.txt", out normRel, out err), "upd_zipslip_dotdot");
                Assert(!LauncherForm.IsSafeUpdateRelativePathStatic("tools/../../evil.txt", out normRel, out err), "upd_zipslip_nested_dotdot");
                Assert(!LauncherForm.IsSafeUpdateRelativePathStatic("/etc/evil", out normRel, out err), "upd_zipslip_leading_slash");
                Assert(!LauncherForm.IsSafeUpdateRelativePathStatic("C:\\Windows\\evil.dll", out normRel, out err), "upd_zipslip_drive_letter");
                Assert(LauncherForm.IsSafeUpdateRelativePathStatic("tools/pe_relinker.exe", out normRel, out err) && normRel == "tools/pe_relinker.exe", "upd_zipslip_valid_rel");

                string slipZip = Path.Combine(updWork, "slip.zip");
                BuildZipFromDir(newPkgSrc, slipZip, new Dictionary<string, string> { { "../escaped_evil.txt", "pwn" } });
                string slipStage = Path.Combine(updWork, "stage_slip");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(slipZip, slipStage, "new9999", out err)
                    && !Directory.Exists(slipStage) && !File.Exists(Path.Combine(updWork, "escaped_evil.txt")),
                    "upd_extract_rejects_zipslip", err);

                string rpfZip = Path.Combine(updWork, "forbid_rpf.zip");
                BuildZipFromDir(newPkgSrc, rpfZip, new Dictionary<string, string> { { "assets/shaders.rpf", "fake_rpf" } });
                string rpfStage = Path.Combine(updWork, "stage_rpf");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(rpfZip, rpfStage, "new9999", out err) && !Directory.Exists(rpfStage),
                    "upd_extract_rejects_forbidden_rpf", err);

                string extraRootZip = Path.Combine(updWork, "extra_root.zip");
                BuildZipFromDir(newPkgSrc, extraRootZip, new Dictionary<string, string> { { "rogue.exe", "bad" } });
                string extraStage = Path.Combine(updWork, "stage_extra");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(extraRootZip, extraStage, "new9999", out err) && !Directory.Exists(extraStage),
                    "upd_extract_rejects_unlisted_root_file", err);

                string missingDir = Path.Combine(updWork, "missing_src");
                PopulateSyntheticPackageDir(missingDir, "new9999", 999, "MISS");
                File.Delete(Path.Combine(missingDir, "tools", "pe_relinker.exe"));
                string missingZip = Path.Combine(updWork, "missing.zip");
                BuildZipFromDir(missingDir, missingZip, null);
                string missStage = Path.Combine(updWork, "stage_miss");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(missingZip, missStage, "new9999", out err) && !Directory.Exists(missStage),
                    "upd_extract_rejects_missing_required_file", err);

                string wrongVerStage = Path.Combine(updWork, "stage_wrongver");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(goodZipPath, wrongVerStage, "other88", out err) && !Directory.Exists(wrongVerStage),
                    "upd_extract_rejects_version_mismatch", err);

                Assert(LauncherForm.IsAllowedPackageMemberStatic("SnapLauncher.exe"), "upd_allowlist_accepts_snap_launcher");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("GTA6启动器.exe"), "upd_allowlist_rejects_legacy_gta6_launcher");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("doomsdy启动器.exe"), "upd_allowlist_rejects_legacy_doomsdy_launcher");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("assets/levels.rpf"), "upd_allowlist_rejects_rpf_ext");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("assets/foo.ttpf"), "upd_allowlist_rejects_ttpf_ext");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("assets/foo.bin"), "upd_allowlist_rejects_bin_ext");
                Assert(LauncherForm.IsAllowedPackageMemberStatic("tools/THIRD_PARTY_NOTICES.txt"), "upd_allowlist_accepts_tools_notices");
                Assert(LauncherForm.IsAllowedPackageMemberStatic("d3d12/D3D12Core.dll"), "upd_allowlist_accepts_agility_d3d12core");
                Assert(LauncherForm.IsAllowedPackageMemberStatic("d3d12/LICENSE.txt"), "upd_allowlist_accepts_agility_license");
                Assert(LauncherForm.IsAllowedPackageMemberStatic("assets/streamline/sl.interposer.dll"), "upd_allowlist_accepts_streamline_dll");
                Assert(LauncherForm.IsAllowedPackageMemberStatic("assets/streamline/nvngx_dlss.license.txt"), "upd_allowlist_accepts_streamline_license");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("assets/streamline/bad.bin"), "upd_allowlist_rejects_streamline_bin_ext");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("d3d12/bad.bin"), "upd_allowlist_rejects_d3d12_bin_ext");
                Assert(!LauncherForm.IsAllowedPackageMemberStatic("d3d12/bad.rpf"), "upd_allowlist_rejects_d3d12_rpf_ext");

                string missingAgilityDir = Path.Combine(updWork, "src_missing_agility");
                PopulateSyntheticPackageDir(missingAgilityDir, "new9999", 999, "NEW_PAYLOAD");
                File.Delete(Path.Combine(missingAgilityDir, "d3d12", "D3D12Core.dll"));
                string missingAgilityZip = Path.Combine(updWork, "missing_agility.zip");
                BuildZipFromDir(missingAgilityDir, missingAgilityZip, null);
                string missAgilityStage = Path.Combine(updWork, "stage_miss_agility");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(missingAgilityZip, missAgilityStage, "new9999", out err)
                    && !Directory.Exists(missAgilityStage) && err != null && err.Contains("d3d12/D3D12Core.dll"),
                    "upd_extract_rejects_missing_agility_d3d12core", err);

                string legacyLauncherZip = Path.Combine(updWork, "legacy_launcher.zip");
                BuildZipFromDir(newPkgSrc, legacyLauncherZip, new Dictionary<string, string> { { "GTA6启动器.exe", "old_name_rejected" } });
                string legacyStage = Path.Combine(updWork, "stage_legacy_launcher");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(legacyLauncherZip, legacyStage, "new9999", out err) && !Directory.Exists(legacyStage),
                    "upd_extract_rejects_legacy_gta6_launcher_exe", err);

                string legacyDoomsdyZip = Path.Combine(updWork, "legacy_doomsdy_launcher.zip");
                BuildZipFromDir(newPkgSrc, legacyDoomsdyZip, new Dictionary<string, string> { { "doomsdy启动器.exe", "typo_name_rejected" } });
                string legacyDoomsdyStage = Path.Combine(updWork, "stage_legacy_doomsdy_launcher");
                Assert(!LauncherForm.ExtractAndValidatePackageStatic(legacyDoomsdyZip, legacyDoomsdyStage, "new9999", out err) && !Directory.Exists(legacyDoomsdyStage),
                    "upd_extract_rejects_legacy_doomsdy_launcher_exe", err);

                string okStage = Path.Combine(updWork, "stage_ok");
                Assert(LauncherForm.ExtractAndValidatePackageStatic(goodZipPath, okStage, "new9999", out err) && Directory.Exists(okStage),
                    "upd_extract_valid_package_ok", err);
            }

            // 2-phase apply: busy guard + mid-replace fault rollback + clean replace preserving user prefs & output sentinel
            {
                string liveRoot = Path.Combine(updWork, "live_root");
                PopulateSyntheticPackageDir(liveRoot, "33ea277", 654, "OLD_PAYLOAD");
                string prefsPath = Path.Combine(liveRoot, "launcher_prefs.txt");
                File.WriteAllText(prefsPath, "sens=0.11\ninvert_y=1\ndisplay_mode=1920x1080\nauto_update=1\n", new UTF8Encoding(false));
                string prefsOrigSha = Sha256File(prefsPath);

                string fakeOutputSentinel = Path.Combine(updWork, "fake_290gb_output", "assets", "levels.rpf");
                Directory.CreateDirectory(Path.GetDirectoryName(fakeOutputSentinel));
                File.WriteAllText(fakeOutputSentinel, "DO_NOT_TOUCH_290GB_RPF_SENTINEL", new UTF8Encoding(false));
                string sentinelOrigSha = Sha256File(fakeOutputSentinel);

                var origHashes = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                foreach (string rel in SyntheticRequiredFiles) {
                    origHashes[rel] = Sha256File(Path.Combine(liveRoot, rel.Replace('/', Path.DirectorySeparatorChar)));
                }

                // A. Busy guard blocks apply without modifying anything
                string stageBusy = Path.Combine(updWork, "stage_busy");
                Assert(LauncherForm.ExtractAndValidatePackageStatic(goodZipPath, stageBusy, "new9999", out err), "upd_prep_stage_busy");
                string bakDir;
                Assert(!LauncherForm.ApplyStagedUpdateStatic(liveRoot, stageBusy, "33ea277", "new9999", true, null, out bakDir, out err, null)
                    && bakDir == null && File.ReadAllText(Path.Combine(liveRoot, "version.txt")).Trim() == "33ea277",
                    "upd_apply_blocked_when_busy", err);

                // B. Mid-replace fault right after SnapLauncher.exe -> automatic full rollback restores every original file
                string stageFault = Path.Combine(updWork, "stage_fault");
                Assert(LauncherForm.ExtractAndValidatePackageStatic(goodZipPath, stageFault, "new9999", out err), "upd_prep_stage_fault");
                bool faultOk = LauncherForm.ApplyStagedUpdateStatic(
                    liveRoot, stageFault, "33ea277", "new9999", false, null, out bakDir, out err,
                    delegate(string rel) {
                        if (string.Equals(rel, "SnapLauncher.exe", StringComparison.OrdinalIgnoreCase)) {
                            throw new IOException("simulated disk fault after launcher exe");
                        }
                    });
                bool allRestored = !faultOk && Sha256File(prefsPath) == prefsOrigSha && Sha256File(fakeOutputSentinel) == sentinelOrigSha;
                foreach (var kv in origHashes) {
                    string p = Path.Combine(liveRoot, kv.Key.Replace('/', Path.DirectorySeparatorChar));
                    if (!File.Exists(p) || Sha256File(p) != kv.Value) allRestored = false;
                }
                Assert(allRestored, "upd_apply_fault_triggers_full_rollback", err);

                // C. Clean 2-phase apply replaces all package files, creates backup, removes staging, preserves prefs & output sentinel
                string stageClean = Path.Combine(updWork, "stage_clean");
                Assert(LauncherForm.ExtractAndValidatePackageStatic(goodZipPath, stageClean, "new9999", out err), "upd_prep_stage_clean");
                bool applyOk = LauncherForm.ApplyStagedUpdateStatic(liveRoot, stageClean, "33ea277", "new9999", false, null, out bakDir, out err, null);
                bool allUpdated = applyOk && !string.IsNullOrEmpty(bakDir) && Directory.Exists(bakDir)
                    && !Directory.Exists(stageClean)
                    && File.ReadAllText(Path.Combine(liveRoot, "version.txt")).Trim() == "new9999"
                    && LauncherForm.ReadLocalBuildSeqStatic(liveRoot, "new9999") == 999
                    && Sha256File(Path.Combine(bakDir, "version.txt")) == origHashes["version.txt"]
                    && Sha256File(prefsPath) == prefsOrigSha
                    && Sha256File(fakeOutputSentinel) == sentinelOrigSha;
                foreach (string rel in SyntheticRequiredFiles) {
                    string liveF = Path.Combine(liveRoot, rel.Replace('/', Path.DirectorySeparatorChar));
                    string expF = Path.Combine(newPkgSrc, rel.Replace('/', Path.DirectorySeparatorChar));
                    if (!File.Exists(liveF) || Sha256File(liveF) != Sha256File(expF)) allUpdated = false;
                }
                Assert(allUpdated, "upd_apply_clean_replace_preserves_prefs_and_output_sentinel", "bak=" + bakDir);
            }
        }

        private static void TestDirectionHUiAndAnimations(string workDir) {
            Console.WriteLine("=== [DIRECTION H UI] WPF Single-EXE Layout, Controls, States, Branding & Animation Pause ===");

            // 1. Exhaustive ambient animation pause truth table
            Assert(LauncherForm.ShouldRunAmbientAnimationStatic(true, false, false, true), "ui_h_anim_runs_when_active_normal_idle");
            Assert(!LauncherForm.ShouldRunAmbientAnimationStatic(false, false, false, true), "ui_h_anim_pauses_when_inactive");
            Assert(!LauncherForm.ShouldRunAmbientAnimationStatic(true, true, false, true), "ui_h_anim_pauses_when_minimized");
            Assert(!LauncherForm.ShouldRunAmbientAnimationStatic(true, false, true, true), "ui_h_anim_pauses_when_game_running");
            Assert(!LauncherForm.ShouldRunAmbientAnimationStatic(true, false, false, false), "ui_h_anim_pauses_when_os_disables_anim");

            // 2. Live WPF LauncherForm offscreen verification on an STA thread with isolated GTA6_TEST_LOCALAPPDATA
            string isoLocalApp = Path.Combine(workDir, "ui_h_localappdata");
            Directory.CreateDirectory(isoLocalApp);
            string prevLocalApp = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
            Exception staErr = null;

            var sta = new Thread(delegate() {
                try {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", isoLocalApp);
                    var form = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        // Fixed 960x580 borderless geometry
                        Assert(Math.Abs(form.Width - 960.0) < 0.1 && Math.Abs(form.Height - 580.0) < 0.1
                            && form.ResizeMode == System.Windows.ResizeMode.NoResize
                            && form.WindowStyle == System.Windows.WindowStyle.None,
                            "ui_h_fixed_960x580_borderless_window");

                        // Branding & zero legacy/forbidden leak in visible UI tree
                        string allText = form.CollectAllUiVisibleTextForAudit();
                        Assert(form.Title.StartsWith("Snap — 安装与启动器 (", StringComparison.Ordinal),
                            "ui_h_window_title_lowercase_snap", form.Title);
                        Assert(allText.IndexOf("GTA VI", StringComparison.OrdinalIgnoreCase) < 0
                            && allText.IndexOf("GTA6", StringComparison.OrdinalIgnoreCase) < 0
                            && allText.IndexOf("Rockstar", StringComparison.OrdinalIgnoreCase) < 0
                            && allText.IndexOf("dooms" + "day", StringComparison.OrdinalIgnoreCase) < 0
                            && allText.IndexOf("doomsdy", StringComparison.OrdinalIgnoreCase) < 0,
                            "ui_h_zero_forbidden_brand_strings");
                        Assert(form.HasEmbeddedSnapAssets && form.IsSnapCenterButtonVisible,
                            "ui_h_snap_unified_hand_and_center_button_present");

                        // Ready state & tab transitions keep fixed 960x580
                        form.InjectDemoUiStateForVerification("ready");
                        Assert(form.CurrentTab == LauncherTab.Home && !form.HasActiveError && !form.IsInlineLogVisible
                            && form.ConvertButtonText == "开始转译" && form.PlayButtonText == "开始游戏",
                            "ui_h_state_ready");

                        form.SwitchTab(LauncherTab.Config, false);
                        Assert(form.CurrentTab == LauncherTab.Config && Math.Abs(form.Height - 580.0) < 0.1,
                            "ui_h_switch_to_config_fixed_height");

                        // Fresh default pinned to Series X native 4K (3840x2160 @ 100%, no auto) with glowing 4K warning active
                        Assert(form.DisplayModeValue == "3840x2160"
                            && form.IsHome4kAlertVisible
                            && form.IsConfigRes4kHighlightActive,
                            "ui_h_fresh_default_native_4k_and_warning_active",
                            form.DisplayModeValue + "|home=" + form.IsHome4kAlertVisible + "|cfg=" + form.IsConfigRes4kHighlightActive);

                        // Config controls: 6 explicit display modes (no auto), custom resolution validation & apply, KBM & auto-update
                        Assert(form.DisplayModeComboCount == 6, "ui_h_display_combo_has_6_explicit_items");
                        form.SelectDisplayModeIndexForTest(5); // "自定义…"
                        Assert(form.IsCustomResInputVisible, "ui_h_custom_res_input_visible_on_select");
                        form.ApplyCustomResTextForTest("1921x1080");
                        Assert(form.GetDisplayModeStateForTest() == "3840x2160" && form.DisplayHintText.Contains("自定义分辨率无效"),
                            "ui_h_custom_res_rejects_odd_width");
                        form.ApplyCustomResTextForTest("2048x1152");
                        Assert(form.GetDisplayModeStateForTest() == "2048x1152" && !form.DisplayHintText.Contains("无效")
                            && !form.IsHome4kAlertVisible && !form.IsConfigRes4kHighlightActive,
                            "ui_h_custom_res_applies_valid_even");

                        form.SetMouseSensTextForTest("0.18");
                        form.SetInvertYForTest(true);
                        form.SetAutoUpdateForTest(false);
                        Assert(Math.Abs(form.MouseSensValue - 0.18) < 1e-6 && form.MouseInvertYValue && !form.AutoUpdateValue,
                            "ui_h_kbm_and_autoupdate_controls_update_state");

                        string savedPrefs = Path.Combine(isoLocalApp, "snap", "launcher_prefs.txt");
                        Assert(File.Exists(savedPrefs) && File.ReadAllText(savedPrefs, Encoding.UTF8).Contains("display_mode=2048x1152")
                            && File.ReadAllText(savedPrefs, Encoding.UTF8).Contains("sens=0.18")
                            && File.ReadAllText(savedPrefs, Encoding.UTF8).Contains("invert_y=1")
                            && File.ReadAllText(savedPrefs, Encoding.UTF8).Contains("auto_update=0"),
                            "ui_h_controls_persist_to_isolated_launcher_prefs");

                        // Help modal open & close
                        form.SetHelpModalVisible(true, false);
                        Assert(form.IsHelpModalOpen, "ui_h_help_modal_opens");
                        form.SetHelpModalVisible(false, false);
                        Assert(!form.IsHelpModalOpen, "ui_h_help_modal_closes");

                        // Shatter FX state (mid-disintegration frame + progress arc + hidden idle snap overlay)
                        form.InjectDemoUiStateForVerification("shatter");
                        Assert(form.CurrentTab == LauncherTab.Home && form.IsInlineLogVisible
                            && Math.Abs(form.CurrentProgressPermille - 380.0) < 0.1,
                            "ui_h_state_snap_shatter_fx");

                        // Converting state (62.4% + inline 3-line log + eclipse arc)
                        form.InjectDemoUiStateForVerification("converting");
                        Assert(form.CurrentTab == LauncherTab.Home && form.IsInlineLogVisible
                            && Math.Abs(form.CurrentProgressPermille - 624.0) < 0.1
                            && form.ConvertButtonText.Contains("62.4%"),
                            "ui_h_state_converting_62_4_pct");

                        // Complete state (▶ 开始游戏 enabled; manual update staged -> apply + top pill visible, auto-update toggle stays off/hidden)
                        form.InjectDemoUiStateForVerification("complete");
                        Assert(form.PlayButtonText == "▶ 开始游戏"
                            && form.IsApplyUpdateVisible && form.IsTopUpdatePillVisible && form.IsCheckUpdateVisible
                            && !form.AutoUpdateValue && !form.IsAutoUpdateToggleVisible
                            && Math.Abs(form.CurrentProgressPermille - 1000.0) < 0.1,
                            "ui_h_state_complete_and_manual_update_pill");

                        // Log view
                        form.InjectDemoUiStateForVerification("log");
                        Assert(form.CurrentTab == LauncherTab.Log && form.LogText.Contains("levels.rpf") && Math.Abs(form.Height - 580.0) < 0.1,
                            "ui_h_state_log_view_populated");

                        // Alert state
                        form.InjectDemoUiStateForVerification("alert");
                        Assert(form.CurrentTab == LauncherTab.Config && form.HasActiveError
                            && form.CurrentErrorText.Contains("重叠") && form.GpuInfoText.Contains("D3D12 增强屏障"),
                            "ui_h_state_alert_banner_and_hw_warnings");

                        // Live ambient storyboard begin / pause / resume lifecycle
                        form.SetWindowActiveForTest(true);
                        Assert(form.IsAmbientAnimationRunning, "ui_h_storyboard_starts_when_active");
                        form.SetWindowActiveForTest(false);
                        Assert(!form.IsAmbientAnimationRunning, "ui_h_storyboard_pauses_on_deactivate");
                        form.SetWindowActiveForTest(true);
                        Assert(form.IsAmbientAnimationRunning, "ui_h_storyboard_resumes_on_activate");
                        form.SetGameRunningState(true);
                        Assert(!form.IsAmbientAnimationRunning && form.IsGameRunningState, "ui_h_storyboard_pauses_on_game_run");
                        form.SetGameRunningState(false);
                        Assert(form.IsAmbientAnimationRunning && !form.IsGameRunningState, "ui_h_storyboard_resumes_on_game_exit");
                    } finally {
                        form.Close();
                    }
                } catch (Exception ex) {
                    staErr = ex;
                } finally {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLocalApp);
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join();
            Assert(staErr == null, "ui_h_sta_suite_completed_without_exception", staErr == null ? "" : staErr.ToString());
        }

        private static void TestLauncherI18n(string workDir) {
            Console.WriteLine("=== [I18N] Bilingual String Table, System Culture Default, Live Switching, Persistence & Zero-CJK Audit ===");

            LauncherLanguage prevLang = LauncherStrings.Current;
            CultureInfo prevCultureOv = LauncherForm.SystemUiCultureOverrideForTest;
            string prevEnvLang = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_LANG");
            string prevLocalApp = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");

            try {
                // 1. Exhaustive string table structural & zero-CJK EN audit
                List<string> tableIssues;
                LauncherStrings.AuditStringTable(out tableIssues);
                Assert(LauncherStrings.AllKeys.Count >= 200 && tableIssues.Count == 0,
                    "i18n_string_table_parity_placeholders_zero_cjk_zero_brand_leak",
                    tableIssues.Count == 0 ? ("keys=" + LauncherStrings.AllKeys.Count) : string.Join("; ", tableIssues.ToArray()));

                // 2. Default language resolution from CultureInfo (zh-* -> ZhCn, all others -> EnUs)
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("zh-CN")) == LauncherLanguage.ZhCn, "i18n_culture_zh_cn");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("zh-TW")) == LauncherLanguage.ZhCn, "i18n_culture_zh_tw");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("zh-HK")) == LauncherLanguage.ZhCn, "i18n_culture_zh_hk");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("zh-Hans")) == LauncherLanguage.ZhCn, "i18n_culture_zh_hans");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("zh")) == LauncherLanguage.ZhCn, "i18n_culture_zh_bare");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("en-US")) == LauncherLanguage.EnUs, "i18n_culture_en_us");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("en-GB")) == LauncherLanguage.EnUs, "i18n_culture_en_gb");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("ja-JP")) == LauncherLanguage.EnUs, "i18n_culture_ja_jp_fallback_en");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.GetCultureInfo("de-DE")) == LauncherLanguage.EnUs, "i18n_culture_de_de_fallback_en");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(CultureInfo.InvariantCulture) == LauncherLanguage.EnUs, "i18n_culture_invariant_fallback_en");
                Assert(LauncherStrings.ResolveDefaultLanguageFromCulture(null) == LauncherLanguage.EnUs, "i18n_culture_null_fallback_en");

                // 3. Language preference parsing, formatting & resolution
                Assert(LauncherStrings.ParseLanguagePref(null) == LauncherLanguagePref.Auto
                    && LauncherStrings.ParseLanguagePref("") == LauncherLanguagePref.Auto
                    && LauncherStrings.ParseLanguagePref("auto") == LauncherLanguagePref.Auto
                    && LauncherStrings.ParseLanguagePref("system") == LauncherLanguagePref.Auto
                    && LauncherStrings.ParseLanguagePref("invalid_xyz") == LauncherLanguagePref.Auto,
                    "i18n_pref_parse_auto_and_fallback");
                Assert(LauncherStrings.ParseLanguagePref("zh") == LauncherLanguagePref.ZhCn
                    && LauncherStrings.ParseLanguagePref("zh-CN") == LauncherLanguagePref.ZhCn
                    && LauncherStrings.ParseLanguagePref("chinese") == LauncherLanguagePref.ZhCn,
                    "i18n_pref_parse_zh");
                Assert(LauncherStrings.ParseLanguagePref("en") == LauncherLanguagePref.EnUs
                    && LauncherStrings.ParseLanguagePref("en-US") == LauncherLanguagePref.EnUs
                    && LauncherStrings.ParseLanguagePref("English") == LauncherLanguagePref.EnUs,
                    "i18n_pref_parse_en");
                Assert(LauncherStrings.ResolveEffectiveLanguage(LauncherLanguagePref.Auto, CultureInfo.GetCultureInfo("zh-CN")) == LauncherLanguage.ZhCn
                    && LauncherStrings.ResolveEffectiveLanguage(LauncherLanguagePref.Auto, CultureInfo.GetCultureInfo("en-US")) == LauncherLanguage.EnUs
                    && LauncherStrings.ResolveEffectiveLanguage(LauncherLanguagePref.EnUs, CultureInfo.GetCultureInfo("zh-CN")) == LauncherLanguage.EnUs
                    && LauncherStrings.ResolveEffectiveLanguage(LauncherLanguagePref.ZhCn, CultureInfo.GetCultureInfo("en-US")) == LauncherLanguage.ZhCn,
                    "i18n_effective_override_matrix");

                // 4. launcher_prefs.txt roundtrip & legacy backward compatibility
                var pLegacy = LauncherForm.ParseLauncherPrefsStatic("sens=0.09\ninvert_y=0\ndisplay_mode=auto\nauto_update=1\n");
                Assert(pLegacy.Language == "auto", "i18n_prefs_legacy_missing_language_defaults_auto");
                var pEn = new LauncherForm.LauncherPrefsData { Language = "en", DisplayMode = "1920x1080", MouseSens = 0.12 };
                string txtEn = LauncherForm.FormatLauncherPrefsStatic(pEn);
                Assert(txtEn.Contains("language=en") && LauncherForm.ParseLauncherPrefsStatic(txtEn).Language == "en",
                    "i18n_prefs_roundtrip_en");
                var pZh = new LauncherForm.LauncherPrefsData { Language = "zh" };
                string txtZh = LauncherForm.FormatLauncherPrefsStatic(pZh);
                Assert(txtZh.Contains("language=zh") && LauncherForm.ParseLauncherPrefsStatic(txtZh).Language == "zh",
                    "i18n_prefs_roundtrip_zh");

                // 5. English-mode backend formatters & adapter_probe missing-capability translation
                LauncherStrings.Current = LauncherLanguage.EnUs;
                string rawMissing = "100万级着色器可见视图堆(1M ViewHeap)、网格着色器(Mesh Shader)、DXR 1.1 光线追踪、增强屏障(Enhanced Barriers，需显卡驱动支持)、Wave32/Wave64 着色器波操作";
                string locMissingEn = LauncherStrings.LocalizeProbeMissing(LauncherLanguage.EnUs, rawMissing);
                string locMissingZh = LauncherStrings.LocalizeProbeMissing(LauncherLanguage.ZhCn, rawMissing);
                Assert(!LauncherStrings.ContainsCjk(locMissingEn)
                    && locMissingEn.Contains("Mesh Shaders")
                    && locMissingEn.Contains("DXR 1.1 Raytracing")
                    && locMissingEn.Contains("Enhanced Barriers")
                    && locMissingZh == rawMissing,
                    "i18n_adapter_probe_missing_localized_en_zero_cjk", locMissingEn);

                bool bm, tw, gw;
                string ram8En = LauncherForm.FormatRamStatusStatic(8UL * 1024 * 1024 * 1024, 4UL * 1024 * 1024 * 1024, out bm, out tw);
                string ram16En = LauncherForm.FormatRamStatusStatic(16UL * 1024 * 1024 * 1024, 10UL * 1024 * 1024 * 1024, out bm, out tw);
                string ram32En = LauncherForm.FormatRamStatusStatic(32UL * 1024 * 1024 * 1024, 22UL * 1024 * 1024 * 1024, out bm, out tw);
                string gpuNv8En = LauncherForm.FormatGpuAdvisoryNoteStatic(true, 8192, out gw);
                string exitOomEn = LauncherForm.FormatGameExitErrorStatic(unchecked((int)0xDEAD0001u));
                string exitOtherEn = LauncherForm.FormatGameExitErrorStatic(unchecked((int)0xC0000005u));
                string dispHint4kEn = LauncherForm.FormatDisplayModeHintStatic("3840x2160", 2560, 1440);
                string dispHintWinEn = LauncherForm.FormatDisplayModeHintStatic("1920x1080", 2560, 1440);
                string canonDisp, dispErrEn;
                int dw, dh;
                bool ok4kEn = LauncherForm.TryParseDisplayModeStatic("4K", out canonDisp, out dw, out dh, out dispErrEn);
                bool okBadEn = LauncherForm.TryParseDisplayModeStatic("1921x1080", out canonDisp, out dw, out dh, out dispErrEn);
                Assert(ok4kEn && !okBadEn && !string.IsNullOrEmpty(dispErrEn)
                    && !LauncherStrings.ContainsCjk(ram8En)
                    && !LauncherStrings.ContainsCjk(ram16En)
                    && !LauncherStrings.ContainsCjk(ram32En)
                    && !LauncherStrings.ContainsCjk(gpuNv8En)
                    && !LauncherStrings.ContainsCjk(exitOomEn) && exitOomEn.Contains("0xDEAD0001")
                    && !LauncherStrings.ContainsCjk(exitOtherEn) && exitOtherEn.Contains("0xC0000005")
                    && !LauncherStrings.ContainsCjk(dispHint4kEn)
                    && !LauncherStrings.ContainsCjk(dispHintWinEn)
                    && !LauncherStrings.ContainsCjk(dispErrEn),
                    "i18n_en_backend_formatters_zero_cjk");

                // 6. Live WPF LauncherForm STA tests: default OS culture, live toggle, persistence, reload & 7-state zero-CJK audit
                string i18nDir = Path.Combine(workDir, "i18n_sta");
                if (Directory.Exists(i18nDir)) Directory.Delete(i18nDir, true);
                Directory.CreateDirectory(i18nDir);
                Exception staErr = null;

                var sta = new Thread(delegate() {
                    try {
                        Environment.SetEnvironmentVariable("GTA6_LAUNCHER_LANG", null);
                        string rootPrefsPath = Path.Combine(AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/'), "launcher_prefs.txt");

                        // 6a. Clean en-US OS -> defaults to English
                        if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                        string laEn = Path.Combine(i18nDir, "la_en");
                        Directory.CreateDirectory(laEn);
                        Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", laEn);
                        LauncherForm.SystemUiCultureOverrideForTest = CultureInfo.GetCultureInfo("en-US");
                        var fEn = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                        try {
                            Assert(fEn.EffectiveLanguage == LauncherLanguage.EnUs
                                && fEn.LanguagePrefValue == LauncherLanguagePref.Auto
                                && fEn.Title.StartsWith("Snap — Installer & Launcher (", StringComparison.Ordinal)
                                && fEn.LanguageToggleButtonText == "ZH"
                                && fEn.ConvertButtonText == "Start Convert"
                                && fEn.PlayButtonText == "Launch Game",
                                "i18n_sta_default_en_us_os", fEn.Title + "|" + fEn.ConvertButtonText);
                        } finally {
                            fEn.Close();
                        }

                        // 6b. Clean ja-JP OS -> defaults to English
                        if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                        string laJa = Path.Combine(i18nDir, "la_ja");
                        Directory.CreateDirectory(laJa);
                        Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", laJa);
                        LauncherForm.SystemUiCultureOverrideForTest = CultureInfo.GetCultureInfo("ja-JP");
                        var fJa = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                        try {
                            Assert(fJa.EffectiveLanguage == LauncherLanguage.EnUs && fJa.LanguageToggleButtonText == "ZH",
                                "i18n_sta_default_ja_jp_os_falls_back_en");
                        } finally {
                            fJa.Close();
                        }

                        // 6c. Clean zh-TW OS -> defaults to Chinese, live toggle -> English -> persists -> reload remembers English -> toggle back to Chinese
                        if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                        string laZh = Path.Combine(i18nDir, "la_zh");
                        Directory.CreateDirectory(laZh);
                        Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", laZh);
                        LauncherForm.SystemUiCultureOverrideForTest = CultureInfo.GetCultureInfo("zh-TW");
                        var fZh = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                        try {
                            Assert(fZh.EffectiveLanguage == LauncherLanguage.ZhCn
                                && fZh.LanguageToggleButtonText == "EN"
                                && fZh.ConvertButtonText == "开始转译",
                                "i18n_sta_default_zh_tw_os");

                            // Click top-bar toggle: ZH -> EN (instant, no restart)
                            fZh.InjectDemoUiStateForVerification("ready");
                            fZh.ClickLanguageToggleForTest();
                            Assert(fZh.EffectiveLanguage == LauncherLanguage.EnUs
                                && fZh.LanguagePrefValue == LauncherLanguagePref.EnUs
                                && fZh.Title.StartsWith("Snap — Installer & Launcher (", StringComparison.Ordinal)
                                && fZh.LanguageToggleButtonText == "ZH"
                                && fZh.ConvertButtonText == "Start Convert"
                                && fZh.PlayButtonText == "Launch Game",
                                "i18n_sta_live_toggle_zh_to_en_instant", fZh.ConvertButtonText + "|" + fZh.PlayButtonText);

                            string prefsFile = Path.Combine(laZh, "snap", "launcher_prefs.txt");
                            Assert(File.Exists(prefsFile) && File.ReadAllText(prefsFile, Encoding.UTF8).Contains("language=en"),
                                "i18n_sta_live_toggle_persisted_en");

                            // Exhaustive zero-CJK + zero-forbidden-brand audit across all 10 UI states in English mode
                            string[] demoStates = new string[] { "ready", "shatter", "converting", "config", "log", "alert", "complete", "vault_modal", "shrink_modal" };
                            for (int si = 0; si < demoStates.Length; si++) {
                                fZh.InjectDemoUiStateForVerification(demoStates[si]);
                                string vis = fZh.CollectAllUiVisibleTextForAudit();
                                bool hasCjk = LauncherStrings.ContainsCjk(vis);
                                if (demoStates[si] == "log" && LauncherStrings.ContainsCjk(fZh.LogText)) hasCjk = true;
                                bool hasForbidden = vis.IndexOf("GTA VI", StringComparison.OrdinalIgnoreCase) >= 0
                                    || vis.IndexOf("GTA6", StringComparison.OrdinalIgnoreCase) >= 0
                                    || vis.IndexOf("Rockstar", StringComparison.OrdinalIgnoreCase) >= 0
                                    || vis.IndexOf("dooms" + "day", StringComparison.OrdinalIgnoreCase) >= 0
                                    || vis.IndexOf("doomsdy", StringComparison.OrdinalIgnoreCase) >= 0;
                                Assert(!hasCjk && !hasForbidden && Math.Abs(fZh.Width - 960.0) < 0.1 && Math.Abs(fZh.Height - 580.0) < 0.1,
                                    "i18n_sta_en_zero_cjk_state_" + demoStates[si],
                                    hasCjk ? FindFirstCjkLineForTest(vis + "\n" + fZh.LogText) : "");
                            }

                            // Config language ComboBox switching (Auto / ZhCn / EnUs)
                            Assert(fZh.LanguageComboCount == 3, "i18n_sta_config_language_combo_has_3_items");
                            fZh.SelectLanguageComboIndexForTest(0); // Auto -> zh-TW OS -> Chinese
                            Assert(fZh.LanguagePrefValue == LauncherLanguagePref.Auto && fZh.EffectiveLanguage == LauncherLanguage.ZhCn,
                                "i18n_sta_combo_select_auto_follows_zh_os");
                            fZh.SelectLanguageComboIndexForTest(2); // Explicit English
                            Assert(fZh.LanguagePrefValue == LauncherLanguagePref.EnUs && fZh.EffectiveLanguage == LauncherLanguage.EnUs,
                                "i18n_sta_combo_select_explicit_en");

                            // Help modal zero-CJK audit in English mode
                            fZh.InjectDemoUiStateForVerification("ready");
                            fZh.SetHelpModalVisible(true, false);
                            string visHelp = fZh.CollectAllUiVisibleTextForAudit();
                            Assert(!LauncherStrings.ContainsCjk(visHelp) && fZh.IsHelpModalOpen,
                                "i18n_sta_en_zero_cjk_help_modal",
                                LauncherStrings.ContainsCjk(visHelp) ? FindFirstCjkLineForTest(visHelp) : "");
                            fZh.SetHelpModalVisible(false, false);
                        } finally {
                            fZh.Close();
                        }

                        // 6d. Reload new LauncherForm on zh-CN OS (with only LocalAppData prefs, root prefs deleted) -> persisted language=en wins over OS culture
                        if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                        var fReload = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                        try {
                            Assert(fReload.EffectiveLanguage == LauncherLanguage.EnUs
                                && fReload.LanguagePrefValue == LauncherLanguagePref.EnUs
                                && fReload.ConvertButtonText == "Start Convert",
                                "i18n_sta_reload_persisted_en_overrides_zh_os");

                            // Live switch EN -> ZH persists language=zh
                            fReload.ClickLanguageToggleForTest();
                            Assert(fReload.EffectiveLanguage == LauncherLanguage.ZhCn
                                && fReload.LanguagePrefValue == LauncherLanguagePref.ZhCn
                                && fReload.ConvertButtonText == "开始转译"
                                && fReload.LanguageToggleButtonText == "EN",
                                "i18n_sta_live_toggle_en_to_zh_instant");
                            string prefsFile = Path.Combine(laZh, "snap", "launcher_prefs.txt");
                            Assert(File.ReadAllText(prefsFile, Encoding.UTF8).Contains("language=zh"),
                                "i18n_sta_live_toggle_persisted_zh");
                        } finally {
                            fReload.Close();
                            if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                        }
                    } catch (Exception ex) {
                        staErr = ex;
                    }
                });
                sta.SetApartmentState(ApartmentState.STA);
                sta.Start();
                sta.Join();
                Assert(staErr == null, "i18n_sta_suite_completed_without_exception", staErr == null ? "" : staErr.ToString());
            } finally {
                Environment.SetEnvironmentVariable("GTA6_LAUNCHER_LANG", prevEnvLang);
                Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLocalApp);
                LauncherForm.SystemUiCultureOverrideForTest = prevCultureOv;
                LauncherStrings.Current = prevLang;
            }
        }

        private static void TestDiskCleanupAndDuplicateCookedGuard(string workDir) {
            Console.WriteLine("=== [0.1.3a CLEANUP & DUP-GUARD] Existing Cooked Detection, Stale Cleanup & Save Preservation ===");
            string dir = Path.Combine(workDir, "cleanup_dup_guard_013a");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            // 1. HasExistingCookedDataStatic detects both complete and interrupted/partial installs
            string emptyDir = Path.Combine(dir, "empty");
            Directory.CreateDirectory(emptyDir);
            Assert(!LauncherForm.HasExistingCookedDataStatic(emptyDir), "cleanup_has_cooked_false_on_empty");

            string partialCkDir = Path.Combine(dir, "partial_ck");
            Directory.CreateDirectory(Path.Combine(partialCkDir, "build", "checkpoints"));
            File.WriteAllText(Path.Combine(partialCkDir, "build", "checkpoints", "rpf_levels.rpf.done"), "tok", new UTF8Encoding(false));
            Assert(LauncherForm.HasExistingCookedDataStatic(partialCkDir), "cleanup_has_cooked_true_on_partial_rpf_done");

            string partialRpfDir = Path.Combine(dir, "partial_rpf");
            Directory.CreateDirectory(Path.Combine(partialRpfDir, "assets"));
            File.WriteAllText(Path.Combine(partialRpfDir, "assets", "levels.rpf"), "partial", new UTF8Encoding(false));
            Assert(LauncherForm.HasExistingCookedDataStatic(partialRpfDir), "cleanup_has_cooked_true_on_levels_rpf");

            string fullDir = Path.Combine(dir, "snap-0.1.3");
            Directory.CreateDirectory(Path.Combine(fullDir, "assets"));
            Directory.CreateDirectory(Path.Combine(fullDir, "build", "checkpoints"));
            File.WriteAllText(Path.Combine(fullDir, "assets", "snap.exe"), "exe", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fullDir, "assets", "pc_rpf9_signatures.tsv"), "sig", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(fullDir, "build", "checkpoints", "step7.done"), "tok", new UTF8Encoding(false));
            Assert(LauncherForm.HasExistingCookedDataStatic(fullDir), "cleanup_has_cooked_true_on_full");

            // 2. TryAutoDetectExistingCookedDirStatic finds sibling highest-scored cooked install & respects exclusions
            string newLauncherDir = Path.Combine(dir, "snap-0.1.3a");
            Directory.CreateDirectory(newLauncherDir);
            string detected = LauncherForm.TryAutoDetectExistingCookedDirStatic(newLauncherDir, "", "", null, false);
            Assert(string.Equals(detected, fullDir, StringComparison.OrdinalIgnoreCase),
                "cleanup_autodetect_finds_best_sibling_cooked_dir", "detected=" + (detected ?? "null"));

            string detectedExclFull = LauncherForm.TryAutoDetectExistingCookedDirStatic(newLauncherDir, fullDir, partialCkDir, null, false);
            Assert(string.Equals(detectedExclFull, partialRpfDir, StringComparison.OrdinalIgnoreCase),
                "cleanup_autodetect_respects_excluded_output_and_source", "detected=" + (detectedExclFull ?? "null"));

            // 3. CleanupStaleConversionFilesStatic deletes temps/obsolete caches/update leftovers, preserves cooked assets & saves/playtests
            string cleanRoot = Path.Combine(dir, "stale_clean_case");
            string cAssets = Path.Combine(cleanRoot, "assets");
            string cBuild = Path.Combine(cleanRoot, "build");
            string cSaves = Path.Combine(cBuild, "saves");
            string cPlaytests = Path.Combine(cBuild, "playtests", "session_1");
            string cToolsTmp = Path.Combine(cBuild, "tools_tmp");
            string cEmb = Path.Combine(cBuild, "emb_shaders");
            string cUpd = Path.Combine(cleanRoot, "update");
            Directory.CreateDirectory(Path.Combine(cAssets, "data", "ttdb"));
            Directory.CreateDirectory(cSaves);
            Directory.CreateDirectory(cPlaytests);
            Directory.CreateDirectory(Path.Combine(cToolsTmp, "sub"));
            Directory.CreateDirectory(cEmb);
            Directory.CreateDirectory(Path.Combine(cUpd, "backup_old"));
            Directory.CreateDirectory(Path.Combine(cUpd, "backup_new"));
            Directory.SetCreationTimeUtc(Path.Combine(cUpd, "backup_old"), new DateTime(2026, 12, 20, 0, 0, 0, DateTimeKind.Utc));
            Directory.SetCreationTimeUtc(Path.Combine(cUpd, "backup_new"), new DateTime(2026, 12, 29, 0, 0, 0, DateTimeKind.Utc));

            // Files that MUST be cleaned
            string staleRpfTmp = Path.Combine(cAssets, "levels.rpf.pc_tmp");
            string staleTtpfTmp = Path.Combine(cAssets, "data", "ttdb", "x.ttpf.v2_tmp");
            string staleTtpfBak = Path.Combine(cAssets, "data", "ttdb", "x.ttpf.v2_bak");
            string staleCopyTmp = Path.Combine(cAssets, "static.bin.copy_tmp");
            string legacyExe = Path.Combine(cAssets, "gta6_win.exe");
            string legacyPak = Path.Combine(cAssets, "shaders.w64.dxil.pak");
            string legacyAssetsPso = Path.Combine(cAssets, "pso_cache_w64_v5.bin");
            string staleToolsTmpFile = Path.Combine(cToolsTmp, "shader_work.pak");
            string staleEmbTmp = Path.Combine(cEmb, "embedded_sh0_w64.bin.pc_tmp");
            string legacyV5Pso = Path.Combine(cBuild, "pso_cache_w64_v5.bin");
            string wrongWavePso = Path.Combine(cBuild, "pso_cache_w32_v6.bin");
            string legacyHotDescs = Path.Combine(cBuild, "pso_hot_descs_w64.bin");
            string staleUpdPart = Path.Combine(cUpd, "dl.part");
            File.WriteAllBytes(staleRpfTmp, new byte[4096]);
            File.WriteAllBytes(staleTtpfTmp, new byte[1024]);
            File.WriteAllBytes(staleTtpfBak, new byte[1024]);
            File.WriteAllBytes(staleCopyTmp, new byte[512]);
            File.WriteAllBytes(legacyExe, new byte[512]);
            File.WriteAllBytes(legacyPak, new byte[2048]);
            File.WriteAllBytes(legacyAssetsPso, new byte[1024]);
            File.WriteAllBytes(staleToolsTmpFile, new byte[2048]);
            File.WriteAllBytes(Path.Combine(cToolsTmp, "sub", "nested.tmp"), new byte[256]);
            File.WriteAllBytes(staleEmbTmp, new byte[512]);
            File.WriteAllBytes(legacyV5Pso, new byte[1024]);
            File.WriteAllBytes(wrongWavePso, new byte[1024]);
            File.WriteAllBytes(legacyHotDescs, new byte[512]);
            File.WriteAllBytes(staleUpdPart, new byte[1024]);
            File.WriteAllBytes(Path.Combine(cUpd, "backup_old", "a.bin"), new byte[256]);
            File.WriteAllBytes(Path.Combine(cUpd, "backup_new", "b.bin"), new byte[256]);

            // Files that MUST be preserved
            string validRpf = Path.Combine(cAssets, "levels.rpf");
            string validPso = Path.Combine(cBuild, "pso_cache_w64_v6.bin");
            string validEmb = Path.Combine(cEmb, "embedded_sh0_w64.bin");
            string userSave = Path.Combine(cSaves, "SGTA60001");
            string userMark = Path.Combine(cPlaytests, "frame.png");
            File.WriteAllText(validRpf, "KEEP_RPF", new UTF8Encoding(false));
            File.WriteAllText(validPso, "KEEP_PSO_W64_V6", new UTF8Encoding(false));
            File.WriteAllText(validEmb, "KEEP_EMB", new UTF8Encoding(false));
            File.WriteAllText(userSave, "KEEP_USER_SAVE", new UTF8Encoding(false));
            File.WriteAllText(userMark, "KEEP_USER_PLAYTEST", new UTF8Encoding(false));

            int cleanCnt;
            long freed = LauncherForm.CleanupStaleConversionFilesStatic(cAssets, cBuild, cleanRoot, 64, true, out cleanCnt, null);
            Assert(cleanCnt >= 14 && freed > 0
                && !File.Exists(staleRpfTmp) && !File.Exists(staleTtpfTmp) && !File.Exists(staleTtpfBak)
                && !File.Exists(staleCopyTmp) && !File.Exists(legacyExe) && !File.Exists(legacyPak)
                && !File.Exists(legacyAssetsPso) && !File.Exists(staleToolsTmpFile) && !File.Exists(staleEmbTmp)
                && !File.Exists(legacyV5Pso) && !File.Exists(wrongWavePso) && !File.Exists(legacyHotDescs)
                && !File.Exists(staleUpdPart) && !Directory.Exists(Path.Combine(cUpd, "backup_old"))
                && Directory.Exists(Path.Combine(cUpd, "backup_new")),
                "cleanup_stale_files_removes_all_temps_legacy_and_old_update_backups", "cnt=" + cleanCnt + " bytes=" + freed);
            Assert(File.Exists(validRpf) && File.Exists(validPso) && File.Exists(validEmb)
                && File.Exists(userSave) && File.ReadAllText(userSave) == "KEEP_USER_SAVE"
                && File.Exists(userMark) && File.ReadAllText(userMark) == "KEEP_USER_PLAYTEST",
                "cleanup_stale_files_preserves_cooked_active_pso_saves_and_playtests");

            // 4. CleanupObsoleteTtpfOutputsStatic deletes uncheckpointed/mismatched packs while preserving valid matched packs
            string s3Dir = Path.Combine(dir, "step3_obsolete_ttpf");
            string s3Assets = Path.Combine(s3Dir, "assets");
            string s3Cp = Path.Combine(s3Dir, "checkpoints");
            Directory.CreateDirectory(Path.Combine(s3Assets, "data", "ttdb"));
            Directory.CreateDirectory(s3Cp);
            string relDone = "data/ttdb/keep.ttpf";
            string relStale = "data/ttdb/stale.ttpf";
            string dstDone = Path.Combine(s3Assets, relDone.Replace('/', '\\'));
            string dstStale = Path.Combine(s3Assets, relStale.Replace('/', '\\'));
            File.WriteAllBytes(dstDone, new byte[2048]);
            File.WriteAllBytes(dstStale, new byte[4096]);
            File.WriteAllBytes(dstStale + ".v2_tmp", new byte[1024]);
            string tok = "v4-pcv2:s3:test";
            File.WriteAllText(LauncherForm.GetTtpfPackMarkerPath(s3Cp, relDone), tok, new UTF8Encoding(false));
            File.WriteAllText(LauncherForm.GetTtpfPackMarkerPath(s3Cp, relStale), "v3:s3:old", new UTF8Encoding(false));
            int s3Del;
            long s3Freed = LauncherForm.CleanupObsoleteTtpfOutputsStatic(new string[] { relDone, relStale }, s3Assets, s3Cp, tok, out s3Del, null);
            Assert(s3Del == 2 && s3Freed == 5120 && File.Exists(dstDone) && !File.Exists(dstStale) && !File.Exists(dstStale + ".v2_tmp"),
                "cleanup_obsolete_ttpf_deletes_unmatched_preserves_done", "del=" + s3Del + " freed=" + s3Freed);

            // 5. CleanupOldCookedInstallKeepSavesStatic cleans old cooked dir (and preserves launcher DLLs if mixed + ALWAYS preserves saves/playtests)
            string oldPkgDir = Path.Combine(dir, "old_launcher_with_cooked");
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "tools"));
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "assets", "streamline"));
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "assets", "movies_pc"));
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "build", "checkpoints"));
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "build", "saves"));
            Directory.CreateDirectory(Path.Combine(oldPkgDir, "build", "playtests"));
            File.WriteAllText(Path.Combine(oldPkgDir, "SnapLauncher.exe"), "launcher", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(oldPkgDir, "assets", "snap_native.dll"), "KEEP_NATIVE_DLL", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(oldPkgDir, "assets", "streamline", "sl.interposer.dll"), "KEEP_SL", new UTF8Encoding(false));
            File.WriteAllBytes(Path.Combine(oldPkgDir, "assets", "levels.rpf"), new byte[8192]);
            File.WriteAllBytes(Path.Combine(oldPkgDir, "assets", "movies_pc", "intro.mp4"), new byte[4096]);
            File.WriteAllText(Path.Combine(oldPkgDir, "build", "checkpoints", "step2.done"), "tok", new UTF8Encoding(false));
            File.WriteAllBytes(Path.Combine(oldPkgDir, "build", "pso_cache_w64_v6.bin"), new byte[2048]);
            File.WriteAllText(Path.Combine(oldPkgDir, "build", "saves", "save0.dat"), "MY_SAVE", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(oldPkgDir, "build", "playtests", "clip.mp4"), "MY_CLIP", new UTF8Encoding(false));

            long oldFreed = LauncherForm.CleanupOldCookedInstallKeepSavesStatic(oldPkgDir, null);
            Assert(oldFreed >= 14336
                && !File.Exists(Path.Combine(oldPkgDir, "assets", "levels.rpf"))
                && !Directory.Exists(Path.Combine(oldPkgDir, "assets", "movies_pc"))
                && !Directory.Exists(Path.Combine(oldPkgDir, "build", "checkpoints"))
                && !File.Exists(Path.Combine(oldPkgDir, "build", "pso_cache_w64_v6.bin"))
                && File.Exists(Path.Combine(oldPkgDir, "assets", "snap_native.dll"))
                && File.Exists(Path.Combine(oldPkgDir, "assets", "streamline", "sl.interposer.dll"))
                && File.ReadAllText(Path.Combine(oldPkgDir, "build", "saves", "save0.dat")) == "MY_SAVE"
                && File.ReadAllText(Path.Combine(oldPkgDir, "build", "playtests", "clip.mp4")) == "MY_CLIP",
                "cleanup_old_cooked_dir_frees_game_files_preserves_saves_playtests_and_launcher_dlls", "freed=" + oldFreed);
        }

        private static long MeasureTreeBytesForTest(string dir) {
            if (!Directory.Exists(dir)) return 0L;
            long sum = 0L;
            foreach (string f in Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories)) {
                sum += new FileInfo(f).Length;
            }
            return sum;
        }

        private static void TestPlayerDiskFootprintRound2(string workDir) {
            Console.WriteLine("=== [R2 PLAYER DISK FOOTPRINT] Multi-Volume Budgeter, CoW/NTFS Fallback, Low-Peak Serialized Staging & Rollback ===");
            string dir = Path.Combine(workDir, "r2_player_disk_footprint");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            const long GiB = DiskSpaceBudgeter.GiB;

            // Helper: deterministic simulated volume provider for cross-FS / multi-volume matrix testing
            Func<string, VolumeDescriptor> makeRefsSameVolProvider = delegate(string p) {
                if (p != null && p.StartsWith(@"C:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor {
                        VolumeKey = @"\\?\Volume{SIM-C}\", RootPath = @"C:\", FileSystemName = "NTFS",
                        ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 20L * GiB, IsReady = true
                    };
                }
                return new VolumeDescriptor {
                    VolumeKey = @"\\?\Volume{SIM-D-REFS}\", RootPath = @"D:\", FileSystemName = "ReFS",
                    ClusterBytes = 65536u, SupportsBlockCloning = true, FreeBytes = 350L * GiB, IsReady = true
                };
            };

            Func<string, VolumeDescriptor> makeNtfsSameVolProvider = delegate(string p) {
                if (p != null && p.StartsWith(@"C:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor {
                        VolumeKey = @"\\?\Volume{SIM-C}\", RootPath = @"C:\", FileSystemName = "NTFS",
                        ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 20L * GiB, IsReady = true
                    };
                }
                return new VolumeDescriptor {
                    VolumeKey = @"\\?\Volume{SIM-D-NTFS}\", RootPath = @"D:\", FileSystemName = "NTFS",
                    ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 350L * GiB, IsReady = true
                };
            };

            Func<string, VolumeDescriptor> makeCrossVol4Provider = delegate(string p) {
                if (p != null && p.StartsWith(@"C:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor {
                        VolumeKey = @"\\?\Volume{SIM-C}\", RootPath = @"C:\", FileSystemName = "NTFS",
                        ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 20L * GiB, IsReady = true
                    };
                }
                if (p != null && p.StartsWith(@"E:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor {
                        VolumeKey = @"\\?\Volume{SIM-E-SRC}\", RootPath = @"E:\", FileSystemName = "ReFS",
                        ClusterBytes = 65536u, SupportsBlockCloning = true, FreeBytes = 50L * GiB, IsReady = true
                    };
                }
                if (p != null && p.StartsWith(@"F:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor {
                        VolumeKey = @"\\?\Volume{SIM-F-LNCH}\", RootPath = @"F:\", FileSystemName = "NTFS",
                        ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 10L * GiB, IsReady = true
                    };
                }
                return new VolumeDescriptor {
                    VolumeKey = @"\\?\Volume{SIM-D-OUT}\", RootPath = @"D:\", FileSystemName = "ReFS",
                    ClusterBytes = 65536u, SupportsBlockCloning = true, FreeBytes = 350L * GiB, IsReady = true
                };
            };

            // 1. Fresh install on same-volume ReFS/Dev Drive: Candidate saves 57.50 GiB via independent CoW (zero source dependency)
            bool[] allPending = new bool[] { false, true, true, true, true, true, true, true, true };
            var freshRefsDef = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"D:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = false, PendingSteps = allPending,
                VolumeProvider = makeRefsSameVolProvider
            });
            var freshRefsCand = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"D:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = true, PendingSteps = allPending,
                VolumeProvider = makeRefsSameVolProvider
            });
            Assert(freshRefsDef.SameSourceAndOutputVolume && freshRefsCand.SameSourceAndOutputVolume,
                "r2_budget_same_vol_refs_detected");
            Assert(freshRefsDef.CowStatus == CowCapability.NotRequested && freshRefsDef.OutputVolume.CowSavedBytes == 0,
                "r2_budget_default_disables_cow");
            long expectedRefsCowSaved = DiskSpaceBudgeter.EstimateClusterAllocatedBytes(DiskSpaceBudgeter.Step2StaticTotalBytes, 65536u, 21);
            Assert(freshRefsCand.CowStatus == CowCapability.SupportedByVolumeFlags
                && freshRefsCand.OutputVolume.CowSavedBytes == expectedRefsCowSaved
                && !freshRefsCand.DependsOnSourceDirAfterInstall,
                "r2_budget_candidate_refs_same_vol_saves_57_50GiB_independent_no_src_dep",
                string.Format(CultureInfo.InvariantCulture, "saved={0:F3}GiB", freshRefsCand.OutputVolume.CowSavedBytes / (double)GiB));
            // Source 208.73 GiB + Launcher 0.19 GiB already held on D:\ MUST NEVER be included in MinRequiredFreeBeforeStartBytes
            Assert(freshRefsDef.OutputVolume.AlreadyHeldBytes == (DiskSpaceBudgeter.SourceFullDirBytes + DiskSpaceBudgeter.LauncherExtractedBytes)
                && freshRefsDef.OutputVolume.MinRequiredFreeBeforeStartBytes < 300L * GiB
                && freshRefsCand.OutputVolume.MinRequiredFreeBeforeStartBytes < 245L * GiB
                && (freshRefsDef.TotalFinalPcNetNewBytes - freshRefsCand.TotalFinalPcNetNewBytes) == expectedRefsCowSaved,
                "r2_budget_source_never_double_counted_and_refs_min_free_drops_by_57_5GiB",
                string.Format(CultureInfo.InvariantCulture, "defReq={0:F2}G candReq={1:F2}G",
                    freshRefsDef.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB,
                    freshRefsCand.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB));
            // Legacy 320 GiB gate cleanly separated from real simultaneous write peak
            Assert(freshRefsDef.LegacyLauncherGateBytes == 320L * GiB
                && freshRefsDef.OutputVolume.PeakSimultaneousExtraBytes < 300L * GiB
                && freshRefsCand.TotalUncommittedInFlightPeakBytes < freshRefsDef.TotalUncommittedInFlightPeakBytes,
                "r2_budget_separates_legacy_320GiB_gate_and_cuts_inflight_peak",
                string.Format(CultureInfo.InvariantCulture, "defInFlight={0:F2}G candInFlight={1:F2}G",
                    freshRefsDef.TotalUncommittedInFlightPeakBytes / (double)GiB,
                    freshRefsCand.TotalUncommittedInFlightPeakBytes / (double)GiB));

            // 2. Fresh install on same-volume NTFS: Candidate MUST NOT fake CoW savings (0 GiB CoW, honest fallback)
            var freshNtfsCand = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"D:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = true, PendingSteps = allPending,
                VolumeProvider = makeNtfsSameVolProvider
            });
            Assert(freshNtfsCand.CowStatus == CowCapability.UnsupportedFileSystem
                && freshNtfsCand.OutputVolume.CowSavedBytes == 0
                && freshNtfsCand.OutputVolume.PeakSimultaneousExtraBytes < freshRefsDef.OutputVolume.PeakSimultaneousExtraBytes,
                "r2_budget_ntfs_same_vol_zero_fake_cow_and_lower_transient_peak",
                string.Format(CultureInfo.InvariantCulture, "ntfsCandReq={0:F2}G",
                    freshNtfsCand.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB));

            // 3. Cross-volume (even ReFS->ReFS) + 3rd volume C: (TEMP+LocalAppData) + 4th volume F: (Launcher)
            var cross4Cand = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = true, PendingSteps = allPending,
                VolumeProvider = makeCrossVol4Provider
            });
            Assert(!cross4Cand.SameSourceAndOutputVolume
                && cross4Cand.CowStatus == CowCapability.CrossVolume
                && cross4Cand.OutputVolume.CowSavedBytes == 0
                && cross4Cand.Volumes.Count == 4
                && cross4Cand.AllVolumesSufficient,
                "r2_budget_cross_vol_4_volumes_tracked_and_no_cross_vol_cow",
                "vols=" + cross4Cand.Volumes.Count);

            // 4. Independent low-space failure on 3rd volume (C:\ LocalAppData/TEMP) even when D:\ has 500 GiB free
            var lowC = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = true, PendingSteps = allPending,
                VolumeProvider = delegate(string p) {
                    var v = makeCrossVol4Provider(p);
                    if (v.RootPath == @"C:\") v.FreeBytes = 2L * GiB; // below 4.25G + 1.5G safety
                    return v;
                }
            });
            Assert(!lowC.AllVolumesSufficient
                && lowC.PrimaryDeficitVolume != null
                && lowC.PrimaryDeficitVolume.RootPath == @"C:\"
                && lowC.PrimaryDeficitVolume.DeficitBytes > 0,
                "r2_budget_catches_3rd_volume_localappdata_deficit_independently",
                "deficitVol=" + (lowC.PrimaryDeficitVolume != null ? lowC.PrimaryDeficitVolume.RootPath : "null"));

            // 5. Boundary check on Launcher 4th volume (F:\) exact -1 byte vs exact 0 deficit
            var launcherOnlyPlan = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.ManualLauncherUpdateOnly, SpaceSavingMode = true,
                PendingSteps = new bool[9],
                VolumeProvider = makeCrossVol4Provider
            });
            long fExactReq = 0;
            foreach (var vb in launcherOnlyPlan.Volumes) {
                if (vb.RootPath == @"F:\") fExactReq = vb.MinRequiredFreeBeforeStartBytes;
            }
            var lowFMinus1 = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.ManualLauncherUpdateOnly, SpaceSavingMode = true,
                PendingSteps = new bool[9],
                VolumeProvider = delegate(string p) {
                    var v = makeCrossVol4Provider(p);
                    if (v.RootPath == @"F:\") v.FreeBytes = fExactReq - 1L;
                    return v;
                }
            });
            var okFExact = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.ManualLauncherUpdateOnly, SpaceSavingMode = true,
                PendingSteps = new bool[9],
                VolumeProvider = delegate(string p) {
                    var v = makeCrossVol4Provider(p);
                    if (v.RootPath == @"F:\") v.FreeBytes = fExactReq;
                    return v;
                }
            });
            Assert(fExactReq > 0 && !lowFMinus1.AllVolumesSufficient && lowFMinus1.PrimaryDeficitVolume.DeficitBytes == 1L
                && okFExact.AllVolumesSufficient,
                "r2_budget_exact_boundary_minus1_fails_exact_passes",
                "fExactReq=" + fExactReq);

            // 6. Existing player scenarios: Step 6+7+8 update, Step 3 v1->v2 upgrade, and Step 2+4 Repair
            long[] fullExisting = new long[9];
            fullExisting[2] = DiskSpaceBudgeter.Step2CookedRpfTotalBytes + DiskSpaceBudgeter.Step2StaticTotalBytes;
            fullExisting[3] = DiskSpaceBudgeter.Step3TtpfV2TotalBytes;
            fullExisting[4] = DiskSpaceBudgeter.Step4G6rgTotalBytes;
            fullExisting[5] = DiskSpaceBudgeter.Step5MoviesTotalBytes;
            fullExisting[6] = DiskSpaceBudgeter.Step6ShadersFinalBytes;
            fullExisting[7] = DiskSpaceBudgeter.Step7BinariesFinalBytes;
            fullExisting[8] = DiskSpaceBudgeter.Step8BuildPsoFinalBytes;

            var upd678 = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.InPlaceUpdate, SpaceSavingMode = true,
                PendingSteps = new bool[] { false, false, false, false, false, false, true, true, true },
                ExistingStepBytes = fullExisting, ExistingStaticReusableBytes = DiskSpaceBudgeter.Step2StaticTotalBytes,
                VolumeProvider = makeCrossVol4Provider
            });
            Assert(upd678.OutputVolume.MinRequiredFreeBeforeStartBytes < 4L * GiB
                && upd678.LegacyLauncherGateBytes > 25L * GiB,
                "r2_budget_update_s678_exact_3GiB_vs_legacy_28_8GiB",
                string.Format(CultureInfo.InvariantCulture, "actualReq={0:F2}G legacy={1:F2}G",
                    upd678.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB,
                    upd678.LegacyLauncherGateBytes / (double)GiB));

            long[] v1Existing = (long[])fullExisting.Clone();
            v1Existing[3] = DiskSpaceBudgeter.LegacyV1TtpfTotalBytes;
            var updV1ToV2 = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.InPlaceUpdate, SpaceSavingMode = true,
                PendingSteps = new bool[] { false, false, false, true, false, false, false, true, true },
                ExistingStepBytes = v1Existing, ExistingStaticReusableBytes = DiskSpaceBudgeter.Step2StaticTotalBytes,
                VolumeProvider = makeCrossVol4Provider
            });
            Assert(updV1ToV2.OutputVolume.MinRequiredFreeBeforeStartBytes > 10L * GiB
                && updV1ToV2.OutputVolume.MinRequiredFreeBeforeStartBytes < 13L * GiB
                && updV1ToV2.LegacyLauncherGateBytes > 30L * GiB,
                "r2_budget_update_ttpf_v1_to_v2_accounts_for_6_35G_growth_plus_3_24G_single_pack",
                string.Format(CultureInfo.InvariantCulture, "v1ToV2Req={0:F2}G legacy={1:F2}G",
                    updV1ToV2.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB,
                    updV1ToV2.LegacyLauncherGateBytes / (double)GiB));

            var repairDef = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.Repair, SpaceSavingMode = false,
                PendingSteps = new bool[] { false, true, true, false, true, false, false, false, false },
                ExistingStepBytes = fullExisting, ExistingStaticReusableBytes = DiskSpaceBudgeter.Step2StaticTotalBytes,
                VolumeProvider = makeCrossVol4Provider
            });
            var repairCand = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.Repair, SpaceSavingMode = true,
                PendingSteps = new bool[] { false, true, true, false, true, false, false, false, false },
                ExistingStepBytes = fullExisting, ExistingStaticReusableBytes = DiskSpaceBudgeter.Step2StaticTotalBytes,
                VolumeProvider = makeCrossVol4Provider
            });
            Assert(repairDef.SafeReplaceRepairPeakBytes > 155L * GiB
                && repairCand.SafeReplaceRepairPeakBytes < 85L * GiB
                && (repairDef.SafeReplaceRepairPeakBytes - repairCand.SafeReplaceRepairPeakBytes) > 75L * GiB,
                "r2_budget_repair_safe_replace_peak_drops_from_161GiB_to_82GiB",
                string.Format(CultureInfo.InvariantCulture, "def={0:F2}G cand={1:F2}G",
                    repairDef.SafeReplaceRepairPeakBytes / (double)GiB,
                    repairCand.SafeReplaceRepairPeakBytes / (double)GiB));

            // 7. Volume change re-budgeting: same-vol ReFS -> cross-vol drops CoW and increases required free by 57.5 GiB
            var movedCross = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"E:\Snap", LauncherRootDir = @"F:\launcher",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = true, PendingSteps = allPending,
                VolumeProvider = delegate(string p) {
                    var v = makeCrossVol4Provider(p);
                    if (p != null && p.StartsWith(@"E:\", StringComparison.OrdinalIgnoreCase)) v.FreeBytes = 350L * GiB;
                    return v;
                }
            });
            Assert(!movedCross.SameSourceAndOutputVolume
                && movedCross.OutputVolume.CowSavedBytes == 0
                && (movedCross.TotalFinalPcNetNewBytes - freshRefsCand.TotalFinalPcNetNewBytes) == expectedRefsCowSaved,
                "r2_budget_volume_change_recalculates_and_disables_cow");

            // 8. Real NTFS live CoW probe & fallback + source immutability + distinct File ID (zero hardlink!)
            string srcDir = Path.Combine(dir, "ro_source");
            string outDir = Path.Combine(dir, "pc_output");
            string tmpProbeDir = Path.Combine(outDir, "build", "tools_tmp");
            string ckDir = Path.Combine(outDir, "build", "checkpoints");
            Directory.CreateDirectory(srcDir);
            Directory.CreateDirectory(tmpProbeDir);
            Directory.CreateDirectory(ckDir);

            string srcStatic = Path.Combine(srcDir, "audio_sample.rpf");
            byte[] samplePayload = new byte[2 * 1024 * 1024]; // 2 MiB
            for (int i = 0; i < samplePayload.Length; i++) samplePayload[i] = (byte)((i * 31 + 17) & 0xFF);
            File.WriteAllBytes(srcStatic, samplePayload);
            DateTime pinnedUtc = new DateTime(2025, 11, 15, 8, 30, 0, DateTimeKind.Utc);
            File.SetLastWriteTimeUtc(srcStatic, pinnedUtc);
            File.SetAttributes(srcStatic, FileAttributes.ReadOnly);
            string origSha = Sha256File(srcStatic);
            FileAttributes origAttr = File.GetAttributes(srcStatic);

            try {
                // Live volume descriptor & CoW probe on real local drive (NTFS on dev host, or ReFS if run on ReFS)
                VolumeDescriptor realVol = NativeWin32.TryGetVolumeDescriptor(outDir);
                Assert(realVol != null && realVol.IsReady && realVol.ClusterBytes >= 512u,
                    "r2_real_os_volume_descriptor_valid",
                    realVol == null ? "null" : (realVol.FileSystemName + " cluster=" + realVol.ClusterBytes + " cow=" + realVol.SupportsBlockCloning));

                string probeDetail;
                CowCapability liveProbe = NativeWin32.ProbeCowBlockCloning(realVol, realVol, tmpProbeDir, true, out probeDetail);
                if (!realVol.SupportsBlockCloning) {
                    Assert(liveProbe == CowCapability.UnsupportedFileSystem,
                        "r2_real_ntfs_cow_probe_fails_closed_to_unsupported", probeDetail);
                } else {
                    Assert(liveProbe == CowCapability.VerifiedLive,
                        "r2_real_refs_cow_probe_verified_live", probeDetail);
                }

                // Real NTFS fallback via CopyOrCloneStaticFileStatic (allowCowClone=true on NTFS falls back cleanly!)
                string dstStatic = Path.Combine(outDir, "assets", "audio_sample.rpf");
                string staticMarker = Path.Combine(ckDir, "static_audio_sample.done");
                var fallbackLogs = new List<string>();
                LauncherForm.StaticCopyResult copyRes = LauncherForm.CopyOrCloneStaticFileStatic(
                    srcStatic, dstStatic, origSha, samplePayload.Length, staticMarker,
                    true, realVol.ClusterBytes,
                    delegate { return 100L * 1024L * 1024L; }, 1024L * 1024L,
                    null, null, delegate(string m) { fallbackLogs.Add(m); });

                if (!realVol.SupportsBlockCloning) {
                    Assert(copyRes.Outcome == LauncherForm.StaticCopyOutcomeKind.CopiedAfterCowFallback
                        && copyRes.BytesWritten == samplePayload.Length
                        && !File.Exists(dstStatic + ".cow_tmp")
                        && !File.Exists(dstStatic + ".copy_tmp")
                        && fallbackLogs.Count >= 1,
                        "r2_real_ntfs_cow_fallback_copies_safely_and_cleans_cow_tmp", copyRes.Detail);
                } else {
                    Assert(copyRes.Outcome == LauncherForm.StaticCopyOutcomeKind.CowClonedIndependent
                        && copyRes.CowSavedBytes == samplePayload.Length,
                        "r2_real_refs_cow_clone_independent", copyRes.Detail);
                }

                // Verify distinct File ID & NumberOfLinks == 1 (NEVER hardlink / junction!) and identical payload
                uint srcVolSer, dstVolSer, srcLinks, dstLinks, srcAttrRaw, dstAttrRaw;
                ulong srcIdx, dstIdx;
                long srcSizeRaw, dstSizeRaw;
                bool idSrcOk = NativeWin32.TryGetFileIdentity(srcStatic, out srcVolSer, out srcIdx, out srcLinks, out srcAttrRaw, out srcSizeRaw);
                bool idDstOk = NativeWin32.TryGetFileIdentity(dstStatic, out dstVolSer, out dstIdx, out dstLinks, out dstAttrRaw, out dstSizeRaw);
                Assert(idSrcOk && idDstOk && srcIdx != dstIdx && srcLinks == 1u && dstLinks == 1u
                    && srcSizeRaw == samplePayload.Length && dstSizeRaw == samplePayload.Length
                    && Sha256File(dstStatic) == origSha,
                    "r2_static_transfer_distinct_file_id_zero_hardlink_bit_identical",
                    string.Format(CultureInfo.InvariantCulture, "srcIdx={0} dstIdx={1} dstLinks={2}", srcIdx, dstIdx, dstLinks));

                // Verify source file is 100% untouched (SHA-256, mtime, attributes)
                Assert(Sha256File(srcStatic) == origSha
                    && File.GetLastWriteTimeUtc(srcStatic) == pinnedUtc
                    && File.GetAttributes(srcStatic) == origAttr,
                    "r2_source_file_100pct_immutable_sha_mtime_attrs");

                // Repeat run MUST reuse verified unchanged file with 0 bytes written
                LauncherForm.StaticCopyResult repeatRes = LauncherForm.CopyOrCloneStaticFileStatic(
                    srcStatic, dstStatic, origSha, samplePayload.Length, staticMarker,
                    true, realVol.ClusterBytes,
                    delegate { return 100L * 1024L * 1024L; }, 1024L * 1024L,
                    null, null, null);
                Assert(repeatRes.Outcome == LauncherForm.StaticCopyOutcomeKind.ReusedVerified && repeatRes.BytesWritten == 0,
                    "r2_repeat_run_reuses_verified_static_zero_byte_growth");

                // Simulated CoW fallback + insufficient free space MUST abort before overwriting valid dst!
                File.WriteAllText(dstStatic, "OLD_WORKING_DST", new UTF8Encoding(false));
                string badMarker = Path.Combine(ckDir, "static_mismatch.done");
                bool lowSpaceThrew = false;
                try {
                    LauncherForm.CopyOrCloneStaticFileStatic(
                        srcStatic, dstStatic, origSha, samplePayload.Length, badMarker,
                        true, 65536u,
                        delegate { return 512L * 1024L; }, // smaller than 2 MiB + 1 MiB safety
                        1024L * 1024L,
                        null,
                        delegate(string s, string d, uint cb, int unused) { return false; },
                        null);
                } catch (IOException) {
                    lowSpaceThrew = true;
                }
                Assert(lowSpaceThrew
                    && File.ReadAllText(dstStatic, Encoding.UTF8) == "OLD_WORKING_DST"
                    && !File.Exists(dstStatic + ".cow_tmp")
                    && !File.Exists(dstStatic + ".copy_tmp"),
                    "r2_cow_fallback_low_space_aborts_cleanly_preserving_old_dst");

                // Simulated ReFS CoW hook success: CowClonedIndependent + AtomicPublishWithRollbackStatic
                string simCowDst = Path.Combine(outDir, "assets", "sim_refs_cloned.rpf");
                string simCowMarker = Path.Combine(ckDir, "static_sim_refs.done");
                LauncherForm.StaticCopyResult simRes = LauncherForm.CopyOrCloneStaticFileStatic(
                    srcStatic, simCowDst, origSha, samplePayload.Length, simCowMarker,
                    true, 65536u,
                    delegate { return 512L * 1024L; }, // tight free space succeeds when CoW hook succeeds!
                    1024L * 1024L,
                    null,
                    delegate(string s, string d, uint cb, int unused) {
                        File.Copy(s, d, true);
                        return true;
                    },
                    null);
                Assert(simRes.Outcome == LauncherForm.StaticCopyOutcomeKind.CowClonedIndependent
                    && simRes.CowSavedBytes == samplePayload.Length
                    && simRes.BytesWritten == 0
                    && Sha256File(simCowDst) == origSha,
                    "r2_simulated_refs_cow_succeeds_independently_and_writes_marker");

                // 9. Small-sample empirical peak measurement: Default concurrent fused+2-copy vs Candidate serialized 1-by-1 safe replace
                string peakDefDir = Path.Combine(dir, "peak_bench_default");
                string peakCandDir = Path.Combine(dir, "peak_bench_candidate");
                Directory.CreateDirectory(peakDefDir);
                Directory.CreateDirectory(peakCandDir);
                int[] itemSizes = new int[] { 8 * 1024 * 1024, 4 * 1024 * 1024, 3 * 1024 * 1024, 1 * 1024 * 1024 }; // 16 MiB total (levels.rpf, levels.g6rg, audio.rpf, movies.rpf)
                string[] itemNames = new string[] { "levels.rpf", "levels.g6rg", "audio.rpf", "movies.rpf" };
                for (int i = 0; i < itemSizes.Length; i++) {
                    byte[] initData = new byte[itemSizes[i]];
                    initData[0] = 0x11;
                    File.WriteAllBytes(Path.Combine(peakDefDir, itemNames[i]), initData);
                    File.WriteAllBytes(Path.Combine(peakCandDir, itemNames[i]), initData);
                }
                long baseBytes = MeasureTreeBytesForTest(peakDefDir);

                // Default safe-replace concurrent: fused (levels.rpf + levels.g6rg) + 2 parallel static copies staged simultaneously
                for (int i = 0; i < itemSizes.Length; i++) {
                    byte[] newData = new byte[itemSizes[i]];
                    newData[0] = 0x22;
                    File.WriteAllBytes(Path.Combine(peakDefDir, itemNames[i] + ".pc_tmp"), newData);
                }
                long defPeakExtra = MeasureTreeBytesForTest(peakDefDir) - baseBytes;
                for (int i = 0; i < itemSizes.Length; i++) {
                    LauncherForm.AtomicPublishWithRollbackStatic(
                        Path.Combine(peakDefDir, itemNames[i] + ".pc_tmp"),
                        Path.Combine(peakDefDir, itemNames[i]));
                }

                // Candidate safe-replace serialized: strictly 1 file staged -> atomic publish -> .pc_bak deleted before next file
                long candPeakExtra = 0;
                for (int i = 0; i < itemSizes.Length; i++) {
                    byte[] newData = new byte[itemSizes[i]];
                    newData[0] = 0x22;
                    string tmpP = Path.Combine(peakCandDir, itemNames[i] + ".pc_tmp");
                    string dstP = Path.Combine(peakCandDir, itemNames[i]);
                    File.WriteAllBytes(tmpP, newData);
                    long curExtra = MeasureTreeBytesForTest(peakCandDir) - baseBytes;
                    if (curExtra > candPeakExtra) candPeakExtra = curExtra;
                    LauncherForm.AtomicPublishWithRollbackStatic(tmpP, dstP);
                }
                long candFinalBytes = MeasureTreeBytesForTest(peakCandDir);
                Assert(defPeakExtra == 16L * 1024L * 1024L
                    && candPeakExtra == 8L * 1024L * 1024L
                    && candFinalBytes == baseBytes,
                    "r2_small_sample_empirical_peak_cut_50pct_zero_final_bloat",
                    string.Format(CultureInfo.InvariantCulture, "defPeak={0}MiB candPeak={1}MiB final={2}MiB",
                        defPeakExtra / (1024 * 1024), candPeakExtra / (1024 * 1024), candFinalBytes / (1024 * 1024)));

                // 10. Interrupted / power-cut transaction cleanup: cleans all 6 temp suffixes (incl. 4 newly fixed)
                //     while preserving valid outputs, Step 3 existing packs, saves, playtests, and custom player files!
                string crashDir = Path.Combine(dir, "crash_retry_case");
                string crAssets = Path.Combine(crashDir, "assets");
                string crBuild = Path.Combine(crashDir, "build");
                Directory.CreateDirectory(Path.Combine(crAssets, "movies_pc"));
                Directory.CreateDirectory(Path.Combine(crAssets, "data", "ttdb"));
                Directory.CreateDirectory(Path.Combine(crBuild, "saves"));
                Directory.CreateDirectory(Path.Combine(crBuild, "playtests"));
                Directory.CreateDirectory(Path.Combine(crBuild, "tools_tmp", "shader_src_cache_w64"));

                string[] crashTemps = new string[] {
                    Path.Combine(crAssets, "data.rpf.pc_ui_tmp"),
                    Path.Combine(crAssets, "data.rpf.input_icons_v2_tmp"),
                    Path.Combine(crAssets, "movies_pc", "clip.tmp.mp4"),
                    Path.Combine(crAssets, "movies_pc", "clip.alpha.tmp.mp4"),
                    Path.Combine(crAssets, "audio.rpf.cow_tmp"),
                    Path.Combine(crAssets, "snap.exe.pc_bak"),
                    Path.Combine(crAssets, "data", "ttdb", "pack0.ttpf.v2_tmp"),
                    Path.Combine(crBuild, "tools_tmp", "shader_src_cache_w64", "entry.dxil")
                };
                foreach (string tf in crashTemps) File.WriteAllBytes(tf, new byte[2048]);

                string keepOldTtpf = Path.Combine(crAssets, "data", "ttdb", "pack0.ttpf");
                string keepSave = Path.Combine(crBuild, "saves", "SGTA60000");
                string keepPlaytest = Path.Combine(crBuild, "playtests", "rec.mp4");
                string keepCustom = Path.Combine(crAssets, "player_custom_note.txt");
                File.WriteAllText(keepOldTtpf, "OLD_V1_TTPF_KEEP", new UTF8Encoding(false));
                File.WriteAllText(keepSave, "PLAYER_SAVE_KEEP", new UTF8Encoding(false));
                File.WriteAllText(keepPlaytest, "PLAYER_REC_KEEP", new UTF8Encoding(false));
                File.WriteAllText(keepCustom, "PLAYER_CUSTOM_KEEP", new UTF8Encoding(false));

                // First verify Step 3 low-peak pre-cleanup preserves existing .ttpf while deleting .v2_tmp
                int s3TempDel = LauncherForm.CleanupStaleTtpfTempsOnlyStatic(crAssets, null);
                Assert(s3TempDel == 1 && File.Exists(keepOldTtpf) && !File.Exists(Path.Combine(crAssets, "data", "ttdb", "pack0.ttpf.v2_tmp")),
                    "r2_step3_low_peak_cleanup_preserves_existing_ttpf_cleans_only_temps");

                // Re-create .v2_tmp and run full transaction-owned cleanup
                File.WriteAllBytes(Path.Combine(crAssets, "data", "ttdb", "pack0.ttpf.v2_tmp"), new byte[1024]);
                int crCleaned;
                long crFreed = LauncherForm.CleanupStaleConversionFilesStatic(crAssets, crBuild, crashDir, 64, true, out crCleaned, null);
                bool allTempsGone = true;
                foreach (string tf in crashTemps) {
                    if (File.Exists(tf)) allTempsGone = false;
                }
                Assert(allTempsGone && crCleaned >= 8 && crFreed > 0
                    && File.ReadAllText(keepOldTtpf, Encoding.UTF8) == "OLD_V1_TTPF_KEEP"
                    && File.ReadAllText(keepSave, Encoding.UTF8) == "PLAYER_SAVE_KEEP"
                    && File.ReadAllText(keepPlaytest, Encoding.UTF8) == "PLAYER_REC_KEEP"
                    && File.ReadAllText(keepCustom, Encoding.UTF8) == "PLAYER_CUSTOM_KEEP",
                    "r2_cleanup_removes_all_6_tx_temp_suffixes_preserves_player_files",
                    "cleaned=" + crCleaned + " freed=" + crFreed);

                // 11. AtomicPublishWithRollbackStatic rollback & VerifyAndPublishCookedShadersStatic failure preservation
                string rbDir = Path.Combine(dir, "rollback_case");
                Directory.CreateDirectory(rbDir);
                string rbDst = Path.Combine(rbDir, "shaders.rpf");
                string rbSh0 = Path.Combine(rbDir, "sh0.bin");
                string rbSh1 = Path.Combine(rbDir, "sh1.bin");
                string rbTmp = rbDst + ".pc_tmp";
                string rbTmp0 = rbSh0 + ".pc_tmp";
                string rbTmp1 = rbSh1 + ".pc_tmp";
                File.WriteAllText(rbDst, "WORKING_OLD_SHADERS", new UTF8Encoding(false));
                File.WriteAllText(rbSh0, "WORKING_OLD_SH0", new UTF8Encoding(false));
                File.WriteAllText(rbSh1, "WORKING_OLD_SH1", new UTF8Encoding(false));
                File.WriteAllText(rbTmp, "BAD_NEW_SHADERS", new UTF8Encoding(false));
                File.WriteAllText(rbTmp0, "BAD_NEW_SH0", new UTF8Encoding(false));
                File.WriteAllText(rbTmp1, "BAD_NEW_SH1", new UTF8Encoding(false));
                bool verifyThrew = false;
                try {
                    LauncherForm.VerifyAndPublishCookedShadersStatic(
                        "fake.exe", rbTmp, rbTmp0, rbTmp1, rbDst, rbSh0, rbSh1,
                        delegate(string a) { throw new InvalidOperationException("verify_failed"); });
                } catch (InvalidOperationException) {
                    verifyThrew = true;
                }
                Assert(verifyThrew
                    && File.ReadAllText(rbDst, Encoding.UTF8) == "WORKING_OLD_SHADERS"
                    && File.ReadAllText(rbSh0, Encoding.UTF8) == "WORKING_OLD_SH0"
                    && File.ReadAllText(rbSh1, Encoding.UTF8) == "WORKING_OLD_SH1",
                    "r2_verify_before_replace_preserves_old_shaders_on_verify_failure");

                bool missingTmpThrew = false;
                try {
                    LauncherForm.AtomicPublishWithRollbackStatic(Path.Combine(rbDir, "missing.pc_tmp"), rbDst);
                } catch (IOException) {
                    missingTmpThrew = true;
                }
                Assert(missingTmpThrew && File.ReadAllText(rbDst, Encoding.UTF8) == "WORKING_OLD_SHADERS",
                    "r2_atomic_publish_missing_tmp_preserves_old_dst");

                // 12. Prefs default OFF & reversible toggle roundtrip + zero-write read-only inspection
                var defPrefs = LauncherForm.ParseLauncherPrefsStatic("");
                Assert(!defPrefs.SpaceSavingInstall, "r2_prefs_space_saving_default_off");
                string fmtOn = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                    DisplayMode = "3840x2160", MouseSens = 0.07, InvertY = false, AutoUpdate = false,
                    UpdateFeed = "", Language = "auto", SpaceSavingInstall = true
                });
                var parsedOn = LauncherForm.ParseLauncherPrefsStatic(fmtOn);
                string fmtOff = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                    DisplayMode = "3840x2160", MouseSens = 0.07, InvertY = false, AutoUpdate = false,
                    UpdateFeed = "", Language = "auto", SpaceSavingInstall = false
                });
                var parsedOff = LauncherForm.ParseLauncherPrefsStatic(fmtOff);
                Assert(parsedOn.SpaceSavingInstall && !parsedOff.SpaceSavingInstall && fmtOn.Contains("space_saving_install=1"),
                    "r2_prefs_space_saving_roundtrip_and_rollback_to_off");

                string nonExistentOut = Path.Combine(dir, "never_created_preview_out");
                long[] exArr = new long[9];
                long exStat, exTmp;
                LauncherForm.InspectExistingOutputDirReadOnlyStatic(nonExistentOut, exArr, out exStat, out exTmp);
                string previewText = DiskSpaceBudgeter.FormatPreviewReport(freshRefsDef, freshRefsCand, @"D:\Xbox1021", nonExistentOut);
                Assert(!Directory.Exists(nonExistentOut)
                    && previewText.Contains("PreviewDiskWrites      : 0 bytes")
                    && previewText.Contains("DEFAULT_VOLUMES")
                    && previewText.Contains("CANDIDATE_VOLUMES")
                    && previewText.Contains("RollbackPath"),
                    "r2_space_preview_report_complete_and_zero_write");
            } finally {
                try { File.SetAttributes(srcStatic, FileAttributes.Normal); } catch { }
            }
        }

        private sealed class R4SourceFileAuditEntry {
            public string RelPath;
            public long Bytes;
            public string Sha256;
            public long MtimeUtcTicks;
            public FileAttributes Attributes;
            public string SddlAcl;
            public uint LinkCount;
        }

        private sealed class R4SourceTreeSnapshot {
            public string RootSddl;
            public FileAttributes RootAttrs;
            public readonly List<string> SortedDirs = new List<string>();
            public readonly List<R4SourceFileAuditEntry> SortedFiles = new List<R4SourceFileAuditEntry>();
        }

        private static R4SourceTreeSnapshot CaptureFullSourceAuditSnapshot(string rootDir) {
            var snap = new R4SourceTreeSnapshot();
            snap.RootAttrs = File.GetAttributes(rootDir);
            snap.RootSddl = Directory.GetAccessControl(rootDir, AccessControlSections.Owner | AccessControlSections.Group | AccessControlSections.Access)
                .GetSecurityDescriptorSddlForm(AccessControlSections.Owner | AccessControlSections.Group | AccessControlSections.Access);

            var dirs = new List<string>(Directory.GetDirectories(rootDir, "*", SearchOption.AllDirectories));
            dirs.Sort(StringComparer.OrdinalIgnoreCase);
            foreach (string d in dirs) {
                string rel = d.Substring(rootDir.Length).TrimStart('\\', '/').Replace('\\', '/');
                snap.SortedDirs.Add(rel + "|attr=" + ((int)File.GetAttributes(d)));
            }

            var files = new List<string>(Directory.GetFiles(rootDir, "*", SearchOption.AllDirectories));
            files.Sort(StringComparer.OrdinalIgnoreCase);
            foreach (string f in files) {
                string rel = f.Substring(rootDir.Length).TrimStart('\\', '/').Replace('\\', '/');
                uint vol, links, attrRaw;
                ulong fidx;
                long sz;
                bool idOk = NativeWin32.TryGetFileIdentityStrictRo(f, out vol, out fidx, out links, out attrRaw, out sz);
                if (!idOk) throw new IOException("TryGetFileIdentityStrictRo failed on " + f);
                var fi = new FileInfo(f);
                string sddl = File.GetAccessControl(f, AccessControlSections.Owner | AccessControlSections.Group | AccessControlSections.Access)
                    .GetSecurityDescriptorSddlForm(AccessControlSections.Owner | AccessControlSections.Group | AccessControlSections.Access);
                snap.SortedFiles.Add(new R4SourceFileAuditEntry {
                    RelPath = rel,
                    Bytes = fi.Length,
                    Sha256 = Sha256File(f),
                    MtimeUtcTicks = fi.LastWriteTimeUtc.Ticks,
                    Attributes = fi.Attributes,
                    SddlAcl = sddl,
                    LinkCount = links
                });
            }
            return snap;
        }

        private static bool SourceSnapshotsEqual(R4SourceTreeSnapshot a, R4SourceTreeSnapshot b, out string diff) {
            diff = "";
            if (a.RootAttrs != b.RootAttrs) { diff = "RootAttrs changed"; return false; }
            if (a.RootSddl != b.RootSddl) { diff = "RootSddl changed"; return false; }
            if (a.SortedDirs.Count != b.SortedDirs.Count) { diff = "Dir count changed"; return false; }
            for (int i = 0; i < a.SortedDirs.Count; i++) {
                if (a.SortedDirs[i] != b.SortedDirs[i]) { diff = "Dir mismatch: " + a.SortedDirs[i] + " vs " + b.SortedDirs[i]; return false; }
            }
            if (a.SortedFiles.Count != b.SortedFiles.Count) { diff = "File count changed"; return false; }
            for (int i = 0; i < a.SortedFiles.Count; i++) {
                var fa = a.SortedFiles[i];
                var fb = b.SortedFiles[i];
                if (fa.RelPath != fb.RelPath || fa.Bytes != fb.Bytes || fa.Sha256 != fb.Sha256 ||
                    fa.MtimeUtcTicks != fb.MtimeUtcTicks || fa.Attributes != fb.Attributes ||
                    fa.SddlAcl != fb.SddlAcl || fa.LinkCount != fb.LinkCount) {
                    diff = string.Format(CultureInfo.InvariantCulture,
                        "File changed {0}: bytes({1}/{2}) sha({3}/{4}) mtime({5}/{6}) attr({7}/{8}) links({9}/{10}) aclEq={11}",
                        fa.RelPath, fa.Bytes, fb.Bytes, fa.Sha256, fb.Sha256,
                        fa.MtimeUtcTicks, fb.MtimeUtcTicks, fa.Attributes, fb.Attributes,
                        fa.LinkCount, fb.LinkCount, fa.SddlAcl == fb.SddlAcl);
                    return false;
                }
            }
            return true;
        }

        private static void TestRound4NtfsRoReuseWiring(string workDir) {
            Console.WriteLine("=== [ROUND 4] Opt-In NTFS RO Reuse Wiring, Isolation, Lifecycle & Zero-Source-Write Audit ===");
            const long GiB = DiskSpaceBudgeter.GiB;
            string dir = Path.Combine(workDir, "r4_ro_reuse_wiring");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            long wrBefore = Interlocked.Read(ref LauncherForm.RoReuseSourceWriteOrDeleteRequests);
            long rdBefore = Interlocked.Read(ref LauncherForm.RoReuseSourceReadOps);

            // 1. Exact 14-RPF9 allowlist + 7-metadata split sums to exact 21-file Step2StaticTotalBytes
            long allowSum = 0;
            foreach (var kv in LauncherForm.RoReuseAllowlistedRpf9Sizes) allowSum += kv.Value;
            Assert(LauncherForm.RoReuseAllowlistedRpf9Sizes.Count == 14
                && allowSum == DiskSpaceBudgeter.Step2RoReuseRpf9Bytes
                && (DiskSpaceBudgeter.Step2RoReuseRpf9Bytes + DiskSpaceBudgeter.Step2RoReuseLocalMetaBytes) == DiskSpaceBudgeter.Step2StaticTotalBytes
                && LauncherForm.IsAllowlistedOriginalRpf9Static("audio.rpf")
                && LauncherForm.IsAllowlistedOriginalRpf9Static(@"pack\story000_bvh4\story000_bvh4.rpf")
                && !LauncherForm.IsAllowlistedOriginalRpf9Static("levels.rpf")
                && !LauncherForm.IsAllowlistedOriginalRpf9Static("shaders.rpf")
                && !LauncherForm.IsAllowlistedOriginalRpf9Static("Catalog000.bin"),
                "r4_allowlist_exact_14_rpf9_and_metadata_exclusion");

            // 2. Two-option permanent-source budget math (same-vol NTFS & cross-vol NTFS)
            bool[] allPending = new bool[] { false, true, true, true, true, true, true, true, true };
            Func<string, VolumeDescriptor> makeNtfsCrossProvider = delegate(string p) {
                if (!string.IsNullOrEmpty(p) && p.StartsWith(@"C:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor { RootPath = @"C:\", VolumeKey = "VOL_C_SYS", FileSystemName = "NTFS", ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 80L * GiB, TotalBytes = 500L * GiB, IsReady = true };
                }
                if (!string.IsNullOrEmpty(p) && p.StartsWith(@"E:\", StringComparison.OrdinalIgnoreCase)) {
                    return new VolumeDescriptor { RootPath = @"E:\", VolumeKey = "VOL_E_OUT", FileSystemName = "NTFS", ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 250L * GiB, TotalBytes = 1000L * GiB, IsReady = true };
                }
                return new VolumeDescriptor { RootPath = @"D:\", VolumeKey = "VOL_D_SRC", FileSystemName = "NTFS", ClusterBytes = 4096u, SupportsBlockCloning = false, FreeBytes = 100L * GiB, TotalBytes = 1000L * GiB, IsReady = true };
            };
            var opt1Def = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"E:\Snap", LauncherRootDir = @"E:\Snap",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = false, RoReuseMode = false,
                PendingSteps = allPending, OutputSharesLauncherDir = false, VolumeProvider = makeNtfsCrossProvider
            });
            var opt2Ro = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"D:\Xbox1021", OutputDir = @"E:\Snap", LauncherRootDir = @"E:\Snap",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, SpaceSavingMode = false, RoReuseMode = true,
                PendingSteps = allPending, OutputSharesLauncherDir = false, VolumeProvider = makeNtfsCrossProvider
            });
            double defPcGiB = opt1Def.TotalFinalPcNetNewBytes / (double)GiB;
            double roPcGiB = opt2Ro.TotalFinalPcNetNewBytes / (double)GiB;
            double savedGiB = (opt1Def.TotalFinalPcNetNewBytes - opt2Ro.TotalFinalPcNetNewBytes) / (double)GiB;
            double roNeedGiB = opt2Ro.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)GiB;
            double revertNeedGiB = opt2Ro.RevertIndependentRequiredFreeBytes / (double)GiB;
            Assert(!opt1Def.RoReuseMode && !opt1Def.DependsOnSourceDirAfterInstall
                && opt2Ro.RoReuseMode && opt2Ro.DependsOnSourceDirAfterInstall
                && !opt1Def.AllVolumesSufficient && opt2Ro.AllVolumesSufficient
                && Math.Abs(savedGiB - 57.50) < 0.05
                && Math.Abs(defPcGiB - 291.19) < 0.25
                && Math.Abs(roPcGiB - 233.69) < 0.25
                && Math.Abs(roNeedGiB - 240.69) < 0.35
                && Math.Abs(revertNeedGiB - 62.50) < 0.05,
                "r4_two_option_cross_vol_ntfs_budget_math_exact",
                string.Format(CultureInfo.InvariantCulture, "defPC={0:F2}G roPC={1:F2}G save={2:F2}G roNeed={3:F2}G rev={4:F2}G", defPcGiB, roPcGiB, savedGiB, roNeedGiB, revertNeedGiB));

            string prevReport = DiskSpaceBudgeter.FormatPreviewReport(opt1Def, opt2Ro, @"D:\Xbox1021", @"E:\Snap");
            Assert(prevReport.Contains("PERMANENT IN-PLACE READ-ONLY")
                && prevReport.Contains("Option 1 (Default Independent)")
                && prevReport.Contains("Option 2 (Candidate Opt-In NTFS RO Reuse)")
                && prevReport.Contains("PreviewDiskWrites      : 0 bytes")
                && prevReport.IndexOf("delete source", StringComparison.OrdinalIgnoreCase) < 0
                && prevReport.IndexOf("move source", StringComparison.OrdinalIgnoreCase) < 0,
                "r4_preview_report_shows_only_two_permanent_source_options");

            // 3. Build pristine golden synthetic source sample ONCE (NEVER set ReadOnly attr or mutate after creation!)
            string goldenSrc = Path.Combine(dir, "golden_source_ro");
            Directory.CreateDirectory(Path.Combine(goldenSrc, "pack", "story000_bvh4"));
            byte[] audioData = new byte[64 * 1024];
            byte[] commonData = new byte[16 * 1024];
            byte[] nestedData = new byte[8 * 1024];
            for (int i = 0; i < audioData.Length; i++) audioData[i] = (byte)((i * 31 + 7) & 0xFF);
            for (int i = 0; i < commonData.Length; i++) commonData[i] = (byte)((i * 17 + 3) & 0xFF);
            for (int i = 0; i < nestedData.Length; i++) nestedData[i] = (byte)((i * 13 + 5) & 0xFF);
            byte[] metaCat = Encoding.UTF8.GetBytes("CATALOG000_TINY_META_LOCAL");
            byte[] metaCfg = Encoding.UTF8.GetBytes("<Game configVersion=\"1\"/>");
            byte[] cookedSrcLevels = Encoding.UTF8.GetBytes("XBOX_RAW_LEVELS_NEVER_RO_REUSED");

            File.WriteAllBytes(Path.Combine(goldenSrc, "audio.rpf"), audioData);
            File.WriteAllBytes(Path.Combine(goldenSrc, "common.rpf"), commonData);
            File.WriteAllBytes(Path.Combine(goldenSrc, "pack", "story000_bvh4", "story000_bvh4.rpf"), nestedData);
            File.WriteAllBytes(Path.Combine(goldenSrc, "Catalog000.bin"), metaCat);
            File.WriteAllBytes(Path.Combine(goldenSrc, "MicrosoftGame.Config"), metaCfg);
            File.WriteAllBytes(Path.Combine(goldenSrc, "levels.rpf"), cookedSrcLevels);

            R4SourceTreeSnapshot goldenBefore = CaptureFullSourceAuditSnapshot(goldenSrc);

            var sampleStaticInputs = new List<InputEntry> {
                new InputEntry { RelPath = "audio.rpf", Bytes = audioData.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "audio.rpf")) },
                new InputEntry { RelPath = "common.rpf", Bytes = commonData.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "common.rpf")) },
                new InputEntry { RelPath = "pack/story000_bvh4/story000_bvh4.rpf", Bytes = nestedData.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "pack", "story000_bvh4", "story000_bvh4.rpf")) },
                new InputEntry { RelPath = "Catalog000.bin", Bytes = metaCat.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "Catalog000.bin")) },
                new InputEntry { RelPath = "MicrosoftGame.Config", Bytes = metaCfg.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "MicrosoftGame.Config")) }
            };

            // 4. Mode 1 (Default Independent) on same-vol D: -> D: copies ALL 5 files locally, writes NO RO manifest, sets empty GTA6_SOURCE_RO_DIR
            string defOut = Path.Combine(dir, "out_default_independent");
            string defAssets = Path.Combine(defOut, "assets");
            string defBuild = Path.Combine(defOut, "build");
            var defEntries = LauncherForm.ExecuteStaticAssetStageForInstallStatic(goldenSrc, defAssets, defBuild, sampleStaticInputs, false, null);
            string preSrcDef, preWarnDef, preErrDef;
            bool preOkDef = LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(defAssets, defBuild, out preSrcDef, out preWarnDef, out preErrDef);
            var envDef = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envDef[k] = v; }, defAssets, defBuild, false, "auto", 0.07, false, null, preSrcDef);
            Assert(defEntries.Count == 0
                && File.Exists(Path.Combine(defAssets, "audio.rpf"))
                && File.Exists(Path.Combine(defAssets, "Catalog000.bin"))
                && !File.Exists(Path.Combine(defBuild, LauncherForm.RoReuseManifestFileName))
                && preOkDef && preSrcDef == null
                && envDef["GTA6_SOURCE_RO_DIR"] == "",
                "r4_default_independent_mode_copies_all_locally_zero_source_dep");

            // 5. Mode 2 (Opt-In RO Reuse) on BOTH same-volume (D: -> D:) AND real cross-volume (D: -> %TEMP% on C:)
            string crossTempRoot = Path.Combine(Path.GetTempPath(), "snap_r4_crossvol_" + Process.GetCurrentProcess().Id + "_" + DateTime.UtcNow.Ticks);
            try {
                Directory.CreateDirectory(crossTempRoot);
                VolumeDescriptor srcVolReal = NativeWin32.TryGetVolumeDescriptor(goldenSrc);
                VolumeDescriptor crossVolReal = NativeWin32.TryGetVolumeDescriptor(crossTempRoot);
                bool realCrossDistinct = !string.Equals(srcVolReal.VolumeKey, crossVolReal.VolumeKey, StringComparison.OrdinalIgnoreCase);
                Assert(realCrossDistinct, "r4_real_cross_volume_distinct_ntfs_guids",
                    srcVolReal.RootPath + "(" + srcVolReal.VolumeKey + ") vs " + crossVolReal.RootPath + "(" + crossVolReal.VolumeKey + ")");

                var targets = new[] {
                    new { Label = "same_vol_d_to_d", Root = Path.Combine(dir, "out_ro_same_vol") },
                    new { Label = "cross_vol_d_to_c", Root = Path.Combine(crossTempRoot, "out_ro_cross_vol") }
                };

                foreach (var t in targets) {
                    string roAssets = Path.Combine(t.Root, "assets");
                    string roBuild = Path.Combine(t.Root, "build");
                    string canReason;
                    Assert(LauncherForm.CanActivateRoReuseForInstallStatic(true, t.Root, roBuild, out canReason)
                        && canReason == "fresh_install_opt_in",
                        "r4_" + t.Label + "_fresh_install_can_activate_ro_reuse", canReason);

                    var entries = LauncherForm.ExecuteStaticAssetStageForInstallStatic(goldenSrc, roAssets, roBuild, sampleStaticInputs, true, null);
                    Assert(entries.Count == 3
                        && !File.Exists(Path.Combine(roAssets, "audio.rpf"))
                        && !File.Exists(Path.Combine(roAssets, "common.rpf"))
                        && !File.Exists(Path.Combine(roAssets, "pack", "story000_bvh4", "story000_bvh4.rpf"))
                        && File.Exists(Path.Combine(roAssets, "Catalog000.bin"))
                        && File.Exists(Path.Combine(roAssets, "MicrosoftGame.Config"))
                        && File.Exists(Path.Combine(roBuild, LauncherForm.RoReuseManifestFileName))
                        && LauncherForm.HasActiveRoReuseManifestStatic(roBuild),
                        "r4_" + t.Label + "_skips_only_allowlisted_rpf9_keeps_metadata_local");

                    // Launch preflight + env injection
                    string preSrc, preWarn, preErr;
                    bool preOk = LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(roAssets, roBuild, out preSrc, out preWarn, out preErr);
                    var envRo = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                    LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envRo[k] = v; }, roAssets, roBuild, false, "auto", 0.07, false, null, preSrc);
                    Assert(preOk && !string.IsNullOrEmpty(preSrc) && envRo["GTA6_SOURCE_RO_DIR"] == preSrc,
                        "r4_" + t.Label + "_preflight_pass_and_env_sets_source_ro_dir", preErr);

                    // Resume / cooked update on existing RO-reuse install stays in RO-reuse mode & updates local cooked file safely
                    File.WriteAllText(Path.Combine(roAssets, "data.rpf"), "COOKED_V1", new UTF8Encoding(false));
                    string resumeReason;
                    Assert(LauncherForm.CanActivateRoReuseForInstallStatic(false, t.Root, roBuild, out resumeReason)
                        && resumeReason == "existing_ro_reuse_manifest",
                        "r4_" + t.Label + "_resume_and_update_preserves_ro_reuse_mode", resumeReason);
                    string updTmp = Path.Combine(roAssets, "data.rpf.pc_tmp");
                    File.WriteAllText(updTmp, "COOKED_V2", new UTF8Encoding(false));
                    LauncherForm.AtomicPublishWithRollbackStatic(updTmp, Path.Combine(roAssets, "data.rpf"));
                    Assert(File.ReadAllText(Path.Combine(roAssets, "data.rpf"), Encoding.UTF8) == "COOKED_V2"
                        && !File.Exists(Path.Combine(roAssets, "audio.rpf")),
                        "r4_" + t.Label + "_cooked_update_does_not_duplicate_reused_rpf9");

                    // Explicit recovery back to independent mode:
                    // (a) unconfirmed -> refused
                    var revNoConf = LauncherForm.RevertRoReuseToIndependentStatic(roAssets, roBuild, false, delegate { return 10L * GiB; }, 1024L * 1024L, null);
                    Assert(!revNoConf.Success && LauncherForm.HasActiveRoReuseManifestStatic(roBuild),
                        "r4_" + t.Label + "_revert_requires_explicit_confirmation");

                    // (b) insufficient free space -> refused BEFORE copying anything
                    var revLowSpace = LauncherForm.RevertRoReuseToIndependentStatic(roAssets, roBuild, true, delegate { return 1024L; }, 1024L * 1024L, null);
                    Assert(!revLowSpace.Success && !File.Exists(Path.Combine(roAssets, "audio.rpf"))
                        && LauncherForm.HasActiveRoReuseManifestStatic(roBuild),
                        "r4_" + t.Label + "_revert_low_space_aborts_before_write");

                    // (c) mid-revert interruption fault -> cleans .copy_tmp & preserves restricted_ro_reuse manifest
                    var revFault = LauncherForm.RevertRoReuseToIndependentStatic(
                        roAssets, roBuild, true, delegate { return 10L * GiB; }, 1024L * 1024L, null,
                        delegate(string rel) { return string.Equals(rel, "common.rpf", StringComparison.OrdinalIgnoreCase); });
                    Assert(!revFault.Success && !File.Exists(Path.Combine(roAssets, "common.rpf.copy_tmp"))
                        && LauncherForm.HasActiveRoReuseManifestStatic(roBuild),
                        "r4_" + t.Label + "_revert_mid_fault_cleans_tmp_preserves_ro_mode");

                    // (d) confirmed revert with sufficient space -> completes remaining files, distinct FileIndex & links==1, flips to independent_default
                    var revOk = LauncherForm.RevertRoReuseToIndependentStatic(roAssets, roBuild, true, delegate { return 10L * GiB; }, 1024L * 1024L, null);
                    uint sVol, dVol, sLinks, dLinks, sAttr, dAttr;
                    ulong sIdx, dIdx;
                    long sSz, dSz;
                    bool idS = NativeWin32.TryGetFileIdentityStrictRo(Path.Combine(goldenSrc, "audio.rpf"), out sVol, out sIdx, out sLinks, out sAttr, out sSz);
                    bool idD = NativeWin32.TryGetFileIdentityStrictRo(Path.Combine(roAssets, "audio.rpf"), out dVol, out dIdx, out dLinks, out dAttr, out dSz);
                    string postSrc, postWarn, postErr;
                    bool postOk = LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(roAssets, roBuild, out postSrc, out postWarn, out postErr);
                    Assert(revOk.Success
                        && !LauncherForm.HasActiveRoReuseManifestStatic(roBuild)
                        && idS && idD && dLinks == 1u && (sVol != dVol || sIdx != dIdx)
                        && Sha256File(Path.Combine(roAssets, "audio.rpf")) == sampleStaticInputs[0].Sha256
                        && Sha256File(Path.Combine(roAssets, "common.rpf")) == sampleStaticInputs[1].Sha256
                        && Sha256File(Path.Combine(roAssets, "pack", "story000_bvh4", "story000_bvh4.rpf")) == sampleStaticInputs[2].Sha256
                        && postOk && postSrc == null,
                        "r4_" + t.Label + "_revert_to_independent_verified_zero_hardlink_detached",
                        revOk.Error);
                }
            } finally {
                try { if (Directory.Exists(crossTempRoot)) Directory.Delete(crossTempRoot, true); } catch { }
            }

            // 6. Existing Independent Install Guard: NEVER auto-migrates or deletes existing PC copies!
            string existOut = Path.Combine(dir, "existing_independent_install");
            string existAssets = Path.Combine(existOut, "assets");
            string existBuild = Path.Combine(existOut, "build");
            Directory.CreateDirectory(existAssets);
            Directory.CreateDirectory(existBuild);
            File.WriteAllText(Path.Combine(existAssets, "snap.exe"), "EXISTING_EXE", new UTF8Encoding(false));
            File.WriteAllBytes(Path.Combine(existAssets, "audio.rpf"), audioData);
            string existReason;
            bool existAllowed = LauncherForm.CanActivateRoReuseForInstallStatic(true, existOut, existBuild, out existReason);
            Assert(!existAllowed && existReason == "existing_install_no_auto_migrate"
                && File.Exists(Path.Combine(existAssets, "audio.rpf"))
                && !File.Exists(Path.Combine(existBuild, LauncherForm.RoReuseManifestFileName)),
                "r4_existing_install_never_auto_migrated_or_deleted");

            // 7. Hard Root Isolation & Real NTFS Junction Rejection (BEFORE writing a single byte!)
            string cSrc, cOut, isoErr;
            Assert(!LauncherForm.VerifySourceOutputStrictlyIsolatedStatic(goldenSrc, goldenSrc, out cSrc, out cOut, out isoErr),
                "r4_isolation_rejects_equal_src_out");
            Assert(!LauncherForm.VerifySourceOutputStrictlyIsolatedStatic(goldenSrc, Path.Combine(goldenSrc, "nested_out"), out cSrc, out cOut, out isoErr),
                "r4_isolation_rejects_out_nested_in_src");
            Assert(!LauncherForm.VerifySourceOutputStrictlyIsolatedStatic(goldenSrc, dir, out cSrc, out cOut, out isoErr),
                "r4_isolation_rejects_src_nested_in_out");

            string juncSrc = Path.Combine(dir, "junction_to_golden");
            var mkProc = Process.Start(new ProcessStartInfo {
                FileName = "cmd.exe",
                Arguments = "/C mklink /J \"" + juncSrc + "\" \"" + goldenSrc + "\"",
                UseShellExecute = false,
                CreateNoWindow = true
            });
            mkProc.WaitForExit(10000);
            try {
                Assert(mkProc.ExitCode == 0, "r4_setup_real_ntfs_junction");
                string neverCreatedOut = Path.Combine(dir, "out_never_created_on_junction");
                bool juncIso = LauncherForm.VerifySourceOutputStrictlyIsolatedStatic(juncSrc, neverCreatedOut, out cSrc, out cOut, out isoErr);
                bool juncStageThrew = false;
                try {
                    LauncherForm.ExecuteStaticAssetStageForInstallStatic(juncSrc, Path.Combine(neverCreatedOut, "assets"), Path.Combine(neverCreatedOut, "build"), sampleStaticInputs, true, null);
                } catch (IOException) {
                    juncStageThrew = true;
                }
                Assert(!juncIso && juncStageThrew && !Directory.Exists(neverCreatedOut),
                    "r4_real_ntfs_junction_rejected_before_writing_any_byte", isoErr);
            } finally {
                // Remove ONLY the junction entry via rmdir (never recurses into goldenSrc!)
                try {
                    var rmProc = Process.Start(new ProcessStartInfo {
                        FileName = "cmd.exe",
                        Arguments = "/C rmdir \"" + juncSrc + "\"",
                        UseShellExecute = false,
                        CreateNoWindow = true
                    });
                    rmProc.WaitForExit(10000);
                } catch { }
            }

            // 8. Separate Pre-Built Faulty Sources (NEVER mutating goldenSrc!): missing, wrong size, 1-byte tampered, wrong build, non-allowlisted
            string faultMissingSrc = Path.Combine(dir, "fault_missing_src");
            string faultBadSizeSrc = Path.Combine(dir, "fault_bad_size_src");
            string faultTamperSrc = Path.Combine(dir, "fault_tamper_src");
            Directory.CreateDirectory(faultMissingSrc);
            Directory.CreateDirectory(faultBadSizeSrc);
            Directory.CreateDirectory(faultTamperSrc);
            byte[] truncAudio = new byte[audioData.Length - 1];
            Buffer.BlockCopy(audioData, 0, truncAudio, 0, truncAudio.Length);
            byte[] tamperAudio = new byte[audioData.Length];
            Buffer.BlockCopy(audioData, 0, tamperAudio, 0, tamperAudio.Length);
            tamperAudio[1024] ^= 0xFF;
            File.WriteAllBytes(Path.Combine(faultBadSizeSrc, "audio.rpf"), truncAudio);
            File.WriteAllBytes(Path.Combine(faultTamperSrc, "audio.rpf"), tamperAudio);

            string faultOut = Path.Combine(dir, "fault_preflight_out");
            string faultAssets = Path.Combine(faultOut, "assets");
            string faultBuild = Path.Combine(faultOut, "build");
            Directory.CreateDirectory(faultAssets);
            Directory.CreateDirectory(faultBuild);
            string fSrc, fWarn, fErr;

            // 8a. Missing file
            LauncherForm.WriteRoReuseManifestAtomicStatic(faultBuild, LauncherForm.RoReuseModeActive, LauncherForm.RoReuseExpectedBuild, faultMissingSrc, faultAssets,
                new[] { new LauncherForm.RoReuseManifestEntry { RelPath = "audio.rpf", Bytes = audioData.Length, Sha256 = sampleStaticInputs[0].Sha256, Backing = LauncherForm.RoReuseBackingSource } });
            Assert(!LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(faultAssets, faultBuild, out fSrc, out fWarn, out fErr),
                "r4_preflight_fails_closed_on_missing_source_file", fErr);

            // 8b. Wrong byte size
            LauncherForm.WriteRoReuseManifestAtomicStatic(faultBuild, LauncherForm.RoReuseModeActive, LauncherForm.RoReuseExpectedBuild, faultBadSizeSrc, faultAssets,
                new[] { new LauncherForm.RoReuseManifestEntry { RelPath = "audio.rpf", Bytes = audioData.Length, Sha256 = sampleStaticInputs[0].Sha256, Backing = LauncherForm.RoReuseBackingSource } });
            Assert(!LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(faultAssets, faultBuild, out fSrc, out fWarn, out fErr) && fErr.Contains("length mismatch"),
                "r4_preflight_fails_closed_on_size_mismatch", fErr);

            // 8c. 1-byte tampered content (same length, different SHA-256!)
            LauncherForm.WriteRoReuseManifestAtomicStatic(faultBuild, LauncherForm.RoReuseModeActive, LauncherForm.RoReuseExpectedBuild, faultTamperSrc, faultAssets,
                new[] { new LauncherForm.RoReuseManifestEntry { RelPath = "audio.rpf", Bytes = audioData.Length, Sha256 = sampleStaticInputs[0].Sha256, Backing = LauncherForm.RoReuseBackingSource } });
            Assert(!LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(faultAssets, faultBuild, out fSrc, out fWarn, out fErr) && fErr.Contains("SHA-256 mismatch"),
                "r4_preflight_fails_closed_on_1byte_sha256_tamper", fErr);

            // 8d. Wrong game_build
            LauncherForm.WriteRoReuseManifestAtomicStatic(faultBuild, LauncherForm.RoReuseModeActive, "9.9.9.9", goldenSrc, faultAssets,
                new[] { new LauncherForm.RoReuseManifestEntry { RelPath = "audio.rpf", Bytes = audioData.Length, Sha256 = sampleStaticInputs[0].Sha256, Backing = LauncherForm.RoReuseBackingSource } });
            Assert(!LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(faultAssets, faultBuild, out fSrc, out fWarn, out fErr) && fErr.Contains("game_build"),
                "r4_preflight_fails_closed_on_version_mismatch", fErr);

            // 8e. Non-allowlisted cooked file injected in manifest
            LauncherForm.WriteRoReuseManifestAtomicStatic(faultBuild, LauncherForm.RoReuseModeActive, LauncherForm.RoReuseExpectedBuild, goldenSrc, faultAssets,
                new[] { new LauncherForm.RoReuseManifestEntry { RelPath = "levels.rpf", Bytes = cookedSrcLevels.Length, Sha256 = Sha256File(Path.Combine(goldenSrc, "levels.rpf")), Backing = LauncherForm.RoReuseBackingSource } });
            Assert(!LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(faultAssets, faultBuild, out fSrc, out fWarn, out fErr) && fErr.Contains("non-allowlisted"),
                "r4_preflight_fails_closed_on_non_allowlisted_manifest_entry", fErr);

            // 9. Uninstall / Cleanup Guard: refuses source dir, cleans RO output + manifest while preserving saves & source!
            string uninstOut = Path.Combine(dir, "uninstall_ro_case");
            string uninstAssets = Path.Combine(uninstOut, "assets");
            string uninstBuild = Path.Combine(uninstOut, "build");
            LauncherForm.ExecuteStaticAssetStageForInstallStatic(goldenSrc, uninstAssets, uninstBuild, sampleStaticInputs, true, null);
            Directory.CreateDirectory(Path.Combine(uninstBuild, "saves"));
            string saveFile = Path.Combine(uninstBuild, "saves", "SGTA60000");
            File.WriteAllText(saveFile, "PLAYER_SAVE_UNTOUCHED", new UTF8Encoding(false));

            long refusedSrcClean = LauncherForm.CleanupOldCookedInstallKeepSavesStatic(goldenSrc, null, goldenSrc);
            long cleanedRoBytes = LauncherForm.CleanupOldCookedInstallKeepSavesStatic(uninstOut, null, goldenSrc);
            Assert(refusedSrcClean == 0
                && cleanedRoBytes > 0
                && !Directory.Exists(uninstAssets)
                && !File.Exists(Path.Combine(uninstBuild, LauncherForm.RoReuseManifestFileName))
                && File.ReadAllText(saveFile, Encoding.UTF8) == "PLAYER_SAVE_UNTOUCHED",
                "r4_uninstall_preserves_saves_and_refuses_source_dir");

            // 10. Prefs default OFF & reversible roundtrip for ro_reuse_install
            var r4DefPrefs = LauncherForm.ParseLauncherPrefsStatic("");
            string r4OnFmt = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                DisplayMode = "3840x2160", MouseSens = 0.07, InvertY = false, AutoUpdate = false,
                UpdateFeed = "", Language = "auto", SpaceSavingInstall = false, RoReuseInstall = true
            });
            var r4ParsedOn = LauncherForm.ParseLauncherPrefsStatic(r4OnFmt);
            Assert(!r4DefPrefs.RoReuseInstall && r4ParsedOn.RoReuseInstall && r4OnFmt.Contains("ro_reuse_install=1"),
                "r4_prefs_ro_reuse_default_off_and_roundtrip");

            // 11. SUPREME FINAL SOURCE AUDIT: directory/file list, SHA-256, size, mtime, FileAttributes, SDDL ACL, Win32 nLinks
            R4SourceTreeSnapshot goldenAfter = CaptureFullSourceAuditSnapshot(goldenSrc);
            string auditDiff;
            bool auditMatch = SourceSnapshotsEqual(goldenBefore, goldenAfter, out auditDiff);
            long wrAfter = Interlocked.Read(ref LauncherForm.RoReuseSourceWriteOrDeleteRequests);
            long rdAfter = Interlocked.Read(ref LauncherForm.RoReuseSourceReadOps);
            Assert(auditMatch && wrBefore == 0 && wrAfter == 0 && rdAfter > rdBefore,
                "r4_supreme_source_audit_100pct_immutable_and_zero_write_delete_requests",
                string.Format(CultureInfo.InvariantCulture, "diff='{0}' srcReadOps={1} srcWriteDelReq={2}", auditDiff, rdAfter - rdBefore, wrAfter));
        }

        private static string FindFirstCjkLineForTest(string text) {
            if (string.IsNullOrEmpty(text)) return "";
            foreach (string line in text.Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries)) {
                if (LauncherStrings.ContainsCjk(line)) return line;
            }
            return "";
        }

        private static void TestSaveVaultAndLegacyInheritance(string workDir) {
            Console.WriteLine("=== [SAVE VAULT & LEGACY INHERITANCE] Backup, Transactional Restore, Rollback, Zip-Slip & 0.1.0-0.1.4c Migration ===");
            string svRoot = Path.Combine(workDir, "save_vault_suite");
            if (Directory.Exists(svRoot)) Directory.Delete(svRoot, true);
            Directory.CreateDirectory(svRoot);

            // 1. Legacy 0.1.0-0.1.4c %LocalAppData% seamless read-only inheritance & priority
            string laRoot = Path.Combine(svRoot, "localapp");
            string legacyV010Dir = Path.Combine(laRoot, LauncherForm.LegacyV010UserPrefsFolderName);
            string legacyTypoDir = Path.Combine(laRoot, "doomsdy");
            Directory.CreateDirectory(legacyV010Dir);
            Directory.CreateDirectory(legacyTypoDir);

            File.WriteAllText(Path.Combine(legacyV010Dir, "last_output.txt"), @"E:\OldCookedFrom014c", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(legacyTypoDir, "last_output.txt"), @"D:\VeryOldTypo", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(legacyV010Dir, "launcher_prefs.txt"),
                "sens=0.19\ninvert_y=1\ndisplay_mode=2560x1440\nlanguage=en\n", new UTF8Encoding(false));

            string migOut = LauncherForm.ReadUserConfigWithLegacyMigrationStatic(laRoot, "last_output.txt", null);
            Assert(migOut == @"E:\OldCookedFrom014c"
                && File.Exists(Path.Combine(laRoot, LauncherForm.UserPrefsFolderName, "last_output.txt"))
                && File.Exists(Path.Combine(legacyV010Dir, "last_output.txt")),
                "sv_legacy_v010_last_output_priority_and_readonly_source", migOut);

            LauncherLanguagePref peekLang = LauncherForm.PeekSavedLanguagePrefStatic(null, laRoot);
            Assert(peekLang == LauncherLanguagePref.EnUs, "sv_legacy_v010_peek_language_en");

            bool migratedPrefs;
            LauncherForm.LauncherPrefsData migPrefs = LauncherForm.LoadLauncherPrefsWithMigrationStatic(null, null, laRoot, out migratedPrefs, null);
            Assert(migratedPrefs && Math.Abs(migPrefs.MouseSens - 0.19) < 1e-6 && migPrefs.InvertY
                && migPrefs.DisplayMode == "2560x1440" && migPrefs.Language == "en" && migPrefs.AutoBackupSaves,
                "sv_legacy_v010_prefs_migrated_and_auto_backup_default_on");

            // 2. Legacy 0.1.0-0.1.4c cooked exe detection & launcher package cleanup guard
            string oldInstall = Path.Combine(svRoot, "old_v014c_install");
            Directory.CreateDirectory(Path.Combine(oldInstall, "assets"));
            Directory.CreateDirectory(Path.Combine(oldInstall, "build", "saves", "xgamesave", "slot0"));
            File.WriteAllText(Path.Combine(oldInstall, "assets", LauncherForm.LegacyV010ExeFileName), "exe");
            File.WriteAllText(Path.Combine(oldInstall, "assets", "levels.rpf"), "big_rpf_dummy");
            File.WriteAllText(Path.Combine(oldInstall, "assets", string.Concat("dooms", "day_native.dll")), "keep_dll");
            File.WriteAllText(Path.Combine(oldInstall, LauncherForm.LegacyV010LauncherExeFileName), "legacy_launcher");
            File.WriteAllText(Path.Combine(oldInstall, "build", "saves", "xgamesave", "slot0", "save.dat"), "HERO_PROGRESS_V1");
            Assert(LauncherForm.HasExistingCookedDataStatic(oldInstall), "sv_legacy_v010_cooked_dir_detected");

            // 3. Bug A protection: ProtectAndMigrateSavesBeforeCleanupStatic backs up old saves into Vault & migrates into empty new build\saves
            string vaultDir = Path.Combine(svRoot, "vault");
            string newOut = Path.Combine(svRoot, "new_snap_out");
            string newBuild = Path.Combine(newOut, "build");
            Directory.CreateDirectory(newBuild);

            SaveSnapshotInfo preCleanSnap;
            bool migratedToNew;
            string protErr;
            bool protOk = SaveVault.ProtectAndMigrateSavesBeforeCleanupStatic(
                oldInstall, newBuild, vaultDir, "0.1.5a", newOut, null,
                out preCleanSnap, out migratedToNew, out protErr);
            string migratedFile = Path.Combine(newBuild, "saves", "xgamesave", "slot0", "save.dat");
            Assert(protOk && preCleanSnap != null && preCleanSnap.Kind == SaveSnapshotKind.AutoPreClean
                && migratedToNew && File.Exists(migratedFile) && File.ReadAllText(migratedFile) == "HERO_PROGRESS_V1",
                "sv_preclean_backs_up_and_migrates_into_empty_new_dir", protErr);

            // Cleanup old install preserves legacy DLL & old saves while deleting cooked levels.rpf
            LauncherForm.CleanupOldCookedInstallKeepSavesStatic(oldInstall, null, null);
            Assert(!File.Exists(Path.Combine(oldInstall, "assets", "levels.rpf"))
                && File.Exists(Path.Combine(oldInstall, "assets", string.Concat("dooms", "day_native.dll")))
                && File.Exists(Path.Combine(oldInstall, "build", "saves", "xgamesave", "slot0", "save.dat")),
                "sv_cleanup_recognizes_legacy_launcher_and_keeps_saves");

            // 4. Backup exclusions (.tmp_*), SHA-256 verification, fingerprint deduplication & retention rules
            string liveSaves = Path.Combine(newBuild, "saves");
            File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "slot0", ".tmp_partial"), "IGNORE_ME");
            File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "containers.index"), "IDX_V1");

            SaveBackupResult man1 = SaveVault.CreateBackupStatic(liveSaves, vaultDir, SaveSnapshotKind.Manual, "0.1.5a", newOut, false, null);
            Assert(man1.Success && man1.Snapshot != null && man1.Snapshot.FileCount == 2 && !man1.SkippedUnchanged,
                "sv_manual_backup_excludes_tmp_and_verifies", man1.Error);

            // Same fingerprint with skipIfSameFingerprint=true -> SkippedUnchanged
            SaveBackupResult autoDup = SaveVault.CreateBackupStatic(liveSaves, vaultDir, SaveSnapshotKind.AutoExit, "0.1.5a", newOut, true, null);
            Assert(autoDup.Success && autoDup.SkippedUnchanged, "sv_auto_exit_dedup_skips_unchanged");

            // Retention: 12 AutoExit backups prune to 10; 12 Manual backups retain all 12
            string retVault = Path.Combine(svRoot, "vault_retention");
            for (int i = 0; i < 12; i++) {
                File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat"), "AUTO_ITER_" + i);
                SaveBackupResult ar = SaveVault.CreateBackupStatic(liveSaves, retVault, SaveSnapshotKind.AutoExit, "0.1.5a", newOut, false, null);
                Assert(ar.Success, "sv_retention_auto_iter_" + i, ar.Error);
            }
            for (int i = 0; i < 12; i++) {
                File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat"), "MAN_ITER_" + i);
                SaveBackupResult mr = SaveVault.CreateBackupStatic(liveSaves, retVault, SaveSnapshotKind.Manual, "0.1.5a", newOut, false, null);
                Assert(mr.Success, "sv_retention_man_iter_" + i, mr.Error);
            }
            List<SaveSnapshotInfo> retSnaps = SaveVault.ListSnapshotsStatic(retVault);
            int autoCnt = 0, manCnt = 0;
            for (int i = 0; i < retSnaps.Count; i++) {
                if (retSnaps[i].Kind == SaveSnapshotKind.AutoExit) autoCnt++;
                else if (retSnaps[i].Kind == SaveSnapshotKind.Manual) manCnt++;
            }
            Assert(autoCnt == SaveVault.MaxAutoSnapshotsPerKind && manCnt == 12,
                "sv_retention_auto_capped_10_manual_unlimited", "auto=" + autoCnt + " man=" + manCnt);

            // 5. Transactional restore: creates auto_prerestore, swaps cleanly; rejects tampered/Zip-Slip; rolls back on fault
            File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat"), "LIVE_BEFORE_RESTORE");
            SaveRestoreResult rOk = SaveVault.RestoreFromZipStatic(man1.Snapshot.ZipPath, newBuild, vaultDir, "0.1.5a", newOut, null);
            Assert(rOk.Success && rOk.PreRestoreBackup != null && rOk.PreRestoreBackup.Kind == SaveSnapshotKind.AutoPreRestore
                && File.ReadAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat")) == "HERO_PROGRESS_V1",
                "sv_restore_creates_prerestore_and_swaps_exact_bytes", rOk.Error);

            // Tampered ZIP rejected BEFORE touching live saves
            string tamperedZip = Path.Combine(svRoot, "tampered.zip");
            File.Copy(man1.Snapshot.ZipPath, tamperedZip, true);
            using (var za = ZipFile.Open(tamperedZip, ZipArchiveMode.Update)) {
                var e = za.GetEntry("saves/xgamesave/slot0/save.dat");
                if (e != null) e.Delete();
                var ne = za.CreateEntry("saves/xgamesave/slot0/save.dat");
                using (var sw = new StreamWriter(ne.Open(), new UTF8Encoding(false))) sw.Write("CORRUPTED_DATA!!");
            }
            SaveRestoreResult rTamper = SaveVault.RestoreFromZipStatic(tamperedZip, newBuild, vaultDir, "0.1.5a", newOut, null);
            Assert(!rTamper.Success && File.ReadAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat")) == "HERO_PROGRESS_V1",
                "sv_restore_rejects_tampered_sha256_without_touching_live", rTamper.Error);

            // Zip-Slip path traversal rejected BEFORE touching live saves
            string slipZip = Path.Combine(svRoot, "zipslip.zip");
            using (var za = ZipFile.Open(slipZip, ZipArchiveMode.Create)) {
                var m = za.CreateEntry("manifest.json");
                using (var sw = new StreamWriter(m.Open(), new UTF8Encoding(false))) {
                    sw.Write("{\"schema\":1,\"kind\":\"manual\",\"created_utc\":\"2026-12-30T10:00:00Z\",\"file_count\":1,\"total_bytes\":4,\"content_fingerprint\":\"A\",\"files\":[{\"rel\":\"../evil.txt\",\"size\":4,\"sha256\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}]}");
                }
                var ev = za.CreateEntry("saves/../evil.txt");
                using (var sw = new StreamWriter(ev.Open(), new UTF8Encoding(false))) sw.Write("EVIL");
            }
            SaveRestoreResult rSlip = SaveVault.RestoreFromZipStatic(slipZip, newBuild, vaultDir, "0.1.5a", newOut, null);
            Assert(!rSlip.Success && !File.Exists(Path.Combine(newBuild, "evil.txt"))
                && File.ReadAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat")) == "HERO_PROGRESS_V1",
                "sv_restore_blocks_zip_slip_traversal", rSlip.Error);

            // Fault injection rollback after moving live saves -> restores original live saves cleanly
            File.WriteAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat"), "LIVE_ROLLBACK_SENTINEL");
            SaveRestoreResult rFault = SaveVault.RestoreFromZipStatic(
                man1.Snapshot.ZipPath, newBuild, vaultDir, "0.1.5a", newOut, null,
                delegate(string pt) {
                    if (pt == "after_move_old") throw new IOException("simulated power loss mid-swap");
                });
            Assert(!rFault.Success && File.ReadAllText(Path.Combine(liveSaves, "xgamesave", "slot0", "save.dat")) == "LIVE_ROLLBACK_SENTINEL",
                "sv_restore_fault_rolls_back_original_saves", rFault.Error);

            // Interrupted crash recovery: missing saves + orphaned saves.__restore_old_* + leftover tmp
            string crashBuild = Path.Combine(svRoot, "crash_build");
            string orphanedOld = Path.Combine(crashBuild, "saves.__restore_old_deadbeef");
            string orphanedTmp = Path.Combine(crashBuild, "saves.__restore_tmp_deadbeef");
            Directory.CreateDirectory(Path.Combine(orphanedOld, "xgamesave"));
            Directory.CreateDirectory(orphanedTmp);
            File.WriteAllText(Path.Combine(orphanedOld, "xgamesave", "recovered.bin"), "SAVED_BY_RECOVERY");
            SaveVault.RecoverInterruptedRestoreStatic(crashBuild, null);
            Assert(File.Exists(Path.Combine(crashBuild, "saves", "xgamesave", "recovered.bin"))
                && File.ReadAllText(Path.Combine(crashBuild, "saves", "xgamesave", "recovered.bin")) == "SAVED_BY_RECOVERY"
                && !Directory.Exists(orphanedOld) && !Directory.Exists(orphanedTmp),
                "sv_startup_recovers_interrupted_restore_old_dir");

            // 6. ImportAndRestoreFolderStatic supports direct xgamesave\ folder selection (wraps xgamesave/ prefix)
            string xgsSrc = Path.Combine(svRoot, "legacy_direct_xgs", "xgamesave");
            Directory.CreateDirectory(xgsSrc);
            File.WriteAllText(Path.Combine(xgsSrc, "containers.index"), "DIRECT_XGS_OK");
            string importBuild = Path.Combine(svRoot, "import_target", "build");
            Directory.CreateDirectory(importBuild);
            SaveSnapshotInfo impSnap;
            SaveRestoreResult rImp = SaveVault.ImportAndRestoreFolderStatic(xgsSrc, importBuild, vaultDir, "0.1.5a", Path.Combine(svRoot, "import_target"), null, out impSnap);
            Assert(rImp.Success && impSnap != null
                && File.ReadAllText(Path.Combine(importBuild, "saves", "xgamesave", "containers.index")) == "DIRECT_XGS_OK",
                "sv_import_direct_xgamesave_folder_preserves_prefix", rImp.Error);

            // 7. Live STA WPF Save Vault UI: Home recovery hint visibility, auto_backup_saves persistence, Restore modal
            string uiOut = Path.Combine(svRoot, "ui_out");
            string uiLa = Path.Combine(svRoot, "ui_localapp");
            Directory.CreateDirectory(Path.Combine(uiOut, "build"));
            Directory.CreateDirectory(uiLa);
            string prevLa = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
            string prevSv = Environment.GetEnvironmentVariable("GTA6_TEST_SAVE_VAULT");
            Exception staErr = null;
            var sta = new Thread(delegate() {
                try {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", uiLa);
                    Environment.SetEnvironmentVariable("GTA6_TEST_SAVE_VAULT", vaultDir);
                    var form = new LauncherForm(null, uiOut, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        // Trigger output validation directly in headless STA test (OnFormLoad runs only on Show)
                        form.OutputPathText = uiOut;
                        form.RefreshSaveVaultUi();
                        Assert(form.IsHomeSaveHintVisible && form.AutoBackupSavesValue,
                            "sv_ui_home_recovery_hint_shown_when_live_empty_and_vault_nonempty",
                            "status=" + form.VaultStatusText);

                        // Toggle auto_backup_saves persists cleanly
                        form.SetAutoBackupSavesForTest(false);
                        string pFile = Path.Combine(uiLa, LauncherForm.UserPrefsFolderName, "launcher_prefs.txt");
                        Assert(!form.AutoBackupSavesValue && File.Exists(pFile) && File.ReadAllText(pFile, Encoding.UTF8).Contains("auto_backup_saves=0"),
                            "sv_ui_auto_backup_saves_toggle_persists_false");
                        form.SetAutoBackupSavesForTest(true);
                        Assert(form.AutoBackupSavesValue && File.ReadAllText(pFile, Encoding.UTF8).Contains("auto_backup_saves=1"),
                            "sv_ui_auto_backup_saves_toggle_persists_true");

                        // Once live saves exist, Home recovery hint hides automatically
                        Directory.CreateDirectory(Path.Combine(uiOut, "build", "saves", "xgamesave"));
                        File.WriteAllText(Path.Combine(uiOut, "build", "saves", "xgamesave", "live.bin"), "LIVE");
                        form.RefreshSaveVaultUi();
                        Assert(!form.IsHomeSaveHintVisible, "sv_ui_home_recovery_hint_hides_once_live_saves_exist");

                        // Restore modal demo state populates 3 snapshots & opens cleanly
                        form.InjectDemoUiStateForVerification("vault_modal");
                        Assert(form.IsSaveVaultModalOpen && form.VaultModalItemCount == 3,
                            "sv_ui_vault_modal_demo_opens_with_3_snapshots");
                        form.SetSaveVaultModalVisible(false, false);
                        Assert(!form.IsSaveVaultModalOpen, "sv_ui_vault_modal_closes");
                    } finally {
                        form.Close();
                    }
                } catch (Exception ex) {
                    staErr = ex;
                } finally {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLa);
                    Environment.SetEnvironmentVariable("GTA6_TEST_SAVE_VAULT", prevSv);
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join(20000);
            Assert(staErr == null, "sv_ui_sta_completed_cleanly", staErr != null ? staErr.ToString() : "");

            // 8. Universal Cross-Port Save Compatibility (7952987A / VIctory / WingVIn / Suspect / mandy / Vodka / Loose / Export Round-Trip)
            Assert(SaveVault.Compute7952ContainerFolderNameStatic("SARC0000") == "SARC0000~f3a9b4e1a0576c96",
                "sv_univ_fnv1a_sarc0000_exact_match");
            Assert(SaveVault.Compute7952ContainerFolderNameStatic("Player") == "Player~333dc56ddffd8ea0",
                "sv_univ_fnv1a_player_exact_match");
            Assert(SaveVault.Compute7952ContainerFolderNameStatic("SettingsProfileSettings") == "SettingsProfileSettings~0b4e25fca06268d0",
                "sv_univ_fnv1a_settings_exact_match");

            byte[] sampleHdr = new byte[296];
            for (int hi = 0; hi < sampleHdr.Length; hi++) sampleHdr[hi] = (byte)((hi * 13 + 7) & 0xFF);
            byte[] sampleDatV1 = new byte[4096];
            for (int di = 0; di < sampleDatV1.Length; di++) sampleDatV1[di] = (byte)((di * 3 + 1) & 0xFF);
            byte[] sampleDatV2 = new byte[4096];
            for (int di = 0; di < sampleDatV2.Length; di++) sampleDatV2[di] = (byte)((di * 7 + 5) & 0xFF);
            byte[] samplePlayerDat = new byte[1024];
            for (int pi = 0; pi < samplePlayerDat.Length; pi++) samplePlayerDat[pi] = (byte)((pi + 99) & 0xFF);

            // Build realistic multi-version 7952987A save tree (v1 old, v2 latest valid, v3.new incomplete, v4 missing blob 1)
            string port7952Root = Path.Combine(svRoot, "other_port_wingvin");
            string contRoot7952 = Path.Combine(port7952Root, "7952987A", "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a");
            string sarcDir7952 = Path.Combine(contRoot7952, "SARC0000~f3a9b4e1a0576c96");
            Directory.CreateDirectory(Path.Combine(sarcDir7952, "v1"));
            Directory.CreateDirectory(Path.Combine(sarcDir7952, "v2"));
            Directory.CreateDirectory(Path.Combine(sarcDir7952, "v3.new"));
            Directory.CreateDirectory(Path.Combine(sarcDir7952, "v4"));
            var sarcBlobs = new List<string>(new string[] { "Save Game Data", "Save Game Header" });
            byte[] sarcMan = SaveVault.Encode7952ManifestStatic("SARC0000", "SARC0000", sarcBlobs);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v1", "manifest"), sarcMan);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v1", "0"), sampleDatV1);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v1", "1"), sampleHdr);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v2", "manifest"), sarcMan);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v2", "0"), sampleDatV2);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v2", "1"), sampleHdr);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v3.new", "manifest"), sarcMan);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v3.new", "0"), sampleDatV1);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v4", "manifest"), sarcMan);
            File.WriteAllBytes(Path.Combine(sarcDir7952, "v4", "0"), sampleDatV1); // intentionally missing blob "1"

            string playerDir7952 = Path.Combine(contRoot7952, "Player~333dc56ddffd8ea0", "v1");
            Directory.CreateDirectory(playerDir7952);
            File.WriteAllBytes(Path.Combine(playerDir7952, "manifest"), SaveVault.Encode7952ManifestStatic("Player", "Player", sarcBlobs));
            File.WriteAllBytes(Path.Combine(playerDir7952, "0"), samplePlayerDat);
            File.WriteAllBytes(Path.Combine(playerDir7952, "1"), sampleHdr);

            // Import from top-level port root -> stores natively in unified 7952987A format, picking v2 for SARC0000 and v1 for Player
            string univTargetBuild = Path.Combine(svRoot, "univ_import_target", "build");
            Directory.CreateDirectory(univTargetBuild);
            SaveSnapshotInfo univImpSnap;
            SaveFormatKind univFmt;
            int univConts;
            SaveRestoreResult r7952 = SaveVault.ImportAndRestoreAnyFolderStatic(
                port7952Root, univTargetBuild, vaultDir, "0.1.8", Path.Combine(svRoot, "univ_import_target"), null,
                out univImpSnap, out univFmt, out univConts);
            string univ7952Out = Path.Combine(univTargetBuild, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
            string univSarc0 = SaveVault.ToLongPathStatic(Path.Combine(univ7952Out, "SARC0000~f3a9b4e1a0576c96", "v1", "0"));
            string univSarc1 = SaveVault.ToLongPathStatic(Path.Combine(univ7952Out, "SARC0000~f3a9b4e1a0576c96", "v1", "1"));
            byte[] gotDatV2 = File.Exists(univSarc0) ? File.ReadAllBytes(univSarc0) : new byte[0];
            byte[] gotHdr = File.Exists(univSarc1) ? File.ReadAllBytes(univSarc1) : new byte[0];
            Assert(r7952.Success && univFmt == SaveFormatKind.XGameSave7952987A && univConts == 2
                && File.Exists(SaveVault.ToLongPathStatic(Path.Combine(univ7952Out, "SARC0000~f3a9b4e1a0576c96", "v1", "manifest")))
                && ByteArraysEqual(gotDatV2, sampleDatV2) && ByteArraysEqual(gotHdr, sampleHdr)
                && File.Exists(SaveVault.ToLongPathStatic(Path.Combine(univ7952Out, "Player~333dc56ddffd8ea0", "v1", "manifest"))),
                "sv_univ_import_7952_selects_highest_valid_version_v2_and_exact_bytes", r7952.Error);

            // Stripped v1 without manifest (0=296B header, 1=4096B data) -> normalized into unified 7952987A
            string strippedV1 = Path.Combine(svRoot, "stripped_v1", "SARC0015~f3ad35e1a05a7da0", "v1");
            Directory.CreateDirectory(strippedV1);
            File.WriteAllBytes(Path.Combine(strippedV1, "0"), sampleHdr);
            File.WriteAllBytes(Path.Combine(strippedV1, "1"), sampleDatV2);
            string stripTarget = Path.Combine(svRoot, "strip_target", "build");
            Directory.CreateDirectory(stripTarget);
            SaveRestoreResult rStrip = SaveVault.ImportAndRestoreAnyFolderStatic(
                strippedV1, stripTarget, vaultDir, "0.1.8", Path.Combine(svRoot, "strip_target"), null,
                out univImpSnap, out univFmt, out univConts);
            string strip7952Out = Path.Combine(stripTarget, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
            Assert(rStrip.Success && univConts == 1
                && File.Exists(SaveVault.ToLongPathStatic(Path.Combine(strip7952Out, "SARC0015~f3ad35e1a05a7da0", "v1", "manifest")))
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(Path.Combine(strip7952Out, "SARC0015~f3ad35e1a05a7da0", "v1", "0"))), sampleDatV2)
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(Path.Combine(strip7952Out, "SARC0015~f3ad35e1a05a7da0", "v1", "1"))), sampleHdr),
                "sv_univ_import_stripped_v1_without_manifest_infers_header_and_data", rStrip.Error);

            // Legacy percent-encoded blob filenames + loose raw files at root -> normalized into unified 7952987A
            string looseDir = Path.Combine(svRoot, "my_downloaded_save");
            Directory.CreateDirectory(looseDir);
            File.WriteAllBytes(Path.Combine(looseDir, "Save%20Game%20Data"), sampleDatV1);
            File.WriteAllBytes(Path.Combine(looseDir, "Save%20Game%20Header"), sampleHdr);
            string looseTarget = Path.Combine(svRoot, "loose_target", "build");
            Directory.CreateDirectory(looseTarget);
            SaveRestoreResult rLoose = SaveVault.ImportAndRestoreAnyFolderStatic(
                looseDir, looseTarget, vaultDir, "0.1.8", Path.Combine(svRoot, "loose_target"), null,
                out univImpSnap, out univFmt, out univConts);
            string loose7952Out = Path.Combine(looseTarget, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
            Assert(rLoose.Success && univFmt == SaveFormatKind.LooseRawBlobs && univConts == 1
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(Path.Combine(loose7952Out, "SARC0000~f3a9b4e1a0576c96", "v1", "0"))), sampleDatV1),
                "sv_univ_import_percent_encoded_loose_blobs_maps_to_sarc0000", rLoose.Error);

            // Universal Export (Dual-Format ZIP & Pure 7952987A ZIP) + Lossless Round-Trip Re-Import via ImportAndRestoreAnyZipStatic
            string dualZip = Path.Combine(svRoot, "exported_universal_dual.zip");
            SaveExportResult expDual = SaveVault.ExportSavesToZipStatic(
                Path.Combine(univTargetBuild, "saves"), false, dualZip, UniversalExportFormat.UniversalDualZip, "0.1.8", svRoot, null);
            Assert(expDual.Success && expDual.ExportedContainers == 2 && File.Exists(dualZip),
                "sv_univ_export_dual_zip_succeeds", expDual.Error);

            string only7952Zip = Path.Combine(svRoot, "exported_7952_only.zip");
            SaveExportResult exp7952 = SaveVault.ExportSavesToZipStatic(
                Path.Combine(univTargetBuild, "saves"), false, only7952Zip, UniversalExportFormat.OtherPorts7952987AZip, "0.1.8", svRoot, null);
            Assert(exp7952.Success && exp7952.ExportedContainers == 2 && File.Exists(only7952Zip),
                "sv_univ_export_7952_zip_succeeds", exp7952.Error);

            // Re-import Universal Dual ZIP & Pure 7952 ZIP cleanly into fresh Snap targets (unified 7952987A on disk)
            string rtDualBuild = Path.Combine(svRoot, "rt_dual", "build");
            Directory.CreateDirectory(rtDualBuild);
            SaveRestoreResult rRtDual = SaveVault.ImportAndRestoreAnyZipStatic(
                dualZip, rtDualBuild, vaultDir, "0.1.8", Path.Combine(svRoot, "rt_dual"), null,
                out univImpSnap, out univFmt, out univConts);
            string rtDual7952 = Path.Combine(rtDualBuild, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
            Assert(rRtDual.Success && univFmt == SaveFormatKind.UniversalDualZip && univConts == 2
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(Path.Combine(rtDual7952, "SARC0000~f3a9b4e1a0576c96", "v1", "0"))), sampleDatV2),
                "sv_univ_roundtrip_dual_zip_exact_bytes", rRtDual.Error);

            string rt7952Build = Path.Combine(svRoot, "rt_7952", "build");
            Directory.CreateDirectory(rt7952Build);
            SaveRestoreResult rRt7952 = SaveVault.ImportAndRestoreAnyZipStatic(
                only7952Zip, rt7952Build, vaultDir, "0.1.8", Path.Combine(svRoot, "rt_7952"), null,
                out univImpSnap, out univFmt, out univConts);
            string rtOnly7952 = Path.Combine(rt7952Build, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar));
            Assert(rRt7952.Success && univFmt == SaveFormatKind.XGameSave7952987A && univConts == 2
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(Path.Combine(rtOnly7952, "Player~333dc56ddffd8ea0", "v1", "0"))), samplePlayerDat),
                "sv_univ_roundtrip_7952_zip_exact_bytes", rRt7952.Error);

            // Direct Export to 7952987A folder atomically increments v1 -> v2
            string expDir7952 = Path.Combine(svRoot, "direct_export_7952");
            SaveExportResult dExp1 = SaveVault.ExportSavesTo7952FolderStatic(Path.Combine(univTargetBuild, "saves"), false, expDir7952, null);
            SaveExportResult dExp2 = SaveVault.ExportSavesTo7952FolderStatic(Path.Combine(univTargetBuild, "saves"), false, expDir7952, null);
            Assert(dExp1.Success && dExp2.Success
                && Directory.Exists(SaveVault.ToLongPathStatic(Path.Combine(dExp2.OutputPath, "SARC0000~f3a9b4e1a0576c96", "v1")))
                && Directory.Exists(SaveVault.ToLongPathStatic(Path.Combine(dExp2.OutputPath, "SARC0000~f3a9b4e1a0576c96", "v2"))),
                "sv_univ_direct_7952_folder_export_increments_v1_to_v2", dExp2.Error);

            // Security: third-party ZIP without manifest.json containing Zip-Slip MUST be blocked
            string extSlipZip = Path.Combine(svRoot, "ext_zipslip.zip");
            using (var za = ZipFile.Open(extSlipZip, ZipArchiveMode.Create)) {
                var ze = za.CreateEntry("../escape.txt");
                using (var sw = new StreamWriter(ze.Open(), new UTF8Encoding(false))) sw.Write("BAD");
            }
            SaveRestoreResult rExtSlip = SaveVault.ImportAndRestoreAnyZipStatic(
                extSlipZip, rt7952Build, vaultDir, "0.1.8", Path.Combine(svRoot, "rt_7952"), null,
                out univImpSnap, out univFmt, out univConts);
            Assert(!rExtSlip.Success, "sv_univ_ext_zip_blocks_zip_slip", rExtSlip.Error);

            // Auto-Scan finds external 7952987A port save folder and excludes active output dir
            List<DetectedExternalSaveSource> scanned = SaveVault.ScanOtherPortsSavesStatic(
                Path.Combine(svRoot, "univ_import_target"),
                new string[] { port7952Root, Path.Combine(svRoot, "univ_import_target") });
            Assert(scanned.Count == 1 && scanned[0].Format == SaveFormatKind.XGameSave7952987A && scanned[0].ContainerCount == 2 && scanned[0].SlotCount == 1,
                "sv_univ_autoscan_finds_7952_port_and_excludes_active_output");

            // Custom shared save dir prefs roundtrip + GTA6_SAVE_DIR launch env propagation
            var prefIn = new LauncherForm.LauncherPrefsData { CustomSaveDir = port7952Root };
            string prefTxt = LauncherForm.FormatLauncherPrefsStatic(prefIn);
            var prefOut = LauncherForm.ParseLauncherPrefsStatic(prefTxt);
            Assert(prefOut.CustomSaveDir == port7952Root, "sv_univ_custom_save_dir_prefs_roundtrip", prefOut.CustomSaveDir);
            var envCheck = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(
                delegate(string k, string v) { envCheck[k] = v; },
                @"E:\Snap\assets", @"E:\Snap\build", false, "2560x1440", 0.07, false, @"E:\Snap\build\playtests\s1",
                null, false, true, true, port7952Root);
            Assert(envCheck.ContainsKey("GTA6_SAVE_DIR") && envCheck["GTA6_SAVE_DIR"] == port7952Root,
                "sv_univ_custom_save_dir_propagates_gta6_save_dir_env");
            var prewarmEnv = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(
                delegate(string k, string v) { prewarmEnv[k] = v; },
                @"E:\Snap\assets", @"E:\Snap\build", true, "2560x1440", 0.07, false, "",
                null, false, true, true, port7952Root);
            Assert(prewarmEnv.ContainsKey("GTA6_SAVE_DIR") && prewarmEnv["GTA6_SAVE_DIR"] == "",
                "sv_univ_prewarm_leaves_gta6_save_dir_empty");

            // Custom shared launcher root narrowing: never sweeps executables/logs sitting beside 7952987A\
            File.WriteAllText(Path.Combine(port7952Root, "WingVIn.exe"), "FAKE_EXE_MUST_NOT_BE_BACKED_UP");
            string narrowedDir, narrowedPfx;
            SaveVault.ResolveCustomSaveBackupSourceStatic(port7952Root, out narrowedDir, out narrowedPfx);
            int narrowedCnt; long narrowedBytes;
            SaveVault.CountLiveSavesFastStatic(narrowedDir, out narrowedCnt, out narrowedBytes);
            Assert(narrowedPfx == "7952987A/" && narrowedDir.EndsWith("7952987A", StringComparison.OrdinalIgnoreCase) && narrowedCnt > 0,
                "sv_univ_custom_dir_backup_narrows_to_7952_excluding_launcher_exe",
                "dir=" + narrowedDir + " pfx=" + narrowedPfx + " cnt=" + narrowedCnt);

            // Long-path (>275 char) 7952987A restore & readback works cleanly on .NET 4.8 without PathTooLongException
            string deepBuild = Path.Combine(svRoot, "deep_dir_alpha_0123456789", "nested_beta_0123456789", "gamma_0123456789", "delta_0123456789_0123456789", "build");
            Directory.CreateDirectory(SaveVault.ToLongPathStatic(deepBuild));
            SaveRestoreResult rDeep = SaveVault.ImportAndRestoreAnyZipStatic(
                only7952Zip, deepBuild, vaultDir, "0.1.8", Path.GetDirectoryName(deepBuild), null,
                out univImpSnap, out univFmt, out univConts);
            string deepManifestPath = Path.Combine(deepBuild, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar), "SettingsProfileSettings~0b4e25fca06268d0", "v1", "manifest");
            string deepSarc0Path = Path.Combine(deepBuild, "saves", SaveVault.XGameSave7952SubPath.Replace('/', Path.DirectorySeparatorChar), "SARC0000~f3a9b4e1a0576c96", "v1", "0");
            Assert(rDeep.Success && deepSarc0Path.Length > 260
                && File.Exists(SaveVault.ToLongPathStatic(deepSarc0Path))
                && ByteArraysEqual(File.ReadAllBytes(SaveVault.ToLongPathStatic(deepSarc0Path)), sampleDatV2),
                "sv_univ_long_path_gt260_7952_roundtrip_succeeds",
                "len=" + deepSarc0Path.Length + " err=" + rDeep.Error + " manLen=" + deepManifestPath.Length);
        }

        private static bool ByteArraysEqual(byte[] a, byte[] b) {
            if (a == null || b == null || a.Length != b.Length) return false;
            for (int i = 0; i < a.Length; i++) {
                if (a[i] != b[i]) return false;
            }
            return true;
        }

        private static void TestWorkerThreadBudgetPlanAnd014CanonicalSha(string workDir) {
            Console.WriteLine("=== Regression: 0.1.4a Worker-Thread BuildCurrentBudgetPlan WPF Safety + 0.1.4 Cooker SHA ===");
            // 1. 0.1.4 / 0.1.4a & 0.1.5 Snap workspace rpf9_cooker & bink_cooker canonical SHA mapping (Steps 2-5 skip)
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.T1MatDepth014Rpf9CookerSha256)
                == LauncherForm.Legacy0018Rpf9CookerSha256,
                "v014a_rpf9_cooker_sha_canonicalizes_to_legacy0018");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Rebuild014BinkCookerSha256)
                == LauncherForm.LegacyByteIdenticalBinkCookerSha256,
                "v014a_bink_cooker_sha_canonicalizes_to_legacy_bink");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.Snap015Rpf9CookerSha256)
                == LauncherForm.Legacy0018Rpf9CookerSha256,
                "v015_snap_rpf9_cooker_sha_canonicalizes_to_legacy0018");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Snap015BinkCookerSha256)
                == LauncherForm.LegacyByteIdenticalBinkCookerSha256,
                "v015_snap_bink_cooker_sha_canonicalizes_to_legacy_bink");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.Snap016Rpf9CookerSha256)
                == LauncherForm.Legacy0018Rpf9CookerSha256,
                "v016_snap_rpf9_cooker_sha_canonicalizes_to_legacy0018");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Snap016BinkCookerSha256)
                == LauncherForm.LegacyByteIdenticalBinkCookerSha256,
                "v016_snap_bink_cooker_sha_canonicalizes_to_legacy_bink");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", LauncherForm.Snap019Rpf9CookerSha256)
                == LauncherForm.Legacy0018Rpf9CookerSha256,
                "v019_snap_rpf9_cooker_sha_canonicalizes_to_legacy0018");
            Assert(LauncherForm.CanonicalizeToolShaForTokenStatic("bink_cooker.exe", LauncherForm.Snap019BinkCookerSha256)
                == LauncherForm.LegacyByteIdenticalBinkCookerSha256,
                "v019_snap_bink_cooker_sha_canonicalizes_to_legacy_bink");

            // 2. Real STA WPF LauncherForm + real non-UI background thread calling BuildCurrentBudgetPlan
            string xtDir = Path.Combine(workDir, "v014a_xthread");
            string xtSrc = Path.Combine(xtDir, "src_ro");
            string xtOut = Path.Combine(xtDir, "out_pc");
            string xtLa = Path.Combine(xtDir, "localapp");
            if (Directory.Exists(xtDir)) Directory.Delete(xtDir, true);
            Directory.CreateDirectory(xtSrc);
            Directory.CreateDirectory(xtOut);
            Directory.CreateDirectory(xtLa);

            string prevLa = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
            Exception staErr = null;
            var sta = new Thread(delegate() {
                try {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", xtLa);
                    var form = new LauncherForm(xtSrc, xtOut, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        Exception bgErr1 = null;
                        Exception bgErr2 = null;
                        bool bgWasNonUi = false;
                        SpaceBudgetPlan bgPlanWithOverride = null;
                        SpaceBudgetPlan bgPlanFallback = null;
                        var bg = new Thread(delegate() {
                            bgWasNonUi = !form.Dispatcher.CheckAccess();
                            try {
                                bgPlanWithOverride = form.BuildCurrentBudgetPlan(false, xtSrc);
                            } catch (Exception ex) {
                                bgErr1 = ex;
                            }
                            try {
                                bgPlanFallback = form.BuildCurrentBudgetPlan(false);
                            } catch (Exception ex) {
                                bgErr2 = ex;
                            }
                        });
                        bg.IsBackground = true;
                        bg.Start();
                        bg.Join(15000);
                        Assert(bgWasNonUi && bgErr1 == null && bgPlanWithOverride != null && bgPlanWithOverride.OutputVolume != null,
                            "v014a_worker_thread_budget_plan_with_override_no_dispatcher_exception",
                            bgErr1 != null ? bgErr1.ToString() : "ok");
                        Assert(bgWasNonUi && bgErr2 == null && bgPlanFallback != null && bgPlanFallback.OutputVolume != null,
                            "v014a_worker_thread_budget_plan_defensive_checkaccess_no_exception",
                            bgErr2 != null ? bgErr2.ToString() : "ok");
                    } finally {
                        form.Close();
                    }
                } catch (Exception ex) {
                    staErr = ex;
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join(20000);
            Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLa);
            Assert(staErr == null, "v014a_worker_thread_budget_plan_sta_clean", staErr != null ? staErr.ToString() : "");
        }

        private static void TestCrashDiagModeSwitch(string workDir) {
            Console.WriteLine("=== [0.1.6a] GPU Crash Diagnostic Mode Toggle, Prefs Roundtrip, Prewarm Isolation & STA UI ===");

            // 1. Prefs default OFF + parse/format roundtrip
            var pDef = LauncherForm.ParseLauncherPrefsStatic("");
            Assert(!pDef.CrashDiagMode, "v016a_crash_diag_default_off");

            string fmtOn = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData { CrashDiagMode = true });
            var pOn = LauncherForm.ParseLauncherPrefsStatic(fmtOn);
            Assert(fmtOn.Contains("crash_diag_mode=1") && pOn.CrashDiagMode, "v016a_crash_diag_prefs_roundtrip_on");

            string fmtOff = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData { CrashDiagMode = false });
            var pOff = LauncherForm.ParseLauncherPrefsStatic(fmtOff);
            Assert(fmtOff.Contains("crash_diag_mode=0") && !pOff.CrashDiagMode, "v016a_crash_diag_prefs_roundtrip_off");

            Assert(LauncherForm.ParseLauncherPrefsStatic("crash_diag_mode=true\n").CrashDiagMode
                && LauncherForm.ParseLauncherPrefsStatic("crash_diag_mode=on\n").CrashDiagMode
                && !LauncherForm.ParseLauncherPrefsStatic("crash_diag_mode=false\n").CrashDiagMode
                && !LauncherForm.ParseLauncherPrefsStatic("crash_diag_mode=off\n").CrashDiagMode
                && !LauncherForm.ParseLauncherPrefsStatic("crash_diag_mode=garbage\n").CrashDiagMode,
                "v016a_crash_diag_prefs_parse_variants");

            // 2. ApplyGameDiagEnvStatic matrix: gameplay OFF, gameplay ON, prewarm forced OFF even if crashDiagMode=true
            var envGameOff = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envGameOff[k] = v; }, @"Y:\a", @"Y:\b", false, "auto", 0.07, false, @"Y:\s", null, false);
            Assert(envGameOff["GTA6_D3D12_DEBUG"] == "0"
                && envGameOff["GTA6_DRED"] == "0"
                && envGameOff["GTA6_DIAG_HANG"] == "0"
                && envGameOff["GTA6_DIAG_SYNC_RING"] == "0"
                && envGameOff["GTA6_TDR_WAIT_MS"] == "0",
                "v016a_crash_diag_env_game_off_zero_overhead");

            var envGameOn = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envGameOn[k] = v; }, @"Y:\a", @"Y:\b", false, "auto", 0.07, false, @"Y:\s", null, true);
            Assert(envGameOn["GTA6_D3D12_DEBUG"] == "0"
                && envGameOn["GTA6_DRED"] == "1"
                && envGameOn["GTA6_DIAG_HANG"] == "1"
                && envGameOn["GTA6_DIAG_SYNC_RING"] == "1"
                && envGameOn["GTA6_TDR_WAIT_MS"] == "12000"
                && envGameOn["GTA6_CRASH_LOG"] == "1"
                && envGameOn["GTA6_MINIDUMP"] == "1",
                "v016a_crash_diag_env_game_on_full_forensics");

            var envPrewarmOn = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envPrewarmOn[k] = v; }, @"Y:\a", @"Y:\b", true, "auto", 0.07, false, null, null, true);
            Assert(envPrewarmOn["GTA6_D3D12_DEBUG"] == "0"
                && envPrewarmOn["GTA6_DRED"] == "0"
                && envPrewarmOn["GTA6_DIAG_HANG"] == "0"
                && envPrewarmOn["GTA6_DIAG_SYNC_RING"] == "0"
                && envPrewarmOn["GTA6_TDR_WAIT_MS"] == "0",
                "v016a_crash_diag_env_prewarm_strictly_isolated");

            // 3. Real STA WPF LauncherForm persistence, reload, CLI --crash-diag & bilingual UI
            string cdDir = Path.Combine(workDir, "v016a_crash_diag_sta");
            string cdLa = Path.Combine(cdDir, "localapp");
            if (Directory.Exists(cdDir)) Directory.Delete(cdDir, true);
            Directory.CreateDirectory(cdLa);

            string prevLa = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
            Exception staErr = null;
            var sta = new Thread(delegate() {
                try {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", cdLa);
                    string pFile = Path.Combine(cdLa, LauncherForm.UserPrefsFolderName, "launcher_prefs.txt");
                    var form1 = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        Assert(!form1.CrashDiagModeValue, "v016a_sta_default_off");
                        form1.SetCrashDiagModeForTest(true);
                        Assert(form1.CrashDiagModeValue && File.Exists(pFile) && File.ReadAllText(pFile, Encoding.UTF8).Contains("crash_diag_mode=1"),
                            "v016a_sta_toggle_on_and_persisted");
                        form1.SetLanguagePrefForTest(LauncherLanguagePref.EnUs, false);
                        form1.SetLanguagePrefForTest(LauncherLanguagePref.ZhCn, false);

                        bool migOn;
                        var reloadedOn = LauncherForm.LoadLauncherPrefsWithMigrationStatic(null, null, cdLa, out migOn, null);
                        Assert(reloadedOn.CrashDiagMode && !migOn, "v016a_sta_reload_persisted_on");

                        form1.SetCrashDiagModeForTest(false);
                        Assert(!form1.CrashDiagModeValue && File.ReadAllText(pFile, Encoding.UTF8).Contains("crash_diag_mode=0"),
                            "v016a_sta_toggle_back_off_and_persisted");
                    } finally {
                        form1.Close();
                    }

                    // CLI --crash-diag forces ON even when persisted pref is OFF
                    var form3 = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null, false, false, true);
                    try {
                        Assert(form3.CrashDiagModeValue, "v016a_sta_cli_override_on");
                    } finally {
                        form3.Close();
                    }
                } catch (Exception ex) {
                    staErr = ex;
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join(20000);
            Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLa);
            Assert(staErr == null, "v016a_crash_diag_sta_clean", staErr != null ? staErr.ToString() : "");
        }

        private static void TestF9ReproOptInAndDualTierExport(string workDir) {
            Console.WriteLine("=== [F9-REPRO] Default-ON switches, env gating, dual-tier feedback export & zero-player-save-touch ===");
            string dir = Path.Combine(workDir, "f9_repro_dual_export");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            // 1. Prefs default ON & dependent clamp (F9ReproIncludeSave cannot stay true if F9ReproRecord=false)
            var defP = LauncherForm.ParseLauncherPrefsStatic("");
            Assert(defP.F9ReproRecord && defP.F9ReproIncludeSave, "f9_prefs_default_on");

            var clampedP = LauncherForm.ParseLauncherPrefsStatic("f9_repro_record=0\nf9_repro_include_save=1\n");
            Assert(!clampedP.F9ReproRecord && !clampedP.F9ReproIncludeSave, "f9_prefs_save_clamped_off_when_repro_off");

            string fmtInputOnly = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                F9ReproRecord = true, F9ReproIncludeSave = false
            });
            var rtInputOnly = LauncherForm.ParseLauncherPrefsStatic(fmtInputOnly);
            Assert(rtInputOnly.F9ReproRecord && !rtInputOnly.F9ReproIncludeSave
                && fmtInputOnly.Contains("f9_repro_record=1") && fmtInputOnly.Contains("f9_repro_include_save=0"),
                "f9_prefs_roundtrip_input_only");

            string fmtWithSave = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                F9ReproRecord = true, F9ReproIncludeSave = true
            });
            var rtWithSave = LauncherForm.ParseLauncherPrefsStatic(fmtWithSave);
            Assert(rtWithSave.F9ReproRecord && rtWithSave.F9ReproIncludeSave
                && fmtWithSave.Contains("f9_repro_record=1") && fmtWithSave.Contains("f9_repro_include_save=1"),
                "f9_prefs_roundtrip_with_save");

            // 2. ApplyGameDiagEnvStatic default ON in gameplay, explicit opt-out, and forced OFF in prewarm
            var envDef = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envDef[k] = v; },
                @"Y:\a", @"Y:\b", false, "1920x1080", 0.07, false, @"Y:\sess");
            Assert(envDef["GTA6_USER_MARK"] == "1"
                && envDef["GTA6_F9_REPRO"] == "1"
                && envDef["GTA6_F9_INCLUDE_SAVE"] == "1",
                "f9_env_default_on_with_user_mark");

            var envReproOnly = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envReproOnly[k] = v; },
                @"Y:\a", @"Y:\b", false, "1920x1080", 0.07, false, @"Y:\sess", null, false, true, false);
            Assert(envReproOnly["GTA6_F9_REPRO"] == "1" && envReproOnly["GTA6_F9_INCLUDE_SAVE"] == "0",
                "f9_env_repro_input_only");

            var envReproOff = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envReproOff[k] = v; },
                @"Y:\a", @"Y:\b", false, "1920x1080", 0.07, false, @"Y:\sess", null, false, false, true);
            Assert(envReproOff["GTA6_F9_REPRO"] == "0" && envReproOff["GTA6_F9_INCLUDE_SAVE"] == "0",
                "f9_env_repro_explicit_opt_out");

            var envPrewarm = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envPrewarm[k] = v; },
                @"Y:\a", @"Y:\b", true, "1920x1080", 0.07, false, @"Y:\sess", null, true, true, true);
            Assert(envPrewarm["GTA6_F9_REPRO"] == "0" && envPrewarm["GTA6_F9_INCLUDE_SAVE"] == "0",
                "f9_env_prewarm_forces_both_off");

            // 3. Build synthetic bloated multi-session buildDir (simulating #15/#32/#34 5-day crash & mark backlog)
            string buildDir = Path.Combine(dir, "build");
            Directory.CreateDirectory(buildDir);
            Directory.CreateDirectory(Path.Combine(buildDir, "saves", "xgamesave", "SARC0000"));
            string playerSaveFile = Path.Combine(buildDir, "saves", "xgamesave", "SARC0000", "Save Game Data");
            File.WriteAllText(playerSaveFile, "PLAYER_REAL_SAVE_DO_NOT_TOUCH", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(buildDir, "launcher.log"), "launcher ok\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(buildDir, "snap.log"), "game ok\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(buildDir, "snap_native.log"), "native ok\n", new UTF8Encoding(false));
            File.WriteAllText(Path.Combine(buildDir, "version.txt"), "0.1.6a\n", new UTF8Encoding(false));

            string newestMarkDir = null;
            for (int si = 1; si <= 5; si++) {
                string sDir = Path.Combine(buildDir, "playtests", string.Format("session_2026122{0}_120000", si));
                string sLogs = Path.Combine(sDir, "logs");
                Directory.CreateDirectory(sLogs);
                DateTime ts = new DateTime(2026, 12, 20 + si, 12, 0, 0, DateTimeKind.Utc);
                string dmp = Path.Combine(sLogs, string.Format("crash-2026122{0}-120000-100{0}.dmp", si));
                string bb = Path.Combine(sLogs, string.Format("blackbox_exit-2026122{0}-120000-100{0}.txt", si));
                File.WriteAllBytes(dmp, new byte[4096]);
                File.WriteAllText(bb, "bb " + si, new UTF8Encoding(false));
                File.SetLastWriteTimeUtc(dmp, ts);
                File.SetLastWriteTimeUtc(bb, ts);

                string mDir = Path.Combine(sDir, string.Format("mark_001_t{0}0.0s_f{0}00", si));
                string mSave = Path.Combine(mDir, "save");
                Directory.CreateDirectory(mSave);
                File.WriteAllText(Path.Combine(mDir, "mark.json"), "{\"mark_index\":1}\n", new UTF8Encoding(false));
                File.WriteAllText(Path.Combine(mDir, "telemetry_30s.tsv"), "frame\n1\n", new UTF8Encoding(false));
                File.WriteAllBytes(Path.Combine(mDir, "frame.png"), new byte[2048]);
                File.WriteAllBytes(Path.Combine(mDir, "clip.mp4"), new byte[16384]);
                File.WriteAllBytes(Path.Combine(mDir, "input_trace.bin"), new byte[512]);
                File.WriteAllText(Path.Combine(mDir, "replay.json"), "{\"schema_version\":1}\n", new UTF8Encoding(false));
                File.WriteAllBytes(Path.Combine(mSave, "slot.sav"), new byte[1024]);
                File.WriteAllBytes(Path.Combine(mSave, "slot.hdr"), new byte[296]);
                File.WriteAllBytes(Path.Combine(mSave, "slot_at_mark.sav"), new byte[1024]);
                File.WriteAllBytes(Path.Combine(mSave, "slot_at_mark.hdr"), new byte[296]);
                Directory.SetLastWriteTimeUtc(mDir, ts.AddMinutes(5));
                Directory.SetLastWriteTimeUtc(sDir, ts.AddMinutes(6));
                if (si == 5) newestMarkDir = mDir;
            }

            // 4. Tier-1 Feedback Export: trims old dumps/sessions & clip.mp4 bulk, while including latest 2 marks' F9 repro data + snapshots
            string liteZip = Path.Combine(dir, "lite.zip");
            int liteCount = LauncherForm.ExportLightweightFeedbackZipFiles(buildDir, liteZip, false, null, null);
            Assert(liteCount > 0 && File.Exists(liteZip), "f9_lite_export_created");
            using (var za = ZipFile.OpenRead(liteZip)) {
                int dmpCnt = 0, bbCnt = 0, pngCnt = 0, mp4Cnt = 0, traceCnt = 0, replayCnt = 0, saveCnt = 0;
                bool hasOldSess1 = false, hasSnapLog = false, hasPlayerSave = false;
                foreach (var e in za.Entries) {
                    string n = e.FullName;
                    if (n.EndsWith(".dmp", StringComparison.OrdinalIgnoreCase)) dmpCnt++;
                    if (n.StartsWith("blackbox_", StringComparison.OrdinalIgnoreCase)) bbCnt++;
                    if (n.EndsWith("/frame.png", StringComparison.OrdinalIgnoreCase)) pngCnt++;
                    if (n.EndsWith(".mp4", StringComparison.OrdinalIgnoreCase)) mp4Cnt++;
                    if (n.EndsWith("input_trace.bin", StringComparison.OrdinalIgnoreCase)) traceCnt++;
                    if (n.EndsWith("replay.json", StringComparison.OrdinalIgnoreCase)) replayCnt++;
                    if (n.IndexOf("/save/", StringComparison.OrdinalIgnoreCase) >= 0 && (n.EndsWith(".sav", StringComparison.OrdinalIgnoreCase) || n.EndsWith(".hdr", StringComparison.OrdinalIgnoreCase))) saveCnt++;
                    if (n.IndexOf("session_20261221", StringComparison.OrdinalIgnoreCase) >= 0) hasOldSess1 = true;
                    if (string.Equals(n, "snap.log", StringComparison.OrdinalIgnoreCase)) hasSnapLog = true;
                    if (n.IndexOf("SARC0000", StringComparison.OrdinalIgnoreCase) >= 0) hasPlayerSave = true;
                }
                Assert(dmpCnt == 1 && bbCnt <= 2 && pngCnt == 2 && mp4Cnt == 0
                    && traceCnt == 2 && replayCnt == 2 && saveCnt == 8
                    && hasSnapLog && !hasOldSess1 && !hasPlayerSave,
                    "f9_lite_export_trimmed_with_default_repro_data",
                    string.Format("dmp={0} bb={1} png={2} mp4={3} trace={4} replay={5} save={6} snap={7} old1={8} psav={9}",
                        dmpCnt, bbCnt, pngCnt, mp4Cnt, traceCnt, replayCnt, saveCnt, hasSnapLog, hasOldSess1, hasPlayerSave));
            }

            // 5. Legacy ExportFeedbackZipFiles includes F9 repro data and never touches player SARC0000
            string legZip = Path.Combine(dir, "legacy.zip");
            int legCount = LauncherForm.ExportFeedbackZipFiles(buildDir, legZip, false, null, null);
            Assert(legCount > 0 && File.Exists(legZip), "f9_legacy_export_created");
            using (var za = ZipFile.OpenRead(legZip)) {
                bool leakedPlayerSave = false;
                bool hasLegTrace = false, hasLegReplay = false, hasLegMarkSave = false;
                foreach (var e in za.Entries) {
                    if (e.FullName.IndexOf("SARC0000", StringComparison.OrdinalIgnoreCase) >= 0) {
                        leakedPlayerSave = true;
                    }
                    if (e.FullName.EndsWith("input_trace.bin", StringComparison.OrdinalIgnoreCase)) hasLegTrace = true;
                    if (e.FullName.EndsWith("replay.json", StringComparison.OrdinalIgnoreCase)) hasLegReplay = true;
                    if (e.FullName.IndexOf("/save/slot.sav", StringComparison.OrdinalIgnoreCase) >= 0) hasLegMarkSave = true;
                }
                Assert(!leakedPlayerSave && hasLegTrace && hasLegReplay && hasLegMarkSave,
                    "f9_legacy_export_includes_repro_never_touches_player_saves");
            }

            // 6. ListF9MarkCandidatesStatic returns newest-first with accurate flags
            var cands = LauncherForm.ListF9MarkCandidatesStatic(buildDir);
            Assert(cands.Count == 5 && cands[0].SessionName == "session_20261225_120000"
                && cands[0].HasInputTrace && cands[0].HasReplayJson && cands[0].HasSaveSnapshot && cands[0].HasClipMp4,
                "f9_mark_candidates_sorted_and_detected");

            // 7. Tier-2 Single-Mark Export WITHOUT save opt-in
            string reproNoSaveZip = Path.Combine(dir, "repro_nosave.zip");
            LauncherForm.F9ReproExportSummary sumNoSave;
            int cntNoSave = LauncherForm.ExportF9ReproBundleZipStatic(buildDir, newestMarkDir, reproNoSaveZip, false, null, null, out sumNoSave);
            Assert(cntNoSave > 0 && sumNoSave.IncludedInputTrace && sumNoSave.IncludedReplayJson && !sumNoSave.IncludedSaveSnapshot,
                "f9_repro_export_without_save_summary");
            using (var za = ZipFile.OpenRead(reproNoSaveZip)) {
                bool hasTrace = false, hasReplay = false, hasClip = false, hasAnySave = false, hasOtherSess = false, hasSnapLog = false;
                foreach (var e in za.Entries) {
                    if (e.FullName.EndsWith("input_trace.bin", StringComparison.OrdinalIgnoreCase)) hasTrace = true;
                    if (e.FullName.EndsWith("replay.json", StringComparison.OrdinalIgnoreCase)) hasReplay = true;
                    if (e.FullName.EndsWith("clip.mp4", StringComparison.OrdinalIgnoreCase)) hasClip = true;
                    if (e.FullName.EndsWith(".sav", StringComparison.OrdinalIgnoreCase) || e.FullName.EndsWith(".hdr", StringComparison.OrdinalIgnoreCase)) hasAnySave = true;
                    if (e.FullName.IndexOf("session_20261224", StringComparison.OrdinalIgnoreCase) >= 0) hasOtherSess = true;
                    if (string.Equals(e.FullName, "snap.log", StringComparison.OrdinalIgnoreCase)) hasSnapLog = true;
                }
                Assert(hasTrace && hasReplay && hasClip && hasSnapLog && !hasAnySave && !hasOtherSess,
                    "f9_repro_export_without_save_entries_strict");
            }

            // 8. Tier-2 Single-Mark Export WITH save snapshot
            string reproSaveZip = Path.Combine(dir, "repro_withsave.zip");
            LauncherForm.F9ReproExportSummary sumSave;
            int cntSave = LauncherForm.ExportF9ReproBundleZipStatic(buildDir, newestMarkDir, reproSaveZip, true, null, null, out sumSave);
            Assert(cntSave == cntNoSave + 4 && sumSave.IncludedSaveSnapshot, "f9_repro_export_with_save_summary");
            using (var za = ZipFile.OpenRead(reproSaveZip)) {
                Assert(za.GetEntry("marks/session_20261225_120000/mark_001_t50.0s_f500/save/slot.sav") != null
                    && za.GetEntry("marks/session_20261225_120000/mark_001_t50.0s_f500/save/slot.hdr") != null
                    && za.GetEntry("marks/session_20261225_120000/mark_001_t50.0s_f500/save/slot_at_mark.sav") != null
                    && za.GetEntry("marks/session_20261225_120000/mark_001_t50.0s_f500/save/slot_at_mark.hdr") != null,
                    "f9_repro_export_with_save_entries");
            }
            Assert(File.ReadAllText(playerSaveFile, Encoding.UTF8) == "PLAYER_REAL_SAVE_DO_NOT_TOUCH",
                "f9_repro_export_never_touches_player_saves");

            // 9. All new bilingual strings exist with zero CJK in English
            string[] newKeys = new[] {
                "home.btn.export_logs_tip", "home.btn.export_repro", "home.btn.export_repro_tip",
                "cfg.f9.repro", "cfg.f9.repro_tip", "cfg.f9.include_save", "cfg.f9.include_save_tip",
                "msg.export.lite_ok_body", "msg.export_repro.title", "msg.export_repro.empty",
                "msg.export_repro.desc", "msg.export_repro.select_label",
                "msg.export_repro.item_fmt", "msg.export_repro.item_fmt_earlier",
                "msg.export_repro.session_latest_note", "msg.export_repro.session_mismatch_note",
                "msg.export_repro.chk_save", "msg.export_repro.chk_save_unavail", "msg.export_repro.privacy_note",
                "msg.export_repro.btn_export", "msg.export_repro.btn_cancel",
                "msg.export_repro.ok_title", "msg.export_repro.ok_body",
                "msg.export_repro.ok_body_with_save", "msg.export_repro.ok_latest_session_note",
                "msg.export_repro.fail"
            };
            bool i18nOk = true;
            LauncherLanguage prevLang = LauncherStrings.Current;
            try {
                foreach (string k in newKeys) {
                    LauncherStrings.Current = LauncherLanguage.ZhCn;
                    string zh = LauncherStrings.T(k);
                    LauncherStrings.Current = LauncherLanguage.EnUs;
                    string en = LauncherStrings.T(k);
                    if (string.IsNullOrWhiteSpace(zh) || string.IsNullOrWhiteSpace(en) || zh == k || en == k || LauncherStrings.ContainsCjk(en)) {
                        i18nOk = false;
                    }
                }
            } finally {
                LauncherStrings.Current = prevLang;
            }
            Assert(i18nOk, "f9_new_launcher_strings_zh_en_zero_cjk_in_en");
        }

        private static string ReadZipEntryText(ZipArchive za, string entryName) {
            var e = za.GetEntry(entryName);
            if (e == null) return null;
            using (var sr = new StreamReader(e.Open(), Encoding.UTF8)) {
                return sr.ReadToEnd();
            }
        }

        private static void TestF9ReproCrossSessionNoMixing(string workDir) {
            Console.WriteLine("=== [F9-REPRO-SESSION] Cross-session isolation, latest crash preservation & zero save leak ===");
            var utf8 = new UTF8Encoding(false);
            string dir = Path.Combine(workDir, "f9_repro_cross_session");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            // --- Scenario A: Exact 0.1.6a-rc1 feedback bug reproduction ---
            // Older session 11:17:19 has F9 mark_001 + archived logs;
            // Latest session 12:35:53 has NO F9 mark, crashed at 12:42:15 (0xDEAD6900) with snap_native.log,
            // blackbox_exit, crash dump, env_snapshot, wer_events.txt; plus old backlog dumps & player saves.
            {
                string buildDir = Path.Combine(dir, "case_a_build");
                Directory.CreateDirectory(buildDir);
                string playerSaveDir = Path.Combine(buildDir, "saves", "xgamesave", "SARC0000");
                Directory.CreateDirectory(playerSaveDir);
                string playerSaveFile = Path.Combine(playerSaveDir, "Save Game Data");
                File.WriteAllText(playerSaveFile, "PLAYER_SAVE_PRIVATE_DO_NOT_EXPORT", utf8);

                File.WriteAllText(Path.Combine(buildDir, "launcher.log"), "launcher 11:17:19 -> 12:35:53 -> 0xDEAD6900\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "version.txt"), "0.1.6a-rc1\n", utf8);

                // Older session with F9 mark_001
                string oldSessDir = Path.Combine(buildDir, "playtests", "session_20261231_111719");
                string oldLogsDir = Path.Combine(oldSessDir, "logs");
                string oldMarkDir = Path.Combine(oldSessDir, "mark_001_t12.0s_f120");
                string oldMarkSaveDir = Path.Combine(oldMarkDir, "save");
                Directory.CreateDirectory(oldLogsDir);
                Directory.CreateDirectory(oldMarkSaveDir);

                File.WriteAllText(Path.Combine(oldLogsDir, "snap_native.log"), "OLD_SESSION_111719_NATIVE_LOG\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "snap.log"), "OLD_SESSION_111719_SNAP_LOG\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "version.txt"), "0.1.6a-rc1-old\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV_111720\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "blackbox_exit-20261231-112000-11111.txt"), "OLD_BB_112000\n", utf8);

                File.WriteAllText(Path.Combine(oldMarkDir, "mark.json"), "{\"mark_index\":1}\n", utf8);
                File.WriteAllText(Path.Combine(oldMarkDir, "telemetry_30s.tsv"), "frame\n120\n", utf8);
                File.WriteAllBytes(Path.Combine(oldMarkDir, "frame.png"), new byte[1024]);
                File.WriteAllBytes(Path.Combine(oldMarkDir, "clip.mp4"), new byte[4096]);
                File.WriteAllBytes(Path.Combine(oldMarkDir, "input_trace.bin"), new byte[256]);
                File.WriteAllText(Path.Combine(oldMarkDir, "replay.json"), "{\"schema_version\":1}\n", utf8);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot.sav"), new byte[512]);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot.hdr"), new byte[128]);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot_at_mark.sav"), new byte[512]);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot_at_mark.hdr"), new byte[128]);

                // Stale old-session files & ancient multi-day backlog sitting in buildDir
                File.WriteAllText(Path.Combine(buildDir, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV_111720\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "blackbox_exit-20261231-112000-11111.txt"), "OLD_BB_112000\n", utf8);
                for (int d = 1; d <= 3; d++) {
                    string oldBacklogDmp = Path.Combine(buildDir, string.Format("crash-2026122{0}-090000-9999.dmp", d));
                    string oldBacklogBb = Path.Combine(buildDir, string.Format("blackbox_exit-2026122{0}-090000-9999.txt", d));
                    File.WriteAllBytes(oldBacklogDmp, new byte[2048]);
                    File.WriteAllText(oldBacklogBb, "ANCIENT_BB_" + d + "\n", utf8);
                    DateTime oldTs = new DateTime(2026, 12, 20 + d, 9, 0, 0, DateTimeKind.Utc);
                    File.SetLastWriteTimeUtc(oldBacklogDmp, oldTs);
                    File.SetLastWriteTimeUtc(oldBacklogBb, oldTs);
                }

                // Latest crash session 12:35:53 (NO F9 mark!)
                string newSessDir = Path.Combine(buildDir, "playtests", "session_20261231_123553");
                string newLogsDir = Path.Combine(newSessDir, "logs");
                Directory.CreateDirectory(newLogsDir);
                string newNativeText = "NEW_SESSION_123553_CRASH_0xDEAD6900_NATIVE_LOG\n";
                string newSnapText = "NEW_SESSION_123553_SNAP_LOG\n";
                string newEnvText = "NEW_ENV_123554_47468\n";
                string newBbText = "NEW_BB_124215_GPU_HANG_0xDEAD6900\n";
                string newWerText = "WER_LIVEKERNELEVENT_141\n";
                byte[] newDmpBytes = new byte[4096];
                newDmpBytes[0] = (byte)'M'; newDmpBytes[1] = (byte)'D'; newDmpBytes[2] = (byte)'M'; newDmpBytes[3] = (byte)'P';

                foreach (string targetDir in new string[] { buildDir, newLogsDir }) {
                    File.WriteAllText(Path.Combine(targetDir, "snap_native.log"), newNativeText, utf8);
                    File.WriteAllText(Path.Combine(targetDir, "snap.log"), newSnapText, utf8);
                    File.WriteAllText(Path.Combine(targetDir, "env_snapshot-20261231-123554-47468.txt"), newEnvText, utf8);
                    File.WriteAllText(Path.Combine(targetDir, "blackbox_exit-20261231-124215-47468.txt"), newBbText, utf8);
                    File.WriteAllBytes(Path.Combine(targetDir, "crash-20261231-124215-47468.dmp"), newDmpBytes);
                    File.WriteAllText(Path.Combine(targetDir, "wer_events.txt"), newWerText, utf8);
                }

                // Verify candidate metadata & bilingual DisplayLabel
                var cands = LauncherForm.ListF9MarkCandidatesStatic(buildDir);
                LauncherLanguage prevLang = LauncherStrings.Current;
                string labelZh = "", labelEn = "";
                try {
                    LauncherStrings.Current = LauncherLanguage.ZhCn;
                    labelZh = cands.Count > 0 ? cands[0].DisplayLabel : "";
                    LauncherStrings.Current = LauncherLanguage.EnUs;
                    labelEn = cands.Count > 0 ? cands[0].DisplayLabel : "";
                } finally {
                    LauncherStrings.Current = prevLang;
                }
                Assert(cands.Count == 1
                    && !cands[0].IsFromLatestSession
                    && cands[0].SessionTimeDisplay == "2026-12-31 11:17:19"
                    && labelZh.Contains("2026-12-31 11:17:19") && labelZh.Contains("较早场次")
                    && labelEn.Contains("2026-12-31 11:17:19") && labelEn.Contains("Earlier")
                    && !LauncherStrings.ContainsCjk(labelEn),
                    "f9_cross_session_candidate_label_marks_earlier_timestamp",
                    "zh='" + labelZh + "' en='" + labelEn + "'");

                // Export WITHOUT save snapshot (includeSaveSnapshot = false)
                string zipNoSave = Path.Combine(dir, "case_a_nosave.zip");
                LauncherForm.F9ReproExportSummary sumNoSave;
                int cntNoSave = LauncherForm.ExportF9ReproBundleZipStatic(
                    buildDir, oldMarkDir, zipNoSave, false, null, null, out sumNoSave);
                Assert(cntNoSave > 0
                    && !sumNoSave.MarkMatchesLatestSession
                    && sumNoSave.IncludedLatestSessionLogs
                    && sumNoSave.IncludedLatestSessionCrashArtifacts
                    && !sumNoSave.IncludedSaveSnapshot
                    && sumNoSave.MarkSessionName == "session_20261231_111719"
                    && sumNoSave.LatestSessionName == "session_20261231_123553",
                    "f9_cross_session_case_a_summary");

                using (var za = ZipFile.OpenRead(zipNoSave)) {
                    // 1. Root has ONLY cross-session metadata (launcher.log + version.txt), NO mixed session logs at root
                    bool rootClean = za.GetEntry("launcher.log") != null
                        && za.GetEntry("version.txt") != null
                        && za.GetEntry("snap_native.log") == null
                        && za.GetEntry("snap.log") == null
                        && za.GetEntry("wer_events.txt") == null;
                    bool rootHasEnvOrBbOrDmp = false;
                    bool leakedSaveOrHdr = false;
                    bool leakedPlayerSave = false;
                    bool leakedAncientBacklog = false;
                    bool markLogsMixedNew = false;
                    bool latestLogsMixedOld = false;
                    foreach (var e in za.Entries) {
                        string n = e.FullName;
                        if (n.IndexOf('/') < 0 && (
                            n.StartsWith("env_snapshot", StringComparison.OrdinalIgnoreCase)
                            || n.StartsWith("blackbox_", StringComparison.OrdinalIgnoreCase)
                            || n.EndsWith(".dmp", StringComparison.OrdinalIgnoreCase)))
                        {
                            rootHasEnvOrBbOrDmp = true;
                        }
                        if (n.EndsWith(".sav", StringComparison.OrdinalIgnoreCase) || n.EndsWith(".hdr", StringComparison.OrdinalIgnoreCase)) {
                            leakedSaveOrHdr = true;
                        }
                        if (n.IndexOf("SARC0000", StringComparison.OrdinalIgnoreCase) >= 0) {
                            leakedPlayerSave = true;
                        }
                        if (n.IndexOf("2026122", StringComparison.OrdinalIgnoreCase) >= 0) {
                            leakedAncientBacklog = true;
                        }
                        if (n.StartsWith("marks/session_20261231_111719/logs/", StringComparison.OrdinalIgnoreCase)
                            && (n.IndexOf("123554", StringComparison.OrdinalIgnoreCase) >= 0 || n.IndexOf("124215", StringComparison.OrdinalIgnoreCase) >= 0))
                        {
                            markLogsMixedNew = true;
                        }
                        if (n.StartsWith("latest_session/", StringComparison.OrdinalIgnoreCase)
                            && (n.IndexOf("111720", StringComparison.OrdinalIgnoreCase) >= 0 || n.IndexOf("112000", StringComparison.OrdinalIgnoreCase) >= 0))
                        {
                            latestLogsMixedOld = true;
                        }
                    }

                    // 2. Old mark session logs strictly under marks/session_20261231_111719/logs/
                    string oldNative = ReadZipEntryText(za, "marks/session_20261231_111719/logs/snap_native.log");
                    string oldSnap = ReadZipEntryText(za, "marks/session_20261231_111719/logs/snap.log");
                    string oldVer = ReadZipEntryText(za, "marks/session_20261231_111719/logs/version.txt");
                    string oldEnv = ReadZipEntryText(za, "marks/session_20261231_111719/logs/env_snapshot-20261231-111720-11111.txt");
                    string oldBb = ReadZipEntryText(za, "marks/session_20261231_111719/logs/blackbox_exit-20261231-112000-11111.txt");

                    // 3. Latest crash session logs strictly under latest_session/
                    string newNative = ReadZipEntryText(za, "latest_session/snap_native.log");
                    string newSnap = ReadZipEntryText(za, "latest_session/snap.log");
                    string newEnv = ReadZipEntryText(za, "latest_session/env_snapshot-20261231-123554-47468.txt");
                    string newBb = ReadZipEntryText(za, "latest_session/blackbox_exit-20261231-124215-47468.txt");
                    string newWer = ReadZipEntryText(za, "latest_session/wer_events.txt");
                    bool hasNewDmp = za.GetEntry("latest_session/crash-20261231-124215-47468.dmp") != null;

                    Assert(rootClean && !rootHasEnvOrBbOrDmp && !markLogsMixedNew && !latestLogsMixedOld && !leakedAncientBacklog,
                        "f9_cross_session_case_a_zero_mixing_zero_backlog",
                        string.Format("rootClean={0} rootDiag={1} mixNew={2} mixOld={3} ancient={4}",
                            rootClean, rootHasEnvOrBbOrDmp, markLogsMixedNew, latestLogsMixedOld, leakedAncientBacklog));
                    Assert(oldNative == "OLD_SESSION_111719_NATIVE_LOG\n"
                        && oldSnap == "OLD_SESSION_111719_SNAP_LOG\n"
                        && oldVer == "0.1.6a-rc1-old\n"
                        && oldEnv == "OLD_ENV_111720\n"
                        && oldBb == "OLD_BB_112000\n",
                        "f9_cross_session_case_a_old_session_logs_intact");
                    Assert(newNative == newNativeText
                        && newSnap == newSnapText
                        && newEnv == newEnvText
                        && newBb == newBbText
                        && newWer == newWerText
                        && hasNewDmp,
                        "f9_cross_session_case_a_latest_crash_scene_preserved");
                    Assert(!leakedSaveOrHdr && !leakedPlayerSave
                        && za.GetEntry("marks/session_20261231_111719/mark_001_t12.0s_f120/input_trace.bin") != null
                        && za.GetEntry("marks/session_20261231_111719/mark_001_t12.0s_f120/clip.mp4") != null,
                        "f9_cross_session_case_a_nosave_privacy_and_mark_preserved");
                }

                // Export WITH save snapshot (includeSaveSnapshot = true): includes mark's save/, never SARC0000
                string zipWithSave = Path.Combine(dir, "case_a_withsave.zip");
                LauncherForm.F9ReproExportSummary sumWithSave;
                int cntWithSave = LauncherForm.ExportF9ReproBundleZipStatic(
                    buildDir, oldMarkDir, zipWithSave, true, null, null, out sumWithSave);
                using (var za = ZipFile.OpenRead(zipWithSave)) {
                    bool hasPlayerSave = false;
                    foreach (var e in za.Entries) {
                        if (e.FullName.IndexOf("SARC0000", StringComparison.OrdinalIgnoreCase) >= 0) hasPlayerSave = true;
                    }
                    Assert(cntWithSave == cntNoSave + 4 && sumWithSave.IncludedSaveSnapshot
                        && za.GetEntry("marks/session_20261231_111719/mark_001_t12.0s_f120/save/slot.sav") != null
                        && za.GetEntry("marks/session_20261231_111719/mark_001_t12.0s_f120/save/slot.hdr") != null
                        && !hasPlayerSave,
                        "f9_cross_session_case_a_with_save_respects_boundary");
                }
                Assert(File.ReadAllText(playerSaveFile, Encoding.UTF8) == "PLAYER_SAVE_PRIVATE_DO_NOT_EXPORT",
                    "f9_cross_session_case_a_player_save_untouched");
            }

            // --- Scenario B: Standalone newer crash in buildDir WITHOUT a second session_* dir + backlog cap ---
            {
                string buildDir = Path.Combine(dir, "case_b_build");
                Directory.CreateDirectory(buildDir);
                string oldSessDir = Path.Combine(buildDir, "playtests", "session_20261231_111719");
                string oldLogsDir = Path.Combine(oldSessDir, "logs");
                string oldMarkDir = Path.Combine(oldSessDir, "mark_001_t5.0s_f50");
                string oldMarkSaveDir = Path.Combine(oldMarkDir, "save");
                Directory.CreateDirectory(oldLogsDir);
                Directory.CreateDirectory(oldMarkSaveDir);

                File.WriteAllText(Path.Combine(oldLogsDir, "snap_native.log"), "OLD_NATIVE_111719\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "snap.log"), "OLD_SNAP_111719\n", utf8);
                File.WriteAllText(Path.Combine(oldLogsDir, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV_111720\n", utf8);
                File.WriteAllText(Path.Combine(oldMarkDir, "mark.json"), "{\"mark_index\":1}\n", utf8);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot.sav"), new byte[256]);
                File.WriteAllBytes(Path.Combine(oldMarkSaveDir, "slot.hdr"), new byte[64]);

                // buildDir overwritten by newer standalone crash run (no session_20261231_123553 dir created)
                File.WriteAllText(Path.Combine(buildDir, "launcher.log"), "launcher standalone\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "snap_native.log"), "STANDALONE_NEW_CRASH_NATIVE\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "snap.log"), "STANDALONE_NEW_SNAP\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV_111720\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "env_snapshot-20261231-123554-47468.txt"), "STANDALONE_NEW_ENV\n", utf8);
                for (int i = 1; i <= 4; i++) {
                    File.WriteAllText(Path.Combine(buildDir, string.Format("blackbox_exit-20261231-12421{0}-47468.txt", i)), "BB_" + i + "\n", utf8);
                    File.WriteAllBytes(Path.Combine(buildDir, string.Format("crash-20261231-12421{0}-47468.dmp", i)), new byte[2048]);
                }

                string zipB = Path.Combine(dir, "case_b_standalone.zip");
                LauncherForm.F9ReproExportSummary sumB;
                int cntB = LauncherForm.ExportF9ReproBundleZipStatic(buildDir, oldMarkDir, zipB, false, null, null, out sumB);
                Assert(cntB > 0 && !sumB.MarkMatchesLatestSession && sumB.IncludedLatestSessionLogs && sumB.IncludedLatestSessionCrashArtifacts,
                    "f9_cross_session_case_b_detected_without_second_session_dir");

                using (var za = ZipFile.OpenRead(zipB)) {
                    int latestEnvCnt = 0, latestBbCnt = 0, latestDmpCnt = 0;
                    bool hasSavOrHdr = false;
                    foreach (var e in za.Entries) {
                        string n = e.FullName;
                        if (n.EndsWith(".sav", StringComparison.OrdinalIgnoreCase) || n.EndsWith(".hdr", StringComparison.OrdinalIgnoreCase)) hasSavOrHdr = true;
                        if (n.StartsWith("latest_session/env_snapshot", StringComparison.OrdinalIgnoreCase)) latestEnvCnt++;
                        if (n.StartsWith("latest_session/blackbox_", StringComparison.OrdinalIgnoreCase)) latestBbCnt++;
                        if (n.StartsWith("latest_session/crash-", StringComparison.OrdinalIgnoreCase) && n.EndsWith(".dmp", StringComparison.OrdinalIgnoreCase)) latestDmpCnt++;
                    }
                    Assert(ReadZipEntryText(za, "marks/session_20261231_111719/logs/snap_native.log") == "OLD_NATIVE_111719\n"
                        && ReadZipEntryText(za, "latest_session/snap_native.log") == "STANDALONE_NEW_CRASH_NATIVE\n"
                        && ReadZipEntryText(za, "latest_session/env_snapshot-20261231-123554-47468.txt") == "STANDALONE_NEW_ENV\n"
                        && za.GetEntry("latest_session/env_snapshot-20261231-111720-11111.txt") == null
                        && za.GetEntry("latest_session/blackbox_exit-20261231-124214-47468.txt") != null
                        && za.GetEntry("latest_session/blackbox_exit-20261231-124213-47468.txt") != null
                        && za.GetEntry("latest_session/blackbox_exit-20261231-124211-47468.txt") == null
                        && za.GetEntry("latest_session/crash-20261231-124214-47468.dmp") != null
                        && za.GetEntry("latest_session/crash-20261231-124211-47468.dmp") == null
                        && latestEnvCnt == 1 && latestBbCnt == 2 && latestDmpCnt == 2 && !hasSavOrHdr,
                        "f9_cross_session_case_b_bounded_latest_and_no_save_leak",
                        string.Format("env={0} bb={1} dmp={2} sav={3}", latestEnvCnt, latestBbCnt, latestDmpCnt, hasSavOrHdr));
                }
            }

            // --- Scenario C: Mark from the LATEST session keeps logs cleanly at ZIP root (no latest_session/ duplication) ---
            {
                string buildDir = Path.Combine(dir, "case_c_build");
                Directory.CreateDirectory(buildDir);
                string oldSessLogs = Path.Combine(buildDir, "playtests", "session_20261231_111719", "logs");
                Directory.CreateDirectory(oldSessLogs);
                File.WriteAllText(Path.Combine(oldSessLogs, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV\n", utf8);
                File.WriteAllText(Path.Combine(oldSessLogs, "blackbox_exit-20261231-112000-11111.txt"), "OLD_BB\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "env_snapshot-20261231-111720-11111.txt"), "OLD_ENV\n", utf8);
                File.WriteAllText(Path.Combine(buildDir, "blackbox_exit-20261231-112000-11111.txt"), "OLD_BB\n", utf8);

                string curSessDir = Path.Combine(buildDir, "playtests", "session_20261231_123553");
                string curLogsDir = Path.Combine(curSessDir, "logs");
                string curMarkDir = Path.Combine(curSessDir, "mark_001_t20.0s_f200");
                Directory.CreateDirectory(curLogsDir);
                Directory.CreateDirectory(curMarkDir);
                File.WriteAllText(Path.Combine(curMarkDir, "mark.json"), "{\"mark_index\":1}\n", utf8);

                File.WriteAllText(Path.Combine(buildDir, "launcher.log"), "launcher same session\n", utf8);
                foreach (string targetDir in new string[] { buildDir, curLogsDir }) {
                    File.WriteAllText(Path.Combine(targetDir, "snap_native.log"), "SAME_SESSION_NATIVE\n", utf8);
                    File.WriteAllText(Path.Combine(targetDir, "snap.log"), "SAME_SESSION_SNAP\n", utf8);
                    File.WriteAllText(Path.Combine(targetDir, "env_snapshot-20261231-123554-47468.txt"), "SAME_SESSION_ENV\n", utf8);
                    File.WriteAllText(Path.Combine(targetDir, "blackbox_exit-20261231-124215-47468.txt"), "SAME_SESSION_BB\n", utf8);
                }

                string zipC = Path.Combine(dir, "case_c_same_session.zip");
                LauncherForm.F9ReproExportSummary sumC;
                int cntC = LauncherForm.ExportF9ReproBundleZipStatic(buildDir, curMarkDir, zipC, false, null, null, out sumC);
                Assert(cntC > 0 && sumC.MarkMatchesLatestSession && !sumC.IncludedLatestSessionLogs,
                    "f9_cross_session_case_c_same_session_summary");
                using (var za = ZipFile.OpenRead(zipC)) {
                    bool hasLatestPrefix = false, hasStaleOld = false;
                    foreach (var e in za.Entries) {
                        if (e.FullName.StartsWith("latest_session/", StringComparison.OrdinalIgnoreCase)) hasLatestPrefix = true;
                        if (e.FullName.IndexOf("111720", StringComparison.OrdinalIgnoreCase) >= 0
                            || e.FullName.IndexOf("112000", StringComparison.OrdinalIgnoreCase) >= 0) hasStaleOld = true;
                    }
                    Assert(ReadZipEntryText(za, "snap_native.log") == "SAME_SESSION_NATIVE\n"
                        && ReadZipEntryText(za, "snap.log") == "SAME_SESSION_SNAP\n"
                        && ReadZipEntryText(za, "env_snapshot-20261231-123554-47468.txt") == "SAME_SESSION_ENV\n"
                        && ReadZipEntryText(za, "blackbox_exit-20261231-124215-47468.txt") == "SAME_SESSION_BB\n"
                        && !hasLatestPrefix && !hasStaleOld,
                        "f9_cross_session_case_c_root_clean_no_duplication_no_stale_old");
                }
            }

            // --- Scenario D: Bilingual hints mention Export Logs + latest_session/ ---
            {
                string zhTip = LauncherStrings.T(LauncherLanguage.ZhCn, "home.btn.export_repro_tip");
                string enTip = LauncherStrings.T(LauncherLanguage.EnUs, "home.btn.export_repro_tip");
                string zhDesc = LauncherStrings.T(LauncherLanguage.ZhCn, "msg.export_repro.desc");
                string enDesc = LauncherStrings.T(LauncherLanguage.EnUs, "msg.export_repro.desc");
                Assert(zhTip.Contains("导出日志") && zhTip.Contains("latest_session/")
                    && enTip.Contains("Export Logs") && enTip.Contains("latest_session/")
                    && zhDesc.Contains("导出日志") && zhDesc.Contains("latest_session/")
                    && enDesc.Contains("Export Logs") && enDesc.Contains("latest_session/")
                    && !LauncherStrings.ContainsCjk(enTip) && !LauncherStrings.ContainsCjk(enDesc),
                    "f9_cross_session_ui_hints_bilingual_complete");
            }
        }

        private static void TestGateV4Native4kDefaultAndWarningUi(string workDir) {
            Console.WriteLine("=== [GATE V4] Native 4K Default (No Auto), Glowing Alert Banner & One-Click Explicit Switch ===");
            string[] newKeys = new string[] {
                "home.res4k.title",
                "home.res4k.body",
                "home.res4k.btn_quick",
                "home.res4k.btn_config",
                "cfg.disp.res4k_pill"
            };
            for (int i = 0; i < newKeys.Length; i++) {
                string zhVal = LauncherStrings.T(LauncherLanguage.ZhCn, newKeys[i]);
                string enVal = LauncherStrings.T(LauncherLanguage.EnUs, newKeys[i]);
                Assert(!string.IsNullOrEmpty(zhVal) && !string.IsNullOrEmpty(enVal)
                    && zhVal != newKeys[i] && enVal != newKeys[i]
                    && !LauncherStrings.ContainsCjk(enVal),
                    "gate_v4_i18n_key_valid_zero_cjk_en_" + newKeys[i], enVal);
            }

            string isoLocalApp = Path.Combine(workDir, "gate_v4_4k_warn_localappdata");
            if (Directory.Exists(isoLocalApp)) Directory.Delete(isoLocalApp, true);
            Directory.CreateDirectory(isoLocalApp);
            string prevLocalApp = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
            string rootPrefsPath = Path.Combine(AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/'), "launcher_prefs.txt");
            Exception staErr = null;

            var sta = new Thread(delegate() {
                try {
                    if (File.Exists(rootPrefsPath)) File.Delete(rootPrefsPath);
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", isoLocalApp);

                    // 1. Fresh install starts at pinned explicit 3840x2160 (no auto) with prominent alert & highlight
                    string switchedMode = null;
                    var form1 = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        Assert(form1.DisplayModeValue == "3840x2160"
                            && form1.DisplayModeComboCount == 6
                            && form1.IsHome4kAlertVisible
                            && form1.IsConfigRes4kHighlightActive,
                            "gate_v4_fresh_form_4k_alert_visible_no_auto");

                        // One-click quick switch picks explicit numeric non-4K WxH (never "auto"), clears 4K alert & persists
                        form1.ClickQuickSwitchNon4kForTest();
                        switchedMode = form1.DisplayModeValue;
                        string c;
                        int sw, sh;
                        string e2;
                        Assert(switchedMode != "auto"
                            && switchedMode != "3840x2160"
                            && LauncherForm.TryParseDisplayModeStatic(switchedMode, out c, out sw, out sh, out e2)
                            && (sw < 3840 || sh < 2160)
                            && !form1.IsHome4kAlertVisible
                            && !form1.IsConfigRes4kHighlightActive,
                            "gate_v4_quick_switch_picks_explicit_non4k_and_clears_alert", switchedMode);

                        string prefsPath = Path.Combine(isoLocalApp, "snap", "launcher_prefs.txt");
                        Assert(File.Exists(prefsPath) && File.ReadAllText(prefsPath, Encoding.UTF8).Contains("display_mode=" + switchedMode),
                            "gate_v4_quick_switch_persists_explicit_res", switchedMode);
                    } finally {
                        form1.Close();
                    }

                    // 2. Subsequent launch preserves saved explicit resolution and keeps 4K warning off
                    var form2 = new LauncherForm(null, null, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    try {
                        form2.LoadLauncherPrefsForTest();
                        Assert(form2.DisplayModeValue == switchedMode
                            && !form2.IsHome4kAlertVisible
                            && !form2.IsConfigRes4kHighlightActive,
                            "gate_v4_reload_preserves_saved_explicit_res", form2.DisplayModeValue);
                    } finally {
                        form2.Close();
                    }
                } catch (Exception ex) {
                    staErr = ex;
                } finally {
                    Environment.SetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA", prevLocalApp);
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join();
            Assert(staErr == null, "gate_v4_sta_4k_warning_suite_no_exception", staErr == null ? "" : staErr.ToString());
        }

        private static void TestThirdPartyProxyDllScan(string workDir) {
            Console.WriteLine("=== [3P_PROXY_GUARD] Pre-launch third-party proxy/injector DLL scanner ===");
            string cleanAssets = Path.Combine(workDir, "proxy_scan_clean_assets");
            if (Directory.Exists(cleanAssets)) Directory.Delete(cleanAssets, true);
            Directory.CreateDirectory(cleanAssets);
            Directory.CreateDirectory(Path.Combine(cleanAssets, "d3d12"));
            Directory.CreateDirectory(Path.Combine(cleanAssets, "xess"));
            Directory.CreateDirectory(Path.Combine(cleanAssets, "dlss"));
            // Official shipped files MUST NEVER be flagged
            File.WriteAllText(Path.Combine(cleanAssets, "snap.exe"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "snap_native.dll"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "snap_platform.dll"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "amd_fidelityfx_loader_dx12.dll"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "d3d12", "D3D12Core.dll"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "xess", "libxess.dll"), "ok");
            File.WriteAllText(Path.Combine(cleanAssets, "dlss", "sl.interposer.dll"), "ok");

            var cleanHits = LauncherForm.ScanThirdPartyProxyDllsStatic(cleanAssets);
            Assert(cleanHits.Count == 0, "proxy_scan_clean_assets_zero_hits", "hits=" + cleanHits.Count);
            Assert(LauncherForm.ScanThirdPartyProxyDllsStatic(Path.Combine(workDir, "does_not_exist")).Count == 0,
                "proxy_scan_missing_dir_zero_hits");

            // Dropping OptiScaler artifacts (winmm.dll + OptiScaler\ + OptiScaler.ini + dxgi.dll) MUST be flagged
            File.WriteAllText(Path.Combine(cleanAssets, "winmm.dll"), "proxy");
            File.WriteAllText(Path.Combine(cleanAssets, "dxgi.dll"), "proxy");
            File.WriteAllText(Path.Combine(cleanAssets, "OptiScaler.ini"), "[OptiScaler]");
            Directory.CreateDirectory(Path.Combine(cleanAssets, "OptiScaler"));

            var dirtyHits = LauncherForm.ScanThirdPartyProxyDllsStatic(cleanAssets);
            Assert(dirtyHits.Count == 4
                && dirtyHits.Contains("winmm.dll")
                && dirtyHits.Contains("dxgi.dll")
                && dirtyHits.Contains("OptiScaler.ini")
                && dirtyHits.Contains("OptiScaler\\"),
                "proxy_scan_detects_optiscaler_and_proxy_dlls",
                "hits=" + string.Join(",", dirtyHits.ToArray()));

            // Verify new i18n keys exist and pass full table audit
            List<string> i18nIssues;
            LauncherStrings.AuditStringTable(out i18nIssues);
            Assert(i18nIssues.Count == 0, "proxy_scan_i18n_audit_clean",
                i18nIssues.Count == 0 ? "ok" : string.Join(" | ", i18nIssues.ToArray()));
        }

        private static void TestNativeMovieAudioStep5AndUpgradeSafety(string workDir) {
            Console.WriteLine("--- TestNativeMovieAudioStep5AndUpgradeSafety ---");
            string root = Path.Combine(workDir, "native_movie_audio");
            if (Directory.Exists(root)) Directory.Delete(root, true);
            string assetsDir = Path.Combine(root, "assets");
            string moviesDir = Path.Combine(assetsDir, "movies_pc");
            string audioDir = Path.Combine(moviesDir, "audio");
            Directory.CreateDirectory(moviesDir);

            // 1. i18n keys exist in both Zh and En with zero CJK in En
            string zhFil5 = LauncherStrings.T(LauncherLanguage.ZhCn, "fil.5");
            string enFil5 = LauncherStrings.T(LauncherLanguage.EnUs, "fil.5");
            string zhAud = LauncherStrings.T(LauncherLanguage.ZhCn, "step.5.audio");
            string enAud = LauncherStrings.T(LauncherLanguage.EnUs, "step.5.audio");
            Assert(!string.IsNullOrEmpty(zhFil5) && !string.IsNullOrEmpty(enFil5) && !LauncherStrings.ContainsCjk(enFil5),
                "movie_audio_i18n_fil5_valid", enFil5);
            Assert(!string.IsNullOrEmpty(zhAud) && !string.IsNullOrEmpty(enAud) && !LauncherStrings.ContainsCjk(enAud),
                "movie_audio_i18n_step5_audio_valid", enAud);

            // 2. CheckStep5OutputsCompleteStatic
            Assert(!LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, false)
                && !LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, true),
                "movie_audio_missing_index_bin_fails");

            string idxBin = Path.Combine(moviesDir, "index.bin");
            File.WriteAllBytes(idxBin, new byte[8]); // truncated (< 16)
            Assert(!LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, false),
                "movie_audio_truncated_index_bin_fails");

            File.WriteAllBytes(idxBin, new byte[32]); // valid index.bin, no audio/complete yet
            Assert(LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, false)
                && !LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, true),
                "movie_audio_video_only_distinguishes_require_audio");

            // 3. IsStep5DoneStatic: zero existing-user lockout when Xbox source dir was deleted
            string legacyTok = "v3:s5:INHASH:" + LauncherForm.LegacyByteIdenticalBinkCookerSha256 + ":scan-dir";
            string newTok = "v3:s5:INHASH:NEW_NATIVE_AUDIO_COOKER_SHA:scan-dir";
            Assert(LauncherForm.IsStep5DoneStatic(legacyTok, newTok, legacyTok, false, assetsDir),
                "movie_audio_legacy_sourceless_user_never_locked_out");
            Assert(!LauncherForm.IsStep5DoneStatic(legacyTok, newTok, legacyTok, true, assetsDir),
                "movie_audio_legacy_with_source_triggers_quick_audio_upgrade");
            Assert(!LauncherForm.IsStep5DoneStatic("v3:s5:INHASH:CORRUPT:scan-dir", newTok, legacyTok, false, assetsDir),
                "movie_audio_corrupt_token_still_rejected");

            Directory.CreateDirectory(audioDir);
            File.WriteAllText(Path.Combine(audioDir, "complete"), "ok\n", new UTF8Encoding(false));
            Assert(LauncherForm.CheckStep5OutputsCompleteStatic(assetsDir, true)
                && LauncherForm.IsStep5DoneStatic(newTok, newTok, legacyTok, true, assetsDir)
                && LauncherForm.IsStep5DoneStatic(newTok, newTok, legacyTok, false, assetsDir),
                "movie_audio_complete_passes_both_with_and_without_source");

            // 4. Temp file cleanup classification (never deletes final .m4a/.silent; cleans .tmp.m4a/.tmp.wav)
            Assert(LauncherForm.IsTransactionOwnedTempFileNameStatic("0123456789abcdef.a0.tmp.m4a")
                && LauncherForm.IsTransactionOwnedTempFileNameStatic("0123456789abcdef.a0.tmp.wav")
                && !LauncherForm.IsTransactionOwnedTempFileNameStatic("0123456789abcdef.a0.m4a")
                && !LauncherForm.IsTransactionOwnedTempFileNameStatic("0123456789abcdef.silent")
                && !LauncherForm.IsTransactionOwnedTempFileNameStatic("complete"),
                "movie_audio_temp_file_classification_exact");

            // 5. Progress parsing + monotonic trajectories (both fresh install and audio-only upgrade)
            string pStep; long pDone, pTot, pWd, pWt;
            Assert(LauncherForm.TryParseProgressLineStatic("@@PROGRESS step=movie_audio done=42 total=375",
                    out pStep, out pDone, out pTot, out pWd, out pWt)
                && pStep == "movie_audio" && pDone == 42 && pTot == 375,
                "movie_audio_progress_line_parses");

            string tk;
            double f1 = LauncherForm.ComputeStep5ProgressStatic(true, "movie_audio", 187, 375, 0, 0, 0.0, out tk);
            Assert(tk == "step.5.audio" && f1 > 0.49 && f1 < 0.51, "movie_audio_only_half_progress");
            double f2 = LauncherForm.ComputeStep5ProgressStatic(true, "movie_audio", 375, 375, 0, 0, f1, out tk);
            Assert(tk == "step.5.audio" && Math.Abs(f2 - 1.0) < 1e-6, "movie_audio_only_full_progress");
            double f3 = LauncherForm.ComputeStep5ProgressStatic(true, "movies", 10, 789, 10, 789, f2, out tk);
            Assert(tk == null && Math.Abs(f3 - 1.0) < 1e-6, "movie_audio_only_never_regresses_on_video_skip");

            double g1 = LauncherForm.ComputeStep5ProgressStatic(false, "movie_audio", 375, 375, 0, 0, 0.0, out tk);
            Assert(tk == "step.5.audio" && Math.Abs(g1 - 0.05) < 1e-6, "movie_audio_fresh_audio_is_5_percent");
            double g2 = LauncherForm.ComputeStep5ProgressStatic(false, "movies", 394, 789, 500, 1000, g1, out tk);
            Assert(tk == null && Math.Abs(g2 - 0.525) < 1e-6, "movie_audio_fresh_video_scales_5_to_100");

            // 6. DiskSpaceBudgeter accounts for MovieAudioBytes cleanly (fresh + audio-only upgrade)
            bool[] allPending = new bool[] { false, true, true, true, true, true, true, true, true };
            Func<string, VolumeDescriptor> volProv = delegate(string p) {
                string rp = Path.GetPathRoot(p);
                return new VolumeDescriptor {
                    VolumeKey = @"\\?\Volume{SIM-" + rp + @"}\",
                    RootPath = rp,
                    FileSystemName = "NTFS",
                    ClusterBytes = 4096u,
                    SupportsBlockCloning = false,
                    FreeBytes = 500L * DiskSpaceBudgeter.GiB,
                    IsReady = true
                };
            };
            var baseFresh = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\Snap", LauncherRootDir = @"D:\Snap",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, PendingSteps = allPending,
                MovieAudioBytes = 0L, VolumeProvider = volProv
            });
            var withAudioFresh = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\Snap", LauncherRootDir = @"D:\Snap",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.FreshInstall, PendingSteps = allPending,
                MovieAudioBytes = DiskSpaceBudgeter.Step5MovieAudioMaxBytes, VolumeProvider = volProv
            });
            long deltaFresh = withAudioFresh.TotalFinalPcNetNewBytes - baseFresh.TotalFinalPcNetNewBytes;
            Assert(deltaFresh >= DiskSpaceBudgeter.Step5MovieAudioMaxBytes
                && deltaFresh < DiskSpaceBudgeter.Step5MovieAudioMaxBytes + 4L * DiskSpaceBudgeter.MiB,
                "movie_audio_budget_fresh_adds_exact_aac_plus_cluster_slack",
                "delta=" + deltaFresh);

            long[] existingVideoOnly = new long[9];
            existingVideoOnly[5] = DiskSpaceBudgeter.Step5MoviesTotalBytes;
            var audioOnlyUpd = DiskSpaceBudgeter.ComputePlan(new SpaceBudgetInput {
                SourceDir = @"E:\Xbox1021", OutputDir = @"D:\Snap", LauncherRootDir = @"D:\Snap",
                SystemTempDir = @"C:\Temp", LocalAppDataDir = @"C:\LocalApp",
                Scenario = InstallScenarioKind.InPlaceUpdate,
                PendingSteps = new bool[] { false, false, false, false, false, true, false, false, false },
                ExistingStepBytes = existingVideoOnly,
                MovieAudioBytes = DiskSpaceBudgeter.Step5MovieAudioMaxBytes,
                VolumeProvider = volProv
            });
            Assert(audioOnlyUpd.TotalFinalPcNetNewBytes >= DiskSpaceBudgeter.Step5MovieAudioMaxBytes
                && audioOnlyUpd.TotalFinalPcNetNewBytes < DiskSpaceBudgeter.Step5MovieAudioMaxBytes + 16L * DiskSpaceBudgeter.MiB,
                "movie_audio_budget_upgrade_only_counts_audio_delta",
                "net=" + audioOnlyUpd.TotalFinalPcNetNewBytes);
        }

        private static void TestUniversalModConverterHelpers(string workDir) {
            // 1. Folder name sanitization + reserved Windows/Snap names
            Assert(LauncherForm.SanitizeModFolderNameStatic("My Cool Mod 2.1.0") == "My_Cool_Mod_2_1_0",
                "mod_sanitize_spaces_dots");
            Assert(LauncherForm.SanitizeModFolderNameStatic("con") == "mod_con",
                "mod_sanitize_reserved_con");
            Assert(LauncherForm.SanitizeModFolderNameStatic("snap") == "mod_snap",
                "mod_sanitize_reserved_snap");
            Assert(LauncherForm.SanitizeModFolderNameStatic("___") == "mod_pack",
                "mod_sanitize_punctuation_only");

            // 2. MOD_COOK_SUMMARY & RESTORE_VANILLA_SUMMARY parsing
            var parsed = LauncherForm.ParseModCookSummaryStatic(
                "MOD_COOK_SUMMARY ttpf_total=51 ttpf_cooked_v2=49 ttpf_cache_hit=2 ttpf_already_v2=0 ttpf_legacy_v1_skipped=0 ttpf_failed=0 rsc_scanned=3 rsc_with_xbox_textures=1 rsc_cooked=1 rsc_textures_cooked=4 rsc_failed=0 warnings=1 addon_packs_cooked=2 root_rpfs_cooked=1");
            Assert(parsed.Parsed && parsed.TtpfTotal == 51 && parsed.TtpfCookedV2 == 49 && parsed.TtpfCacheHit == 2
                && parsed.RscScanned == 3 && parsed.RscCooked == 1 && parsed.RscTexCooked == 4 && parsed.TtpfFailed == 0
                && parsed.AddonPacksCooked == 2 && parsed.RootRpfsCooked == 1,
                "mod_cook_summary_parse_ok");
            Assert(!LauncherForm.ParseModCookSummaryStatic("unrelated line").Parsed,
                "mod_cook_summary_ignores_other_lines");

            var restored = LauncherForm.ParseRestoreVanillaSummaryStatic(
                "RESTORE_VANILLA_SUMMARY restored_files=4 removed_packs=1 elapsed_s=0.12");
            Assert(restored.Parsed && restored.RestoredFiles == 4 && restored.RemovedPacks == 1,
                "restore_vanilla_summary_parse_ok");
            Assert(!LauncherForm.ParseRestoreVanillaSummaryStatic("other").Parsed,
                "restore_vanilla_summary_ignores_other");

            string cookArgsFull = LauncherForm.BuildCookModAssetsArgsStatic("D:\\Out\\Mods", "D:\\Out\\assets\\_mod_ttpf_v2_cache", "D:\\Out\\assets", "D:\\Src\\game_scarlett_master.exe");
            Assert(cookArgsFull.Contains("--assets-dir \"D:\\Out\\assets\"") && cookArgsFull.Contains("--exe \"D:\\Src\\game_scarlett_master.exe\""),
                "mod_cook_args_include_assets_and_exe");

            string fakeAssets = Path.Combine(workDir, "mod_override_probe");
            if (Directory.Exists(fakeAssets)) Directory.Delete(fakeAssets, true);
            Directory.CreateDirectory(fakeAssets);
            Assert(!LauncherForm.HasModAssetOverridesStatic(fakeAssets), "mod_override_probe_clean_false");
            File.WriteAllText(Path.Combine(fakeAssets, "pc_addon_packs.tsv"), "pack\twardrobe000\t1\n");
            Assert(LauncherForm.HasModAssetOverridesStatic(fakeAssets), "mod_override_probe_tsv_true");
            File.Delete(Path.Combine(fakeAssets, "pc_addon_packs.tsv"));
            Directory.CreateDirectory(Path.Combine(fakeAssets, "_vanilla_backup"));
            File.WriteAllText(Path.Combine(fakeAssets, "_vanilla_backup", "manifest.tsv"), "v1\tdata.rpf\t0\t0\n");
            Assert(LauncherForm.HasModAssetOverridesStatic(fakeAssets), "mod_override_probe_backup_true");

            // 3. Safe ZIP extraction: single wrapper folder stripped + Zip-Slip rejected
            string modTestDir = Path.Combine(workDir, "mod_zip_test");
            if (Directory.Exists(modTestDir)) Directory.Delete(modTestDir, true);
            Directory.CreateDirectory(modTestDir);

            string goodZip = Path.Combine(modTestDir, "good_mod.zip");
            using (var za = ZipFile.Open(goodZip, ZipArchiveMode.Create)) {
                var e1 = za.CreateEntry("OuterWrap/vise_core.dll");
                using (var sw = new StreamWriter(e1.Open())) sw.Write("dll");
                var e2 = za.CreateEntry("OuterWrap/plugins/sample.asi");
                using (var sw = new StreamWriter(e2.Open())) sw.Write("asi");
            }
            string goodOut = Path.Combine(modTestDir, "out_good");
            LauncherForm.ExtractModZipSafelyStatic(goodZip, goodOut);
            Assert(File.Exists(Path.Combine(goodOut, "vise_core.dll"))
                && File.Exists(Path.Combine(goodOut, "plugins", "sample.asi")),
                "mod_zip_strips_single_wrapper_dir");

            string badZip = Path.Combine(modTestDir, "slip.zip");
            using (var za = ZipFile.Open(badZip, ZipArchiveMode.Create)) {
                var e = za.CreateEntry("../evil.dll");
                using (var sw = new StreamWriter(e.Open())) sw.Write("x");
            }
            bool slipBlocked = false;
            try {
                LauncherForm.ExtractModZipSafelyStatic(badZip, Path.Combine(modTestDir, "out_bad"));
            } catch (InvalidDataException) {
                slipBlocked = true;
            }
            Assert(slipBlocked, "mod_zip_blocks_zip_slip");
        }

        public static int Main(string[] args) {
            SaveVault.EnableLongPathSwitchesStatic();
            Console.OutputEncoding = Encoding.UTF8;
            if (args != null && args.Length > 0 && args[0] == "--step5-worker-double") {
                return RunStep5WorkerDouble(args);
            }

            string rpf9Cooker = null;
            string inputsCsv = null;
            string workDir = null;
            for (int i = 0; i < args.Length; i++) {
                if (args[i] == "--rpf9-cooker" && i + 1 < args.Length) rpf9Cooker = args[++i];
                else if (args[i] == "--inputs-csv" && i + 1 < args.Length) inputsCsv = args[++i];
                else if (args[i] == "--work-dir" && i + 1 < args.Length) workDir = args[++i];
            }
            if (string.IsNullOrEmpty(rpf9Cooker) || !File.Exists(rpf9Cooker)) {
                Console.Error.WriteLine("ERROR: missing --rpf9-cooker <path>");
                return 2;
            }
            if (string.IsNullOrEmpty(inputsCsv) || !File.Exists(inputsCsv)) {
                Console.Error.WriteLine("ERROR: missing --inputs-csv <path>");
                return 2;
            }
            if (string.IsNullOrEmpty(workDir)) {
                Console.Error.WriteLine("ERROR: missing --work-dir <path>");
                return 2;
            }
            Directory.CreateDirectory(workDir);

            // Pin legacy 263 Chinese assertions deterministically regardless of host OS UI culture
            LauncherForm.SystemUiCultureOverrideForTest = CultureInfo.GetCultureInfo("zh-CN");
            LauncherStrings.Current = LauncherLanguage.ZhCn;

            TestIssue1VerifyShaders(rpf9Cooker, workDir);
            TestIssue2Step5Coordination(workDir);
            TestR50Step5EarlySuccessAndInterleaving(workDir);
            TestIssue3TtpfCompleteness(rpf9Cooker, inputsCsv, workDir);
            TestCoreLauncherGuardrails(workDir);
            TestKbmPrefsAndRamStatus();
            TestDisplayModeAndUnifiedPrefs();
            TestAutoUpdateCoreAndSecurity(workDir);
            TestDirectionHUiAndAnimations(workDir);
            TestLauncherI18n(workDir);
            TestDiskCleanupAndDuplicateCookedGuard(workDir);
            TestPlayerDiskFootprintRound2(workDir);
            TestRound4NtfsRoReuseWiring(workDir);
            TestWorkerThreadBudgetPlanAnd014CanonicalSha(workDir);
            TestSaveVaultAndLegacyInheritance(workDir);
            TestCrashDiagModeSwitch(workDir);
            TestF9ReproOptInAndDualTierExport(workDir);
            TestF9ReproCrossSessionNoMixing(workDir);
            TestGateV4Native4kDefaultAndWarningUi(workDir);
            TestThirdPartyProxyDllScan(workDir);
            TestNativeMovieAudioStep5AndUpgradeSafety(workDir);
            TestZeroCliGuiDiskShrinkAndRoReuseV2(rpf9Cooker, workDir);
            TestUniversalModConverterHelpers(workDir);
            TestExternalNgxPointAndClickUx(workDir);

            Console.WriteLine(string.Format(CultureInfo.InvariantCulture,
                "LAUNCHER_REGRESSION_SUMMARY passed={0} failed={1}", _passed, _failed));
            return _failed == 0 ? 0 : 1;
        }

        private static byte[] BuildSyntheticValidG6ovV1Bytes(string relPath, byte[] baseBytes, byte[] deltaTailBytes) {
            byte[] relUtf8 = Encoding.UTF8.GetBytes(relPath);
            byte[] baseSha;
            using (var sha = SHA256.Create()) baseSha = sha.ComputeHash(baseBytes);
            ulong virtSize = (ulong)(baseBytes.Length + deltaTailBytes.Length);
            ulong extTableOff = (ulong)((128 + relUtf8.Length + 7) & ~7);
            const uint extCount = 2u;
            ulong tableEnd = extTableOff + (ulong)extCount * 32UL;
            ulong deltaDataOff = (tableEnd + 4095UL) & ~4095UL;
            ulong totalFileSize = deltaDataOff + (ulong)deltaTailBytes.Length;

            byte[] hdr = new byte[128];
            hdr[0] = 0x47; hdr[1] = 0x36; hdr[2] = 0x4F; hdr[3] = 0x56; // "G6OV"
            Buffer.BlockCopy(BitConverter.GetBytes(1u), 0, hdr, 0x04, 4);
            Buffer.BlockCopy(BitConverter.GetBytes(extCount), 0, hdr, 0x08, 4);
            Buffer.BlockCopy(BitConverter.GetBytes((uint)relUtf8.Length), 0, hdr, 0x0C, 4);
            Buffer.BlockCopy(BitConverter.GetBytes(virtSize), 0, hdr, 0x10, 8);
            Buffer.BlockCopy(BitConverter.GetBytes((ulong)baseBytes.Length), 0, hdr, 0x18, 8);
            Buffer.BlockCopy(baseSha, 0, hdr, 0x20, 32);
            Buffer.BlockCopy(BitConverter.GetBytes(extTableOff), 0, hdr, 0x40, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(deltaDataOff), 0, hdr, 0x48, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(totalFileSize), 0, hdr, 0x50, 8);

            // 2 contiguous extents: [0..baseLen) from BASE@0, [baseLen..virtSize) from DELTA@deltaDataOff
            byte[] tbl = new byte[extCount * 32];
            Buffer.BlockCopy(BitConverter.GetBytes(0UL), 0, tbl, 0, 8);
            Buffer.BlockCopy(BitConverter.GetBytes((ulong)baseBytes.Length), 0, tbl, 8, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(0UL), 0, tbl, 16, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(1u), 0, tbl, 24, 4); // EXTENT_SRC_BASE

            Buffer.BlockCopy(BitConverter.GetBytes((ulong)baseBytes.Length), 0, tbl, 32, 8);
            Buffer.BlockCopy(BitConverter.GetBytes((ulong)deltaTailBytes.Length), 0, tbl, 40, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(deltaDataOff), 0, tbl, 48, 8);
            Buffer.BlockCopy(BitConverter.GetBytes(2u), 0, tbl, 56, 4); // EXTENT_SRC_DELTA

            byte[] metaSha;
            using (var sha = SHA256.Create()) {
                sha.TransformBlock(hdr, 0, 0x58, null, 0);
                sha.TransformBlock(relUtf8, 0, relUtf8.Length, null, 0);
                sha.TransformFinalBlock(tbl, 0, tbl.Length);
                metaSha = sha.Hash;
            }
            Buffer.BlockCopy(metaSha, 0, hdr, 0x58, 32);

            byte[] full = new byte[totalFileSize];
            Buffer.BlockCopy(hdr, 0, full, 0, 128);
            Buffer.BlockCopy(relUtf8, 0, full, 128, relUtf8.Length);
            Buffer.BlockCopy(tbl, 0, full, (int)extTableOff, tbl.Length);
            Buffer.BlockCopy(deltaTailBytes, 0, full, (int)deltaDataOff, deltaTailBytes.Length);
            return full;
        }

        private static void TestZeroCliGuiDiskShrinkAndRoReuseV2(string rpf9CookerExe, string workDir) {
            Console.WriteLine("=== [DISK-AB GUI SHRINK] Zero-CLI Scan, RO-Reuse v2, .pc_ovl Preflight & Expand Revert ===");
            const long GiB = DiskSpaceBudgeter.GiB;
            string dir = Path.Combine(workDir, "disk_ab_gui_shrink");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            Directory.CreateDirectory(dir);

            long wrBefore = Interlocked.Read(ref LauncherForm.RoReuseSourceWriteOrDeleteRequests);

            // 1. Build pristine synthetic original Xbox source dir (NEVER mutated!)
            string goldenSrc = Path.Combine(dir, "golden_src");
            Directory.CreateDirectory(goldenSrc);
            byte[] audioBytes = new byte[16 * 1024];
            byte[] commonBytes = new byte[8 * 1024];
            byte[] origLevelsBase = new byte[4096];
            byte[] deltaLevelsTail = new byte[4096];
            for (int i = 0; i < audioBytes.Length; i++) audioBytes[i] = (byte)((i * 29 + 3) & 0xFF);
            for (int i = 0; i < commonBytes.Length; i++) commonBytes[i] = (byte)((i * 19 + 11) & 0xFF);
            for (int i = 0; i < origLevelsBase.Length; i++) origLevelsBase[i] = (byte)((i * 7 + 5) & 0xFF);
            for (int i = 0; i < deltaLevelsTail.Length; i++) deltaLevelsTail[i] = (byte)((i * 41 + 13) & 0xFF);

            File.WriteAllBytes(Path.Combine(goldenSrc, "audio.rpf"), audioBytes);
            File.WriteAllBytes(Path.Combine(goldenSrc, "common.rpf"), commonBytes);
            File.WriteAllBytes(Path.Combine(goldenSrc, "levels.rpf"), origLevelsBase);
            R4SourceTreeSnapshot goldenBefore = CaptureFullSourceAuditSnapshot(goldenSrc);

            string shaAudio = Sha256File(Path.Combine(goldenSrc, "audio.rpf"));
            string shaCommon = Sha256File(Path.Combine(goldenSrc, "common.rpf"));
            string shaLevels = Sha256File(Path.Combine(goldenSrc, "levels.rpf"));

            var synthReused = new List<LauncherForm.RoReuseSpecEntry> {
                new LauncherForm.RoReuseSpecEntry { RelPath = "audio.rpf", Bytes = audioBytes.Length, Sha256 = shaAudio },
                new LauncherForm.RoReuseSpecEntry { RelPath = "common.rpf", Bytes = commonBytes.Length, Sha256 = shaCommon }
            };
            var synthOverlaid = new List<LauncherForm.RoReuseSpecEntry> {
                new LauncherForm.RoReuseSpecEntry { RelPath = "levels.rpf", Bytes = origLevelsBase.Length, Sha256 = shaLevels, EstOverlaySaveRatio = 0.25, EstL12ExtraRatio = 0.10 }
            };

            // 2. Populate existing PC install with v1 + v2 .g6rg, zlib + zstd .ttpf, local audio/common, full levels.rpf
            string pcOut = Path.Combine(dir, "pc_existing");
            string pcAssets = Path.Combine(pcOut, "assets");
            string pcBuild = Path.Combine(pcOut, "build");
            string pcGeom = Path.Combine(pcAssets, "pc_rt_geom");
            Directory.CreateDirectory(pcGeom);
            Directory.CreateDirectory(pcBuild);

            byte[] g6rgV1 = new byte[64];
            g6rgV1[0] = 0x47; g6rgV1[1] = 0x36; g6rgV1[2] = 0x52; g6rgV1[3] = 0x47; // G6RG
            Buffer.BlockCopy(BitConverter.GetBytes(1u), 0, g6rgV1, 4, 4);
            byte[] g6rgV2 = new byte[64];
            g6rgV2[0] = 0x47; g6rgV2[1] = 0x36; g6rgV2[2] = 0x52; g6rgV2[3] = 0x47;
            Buffer.BlockCopy(BitConverter.GetBytes(2u), 0, g6rgV2, 4, 4);
            File.WriteAllBytes(Path.Combine(pcGeom, "legacy.g6rg"), g6rgV1);
            File.WriteAllBytes(Path.Combine(pcGeom, "modern.g6rg"), g6rgV2);

            byte[] ttpfZlib = new byte[64];
            ttpfZlib[16] = 0x47; ttpfZlib[17] = 0x36; ttpfZlib[18] = 0x54; ttpfZlib[19] = 0x32; // G6T2
            Buffer.BlockCopy(BitConverter.GetBytes(2u), 0, ttpfZlib, 20, 4);
            Buffer.BlockCopy(BitConverter.GetBytes(1u), 0, ttpfZlib, 24, 4); // flags=1 (zlib)
            byte[] ttpfZstd = new byte[64];
            ttpfZstd[16] = 0x47; ttpfZstd[17] = 0x36; ttpfZstd[18] = 0x54; ttpfZstd[19] = 0x32;
            Buffer.BlockCopy(BitConverter.GetBytes(2u), 0, ttpfZstd, 20, 4);
            Buffer.BlockCopy(BitConverter.GetBytes(3u), 0, ttpfZstd, 24, 4); // flags=3 (zstd)
            File.WriteAllBytes(Path.Combine(pcAssets, "old_tex.ttpf"), ttpfZlib);
            File.WriteAllBytes(Path.Combine(pcAssets, "new_tex.ttpf"), ttpfZstd);

            File.WriteAllBytes(Path.Combine(pcAssets, "audio.rpf"), audioBytes);
            File.WriteAllBytes(Path.Combine(pcAssets, "common.rpf"), commonBytes);
            File.WriteAllBytes(Path.Combine(pcAssets, "levels.rpf"), origLevelsBase);

            var scan = LauncherForm.ScanExistingInstallShrinkStatic(pcAssets, pcBuild, goldenSrc, synthReused, synthOverlaid);
            Assert(scan.G6rgV1Count == 1 && scan.G6rgAlreadyV2Count == 1
                && scan.TtpfZlibCount == 1 && scan.TtpfAlreadyZstdCount == 1
                && scan.Reused14LocalCount == 2 && scan.Reused14LocalBytes == audioBytes.Length + commonBytes.Length
                && scan.Overlaid6LocalCount == 1 && scan.HasRecompWork && scan.HasRoWork
                && string.Equals(scan.DetectedSourceRoDir, goldenSrc, StringComparison.OrdinalIgnoreCase),
                "disk_ab_scan_accurately_classifies_v1_v2_zlib_zstd_ro_and_overlays");

            // 3. Source overlap guard fails closed BEFORE deleting a single local file
            var overlapRes = LauncherForm.ExecuteExistingInstallShrinkStatic(
                pcAssets, pcBuild,
                new LauncherForm.ShrinkOptions { EnableRoReuse14 = true, SourceRoDir = pcOut },
                null, null, null, synthReused, synthOverlaid);
            Assert(!overlapRes.Success && File.Exists(Path.Combine(pcAssets, "audio.rpf")),
                "disk_ab_shrink_rejects_overlapping_source_zero_deletes", overlapRes.Error);

            // 4. Low-space guard aborts BEFORE running cooker on .ttpf/.g6rg
            var lowSpRes = LauncherForm.ExecuteExistingInstallShrinkStatic(
                pcAssets, pcBuild,
                new LauncherForm.ShrinkOptions { ShrinkTtpf = true, Rpf9CookerExe = rpf9CookerExe },
                null, null, null, synthReused, synthOverlaid,
                delegate { return 1024L; });
            Assert(!lowSpRes.Success && File.Exists(Path.Combine(pcAssets, "old_tex.ttpf")),
                "disk_ab_shrink_low_space_fails_closed_before_modify", lowSpRes.Error);

            // 5. Execute Step A RO-Reuse on synthetic install -> verifies strictly RO, writes manifest BEFORE deleting duplicates, idempotent on re-run
            var roRes1 = LauncherForm.ExecuteExistingInstallShrinkStatic(
                pcAssets, pcBuild,
                new LauncherForm.ShrinkOptions { EnableRoReuse14 = true, SourceRoDir = goldenSrc },
                null, null, null, synthReused, synthOverlaid);
            Assert(roRes1.Success && roRes1.Reused14FreedFiles == 2
                && !File.Exists(Path.Combine(pcAssets, "audio.rpf"))
                && !File.Exists(Path.Combine(pcAssets, "common.rpf"))
                && LauncherForm.HasActiveRoReuseManifestStatic(pcBuild),
                "disk_ab_shrink_step_a_frees_local_duplicates_and_writes_manifest", roRes1.Error);

            var roRes2 = LauncherForm.ExecuteExistingInstallShrinkStatic(
                pcAssets, pcBuild,
                new LauncherForm.ShrinkOptions { EnableRoReuse14 = true, SourceRoDir = goldenSrc },
                null, null, null, synthReused, synthOverlaid);
            Assert(roRes2.Success && roRes2.Reused14FreedFiles == 0,
                "disk_ab_shrink_step_a_idempotent_rerun", roRes2.Error);

            // 6. Craft real valid G6OV v1 levels.rpf.pc_ovl + ro_reuse_v2 manifest -> test schema validation, preflight, and REAL rpf9_cooker expand-pc-ovl revert!
            File.Delete(Path.Combine(pcAssets, "levels.rpf"));
            byte[] ovlBytes = BuildSyntheticValidG6ovV1Bytes("levels.rpf", origLevelsBase, deltaLevelsTail);
            string ovlPath = Path.Combine(pcAssets, "levels.rpf.pc_ovl");
            File.WriteAllBytes(ovlPath, ovlBytes);

            string parsedRel, parsedSha, parsedErr;
            long parsedVirt, parsedBase;
            Assert(LauncherForm.TryReadPcOvlHeaderStatic(ovlPath, out parsedRel, out parsedVirt, out parsedBase, out parsedSha, out parsedErr)
                && parsedRel == "levels.rpf"
                && parsedVirt == origLevelsBase.Length + deltaLevelsTail.Length
                && parsedBase == origLevelsBase.Length
                && string.Equals(parsedSha, shaLevels, StringComparison.OrdinalIgnoreCase),
                "disk_ab_parse_g6ov_v1_header_exact", parsedErr);

            // Write ro_reuse_v2 manifest (auto-selected when backing=extent_overlay is present!)
            var v2Entries = new List<LauncherForm.RoReuseManifestEntry> {
                new LauncherForm.RoReuseManifestEntry { RelPath = "audio.rpf", Bytes = audioBytes.Length, Sha256 = shaAudio, Backing = LauncherForm.RoReuseBackingSource },
                new LauncherForm.RoReuseManifestEntry { RelPath = "common.rpf", Bytes = commonBytes.Length, Sha256 = shaCommon, Backing = LauncherForm.RoReuseBackingSource },
                new LauncherForm.RoReuseManifestEntry { RelPath = "levels.rpf", Bytes = origLevelsBase.Length, Sha256 = shaLevels, Backing = LauncherForm.RoReuseBackingOverlay }
            };
            LauncherForm.WriteRoReuseManifestAtomicStatic(pcBuild, LauncherForm.RoReuseModeActive, LauncherForm.RoReuseExpectedBuild, goldenSrc, pcAssets, v2Entries);
            LauncherForm.RoReuseManifestData readV2;
            string readV2Err;
            Assert(LauncherForm.TryReadRoReuseManifestStatic(pcBuild, out readV2, out readV2Err)
                && readV2.Schema == LauncherForm.RoReuseSchemaV2
                && readV2.Entries.Count == 3,
                "disk_ab_ro_reuse_v2_manifest_roundtrip", readV2Err);

            // Preflight PASSES with both reused_from_source + extent_overlay
            string preSrc, preWarn, preErr;
            Assert(LauncherForm.PreflightValidateRoReuseBeforeLaunchStatic(pcAssets, pcBuild, out preSrc, out preWarn, out preErr)
                && !string.IsNullOrEmpty(preSrc),
                "disk_ab_preflight_passes_ro_reuse_v2_with_extent_overlay", preErr);

            // Schema guard: backing=extent_overlay under schema=ro_reuse_v1 MUST fail closed!
            string badManDir = Path.Combine(dir, "bad_v1_ovl_man");
            Directory.CreateDirectory(badManDir);
            File.WriteAllText(Path.Combine(badManDir, LauncherForm.RoReuseManifestFileName),
                "# schema=ro_reuse_v1\n# game_build=1.0.2.1\n# mode=restricted_ro_reuse\n# source_root=" + goldenSrc + "\n# output_assets_root=" + pcAssets + "\nlevels.rpf\t" + origLevelsBase.Length + "\t" + shaLevels + "\textent_overlay\n",
                new UTF8Encoding(false));
            LauncherForm.RoReuseManifestData badManData;
            string badManErr;
            Assert(!LauncherForm.TryReadRoReuseManifestStatic(badManDir, out badManData, out badManErr) && badManErr.Contains("ro_reuse_v2"),
                "disk_ab_v1_schema_rejects_extent_overlay", badManErr);

            // 7. .pc_ovl-aware Revert: low space aborts BEFORE writing; full revert restores audio+common AND expands levels.rpf.pc_ovl via REAL rpf9_cooker.exe!
            var revLow = LauncherForm.RevertRoReuseToIndependentStatic(
                pcAssets, pcBuild, true, delegate { return 1024L; }, 1024L, null, null, rpf9CookerExe, null);
            Assert(!revLow.Success && File.Exists(ovlPath) && !File.Exists(Path.Combine(pcAssets, "levels.rpf")),
                "disk_ab_revert_v2_low_space_aborts_before_expand");

            var revFull = LauncherForm.RevertRoReuseToIndependentStatic(
                pcAssets, pcBuild, true, delegate { return 10L * GiB; }, 1024L * 1024L, null, null, rpf9CookerExe, null);
            byte[] expectedExpanded = new byte[origLevelsBase.Length + deltaLevelsTail.Length];
            Buffer.BlockCopy(origLevelsBase, 0, expectedExpanded, 0, origLevelsBase.Length);
            Buffer.BlockCopy(deltaLevelsTail, 0, expectedExpanded, origLevelsBase.Length, deltaLevelsTail.Length);
            byte[] actualExpanded = File.Exists(Path.Combine(pcAssets, "levels.rpf")) ? File.ReadAllBytes(Path.Combine(pcAssets, "levels.rpf")) : new byte[0];
            bool expandedExact = (actualExpanded.Length == expectedExpanded.Length);
            for (int i = 0; expandedExact && i < expectedExpanded.Length; i++) {
                if (actualExpanded[i] != expectedExpanded[i]) expandedExact = false;
            }
            Assert(revFull.Success
                && revFull.CopiedFiles == 2
                && revFull.ExpandedOverlayFiles == 1
                && expandedExact
                && !File.Exists(ovlPath)
                && !LauncherForm.HasActiveRoReuseManifestStatic(pcBuild)
                && Sha256File(Path.Combine(pcAssets, "audio.rpf")) == shaAudio
                && Sha256File(Path.Combine(pcAssets, "common.rpf")) == shaCommon,
                "disk_ab_revert_v2_expands_pc_ovl_bit_exact_via_rpf9_cooker", revFull.Error);

            // 8. Supreme source immutability audit: 0 writes, 0 deletes, 100% identical snapshot
            R4SourceTreeSnapshot goldenAfter = CaptureFullSourceAuditSnapshot(goldenSrc);
            string diff;
            long wrAfter = Interlocked.Read(ref LauncherForm.RoReuseSourceWriteOrDeleteRequests);
            Assert(SourceSnapshotsEqual(goldenBefore, goldenAfter, out diff) && wrBefore == 0 && wrAfter == 0,
                "disk_ab_supreme_source_audit_zero_mutations", diff);
        }

        private static void TestExternalNgxPointAndClickUx(string workDir) {
            Console.WriteLine("=== [EXT_NGX_UX] Point-and-click External NGX Upscaler card, ZIP/DLL importer & env wiring ===");
            string dir = Path.Combine(workDir, "ext_ngx_ux");
            if (Directory.Exists(dir)) Directory.Delete(dir, true);
            string assets = Path.Combine(dir, "assets");
            Directory.CreateDirectory(assets);
            File.WriteAllText(Path.Combine(assets, "snap.exe"), "stub");

            // 1. Prefs default OFF, roundtrip ON/OFF, and dependent clamp (allow=0 forces auto_select=0)
            var pDef = LauncherForm.ParseLauncherPrefsStatic("");
            Assert(!pDef.AllowExternalNgx && !pDef.AutoSelectExternalNgx, "ext_ngx_prefs_default_off");
            var pClamped = LauncherForm.ParseLauncherPrefsStatic("allow_external_ngx=0\nauto_select_external_ngx=1\n");
            Assert(!pClamped.AllowExternalNgx && !pClamped.AutoSelectExternalNgx, "ext_ngx_prefs_clamp_auto_when_off");
            string fmtOn = LauncherForm.FormatLauncherPrefsStatic(new LauncherForm.LauncherPrefsData {
                AllowExternalNgx = true,
                AutoSelectExternalNgx = true
            });
            var pOn = LauncherForm.ParseLauncherPrefsStatic(fmtOn);
            Assert(pOn.AllowExternalNgx && pOn.AutoSelectExternalNgx
                && fmtOn.Contains("allow_external_ngx=1") && fmtOn.Contains("auto_select_external_ngx=1"),
                "ext_ngx_prefs_roundtrip_on");

            // 2. ApplyGameDiagEnvStatic matrix: default OFF, opt-in ON, opt-in+autoSelect ON, and prewarm forced OFF
            var envOff = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envOff[k] = v; },
                assets, dir, false, "2560x1440", 0.07, false, null, null, false, true, true, null, false, false);
            Assert(envOff["GTA6_EXT_NGX"] == "0" && !envOff.ContainsKey("GTA6_UPSCALE_MODE"),
                "ext_ngx_env_default_off");

            var envOnOnly = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envOnOnly[k] = v; },
                assets, dir, false, "2560x1440", 0.07, false, null, null, false, true, true, null, true, false);
            Assert(envOnOnly["GTA6_EXT_NGX"] == "1" && !envOnOnly.ContainsKey("GTA6_UPSCALE_MODE"),
                "ext_ngx_env_on_no_autoselect");

            var envAuto = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envAuto[k] = v; },
                assets, dir, false, "2560x1440", 0.07, false, null, null, false, true, true, null, true, true);
            Assert(envAuto["GTA6_EXT_NGX"] == "1" && envAuto["GTA6_UPSCALE_MODE"] == "ext_ngx",
                "ext_ngx_env_on_with_autoselect");

            var envPrewarm = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            LauncherForm.ApplyGameDiagEnvStatic(delegate(string k, string v) { envPrewarm[k] = v; },
                assets, dir, true, "2560x1440", 0.07, false, null, null, false, true, true, null, true, true);
            Assert(envPrewarm["GTA6_EXT_NGX"] == "0" && !envPrewarm.ContainsKey("GTA6_UPSCALE_MODE"),
                "ext_ngx_env_prewarm_forced_off");

            // 3. Direct DLL import (OptiScaler.dll + sibling OptiScaler.ini -> auto-configured as assets\ngx\nvngx.dll)
            string srcDrop = Path.Combine(dir, "drop_dll");
            Directory.CreateDirectory(srcDrop);
            string optiDll = Path.Combine(srcDrop, "OptiScaler.dll");
            string optiIni = Path.Combine(srcDrop, "OptiScaler.ini");
            File.WriteAllText(optiDll, "mock-optiscaler-dll");
            File.WriteAllText(optiIni, "[Upscalers]\nDx12Upscaler=fsr4\n");
            string instName;
            bool renamed;
            LauncherForm.ImportExternalNgxPluginStatic(optiDll, assets, out instName, out renamed);
            string detName, detLoc;
            bool detOk = LauncherForm.DetectExternalNgxPluginStatic(assets, out detName, out detLoc);
            Assert(instName == "nvngx.dll" && renamed && detOk && detName == "nvngx.dll" && detLoc == "assets\\ngx"
                && File.Exists(Path.Combine(assets, "ngx", "nvngx.dll"))
                && File.Exists(Path.Combine(assets, "ngx", "OptiScaler.ini"))
                && LauncherForm.HasImportedExternalNgxFilesStatic(assets),
                "ext_ngx_import_optiscaler_dll_auto_renames_and_copies_ini");

            // 4. One-click Remove restores clean native state without touching snap.exe
            Assert(LauncherForm.RemoveExternalNgxPluginStatic(assets)
                && !LauncherForm.HasImportedExternalNgxFilesStatic(assets)
                && !LauncherForm.DetectExternalNgxPluginStatic(assets, out detName, out detLoc)
                && File.Exists(Path.Combine(assets, "snap.exe")),
                "ext_ngx_remove_cleans_ngx_preserves_game");

            // 5. Nested OptiScaler ZIP import (auto-strips subfolder + creates nvngx.dll + preserves ini + zero temp dirs)
            string goodZip = Path.Combine(dir, "OptiScaler_v0.7.7.zip");
            using (ZipArchive za = ZipFile.Open(goodZip, ZipArchiveMode.Create)) {
                var e1 = za.CreateEntry("OptiScaler_v0.7.7/OptiScaler.dll");
                using (var sw = new StreamWriter(e1.Open())) sw.Write("zip-opti-dll");
                var e2 = za.CreateEntry("OptiScaler_v0.7.7/OptiScaler.ini");
                using (var sw = new StreamWriter(e2.Open())) sw.Write("[OptiScaler]\n");
            }
            LauncherForm.ImportExternalNgxPluginStatic(goodZip, assets, out instName, out renamed);
            Assert(instName == "nvngx.dll" && renamed
                && File.Exists(Path.Combine(assets, "ngx", "nvngx.dll"))
                && File.Exists(Path.Combine(assets, "ngx", "OptiScaler.ini"))
                && Directory.GetDirectories(assets, "_tmp_ngx_import_*").Length == 0,
                "ext_ngx_import_nested_zip_auto_configures_cleanly");

            // 6. Reject empty/invalid ZIP and ZipSlip path-traversal ZIP
            string emptyZip = Path.Combine(dir, "no_dll.zip");
            using (ZipArchive za = ZipFile.Open(emptyZip, ZipArchiveMode.Create)) {
                var e = za.CreateEntry("README.txt");
                using (var sw = new StreamWriter(e.Open())) sw.Write("no dll here");
            }
            bool emptyRejected = false;
            try { LauncherForm.ImportExternalNgxPluginStatic(emptyZip, assets, out instName, out renamed); }
            catch (InvalidDataException) { emptyRejected = true; }
            Assert(emptyRejected && Directory.GetDirectories(assets, "_tmp_ngx_import_*").Length == 0,
                "ext_ngx_import_rejects_zip_without_ngx_dll");

            string slipZip = Path.Combine(dir, "zipslip.zip");
            using (ZipArchive za = ZipFile.Open(slipZip, ZipArchiveMode.Create)) {
                var e = za.CreateEntry("../../escaped_nvngx.dll");
                using (var sw = new StreamWriter(e.Open())) sw.Write("evil");
            }
            bool slipRejected = false;
            try { LauncherForm.ImportExternalNgxPluginStatic(slipZip, assets, out instName, out renamed); }
            catch (InvalidDataException) { slipRejected = true; }
            Assert(slipRejected && !File.Exists(Path.Combine(dir, "escaped_nvngx.dll")),
                "ext_ngx_import_blocks_zipslip");

            // 7. Proxy warning filter authorizes OptiScaler/nvngx when opt-in ON while keeping winmm/dxgi blocked
            var mixedHits = new List<string> { "winmm.dll", "dxgi.dll", "nvngx.dll", "OptiScaler.dll", "OptiScaler.ini", "OptiScaler\\" };
            var hitsWhenOff = LauncherForm.FilterThirdPartyProxyHitsForLaunchStatic(mixedHits, false);
            var hitsWhenOn = LauncherForm.FilterThirdPartyProxyHitsForLaunchStatic(mixedHits, true);
            Assert(hitsWhenOff.Count == 6 && hitsWhenOn.Count == 2
                && hitsWhenOn.Contains("winmm.dll") && hitsWhenOn.Contains("dxgi.dll"),
                "ext_ngx_proxy_filter_authorizes_ngx_only_when_opt_in");

            // 8. Full bilingual i18n table audit (zero CJK in EN, matching format placeholders)
            List<string> i18nIssues;
            LauncherStrings.AuditStringTable(out i18nIssues);
            Assert(i18nIssues.Count == 0, "ext_ngx_i18n_audit_clean",
                i18nIssues.Count == 0 ? "ok" : string.Join(" | ", i18nIssues.ToArray()));

            // 9. STA WPF control wiring & language switch test
            Exception staErr = null;
            var sta = new Thread(delegate() {
                try {
                    var form = new LauncherForm(null, dir, false, false, true, ProcessPriorityClass.Normal, null, false, null, null);
                    form.SetExternalNgxForTest(true, true);
                    Assert(form.AllowExternalNgxValue && form.AutoSelectExternalNgxValue, "ext_ngx_sta_toggle_on");
                    form.SetExtNgxModalVisible(true, false);
                    Assert(form.IsExtNgxModalOpen, "ext_ngx_sta_modal_opens");
                    LauncherStrings.Current = LauncherLanguage.EnUs;
                    form.ApplyLanguageToUi();
                    LauncherStrings.Current = LauncherLanguage.ZhCn;
                    form.ApplyLanguageToUi();
                    form.SetExtNgxModalVisible(false, false);
                    Assert(!form.IsExtNgxModalOpen, "ext_ngx_sta_modal_closes");
                    form.SetExternalNgxForTest(false, true);
                    Assert(!form.AllowExternalNgxValue && !form.AutoSelectExternalNgxValue, "ext_ngx_sta_toggle_off_clamps_auto");
                } catch (Exception ex) {
                    staErr = ex;
                }
            });
            sta.SetApartmentState(ApartmentState.STA);
            sta.Start();
            sta.Join();
            Assert(staErr == null, "ext_ngx_sta_wpf_wiring_no_exception", staErr == null ? "" : staErr.ToString());
        }
    }
}
