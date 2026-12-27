//! Options, events and input types.

use std::fmt;
use std::sync::Arc;

pub use rustomium_renderer::{ClickModifiers as Modifiers, MouseButton, PageCursor as Cursor};

/// Called (from another thread) when the web view has news for the host:
/// a frame, an event, a script result. Use it to wake the host's event
/// loop (e.g. `winit::event_loop::EventLoopProxy::send_event`), then call
/// [`WebView::poll_events`](crate::WebView::poll_events) on the host thread.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// The user's preferred colour scheme (`prefers-color-scheme`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ColorScheme {
    /// Light (the default).
    #[default]
    Light,
    /// Dark.
    Dark,
}

/// Options for a new [`WebView`](crate::WebView).
#[derive(Clone)]
pub struct WebViewOptions {
    /// Viewport size in CSS pixels (width, height).
    pub size: (f32, f32),
    /// Device pixels per CSS pixel (window scale factor). Frames rendered
    /// with [`WebView::render_to_pixels`](crate::WebView::render_to_pixels)
    /// have `size × device_pixel_ratio` pixels.
    pub device_pixel_ratio: f32,
    /// Run page JavaScript. When off, `<noscript>` content shows and the JS
    /// bridge is unavailable.
    pub javascript: bool,
    /// The `User-Agent` header for the view's own context (only used by
    /// [`WebView::new`](crate::WebView::new); a shared
    /// [`WebContext`](crate::WebContext) has its own).
    pub user_agent: Option<String>,
    /// The preferred colour scheme.
    pub color_scheme: ColorScheme,
    /// Use the system's fonts. When off only the bundled font is used,
    /// which makes rendering identical across machines (tests).
    pub system_fonts: bool,
    /// Name of the JS bridge's global object in pages
    /// (`window.<name>.invoke(...)`); `None` disables the bridge (and
    /// [`WebView::evaluate_js`](crate::WebView::evaluate_js)).
    pub bridge_global: Option<String>,
    /// Report `console.*` output and script errors as
    /// [`WebViewEvent::Console`].
    pub forward_console: bool,
    /// Called when there is news for the host (see [`Waker`]).
    pub waker: Option<Waker>,
}

impl Default for WebViewOptions {
    fn default() -> Self {
        WebViewOptions {
            size: (800.0, 600.0),
            device_pixel_ratio: 1.0,
            javascript: true,
            user_agent: None,
            color_scheme: ColorScheme::Light,
            system_fonts: true,
            bridge_global: Some("rustomium".into()),
            forward_console: true,
            waker: None,
        }
    }
}

impl fmt::Debug for WebViewOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebViewOptions")
            .field("size", &self.size)
            .field("device_pixel_ratio", &self.device_pixel_ratio)
            .field("javascript", &self.javascript)
            .field("user_agent", &self.user_agent)
            .field("color_scheme", &self.color_scheme)
            .field("system_fonts", &self.system_fonts)
            .field("bridge_global", &self.bridge_global)
            .field("forward_console", &self.forward_console)
            .field("waker", &self.waker.is_some())
            .finish()
    }
}

/// Loading progress of the current document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LoadState {
    /// Nothing was loaded yet.
    #[default]
    Idle,
    /// Fetching or parsing.
    Loading,
    /// Parsed; images, stylesheets or scripts may still be loading.
    Interactive,
    /// Everything loaded (or failed, or was stopped).
    Complete,
}

/// What started a navigation the page asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationKind {
    /// The user activated a link.
    Link,
    /// A script (`location.href = ...`, `location.assign/replace`).
    Script,
    /// A form submission.
    FormSubmission,
}

/// A navigation the page asked for, given to the policy installed with
/// [`WebView::set_navigation_policy`](crate::WebView::set_navigation_policy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationRequest {
    /// The target URL.
    pub url: String,
    /// The URL of the current document.
    pub from: String,
    /// What started it.
    pub kind: NavigationKind,
}

/// The policy's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationDecision {
    /// Navigate.
    Allow,
    /// Stay on the current page ([`WebViewEvent::NavigationDenied`] is
    /// reported, e.g. to open the URL in the system browser instead).
    Deny,
}

/// Severity of a console message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleLevel {
    /// `console.log` / `console.debug`.
    Log,
    /// `console.info`.
    Info,
    /// `console.warn`.
    Warn,
    /// `console.error` and uncaught script errors.
    Error,
}

/// Something the host may want to react to, from
/// [`WebView::poll_events`](crate::WebView::poll_events).
#[derive(Debug, Clone, PartialEq)]
pub enum WebViewEvent {
    /// The picture changed (new frame or scroll): redraw.
    FrameReady,
    /// The document title changed.
    TitleChanged(String),
    /// The URL changed (navigation commit, `history.pushState`, fragment).
    UrlChanged(String),
    /// The load state changed.
    LoadStateChanged(LoadState),
    /// A navigation failed; an error page is shown.
    LoadFailed {
        /// The URL that failed.
        url: String,
    },
    /// The page wants a new window (`target=_blank`, middle click,
    /// `window.open` with a user gesture). Nothing happens unless the host
    /// acts, e.g. with [`WebView::load_url`](crate::WebView::load_url).
    NewWindowRequested {
        /// The URL (the body of a form that is posted there is not told).
        url: String,
        /// Whether it should be shown in the foreground.
        foreground: bool,
    },
    /// The navigation policy (or the built-in rules) refused a navigation.
    NavigationDenied {
        /// The request.
        request: NavigationRequest,
    },
    /// A console message or script error (with
    /// [`WebViewOptions::forward_console`]).
    Console {
        /// Severity.
        level: ConsoleLevel,
        /// The text.
        message: String,
    },
    /// The page sent a message with `window.rustomium.postMessage(data)`
    /// (only from documents the bridge access allows).
    Message {
        /// The data.
        data: serde_json::Value,
        /// The sending document's URL.
        url: String,
    },
    /// The mouse cursor to show over the view changed.
    CursorChanged(Cursor),
    /// The link under the pointer changed (for a status bar).
    HoveredLinkChanged(Option<String>),
    /// The page copied text to the clipboard (a copy command or
    /// `navigator.clipboard.writeText`); the host may put it on the system
    /// clipboard.
    ClipboardWrite {
        /// `text/plain`.
        text: String,
        /// `text/html`, if any.
        html: Option<String>,
    },
    /// Find-in-page results ([`WebView::find`](crate::WebView::find)).
    FindResult {
        /// Number of matches.
        matches: u32,
        /// 1-based index of the current match (0: none).
        active: u32,
    },
    /// The renderer stopped (crashed or was killed). The next navigation
    /// starts a new one.
    Crashed,
}

/// A key press or release ([`WebView::key_down`](crate::WebView::key_down)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardEvent {
    /// The DOM `key` value: a character (`"a"`, `"A"`, `"é"`) or a named
    /// key (`"Enter"`, `"Backspace"`, `"ArrowDown"`, `"Tab"`, `"Escape"`,
    /// `" "` for Space, ...).
    pub key: String,
    /// The DOM `code` value (`"KeyA"`, `"Enter"`, ...; may be empty).
    pub code: String,
    /// Text inserted by the key press, if any (usually `key` for
    /// characters).
    pub text: Option<String>,
    /// Modifier keys held.
    pub modifiers: Modifiers,
    /// Auto-repeat.
    pub repeat: bool,
}

impl KeyboardEvent {
    /// A key event for `key`, with a derived `code` (US layout) and, for
    /// single characters, the character as text.
    pub fn new(key: impl Into<String>) -> KeyboardEvent {
        let key: String = key.into();
        let mut chars = key.chars();
        let (code, text) = match (chars.next(), chars.next()) {
            (Some(' '), None) => ("Space".to_owned(), Some(" ".to_owned())),
            (Some(c), None) if c.is_ascii_alphabetic() => (
                format!("Key{}", c.to_ascii_uppercase()),
                Some(c.to_string()),
            ),
            (Some(c), None) if c.is_ascii_digit() => (format!("Digit{c}"), Some(c.to_string())),
            (Some(c), None) => (String::new(), Some(c.to_string())),
            _ => (key.clone(), None),
        };
        KeyboardEvent {
            key,
            code,
            text,
            modifiers: Modifiers::default(),
            repeat: false,
        }
    }

    /// The same event with these modifiers.
    pub fn with_modifiers(mut self, modifiers: Modifiers) -> KeyboardEvent {
        self.modifiers = modifiers;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_events() {
        let a = KeyboardEvent::new("a");
        assert_eq!((a.code.as_str(), a.text.as_deref()), ("KeyA", Some("a")));
        let enter = KeyboardEvent::new("Enter");
        assert_eq!((enter.code.as_str(), enter.text), ("Enter", None));
        assert_eq!(KeyboardEvent::new(" ").code, "Space");
        assert_eq!(KeyboardEvent::new("7").code, "Digit7");
    }
}
