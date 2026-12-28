param([string]$Source, [switch]$VerifyOnly)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$bin = Join-Path $root 'tools'
$build = Join-Path $root 'build'
$assets = Join-Path $root 'assets'
$env:GTA6_BUILD_DIR = $build
$env:GTA6_ASSETS_DIR = $assets
function MakeDir($dir) { [IO.Directory]::CreateDirectory($dir) | Out-Null }
function Tool([string]$name) {
    & (Join-Path $bin "$name.exe") @args
    if ($LASTEXITCODE -ne 0) { throw "$name failed ($LASTEXITCODE)" }
}
function Verify($path, $entry) {
    if (![IO.File]::Exists($path)) { throw "Missing input: $($entry.path)" }
    $file = Get-Item -LiteralPath $path
    if ($file.Length -ne [long]$entry.bytes) { throw "$($entry.path): expected $($entry.bytes) bytes, found $($file.Length)" }
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.FileStream]::new($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read,4194304)
    try { $actual = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-','') }
    finally { $stream.Dispose(); $sha.Dispose() }
    if ($actual -ne $entry.sha256) { throw "$($entry.path): SHA256 expected $($entry.sha256) got $actual" }
}
MakeDir $build
Start-Transcript -Path (Join-Path $build 'launcher.log') -Force | Out-Null
try {
    $version = Get-Content -LiteralPath (Join-Path $root 'version.txt') -Raw
    Write-Host "doomsday $version"
    Copy-Item -LiteralPath (Join-Path $root 'version.txt') -Destination $build
    if (!$VerifyOnly) {
        $caps = & (Join-Path $bin 'adapter_probe.exe') --launch-check
        foreach ($line in $caps) { Write-Host $line }
        if ($LASTEXITCODE) { throw "Adapter probe failed ($LASTEXITCODE)" }
        $report = $caps -join "`n"
        if ($report -notmatch 'Vendor=(0x[0-9a-f]+), Device=(0x[0-9a-f]+)') { throw 'Missing adapter identity' }
        $adapter = "$($Matches[1]):$($Matches[2])"
        if ($report -notmatch 'driver=([0-9a-f]+) wave=(32|64)') { throw 'Missing driver or wave capability' }
        $driver = $Matches[1]
        $wave = [int]$Matches[2]
    }
    $stamp = Join-Path $build 'converted.txt'
    $manifest = Join-Path $PSScriptRoot 'inputs.csv'
    $install = $version.Trim() + ':' + (Get-FileHash -LiteralPath $manifest).Hash + ":w$wave"
    if ($VerifyOnly -or $Source -or !(Test-Path -LiteralPath $stamp) -or (Get-Content -LiteralPath $stamp -Raw).Trim() -ne $install) {
        if (!$Source) {
            Add-Type -AssemblyName System.Windows.Forms
            $dialog = New-Object Windows.Forms.FolderBrowserDialog
            $dialog.Description = 'Choose the original game directory (version 1.0.2.1)'
            if ($dialog.ShowDialog() -ne 'OK') { throw 'No input folder selected.' }
            $Source = $dialog.SelectedPath
        }
        $src = (Resolve-Path -LiteralPath $Source).Path.TrimEnd('\')
        if (($root+'\').StartsWith($src+'\',[StringComparison]::OrdinalIgnoreCase) -or ($src+'\').StartsWith($root+'\',[StringComparison]::OrdinalIgnoreCase)) { throw 'Choose separate input and installation folders.' }
        $exe = Join-Path $src 'game_scarlett_master.exe.bak'
        if (![IO.File]::Exists($exe)) { $exe = Join-Path $src 'game_scarlett_master.exe' }
        $list = Import-Csv -LiteralPath $manifest
        $index = 0
        foreach ($item in $list) {
            $index++
            Write-Host "SHA256 [$index/$($list.Count)] $($item.path)"
            $file = if ($item.path -eq 'game_scarlett_master.exe.bak') { $exe } else { Join-Path $src $item.path }
            Verify $file $item
        }
        if ($VerifyOnly) { return }
        if (Test-Path -LiteralPath $stamp) { Remove-Item -LiteralPath $stamp }
        MakeDir $assets
        $cook = 'data.rpf','textures.rpf','levels.rpf','pack/core_restofworld/core_restofworld.rpf','pack/story000/story000.rpf','pack/story000_restofworld/story000_restofworld.rpf','pack/shared_minigame000/shared_minigame000.rpf'
        foreach ($rel in $list.path) {
            if ($rel -match '\.(ttpf|dll|bak)$') { continue }
            $dst = Join-Path $assets $rel
            MakeDir (Split-Path $dst -Parent)
            if ($rel -in $cook) { Tool rpf9_cooker --exe $exe cook-file (Join-Path $src $rel) $dst --level 2 }
            else { Copy-Item -LiteralPath (Join-Path $src $rel) -Destination $dst -Force }
        }
        foreach ($rel in $list.path | Where-Object { $_ -like '*.ttpf' }) {
            $dst = Join-Path $assets $rel
            MakeDir (Split-Path $dst -Parent)
            Tool rpf9_cooker --exe $exe cook-ttpf-v2 (Join-Path $src $rel) $dst
        }
        Tool rpf9_cooker --exe $exe build-signature-manifest $assets (Join-Path $assets 'pc_rpf9_signatures.tsv')
        $geom = Join-Path $assets 'pc_rt_geom'
        MakeDir $geom
        foreach ($rel in ($cook + 'packs.rpf') | Where-Object { $_ -ne 'textures.rpf' }) {
            $out = Join-Path $geom ([IO.Path]::ChangeExtension([IO.Path]::GetFileName($rel),'g6rg'))
            Tool rpf9_cooker --exe $exe cook-geom-sidecar (Join-Path $src $rel) --top-key $rel --assets-rpf (Join-Path $assets $rel) --dst $out
        }
        Tool rpf9_cooker --exe $exe build-geom-signature-manifest $geom (Join-Path $assets 'pc_rt_geom_signatures.tsv')
        Tool bink_cooker --exe $exe --movies-rpf (Join-Path $src 'movies.rpf') --bink-dll (Join-Path $src 'Bink2Scarlett.dll') cook --out-dir (Join-Path $assets 'movies_pc') --tmp-dir (Join-Path $build 'tools_tmp')
        Tool pe_relinker --src $exe --dst (Join-Path $assets 'doomsday.exe')
        Tool shader_compiler --shaders-rpf (Join-Path $src 'shaders.rpf') --exe $exe --host-max-wave $wave --dxil-dll (Join-Path $bin 'dxil.dll') --out (Join-Path $assets "shaders.w$wave.dxil.pak")
        Tool pso_prewarm --assets-dir $assets --wave $wave --dump-names --exe $exe --shaders-rpf (Join-Path $src 'shaders.rpf')
        Set-Content -LiteralPath $stamp -Value $install -Encoding ASCII
    }
    if (Test-Path -LiteralPath (Join-Path $env:SystemRoot 'System32\nvapi64.dll')) {
        Add-Type -Path (Join-Path $PSScriptRoot 'NvProfile.cs')
        [NvProfile]::Apply({ param($line) Write-Host $line })
    } else { Write-Host 'NVAPI unavailable: profile not applicable' }
    $keys = Join-Path $build 'gfx_pso_offline.tsv'
    & (Join-Path $PSScriptRoot 'manifest.ps1') -Output $keys
    $cache = Join-Path $build "pso_cache_w${wave}_v5.bin"
    $cacheStamp = "$cache.ready"
    $identity = ($adapter,$driver,$wave,$install,(Get-FileHash -LiteralPath $keys).Hash) -join ':'
    if (!(Test-Path -LiteralPath $cache) -or !(Test-Path -LiteralPath $cacheStamp) -or (Get-Content -LiteralPath $cacheStamp -Raw).Trim() -ne $identity) {
        if (Test-Path -LiteralPath $cacheStamp) { Remove-Item -LiteralPath $cacheStamp }
        Tool pso_prewarm --assets-dir $assets --wave $wave --manifest $keys --cache $cache --log (Join-Path $build 'pso_prewarm.log') --fresh
        Set-Content -LiteralPath $cacheStamp -Value $identity -Encoding ASCII
    } else { Write-Host "PSO cache ready: $identity" }
    $env:GTA6_CRASH_LOG='1'
    $env:GTA6_MINIDUMP='1'
    $env:GTA6_DRED='1'
    $env:GTA6_LOG_PSO_COMPILE='1'
    $env:GTA6_RECORD_PSO_MANIFEST='1'
    & (Join-Path $PSScriptRoot 'play_gta6.ps1')
} catch {
    Write-Host $_.Exception.Message -ForegroundColor Red
    throw
} finally { Stop-Transcript | Out-Null }
