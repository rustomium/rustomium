//! Messages between the browser and a renderer.
//!
//! Everything here crosses the process boundary through `rustomium-ipc`,
//! so it is plain serializable data. Display lists reference shared font
//! and image blobs: in-process renderers put them into a
//! [`crate::FrameSlot`] directly, renderer processes send them encoded
//! ([`FromRenderer::Frame`], through shared memory, see [`crate::remote`]);
//! either way [`FromRenderer::FrameReady`] announces them.
//!
//! Coordinates are CSS px. Document coordinates have their origin at the
//! top-left corner of the document (scroll offset not applied).

pub use rustomium_bindings::pip::PipEvent;
pub use rustomium_bindings::speech::{SpeechEvent, SpeechRequest, Spoken, Voice};
use rustomium_ipc::{Validate, ValidationError};
use serde::{Deserialize, Serialize};

/// Identifies one navigation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NavigationId(pub u64);

/// Size and scale of the renderer's viewport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    /// Width in CSS px.
    pub width: f32,
    /// Height in CSS px.
    pub height: f32,
    /// Device pixels per CSS px (selects `srcset` candidates).
    pub scale: f32,
    /// Whether the user prefers a dark colour scheme.
    pub dark: bool,
}

impl Default for Viewport {
    fn default() -> Self {
        Viewport {
            width: 800.0,
            height: 600.0,
            scale: 1.0,
            dark: false,
        }
    }
}

impl Viewport {
    /// The viewport with sizes clamped to sane, finite values.
    pub fn sanitized(self) -> Viewport {
        let clamp = |v: f32, lo: f32, hi: f32, default: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                default
            }
        };
        Viewport {
            width: clamp(self.width, 1.0, 16_384.0, 800.0),
            height: clamp(self.height, 1.0, 16_384.0, 600.0),
            scale: clamp(self.scale, 0.25, 8.0, 1.0),
            dark: self.dark,
        }
    }
}

/// The screen a tab is shown on and the browser window around it, in CSS
/// px of the screen's scale (desktop coordinates for positions): what
/// `window.screen`, `outerWidth`/`outerHeight`, `screenX`/`screenY` and
/// the `device-*` media features report, the same in every frame of the
/// tab (out-of-process frames included).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// The screen's left edge.
    pub x: f32,
    /// The screen's top edge.
    pub y: f32,
    /// The screen's width.
    pub width: f32,
    /// The screen's height.
    pub height: f32,
    /// The work area (the screen without the taskbar): left.
    pub avail_x: f32,
    /// The work area's top.
    pub avail_y: f32,
    /// The work area's width.
    pub avail_width: f32,
    /// The work area's height.
    pub avail_height: f32,
    /// Bits per pixel (`screen.colorDepth`).
    pub color_depth: u8,
    /// The browser window's outer left edge.
    pub window_x: f32,
    /// The browser window's outer top edge.
    pub window_y: f32,
    /// The browser window's outer width.
    pub window_width: f32,
    /// The browser window's outer height.
    pub window_height: f32,
    /// The number of simultaneous touch contacts the device supports
    /// (`navigator.maxTouchPoints`; 0: no touch input, and no
    /// `ontouchstart` handlers, as in Chrome on desktops).
    #[serde(default)]
    pub max_touch_points: u8,
}

impl ScreenInfo {
    /// A screen and window exactly the size of `viewport` (headless
    /// browsers, embedders that tell nothing).
    pub fn of_viewport(viewport: Viewport) -> ScreenInfo {
        let (w, h) = (viewport.width, viewport.height);
        ScreenInfo {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
            avail_x: 0.0,
            avail_y: 0.0,
            avail_width: w,
            avail_height: h,
            color_depth: 24,
            window_x: 0.0,
            window_y: 0.0,
            window_width: w,
            window_height: h,
            max_touch_points: 0,
        }
    }

    /// The info with every value finite and within sane bounds.
    pub fn sanitized(self) -> ScreenInfo {
        let pos = |v: f32| {
            if v.is_finite() {
                v.clamp(-65_536.0, 65_536.0)
            } else {
                0.0
            }
        };
        let size = |v: f32| {
            if v.is_finite() {
                v.clamp(1.0, 65_536.0)
            } else {
                1.0
            }
        };
        ScreenInfo {
            x: pos(self.x),
            y: pos(self.y),
            width: size(self.width),
            height: size(self.height),
            avail_x: pos(self.avail_x),
            avail_y: pos(self.avail_y),
            avail_width: size(self.avail_width),
            avail_height: size(self.avail_height),
            color_depth: if matches!(self.color_depth, 8..=48) {
                self.color_depth
            } else {
                24
            },
            window_x: pos(self.window_x),
            window_y: pos(self.window_y),
            window_width: size(self.window_width),
            window_height: size(self.window_height),
            max_touch_points: self.max_touch_points.min(32),
        }
    }
}

/// Options fixed for the lifetime of a renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendererOptions {
    /// Use system fonts (otherwise only the bundled font, for deterministic tests).
    pub system_fonts: bool,
    /// Run page scripts (`false`: parse with the scripting flag off, so
    /// `<noscript>` content shows).
    pub javascript: bool,
    /// Print `console.*` output and script errors to stderr.
    pub logging: bool,
}

impl Default for RendererOptions {
    fn default() -> Self {
        RendererOptions {
            system_fonts: true,
            javascript: true,
            logging: false,
        }
    }
}

/// Settings of an embedding application (`rustomium-webview`), sent once
/// with [`ToRenderer::Embedder`] right after [`ToRenderer::Init`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedderSettings {
    /// Report `console.*` output and script errors with
    /// [`FromRenderer::Console`].
    pub forward_console: bool,
    /// Install the host bridge (`rustomium_bindings::host_bridge`) under
    /// this global name in every scripted document; needed for
    /// [`ToRenderer::EvaluateJs`], [`ToRenderer::HostReply`] and
    /// [`ToRenderer::PostMessage`].
    pub host_bridge: Option<String>,
    /// Videos can have a window of their own (Picture-in-Picture).
    pub video_windows: bool,
    /// Pages can have text spoken (speech synthesis).
    pub speech: bool,
    /// Pages can have a colour picked and learn when the user is idle.
    pub desktop: bool,
}

/// A mouse button, for clicks on content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    /// Left / primary.
    Primary,
    /// Middle / wheel.
    Middle,
    /// Right / secondary (context menu).
    Secondary,
}

impl MouseButton {
    /// The DOM `MouseEvent.button` value.
    pub fn dom_button(self) -> i16 {
        match self {
            MouseButton::Primary => 0,
            MouseButton::Middle => 1,
            MouseButton::Secondary => 2,
        }
    }

    /// The DOM `MouseEvent.buttons` bit.
    pub fn dom_buttons_bit(self) -> u16 {
        match self {
            MouseButton::Primary => 1,
            MouseButton::Secondary => 2,
            MouseButton::Middle => 4,
        }
    }
}

/// What happened to a touch contact ([`ToRenderer::Touch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    /// It touched the surface.
    Start,
    /// It moved.
    Move,
    /// It was lifted.
    End,
    /// The system canceled it.
    Cancel,
}

impl TouchPhase {
    /// The phase's name for the page's `touchInput` hook.
    pub fn as_str(self) -> &'static str {
        match self {
            TouchPhase::Start => "start",
            TouchPhase::Move => "move",
            TouchPhase::End => "end",
            TouchPhase::Cancel => "cancel",
        }
    }
}

/// Modifier keys held during an input event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClickModifiers {
    /// The platform command key: Control (Command on macOS). Selects new
    /// tab dispositions for links.
    pub command: bool,
    /// Shift.
    pub shift: bool,
    /// Control (`ctrlKey`).
    #[serde(default)]
    pub ctrl: bool,
    /// Alt / Option (`altKey`).
    #[serde(default)]
    pub alt: bool,
    /// Windows / Command / Super (`metaKey`).
    #[serde(default)]
    pub meta: bool,
}

/// Where a link should open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// Replace the current page.
    CurrentTab,
    /// A new tab in the background.
    NewBackgroundTab,
    /// A new tab that is activated.
    NewForegroundTab,
}

/// An editing command from the browser UI (shortcut or context menu).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditCommand {
    /// Copy the selection (`copy` event, then the clipboard).
    Copy,
    /// Cut the selection.
    Cut,
    /// Paste clipboard contents read by the browser (`paste` event, then
    /// insertion into editable content).
    Paste {
        /// `text/plain`.
        text: String,
        /// `text/html`, if the clipboard has it.
        html: Option<String>,
        /// The clipboard's image as PNG, if it has one (a file of the
        /// `paste` event's `clipboardData`).
        png: Option<Vec<u8>>,
    },
    /// Select all.
    SelectAll,
}

/// An image for the system clipboard: straight (not premultiplied) RGBA,
/// rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// What `navigator.clipboard.write()` puts on the clipboard (the renderer
/// decoded and checked the image: the browser never parses page PNGs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWrite {
    /// `text/plain`.
    pub text: Option<String>,
    /// `text/html`.
    pub html: Option<String>,
    /// `image/png`, decoded.
    pub image: Option<ClipboardImage>,
    /// Web custom formats: (`web <MIME type>`, bytes).
    pub custom: Vec<(String, Vec<u8>)>,
}

impl ClipboardWrite {
    /// Checks sizes and format names (as [`Validate`] does).
    pub fn check(&self) -> Result<(), ValidationError> {
        let text_ok = |t: &Option<String>| t.as_ref().is_none_or(|t| t.len() <= MAX_CLIPBOARD_LEN);
        if !text_ok(&self.text) || !text_ok(&self.html) {
            return Err(ValidationError::new("clipboard data too large"));
        }
        if let Some(i) = &self.image {
            let len = u64::from(i.width) * u64::from(i.height) * 4;
            if i.width == 0
                || i.height == 0
                || len != i.rgba.len() as u64
                || i.rgba.len() > MAX_CLIPBOARD_IMAGE_LEN
            {
                return Err(ValidationError::new("bad clipboard image"));
            }
        }
        check_custom(&self.custom)
    }
}

/// The system clipboard's contents, as the browser read them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardContents {
    /// `text/plain`.
    pub text: Option<String>,
    /// `text/html` (not sanitized: the renderer does).
    pub html: Option<String>,
    /// `image/png` (encoded by the browser).
    pub png: Option<Vec<u8>>,
    /// Web custom formats: (`web <MIME type>`, bytes).
    pub custom: Vec<(String, Vec<u8>)>,
}

impl ClipboardContents {
    fn check(&self) -> Result<(), ValidationError> {
        let text_ok = |t: &Option<String>| t.as_ref().is_none_or(|t| t.len() <= MAX_CLIPBOARD_LEN);
        if !text_ok(&self.text)
            || !text_ok(&self.html)
            || self
                .png
                .as_ref()
                .is_some_and(|p| p.len() > MAX_CLIPBOARD_IMAGE_LEN)
        {
            return Err(ValidationError::new("clipboard data too large"));
        }
        check_custom(&self.custom)
    }
}

/// A format carried as bytes: a web custom format (`web <type>`) or one
/// of the optional types `image/svg+xml` and `text/uri-list`.
pub fn custom_name_ok(name: &str) -> bool {
    name.starts_with("web ") || name == "image/svg+xml" || name == "text/uri-list"
}

/// Formats carried as bytes: at most [`MAX_CLIPBOARD_CUSTOM`], short names
/// (see [`custom_name_ok`]), each within [`MAX_CLIPBOARD_LEN`].
fn check_custom(custom: &[(String, Vec<u8>)]) -> Result<(), ValidationError> {
    if custom.len() > MAX_CLIPBOARD_CUSTOM
        || custom
            .iter()
            .any(|(n, d)| n.len() > 256 || !custom_name_ok(n) || d.len() > MAX_CLIPBOARD_LEN)
    {
        return Err(ValidationError::new("bad clipboard custom format"));
    }
    Ok(())
}

/// A command of the PDF viewer's toolbar ([`ToRenderer::Pdf`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PdfCommand {
    /// Scroll to the top of page `n` (1-based).
    GoToPage(u32),
    /// Zoom in one step.
    ZoomIn,
    /// Zoom out one step.
    ZoomOut,
    /// Zoom so the widest page fills the view's width.
    FitWidth,
}

/// Messages from the browser to a renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToRenderer {
    /// First message: claims the side-channel resources registered under
    /// `token` (see [`crate::spawn_renderer`]).
    Init {
        /// Handoff token (in-process renderers).
        token: u64,
        /// Options.
        options: RendererOptions,
        /// The network connection and frame buffer of a renderer process
        /// (see [`crate::remote`]).
        remote: Option<crate::remote::RemoteResources>,
    },
    /// The browser has copied the frame out of the shared frame buffer
    /// (renderer processes, see [`crate::remote`]).
    FrameAck {
        /// The frame number.
        frame: u64,
    },
    /// Load `url` (absolute) as a new document.
    Navigate {
        /// Id echoed in replies.
        id: NavigationId,
        /// The URL.
        url: String,
    },
    /// Show an internal page (`rustomium:` URL) whose markup the browser
    /// generated (history, bookmarks, settings).
    NavigateHtml {
        /// Id echoed in replies.
        id: NavigationId,
        /// The internal URL.
        url: String,
        /// The document's markup.
        html: String,
    },
    /// The tab's session history before the next navigation.
    SessionHistory(SessionHistory),
    /// Go to entry `index` of the session history, which this document made
    /// (`popstate`, `hashchange`). Answered with
    /// [`FromRenderer::Traversed`] or [`FromRenderer::TraverseFailed`].
    Traverse {
        /// The entry's index.
        index: u32,
        /// Its URL.
        url: String,
    },
    /// What the redirects of the next navigation, if it is to `url`, are
    /// checked against: the policy of the form that was submitted
    /// ([`Submission::guard`]).
    NavigationGuard {
        /// Its URL.
        url: String,
        /// The checks.
        csp: Box<rustomium_csp::Guard>,
    },
    /// Who started the next navigation (not said: the user, or for a frame
    /// the page it is in).
    NavigationInitiator(rustomium_net::Initiator),
    /// When the navigation that comes next started (Unix time in µs):
    /// `performance.timeOrigin` of its document. A renderer may have been
    /// started for it since.
    NavigationStart(u64),
    /// Load `url` with a POST request (a form submission the renderer asked
    /// for with [`FromRenderer::Submit`]).
    NavigatePost {
        /// Id echoed in replies.
        id: NavigationId,
        /// The URL (HTTP(S)).
        url: String,
        /// The request body.
        body: Vec<u8>,
        /// The body's `Content-Type`.
        content_type: String,
    },
    /// Stop loading the current document.
    Stop,
    /// Liveness probe: the renderer answers [`FromRenderer::Pong`] with the
    /// same number from its event loop. A renderer that does not answer for
    /// several seconds is busy or stuck (the browser offers to stop it).
    Ping(u64),
    /// The viewport changed.
    Resize(Viewport),
    /// The screen and the browser window changed (see [`ScreenInfo`]; sent
    /// when the renderer starts and on every change).
    Screen(ScreenInfo),
    /// The page became hidden (`true`: a background tab, a minimized or
    /// covered window) or visible. Renderers start visible. While hidden
    /// the renderer sets `document.visibilityState` to `hidden`, runs no
    /// `requestAnimationFrame` callbacks or animations, renders and sends
    /// no frames (the browser keeps showing the last one) and aligns page
    /// timers to one wake-up per second; shown again, it renders at once.
    SetHidden(bool),
    /// The browser scrolled the document to this offset.
    Scroll {
        /// Horizontal offset.
        x: f32,
        /// Vertical offset.
        y: f32,
    },
    /// The browser's compositor scrolled `overflow` scrollers of the page
    /// (by the ids of their scroll nodes, see [`crate::Frame::scrollers`])
    /// to these offsets. Update number `seq` (increasing); the renderer
    /// applies the offsets (clamped), fires `scroll` events and reports
    /// `seq` with its next frame ([`crate::Frame::scroll_seq`]).
    ScrollElements {
        /// The update's number.
        seq: u64,
        /// `(scroller id, x, y)`.
        offsets: Vec<(u64, f32, f32)>,
    },
    /// The pointer moved to this document position (`None`: left the content).
    PointerMove(Option<(f32, f32)>),
    /// The pointer moved by (dx, dy) CSS pixels while it is locked (Pointer
    /// Lock; the cursor stays where it was).
    PointerLockMove {
        /// Horizontal delta.
        dx: f32,
        /// Vertical delta.
        dy: f32,
    },
    /// A click at a document position.
    Click {
        /// X.
        x: f32,
        /// Y.
        y: f32,
        /// Button.
        button: MouseButton,
        /// Modifiers.
        modifiers: ClickModifiers,
    },
    /// A mouse button was pressed or released over the content (document
    /// position).
    MouseButton {
        /// Pressed (`true`) or released.
        down: bool,
        /// X.
        x: f32,
        /// Y.
        y: f32,
        /// Button.
        button: MouseButton,
        /// Modifiers.
        modifiers: ClickModifiers,
    },
    /// A touch contact over the content (document position): touch
    /// input (Touch Events, Pointer Events of `pointerType` `touch`,
    /// `touch-action` panning, and the compatibility mouse events of a
    /// tap). The browser does not also send the mouse events the system
    /// synthesizes from touches.
    Touch {
        /// What happened to the contact.
        phase: TouchPhase,
        /// The contact (unique while it touches).
        id: u64,
        /// X.
        x: f32,
        /// Y.
        y: f32,
        /// Modifiers.
        modifiers: ClickModifiers,
    },
    /// A key was pressed or released while the content had focus.
    Key {
        /// Pressed (`true`) or released.
        down: bool,
        /// The DOM `key` value (`"a"`, `"Enter"`, `"ArrowDown"`, ...).
        key: String,
        /// The DOM `code` value (`"KeyA"`, `"Enter"`, ...).
        code: String,
        /// Text produced by the key press, if any.
        text: Option<String>,
        /// Modifiers.
        modifiers: ClickModifiers,
        /// Auto-repeat.
        repeat: bool,
    },
    /// A wheel / touchpad scroll over the content. The browser scrolls the
    /// document itself; this only informs the page (`wheel` listeners are
    /// passive). Over `overflow` scrollers the browser's compositor scrolls
    /// them too (`browser_scrolled`), except those it leaves to the
    /// renderer (see `rustomium_gfx::MainThreadReasons`): then the renderer
    /// dispatches the event and scrolls the scroller it reaches unless a
    /// listener canceled it.
    Wheel {
        /// X (document position).
        x: f32,
        /// Y (document position).
        y: f32,
        /// Horizontal delta in px.
        dx: f32,
        /// Vertical delta in px.
        dy: f32,
        /// Modifiers.
        modifiers: ClickModifiers,
        /// The browser scrolled for this event (the document or a
        /// scroller): the renderer only dispatches it.
        browser_scrolled: bool,
    },
    /// An editing command (copy, cut, paste, select all).
    Edit(EditCommand),
    /// The answer to [`FromRenderer::ReadClipboard`] (`None`: denied).
    ClipboardData {
        /// The request id.
        id: u64,
        /// The clipboard's contents.
        data: Option<ClipboardContents>,
    },
    /// Find in page: highlight the matches of `query` and move to the
    /// next (`forward`) or previous match (`next == false` starts a new
    /// search at the first match).
    Find {
        /// The text to find (case-insensitive).
        query: String,
        /// Direction.
        forward: bool,
        /// Move from the current match (`false`: a new / changed query).
        next: bool,
    },
    /// The find bar closed: remove the highlights.
    StopFind,
    /// A PDF viewer toolbar command (docs/design-pdf.md); ignored unless
    /// the document is a PDF.
    Pdf(PdfCommand),
    /// The page is about to be left: fire `beforeunload`. Answered with
    /// [`FromRenderer::BeforeUnloadDone`].
    BeforeUnload,
    /// Forget the documents kept for Back and Forward (browsing data was
    /// cleared).
    DropKept,
    /// The tab goes to another site: the document goes, as with a
    /// navigation in a tab with this history, or is kept for Back and
    /// Forward with those kept before. Answered with
    /// [`FromRenderer::Kept`]; a navigation ends it.
    Park(SessionHistory),
    /// Forget the kept document with this number in the session history (a
    /// frame of it in another process cannot be kept).
    ForgetKept(u64),
    /// The page this renderer has a frame of is kept for Back and Forward:
    /// so is the frame's document, if it can be. Answered with
    /// [`FromRenderer::Kept`], which names document 0 then.
    Freeze,
    /// The page is back: so is the frame's document.
    Thaw,
    /// Unload the page and exit.
    Shutdown,
    /// Embedder settings (see [`EmbedderSettings`]).
    Embedder(EmbedderSettings),
    /// Load `html` as a new document whose URL (base URL and origin) is
    /// `url` (embedders: `WebView::load_html`).
    LoadHtml {
        /// Id echoed in replies.
        id: NavigationId,
        /// The document's URL.
        url: String,
        /// The markup.
        html: String,
    },
    /// Evaluate a classic script in the current document's global scope;
    /// the result comes back with [`FromRenderer::EvalResult`].
    EvaluateJs {
        /// Id echoed in the result.
        id: u64,
        /// The script.
        script: String,
    },
    /// The embedder's answer to [`FromRenderer::HostInvoke`]: a JSON value
    /// or an error message (the page's promise rejects).
    HostReply {
        /// The document that asked (ignored if it is gone).
        document: u64,
        /// The request id.
        id: u64,
        /// The result.
        result: Result<String, String>,
    },
    /// A JSON message for the page's host bridge (`message` event).
    PostMessage {
        /// The message, as JSON.
        data: String,
    },
    /// Fill a saved sign-in into the top-level document's sign-in form
    /// (the one with the focused field, else the first). The browser only
    /// sends credentials of origins of the renderer's site, after checking
    /// `origin` against the committed URL; the renderer fills only if its
    /// document still has that origin.
    FillCredentials {
        /// The origin the credentials are for (the document's origin).
        origin: String,
        /// The username.
        username: String,
        /// The password.
        password: String,
    },
    /// Fill a generated password into the focused new-password field and
    /// its confirmation field.
    FillGeneratedPassword {
        /// The document's origin.
        origin: String,
        /// The password.
        password: String,
    },
    /// Load `url` as a reload of the current entry: the main resource is
    /// revalidated with the HTTP cache (`bypass_cache`: fetched from the
    /// network, Ctrl+Shift+R).
    Reload {
        /// Id echoed in replies.
        id: NavigationId,
        /// The URL.
        url: String,
        /// Skip the HTTP cache.
        bypass_cache: bool,
    },
    /// A message from the browser's broker (cross-process
    /// `BroadcastChannel`, shared workers and message ports; see
    /// [`BrokerEvent`]).
    Broker(BrokerEvent),
    /// The browser's media broker: the link to this renderer's media
    /// process and the player keys it created (docs/design-media.md).
    Media(rustomium_media::MediaReply),
    /// The link to the GL service (`None`: WebGL is unavailable), answering
    /// [`FromRenderer::WebGlConnect`].
    WebGlLink(Option<rustomium_ipc::os::TransferToken>),
    /// The answer to [`FromRenderer::PageRequest`] `id`, or (`id` 0) an
    /// event the browser started (fullscreen left).
    PageReply {
        /// The request id.
        id: u64,
        /// The answer.
        reply: PageReply,
    },
    /// The permission store's decisions for the origins of this renderer's
    /// site (sent when the renderer starts and whenever they change).
    Permissions(Vec<PermissionEntry>),
    /// A print session starts (the print preview opened): fire
    /// `beforeprint` (once, also when `window.print()` already did).
    PrintBegin,
    /// Lay the current document out for print and send its pages
    /// ([`FromRenderer::PrintPage`], then [`FromRenderer::PrintDone`];
    /// see `crate::print`). The document returns to screen layout after.
    PrintLayout {
        /// The job (answers carry it; a newer job supersedes older ones).
        job: u64,
        /// What to print.
        settings: crate::print::PrintSettings,
    },
    /// The print session ended: fire `afterprint`.
    PrintEnd,
    /// The task manager (UI-051) asks for this renderer's figures; answered
    /// with [`FromRenderer::TaskStats`].
    TaskStats,
    /// Replaces the content of the element with id `element` of the
    /// current document with `html`, if that document is an internal page
    /// (`rustomium:`): how the browser updates the live table of
    /// `rustomium://tasks` without reloading it. Ignored for any other
    /// document (the browser only sends it to tabs showing that page), and
    /// while the element has a `data-hold` attribute (the page sets it
    /// while the mouse button is down, so a click is not lost).
    UpdateInternalPage {
        /// The element's id.
        element: String,
        /// Its new markup.
        html: String,
    },
    /// Performance tracing: start, or send what was recorded as
    /// [`FromRenderer::Trace`] chunks (see `rustomium_base::trace`).
    Trace(rustomium_base::trace::Control),
    /// Files dropped on the page at a document position (the user dragged
    /// them from the system): a file input there gets them.
    DropFiles {
        /// Position in document coordinates.
        x: f32,
        /// Position in document coordinates.
        y: f32,
        /// The files (read by the browser).
        files: Vec<ChosenFile>,
    },
    /// A Chrome DevTools Protocol command of a debugging session for this
    /// renderer's page (`Runtime.*`, `DOM.*`, `CSS.*`, …), routed by the
    /// browser's protocol hub (`rustomium_devtools::hub`). Answered with
    /// [`DevToolsOut::Reply`] carrying the same `request`.
    DevTools {
        /// The session (the browser's number; events for one session name it).
        session: u64,
        /// The request id echoed in the reply.
        request: u64,
        /// `Domain.method`.
        method: String,
        /// The parameters (a JSON object).
        params: String,
    },
    /// Out-of-process iframes (D-26, docs/design-oopif.md): cross-site
    /// frames of this renderer's documents go to other processes, and its
    /// window ids are allocated from `id_base` up. Sent once, right after
    /// the renderer starts; renderers that never get it keep every frame.
    FrameSetup {
        /// The first window id of this renderer's range.
        id_base: u64,
    },
    /// This renderer runs a frame embedded by a document in another
    /// process (sent before its first navigation).
    FrameContext(FrameContext),
    /// The tab's out-of-process frames (sent to every renderer of the tab
    /// whenever they change).
    FrameTree(Vec<ReplicatedFrame>),
    /// A window message from a renderer of another process.
    FrameMessage(CrossMessage),
    /// The out-of-process frame `frame` (a window id of this renderer)
    /// fired `load`.
    RemoteFrameLoaded {
        /// The frame's window id.
        frame: u64,
    },
    /// The out-of-process frame `frame` is on its way to a document, or not
    /// any more: it has one that loaded, stays with the one it has, or its
    /// process is gone. The documents around it wait for it with their
    /// `load`.
    RemoteFrameBusy {
        /// The frame's window id.
        frame: u64,
        /// How many navigations of it this renderer asked for after its
        /// first that the browser had heard of.
        asked: u64,
        /// Whether it is.
        busy: bool,
    },
    /// The out-of-process frame `frame` got no document (`204`, a download,
    /// an `<object>` that cannot be shown) and never had one there: its
    /// process is gone, and the frame is the embedder's again.
    RemoteFrameEmpty {
        /// The frame's window id.
        frame: u64,
    },
    /// The browser starts no process for the frame `frame` (process
    /// limits): it loads in this renderer.
    RemoteFrameRefused {
        /// The frame's window id.
        frame: u64,
        /// The request it was asked for with, if a form's.
        submission: Option<Box<Submission>>,
    },
    /// The out-of-process frame `frame` navigated itself to `url`, of this
    /// renderer's site: it loads here now (its process ends).
    FrameNavigateLocal {
        /// The frame's window id.
        frame: u64,
        /// The URL.
        url: String,
        /// Who navigates it, and with what request.
        submission: Option<Box<Submission>>,
    },
    /// What of this renderer's frame shows (out-of-process iframes): the
    /// part of its viewport inside the tab's viewport and its ancestors'
    /// clips, in document coordinates of this renderer's document (`None`:
    /// nothing). For IntersectionObserver and throttling.
    FrameVisibility {
        /// The visible part (`[x, y, width, height]`).
        intersection: Option<[f32; 4]>,
    },
    /// Accessibility: start or stop building the tree, or an action from
    /// an assistive technology (`docs/design-accessibility.md`).
    Accessibility(rustomium_accessibility::AxRequest),
}

pub use rustomium_bindings::oopif::top_navigation_allowed;
pub use rustomium_bindings::submission::{MAX_HOPS, PostBody, Submission};

/// Where an out-of-process iframe sits (see [`ToRenderer::FrameContext`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameContext {
    /// The window id of this renderer's top-level window (the frame).
    pub window: u64,
    /// The window id of its parent window.
    pub parent: u64,
    /// The window id of the tab's top-level window.
    pub top: u64,
    /// The frame's name (its `<iframe name>`).
    pub name: String,
    /// Its element.
    pub element: rustomium_bindings::oopif::FrameElement,
    /// The `<iframe sandbox>` attribute, if any.
    pub sandbox: Option<String>,
    /// The `<iframe allow>` attribute, if any (permissions policy).
    pub allow: Option<String>,
    /// The origin of the tab's top-level document (X-Frame-Options).
    pub top_origin: String,
    /// The referrer of the frame's navigations (the embedding page's
    /// origin, as the default referrer policy sends across sites).
    pub referrer: String,
    /// The origins of the documents the frame is in, its parent's first
    /// (`frame-ancestors`).
    pub ancestors: Vec<String>,
    /// What the embedding documents' policies say about the URLs of the
    /// frame's navigations (`frame-src`).
    pub csp: Option<Box<rustomium_csp::Guard>>,
}

/// Most documents a frame may be nested in.
const MAX_FRAME_ANCESTORS: usize = 256;

/// An out-of-process frame as every renderer of the tab knows it (see
/// [`ToRenderer::FrameTree`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicatedFrame {
    /// The frame's window id.
    pub window: u64,
    /// Its parent's window id.
    pub parent: u64,
    /// Its name.
    pub name: String,
    /// Its document's origin (`null` for opaque).
    pub origin: String,
}

/// A window message between renderer processes (`postMessage` to a window
/// in another process; see `rustomium_bindings::oopif`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossMessage {
    /// The target window id.
    pub target: u64,
    /// The sender's window id.
    pub source: u64,
    /// The sender's origin (checked by the browser against its lock).
    pub source_origin: String,
    /// `*` or the origin the target must have.
    pub target_origin: String,
    /// The value (structured clone wire format).
    pub payload: Vec<u8>,
    /// One broker link per transferred `MessagePort`.
    pub links: Vec<u64>,
}

/// Most message ports one window message may transfer.
pub const MAX_MESSAGE_LINKS: usize = 256;

/// What a renderer sends for the DevTools protocol (see
/// [`ToRenderer::DevTools`]). Payloads are JSON the browser forwards to the
/// session's client without interpreting them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DevToolsOut {
    /// The answer to a command: a JSON result object, or an error code and
    /// message.
    Reply {
        /// The request id.
        request: u64,
        /// The result.
        result: Result<String, (i64, String)>,
    },
    /// An event for one session, or (`None`) for every session of the page
    /// with the event's domain enabled.
    Event {
        /// The session.
        session: Option<u64>,
        /// `Domain.event`.
        method: String,
        /// The parameters (a JSON object).
        params: String,
    },
}

/// Largest DevTools payload (params, result or event) in one message.
pub const MAX_DEVTOOLS_PAYLOAD: usize = 64 * 1024 * 1024;

fn check_devtools(method: &str, payload: usize) -> Result<(), ValidationError> {
    if method.len() > 256 || payload > MAX_DEVTOOLS_PAYLOAD {
        return Err(ValidationError::new("DevTools message too large"));
    }
    Ok(())
}

/// A file the user chose or dropped, read by the browser (the renderer
/// never opens files itself).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChosenFile {
    /// The file name (no directories).
    pub name: String,
    /// The MIME type guessed from the extension (may be empty).
    pub mime: String,
    /// Last modification time in ms since the epoch.
    pub last_modified_ms: i64,
    /// The path relative to a chosen directory (empty otherwise).
    pub relative_path: String,
    /// The contents.
    pub data: Vec<u8>,
}

/// A page's request that needs the browser (see
/// `rustomium_bindings::browser::BrowserRequest`). The browser checks each
/// one against the tab (user activation, the committed origin).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PageRequest {
    /// Show a file chooser (`<input type=file>`).
    ChooseFiles {
        /// The `accept` attribute.
        accept: String,
        /// `multiple`.
        multiple: bool,
        /// `webkitdirectory`.
        directory: bool,
    },
    /// Ask for a permission.
    Permission {
        /// The permission (`notifications`).
        name: String,
        /// The requesting origin.
        origin: String,
    },
    /// Enter or leave fullscreen.
    Fullscreen {
        /// Enter.
        enter: bool,
    },
    /// Lock (`lock`) or unlock the pointer (Pointer Lock 2.0): the browser
    /// hides and holds the cursor and sends
    /// [`ToRenderer::PointerLockMove`] deltas; Esc unlocks.
    PointerLock {
        /// Lock.
        lock: bool,
        /// `unadjustedMovement`: raw, unaccelerated deltas.
        unadjusted: bool,
    },
    /// `window.print()`.
    Print,
    /// The OS keyboard layout (`navigator.keyboard.getLayoutMap()`; the
    /// renderer checked the `keyboard-map` permissions policy).
    KeyboardLayout,
    /// The battery status (`navigator.getBattery()`).
    Battery,
    /// Show a notification.
    Notification {
        /// The requesting origin.
        origin: String,
        /// The title.
        title: String,
        /// The body.
        body: String,
    },
    /// `getUserMedia()` (WebRTC v3): answered with [`PageReply::Media`].
    Media {
        /// The requesting document's origin.
        origin: String,
        /// The normalized constraints.
        request: Box<rustomium_media::capture::request::CaptureRequest>,
    },
    /// `enumerateDevices()`: answered with [`PageReply::Devices`].
    Devices {
        /// The requesting document's origin.
        origin: String,
    },
    /// Every track of capture source `source` stopped (not answered).
    StopCapture {
        /// The source.
        source: u64,
    },
    /// The top-level document's media session (not answered; see
    /// [`MediaSessionInfo`]).
    MediaSession(MediaSessionInfo),
    /// The page took its first screen wake lock (`hold`) or released its
    /// last one (not answered).
    WakeLock {
        /// Whether a lock is held now.
        hold: bool,
    },
    /// `navigator.share()` (answered with [`PageReply::Shared`]).
    Share {
        /// The title (may be empty).
        title: String,
        /// The text (may be empty).
        text: String,
        /// An absolute http(s) URL, or empty.
        url: String,
    },
    /// The page reads gamepads or no longer does (not answered): while it
    /// does and is focused, it gets [`PageReply::Gamepads`].
    Gamepads {
        /// Whether the page reads gamepads now.
        watch: bool,
    },
    /// The page waits for a position (sent again when it wants a new one)
    /// or no longer does (not answered): while it does, and its site has
    /// the permission, it gets [`PageReply::Geolocation`].
    Geolocation {
        /// Whether the page waits.
        active: bool,
        /// Whether it asked for high accuracy.
        high_accuracy: bool,
    },
    /// Shows a video in a small window that stays on top (answered with
    /// [`PageReply::PictureInPicture`]).
    PictureInPicture(rustomium_bindings::pip::PipVideo),
    /// The video shown there now (`None`: none any more; not answered).
    PictureInPictureState(Option<rustomium_bindings::pip::PipVideo>),
    /// Speech synthesis (not answered; [`PageReply::Speech`] says how it
    /// goes).
    Speech(rustomium_bindings::speech::SpeechRequest),
    /// `EyeDropper.open()` (answered with [`PageReply::EyeDropper`]).
    EyeDropper,
    /// The page gave up on it (not answered).
    EyeDropperStop,
    /// An idle detector starts ([`PageReply::Idle`] while it runs).
    IdleWatch {
        /// Its number.
        id: u64,
        /// The seconds without input that make the user idle.
        after: u32,
    },
    /// An idle detector stops (not answered).
    IdleStop {
        /// Its number.
        id: u64,
    },
    /// A gamepad haptic effect (not answered; played only for the
    /// focused page).
    GamepadEffect(rustomium_bindings::gamepad::GamepadEffect),
    /// A File System Access picker (answered with [`PageReply::Entries`]).
    /// The browser checks the origin is the tab's top-level one and the
    /// user activation, shows the dialog, refuses sensitive places and
    /// makes the storage grants.
    PickEntries(rustomium_storage::protocol::PickRequest),
    /// Write access to a picked entry (answered with
    /// [`PageReply::Permission`]); the browser checks the grant is the
    /// origin's and asks the user.
    FsWrite {
        /// The requesting document's origin.
        origin: String,
        /// The grant.
        grant: u64,
    },
    /// A Web Authentication ceremony or question (answered with
    /// [`PageReply::WebAuthn`]). The browser checks the origins against
    /// the renderer and the tab, the relying party ID, and asks the
    /// authenticators (`rustomium_features::webauthn`).
    WebAuthn {
        /// `create`, `get`, `signal` or `uvpaa`.
        op: String,
        /// The requesting document's origin.
        origin: String,
        /// The top-level document's origin.
        top_origin: String,
        /// The document is not same-origin with all its ancestors.
        cross_origin: bool,
        /// The options (JSON).
        options: String,
    },
    /// Cancels the page's Web Authentication ceremony (not answered).
    WebAuthnCancel,
}

impl PageReply {
    /// The answer to a [`PageRequest::WebAuthn`] where there are no
    /// authenticators: no user-verifying platform authenticator, and
    /// ceremonies fail with `NotAllowedError`.
    pub fn no_authenticator(op: &str) -> PageReply {
        PageReply::WebAuthn(if op == "uvpaa" {
            Ok("false".into())
        } else {
            Err((
                "NotAllowedError".into(),
                "The operation either timed out or was not allowed.".into(),
            ))
        })
    }
}

/// The browser's answer to a [`PageRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PageReply {
    /// The chosen files (empty: canceled).
    Files(Vec<ChosenFile>),
    /// The permission's state: `granted`, `denied` or `prompt`.
    Permission(String),
    /// Fullscreen is (`true`) or is not in effect.
    Fullscreen(bool),
    /// The pointer is (`true`) or is not locked (with id 0: the browser
    /// unlocked it).
    PointerLock(bool),
    /// Done (printing).
    Done,
    /// The keyboard layout: `KeyboardEvent.code` → the key's character
    /// (see [`crate::system_info::keyboard_layout`]; at most
    /// [`MAX_LAYOUT_KEYS`] entries, empty: unavailable).
    KeyboardLayout(Vec<(String, String)>),
    /// The battery status.
    Battery(BatteryInfo),
    /// `getUserMedia()`'s tracks, or why not.
    Media(
        Result<
            Vec<rustomium_media::capture::request::GrantedTrack>,
            rustomium_media::capture::request::CaptureError,
        >,
    ),
    /// `enumerateDevices()`'s list.
    Devices(Vec<rustomium_media::capture::request::PageDevice>),
    /// (Request id 0.) Capture source `.0` ended.
    CaptureEnded(u64),
    /// (Request id 0.) Devices were added or removed.
    DevicesChanged,
    /// Whether the user shared (`false`: canceled).
    Shared(bool),
    /// The picked entries, or a `DOMException` name and message.
    Entries(Result<Vec<rustomium_storage::protocol::PickedEntry>, (String, String)>),
    /// A Web Authentication result (JSON for the page) or a `DOMException`
    /// name and message.
    WebAuthn(Result<String, (String, String)>),
    /// (Request id 0.) A media key or OS media overlay button for the
    /// page's media session.
    MediaSessionAction {
        /// `play`, `pause`, `stop`, `nexttrack`, `previoustrack`,
        /// `seekbackward`, `seekforward` or `seekto`.
        action: String,
        /// `seekOffset` (seconds).
        seek_offset: Option<f64>,
        /// `seekTime` (seconds).
        seek_time: Option<f64>,
    },
    /// (Request id 0.) The gamepads now (for the focused page).
    Gamepads(Vec<rustomium_bindings::gamepad::GamepadSnapshot>),
    /// Whether the video has its window, and (request id 0) what happens
    /// to it.
    PictureInPicture(rustomium_bindings::pip::PipEvent),
    /// (Request id 0.) What happens to the page's speech.
    Speech(rustomium_bindings::speech::SpeechEvent),
    /// The colour the user picked (`#rrggbb`), if they did.
    EyeDropper(Option<String>),
    /// (Request id 0.) What an idle detector sees (`None`: nothing, it is
    /// refused).
    Idle {
        /// Its number.
        id: u64,
        /// Whether the user is there.
        state: Option<rustomium_bindings::desktop::IdleState>,
    },
    /// (Request id 0.) The position, or why there is none (for a page that
    /// waits for one: [`PageRequest::Geolocation`]).
    Geolocation(
        Result<
            rustomium_bindings::geolocation::GeoPosition,
            rustomium_bindings::geolocation::GeoError,
        >,
    ),
}

impl MediaSessionInfo {
    /// Whether the sizes are within bounds and the numbers are numbers.
    pub fn valid(&self) -> bool {
        let short = |s: &str| s.len() <= 4096;
        self.title.as_deref().is_none_or(short)
            && short(&self.artist)
            && short(&self.album)
            && self.artwork.len() <= 16
            && self
                .artwork
                .iter()
                .all(|(a, b, c)| a.len() <= 8192 && short(b) && short(c))
            && matches!(self.playback.as_str(), "none" | "paused" | "playing")
            && self
                .position
                .is_none_or(|(d, r, p)| !d.is_nan() && r.is_finite() && p.is_finite())
            && self.actions.len() <= 32
            && self.actions.iter().all(|a| a.len() <= 64)
    }
}

/// A document's media session as the OS media overlay shows it
/// (<https://w3c.github.io/mediasession/>).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MediaSessionInfo {
    /// The title (`None`: no metadata).
    pub title: Option<String>,
    /// The artist.
    pub artist: String,
    /// The album.
    pub album: String,
    /// Artwork: (URL, `sizes`, MIME type).
    pub artwork: Vec<(String, String, String)>,
    /// `none`, `paused` or `playing` (the page's or the guessed one).
    pub playback: String,
    /// (duration, playback rate, position) in seconds at the time sent;
    /// the duration may be infinite.
    pub position: Option<(f64, f64, f64)>,
    /// The actions the page handles.
    pub actions: Vec<String>,
}

/// Most entries of a [`PageReply::KeyboardLayout`].
pub const MAX_LAYOUT_KEYS: usize = rustomium_bindings::browser::MAX_LAYOUT_KEYS;

/// The battery status (see [`crate::system_info::battery`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryInfo {
    /// Charging (or on AC power).
    pub charging: bool,
    /// Seconds until fully charged (`None`: unknown).
    pub charging_time: Option<u32>,
    /// Seconds until empty (`None`: unknown or charging).
    pub discharging_time: Option<u32>,
    /// The charge level in percent (0–100).
    pub level_percent: u8,
}

impl BatteryInfo {
    /// A desktop's without a battery: charging, full.
    pub const NO_BATTERY: BatteryInfo = BatteryInfo {
        charging: true,
        charging_time: Some(0),
        discharging_time: None,
        level_percent: 100,
    };
}

/// One decision of the permission store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionEntry {
    /// The origin (ASCII serialization).
    pub origin: String,
    /// The permission (`notifications`, `popups`).
    pub name: String,
    /// `granted` or `denied`.
    pub state: String,
}

/// Most files in one [`PageReply::Files`] or [`ToRenderer::DropFiles`].
pub const MAX_CHOSEN_FILES: usize = 1000;
/// Most bytes (all files together) in one of them.
pub const MAX_CHOSEN_BYTES: u64 = 30 * 1024 * 1024;

fn check_files(files: &[ChosenFile]) -> Result<(), ValidationError> {
    let total: u64 = files.iter().map(|f| f.data.len() as u64).sum();
    if files.len() > MAX_CHOSEN_FILES || total > MAX_CHOSEN_BYTES {
        return Err(ValidationError::new("too many or too large files"));
    }
    if files
        .iter()
        .any(|f| f.name.len() > 1024 || f.mime.len() > 256 || f.relative_path.len() > 4096)
    {
        return Err(ValidationError::new("file name too long"));
    }
    Ok(())
}

/// What a focused sign-in field is (see [`FromRenderer::LoginFieldFocused`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginFieldKind {
    /// The username field of a sign-in form.
    Username,
    /// The password of an existing account.
    CurrentPassword,
    /// A new password (`autocomplete="new-password"`): the generator is offered.
    NewPassword,
}

/// A focused sign-in field.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoginField {
    /// What it is.
    pub kind: LoginFieldKind,
    /// Its border box in document coordinates (x, y, width, height), to
    /// anchor the browser's dropdown.
    pub rect: (f32, f32, f32, f32),
    /// `minlength`, for generated passwords.
    pub min_length: Option<u32>,
    /// `maxlength`, for generated passwords.
    pub max_length: Option<u32>,
}

/// Most bytes of a [`DownloadBody`] (a message holds 64 MiB).
pub const MAX_DOWNLOAD_BODY: usize = 48 * 1024 * 1024;

/// A response that is a download, as the renderer received it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadBody {
    /// Its `Content-Type`.
    pub mime: String,
    /// Its `Content-Disposition`.
    pub disposition: Option<String>,
    /// The bytes, or why they are not there.
    pub bytes: Result<Vec<u8>, String>,
}

/// Loading progress of the current document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoadState {
    /// Fetching or parsing.
    Loading,
    /// Parsed; subresources may still be loading.
    Interactive,
    /// Everything loaded (or failed, or was stopped): `load` fired.
    Complete,
    /// After [`LoadState::Complete`]: the page's scripts came to rest too,
    /// or a second passed (for screenshots and automation).
    Settled,
}

/// A page icon: non-premultiplied RGBA8 pixels, row-major.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaviconImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// Largest side of a [`FromRenderer::Favicon`].
pub const MAX_FAVICON_SIZE: u32 = 64;

/// Most entries of a tab's session history (`MAX_SESSION_ENTRIES` in the
/// bindings' `prelude.js` is the same).
pub const MAX_SESSION_ENTRIES: usize = 50;
/// The longest [`SessionEntry::data`].
pub const MAX_SESSION_DATA: usize = 2 * 1024 * 1024;

/// An entry of a tab's session history, for the document loaded next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// Its URL; empty for an entry of another site.
    pub url: String,
    /// Entries with the same number were made by the same document.
    pub document: u64,
    /// What that document said of it ([`FromRenderer::HistoryEntry`]).
    pub data: Option<String>,
}

/// How a navigation changes the session history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryStep {
    /// A new entry after the current one.
    Push,
    /// A new entry in place of the current one.
    Replace,
    /// The current entry again.
    Reload,
    /// Back or forward to the entry with this index.
    Traverse(u32),
}

/// A tab's session history before a navigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistory {
    /// The entries.
    pub entries: Vec<SessionEntry>,
    /// The index of the current one.
    pub active: u32,
    /// What the navigation does.
    pub step: HistoryStep,
}

impl SessionHistory {
    fn check(&self) -> Result<(), ValidationError> {
        if self.entries.len() > MAX_SESSION_ENTRIES
            || self
                .entries
                .iter()
                .any(|e| e.data.as_ref().is_some_and(|d| d.len() > MAX_SESSION_DATA))
        {
            return Err(ValidationError::new("session history too large"));
        }
        self.entries
            .iter()
            .filter(|e| !e.url.is_empty())
            .try_for_each(|e| check_url(&e.url))
    }
}

/// Messages from a renderer to the browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromRenderer {
    /// A navigation committed: this is now the document's URL (after redirects).
    /// Failed navigations commit too and show an error page.
    Committed {
        /// The navigation.
        id: NavigationId,
        /// The final URL.
        url: String,
        /// Whether an internal error page is shown.
        error: bool,
        /// Whether the document stayed (a fragment navigation).
        same_document: bool,
        /// Whether it is a document the tab left before, kept since (going
        /// back or forward to one of its entries).
        restored: bool,
        /// The document shown before is kept for Back and Forward.
        keeps: bool,
    },
    /// The document title changed.
    Title(String),
    /// The page's icon (decoded by the renderer, at most
    /// [`MAX_FAVICON_SIZE`] pixels per side).
    Favicon(FaviconImage),
    /// The load state changed.
    LoadState {
        /// The navigation.
        id: NavigationId,
        /// The state.
        state: LoadState,
    },
    /// Everything of the document is there but some of its frames, which
    /// its `load` event waits for.
    WaitsForFrames {
        /// The navigation.
        id: NavigationId,
    },
    /// A new frame is in the frame slot.
    FrameReady {
        /// Increasing frame number.
        frame: u64,
        /// The frame only advanced animations that repeat forever (CSS or
        /// script animations with infinite iterations); nothing else
        /// changed. A page showing such frames never goes quiet:
        /// headless screenshots do not wait for them.
        endless_animation: bool,
    },
    /// The data of a frame (renderer processes, see [`crate::remote`]).
    /// Consumed by the browser-side handle, which puts the decoded frame
    /// into the frame slot; never seen by the tab.
    Frame(crate::remote::FrameData),
    /// Scroll the document to this offset (fragment navigation).
    ScrollTo {
        /// X.
        x: f32,
        /// Y.
        y: f32,
    },
    /// The link under the pointer changed (`None`: no link).
    Hover(Option<String>),
    /// The cursor to show over the page changed (CSS `cursor`).
    Cursor(PageCursor),
    /// Whether the focused element uses the arrow keys and Space itself (a
    /// form control): the browser then does not scroll on those keys.
    TakesKeys(bool),
    /// The focus moved to an element: the innermost `overflow` scroller
    /// the user can scroll that contains it (or is it), by its scroll
    /// node id (see [`crate::Frame::scrollers`]); `None`: the document.
    /// The browser scrolls it on scrolling keys (as it does the scroller
    /// last clicked in).
    FocusScroller(Option<u64>),
    /// The user activated a link: navigate to `url`.
    OpenUrl {
        /// Absolute URL.
        url: String,
        /// Where.
        disposition: Disposition,
    },
    /// The page navigated itself (`location.href = ...`, `location.assign`,
    /// `location.replace`).
    Navigate {
        /// Absolute URL.
        url: String,
        /// Replace the current history entry (`location.replace`).
        replace: bool,
    },
    /// A form was submitted: navigate the tab, or a new one, to `url` with
    /// the request `submission` (the browser says so again to the renderer
    /// that is to load it, with [`ToRenderer::NavigatePost`] for a body).
    Submit {
        /// Absolute URL.
        url: String,
        /// Replace the current history entry.
        replace: bool,
        /// In a new tab.
        new_tab: bool,
        /// The request.
        submission: Box<Submission>,
    },
    /// The response to the form submission `id` is a redirect to another
    /// site: the browser goes on with it in a process for that. Everything
    /// the redirect is to be checked against was.
    RedirectedAway {
        /// The navigation.
        id: NavigationId,
        /// Where it leads.
        url: String,
        /// The body goes along (307 and 308).
        keeps_body: bool,
    },
    /// `location.reload()`.
    Reload,
    /// `history.go(delta)` / `back()` / `forward()`.
    HistoryGo(i32),
    /// The document's URL changed without a navigation
    /// (`history.pushState` / `replaceState`, fragment changes by script).
    UrlChanged {
        /// The new URL (same origin as the document).
        url: String,
        /// No new history entry (`replaceState`).
        replace: bool,
    },
    /// The document went to another of its own history entries
    /// (`history.back()`, or [`ToRenderer::Traverse`]).
    Traversed {
        /// The entry's URL.
        url: String,
        /// How far from the entry that was current.
        delta: i32,
        /// Whether to restore the entry's scroll position.
        restore_scroll: bool,
    },
    /// The document has no entry `index` at `url` to go to
    /// ([`ToRenderer::Traverse`]): it has to be loaded.
    TraverseFailed {
        /// The entry's index.
        index: u32,
        /// Its URL.
        url: String,
    },
    /// The current history entry as the document's scripts know it (JSON;
    /// empty: too large to keep), handed to the tab's next documents of the
    /// site ([`SessionEntry::data`]).
    HistoryEntry(String),
    /// A DevTools protocol reply or event (see [`ToRenderer::DevTools`]).
    DevTools(DevToolsOut),
    /// Put text (and HTML) on the system clipboard (a copy / cut, or
    /// `navigator.clipboard.writeText` with user activation).
    SetClipboard {
        /// `text/plain`.
        text: String,
        /// `text/html`.
        html: Option<String>,
    },
    /// `navigator.clipboard.write()` (with user activation): replaces the
    /// clipboard's contents with these formats.
    WriteClipboard(ClipboardWrite),
    /// `navigator.clipboard.read()` / `readText()`: the browser answers
    /// with [`ToRenderer::ClipboardData`] (only for the focused page).
    ReadClipboard {
        /// Request id echoed in the answer.
        id: u64,
    },
    /// Find-in-page results: number of matches and the 1-based index of
    /// the current one (0: none).
    FindResult {
        /// Matches.
        matches: u32,
        /// The current match.
        active: u32,
    },
    /// The PDF viewer's state (docs/design-pdf.md): sent when a PDF
    /// document opens, when its current page or zoom changes, and with
    /// `pages == 0` when a document that is not a PDF replaces one.
    PdfState {
        /// The document's title (or file name).
        title: String,
        /// The current page (1-based).
        page: u32,
        /// Number of pages (0: not a PDF).
        pages: u32,
        /// The zoom (1 = 100 %).
        zoom: f32,
    },
    /// The page called a host function through the host bridge
    /// (`invoke(name, args)`); answered with [`ToRenderer::HostReply`].
    HostInvoke {
        /// The document (echo it in the reply).
        document: u64,
        /// The request id.
        id: u64,
        /// The handler name.
        name: String,
        /// The arguments, as JSON.
        args: String,
        /// The URL of the calling document (the embedder decides by its
        /// origin).
        url: String,
    },
    /// The page sent a message through the host bridge (`postMessage`).
    HostMessage {
        /// The message, as JSON.
        data: String,
        /// The URL of the sending document.
        url: String,
    },
    /// The result of [`ToRenderer::EvaluateJs`]: the value as JSON, or an
    /// error description.
    EvalResult {
        /// The id of the request.
        id: u64,
        /// The result.
        result: Result<String, String>,
    },
    /// `console.*` output or a script error (with
    /// [`EmbedderSettings::forward_console`]).
    Console {
        /// `log`, `info`, `warn`, `error`, `debug`.
        level: String,
        /// The text.
        message: String,
    },
    /// A script task of the page has been running for a long time
    /// (`running: true`; the renderer is busy, and the browser may show a
    /// non-blocking "page is slow" notice whose Stop sends
    /// [`ToRenderer::Stop`], which also stops the task), or that task
    /// ended (`running: false`). Sent from a helper thread of the renderer.
    SlowScript {
        /// Whether the slow task is still running.
        running: bool,
    },
    /// The answer to [`ToRenderer::Ping`], sent from the event loop.
    Pong(u64),
    /// Whether the page may ask the user to confirm leaving it: it listens
    /// to `beforeunload` and the user interacted with it (`false` for a new
    /// document).
    MayAskToStay(bool),
    /// The answer to [`ToRenderer::BeforeUnload`]: whether the page asks.
    BeforeUnloadDone(bool),
    /// The documents kept for Back and Forward changed, or the document
    /// shown so far was left.
    Kept {
        /// Their numbers in the session history.
        documents: Vec<u64>,
        /// No document is shown (after [`ToRenderer::Park`] or
        /// [`ToRenderer::Freeze`]).
        parked: bool,
    },
    /// Page `index` of `count` of print job `job` (see
    /// [`ToRenderer::PrintLayout`]); a page may come in several parts.
    PrintPage {
        /// The job.
        job: u64,
        /// The page index.
        index: u32,
        /// The number of pages.
        count: u32,
        /// The page.
        page: Box<crate::print::PrintedPage>,
    },
    /// Print job `job` is done (after its last page).
    PrintDone {
        /// The job.
        job: u64,
        /// About the document and its pages.
        info: crate::print::PrintInfo,
    },
    /// The answer to [`ToRenderer::TaskStats`] (figures the browser cannot
    /// measure from outside; they come from an untrusted process and are
    /// only displayed).
    TaskStats {
        /// Estimated bytes of the page's script heap (`None`: no scripts).
        js_heap: Option<u64>,
        /// Origins of the documents in the page's frames (iframes), each
        /// once, at most [`MAX_TASK_FRAMES`].
        frames: Vec<String>,
    },
    /// The page asks for `url` to be downloaded (a navigation response that
    /// is an attachment or cannot be displayed, `<a download>`, Alt+click).
    /// The renderer cannot write files: the browser decides, fetches the
    /// URL itself and chooses (and sanitizes) the file name.
    Download {
        /// Absolute `http(s)` or `data:` URL.
        url: String,
        /// The `download` attribute or `Content-Disposition` file name.
        suggested_name: Option<String>,
        /// The page that asked.
        referrer: Option<String>,
        /// The response, if it answered a `POST`: it is not asked for again.
        body: Option<Box<DownloadBody>>,
    },
    /// The top-level document at `url` has a visible sign-in form: the
    /// browser may fill saved credentials of exactly this origin.
    LoginFormsFound {
        /// The document's URL.
        url: String,
    },
    /// A sign-in field of the top-level document at `url` got the focus
    /// (`None`: the focus left it): the browser shows its dropdown of
    /// saved sign-ins or the password generator.
    LoginFieldFocused {
        /// The document's URL.
        url: String,
        /// The field.
        field: Option<LoginField>,
    },
    /// The user submitted credentials in the top-level document at `url`
    /// (a form submission or a navigation away from a filled sign-in
    /// form): the browser may offer to save them.
    CredentialsSubmitted {
        /// The document's URL.
        url: String,
        /// The username.
        username: String,
        /// The password.
        password: String,
        /// A new password (sign-up or change form).
        new_password: bool,
    },
    /// A message for the browser's broker (see [`BrokerRequest`]). The
    /// browser checks it against the renderer's site lock.
    Broker(BrokerRequest),
    /// A request for the browser's media broker (players). Naming a player
    /// key the browser did not create for this renderer is a violation.
    Media(rustomium_media::MediaRequest),
    /// The renderer needs its link to the GL service (WebGL, D-27); the
    /// browser answers with [`ToRenderer::WebGlLink`].
    WebGlConnect,
    /// The document at `url` needs the browser (file chooser, permission
    /// prompt, fullscreen, printing): answer with [`ToRenderer::PageReply`]
    /// under `id` (id 0: no answer expected).
    PageRequest {
        /// The request id.
        id: u64,
        /// The request.
        request: PageRequest,
        /// The URL of the top-level document.
        url: String,
    },
    /// What the renderer recorded, answering [`ToRenderer::Trace`]. The
    /// browser checks its sizes and replaces the process id.
    Trace(Box<rustomium_base::trace::ProcessTrace>),
    /// The popup blocker stopped `window.open(url)` (no user activation).
    PopupBlocked {
        /// The URL the page tried to open.
        url: String,
    },
    /// The response to top-level navigation `id` (at `url`) was `401` with
    /// this `WWW-Authenticate` challenge: the browser may ask for
    /// credentials and load it again.
    AuthRequired {
        /// The navigation.
        id: NavigationId,
        /// The URL.
        url: String,
        /// The `WWW-Authenticate` header value(s), comma-joined.
        challenge: String,
    },
    /// Out-of-process iframes (after [`ToRenderer::FrameSetup`]): start a
    /// process for the cross-site frame `frame` (a new window id of this
    /// renderer's range) of window `parent` and load `url` in it.
    CreateRemoteFrame {
        /// The frame's window id.
        frame: u64,
        /// See [`FrameContext::element`].
        element: rustomium_bindings::oopif::FrameElement,
        /// The window id of the iframe's document.
        parent: u64,
        /// The URL (HTTP(S), another site).
        url: String,
        /// The iframe's `name`.
        name: String,
        /// The iframe's `sandbox` attribute.
        sandbox: Option<String>,
        /// The iframe's `allow` attribute (permissions policy).
        allow: Option<String>,
        /// See [`FrameContext::ancestors`].
        ancestors: Vec<String>,
        /// See [`FrameContext::csp`].
        csp: Option<Box<rustomium_csp::Guard>>,
        /// The request, if a form is submitted there.
        submission: Option<Box<Submission>>,
    },
    /// Navigate the window `target` of another process (the renderer's own
    /// remote frame, the tab's top window, its parent) to `url`.
    NavigateWindow {
        /// The window id.
        target: u64,
        /// The URL.
        url: String,
        /// Replace the current entry.
        replace: bool,
        /// The request, if a form is submitted there.
        submission: Option<Box<Submission>>,
    },
    /// The out-of-process frame `frame` is gone (removed, or in-process
    /// now).
    RemoteFrameDetached {
        /// The frame's window id.
        frame: u64,
    },
    /// A window message for a window in another process.
    FrameMessage(CrossMessage),
    /// Wheel input this renderer's frame did not use (an out-of-process
    /// iframe that cannot scroll that way): the parent scrolls.
    WheelUnhandled {
        /// Horizontal delta (CSS px).
        dx: f32,
        /// Vertical delta.
        dy: f32,
    },
    /// An incremental update of the document's accessibility tree (only
    /// after [`ToRenderer::Accessibility`] enabled it).
    AxUpdate(Box<rustomium_accessibility::AxTreeUpdate>),
}

/// A renderer's message for the browser's broker, which relays
/// cross-process messaging between the renderers of one storage key (the
/// origin, partitioned by the renderer's site). Mirrors
/// `rustomium_bindings::workers::remote::RelayOut`; payloads are
/// structured-clone values the broker never decodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum BrokerRequest {
    /// The renderer has subscribers for this broadcast channel.
    Subscribe { origin: String, name: String },
    /// The renderer no longer has subscribers for this channel.
    Unsubscribe { origin: String, name: String },
    /// A message posted on a broadcast channel.
    Broadcast {
        origin: String,
        name: String,
        payload: Vec<u8>,
    },
    /// Connect to a shared worker not running in this renderer; the
    /// client's port waits under `link` (a new id).
    SharedConnect {
        origin: String,
        url: String,
        name: String,
        module: bool,
        credentials: String,
        link: u64,
    },
    /// The renderer (re)started a shared worker it hosts.
    SharedHosted {
        origin: String,
        url: String,
        name: String,
    },
    /// The shared worker the renderer hosted ended.
    SharedGone {
        origin: String,
        url: String,
        name: String,
    },
    /// A message for the port at the other end of `link`, transferring the
    /// ports of the new `links`.
    LinkPost {
        link: u64,
        payload: Vec<u8>,
        links: Vec<u64>,
    },
    /// The port at this end of `link` is closed.
    LinkClose { link: u64 },
}

/// A message from the browser's broker for a renderer. Mirrors
/// `rustomium_bindings::workers::remote::RelayIn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum BrokerEvent {
    /// The browser runs a broker for this renderer, which is locked to
    /// `site` (`scheme://registrable-domain`): relay that site's origins
    /// through it. Sent right after the renderer starts; renderers of
    /// embedders never get it and keep their messaging local.
    Connect { site: String },
    /// A message posted on a broadcast channel in another renderer.
    Broadcast {
        origin: String,
        name: String,
        payload: Vec<u8>,
    },
    /// A client in another renderer connects to a shared worker this
    /// renderer hosts; its port is at the other end of `link`.
    SharedConnect {
        origin: String,
        url: String,
        name: String,
        module: bool,
        credentials: String,
        link: u64,
    },
    /// The shared worker of the request `link` runs in another renderer.
    SharedConnected { link: u64 },
    /// No renderer runs the shared worker of the request `link`: this one
    /// hosts it.
    SharedHost { link: u64 },
    /// A message for the port at this end of `link`.
    LinkPost {
        link: u64,
        payload: Vec<u8>,
        links: Vec<u64>,
    },
    /// The port at the other end of `link` is closed.
    LinkClose { link: u64 },
}

/// Largest structured-clone payload relayed by the broker.
pub const MAX_BROKER_PAYLOAD: usize = 64 * 1024 * 1024;
/// Longest broadcast channel or shared worker name relayed by the broker.
pub const MAX_BROKER_NAME: usize = 64 * 1024;
/// Most ports one relayed message may transfer.
pub const MAX_BROKER_LINKS: usize = 1024;

impl BrokerRequest {
    fn check(&self) -> Result<(), ValidationError> {
        let name_ok = |n: &str| n.len() <= MAX_BROKER_NAME;
        let origin_ok = |o: &str| o.len() <= 2048;
        let ok = match self {
            BrokerRequest::Subscribe { origin, name }
            | BrokerRequest::Unsubscribe { origin, name } => origin_ok(origin) && name_ok(name),
            BrokerRequest::Broadcast {
                origin,
                name,
                payload,
            } => origin_ok(origin) && name_ok(name) && payload.len() <= MAX_BROKER_PAYLOAD,
            BrokerRequest::SharedConnect {
                origin,
                url,
                name,
                credentials,
                ..
            } => {
                origin_ok(origin)
                    && url.len() <= MAX_URL_LEN
                    && name_ok(name)
                    && credentials.len() <= 16
            }
            BrokerRequest::SharedHosted { origin, url, name }
            | BrokerRequest::SharedGone { origin, url, name } => {
                origin_ok(origin) && url.len() <= MAX_URL_LEN && name_ok(name)
            }
            BrokerRequest::LinkPost { payload, links, .. } => {
                payload.len() <= MAX_BROKER_PAYLOAD && links.len() <= MAX_BROKER_LINKS
            }
            BrokerRequest::LinkClose { .. } => true,
        };
        if ok {
            Ok(())
        } else {
            Err(ValidationError::new("broker message too large"))
        }
    }
}

/// Longest username or password accepted from a renderer.
pub const MAX_CREDENTIAL_LEN: usize = 4096;

/// The mouse cursor requested by the page (CSS UI 4 `cursor`, mapped to
/// the shapes the browser can show).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum PageCursor {
    #[default]
    Default,
    /// `cursor: none` (the browser may show the default cursor instead).
    None,
    Pointer,
    Text,
    VerticalText,
    ContextMenu,
    Help,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Alias,
    Copy,
    Move,
    NotAllowed,
    Grab,
    Grabbing,
    ResizeEw,
    ResizeNs,
    ResizeNesw,
    ResizeNwse,
    ZoomIn,
    ZoomOut,
}

/// Longest URL accepted from a renderer.
pub const MAX_URL_LEN: usize = 2 * 1024 * 1024;
/// Largest form submission body accepted from a renderer (the network
/// service's request body limit; forms with files can be this large).
pub const MAX_POST_BODY: usize = rustomium_bindings::submission::MAX_POST_BODY;

/// Checks the URL of a navigation that goes over the network.
fn check_web_url(url: &str) -> Result<(), ValidationError> {
    check_url(url)?;
    let scheme = url.split(':').next().unwrap_or("");
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(ValidationError::new("form request to a non-HTTP URL"));
    }
    Ok(())
}

/// Checks the URL of a navigation a page asks for.
fn check_page_url(url: &str) -> Result<(), ValidationError> {
    check_url(url)?;
    let scheme = url.split(':').next().unwrap_or("");
    if scheme.eq_ignore_ascii_case("javascript") {
        return Err(ValidationError::new("javascript: URL"));
    }
    Ok(())
}

fn check_post(url: &str, body: &[u8], content_type: &str) -> Result<(), ValidationError> {
    check_web_url(url)?;
    if body.len() > MAX_POST_BODY {
        return Err(ValidationError::new("form body too large"));
    }
    if content_type.len() > 256 || content_type.contains(['\r', '\n']) {
        return Err(ValidationError::new("bad content type"));
    }
    Ok(())
}

/// Checks a form's request to `url`.
fn check_submission(url: &str, submission: Option<&Submission>) -> Result<(), ValidationError> {
    let Some(s) = submission else {
        return Ok(());
    };
    if s.hops > MAX_HOPS {
        return Err(ValidationError::new("too many redirects"));
    }
    initiator_of(s).validate()?;
    match &s.post {
        Some(p) => check_post(url, &p.body, &p.content_type),
        None => Ok(()),
    }
}

/// `form` as far as the renderer with the site lock `lock`, which says it
/// was submitted, is to be believed: it speaks for its own site only.
/// `user`: the user had a part in it, by the embedder's own record.
pub fn vouched(
    mut form: Submission,
    lock: Option<&rustomium_net::SiteLock>,
    user: bool,
) -> Submission {
    let speaks_for = |origin: &str| lock.is_some_and(|l| l.allows_origin(origin));
    if !speaks_for(&form.origin) {
        form.origin = "null".into();
    }
    form.referrer = form.referrer.filter(|r| {
        rustomium_url::Url::parse(r)
            .map(|u| u.origin().ascii_serialization())
            .is_ok_and(|o| o != "null" && speaks_for(&o))
    });
    form.user = user;
    form
}

/// Who started the navigation of `submission`, as its document says.
pub fn initiator_of(submission: &Submission) -> rustomium_net::Initiator {
    rustomium_net::Initiator {
        origin: Some(submission.origin.clone()),
        user: submission.user,
        crossed: submission.hops > 0,
        referrer: submission.referrer.clone(),
        nameless: submission.nameless,
    }
}

/// Longest title accepted from a renderer.
pub const MAX_TITLE_LEN: usize = 4096;
/// Largest clipboard text / HTML accepted in either direction.
pub const MAX_CLIPBOARD_LEN: usize = 16 * 1024 * 1024;
/// Largest clipboard image accepted: straight RGBA from a renderer, PNG
/// from the browser.
pub const MAX_CLIPBOARD_IMAGE_LEN: usize = 48 * 1024 * 1024;
/// Most web custom formats (`web <type>`) in one clipboard write or read.
pub const MAX_CLIPBOARD_CUSTOM: usize = 100;
/// Longest find-in-page query.
pub const MAX_FIND_LEN: usize = 1024;
/// Most scrollers in a frame's scroll tree or a scroll update.
pub const MAX_SCROLLERS: usize = 16 * 1024;
/// Longest PDF title in [`FromRenderer::PdfState`].
pub const MAX_PDF_TITLE_LEN: usize = 1024;
/// Largest JSON payload or script crossing the host bridge.
pub const MAX_BRIDGE_PAYLOAD: usize = 16 * 1024 * 1024;
/// Largest document given to [`ToRenderer::LoadHtml`].
pub const MAX_HTML_LEN: usize = 32 * 1024 * 1024;

fn check_bridge(len: usize) -> Result<(), ValidationError> {
    if len > MAX_BRIDGE_PAYLOAD {
        return Err(ValidationError::new("host bridge payload too large"));
    }
    Ok(())
}

fn check_url(url: &str) -> Result<(), ValidationError> {
    if url.len() > MAX_URL_LEN {
        return Err(ValidationError::new("URL too long"));
    }
    if rustomium_url::Url::parse(url).is_err() {
        return Err(ValidationError::new("invalid URL"));
    }
    Ok(())
}

/// Most frame origins in a [`FromRenderer::TaskStats`].
pub const MAX_TASK_FRAMES: usize = 64;

impl Validate for FromRenderer {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            FromRenderer::Kept { documents, .. } => {
                if documents.len() > 64 {
                    return Err(ValidationError::new("too many kept documents"));
                }
                Ok(())
            }
            FromRenderer::PrintPage {
                index, count, page, ..
            } => {
                let max = crate::print::MAX_PRINT_PAGES as u32;
                let side = |v: f32| v.is_finite() && v > 0.0 && v <= crate::print::MAX_PAGE_SIDE;
                if *count == 0 || *count > max || index >= count {
                    return Err(ValidationError::new("bad print page index"));
                }
                if !side(page.size.0) || !side(page.size.1) {
                    return Err(ValidationError::new("bad print page size"));
                }
                if page.links.len() > crate::print::MAX_PAGE_LINKS {
                    return Err(ValidationError::new("too many links on a printed page"));
                }
                for l in &page.links {
                    let r = l.rect;
                    if ![r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()) {
                        return Err(ValidationError::new("non-finite link rectangle"));
                    }
                    match &l.target {
                        crate::print::PrintLinkTarget::Url(u) => {
                            if u.len() > crate::print::MAX_LINK_URL {
                                return Err(ValidationError::new("link URL too long"));
                            }
                        }
                        crate::print::PrintLinkTarget::Page(p, y) => {
                            if *p >= *count || !y.is_finite() {
                                return Err(ValidationError::new("bad link destination"));
                            }
                        }
                    }
                }
                Ok(())
            }
            FromRenderer::PrintDone { info, .. } => {
                let ok = info.pages <= crate::print::MAX_PRINT_PAGES as u32
                    && info.title.len() <= 4096
                    && info.url.len() <= 1 << 20
                    && info
                        .page_size
                        .is_none_or(|(w, h)| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
                if ok {
                    Ok(())
                } else {
                    Err(ValidationError::new("bad print result"))
                }
            }
            FromRenderer::CreateRemoteFrame {
                url,
                name,
                sandbox,
                allow,
                ancestors,
                submission,
                ..
            } => {
                check_url(url)?;
                check_submission(url, submission.as_deref())?;
                if ancestors.len() > MAX_FRAME_ANCESTORS || ancestors.iter().any(|a| a.len() > 2048)
                {
                    return Err(ValidationError::new("bad frame ancestors"));
                }
                if name.len() > 2048
                    || sandbox.as_ref().is_some_and(|s| s.len() > 2048)
                    || allow.as_ref().is_some_and(|s| s.len() > 2048)
                {
                    return Err(ValidationError::new("frame attributes too long"));
                }
                Ok(())
            }
            FromRenderer::NavigateWindow {
                url, submission, ..
            } => {
                check_url(url)?;
                check_submission(url, submission.as_deref())
            }
            FromRenderer::RedirectedAway { url, .. } => check_web_url(url),
            FromRenderer::Submit {
                url, submission, ..
            } => {
                check_page_url(url)?;
                check_submission(url, Some(submission))
            }
            FromRenderer::AxUpdate(u) => u.validate(),
            FromRenderer::FrameMessage(m) => {
                if m.links.len() > MAX_MESSAGE_LINKS
                    || m.source_origin.len() > 2048
                    || m.target_origin.len() > 2048
                {
                    return Err(ValidationError::new("bad window message"));
                }
                Ok(())
            }
            FromRenderer::WheelUnhandled { dx, dy } if !dx.is_finite() || !dy.is_finite() => {
                Err(ValidationError::new("bad wheel delta"))
            }
            FromRenderer::TaskStats { frames, .. }
                if frames.len() > MAX_TASK_FRAMES || frames.iter().any(|f| f.len() > 2048) =>
            {
                Err(ValidationError::new("bad task statistics"))
            }
            FromRenderer::Trace(t) => t.check().map_err(ValidationError::new),
            FromRenderer::Committed { url, .. } => check_url(url),
            FromRenderer::Title(t) if t.len() > MAX_TITLE_LEN => {
                Err(ValidationError::new("title too long"))
            }
            FromRenderer::Favicon(f)
                if f.width == 0
                    || f.height == 0
                    || f.width > MAX_FAVICON_SIZE
                    || f.height > MAX_FAVICON_SIZE
                    || f.rgba.len() != (f.width * f.height * 4) as usize =>
            {
                Err(ValidationError::new("bad favicon"))
            }
            FromRenderer::ScrollTo { x, y } if !x.is_finite() || !y.is_finite() => {
                Err(ValidationError::new("non-finite scroll offset"))
            }
            FromRenderer::PdfState {
                title,
                page,
                pages,
                zoom,
            } if title.len() > MAX_PDF_TITLE_LEN
                || !zoom.is_finite()
                || *zoom <= 0.0
                || page > pages =>
            {
                Err(ValidationError::new("bad PDF viewer state"))
            }
            FromRenderer::Hover(Some(url)) => check_url(url),
            FromRenderer::OpenUrl { url, .. }
            | FromRenderer::Navigate { url, .. }
            | FromRenderer::Traversed { url, .. }
            | FromRenderer::TraverseFailed { url, .. }
            | FromRenderer::UrlChanged { url, .. } => check_page_url(url),
            FromRenderer::HistoryEntry(data) if data.len() > MAX_SESSION_DATA => {
                Err(ValidationError::new("history entry too large"))
            }
            FromRenderer::HistoryGo(d) if d.unsigned_abs() > 1000 => {
                Err(ValidationError::new("history delta out of range"))
            }
            FromRenderer::WriteClipboard(w) => w.check(),
            FromRenderer::SetClipboard { text, html }
                if text.len() > MAX_CLIPBOARD_LEN
                    || html.as_ref().is_some_and(|h| h.len() > MAX_CLIPBOARD_LEN) =>
            {
                Err(ValidationError::new("clipboard data too large"))
            }
            FromRenderer::HostInvoke {
                name, args, url, ..
            } => {
                check_url(url)?;
                if name.len() > 256 {
                    return Err(ValidationError::new("handler name too long"));
                }
                check_bridge(args.len())
            }
            FromRenderer::HostMessage { data, url } => {
                check_url(url)?;
                check_bridge(data.len())
            }
            FromRenderer::EvalResult { result, .. } => {
                check_bridge(result.as_ref().map_or_else(String::len, String::len))
            }
            FromRenderer::DevTools(DevToolsOut::Reply { result, .. }) => check_devtools(
                "",
                result.as_ref().map_or_else(|(_, m)| m.len(), String::len),
            ),
            FromRenderer::DevTools(DevToolsOut::Event { method, params, .. }) => {
                check_devtools(method, params.len())
            }
            FromRenderer::Console { level, message } => {
                if level.len() > 16 || message.len() > MAX_BRIDGE_PAYLOAD {
                    return Err(ValidationError::new("console message too large"));
                }
                Ok(())
            }
            FromRenderer::Download {
                url,
                suggested_name,
                referrer,
                body,
            } => {
                check_url(url)?;
                if body.as_ref().is_some_and(|b| {
                    b.mime.len() > 1024
                        || b.disposition.as_ref().is_some_and(|d| d.len() > 8192)
                        || match &b.bytes {
                            Ok(bytes) => bytes.len() > MAX_DOWNLOAD_BODY,
                            Err(why) => why.len() > 4096,
                        }
                }) {
                    return Err(ValidationError::new("download too large"));
                }
                let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
                if !matches!(scheme.as_str(), "http" | "https" | "data") {
                    return Err(ValidationError::new("download of a non-HTTP URL"));
                }
                if suggested_name.as_ref().is_some_and(|n| n.len() > 1024) {
                    return Err(ValidationError::new("file name too long"));
                }
                referrer.as_deref().map_or(Ok(()), check_url)
            }
            FromRenderer::LoginFormsFound { url } => check_url(url),
            FromRenderer::LoginFieldFocused { url, field } => {
                check_url(url)?;
                if let Some(f) = field {
                    let (x, y, w, h) = f.rect;
                    if ![x, y, w, h].iter().all(|v| v.is_finite()) {
                        return Err(ValidationError::new("non-finite field rectangle"));
                    }
                }
                Ok(())
            }
            FromRenderer::Broker(request) => request.check(),
            FromRenderer::Media(request) => request.validate(),
            FromRenderer::WebGlConnect => Ok(()),
            FromRenderer::PageRequest { request, url, .. } => {
                check_url(url)?;
                let ok = match request {
                    PageRequest::ChooseFiles { accept, .. } => accept.len() <= 4096,
                    PageRequest::Permission { name, origin } => {
                        name.len() <= 64 && origin.len() <= 2048
                    }
                    PageRequest::Fullscreen { .. }
                    | PageRequest::PointerLock { .. }
                    | PageRequest::Print
                    | PageRequest::KeyboardLayout
                    | PageRequest::Battery => true,
                    PageRequest::Notification {
                        origin,
                        title,
                        body,
                    } => origin.len() <= 2048 && title.len() <= 1024 && body.len() <= 4096,
                    PageRequest::Media { origin, request } => {
                        origin.len() <= 2048 && request.valid()
                    }
                    PageRequest::Devices { origin } => origin.len() <= 2048,
                    PageRequest::StopCapture { .. } => true,
                    PageRequest::MediaSession(m) => m.valid(),
                    PageRequest::WakeLock { .. }
                    | PageRequest::Gamepads { .. }
                    | PageRequest::PictureInPicture(_)
                    | PageRequest::PictureInPictureState(_)
                    | PageRequest::Geolocation { .. } => true,
                    PageRequest::GamepadEffect(e) => e.valid(),
                    PageRequest::Speech(s) => s.valid(),
                    PageRequest::IdleWatch { after, .. } => *after >= 60,
                    PageRequest::EyeDropper
                    | PageRequest::EyeDropperStop
                    | PageRequest::IdleStop { .. } => true,
                    PageRequest::Share { title, text, url } => {
                        title.len() <= 4096
                            && text.len() <= 256 * 1024
                            && (url.is_empty()
                                || (url.len() <= 8192
                                    && (url.starts_with("https://") || url.starts_with("http://"))))
                    }
                    PageRequest::PickEntries(r) => r.valid(),
                    PageRequest::FsWrite { origin, .. } => origin.len() <= 2048,
                    PageRequest::WebAuthn {
                        op,
                        origin,
                        top_origin,
                        options,
                        ..
                    } => {
                        matches!(op.as_str(), "create" | "get" | "uvpaa" | "signal")
                            && origin.len() <= 2048
                            && top_origin.len() <= 2048
                            && options.len() <= 256 * 1024
                    }
                    PageRequest::WebAuthnCancel => true,
                };
                if ok {
                    Ok(())
                } else {
                    Err(ValidationError::new("page request too large"))
                }
            }
            FromRenderer::PopupBlocked { url } => check_url(url),
            FromRenderer::AuthRequired { url, challenge, .. } => {
                check_url(url)?;
                if challenge.len() > 8192 {
                    return Err(ValidationError::new("challenge too long"));
                }
                Ok(())
            }
            FromRenderer::CredentialsSubmitted {
                url,
                username,
                password,
                ..
            } => {
                check_url(url)?;
                if username.len() > MAX_CREDENTIAL_LEN || password.len() > MAX_CREDENTIAL_LEN {
                    return Err(ValidationError::new("credential too long"));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl ToRenderer {
    /// The variant's name and whether it is user input, for traces.
    pub fn trace_name(&self) -> (&'static str, bool) {
        let input = matches!(
            self,
            ToRenderer::PointerMove(_)
                | ToRenderer::PointerLockMove { .. }
                | ToRenderer::Click { .. }
                | ToRenderer::MouseButton { .. }
                | ToRenderer::Touch { .. }
                | ToRenderer::Key { .. }
                | ToRenderer::Wheel { .. }
                | ToRenderer::Scroll { .. }
                | ToRenderer::ScrollElements { .. }
                | ToRenderer::Edit(_)
        );
        let name = match self {
            ToRenderer::Init { .. } => "Init",
            ToRenderer::Accessibility(_) => "Accessibility",
            ToRenderer::FrameAck { .. } => "FrameAck",
            ToRenderer::Navigate { .. } => "Navigate",
            ToRenderer::NavigationGuard { .. } => "NavigationGuard",
            ToRenderer::NavigationInitiator(_) => "NavigationInitiator",
            ToRenderer::NavigationStart(_) => "NavigationStart",
            ToRenderer::SessionHistory(_) => "SessionHistory",
            ToRenderer::Traverse { .. } => "Traverse",
            ToRenderer::NavigateHtml { .. } => "NavigateHtml",
            ToRenderer::NavigatePost { .. } => "NavigatePost",
            ToRenderer::Stop => "Stop",
            ToRenderer::Ping { .. } => "Ping",
            ToRenderer::Resize { .. } => "Resize",
            ToRenderer::Screen(_) => "Screen",
            ToRenderer::SetHidden { .. } => "SetHidden",
            ToRenderer::Scroll { .. } => "Scroll",
            ToRenderer::ScrollElements { .. } => "ScrollElements",
            ToRenderer::PointerMove { .. } => "PointerMove",
            ToRenderer::PointerLockMove { .. } => "PointerLockMove",
            ToRenderer::Click { .. } => "Click",
            ToRenderer::MouseButton { .. } => "MouseButton",
            ToRenderer::Touch { .. } => "Touch",
            ToRenderer::Key { .. } => "Key",
            ToRenderer::Wheel { .. } => "Wheel",
            ToRenderer::Edit { .. } => "Edit",
            ToRenderer::ClipboardData { .. } => "ClipboardData",
            ToRenderer::Find { .. } => "Find",
            ToRenderer::StopFind => "StopFind",
            ToRenderer::Pdf(_) => "Pdf",
            ToRenderer::BeforeUnload => "BeforeUnload",
            ToRenderer::DropKept => "DropKept",
            ToRenderer::Park(_) => "Park",
            ToRenderer::ForgetKept(_) => "ForgetKept",
            ToRenderer::Freeze => "Freeze",
            ToRenderer::Thaw => "Thaw",
            ToRenderer::Shutdown => "Shutdown",
            ToRenderer::Embedder { .. } => "Embedder",
            ToRenderer::LoadHtml { .. } => "LoadHtml",
            ToRenderer::EvaluateJs { .. } => "EvaluateJs",
            ToRenderer::HostReply { .. } => "HostReply",
            ToRenderer::PostMessage { .. } => "PostMessage",
            ToRenderer::FillCredentials { .. } => "FillCredentials",
            ToRenderer::FillGeneratedPassword { .. } => "FillGeneratedPassword",
            ToRenderer::Reload { .. } => "Reload",
            ToRenderer::Broker { .. } => "Broker",
            ToRenderer::Media { .. } => "Media",
            ToRenderer::WebGlLink(_) => "WebGlLink",
            ToRenderer::PageReply { .. } => "PageReply",
            ToRenderer::Permissions { .. } => "Permissions",
            ToRenderer::PrintBegin => "PrintBegin",
            ToRenderer::PrintLayout { .. } => "PrintLayout",
            ToRenderer::PrintEnd => "PrintEnd",
            ToRenderer::Trace { .. } => "Trace",
            ToRenderer::TaskStats => "TaskStats",
            ToRenderer::UpdateInternalPage { .. } => "UpdateInternalPage",
            ToRenderer::DropFiles { .. } => "DropFiles",
            ToRenderer::DevTools { .. } => "DevTools",
            ToRenderer::FrameSetup { .. } => "FrameSetup",
            ToRenderer::FrameContext(_) => "FrameContext",
            ToRenderer::FrameTree(_) => "FrameTree",
            ToRenderer::FrameMessage(_) => "FrameMessage",
            ToRenderer::RemoteFrameLoaded { .. } => "RemoteFrameLoaded",
            ToRenderer::RemoteFrameBusy { .. } => "RemoteFrameBusy",
            ToRenderer::RemoteFrameEmpty { .. } => "RemoteFrameEmpty",
            ToRenderer::RemoteFrameRefused { .. } => "RemoteFrameRefused",
            ToRenderer::FrameNavigateLocal { .. } => "FrameNavigateLocal",
            ToRenderer::FrameVisibility { .. } => "FrameVisibility",
        };
        (name, input)
    }
}

impl Validate for ToRenderer {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            ToRenderer::Navigate { url, .. }
            | ToRenderer::NavigationGuard { url, .. }
            | ToRenderer::Traverse { url, .. } => check_url(url),
            ToRenderer::NavigationInitiator(i) => i.validate(),
            ToRenderer::FrameNavigateLocal {
                url, submission, ..
            } => {
                check_url(url)?;
                check_submission(url, submission.as_deref())
            }
            ToRenderer::SessionHistory(h) | ToRenderer::Park(h) => h.check(),
            ToRenderer::NavigateHtml { url, html, .. } => {
                check_url(url)?;
                if !url.starts_with("rustomium:") || html.len() > 64 * 1024 * 1024 {
                    return Err(ValidationError::new("bad internal page"));
                }
                Ok(())
            }
            ToRenderer::NavigatePost {
                url,
                body,
                content_type,
                ..
            } => check_post(url, body, content_type),
            ToRenderer::Scroll { x, y }
            | ToRenderer::Click { x, y, .. }
            | ToRenderer::MouseButton { x, y, .. }
            | ToRenderer::Touch { x, y, .. }
                if !x.is_finite() || !y.is_finite() =>
            {
                Err(ValidationError::new("non-finite coordinate"))
            }
            ToRenderer::Wheel { x, y, dx, dy, .. }
                if !x.is_finite() || !y.is_finite() || !dx.is_finite() || !dy.is_finite() =>
            {
                Err(ValidationError::new("non-finite coordinate"))
            }
            ToRenderer::ScrollElements { offsets, .. }
                if offsets.len() > MAX_SCROLLERS
                    || offsets
                        .iter()
                        .any(|(_, x, y)| !x.is_finite() || !y.is_finite()) =>
            {
                Err(ValidationError::new("bad scroller offsets"))
            }
            ToRenderer::Key {
                key, code, text, ..
            } if key.len() > 64
                || code.len() > 64
                || text.as_ref().is_some_and(|t| t.len() > 256) =>
            {
                Err(ValidationError::new("key event too long"))
            }
            ToRenderer::Edit(EditCommand::Paste { text, html, png })
                if text.len() > MAX_CLIPBOARD_LEN
                    || html.as_ref().is_some_and(|h| h.len() > MAX_CLIPBOARD_LEN)
                    || png
                        .as_ref()
                        .is_some_and(|p| p.len() > MAX_CLIPBOARD_IMAGE_LEN) =>
            {
                Err(ValidationError::new("clipboard data too large"))
            }
            ToRenderer::ClipboardData { data: Some(d), .. } => d.check(),
            ToRenderer::Find { query, .. } if query.len() > MAX_FIND_LEN => {
                Err(ValidationError::new("find query too long"))
            }
            ToRenderer::LoadHtml { url, html, .. } => {
                check_url(url)?;
                if html.len() > MAX_HTML_LEN {
                    return Err(ValidationError::new("document too large"));
                }
                Ok(())
            }
            ToRenderer::EvaluateJs { script, .. } => check_bridge(script.len()),
            ToRenderer::DevTools { method, params, .. } => check_devtools(method, params.len()),
            ToRenderer::UpdateInternalPage { element, html }
                if element.len() > 64 || html.len() > MAX_HTML_LEN =>
            {
                Err(ValidationError::new("bad internal page update"))
            }
            ToRenderer::Reload { url, .. } => check_url(url),
            ToRenderer::FillCredentials {
                username, password, ..
            } if username.len() > MAX_CREDENTIAL_LEN || password.len() > MAX_CREDENTIAL_LEN => {
                Err(ValidationError::new("credential too long"))
            }
            ToRenderer::FillGeneratedPassword { password, .. }
                if password.len() > MAX_CREDENTIAL_LEN =>
            {
                Err(ValidationError::new("credential too long"))
            }
            ToRenderer::HostReply { result, .. } => {
                check_bridge(result.as_ref().map_or_else(String::len, String::len))
            }
            ToRenderer::PostMessage { data } => check_bridge(data.len()),
            ToRenderer::PageReply {
                reply: PageReply::Files(files),
                ..
            }
            | ToRenderer::DropFiles { files, .. } => check_files(files),
            ToRenderer::PageReply {
                reply: PageReply::KeyboardLayout(keys),
                ..
            } if keys.len() > MAX_LAYOUT_KEYS
                || keys.iter().any(|(c, k)| c.len() > 32 || k.len() > 32) =>
            {
                Err(ValidationError::new("keyboard layout too large"))
            }
            ToRenderer::PageReply {
                reply: PageReply::Battery(b),
                ..
            } if b.level_percent > 100 => Err(ValidationError::new("battery level above 100%")),
            ToRenderer::Permissions(list) if list.len() > 10_000 => {
                Err(ValidationError::new("too many permissions"))
            }
            ToRenderer::Embedder(EmbedderSettings {
                host_bridge: Some(name),
                ..
            }) if name.len() > 64 => Err(ValidationError::new("bridge name too long")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A renderer describes the requests of its own site's documents only,
    /// and within limits.
    #[test]
    fn forms_are_believed_within_limits() {
        let form = |origin: &str, referrer: &str| Submission {
            origin: origin.into(),
            referrer: Some(referrer.into()),
            user: true,
            ..Submission::default()
        };
        let lock = rustomium_net::SiteLock::for_url_str("https://a.example/");
        let honest = form("https://www.a.example", "https://www.a.example/x");
        let out = vouched(honest.clone(), Some(&lock), false);
        assert_eq!(
            (&out.origin, &out.referrer),
            (&honest.origin, &honest.referrer)
        );
        assert!(!out.user, "the browser knows better");
        for lie in [
            form("https://b.example", "https://b.example/x"),
            form("null", "https://b.example/x"),
        ] {
            let out = vouched(lie, Some(&lock), true);
            assert_eq!((out.origin.as_str(), out.referrer), ("null", None));
        }
        assert_eq!(vouched(honest.clone(), None, true).origin, "null");

        let submit = |url: &str, change: &dyn Fn(&mut Submission)| {
            let mut submission = Box::new(honest.clone());
            change(&mut submission);
            FromRenderer::Submit {
                url: url.into(),
                replace: false,
                new_tab: false,
                submission,
            }
            .validate()
            .is_ok()
        };
        let post = |size: usize| {
            move |s: &mut Submission| {
                s.post = Some(PostBody {
                    body: vec![0; size],
                    content_type: "text/plain".into(),
                });
            }
        };
        assert!(submit("https://b.example/", &post(9)));
        assert!(submit("data:text/html,x", &|_| {}));
        assert!(!submit("javascript:1", &|_| {}));
        assert!(!submit("data:text/html,x", &post(9)));
        assert!(!submit("https://b.example/", &post(MAX_POST_BODY + 1)));
        assert!(!submit("https://b.example/", &|s| s.hops = MAX_HOPS + 1));
        let mut last = honest;
        last.hops = MAX_HOPS;
        assert!(last.redirected(true).is_none());
    }

    #[test]
    fn messages_round_trip_through_the_wire_format() {
        let msgs = vec![
            ToRenderer::Navigate {
                id: NavigationId(3),
                url: "https://example.com/".into(),
            },
            ToRenderer::Resize(Viewport::default()),
            ToRenderer::SetHidden(true),
            ToRenderer::Click {
                x: 1.0,
                y: 2.0,
                button: MouseButton::Middle,
                modifiers: ClickModifiers::default(),
            },
            ToRenderer::Edit(EditCommand::Paste {
                text: "a
b"
                .into(),
                html: Some("<b>a</b>".into()),
                png: None,
            }),
            ToRenderer::Find {
                query: "needle".into(),
                forward: false,
                next: true,
            },
            ToRenderer::Pdf(PdfCommand::GoToPage(3)),
            ToRenderer::Pdf(PdfCommand::FitWidth),
            ToRenderer::ClipboardData { id: 7, data: None },
            ToRenderer::ClipboardData {
                id: 8,
                data: Some(ClipboardContents {
                    text: Some("a".into()),
                    html: None,
                    png: Some(vec![1, 2, 3]),
                    custom: vec![("web text/x".into(), vec![4])],
                }),
            },
        ];
        for m in msgs {
            let bytes = rustomium_ipc::wire::encode(&m).expect("encode");
            let back: ToRenderer = rustomium_ipc::wire::decode(&bytes).expect("decode");
            assert_eq!(back, m);
        }
    }

    #[test]
    fn validation() {
        assert!(FromRenderer::Title("x".repeat(5000)).validate().is_err());
        let pdf = |title: &str, page, pages, zoom| FromRenderer::PdfState {
            title: title.into(),
            page,
            pages,
            zoom,
        };
        assert!(pdf("a.pdf", 1, 3, 1.0).validate().is_ok());
        assert!(pdf("", 0, 0, 1.0).validate().is_ok());
        assert!(pdf("a.pdf", 4, 3, 1.0).validate().is_err());
        assert!(pdf("a.pdf", 1, 3, f32::NAN).validate().is_err());
        assert!(pdf(&"x".repeat(2000), 1, 3, 1.0).validate().is_err());
        let layout = |n: usize, key: &str| ToRenderer::PageReply {
            id: 1,
            reply: PageReply::KeyboardLayout(vec![("KeyQ".into(), key.into()); n]),
        };
        assert!(layout(48, "q").validate().is_ok());
        assert!(layout(MAX_LAYOUT_KEYS + 1, "q").validate().is_err());
        assert!(layout(1, &"q".repeat(33)).validate().is_err());
        let battery = |level_percent| ToRenderer::PageReply {
            id: 1,
            reply: PageReply::Battery(BatteryInfo {
                level_percent,
                ..BatteryInfo::NO_BATTERY
            }),
        };
        assert!(battery(100).validate().is_ok());
        assert!(battery(101).validate().is_err());
        let icon = |width, height, len| {
            FromRenderer::Favicon(FaviconImage {
                width,
                height,
                rgba: vec![0; len],
            })
        };
        assert!(icon(16, 16, 16 * 16 * 4).validate().is_ok());
        assert!(icon(16, 16, 10).validate().is_err());
        assert!(icon(0, 0, 0).validate().is_err());
        assert!(icon(65, 1, 65 * 4).validate().is_err());
        assert!(
            FromRenderer::OpenUrl {
                url: "javascript:alert(1)".into(),
                disposition: Disposition::CurrentTab
            }
            .validate()
            .is_err()
        );
        assert!(
            FromRenderer::Hover(Some("not a url".into()))
                .validate()
                .is_err()
        );
        assert!(
            FromRenderer::ScrollTo {
                x: f32::NAN,
                y: 0.0
            }
            .validate()
            .is_err()
        );
        assert!(
            FromRenderer::Committed {
                id: NavigationId(1),
                url: "https://example.com/".into(),
                error: false,
                same_document: false,
                restored: false,
                keeps: false
            }
            .validate()
            .is_ok()
        );
        let v = Viewport {
            width: f32::INFINITY,
            height: -5.0,
            scale: 100.0,
            dark: false,
        }
        .sanitized();
        assert_eq!((v.width, v.height, v.scale), (800.0, 1.0, 8.0));
    }
}
