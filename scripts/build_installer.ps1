#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Builds all 夜录 (Yelu) x64 + x86 WoW64 release binaries with rust-lld.exe, validates all
    required assets, compiles BOTH the full installer (dist/Yelu-Setup-<ver>.exe) and the tiny
    binary-only patch updater (dist/Yelu-Patch-<ver>.exe), and generates dist/SHA256SUMS.txt +
    dist/latest.json.
#>
param(
    [switch]$RequireX86,
    [switch]$Online
)
$ErrorActionPreference = 'Stop'

# Read version directly from Cargo.toml (single source of truth!)
$cargoToml = Get-Content -Raw Cargo.toml
if ($cargoToml -notmatch 'version\s*=\s*"([^"]+)"') {
    throw "Could not parse [workspace.package] version from Cargo.toml"
}
$ver = $Matches[1]
Write-Host "Building 夜录 (Yelu) v$ver ..." -ForegroundColor Cyan

# Pre-flight: verify required runtime assets exist so we never ship a broken/empty installer!
$requiredAssets = @(
    "data\ime_full.imedict",
    "data\models\ime_8m_int8.imelm",
    "data\fonts\PlangothicP1-Regular.ttf",
    "data\fonts\PlangothicP2-Regular.ttf",
    "assets\icon.ico"
)
foreach ($asset in $requiredAssets) {
    if (-not (Test-Path $asset)) {
        throw "Required release asset missing: $asset"
    }
}

# Auto-discover Visual Studio Build Tools & Windows SDK (portable across machines/CI)
function Resolve-BuildToolchain {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = $null
    if (Test-Path $vswhere) {
        $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1
    }
    if (-not $vs) {
        $vs = 'C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools'
    }
    $msvcRoot = Join-Path $vs 'VC\Tools\MSVC'
    $msvc = Get-ChildItem $msvcRoot -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
    if (-not $msvc) { throw "MSVC toolset not found under $msvcRoot" }

    $sdk = 'C:\Program Files (x86)\Windows Kits\10'
    $sdkVer = Get-ChildItem (Join-Path $sdk 'Lib') -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^10\.' } | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty Name
    if (-not $sdkVer) { throw "Windows 10/11 SDK not found under $sdk" }
    return @{ Msvc = $msvc; Sdk = $sdk; SdkVer = $sdkVer }
}

$tc = Resolve-BuildToolchain
$msvc = $tc.Msvc
$sdk = $tc.Sdk
$sdkVer = $tc.SdkVer
$sysroot = rustc --print sysroot
$lld = "$sysroot\lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"
# 1. Build 64-bit release workspace
$env:PATH = "$msvc\bin\Hostx64\x64;$sdk\bin\$sdkVer\x64;$env:PATH"
$env:INCLUDE = "$msvc\include;$sdk\Include\$sdkVer\ucrt;$sdk\Include\$sdkVer\shared;$sdk\Include\$sdkVer\um;$sdk\Include\$sdkVer\winrt"
$env:LIB = "$msvc\lib\x64;$sdk\Lib\$sdkVer\ucrt\x64;$sdk\Lib\$sdkVer\um\x64"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $lld
Write-Host "Building x64 release workspace..." -ForegroundColor Cyan
$x64Args = @("build", "--release", "--workspace")
if (-not $Online) { $x64Args += "--offline" }
& cargo @x64Args
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# 2. Build 32-bit WoW64 ime_tsf.dll if i686 target & x86 MSVC libs exist
if ((Test-Path "$msvc\lib\x86") -and ((rustup target list --installed) -contains 'i686-pc-windows-msvc')) {
    $sep = [char]0x1F
    $env:LIB = "$msvc\lib\x86;$sdk\Lib\$sdkVer\ucrt\x86;$sdk\Lib\$sdkVer\um\x86"
    $env:CARGO_TARGET_I686_PC_WINDOWS_MSVC_LINKER = $lld
    $env:CARGO_ENCODED_RUSTFLAGS = "-L${sep}native=$msvc\lib\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\ucrt\x86${sep}-L${sep}native=$sdk\Lib\$sdkVer\um\x86"
    Write-Host "Building 32-bit WoW64 ime_tsf.dll..." -ForegroundColor Cyan
    $x86Args = @("build", "--release", "-p", "ime-tsf", "--target", "i686-pc-windows-msvc")
    if (-not $Online) { $x86Args += "--offline" }
    & cargo @x86Args
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
} elseif ($RequireX86) {
    throw "32-bit WoW64 build required (-RequireX86), but i686 target or x86 MSVC libs are missing."
} else {
    Write-Host "Skipping 32-bit WoW64 build (i686 target or x86 MSVC lib not found)." -ForegroundColor Yellow
}

# 3. Locate Inno Setup 6
$isccCandidates = @(
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe',
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
)
$iscc = $isccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    throw "Inno Setup 6 (ISCC.exe) not found. Install via: winget install --id JRSoftware.InnoSetup"
}

# 4. Compile Full installer + Binary-only Patch installer (retry on transient Defender lock)
function Invoke-Iscc([string[]]$isccArgs, [string]$outExe) {
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        & $iscc @isccArgs
        if ($LASTEXITCODE -eq 0) { return }
        if ($attempt -lt 3) {
            Write-Host "ISCC returned $LASTEXITCODE (likely transient AV scan lock); retrying ($attempt/3)..." -ForegroundColor Yellow
            Remove-Item $outExe -Force -ErrorAction SilentlyContinue
            Start-Sleep -Seconds 2
        }
    }
    exit $LASTEXITCODE
}

Write-Host "Compiling full installer Yelu-Setup-$ver.exe ..." -ForegroundColor Cyan
Invoke-Iscc @("/DMyAppVersion=$ver", "installer\setup.iss") "dist\Yelu-Setup-$ver.exe"

Write-Host "Compiling binary-only patch installer Yelu-Patch-$ver.exe ..." -ForegroundColor Cyan
Invoke-Iscc @("/DMyAppVersion=$ver", "/DBuildPatch=1", "installer\setup.iss") "dist\Yelu-Patch-$ver.exe"

# 5. Generate SHA256SUMS.txt and latest.json update manifest
function Get-Sha256Lower([string]$path) {
    if (-not (Test-Path $path)) { throw "Cannot hash missing file: $path" }
    return (Get-FileHash -Algorithm SHA256 -Path $path).Hash.ToLowerInvariant()
}

$fullName = "Yelu-Setup-$ver.exe"
$patchName = "Yelu-Patch-$ver.exe"
$fullPath = Join-Path "dist" $fullName
$patchPath = Join-Path "dist" $patchName

$fullHash = Get-Sha256Lower $fullPath
$patchHash = Get-Sha256Lower $patchPath
$fullSize = (Get-Item $fullPath).Length
$patchSize = (Get-Item $patchPath).Length

$dictHash = Get-Sha256Lower "data\ime_full.imedict"
$modelHash = Get-Sha256Lower "data\models\ime_8m_int8.imelm"
$fontP1Hash = Get-Sha256Lower "data\fonts\PlangothicP1-Regular.ttf"
$fontP2Hash = Get-Sha256Lower "data\fonts\PlangothicP2-Regular.ttf"

$sumsContent = "$fullHash  $fullName`n$patchHash  $patchName`n"
[System.IO.File]::WriteAllText((Resolve-Path "dist").Path + "\SHA256SUMS.txt", $sumsContent, [System.Text.UTF8Encoding]::new($false))

$manifestObj = [ordered]@{
    version        = $ver
    full_asset     = $fullName
    full_sha256    = $fullHash
    full_size      = $fullSize
    patch_asset    = $patchName
    patch_sha256   = $patchHash
    patch_size     = $patchSize
    dict_sha256    = $dictHash
    model_sha256   = $modelHash
    font_p1_sha256 = $fontP1Hash
    font_p2_sha256 = $fontP2Hash
}
$manifestJson = ($manifestObj | ConvertTo-Json -Depth 2) + "`n"
[System.IO.File]::WriteAllText((Resolve-Path "dist").Path + "\latest.json", $manifestJson, [System.Text.UTF8Encoding]::new($false))

Write-Host "Release artifacts ready in dist\:" -ForegroundColor Green
Write-Host "  Full : $fullName ($([Math]::Round($fullSize / 1MB, 2)) MB)"
Write-Host "  Patch: $patchName ($([Math]::Round($patchSize / 1MB, 2)) MB)"
Write-Host "  Manifest: dist\latest.json + dist\SHA256SUMS.txt"
