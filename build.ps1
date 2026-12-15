param(
    [ValidateSet('debug', 'release')]
    [string]$Mode = 'release',
    [switch]$Test
)

# Reproducible build for this machine:
# - Cargo's vendored libcurl uses schannel, which cannot acquire credentials here.
# - scripts/crates-proxy.mjs terminates TLS with Node's OpenSSL on loopback.
# - The C++ toolchain comes from Visual Studio; debug info is disabled for
#   native crates because cl.exe rejects the oversized debug record.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:CARGO_HOME = Join-Path $root '.cargo-home'
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$testTemp = Join-Path $root 'target\test-tmp'
New-Item -ItemType Directory -Force -Path $testTemp | Out-Null
$env:TEMP = $testTemp
$env:TMP = $testTemp

$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath
if ($vs) {
    & (Join-Path $vs 'Common7\Tools\Launch-VsDevShell.ps1') -Arch amd64 -HostArch amd64 | Out-Null
}

Push-Location $root
$proxy = $null
try {
    if (-not (Test-Path (Join-Path $root 'Cargo.lock'))) {
        throw 'Cargo.lock is missing; run scripts\bootstrap-dependencies.ps1 first.'
    }
    # Only needed when crates are not in the local Cargo cache yet.
    if (-not $Test) {
        $proxy = Start-Process -FilePath 'node' -ArgumentList 'scripts\crates-proxy.mjs' `
            -WorkingDirectory $root -PassThru -WindowStyle Hidden
        Start-Sleep -Seconds 2
    }
    if ($Test) {
        cargo test
    } else {
        if ($Mode -eq 'release') {
            cargo build --release
        } else {
            cargo build
        }
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
        Write-Host "Binary: $root\target\$Mode\steamserver-downloader.exe"
    }
}
finally {
    if ($proxy -and -not $proxy.HasExited) { $proxy.Kill() }
    Pop-Location
}
