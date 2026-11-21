# rustomium-webview

An embeddable web view for Rust applications, built on rustOmium's own
engine: HTML parser, CSS cascade and layout, Vello painting and the
oxide-js JavaScript engine. No system web view, no Chromium, no C/C++.

Status: **0.1.0-alpha.1**, single-process (renderer and network service
run on threads of your process). Roadmap milestone E2; multi-process
embedding (E3) is planned, see below.

## Quick start

```rust
use std::time::Duration;
use rustomium_webview::{WebView, WebViewOptions, serde_json::json};

let mut view = WebView::new(WebViewOptions { size: (800.0, 600.0), ..Default::default() })?;

// A Rust function page JavaScript can call: rustomium.invoke("add", {a, b}).
view.register_handler("add", |args| {
    let a = args["a"].as_i64().ok_or("a must be an integer")?;
    let b = args["b"].as_i64().ok_or("b must be an integer")?;
    Ok(json!(a + b))
});

view.load_html(r#"<h1 id=out>…</h1>
  <script>rustomium.invoke("add", {a: 2, b: 40}).then(n => out.textContent = n)</script>"#, None)?;
view.wait_until_loaded(Duration::from_secs(10))?;

let text = view.evaluate_js_blocking("out.textContent", Duration::from_secs(5))?;
println!("page says {text}");
view.render_to_pixels().save_png("page.png")?;   // or render_to_texture(&device, &queue, &tex)
```

In a windowed app, call `view.poll_events()` from your event loop (or when
the `waker` you passed fires) and redraw on `WebViewEvent::FrameReady`.

## Examples

```sh
cargo run -p rustomium-webview --example headless_screenshot -- https://example.com out.png
cargo run -p rustomium-webview --example winit_browser -- https://en.wikipedia.org/wiki/Rust
cargo run -p rustomium-webview --example app_ui      # app:// assets + JS ↔ Rust bridge
```

## What you get

| Area | API |
|---|---|
| Navigation | `load_url`, `load_html(html, base_url)`, `reload`, `stop`, `go_back`/`go_forward`, `url()`, `title()`, `load_state()` |
| Size and input | `resize`, `set_device_pixel_ratio`, `set_color_scheme`, `mouse_move/down/up/wheel`, `key_down/up`, `text_input` (IME), `focus/blur`, `scroll_to/by`, copy/cut/paste/select all, find in page |
| Frames | `render_to_pixels()` (CPU), `render_to_texture(&wgpu::Device, &wgpu::Queue, &wgpu::Texture)` (Vello), `frame()` (display list); `FrameReady` events |
| Events | title, URL, load state, load failures, console, cursor, hovered link, new-window requests, denied navigations, clipboard writes, crashes |
| JS bridge | `register_handler` / `register_async_handler` (→ `rustomium.invoke(name, args)` promises), `post_message` / `rustomium.postMessage`, `evaluate_js` (JSON results, awaits promises) |
| Policy | `set_navigation_policy` (allow/deny page navigations, e.g. open external links in the system browser) |
| App assets | `register_scheme("app", |req| SchemeResponse::file(path, bytes))` |

## Cargo features

| Feature | Default | Effect |
|---|---|---|
| `gpu` | on | `render_to_texture` with Vello on wgpu (re-exported as `rustomium_webview::wgpu`). Off: no wgpu in the tree. |
| `network` | on | HTTP(S) via hyper + rustls. Off: only `load_html`, `data:`, `about:`, `file:` and custom schemes. |
| `intl` | on | `Intl` in page JavaScript (forwards to oxide-js's `intl`). Turning it off removes ICU4X data from the build; `toLocaleString` and friends then use locale-independent formatting. |
| `temporal` | on | The `Temporal` global in page JavaScript (forwards to oxide-js's `temporal`, which also brings the IANA time zone database used by `Date`; without `intl` and `temporal`, `Date` uses UTC). |

## Threading

A `WebView` is used from one thread (it is not `Send`); host functions and
the navigation policy run on that thread inside `poll_events()` /
`wait_*()`, so they may capture `Rc` state. The renderer and the network
service run on background threads; frames and events cross through
channels. A `Waker` callback (in `WebViewOptions`) tells your event loop
when there is news. `WebContext` (network service, in-memory cookies,
custom schemes; shared between views like a browser profile) is
`Send + Sync`; scheme handlers run on helper threads.

## Security notes

- Page JavaScript can reach **only the handlers you register**, and only
  from documents allowed by `BridgeAccess` — by default content you loaded
  yourself (`load_html`, custom schemes, `file:`), never arbitrary web pages.
  Add web origins explicitly with `BridgeAccess::with_origins`.
- Handler arguments are JSON from untrusted code: **validate them**. Errors
  become rejected promises; a panicking handler rejects instead of unwinding.
- `post_message` refuses to send to documents outside the bridge access (data
  meant for your UI never reaches a page the user navigated to).
- Web pages cannot load or navigate to `file:` URLs or your custom schemes;
  `javascript:` URLs never navigate.
- The single-process build has no OS sandbox: a renderer bug is a bug in
  your process. Load untrusted sites with that in mind (E3 adds sandboxed
  renderer processes).
- Downloads are not supported: responses that cannot be shown display an
  internal page.

## Multi-process plan (E3)

The API already talks to the renderer only through IPC messages and a frame
slot, and custom schemes go through the network service's IPC protocol. E3
adds `rustomium_webview::run_subprocess_if_requested()` for the top of the
host's `main()`: the host binary is re-executed with
`--process-type=renderer|network` and runs sandboxed, as the rustOmium
browser does today. The bridge already cross-checks the calling document
against its renderer's site lock.

## Publishing

`publish = false` for now: every `rustomium-*` crate it depends on
(renderer, net, gfx, ipc, url, and the engine crates behind them) is
unpublished. Publishing is a separate step (roadmap E4).

## License

MIT OR Apache-2.0.
