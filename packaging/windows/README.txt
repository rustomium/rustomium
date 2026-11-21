rustOmium @VERSION@ for Windows (x64)
=====================================

rustOmium is an open-source web browser written in Rust, with its own HTML/CSS
rendering engine and its own JavaScript engine. This is an early, unsigned
development build: expect missing features and bugs. Windows SmartScreen may
warn that the publisher is unknown ("More info" > "Run anyway").

Requirements: Windows 10 (22H2) or Windows 11, x64, a GPU with Direct3D 12 or
Vulkan support for the window (headless screenshots use the CPU).

Running
-------
Portable ZIP: extract the folder anywhere and run rustomium.exe. Nothing needs
to be installed. Installer: use the Start-menu shortcut "rustOmium".

    rustomium.exe [options] [url]

<url> may be a URL, a host name (example.com), a local file path or search
terms. Without it, the new tab page opens.

Useful options (rustomium.exe --help prints all):
  --version                 print the version and exit
  --screenshot <file.png>   render headlessly to a PNG and exit (the page at
                            <url>, or the browser UI without a URL); also
                            --width, --height, --scale, --dark, --content-only,
                            --full-page, --timeout <ms>
  --search-url <template>   omnibox search provider, %s is the query
                            (default https://duckduckgo.com/?q=%s)
  --disable-javascript      do not run page scripts
  --enable-logging          print page console messages and errors to stderr
  --single-process          run renderers and the network service as threads
                            (debugging: no sandbox, no process isolation)
  --no-sandbox              separate processes without the OS sandbox
  --native-frame            use the Windows title bar instead of tabs in it

Example:
    rustomium.exe --screenshot page.png --content-only C:\path\to\page.html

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

Licence
-------
rustOmium is licensed under the MIT License or the Apache License 2.0, at
your option (LICENSE-MIT, LICENSE-APACHE). It contains third-party software
and data under their own licences; see THIRD-PARTY-NOTICES.txt.
