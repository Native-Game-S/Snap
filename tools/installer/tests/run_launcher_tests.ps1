<#
.SYNOPSIS
Repeatable offline isolated verification & regression test runner for GTA VI PC Launcher
(tools/installer/Program.cs + rpf9_cooker + bink_cooker).

.DESCRIPTION
Builds rpf9_cooker, bink_cooker, SnapLauncher.exe, and tools/installer/tests/LauncherRegressionTests.cs
into an isolated batch directory (never modifying assets/, build/dist/, or prior run evidence), runs:
  1. cargo build --release --offline --locked (-p rpf9_cooker -p bink_cooker) with /Brepro
  2. cargo test --release --offline --locked (-p rpf9_cooker -p bink_cooker)
  3. csc.exe /warnaserror+ build of SnapLauncher.exe + zero-machine-path-leak scan
  4. csc.exe /warnaserror+ build & execution of LauncherRegressionTests.exe (Issues 1, 2, 3 + core guardrails)
  5. Hidden-desktop (WinSta0\gta6-bench) execution of real SnapLauncher.exe (--export-logs + overlap/bad-source guards)

Never launches the game, never touches GPU/WARP/prewarm/original disc/assets/E/F drives.
#>
param(
    [string]$BatchDir = ""
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
if ([string]::IsNullOrWhiteSpace($BatchDir)) {
    $stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
    $BatchDir = Join-Path $root "build\runs\r51_step5_exit\$stamp"
}
$targetDir = Join-Path $BatchDir 'target'
$sandbox = Join-Path $BatchDir 'sandbox'
if (Test-Path -LiteralPath $sandbox) { Remove-Item -LiteralPath $sandbox -Recurse -Force }
New-Item -ItemType Directory -Force -Path $BatchDir, $targetDir, $sandbox | Out-Null

$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME=home$([char]31)--remap-path-prefix=$root=source$([char]31)-C$([char]31)link-arg=/Brepro"

function Invoke-Logged([string]$LogName, [scriptblock]$Block) {
    $logPath = Join-Path $BatchDir $LogName
    # Always truncate/overwrite log in pure UTF-8 before invoking so a silent zero-warning exit 0
    # (e.g. csc /nologo) can NEVER leave stale output from any prior failed run on disk.
    $utf8NoBom = New-Object Text.UTF8Encoding($false)
    $sw = New-Object System.IO.StreamWriter($logPath, $false, $utf8NoBom)
    $oldEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    try {
        $sw.WriteLine(("=== {0} ({1}) ===" -f $LogName, (Get-Date -Format 'yyyy-MM-dd HH:mm:ss')))
        & $Block 2>&1 | ForEach-Object {
            $line = $_.ToString()
            $sw.WriteLine($line)
            [Console]::WriteLine($line)
        }
        $rc = $LASTEXITCODE
        $sw.WriteLine(("EXIT_CODE={0}" -f $rc))
    } finally {
        $sw.Dispose()
        $ErrorActionPreference = $oldEap
    }
    if ($rc -ne 0) {
        throw "Step failed ($LogName) with exit code $rc"
    }
    return $rc
}

Write-Output "=== Launcher Regression Verification Batch: $BatchDir ==="
Write-Output "REPO=$root"
Write-Output "HEAD=$(git -C $root rev-parse --short HEAD)"

# 1. Isolated offline Rust release build
Invoke-Logged '01_cargo_build.log' {
    Push-Location $root
    try {
        cargo build --release --offline --locked --target-dir $targetDir -p rpf9_cooker -p bink_cooker -j 4
    } finally { Pop-Location }
} | Out-Null

# 2. Isolated offline Rust unit tests
Invoke-Logged '02_cargo_test.log' {
    Push-Location $root
    try {
        cargo test --release --offline --locked --target-dir $targetDir -p rpf9_cooker -p bink_cooker -- --nocapture
    } finally { Pop-Location }
} | Out-Null

$rpf9Exe = Join-Path $targetDir 'release\rpf9_cooker.exe'
$binkExe = Join-Path $targetDir 'release\bink_cooker.exe'

# 3. Build real SnapLauncher.exe with /warnaserror+ (.NET 4.8 WPF Direction H single-EXE)
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$wpfDir = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\WPF'
if (!(Test-Path -LiteralPath $csc)) { throw "Missing csc.exe: $csc" }
if (!(Test-Path -LiteralPath (Join-Path $wpfDir 'PresentationFramework.dll'))) { throw "Missing WPF assemblies: $wpfDir" }
$pkgStage = Join-Path $sandbox 'pkg_stage'
New-Item -ItemType Directory -Force -Path $pkgStage, (Join-Path $pkgStage 'scripts'), (Join-Path $pkgStage 'tools'), (Join-Path $pkgStage 'assets') | Out-Null
$guiExe = Join-Path $pkgStage 'SnapLauncher.exe'

Invoke-Logged '03_csc_build.log' {
    & $csc /nologo /warnaserror+ /target:winexe /platform:x64 /optimize+ /debug- /utf8output `
        "/win32manifest:$(Join-Path $root 'tools\installer\app.manifest')" `
        "/win32icon:$(Join-Path $root 'tools\installer\snap.ico')" `
        "/resource:$(Join-Path $root 'tools\installer\snap_hand.png'),snap_hand.png" `
        "/resource:$(Join-Path $root 'tools\installer\snap_icon_128.png'),snap_icon_128.png" `
        "/r:$(Join-Path $wpfDir 'PresentationFramework.dll')" `
        "/r:$(Join-Path $wpfDir 'PresentationCore.dll')" `
        "/r:$(Join-Path $wpfDir 'WindowsBase.dll')" `
        /r:System.Xaml.dll `
        /r:System.Windows.Forms.dll /r:System.Drawing.dll `
        /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
        "/out:$guiExe" `
        (Join-Path $root 'tools\installer\Program.cs') `
        (Join-Path $root 'tools\installer\LauncherDirectionH.cs') `
        (Join-Path $root 'tools\installer\SnapDisintegrationFx.cs') `
        (Join-Path $root 'tools\installer\SaveVault.cs') `
        (Join-Path $root 'tools\installer\LauncherStrings.cs') `
        (Join-Path $root 'scripts\portable\NvProfile.cs')
} | Out-Null

# 4. Program hashes + zero-machine-path-leak scan
$scanLog = Join-Path $BatchDir '04_hashes_and_zero_leak.log'
$scanLines = New-Object System.Collections.Generic.List[string]
$leaks = 0
$targets = @($rpf9Exe, $binkExe, $guiExe)
foreach ($f in $targets) {
    $bytes = [IO.File]::ReadAllBytes($f)
    $hash = (Get-FileHash -LiteralPath $f -Algorithm SHA256).Hash
    $ascii = [Text.Encoding]::ASCII.GetString($bytes).Replace("`0", '')
    $utf16 = [Text.Encoding]::Unicode.GetString($bytes)
    $found = $null
    foreach ($pat in @($root, $HOME, $env:USERNAME, '<workspace-root>', '<local-assets>', 'C:\Users\', 'C:\Python')) {
        if ($ascii.IndexOf($pat, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
            $utf16.IndexOf($pat, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            $found = $pat
            break
        }
    }
    if ($null -ne $found) {
        $leaks++
        $scanLines.Add("LEAK file=$([IO.Path]::GetFileName($f)) pat='$found' size=$($bytes.Length) sha256=$hash")
    } else {
        $scanLines.Add("CLEAN file=$([IO.Path]::GetFileName($f)) size=$($bytes.Length) sha256=$hash")
    }
}
$scanLines.Add("ZERO_LEAK_SCAN_SUMMARY checked=$($targets.Count) leaks=$leaks")
[IO.File]::WriteAllLines($scanLog, $scanLines, (New-Object Text.UTF8Encoding($false)))
$scanLines | Out-Host
if ($leaks -ne 0) { throw "Machine path leak detected ($leaks)" }

# 5. Build & run committed LauncherRegressionTests.cs against real Program.cs + LauncherDirectionH.cs + real rpf9_cooker.exe
$regExe = Join-Path $sandbox 'LauncherRegressionTests.exe'
Invoke-Logged '05_regression_build.log' {
    & $csc /nologo /warnaserror+ /target:exe /platform:x64 /optimize+ /utf8output `
        /main:GTA6Launcher.LauncherRegressionTests `
        "/resource:$(Join-Path $root 'tools\installer\snap_hand.png'),snap_hand.png" `
        "/resource:$(Join-Path $root 'tools\installer\snap_icon_128.png'),snap_icon_128.png" `
        "/r:$(Join-Path $wpfDir 'PresentationFramework.dll')" `
        "/r:$(Join-Path $wpfDir 'PresentationCore.dll')" `
        "/r:$(Join-Path $wpfDir 'WindowsBase.dll')" `
        /r:System.Xaml.dll `
        /r:System.Windows.Forms.dll /r:System.Drawing.dll `
        /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
        "/out:$regExe" `
        (Join-Path $root 'tools\installer\tests\LauncherRegressionTests.cs') `
        (Join-Path $root 'tools\installer\Program.cs') `
        (Join-Path $root 'tools\installer\LauncherDirectionH.cs') `
        (Join-Path $root 'tools\installer\SnapDisintegrationFx.cs') `
        (Join-Path $root 'tools\installer\SaveVault.cs') `
        (Join-Path $root 'tools\installer\LauncherStrings.cs') `
        (Join-Path $root 'scripts\portable\NvProfile.cs')
} | Out-Null

$regWork = Join-Path $sandbox 'reg_work'
New-Item -ItemType Directory -Force -Path $regWork | Out-Null
Invoke-Logged '06_regression_run.log' {
    & $regExe --rpf9-cooker $rpf9Exe --inputs-csv (Join-Path $root 'scripts\portable\inputs.csv') --work-dir $regWork
} | Out-Null

# 6. Smoke-test real SnapLauncher.exe on hidden desktop WinSta0\gta6-bench (zero GPU / no adapter_probe.exe)
Copy-Item -LiteralPath (Join-Path $root 'scripts\portable\inputs.csv') -Destination (Join-Path $pkgStage 'scripts\inputs.csv') -Force
Set-Content -LiteralPath (Join-Path $pkgStage 'version.txt') -Value 'r49test' -Encoding ASCII

. (Join-Path $root 'tools\bench\hidden_desktop.ps1')
$hdLog = Join-Path $BatchDir 'hidden_desktop.log'
if (Test-Path -LiteralPath $hdLog) { Remove-Item -LiteralPath $hdLog -Force }
$exeTestLog = Join-Path $BatchDir '07_launcher_exe_hidden_desktop.log'
$exeLines = New-Object System.Collections.Generic.List[string]

$fakeBuild = Join-Path $sandbox 'fake_build'
New-Item -ItemType Directory -Force -Path $fakeBuild | Out-Null
Set-Content -LiteralPath (Join-Path $fakeBuild 'launcher.log') -Value 'r49 launcher log' -Encoding UTF8
$zipOut = Join-Path $sandbox 'feedback_r49.zip'
$rc1 = Invoke-HiddenDesktopCommand -FilePath $guiExe -ArgumentList @('--export-logs', $zipOut, $fakeBuild) -WorkingDirectory $pkgStage -TimeoutMs 30000 -CaptureOutput -NoWindow -LogFile $hdLog -OutputFile (Join-Path $BatchDir '07a_export_logs.log')
if ($rc1 -ne 0 -or !(Test-Path -LiteralPath $zipOut)) { throw "export-logs failed rc=$rc1" }
$exeLines.Add("PASS hidden_desktop --export-logs rc=$rc1 zip_exists=True")

$badSrc = Join-Path $sandbox 'bad_src'
New-Item -ItemType Directory -Force -Path $badSrc | Out-Null
$rc2 = Invoke-HiddenDesktopCommand -FilePath $guiExe -ArgumentList @('--source', $badSrc, '--output', $badSrc, '--auto-convert', '--auto-exit') -WorkingDirectory $pkgStage -TimeoutMs 30000 -CaptureOutput -NoWindow -LogFile $hdLog -OutputFile (Join-Path $BatchDir '07b_overlap_guard.log')
if ($rc2 -ne 1) { throw "overlap should have exited cleanly with rc=1, got rc=$rc2" }
$exeLines.Add("PASS hidden_desktop overlap_rejected rc=$rc2")

$prevOut = Join-Path $sandbox 'never_created_preview_out'
if (Test-Path -LiteralPath $prevOut) { Remove-Item -LiteralPath $prevOut -Recurse -Force }
$prevLog = Join-Path $BatchDir '07c_space_preview_zero_write.log'
$rc3 = Invoke-HiddenDesktopCommand -FilePath $guiExe -ArgumentList @('--space-preview', '--source', $badSrc, '--output', $prevOut, '--space-saving', '--scenario', 'update') -WorkingDirectory $pkgStage -TimeoutMs 30000 -CaptureOutput -NoWindow -LogFile $hdLog -OutputFile $prevLog
if (($rc3 -ne 0 -and $rc3 -ne 2) -or (Test-Path -LiteralPath $prevOut)) { throw "space-preview failed or wrote to output dir rc=$rc3 exists=$(Test-Path -LiteralPath $prevOut)" }
$prevText = Get-Content -LiteralPath $prevLog -Raw
if ($prevText -notmatch 'PreviewDiskWrites\s*:\s*0 bytes') { throw "space-preview missing zero-write banner" }
$exeLines.Add("PASS hidden_desktop --space-preview zero_write rc=$rc3 out_exists=False")

$prevRoOut = Join-Path $sandbox 'never_created_ro_preview_out'
if (Test-Path -LiteralPath $prevRoOut) { Remove-Item -LiteralPath $prevRoOut -Recurse -Force }
$prevRoLog = Join-Path $BatchDir '07d_space_preview_ro_reuse_zero_write.log'
$rc4 = Invoke-HiddenDesktopCommand -FilePath $guiExe -ArgumentList @('--space-preview', '--source', $badSrc, '--output', $prevRoOut, '--ro-reuse', '--scenario', 'fresh') -WorkingDirectory $pkgStage -TimeoutMs 30000 -CaptureOutput -NoWindow -LogFile $hdLog -OutputFile $prevRoLog
if (($rc4 -ne 0 -and $rc4 -ne 2) -or (Test-Path -LiteralPath $prevRoOut)) { throw "space-preview --ro-reuse failed or wrote to output dir rc=$rc4 exists=$(Test-Path -LiteralPath $prevRoOut)" }
$prevRoText = Get-Content -LiteralPath $prevRoLog -Raw
if ($prevRoText -notmatch 'PreviewDiskWrites\s*:\s*0 bytes' -or $prevRoText -notmatch 'PERMANENT IN-PLACE READ-ONLY' -or $prevRoText -notmatch 'Option 1 \(Default Independent\)' -or $prevRoText -notmatch 'Option 2 \(Candidate Opt-In NTFS RO Reuse\)') {
    throw "space-preview --ro-reuse missing required 2-option permanent-source fields"
}
$exeLines.Add("PASS hidden_desktop --space-preview --ro-reuse zero_write rc=$rc4 out_exists=False")

$hdVerified = @((Get-Content -LiteralPath $hdLog) | Where-Object { $_ -match "desktop='WinSta0\\gta6-bench'" -and $_ -match "verified=HDESK\+PEB" }).Count
if ($hdVerified -lt 4) { throw "Hidden desktop verification failed ($hdVerified/4)" }
$exeLines.Add("HIDDEN_DESKTOP_VERIFIED=$hdVerified/4")
[IO.File]::WriteAllLines($exeTestLog, $exeLines, (New-Object Text.UTF8Encoding($false)))
$exeLines | Out-Host

Write-Output "=== ALL LAUNCHER REGRESSION CHECKS PASSED ($BatchDir) ==="
