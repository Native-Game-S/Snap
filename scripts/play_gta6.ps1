param(
    [switch]$DebugLayer,
    [switch]$NoMark,
    [switch]$MemStats,
    [switch]$NoStutterDiag,
    [string]$DisplayMode = ""
)

$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $PSScriptRoot
$env:GTA6_ASSETS_DIR = Join-Path $root 'assets'
$env:GTA6_BUILD_DIR = Join-Path $root 'build'
$env:GTA6_D3D12_DEBUG = if ($DebugLayer) { "1" } else { "0" }

if ([string]::IsNullOrWhiteSpace($DisplayMode)) {
    $deskMode = ""
    try {
        if (-not ("Gta6Native.WinDispPtr" -as [type])) {
            $sig = '[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool EnumDisplaySettingsW(IntPtr dev, int mode, [In, Out] byte[] dm);'
            Add-Type -MemberDefinition $sig -Name 'WinDispPtr' -Namespace 'Gta6Native' | Out-Null
        }
        $dmBuf = New-Object byte[] 220
        [BitConverter]::GetBytes([uint16]220).CopyTo($dmBuf, 68)
        if ([Gta6Native.WinDispPtr]::EnumDisplaySettingsW([IntPtr]::Zero, -1, $dmBuf)) {
            $dw = [BitConverter]::ToUInt32($dmBuf, 172) -band 0xFFFFFFFE
            $dh = [BitConverter]::ToUInt32($dmBuf, 176) -band 0xFFFFFFFE
            if ($dw -ge 640 -and $dh -ge 360) {
                $deskMode = "${dw}x${dh}"
            }
        }
    } catch {}
    if ([string]::IsNullOrWhiteSpace($deskMode)) {
        try {
            $vc = Get-CimInstance Win32_VideoController | Where-Object { $_.CurrentHorizontalResolution -ge 640 -and $_.CurrentVerticalResolution -ge 360 } | Select-Object -First 1
            if ($vc) {
                $dw = ([uint32]$vc.CurrentHorizontalResolution) -band 0xFFFFFFFE
                $dh = ([uint32]$vc.CurrentVerticalResolution) -band 0xFFFFFFFE
                $deskMode = "${dw}x${dh}"
            }
        } catch {}
    }
    if ([string]::IsNullOrWhiteSpace($deskMode)) {
        $deskMode = "1920x1080"
    }
    $env:GTA6_DISPLAY_MODE = $deskMode
    $modeSummary = "$deskMode (1:1 native render = output, desktop default)"
} else {
    $env:GTA6_DISPLAY_MODE = $DisplayMode
    $modeSummary = "$DisplayMode (1:1 native render = output, -DisplayMode override)"
}
Remove-Item Env:GTA6_WINDOW_PREVIEW -ErrorAction SilentlyContinue

# Clear automated QA overrides so user has full interactive control (RAM/VRAM/DeviceRemoved breaker stays ARMED!)
Remove-Item Env:GTA6_MAX_SECONDS -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_ANCHOR_EXIT_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_EXIT_AFTER_SETTLE_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_CHAR_DUMP_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_AUTO_SCRIPT -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_AUTOPRESS_A_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_DUMP_FRAMES -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_SAVE_DIR -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_MEM_STATS_INTERVAL_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_PROFILE -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_USER_MARK_AUTO_SEC -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_USER_MARK_MUTE -ErrorAction SilentlyContinue

# Always-on BlackBox crash forensics is active by default in native/platform DLLs (SEH + panic + watchdogs).
$crashSummary = "BlackBox=ON (SEH+minidump+threads -> session logs)"
$env:GTA6_LOG_PSO_COMPILE = "1"

# Periodic 30s GTA6_MEM_STATS is OFF by default in play_gta6.ps1 (Round 20: avoids self-induced 30s
# memory-walk stutter spikes during playtests). Still opt-in via `-MemStats` or pre-set env var.
$memStatsOn = $MemStats -or ($env:GTA6_MEM_STATS -eq "1")
if ($memStatsOn) {
    $env:GTA6_MEM_STATS = "1"
    $memStatsLabel = "GTA6_MEM_STATS=1"
} else {
    Remove-Item Env:GTA6_MEM_STATS -ErrorAction SilentlyContinue
    $memStatsLabel = "GTA6_MEM_STATS=OFF (use -MemStats or env var to enable)"
}

if ($NoStutterDiag) {
    Remove-Item Env:GTA6_STUTTER_LOG -ErrorAction SilentlyContinue
    Remove-Item Env:GTA6_STUTTER_MS -ErrorAction SilentlyContinue
    $diagSummary = "STUTTER=OFF (-NoStutterDiag) + $memStatsLabel + GTA6_LOG_PSO_COMPILE=1 + $crashSummary"
} else {
    $env:GTA6_STUTTER_LOG = "1"
    $env:GTA6_STUTTER_MS  = "50"
    $diagSummary = "GTA6_STUTTER_LOG=1 (>50ms) + $memStatsLabel + GTA6_LOG_PSO_COMPILE=1 + $crashSummary"
}

foreach ($rel in 'temp','saves\xgamesave','captures','playtests') {
    [IO.Directory]::CreateDirectory((Join-Path $env:GTA6_BUILD_DIR $rel)) | Out-Null
}

# Unique per-session directory (never overwrites previous sessions; logs copied here on exit)
$sessionTs = Get-Date -Format "yyyyMMdd_HHmmss"
$sessionBase = Join-Path (Join-Path $env:GTA6_BUILD_DIR 'playtests') "session_${sessionTs}"
$sessionDir = $sessionBase
$suffix = 1
while (Test-Path -LiteralPath $sessionDir) {
    $sessionDir = "${sessionBase}_${suffix}"
    $suffix++
}
[IO.Directory]::CreateDirectory($sessionDir) | Out-Null

if ($NoMark) {
    Remove-Item Env:GTA6_USER_MARK -ErrorAction SilentlyContinue
    Remove-Item Env:GTA6_USER_MARK_DIR -ErrorAction SilentlyContinue
    $markSummary = "OFF (-NoMark)"
} else {
    $env:GTA6_USER_MARK = "1"
    $env:GTA6_USER_MARK_DIR = $sessionDir
    $markSummary = "ON  [Hotkey: F9 -> saves >=15s H.264 clip + lossless PNG + 30s telemetry + teleport -> $sessionDir]"
}

. (Join-Path $PSScriptRoot 'archive_session_crash.ps1')

$oldDir = Get-Location
$code = 0
$gamePid = 0
$exePath = Join-Path $env:GTA6_ASSETS_DIR 'doomsday.exe'
try {
    Set-Location -LiteralPath $env:GTA6_ASSETS_DIR -ErrorAction Stop
    Write-Host "============================================================"
    Write-Host "  doomsday (Split-Memory D3D12)"
    Write-Host "  Mode   : $modeSummary"
    Write-Host "  Safety : 32 GiB Job Object + 250ms RAM/VRAM/DeviceRemoved Breaker"
    Write-Host "  Mark   : $markSummary"
    Write-Host "  Diag   : $diagSummary"
    Write-Host "  Session: $sessionDir"
    Write-Host "  Assets : $env:GTA6_ASSETS_DIR"
    Write-Host "  Saves  : $env:GTA6_BUILD_DIR\saves\"
    Write-Host "  Input  : Xbox Controller (XInput) + Native Raw Input KBM (F9 = Issue Mark)"
    Write-Host "============================================================"
    $p = Start-Process -FilePath $exePath -WorkingDirectory $env:GTA6_ASSETS_DIR -PassThru -ErrorAction Stop
    $gamePid = $p.Id
    $p.WaitForExit()
    $code = $p.ExitCode
    Write-Host ("ExitCode: 0x{0:X8} ({1})" -f ([BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)), $code)
} finally {
    Set-Location -LiteralPath $oldDir.Path

    # Archive complete session logs + crash package (minidump, blackbox_*, env_snapshot-*, *.crash.log)
    # into <sessionDir>\logs\ without ever deleting artifacts from other sessions.
    try {
        $arch = Invoke-Gta6ArchiveSessionArtifacts `
            -BuildDir $env:GTA6_BUILD_DIR `
            -SessionDir $sessionDir `
            -ProcessId $gamePid `
            -ExitCode $code
        $markDirs = @(Get-ChildItem -LiteralPath $sessionDir -Directory -Filter 'mark_*' -ErrorAction SilentlyContinue)
        Write-Host "[play_gta6] Session archived -> $sessionDir (marks=$($markDirs.Count), crash_files=$($arch.MovedFiles.Count), logs=$($arch.LogDir))"
        if ($arch.HasCrash) {
            Write-Host "============================================================" -ForegroundColor Yellow
            Write-Host "  [CRASH ARCHIVED] Crash package saved to: $($arch.LogDir)" -ForegroundColor Yellow
            Write-Host "  Files: $($arch.MovedFiles -join ', ')" -ForegroundColor Yellow
            Write-Host "  Please zip '$sessionDir' (or '$($arch.LogDir)') and send it for diagnosis." -ForegroundColor Yellow
            Write-Host "============================================================" -ForegroundColor Yellow
        }
        if ($markDirs.Count -gt 0) {
            Write-Host "[play_gta6] Generate offline summary: python tools/user_mark/summarize_marks.py `"$sessionDir`""
        }
    } catch {
        Write-Host "[play_gta6] WARN: failed to archive session logs: $_"
    }
}
if ($code -ne 0) { throw "doomsday.exe exited with code $code" }
