# Final cleanup: Rust build intermediates, probe leftovers, and Python bytecode
# caches. Run after packaging: cargo clean removes target\release, so this must
# not run before package-release.ps1.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

function Get-DirectoryBytes([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) { return 0 }
    $sum = (Get-ChildItem -LiteralPath $Path -Recurse -Force -File -ErrorAction SilentlyContinue |
        Measure-Object -Property Length -Sum).Sum
    if ($null -eq $sum) { return 0 }
    return [int64]$sum
}

function Format-Bytes([int64]$Bytes) {
    if ($Bytes -ge 1GB) { return "{0:N2} GB" -f ($Bytes / 1GB) }
    if ($Bytes -ge 1MB) { return "{0:N1} MB" -f ($Bytes / 1MB) }
    return "{0:N0} KB" -f ($Bytes / 1KB)
}

$rows = [System.Collections.Generic.List[object]]::new()
$totalBytes = [int64]0

$target = Join-Path $root "target"
if (Test-Path -LiteralPath $target -PathType Container) {
    $before = Get-DirectoryBytes $target
    Push-Location $root
    try {
        & cargo clean --manifest-path (Join-Path $root "Cargo.toml")
        if ($LASTEXITCODE -ne 0) {
            throw "cargo clean failed with exit code $LASTEXITCODE (is the app or a build still running?)"
        }
    }
    finally {
        Pop-Location
    }
    $after = Get-DirectoryBytes $target
    $freed = $before - $after
    $totalBytes += $freed
    $rows.Add([pscustomobject]@{
        Item = "cargo target"
        Path = $target
        Freed = (Format-Bytes $freed)
    })
}

$extras = @(
    @{ Item = "probe leftovers"; Path = (Join-Path ([System.IO.Path]::GetTempPath()) "steamserver-downloader-probe") }
    @{ Item = "python bytecode"; Path = (Join-Path $root "scripts\__pycache__") }
)
foreach ($entry in $extras) {
    if (-not (Test-Path -LiteralPath $entry.Path -PathType Container)) { continue }
    $bytes = Get-DirectoryBytes $entry.Path
    Remove-Item -LiteralPath $entry.Path -Recurse -Force
    $totalBytes += $bytes
    $rows.Add([pscustomobject]@{
        Item = $entry.Item
        Path = $entry.Path
        Freed = (Format-Bytes $bytes)
    })
}

if ($rows.Count -eq 0) {
    Write-Host "Nothing to clean."
}
else {
    $rows | Format-Table -AutoSize
    "Total freed: $(Format-Bytes $totalBytes)"
}
