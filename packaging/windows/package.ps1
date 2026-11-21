<#
.SYNOPSIS
    Builds the rustOmium Windows packages: a portable ZIP and an Inno Setup installer.

.DESCRIPTION
    1. cargo build --release -p rustomium --locked   (unless -SkipBuild)
    2. Stages rustomium.exe, LICENSE-MIT, LICENSE-APACHE, THIRD-PARTY-NOTICES.txt
       (cargo xtask notices) and README.txt into
       target\package\windows\rustomium-<ver>-windows-x64\
    3. -Portable:  target\package\rustomium-<ver>-windows-x64-portable.zip
    4. -Installer: target\package\rustomium-<ver>-windows-x64-setup.exe (Inno Setup 6.3+ or 7)
    Without -Portable or -Installer, both are built. Windows PowerShell 5.1 compatible.

.PARAMETER Version
    Package version. Default: the version of the `rustomium` package (cargo metadata).
.PARAMETER SkipBuild
    Use the existing target\release\rustomium.exe.
.PARAMETER Portable
    Build the portable ZIP.
.PARAMETER Installer
    Build the installer.
.PARAMETER Iscc
    Path to ISCC.exe. Default: $env:ISCC, then Inno Setup 7, then Inno Setup 6
    (Program Files, per-user installs, registry).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\package.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\package.ps1 -SkipBuild -Installer
#>
[CmdletBinding()]
param(
    [string]$Version,
    [switch]$SkipBuild,
    [switch]$Portable,
    [switch]$Installer,
    [string]$Iscc
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Target = 'x86_64-pc-windows-msvc'
if (-not $Portable -and -not $Installer) { $Portable = $true; $Installer = $true }

function Write-Step([string]$Message) { Write-Host "==> $Message" -ForegroundColor Cyan }

function Invoke-Native {
    param([string]$Exe, [string[]]$Arguments)
    Write-Host "    $Exe $($Arguments -join ' ')"
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Exe failed with exit code $LASTEXITCODE" }
}

function Get-PackageVersion {
    Push-Location $Repo
    try {
        $json = & cargo metadata --format-version 1 --no-deps --locked
        if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    } finally { Pop-Location }
    $meta = ($json -join "`n") | ConvertFrom-Json
    $pkg = $meta.packages | Where-Object { $_.name -eq 'rustomium' } | Select-Object -First 1
    if (-not $pkg) { throw 'package rustomium not found in cargo metadata' }
    return $pkg.version
}

function Find-Iscc {
    param([string]$Explicit)
    $candidates = New-Object System.Collections.Generic.List[string]
    if ($Explicit) { $candidates.Add($Explicit) }
    if ($env:ISCC) { $candidates.Add($env:ISCC) }
    $pf = $env:ProgramFiles
    $pf86 = ${env:ProgramFiles(x86)}
    foreach ($major in 7, 6) {
        foreach ($root in @($pf, $pf86, (Join-Path $env:LOCALAPPDATA 'Programs'))) {
            if ($root) { $candidates.Add((Join-Path $root "Inno Setup $major\ISCC.exe")) }
        }
        foreach ($hive in 'HKLM:', 'HKCU:') {
            foreach ($view in 'SOFTWARE\Microsoft', 'SOFTWARE\WOW6432Node\Microsoft') {
                $key = "$hive\$view\Windows\CurrentVersion\Uninstall\Inno Setup $($major)_is1"
                try {
                    $loc = (Get-ItemProperty -Path $key -ErrorAction Stop).InstallLocation
                    if ($loc) { $candidates.Add((Join-Path $loc 'ISCC.exe')) }
                } catch { }
            }
        }
    }
    foreach ($c in $candidates) {
        if ($c -and (Test-Path -LiteralPath $c -PathType Leaf)) { return (Resolve-Path -LiteralPath $c).Path }
    }
    $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw 'ISCC.exe (Inno Setup 6.3+ or 7) not found: install Inno Setup, or pass -Iscc <path> or set $env:ISCC'
}

# The SID of the renderer AppContainer, derived from its name like
# DeriveAppContainerSidFromAppContainerName does (SHA-256 of the lower-case
# UTF-16 name, first 28 bytes as seven sub-authorities).
function Get-SandboxSid {
    $src = Get-Content -Raw (Join-Path $Repo 'crates\sandbox\src\windows.rs')
    if ($src -notmatch 'const APPCONTAINER_NAME: &str = "([^"]+)"') { return $null }
    $name = $Matches[1]
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $hash = $sha.ComputeHash([System.Text.Encoding]::Unicode.GetBytes($name.ToLowerInvariant()))
    $parts = foreach ($i in 0..6) { [BitConverter]::ToUInt32($hash, $i * 4) }
    return 'S-1-15-2-' + ($parts -join '-')
}

if (-not $Version) { $Version = Get-PackageVersion }
# Numeric x.y.z.w for Windows version resources.
$numeric = @(([regex]::Matches($Version, '\d+') | Select-Object -First 3 | ForEach-Object { $_.Value }))
while ($numeric.Count -lt 3) { $numeric += '0' }
$VersionNumeric = ($numeric -join '.') + '.0'

$PackageDir = Join-Path $Repo 'target\package'
$Name = "rustomium-$Version-windows-x64"
$Stage = Join-Path $PackageDir "windows\$Name"
$Exe = Join-Path $Repo 'target\release\rustomium.exe'
Write-Step "rustOmium $Version ($Target)"

if (-not $SkipBuild) {
    Write-Step 'Building release binary'
    Push-Location $Repo
    try { Invoke-Native 'cargo' @('build', '--release', '-p', 'rustomium', '--locked') }
    finally { Pop-Location }
}
if (-not (Test-Path -LiteralPath $Exe)) { throw "$Exe not found (build first or drop -SkipBuild)" }

Write-Step "Staging $Stage"
if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
Copy-Item -LiteralPath $Exe -Destination $Stage
foreach ($f in 'LICENSE-MIT', 'LICENSE-APACHE') { Copy-Item -LiteralPath (Join-Path $Repo $f) -Destination $Stage }
Push-Location $Repo
try {
    Invoke-Native 'cargo' @('xtask', 'notices', '--target', $Target, '--out', (Join-Path $Stage 'THIRD-PARTY-NOTICES.txt'))
} finally { Pop-Location }
$readme = (Get-Content -Raw (Join-Path $PSScriptRoot 'README.txt')).Replace('@VERSION@', $Version)
# CRLF for Notepad on older Windows 10 builds.
$readme = $readme -replace "`r?`n", "`r`n"
[System.IO.File]::WriteAllText((Join-Path $Stage 'README.txt'), $readme, (New-Object System.Text.UTF8Encoding $false))

$staged = & (Join-Path $Stage 'rustomium.exe') --version
if ($LASTEXITCODE -ne 0) { throw 'staged rustomium.exe --version failed' }
Write-Host "    $staged"

$artifacts = @()
if ($Portable) {
    $zip = Join-Path $PackageDir "$Name-portable.zip"
    Write-Step "Creating $zip"
    if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
    # Entries are added one by one: ZipFile.CreateFromDirectory writes '\'
    # separators under Windows PowerShell 5.1, which other unzip tools reject.
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $fs = [System.IO.File]::Open($zip, [System.IO.FileMode]::CreateNew)
    try {
        $archive = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($file in Get-ChildItem -LiteralPath $Stage -Recurse -File) {
                $rel = $file.FullName.Substring($Stage.Length).TrimStart('\') -replace '\\', '/'
                [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                    $archive, $file.FullName, "$Name/$rel", [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
            }
        } finally { $archive.Dispose() }
    } finally { $fs.Dispose() }
    $artifacts += $zip
}

if ($Installer) {
    $isccExe = Find-Iscc $Iscc
    Write-Step "Compiling installer with $isccExe"
    # One licence page: both licences (the user may choose either).
    $license = Join-Path $PackageDir 'windows\installer-license.txt'
    $text = "rustOmium is licensed under the MIT License or the Apache License, Version 2.0, at your option.`r`n" +
        "Third-party components are listed in THIRD-PARTY-NOTICES.txt in the installation folder.`r`n`r`n" +
        "==================== MIT License ====================`r`n`r`n" +
        ((Get-Content -Raw (Join-Path $Repo 'LICENSE-MIT')) -replace "`r?`n", "`r`n") +
        "`r`n`r`n==================== Apache License 2.0 ====================`r`n`r`n" +
        ((Get-Content -Raw (Join-Path $Repo 'LICENSE-APACHE')) -replace "`r?`n", "`r`n")
    [System.IO.File]::WriteAllText($license, $text, (New-Object System.Text.UTF8Encoding $true))
    $isccArgs = @(
        '/Qp',
        "/DAppVersion=$Version",
        "/DAppVersionNumeric=$VersionNumeric",
        "/DSourceDir=$Stage",
        "/DOutputDir=$PackageDir",
        "/DLicenseFile=$license",
        "/DIconFile=$(Join-Path $Repo 'resources\icons\rustomium.ico')"
    )
    $sid = Get-SandboxSid
    if ($sid) { $isccArgs += "/DSandboxSid=$sid" } else { Write-Warning 'AppContainer name not found; granting ALL APPLICATION PACKAGES only' }
    $isccArgs += (Join-Path $PSScriptRoot 'rustomium.iss')
    Invoke-Native $isccExe $isccArgs
    $artifacts += (Join-Path $PackageDir "$Name-setup.exe")
}

Write-Step 'Artifacts'
foreach ($a in $artifacts) {
    $item = Get-Item -LiteralPath $a
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $a).Hash.ToLowerInvariant()
    Write-Host ("    {0}  {1,12:N0} bytes  sha256 {2}" -f $item.FullName, $item.Length, $hash)
}
