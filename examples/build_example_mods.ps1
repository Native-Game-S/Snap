param(
    [string]$OutRoot = ""
)
$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutRoot)) {
    $OutRoot = Join-Path $RepoRoot "build\example_mods"
}

$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
$vcvars = $null
if (Test-Path $vswhere) {
    $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($vsPath) {
        $cand = Join-Path $vsPath "VC\Auxiliary\Build\vcvars64.bat"
        if (Test-Path $cand) { $vcvars = $cand }
    }
}
if (-not $vcvars) {
    throw "Could not locate Visual Studio vcvars64.bat via vswhere.exe"
}

$sdkInclude = Join-Path $RepoRoot "mods_sdk"
$mods = @(
    @{ Id = "mod_hello";      Src = (Join-Path $RepoRoot "examples\mod_hello\mod_hello.c");           Manifest = (Join-Path $RepoRoot "examples\mod_hello\mod.json") },
    @{ Id = "mod_fault_test"; Src = (Join-Path $RepoRoot "examples\mod_fault_test\mod_fault_test.c"); Manifest = (Join-Path $RepoRoot "examples\mod_fault_test\mod.json") }
)

foreach ($m in $mods) {
    $dstDir = Join-Path $OutRoot $m.Id
    New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
    $outDll = Join-Path $dstDir ($m.Id + ".dll")
    $outObj = Join-Path $dstDir ($m.Id + ".obj")
    $cmd = "call `"$vcvars`" >nul && cl.exe /nologo /W4 /O2 /LD /utf-8 /I`"$sdkInclude`" /Fo`"$outObj`" /Fe`"$outDll`" `"$($m.Src)`""
    Write-Host "=== Building $($m.Id).dll ==="
    cmd.exe /c $cmd
    if ($LASTEXITCODE -ne 0) {
        throw "cl.exe failed for $($m.Id) ($LASTEXITCODE)"
    }
    Remove-Item -LiteralPath $outObj -Force -ErrorAction SilentlyContinue
    foreach ($ext in @(".lib", ".exp")) {
        Remove-Item -LiteralPath (Join-Path $dstDir ($m.Id + $ext)) -Force -ErrorAction SilentlyContinue
    }
    Copy-Item -Force $m.Manifest (Join-Path $dstDir "mod.json")
    Write-Host "  -> $outDll"
}
Write-Host "=== Example mods built into $OutRoot ==="
