# Builds the Rust version of Ferry for distribution: Ferry.exe (the app) and ferry-cli.exe, each one file with
# nothing to install, so they run straight from a USB stick.
param(
    [switch]$SkipTests
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$workspace = Join-Path $root 'rust'
$manifest = Get-Content (Join-Path $workspace 'Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') { throw 'No version in rust\Cargo.toml.' }
$version = $Matches[1]
$out = Join-Path $root "dist\Ferry-$version"

Push-Location $workspace
try {
    if (-not $SkipTests) {
        Write-Host 'Running tests…'
        cargo test --workspace --quiet
        if ($LASTEXITCODE -ne 0) { throw 'Tests failed; not publishing.' }
    }
    Write-Host 'Building…'
    cargo build --release --workspace --quiet
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
}
finally {
    Pop-Location
}

Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $out | Out-Null
$release = Join-Path $workspace 'target\release'
Copy-Item (Join-Path $release 'Ferry.exe'), (Join-Path $release 'ferry-cli.exe') $out
Copy-Item (Join-Path $root 'README.md'), (Join-Path $root 'CHANGELOG.md') $out -ErrorAction SilentlyContinue
# The user and IT guides (with their screenshots) travel with the executables; the README links to them there too.
Copy-Item (Join-Path $root 'docs') $out -Recurse -Force -ErrorAction SilentlyContinue

Get-ChildItem $out | Select-Object Name, @{ n = 'Size'; e = { '{0:N1} MB' -f ($_.Length / 1MB) } } | Format-Table -AutoSize
Write-Host "Ready: $out"
