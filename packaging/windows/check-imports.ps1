<#
.SYNOPSIS
    Fails if a Windows executable imports a DLL that is not part of Windows 10/11.

.DESCRIPTION
    Reads the import and delay-load import tables of each PE file (no Visual Studio
    tools needed) and compares the DLL names with an allowlist of system DLLs and
    API sets. A dependency on the Visual C++ runtime (VCRUNTIME140.dll, MSVCP140.dll,
    api-ms-win-crt-*) makes rustomium.exe crash at startup on machines without the
    VC++ Redistributable; the C runtime is linked statically (.cargo/config.toml).
    Used by package.ps1 and CI. Windows PowerShell 5.1 compatible.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\check-imports.ps1 target\release\rustomium.exe
#>
[CmdletBinding()]
param([Parameter(Mandatory = $true, ValueFromRemainingArguments = $true)][string[]]$Path)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

# DLLs that every Windows 10/11 installation has (System32), plus the API-set
# contracts (api-ms-win-core-*, resolved by the loader). Anything else, in
# particular VCRUNTIME140.dll, MSVCP140.dll or the UCRT forwarders
# (api-ms-win-crt-*), would make the package fail on a clean machine.
# mmdevapi (Core Audio endpoints, imported by cpal's WASAPI backend) is part of
# every edition, N editions included; Media Foundation (mfplat) is not, which is
# why rustomium-media-native loads it at run time instead of importing it.
# uiautomationcore (UI Automation, imported by accesskit's Windows adapter for
# screen readers) has been part of every edition since Windows 7.
# winspool.drv (the print spooler API, imported by the Windows printers of
# apps/browser/src/printers) is a DLL with a .drv name that every edition has.
$SystemDlls = @(
    'advapi32', 'bcrypt', 'bcryptprimitives', 'combase', 'comctl32', 'comdlg32', 'crypt32',
    'd3d11', 'd3d12', 'd3dcompiler_47', 'dbghelp', 'dcomp', 'dnsapi', 'dwmapi', 'dwrite', 'dxgi',
    'gdi32', 'imm32', 'iphlpapi', 'kernel32', 'kernelbase', 'mmdevapi', 'msimg32', 'ncrypt', 'ntdll',
    'ole32', 'oleaut32', 'opengl32', 'powrprof', 'propsys', 'psapi', 'rpcrt4', 'secur32',
    'setupapi', 'shcore', 'shell32', 'shlwapi', 'uiautomationcore', 'user32', 'userenv', 'uxtheme', 'version',
    'winhttp', 'winmm', 'winspool.drv', 'ws2_32', 'wtsapi32'
)

# Names of the DLLs a PE image imports (normal and delay-load import tables),
# read from the file itself so that no Visual Studio tool (dumpbin) is needed.
# With -LoadTime only the normal imports, loaded when the process starts.
function Get-PeImports([string]$Path, [switch]$LoadTime) {
    $b = [System.IO.File]::ReadAllBytes($Path)
    $pe = [BitConverter]::ToInt32($b, 0x3C)
    if ([BitConverter]::ToUInt32($b, $pe) -ne 0x4550) { throw "$Path is not a PE file" }
    $sections = [BitConverter]::ToUInt16($b, $pe + 6)
    $optSize = [BitConverter]::ToUInt16($b, $pe + 20)
    $opt = $pe + 24
    # Data directories follow the PE32+ (0x20B) or PE32 optional header fields.
    $dirs = if ([BitConverter]::ToUInt16($b, $opt) -eq 0x20B) { $opt + 112 } else { $opt + 96 }
    $secTable = $opt + $optSize
    $toOffset = {
        param([uint32]$rva)
        for ($i = 0; $i -lt $sections; $i++) {
            $s = $secTable + 40 * $i
            $va = [BitConverter]::ToUInt32($b, $s + 12)
            $size = [Math]::Max([BitConverter]::ToUInt32($b, $s + 8), [BitConverter]::ToUInt32($b, $s + 16))
            if ($rva -ge $va -and $rva -lt $va + $size) { return [int]($rva - $va + [BitConverter]::ToUInt32($b, $s + 20)) }
        }
        throw "RVA $rva of $Path is outside all sections"
    }
    $names = New-Object System.Collections.Generic.List[string]
    # Directory 1: imports (20-byte descriptors, name RVA at +12).
    # Directory 13: delay-load imports (32-byte descriptors, name RVA at +4).
    foreach ($d in @(@(1, 20, 12), @(13, 32, 4))) {
        if ($LoadTime -and $d[0] -ne 1) { continue }
        $rva = [BitConverter]::ToUInt32($b, $dirs + 8 * $d[0])
        if ($rva -eq 0) { continue }
        $o = & $toOffset $rva
        while ($true) {
            $nameRva = [BitConverter]::ToUInt32($b, $o + $d[2])
            if ($nameRva -eq 0) { break }
            $n = & $toOffset $nameRva
            $e = $n
            while ($b[$e] -ne 0) { $e++ }
            $names.Add([System.Text.Encoding]::ASCII.GetString($b, $n, $e - $n))
            $o += $d[1]
        }
    }
    return $names
}

# DLLs that connect a process to win32k when they load. rustomium.exe must
# delay-load them (WIN32K_DLLS in apps/browser/build.rs): otherwise no renderer
# can turn win32k system calls off, and all run with a weaker sandbox.
$Win32kDlls = @('d3d11', 'dxgi', 'user32', 'gdi32', 'imm32', 'dwmapi', 'uxtheme', 'shell32', 'ole32', 'comctl32', 'comdlg32')

function Test-Win32kImports([string]$Path) {
    $bad = @(Get-PeImports $Path -LoadTime | Where-Object { $Win32kDlls -contains ($_.ToLowerInvariant() -replace '\.dll$', '') })
    if ($bad.Count -gt 0) {
        throw "$Path loads $($bad -join ', ') at startup, which breaks the renderers' win32k lockdown: add it to WIN32K_DLLS in apps/browser/build.rs"
    }
}

function Test-SystemImports([string]$Path) {
    $imports = @(Get-PeImports $Path | ForEach-Object { $_.ToLowerInvariant() } | Sort-Object -Unique)
    if ($imports.Count -eq 0) { throw "no imports found in $Path (cannot parse it?)" }
    $bad = @($imports | Where-Object {
            $base = $_ -replace '\.dll$', ''
            -not ($SystemDlls -contains $base -or $base -like 'api-ms-win-core-*')
        })
    Write-Host "    $(Split-Path -Leaf $Path): $($imports -join ', ')"
    if ($bad.Count -gt 0) {
        throw "$Path imports DLLs that are not part of Windows: $($bad -join ', ') (is the C runtime linked statically? see .cargo/config.toml)"
    }
}

foreach ($p in $Path) {
    $full = (Resolve-Path -LiteralPath $p).Path
    Test-SystemImports $full
    if ((Split-Path -Leaf $full) -eq 'rustomium.exe') { Test-Win32kImports $full }
}