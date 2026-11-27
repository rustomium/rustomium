<#
.SYNOPSIS
    Clean-machine test of the rustOmium Windows packages, run inside Windows Sandbox.

.DESCRIPTION
    Started by the LogonCommand of the .wsb file that new-sandbox-config.ps1 writes.
    Windows Sandbox is a fresh Windows without the Visual C++ runtime, Visual Studio
    or GPU drivers (vGPU is disabled in the config: a basic display adapter, so the
    window uses WARP or the CPU). The packages are mapped read-only at C:\pkg; the
    results go to C:\results (mapped to target\package\sandbox-results on the host):

      1. portable ZIP: extract, --version, a headless page screenshot, the window
         for a few seconds (default path, then --disable-gpu)
      2. installer: silent per-user install, screenshot, silent uninstall
      3. results.txt (PASS/FAIL per step), logs and screenshots; done.txt last

    Windows PowerShell 5.1 compatible.
#>
$ErrorActionPreference = 'Continue'
# RUSTOMIUM_TEST_PKG / RUSTOMIUM_TEST_OUT run the same test outside the sandbox.
$pkg = if ($env:RUSTOMIUM_TEST_PKG) { $env:RUSTOMIUM_TEST_PKG } else { 'C:\pkg' }
$out = if ($env:RUSTOMIUM_TEST_OUT) { $env:RUSTOMIUM_TEST_OUT } else { 'C:\results' }
New-Item -ItemType Directory -Force -Path $out | Out-Null
Get-ChildItem -LiteralPath $out -File -ErrorAction SilentlyContinue | Remove-Item -Force
$report = Join-Path $out 'results.txt'
function Write-Result([string]$Step, [bool]$Ok, [string]$Detail = '') {
    $line = '{0}  {1}  {2}' -f $(if ($Ok) { 'PASS' } else { 'FAIL' }), $Step, $Detail
    Add-Content -LiteralPath $report -Value $line
    Write-Host $line
}

# Run an executable with arguments, wait (with a timeout), capture stdout/stderr.
function Invoke-Logged([string]$Name, [string]$Exe, [string[]]$Arguments, [int]$TimeoutSec = 120) {
    $so = Join-Path $out "$Name.stdout.txt"
    $se = Join-Path $out "$Name.stderr.txt"
    $quoted = $Arguments | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }
    $p = Start-Process -FilePath $Exe -ArgumentList $quoted -RedirectStandardOutput $so -RedirectStandardError $se -PassThru -NoNewWindow
    # Windows PowerShell 5.1 reports no ExitCode unless the handle was opened early.
    $null = $p.Handle
    if (-not $p.WaitForExit($TimeoutSec * 1000)) {
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        return -999
    }
    return $p.ExitCode
}

# An exit code as text; crashes (NTSTATUS codes) also in hex with their name.
function Format-Exit([int]$Code) {
    if ($Code -ge 0 -or $Code -eq -999) { return "$Code" }
    $hex = '0x{0:X8}' -f $Code
    $names = @{
        '0xC0000005' = 'access violation'; '0xC000001D' = 'illegal instruction';
        '0xC0000135' = 'DLL not found'; '0xC0000139' = 'entry point not found';
        '0xC0000409' = 'stack buffer overrun / fail fast'; '0xC00000FD' = 'stack overflow';
        '0xC0000142' = 'DLL initialization failed'; '0xC0000374' = 'heap corruption';
        '0xC000007B' = 'invalid image format'
    }
    $name = $names[$hex]
    if ($name) { return "$Code ($hex $name)" } else { return "$Code ($hex)" }
}

"rustOmium clean-machine test, $(Get-Date -Format s)" | Set-Content -LiteralPath $report
$os = Get-CimInstance Win32_OperatingSystem
Add-Content -LiteralPath $report -Value "OS: $($os.Caption) $($os.Version)"
$gpus = (Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name }) -join '; '
Add-Content -LiteralPath $report -Value "Display adapters: $gpus"
$vc = Test-Path "$env:SystemRoot\System32\vcruntime140.dll"
Add-Content -LiteralPath $report -Value "vcruntime140.dll present in System32: $vc"

$page = Join-Path $env:TEMP 'rustomium-test.html'
@'
<!doctype html>
<html><head><meta charset="utf-8"><title>Sandbox test</title>
<style>body{font:16px system-ui;margin:24px} .box{width:200px;height:80px;background:#2a7;border-radius:8px}</style>
</head><body><h1>Hello from Windows Sandbox</h1><p id="p">JavaScript did not run.</p><div class="box"></div>
<script>document.getElementById('p').textContent = 'JavaScript ran: ' + (6 * 7);</script>
</body></html>
'@ | Set-Content -LiteralPath $page -Encoding utf8

# --- 1. portable ZIP ---------------------------------------------------------
$zip = Get-ChildItem -LiteralPath $pkg -Filter 'rustomium-*-windows-x64-portable.zip' | Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $zip) {
    Write-Result 'portable: find ZIP' $false "no portable ZIP in $pkg"
} else {
    $dest = Join-Path $env:TEMP 'rustomium-portable-test'
    if (Test-Path $dest) { Remove-Item -LiteralPath $dest -Recurse -Force }
    Expand-Archive -LiteralPath $zip.FullName -DestinationPath $dest -Force
    $dir = Get-ChildItem -LiteralPath $dest -Directory | Select-Object -First 1
    $exe = Join-Path $dir.FullName 'rustomium.exe'
    $cli = Join-Path $dir.FullName 'rustomium-cli.exe'
    Write-Result 'portable: extract' (Test-Path $exe) $zip.Name

    $code = Invoke-Logged 'portable-version' $cli @('--version')
    $v = (Get-Content -Raw (Join-Path $out 'portable-version.stdout.txt') -ErrorAction SilentlyContinue)
    Write-Result 'portable: rustomium-cli --version' ($code -eq 0 -and $v -match 'rustOmium/') "exit $(Format-Exit $code), $("$v".Trim())"

    $code = Invoke-Logged 'portable-version-gui' $exe @('--version')
    $v = (Get-Content -Raw (Join-Path $out 'portable-version-gui.stdout.txt') -ErrorAction SilentlyContinue)
    Write-Result 'portable: rustomium --version (redirected)' ($code -eq 0 -and $v -match 'rustOmium/') "exit $(Format-Exit $code)"

    $png = Join-Path $out 'portable-page.png'
    $code = Invoke-Logged 'portable-screenshot' $cli @('--screenshot', $png, '--content-only', '--width', '800', '--height', '600', $page)
    Write-Result 'portable: page screenshot (multi-process, sandboxed)' ($code -eq 0 -and (Test-Path $png)) "exit $(Format-Exit $code)"

    $png = Join-Path $out 'portable-ui.png'
    $code = Invoke-Logged 'portable-screenshot-ui' $cli @('--screenshot', $png)
    Write-Result 'portable: browser UI screenshot' ($code -eq 0 -and (Test-Path $png)) "exit $(Format-Exit $code)"

    # The window: default path (expect WARP or CPU here), then forced CPU.
    foreach ($mode in @(@('window-auto', @()), @('window-cpu', @('--disable-gpu')))) {
        $code = Invoke-Logged ("portable-" + $mode[0]) $exe ($mode[1] + @('--exit-after', '8000', $page)) 60
        $log = Get-Content -Raw (Join-Path $out ("portable-" + $mode[0] + '.stderr.txt')) -ErrorAction SilentlyContinue
        $path = if ("$log" -match 'window \S+ @\S+ on (.+)') { $Matches[1].Trim() } else { '?' }
        $frame = "$log" -match 'first frame presented'
        Write-Result ("portable: " + $mode[0]) ($code -eq 0 -and $frame) "exit $(Format-Exit $code), rendering: $path"
    }
}

# --- 2. installer ------------------------------------------------------------
$setup = Get-ChildItem -LiteralPath $pkg -Filter 'rustomium-*-windows-x64-setup.exe' | Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $setup -and (Test-Path -LiteralPath (Join-Path $pkg 'portable-only.txt'))) {
    Add-Content -LiteralPath $report -Value 'SKIP  installer: portable-only test'
} elseif (-not $setup) {
    Write-Result 'installer: find setup' $false "no installer in $pkg"
} else {
    $inst = Join-Path $env:LOCALAPPDATA 'Programs\rustOmium-test'
    $p = Start-Process -FilePath $setup.FullName -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/CURRENTUSER', '/TASKS=registerbrowser', "/DIR=`"$inst`"", "/LOG=`"$(Join-Path $out 'install.log')`"" -Wait -PassThru
    $exe = Join-Path $inst 'rustomium.exe'
    Write-Result 'installer: silent per-user install' ($p.ExitCode -eq 0 -and (Test-Path $exe)) "exit $($p.ExitCode)"
    if (Test-Path $exe) {
        $png = Join-Path $out 'installed-page.png'
        $code = Invoke-Logged 'installed-screenshot' (Join-Path $inst 'rustomium-cli.exe') @('--screenshot', $png, '--content-only', $page)
        Write-Result 'installer: page screenshot' ($code -eq 0 -and (Test-Path $png)) "exit $(Format-Exit $code)"
        $reg = Test-Path 'HKCU:\Software\Clients\StartMenuInternet\rustOmium'
        Write-Result 'installer: browser registration' $reg ''
        $u = Start-Process -FilePath (Join-Path $inst 'unins000.exe') -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES' -Wait -PassThru
        Start-Sleep -Seconds 3
        $gone = -not (Test-Path $exe) -and -not (Test-Path 'HKCU:\Software\Clients\StartMenuInternet\rustOmium')
        Write-Result 'installer: silent uninstall' ($u.ExitCode -eq 0 -and $gone) "exit $($u.ExitCode)"
    }
}

# Crashes Windows recorded (faulting module and exception code), for failures
# that leave no log of their own.
$events = Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'Application Error', 'Windows Error Reporting' } -MaxEvents 20 -ErrorAction SilentlyContinue |
    Where-Object { $_.Message -match 'rustomium' }
if ($events) {
    $events | Format-List TimeCreated, ProviderName, Id, Message | Out-String -Width 200 | Set-Content -LiteralPath (Join-Path $out 'events.txt')
    Add-Content -LiteralPath $report -Value "Crash events: $(@($events).Count) (see events.txt)"
}

$fails = @(Get-Content -LiteralPath $report | Where-Object { $_ -like 'FAIL*' }).Count
Add-Content -LiteralPath $report -Value "Finished $(Get-Date -Format s): $fails failure(s)"
"$fails" | Set-Content -LiteralPath (Join-Path $out 'done.txt')
