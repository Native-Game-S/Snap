param(
    [string]$DisplayMode = "",
    [string]$Tag = ""
)

$ErrorActionPreference = "Continue"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$AssetsDir = Join-Path $RepoRoot "assets"
$BuildDir = Join-Path $RepoRoot "build"
$OrigSaveDir = Join-Path $BuildDir "saves\xgamesave"
$WarpOnlyFile = Join-Path $BuildDir "WARP_ONLY"

if (Test-Path $WarpOnlyFile) {
    Write-Host "============================================================" -ForegroundColor Yellow
    Write-Host "  [提示] 检测到真卡安全锁: $WarpOnlyFile" -ForegroundColor Yellow
    Write-Host "  请先将它改名为 build\WARP_ONLY.off，再重新双击 Record_Drive_GTA6.bat。" -ForegroundColor Yellow
    Write-Host "  （不改名会按 WARP 软渲染启动，无法在 RX 9070 XT 真卡上录制。）" -ForegroundColor Yellow
    Write-Host "============================================================" -ForegroundColor Yellow
    exit 1
}

if (-not (Test-Path $OrigSaveDir)) {
    Write-Host "[错误] 未找到原始存档目录: $OrigSaveDir" -ForegroundColor Red
    exit 1
}

$ts = Get-Date -Format "yyyyMMdd_HHmmss"
$sessionId = if ([string]::IsNullOrWhiteSpace($Tag)) { "drive_${ts}" } else { "drive_${ts}_${Tag}" }

$SnapDir = Join-Path $BuildDir ("save_snapshots\" + $sessionId)
$TempSaveDir = Join-Path $BuildDir ("temp\save_rec_" + $sessionId)
$RecRoot = Join-Path $BuildDir "recordings"
$RecFile = Join-Path $RecRoot ($sessionId + ".g6in")
$RecPosFile = $RecFile + ".pos.tsv"
$LogBundleDir = Join-Path $RecRoot ($sessionId + "_logs")

New-Item -ItemType Directory -Force -Path $RecRoot | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $BuildDir "save_snapshots") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $BuildDir "temp") | Out-Null
New-Item -ItemType Directory -Force -Path $LogBundleDir | Out-Null

# 1. Create an immutable read-only snapshot of the user's save (originals remain untouched!)
Copy-Item -Recurse -Force $OrigSaveDir $SnapDir
# 2. Launch from a throwaway temp copy of the snapshot so recording never mutates the snapshot!
if (Test-Path $TempSaveDir) { Remove-Item -Recurse -Force $TempSaveDir }
Copy-Item -Recurse -Force $SnapDir $TempSaveDir

# Clear automated benchmark env vars while keeping user interactive control
Get-ChildItem Env:GTA6_* -ErrorAction SilentlyContinue | ForEach-Object {
    Remove-Item "Env:$($_.Name)" -ErrorAction SilentlyContinue
}

$env:GTA6_ASSETS_DIR = $AssetsDir
$env:GTA6_BUILD_DIR  = $BuildDir
$env:GTA6_SAVE_DIR   = $TempSaveDir
$env:GTA6_D3D12_DEBUG = "0"
$env:GTA6_INPUT_RECORD = $RecFile
$env:GTA6_STUTTER_LOG = "1"
$env:GTA6_STUTTER_MS  = "50"
$env:GTA6_MEM_STATS   = "1"

# Detect native desktop display mode (matches play_gta6.ps1)
if ([string]::IsNullOrWhiteSpace($DisplayMode)) {
    $deskMode = ""
    try {
        if (-not ("Gta6Native.WinDispPtrRec" -as [type])) {
            $sig = '[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool EnumDisplaySettingsW(IntPtr dev, int mode, [In, Out] byte[] dm);'
            Add-Type -MemberDefinition $sig -Name 'WinDispPtrRec' -Namespace 'Gta6Native' | Out-Null
        }
        $dmBuf = New-Object byte[] 220
        [BitConverter]::GetBytes([uint16]220).CopyTo($dmBuf, 68)
        if ([Gta6Native.WinDispPtrRec]::EnumDisplaySettingsW([IntPtr]::Zero, -1, $dmBuf)) {
            $dw = [BitConverter]::ToUInt32($dmBuf, 172) -band 0xFFFFFFFE
            $dh = [BitConverter]::ToUInt32($dmBuf, 176) -band 0xFFFFFFFE
            if ($dw -ge 640 -and $dh -ge 360) {
                $deskMode = "${dw}x${dh}"
            }
        }
    } catch {}
    if ([string]::IsNullOrWhiteSpace($deskMode)) { $deskMode = "2560x1440" }
    $env:GTA6_DISPLAY_MODE = $deskMode
} else {
    $env:GTA6_DISPLAY_MODE = $DisplayMode
}

try {
    Set-Location $AssetsDir
    Write-Host "============================================================" -ForegroundColor Cyan
    Write-Host "  doomsday — 手柄/键盘操作录制模式" -ForegroundColor Cyan
    Write-Host "  分辨率    : $($env:GTA6_DISPLAY_MODE)"
    Write-Host "  存档快照  : $SnapDir  (只读保留，供后续复现回放)"
    Write-Host "  操作录像  : $RecFile"
    Write-Host "  位置轨迹  : $RecPosFile"
    Write-Host "  卡顿记录  : ON (GTA6_STUTTER_LOG=1, >50ms, GTA6_MEM_STATS=1)"
    Write-Host "  提示      : 进 3D 出现角色后自动开始录制；开完 1-2 分钟直接关窗口即可自动落盘。"
    Write-Host "  提示      : 如需同时录屏抓闪烁，可按 Win+Alt+R 开启 Xbox Game Bar 录屏。"
    Write-Host "============================================================" -ForegroundColor Cyan
    $p = Start-Process -FilePath (Join-Path $AssetsDir "doomsday.exe") -WorkingDirectory $AssetsDir -PassThru
    $p.WaitForExit()
    $code = $p.ExitCode
    Write-Host ("退出码: 0x{0:X8} ({1})" -f ([BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$code), 0)), $code)
} finally {
    Set-Location $RepoRoot
    Remove-Item -Recurse -Force $TempSaveDir -ErrorAction SilentlyContinue

    # Copy session logs & stutter log alongside the recording so everything is bundled cleanly
    foreach ($fn in @("doomsday_native.log", "doomsday.log", "stutter_frame_times.tsv", "frame_times_3d.tsv")) {
        $src = Join-Path $BuildDir $fn
        if (Test-Path $src) {
            Copy-Item -Force $src (Join-Path $LogBundleDir $fn)
        }
    }

    Write-Host ""
    Write-Host "============================================================" -ForegroundColor Green
    if ((Test-Path $RecFile) -and ((Get-Item $RecFile).Length -gt 200)) {
        $recBytes = (Get-Item $RecFile).Length
        $recLines = (Get-Content $RecFile | Where-Object { -not $_.StartsWith("#") -and $_.Trim() -ne "" }).Count
        $posLines = if (Test-Path $RecPosFile) { ((Get-Content $RecPosFile).Count - 1) } else { 0 }
        Write-Host "  [录制已完成并完整写入磁盘]" -ForegroundColor Green
        Write-Host "  操作录像文件 : $RecFile ($recLines 条采样, $([math]::Round($recBytes/1024.0, 1)) KiB)"
        Write-Host "  位置轨迹文件 : $RecPosFile ($posLines 条轨迹点)"
        Write-Host "  对应存档快照 : $SnapDir"
        Write-Host "  日志与卡顿表 : $LogBundleDir"
    } else {
        Write-Host "  [警告] 未生成有效操作录像（可能未进入 3D 世界即退出）。" -ForegroundColor Yellow
        Write-Host "  请查看日志: $LogBundleDir\doomsday.log"
    }
    Write-Host "============================================================" -ForegroundColor Green
}
