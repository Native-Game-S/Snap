# Shared isolated hidden-desktop launcher for all GTA VI bench / test / WARP / prewarm / healthcheck runs.
# Creates (or opens) a dedicated off-screen desktop (`WinSta0\gta6-bench`, never switched to),
# spawns the child process with STARTUPINFO.lpDesktop = "WinSta0\gta6-bench" in CREATE_SUSPENDED state,
# verifies both the desktop handle name (UOI_NAME != Default / InputDesktop) and the child's actual
# PEB->ProcessParameters->DesktopInfo BEFORE resuming execution, and refuses to run otherwise.
# User play sessions (Play_User.bat / scripts/play_gta6.ps1) MUST NOT use this helper.

Set-StrictMode -Version Latest

if (-not ("Gta6HiddenDesktop" -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public sealed class HiddenDesktopProcess : IDisposable {
    public int Id { get; private set; }
    public string ExeName { get; private set; }
    public string DesktopName { get; private set; }
    public string InputDesktopName { get; private set; }
    public string PebDesktopInfo { get; private set; }
    public string VerificationLine { get; private set; }
    public string StdOut { get { return _stdout != null ? _stdout.ToString() : ""; } }
    public string StdErr { get { return _stderr != null ? _stderr.ToString() : ""; } }

    private IntPtr _hProcess;
    private IntPtr _hThread;
    private IntPtr _hDesktop;
    private Thread _outThread;
    private Thread _errThread;
    private StringBuilder _stdout;
    private StringBuilder _stderr;
    private bool _disposed;

    internal HiddenDesktopProcess(
        int pid,
        string exeName,
        string desktopName,
        string inputDesktopName,
        string pebDesktopInfo,
        string verificationLine,
        IntPtr hProcess,
        IntPtr hThread,
        IntPtr hDesktop,
        IntPtr hOutRead,
        IntPtr hErrRead
    ) {
        Id = pid;
        ExeName = exeName;
        DesktopName = desktopName;
        InputDesktopName = inputDesktopName;
        PebDesktopInfo = pebDesktopInfo;
        VerificationLine = verificationLine;
        _hProcess = hProcess;
        _hThread = hThread;
        _hDesktop = hDesktop;

        if (hOutRead != IntPtr.Zero) {
            _stdout = new StringBuilder();
            _outThread = StartPipeReader(hOutRead, _stdout);
        }
        if (hErrRead != IntPtr.Zero) {
            _stderr = new StringBuilder();
            _errThread = StartPipeReader(hErrRead, _stderr);
        }
    }

    private static Thread StartPipeReader(IntPtr hPipe, StringBuilder sink) {
        var t = new Thread(() => {
            try {
                using (var sh = new SafeFileHandle(hPipe, true))
                using (var fs = new FileStream(sh, FileAccess.Read, 4096, false))
                using (var sr = new StreamReader(fs, Encoding.UTF8, true)) {
                    char[] buf = new char[4096];
                    int n;
                    while ((n = sr.Read(buf, 0, buf.Length)) > 0) {
                        lock (sink) { sink.Append(buf, 0, n); }
                    }
                }
            } catch {
            }
        });
        t.IsBackground = true;
        t.Start();
        return t;
    }

    public bool HasExited {
        get {
            if (_hProcess == IntPtr.Zero) return true;
            return Gta6HiddenDesktop.WaitForSingleObject(_hProcess, 0) == 0;
        }
    }

    public bool WaitForExit(int timeoutMs) {
        if (_hProcess == IntPtr.Zero) return true;
        uint waitMs = timeoutMs < 0 ? 0xFFFFFFFFu : (uint)timeoutMs;
        uint r = Gta6HiddenDesktop.WaitForSingleObject(_hProcess, waitMs);
        bool done = (r == 0);
        if (done) JoinReaders(5000);
        return done;
    }

    public void JoinReaders(int timeoutMs) {
        if (_outThread != null) { _outThread.Join(timeoutMs); _outThread = null; }
        if (_errThread != null) { _errThread.Join(timeoutMs); _errThread = null; }
    }

    public void Terminate(uint exitCode) {
        if (_hProcess != IntPtr.Zero && !HasExited) {
            Gta6HiddenDesktop.TerminateProcess(_hProcess, exitCode);
            Gta6HiddenDesktop.WaitForSingleObject(_hProcess, 5000);
        }
        JoinReaders(3000);
    }

    public int ExitCode {
        get {
            if (_hProcess == IntPtr.Zero) return -1;
            uint code = 0;
            if (!Gta6HiddenDesktop.GetExitCodeProcess(_hProcess, out code)) return -1;
            return unchecked((int)code);
        }
    }

    public void Dispose() {
        if (_disposed) return;
        _disposed = true;
        JoinReaders(2000);
        if (_hThread != IntPtr.Zero) { Gta6HiddenDesktop.CloseHandle(_hThread); _hThread = IntPtr.Zero; }
        if (_hProcess != IntPtr.Zero) { Gta6HiddenDesktop.CloseHandle(_hProcess); _hProcess = IntPtr.Zero; }
        if (_hDesktop != IntPtr.Zero) { Gta6HiddenDesktop.CloseDesktop(_hDesktop); _hDesktop = IntPtr.Zero; }
    }
}

public static class Gta6HiddenDesktop {
    private const uint DESKTOP_ALL_ACCESS = 0x000F01FFu;
    private const uint DESKTOP_READOBJECTS = 0x0001u;
    private const int UOI_NAME = 2;
    private const uint CREATE_SUSPENDED = 0x00000004u;
    private const uint CREATE_NO_WINDOW = 0x08000000u;
    private const uint STARTF_USESTDHANDLES = 0x00000100u;
    private const uint HANDLE_FLAG_INHERIT = 0x00000001u;
    private const int STD_INPUT_HANDLE = -10;

    [StructLayout(LayoutKind.Sequential)]
    private struct SECURITY_ATTRIBUTES {
        public int nLength;
        public IntPtr lpSecurityDescriptor;
        [MarshalAs(UnmanagedType.Bool)]
        public bool bInheritHandle;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct STARTUPINFO {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX;
        public int dwY;
        public int dwXSize;
        public int dwYSize;
        public int dwXCountChars;
        public int dwYCountChars;
        public int dwFillAttribute;
        public uint dwFlags;
        public short wShowWindow;
        public short cbReserved2;
        public IntPtr lpReserved2;
        public IntPtr hStdInput;
        public IntPtr hStdOutput;
        public IntPtr hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_INFORMATION {
        public IntPtr hProcess;
        public IntPtr hThread;
        public int dwProcessId;
        public int dwThreadId;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_BASIC_INFORMATION {
        public IntPtr Reserved1;
        public IntPtr PebBaseAddress;
        public IntPtr Reserved2_0;
        public IntPtr Reserved2_1;
        public IntPtr UniqueProcessId;
        public IntPtr Reserved3;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateDesktopW(
        string lpszDesktop, IntPtr lpszDevice, IntPtr pDevmode,
        uint dwFlags, uint dwDesiredAccess, IntPtr lpsa);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr OpenInputDesktop(uint dwFlags, [MarshalAs(UnmanagedType.Bool)] bool fInherit, uint dwDesiredAccess);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetUserObjectInformationW(
        IntPtr hObj, int nIndex, byte[] pvInfo, uint nLength, out uint lpnLengthNeeded);

    [DllImport("user32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static extern bool CloseDesktop(IntPtr hDesktop);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CreateProcessW(
        string lpApplicationName,
        StringBuilder lpCommandLine,
        IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes,
        [MarshalAs(UnmanagedType.Bool)] bool bInheritHandles,
        uint dwCreationFlags,
        IntPtr lpEnvironment,
        string lpCurrentDirectory,
        ref STARTUPINFO lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint ResumeThread(IntPtr hThread);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    internal static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CreatePipe(
        out IntPtr hReadPipe, out IntPtr hWritePipe, ref SECURITY_ATTRIBUTES lpPipeAttributes, uint nSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr GetStdHandle(int nStdHandle);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool ReadProcessMemory(
        IntPtr hProcess, IntPtr lpBaseAddress, byte[] lpBuffer, UIntPtr nSize, out UIntPtr lpNumberOfBytesRead);

    [DllImport("ntdll.dll")]
    private static extern int NtQueryInformationProcess(
        IntPtr processHandle, int processInformationClass,
        ref PROCESS_BASIC_INFORMATION processInformation,
        int processInformationLength, out int returnLength);

    private static string GetDesktopObjectName(IntPtr hDesk) {
        if (hDesk == IntPtr.Zero) return "";
        uint needed = 0;
        GetUserObjectInformationW(hDesk, UOI_NAME, null, 0, out needed);
        if (needed == 0 || needed > 4096) return "";
        byte[] buf = new byte[needed];
        if (!GetUserObjectInformationW(hDesk, UOI_NAME, buf, needed, out needed)) return "";
        return Encoding.Unicode.GetString(buf).TrimEnd('\0');
    }

    private static string ReadChildPebDesktopInfo(IntPtr hProcess) {
        if (IntPtr.Size != 8) return "";
        var pbi = new PROCESS_BASIC_INFORMATION();
        int retLen = 0;
        int st = NtQueryInformationProcess(hProcess, 0, ref pbi, Marshal.SizeOf(typeof(PROCESS_BASIC_INFORMATION)), out retLen);
        if (st != 0 || pbi.PebBaseAddress == IntPtr.Zero) return "";

        byte[] ptrBuf = new byte[8];
        UIntPtr read = UIntPtr.Zero;
        // x64 PEB.ProcessParameters is at offset 0x20.
        if (!ReadProcessMemory(hProcess, IntPtr.Add(pbi.PebBaseAddress, 0x20), ptrBuf, (UIntPtr)8, out read) || read.ToUInt64() != 8) {
            return "";
        }
        long ppAddr = BitConverter.ToInt64(ptrBuf, 0);
        if (ppAddr == 0) return "";

        // x64 RTL_USER_PROCESS_PARAMETERS.DesktopInfo (UNICODE_STRING) is at offset 0xC0.
        byte[] usBuf = new byte[16];
        if (!ReadProcessMemory(hProcess, new IntPtr(ppAddr + 0xC0), usBuf, (UIntPtr)16, out read) || read.ToUInt64() != 16) {
            return "";
        }
        ushort byteLen = BitConverter.ToUInt16(usBuf, 0);
        long strPtr = BitConverter.ToInt64(usBuf, 8);
        if (byteLen == 0 || byteLen > 1024 || strPtr == 0) return "";

        byte[] strBuf = new byte[byteLen];
        if (!ReadProcessMemory(hProcess, new IntPtr(strPtr), strBuf, (UIntPtr)byteLen, out read) || read.ToUInt64() != byteLen) {
            return "";
        }
        return Encoding.Unicode.GetString(strBuf).TrimEnd('\0');
    }

    private static string QuoteArg(string arg) {
        if (string.IsNullOrEmpty(arg)) return "\"\"";
        bool needQuotes = false;
        for (int i = 0; i < arg.Length; i++) {
            char c = arg[i];
            if (char.IsWhiteSpace(c) || c == '"') { needQuotes = true; break; }
        }
        if (!needQuotes) return arg;
        var sb = new StringBuilder();
        sb.Append('"');
        int bs = 0;
        foreach (char c in arg) {
            if (c == '\\') {
                bs++;
            } else if (c == '"') {
                sb.Append('\\', bs * 2 + 1);
                sb.Append('"');
                bs = 0;
            } else {
                if (bs > 0) { sb.Append('\\', bs); bs = 0; }
                sb.Append(c);
            }
        }
        if (bs > 0) sb.Append('\\', bs * 2);
        sb.Append('"');
        return sb.ToString();
    }

    public static HiddenDesktopProcess Launch(
        string filePath,
        string[] arguments,
        string workingDirectory,
        string desktopName,
        bool captureOutput,
        bool noWindow
    ) {
        if (string.IsNullOrWhiteSpace(desktopName)) {
            throw new InvalidOperationException("FATAL: hidden desktop name cannot be empty.");
        }
        string shortName = desktopName;
        int slash = desktopName.IndexOf('\\');
        if (slash >= 0) shortName = desktopName.Substring(slash + 1);
        if (string.Equals(shortName, "Default", StringComparison.OrdinalIgnoreCase)) {
            throw new InvalidOperationException("FATAL: refusing to launch test process on visible Default desktop.");
        }
        string fullDesktop = "WinSta0\\" + shortName;

        string inputDeskName = "";
        IntPtr hInput = OpenInputDesktop(0, false, DESKTOP_READOBJECTS);
        if (hInput != IntPtr.Zero) {
            try { inputDeskName = GetDesktopObjectName(hInput); } finally { CloseDesktop(hInput); }
        }
        if (!string.IsNullOrEmpty(inputDeskName) && string.Equals(shortName, inputDeskName, StringComparison.OrdinalIgnoreCase)) {
            throw new InvalidOperationException(
                string.Format("FATAL: target desktop '{0}' equals current visible input desktop '{1}'!", fullDesktop, inputDeskName));
        }

        IntPtr hDesk = CreateDesktopW(shortName, IntPtr.Zero, IntPtr.Zero, 0, DESKTOP_ALL_ACCESS, IntPtr.Zero);
        if (hDesk == IntPtr.Zero) {
            int err = Marshal.GetLastWin32Error();
            throw new Win32Exception(err, string.Format("FATAL: CreateDesktopW('{0}') failed (err={1}). Refusing to fall back to visible desktop.", shortName, err));
        }

        string verifiedDeskName = GetDesktopObjectName(hDesk);
        if (!string.Equals(verifiedDeskName, shortName, StringComparison.OrdinalIgnoreCase) ||
            string.Equals(verifiedDeskName, "Default", StringComparison.OrdinalIgnoreCase)) {
            CloseDesktop(hDesk);
            throw new InvalidOperationException(
                string.Format("FATAL: created desktop UOI_NAME='{0}' does not match hidden desktop '{1}'.", verifiedDeskName, shortName));
        }

        IntPtr hOutRead = IntPtr.Zero, hOutWrite = IntPtr.Zero;
        IntPtr hErrRead = IntPtr.Zero, hErrWrite = IntPtr.Zero;
        var si = new STARTUPINFO();
        si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        si.lpDesktop = fullDesktop;

        bool inheritHandles = false;
        uint flags = CREATE_SUSPENDED;
        if (noWindow) flags |= CREATE_NO_WINDOW;

        try {
            if (captureOutput) {
                var sa = new SECURITY_ATTRIBUTES {
                    nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES)),
                    lpSecurityDescriptor = IntPtr.Zero,
                    bInheritHandle = true
                };
                if (!CreatePipe(out hOutRead, out hOutWrite, ref sa, 0)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "CreatePipe(stdout) failed");
                }
                if (!CreatePipe(out hErrRead, out hErrWrite, ref sa, 0)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "CreatePipe(stderr) failed");
                }
                SetHandleInformation(hOutRead, HANDLE_FLAG_INHERIT, 0);
                SetHandleInformation(hErrRead, HANDLE_FLAG_INHERIT, 0);
                si.dwFlags = STARTF_USESTDHANDLES;
                si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
                si.hStdOutput = hOutWrite;
                si.hStdError = hErrWrite;
                inheritHandles = true;
            }

            var cmd = new StringBuilder();
            cmd.Append(QuoteArg(filePath));
            if (arguments != null) {
                foreach (var a in arguments) {
                    cmd.Append(' ');
                    cmd.Append(QuoteArg(a));
                }
            }

            PROCESS_INFORMATION pi;
            if (!CreateProcessW(
                filePath,
                cmd,
                IntPtr.Zero,
                IntPtr.Zero,
                inheritHandles,
                flags,
                IntPtr.Zero,
                string.IsNullOrWhiteSpace(workingDirectory) ? null : workingDirectory,
                ref si,
                out pi
            )) {
                int err = Marshal.GetLastWin32Error();
                throw new Win32Exception(err, string.Format("CreateProcessW('{0}', desktop='{1}') failed (err={2})", filePath, fullDesktop, err));
            }

            if (hOutWrite != IntPtr.Zero) { CloseHandle(hOutWrite); hOutWrite = IntPtr.Zero; }
            if (hErrWrite != IntPtr.Zero) { CloseHandle(hErrWrite); hErrWrite = IntPtr.Zero; }

            string pebDesk = ReadChildPebDesktopInfo(pi.hProcess);
            if (!string.Equals(pebDesk, fullDesktop, StringComparison.OrdinalIgnoreCase) ||
                pebDesk.IndexOf("Default", StringComparison.OrdinalIgnoreCase) >= 0) {
                TerminateProcess(pi.hProcess, 0xDEAD0DE5u);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                throw new InvalidOperationException(
                    string.Format("FATAL: child PID {0} PEB DesktopInfo='{1}' != expected hidden desktop '{2}' — terminated before start!",
                        pi.dwProcessId, pebDesk, fullDesktop));
            }

            string exeLeaf = Path.GetFileName(filePath);
            string verifyLine = string.Format(
                "[HIDDEN_DESKTOP] pid={0} exe={1} desktop='{2}' input_desktop='{3}' verified=HDESK+PEB",
                pi.dwProcessId, exeLeaf, pebDesk, string.IsNullOrEmpty(inputDeskName) ? "unknown" : inputDeskName);

            uint prevSusp = ResumeThread(pi.hThread);
            if (prevSusp == 0xFFFFFFFFu) {
                int err = Marshal.GetLastWin32Error();
                TerminateProcess(pi.hProcess, 0xDEAD0DE6u);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                throw new Win32Exception(err, "ResumeThread failed");
            }

            var proc = new HiddenDesktopProcess(
                pi.dwProcessId,
                exeLeaf,
                fullDesktop,
                inputDeskName,
                pebDesk,
                verifyLine,
                pi.hProcess,
                pi.hThread,
                hDesk,
                hOutRead,
                hErrRead
            );
            // Ownership transferred to HiddenDesktopProcess.
            hDesk = IntPtr.Zero;
            hOutRead = IntPtr.Zero;
            hErrRead = IntPtr.Zero;
            return proc;
        } finally {
            if (hOutWrite != IntPtr.Zero) CloseHandle(hOutWrite);
            if (hErrWrite != IntPtr.Zero) CloseHandle(hErrWrite);
            if (hOutRead != IntPtr.Zero) CloseHandle(hOutRead);
            if (hErrRead != IntPtr.Zero) CloseHandle(hErrRead);
            if (hDesk != IntPtr.Zero) CloseDesktop(hDesk);
        }
    }
}
"@
}

function Start-HiddenDesktopProcess {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$ArgumentList = @(),
        [string]$WorkingDirectory = "",
        [string]$DesktopName = "gta6-bench",
        [switch]$CaptureOutput,
        [switch]$NoWindow,
        [string]$LogFile = ""
    )
    if (-not (Test-Path -LiteralPath $FilePath)) {
        throw "Start-HiddenDesktopProcess: executable not found: $FilePath"
    }
    $resolvedExe = (Resolve-Path -LiteralPath $FilePath).Path
    $wd = if ([string]::IsNullOrWhiteSpace($WorkingDirectory)) { Split-Path -Parent $resolvedExe } else { $WorkingDirectory }
    $proc = [Gta6HiddenDesktop]::Launch($resolvedExe, $ArgumentList, $wd, $DesktopName, $CaptureOutput.IsPresent, $NoWindow.IsPresent)
    [Console]::WriteLine($proc.VerificationLine)
    if (-not [string]::IsNullOrWhiteSpace($LogFile)) {
        $parent = Split-Path -Parent $LogFile
        if (-not [string]::IsNullOrWhiteSpace($parent)) {
            New-Item -ItemType Directory -Force -Path $parent | Out-Null
        }
        Add-Content -LiteralPath $LogFile -Value ("[{0}] {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $proc.VerificationLine) -Encoding UTF8
    }
    return $proc
}

function Invoke-HiddenDesktopCommand {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$ArgumentList = @(),
        [string]$WorkingDirectory = "",
        [int]$TimeoutMs = -1,
        [string]$DesktopName = "gta6-bench",
        [switch]$CaptureOutput,
        [switch]$NoWindow,
        [string]$LogFile = "",
        [string]$OutputFile = ""
    )
    $proc = Start-HiddenDesktopProcess -FilePath $FilePath -ArgumentList $ArgumentList -WorkingDirectory $WorkingDirectory `
        -DesktopName $DesktopName -CaptureOutput:$CaptureOutput -NoWindow:$NoWindow -LogFile $LogFile
    try {
        $exited = $proc.WaitForExit($TimeoutMs)
        if (-not $exited) {
            [Console]::WriteLine(("[HIDDEN_DESKTOP] pid={0} exe={1} exceeded timeout {2}ms -> terminating" -f $proc.Id, $proc.ExeName, $TimeoutMs))
            $proc.Terminate([uint32]3735881472)
        }
        $code = $proc.ExitCode
        if ($CaptureOutput) {
            if (-not [string]::IsNullOrEmpty($proc.StdOut)) {
                [Console]::Write($proc.StdOut)
                if (-not $proc.StdOut.EndsWith("`n")) { [Console]::WriteLine() }
            }
            if (-not [string]::IsNullOrEmpty($proc.StdErr)) {
                [Console]::Error.Write($proc.StdErr)
                if (-not $proc.StdErr.EndsWith("`n")) { [Console]::Error.WriteLine() }
            }
            if (-not [string]::IsNullOrWhiteSpace($OutputFile)) {
                $outParent = Split-Path -Parent $OutputFile
                if (-not [string]::IsNullOrWhiteSpace($outParent)) {
                    New-Item -ItemType Directory -Force -Path $outParent | Out-Null
                }
                $saved = $proc.StdOut
                if (-not [string]::IsNullOrEmpty($proc.StdErr)) {
                    if (-not [string]::IsNullOrEmpty($saved) -and -not $saved.EndsWith("`n")) { $saved += "`n" }
                    $saved += $proc.StdErr
                }
                Set-Content -LiteralPath $OutputFile -Value $saved -Encoding UTF8 -NoNewline
            }
        }
        $global:LASTEXITCODE = $code
        return $code
    } finally {
        $proc.Dispose()
    }
}
