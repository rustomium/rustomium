//! **rustomium-webview** — an embeddable web view: show and drive web
//! content in a Rust application with rustOmium's own engine (HTML parser,
//! CSS, layout, Vello painting and the oxide-js JavaScript engine). No
//! system web view, no Chromium.
//!
//! ```no_run
//! use std::time::Duration;
//! use rustomium_webview::{WebView, WebViewOptions};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut view = WebView::new(WebViewOptions {
//!     size: (1024.0, 768.0),
//!     ..WebViewOptions::default()
//! })?;
//! view.register_handler("greet", |args| {
//!     let name = args.as_str().ok_or("expected a string")?;
//!     Ok(format!("Hello, {name}!").into())
//! });
//! view.load_html(
//!     r#"<h1 id=t>…</h1>
//!        <script>rustomium.invoke("greet", "web").then(s => t.textContent = s)</script>"#,
//!     None,
//! )?;
//! view.wait_until_loaded(Duration::from_secs(10))?;
//! let title = view.evaluate_js_blocking("t.textContent", Duration::from_secs(5))?;
//! assert_eq!(title, "Hello, web!");
//! view.render_to_pixels().save_png("page.png")?;
//! # Ok(())
//! # }
//! ```
//!
//! # Overview
//!
//! - **[`WebView`]**: one page. Navigation ([`WebView::load_url`],
//!   [`WebView::load_html`], history, reload/stop), sizing
//!   ([`WebView::resize`], [`WebView::set_device_pixel_ratio`]), input
//!   (mouse, wheel, keys, IME text; the view scrolls itself), and events
//!   ([`WebView::poll_events`] → [`WebViewEvent`]: title, URL, load state,
//!   frames, cursor, console, new-window requests, denied navigations).
//! - **[`WebContext`]**: the network service, cookie jar (in memory) and
//!   custom URL schemes shared by views, like a browser profile.
//!   [`WebContext::register_scheme`] serves `app://…` URLs from the
//!   application (bundled UI assets).
//! - **Frames**, three ways: [`WebView::render_to_pixels`] (CPU, an
//!   [`RgbaImage`]), [`WebView::render_to_texture`] (Vello into a texture
//!   of the host's `wgpu` device, feature `gpu`), or [`WebView::frame`]
//!   (the display list, for hosts that compose themselves).
//!   [`WebViewEvent::FrameReady`] says when to redraw.
//! - **JS ↔ host bridge**: [`WebView::register_handler`] exposes Rust
//!   functions to pages as `window.rustomium.invoke(name, args)` (a
//!   promise; the global's name is [`WebViewOptions::bridge_global`]);
//!   [`WebView::post_message`] / `window.rustomium.postMessage(data)`
//!   exchange JSON messages; [`WebView::evaluate_js`] runs a script and
//!   returns its result as JSON.
//! - **Navigation policy**: [`WebView::set_navigation_policy`] lets the
//!   host allow or deny navigations a page starts (e.g. open external
//!   links in the system browser instead).
//!
//! # Threading
//!
//! A `WebView` is used from one thread (it is not `Send`), typically the
//! host's UI thread. The renderer (HTML, CSS, layout, scripts) and the
//! network service run on their own threads; frames and events cross to
//! the host through channels and a shared frame slot. Nothing happens on
//! the host thread unless the host calls into the view: handlers, the
//! navigation policy and event delivery all run inside
//! [`WebView::poll_events`] (or the `wait_*` helpers). To avoid polling,
//! pass a [`Waker`] in [`WebViewOptions::waker`]: it is called from a
//! background thread whenever there is news, e.g. to post a user event to
//! a `winit` event loop. A [`WebContext`] is `Send + Sync` and its scheme
//! handlers run on helper threads.
//!
//! # Security
//!
//! Page JavaScript can only reach the host functions you register, and only
//! from documents allowed by [`BridgeAccess`] — by default content you
//! loaded yourself ([`WebView::load_html`], custom schemes, `file:`), never
//! arbitrary web pages. Arguments arrive as JSON from untrusted code:
//! validate them. Web pages cannot navigate to or load `file:` URLs or
//! custom schemes. Handler errors become rejected promises; a panicking
//! handler rejects the promise instead of unwinding into the engine.
//! Downloads are not supported: responses that cannot be displayed show an
//! internal page.
//!
//! # Cargo features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `gpu` | yes | [`WebView::render_to_texture`] (Vello on `wgpu`); off: no `wgpu` dependency |
//! | `network` | yes | HTTP(S) with hyper + rustls; off: only `load_html`, `data:`, `about:`, `file:` and custom schemes |
//! | `intl` | yes | `Intl` in page JavaScript (forwards to oxide-js's `intl`; does not shrink the build yet because the engine crates enable oxide-js's defaults) |
//!
//! # Multi-process plan (E3)
//!
//! Version 0.1 runs everything in the host process, on threads. The API
//! does not assume that: the view talks to its renderer only through the
//! renderer's IPC messages and a frame slot, scheme handlers are reached
//! through the network service's IPC protocol, and host functions run on
//! the host side of the bridge. Multi-process embedding will add
//! `rustomium_webview::run_subprocess_if_requested()`, to be called first
//! in the host's `main()` (CEF style: the host binary is re-executed with
//! `--process-type=renderer|network` and runs the child's main loop in an
//! OS sandbox, as the browser does today), plus an option to choose the
//! process model. Frames then arrive through shared memory, which the same
//! [`WebView`] methods hide. The bridge already checks the calling
//! document's URL against the site its renderer was started for, so a
//! compromised sandboxed renderer cannot claim another origin.

#![forbid(unsafe_code)]

mod bridge;
mod context;
mod history;
mod types;
mod view;

use std::fmt;

pub use bridge::{BridgeAccess, EvalHandle, JsError, Responder};
pub use context::{
    SchemeRequest, SchemeResponse, WebContext, WebContextOptions, mime_type_for_path,
};
/// The `wgpu` version [`WebView::render_to_texture`] expects (feature `gpu`).
#[cfg(feature = "gpu")]
pub use rustomium_gfx::wgpu;
pub use rustomium_gfx::{Color, DisplayList, RgbaImage};
pub use rustomium_renderer::ScreenInfo;
pub use serde_json;
pub use types::{
    ColorScheme, ConsoleLevel, Cursor, KeyboardEvent, LoadState, Modifiers, MouseButton,
    NavigationDecision, NavigationKind, NavigationRequest, Waker, WebViewEvent, WebViewOptions,
};
pub use view::{FrameView, WebView};

/// Errors of this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebViewError {
    /// The network service or a renderer could not be started.
    Launch(String),
    /// The URL could not be parsed (or is a `javascript:` URL).
    InvalidUrl(String),
    /// A custom scheme name is invalid or reserved by the platform.
    InvalidScheme(String),
    /// HTTP(S) needs the `network` feature.
    NetworkDisabled,
    /// The data is too large (documents, messages).
    TooLarge,
    /// The current document may not use the JS bridge
    /// ([`BridgeAccess`]), or the bridge is disabled.
    BridgeDenied,
    /// Waiting timed out.
    Timeout,
    /// The renderer crashed.
    Crashed,
    /// GPU rendering failed (wrong texture format or usage, device errors).
    Gpu(String),
}

impl fmt::Display for WebViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebViewError::Launch(e) => write!(f, "cannot start the engine: {e}"),
            WebViewError::InvalidUrl(u) => write!(f, "invalid URL: {u}"),
            WebViewError::InvalidScheme(s) => write!(f, "invalid or reserved URL scheme: {s}"),
            WebViewError::NetworkDisabled => {
                f.write_str("HTTP(S) needs the `network` feature of rustomium-webview")
            }
            WebViewError::TooLarge => f.write_str("too large"),
            WebViewError::BridgeDenied => {
                f.write_str("the current document may not use the JS bridge")
            }
            WebViewError::Timeout => f.write_str("timed out"),
            WebViewError::Crashed => f.write_str("the renderer crashed"),
            WebViewError::Gpu(e) => write!(f, "GPU error: {e}"),
        }
    }
}

impl std::error::Error for WebViewError {}
