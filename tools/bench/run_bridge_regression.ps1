param(
    [Parameter(Mandatory)][ValidateSet('Shaders','Fresh','Check','Regression')][string]$Stage,
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9_]+$')][string]$Prefix,
    [int]$First = 1
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $root
$out = "build/runs/$Prefix"
New-Item -ItemType Directory -Force -Path $out | Out-Null

function Invoke-Queued([string]$name, [string]$body, [int]$minutes) {
    $log = Join-Path $out "$name.console.txt"
    if ((Test-Path -LiteralPath $log) -or (Test-Path -LiteralPath (Join-Path $out $name))) {
        throw "Existing evidence for $name"
    }
    & powershell -NoProfile -ExecutionPolicy Bypass -File <gpu-queue>/queue.ps1 -Run -Owner native-port `
        -What $name -Minutes $minutes -Command $body | Tee-Object -FilePath $log
    if ($LASTEXITCODE -ne 0) { throw "Queue failed: $name ($LASTEXITCODE)" }
}

if ($Stage -eq 'Shaders') {
    Invoke-Queued "${Prefix}_shaders" @'
& ./scripts/build_and_compile_shaders.ps1
if ($LASTEXITCODE) { throw ('Shader compiler exit {0}' -f $LASTEXITCODE) }
cargo build --release --offline -p pso_prewarm -p gpu_healthcheck
if ($LASTEXITCODE) { throw ('Build failed: {0}' -f $LASTEXITCODE) }
'@ 35
    return
}
if ($Stage -in 'Fresh','Check') {
    $name = '{0}_{1:00}_pso_{2}' -f $Prefix,$First,$Stage.ToLowerInvariant()
    $command = @'
. ./tools/bench/hidden_desktop.ps1
& ./tools/pso_prewarm/manifest.ps1
Write-Host 'PRE gpu_healthcheck 100'
$rc = Invoke-HiddenDesktopCommand -FilePath './target/release/gpu_healthcheck.exe' -ArgumentList @('100') -WorkingDirectory (Get-Location).Path -TimeoutMs 15000 -CaptureOutput -NoWindow
if ($rc -ne 0) { throw ('PRE failed: {0}' -f $rc) }
try {
    $rc = Invoke-HiddenDesktopCommand -FilePath './target/release/pso_prewarm.exe' -ArgumentList @('--MODE', '--manifest', 'build/gfx_pso_offline.tsv', '--log', 'LOGFILE') -WorkingDirectory (Get-Location).Path -CaptureOutput -NoWindow
    if ($rc -ne 0) { throw ('PSO failed: {0}' -f $rc) }
} finally {
    Write-Host 'POST gpu_healthcheck 100'
    $rc = Invoke-HiddenDesktopCommand -FilePath './target/release/gpu_healthcheck.exe' -ArgumentList @('100') -WorkingDirectory (Get-Location).Path -TimeoutMs 15000 -CaptureOutput -NoWindow
    if ($rc -ne 0) { throw ('POST failed: {0}' -f $rc) }
}
'@
    Invoke-Queued $name ($command.Replace('MODE',$Stage.ToLowerInvariant()).Replace('LOGFILE',"$root/$out/$name.log")) 45
    return
}

$city = "-Teleport city_center -AutoScript '$root/tools/routes/city_center_move.txt' -ExitAfterSettle 34 -MaxSeconds 190"
$new = "-NewGame 1 -OutdoorCapSec '49.5,50.5,51,51.5,52' -AnchorExitSec 58 -MaxSeconds 195"
$water = "-Teleport '@seq:lanto_shore;keys_bridge;lanto_underwater;deep_underwater' -CapAfterSettle 1.1 -AnchorExitSec 85 -MaxSeconds 200 -RecordManifest"
$jobs = [ordered]@{
    city1=$city; city2=$city; city3=$city; city_vram="$city -VramLedger 1"; water=$water
    new1="$new -RecordManifest"; new2=$new; new3=$new
}
foreach ($entry in $jobs.GetEnumerator()) {
    $name = '{0}_{1:00}_{2}' -f $Prefix,$First,$entry.Key
    $command = "& '$PSScriptRoot/run_teleport_run.ps1' -RunName $name -OutRoot $out $($entry.Value)"
    Invoke-Queued $name $command 6
    $log = Join-Path $out "$name/doomsday_native.log"
    if (!(Select-String -LiteralPath $log -Pattern 'WORLD_ANCHOR: first 3D frame' -Quiet) -or
        (Select-String -LiteralPath $log -Pattern 'd3d12_errors=[1-9]|WATCHDOG TRIPPED|DeviceRemoved|PANIC' -CaseSensitive -Quiet)) {
        throw "Review $log before continuing"
    }
    $First++
}
