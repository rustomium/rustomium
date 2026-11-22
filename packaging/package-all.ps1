<#
.SYNOPSIS
    Builds all rustOmium packages on a Windows machine: the Windows portable ZIP and
    installer, and the Linux AppImage inside WSL. Prints and records SHA-256 checksums.

.DESCRIPTION
    1. packaging\windows\package.ps1 (portable ZIP + Inno Setup installer)
    2. cargo xtask notices for x86_64-unknown-linux-gnu (on Windows, so WSL does not
       have to build xtask)
    3. packaging/linux/build-appimage.sh in the WSL distribution -Distro (default Debian)
    4. target\package\SHA256SUMS.txt (sha256sum format) for the artifacts
    Windows PowerShell 5.1 compatible.

.PARAMETER Version
    Package version (default: the version of the `rustomium` package).
.PARAMETER SkipBuild
    Package existing release builds (Windows and Linux).
.PARAMETER InstallPrereqs
    Let the Linux script install rustup (and, with -Glibc, cargo-zigbuild and zig) in WSL.
.PARAMETER Glibc
    Build the Linux binary against this glibc version with cargo-zigbuild (default 2.31, so the AppImage runs on most distributions since 2020). Use "native" to build against the WSL distro's own glibc.
.PARAMETER Iscc
    Path to ISCC.exe (see package.ps1).
.PARAMETER Distro
    WSL distribution for the Linux build (default Debian).
.PARAMETER SkipWindows
    Only build the AppImage.
.PARAMETER SkipLinux
    Only build the Windows packages.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\package-all.ps1 -InstallPrereqs
#>
[CmdletBinding()]
param(
    [string]$Version,
    [switch]$SkipBuild,
    [switch]$InstallPrereqs,
    [string]$Glibc = "2.31",
    [string]$Iscc,
    [string]$Distro = 'Debian',
    [switch]$SkipWindows,
    [switch]$SkipLinux
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$PackageDir = Join-Path $Repo 'target\package'
function Write-Step([string]$Message) { Write-Host "==> $Message" -ForegroundColor Cyan }

if (-not $Version) {
    Push-Location $Repo
    try {
        $json = & cargo metadata --format-version 1 --no-deps --locked
        if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    } finally { Pop-Location }
    $Version = (($json -join "`n") | ConvertFrom-Json).packages |
        Where-Object { $_.name -eq 'rustomium' } | Select-Object -First 1 -ExpandProperty version
}
Write-Step "rustOmium ${Version}: all packages"

if (-not $SkipWindows) {
    $winArgs = @{ Version = $Version }
    if ($SkipBuild) { $winArgs.SkipBuild = $true }
    if ($Iscc) { $winArgs.Iscc = $Iscc }
    & (Join-Path $PSScriptRoot 'windows\package.ps1') @winArgs
}

if (-not $SkipLinux) {
    if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) { throw 'wsl.exe not found (WSL is needed for the AppImage)' }
    Write-Step 'Third-party notices for x86_64-unknown-linux-gnu'
    $notices = Join-Path $PackageDir 'linux\THIRD-PARTY-NOTICES.txt'
    Push-Location $Repo
    try {
        & cargo xtask notices --target x86_64-unknown-linux-gnu --out $notices
        if ($LASTEXITCODE -ne 0) { throw 'cargo xtask notices failed' }
    } finally { Pop-Location }

    # D:\x\y -> /mnt/d/x/y (what wslpath -a returns with the default automount root).
    function ConvertTo-WslPath([string]$Path) {
        $out = & wsl.exe -d $Distro -- wslpath -a ($Path -replace '\\', '/')
        if ($LASTEXITCODE -eq 0 -and $out) { return ($out | Select-Object -First 1).Trim() }
        if ($Path -match '^([A-Za-z]):\\(.*)$') { return '/mnt/' + $Matches[1].ToLower() + '/' + ($Matches[2] -replace '\\', '/') }
        throw "cannot convert $Path to a WSL path"
    }
    $wslRepo = ConvertTo-WslPath $Repo
    $flags = @('--version', $Version, '--notices', "'$(ConvertTo-WslPath $notices)'")
    if ($InstallPrereqs) { $flags += '--install-prereqs' }
    if ($SkipBuild) { $flags += '--skip-build' }
    if ($Glibc) { $flags += @('--glibc', $Glibc) }
    $cmd = "cd '$wslRepo' && bash packaging/linux/build-appimage.sh $($flags -join ' ')"
    Write-Step "wsl.exe -d $Distro -- bash -lc `"$cmd`""
    & wsl.exe -d $Distro -- bash -lc $cmd
    if ($LASTEXITCODE -ne 0) { throw "the Linux build failed in WSL ($Distro), exit code $LASTEXITCODE" }
}

Write-Step 'Artifacts'
$names = @()
if (-not $SkipWindows) { $names += "rustomium-$Version-windows-x64-portable.zip", "rustomium-$Version-windows-x64-setup.exe" }
if (-not $SkipLinux) { $names += "rustOmium-$Version-x86_64.AppImage" }
# Keep checksums of artifacts from earlier runs that this run did not rebuild.
$sumsFile = Join-Path $PackageDir 'SHA256SUMS.txt'
$sums = [ordered]@{}
if (Test-Path -LiteralPath $sumsFile) {
    foreach ($line in Get-Content -LiteralPath $sumsFile) {
        if ($line -match '^([0-9a-f]{64})  (.+)$' -and (Test-Path -LiteralPath (Join-Path $PackageDir $Matches[2]))) { $sums[$Matches[2]] = $Matches[1] }
    }
}
foreach ($n in $names) {
    $path = Join-Path $PackageDir $n
    if (-not (Test-Path -LiteralPath $path)) { throw "missing artifact $path" }
    $item = Get-Item -LiteralPath $path
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
    $sums[$n] = $hash
    Write-Host ("    {0}`n        {1:N1} MiB ({2:N0} bytes)  sha256 {3}" -f $item.FullName, ($item.Length / 1MB), $item.Length, $hash)
}
$text = ($sums.Keys | ForEach-Object { "$($sums[$_])  $_" }) -join "`n"
[System.IO.File]::WriteAllText($sumsFile, $text + "`n", (New-Object System.Text.UTF8Encoding $false))
Write-Host "    checksums: $sumsFile"
