# Build in a separate target directory. The allowlist deliberately excludes all cooked data.
param(
    [string]$Version = ""
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location -LiteralPath $root
$p = [Diagnostics.Process]::GetCurrentProcess()
$p.PriorityClass = 'Idle'
if ([Environment]::ProcessorCount -ge 16) { $p.ProcessorAffinity = 0x3f00 }
$env:RAYON_NUM_THREADS = '4'
$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME=home$([char]31)--remap-path-prefix=$root=source$([char]31)-C$([char]31)target-cpu=x86-64-v3$([char]31)-C$([char]31)link-arg=/Brepro"
$rev = git rev-parse --short HEAD
if ($LASTEXITCODE -or (git status --porcelain -- VERSION runtime tools scripts redist Cargo.toml Cargo.lock)) { throw 'Commit package inputs before packaging.' }
if ([string]::IsNullOrWhiteSpace($Version)) {
    $verFile = Join-Path $root 'VERSION'
    if (!(Test-Path -LiteralPath $verFile)) { throw "Missing release VERSION file: $verFile" }
    $Version = (Get-Content -LiteralPath $verFile -Raw -Encoding UTF8).Trim()
}
if ($Version -notmatch '^\d+\.\d+\.\d+[a-z]?(?:-rc\d+)?$') {
    throw "Invalid semantic version '$Version' (expected X.Y.Z, X.Y.Za, or X.Y.Za-rcN, e.g. 0.1.7a or 0.1.7a-rc1)"
}
cargo build --target-dir build/portable-target --locked --release --workspace -j 4 --message-format short
if ($LASTEXITCODE) { throw 'Cargo build failed' }

$commitUnix = [long](git show -s --format=%ct HEAD)
$commitTime = [DateTimeOffset]::FromUnixTimeSeconds($commitUnix)
$commitSeq = [int](git rev-list --count HEAD)

$dist = Join-Path $root 'build/dist'
$stage = Join-Path $dist ([Guid]::NewGuid().ToString('N'))
foreach ($dir in 'tools','scripts','assets','d3d12') { [IO.Directory]::CreateDirectory((Join-Path $stage $dir)) | Out-Null }

foreach ($name in 'adapter_probe','pe_relinker','pso_prewarm','shader_compiler','shader_src_compiler','rpf9_cooker','bink_cooker') {
    Copy-Item -LiteralPath "build/portable-target/release/$name.exe" -Destination "$stage/tools"
}
# Guard: every shipped tools/*.exe that imports d3d12.dll MUST export D3D12SDKVersion + D3D12SDKPath
# so Windows 10 loads the bundled Agility SDK d3d12\D3D12Core.dll instead of inbox System32\D3D12Core.dll.
foreach ($toolExe in Get-ChildItem -LiteralPath "$stage/tools" -Filter '*.exe') {
    $pe = [IO.File]::ReadAllBytes($toolExe.FullName)
    $peOff = [BitConverter]::ToInt32($pe, 0x3c)
    $nSec = [BitConverter]::ToUInt16($pe, $peOff + 6)
    $optSz = [BitConverter]::ToUInt16($pe, $peOff + 20)
    $ddOff = $peOff + 24 + 112
    $expRva = [BitConverter]::ToUInt32($pe, $ddOff)
    $impRva = [BitConverter]::ToUInt32($pe, $ddOff + 8)
    $secs = @()
    for ($si = 0; $si -lt $nSec; $si++) {
        $so = $peOff + 24 + $optSz + $si * 40
        $vsz = [BitConverter]::ToUInt32($pe, $so + 8)
        $va  = [BitConverter]::ToUInt32($pe, $so + 12)
        $rsz = [BitConverter]::ToUInt32($pe, $so + 16)
        $ra  = [BitConverter]::ToUInt32($pe, $so + 20)
        $secs += ,@($va, [Math]::Max($vsz, $rsz), $ra)
    }
    $r2o = {
        param([uint32]$rva)
        foreach ($s in $secs) {
            if ($rva -ge $s[0] -and $rva -lt ($s[0] + $s[1])) { return [int]($s[2] + ($rva - $s[0])) }
        }
        return -1
    }
    $importsD3d12 = $false
    if ($impRva -ne 0) {
        $io = & $r2o $impRva
        while ($io -ge 0 -and ($io + 20) -le $pe.Length) {
            $nrva = [BitConverter]::ToUInt32($pe, $io + 12)
            if ($nrva -eq 0) { break }
            $no = & $r2o $nrva
            if ($no -ge 0) {
                $ne = [Array]::IndexOf($pe, [byte]0, $no)
                $dllName = [Text.Encoding]::ASCII.GetString($pe, $no, $ne - $no)
                if ($dllName -match '^d3d12\.dll$') { $importsD3d12 = $true; break }
            }
            $io += 20
        }
    }
    if ($importsD3d12) {
        $hasVer = $false; $hasPath = $false
        if ($expRva -ne 0) {
            $eo = & $r2o $expRva
            $numN = [BitConverter]::ToUInt32($pe, $eo + 24)
            $namesRva = [BitConverter]::ToUInt32($pe, $eo + 32)
            $nOff = & $r2o $namesRva
            for ($ei = 0; $ei -lt $numN; $ei++) {
                $er = [BitConverter]::ToUInt32($pe, $nOff + $ei * 4)
                $eso = & $r2o $er
                $ese = [Array]::IndexOf($pe, [byte]0, $eso)
                $en = [Text.Encoding]::ASCII.GetString($pe, $eso, $ese - $eso)
                if ($en -eq 'D3D12SDKVersion') { $hasVer = $true }
                if ($en -eq 'D3D12SDKPath')    { $hasPath = $true }
            }
        }
        if (-not ($hasVer -and $hasPath)) {
            throw "Shipped D3D12 tool '$($toolExe.Name)' is missing Agility SDK exports (D3D12SDKVersion=$hasVer, D3D12SDKPath=$hasPath)!"
        }
    }
}
Copy-Item -LiteralPath build/portable-target/release/xm_c.dll -Destination "$stage/tools"
Copy-Item -LiteralPath "${env:ProgramFiles(x86)}\Windows Kits\10\Redist\D3D\x64\dxil.dll" -Destination "$stage/tools"
Copy-Item -LiteralPath "${env:ProgramFiles(x86)}\Windows Kits\10\Redist\D3D\x64\dxcompiler.dll" -Destination "$stage/tools"
# Clean-room HLSL source shaders (under tools/shaders_src/ so 0.0.1-0.0.19 auto-updaters accept every entry)
# Copy ONLY runtime compilation inputs (manifest.toml + include/ + l1_cs/ + l1_gfx/ + active nv_gbuf/nv_lighting HLSL/HLSLI),
# excluding offline test scripts, fixtures, docs, and local disabled manifests.
$srcShaderDst = Join-Path $stage 'tools/shaders_src'
[IO.Directory]::CreateDirectory($srcShaderDst) | Out-Null
Copy-Item -LiteralPath 'shaders_src/manifest.toml' -Destination "$srcShaderDst/manifest.toml" -Force
foreach ($sub in 'include','l1_cs','l1_gfx') {
    if (Test-Path -LiteralPath "shaders_src/$sub") {
        Copy-Item -LiteralPath "shaders_src/$sub" -Destination "$srcShaderDst/$sub" -Recurse -Force
    }
}
foreach ($sub in 'nv_gbuf','nv_lighting','nv_foliage','nv_cs') {
    if (Test-Path -LiteralPath "shaders_src/$sub") {
        $subDst = Join-Path $srcShaderDst $sub
        [IO.Directory]::CreateDirectory($subDst) | Out-Null
        Get-ChildItem -LiteralPath "shaders_src/$sub" -File | Where-Object { $_.Extension -in @('.hlsl','.hlsli') } | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $subDst $_.Name) -Force
        }
    }
}
Copy-Item -LiteralPath 'THIRD_PARTY_NOTICES.txt' -Destination "$stage/tools/THIRD_PARTY_NOTICES.txt"
Copy-Item -LiteralPath 'tools/shader_compiler/LICENSE' -Destination "$stage/tools/shader_compiler_LICENSE_GPLv3.txt"
Copy-Item -LiteralPath 'tools/shader_compiler/NOTICE' -Destination "$stage/tools/shader_compiler_NOTICE.txt"
Copy-Item -LiteralPath 'redist/d3d12/D3D12Core.dll' -Destination "$stage/d3d12/D3D12Core.dll"
Copy-Item -LiteralPath 'redist/d3d12/LICENSE.txt' -Destination "$stage/d3d12/LICENSE.txt"
foreach ($name in 'snap_native','snap_platform') {
    Copy-Item -LiteralPath "build/portable-target/release/$name.dll" -Destination "$stage/assets"
}
foreach ($ffxDll in 'amd_fidelityfx_loader_dx12.dll','amd_fidelityfx_upscaler_dx12.dll','amd_fidelityfx_framegeneration_dx12.dll','amd_fidelityfx_denoiser_dx12.dll') {
    Copy-Item -LiteralPath "redist/ffx/$ffxDll" -Destination "$stage/assets/$ffxDll"
}
[IO.Directory]::CreateDirectory((Join-Path $stage 'assets/streamline')) | Out-Null
foreach ($slFile in 'sl.interposer.dll','sl.common.dll','sl.dlss.dll','sl.dlss_d.dll','sl.dlss_g.dll','sl.pcl.dll','sl.reflex.dll','nvngx_dlss.dll','nvngx_dlssg.dll','LICENSE_MIT.txt','nvngx_dlss.license.txt','reflex.license.txt','3rd-party-licenses.txt') {
    Copy-Item -LiteralPath "redist/streamline/$slFile" -Destination "$stage/assets/streamline/$slFile"
}
[IO.Directory]::CreateDirectory((Join-Path $stage 'assets/xess')) | Out-Null
foreach ($xeFile in 'libxess.dll','libxess_fg.dll','libxell.dll','LICENSE.txt') {
    Copy-Item -LiteralPath "redist/xess/$xeFile" -Destination "$stage/assets/xess/$xeFile"
}

# Build single-EXE bilingual (ZH/EN) High-DPI GUI installer & launcher (.NET Framework 4.8 WPF Direction H, no console window)
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$wpfDir = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\WPF'
if (!(Test-Path -LiteralPath $csc)) { throw "Missing .NET Framework 4.8 compiler: $csc" }
if (!(Test-Path -LiteralPath (Join-Path $wpfDir 'PresentationFramework.dll'))) { throw "Missing .NET Framework 4.8 WPF assemblies: $wpfDir" }
$guiExe = Join-Path $stage 'SnapLauncher.exe'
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
if ($LASTEXITCODE) { throw 'GUI installer C# build failed' }

# Normalize csc.exe non-deterministic PE TimeDateStamp and CLR MVID for byte-identical reproducible builds
function Normalize-ManagedPe([string]$exePath, [long]$unixSec, [string]$seed) {
    $bytes = [IO.File]::ReadAllBytes($exePath)
    $peOff = [BitConverter]::ToInt32($bytes, 0x3c)
    [BitConverter]::GetBytes([uint32]$unixSec).CopyTo($bytes, $peOff + 8)

    $ascii = [Text.Encoding]::ASCII.GetString($bytes)
    $marker = '<PrivateImplementationDetails>{'
    $idx = $ascii.IndexOf($marker, [StringComparison]::Ordinal)
    if ($idx -ge 0) {
        $guidStr = $ascii.Substring($idx + $marker.Length, 36)
        $oldGuid = [Guid]::Parse($guidStr)
        $sha = [Security.Cryptography.SHA256]::Create()
        try { $hash = $sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($seed)) } finally { $sha.Dispose() }
        $gBytes = New-Object byte[] 16
        [Array]::Copy($hash, 0, $gBytes, 0, 16)
        $newGuid = New-Object Guid (,$gBytes)

        $oldAscii = [Text.Encoding]::ASCII.GetBytes($oldGuid.ToString('D').ToUpperInvariant())
        $newAscii = [Text.Encoding]::ASCII.GetBytes($newGuid.ToString('D').ToUpperInvariant())
        $oldBin = $oldGuid.ToByteArray()
        $newBin = $newGuid.ToByteArray()

        for ($i = 0; $i -le $bytes.Length - $oldAscii.Length; $i++) {
            $match = $true
            for ($j = 0; $j -lt $oldAscii.Length; $j++) {
                if ($bytes[$i + $j] -ne $oldAscii[$j]) { $match = $false; break }
            }
            if ($match) { [Array]::Copy($newAscii, 0, $bytes, $i, $newAscii.Length) }
        }
        for ($i = 0; $i -le $bytes.Length - 16; $i++) {
            $match = $true
            for ($j = 0; $j -lt 16; $j++) {
                if ($bytes[$i + $j] -ne $oldBin[$j]) { $match = $false; break }
            }
            if ($match) { [Array]::Copy($newBin, 0, $bytes, $i, 16) }
        }
    }
    [IO.File]::WriteAllBytes($exePath, $bytes)
}
Normalize-ManagedPe -exePath $guiExe -unixSec $commitUnix -seed "${Version}:${rev}:SnapLauncher"

Copy-Item -LiteralPath 'scripts/portable/使用教程.txt' -Destination "$stage/使用教程.txt"
Copy-Item -LiteralPath 'scripts/portable/inputs.csv' -Destination "$stage/scripts/inputs.csv"
Copy-Item -LiteralPath 'tools/pso_prewarm/gfx_pso_manifest.tsv.gz' -Destination "$stage/scripts/gfx_pso_manifest.tsv.gz"
[IO.File]::WriteAllText("$stage/version.txt", "$Version`n", (New-Object Text.UTF8Encoding($false)))
$metaBody = "seq=$commitSeq`nversion=$Version`ncommit_rev=$rev`ncommit_ts=$commitUnix`n"
[IO.File]::WriteAllText("$stage/scripts/build_meta.txt", $metaBody, (New-Object Text.UTF8Encoding($false)))

# Verify zero game assets, zero cooked outputs, zero machine paths / usernames
$forbiddenExts = @('.rpf','.ttpf','.g6rg','.mp4','.pak','.bin','.dmp')
foreach ($file in Get-ChildItem -LiteralPath $stage -Recurse -File) {
    if ($forbiddenExts -contains $file.Extension.ToLowerInvariant()) {
        throw "Forbidden asset/output file in package: $($file.FullName)"
    }
    $file.LastWriteTimeUtc = $commitTime.UtcDateTime
    $bytes = [IO.File]::ReadAllBytes($file.FullName)
    $textAscii = [Text.Encoding]::ASCII.GetString($bytes).Replace("`0",'')
    $textUtf16 = [Text.Encoding]::Unicode.GetString($bytes)
    foreach ($match in @($root,$HOME,$env:USERNAME,'<workspace-root>','<local-assets>','C:\Users\','C:\Python')) {
        if ($textAscii.IndexOf($match,[StringComparison]::OrdinalIgnoreCase) -ge 0 -or
            $textUtf16.IndexOf($match,[StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Machine path or username '$match' found in $($file.Name)"
        }
    }
}

# Create deterministic sorted ZIP archive
$zip = Join-Path $dist "snap-$Version.zip"
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$tmpZip = "$stage.zip"
if (Test-Path -LiteralPath $tmpZip) { Remove-Item -LiteralPath $tmpZip -Force }
$archive = [IO.Compression.ZipFile]::Open($tmpZip, [IO.Compression.ZipArchiveMode]::Create)
try {
    $allFiles = Get-ChildItem -LiteralPath $stage -Recurse -File | Sort-Object { $_.FullName.Substring($stage.Length + 1).Replace('\','/') }
    foreach ($f in $allFiles) {
        $rel = $f.FullName.Substring($stage.Length + 1).Replace('\','/')
        $entry = $archive.CreateEntry($rel, [IO.Compression.CompressionLevel]::Optimal)
        $entry.LastWriteTime = $commitTime
        $inStream = [IO.File]::OpenRead($f.FullName)
        try {
            $outStream = $entry.Open()
            try { $inStream.CopyTo($outStream) } finally { $outStream.Dispose() }
        } finally { $inStream.Dispose() }
    }
} finally {
    $archive.Dispose()
}
Move-Item -LiteralPath $tmpZip -Destination $zip -Force
Remove-Item -LiteralPath $stage -Recurse -Force
$zipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToUpperInvariant()
$zipName = [IO.Path]::GetFileName($zip)
[IO.File]::WriteAllText("$zip.sha256", "$zipHash  $zipName`n", (New-Object Text.UTF8Encoding($false)))
Get-Item -LiteralPath $zip | Select-Object FullName,Length
Get-FileHash -LiteralPath $zip
