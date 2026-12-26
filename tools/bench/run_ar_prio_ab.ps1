param(
    [Parameter(Mandatory=$true)][int]$Block,
    [string]$OutRoot = ""
)
$ErrorActionPreference = "Stop"
# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$runner = Join-Path $PSScriptRoot "run_teleport_run.ps1"

# One AR residency-priority A/B pair = one baseline run + one priority run, same preset/params.
function Invoke-AbRun([string]$name, [string]$prio) {
    $p = @{
        RunName         = $name
        Teleport        = "living_room"
        PrintPos        = "1"
        ProfileOn       = "0"
        ProfAfterSettle = "2.0:30.0"
        ExitAfterSettle = "34.2"
        MaxSeconds      = 200
        DiagAr          = "1"
    }
    if ($prio -eq "1") { $p["DiagArPrio"] = "1" }
    if ($OutRoot -ne "") { $p["OutRoot"] = $OutRoot }
    try {
        & $runner @p
    } catch {
        Write-Host "=== ABORT: $name FAILED: $_ ==="
        exit 1
    }
}

for ($pair = 1; $pair -le 5; $pair++) {
    $baseName = "ab${Block}_${pair}_base"
    $prioName = "ab${Block}${pair}_prio"
    Write-Host "=================================================================="
    Write-Host ">>> AR priority A/B: block $Block, pair $pair/5 (base=$baseName, prio=$prioName)"
    Write-Host "=================================================================="
    # Pairs 2 and 4 run the priority side first so both groups see similar conditions.
    if ($pair -eq 2 -or $pair -eq 4) {
        Invoke-AbRun $prioName "1"
        Invoke-AbRun $baseName "0"
    } else {
        Invoke-AbRun $baseName "0"
        Invoke-AbRun $prioName "1"
    }
}
Write-Host "=== ALL 10 AR PRIORITY A/B RUNS SUCCEEDED (block $Block) ==="
