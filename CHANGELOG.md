# Changelog

Changes to the rustOmium browser app. The `oxide-js` and `rustomium-webview`
libraries have their own changelogs and versions.

## [Unreleased]

### Added

- **Canvas 2D.** `<canvas>` and `OffscreenCanvas` (also in workers) with
  `CanvasRenderingContext2D`: transforms, solid colours, linear, radial
  and conic gradients, patterns, all `globalCompositeOperation` modes,
  shadows, line styles and dashes, paths and `Path2D` (including SVG path
  data), clipping, hit testing, text with `measureText()`, `drawImage()`,
  `ImageData` / `getImageData()` / `putImageData()`, `ImageBitmap` and
  `createImageBitmap()`, `toDataURL()` / `toBlob()` (PNG). Drawing is
  rasterized on the CPU with Vello CPU into a bitmap the page paints like
  an image; it works in the sandboxed renderer and in `--single-process`.

## [0.1.0-alpha.3] - 2026-11-23

### Added

- **Baseline JIT for JavaScript, on by default.** oxide-js compiles hot
  functions with Cranelift on background threads; the interpreter keeps
  running until the code is ready. `--no-jit`, the `javascript_jit` pref
  or `OXJS_JIT=0` turn it off; where a platform forbids executable
  memory the browser falls back to the interpreter.
- **Unresponsive-page detection.** A tab whose renderer stops answering
  shows "This page is not responding"; Esc or Stop ends it and Reload
  starts a new renderer.
- **Cross-tab workers.** `BroadcastChannel`, `SharedWorker` and
  transferred message ports work across tabs; service workers gain
  navigation preload, `Service-Worker-Allowed`, iframe interception and
  timeouts for stuck workers.
- **Testbench.** `cargo xtask testbench` reports page-load, JavaScript
  speed and conformance; `cargo xtask sitecompat` screenshots a site
  list; `cargo xtask bench loadtime` / `jitspeed` measure page loads and
  the JIT.

### Changed

- **JavaScript 4-5x faster than alpha.2:** a rewritten interpreter
  (inline caches, fast calls, ropes, compiler peepholes) plus the JIT.
  SunSpider 23.7 ms (was about 135 ms), JetStream subset 127 ms (was
  about 640 ms).
- **Faster page loads.** Incremental layout and restyle (including
  shadow DOM and container queries), a preload scanner, styles and fonts
  ahead of images, cheaper `:has()` and custom properties, and the
  Windows segment heap. ansa.it loads in about 3.5 s instead of 5.5 s on
  the recorded corpus; github.com in 0.35 s instead of 0.92 s.
- `performance.now()` is a real monotonic clock with per-frame time
  origins.

### Fixed

- Pages that never go idle (message loops) no longer freeze their tab.
- ti.com renders (`document.currentScript` during the script's
  microtasks; observable `adoptedStyleSheets`); apple.com's navigation
  bar shows (computed custom properties); microsoft.com renders.
- Form submission no longer recurses from an `invalid` listener;
  terminated workers release IndexedDB connections; `register()` no
  longer applies `updateViaCache` before the script is fetched; event
  handler attributes use their own document as the incumbent.
- macOS: renderer sockets are no longer inherited by unrelated child
  processes.

### Known issues

- JavaScript is still 30-50x slower than Chrome; JS-heavy sites are
  dominated by script time.
- The JIT is tested on Windows only; Linux and macOS are reasoned from
  code (the interpreter fallback is automatic).
- macOS remains Tier 2; a multi-process screenshot test still differs
  there.

## [0.1.0-alpha.2] - 2026-11-22

### Added

- **Downloads.** Toolbar button with progress and a downloads bubble, a
  `rustomium://downloads` page, pause and resume (HTTP `Range`), retry and
  cancel, safe file naming, warnings for dangerous file types (keep or
  discard), and Mark-of-the-Web on Windows so SmartScreen applies. `Ctrl+J`;
  `Ctrl+S` saves the page.
- **Password manager.** "Save password?" and "Update password?" prompts, a
  sign-in dropdown drawn by the browser (not the page), a password generator,
  and a `rustomium://passwords` page with search, edit, CSV import and export.
  Passwords are stored encrypted (AES-256-GCM, key protected by DPAPI on
  Windows) and are only offered to the site they belong to; a renderer that
  asks for another site's passwords is terminated.
- **HTTP disk cache** following RFC 9111 (freshness, revalidation, `Vary`),
  partitioned per site, with LRU eviction and a size limit in Settings. The
  sandboxed network process never touches the disk. Reload revalidates,
  `Ctrl+Shift+R` / `Shift+F5` bypass the cache, and "Clear browsing data >
  Cached files" empties it. Private windows keep it in memory only.
- **Web workers and service workers.** Dedicated and shared workers on their
  own threads, `MessageChannel`, `BroadcastChannel`, transferable buffers and
  ports. Service workers with install/activate, `fetch` interception, Cache
  API and offline pages.
- **CSS animations and transitions** on a real timeline (easing, events,
  transitions on `:hover`); `element.animate()` uses the same engine.
  Animating `transform`, `opacity` and colours does not re-lay out the page,
  and idle pages draw no frames. `prefers-reduced-motion` media feature.
- **Container queries:** `@container`, `container-type`, `container-name` and
  the `cq*` units.
- **`document.cookie`** and the Cookie Store API, with per-site rules enforced
  by the network service (HttpOnly cookies stay hidden from pages).
- A real app menu (the ⋮ button) and new Settings sections for Downloads,
  Cache and Passwords. `Ctrl+H` opens History.

### Changed

- Slow scripts: instead of stopping a script after 5 s, the browser shows a
  non-blocking "page is slow" notice and stops the script at 30 s
  (`--script-timeout` to change it).
- Faster restyles: style rules are indexed by attribute name, `:root` and
  simple `:is()`/`:where()` selectors.

### Fixed

- DuckDuckGo's logo size, GitHub's home page (hero, sign-up form), Reddit and
  Amazon (their bot checks now complete), Google and YouTube consent dialogs,
  and Apple's animated banner.
- Inline-style numbers below 1 were serialized without the leading zero
  (`.55`), which sent some scripts down old-IE code paths.

### Known issues

- Stack Overflow stays on its Cloudflare check (it needs WebRTC, canvas and
  WebGL, which are not implemented yet).
- Microsoft's home page takes 15–18 s of script before it renders.
- Workers and `BroadcastChannel` don't reach other tabs; downloads started by
  a form `POST` or a `blob:` link are not supported.
- Redirecting output to `NUL` (`2>NUL`) breaks multi-process runs on Windows;
  redirect to a file or use `--single-process`.

## [0.1.0-alpha.1] - 2026-11-21

First alpha: Windows installer and portable zip, Linux AppImage.
