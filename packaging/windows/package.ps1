<#
.SYNOPSIS
    Builds the rustOmium Windows packages: a portable ZIP and an Inno Setup installer.

.DESCRIPTION
    1. cargo build --release -p rustomium --bins --locked --features media-asm
       (unless -SkipBuild; without nasm: no media-asm, with a warning)
    2. Checks that the executables import only DLLs that ship with Windows 10/11
       (no Visual C++ runtime: the CRT is linked statically, see .cargo/config.toml)
    3. Stages rustomium.exe, rustomium-cli.exe, the DirectX Shader Compiler (dxcompiler.dll,
       dxil.dll and their licences in licenses\DirectXShaderCompiler\, from fetch-dxc.ps1),
       LICENSE-MIT, LICENSE-APACHE, THIRD-PARTY-NOTICES.txt (cargo xtask notices) and README.txt into
       target\package\windows\rustomium-<ver>-windows-x64\ and smoke-tests them
       (--version, a headless screenshot)
    4. -Portable:  target\package\rustomium-<ver>-windows-x64-portable.zip
       (with -PortableMarker it also contains an empty `portable` file next to
       rustomium.exe: the browser then keeps its profile in <folder>\Data)
    5. -Installer: target\package\rustomium-<ver>-windows-x64-setup.exe (Inno Setup 6.3+ or 7)
    Without -Portable or -Installer, both are built. Windows PowerShell 5.1 compatible.

.PARAMETER Version
    Package version. Default: the version of the `rustomium` package (cargo metadata).
.PARAMETER SkipBuild
    Use the existing target\release\rustomium.exe and rustomium-cli.exe.
.PARAMETER Portable
    Build the portable ZIP.
.PARAMETER PortableMarker
    Put a `portable` marker file into the portable ZIP, so the extracted browser
    stores its profile (history, cookies, site data, ...) in a `Data` folder next
    to rustomium.exe instead of %LOCALAPPDATA%\rustOmium\User Data\Default.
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
    [switch]$PortableMarker,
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
$CliExe = Join-Path $Repo 'target\release\rustomium-cli.exe'
Write-Step "rustOmium $Version ($Target)"

# nasm assembles the AV1 (rav1d) and VP8/VP9 (libvpx) decoders' SIMD code:
# $env:NASM, nasm on PATH, or a standard install location.
function Find-Nasm {
    $candidates = @($env:NASM)
    $cmd = Get-Command nasm.exe -ErrorAction SilentlyContinue
    if ($cmd) { $candidates += $cmd.Source }
    $candidates += @(
        (Join-Path $env:LOCALAPPDATA 'bin\NASM\nasm.exe'),
        (Join-Path $env:ProgramFiles 'NASM\nasm.exe')
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path -LiteralPath $c -PathType Leaf)) { return (Resolve-Path -LiteralPath $c).Path }
    }
    return $null
}

if (-not $SkipBuild) {
    Write-Step 'Building release binary'
    $cargoArgs = @('build', '--release', '-p', 'rustomium', '--bins', '--locked')
    $nasm = Find-Nasm
    $oldNasm = $env:NASM
    if ($nasm) {
        Write-Host "    nasm: $nasm (AV1 and VP8/VP9 decoders with SIMD)"
        $env:NASM = $nasm
        $cargoArgs += @('--features', 'media-asm')
    } else {
        Write-Warning 'nasm not found: the AV1 and VP8/VP9 decoders are built without SIMD (several times slower). Install NASM or set $env:NASM.'
    }
    Push-Location $Repo
    try { Invoke-Native 'cargo' $cargoArgs }
    finally { Pop-Location; $env:NASM = $oldNasm }
}
foreach ($e in $Exe, $CliExe) {
    if (-not (Test-Path -LiteralPath $e)) { throw "$e not found (build first or drop -SkipBuild)" }
}

# DXC, the D3D12 shader compiler loaded at run time (crates/gfx/src/dx12.rs):
# downloaded once into target\tools, SHA-256 checked.
Write-Step 'DirectX Shader Compiler'
$Dxc = & (Join-Path $PSScriptRoot 'fetch-dxc.ps1')
$DxcDlls = @((Join-Path $Dxc 'dxcompiler.dll'), (Join-Path $Dxc 'dxil.dll'))

Write-Step 'Checking DLL imports (only DLLs that ship with Windows are allowed)'
& (Join-Path $PSScriptRoot 'check-imports.ps1') $Exe $CliExe @DxcDlls

Write-Step "Staging $Stage"
if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
Copy-Item -LiteralPath $Exe, $CliExe -Destination $Stage
Copy-Item -LiteralPath $DxcDlls -Destination $Stage
$DxcLicenses = Join-Path $Stage 'licenses\DirectXShaderCompiler'
New-Item -ItemType Directory -Force -Path $DxcLicenses | Out-Null
foreach ($f in 'LICENSE-MS.txt', 'LICENSE-LLVM.txt', 'LICENCE-MIT.txt') { Copy-Item -LiteralPath (Join-Path $Dxc $f) -Destination $DxcLicenses }
foreach ($f in 'LICENSE-MIT', 'LICENSE-APACHE') { Copy-Item -LiteralPath (Join-Path $Repo $f) -Destination $Stage }
Push-Location $Repo
try {
    Invoke-Native 'cargo' @('xtask', 'notices', '--target', $Target, '--out', (Join-Path $Stage 'THIRD-PARTY-NOTICES.txt'))
} finally { Pop-Location }
$readme = (Get-Content -Raw (Join-Path $PSScriptRoot 'README.txt')).Replace('@VERSION@', $Version)
# CRLF for Notepad on older Windows 10 builds.
$readme = $readme -replace "`r?`n", "`r`n"
[System.IO.File]::WriteAllText((Join-Path $Stage 'README.txt'), $readme, (New-Object System.Text.UTF8Encoding $false))

Write-Step 'Smoke test'
# rustomium.exe is a GUI-subsystem program: PowerShell neither waits for it
# nor captures its output (`& exe` / `> file`), so it is run with
# Start-Process; rustomium-cli.exe behaves like a console program.
$versionFile = Join-Path $PackageDir 'windows\smoke-version.txt'
$p = Start-Process -FilePath (Join-Path $Stage 'rustomium.exe') -ArgumentList '--version' -Wait -PassThru -NoNewWindow -RedirectStandardOutput $versionFile
$staged = (Get-Content -Raw -LiteralPath $versionFile).Trim()
Remove-Item -LiteralPath $versionFile -Force
if ($p.ExitCode -ne 0) { throw 'staged rustomium.exe --version failed' }
Write-Host "    rustomium.exe --version: $staged"
if ($staged -ne "rustOmium/$Version") { throw "rustomium.exe reports '$staged' but the package version is $Version" }
$cliVersion = & (Join-Path $Stage 'rustomium-cli.exe') --version
if ($LASTEXITCODE -ne 0 -or "$cliVersion".Trim() -ne $staged) { throw "rustomium-cli.exe --version failed: $cliVersion" }
$smoke = Join-Path $PackageDir 'windows\smoke-ui.png'
$out = & (Join-Path $Stage 'rustomium-cli.exe') --screenshot $smoke --width 640 --height 400
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $smoke)) { throw "staged rustomium-cli.exe --screenshot failed: $out" }
Write-Host "    rustomium-cli.exe --screenshot: $out"
Remove-Item -LiteralPath $smoke -Force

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
            if ($PortableMarker) {
                # An empty `portable` file next to the executable: profile in <folder>\Data.
                $archive.CreateEntry("$Name/portable") | Out-Null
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
    # dxil.dll (DXC's validator) is distributed under the Microsoft licence
    # terms, which ask that end users agree to terms protecting it: they are
    # part of the licence page.
    $text = "rustOmium is licensed under the MIT License or the Apache License, Version 2.0, at your option.`r`n" +
        "Third-party components are listed in THIRD-PARTY-NOTICES.txt in the installation folder. " +
        "The DirectX Shader Compiler (dxcompiler.dll, dxil.dll) is Microsoft software under the licence terms below " +
        "and in licenses\DirectXShaderCompiler.`r`n`r`n" +
        "==================== MIT License ====================`r`n`r`n" +
        ((Get-Content -Raw (Join-Path $Repo 'LICENSE-MIT')) -replace "`r?`n", "`r`n") +
        "`r`n`r`n==================== Apache License 2.0 ====================`r`n`r`n" +
        ((Get-Content -Raw (Join-Path $Repo 'LICENSE-APACHE')) -replace "`r?`n", "`r`n") +
        "`r`n`r`n==================== DirectX Shader Compiler ====================`r`n`r`n" +
        ((Get-Content -Raw -Encoding UTF8 (Join-Path $Dxc 'LICENSE-MS.txt')) -replace "`r?`n", "`r`n") +
        "`r`n`r`n" + ((Get-Content -Raw -Encoding UTF8 (Join-Path $Dxc 'LICENSE-LLVM.txt')) -replace "`r?`n", "`r`n") +
        "`r`n`r`n" + ((Get-Content -Raw -Encoding UTF8 (Join-Path $Dxc 'LICENCE-MIT.txt')) -replace "`r?`n", "`r`n")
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
