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

Audio and video
---------------
WebM/MP4 with VP8, VP9, AV1, Opus, Vorbis, FLAC, MP3 and WAV are decoded
by code built into rustOmium. H.264, HEVC and AAC are not: as Firefox does,
rustOmium uses your distribution's FFmpeg libraries for them, loaded at run
time (libavcodec.so.58 to .62, i.e. FFmpeg 4 to 8). The AppImage contains no
FFmpeg and starts without it; those formats are then reported as
unsupported. To enable them, install FFmpeg's libraries, for example:
  Debian/Ubuntu:  sudo apt install ffmpeg     (or just libavcodec61)
  Fedora:         the ffmpeg-libs package from RPM Fusion (Fedora's own
                  ffmpeg-free lacks the H.264, HEVC and AAC decoders)
  Arch:           sudo pacman -S ffmpeg
Decoding is done in software, inside the sandboxed media process (no
VA-API). RUSTOMIUM_NO_FFMPEG=1 turns FFmpeg off.

Sound goes to ALSA's default device (libasound.so.2). On PipeWire and
PulseAudio desktops that is the sound server, through the pipewire-alsa or
alsa-plugins-pulseaudio plugin most distributions install by default.

When rustOmium is started without a terminal (from a desktop launcher), its
messages go to a log file in $XDG_STATE_HOME/rustomium/logs (usually
~/.local/state/rustomium/logs), including a line naming the module of a
native crash; fatal errors are shown with zenity or kdialog if installed.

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
