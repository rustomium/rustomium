# rustOmium

rustOmium is an open-source desktop web browser written in Rust. It has its own HTML/CSS rendering engine and its own JavaScript engine, and a familiar Chrome-style interface. It doesn't embed Blink, WebKit, Gecko, V8, SpiderMonkey or any other existing engine: parsing, the DOM, styling, layout, painting and JavaScript execution are all implemented in this repository.

- **Engine:** WHATWG HTML parser and DOM; CSS cascade with selectors level 4 (`:has()`), layers, nesting and custom properties; block, inline, float, flexbox, grid and table layout; transforms; backgrounds, gradients and masks; vector SVG; web fonts.
- **JavaScript:** *oxide-js*, a from-scratch ES2025+ engine in safe Rust, with `Intl` and `Temporal`. Also usable on its own as a library.
- **Browser:** tabs in the title bar, an address bar with search, history navigation, find in page, forms, text selection, copy and paste, and editing.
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

- No persistent storage yet (history, bookmarks, cookies, `localStorage` and IndexedDB are in memory or missing). No workers or service workers.
- No audio/video, WebRTC, WebAssembly or WebGL/WebGPU.
- Linux and macOS sandboxes are written but have not been tested yet.
- Some real-site features still break (for example, parts of GitHub's file list stay on loading placeholders).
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
```

Keyboard shortcuts follow Chrome's (Ctrl+T, Ctrl+W, Ctrl+L, Ctrl+Tab, Ctrl+F, Alt+←/→, F5 and so on).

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

## Benchmarks vs Chrome

*This chapter is a placeholder. Results will be added once the benchmark harness is in place.*

### Methodology

*To be defined: hardware, operating system, browser versions, build profile, number of runs, and how results are collected.*

### Speed

| Benchmark | rustOmium | Chrome | Ratio |
|---|---|---|---|
| Cold start to first window | — | — | — |
| Page load: Wikipedia article (first paint / load) | — | — | — |
| Page load: top-sites set (median) | — | — | — |
| Speedometer 3 | — | — | — |
| JetStream 2 | — | — | — |
| MotionMark | — | — | — |
| Memory: empty browser / 10 tabs | — | — | — |

### Rendering fidelity

| Measure | rustOmium | Chrome |
|---|---|---|
| WPT CSS reftests (same subset) | — | — |
| Pixel difference vs Chrome on a top-sites set | — | — |
| Visual comparison gallery | — | — |

## Contributing

Contributions are welcome. Before opening a pull request, run `cargo xtask ci`. Standards behaviour should follow the WHATWG, W3C and ECMA-262 specifications, with spec links in code comments, and be covered by tests or conformance suites.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Third-party components (fonts, data files, dependencies) keep their own licenses; see the notices generated by `cargo xtask notices`.
