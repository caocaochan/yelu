#!/usr/bin/env pwsh
<#
.SYNOPSIS
    1-command release publisher for 夜录 (Yelu): builds full + patch installers, runs x64 & i686
    tests, generates SHA256SUMS.txt + latest.json, and publishes the GitHub release via `gh`.
.EXAMPLE
    .\scripts\release.ps1 -Notes "Bug fixes and improvements"
#>
param(
    [string]$Notes = "",
    [string]$NotesFile = ""
)
$ErrorActionPreference = 'Stop'

$cargoToml = Get-Content -Raw Cargo.toml
if ($cargoToml -notmatch 'version\s*=\s*"([^"]+)"') {
    throw "Could not parse version from Cargo.toml"
}
$ver = $Matches[1]
$tag = "v$ver"

# 1. Build full + patch installers & manifests
& "$PSScriptRoot\build_installer.ps1"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# 2. Run x64 + i686 verification tests
$vs = 'C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools'
$msvc = "$vs\VC\Tools\MSVC\14.51.36231"
$sdk = 'C:\Program Files (x86)\Windows Kits\10'
$sdkVer = '10.0.26100.0'
$lld = "$(rustc --print sysroot)\lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"
$env:PATH = "$msvc\bin\Hostx64\x64;$sdk\bin\$sdkVer\x64;$env:PATH"
$env:INCLUDE = "$msvc\include;$sdk\Include\$sdkVer\ucrt;$sdk\Include\$sdkVer\shared;$sdk\Include\$sdkVer\um;$sdk\Include\$sdkVer\winrt"
$env:LIB = "$msvc\lib\x64;$sdk\Lib\$sdkVer\ucrt\x64;$sdk\Lib\$sdkVer\um\x64"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $lld

Write-Host "Running x64 release workspace tests..." -ForegroundColor Cyan
cargo test --release --workspace --offline
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ((Test-Path "$msvc\lib\x86") -and ((rustup target list --installed) -contains 'i686-pc-windows-msvc')) {
    $sep = [char]0x1F
    $env:LIB = "$msvc\lib\x86;$sdk\Lib\$sdkVer\ucrt\x86;$sdk\Lib\$sdkVer\um\x86"
    $env:CARGO_TARGET_I686_PC_WINDOWS_MSVC_LINKER = $lld
    $env:CARGO_ENCODED_RUSTFLAGS = "-L${sep}native=$msvc\lib\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\ucrt\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\um\x86"
    Write-Host "Running i686 32-bit E2E tests..." -ForegroundColor Cyan
    cargo test --release -p ime-tsf --target i686-pc-windows-msvc --offline
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
}

# 3. Publish GitHub Release with full installer, binary patch, latest.json, and SHA256SUMS.txt
$assets = @(
    "dist\Yelu-Setup-$ver.exe",
    "dist\Yelu-Patch-$ver.exe",
    "dist\latest.json",
    "dist\SHA256SUMS.txt"
)

$ghArgs = @("release", "create", $tag) + $assets + @("--title", "夜录 (Yelu) $tag")
if ($NotesFile) {
    $ghArgs += @("--notes-file", $NotesFile)
} elseif ($Notes) {
    $ghArgs += @("--notes", $Notes)
} else {
    $ghArgs += @("--generate-notes")
}

Write-Host "Publishing GitHub Release $tag ..." -ForegroundColor Cyan
& gh @ghArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "Published $tag cleanly!" -ForegroundColor Green
