param(
    [string]$Tag = "stage1b",
    [switch]$RelinkExe,
    [switch]$PeOnly,
    [switch]$DiagArPrio,
    [switch]$VramLedger,
    [switch]$UserMark
)
$ErrorActionPreference = "Stop"
# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $RepoRoot

Set-Content -LiteralPath (Join-Path $RepoRoot "build\WARP_ONLY") -Value "1" -Encoding ASCII

$srcExe = if (Test-Path (Join-Path $RepoRoot "game_scarlett_master.exe.bak")) {
    Join-Path $RepoRoot "game_scarlett_master.exe.bak"
} else {
    Join-Path (Split-Path -Parent $RepoRoot) "ref\xbox_clean_1021_view\game_scarlett_master.exe"
}
if ($PeOnly) {
    Write-Host "=== Building pe_relinker only (release) ==="
    cargo build --release --offline -p pe_relinker
    if ($LASTEXITCODE -ne 0) { throw "cargo build pe_relinker failed ($LASTEXITCODE)" }
    .\target\release\pe_relinker.exe --src $srcExe --dst build\doomsday.exe
    if ($LASTEXITCODE -ne 0) { throw "pe_relinker failed ($LASTEXITCODE)" }
    Copy-Item -Force (Join-Path $RepoRoot "build\doomsday.exe") (Join-Path $RepoRoot "assets\doomsday.exe")
} elseif ($RelinkExe) {
    Write-Host "=== Building gta6_native + gta6_platform + pe_relinker (release) ==="
    cargo build --release --offline -p gta6_native -p gta6_platform -p pe_relinker
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    .\target\release\pe_relinker.exe --src $srcExe --dst build\doomsday.exe
    if ($LASTEXITCODE -ne 0) { throw "pe_relinker failed ($LASTEXITCODE)" }
    Copy-Item -Force (Join-Path $RepoRoot "build\doomsday.exe") (Join-Path $RepoRoot "assets\doomsday.exe")
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.dll") (Join-Path $RepoRoot "assets\doomsday_native.dll")
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.dll") (Join-Path $RepoRoot "build\doomsday_native.dll")
    foreach ($file in @('doomsday_platform.dll', 'doomsday_platform.pdb')) {
        foreach ($dir in @('assets','build')) {
            Copy-Item -Force (Join-Path $RepoRoot "target\release\$file") (Join-Path $RepoRoot "$dir\$file")
        }
    }
    if (Test-Path (Join-Path $RepoRoot "target\release\doomsday_native.pdb")) {
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.pdb") (Join-Path $RepoRoot "assets\doomsday_native.pdb")
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.pdb") (Join-Path $RepoRoot "build\doomsday_native.pdb")
    }
} else {
    Write-Host "=== Building gta6_native + gta6_platform (release) ==="
    cargo build --release --offline -p gta6_native -p gta6_platform
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.dll") (Join-Path $RepoRoot "assets\doomsday_native.dll")
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.dll") (Join-Path $RepoRoot "build\doomsday_native.dll")
    if (Test-Path (Join-Path $RepoRoot "target\release\doomsday_native.pdb")) {
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.pdb") (Join-Path $RepoRoot "assets\doomsday_native.pdb")
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_native.pdb") (Join-Path $RepoRoot "build\doomsday_native.pdb")
    }
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_platform.dll") (Join-Path $RepoRoot "assets\doomsday_platform.dll")
    Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_platform.dll") (Join-Path $RepoRoot "build\doomsday_platform.dll")
    if (Test-Path (Join-Path $RepoRoot "target\release\doomsday_platform.pdb")) {
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_platform.pdb") (Join-Path $RepoRoot "assets\doomsday_platform.pdb")
        Copy-Item -Force (Join-Path $RepoRoot "target\release\doomsday_platform.pdb") (Join-Path $RepoRoot "build\doomsday_platform.pdb")
    }
}
if (Test-Path (Join-Path $RepoRoot "redist\d3d12\D3D12Core.dll")) {
    foreach ($d3dDir in @("assets\d3d12", "build\d3d12")) {
        $dstD3d = Join-Path $RepoRoot $d3dDir
        New-Item -ItemType Directory -Force -Path $dstD3d | Out-Null
        Copy-Item -Force (Join-Path $RepoRoot "redist\d3d12\D3D12Core.dll") (Join-Path $dstD3d "D3D12Core.dll")
    }
}

Write-Host "=== Running 75s WARP Debug+GBV Menu Gate ($Tag, console RT untouched) ==="
$tmpSave = Join-Path $RepoRoot "build\temp\save_warp_${Tag}"
if (Test-Path $tmpSave) { Remove-Item -Recurse -Force $tmpSave }
New-Item -ItemType Directory -Force -Path $tmpSave | Out-Null
Copy-Item -Recurse -Force (Join-Path $RepoRoot "build\saves\xgamesave\*") $tmpSave

Remove-Item Env:GTA6_RAYTRACING -ErrorAction SilentlyContinue
Remove-Item Env:GTA6_RT_BUILD_ONLY -ErrorAction SilentlyContinue
$env:GTA6_ASSETS_DIR   = (Join-Path $RepoRoot "assets")
$env:GTA6_BUILD_DIR    = (Join-Path $RepoRoot "build")
$env:GTA6_SAVE_DIR     = $tmpSave
$env:GTA6_D3D12_DEBUG  = "1"
$env:GTA6_GBV          = "1"
$env:GTA6_MAX_SECONDS  = "75"
$env:GTA6_DISPLAY_MODE = "1920x1080"
if ($DiagArPrio) {
    $env:GTA6_DIAG_AR      = "1"
    $env:GTA6_DIAG_AR_PRIO = "1"
}
if ($VramLedger) {
    $env:GTA6_VRAM_LEDGER     = "1"
    $env:GTA6_VRAM_LEDGER_OUT = (Join-Path $RepoRoot "build")
}
if ($UserMark) {
    $env:GTA6_USER_MARK      = "1"
    $env:GTA6_USER_MARK_DIR  = (Join-Path $RepoRoot "build\temp\warp_mark_${Tag}")
    $env:GTA6_USER_MARK_MUTE = "1"
} else {
    Remove-Item Env:GTA6_USER_MARK -ErrorAction SilentlyContinue
    Remove-Item Env:GTA6_USER_MARK_DIR -ErrorAction SilentlyContinue
    Remove-Item Env:GTA6_USER_MARK_AUTO_SEC -ErrorAction SilentlyContinue
}

. (Join-Path $PSScriptRoot "hidden_desktop.ps1")

$AssetsDir = Join-Path $RepoRoot "assets"
$env:GTA6_ASSETS_DIR = $AssetsDir
$env:GTA6_BUILD_DIR = Join-Path $RepoRoot "build"
$deskLog = Join-Path $RepoRoot "build\gta6_native_warp_${Tag}_75s.desktop.log"
Remove-Item -LiteralPath $deskLog -Force -ErrorAction SilentlyContinue
try {
    Set-Location $AssetsDir
    $p = Start-HiddenDesktopProcess -FilePath (Join-Path $AssetsDir "doomsday.exe") -WorkingDirectory $AssetsDir -LogFile $deskLog
    try {
        $ok = $p.WaitForExit(100000)
        if (-not $ok) {
            $p.Terminate(0xDEAD0700)
            throw "WARP 75s gate did not exit within 100s"
        }
        $rc = $p.ExitCode
        Write-Host ("WARP Gate ExitCode: {0}" -f $rc)
        if ($rc -ne 0) { throw "WARP Gate failed with ExitCode=$rc" }
    } finally {
        $p.Dispose()
    }
} finally {
    Set-Location $RepoRoot
}
$logOut = Join-Path $RepoRoot "build\doomsday_native_warp_${Tag}_75s.log"
Copy-Item -Force (Join-Path $RepoRoot "build\doomsday_native.log") $logOut
Select-String -Path $logOut -Pattern "CSettings_ORIG|ApplySettings|NativeDXR|d3d12_errors|WATCHDOG" | Select-Object -Last 8 | ForEach-Object { Write-Host $_.Line }
