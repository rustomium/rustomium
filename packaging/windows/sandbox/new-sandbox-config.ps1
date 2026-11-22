<#
.SYNOPSIS
    Writes target\package\rustomium-sandbox.wsb: a Windows Sandbox configuration that
    tests the packages in target\package on a clean Windows.

.DESCRIPTION
    Windows Sandbox (Windows 10/11 Pro, Enterprise or Education) must be enabled once,
    as administrator, followed by a reboot:
        Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM
    Then build the packages (package.ps1), run this script, and open the .wsb file
    (double-click, or `start target\package\rustomium-sandbox.wsb`). The sandbox maps
      target\package                  -> C:\pkg      (read-only)
      packaging\windows\sandbox       -> C:\test     (read-only)
      target\package\sandbox-results  -> C:\results  (writable)
    runs C:\test\sandbox-test.ps1 at logon (no network, no vGPU: a basic display
    adapter) and writes results.txt and done.txt to target\package\sandbox-results.
    Close the sandbox when done.txt appears; nothing persists.

.PARAMETER Wait
    Start the sandbox and wait (up to -TimeoutMinutes) for done.txt, then print results.txt.
#>
[CmdletBinding()]
param([switch]$Wait, [int]$TimeoutMinutes = 15)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$pkg = Join-Path $Repo 'target\package'
$results = Join-Path $pkg 'sandbox-results'
New-Item -ItemType Directory -Force -Path $results | Out-Null
Remove-Item -LiteralPath (Join-Path $results 'done.txt') -ErrorAction SilentlyContinue
$esc = { param($s) [System.Security.SecurityElement]::Escape($s) }
$wsb = @"
<Configuration>
  <vGPU>Disable</vGPU>
  <Networking>Disable</Networking>
  <ClipboardRedirection>Disable</ClipboardRedirection>
  <MemoryInMB>4096</MemoryInMB>
  <MappedFolders>
    <MappedFolder>
      <HostFolder>$(& $esc $pkg)</HostFolder>
      <SandboxFolder>C:\pkg</SandboxFolder>
      <ReadOnly>true</ReadOnly>
    </MappedFolder>
    <MappedFolder>
      <HostFolder>$(& $esc $PSScriptRoot)</HostFolder>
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
$file = Join-Path $pkg 'rustomium-sandbox.wsb'
[System.IO.File]::WriteAllText($file, $wsb, (New-Object System.Text.UTF8Encoding $false))
Write-Host "Wrote $file"

if ($Wait) {
    $sandbox = Join-Path $env:SystemRoot 'System32\WindowsSandbox.exe'
    if (-not (Test-Path -LiteralPath $sandbox)) { throw 'Windows Sandbox is not enabled (see the description of this script)' }
    Start-Process -FilePath $file
    $deadline = (Get-Date).AddMinutes($TimeoutMinutes)
    while (-not (Test-Path -LiteralPath (Join-Path $results 'done.txt'))) {
        if ((Get-Date) -gt $deadline) { throw "no results after $TimeoutMinutes minutes (see $results)" }
        Start-Sleep -Seconds 5
    }
    Get-Content -LiteralPath (Join-Path $results 'results.txt')
}
