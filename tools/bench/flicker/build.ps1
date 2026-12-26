$ErrorActionPreference = 'Stop'
rustc --edition=2021 -O "$PSScriptRoot/detect.rs" -o build/detect.exe
if ($LASTEXITCODE) {throw 'Detector build failed'}
