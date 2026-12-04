# Regenerate Cargo.lock and download every locked crate.
#
# Cargo's vendored libcurl uses schannel on Windows, which cannot acquire
# credentials in this environment. scripts/crates-proxy.mjs bridges plain
# loopback HTTP to the crates.io sparse index using Node's OpenSSL stack.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$env:CARGO_HOME = Join-Path $root '.cargo-home'

$proxy = Start-Process -FilePath 'node' -ArgumentList 'scripts\crates-proxy.mjs' `
    -WorkingDirectory $root -PassThru -WindowStyle Hidden
try {
    Start-Sleep -Seconds 2
    $health = Invoke-WebRequest 'http://127.0.0.1:8765/health' -UseBasicParsing -TimeoutSec 10
    if ($health.StatusCode -ne 200) { throw 'crates proxy did not start' }

    Push-Location $root
    try {
        if (Test-Path 'Cargo.lock') {
            cargo fetch
        }
        else {
            cargo generate-lockfile
            cargo fetch
        }
        if ($LASTEXITCODE -ne 0) { throw 'dependency bootstrap failed' }
    }
    finally { Pop-Location }
    Write-Host 'Dependencies ready in .cargo-home (offline builds no longer need the proxy).'
}
finally {
    if (-not $proxy.HasExited) { $proxy.Kill() }
}
