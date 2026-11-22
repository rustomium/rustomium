# rustOmium

rustOmium is an open-source desktop web browser written in Rust. It has its own HTML/CSS rendering engine and its own JavaScript engine, and a familiar Chrome-style interface. It doesn't embed Blink, WebKit, Gecko, V8, SpiderMonkey or any other existing engine: parsing, the DOM, styling, layout, painting and JavaScript execution are all implemented in this repository.

- **Engine:** WHATWG HTML parser and DOM; CSS cascade with selectors level 4 (`:has()`), layers, nesting and custom properties; block, inline, float, flexbox, grid and table layout; transforms; backgrounds, gradients and masks; vector SVG; web fonts.
- **JavaScript:** *oxide-js*, a from-scratch ES2025+ engine in safe Rust, with `Intl` and `Temporal`. Also usable on its own as a library.
- **Browser:** tabs in the title bar (drag to reorder, drag out into a new window or into another window), multiple windows, an address bar with search, history navigation, find in page, forms, text selection, copy and paste, and editing.
- **Security:** multi-process architecture. Each site runs in its own sandboxed renderer process, and network access goes through a separate network service.
- **Platforms:** Windows and Linux; macOS is best effort.
- **License:** MIT OR Apache-2.0.

> **Status: pre-alpha.** rustOmium renders and runs real websites (Wikipedia, GitHub, Hacker News, MDN, rust-lang.org), but it is not ready for everyday browsing yet. Expect missing features, rough edges and unstable APIs.

## Status

### Roadmap

| Phase | Scope | State |
|---|---|---|
| **P0** Foundations | Workspace, CI on Windows/Linux/macOS, license policy, conformance runners, fuzzing, IPC layer | ✅ Done |
| **P1** "Hello, Web" | Fetch over HTTPS, parse, style, lay out, paint and scroll real pages in a window | ✅ Done |
| **P2** Interactive engine | Page JavaScript and DOM bindings, events, forms, flexbox/grid/tables, Custom Elements, Shadow DOM, editing, Web Crypto, CORS, iframes, web fonts, SVG | 🔄 Mostly done |
| **P3** Daily-driver alpha | Multi-process with OS sandbox (✅ Windows verified; Linux/macOS untested), storage APIs, workers, history/bookmarks/downloads | 🔄 Started |
| **P4** Beta | Out-of-process iframes, service workers, media, DevTools protocol, JIT, accessibility, installers | ⏳ Planned (installers and portable builds exist) |
| **P5** 1.0 | WebExtensions, WebAssembly, WebGPU, sync, auto-update | ⏳ Planned |
| **H1** Hardened privacy mode | A privacy mode beyond private windows: fingerprinting resistance, tracker blocking, DNS-over-HTTPS, WebRTC IP-leak protection, strict third-party isolation | ⏳ Planned (private windows land first) |

### Conformance

Measured against the standard test suites. The test runners are part of this repository (`cargo xtask …`); regressions fail CI.

| Suite | Result |
|---|---|
| [test262](https://github.com/tc39/test262) (JavaScript) | **98.7%**: 99,300 / 100,569 (parse-only: 100%) |
| [html5lib-tests](https://github.com/html5lib/html5lib-tests) (HTML parsing) | **100%**: 9,019 / 9,019 |
| WPT URL, IDNA and `data:` URLs | **100%**: 4,276 / 4,276 |
| [css-parsing-tests](https://github.com/SimonSapin/css-parsing-tests) | **100%**: 8,366 / 8,366 |
| WPT CSS and SVG reftests (layout and rendering) | **73.9%**: 6,496 / 8,790 |
| WPT `dom/nodes` · `dom/events` · `dom/ranges` · `selection` | 93.2% · 86.6% · 99.97% · 99.3% |
| WPT `shadow-dom` · `custom-elements` · `html/semantics/forms` · popovers | 98.1% · 66.4% · 67.3% · 80.9% |

### Known gaps

- On Wayland, a torn-off tab's window cannot follow the pointer (the compositor places it) and tabs cannot be dropped into another window; Ctrl+Shift+PageUp/PageDown still reorder.
- Profiles persist history, bookmarks (basic), cookies (encrypted), `localStorage`, IndexedDB, the Cache API, the session, an HTTP disk cache (kept by the browser for the sandboxed network service), saved passwords (encrypted) and the download history. Downloads of `POST` responses and `blob:` URLs are not supported yet (the browser downloads with a fresh `GET`), the password manager fills only the top-level document, and "Ask where to save" uses a page instead of a native file dialog.
- Workers: dedicated, shared and service workers run on their own threads in the site's renderer (service worker registrations persist in the profile, so a PWA reloads offline). Shared workers and `BroadcastChannel` reach only pages of the same renderer process (not other tabs), and object URLs are `data:` URLs (workers created from them keep their creator's origin).
- No audio/video, WebRTC, WebAssembly, canvas 2D or WebGL/WebGPU. CSS animations, transitions and `element.animate()` run on a document timeline, but `animation-composition`, scroll-driven animations, CSS style container queries and `getAnimations()` for CSS animations are not implemented.
- The Linux sandbox has been tested in WSL only; the macOS sandbox is untested.
- Some sites still break: Stack Overflow's Cloudflare check does not finish (it probes canvas, WebGL and WebRTC, which we don't have). Very script-heavy pages are slow on the interpreter: after 5 s the browser shows a "page is slow" notice, and scripts are stopped after 30 s (15 s in headless mode; `--script-timeout` changes it).
- On Windows, multi-process runs fail when standard output or error is redirected to `NUL` (`2>NUL`, `Stdio::null()`). Redirect to a file instead, or use `--single-process`.
- Packages are unsigned.

## Getting started

Requires [rustup](https://rustup.rs). The pinned toolchain in `rust-toolchain.toml` is installed automatically.

```sh
cargo run --release -p rustomium -- https://en.wikipedia.org/wiki/Rust_(programming_language)
```

Useful options:

```sh
rustomium <url | host | file path | search terms>     # open a page
rustomium --screenshot page.png [--full-page --width 1280 --height 800 --scale 2 --dark] <url>   # headless render
rustomium --single-process                            # run renderers as threads (debugging)
rustomium --no-sandbox                                # disable the OS sandbox (debugging)
rustomium --native-frame                              # system title bar instead of tabs in the title bar
rustomium --profile <dir> | --incognito               # another profile directory, or a private session (nothing on disk)
rustomium --search-engine google                      # choose the omnibox search engine (also in rustomium://settings)
```

Keyboard shortcuts follow Chrome's (Ctrl+T, Ctrl+N, Ctrl+W, Ctrl+Shift+PageUp/PageDown, Ctrl+L, Ctrl+Tab, Ctrl+F, Alt+←/→, F5 and so on).

## Development

```sh
cargo xtask ci                     # fmt, clippy, tests and docs: the same checks as CI
cargo xtask fetch                  # download the pinned conformance suites
cargo xtask test262 | html5lib | url | css | wpt | reftest   # run a suite (optionally with a filter)
cargo +nightly fuzz run html_tree  # fuzzing (targets in fuzz/)
```

The crates are layered: the JavaScript engine (`crates/js/*`) depends on nothing browser-specific, then the web engine (`crates/engine/*`), the renderer, and the browser application (`apps/browser`). `cargo xtask check-deps` enforces that the JavaScript crates stay independent.

## Libraries

The engines are also offered as standalone libraries for other applications, in this workspace as separately versioned crates.

| Crate | What it is |
|---|---|
| [`oxide-js`](crates/js/oxide-js) | Embeddable JavaScript engine: values, objects, native functions from closures, host classes, promises, ES modules with a host loader, execution limits. Optional `intl` and `temporal` features (about 3.6 MB without them). C API in [`oxide-js-capi`](crates/js/oxide-js-capi). |
| [`rustomium-webview`](crates/webview) | Embeddable web view: load URLs or HTML, input, frames as pixels or into a wgpu texture, a JS↔Rust bridge, custom URL schemes for bundled app content. |

```sh
cargo run -p oxide-js --example hello
cargo run -p rustomium-webview --example app_ui
```

Both are pre-releases (`0.1.0-alpha.1`) and not on crates.io yet. Maintainers release them with `cargo xtask release` (`plan`, `bump`, `check`, `publish`).

## Packaging

[`packaging/`](packaging/README.md) builds a Windows portable ZIP, a Windows installer (Inno Setup) and a Linux AppImage (in WSL or on Linux, compatible with glibc 2.31+) into `target/package/`:

```powershell
.\packaging\package-all.ps1
```

The browser app has its own version (`0.1.0-alpha.2`, in `apps/browser/Cargo.toml`); pushing a tag `rustomium-v<version>` builds all packages in CI and creates a draft GitHub Release (see [Releasing](packaging/README.md#releasing)). The Windows build needs no runtime (static C runtime), is a GUI-subsystem program (use `rustomium-cli.exe` for scripted command-line use), and falls back from the GPU to WARP or CPU rendering on machines without a usable GPU (`--disable-gpu` forces the CPU).

## Benchmarks vs Chrome

Measured with `cargo xtask bench all` on 2026-11-22 (startup and page load re-measured the same day after a harness fix; harness: `xtask/src/bench.rs`). Raw data: `target/bench/results.json`; full report: `target/bench/report.md`; side-by-side screenshots: `target/bench/render/index.html` (all under the git-ignored `target/`, so regenerate them locally). rustOmium is an early-stage engine with an interpreter-only JavaScript engine. Read these numbers as a progress snapshot, not as a claim of parity.

### Methodology

- **Machine:** AMD Ryzen Threadripper PRO 9965WX (24 cores / 48 threads), 127 GB RAM, NVIDIA RTX PRO 4000 Blackwell, Windows 11 Pro 10.0.26300.
- **Browsers:** rustOmium 0.1.0-alpha.1 (working tree at `7d54e7f`, `--release` build: thin LTO, `codegen-units = 1`, rustc 1.99.1) vs Google Chrome 157.0.8103.79 (found automatically; `--chrome <path>` or `CHROME=` overrides it, and Edge is the fallback).
- **Caveat: noisy machine.** The machine was busy with other work during the runs: CPU load was 80–100 % during startup and page load. Absolute times are therefore pessimistic for both browsers, and the p90 values are wide. The harness records the load in `results.json`.
- **Offline, identical bytes.** The real pages (Wikipedia article, Hacker News, MDN article, rust-lang.org, GitHub repository page, example.com) were recorded once with rustOmium's network stack: one polite fetch per resource, HTML and CSS rewritten to local copies in `target/bench/corpus/`. They are replayed from a loopback HTTP server, together with synthetic stress and CSS pages and the JS suites. Chrome resolves only `127.0.0.1` (`--host-resolver-rules`).
- **Runs:** startup has 1 cold + 9 warm runs per browser. Page load has 9 runs per page, alternating between the browsers so both see the same background load, with a fresh Chrome per page. Memory and rendering use one run each, and each JS suite runs once (900 s limit). We report medians; p90 values are in the report.
- **rustOmium side:** the `rustomium` binary in headless mode (`--screenshot --content-only`), with the opt-in `--bench-json` / `--bench-tab` / `--bench-hold` hooks. Windowed startup is timed from the `RUSTOMIUM_TRACE_STARTUP` trace lines. Every page-load run starts a fresh process, so it includes a cold renderer and font initialization.
- **Chrome side:** `--headless=new`, driven by a small DevTools Protocol client in the harness. Each page-load run uses a new tab in a fresh browser context with the cache disabled, inside a browser process that is already running. Times come from Paint and Navigation Timing.
- **Not like-for-like:** rustOmium's "first paint" is its first display list (rasterized later). Chrome's is first-contentful-paint. Both "screenshot" times end when the pixels are available. rustOmium's headless mode waits for a 1.5 s window with no new frame after `load` before it takes the screenshot; that window is subtracted, but `--bench-json` still reports it.

### Speed

Lower is better, except for the JS suites.

| Benchmark | rustOmium | Chrome | Ratio |
|---|---|---|---|
| Cold start to first frame, headless (rustOmium: spawn → pixels; Chrome: spawn → first contentful paint) | 117 ms (warm 113 ms) | 546 ms (warm 406 ms) | 0.21× |
| Cold start to first window frame, windowed (Chrome: spawn → first contentful paint) | 607 ms (first page frame 686 ms) | 525 ms | 1.16× |
| Page load: Wikipedia article (first paint / load) | 143 / 941 ms | 132 / 120 ms | 1.08× / 7.8× |
| Page load: top-sites set (median of per-page median load, 6 pages) | 272 ms | 264 ms³ | 1.03×³ |
| Page load: Wikipedia, Hacker News, MDN (pages without the Chrome anomaly) | 628 ms | 90 ms | 7.0× |
| Speedometer 3.1 | did not complete¹ | 24.3 | — |
| JetStream 2.2 | did not start² | 298.4 | — |
| MotionMark 1.3.2 | did not complete⁴ | 1814.6 (headless) | — |
| Memory: empty browser / 10 pages (working set of all processes) | 55 MB / 968 MB | 421 MB / 1304 MB | 0.13× / 0.74× |

Notes:

- **Startup.** The headless rustOmium figure covers the whole process: launch, network and renderer processes, load, and rasterization. Chrome's covers launch to first contentful paint. Windowed rustOmium spends most of its startup on GPU and window setup.
- **Page load.** rustOmium's first paint is close to Chrome's on Wikipedia and Hacker News. Its load event and final screenshot come later on the heavy pages (Wikipedia, MDN, GitHub). On Wikipedia, rustOmium's load event comes about 800 ms after its first paint, while it fetches and decodes the page's roughly 150 subresources. Every rustOmium run pays for a new process, which costs roughly 40–80 ms even on example.com. ³ On this machine Chrome intermittently added about 400 ms to every navigation from the fourth page of the run onwards, on the stress pages too. This happened even with a fresh browser per page and appeared in most runs; the first full run did not show it. In an earlier run of the same harness, Chrome loaded example.com in 31 ms (409 ms here) and the deep flex/grid page in 15 ms (388 ms here). Chrome's numbers for rust-lang.org, GitHub, example.com and the synthetic pages are therefore unreliable, and the top-sites median understates Chrome's lead. The row for the three unaffected pages is the fairer comparison. See `target/bench/report.md` for all pages and the p90 values.
- **JavaScript.** rustOmium's JavaScript engine is a bytecode interpreter with no JIT, so it is expected to be one to two orders of magnitude behind on these suites. rustOmium normally stops any script task that runs longer than 5 s; for the suites, the harness raises that limit to 10 minutes. ¹ After 900 s, rustOmium had finished only 16 of Speedometer's 580 steps. The console shows TodoMVC errors (`TypeError: Cannot read properties of undefined (reading 'charAt')`, `... (reading 'click')`) and a missing `performance.mark`, which point to engine bugs. ² JetStream refuses to run when any part of the suite fails to load, and rustOmium has no `WebAssembly`. ⁴ MotionMark started its first test but had not finished it after 900 s; the console shows `SyntaxError: Identifier 'sampleTypeIndex' has already been declared` and a `TypeError` in its canvas stage. Chrome ran all suites headless, so its MotionMark score (frame-rate based) is not comparable to published scores from a headed browser.
- **Memory.** These are sums of current working sets over the browser process and all its children, measured after loading settled. For 10 pages, rustOmium ran one renderer process per page plus a network process (12 processes); Chrome ran 18. Chrome's figure includes its GPU, network, storage and crashpad helper processes.

### Rendering fidelity

| Measure | rustOmium | Chrome |
|---|---|---|
| WPT CSS reftests: full default `cargo xtask reftest` run | 6496 / 8790 (73.9 %) | not run |
| WPT CSS reftests: same 150-test sample⁵ | 127 / 150 | 145 / 150 |
| Pixel difference vs Chrome, 6 real pages (1280×800, top of page) | median 8.7 % of pixels differ, mean SSIM 0.83 | reference |
| Pixel difference vs Chrome, 11 synthetic CSS pages | median 0.7 % of pixels differ, mean SSIM 0.99 | reference |
| Visual comparison gallery | `target/bench/render/index.html` (rustOmium, Chrome and diff images per page) | — |

- **Pixel metric.** A pixel counts as different when its largest channel differs by more than 16. SSIM is computed on luma over 8×8 windows.
- **What dominates the differences.** On real pages, most of the difference comes from text rendering: anti-aliasing (Chrome renders through DirectWrite), different system font fallbacks, and small differences in line height that shift everything below them. On the synthetic "many images" page, rustOmium's and Chrome's line boxes for rows of inline images differ by about 1 px. The offset accumulates row by row, so 31 % of pixels differ, although the images themselves render identically.
- **Fonts.** Both browsers use the machine's system fonts plus the pages' web fonts. rustOmium's generic font families can map to different faces than Chrome's.
- ⁵ A deterministic sample of single-`match` reftests from the default run's directories. Chrome takes CDP screenshots of each test and its reference at 800×600, with Ahem loaded and the test's fuzzy tolerance applied. rustOmium's pass/fail comes from `tests/expectations/reftest.txt`, which is produced by its reftest runner (layout and paint with bundled fonts, not the full browser).

**Reproduce:** `cargo xtask bench all`. Subcommands: `startup`, `pageload`, `js`, `memory`, `render` (and `cache`: rustOmium's cold vs warm loads with its HTTP disk cache, not part of `all`); options include `--runs`, `--chrome`, `--no-chrome`, `--no-window` and `--rerecord`. The first run records the page corpus from the network and downloads the JS suites from their official repositories (WebKit/Speedometer, WebKit/JetStream, WebKit/MotionMark; BSD-licensed) into `target/bench/`. It works without Chrome: Chrome columns are then marked as skipped.

## Contributing

Contributions are welcome. Before opening a pull request, run `cargo xtask ci`. Standards behaviour should follow the WHATWG, W3C and ECMA-262 specifications, with spec links in code comments, and be covered by tests or conformance suites.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Third-party components (fonts, data files, dependencies) keep their own licenses; see the notices generated by `cargo xtask notices`.
