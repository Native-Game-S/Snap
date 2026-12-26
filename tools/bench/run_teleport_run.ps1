param(
    [Parameter(Mandatory=$true)][string]$RunName,
    [string]$Teleport = "",
    [string]$PrintPos = "0",
    [string]$CapAfterSettle = "",
    [string]$OutdoorCapSec = "",
    [string]$ExitAfterSettle = "",
    [string]$AnchorExitSec = "",
    [string]$ProfAfterSettle = "",
    [string]$ProfileOn = "0",
    [switch]$RecordManifest,
    [switch]$PlaytestLogs,
    [string]$AutoScript = "",
    [int]$MaxSeconds = 180,
    [string]$OutRoot = "",
    [string]$DiagAr = "0",
    [string]$DiagArPrio = "0",
    [string]$VramLedger = "0",
    [string]$DiagArTriggerMs = "",
    [string]$DiagArSlowFrameMs = "",
    [string]$DiagRgNoAlias = "0",
    [string]$DiagSerializeCompute = "0",
    [string]$DiagRgSplit = "",
    [string]$DiagRgPoolDump = "0",
    [string]$DiagRgTrace = "0",
    [string]$DiagHang = "0",
    [string]$NewGame = "0",
    [string]$D3D12Debug = "0",
    [string]$RecordFile = "",
    [string]$ReplayFile = "",
    [string]$SaveSource = "",
    [string]$PresentPacer = "",
    [string]$RecordRawMp4 = "",
    [int]$RecordFps = 60,
    [string]$DisplayMode = "2560x1440",
    [string]$Console30Timing = "0",
    [string]$TimingOut = "0",
    [string]$VideoDurSec = "30.0",
    [string]$VideoAnchorStartSec = "",
    [string]$VideoUseBackbuffer = "0",
    [string]$VideoCropOut = "",
    [string]$VideoCropNorm = "",
    [string]$TimingDispatch = "0",
    [string]$MemStats = "0",
    [string]$LogPsoCompile = "1",
    [string]$GpuTelemetry = "0",
    [string]$ProfWindow = "",
    [string]$SyncRing = "0",
    [string]$UserMark = "0",
    [string]$UserMarkDir = "",
    [string]$UserMarkAutoSec = "",
    [string]$UserMarkMute = "1",
    [hashtable]$ExtraEnv = @{},
    [switch]$TestHarness,
    [string]$ExePath = "",
    [string]$FreezeWorld = "",
    [string]$FreezeMode = "",
    [string]$FreezeAfterMs = "",
    [string]$FreezeAllowCam = "",
    [string]$PedDensity = "",
    [string]$VehDensity = "",
    [string]$FixedSeed = "",
    [switch]$Warp
)
$ErrorActionPreference = "Stop"

# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
# Default output root: build/runs/<today yyyyMMdd>. A relative -OutRoot is resolved against the repo root.
if ([string]::IsNullOrWhiteSpace($OutRoot)) {
    $OutRoot = Join-Path $RepoRoot ("build\runs\" + (Get-Date -Format "yyyyMMdd"))
} elseif (-not [System.IO.Path]::IsPathRooted($OutRoot)) {
    $OutRoot = Join-Path $RepoRoot $OutRoot
}

$OutDir = Join-Path $OutRoot $RunName
$CapDir = Join-Path $OutDir "captures"
$LogDst = Join-Path $OutDir "doomsday_native.log"
$PlatLogDst = Join-Path $OutDir "doomsday.log"
$ProfOut = Join-Path $OutDir "profile_report.txt"
$DeskLog = Join-Path $OutDir "hidden_desktop.log"
if (Test-Path $OutDir) { Remove-Item -Recurse -Force $OutDir }
New-Item -ItemType Directory -Force -Path $CapDir | Out-Null

. (Join-Path $PSScriptRoot "hidden_desktop.ps1")

if (-not $Warp) {
    Write-Host "=== [$RunName PRE] gpu_healthcheck 100 ==="
    $preHc = Invoke-HiddenDesktopCommand -FilePath (Join-Path $RepoRoot "target\release\gpu_healthcheck.exe") `
        -ArgumentList @("100") -WorkingDirectory $RepoRoot -TimeoutMs 15000 -CaptureOutput -NoWindow -LogFile $DeskLog `
        -OutputFile (Join-Path $OutDir "healthcheck_pre.txt")
    if ($preHc -ne 0) {
        throw "[$RunName] PRE gpu_healthcheck FAILED ($preHc)"
    }
}

$saveSrcRoot = if (-not [string]::IsNullOrWhiteSpace($SaveSource)) {
    if ([System.IO.Path]::IsPathRooted($SaveSource)) { $SaveSource } else { Join-Path $RepoRoot $SaveSource }
} else {
    Join-Path $RepoRoot "build\saves\xgamesave"
}
$saveDst = Join-Path $RepoRoot "build\temp\save_tp_${RunName}"
if (Test-Path $saveDst) { Remove-Item -Recurse -Force $saveDst }
if ($NewGame -eq "1") {
    New-Item -ItemType Directory -Force -Path $saveDst | Out-Null
    foreach ($keep in @("SettingsProfileSettings", "Player")) {
        $srcItem = Join-Path $saveSrcRoot $keep
        if (Test-Path $srcItem) {
            Copy-Item -Recurse -Force $srcItem (Join-Path $saveDst $keep)
        }
    }
} else {
    Copy-Item -Recurse -Force $saveSrcRoot $saveDst
}

# Resolve Record / Replay paths and auto-read START_TELEPORT from .g6in when -Teleport is omitted.
$resolvedRecFile = ""
if (-not [string]::IsNullOrWhiteSpace($RecordFile)) {
    $resolvedRecFile = if ([System.IO.Path]::IsPathRooted($RecordFile)) { $RecordFile } else { Join-Path $RepoRoot $RecordFile }
}
$resolvedRepFile = ""
$replayPosOut = ""
if (-not [string]::IsNullOrWhiteSpace($ReplayFile)) {
    $resolvedRepFile = if ([System.IO.Path]::IsPathRooted($ReplayFile)) { $ReplayFile } else { Join-Path $RepoRoot $ReplayFile }
    $replayPosOut = Join-Path $OutDir "replay_pos.tsv"
    if ([string]::IsNullOrWhiteSpace($Teleport) -and (Test-Path $resolvedRepFile)) {
        $tpHdr = Select-String -Path $resolvedRepFile -Pattern "^#\s*START_TELEPORT\s+(\S+)" | Select-Object -First 1
        if ($tpHdr -and $tpHdr.Matches[0].Groups[1].Value -ne "none") {
            $Teleport = $tpHdr.Matches[0].Groups[1].Value
            Write-Host "[$RunName] Auto-selected Teleport='$Teleport' from .g6in header"
        }
    }
}

Get-ChildItem Env:GTA6_* -ErrorAction SilentlyContinue | ForEach-Object {
    Remove-Item "Env:$($_.Name)" -ErrorAction SilentlyContinue
}
if ($DiagAr -eq "1") {
    $env:GTA6_DIAG_AR     = "1"
    $env:GTA6_DIAG_AR_OUT = $OutDir
}
if ($DiagArPrio -eq "1") { $env:GTA6_DIAG_AR_PRIO = "1" }
if ($VramLedger -eq "1") {
    $env:GTA6_VRAM_LEDGER     = "1"
    $env:GTA6_VRAM_LEDGER_OUT = $OutDir
}
if ($MemStats -eq "1") {
    $env:GTA6_MEM_STATS = "1"
    $env:GTA6_MEM_STATS_INTERVAL_SEC = "999"
}
if ($LogPsoCompile -eq "1") {
    $env:GTA6_LOG_PSO_COMPILE = "1"
}
if (-not [string]::IsNullOrWhiteSpace($DiagArTriggerMs))   { $env:GTA6_DIAG_AR_TRIGGER_MS = $DiagArTriggerMs }
if (-not [string]::IsNullOrWhiteSpace($DiagArSlowFrameMs)) { $env:GTA6_DIAG_AR_SLOW_FRAME_MS = $DiagArSlowFrameMs }
if ($DiagRgNoAlias -eq "1") { $env:GTA6_DIAG_RG_NO_ALIAS = "1" }
if ($DiagSerializeCompute -eq "1") { $env:GTA6_DIAG_SERIALIZE_COMPUTE = "1" }
if (-not [string]::IsNullOrWhiteSpace($DiagRgSplit)) { $env:GTA6_DIAG_RG_SPLIT = $DiagRgSplit }
if ($DiagRgPoolDump -eq "1") { $env:GTA6_DIAG_RG_POOL = "1" }
if ($DiagRgTrace -eq "1") { $env:GTA6_DIAG_RG_TRACE = "1" }
if ($DiagHang -eq "1") { $env:GTA6_DIAG_HANG = "1" }
if ($SyncRing -eq "1") { $env:GTA6_DIAG_SYNC_RING = "1" }
if ($UserMark -eq "1") {
    $env:GTA6_USER_MARK = "1"
    $env:GTA6_USER_MARK_DIR = if (-not [string]::IsNullOrWhiteSpace($UserMarkDir)) {
        if ([System.IO.Path]::IsPathRooted($UserMarkDir)) { $UserMarkDir } else { Join-Path $RepoRoot $UserMarkDir }
    } else {
        Join-Path $OutDir "user_marks"
    }
    if (-not [string]::IsNullOrWhiteSpace($UserMarkAutoSec)) { $env:GTA6_USER_MARK_AUTO_SEC = $UserMarkAutoSec }
    if ($UserMarkMute -eq "1") { $env:GTA6_USER_MARK_MUTE = "1" }
}
$env:GTA6_ASSETS_DIR          = (Join-Path $RepoRoot "assets")
$env:GTA6_BUILD_DIR           = (Join-Path $RepoRoot "build")
$env:GTA6_SAVE_DIR            = $saveDst
$env:GTA6_CAPTURE_DIR         = $CapDir
$env:GTA6_ADAPTER             = if ($Warp) { "warp" } else { "gpu" }
$env:GTA6_WARP                = if ($Warp) { "1" } else { "0" }
$env:GTA6_D3D12_DEBUG         = if ($D3D12Debug -eq "1") { "1" } else { "0" }
$env:GTA6_GBV                 = "0"
$env:GTA6_DRED                = if ($PlaytestLogs) { '1' } else { '0' }
if ($PlaytestLogs) {
    $env:GTA6_MINIDUMP = '1'
    $env:GTA6_LOG_PSO_COMPILE = '1'
    $env:GTA6_STUTTER_LOG = '1'
}
$env:GTA6_CRASH_LOG           = "1"
$env:GTA6_DISPLAY_MODE        = $DisplayMode
if ($Console30Timing -eq "1") { $env:GTA6_DIAG_CONSOLE30_TIMING = "1" }
$env:GTA6_AUTO_ISOLATE_INPUT  = "1"
$env:GTA6_GPU_WATCHDOG_MS     = "3000"
$env:GTA6_PRESENT_WATCHDOG_MS = "3000"
$env:GTA6_LOADING_WATCHDOG_MS = "15000"
$env:GTA6_MAX_SECONDS         = "$MaxSeconds"

if (-not [string]::IsNullOrWhiteSpace($Teleport))        { $env:GTA6_TELEPORT = $Teleport }
if ($PrintPos -eq "1")                                   { $env:GTA6_PRINT_POS = "1" }
$anyThFlag = $false
if (-not [string]::IsNullOrWhiteSpace($FreezeWorld))     { $env:GTA6_FREEZE_WORLD = $FreezeWorld; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($FreezeMode))      { $env:GTA6_FREEZE_MODE = $FreezeMode; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($FreezeAfterMs))   { $env:GTA6_FREEZE_AFTER_MS = $FreezeAfterMs; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($FreezeAllowCam))  { $env:GTA6_FREEZE_ALLOW_CAM = $FreezeAllowCam; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($PedDensity))      { $env:GTA6_PED_DENSITY = $PedDensity; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($VehDensity))      { $env:GTA6_VEH_DENSITY = $VehDensity; $anyThFlag = $true }
if (-not [string]::IsNullOrWhiteSpace($FixedSeed))       { $env:GTA6_FIXED_SEED = $FixedSeed; $anyThFlag = $true }
if ($anyThFlag -and (-not $TestHarness) -and [string]::IsNullOrWhiteSpace($ExePath)) {
    Write-Warning "[$RunName] Test-harness env flags set without -TestHarness or -ExePath; release doomsday.exe has no test-harness patches!"
}
if (-not [string]::IsNullOrWhiteSpace($resolvedRecFile)) { $env:GTA6_INPUT_RECORD = $resolvedRecFile }
if (-not [string]::IsNullOrWhiteSpace($resolvedRepFile)) {
    $env:GTA6_INPUT_REPLAY = $resolvedRepFile
    $env:GTA6_REPLAY_POS_OUT = $replayPosOut
}
if (-not [string]::IsNullOrWhiteSpace($CapAfterSettle))  { $env:GTA6_CAP_AFTER_SETTLE_SEC = $CapAfterSettle }
if (-not [string]::IsNullOrWhiteSpace($OutdoorCapSec))   { $env:GTA6_OUTDOOR_CAP_SEC = $OutdoorCapSec }
if (-not [string]::IsNullOrWhiteSpace($ExitAfterSettle)) { $env:GTA6_EXIT_AFTER_SETTLE_SEC = $ExitAfterSettle }
if (-not [string]::IsNullOrWhiteSpace($AnchorExitSec))   { $env:GTA6_ANCHOR_EXIT_SEC = $AnchorExitSec }
if (-not [string]::IsNullOrWhiteSpace($ProfAfterSettle)) { $env:GTA6_PROF_AFTER_SETTLE_SEC = $ProfAfterSettle }
if (-not [string]::IsNullOrWhiteSpace($ProfWindow) -and $ProfWindow.Contains(":")) {
    $pw = $ProfWindow.Split(":")
    $env:GTA6_PROF_START_SEC = $pw[0].Trim()
    $env:GTA6_PROF_END_SEC   = $pw[1].Trim()
}
$timingOutPath = Join-Path $OutDir "timing_frames.tsv"
if (-not [string]::IsNullOrWhiteSpace($PresentPacer)) {
    $env:GTA6_DIAG_PRESENT_PACER = $PresentPacer
    $env:GTA6_DIAG_TIMING_OUT    = $timingOutPath
} elseif ($TimingOut -eq "1") {
    $env:GTA6_DIAG_TIMING_OUT    = $timingOutPath
}
if ($TimingDispatch -eq "1") {
    $env:GTA6_DIAG_TIMING_DISPATCH     = "1"
    $env:GTA6_DIAG_TIMING_DISPATCH_OUT = Join-Path $OutDir "timing_dispatch_summary.tsv"
    $env:GTA6_DIAG_TIMING_OUT          = $timingOutPath
}
if (-not [string]::IsNullOrWhiteSpace($RecordRawMp4)) {
    $resolvedRecMp4 = if ([System.IO.Path]::IsPathRooted($RecordRawMp4)) { $RecordRawMp4 } else { Join-Path $RepoRoot $RecordRawMp4 }
    $mp4Dir = Split-Path -Parent $resolvedRecMp4
    if (-not [string]::IsNullOrWhiteSpace($mp4Dir)) { New-Item -ItemType Directory -Force -Path $mp4Dir | Out-Null }
    $env:GTA6_DIAG_VIDEO_OUT     = $resolvedRecMp4
    $env:GTA6_DIAG_VIDEO_DUR_SEC = $VideoDurSec
    if (-not [string]::IsNullOrWhiteSpace($VideoAnchorStartSec)) {
        $env:GTA6_DIAG_VIDEO_ANCHOR_START_SEC = $VideoAnchorStartSec
    }
    if ($VideoUseBackbuffer -eq "1") {
        $env:GTA6_DIAG_VIDEO_USE_BACKBUFFER = "1"
    }
    if (-not [string]::IsNullOrWhiteSpace($VideoCropOut)) {
        $resolvedCrop = if ([System.IO.Path]::IsPathRooted($VideoCropOut)) { $VideoCropOut } else { Join-Path $RepoRoot $VideoCropOut }
        $cropDir = Split-Path -Parent $resolvedCrop
        if (-not [string]::IsNullOrWhiteSpace($cropDir)) { New-Item -ItemType Directory -Force -Path $cropDir | Out-Null }
        $env:GTA6_DIAG_VIDEO_CROP_OUT = $resolvedCrop
        if (-not [string]::IsNullOrWhiteSpace($VideoCropNorm)) {
            $env:GTA6_DIAG_VIDEO_CROP_NORM = $VideoCropNorm
        }
    }
}
$menuBootChords = "12:A:250,15:A:250,18:A:250,21:A:250,24:A:250,27:A:250,30:A:250,33:A:250"
if (-not [string]::IsNullOrWhiteSpace($AutoScript)) {
    if ((Test-Path $AutoScript) -and ($AutoScript.EndsWith(".txt") -or $AutoScript.EndsWith(".route"))) {
        $routeLines = @(Get-Content $AutoScript | ForEach-Object { ($_.Split('#')[0]).Trim() } | Where-Object { $_ -ne "" })
        $env:GTA6_AUTO_SCRIPT = $menuBootChords + "," + ($routeLines -join ",")
    } else {
        $env:GTA6_AUTO_SCRIPT = $menuBootChords + "," + $AutoScript
    }
} else {
    $env:GTA6_AUTO_SCRIPT = $menuBootChords
}

if ($RecordManifest) {
    $env:GTA6_RECORD_PSO_MANIFEST = '1'
    $env:GTA6_PSO_MANIFEST_PATH = Join-Path $OutDir 'gfx_pso_manifest.tsv'
}
if ($ProfileOn -eq "1" -or $ProfileOn -eq "lite") {
    $env:GTA6_PROFILE        = $ProfileOn
    $env:GTA6_PROF_OUT       = $ProfOut
    $env:GTA6_PROF_AUTO_EXIT = "1"
    if (-not [string]::IsNullOrWhiteSpace($AnchorExitSec)) {
        $env:GTA6_PROF_EXIT_SEC = $AnchorExitSec
    }
}

Remove-Item -Force (Join-Path $RepoRoot "build\frame_times_3d.tsv") -ErrorAction SilentlyContinue
Remove-Item -Force (Join-Path $RepoRoot "build\frame_trace.tsv") -ErrorAction SilentlyContinue
# NEVER delete pre-existing `blackbox_*.txt`, `env_snapshot*.txt`, `crash-*.dmp`, or `*.crash.log`:
# those may belong to a user playtest crash waiting to be collected! Each run archives ONLY its own PID's files.

$AssetsDir = Join-Path $RepoRoot "assets"
$env:GTA6_ASSETS_DIR = $AssetsDir
$env:GTA6_BUILD_DIR = Join-Path $RepoRoot "build"
if ($ExtraEnv -and $ExtraEnv.Count -gt 0) {
    foreach ($kv in $ExtraEnv.GetEnumerator()) {
        Set-Item -Path ("Env:" + $kv.Key) -Value ([string]$kv.Value)
    }
}

$exeFile = if (-not [string]::IsNullOrWhiteSpace($ExePath)) {
    if ([System.IO.Path]::IsPathRooted($ExePath)) { $ExePath } else { Join-Path $RepoRoot $ExePath }
} elseif ($TestHarness) {
    $thCanonical = Join-Path $RepoRoot "build\testharness\doomsday.exe"
    if (Test-Path $thCanonical) { $thCanonical } else { Join-Path $AssetsDir "doomsday_testharness.exe" }
} else {
    Join-Path $AssetsDir "doomsday.exe"
}
if (-not (Test-Path $exeFile)) {
    throw "[$RunName] Target EXE not found: $exeFile (for -TestHarness, build with: pe_relinker --test-harness --dst assets/doomsday_testharness.exe)"
}
$exeLeaf = Split-Path -Leaf $exeFile

$code = -1
$postHc = if ($Warp) { 0 } else { -1 }
$runPid = 0
$p = $null
try {
    $warpOnly = Join-Path $RepoRoot "build\WARP_ONLY"
    if ($Warp) {
        Set-Content -LiteralPath $warpOnly -Value "1" -Encoding ASCII
    } elseif (Test-Path $warpOnly) {
        Remove-Item -Force $warpOnly
    }
    Set-Location $AssetsDir
    Write-Host "=== Launching [$RunName] (EXE=$exeLeaf, ADAPTER=$($env:GTA6_ADAPTER), TP='$Teleport', PROF=$ProfileOn, Pacer='$PresentPacer', Max=${MaxSeconds}s, Desktop=WinSta0\gta6-bench) ==="
    $p = Start-HiddenDesktopProcess -FilePath $exeFile -WorkingDirectory $AssetsDir -LogFile $DeskLog
    $runPid = $p.Id
    $monProc = $null
    if ($GpuTelemetry -eq "1") {
        $monScript = Join-Path $RepoRoot "tools\bench\gpu_telemetry_monitor.py"
        $monOut = Join-Path $OutDir "gpu_telemetry.tsv"
        $monProc = Start-Process -FilePath "python" -ArgumentList @($monScript, "--pid", "$($p.Id)", "--out", $monOut, "--interval-ms", "200", "--max-sec", "$($MaxSeconds + 40)") -WindowStyle Hidden -PassThru
    }
    $deadline = (Get-Date).AddSeconds($MaxSeconds + 35)
    while (-not $p.HasExited -and (Get-Date) -lt $deadline) {
        $null = $p.WaitForExit(1500)
    }
    if (-not $p.HasExited) {
        Write-Host "[$RunName] Host timeout -> stopping process"
        $p.Terminate(0xDEAD0700)
    }
    $code = $p.ExitCode
    if ($null -ne $monProc -and -not $monProc.HasExited) {
        $null = $monProc.WaitForExit(3000)
        if (-not $monProc.HasExited) { Stop-Process -Id $monProc.Id -Force -ErrorAction SilentlyContinue }
    }
    $uCode = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)
    Write-Host ("[$RunName] ExitCode: 0x{0:X8} ({1})" -f $uCode, $code)
} finally {
    if ($null -ne $p) { $p.Dispose() }
    Set-Location $RepoRoot
    Set-Content -LiteralPath (Join-Path $RepoRoot "build\WARP_ONLY") -Value "1" -Encoding ASCII
    Remove-Item -Recurse -Force $saveDst -ErrorAction SilentlyContinue
    if (Test-Path (Join-Path $RepoRoot "build\doomsday_native.log")) {
        Copy-Item -Force (Join-Path $RepoRoot "build\doomsday_native.log") $LogDst
    }
    if (Test-Path (Join-Path $RepoRoot "build\doomsday.log")) {
        Copy-Item -Force (Join-Path $RepoRoot "build\doomsday.log") $PlatLogDst
    }
    if (Test-Path (Join-Path $RepoRoot "build\frame_times_3d.tsv")) {
        Copy-Item -Force (Join-Path $RepoRoot "build\frame_times_3d.tsv") (Join-Path $OutDir "frame_times_3d.tsv")
    }
    if (Test-Path (Join-Path $RepoRoot "build\frame_trace.tsv")) {
        Copy-Item -Force (Join-Path $RepoRoot "build\frame_trace.tsv") (Join-Path $OutDir "frame_trace.tsv")
    }
    # Move ONLY this run's PID-tagged BlackBox / minidump / env_snapshot / crash.log files into $OutDir
    # (never delete or touch crash packages belonging to other PIDs / user playtests).
    if ($runPid -gt 0) {
        $bdir = Join-Path $RepoRoot "build"
        foreach ($pat in @("crash-*-$runPid.dmp", "crash-$runPid.dmp", "blackbox_*-$runPid.txt", "env_snapshot*-$runPid.txt")) {
            Get-ChildItem -LiteralPath $bdir -File -Filter $pat -ErrorAction SilentlyContinue | ForEach-Object {
                Move-Item -LiteralPath $_.FullName -Destination (Join-Path $OutDir $_.Name) -Force -ErrorAction SilentlyContinue
            }
        }
        $tdir = Join-Path $bdir "temp"
        if (Test-Path -LiteralPath $tdir) {
            Get-ChildItem -LiteralPath $tdir -File -Filter "*-$runPid.crash.log" -ErrorAction SilentlyContinue | ForEach-Object {
                Move-Item -LiteralPath $_.FullName -Destination (Join-Path $OutDir $_.Name) -Force -ErrorAction SilentlyContinue
            }
        }
    }
    if ($PlaytestLogs -and (Test-Path (Join-Path $RepoRoot 'build\stutter_frame_times.tsv'))) {
        Copy-Item -LiteralPath (Join-Path $RepoRoot 'build\stutter_frame_times.tsv') -Destination $OutDir -Force
    }
    if (-not $Warp) {
        Start-Sleep -Seconds 3
        Write-Host "=== [$RunName POST] gpu_healthcheck 100 ==="
        $postHc = Invoke-HiddenDesktopCommand -FilePath (Join-Path $RepoRoot "target\release\gpu_healthcheck.exe") `
            -ArgumentList @("100") -WorkingDirectory $RepoRoot -TimeoutMs 15000 -CaptureOutput -NoWindow -LogFile $DeskLog `
            -OutputFile (Join-Path $OutDir "healthcheck_post.txt")
    }
}

if (Test-Path $PlatLogDst) {
    Select-String -Path $PlatLogDst -Pattern "SPAWN_DETECT|TELEPORT_|TEST_HARNESS_|PRINT_POS|INPUT_REC|INPUT_REPLAY" | Select-Object -First 45 | ForEach-Object { Write-Host $_.Line }
}
if (Test-Path $LogDst) {
    Select-String -Path $LogDst -Pattern "TELEPORT_STEADY|OUTDOOR_CAP|WORLD_ANCHOR" | Select-Object -First 30 | ForEach-Object { Write-Host $_.Line }
}

if ((-not [string]::IsNullOrWhiteSpace($resolvedRepFile)) -and (Test-Path $replayPosOut)) {
    $refPosPath = $resolvedRepFile + ".pos.tsv"
    if (Test-Path $refPosPath) {
        python -c "
import math, sys
def load_pos(p):
    rows = []
    with open(p) as f:
        f.readline()
        for l in f:
            c = l.strip().split('\t')
            if len(c) >= 6:
                rows.append((float(c[0])/1000.0, float(c[3]), float(c[4]), float(c[5])))
    return rows
def interp_at(rows, t):
    if not rows: return None
    if t <= rows[0][0]: return rows[0][1:]
    if t >= rows[-1][0]: return rows[-1][1:]
    for i in range(len(rows)-1):
        t0, x0, y0, z0 = rows[i]
        t1, x1, y1, z1 = rows[i+1]
        if t0 <= t <= t1:
            a = 0.0 if t1 <= t0 else (t - t0)/(t1 - t0)
            return (x0+(x1-x0)*a, y0+(y1-y0)*a, z0+(z1-z0)*a)
    return rows[-1][1:]
ref = load_pos(sys.argv[1])
rep = load_pos(sys.argv[2])
print(f'REPLAY_DRIFT_SUMMARY (ref_rows={len(ref)} dur={ref[-1][0]:.2f}s | rep_rows={len(rep)} dur={rep[-1][0]:.2f}s):')
for ts in [0.0, 10.0, 30.0, 60.0]:
    if ref and rep and ref[-1][0] >= ts - 0.5 and rep[-1][0] >= ts - 0.5:
        rx, ry, rz = interp_at(ref, ts)
        px, py, pz = interp_at(rep, ts)
        d2 = math.hypot(px - rx, py - ry)
        d3 = math.sqrt((px-rx)**2 + (py-ry)**2 + (pz-rz)**2)
        print(f'  t={ts:4.0f}s: drift_2d={d2:.2f}m drift_3d={d3:.2f}m | ref=({rx:.2f},{ry:.2f},{rz:.2f}) rep=({px:.2f},{py:.2f},{pz:.2f})')
" "$refPosPath" "$replayPosOut" | Out-Host
    }
}

if ($postHc -ne 0) {
    throw "CIRCUIT_BREAKER_OR_HC_FAIL: POST gpu_healthcheck FAILED ($postHc)!"
}
$cbHits = @(Select-String -Path $LogDst -Pattern "DeviceRemoved|0x887A000|0xDEAD6901|0xDEAD6902|WATCHDOG TRIPPED" -ErrorAction SilentlyContinue)
if ($cbHits.Count -gt 0) {
    $triagePath = Join-Path $RunDir "breaker_triage.txt"
    $triageLines = New-Object System.Collections.Generic.List[string]
    $triageLines.Add("=== BREAKER TRIAGE ($RunName, SyncRing=$SyncRing) ===")
    foreach ($h in $cbHits) { $triageLines.Add($h.Line) }
    $ringHits = @(Select-String -Path $LogDst -Pattern "SYNC_RING|QueueFences|Frame #|FRAME_PERF|PSO_CACHE_AUDIT" -ErrorAction SilentlyContinue | Select-Object -Last 25)
    foreach ($rh in $ringHits) { $triageLines.Add($rh.Line) }
    [System.IO.File]::WriteAllLines($triagePath, $triageLines)
    $cbHits | ForEach-Object { Write-Host $_.Line }
    Write-Host "BREAKER_TRIAGE saved -> $triagePath"
    throw "CIRCUIT_BREAKER_TRIPPED in [$RunName]!"
}
if ($code -ne 0) {
    throw ("ABNORMAL_EXIT: [$RunName] exited with code 0x{0:X8} ({1})" -f ([BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)), $code)
}
Write-Host "=== [$RunName] FINISHED CLEANLY ==="
