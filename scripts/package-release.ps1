param(
    [string]$Version,
    [string]$OutputDir = "dist"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

if (-not $Version) {
    $cargo = Get-Content -LiteralPath (Join-Path $root "Cargo.toml") -Raw
    $match = [regex]::Match($cargo, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $match.Success) {
        throw "Unable to read the package version from Cargo.toml."
    }
    $Version = $match.Groups[1].Value
}

$exe = Join-Path $root "target\release\steamserver-downloader.exe"
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw "Release binary not found: $exe"
}

$dist = Join-Path $root $OutputDir
New-Item -ItemType Directory -Force -Path $dist | Out-Null
$packageName = "Steamserver-Downloader-$Version-win-x64"
$stageRoot = Join-Path $root "target\release-package"
$stage = Join-Path $stageRoot "$packageName-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Force -Path $stage | Out-Null

try {
    Copy-Item -LiteralPath $exe -Destination (Join-Path $stage "Steamserver-Downloader.exe")
    $releaseFiles = @(
        "LICENSE.txt",
        "THIRD-PARTY-NOTICES.md",
        "README.md"
    )
    foreach ($name in $releaseFiles) {
        Copy-Item -LiteralPath (Join-Path $root $name) -Destination $stage
    }

    $hash = (Get-FileHash -LiteralPath (Join-Path $stage "Steamserver-Downloader.exe") -Algorithm SHA256).Hash.ToLowerInvariant()
    $checksum = "$hash  Steamserver-Downloader.exe`r`n"
    [System.IO.File]::WriteAllText(
        (Join-Path $stage "SHA256SUMS.txt"),
        $checksum,
        [System.Text.UTF8Encoding]::new($false)
    )

    $expectedFiles = @("Steamserver-Downloader.exe", "SHA256SUMS.txt") + $releaseFiles
    $actualFiles = @(Get-ChildItem -LiteralPath $stage -Recurse -File |
        ForEach-Object {
            [System.IO.Path]::GetRelativePath($stage, $_.FullName).Replace('\', '/')
        } | Sort-Object)
    $unexpectedFiles = @($actualFiles | Where-Object { $_ -notin $expectedFiles })
    $missingFiles = @($expectedFiles | Where-Object { $_ -notin $actualFiles })
    if ($unexpectedFiles -or $missingFiles) {
        throw "Release package content mismatch. Unexpected: $($unexpectedFiles -join ', '); missing: $($missingFiles -join ', ')"
    }

    $zip = Join-Path $dist "$packageName.zip"
    if (Test-Path -LiteralPath $zip) {
        Remove-Item -LiteralPath $zip -Force
    }
    Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -CompressionLevel Optimal

    $zipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    $hashFile = Join-Path $dist "$packageName.zip.sha256"
    [System.IO.File]::WriteAllText(
        $hashFile,
        "$zipHash  $packageName.zip`r`n",
        [System.Text.UTF8Encoding]::new($false)
    )

    $standalone = Join-Path $dist "Steamserver-Downloader.exe"
    Copy-Item -LiteralPath $exe -Destination $standalone -Force

    [pscustomobject]@{
        Version = $Version
        Package = $zip
        PackageSHA256 = $zipHash
        Executable = $standalone
        ExecutableSHA256 = $hash
        ChecksumFile = $hashFile
    } | Format-List
}
finally {
    $resolvedStage = [System.IO.Path]::GetFullPath($stage)
    $resolvedRoot = [System.IO.Path]::GetFullPath($stageRoot) + [System.IO.Path]::DirectorySeparatorChar
    if ($resolvedStage.StartsWith($resolvedRoot, [System.StringComparison]::OrdinalIgnoreCase) -and
        (Test-Path -LiteralPath $resolvedStage -PathType Container)) {
        Remove-Item -LiteralPath $resolvedStage -Recurse -Force
    }
}
