<#
.SYNOPSIS
  Replayable PSO miss collector & manifest merger (`tools/pso_prewarm/collect_misses.ps1`).

.DESCRIPTION
  1. Unpacks `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` -> `build/gfx_pso_offline.tsv`.
  2. Runs `pso_prewarm.exe --collect-misses` on one or more log files / directories
     (e.g. `build/gta6_native.log` from user `Play_GTA6.bat` sessions, or `build/runs/`),
     extracting every `PSO_MANIFEST_ROW` emitted by `GTA6_LOG_PSO_COMPILE=1` (and
     cryptographically recovering any historical `PSO_DONE ... PSO_MANIFEST_MISS` rows via
     128-bit BLAKE3 verification). Optionally runs `--expand-classes` for offline whole-class
     completion.
  3. Merges new rows into `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` via `manifest.ps1 -Capture`,
     unpacks the updated archive to `build/gfx_pso_offline.tsv`, and runs
     `pso_prewarm.exe --audit-manifest` against BOTH `wave64` and `wave32` shader packs.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File tools\pso_prewarm\collect_misses.ps1 -LogPath build\gta6_native.log
  powershell -NoProfile -ExecutionPolicy Bypass -File tools\pso_prewarm\collect_misses.ps1 -LogPath build\runs -ExpandClasses
#>
param(
    [string[]]$LogPath = @("build\doomsday_native.log"),
    [switch]$ExpandClasses,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$manifestPs1 = Join-Path $PSScriptRoot 'manifest.ps1'
$archive = Join-Path $PSScriptRoot 'gfx_pso_manifest.tsv.gz'
$offlineTsv = Join-Path $repoRoot 'build\gfx_pso_offline.tsv'
$deltaTsv = Join-Path $repoRoot 'build\gfx_pso_misses_collected.tsv'
$prewarmExe = Join-Path $repoRoot 'target\release\pso_prewarm.exe'

if (-not (Test-Path $prewarmExe)) {
    throw "pso_prewarm.exe not found at $prewarmExe — build it first with: cargo build --release -p pso_prewarm"
}

Write-Host "=== [1/4] Unpacking $archive -> $offlineTsv ==="
& $manifestPs1 -Archive $archive -Output $offlineTsv

$resolvedLogs = @()
foreach ($p in $LogPath) {
    $full = if ([IO.Path]::IsPathRooted($p)) { $p } else { Join-Path $repoRoot $p }
    if (Test-Path $full) { $resolvedLogs += $full } else { Write-Warning "Log path not found, skipping: $full" }
}
if ($resolvedLogs.Count -eq 0 -and -not $ExpandClasses) {
    throw "No existing log paths provided and -ExpandClasses not set."
}

$pwArgs = @(
    '--wave', '64',
    '--assets-dir', (Join-Path $repoRoot 'assets'),
    '--manifest', $offlineTsv
)
if ($resolvedLogs.Count -gt 0) {
    $pwArgs += '--collect-misses'
    $pwArgs += $resolvedLogs
}
if ($ExpandClasses) {
    $pwArgs += '--expand-classes'
}
if (-not $DryRun) {
    $pwArgs += @('--out-tsv', $deltaTsv)
}

Write-Host "=== [2/4] Collecting verified PSO misses ==="
& $prewarmExe @pwArgs
if ($LASTEXITCODE -ne 0) { throw "pso_prewarm --collect-misses failed ($LASTEXITCODE)" }

if ($DryRun) {
    Write-Host "=== DryRun complete (manifest untouched) ==="
    exit 0
}

$newCount = (@(Get-Content $deltaTsv | Where-Object { $_ -and -not $_.StartsWith('#') })).Count
if ($newCount -eq 0) {
    Write-Host "=== No new PSO rows to merge; manifest is already up to date ==="
    exit 0
}

Write-Host "=== [3/4] Merging $newCount new rows via manifest.ps1 -Capture ==="
& $manifestPs1 -Capture @($offlineTsv, $deltaTsv) -Archive $archive
& $manifestPs1 -Archive $archive -Output $offlineTsv

Write-Host "=== [4/4] Auditing updated manifest against wave64 and wave32 packs ==="
foreach ($w in @(64, 32)) {
    & $prewarmExe --wave $w --audit-manifest --assets-dir (Join-Path $repoRoot 'assets') --manifest $offlineTsv
    if ($LASTEXITCODE -ne 0) { throw "pso_prewarm --audit-manifest --wave $w failed ($LASTEXITCODE)" }
}
Write-Host "=== COLLECT_MISSES COMPLETE (+$newCount unique verified PSOs merged) ==="
