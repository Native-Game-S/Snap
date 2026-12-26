$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$build = Join-Path $root 'build'
$zip = Join-Path $root ('Feedback-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.zip')
$files = Get-ChildItem -LiteralPath $build -File | Where-Object {
    $_.Name -match '^(launcher\.log|doomsday_native\.log|doomsday\.log|pso_prewarm\.log|stutter_frame_times\.tsv|frame_times_3d\.tsv|gfx_pso_manifest\.tsv|crash-.*\.dmp|blackbox_.*\.txt|env_snapshot.*\.txt|version\.txt)$'
}
if (!$files) { throw 'No playtest logs found.' }
Compress-Archive -LiteralPath $files.FullName -DestinationPath $zip
Write-Host "Send this archive privately: $zip"
