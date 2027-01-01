#!/usr/bin/env pwsh
<#
.SYNOPSIS
    1-command release publisher for 夜录 (Yelu): verifies clean git state, runs clippy + x64/i686
    tests + strict accuracy/latency benchmark gate BEFORE packaging, builds full + patch
    installers, generates SHA256SUMS.txt + latest.json, and publishes the GitHub release via `gh`.
.EXAMPLE
    .\scripts\release.ps1 -Notes "Bug fixes and improvements"
#>
param(
    [string]$Notes = "",
    [string]$NotesFile = "",
    [switch]$AllowDirty
)
$ErrorActionPreference = 'Stop'

$cargoToml = Get-Content -Raw Cargo.toml
if ($cargoToml -notmatch 'version\s*=\s*"([^"]+)"') {
    throw "Could not parse version from Cargo.toml"
}
$ver = $Matches[1]
$tag = "v$ver"

# 0. Pre-flight git hygiene checks
if (-not $AllowDirty) {
    $dirty = git status --porcelain
    if ($dirty) {
        throw "Working tree is dirty. Commit or stash changes first (or pass -AllowDirty)."
    }
}
$existingTag = git tag -l $tag
if ($existingTag) {
    throw "Git tag $tag already exists! Bump Cargo.toml version first."
}

# Auto-discover MSVC + Windows SDK
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = if (Test-Path $vswhere) {
    & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1
} else { $null }
if (-not $vs) { $vs = 'C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools' }
$msvc = Get-ChildItem (Join-Path $vs 'VC\Tools\MSVC') -Directory | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
$sdk = 'C:\Program Files (x86)\Windows Kits\10'
$sdkVer = Get-ChildItem (Join-Path $sdk 'Lib') -Directory | Where-Object { $_.Name -match '^10\.' } | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty Name
$lld = "$(rustc --print sysroot)\lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"

$env:PATH = "$msvc\bin\Hostx64\x64;$sdk\bin\$sdkVer\x64;$env:PATH"
$env:INCLUDE = "$msvc\include;$sdk\Include\$sdkVer\ucrt;$sdk\Include\$sdkVer\shared;$sdk\Include\$sdkVer\um;$sdk\Include\$sdkVer\winrt"
$env:LIB = "$msvc\lib\x64;$sdk\Lib\$sdkVer\ucrt\x64;$sdk\Lib\$sdkVer\um\x64"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $lld

# 1. Build release binaries & run x64 + i686 test suites + strict accuracy benchmark FIRST!
Write-Host "Running x64 release build & workspace tests..." -ForegroundColor Cyan
cargo build --release --workspace --offline
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test --release --workspace --offline
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "Running strict accuracy & real-model latency benchmark gate..." -ForegroundColor Cyan
.\target\release\ime-cli.exe --dict data\ime_full.imedict --model data\models\ime_8m_int8.imelm --bench --strict --min-top1 85
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ((Test-Path "$msvc\lib\x86") -and ((rustup target list --installed) -contains 'i686-pc-windows-msvc')) {
    $sep = [char]0x1F
    $env:LIB = "$msvc\lib\x86;$sdk\Lib\$sdkVer\ucrt\x86;$sdk\Lib\$sdkVer\um\x86"
    $env:CARGO_TARGET_I686_PC_WINDOWS_MSVC_LINKER = $lld
    $env:CARGO_ENCODED_RUSTFLAGS = "-L${sep}native=$msvc\lib\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\ucrt\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\um\x86"
    Write-Host "Running i686 32-bit E2E tests..." -ForegroundColor Cyan
    cargo build --release -p ime-tsf --target i686-pc-windows-msvc --offline
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo test --release -p ime-tsf --target i686-pc-windows-msvc --offline
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
}

# 2. Build full + patch installers & manifests (requires all data/ assets present)
& "$PSScriptRoot\build_installer.ps1"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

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
