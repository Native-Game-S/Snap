param(
    [int]$StartGm = 1,
    [string]$AllowedFaultModule = "amdxc64.dll",
    [string]$AllowedFaultOffset = "+0xe8f875",
    [string]$AllowedShaderFamily = "PS_DeferredPedTexturedNC",
    [string]$PrewarmExe = (Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) "target\release\pso_prewarm.exe"),
    [string]$HealthExe  = "<repo>\target\release\gpu_healthcheck.exe",
    [string]$Manifest   = "<repo>\build\gfx_pso_manifest.tsv",
    [string]$Cache      = "<repo>\build\pso_cache_v3.bin",
    [string]$WorkerLog  = "<repo>\build\pso_prewarm_scan_worker.log",
    [string]$ReproLog   = "<repo>\build\pso_prewarm_scan_repro.log",
    [string]$OutTsv     = "<repo>\build\pso_crash_census.tsv"
)

$ErrorActionPreference = "Stop"
. "<repo>\tools\bench\hidden_desktop.ps1"

function Get-ShaderFamily([string]$ShadersText) {
    if ($ShadersText -match 'cad3ecfdcdcf2a7d') {
        return "LKI02_BreakableGlass(cad3ecfdcdcf2a7d)"
    }
    if ($ShadersText -match 'PS:[0-9a-fA-F]{32}\(([^)]+)\)') {
        $sym = $Matches[1] -replace '^[^:]+:', ''
        return ($sym -replace '_[0-9a-fA-F]{8}_Wrapped$', '')
    }
    if ($ShadersText -match '(?:VS|MS):[0-9a-fA-F]{32}\(([^)]+)\)') {
        $sym = $Matches[1] -replace '^[^:]+:', ''
        return "NO_PS:" + ($sym -replace '_[0-9a-fA-F]{8}_Wrapped$', '')
    }
    return "UNKNOWN_FAMILY"
}

if (-not (Test-Path "<repo>\build\WARP_ONLY")) {
    throw "FATAL: <repo>\build\WARP_ONLY must remain present during offline crash census!"
}

$hcCode = Invoke-HiddenDesktopCommand -FilePath $HealthExe -ArgumentList @("100") -WorkingDirectory "<repo>" -TimeoutMs 15000 -CaptureOutput -NoWindow
if ($hcCode -ne 0) {
    throw "FATAL: gpu_healthcheck.exe failed ($hcCode)"
}

$totalGm = (Get-Content -Encoding UTF8 $Manifest | Where-Object { $_.Trim() -ne "" -and -not $_.Trim().StartsWith("#") }).Count
Write-Host "=== Starting Diagnostic Graphics/Mesh PSO Crash Census: StartGm=$StartGm TotalGm=$totalGm Gate=(stop on fault != ${AllowedFaultModule}${AllowedFaultOffset} OR family != ${AllowedShaderFamily}) ==="

"# gm_idx`tpso_key`tkind`texit_code_hex`tfault_module`tfault_offset`tshader_family`tsingle_repro`tshaders" | Set-Content -Encoding UTF8 $OutTsv

$curGm = $StartGm
$crashCount = 0
$groupCounts = @{}
$t0 = Get-Date

while ($curGm -le $totalGm) {
    $attemptStart = (Get-Date).AddSeconds(-1)
    Write-Host "--- Worker launch: --skip-cs --start-gm $curGm ---"
    $code = Invoke-HiddenDesktopCommand -FilePath $PrewarmExe -ArgumentList @("--skip-cs", "--start-gm", "$curGm", "--manifest", $Manifest, "--cache", $Cache, "--log", $WorkerLog) -WorkingDirectory "<repo>" -CaptureOutput -NoWindow
    if ($code -eq 0) {
        Write-Host "=== Worker reached end of manifest ($totalGm/$totalGm) cleanly! ==="
        break
    }

    $u32 = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)
    $hexCode = ("0x{0:X8}" -f $u32)

    $lastComp = $null
    if (Test-Path $WorkerLog) {
        $compLines = Select-String -Path $WorkerLog -Pattern '^\[GM\s+(\d+)/(\d+)\]\s+COMPILING\s+kind=(\S+)\s+pso=P([0-9a-fA-F]{32})\s+.*shaders=\[(.*)\]$'
        if ($compLines) {
            $lastComp = $compLines[-1]
        }
    }
    if (-not $lastComp) {
        throw "Worker exited with $hexCode ($code) from --start-gm $curGm, but no [GM idx/total] COMPILING line found in $WorkerLog!"
    }

    $m = $lastComp.Matches[0]
    $crashIdx = [int]$m.Groups[1].Value
    $kind     = $m.Groups[3].Value
    $psoKey   = $m.Groups[4].Value.ToLowerInvariant()
    $shaders  = $m.Groups[5].Value
    $family   = Get-ShaderFamily $shaders

    Start-Sleep -Milliseconds 1200
    $faultMod = "unknown"
    $faultOff = "unknown"
    $evs = Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000; StartTime=$attemptStart} -ErrorAction SilentlyContinue
    if ($evs) {
        foreach ($ev in $evs) {
            if ($ev.Properties.Count -ge 8 -and ("$($ev.Properties[0].Value)" -ieq "doomsday.exe" -or "$($ev.Properties[0].Value)" -ieq "pso_prewarm.exe")) {
                $faultMod = "$($ev.Properties[3].Value)"
                $rawOff   = "$($ev.Properties[7].Value)".TrimStart('0').ToLowerInvariant()
                if ($rawOff -eq "") { $rawOff = "0" }
                $faultOff = "+0x$rawOff"
                break
            }
        }
    }

    $tmpReproCache = "<repo>\build\pso_repro_tmp.bin"
    Remove-Item -Force $tmpReproCache -ErrorAction SilentlyContinue
    $reproCode = Invoke-HiddenDesktopCommand -FilePath $PrewarmExe -ArgumentList @("--fresh", "--cache", $tmpReproCache, "--manifest", $Manifest, "--only-pso", $psoKey, "--log", $ReproLog) -WorkingDirectory "<repo>" -NoWindow
    Remove-Item -Force $tmpReproCache -ErrorAction SilentlyContinue
    $reproU32 = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$reproCode), 0)
    $singleRepro = if ($reproCode -ne 0) { ("YES(0x{0:X8})" -f $reproU32) } else { "NO(0x00000000)" }

    $crashCount += 1
    $gKey = "${faultMod}${faultOff} | ${family}"
    if ($groupCounts.ContainsKey($gKey)) {
        $groupCounts[$gKey] += 1
    } else {
        $groupCounts[$gKey] = 1
    }

    $row = "$crashIdx`tP$psoKey`t$kind`t$hexCode`t$faultMod`t$faultOff`t$family`t$singleRepro`t$shaders"
    Add-Content -Encoding UTF8 -Path $OutTsv -Value $row
    Write-Host ">>> CRASH #$crashCount at [GM $crashIdx/$totalGm]: pso=P$psoKey kind=$kind exit=$hexCode fault=${faultMod}${faultOff} family=$family single_repro=$singleRepro shaders=[$shaders]"

    $sameFault  = ($faultMod -ieq $AllowedFaultModule) -and ($faultOff -ieq $AllowedFaultOffset)
    $sameFamily = ($family -eq $AllowedShaderFamily)
    if (-not ($sameFault -and $sameFamily)) {
        Write-Host "=== STOP GATE: Encountered NEW fault (${faultMod}${faultOff}, allowed ${AllowedFaultModule}${AllowedFaultOffset}) or NEW shader family ('${family}', allowed '${AllowedShaderFamily}')! Stopping census immediately. ==="
        Write-Host "--- Crash Groups So Far ---"
        foreach ($kv in $groupCounts.GetEnumerator()) {
            Write-Host ("  {0,4}  {1}" -f $kv.Value, $kv.Key)
        }
        $null = Invoke-HiddenDesktopCommand -FilePath $HealthExe -ArgumentList @("100") -WorkingDirectory "<repo>" -TimeoutMs 15000 -CaptureOutput -NoWindow
        exit 4
    }

    $curGm = $crashIdx + 1
}

$elapsed = ((Get-Date) - $t0).TotalSeconds
Write-Host ("=== Diagnostic Crash Census Finished in {0:F2}s: total_crashes={1} report='{2}' ===" -f $elapsed, $crashCount, $OutTsv)
if ($groupCounts.Count -gt 0) {
    Write-Host "--- Crash Summary by (Offset | Family) ---"
    foreach ($kv in $groupCounts.GetEnumerator()) {
        Write-Host ("  {0,4}  {1}" -f $kv.Value, $kv.Key)
    }
}
Get-Content -Encoding UTF8 $OutTsv
$null = Invoke-HiddenDesktopCommand -FilePath $HealthExe -ArgumentList @("100") -WorkingDirectory "<repo>" -TimeoutMs 15000 -CaptureOutput -NoWindow
exit 0
