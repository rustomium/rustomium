# Packaging

Scripts that turn a release build of the `rustomium` binary into distributable packages
(requirement PLT-007; MSI/MSIX, `.deb`/`.rpm`/Flatpak and macOS `.dmg` are not done yet).

| Package | Script | Output (in `target/package/`) |
|---|---|---|
| Windows portable ZIP | `packaging/windows/package.ps1 -Portable` | `rustomium-<ver>-windows-x64-portable.zip` |
| Windows installer (Inno Setup) | `packaging/windows/package.ps1 -Installer` | `rustomium-<ver>-windows-x64-setup.exe` |
| Linux AppImage (x86_64) | `packaging/linux/build-appimage.sh` | `rustOmium-<ver>-x86_64.AppImage` |
| All of the above + `SHA256SUMS.txt` | `packaging/package-all.ps1` (Windows host with WSL) | |

`<ver>` defaults to the version of the `rustomium` package (`cargo metadata`): the app has
its own version in `apps/browser/Cargo.toml` (currently `0.1.0-alpha.6`), used by
`--version`, the Windows version resource (`apps/browser/build.rs`), the file names and the
installer. The library crates keep the workspace version.

Everything the browser needs at runtime (Inter font, user-agent stylesheets, Public Suffix
List, ICU data) is compiled into the executable, so each package contains just the binary,
`LICENSE-MIT`, `LICENSE-APACHE`, `THIRD-PARTY-NOTICES.txt` and a `README.txt` (on Windows also
`rustomium-cli.exe`, see below, and the DirectX Shader Compiler, see
[Third-party binaries](#third-party-binaries-windows)).

**Profiles and portable mode.** The browser keeps its profile (history, bookmarks, cookies,
site storage, session, preferences) in `%LOCALAPPDATA%\rustOmium\User Data\Default` on
Windows, `$XDG_DATA_HOME/rustomium/default` on Linux and
`~/Library/Application Support/rustOmium/Default` on macOS, or in the directory given with
`--profile <dir>`. If a file named `portable` sits next to the executable, the profile lives
in a `Data` folder next to it instead, so a USB stick carries the whole browser. Build the
Windows portable ZIP with that marker with `package.ps1 -Portable -PortableMarker` (without
the flag the ZIP uses the per-user profile; users can also create the empty file themselves).
`--incognito` keeps everything in memory.

## Windows runtime requirements

The Windows packages must run on a clean Windows 10 22H2 / 11 without anything installed:

- **No Visual C++ runtime**: `.cargo/config.toml` links the C runtime statically
  (`+crt-static`, also for C code built by `cc`, e.g. `ring`). `package.ps1` and the CI
  Windows job run `packaging/windows/check-imports.ps1`, which reads the import tables of the
  executables and fails on any DLL that is not part of Windows (e.g. `VCRUNTIME140.dll`,
  `api-ms-win-crt-*`). The oxide-js C API DLL built in this workspace uses the static CRT too.
- **No console window**: `rustomium.exe` is a GUI-subsystem program. Command-line modes
  (`--version`, `--help`, `--screenshot`, `--enable-logging`, usage errors) attach to the
  console of the terminal that started them. cmd.exe and PowerShell do not *wait* for GUI
  programs, though, and PowerShell does not even capture or redirect their output
  (`$v = & rustomium.exe --version` is empty), so the packages include
  **`rustomium-cli.exe`**, a tiny console front end that runs `rustomium.exe` with the same
  arguments and handles, waits and returns its exit code: use it in scripts and from
  PowerShell. Redirection in cmd.exe (`> file`), Git Bash (which waits for either) and
  `Start-Process -Wait -RedirectStandardOutput` work with `rustomium.exe` too. Child
  processes (renderers, network service) are the same executable and never open a window
  (`CREATE_NO_WINDOW`).
- **No GPU needed**: the window renderer (`crates/gfx/src/window.rs`) tries a hardware
  adapter (D3D12 with the bundled DXC shader compiler, or the FXC compiler from
  `d3dcompiler_47.dll`, which ships with Windows, if DXC is missing or does not load; or
  Vulkan if `vulkan-1.dll` exists), with **WARP** (the D3D12
  software adapter of Windows) only if asked for, then the **CPU** (Vello CPU, copied to the
  window with `softbuffer`/GDI). WARP is not tried automatically: its shader JIT crashes the
  process (access violation in `d3d10warp.dll`) on some of Vello's compute shaders, and it is
  no faster than the CPU renderer. The path in use is logged (`rustomium: window … on
  <path>`). `--disable-gpu` or `RUSTOMIUM_GPU=cpu` force the CPU; `RUSTOMIUM_GPU=gpu`
  (hardware, then CPU) and `RUSTOMIUM_GPU=warp` (WARP, then CPU) select the adapters. A lost GPU device
  (driver reset/update) is recreated once, then the window falls back to the CPU
  (`RUSTOMIUM_TEST_GPU_LOSS=<frames>` simulates a loss).
- **Crash reports**: started without a terminal (Explorer, Start menu), the browser writes
  its output and that of its child processes to
  `%LOCALAPPDATA%\rustOmium\logs\rustomium-<UTC time>-<pid>.log` (the newest 10 are kept;
  `RUSTOMIUM_LOG_DIR` overrides). A panic of the main thread or a fatal startup error shows
  a message box with the error and the log path (`RUSTOMIUM_TEST_CRASH=panic` triggers one
  for testing). Crashed renderers still show a sad tab. A start that dies inside the GPU
  driver (which cannot be caught) within its first seconds of GPU rendering is detected at
  the next start through `%LOCALAPPDATA%\rustOmium\gpu-status.txt`. Two such starts in a
  row move Windows from Vulkan (wgpu's first choice) to D3D12 only, two more (or two on
  other systems) to the CPU, until the next build — a new version, or another executable
  (the status names the version plus a build id from the executable's size and time) —
  or until a start with `RUSTOMIUM_GPU=gpu` succeeds. A single killed or crashed start
  changes nothing.
- **Scratch data for harnesses**: `RUSTOMIUM_DATA_DIR=<dir>` replaces
  `%LOCALAPPDATA%\rustOmium` (`$XDG_STATE_HOME/rustomium` and the default profile elsewhere):
  the default profile (`<dir>\User Data\Default`), the logs, `gpu-status.txt` and the codec
  probe go there. `cargo xtask` (bench, browse, sitecompat, testbench) starts the browser with
  `target\harness-data` and the browser's integration tests with `target\tmp\harness-data`, so a
  driver crash in a harness never moves the user's browser to D3D12 or the CPU. The tests that
  create wgpu devices (`rustomium-gfx`, `rustomium-webgl-gpu`) run one at a time, across test
  binaries too (a lock file in the temporary directory): the NVIDIA Vulkan driver crashes when
  instances are created concurrently.

### Third-party binaries (Windows)

The Windows packages ship one third-party binary component next to `rustomium.exe`, not
committed to git but downloaded by `packaging/windows/fetch-dxc.ps1` (which `package.ps1`
runs) from the official release, pinned by version and SHA-256:

| Files | Component | Source | Licence |
|---|---|---|---|
| `dxcompiler.dll`, `dxil.dll` (x64) | DirectX Shader Compiler (DXC) v1.9.2609 | [`dxc_2026_09_29.zip`](https://github.com/microsoft/DirectXShaderCompiler/releases/tag/v1.9.2609), sha256 `ad31b1fc8443175d204f77a611fdb3ef2ec42759bdc2f1167368de24a4a7e7f1` | DXC's source (`dxcompiler.dll`) is under the University of Illinois/NCSA licence (`LICENSE-LLVM.txt`, with `LICENCE-MIT.txt`); `dxil.dll` is closed source, under the Microsoft Software License Terms in `LICENSE-MS.txt` (the release does not say file by file which licence covers which binary, so all three ship) |

The licence files are staged in `licenses\DirectXShaderCompiler\`, and the Microsoft terms
are part of the installer's licence page (they ask that end users agree to terms that protect
the distributable code). Both DLLs import only Windows system DLLs (`check-imports.ps1` checks
them with the executables) and are Authenticode-signed by Microsoft.

On D3D12 the browser compiles its shaders (Vello's compute shaders, WebGL) with DXC when
`dxcompiler.dll` is next to the executable (`crates/gfx/src/dx12.rs`): at startup Vello's
pipelines take ~190 ms with DXC against ~780 ms with FXC (RTX PRO 4000, debug build), and DXC
supports shader model 6. `dxcompiler.dll` loads `dxil.dll` from the executable's folder to
validate and sign the shaders, which older D3D12 runtimes require. If the DLL is missing, FXC
is used; if wgpu cannot load it (D3D12 then has no adapter), the instance is created again
with FXC. The log says which (`rustomium: D3D12 shader compiler: …`), and
`WGPU_DX12_COMPILER=fxc` or `=dxc` (no fallback) forces one. wgpu's `static-dxc` feature
(DXC linked in) is not used: it would add the compiler (~20 MB) to every executable, the
renderer and network processes included, and could not fall back.

Development builds: run `powershell -ExecutionPolicy Bypass -File packaging\windows\fetch-dxc.ps1`
once; it copies the DLLs into `target\debug`, `target\release` and their `deps\` folders (test
binaries), which cargo leaves alone until `cargo clean`. Without them, development builds use
FXC. To update DXC, change the version, URL and hash at the top of the script, and this table.

### Testing on a clean Windows (Windows Sandbox)

`packaging/windows/sandbox/new-sandbox-config.ps1` writes `target/package/rustomium-sandbox.wsb`.
Opening it (Windows Sandbox must be enabled once, as administrator:
`Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM`, then reboot)
starts a disposable Windows without the VC++ runtime, without network and with a basic
display adapter (vGPU disabled), maps `target/package` read-only, and runs
`sandbox-test.ps1`: it extracts the portable ZIP, runs `--version`, a page screenshot and the
window for a few seconds (default path and `--disable-gpu`), then installs the installer
silently per user, takes a screenshot and uninstalls. Results (`results.txt`, logs,
screenshots, then `done.txt`) appear in `target/package/sandbox-results/`.
`new-sandbox-config.ps1 -Wait` also starts the sandbox and prints the results.

## Prerequisites

**Windows** (`package.ps1`): Rust via rustup, the Visual Studio C++ build tools (as for any
build), Windows PowerShell 5.1 or later, and for the installer
[Inno Setup](https://jrsoftware.org/isinfo.php) 6.3+ or 7. `ISCC.exe` is found automatically
(Inno Setup 7, then 6; Program Files, per-user installs, or the registry); otherwise pass
`-Iscc <path>` or set `$env:ISCC`. The Windows SDK resource compiler (`rc.exe`, part of the
C++ build tools) embeds the icon and version information; without it `build.rs` prints a
warning and the executable has no icon.

**Linux** (`build-appimage.sh`): x86_64, `bash`, `curl`, `cc`, `objdump`, `file`, `sha256sum`
(on Debian: `sudo apt install build-essential curl file libasound2-dev pkg-config nasm`; the ALSA headers are for audio output, which links the system's `libasound.so.2`; nasm is optional and gives the AV1 and VP8/VP9 decoders their SIMD code, `--features media-asm`). With `--install-prereqs` the script
installs rustup into `~/.cargo` without sudo; `rust-toolchain.toml` selects the toolchain.
appimagetool and the AppImage runtime are downloaded from the official
[AppImage/appimagetool](https://github.com/AppImage/appimagetool) and
[AppImage/type2-runtime](https://github.com/AppImage/type2-runtime) releases into
`target/tools/` (git-ignored) and run with `--appimage-extract-and-run`, so FUSE is not needed
(WSL, containers). If `desktop-file-validate` or `appstreamcli` are installed
(`sudo apt install desktop-file-utils appstream`), the desktop file and AppStream metadata
are validated.

**WSL** (`package-all.ps1`): a WSL 2 distribution (default `Debian`, `-Distro` to change) with
the Linux prerequisites above. The repository is read through `/mnt/<drive>/…`; Linux build
output goes to `~/.cache/rustomium/target` inside WSL for speed (`CARGO_TARGET_DIR` overrides).

## Commands

```powershell
# Windows: portable ZIP + installer (release build first)
powershell -ExecutionPolicy Bypass -File packaging\windows\package.ps1
#   -Version 0.1.0   -SkipBuild   -Portable   -PortableMarker   -Installer   -Iscc "C:\…\ISCC.exe"

# Everything, from Windows (first run: let WSL install rustup)
powershell -ExecutionPolicy Bypass -File packaging\package-all.ps1 -InstallPrereqs
#   -SkipBuild   -Glibc 2.31   -Version 0.1.0   -Distro Debian   -SkipWindows   -SkipLinux
```

```sh
# Linux / inside WSL
packaging/linux/build-appimage.sh [--install-prereqs] [--skip-build] [--glibc 2.31]
                                  [--version 0.1.0] [--notices <file>]
./target/package/rustOmium-<ver>-x86_64.AppImage --version
./target/package/rustOmium-<ver>-x86_64.AppImage --appimage-extract-and-run --version   # without FUSE
```

Third-party notices are generated by `cargo xtask notices [--target <triple>] [--out <file>]`:
the data embedded in the binary (fonts, Public Suffix List, WHATWG/W3C material, Unicode data)
and every crate linked into `rustomium` for that target, with the licence files the crates
publish. The icon PNGs and `rustomium.ico` in `resources/icons/` are rendered from
`rustomium.svg` (and `rustomium-small.svg` for 16–32 px) by `cargo xtask icons` with our own
SVG renderer; they are committed, so packaging does not need to regenerate them.

## glibc compatibility (Linux)

An AppImage runs on distributions whose glibc is at least the newest `GLIBC_x.y` symbol
version the binary references; the script prints it (`objdump -T`). A native build on
Debian 13 (glibc 2.41) needs **glibc ≥ 2.39**, which excludes Ubuntu 22.04 and Debian 12. For
PLT-002 (glibc ≥ 2.31), build with `--glibc 2.31` (the result needs glibc ≥ 2.30): this uses
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) with zig as the linker
against glibc 2.31 symbol versions. `--install-prereqs` installs both without sudo
(`cargo install --locked cargo-zigbuild`; zig from ziglang.org into `target/tools/`). The CI
job builds on Ubuntu 22.04 instead.

## Windows installer details

`packaging/windows/rustomium.iss` installs per user by default (no admin rights,
`%LOCALAPPDATA%\Programs\rustOmium`); the first page offers an all-users install to
Program Files. It creates a Start-menu shortcut, optionally a desktop shortcut, and with the
"Register as a web browser" task (on by default) a `rustOmiumHTML` ProgID, the Default
Programs registration (`Software\Clients\StartMenuInternet\rustOmium` capabilities for
`http`, `https`, `.html`, `.htm`, and `RegisteredApplications`), so that rustOmium can be
chosen in Settings > Apps > Default apps. Windows does not let installers change the default
browser themselves.

Sandbox (D-16): renderers run in an AppContainer, which can only read files granted to
`ALL APPLICATION PACKAGES` or to its own SID. The browser grants its SID on its directory
at runtime, but that needs permission to change the folder's ACL, which a normal user does
not have in Program Files. The installer therefore runs `icacls` to grant read/execute on the
install folder to `*S-1-15-2-1` and to the renderer AppContainer SID (derived from its name
in `crates/sandbox/src/windows.rs` by `package.ps1`). The uninstaller removes the files, the
shortcuts, all registry entries and the AppContainer profile.

Silent install for testing: `rustomium-<ver>-windows-x64-setup.exe /VERYSILENT
/SUPPRESSMSGBOXES /CURRENTUSER /TASKS=registerbrowser /DIR=<dir>`; uninstall with
`<dir>\unins000.exe /VERYSILENT /SUPPRESSMSGBOXES`.

## Signing

The artifacts are **not signed**. Windows SmartScreen will warn about an unknown publisher
when the installer or `rustomium.exe` is first run ("More info" > "Run anyway"), and some
antivirus products may be suspicious of unsigned new executables. Signing (Authenticode for
Windows, a GPG signature/zsync update information for the AppImage) and auto-update
(PLT-008) are future work. Verify downloads with `SHA256SUMS.txt`.

## Releasing

App releases are separate from the oxide-js crate releases (`release.yml`, tags
`oxide-js-v*`). To release the browser:

1. Set the version in `apps/browser/Cargo.toml` (`version = "0.1.0-alpha.6"`; pre-releases use
   a `-alpha.N`/`-beta.N` suffix), run `cargo update -p rustomium --offline` (updates
   `Cargo.lock`) and commit.
2. Optionally build locally first: `packaging\package-all.ps1` (and the Windows Sandbox test
   above).
3. Tag and push: `git tag rustomium-v0.1.0-alpha.6 && git push origin rustomium-v0.1.0-alpha.6`.
4. `.github/workflows/release-app.yml` checks that the tag matches the package version,
   builds the Windows portable ZIP and installer on `windows-latest` (`package.ps1`, with the
   DLL import check and smoke tests) and the AppImage on `ubuntu-22.04`
   (`build-appimage.sh`), computes `SHA256SUMS.txt`, and creates a **draft** GitHub Release
   (marked as a pre-release for versions with a `-` suffix) with the four files, using
   `GITHUB_TOKEN` (`contents: write`). To save Actions minutes, build locally instead
   (step 2) and create the draft *before* pushing the tag, with
   `gh release create <tag> <files> SHA256SUMS.txt --draft --prerelease --target <commit>`
   (a draft does not create the tag): when the tag's release already has assets, the
   workflow only checks the version.
5. Review the draft on GitHub (download and try the artifacts, edit the notes), then
   publish it.

Running the workflow manually (`workflow_dispatch`) builds the packages as workflow
artifacts without creating a release.
