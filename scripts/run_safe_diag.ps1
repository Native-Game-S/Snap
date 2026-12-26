param(
    [ValidateSet("warp", "gpu")]
    [string]$Adapter = "warp",
    [int]$Seconds = 45,
    [string]$DebugLayer = "1",
    [string]$Gbv = "0",
    [string]$SerializeCompute = "1",
    [string]$DiagShaders = "1",
    [string]$SafeIndirect = "1",
    [string]$WatchdogMs = "",
    [string]$AutoScript = "",
    [string]$DumpFrames = "",
    [string]$CharDiag = "0",
    [string]$CharDumpSec = ""
)

$ErrorActionPreference = "Continue"

# Hard overnight safety cap on real GPU: <= 120 seconds, Debug Layer + GBV forced ON, DRED forced OFF.
if ($Adapter -eq "gpu") {
    if ($Seconds -gt 120) { $Seconds = 120 }
    if ($DebugLayer -ne "1") { $DebugLayer = "1" }
    if ($Gbv -ne "1") { $Gbv = "1" }
    if ($WatchdogMs -eq "") { $WatchdogMs = "1000" }
} else {
    if ($WatchdogMs -eq "") { $WatchdogMs = "0" }
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$AssetsDir = Join-Path $RepoRoot "assets"
$BuildDir  = Join-Path $RepoRoot "build"
$env:GTA6_ASSETS_DIR = $AssetsDir
$env:GTA6_BUILD_DIR  = $BuildDir
$env:GTA6_ADAPTER    = $Adapter
$env:GTA6_WARP       = if ($Adapter -eq "warp") { "1" } else { "0" }
$env:GTA6_D3D12_DEBUG = $DebugLayer
$env:GTA6_GBV         = $Gbv
$env:GTA6_DRED        = "0"
$env:GTA6_DIAG_SERIALIZE_COMPUTE = $SerializeCompute
$env:GTA6_DIAG_SHADERS           = $DiagShaders
$env:GTA6_DIAG_SAFE_INDIRECT     = $SafeIndirect
$env:GTA6_GPU_WATCHDOG_MS        = $WatchdogMs
$env:GTA6_MAX_SECONDS            = "$Seconds"
$env:GTA6_DISPLAY_MODE           = "1920x1080"
$env:GTA6_REAL_BVH               = "0"

if ($AutoScript -ne "") { $env:GTA6_AUTO_SCRIPT = $AutoScript } else { Remove-Item Env:GTA6_AUTO_SCRIPT -ErrorAction SilentlyContinue }
if ($DumpFrames -ne "") { $env:GTA6_DUMP_FRAMES = $DumpFrames } else { Remove-Item Env:GTA6_DUMP_FRAMES -ErrorAction SilentlyContinue }
if ($CharDiag -eq "1")  { $env:GTA6_CHAR_DIAG = "1" } else { Remove-Item Env:GTA6_CHAR_DIAG -ErrorAction SilentlyContinue }
if ($CharDumpSec -ne "") { $env:GTA6_CHAR_DUMP_SEC = $CharDumpSec } else { Remove-Item Env:GTA6_CHAR_DUMP_SEC -ErrorAction SilentlyContinue }

New-Item -ItemType Directory -Force -Path (Join-Path $BuildDir "temp") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $BuildDir "saves") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $BuildDir "captures") | Out-Null

. (Join-Path $RepoRoot "tools\bench\hidden_desktop.ps1")

$p = $null
try {
    Set-Location $AssetsDir
    Write-Host "=== Safe-Diag Launch: adapter=$Adapter cap=${Seconds}s debug=$DebugLayer gbv=$Gbv dred=0 wd=${WatchdogMs}ms ser_comp=$SerializeCompute diag_sh=$DiagShaders safe_ei=$SafeIndirect desktop=WinSta0\gta6-bench ==="
    $p = Start-HiddenDesktopProcess -FilePath (Join-Path $AssetsDir "doomsday.exe") -WorkingDirectory $AssetsDir -LogFile (Join-Path $RepoRoot "build\safe_diag.desktop.log")
    $ok = $p.WaitForExit(($Seconds + 15) * 1000)
    if (-not $ok) {
        Write-Host "Process exceeded host cap -> Force terminating"
        $p.Terminate(0xDEAD0700)
    }
    $code = $p.ExitCode
    Write-Host ("ExitCode: 0x{0:X8} ({1})" -f ([BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)), $code)
} finally {
    if ($null -ne $p) { $p.Dispose() }
    Set-Location $RepoRoot
}

Start-Sleep -Seconds 1
$natLog = Join-Path $BuildDir "doomsday_native.log"
if (Test-Path $natLog) {
    Write-Host "=== doomsday_native.log ==="
    Get-Content $natLog -Tail 80
}
$platLog = Join-Path $BuildDir "doomsday.log"
if (Test-Path $platLog) {
    Write-Host "=== doomsday.log (tail 80) ==="
    Get-Content $platLog -Tail 80
}
