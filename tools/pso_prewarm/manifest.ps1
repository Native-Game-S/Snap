param(
    [string[]]$Capture,
    [string]$Archive = "$PSScriptRoot/gfx_pso_manifest.tsv.gz",
    [string]$Output = "$PSScriptRoot/../../build/gfx_pso_offline.tsv"
)
$ErrorActionPreference = 'Stop'
if ($Capture) {
    $seen = [Collections.Generic.HashSet[string]]::new()
    $rows = [Collections.Generic.List[string]]::new()
    foreach ($source in $Capture) {
        foreach ($line in [IO.File]::ReadLines((Resolve-Path -LiteralPath $source).Path)) {
            if ($line.StartsWith('#') -or $line.Length -eq 0) { continue }
            $cols = $line.Split("`t")
            if ($cols.Length -ne 14 -or $cols[0] -cnotmatch '^[0-9a-f]{32}$') {
                throw "Malformed PSO in ${source}: $line"
            }
            if ($seen.Add($cols[0])) { $rows.Add($line) }
        }
        Write-Host "After ${source}: $($rows.Count) unique PSOs"
    }
    if (!$rows.Count) { throw 'Empty PSO manifest' }
    $stream = [IO.Compression.GZipStream]::new([IO.File]::Create($Archive), [IO.Compression.CompressionLevel]::Optimal)
    $writer = [IO.StreamWriter]::new($stream, [Text.UTF8Encoding]::new($false))
    try {
        $writer.NewLine = "`n"
        $writer.WriteLine('# G6_GFX_PSO_MANIFEST_V1')
        foreach ($line in $rows) { $writer.WriteLine($line) }
    } finally { $writer.Dispose() }
} else {
    $stream = [IO.Compression.GZipStream]::new([IO.File]::OpenRead($Archive), [IO.Compression.CompressionMode]::Decompress)
    try {
        $dest = [IO.File]::Create($Output)
        try { $stream.CopyTo($dest) } finally { $dest.Dispose() }
    } finally { $stream.Dispose() }
}
