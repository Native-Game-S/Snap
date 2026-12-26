param(
    [string]$OutRoot = ""
)
$ErrorActionPreference = "Stop"
# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$runner = Join-Path $PSScriptRoot "run_teleport_run.ps1"
$caps = "1.0,2.5,7.5,12.5,17.5,22.5,27.5,31.5,33.0"
$moveRoute = Join-Path $RepoRoot "tools\routes\city_center_move.txt"

$jobs = @(
    # 1. Living room (living_room preset: PROF=0 x2 + PROF=1 x1 with corrected ExecuteIndirect count)
    @{ Name = "lr_prof0_r1";         Preset = "living_room";      Prof = "0"; Caps = "";    Route = "" },
    @{ Name = "lr_prof0_r2";         Preset = "living_room";      Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "lr_prof1";            Preset = "living_room";      Prof = "1"; Caps = $caps; Route = "" },

    # 2. A1 Standing: keys_stop_corner (30s steady window)
    @{ Name = "keys_prof0_r1";       Preset = "keys_stop_corner"; Prof = "0"; Caps = "";    Route = "" },
    @{ Name = "keys_prof0_r2";       Preset = "keys_stop_corner"; Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "keys_prof1";          Preset = "keys_stop_corner"; Prof = "1"; Caps = $caps; Route = "" },

    # 3. A2 Standing: city_center (30s steady window)
    @{ Name = "city_stand_prof0_r1"; Preset = "city_center";      Prof = "0"; Caps = "";    Route = "" },
    @{ Name = "city_stand_prof0_r2"; Preset = "city_center";      Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "city_stand_prof1";    Preset = "city_center";      Prof = "1"; Caps = $caps; Route = "" },

    # 4. B Moving: city_center + city_center_move.txt (30s street run + 360-deg camera pan)
    @{ Name = "city_move_prof0_r1";  Preset = "city_center";      Prof = "0"; Caps = "";    Route = $moveRoute },
    @{ Name = "city_move_prof0_r2";  Preset = "city_center";      Prof = "0"; Caps = $caps; Route = $moveRoute },
    @{ Name = "city_move_prof1";     Preset = "city_center";      Prof = "1"; Caps = $caps; Route = $moveRoute }
)

foreach ($j in $jobs) {
    Write-Host "=================================================================="
    Write-Host ">>> Benchmark Run: $($j.Name) (preset=$($j.Preset), PROF=$($j.Prof))"
    Write-Host "=================================================================="
    $p = @{
        RunName         = $j.Name
        Teleport        = $j.Preset
        PrintPos        = "1"
        ProfAfterSettle = "2.0:30.0"
        ExitAfterSettle = "34.2"
        ProfileOn       = $j.Prof
        MaxSeconds      = 200
    }
    if ($j.Caps -ne "")   { $p["CapAfterSettle"] = $j.Caps }
    if ($j.Route -ne "")  { $p["AutoScript"]     = $j.Route }
    if ($OutRoot -ne "")  { $p["OutRoot"]        = $OutRoot }
    & $runner @p
}
Write-Host "=== ALL 12 BENCHMARK RUNS SUCCEEDED ==="
