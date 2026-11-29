# rustOmium

rustOmium is an open-source desktop web browser written in Rust. It has its own HTML/CSS rendering engine and its own JavaScript engine, and a familiar Chrome-style interface. It doesn't embed Blink, WebKit, Gecko, V8, SpiderMonkey or any other existing engine: parsing, the DOM, styling, layout, painting and JavaScript execution are all implemented in this repository.

- **Engine:** WHATWG HTML parser and DOM; CSS cascade with selectors level 4 (`:has()`), layers, nesting and custom properties; block, inline, float, flexbox, grid and table layout; transforms; backgrounds, gradients and masks; vector SVG; Canvas 2D (also `OffscreenCanvas`); web fonts.
- **JavaScript:** *oxide-js*, a from-scratch ES2025+ engine in safe Rust, with `Intl` and `Temporal`. Also usable on its own as a library.
- **Browser:** tabs in the title bar (drag to reorder, drag out into a new window or into another window), multiple windows, an address bar with search, history navigation, find in page, forms with file upload, text selection, copy and paste, editing, permission prompts, a pop-up blocker, fullscreen, HTTP sign-in and printing to PDF.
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
| **P4** Beta | Out-of-process iframes, service workers, media, DevTools protocol, JIT, accessibility, installers | ⏳ Planned (baseline JIT, installers and portable builds exist) |
| **P5** 1.0 | WebAssembly, WebGPU, sync, auto-update | 🔄 Started (WebAssembly: MVP, common post-MVP features and SIMD, interpreter and Cranelift tier) |
| **H1** Hardened privacy mode | A privacy mode beyond private windows: fingerprinting resistance, tracker blocking, DNS-over-HTTPS, WebRTC IP-leak protection, strict third-party isolation | ⏳ Planned (private windows land first) |
| **X1** Extensions | Manifest V3 WebExtensions (Chrome-compatible), scheduled after every other milestone | ⏳ Planned (last) |

### Conformance

Measured against the standard test suites. The test runners are part of this repository (`cargo xtask …`); regressions fail CI.

| Suite | Result |
|---|---|
| [test262](https://github.com/tc39/test262) (JavaScript) | **98.7%**: 99,300 / 100,569 (parse-only: 100%) |
| [V8 mjsunit](https://github.com/v8/v8/tree/main/test/mjsunit) (V8's JavaScript tests) | **87.7%** of the tests that run: 5,963 / 6,803 (another 3,457 are skipped: V8 internals, d8-only APIs, unshipped proposals, slow or timing-dependent tests) |
| [html5lib-tests](https://github.com/html5lib/html5lib-tests) (HTML parsing) | **100%**: 9,019 / 9,019 |
| WPT URL, IDNA and `data:` URLs | **100%**: 4,276 / 4,276 |
| [css-parsing-tests](https://github.com/SimonSapin/css-parsing-tests) | **100%**: 8,366 / 8,366 |
| WPT CSS and SVG reftests (layout and rendering) | **73.9%**: 6,496 / 8,790 |
| WPT `dom/nodes` · `dom/events` · `dom/ranges` · `selection` | 93.2% · 86.6% · 99.97% · 99.3% |
| WPT `shadow-dom` · `custom-elements` · `html/semantics/forms` · popovers | 98.1% · 68.6% · 67.3% · 80.9% |
| [WebAssembly spec tests](https://github.com/WebAssembly/testsuite) (Wasm 3.0 `.wast`), interpreter · compiled tier | **94.7%** · **94.7%**: 60,632 / 64,011 each (the rest: unsupported proposals) |
| WPT `wasm/jsapi` · `wasm/webapi` | 93.5% · 98.6% |
| WPT `html/canvas/element` · `html/canvas/offscreen` (Canvas 2D) | 77.9% · 86.2% |

The suites are downloaded by `cargo xtask fetch` at pinned commits (`xtask/src/suites.rs`) into `tests/third_party/`, which is git-ignored: they are not part of this repository and keep their own licences: test262 (BSD-3-Clause, Ecma International), html5lib-tests (MIT), web-platform-tests (BSD-3-Clause), css-parsing-tests (CC0), the WebAssembly spec tests (Apache-2.0) and V8's tests (BSD-3-Clause, `LICENSE` in the V8 checkout; `test/mjsunit/third_party` holds PCRE- and WebKit-derived tests under BSD-style licences).

### Known gaps

- On Wayland, a torn-off tab's window cannot follow the pointer (the compositor places it) and tabs cannot be dropped into another window; Ctrl+Shift+PageUp/PageDown still reorder.
- Profiles persist history, bookmarks (basic), cookies (encrypted), `localStorage`, IndexedDB, the Cache API, the session, an HTTP disk cache (kept by the browser for the sandboxed network service), saved passwords (encrypted) and the download history. Downloads of `POST` responses and `blob:` URLs are not supported yet (the browser downloads with a fresh `GET`), the password manager fills only the top-level document, and "Ask where to save" uses a page instead of a native file dialog.
- File uploads, permissions, pop-ups, fullscreen and printing: one file choice holds at most 1000 files and 30 MB (they travel to the sandboxed renderer over IPC); dropped files reach only a file input under the pointer (other drops are ignored). Only notifications can be allowed (shown as in-browser toasts); geolocation, camera, microphone and the other permissions are denied, and permission requests from cross-origin frames are refused. HTTP sign-ins (Basic and Digest) last for the session and are not offered to the password manager; there is no proxy authentication. Printing saves a PDF of images (A4, no selectable text) made by loading the page again in a print renderer: what scripts changed after loading, form input and pages from a POST are not printed, and pages are cut at fixed heights (no `@page` rules or page-break properties).
- Workers: dedicated, shared and service workers run on their own threads in the site's renderer (service worker registrations persist in the profile, so a PWA reloads offline). `BroadcastChannel`, shared workers and message ports reach the site's other tabs through the browser's broker; a shared worker lives in the renderer of the tab that started it and ends with that renderer, and channels of cross-site iframes stay within their tab. Object URLs are `data:` URLs (workers created from them keep their creator's origin).
- Media: `<audio>` plays MP3, FLAC, Vorbis, Opus and WAV, and `<video>` plays WebM/MP4 with VP8, VP9 or AV1 (software decoding), also through Media Source Extensions (WebM and fragmented MP4, as YouTube uses); H.264, HEVC and AAC use the operating system's decoders (Media Foundation on Windows, the system's FFmpeg libraries loaded at run time on Linux) and are reported as unsupported without them; no Web Audio, WebRTC or WebGL/WebGPU. Canvas 2D is drawn on the CPU (no GPU acceleration); wide-gamut (`display-p3`) canvases, SVG `url()` filters, the `bitmaprenderer` context and `createImageBitmap()` resize options are not implemented, and WebP is encoded lossless only. CSS animations, transitions and `element.animate()` run on a document timeline, but `animation-composition`, scroll-driven animations, CSS style container queries and `getAnimations()` for CSS animations are not implemented.
- WebAssembly: no threads or shared memories, exception handling, tail calls, typed function references or GC types, 64-bit memories or relaxed SIMD; functions using references or SIMD run in the interpreter; modules are compiled when created (in parallel, but on the creating thread); there is no CSP (so no `wasm-unsafe-eval` either).
- Background tabs are throttled like Chrome's basic throttling: a hidden page (background tab, minimized or covered window) renders nothing, runs no animation frames and runs its timers at most once a second; there is no intensive throttling, freezing or discarding of long-hidden tabs. The browser keeps each tab's last display list for an instant switch back, without its images once the tab has been hidden for 30 s (they are sent again when it is shown); renderers keep their decoded images at full resolution. Cross-site iframes run in their page's renderer (no out-of-process iframes yet); their requests carry the opaque origin, so CORS servers that echo the frame's own origin refuse them. Most of the browser process's own memory is the GPU path (driver, wgpu and Vello: about 480 MB with an empty window on an NVIDIA GPU, against 15 MB with `--disable-gpu`).
- The Linux sandbox has been tested in WSL only; the macOS sandbox is untested.
- Some sites still break: Stack Overflow's Cloudflare check does not finish (it also probes WebGL and WebRTC, which we don't have). Very script-heavy pages are slow (oxide-js has a baseline JIT, but no optimizing tier): after 5 s the browser shows a "page is slow" notice, and scripts are stopped after 30 s (15 s in headless mode; `--script-timeout` changes it). A renderer that stops answering for 5 s for any other reason gets a "page is not responding" notice, whose Stop (or Esc) terminates it; the browser window itself never waits for a renderer.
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
rustomium --no-jit                                    # run page JavaScript without the JIT (also OXJS_JIT=0, or "javascript_jit": false in the profile's Preferences)
rustomium --native-frame                              # system title bar instead of tabs in the title bar
rustomium --profile <dir> | --incognito               # another profile directory, or a private session (nothing on disk)
rustomium --search-engine google                      # choose the omnibox search engine (also in rustomium://settings)
```

Keyboard shortcuts follow Chrome's (Ctrl+T, Ctrl+N, Ctrl+W, Ctrl+Shift+PageUp/PageDown, Ctrl+L, Ctrl+Tab, Ctrl+F, Alt+←/→, F5 and so on).

## Development

```sh
cargo xtask ci                     # fmt, clippy, tests and docs: the same checks as CI
cargo xtask fetch                  # download the pinned conformance suites
cargo xtask test262 | mjsunit | html5lib | url | css | wpt | reftest   # run a suite (optionally with a filter)
cargo xtask testbench               # benchmark and conformance report vs Chrome (see Testbench)
cargo xtask browse                  # real-window smoke test on ~10 live sites (see below)
cargo +nightly fuzz run html_tree  # fuzzing (targets in fuzz/)
```

The whole test suite: `cargo test --release --workspace --no-fail-fast` (about 10 minutes on a
24-core machine). Many tests run a browser end to end against a local HTTP server with
deadlines of a minute or so, which hold on a busy machine but not on a saturated one: next to
other heavy builds, prefer `cargo build -j <n>` for those builds, or run the heavy binaries with
fewer threads (`cargo test --release -p rustomium-renderer -- --test-threads=8`). Tests that
start the `rustomium` executable wait for it with a bound (`apps/browser/tests/support`) and
fail with its output instead of hanging the run.

`cargo xtask browse` starts the release browser in a real window with a fresh temporary profile and `--enable-logging`, and drives it through a test-only automation channel on standard input (`RUSTOMIUM_AUTOMATION=stdin`; off otherwise): a search and a click on a result, about ten live sites in several tabs, back and forward, tab switches by click and keyboard, scrolling. It fails if a tab switch or scroll does not repaint the window (captures of the browser window only, Windows for now), on any renderer crash, termination or panic, if a tab has no live renderer process, or if, with the tabs idle in the background, a process uses more than 5 % of a core or the browser more than 1.5 GB of private memory. Sites that do not load are retried once and then skipped as network failures (with a `curl` probe in the report); a run where most sites failed this way is reported as inconclusive, not as a browser failure. Options: `--sites`, `--no-build`, `--exe`, limits (`--help`); results go to `target/browse/<date>-<time>/`.

### V8's mjsunit tests

`cargo xtask mjsunit [filter]` runs V8's `test/mjsunit` (fetched with `cargo xtask fetch v8`: a partial, sparse clone of the V8 repository) against oxide-js, as V8's own test runner does: `mjsunit.js` first, then the test as a script (or a module for `.mjs`); a test passes if it ends without an uncaught exception or unhandled promise rejection (with `// Flags: --throws`, only if it throws). The runner provides the d8 shell functions the tests use (`print`, `quit`, `load`, `read`, `readbuffer`, `d8.file.execute`, `setTimeout` as a queue run after the script, `gc` with `--expose-gc`, `console`) and, for `--allow-natives-syntax` tests, rewrites `%Name(...)` calls to a shim where optimisation hints are no-ops. Tests that need V8 internals (`%HasFastProperties`, `assertOptimized`, …), other d8 APIs (`Realm`, workers), flags that change semantics or unshipped proposals, or that V8's `mjsunit.status` skips, marks slow or expects to fail, are skipped and counted as unimplemented, with the reason in `target/conformance/mjsunit.json`. `--no-jit` and `--jit --jit-threshold 0` select the engine configuration as for test262; the expectations are the same for all three. Tests run in worker processes, so an engine crash is reported as such without stopping the run; each test has a 30 s and 100M-step limit, and tests slower than about 3 s (10 s with `--jit-threshold 0`) are skipped (`SLOW_TESTS` in `xtask/src/mjsunit.rs`).

### Performance traces

Every process (browser, renderers, network service, media processes) records spans into per-thread ring buffers, and the browser collects them over IPC into one file in the Chrome Trace Event format; open it in <https://ui.perfetto.dev> or `chrome://tracing`. Processes and threads carry their OS ids and names, renderers their document URL. Categories: `js` (tasks with the script URL, timers with the function, microtasks, animation frame callbacks, HTML parsing), `style` (restyles, incremental or full and why, rule collection, invalidation, matching and cascade with element counts), `layout` (boxes laid out vs reused, why a kept layout was dropped), `paint`, `ipc` (every message sent or received across processes, frames), `gpu` (scene encoding, raster, present), `net` (requests, start to end), `input`, `gc`, `jit` (script, lazy function and baseline JIT compiles) and `media` (video frame decoding). While tracing is off a trace point costs one relaxed atomic load.

- `RUSTOMIUM_TRACE=<file.json>`: record from startup until the browser exits.
- `rustomium://tracing`: Start, then Stop and save (into the downloads folder); Ctrl+Shift+Alt+T starts and stops recording from any page.
- Automation (`RUSTOMIUM_AUTOMATION=stdin`, used by `cargo xtask browse` and agents): `trace start`, then `trace stop <file>` around the actions to measure.

The older stderr diagnostics still work: `RUSTOMIUM_TRACE_RENDERER` (style and layout times, relayout reasons), `RUSTOMIUM_TRACE_STYLE` (why a restyle is not incremental; also an instant in traces), `RUSTOMIUM_TRACE_TASKS=<ms>` (tasks longer than `<ms>`), `RUSTOMIUM_PROFILE_JS=1|full` (sampled JS stacks of those tasks), `RUSTOMIUM_TRACE_FRAMES` (frame transfers), `RUSTOMIUM_TRACE_REDRAW` (browser redraws), `RUSTOMIUM_TRACE_STARTUP` (startup phases), `RUSTOMIUM_TRACE_VIDEO` (video compositing once a second), `RUSTOMIUM_LOAD_STATS=1` (the page-load breakdown of `cargo xtask bench loadtime`), `RUSTOMIUM_MEM_STATS`, `OXJS_GC_STATS=1` and `OXJS_GC_TRACE=1`.

### Debugging pages with Chrome DevTools

rustOmium speaks the Chrome DevTools Protocol, so Chrome's own DevTools can debug its pages (Console, Network, Elements; no Sources/debugger yet):

```sh
rustomium --remote-debugging-port=9222 https://example.com
# prints: DevTools listening on ws://127.0.0.1:9222/devtools/browser/<id>
curl http://127.0.0.1:9222/json/list   # the tabs, with their webSocketDebuggerUrl
```

Then, in Chrome, open `devtools://devtools/bundled/inspector.html?ws=127.0.0.1:9222/devtools/page/<id>` with the `id` of a tab from `/json/list` (Chrome does not open `devtools://` URLs from its command line: paste it into the address bar). The Console shows the page's `console.*` calls and errors and evaluates expressions (objects expand), the Network panel lists requests with headers and response bodies, Elements shows the document tree, the box model and computed styles, and the left pane mirrors the page (screencast).

- `--remote-debugging-port=0` picks a free port (read it from the `DevTools listening on` line).
- `--headless --remote-debugging-port=<port> [url]`: no windows, for scripts and Puppeteer-style clients (a private profile unless `--profile`); `Browser.close` ends it.
- The server listens on 127.0.0.1 only (`--remote-debugging-address=::1` for IPv6 loopback). As in Chrome, requests whose `Host` is not an IP address or `localhost` are refused (DNS rebinding), WebSocket upgrades from web pages (an `Origin` other than Chrome's `devtools://devtools`) are refused unless allowed with `--remote-allow-origins=<origin,…>` (`*` for all), and `/json/new` needs `PUT`. Anyone who can reach the port controls the browser: do not use it with a profile holding your sign-ins.
- `RUSTOMIUM_DEVTOOLS_LOG=1` prints the methods clients called that are stubs or unknown.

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

The browser app has its own version (`0.1.0-alpha.6`, in `apps/browser/Cargo.toml`); pushing a tag `rustomium-v<version>` builds all packages in CI and creates a draft GitHub Release, unless a draft with the packages already exists (see [Releasing](packaging/README.md#releasing)). The Windows build needs no runtime (static C runtime), is a GUI-subsystem program (use `rustomium-cli.exe` for scripted command-line use), and falls back from the GPU to WARP or CPU rendering on machines without a usable GPU (`--disable-gpu` forces the CPU).

## Testbench

`cargo xtask testbench` measures compliance, page display, JavaScript speed and site compatibility, compared with Chrome, and writes a one-page report to `target/testbench/report.md` (also `.html` and `.json`). It reuses the `cargo xtask bench` harness: a loopback server with a recorded page corpus, Chrome driven over the DevTools Protocol, and an image diff. The numbers below come from a run on 2026-11-22: rustOmium 0.1.0-alpha.2 (release build at `7d54e7f`, plus working-tree changes) and Google Chrome 157.0.8103.79, on an AMD Ryzen Threadripper PRO 9965WX (24 cores / 48 threads, 127 GB RAM) with Windows 11 Pro. **The machine was busy with other builds** (59–93 % CPU load), so absolute times are pessimistic for both browsers. Page loads are medians of 7 runs.

**Compliance** (conformance suites; latest results in `target/conformance/`)

| Suite | Passed | Rate |
|---|---|---|
| test262 · test262 parse-only | 99,296 / 100,569 · 99,656 / 99,656 | 98.73 % · 100 % |
| html5lib-tests · WPT URL · css-parsing-tests | 9,019 · 4,276 · 8,366 (all) | 100 % |
| WPT testharness (all default directories) | 194,077 / 241,839 | 80.25 % |
| WPT CSS and SVG reftests | 6,501 / 8,790 | 73.96 % |

**Page display** (offline corpus, 1280×800; first paint / load event, median)

| Pages | rustOmium | Chrome | Similarity to Chrome |
|---|---|---|---|
| 6 real pages (Wikipedia, Hacker News, MDN, rust-lang.org, GitHub, example.com) | 179 / 309 ms | 130 / 123 ms | mean SSIM 0.83, median 8.7 % of pixels differ |
| Wikipedia article | 234 / 1812 ms | 152 / 140 ms | SSIM 0.71 |
| 11 synthetic CSS pages | — | — | mean SSIM 0.99, median 0.7 % of pixels differ |

**JavaScript speed** (median time per iteration, geometric mean per suite; lower is better)

| Suite | oxjs (engine only) | rustOmium (browser) | Chrome (V8) | rustOmium vs Chrome |
|---|---|---|---|---|
| SunSpider 1.0.2 (26 tests) | 23.7 ms | 23.9 ms | 0.74 ms | 33× slower |
| JetStream 2.2 subtests: Octane, SeaMonster, ARES-6, RexBench, CDjs, … (26, without `float-mm.c`) | 127 ms | 128 ms | 2.4 ms | 53× slower |
| Our microbenchmarks (8: properties, calls, closures, strings, arrays, regex, JSON, Map/Set) | 47.3 ms | 47.3 ms | 1.3 ms | 37× slower |
| Speedometer 3.1 · JetStream 2.2 (full) · MotionMark 1.3.2 | — | did not complete | 24.3 · 298 · 1815 | — |

**Site compatibility** (22 live sites from `tests/sitecompat/sites.txt`, 1280×900, headless)

| | Loaded | Blank | Timeout | Similarity to Chrome |
|---|---|---|---|---|
| rustOmium | 21 | 1 (microsoft.com) | 0 | mean SSIM 0.77 over 21 sites |
| Chrome | 21 | 0 | 1 (amazon.com) | reference |

Notes:

- **JavaScript.** oxide-js is a bytecode interpreter with a Cranelift baseline JIT (on by default since 2026-11-23, compiling hot functions on background threads; `OXJS_JIT=0`, `oxjs --no-jit` or `rustomium --no-jit` turn it off, and `cargo xtask bench jitspeed` compares the two), and no optimizing tier, so a gap of one to two orders of magnitude to V8 is expected. Each test runs through the same harness (`xtask/src/bench/jsharness.js`) in three ways: in `oxjs` (the engine alone), as a page in rustOmium's web view, and as the same page in Chrome. The suites are downloaded at pinned commits into `target/bench/suites/` and are not part of this repository: [SunSpider 1.0.2](https://github.com/WebKit/WebKit/tree/main/PerformanceTests/SunSpider/tests/sunspider-1.0.2) (WebKit `138b7cce`, BSD-style licence) and the synchronous, non-WebAssembly subtests of [JetStream 2.2](https://github.com/WebKit/JetStream) (`332d8ee1`, BSD-2-Clause; Octane tests BSD-3-Clause). The JavaScript rows come from a later `cargo xtask bench jsspeed` run (2026-11-23, same machine, with the baseline JIT on by default; the first run measured 130 ms, 666 ms and 170 ms in oxjs, and the interpreter alone 34.4 ms, 191 ms and 58.5 ms on 2026-11-22). The JetStream test `float-mm.c` takes about 25 s per iteration with the JIT (56 s on the interpreter; Chrome: 0.2 s) and is left out of the geometric mean; in that run all engines completed the other tests. The microbenchmarks are our own code (`xtask/src/bench/micro.js`); their results are checked against Chrome's. The `wasm` suite holds our own WebAssembly kernels (`xtask/src/bench/wasm/*.wat`: recursion, a sieve, matrix multiplication, CRC-32, Mandelbrot, calls into JS): on 2026-11-23 its geometric mean was 6.2 ms in oxjs, 5.9 ms in the web view and 2.3 ms in Chrome, and `jitspeed` measured the Cranelift tier 11.4× faster than the WebAssembly interpreter. The full suites (`cargo xtask bench js`) still do not complete: Speedometer stops on TodoMVC errors, JetStream needs WebAssembly, and MotionMark does not finish its first test. rustOmium's `performance.now()` does not advance within a task, so the harness times rustOmium pages with `Date.now()`.
- **Page display.** rustOmium's first paint is its first display list, Chrome's is first-contentful-paint. Each rustOmium run is a fresh process (40–80 ms of the time even on example.com); each Chrome run is a new tab in a running browser. Most pixel differences come from text rendering (anti-aliasing, font fallback, line heights). Chrome sometimes adds about 400 ms per navigation on this machine (seen on the synthetic pages), so its synthetic-page times are unreliable.
- **Site compatibility.** Live sites change from day to day, and some show bot checks to headless browsers. The gallery is in `target/sitecompat/<date>/index.html`.
- **Page-load breakdown** (`cargo xtask bench loadtime`, 2026-11-23): the recorded corpus plus heavier recorded sites (ansa.it, apple.com, microsoft.com, ti.com, BBC News, github.com), each run a fresh process that reports where the renderer's main thread spent its time (`RUSTOMIUM_LOAD_STATS=1`: script, style, layout, paint). Compared with the previous round (medians of 3 interleaved runs), ansa.it loads in 3.6 s instead of 5.5 s (first frame 1.2 s instead of 2.3 s), MDN in 0.31 s instead of 0.46 s and github.com in 0.60 s instead of 0.92 s, and style plus layout time dropped by 42 % over seven pages: layouts are kept when DOM changes cannot affect them (`RUSTOMIUM_VERIFY_LAYOUT=1` checks them against a full layout), images and web fonts relay out without a restyle, `:has()` and custom properties are cheaper to resolve, a preload scanner fetches scripts and stylesheets while the parser waits, and the Windows build uses the segment heap. A later round made relayout and restyle incremental (same corpus, medians of 3 interleaved runs against the previous build): layout keeps the fragments of unchanged subtrees (independent formatting contexts, flex and grid items, table cells, and blocks below any float) and relays out only the changed boxes and their ancestors; restyles stay incremental with shadow trees and container queries. Layout time fell from 218 to 63 ms on Wikipedia, 162 to 68 ms on MDN, 151 to 18 ms on github.com and 862 to 319 ms on ansa.it, style time from 288 to 80 ms on microsoft.com, and ansa.it loads in 3.5 s instead of 4.0 s. `RUSTOMIUM_VERIFY_LAYOUT=1` and `RUSTOMIUM_VERIFY_STYLE=1` compare every incremental result with a full one; `RUSTOMIUM_FULL_LAYOUT=1` and `RUSTOMIUM_FULL_RESTYLE=1` turn them off. A third round cut script time, which the baseline JIT had not changed (real pages run mostly run-once code): oxide-js compiles function bodies on their first call, reuses compiled code for repeated scripts, `eval` and `Function` sources (every iframe realm runs the same preludes), compiles bundles with huge scopes and case-insensitive regular expressions much faster and shares compiled `RegExp` patterns; the event loop collects garbage between tasks only once scripts have allocated enough, and `getElementById`, named access on `window`, base URL resolution and live collections keep their indexes across unrelated DOM changes. Script time fell from 2056 to 1532 ms on ansa.it, 1474 to 857 ms on microsoft.com, 168 to 71 ms on github.com's home page, 118 to 55 ms on a GitHub repository page and 199 to 149 ms on apple.com (same corpus, medians of 3 interleaved runs); on the live sites ansa.it's script time fell from 4.2 to 3.4 s and github.com's from 1.32 to 1.08 s. Peak memory of a page load grew by up to 15 %. A fourth round sped up the JavaScript engine itself: RegExp methods on unmodified RegExps run the matcher without building match arrays (`string-unpack-code` 2.8× and JetStream `regexp` 2.1× faster in oxjs), functions create their `prototype` object only when it is used, and the parser is about 20 % faster on large bundles (73 → 89 MB/s parsing, 51 → 60 MB/s through top-level compilation, eight recorded bundles). Script time fell from 1777 to 1557 ms on ansa.it, 907 to 838 ms on microsoft.com, 163 to 147 ms on apple.com and 70 to 58 ms on github.com's home page (same corpus, medians of 3 interleaved runs); see `crates/js/CHANGELOG.md`. A fifth round made the garbage collector generational (non-moving: minor collections mark and sweep only objects allocated since the previous collection; `OXJS_GC_GENERATIONAL=0` turns it off, `OXJS_GC_STATS=1` prints pause statistics): on the live sites GC time per load fell from 579 to 366 ms on microsoft.com (18.8 % to 12.4 % of script time), 307 to 287 ms on ansa.it and 161 to 153 ms on github.com, the longest pause from 56 to 35, 88 to 37 and 36 to 27 ms; on the recorded corpus ansa.it's GC time fell from 121 to 86 ms; peak memory is unchanged.
- **Startup and memory** (`cargo xtask bench all`, 2026-11-22): rustOmium needs 117 ms from a cold start to the first headless frame (Chrome: 546 ms to first contentful paint) and uses 55 MB with no page and 968 MB with 10 pages (Chrome: 421 MB and 1304 MB).

**Reproduce:**

```sh
cargo xtask testbench                  # everything (about an hour; needs Chrome); --quick, --no-chrome, --runs N
cargo xtask testbench --run-conformance --sitecompat   # also rerun the conformance suites and the live sites
cargo xtask testbench --baseline old/report.json       # fail on slowdowns over 25 % (--threshold) or lost passes
cargo xtask sitecompat [--site <name>]                 # live site captures and gallery only
cargo xtask bench <startup|pageload|js|jsspeed|memory|render|cache|all>   # individual benchmarks
cargo xtask bench loadtime [--compare old.exe] [--latency 40]   # page-load time breakdown (rustOmium only)
```

The fast, deterministic parts run as ordinary tests in `cargo xtask ci`: a microbenchmark smoke test on oxide-js, report generation from fixture JSON, baseline comparison and parsing of `sites.txt`. The full test bench is a manual command. The [Testbench workflow](.github/workflows/testbench.yml) (manual `workflow_dispatch`) runs `cargo xtask testbench --no-chrome --quick` and uploads the report as an artifact.

## Contributing

Contributions are welcome. Before opening a pull request, run `cargo xtask ci`. Standards behaviour should follow the WHATWG, W3C and ECMA-262 specifications, with spec links in code comments, and be covered by tests or conformance suites.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Third-party components (fonts, data files, dependencies) keep their own licenses; see the notices generated by `cargo xtask notices`.
