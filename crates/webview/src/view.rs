//! [`WebView`]: one page with navigation, input, frames and the JS bridge.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rustomium_base::load_timing::unix_us;
use rustomium_gfx::{
    Affine, Color, CompositorScrollers, CpuRenderer, DisplayList, Rect, RgbaImage, ScrollerOffsets,
    WheelOutcome,
};
use rustomium_ipc::ThreadLauncher;
use rustomium_net::{Initiator, SiteLock};
use rustomium_renderer::protocol::{EditCommand, PostBody, Submission, initiator_of, vouched};
use rustomium_renderer::{
    Disposition, EmbedderSettings, Frame, FromRenderer, LoadState as RLoadState, NavigationId,
    RendererHandle, RendererOptions, ScreenInfo, ToRenderer, Viewport,
};
use serde_json::Value;

use crate::bridge::{BridgeAccess, EvalHandle, EvalResolver, Handler, JsError, Reply, Responder};
use crate::history::{Entry, History};
use crate::types::{
    ColorScheme, ConsoleLevel, KeyboardEvent, LoadState, Modifiers, MouseButton,
    NavigationDecision, NavigationKind, NavigationRequest, WebViewEvent, WebViewOptions,
};
use crate::{WebContext, WebContextOptions, WebViewError};

/// Pixels scrolled by an arrow key.
const ARROW_SCROLL: f32 = 40.0;
/// Largest rendered image side, in device pixels.
const MAX_PIXELS: u32 = 16_384;
/// Longest error message sent back to a page.
const MAX_ERROR_LEN: usize = 4096;

/// The host's navigation policy.
type Policy = Box<dyn FnMut(&NavigationRequest) -> NavigationDecision>;

/// What a navigation does to the session history when it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavAction {
    Push,
    GoTo(usize),
    Reload,
    Replace,
}

#[derive(Debug, Clone)]
struct Pending {
    id: NavigationId,
    action: NavAction,
    url: String,
    html: Option<Arc<str>>,
}

/// The latest frame as a display list, for hosts that compose or rasterize
/// pages themselves ([`WebView::frame`]).
#[derive(Debug, Clone)]
pub struct FrameView {
    /// The page's display list in document coordinates (CSS px, scroll
    /// offset not applied).
    pub list: Arc<DisplayList>,
    /// Colour to fill the viewport with before drawing the list.
    pub background: Color,
    /// Scrollable size of the document (CSS px).
    pub document_size: (f32, f32),
    /// The view's scroll offset: translate the list by its negation.
    pub scroll: (f32, f32),
    /// The offsets of the page's `overflow` scrollers: draw the list
    /// inside a `push_scroller_offsets` group with them.
    pub scrollers: Arc<ScrollerOffsets>,
    /// The viewport size (CSS px).
    pub viewport: (f32, f32),
    /// Device pixels per CSS pixel.
    pub device_pixel_ratio: f32,
}

/// A web page: rustOmium's engine behind a small API for applications.
///
/// See the [crate documentation](crate) for an overview and the threading
/// model: a `WebView` lives on one thread (the host's UI thread) and is
/// driven from there; it is not `Send`, so host functions registered on it
/// may use thread-local state.
pub struct WebView {
    context: WebContext,
    options: WebViewOptions,
    renderer: Option<RendererHandle>,
    /// Increases with every new renderer (replies to an old one are dropped).
    epoch: u64,
    viewport: Viewport,
    /// The screen and window the embedder reported (`None`: the viewport
    /// stands in for both).
    screen: Option<rustomium_renderer::ScreenInfo>,
    history: History,
    pending: Option<Pending>,
    next_nav: u64,
    url: String,
    title: String,
    load_state: LoadState,
    /// The current document came from `load_html`.
    current_from_html: bool,
    frame: Option<Arc<Frame>>,
    scroll: (f32, f32),
    sent_scroll: (f32, f32),
    /// The offsets of the page's `overflow` scrollers (scrolled here, as
    /// the document; see `rustomium_gfx::scroll`).
    scrollers: CompositorScrollers,
    /// The scroller scrolling keys scroll: the focused element's or the
    /// one last pressed in (`None`: the document).
    key_scroller: Option<u64>,
    /// The clock of wheel gestures (scroll latching).
    clock: Instant,
    reset_scroll_for: Option<NavigationId>,
    restore_scroll: Option<f32>,
    takes_keys: bool,
    focused: bool,
    press: Option<(f32, f32, MouseButton)>,
    events: VecDeque<WebViewEvent>,
    handlers: HashMap<String, Handler>,
    access: BridgeAccess,
    policy: Option<Policy>,
    evals: HashMap<u64, EvalResolver>,
    next_eval: u64,
    replies_tx: mpsc::Sender<Reply>,
    replies_rx: mpsc::Receiver<Reply>,
    /// What the page asks the navigation that comes next for with (`None`:
    /// the host navigates).
    next: Option<Box<Submission>>,
    /// The same of the last navigation.
    request: Option<Box<Submission>>,
    redirect_swaps: u8,
    /// When the last navigation started (Unix time in µs).
    nav_started: u64,
    /// The next one goes on with one that started then, in another
    /// renderer.
    redirect_start: Option<u64>,
    cpu: Option<CpuRenderer>,
    #[cfg(feature = "gpu")]
    gpu: Option<rustomium_gfx::TextureRenderer>,
}

impl fmt::Debug for WebView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebView")
            .field("url", &self.url)
            .field("title", &self.title)
            .field("load_state", &self.load_state)
            .field("viewport", &self.viewport)
            .field("scroll", &self.scroll)
            .field("handlers", &self.handlers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn scheme_of(url: &str) -> String {
    url.split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// The built-in rule for navigations a page asks for (the host's policy
/// is consulted after it): web pages may go to web pages, `data:` and
/// `about:` URLs; `file:` pages to `file:` URLs; custom-scheme pages to
/// their own scheme. `javascript:` URLs never navigate.
fn builtin_allows(from: &str, to: &str) -> bool {
    let target = scheme_of(to);
    match target.as_str() {
        "http" | "https" | "data" | "about" => true,
        "file" => scheme_of(from) == "file",
        s if rustomium_net::is_custom_scheme(s) => scheme_of(from) == s,
        _ => false,
    }
}

fn same_document(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.split('#').next().unwrap_or(s).to_owned();
    b.contains('#') && strip(a) == strip(b)
}

fn same_origin(a: &str, b: &str) -> bool {
    match (rustomium_url::Url::parse(a), rustomium_url::Url::parse(b)) {
        (Ok(a), Ok(b)) => crate::bridge::origin_key(&a) == crate::bridge::origin_key(&b),
        _ => false,
    }
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn finite(v: f32) -> bool {
    v.is_finite()
}

impl WebView {
    /// Creates a web view with its own [`WebContext`] (network service and
    /// cookie jar). Nothing is loaded until [`WebView::load_url`] or
    /// [`WebView::load_html`].
    pub fn new(options: WebViewOptions) -> Result<WebView, WebViewError> {
        let context = WebContext::new(WebContextOptions {
            user_agent: options.user_agent.clone(),
            ..WebContextOptions::default()
        })?;
        Ok(WebView::with_context(&context, options))
    }

    /// Creates a web view that shares `context` (cookies, connection pool,
    /// custom schemes) with other views. `options.user_agent` is ignored:
    /// the context has its own.
    pub fn with_context(context: &WebContext, options: WebViewOptions) -> WebView {
        let (replies_tx, replies_rx) = mpsc::channel();
        let viewport = Viewport {
            width: options.size.0,
            height: options.size.1,
            scale: options.device_pixel_ratio,
            dark: options.color_scheme == ColorScheme::Dark,
        }
        .sanitized();
        WebView {
            context: context.clone(),
            options,
            renderer: None,
            epoch: 0,
            viewport,
            screen: None,
            history: History::default(),
            pending: None,
            next_nav: 1,
            url: String::new(),
            title: String::new(),
            load_state: LoadState::Idle,
            current_from_html: false,
            frame: None,
            scroll: (0.0, 0.0),
            sent_scroll: (0.0, 0.0),
            scrollers: CompositorScrollers::new(),
            key_scroller: None,
            clock: Instant::now(),
            reset_scroll_for: None,
            restore_scroll: None,
            takes_keys: false,
            focused: true,
            press: None,
            events: VecDeque::new(),
            handlers: HashMap::new(),
            access: BridgeAccess::default(),
            policy: None,
            evals: HashMap::new(),
            next_eval: 1,
            replies_tx,
            replies_rx,
            next: None,
            request: None,
            redirect_swaps: 0,
            nav_started: 0,
            redirect_start: None,
            cpu: None,
            #[cfg(feature = "gpu")]
            gpu: None,
        }
    }

    /// The context this view uses.
    pub fn context(&self) -> &WebContext {
        &self.context
    }

    /// Serves URLs of `scheme` with `handler` (shorthand for
    /// [`WebContext::register_scheme`] on this view's context).
    pub fn register_scheme<F>(&self, scheme: &str, handler: F) -> Result<(), WebViewError>
    where
        F: Fn(&crate::SchemeRequest) -> crate::SchemeResponse + Send + Sync + 'static,
    {
        self.context.register_scheme(scheme, handler)
    }

    // ------------------------------------------------------------ navigation

    /// Loads `url` (absolute: `https://`, `file:`, `data:`, `about:blank`
    /// or a registered custom scheme).
    pub fn load_url(&mut self, url: &str) -> Result<(), WebViewError> {
        let parsed =
            rustomium_url::Url::parse(url).map_err(|_| WebViewError::InvalidUrl(url.to_owned()))?;
        let scheme = parsed.scheme();
        if scheme == "javascript" {
            return Err(WebViewError::InvalidUrl(url.to_owned()));
        }
        if !cfg!(feature = "network") && matches!(scheme, "http" | "https") {
            return Err(WebViewError::NetworkDisabled);
        }
        let scroll = self.scroll.1;
        self.navigate(parsed.href(), None, NavAction::Push, scroll);
        Ok(())
    }

    /// Loads `html` as a document whose URL is `base_url` (default
    /// `about:blank`): relative URLs resolve against it and it is the
    /// document's origin, e.g. `app://bundle/` to load the rest of an app
    /// from a custom scheme. Documents loaded this way count as local
    /// content for the JS bridge ([`BridgeAccess::local_content`]).
    pub fn load_html(&mut self, html: &str, base_url: Option<&str>) -> Result<(), WebViewError> {
        let base = base_url.unwrap_or("about:blank");
        let parsed = rustomium_url::Url::parse(base)
            .map_err(|_| WebViewError::InvalidUrl(base.to_owned()))?;
        if html.len() > rustomium_renderer::protocol::MAX_HTML_LEN {
            return Err(WebViewError::TooLarge);
        }
        let scroll = self.scroll.1;
        self.navigate(parsed.href(), Some(html.into()), NavAction::Push, scroll);
        Ok(())
    }

    /// Reloads the current entry.
    pub fn reload(&mut self) {
        if let Some(e) = self.history.current().cloned() {
            let url = match e.html {
                Some(_) => e.url,
                None => e.url.split('#').next().unwrap_or(&e.url).to_owned(),
            };
            let scroll = self.scroll.1;
            self.navigate(url, e.html, NavAction::Reload, scroll);
        }
    }

    /// Stops loading.
    pub fn stop(&mut self) {
        self.send(ToRenderer::Stop);
    }

    /// Goes back one entry (if possible).
    pub fn go_back(&mut self) {
        self.go(-1);
    }

    /// Goes forward one entry (if possible).
    pub fn go_forward(&mut self) {
        self.go(1);
    }

    /// Whether there is an entry to go back to.
    pub fn can_go_back(&self) -> bool {
        self.history.offset(-1).is_some()
    }

    /// Whether there is an entry to go forward to.
    pub fn can_go_forward(&self) -> bool {
        self.history.offset(1).is_some()
    }

    fn go(&mut self, delta: i32) {
        if let Some(i) = self.history.offset(delta)
            && let Some(e) = self.history.get(i).cloned()
        {
            let scroll = self.scroll.1;
            self.navigate(e.url, e.html, NavAction::GoTo(i), scroll);
        }
    }

    /// The URL of the current document (empty before the first commit).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The current document's title (may be empty).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The load state of the current document.
    pub fn load_state(&self) -> LoadState {
        self.load_state
    }

    /// Installs the policy for navigations the page asks for (link
    /// clicks, `location` changes, form submissions). It runs on the host
    /// thread during [`WebView::poll_events`]; denied requests are
    /// reported as [`WebViewEvent::NavigationDenied`]. Host calls such as
    /// [`WebView::load_url`] are not checked. The built-in rules apply
    /// first: web pages can never navigate to `file:` URLs, custom schemes
    /// or `javascript:` URLs.
    pub fn set_navigation_policy<F>(&mut self, policy: F)
    where
        F: FnMut(&NavigationRequest) -> NavigationDecision + 'static,
    {
        self.policy = Some(Box::new(policy));
    }

    fn navigate(&mut self, url: String, html: Option<Arc<str>>, action: NavAction, scroll_y: f32) {
        self.redirect_swaps = 0;
        let started = self.redirect_start.take().unwrap_or_else(unix_us);
        self.nav_started = started;
        if let Some(e) = self.history.current_mut() {
            e.scroll_y = scroll_y;
        }
        let id = NavigationId(self.next_nav);
        self.next_nav += 1;
        self.restore_scroll = match action {
            NavAction::GoTo(i) => self.history.get(i).map(|e| e.scroll_y),
            NavAction::Reload => Some(scroll_y),
            NavAction::Push | NavAction::Replace => None,
        };
        self.pending = Some(Pending {
            id,
            action,
            url: url.clone(),
            html: html.clone(),
        });
        self.set_load_state(LoadState::Loading);
        let request = self.next.take();
        self.request.clone_from(&request);
        let by = request.as_deref().map(initiator_of).unwrap_or_default();
        let (post, guard) = request.map_or((None, None), |s| (s.post, s.guard));
        let msg = match (html, post) {
            (Some(html), _) => ToRenderer::LoadHtml {
                id,
                url: url.clone(),
                html: html.to_string(),
            },
            (None, Some(PostBody { body, content_type })) => ToRenderer::NavigatePost {
                id,
                url: url.clone(),
                body,
                content_type,
            },
            (None, None) => ToRenderer::Navigate {
                id,
                url: url.clone(),
            },
        };
        if let Some(r) = self.renderer_for(&url) {
            r.send(ToRenderer::NavigationInitiator(by.towards(&url)));
            r.send(ToRenderer::NavigationStart(started));
            if let Some(csp) = guard {
                r.send(ToRenderer::NavigationGuard { url, csp });
            }
            r.send(msg);
        }
    }

    /// The page starts the navigation that comes next.
    fn page_starts(&mut self, user: bool) {
        let by = Initiator::document(&self.url, user);
        self.next = Some(Box::new(Submission {
            origin: by.origin.unwrap_or_else(|| "null".into()),
            referrer: by.referrer,
            user,
            ..Submission::default()
        }));
    }

    fn renderer_options(&self) -> RendererOptions {
        RendererOptions {
            system_fonts: self.options.system_fonts,
            javascript: self.options.javascript,
            logging: false,
        }
    }

    /// The renderer for documents at `url`: the current one if it serves
    /// that site, else a new one locked to the site (as in the browser,
    /// so the network service enforces the same rules per site).
    fn renderer_for(&mut self, url: &str) -> Option<&RendererHandle> {
        let lock = SiteLock::for_url_str(url);
        if self
            .renderer
            .as_ref()
            .is_some_and(|r| r.site_lock() != Some(&lock))
        {
            self.retire_renderer("the page navigated to another site");
        }
        if self.renderer.is_none() {
            match rustomium_renderer::spawn_site_renderer(
                &ThreadLauncher::default(),
                &self.context.inner.net,
                lock,
                self.renderer_options(),
                self.options.waker.clone(),
            ) {
                Ok(r) => {
                    r.send(ToRenderer::Embedder(EmbedderSettings {
                        forward_console: self.options.forward_console,
                        host_bridge: self.options.bridge_global.clone(),
                        video_windows: false,
                        speech: false,
                        desktop: false,
                    }));
                    r.send(ToRenderer::Resize(self.viewport));
                    if let Some(screen) = self.screen {
                        r.send(ToRenderer::Screen(screen));
                    }
                    self.epoch += 1;
                    self.sent_scroll = (0.0, 0.0);
                    self.renderer = Some(r);
                }
                Err(e) => {
                    self.push(WebViewEvent::Console {
                        level: ConsoleLevel::Error,
                        message: format!("cannot start a renderer: {e}"),
                    });
                }
            }
        }
        self.renderer.as_ref()
    }

    /// Closes the web view, waiting (up to `grace`, then terminating it)
    /// for its renderer to exit: what the renderer writes at shutdown
    /// (`RUSTOMIUM_VERIFY_STYLE` totals, statistics) is written when this
    /// returns. Dropping the view shuts the renderer down in the
    /// background instead.
    pub fn close(mut self, grace: Duration) {
        if let Some(r) = self.renderer.take() {
            let _ = r.shutdown_within(grace);
        }
        self.retire_renderer("the web view was closed");
    }

    /// Shuts the renderer down in the background; pending script
    /// evaluations fail with `reason`.
    fn retire_renderer(&mut self, reason: &str) {
        if let Some(old) = self.renderer.take() {
            let _ = std::thread::Builder::new()
                .name("rustomium-webview-shutdown".into())
                .spawn(move || {
                    old.shutdown();
                });
        }
        for (_, r) in self.evals.drain() {
            r.resolve(Err(JsError::new(reason)));
        }
    }

    fn send(&self, msg: ToRenderer) {
        if let Some(r) = &self.renderer {
            r.send(msg);
        }
    }

    // ------------------------------------------------------------ events

    /// Processes everything the renderer reported since the last call
    /// (running host functions and the navigation policy on this thread)
    /// and returns the events. Never blocks. Call it after the
    /// [`Waker`](crate::Waker) fired, or regularly (e.g. once per frame).
    pub fn poll_events(&mut self) -> Vec<WebViewEvent> {
        self.pump(None);
        self.events.drain(..).collect()
    }

    /// Like [`WebView::poll_events`], but first waits up to `timeout` for
    /// something to happen.
    pub fn wait_events(&mut self, timeout: Duration) -> Vec<WebViewEvent> {
        self.pump(Some(timeout));
        self.events.drain(..).collect()
    }

    /// Pumps the view until the current navigation completed (load state
    /// [`LoadState::Complete`]) or `timeout` passed. Events stay queued for
    /// [`WebView::poll_events`].
    pub fn wait_until_loaded(&mut self, timeout: Duration) -> Result<(), WebViewError> {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump(None);
            if self.pending.is_none()
                && matches!(self.load_state, LoadState::Complete | LoadState::Idle)
            {
                return Ok(());
            }
            if self.renderer.is_none() {
                return Err(WebViewError::Crashed);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(WebViewError::Timeout);
            }
            self.pump(Some(left.min(Duration::from_millis(50))));
        }
    }

    fn push(&mut self, event: WebViewEvent) {
        if event == WebViewEvent::FrameReady && self.events.contains(&event) {
            return;
        }
        self.events.push_back(event);
    }

    fn set_load_state(&mut self, state: LoadState) {
        if self.load_state != state {
            self.load_state = state;
            self.push(WebViewEvent::LoadStateChanged(state));
        }
    }

    fn pump(&mut self, timeout: Option<Duration>) {
        self.drain_replies();
        let mut wait = timeout;
        if self.renderer.is_none()
            && let Some(t) = wait.take()
            && let Ok(reply) = self.replies_rx.recv_timeout(t)
        {
            self.reply(reply);
        }
        while let Some(r) = self.renderer.as_ref() {
            let next = match wait.take() {
                Some(t) => r.recv_timeout(t),
                None => r.try_recv(),
            };
            match next {
                Ok(Some(msg)) => self.message(msg),
                Ok(None) => break,
                Err(_) => {
                    self.retire_renderer("the renderer crashed");
                    self.pending = None;
                    self.set_load_state(LoadState::Complete);
                    self.push(WebViewEvent::Crashed);
                    break;
                }
            }
        }
        self.drain_replies();
        self.sync_scroll();
    }

    fn drain_replies(&mut self) {
        while let Ok(reply) = self.replies_rx.try_recv() {
            self.reply(reply);
        }
    }

    fn reply(&mut self, reply: Reply) {
        if reply.epoch == self.epoch {
            self.send_reply(reply.document, reply.id, reply.result);
        }
    }

    fn send_reply(&self, document: u64, id: u64, result: Result<Value, String>) {
        let result = match result {
            Ok(v) => {
                let json = v.to_string();
                if json.len() > rustomium_renderer::protocol::MAX_BRIDGE_PAYLOAD {
                    Err("the host function's result is too large".to_owned())
                } else {
                    Ok(json)
                }
            }
            Err(e) => Err(truncate(e, MAX_ERROR_LEN)),
        };
        self.send(ToRenderer::HostReply {
            document,
            id,
            result,
        });
    }

    fn message(&mut self, msg: FromRenderer) {
        match msg {
            FromRenderer::Committed { id, url, error, .. } => self.committed(id, url, error),
            FromRenderer::Title(title) => {
                if title != self.title {
                    self.title.clone_from(&title);
                    self.push(WebViewEvent::TitleChanged(title));
                }
            }
            FromRenderer::LoadState { id, state } => self.renderer_load_state(id, state),
            FromRenderer::WaitsForFrames { id } => {
                if self.pending.as_ref().is_none_or(|p| p.id == id) {
                    self.scroll_back();
                }
            }
            FromRenderer::Frame(_) => {}
            FromRenderer::FrameReady { .. } => {
                let Some(frame) = self.renderer.as_ref().and_then(|r| r.frames().take()) else {
                    return;
                };
                if self.reset_scroll_for == Some(frame.navigation) {
                    self.reset_scroll_for = None;
                    self.scroll = (0.0, 0.0);
                    self.sent_scroll = (0.0, 0.0);
                }
                self.scrollers
                    .update_tree(&frame.scrollers, frame.scroll_seq, 0.0);
                self.frame = Some(frame);
                self.clamp_scroll();
                self.push(WebViewEvent::FrameReady);
            }
            FromRenderer::ScrollTo { x, y } => self.scroll_to(x, y),
            FromRenderer::Hover(link) => self.push(WebViewEvent::HoveredLinkChanged(link)),
            FromRenderer::Cursor(c) => self.push(WebViewEvent::CursorChanged(c)),
            FromRenderer::TakesKeys(b) => self.takes_keys = b,
            FromRenderer::FocusScroller(id) => self.key_scroller = id,
            FromRenderer::OpenUrl { url, disposition } => match disposition {
                Disposition::CurrentTab => {
                    if self.page_navigation(&url, NavigationKind::Link) {
                        let scroll = self.scroll.1;
                        self.page_starts(true);
                        self.navigate(url, None, NavAction::Push, scroll);
                    }
                }
                Disposition::NewForegroundTab | Disposition::NewBackgroundTab => {
                    if builtin_allows(&self.url, &url) {
                        self.push(WebViewEvent::NewWindowRequested {
                            url,
                            foreground: disposition == Disposition::NewForegroundTab,
                        });
                    }
                }
            },
            FromRenderer::Navigate { url, replace } => {
                if self.page_navigation(&url, NavigationKind::Script) {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    let scroll = self.scroll.1;
                    self.page_starts(false);
                    self.navigate(url, None, action, scroll);
                }
            }
            // (A new window is the host's to open, and to fill: with a GET.)
            FromRenderer::Submit { url, new_tab, .. } if new_tab => {
                if builtin_allows(&self.url, &url) {
                    self.push(WebViewEvent::NewWindowRequested {
                        url,
                        foreground: true,
                    });
                }
            }
            FromRenderer::Submit {
                url,
                replace,
                submission,
                ..
            } => {
                if self.page_navigation(&url, NavigationKind::FormSubmission) {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    let scroll = self.scroll.1;
                    let lock = self.renderer.as_ref().and_then(RendererHandle::site_lock);
                    // (Whether the user had a part in it is not recorded.)
                    self.next = Some(Box::new(vouched(*submission, lock, false)));
                    self.navigate(url, None, action, scroll);
                }
            }
            FromRenderer::RedirectedAway {
                id,
                url,
                keeps_body,
            } => {
                let Some(action) = self.pending.as_ref().filter(|p| p.id == id).map(|p| p.action)
                else {
                    return;
                };
                self.next = self
                    .request
                    .as_ref()
                    .and_then(|s| s.redirected(keeps_body))
                    .map(Box::new);
                if self.next.is_none() {
                    self.pending = None;
                    self.set_load_state(LoadState::Complete);
                    return;
                }
                let (swaps, scroll) = (self.redirect_swaps, self.scroll.1);
                self.redirect_start = Some(self.nav_started);
                self.navigate(url, None, action, scroll);
                self.redirect_swaps = swaps;
            }
            FromRenderer::Reload => self.reload(),
            FromRenderer::HistoryGo(delta) => self.go(delta),
            FromRenderer::Traversed { url, delta, .. } => {
                if same_origin(&self.url, &url)
                    && let Some(i) = self.history.offset(delta)
                {
                    self.history.go_to(i, &url);
                    self.url.clone_from(&url);
                    self.push(WebViewEvent::UrlChanged(url));
                }
            }
            // A view's Back loads the entry; its documents do not get the
            // history of the previous ones.
            FromRenderer::TraverseFailed { .. } | FromRenderer::HistoryEntry(_) => {}
            // Nor does it ask before it leaves a page.
            FromRenderer::MayAskToStay(_)
            | FromRenderer::BeforeUnloadDone(_)
            | FromRenderer::Kept { .. } => {}
            FromRenderer::UrlChanged { url, replace } => {
                if !same_origin(&self.url, &url) {
                    return;
                }
                if replace {
                    if let Some(e) = self.history.current_mut() {
                        e.url.clone_from(&url);
                    }
                } else {
                    let html = self.history.current().and_then(|e| e.html.clone());
                    self.history.push(Entry {
                        url: url.clone(),
                        html,
                        scroll_y: 0.0,
                    });
                }
                self.url.clone_from(&url);
                self.push(WebViewEvent::UrlChanged(url));
            }
            FromRenderer::SetClipboard { text, html } => {
                self.push(WebViewEvent::ClipboardWrite { text, html });
            }
            // `navigator.clipboard.write()`: the text formats go to the
            // embedder (images and custom formats are not offered).
            FromRenderer::WriteClipboard(w) => {
                if w.text.is_some() || w.html.is_some() {
                    self.push(WebViewEvent::ClipboardWrite {
                        text: w.text.unwrap_or_default(),
                        html: w.html,
                    });
                }
            }
            // Reading the system clipboard is not offered to pages.
            FromRenderer::ReadClipboard { id } => {
                self.send(ToRenderer::ClipboardData { id, data: None });
            }
            FromRenderer::FindResult { matches, active } => {
                self.push(WebViewEvent::FindResult { matches, active });
            }
            // The PDF viewer's toolbar is the browser's; embedders show
            // the pages (and drive them by scrolling) without it.
            FromRenderer::PdfState { .. } => {}
            FromRenderer::HostInvoke {
                document,
                id,
                name,
                args,
                url,
            } => self.host_invoke(document, id, name, &args, &url),
            FromRenderer::HostMessage { data, url } => {
                if self.bridge_allowed(&url, self.current_from_html)
                    && let Ok(data) = serde_json::from_str(&data)
                {
                    self.push(WebViewEvent::Message { data, url });
                }
            }
            FromRenderer::EvalResult { id, result } => {
                if let Some(r) = self.evals.remove(&id) {
                    r.resolve(match result {
                        Ok(json) => serde_json::from_str(&json)
                            .map_err(|e| JsError::new(format!("invalid result: {e}"))),
                        Err(e) => Err(JsError::new(e)),
                    });
                }
            }
            // Embedders get no slow-script notice (their renderers use
            // the headless limits).
            FromRenderer::SlowScript { .. } => {}
            // Web views do not probe their renderer's liveness and have no
            // task manager.
            FromRenderer::Pong(_)
            | FromRenderer::TaskStats { .. }
            | FromRenderer::PrintPage { .. }
            | FromRenderer::PrintDone { .. } => {}
            // Downloads and the password manager are browser features; a
            // web view has neither (pages cannot save files or passwords).
            FromRenderer::Download { .. }
            | FromRenderer::LoginFormsFound { .. }
            | FromRenderer::LoginFieldFocused { .. }
            | FromRenderer::CredentialsSubmitted { .. }
            | FromRenderer::PopupBlocked { .. }
            | FromRenderer::AuthRequired { .. } => {}
            // File choosers, permission prompts, fullscreen and printing
            // are browser UI: a web view refuses them (file inputs stay
            // empty, permissions are denied).
            FromRenderer::PageRequest { id, request, .. } => {
                use rustomium_renderer::protocol::{PageReply, PageRequest, PipEvent};
                let reply = match request {
                    PageRequest::ChooseFiles { .. } => Some(PageReply::Files(Vec::new())),
                    PageRequest::Permission { .. } => Some(PageReply::Permission("denied".into())),
                    PageRequest::Fullscreen { .. } => Some(PageReply::Fullscreen(false)),
                    PageRequest::EyeDropper => Some(PageReply::EyeDropper(None)),
                    PageRequest::PictureInPicture(_) => Some(PageReply::PictureInPicture(
                        PipEvent::Refused,
                    )),
                    PageRequest::PointerLock { .. } => Some(PageReply::PointerLock(false)),
                    PageRequest::Print => Some(PageReply::Done),
                    PageRequest::Notification { .. } => None,
                    // The OS state the page may read, as in the browser.
                    PageRequest::KeyboardLayout => Some(PageReply::KeyboardLayout(
                        rustomium_renderer::system_info::keyboard_layout(),
                    )),
                    PageRequest::Battery => Some(PageReply::Battery(
                        rustomium_renderer::system_info::battery(),
                    )),
                    // No capture broker in a web view: no devices, and
                    // getUserMedia() is denied.
                    PageRequest::Media { .. } => Some(PageReply::Media(Err(
                        rustomium_media::capture::request::CaptureError::denied(),
                    ))),
                    PageRequest::Devices { .. } => Some(PageReply::Devices(Vec::new())),
                    // No share sheet in a web view: canceled.
                    PageRequest::Share { .. } => Some(PageReply::Shared(false)),
                    PageRequest::PickEntries(_) => Some(PageReply::Entries(Err((
                        "AbortError".into(),
                        "The user aborted a request.".into(),
                    )))),
                    PageRequest::FsWrite { .. } => Some(PageReply::Permission("denied".into())),
                    PageRequest::WebAuthn { op, .. } => Some(PageReply::no_authenticator(&op)),
                    // No OS media overlay in a web view.
                    PageRequest::StopCapture { .. }
                    | PageRequest::MediaSession(_)
                    | PageRequest::WakeLock { .. }
                    | PageRequest::Gamepads { .. }
                    | PageRequest::Geolocation { .. }
                    | PageRequest::PictureInPictureState(_)
                    | PageRequest::Speech(_)
                    | PageRequest::EyeDropperStop
                    | PageRequest::IdleWatch { .. }
                    | PageRequest::IdleStop { .. }
                    | PageRequest::GamepadEffect(_)
                    | PageRequest::WebAuthnCancel => None,
                };
                if let Some(reply) = reply
                    && id != 0
                {
                    self.send(ToRenderer::PageReply { id, reply });
                }
            }
            // A web view has no cross-process broker (its renderers never
            // connect to one).
            FromRenderer::Broker(_) => {}
            // Nor a media broker: media elements get no player and fail
            // like unsupported media (`MEDIA_ERR_SRC_NOT_SUPPORTED`).
            FromRenderer::Media(rustomium_media::MediaRequest::CreatePlayer { request }) => {
                self.send(ToRenderer::Media(
                    rustomium_media::MediaReply::PlayerRefused { request },
                ));
            }
            // Nor an audio service: audio contexts render silently.
            FromRenderer::Media(rustomium_media::MediaRequest::CreateAudioOutput {
                request,
                ..
            }) => {
                self.send(ToRenderer::Media(
                    rustomium_media::MediaReply::AudioOutputRefused { request },
                ));
            }
            FromRenderer::Media(_) => {}
            // No GL service in a web view yet: WebGL contexts are null.
            FromRenderer::WebGlConnect => {
                self.send(ToRenderer::WebGlLink(None));
            }
            // Embedders do not collect performance traces.
            FromRenderer::Trace(_) => {}
            // Nor do they run DevTools sessions.
            FromRenderer::DevTools(_) => {}
            // Nor show site icons.
            FromRenderer::Favicon(_) => {}
            // Out-of-process iframes are a browser feature: a view's
            // renderer keeps every frame in-process (it never gets a
            // frame setup), so it sends none of these.
            FromRenderer::CreateRemoteFrame { .. }
            | FromRenderer::NavigateWindow { .. }
            | FromRenderer::RemoteFrameDetached { .. }
            | FromRenderer::FrameMessage(_)
            | FromRenderer::WheelUnhandled { .. }
            // Embedders get no accessibility tree yet (never enabled).
            | FromRenderer::AxUpdate(_) => {}
            FromRenderer::Console { level, message } => {
                let level = match level.as_str() {
                    "error" => ConsoleLevel::Error,
                    "warn" => ConsoleLevel::Warn,
                    "info" => ConsoleLevel::Info,
                    _ => ConsoleLevel::Log,
                };
                self.push(WebViewEvent::Console { level, message });
            }
        }
    }

    fn committed(&mut self, id: NavigationId, url: String, error: bool) {
        let Some(p) = self.pending.clone() else {
            return;
        };
        if p.id != id {
            return;
        }
        // A redirect led to another site: load the final URL in a renderer
        // locked to that site (as the browser does).
        if !error
            && p.html.is_none()
            && self.redirect_swaps < 3
            && self
                .renderer
                .as_ref()
                .and_then(RendererHandle::site_lock)
                .is_some_and(|lock| *lock != SiteLock::for_url_str(&url))
        {
            self.pending = None;
            let swaps = self.redirect_swaps + 1;
            let scroll = self.scroll.1;
            self.redirect_start = Some(self.nav_started);
            self.next = self
                .request
                .as_ref()
                .and_then(|s| s.redirected(false))
                .map(Box::new);
            self.navigate(url, None, p.action, scroll);
            self.redirect_swaps = swaps;
            return;
        }
        self.request = None;
        let same_doc = p.html.is_none() && same_document(&self.url, &url);
        let entry = Entry {
            url: url.clone(),
            html: p.html.clone(),
            scroll_y: 0.0,
        };
        match p.action {
            NavAction::Push => self.history.push(entry),
            NavAction::GoTo(i) => self.history.go_to(i, &url),
            NavAction::Reload | NavAction::Replace => match self.history.current_mut() {
                Some(e) => *e = entry,
                None => self.history.push(entry),
            },
        }
        if !same_doc {
            self.reset_scroll_for = Some(id);
            self.title.clear();
            self.takes_keys = false;
            self.key_scroller = None;
        }
        self.current_from_html = p.html.is_some();
        self.url.clone_from(&url);
        self.push(WebViewEvent::UrlChanged(url.clone()));
        if error {
            self.push(WebViewEvent::LoadFailed { url });
        }
    }

    fn renderer_load_state(&mut self, id: NavigationId, state: RLoadState) {
        let current = self.pending.as_ref().is_some_and(|p| p.id == id)
            || self.reset_scroll_for == Some(id)
            || self.pending.is_none();
        if !current {
            return;
        }
        match state {
            RLoadState::Loading => self.set_load_state(LoadState::Loading),
            RLoadState::Interactive => self.set_load_state(LoadState::Interactive),
            RLoadState::Complete => {
                if self.pending.as_ref().is_some_and(|p| p.id == id) {
                    self.pending = None;
                }
                self.set_load_state(LoadState::Complete);
                self.scroll_back();
            }
            RLoadState::Settled => {}
        }
    }

    /// The page that is shown again scrolls to where it was.
    fn scroll_back(&mut self) {
        if let Some(y) = self.restore_scroll.take()
            && y > 0.0
        {
            self.scroll_to(0.0, y);
        }
    }

    /// Applies the built-in rules and the host's policy to a navigation
    /// the page asked for.
    fn page_navigation(&mut self, url: &str, kind: NavigationKind) -> bool {
        let request = NavigationRequest {
            url: url.to_owned(),
            from: self.url.clone(),
            kind,
        };
        let mut allowed = builtin_allows(&request.from, &request.url);
        if allowed && let Some(policy) = self.policy.as_mut() {
            allowed = catch_unwind(AssertUnwindSafe(|| policy(&request)))
                .is_ok_and(|d| d == NavigationDecision::Allow);
        }
        if !allowed {
            self.push(WebViewEvent::NavigationDenied { request });
        }
        allowed
    }

    // ------------------------------------------------------------ JS bridge

    /// Exposes a host function to page JavaScript as
    /// `window.rustomium.invoke(name, args)` (a `Promise`). `args` arrives
    /// as JSON; `Ok(value)` resolves the promise with it, `Err(message)`
    /// rejects it with an `Error`. The function runs on the host thread,
    /// during [`WebView::poll_events`].
    ///
    /// Only documents allowed by [`WebView::set_bridge_access`] can call it
    /// (by default: content the host loaded itself). **Treat `args` as
    /// untrusted input** and validate it.
    pub fn register_handler<F>(&mut self, name: &str, handler: F)
    where
        F: FnMut(Value) -> Result<Value, String> + 'static,
    {
        self.handlers
            .insert(name.to_owned(), Handler::Sync(Box::new(handler)));
    }

    /// Like [`WebView::register_handler`], for functions that answer later
    /// (e.g. after work on another thread) through the [`Responder`].
    pub fn register_async_handler<F>(&mut self, name: &str, handler: F)
    where
        F: FnMut(Value, Responder) + 'static,
    {
        self.handlers
            .insert(name.to_owned(), Handler::Async(Box::new(handler)));
    }

    /// Removes a host function.
    pub fn unregister_handler(&mut self, name: &str) {
        self.handlers.remove(name);
    }

    /// Sets which documents may use the JS bridge (host functions and
    /// messages in both directions).
    pub fn set_bridge_access(&mut self, access: BridgeAccess) {
        self.access = access;
    }

    /// Whether the document at `url` may use the bridge: the access rules,
    /// and the URL must belong to the site the renderer was started for
    /// (a renderer claiming another site's URL is not believed).
    fn bridge_allowed(&self, url: &str, from_html: bool) -> bool {
        let site_ok = self
            .renderer
            .as_ref()
            .and_then(RendererHandle::site_lock)
            .is_some_and(|lock| *lock == SiteLock::for_url_str(url));
        site_ok && self.access.allows(url, from_html)
    }

    fn host_invoke(&mut self, document: u64, id: u64, name: String, args: &str, url: &str) {
        let handler = if self.bridge_allowed(url, self.current_from_html) {
            self.handlers.remove(&name)
        } else {
            None
        };
        let Some(mut handler) = handler else {
            // The same answer whether the name exists or access is denied.
            self.send_reply(
                document,
                id,
                Err(format!("no host function \"{name}\" is available here")),
            );
            return;
        };
        let args: Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => {
                self.send_reply(document, id, Err(format!("invalid arguments: {e}")));
                self.handlers.entry(name).or_insert(handler);
                return;
            }
        };
        match &mut handler {
            Handler::Sync(f) => {
                let result = catch_unwind(AssertUnwindSafe(|| f(args)))
                    .unwrap_or_else(|_| Err("the host function panicked".into()));
                self.send_reply(document, id, result);
            }
            Handler::Async(f) => {
                let responder = Responder::new(
                    self.replies_tx.clone(),
                    self.epoch,
                    document,
                    id,
                    self.options.waker.clone(),
                );
                // A panic drops the responder, which rejects the promise.
                let _ = catch_unwind(AssertUnwindSafe(|| f(args, responder)));
            }
        }
        self.handlers.entry(name).or_insert(handler);
    }

    /// Sends `data` to the current page, where the bridge object fires a
    /// `message` event (`window.rustomium.onmessage = e => e.data`). Fails
    /// if the document may not use the bridge (so data meant for your own
    /// content never reaches a page the user navigated to).
    pub fn post_message(&mut self, data: &Value) -> Result<(), WebViewError> {
        let (url, from_html) = match &self.pending {
            Some(p) => (p.url.clone(), p.html.is_some()),
            None => (self.url.clone(), self.current_from_html),
        };
        if self.options.bridge_global.is_none() || !self.bridge_allowed(&url, from_html) {
            return Err(WebViewError::BridgeDenied);
        }
        let json = data.to_string();
        if json.len() > rustomium_renderer::protocol::MAX_BRIDGE_PAYLOAD {
            return Err(WebViewError::TooLarge);
        }
        self.send(ToRenderer::PostMessage { data: json });
        Ok(())
    }

    /// Evaluates `script` as a classic script in the current page's global
    /// scope (like the browser console). The handle resolves with the
    /// completion value as JSON (awaited first if it is a promise), or a
    /// [`JsError`]. Values JSON cannot represent become `null`.
    ///
    /// Needs JavaScript and the bridge ([`WebViewOptions::bridge_global`]).
    /// Pages can see their own evaluations' side effects, so results from a
    /// page you do not control are as untrusted as the page.
    pub fn evaluate_js(&mut self, script: &str) -> EvalHandle {
        let (handle, resolver) = EvalHandle::pair();
        if !self.options.javascript {
            resolver.resolve(Err(JsError::new("JavaScript is disabled")));
        } else if self.options.bridge_global.is_none() {
            resolver.resolve(Err(JsError::new("the JS bridge is disabled")));
        } else if self.renderer.is_none() {
            resolver.resolve(Err(JsError::new("no page is loaded")));
        } else if script.len() > rustomium_renderer::protocol::MAX_BRIDGE_PAYLOAD {
            resolver.resolve(Err(JsError::new("the script is too large")));
        } else {
            let id = self.next_eval;
            self.next_eval += 1;
            self.evals.insert(id, resolver);
            self.send(ToRenderer::EvaluateJs {
                id,
                script: script.to_owned(),
            });
        }
        handle
    }

    /// [`WebView::evaluate_js`], pumping the view until the result arrives
    /// or `timeout` passes.
    pub fn evaluate_js_blocking(
        &mut self,
        script: &str,
        timeout: Duration,
    ) -> Result<Value, JsError> {
        let handle = self.evaluate_js(script);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(r) = handle.try_result() {
                return r;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(JsError::new("timed out"));
            }
            self.pump(Some(left.min(Duration::from_millis(50))));
        }
    }

    // ------------------------------------------------------------ size

    /// Resizes the viewport (CSS px).
    pub fn resize(&mut self, width: f32, height: f32) {
        self.set_viewport(Viewport {
            width,
            height,
            ..self.viewport
        });
    }

    /// Sets the device pixel ratio (window scale factor).
    pub fn set_device_pixel_ratio(&mut self, ratio: f32) {
        self.set_viewport(Viewport {
            scale: ratio,
            ..self.viewport
        });
    }

    /// Sets the screen the view is shown on and the window around it
    /// (`window.screen`, `outerWidth`, `screenX`, …; CSS px). `None`, the
    /// default: the view's size stands in for both.
    pub fn set_screen(&mut self, screen: Option<ScreenInfo>) {
        let screen = screen.map(ScreenInfo::sanitized);
        if screen != self.screen {
            self.screen = screen;
            let info = screen.unwrap_or_else(|| ScreenInfo::of_viewport(self.viewport));
            self.send(ToRenderer::Screen(info));
        }
    }

    /// Sets the preferred colour scheme (`prefers-color-scheme`).
    pub fn set_color_scheme(&mut self, scheme: ColorScheme) {
        self.set_viewport(Viewport {
            dark: scheme == ColorScheme::Dark,
            ..self.viewport
        });
    }

    fn set_viewport(&mut self, viewport: Viewport) {
        let viewport = viewport.sanitized();
        if viewport != self.viewport {
            self.viewport = viewport;
            self.send(ToRenderer::Resize(viewport));
            if self.screen.is_none() {
                self.send(ToRenderer::Screen(ScreenInfo::of_viewport(viewport)));
            }
            self.clamp_scroll();
            self.sync_scroll();
        }
    }

    /// The viewport size (CSS px).
    pub fn size(&self) -> (f32, f32) {
        (self.viewport.width, self.viewport.height)
    }

    /// The device pixel ratio.
    pub fn device_pixel_ratio(&self) -> f32 {
        self.viewport.scale
    }

    // ------------------------------------------------------------ scrolling

    /// The scroll offset (CSS px).
    pub fn scroll_offset(&self) -> (f32, f32) {
        self.scroll
    }

    /// Scrolls the document to `(x, y)` (clamped to the scrollable area).
    pub fn scroll_to(&mut self, x: f32, y: f32) {
        if !finite(x) || !finite(y) {
            return;
        }
        self.scroll = (x, y);
        self.clamp_scroll();
        self.sync_scroll();
    }

    /// Scrolls the document by `(dx, dy)` (positive `dy` scrolls down).
    pub fn scroll_by(&mut self, dx: f32, dy: f32) {
        self.scroll_to(self.scroll.0 + dx, self.scroll.1 + dy);
    }

    fn clamp_scroll(&mut self) {
        let (dw, dh) = self
            .frame
            .as_ref()
            .map_or((0.0, 0.0), |f| (f.document_width, f.document_height));
        let max_x = (dw - self.viewport.width).max(0.0);
        let max_y = (dh - self.viewport.height).max(0.0);
        self.scroll = (
            self.scroll.0.clamp(0.0, max_x),
            self.scroll.1.clamp(0.0, max_y),
        );
    }

    /// Tells the renderer (and the host) about a changed scroll offset.
    fn sync_scroll(&mut self) {
        if self.scroll != self.sent_scroll {
            self.sent_scroll = self.scroll;
            self.send(ToRenderer::Scroll {
                x: self.scroll.0,
                y: self.scroll.1,
            });
            self.push(WebViewEvent::FrameReady);
        }
    }

    fn document_point(&self, x: f32, y: f32) -> (f32, f32) {
        (x + self.scroll.0, y + self.scroll.1)
    }

    // ------------------------------------------------------------ input

    /// The pointer moved to `(x, y)` (CSS px relative to the view's
    /// top-left corner).
    pub fn mouse_move(&mut self, x: f32, y: f32) {
        if finite(x) && finite(y) {
            self.send(ToRenderer::PointerMove(Some(self.document_point(x, y))));
        }
    }

    /// The pointer left the view.
    pub fn mouse_leave(&mut self) {
        self.send(ToRenderer::PointerMove(None));
    }

    /// A mouse button went down at `(x, y)`.
    pub fn mouse_down(&mut self, x: f32, y: f32, button: MouseButton, modifiers: Modifiers) {
        if !finite(x) || !finite(y) {
            return;
        }
        self.focused = true;
        self.press = Some((x, y, button));
        let (dx, dy) = self.document_point(x, y);
        self.key_scroller = self.scroller_at(dx, dy);
        self.send(ToRenderer::MouseButton {
            down: true,
            x: dx,
            y: dy,
            button,
            modifiers,
        });
    }

    /// A mouse button went up at `(x, y)`. A press and release close to
    /// each other make a click (links, buttons, focus).
    pub fn mouse_up(&mut self, x: f32, y: f32, button: MouseButton, modifiers: Modifiers) {
        if !finite(x) || !finite(y) {
            return;
        }
        let (dx, dy) = self.document_point(x, y);
        self.send(ToRenderer::MouseButton {
            down: false,
            x: dx,
            y: dy,
            button,
            modifiers,
        });
        if let Some((px, py, b)) = self.press.take()
            && b == button
            && (px - x).abs() <= 5.0
            && (py - y).abs() <= 5.0
        {
            self.send(ToRenderer::Click {
                x: dx,
                y: dy,
                button,
                modifiers,
            });
        }
    }

    /// Wheel or touchpad scrolling at `(x, y)` by `(dx, dy)` CSS px
    /// (positive `dy` scrolls down; winit's `LineDelta` has the opposite
    /// sign). Scrolls the document, or a scrollable frame under the
    /// pointer.
    pub fn mouse_wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32, modifiers: Modifiers) {
        if ![x, y, dx, dy].into_iter().all(finite) {
            return;
        }
        let (px, py) = self.document_point(x, y);
        let at = rustomium_gfx::Point::new(px, py);
        // Over a scrollable frame the renderer scrolls it; over the page's
        // `overflow` scrollers the view does (or leaves it to the renderer
        // where it must), like the document.
        let outcome = match &self.frame {
            Some(f) if f.scroll_regions.iter().any(|r: &Rect| r.contains(at)) => {
                WheelOutcome::MainThread
            }
            Some(f) if !self.scrollers.is_empty() => {
                let chain = rustomium_gfx::scroller_chain_at(
                    &f.list,
                    at,
                    rustomium_gfx::Vec2::new(self.scroll.0, self.scroll.1),
                    &self.scrollers.offsets(0.0),
                );
                let now = self.clock.elapsed().as_secs_f64();
                self.scrollers.wheel(&chain, dx, dy, now, false)
            }
            _ => WheelOutcome::Document,
        };
        self.send(ToRenderer::Wheel {
            x: px,
            y: py,
            dx,
            dy,
            modifiers,
            browser_scrolled: outcome != WheelOutcome::MainThread,
        });
        match outcome {
            WheelOutcome::Document => self.scroll_by(dx, dy),
            WheelOutcome::Scrolled(_) => {
                if let Some((seq, offsets)) = self.scrollers.take_updates(0.0) {
                    self.send(ToRenderer::ScrollElements {
                        seq,
                        offsets: offsets.iter().map(|(id, v)| (*id, v.x, v.y)).collect(),
                    });
                }
                self.push(WebViewEvent::FrameReady);
            }
            WheelOutcome::Contained | WheelOutcome::MainThread => {}
        }
    }

    /// The view got the keyboard focus (the default).
    pub fn focus(&mut self) {
        self.focused = true;
    }

    /// The view lost the keyboard focus: key events are ignored until
    /// [`WebView::focus`] or a click.
    pub fn blur(&mut self) {
        self.focused = false;
        self.press = None;
    }

    /// A key was pressed. Without a focused form control, arrow keys,
    /// Page Up/Down, Space, Home and End scroll the document.
    pub fn key_down(&mut self, event: KeyboardEvent) {
        if !self.focused {
            return;
        }
        let m = event.modifiers;
        if !self.takes_keys
            && !(m.ctrl || m.alt || m.meta || m.command)
            && !self.key_scroll_scroller(&event)
        {
            let page = self.viewport.height * 0.875;
            let (x, y) = self.scroll;
            match event.key.as_str() {
                "ArrowDown" => self.scroll_by(0.0, ARROW_SCROLL),
                "ArrowUp" => self.scroll_by(0.0, -ARROW_SCROLL),
                "ArrowRight" => self.scroll_by(ARROW_SCROLL, 0.0),
                "ArrowLeft" => self.scroll_by(-ARROW_SCROLL, 0.0),
                "PageDown" => self.scroll_by(0.0, page),
                "PageUp" => self.scroll_by(0.0, -page),
                " " if m.shift => self.scroll_by(0.0, -page),
                " " => self.scroll_by(0.0, page),
                "Home" => self.scroll_to(x, 0.0),
                "End" => self.scroll_to(x, f32::MAX),
                _ => {}
            }
            let _ = y;
        }
        self.key(true, event);
    }

    /// The innermost `overflow` scroller at document point `(x, y)`.
    fn scroller_at(&self, x: f32, y: f32) -> Option<u64> {
        let f = self.frame.as_ref()?;
        if self.scrollers.is_empty() {
            return None;
        }
        let chain = rustomium_gfx::scroller_chain_at(
            &f.list,
            rustomium_gfx::Point::new(x, y),
            rustomium_gfx::Vec2::new(self.scroll.0, self.scroll.1),
            &self.scrollers.offsets(0.0),
        );
        chain
            .last()
            .copied()
            .filter(|&id| id != rustomium_gfx::scroll::FOREIGN_SCROLLER)
    }

    /// Scrolling keys for the key scroller (the focused element's or the
    /// one last pressed in, chaining to the enclosing ones): whether one
    /// took the key (if not, the document scrolls).
    fn key_scroll_scroller(&mut self, event: &KeyboardEvent) -> bool {
        use rustomium_gfx::KeyScroll;
        let k = match event.key.as_str() {
            "ArrowDown" => KeyScroll::Line(0.0, 1.0),
            "ArrowUp" => KeyScroll::Line(0.0, -1.0),
            "ArrowRight" => KeyScroll::Line(1.0, 0.0),
            "ArrowLeft" => KeyScroll::Line(-1.0, 0.0),
            "PageDown" => KeyScroll::Page(1.0),
            "PageUp" => KeyScroll::Page(-1.0),
            " " if event.modifiers.shift => KeyScroll::Page(-1.0),
            " " => KeyScroll::Page(1.0),
            "Home" => KeyScroll::Start,
            "End" => KeyScroll::End,
            _ => return false,
        };
        let Some(id) = self.key_scroller else {
            return false;
        };
        let chain = self.scrollers.chain_of(id);
        match self.scrollers.key(&chain, k, 0.0, false) {
            WheelOutcome::Scrolled(_) => {
                if let Some((seq, offsets)) = self.scrollers.take_updates(0.0) {
                    self.send(ToRenderer::ScrollElements {
                        seq,
                        offsets: offsets.iter().map(|(id, v)| (*id, v.x, v.y)).collect(),
                    });
                }
                self.push(WebViewEvent::FrameReady);
                true
            }
            WheelOutcome::Contained => true,
            WheelOutcome::Document | WheelOutcome::MainThread => false,
        }
    }

    /// A key was released.
    pub fn key_up(&mut self, event: KeyboardEvent) {
        if self.focused {
            self.key(false, event);
        }
    }

    fn key(&mut self, down: bool, event: KeyboardEvent) {
        let short = |s: String| -> String { s.chars().take(16).collect() };
        self.send(ToRenderer::Key {
            down,
            key: short(event.key),
            code: short(event.code),
            text: event.text.map(|t| truncate(t, 256)),
            modifiers: event.modifiers,
            repeat: event.repeat,
        });
    }

    /// Text committed by an input method (IME) or a virtual keyboard.
    pub fn text_input(&mut self, text: &str) {
        if !self.focused || text.is_empty() {
            return;
        }
        self.send(ToRenderer::Key {
            down: true,
            key: "Process".into(),
            code: String::new(),
            text: Some(truncate(text.to_owned(), 256)),
            modifiers: Modifiers::default(),
            repeat: false,
        });
    }

    /// Copies the selection (reported as [`WebViewEvent::ClipboardWrite`]).
    pub fn copy(&mut self) {
        self.send(ToRenderer::Edit(EditCommand::Copy));
    }

    /// Cuts the selection from editable content.
    pub fn cut(&mut self) {
        self.send(ToRenderer::Edit(EditCommand::Cut));
    }

    /// Pastes `text` into the focused editable content (`paste` event first).
    pub fn paste(&mut self, text: &str) {
        self.send(ToRenderer::Edit(EditCommand::Paste {
            text: truncate(
                text.to_owned(),
                rustomium_renderer::protocol::MAX_CLIPBOARD_LEN,
            ),
            html: None,
            png: None,
        }));
    }

    /// Selects everything.
    pub fn select_all(&mut self) {
        self.send(ToRenderer::Edit(EditCommand::SelectAll));
    }

    /// Finds `query` in the page and highlights the matches; repeated calls
    /// with the same query move to the next (`forward`) or previous match.
    /// Results come as [`WebViewEvent::FindResult`].
    pub fn find(&mut self, query: &str, forward: bool) {
        let query = truncate(query.to_owned(), rustomium_renderer::protocol::MAX_FIND_LEN);
        self.send(ToRenderer::Find {
            query,
            forward,
            next: true,
        });
    }

    /// Removes find-in-page highlights.
    pub fn stop_find(&mut self) {
        self.send(ToRenderer::StopFind);
    }

    // ------------------------------------------------------------ frames

    /// Whether a frame was rendered for the current document.
    pub fn has_frame(&self) -> bool {
        self.frame.is_some()
    }

    /// The latest frame as a display list (for hosts that rasterize or
    /// compose themselves), or `None` before the first frame.
    pub fn frame(&self) -> Option<FrameView> {
        let f = self.frame.as_ref()?;
        Some(FrameView {
            list: f.list.clone(),
            background: f.background,
            document_size: (f.document_width, f.document_height),
            scroll: self.scroll,
            scrollers: Arc::new(self.scrollers.offsets(0.0)),
            viewport: (self.viewport.width, self.viewport.height),
            device_pixel_ratio: self.viewport.scale,
        })
    }

    /// The viewport's size in device pixels (`size × device_pixel_ratio`).
    pub fn pixel_size(&self) -> (u32, u32) {
        let px = |v: f32| ((v * self.viewport.scale).round() as u32).clamp(1, MAX_PIXELS);
        (px(self.viewport.width), px(self.viewport.height))
    }

    /// The current picture: the scrolled frame as a display list in
    /// viewport coordinates, and its background.
    fn composed(&self) -> (DisplayList, Color) {
        let mut list = DisplayList::new();
        let Some(frame) = self.frame.as_ref() else {
            return (list, Color::WHITE);
        };
        list.push_transform(Affine::translate(-self.scroll.0, -self.scroll.1));
        list.push_scroller_offsets(Arc::new(self.scrollers.offsets(0.0)));
        list.push_list(frame.list.clone());
        list.pop();
        list.pop();
        (list, frame.background)
    }

    /// Renders the visible part of the page on the CPU into an RGBA image
    /// of [`WebView::pixel_size`] (white before the first frame).
    pub fn render_to_pixels(&mut self) -> RgbaImage {
        let (w, h) = self.pixel_size();
        let (list, background) = self.composed();
        let scale = self.viewport.scale;
        self.cpu
            .get_or_insert_with(CpuRenderer::new)
            .render(&list, w, h, scale, background)
    }

    /// Renders the whole document (up to `max_height` CSS px tall) on the
    /// CPU, e.g. for full-page screenshots.
    pub fn render_document_to_pixels(&mut self, max_height: f32) -> RgbaImage {
        let height = self.frame.as_ref().map_or(self.viewport.height, |f| {
            f.document_height
                .clamp(self.viewport.height, max_height.max(self.viewport.height))
        });
        let scale = self.viewport.scale;
        let w = ((self.viewport.width * scale).round() as u32).clamp(1, MAX_PIXELS);
        let h = ((height * scale).round() as u32).clamp(1, MAX_PIXELS);
        let mut list = DisplayList::new();
        let background = match &self.frame {
            Some(f) => {
                list.push_list(f.list.clone());
                f.background
            }
            None => Color::WHITE,
        };
        self.cpu
            .get_or_insert_with(CpuRenderer::new)
            .render(&list, w, h, scale, background)
    }

    /// Renders the visible part of the page with Vello into `texture`, a
    /// texture of the host's `wgpu` device (use the [`wgpu`](crate::wgpu)
    /// version re-exported by this crate). The page is drawn at
    /// [`WebView::device_pixel_ratio`] from the texture's top-left corner;
    /// size the texture to [`WebView::pixel_size`].
    ///
    /// Formats: `Rgba8Unorm` with `STORAGE_BINDING` usage is written
    /// directly; other non-sRGB formats with `RENDER_ATTACHMENT` usage
    /// (e.g. a `Bgra8Unorm` surface texture) through an intermediate
    /// texture and a blit. The submission happens on `queue`; the host
    /// presents. The first call compiles Vello's shaders for the device.
    #[cfg(feature = "gpu")]
    pub fn render_to_texture(
        &mut self,
        device: &rustomium_gfx::wgpu::Device,
        queue: &rustomium_gfx::wgpu::Queue,
        texture: &rustomium_gfx::wgpu::Texture,
    ) -> Result<(), WebViewError> {
        if self.gpu.as_ref().is_none_or(|g| g.device() != device) {
            self.gpu = Some(
                rustomium_gfx::TextureRenderer::new(device)
                    .map_err(|e| WebViewError::Gpu(e.to_string()))?,
            );
        }
        let (list, background) = self.composed();
        let scale = self.viewport.scale;
        let Some(gpu) = self.gpu.as_mut() else {
            return Err(WebViewError::Gpu("no texture renderer".into()));
        };
        gpu.render(device, queue, &list, scale, background, texture)
            .map_err(|e| WebViewError::Gpu(e.to_string()))
    }
}

impl Drop for WebView {
    fn drop(&mut self) {
        self.retire_renderer("the web view was dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_navigation_rules() {
        assert!(builtin_allows("https://a.test/", "https://b.test/"));
        assert!(builtin_allows("app://x/", "https://b.test/"));
        assert!(!builtin_allows("https://a.test/", "file:///etc/passwd"));
        assert!(!builtin_allows("https://a.test/", "app://bundle/"));
        assert!(builtin_allows("app://bundle/a", "app://bundle/b"));
        assert!(!builtin_allows("other://x/", "app://bundle/b"));
        assert!(!builtin_allows("app://x/", "javascript:alert(1)"));
        assert!(builtin_allows("file:///a.html", "file:///b.html"));
    }

    #[test]
    fn origins_and_documents() {
        assert!(same_origin("app://bundle/a", "app://bundle/b?c"));
        assert!(!same_origin("app://bundle/a", "app://other/a"));
        assert!(same_document("https://a.test/x", "https://a.test/x#y"));
        assert!(!same_document("https://a.test/x", "https://a.test/y#y"));
    }
}
