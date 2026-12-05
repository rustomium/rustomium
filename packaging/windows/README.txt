rustOmium @VERSION@ for Windows (x64)
=====================================

rustOmium is an open-source web browser written in Rust, with its own HTML/CSS
rendering engine and its own JavaScript engine. This is an early, unsigned
development build: expect missing features and bugs. Windows SmartScreen may
warn that the publisher is unknown ("More info" > "Run anyway").

Requirements: Windows 10 (22H2) or Windows 11, x64. Nothing else: the Visual
C++ runtime is built in. The window is drawn with the GPU (Direct3D 12 or
Vulkan); without a usable GPU or driver (virtual machines, Remote Desktop,
Windows Sandbox) rustOmium uses WARP, the software Direct3D 12 renderer of
Windows, or else draws on the CPU. --disable-gpu forces the CPU.

Running
-------
Portable ZIP: extract the folder anywhere and run rustomium.exe. Nothing needs
to be installed. Installer: use the Start-menu shortcut "rustOmium".

Your data (history, bookmarks, cookies, site data, open tabs) is kept in
%LOCALAPPDATA%\rustOmium\User Data\Default. Portable mode: if a file named
"portable" (empty is fine) is next to rustomium.exe, the data is kept in a
"Data" folder next to it instead. --profile <dir> picks another folder;
--incognito keeps nothing on disk.

    rustomium.exe [options] [url]

<url> may be a URL, a host name (example.com), a local file path or search
terms. Without it, the new tab page opens.

Useful options (rustomium.exe --help prints all):
  --version                 print the version and exit
  --screenshot <file.png>   render headlessly to a PNG and exit (the page at
                            <url>, or the browser UI without a URL); also
                            --width, --height, --scale, --dark, --content-only,
                            --full-page, --timeout <ms>
  --search-engine <name>    choose the omnibox search engine (google, bing,
                            duckduckgo, brave, startpage, ecosia, or an
                            https:// address with %s); also in
                            rustomium://settings
  --search-url <template>   search provider for this run only, %s is the query
  --disable-javascript      do not run page scripts
  --enable-logging          print page console messages and errors to stderr
  --single-process          run renderers and the network service as threads
                            (debugging: no sandbox, no process isolation)
  --no-sandbox              separate processes without the OS sandbox
  --native-frame            use the Windows title bar instead of tabs in it
  --disable-gpu             draw the window on the CPU (if the GPU driver
                            misbehaves); RUSTOMIUM_GPU=warp tries only WARP

Example:
    rustomium-cli.exe --screenshot page.png --content-only C:\path\to\page.html

Command line: rustomium.exe is a windowed program, so cmd.exe and PowerShell
do not wait for it (its output still appears in the terminal, after the
prompt). For scripts and command-line use, run rustomium-cli.exe with the
same options instead: it waits for rustomium.exe and returns its exit code,
and its output can be captured or redirected in PowerShell (that of
rustomium.exe cannot). Git Bash waits for either.

Problems: if rustOmium cannot start or crashes, a message box names the log
file it wrote, in %LOCALAPPDATA%\rustOmium\logs (the last 10 runs started
without a terminal are kept). Please attach it to bug reports.

Process model and sandbox
-------------------------
By default each tab's renderer and the network service run as separate,
sandboxed processes started from the same rustomium.exe (renderers in an
AppContainer). The sandboxed renderers must be able to read the folder that
contains rustomium.exe: the installer grants "ALL APPLICATION PACKAGES" read
access to the install folder; the portable build grants its sandbox read
access itself on first start (this needs a folder whose permissions you can
change, e.g. one in your user profile). If renderers cannot start from a folder such as a network share,
use --no-sandbox, or move the folder.

Data and privacy
----------------
At this stage rustOmium keeps no profile on disk: history, cookies, cache and
settings live in memory and are discarded when the browser exits. Nothing is
written next to rustomium.exe or in your user profile, apart from the Windows
AppContainer profile "rustomium.sandbox.strict" that the sandbox registers
(removed by the uninstaller). The portable build is therefore fully portable.
Diagnostic logs (error messages, which may include page addresses) of runs
started without a terminal are written to %LOCALAPPDATA%\rustOmium\logs;
the uninstaller removes them.

Licence
-------
rustOmium is licensed under the MIT License or the Apache License 2.0, at
your option (LICENSE-MIT, LICENSE-APACHE). It contains third-party software
and data under their own licences; see THIRD-PARTY-NOTICES.txt.
dxcompiler.dll and dxil.dll are the Microsoft DirectX Shader Compiler, with
which rustOmium compiles its Direct3D 12 shaders; they are licensed under the
terms in licenses\DirectXShaderCompiler (rustOmium works without them, using
the slower compiler built into Windows).
