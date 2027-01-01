#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Builds all 夜录 (Yelu) x64 + x86 WoW64 release binaries with rust-lld.exe and compiles
    dist/Yelu-Setup-*.exe using Inno Setup 6.
#>
$ErrorActionPreference = 'Stop'

$vs = 'C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools'
$msvc = "$vs\VC\Tools\MSVC\14.51.36231"
$sdk = 'C:\Program Files (x86)\Windows Kits\10'
$sdkVer = '10.0.26100.0'
$sysroot = rustc --print sysroot
$lld = "$sysroot\lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"

# 1. Build 64-bit release workspace
$env:PATH = "$msvc\bin\Hostx64\x64;$sdk\bin\$sdkVer\x64;$env:PATH"
$env:INCLUDE = "$msvc\include;$sdk\Include\$sdkVer\ucrt;$sdk\Include\$sdkVer\shared;$sdk\Include\$sdkVer\um;$sdk\Include\$sdkVer\winrt"
$env:LIB = "$msvc\lib\x64;$sdk\Lib\$sdkVer\ucrt\x64;$sdk\Lib\$sdkVer\um\x64"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $lld
Write-Host "Building x64 release workspace..." -ForegroundColor Cyan
cargo build --release --workspace --offline
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# 2. Build 32-bit WoW64 ime_tsf.dll if i686 target & x86 MSVC libs exist
if ((Test-Path "$msvc\lib\x86") -and ((rustup target list --installed) -contains 'i686-pc-windows-msvc')) {
    $sep = [char]0x1F
    $env:LIB = "$msvc\lib\x86;$sdk\Lib\$sdkVer\ucrt\x86;$sdk\Lib\$sdkVer\um\x86"
    $env:CARGO_TARGET_I686_PC_WINDOWS_MSVC_LINKER = $lld
    $env:CARGO_ENCODED_RUSTFLAGS = "-L${sep}native=$msvc\lib\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\ucrt\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\um\x86"
    Write-Host "Building 32-bit WoW64 ime_tsf.dll..." -ForegroundColor Cyan
    cargo build --release -p ime-tsf --target i686-pc-windows-msvc --offline
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
} else {
    Write-Host "Skipping 32-bit WoW64 build (i686 target or x86 MSVC lib not found)." -ForegroundColor Yellow
}

# 3. Compile Inno Setup installer
$isccCandidates = @(
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe',
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
)
$iscc = $isccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    throw "Inno Setup 6 (ISCC.exe) not found. Install via: winget install --id JRSoftware.InnoSetup"
}

Write-Host "Compiling installer with $iscc ..." -ForegroundColor Cyan
& $iscc installer\setup.iss
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "Installer ready in dist\!" -ForegroundColor Green
