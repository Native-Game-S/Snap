param(
    [string]$OutRoot = "",
    [string]$GfxPreset = "series_x"
)
$ErrorActionPreference = "Stop"
# Repo root = two levels up from this script (tools/bench -> tools -> <repo>).
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$runner = Join-Path $PSScriptRoot "run_teleport_run.ps1"
$caps = "3.0,15.0,30.0"

# Interim heavy open-world benchmark matrix (replaces legacy wall-facing city_center / indoor living_room
# until Benchmark v2 1A deterministic 30s driving director lands; see docs/native/BENCHMARK_V2_1A_DESIGN.md).
$jobs = @(
    # 1. Downtown Commercial Avenue Night (real playtest 43-47 fps load: traffic headlights, neon palms, peds, local-light volumetrics)
    @{ Name = "downtown_night_ave_prof0";        Preset = "downtown_night_ave";       Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "downtown_night_ave_prof1";        Preset = "downtown_night_ave";       Prof = "1"; Caps = "";    Route = "" },

    # 2. Downtown Commercial Avenue Rainstorm Night (wet reflections + puddles + rain + night local lights)
    @{ Name = "downtown_night_rain_prof0";       Preset = "downtown_night_rain";      Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "downtown_night_rain_prof1";       Preset = "downtown_night_rain";      Prof = "1"; Caps = "";    Route = "" },

    # 3. Bayside Waterfront Dusk/Night (water reflections + warm light sea + lit skyline)
    @{ Name = "bayside_waterfront_dusk_prof0";   Preset = "bayside_waterfront_dusk";  Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "bayside_waterfront_dusk_prof1";   Preset = "bayside_waterfront_dusk";  Prof = "1"; Caps = "";    Route = "" },

    # 4. Peacock Bay Highway Overlook (multi-lane viaduct traffic + dense foliage + downtown skyline)
    @{ Name = "peacock_highway_overlook_prof0";  Preset = "peacock_highway_overlook"; Prof = "0"; Caps = $caps; Route = "" },
    @{ Name = "peacock_highway_overlook_prof1";  Preset = "peacock_highway_overlook"; Prof = "1"; Caps = "";    Route = "" }
)

foreach ($j in $jobs) {
    Write-Host "=================================================================="
    Write-Host ">>> Heavy Benchmark Run: $($j.Name) (preset=$($j.Preset), GfxPreset=$GfxPreset, PROF=$($j.Prof))"
    Write-Host "=================================================================="
    $p = @{
        RunName         = $j.Name
        Teleport        = $j.Preset
        GfxPreset       = $GfxPreset
        PrintPos        = "1"
        ProfAfterSettle = "2.0:32.0"
        ExitAfterSettle = "34.0"
        ProfileOn       = $j.Prof
        MaxSeconds      = 200
    }
    if ($j.Caps -ne "")   { $p["CapAfterSettle"] = $j.Caps }
    if ($j.Route -ne "")  { $p["AutoScript"]     = $j.Route }
    if ($OutRoot -ne "")  { $p["OutRoot"]        = $OutRoot }
    & $runner @p
}
Write-Host "=== ALL HEAVY BENCHMARK RUNS SUCCEEDED ==="
