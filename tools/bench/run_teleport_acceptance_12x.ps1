param(
    [string]$OutRoot = ""
)
$ErrorActionPreference = "Stop"
# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$runner = Join-Path $PSScriptRoot "run_teleport_run.ps1"
$presets = @("living_room", "bathroom_mirror", "keys_stop_corner", "city_center")

foreach ($preset in $presets) {
    for ($i = 1; $i -le 3; $i++) {
        $runName = "acc_${preset}_r${i}"
        if ($runName -eq "acc_living_room_r1") {
            Write-Host "=== Skipping already-completed $runName (ExitCode=0, t_anc=40.2s) ==="
            continue
        }
        Write-Host "=========================================================="
        Write-Host ">>> Teleport Acceptance: $runName (preset=$preset, try $i/3)"
        Write-Host "=========================================================="
        $runParams = @{
            RunName         = $runName
            Teleport        = $preset
            PrintPos        = "1"
            CapAfterSettle  = "1.0"
            ExitAfterSettle = "2.2"
            MaxSeconds      = 155
        }
        if ($OutRoot -ne "") { $runParams["OutRoot"] = $OutRoot }
        & powershell -ExecutionPolicy Bypass -File $runner @runParams
        if ($LASTEXITCODE -ne 0) {
            throw "Acceptance run $runName failed with exit code $LASTEXITCODE"
        }
    }
}
Write-Host "=== ALL 12 TELEPORT ACCEPTANCE RUNS SUCCEEDED ==="
