<#
.SYNOPSIS
    Downloads the DirectX Shader Compiler (DXC) that rustOmium ships and copies it next to
    the executables.

.DESCRIPTION
    On D3D12 the browser compiles its shaders (Vello's compute shaders, WebGL) with DXC
    when dxcompiler.dll sits next to rustomium.exe, else with FXC (d3dcompiler_47.dll, part
    of Windows; much slower on Vello's shaders, no shader model 6). See
    crates/gfx/src/dx12.rs.

    The pinned official release (microsoft/DirectXShaderCompiler) is downloaded once into
    target\tools\dxc-<version>\, its SHA-256 is checked, and the x64 dxcompiler.dll and
    dxil.dll (which validates and signs the compiled shaders) plus the licence files are
    extracted into target\tools\dxc-<version>\x64\. The DLLs are then copied into every
    existing target\debug and target\release directory and their deps\ subdirectories (test
    binaries run from deps\), or into the directories given with -Destination.
    Prints the directory with the extracted files. Windows PowerShell 5.1 compatible.

.PARAMETER Destination
    Directories to copy dxcompiler.dll and dxil.dll into (created if missing). Default: the
    existing target\{debug,release} and target\{debug,release}\deps directories.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\fetch-dxc.ps1
#>
[CmdletBinding()]
param([string[]]$Destination)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

# Pinned release: update all three together (and packaging/README.md, CHANGELOG.md).
$DxcVersion = 'v1.9.2609'
$DxcUrl = 'https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.9.2609/dxc_2026_09_29.zip'
$DxcSha256 = 'ad31b1fc8443175d204f77a611fdb3ef2ec42759bdc2f1167368de24a4a7e7f1'

$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Dir = Join-Path $Repo "target\tools\dxc-$DxcVersion"
$Zip = Join-Path $Dir ([System.IO.Path]::GetFileName($DxcUrl))
$Out = Join-Path $Dir 'x64'
# Archive entry (the release zip uses '\' separators) => extracted file name.
$Entries = [ordered]@{
    'bin\x64\dxcompiler.dll' = 'dxcompiler.dll'
    'bin\x64\dxil.dll'       = 'dxil.dll'
    'LICENSE-MS.txt'         = 'LICENSE-MS.txt'
    'LICENSE-LLVM.txt'       = 'LICENSE-LLVM.txt'
    'LICENCE-MIT.txt'        = 'LICENCE-MIT.txt'
}

function Get-Sha256([string]$Path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant() }

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
if (-not (Test-Path -LiteralPath $Zip) -or (Get-Sha256 $Zip) -ne $DxcSha256) {
    Write-Host "    downloading $DxcUrl"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $part = "$Zip.part"
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -Uri $DxcUrl -OutFile $part
    $got = Get-Sha256 $part
    if ($got -ne $DxcSha256) {
        Remove-Item -LiteralPath $part -Force
        throw "DXC download: sha256 $got, expected $DxcSha256"
    }
    Move-Item -LiteralPath $part -Destination $Zip -Force
}

$missing = @($Entries.Values | Where-Object { -not (Test-Path -LiteralPath (Join-Path $Out $_)) })
if ($missing.Count -gt 0) {
    New-Item -ItemType Directory -Force -Path $Out | Out-Null
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($Zip)
    try {
        foreach ($name in $Entries.Keys) {
            $entry = $archive.Entries | Where-Object { ($_.FullName -replace '/', '\') -eq $name } | Select-Object -First 1
            if (-not $entry) { throw "$name not found in $Zip" }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $Out $Entries[$name]), $true)
        }
    } finally { $archive.Dispose() }
}

if (-not $Destination) {
    $Destination = @()
    foreach ($cfg in 'debug', 'release') {
        foreach ($d in (Join-Path $Repo "target\$cfg"), (Join-Path $Repo "target\$cfg\deps")) {
            if (Test-Path -LiteralPath $d -PathType Container) { $Destination += $d }
        }
    }
}
foreach ($d in $Destination) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
    foreach ($dll in 'dxcompiler.dll', 'dxil.dll') {
        $src = Join-Path $Out $dll
        $dst = Join-Path $d $dll
        # A running browser keeps the DLL open: skip identical copies.
        if ((Test-Path -LiteralPath $dst) -and (Get-Sha256 $dst) -eq (Get-Sha256 $src)) { continue }
        Copy-Item -LiteralPath $src -Destination $dst -Force
    }
    Write-Host "    DXC $DxcVersion -> $d"
}
Write-Output $Out
