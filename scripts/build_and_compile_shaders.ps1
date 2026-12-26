param([Parameter(Mandatory)][string]$Source, [switch]$Deploy)
$ErrorActionPreference = "Stop"
Set-Location -LiteralPath (Split-Path $PSScriptRoot -Parent)
$exe = Join-Path $Source 'game_scarlett_master.exe.bak'
$dxil = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\dxil.dll" | Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (!$dxil) { throw 'Missing SDK dxil.dll' }
Write-Host "=== Building shader_compiler + pe_relinker (release, offline) ==="
cargo build --release --offline -p shader_compiler -p pe_relinker
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

Write-Host 'Running offline PE relinker'
.\target\release\pe_relinker.exe --src $exe --dst build/doomsday.exe
if ($LASTEXITCODE -ne 0) { throw "pe_relinker failed" }

Write-Host "`n=== Running offline DXIL shader compiler + dxil.dll validator ==="
foreach ($wave in 32,64) {
    .\target\release\shader_compiler.exe --shaders-rpf (Join-Path $Source 'shaders.rpf') --exe $exe --dxil-dll $dxil.FullName --host-max-wave $wave --threads 6 --failure-report "build/shader_failures$wave.tsv" --out "build/shaders.w$wave.dxil.pak"
    if ($LASTEXITCODE) { throw "wave$wave compilation failed ($LASTEXITCODE)" }
}
if ($Deploy) { Copy-Item -LiteralPath build/shaders.w32.dxil.pak,build/shaders.w64.dxil.pak,build/doomsday.exe -Destination assets -Force }
