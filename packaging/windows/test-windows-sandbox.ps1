<#
.SYNOPSIS
    Tests the latest rustOmium portable ZIP on a clean Windows in Windows Sandbox.

.DESCRIPTION
    1. Finds the newest rustomium-*-windows-x64-portable.zip (in target\package of
       this repository and of the worktrees next to it, ..\rustOmium-wt\*\target\package),
       or takes -Zip.
    2. Creates a fresh test folder (default %TEMP%\rustomium-sandbox-<date-time>) with
         pkg\       the ZIP (and the installer of the same version, with -Installer)
         test\      sandbox-test.ps1 (the clean-machine test in packaging\windows\sandbox)
         results\   what the test writes: results.txt, logs, screenshots, events.txt
         rustomium-sandbox.wsb
    3. Starts Windows Sandbox with that configuration. At logon the sandbox runs
       sandbox-test.ps1: extract the ZIP, --version of both executables, headless page
       and UI screenshots, the window for 8 s (GPU path, then --disable-gpu), crash
       codes decoded, and the crashes Windows recorded (events.txt).
    4. Waits for the results and prints results.txt (unless -NoWait).

    Windows Sandbox must be enabled once, as administrator, followed by a reboot:
        Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM -All
    Only one sandbox can run at a time. Nothing in the sandbox persists after it closes;
    the results folder on the host does. Windows PowerShell 5.1 compatible.

.PARAMETER Zip
    The portable ZIP to test instead of the newest one found.
.PARAMETER WorkDir
    The test folder to create (must not exist yet).
.PARAMETER Gpu
    Give the sandbox a virtual GPU (default: none, a basic display adapter like many VMs).
.PARAMETER Network
    Give the sandbox network access (default: none; the test uses a local page).
.PARAMETER Installer
    Also test the installer (rustomium-<same version>-windows-x64-setup.exe next to the ZIP).
.PARAMETER NoWait
    Start the sandbox and return without waiting for the results.
.PARAMETER TimeoutMinutes
    How long to wait for the results (default 15).
.PARAMETER Close
    Close the sandbox when the results are in.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\test-windows-sandbox.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\test-windows-sandbox.ps1 -Gpu -Close
#>
[CmdletBinding()]
param(
    [string]$Zip,
    [string]$WorkDir,
    [switch]$Gpu,
    [switch]$Network,
    [switch]$Installer,
    [switch]$NoWait,
    [int]$TimeoutMinutes = 15,
    [switch]$Close
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

$sandboxExe = Join-Path $env:SystemRoot 'System32\WindowsSandbox.exe'
if (-not (Test-Path -LiteralPath $sandboxExe)) {
    throw "Windows Sandbox is not available. Enable it as administrator and reboot:`n    Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM -All"
}
if (Get-Process -Name 'WindowsSandboxClient', 'WindowsSandboxRemoteSession' -ErrorAction SilentlyContinue) {
    throw 'A Windows Sandbox is already running; close it first (only one can run at a time).'
}

# --- 1. the ZIP ---------------------------------------------------------------
if ($Zip) {
    $zipItem = Get-Item -LiteralPath $Zip
} else {
    $dirs = @(Join-Path $Repo 'target\package')
    $wt = Join-Path (Split-Path $Repo -Parent) 'rustOmium-wt'
    if (Test-Path -LiteralPath $wt) {
        $dirs += Get-ChildItem -LiteralPath $wt -Directory | ForEach-Object { Join-Path $_.FullName 'target\package' }
    }
    $zipItem = $dirs | Where-Object { Test-Path -LiteralPath $_ } |
        ForEach-Object { Get-ChildItem -LiteralPath $_ -Filter 'rustomium-*-windows-x64*-portable.zip' -File } |
        Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $zipItem) { throw "No portable ZIP found in:`n  $($dirs -join "`n  ")`nBuild one with packaging\windows\package.ps1 -Portable" }
}
Write-Host "ZIP:     $($zipItem.FullName)"
Write-Host "         built $($zipItem.LastWriteTime), $([math]::Round($zipItem.Length / 1MB, 1)) MB"

# --- 2. the test folder -------------------------------------------------------
if (-not $WorkDir) { $WorkDir = Join-Path $env:TEMP ('rustomium-sandbox-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) }
if (Test-Path -LiteralPath $WorkDir) { throw "$WorkDir already exists" }
$pkg = Join-Path $WorkDir 'pkg'
$test = Join-Path $WorkDir 'test'
$results = Join-Path $WorkDir 'results'
New-Item -ItemType Directory -Path $pkg, $test, $results | Out-Null
$WorkDir = (Resolve-Path -LiteralPath $WorkDir).Path

# sandbox-test.ps1 finds the ZIP by this name pattern.
$zipName = $zipItem.Name -replace '-windows-x64.*-portable\.zip$', '-windows-x64-portable.zip'
Copy-Item -LiteralPath $zipItem.FullName -Destination (Join-Path $pkg $zipName)
$setup = $null
if ($Installer) {
    $setupName = $zipItem.Name -replace '-portable\.zip$', '-setup.exe'
    $setup = Join-Path $zipItem.DirectoryName $setupName
    if (-not (Test-Path -LiteralPath $setup)) { throw "No installer next to the ZIP: $setup" }
    Copy-Item -LiteralPath $setup -Destination (Join-Path $pkg ($zipName -replace '-portable\.zip$', '-setup.exe'))
} else {
    'The installer is not tested in this run.' | Set-Content -LiteralPath (Join-Path $pkg 'portable-only.txt')
}
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'sandbox\sandbox-test.ps1') -Destination $test

$esc = { param($s) [System.Security.SecurityElement]::Escape($s) }
$wsb = @"
<Configuration>
  <vGPU>$(if ($Gpu) { 'Enable' } else { 'Disable' })</vGPU>
  <Networking>$(if ($Network) { 'Default' } else { 'Disable' })</Networking>
  <ClipboardRedirection>Disable</ClipboardRedirection>
  <MemoryInMB>4096</MemoryInMB>
  <MappedFolders>
    <MappedFolder>
      <HostFolder>$(& $esc $pkg)</HostFolder>
      <SandboxFolder>C:\pkg</SandboxFolder>
      <ReadOnly>true</ReadOnly>
    </MappedFolder>
    <MappedFolder>
      <HostFolder>$(& $esc $test)</HostFolder>
      <SandboxFolder>C:\test</SandboxFolder>
      <ReadOnly>true</ReadOnly>
    </MappedFolder>
    <MappedFolder>
      <HostFolder>$(& $esc $results)</HostFolder>
      <SandboxFolder>C:\results</SandboxFolder>
      <ReadOnly>false</ReadOnly>
    </MappedFolder>
  </MappedFolders>
  <LogonCommand>
    <Command>powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\test\sandbox-test.ps1</Command>
  </LogonCommand>
</Configuration>
"@
$wsbFile = Join-Path $WorkDir 'rustomium-sandbox.wsb'
[System.IO.File]::WriteAllText($wsbFile, $wsb, (New-Object System.Text.UTF8Encoding $false))
Write-Host "Folder:  $WorkDir"
Write-Host ("Sandbox: vGPU {0}, network {1}, installer {2}" -f $(if ($Gpu) { 'on' } else { 'off' }), $(if ($Network) { 'on' } else { 'off' }), $(if ($Installer) { 'tested' } else { 'skipped' }))

# --- 3. run -------------------------------------------------------------------
Start-Process -FilePath $sandboxExe -ArgumentList "`"$wsbFile`""
if ($NoWait) {
    Write-Host "Started. Results will be in $results (done.txt is written last)."
    return
}

# --- 4. results ---------------------------------------------------------------
Write-Host "Waiting for the results (up to $TimeoutMinutes minutes)..."
$done = Join-Path $results 'done.txt'
$deadline = (Get-Date).AddMinutes($TimeoutMinutes)
while (-not (Test-Path -LiteralPath $done)) {
    if ((Get-Date) -gt $deadline) { throw "No results after $TimeoutMinutes minutes; see $results" }
    Start-Sleep -Seconds 5
}
Start-Sleep -Seconds 1
Write-Host ''
Get-Content -LiteralPath (Join-Path $results 'results.txt') | ForEach-Object {
    $color = if ($_ -like 'FAIL*') { 'Red' } elseif ($_ -like 'PASS*') { 'Green' } else { 'Gray' }
    Write-Host $_ -ForegroundColor $color
}
$events = Join-Path $results 'events.txt'
if (Test-Path -LiteralPath $events) {
    Write-Host "`nCrashes recorded by Windows:" -ForegroundColor Yellow
    Get-Content -LiteralPath $events | Select-Object -First 40 | ForEach-Object { Write-Host $_ }
}
Write-Host "`nAll logs and screenshots: $results"

if ($Close) {
    Get-Process -Name 'WindowsSandboxClient', 'WindowsSandboxRemoteSession', 'WindowsSandbox' -ErrorAction SilentlyContinue |
        Stop-Process -Force -ErrorAction SilentlyContinue
}
$fails = [int](Get-Content -LiteralPath $done)
if ($fails -gt 0) { exit 1 }
