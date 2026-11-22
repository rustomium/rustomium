rustOmium @VERSION@ for Linux (x86_64, AppImage)
================================================

rustOmium is an open-source web browser written in Rust, with its own HTML/CSS
rendering engine and its own JavaScript engine. This is an early, unsigned
development build: expect missing features and bugs.

Requirements: x86_64 Linux with glibc >= @GLIBC@, Wayland or X11, a GPU with
Vulkan support for the window (headless screenshots use the CPU). Fonts are
found through fontconfig (libfontconfig.so.1) when it is installed.

Running
-------
    chmod +x rustOmium-@VERSION@-x86_64.AppImage
    ./rustOmium-@VERSION@-x86_64.AppImage [options] [url]

Without FUSE (containers, WSL): add --appimage-extract-and-run as the first
argument, or run --appimage-extract and start squashfs-root/AppRun.

<url> may be a URL, a host name (example.com), a local file path or search
terms. Without it, the new tab page opens.

Useful options (--help prints all):
  --version                 print the version and exit
  --screenshot <file.png>   render headlessly to a PNG and exit (no display
                            needed); also --width, --height, --scale, --dark,
                            --content-only, --full-page, --timeout <ms>
  --search-url <template>   omnibox search provider, %s is the query
  --disable-javascript      do not run page scripts
  --enable-logging          print page console messages and errors to stderr
  --single-process          run renderers and the network service as threads
                            (debugging: no sandbox, no process isolation)
  --no-sandbox              separate processes without the OS sandbox
  --native-frame            use the window manager's title bar

Renderers and the network service are separate processes started from the
same binary and sandboxed with seccomp, Landlock and namespaces where the
kernel allows it (best effort).

Data and privacy
----------------
rustOmium keeps your profile (history, bookmarks, cookies, site data, open
tabs, settings) in $XDG_DATA_HOME/rustomium/default (usually
~/.local/share/rustomium/default). --profile <dir> uses another directory;
--incognito keeps nothing on disk. Stored cookie values are encrypted; on
Linux the key is kept in a file readable only by you (Cookies.key, mode 0600).
Portable mode (a file named "portable" next to the executable, profile in
"Data" next to it) is meant for the Windows ZIP; for the AppImage use
--profile.

Licence
-------
rustOmium is licensed under the MIT License or the Apache License 2.0, at
your option (LICENSE-MIT, LICENSE-APACHE). It contains third-party software
and data under their own licences; see THIRD-PARTY-NOTICES.txt.
