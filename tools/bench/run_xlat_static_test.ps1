param(
    [string]$Keys = (Join-Path $PSScriptRoot 'xlat_static_keys.txt'),
    [string]$Baseline = (Join-Path $PSScriptRoot 'xlat_static_baseline_w64.tsv'),
    [string]$Actual = '',
    [string]$Rpf = 'assets\shaders.rpf',
    [string]$GameExe = '<xbox-orig-dir>\game_scarlett_master.exe',
    [string]$DxilDll = 'C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxil.dll',
    [int]$Threads = 8,
    [switch]$NoBuild,
    [switch]$Generate
)

$ErrorActionPreference = 'Stop'
$root = (Get-Item -LiteralPath $PSScriptRoot).Parent.Parent.FullName
Set-Location -LiteralPath $root
if (-not $Actual) { $Actual = Join-Path $root 'build\xlat_static_actual_w64.tsv' }
$pak = Join-Path $root 'build\xlat_static_test.pak'
$compiler = Join-Path $root 'target\release\shader_compiler.exe'

if (-not $NoBuild) {
    cargo build --release -p shader_compiler
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$keyCount = @(Get-Content -LiteralPath $Keys -Encoding UTF8 | Where-Object { $t = $_.Trim(); $t.Length -eq 32 -and -not $t.StartsWith('#') }).Count
$sw = [System.Diagnostics.Stopwatch]::StartNew()
& $compiler --shaders-rpf $Rpf --exe $GameExe --out $pak --host-max-wave 64 --threads $Threads `
    --dxil-dll $DxilDll --only-keys-file $Keys --manifest-out $Actual 2>&1 |
    ForEach-Object { $_.ToString() } | Tee-Object -Variable runLog | Out-Host
if ($LASTEXITCODE -ne 0) { Write-Error "shader_compiler failed rc=$LASTEXITCODE"; exit $LASTEXITCODE }
$sw.Stop()

if ($Generate) {
    $dir = Split-Path -Parent $Baseline
    if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    Copy-Item -LiteralPath $Actual -Destination $Baseline -Force
    Write-Output ("GENERATED baseline {0} ({1} keys) in {2:N3}s" -f $Baseline, $keyCount, $sw.Elapsed.TotalSeconds)
    exit 0
}

if (-not (Test-Path -LiteralPath $Baseline)) { Write-Error "missing baseline: $Baseline"; exit 2 }
$exp = [System.IO.File]::ReadAllText($Baseline).Replace("`r`n", "`n")
$got = [System.IO.File]::ReadAllText($Actual).Replace("`r`n", "`n")
if ($exp -ceq $got) {
    $rows = @(Get-Content -LiteralPath $Actual -Encoding UTF8 | Select-Object -Skip 1)
    $total = 0
    foreach ($line in $rows) { $f = $line.Split("`t"); if ($f.Length -ge 7) { $total += [int64]$f[6] } }
    Write-Output ("PASS static shader translation baseline: {0} shaders, {1} DXIL/IR instructions, {2:N3}s, manifest sha256={3}" -f `
        $rows.Count, $total, $sw.Elapsed.TotalSeconds, (Get-FileHash -Algorithm SHA256 -LiteralPath $Actual).Hash.ToLowerInvariant())
    exit 0
}

Write-Output "FAIL static shader translation baseline changed"
$el = @(Get-Content -LiteralPath $Baseline -Encoding UTF8)
$gl = @(Get-Content -LiteralPath $Actual -Encoding UTF8)
for ($i = 0; $i -lt [Math]::Max($el.Count, $gl.Count); $i++) {
    $a = if ($i -lt $el.Count) { $el[$i] } else { '<missing>' }
    $b = if ($i -lt $gl.Count) { $gl[$i] } else { '<missing>' }
    if ($a -cne $b) {
        Write-Output ("first diff at line {0}" -f ($i + 1))
        Write-Output ("  baseline: {0}" -f $a)
        Write-Output ("  actual:   {0}" -f $b)
        break
    }
}
exit 1
