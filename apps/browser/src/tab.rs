//! Browser-side state of one tab: its renderer, session history and the
//! navigation in flight.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustomium_base::load_timing::unix_us;
use rustomium_net::{Initiator, NetClient, SiteLock};
use rustomium_renderer::{
    ClickModifiers, Disposition, Frame, FromRenderer, LoadState, MouseButton, NavigationId,
    PageCursor, RendererHandle, RendererOptions, ScreenInfo, ToRenderer, Viewport, Waker,
};

use rustomium_renderer::protocol::{DevToolsOut, EditCommand, EmbedderSettings, HistoryStep};

use crate::history::History;
use crate::partition::Partition;

mod frames;
mod kept;
mod leaving;
mod printing;
mod request;

pub(crate) use frames::tracing as oopif_tracing;
pub(crate) use printing::{PrintPage, Printed};
pub(crate) use request::Request;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod metadata_tests;
#[cfg(test)]
mod oopif_tests;
#[cfg(test)]
mod submission_tests;

/// What a navigation does to the session history when it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavAction {
    /// A new entry (typed URL, link).
    Push,
    /// Back/forward to this entry.
    GoTo(usize),
    /// Reload of the current entry.
    Reload,
    /// Replaces the current entry (`location.replace`).
    Replace,
}

/// Something the window must reflect after [`Tab::poll`].
#[derive(Debug)]
pub(crate) enum TabUpdate {
    /// An accessibility tree update of the main frame (`frame: None`) or
    /// of an out-of-process frame (its window id); already validated as a
    /// message (`docs/design-accessibility.md`).
    Accessibility {
        /// The frame.
        frame: Option<u64>,
        /// The update.
        update: Box<rustomium_accessibility::AxTreeUpdate>,
    },
    /// A message of the developer tools page this tab shows (tabs made
    /// with [`Tab::set_devtools_frontend`] only; see
    /// `crate::devtools::frontend`).
    DevTools(String),
    /// The page asks that the user confirms leaving it (answered with
    /// [`Tab::user_answered`]); `closing`: because the tab closes.
    ConfirmLeaving {
        /// The tab closes (else: a navigation).
        closing: bool,
    },
    /// The tab may close ([`Tab::ask_to_close`]).
    Closable,
    /// Whether the page has to be asked before the tab closes changed.
    AsksBeforeClosing(bool),
    /// The committed URL changed.
    Url(String),
    /// The title changed (already falls back to the URL).
    Title(String),
    /// The page's icon changed (`None`: none yet for the new page).
    Favicon(Option<rustomium_ui::Favicon>),
    /// Loading started or stopped.
    Loading(bool),
    /// A new frame.
    Frame(Arc<Frame>),
    /// Scroll to this offset (fragment, restored position, new document).
    ScrollTo(f32, f32),
    /// Scroll the page by this much (wheel input an out-of-process iframe
    /// at its scroll end did not use: scroll chaining).
    ScrollBy(f32, f32),
    /// The hovered link changed.
    Hover(Option<String>),
    /// A page script has been running for long (`true`; show the "page is
    /// slow" notice) or finished (`false`).
    SlowScript(bool),
    /// A print layout asked with [`Tab::print_layout`] is done.
    Printed(Box<Printed>),
    /// The renderer stopped answering liveness probes (`true`: show the
    /// "page is not responding" notice; Stop then terminates it), or it
    /// answers again (`false`).
    Unresponsive(bool),
    /// The page cursor changed.
    Cursor(PageCursor),
    /// The focused page element uses the arrow keys and Space.
    TakesKeys(bool),
    /// The focused element's `overflow` scroller (`None`: the document),
    /// which scrolling keys scroll.
    FocusScroller(Option<u64>),
    /// The page asked to open a URL.
    Open(String, Disposition, Option<Box<Request>>),
    /// The page navigated itself (`location`): URL and whether the
    /// current entry is replaced.
    Navigate(String, bool, Option<Box<Request>>),
    /// The page asked for a reload.
    Reload,
    /// The page asked to traverse the history by this delta.
    HistoryGo(i32),
    /// The renderer crashed (or ran out of memory).
    Crashed { out_of_memory: bool },
    /// Find-in-page results: matches, 1-based current match.
    FindResult(u32, u32),
    /// The PDF viewer's state (`None`: the tab no longer shows a PDF).
    PdfState(Option<rustomium_ui::PdfState>),
    /// The page copied text (and HTML) to the clipboard.
    SetClipboard(String, Option<String>),
    /// The page wrote formats with `navigator.clipboard.write()`.
    WriteClipboard(rustomium_renderer::protocol::ClipboardWrite),
    /// The page asked to read the clipboard (request id).
    ReadClipboard(u64),
    /// The page asked for a download (already checked: HTTP(S) or `data:`,
    /// rate-limited); the referrer is the tab's committed page.
    Download {
        /// The URL.
        url: String,
        /// The `download` attribute.
        suggested_name: Option<String>,
        /// The page it came from.
        referrer: Option<String>,
    },
    /// A password manager report from the renderer (checked against the
    /// renderer's site lock by `passwords.rs`).
    Login(LoginEvent),
    /// The page needs the browser (file chooser, permission prompt,
    /// fullscreen, printing, a notification): request id (0: no answer
    /// expected), the request, and the page's committed URL as the tab
    /// knows it (not what the renderer claims).
    PageRequest(u64, rustomium_renderer::protocol::PageRequest, String),
    /// The popup blocker stopped the page from opening this URL.
    PopupBlocked(String),
    /// The top-level navigation to this URL got a `401` with this
    /// `WWW-Authenticate` challenge.
    AuthRequired(String, String),
}

/// A password manager report (see `FromRenderer::LoginFormsFound` and
/// friends).
#[derive(Debug)]
pub(crate) enum LoginEvent {
    /// A visible sign-in form in the document at `url`.
    FormsFound(String),
    /// A sign-in field got (or lost) the focus.
    FieldFocused(String, Option<rustomium_renderer::protocol::LoginField>),
    /// Credentials were submitted: URL, username, password.
    Submitted(String, String, String),
}

/// The global of the host bridge in developer tools pages
/// (`window.rustomium`, as `rustomium-webview` names it by default).
const DEVTOOLS_BRIDGE: &str = "rustomium";

/// How often the renderer's event loop is probed ([`ToRenderer::Ping`]).
const PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// A renderer that has not answered a probe for this long is unresponsive.
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(5);
/// A slow script that Stop did not end within this time leaves its
/// renderer unresponsive (a stuck native call, a layout loop).
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long Back and Forward count from the entry a document was sent to
/// but has not reported yet (pressed twice in a row).
const TRAVERSE_GRACE: Duration = Duration::from_secs(1);

/// Liveness probing of a tab's renderer. The browser never blocks on a
/// renderer, but a renderer whose event loop is stuck (a script loop the
/// script watchdog cannot end, a style or layout loop, a deadlock) would
/// otherwise leave its tab frozen with no way out but closing it.
#[derive(Debug, Default)]
struct Probe {
    /// The last probe number sent.
    seq: u64,
    /// When the unanswered probe was sent.
    sent: Option<Instant>,
    /// When the next probe is due.
    next: Option<Instant>,
    /// The renderer reported a slow script (it has its own notice).
    slow_script: bool,
    /// When Stop was sent to a renderer running a slow script or not
    /// answering probes (cleared once it is back).
    stop_sent: Option<Instant>,
    /// When the renderer last sent anything (a busy renderer that still
    /// reports progress is not stuck).
    heard: Option<Instant>,
    /// The unresponsive notice is shown.
    shown: bool,
}

impl Probe {
    /// Whether the renderer has neither answered the probe nor sent
    /// anything for [`UNRESPONSIVE_AFTER`].
    fn silent(&self, now: Instant) -> bool {
        let long = |t: Instant| now.saturating_duration_since(t) >= UNRESPONSIVE_AFTER;
        self.sent.is_some_and(long) && self.heard.is_none_or(long)
    }

    /// Whether the renderer counts as unresponsive at `now`.
    fn unresponsive(&self, now: Instant) -> bool {
        // A Stop sent meanwhile gets [`STOP_GRACE`] to end the busy task
        // (a slow script has its own notice, whose Stop normally ends it).
        let stopping = self
            .stop_sent
            .is_some_and(|t| now.saturating_duration_since(t) < STOP_GRACE);
        let script_notice = self.slow_script && self.stop_sent.is_none();
        self.silent(now) && !script_notice && !stopping
    }

    /// Whether Stop should end the renderer instead of the load: it was
    /// already asked to stop, and stayed silent through the grace period.
    fn stop_terminates(&self, now: Instant) -> bool {
        self.stop_sent.is_some() && self.unresponsive(now)
    }
}

/// How long after a click or key press the page counts as activated by the
/// user (for file choosers, permission prompts and fullscreen; the
/// renderer checks the same on its side).
const USER_ACTIVATION: Duration = Duration::from_secs(5);

/// Most downloads a page may start in [`DOWNLOAD_WINDOW`].
const MAX_PAGE_DOWNLOADS: usize = 5;
/// The window of [`MAX_PAGE_DOWNLOADS`].
const DOWNLOAD_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// One tab.
pub(crate) struct Tab {
    /// The shell's tab id.
    pub(crate) id: u64,
    renderer: Option<RendererHandle>,
    /// Those of the sites the tab left (see `tab/kept.rs`).
    parked: Vec<kept::Parked>,
    /// The frames of kept pages.
    frame_sets: Vec<kept::FrameSet>,
    net: NetClient,
    waker: Option<Waker>,
    options: RendererOptions,
    pub(crate) history: History,
    pending: Option<(NavigationId, NavAction, String)>,
    next_nav: u64,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) loading: bool,
    viewport: Viewport,
    /// The screen and browser window the tab is shown in (`None`: the
    /// viewport stands in, headless browsers).
    screen: Option<ScreenInfo>,
    /// The screen info last sent to the renderers.
    screen_sent: Option<ScreenInfo>,
    /// Scroll to apply when the current navigation completes.
    restore_scroll: Option<f32>,
    /// The entry the document was last sent to ([`ToRenderer::Traverse`]),
    /// until it answers.
    traversing: Option<(usize, Instant)>,
    leaving: leaving::Leaving,
    /// The next frame of this navigation starts a new document (scroll to top).
    reset_scroll_for: Option<NavigationId>,
    /// The document came back from the renderer's cache.
    restored: bool,
    /// [`CLEARED`] as the renderer's cache knows it.
    cleared: u64,
    /// The scroll offset last reported to the renderer.
    last_scroll: (f32, f32),
    /// What the last navigation was asked for with. (Reloading or going
    /// back to the result of a form re-requests it with GET.)
    request: Request,
    /// Renderer swaps after cross-site redirects in the current navigation
    /// (bounded, so sites redirecting to each other cannot loop forever).
    redirect_swaps: u8,
    /// When the last navigation started (Unix time in µs).
    nav_started: u64,
    /// The next one goes on with one that started then, in another
    /// renderer.
    redirect_start: Option<u64>,
    /// Renderers started so far (a tab moved to another window keeps its
    /// renderer: this does not change).
    renderer_starts: u64,
    /// The next reload bypasses the HTTP cache (Ctrl+Shift+R).
    bypass_reload: bool,
    /// When the page last asked for downloads (rate limit).
    download_times: Vec<std::time::Instant>,
    /// Liveness probing of the renderer.
    probe: Probe,
    /// The page does not show (a background tab, a minimized window): its
    /// renderer renders nothing and throttles the page (see
    /// [`ToRenderer::SetHidden`]).
    hidden: bool,
    /// When the user last clicked or pressed a key in the page.
    last_input: Option<Instant>,
    /// The permission store version last sent to the renderer.
    permissions_sent: u64,
    /// The video players the page's last frame shows (the window polls
    /// their rings while the tab is visible).
    pub(crate) video_players: Vec<u64>,
    /// Frames received from renderers so far (the task manager's frame rate).
    frames_presented: u64,
    /// The renderer's last answer to [`ToRenderer::TaskStats`]: script heap
    /// estimate and frame origins.
    task_stats: Option<(Option<u64>, Vec<String>)>,
    /// The print layout in flight (tab/printing.rs).
    print_job: Option<printing::PrintJob>,
    /// The latest frame (DevTools screenshots).
    last_frame: Option<Arc<Frame>>,
    /// What DevTools sessions must hear about (only while the remote
    /// debugging server runs; see `crate::devtools`).
    devtools: Vec<rustomium_devtools::TabEvent>,
    /// The tab shows the built-in developer tools: its renderers get the
    /// host bridge, and it only ever shows `rustomium://devtools`.
    frontend: bool,
    /// An assistive technology uses the window: renderers build their
    /// accessibility trees.
    pub(crate) ax_enabled: bool,
    /// Out-of-process iframes (see `tab/frames.rs`).
    frames: Vec<frames::ChildFrame>,
    /// Where they landed in the last composed picture.
    placements: Vec<(u64, crate::frame_tree::Placement)>,
    /// The main renderer's last picture (before frames are spliced in).
    main_frame: Option<Arc<Frame>>,
    /// The video players of the main renderer's last picture.
    video_players_main: Vec<u64>,
    /// The frame (window id) under the pointer, with the keyboard focus,
    /// and holding the pointer while a button is down.
    hovered_frame: Option<u64>,
    focused_frame: Option<u64>,
    captured_frame: Option<u64>,
    /// A new composed picture is due (see `Tab::compose_now`).
    compose_pending: bool,
    /// The profile partition (a private window's tabs use the private one;
    /// see `crate::partition`).
    partition: Partition,
}

impl std::fmt::Debug for Tab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tab")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("loading", &self.loading)
            .finish_non_exhaustive()
    }
}

pub(crate) fn same_origin(a: &str, b: &str) -> bool {
    match (rustomium_url::Url::parse(a), rustomium_url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            let (oa, ob) = (a.origin(), b.origin());
            if oa.is_opaque() || ob.is_opaque() {
                // file: and other opaque origins: same scheme and path.
                a.scheme() == b.scheme()
                    && a.without_fragment().href().split('?').next()
                        == b.without_fragment().href().split('?').next()
            } else {
                oa == ob
            }
        }
        _ => false,
    }
}

/// Whether a page at `from` may navigate its tab to `to` (web pages may
/// not open local files or internal pages).
/// The settings page.
const SETTINGS_URL: &str = "rustomium://settings/";

/// What the window does about a form that is submitted to `url`.
fn submitted(
    url: String,
    replace: bool,
    new_tab: bool,
    request: Option<Box<Request>>,
) -> TabUpdate {
    if new_tab {
        TabUpdate::Open(url, Disposition::NewForegroundTab, request)
    } else {
        TabUpdate::Navigate(url, replace, request)
    }
}

fn allowed_page_navigation(from: &str, to: &str) -> bool {
    let scheme = |u: &str| u.split(':').next().unwrap_or("").to_ascii_lowercase();
    match scheme(to).as_str() {
        "http" | "https" | "data" | "about" => true,
        // Local files and internal pages only from local / internal pages.
        "file" => matches!(scheme(from).as_str(), "file" | "rustomium" | ""),
        "rustomium" => matches!(scheme(from).as_str(), "rustomium" | ""),
        _ => false,
    }
}

fn same_document(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.split('#').next().unwrap_or(s).to_owned();
    b.contains('#') && strip(a) == strip(b)
}

impl Tab {
    /// A tab with a fresh renderer.
    pub(crate) fn new(
        id: u64,
        net: NetClient,
        waker: Option<Waker>,
        options: RendererOptions,
        viewport: Viewport,
    ) -> Tab {
        let tab = Tab {
            id,
            renderer: None,
            parked: Vec::new(),
            frame_sets: Vec::new(),
            net,
            waker,
            options,
            history: History::default(),
            pending: None,
            next_nav: 1,
            title: String::new(),
            url: String::new(),
            loading: false,
            viewport,
            screen: None,
            screen_sent: None,
            restore_scroll: None,
            traversing: None,
            leaving: leaving::Leaving::default(),
            reset_scroll_for: None,
            restored: false,
            cleared: CLEARED.load(Ordering::Relaxed),
            last_scroll: (0.0, 0.0),
            request: Request::default(),
            redirect_swaps: 0,
            nav_started: 0,
            redirect_start: None,
            renderer_starts: 0,
            bypass_reload: false,
            download_times: Vec::new(),
            probe: Probe::default(),
            hidden: false,
            last_input: None,
            permissions_sent: 0,
            video_players: Vec::new(),
            frames_presented: 0,
            task_stats: None,
            print_job: None,
            last_frame: None,
            devtools: Vec::new(),
            frontend: false,
            ax_enabled: false,
            frames: Vec::new(),
            placements: Vec::new(),
            main_frame: None,
            video_players_main: Vec::new(),
            hovered_frame: None,
            focused_frame: None,
            captured_frame: None,
            compose_pending: false,
            partition: Partition::Normal,
        };
        // The renderer starts with the first navigation, locked to its site.
        tab
    }

    /// Puts the tab in `partition` (before its first navigation): its
    /// renderers connect to that partition's storage service; the tab's
    /// network service must be that partition's.
    pub(crate) fn set_partition(&mut self, partition: Partition) {
        self.partition = partition;
        crate::partition::register_tab(self.id, partition);
    }

    /// The tab's profile partition.
    pub(crate) fn partition(&self) -> Partition {
        self.partition
    }

    /// The renderer for documents at `url`: the current one if it serves
    /// that site, else a new one (site isolation: a cross-site navigation
    /// swaps the renderer process; the old one is parked for Back and
    /// Forward, or shuts down in the background). `step`: what the
    /// navigation does to the history.
    fn renderer_for(&mut self, url: &str, step: HistoryStep) -> Option<&RendererHandle> {
        let lock = SiteLock::for_url_str(url);
        if let Some(net) = crate::process::replace_dead_network(&self.net, self.partition) {
            // The network service was restarted: the renderer's connection
            // died with the old one.
            self.net = net;
            if let Some(old) = self.renderer.take() {
                retire(old);
            }
            self.drop_all_parked();
        }
        if self
            .renderer
            .as_ref()
            .is_some_and(|r| r.site_lock() != Some(&lock))
            && let Some(old) = self.renderer.take()
        {
            self.park(old, step);
        }
        // A stuck renderer cannot load anything: start over.
        if self.probe.unresponsive(Instant::now())
            && let Some(old) = self.renderer.take()
        {
            eprintln!(
                "rustomium: terminating the unresponsive renderer of tab {}",
                self.id
            );
            old.terminate();
            retire(old);
        }
        if self.renderer.is_none() {
            // Probe the new renderer from scratch (the notice, if shown,
            // is cleared by the next poll).
            self.probe = Probe {
                shown: self.probe.shown,
                ..Probe::default()
            };
        }
        if self.renderer.is_none() {
            // Frames of the previous renderer's document go with it.
            self.retire_all_frames();
            self.main_frame = None;
            let parked = self.unpark(&lock);
            self.limit_parked();
            if let Some(r) = parked {
                self.show_renderer(r);
                return self.renderer.as_ref();
            }
            match crate::process::spawn_tab_renderer(
                &self.net,
                lock,
                self.options,
                self.waker.clone(),
                self.id,
                self.partition,
            ) {
                Ok(r) => {
                    // The developer tools page talks to the browser
                    // through the host bridge (only in its own renderer).
                    if self.frontend {
                        r.send(ToRenderer::Embedder(EmbedderSettings {
                            forward_console: false,
                            host_bridge: Some(DEVTOOLS_BRIDGE.to_owned()),
                            video_windows: false,
                            speech: false,
                            desktop: false,
                        }));
                    }
                    // Cross-process messaging with the site's other
                    // renderers goes through the broker (`broadcast.rs`).
                    if let Some(m) = crate::broadcast::connect_message(r.site_lock()) {
                        r.send(m);
                    }
                    // Cross-site frames in their own processes.
                    self.setup_main_renderer(&r);
                    self.show_renderer(r);
                }
                Err(e) => eprintln!("rustomium: cannot start a renderer: {e}"),
            }
        }
        self.renderer.as_ref()
    }

    /// Makes `r` the tab's renderer: it learns the tab's state.
    fn show_renderer(&mut self, r: RendererHandle) {
        r.send(ToRenderer::Resize(self.viewport));
        r.send(ToRenderer::Screen(self.screen_info()));
        r.send(ToRenderer::SetHidden(self.hidden));
        r.send(ToRenderer::Accessibility(
            rustomium_accessibility::AxRequest::Enable(self.ax_enabled),
        ));
        // The permission store's decisions for its site.
        self.permissions_sent = crate::profile::permissions_version();
        r.send(ToRenderer::Permissions(
            crate::page_requests::permissions_for(self.partition, r.site_lock()),
        ));
        // Its next document starts unscrolled.
        self.last_scroll = (0.0, 0.0);
        self.video_players.clear();
        self.task_stats = None;
        self.renderer = Some(r);
        self.renderer_starts += 1;
        self.devtools_event(rustomium_devtools::TabEvent::RendererStarted);
    }

    /// Sends to the current renderer (there is none before the first
    /// navigation or after a crash; the next navigation starts one).
    fn send(&mut self, msg: ToRenderer) {
        if let Some(r) = self.renderer.as_ref() {
            r.send(msg);
        }
    }

    /// Starts or stops the accessibility trees of the tab's renderers
    /// (new renderers learn the state when they start).
    pub(crate) fn set_accessibility(&mut self, on: bool) {
        if self.ax_enabled == on {
            return;
        }
        self.ax_enabled = on;
        let msg = || ToRenderer::Accessibility(rustomium_accessibility::AxRequest::Enable(on));
        self.send(msg());
        for (r, _, _) in self.frame_renderers() {
            r.send(msg());
        }
    }

    /// Sends an assistive technology's action to the renderer of `frame`
    /// (`None`: the main frame).
    pub(crate) fn accessibility_action(
        &mut self,
        frame: Option<u64>,
        node: u64,
        action: rustomium_accessibility::AxActionKind,
    ) {
        let msg =
            ToRenderer::Accessibility(rustomium_accessibility::AxRequest::Action { node, action });
        match frame {
            None => self.send(msg),
            Some(w) => {
                if let Some(r) = self.frame_renderer(w) {
                    r.send(msg);
                }
            }
        }
    }

    /// Shows or hides the page (only changes are sent; a new renderer
    /// learns the current state when it starts).
    pub(crate) fn set_hidden(&mut self, hidden: bool) {
        if self.hidden != hidden {
            self.hidden = hidden;
            self.send(ToRenderer::SetHidden(hidden));
            self.frames_hidden(hidden);
        }
    }

    /// Starts a navigation. `scroll_y` is the current scroll offset, saved
    /// in the entry being left.
    pub(crate) fn navigate(&mut self, url: &str, action: NavAction, scroll_y: f32) {
        self.navigate_as(url, action, scroll_y, None);
    }

    /// [`Tab::navigate`] with what a page asked for it with (`None`: the
    /// user navigates, or for a reload or another entry of the history,
    /// whoever did before).
    pub(crate) fn navigate_as(
        &mut self,
        url: &str,
        action: NavAction,
        scroll_y: f32,
        request: Option<Box<Request>>,
    ) {
        // A developer tools tab shows nothing else.
        if self.frontend && !rustomium_features::devtools::is_devtools_url(url) {
            return;
        }
        // Internal pages built by the browser (history, bookmarks,
        // settings); their actions run here and show the updated page.
        let internal = crate::profile::internal_page(url, self.partition);
        if let Some(crate::profile::Internal::Redirect(to)) = internal {
            self.navigate_as(&to, action, scroll_y, request);
            return;
        }
        if let Some(crate::profile::Internal::Update(updates)) = internal {
            // The settings page saved a change: it stays (focus, scroll
            // and all) and shows the outcome; elsewhere (a typed URL) the
            // settings are shown.
            if self.shows_internal_page("rustomium://settings") {
                for (element, html) in updates {
                    self.send_existing(ToRenderer::UpdateInternalPage { element, html });
                }
            } else {
                self.navigate(SETTINGS_URL, action, scroll_y);
            }
            return;
        }
        let Some(request) = self.ask_before_navigation(url, action, scroll_y, request) else {
            return;
        };
        self.redirect_swaps = 0;
        let started = self.redirect_start.take().unwrap_or_else(unix_us);
        self.nav_started = started;
        self.forget_cleared();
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
        self.pending = Some((id, action, url.to_owned()));
        self.loading = true;
        let msg = match internal {
            Some(crate::profile::Internal::Html(html)) => ToRenderer::NavigateHtml {
                id,
                url: url.to_owned(),
                html,
            },
            _ if action == NavAction::Reload => ToRenderer::Reload {
                id,
                url: url.to_owned(),
                bypass_cache: std::mem::take(&mut self.bypass_reload),
            },
            _ => ToRenderer::Navigate {
                id,
                url: url.to_owned(),
            },
        };
        self.traversing = None;
        let step = match action {
            NavAction::Push => HistoryStep::Push,
            NavAction::Replace => HistoryStep::Replace,
            NavAction::Reload => HistoryStep::Reload,
            NavAction::GoTo(i) => HistoryStep::Traverse(i as u32),
        };
        let again = match action {
            NavAction::GoTo(i) => self.history.get(i),
            NavAction::Reload => self.history.current(),
            NavAction::Push | NavAction::Replace => None,
        };
        let again = again.map(|e| Request::by(e.initiator.clone()));
        let request = request.map(|r| *r).or(again).unwrap_or_default();
        self.request = request.clone();
        let history = self.history.for_navigation(url, step);
        if let Some(r) = self.renderer_for(url, step) {
            r.send(ToRenderer::SessionHistory(history));
            r.send(ToRenderer::NavigationStart(started));
            let post = request.announce(r, id, url);
            r.send(post.unwrap_or(msg));
        }
    }

    /// The tab's page starts a navigation. The browser's own pages are its
    /// interface: there it is the user.
    fn main_page_starts(&self) -> Option<Box<Request>> {
        (!self.url.starts_with("rustomium:")).then(|| {
            let by = Initiator::document(&self.url, self.user_activation());
            Box::new(Request::by(by))
        })
    }

    /// Has the renderer forget the documents it keeps for Back and Forward
    /// if browsing data was cleared since: they may show it.
    fn forget_cleared(&mut self) {
        let cleared = CLEARED.load(Ordering::Relaxed);
        if std::mem::replace(&mut self.cleared, cleared) != cleared {
            self.send_existing(ToRenderer::DropKept);
            self.drop_all_parked();
        }
    }

    /// Goes back one entry.
    pub(crate) fn back(&mut self, scroll_y: f32) {
        self.step(-1, scroll_y);
    }

    /// Goes forward one entry.
    pub(crate) fn forward(&mut self, scroll_y: f32) {
        self.step(1, scroll_y);
    }

    /// Back or Forward pressed: from the entry the document is on its way
    /// to, if it is.
    fn step(&mut self, delta: i32, scroll_y: f32) {
        let from = self
            .traversing
            .filter(|(_, since)| since.elapsed() < TRAVERSE_GRACE)
            .map(|(i, _)| i)
            .or(self.history.index());
        if let Some(i) = from.and_then(|i| i.checked_add_signed(delta as isize)) {
            self.go_to(i, scroll_y);
        }
    }

    /// Goes to entry `i`: within the document if it made the entry, else
    /// loading it.
    fn go_to(&mut self, i: usize, scroll_y: f32) {
        let Some(url) = self.history.get(i).map(|e| e.url.clone()) else {
            return;
        };
        if self.history.same_document(i)
            && !self.probe.unresponsive(Instant::now())
            && let Some(r) = self.renderer.as_ref()
        {
            r.send(ToRenderer::Traverse {
                index: i as u32,
                url,
            });
            self.traversing = Some((i, Instant::now()));
        } else {
            self.navigate(&url, NavAction::GoTo(i), scroll_y);
        }
    }

    /// Traverses the session history by `delta` entries (if possible).
    pub(crate) fn go(&mut self, delta: i32, scroll_y: f32) {
        let Some(current) = self.history.index() else {
            return;
        };
        let target = current as i64 + i64::from(delta);
        if target < 0 || target as usize >= self.history.len() || delta == 0 {
            return;
        }
        self.go_to(target as usize, scroll_y);
    }

    /// Reloads the current entry.
    pub(crate) fn reload(&mut self, scroll_y: f32) {
        if let Some(url) = self.history.current().map(|e| e.url.clone()) {
            // A reload refetches even when only the fragment would match.
            let url = url.split('#').next().unwrap_or(&url).to_owned();
            self.navigate(&url, NavAction::Reload, scroll_y);
        }
    }

    /// Reloads the current entry bypassing the HTTP cache.
    pub(crate) fn hard_reload(&mut self, scroll_y: f32) {
        self.bypass_reload = true;
        self.reload(scroll_y);
        self.bypass_reload = false;
    }

    /// The site lock of the running renderer.
    pub(crate) fn renderer_lock(&self) -> Option<SiteLock> {
        self.renderer
            .as_ref()
            .and_then(RendererHandle::site_lock)
            .cloned()
    }

    /// Terminates a renderer that broke its site lock (the next
    /// navigation starts a new one).
    pub(crate) fn kill_renderer(&mut self, reason: &str) {
        eprintln!(
            "rustomium: terminating the renderer of tab {}: {reason}",
            self.id
        );
        if let Some(r) = self.renderer.take() {
            retire(r);
        }
        self.retire_all_frames();
        self.loading = false;
        self.pending = None;
    }

    /// Sends checked credentials to fill (see `passwords.rs`).
    pub(crate) fn fill_credentials(&mut self, origin: String, username: String, password: String) {
        self.send_existing(ToRenderer::FillCredentials {
            origin,
            username,
            password,
        });
    }

    /// Sends a generated password to fill.
    pub(crate) fn fill_generated(&mut self, origin: String, password: String) {
        self.send_existing(ToRenderer::FillGeneratedPassword { origin, password });
    }

    /// Stops loading (and a running script). A renderer that has been
    /// silent for long gets the Stop first: only one that stays silent for
    /// [`STOP_GRACE`] after it is terminated, by a later Stop (the tab then
    /// shows its crash page; reloading starts a new renderer). A renderer
    /// that is merely busy (one script task after another, a slow restyle)
    /// must not lose its page to the Stop button.
    pub(crate) fn stop(&mut self) {
        let now = Instant::now();
        if self.probe.stop_terminates(now) {
            if let Some(r) = self.renderer.as_ref() {
                eprintln!(
                    "rustomium: terminating the unresponsive renderer of tab {}",
                    self.id
                );
                r.terminate();
            }
            return;
        }
        if (self.probe.slow_script || self.probe.silent(now)) && self.probe.stop_sent.is_none() {
            self.probe.stop_sent = Some(now);
        }
        self.send(ToRenderer::Stop);
    }

    /// When [`Tab::poll`] must run next to probe the renderer.
    pub(crate) fn next_probe(&self) -> Option<Instant> {
        let parked = self.parked_deadline();
        if self.renderer.is_none() {
            return parked;
        }
        let p = &self.probe;
        let due = match p.sent {
            None => p.next.unwrap_or_else(Instant::now),
            Some(sent) => sent + UNRESPONSIVE_AFTER,
        };
        let grace = p.stop_sent.map(|t| t + STOP_GRACE);
        let due = grace.map_or(due, |g| if g > Instant::now() { g.min(due) } else { due });
        Some(parked.map_or(due, |t| t.min(due)))
    }

    /// Sends a probe when one is due and updates the unresponsive notice.
    fn probe(&mut self, out: &mut Vec<TabUpdate>) {
        let now = Instant::now();
        if self.renderer.is_some()
            && self.probe.sent.is_none()
            && self.probe.next.is_none_or(|t| now >= t)
        {
            self.probe.seq += 1;
            self.probe.sent = Some(now);
            self.probe.next = None;
            let seq = self.probe.seq;
            self.send(ToRenderer::Ping(seq));
        }
        let unresponsive = self.renderer.is_some() && self.probe.unresponsive(now);
        if unresponsive != self.probe.shown {
            self.probe.shown = unresponsive;
            out.push(TabUpdate::Unresponsive(unresponsive));
        }
    }

    /// Updates the viewport.
    pub(crate) fn resize(&mut self, viewport: Viewport) {
        if viewport != self.viewport {
            self.viewport = viewport;
            self.send(ToRenderer::Resize(viewport));
            self.send_screen();
        }
    }

    /// Updates the screen and browser window the tab is shown in.
    pub(crate) fn set_screen(&mut self, screen: Option<ScreenInfo>) {
        self.screen = screen.map(ScreenInfo::sanitized);
        self.send_screen();
    }

    /// The screen and window for the renderers: the same for the page and
    /// every frame (out-of-process frames included).
    pub(crate) fn screen_info(&self) -> ScreenInfo {
        self.screen
            .unwrap_or_else(|| ScreenInfo::of_viewport(self.viewport))
    }

    /// Sends the screen info to the tab's renderers if it changed.
    fn send_screen(&mut self) {
        let info = self.screen_info();
        if self.screen_sent == Some(info) {
            return;
        }
        self.screen_sent = Some(info);
        self.send(ToRenderer::Screen(info));
        self.frames_screen(info);
    }

    /// The pointer moved over the page (document coordinates).
    pub(crate) fn pointer(&mut self, pos: Option<(f32, f32)>) {
        if self.route_pointer(pos) {
            return;
        }
        self.send(ToRenderer::PointerMove(pos));
    }

    /// The locked pointer moved by (dx, dy) CSS pixels (Pointer Lock).
    pub(crate) fn pointer_lock_move(&mut self, dx: f32, dy: f32) {
        self.send(ToRenderer::PointerLockMove { dx, dy });
    }

    /// Whether the user clicked or pressed a key in the page just now
    /// (transient user activation, as the browser sees it).
    pub(crate) fn user_activation(&self) -> bool {
        self.last_input
            .is_some_and(|t| t.elapsed() < USER_ACTIVATION)
    }

    /// Answers a page request.
    pub(crate) fn page_reply(&mut self, id: u64, reply: rustomium_renderer::protocol::PageReply) {
        self.send_existing(ToRenderer::PageReply { id, reply });
    }

    /// Files dropped on the page at a document position.
    pub(crate) fn drop_files(
        &mut self,
        x: f32,
        y: f32,
        files: Vec<rustomium_renderer::protocol::ChosenFile>,
    ) {
        self.last_input = Some(Instant::now());
        self.send_existing(ToRenderer::DropFiles { x, y, files });
    }

    /// Sends the permission store's decisions again if they changed.
    pub(crate) fn refresh_permissions(&mut self) {
        let version = crate::profile::permissions_version();
        if version == self.permissions_sent {
            return;
        }
        self.permissions_sent = version;
        let list = crate::page_requests::permissions_for(
            self.partition,
            self.renderer.as_ref().and_then(RendererHandle::site_lock),
        );
        self.send_existing(ToRenderer::Permissions(list));
    }

    /// A click on the page.
    pub(crate) fn click(&mut self, x: f32, y: f32, button: MouseButton, modifiers: ClickModifiers) {
        self.last_input = Some(Instant::now());
        if self.route_click(x, y, button, modifiers) {
            return;
        }
        self.send(ToRenderer::Click {
            x,
            y,
            button,
            modifiers,
        });
    }

    /// A touch contact over the page (document coordinates). Contacts go
    /// to the top renderer (not to out-of-process frames).
    pub(crate) fn touch(
        &mut self,
        phase: rustomium_renderer::TouchPhase,
        id: u64,
        x: f32,
        y: f32,
        modifiers: ClickModifiers,
    ) {
        if phase == rustomium_renderer::TouchPhase::Start {
            self.last_input = Some(Instant::now());
        }
        self.send(ToRenderer::Touch {
            phase,
            id,
            x,
            y,
            modifiers,
        });
    }

    /// A mouse button went down or up over the page.
    pub(crate) fn mouse_button(
        &mut self,
        down: bool,
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: ClickModifiers,
    ) {
        if down {
            self.last_input = Some(Instant::now());
        }
        if self.route_button(down, x, y, button, modifiers) {
            return;
        }
        self.send(ToRenderer::MouseButton {
            down,
            x,
            y,
            button,
            modifiers,
        });
    }

    /// A key went down or up while the page had the keyboard focus.
    pub(crate) fn key(
        &mut self,
        down: bool,
        key: String,
        code: String,
        text: Option<String>,
        modifiers: ClickModifiers,
        repeat: bool,
    ) {
        // Like other browsers, Escape does not activate the page.
        if down && key != "Escape" {
            self.last_input = Some(Instant::now());
        }
        let msg = ToRenderer::Key {
            down,
            key,
            code,
            text,
            modifiers,
            repeat,
        };
        if self.route_focused(&msg) {
            return;
        }
        self.send(msg);
    }

    /// Sends `msg` only if a renderer is running (no renderer is started
    /// for it).
    fn send_existing(&mut self, msg: ToRenderer) {
        if let Some(r) = self.renderer.as_ref() {
            r.send(msg);
        }
    }

    /// Find in page.
    pub(crate) fn find(&mut self, query: String, forward: bool, next: bool) {
        self.send_existing(ToRenderer::Find {
            query,
            forward,
            next,
        });
    }

    /// The find bar closed.
    pub(crate) fn stop_find(&mut self) {
        self.send_existing(ToRenderer::StopFind);
    }

    /// A PDF viewer toolbar command (docs/design-pdf.md).
    pub(crate) fn pdf_command(&mut self, command: rustomium_renderer::PdfCommand) {
        self.send_existing(ToRenderer::Pdf(command));
    }

    /// An editing command (copy, cut, paste, select all).
    pub(crate) fn edit(&mut self, cmd: EditCommand) {
        let msg = ToRenderer::Edit(cmd);
        if self.route_focused(&msg) {
            return;
        }
        self.send_existing(msg);
    }

    /// The answer to a clipboard read request.
    pub(crate) fn clipboard_data(
        &mut self,
        id: u64,
        data: Option<rustomium_renderer::protocol::ClipboardContents>,
    ) {
        self.send_existing(ToRenderer::ClipboardData { id, data });
    }

    /// Wheel scrolling over the page; `browser_scrolled`: the shell
    /// scrolled the page or one of its scrollers for it.
    pub(crate) fn wheel(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        modifiers: ClickModifiers,
        browser_scrolled: bool,
    ) {
        if self.route_wheel(x, y, dx, dy, modifiers) {
            return;
        }
        self.send(ToRenderer::Wheel {
            x,
            y,
            dx,
            dy,
            modifiers,
            browser_scrolled,
        });
    }

    /// The shell's compositor scrolled `overflow` scrollers of the page
    /// (update `seq`, see `rustomium_gfx::CompositorScrollers`).
    pub(crate) fn scrollers_scrolled(&mut self, seq: u64, offsets: &[(u64, rustomium_gfx::Vec2)]) {
        self.send(ToRenderer::ScrollElements {
            seq,
            offsets: offsets.iter().map(|(id, v)| (*id, v.x, v.y)).collect(),
        });
    }

    /// The browser scrolled the page (so scripts see `scrollY`).
    pub(crate) fn scrolled(&mut self, x: f32, y: f32) {
        if (x, y) != self.last_scroll {
            self.last_scroll = (x, y);
            self.send(ToRenderer::Scroll { x, y });
            self.update_frame_visibility();
        }
    }

    /// Reads the renderer's messages.
    pub(crate) fn poll(&mut self) -> Vec<TabUpdate> {
        self.forget_cleared();
        self.poll_parked();
        let mut out = Vec::new();
        while let Some(renderer) = self.renderer.as_ref() {
            let msg = match renderer.try_recv() {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(_) => {
                    // The renderer is gone: a new one starts on the next navigation.
                    let mut out_of_memory = false;
                    self.video_players.clear();
                    if let Some(r) = self.renderer.take() {
                        crate::broadcast::renderer_gone(r.id());
                        crate::media::renderer_gone(r.id());
                        let reason = r.exit_reason(Duration::from_millis(300));
                        eprintln!(
                            "rustomium: the renderer of tab {} ({}) is gone: {}",
                            self.id,
                            self.url,
                            reason.as_deref().unwrap_or("reason unknown")
                        );
                        out_of_memory =
                            reason.is_some_and(|r| r.starts_with(rustomium_ipc::OUT_OF_MEMORY));
                    }
                    self.loading = false;
                    self.retire_all_frames();
                    self.main_frame = None;
                    self.devtools_event(rustomium_devtools::TabEvent::RendererGone {
                        crashed: true,
                    });
                    out.push(TabUpdate::Loading(false));
                    out.push(TabUpdate::Crashed { out_of_memory });
                    break;
                }
            };
            self.probe.heard = Some(Instant::now());
            self.message(msg, &mut out);
        }
        self.poll_frames(&mut out);
        if self.compose_pending {
            self.compose_now(&mut out);
        }
        self.probe(&mut out);
        self.poll_leaving(&mut out);
        out
    }

    fn message(&mut self, msg: FromRenderer, out: &mut Vec<TabUpdate>) {
        // Out-of-process iframes (tab/frames.rs).
        let Some(main) = self.renderer.as_ref().map(RendererHandle::id) else {
            return;
        };
        let msg = match self.frame_request(main, msg, out) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(reason) => {
                self.kill_renderer(&reason);
                out.push(TabUpdate::Loading(false));
                out.push(TabUpdate::Crashed {
                    out_of_memory: false,
                });
                return;
            }
        };
        match msg {
            FromRenderer::AxUpdate(update) => out.push(TabUpdate::Accessibility {
                frame: None,
                update,
            }),
            FromRenderer::Committed {
                id,
                url,
                error,
                same_document: same_doc,
                restored,
                keeps,
            } => {
                let Some((pid, action, _)) = self.pending.clone() else {
                    return;
                };
                if pid != id {
                    return;
                }
                // A redirect led to another site (the network service sent
                // that hop without cookies): load the final URL in a renderer
                // locked to its site instead.
                if !error
                    && self.redirect_swaps < 3
                    && self
                        .renderer
                        .as_ref()
                        .and_then(RendererHandle::site_lock)
                        .is_some_and(|lock| *lock != SiteLock::for_url_str(&url))
                {
                    self.pending = None;
                    let scroll = self.last_scroll.1;
                    let swaps = self.redirect_swaps + 1;
                    let request = self.request.redirected(false).map(Box::new);
                    self.redirect_start = Some(self.nav_started);
                    self.navigate_as(&url, action, scroll, request);
                    self.redirect_swaps = swaps;
                    return;
                }
                self.traversing = None;
                self.request.answered();
                if !same_doc && keeps {
                    // (While the history is still at the page left.)
                    if let Some(id) = self.renderer.as_ref().map(RendererHandle::id) {
                        self.set_frames_aside(id);
                    }
                }
                match (action, self.history.index()) {
                    _ if same_doc => {
                        // (The same URL again adds no entry.)
                        self.url_changed(&url, action != NavAction::Push || url == self.url);
                    }
                    (NavAction::GoTo(i), _)
                        if restored && self.history.get(i).is_some_and(|e| e.url == url) =>
                    {
                        self.history.restored(i);
                    }
                    (NavAction::Push, _) => self.history.push(&url),
                    (NavAction::GoTo(i), _) | (NavAction::Reload, Some(i)) => {
                        self.history.go_to(i, &url);
                    }
                    (NavAction::Reload | NavAction::Replace, _) => self.history.replace(&url),
                }
                self.devtools_event(if same_doc {
                    rustomium_devtools::TabEvent::SameDocument { url: url.clone() }
                } else {
                    rustomium_devtools::TabEvent::Committed {
                        loader: id.0,
                        url: url.clone(),
                        error,
                    }
                });
                if !same_doc {
                    if let Some(e) = self.history.current_mut() {
                        e.initiator = self.request.by.clone();
                    }
                    self.forget_parked_sites();
                    if std::mem::take(&mut self.leaving.may_ask) {
                        out.push(TabUpdate::AsksBeforeClosing(false));
                    }
                    self.left();
                    // The previous document's frames are gone.
                    self.retire_all_frames();
                    self.reset_scroll_for = Some(id);
                    self.restored = restored;
                    self.title.clear();
                    out.push(TabUpdate::Title(url.clone()));
                    // A page of the same site keeps the previous page's
                    // icon until its own arrives.
                    if !same_origin(&self.url, &url) {
                        out.push(TabUpdate::Favicon(None));
                    }
                    if !self.partition.is_private() {
                        crate::profile::record_visit(&url, "");
                    }
                }
                self.url = url.clone();
                if restored && let Some(document) = self.history.current().map(|e| e.document) {
                    self.bring_frames_back(document);
                }
                out.push(TabUpdate::Url(url));
                out.push(TabUpdate::TakesKeys(false));
                out.push(TabUpdate::FocusScroller(None));
            }
            FromRenderer::Favicon(icon) => {
                out.push(TabUpdate::Favicon(Some(rustomium_ui::Favicon::from_rgba(
                    rustomium_gfx::RgbaImage {
                        width: icon.width,
                        height: icon.height,
                        data: icon.rgba,
                    },
                ))));
            }
            FromRenderer::Title(title) => {
                if !self.partition.is_private() {
                    crate::profile::set_title(&self.url, &title);
                }
                self.devtools_event(rustomium_devtools::TabEvent::Title(title.clone()));
                self.title = title;
                if let Some(e) = self.history.current_mut() {
                    e.title = self.title.clone();
                }
                let shown = if self.title.is_empty() {
                    self.url.clone()
                } else {
                    self.title.clone()
                };
                out.push(TabUpdate::Title(shown));
            }
            FromRenderer::LoadState { id, state } => {
                let current = self.pending.as_ref().is_some_and(|p| p.0 == id)
                    || self.reset_scroll_for.is_some_and(|r| r == id)
                    || self.pending.is_none();
                if !current {
                    return;
                }
                self.devtools_event(match state {
                    LoadState::Loading => rustomium_devtools::TabEvent::Loading { loader: id.0 },
                    LoadState::Interactive => {
                        rustomium_devtools::TabEvent::DomContentLoaded { loader: id.0 }
                    }
                    LoadState::Complete => rustomium_devtools::TabEvent::Load { loader: id.0 },
                    LoadState::Settled => rustomium_devtools::TabEvent::Settled { loader: id.0 },
                });
                match state {
                    LoadState::Loading => {
                        self.loading = true;
                        out.push(TabUpdate::Loading(true));
                    }
                    LoadState::Interactive | LoadState::Settled => {}
                    LoadState::Complete => {
                        if self.pending.as_ref().is_some_and(|p| p.0 == id) {
                            self.pending = None;
                        }
                        self.loading = false;
                        out.push(TabUpdate::Loading(false));
                        if let Some(y) = self.restore_scroll.take()
                            && y > 0.0
                        {
                            out.push(TabUpdate::ScrollTo(0.0, y));
                        }
                    }
                }
            }
            // Consumed by the renderer handle (renderer processes).
            FromRenderer::Frame(_) => {}
            // A frame of the page renders in its own process; these come
            // from frame renderers (tab/frames.rs).
            FromRenderer::WheelUnhandled { .. } => {}
            FromRenderer::CreateRemoteFrame { .. }
            | FromRenderer::NavigateWindow { .. }
            | FromRenderer::RemoteFrameDetached { .. }
            | FromRenderer::FrameMessage(_) => {}
            FromRenderer::FrameReady { .. } => {
                let Some(frame) = self.renderer.as_ref().and_then(|r| r.frames().take()) else {
                    return;
                };
                let Some(renderer) = self.renderer.as_ref() else {
                    return;
                };
                // Video items may only name this renderer's players.
                match crate::video::check_list(renderer.id(), &frame.list) {
                    Ok(players) => self.video_players_main = players,
                    Err(e) => {
                        eprintln!("rustomium: renderer terminated: {e}");
                        renderer.terminate();
                        return;
                    }
                }
                if self.reset_scroll_for == Some(frame.navigation) {
                    self.reset_scroll_for = None;
                    // (A document that is back is shown where it was left.)
                    let y = if self.restored {
                        self.restore_scroll.take().unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    out.push(TabUpdate::ScrollTo(0.0, y));
                }
                self.frames_presented += 1;
                self.main_frame = Some(frame);
                self.devtools_event(rustomium_devtools::TabEvent::Frame);
                // Frames are spliced in (and the window gets the result).
                self.recompose(out);
            }
            FromRenderer::ScrollTo { x, y } => out.push(TabUpdate::ScrollTo(x, y)),
            FromRenderer::Hover(link) => out.push(TabUpdate::Hover(link)),
            FromRenderer::Cursor(c) => out.push(TabUpdate::Cursor(c)),
            FromRenderer::TakesKeys(b) => out.push(TabUpdate::TakesKeys(b)),
            FromRenderer::FocusScroller(id) => out.push(TabUpdate::FocusScroller(id)),
            FromRenderer::OpenUrl { url, disposition } => {
                if !self.frontend && allowed_page_navigation(&self.url, &url) {
                    let by = self.main_page_starts();
                    out.push(TabUpdate::Open(url, disposition, by));
                }
            }
            FromRenderer::Navigate { url, replace } => {
                if !self.frontend && allowed_page_navigation(&self.url, &url) {
                    let by = self.main_page_starts();
                    out.push(TabUpdate::Navigate(url, replace, by));
                }
            }
            FromRenderer::Submit {
                url,
                replace,
                new_tab,
                submission,
            } => {
                if !self.frontend && allowed_page_navigation(&self.url, &url) {
                    // (The browser's own pages are its interface: there it
                    // is the user who submits.)
                    let request = if self.url.starts_with("rustomium:") {
                        None
                    } else {
                        let lock = self.renderer.as_ref().and_then(RendererHandle::site_lock);
                        let request = Request::of(*submission, lock, self.user_activation());
                        Some(Box::new(request))
                    };
                    out.push(submitted(url, replace, new_tab, request));
                }
            }
            FromRenderer::RedirectedAway {
                id,
                url,
                keeps_body,
            } => {
                let Some((_, action, _)) = self.pending.clone().filter(|(p, _, _)| *p == id) else {
                    return;
                };
                let Some(request) = self.request.redirected(keeps_body) else {
                    eprintln!("rustomium: tab {}: too many redirects ({url})", self.id);
                    self.pending = None;
                    self.loading = false;
                    return;
                };
                let (swaps, scroll) = (self.redirect_swaps, self.last_scroll.1);
                self.redirect_start = Some(self.nav_started);
                self.navigate_confirmed(&url, action, scroll, Some(Box::new(request)));
                self.redirect_swaps = swaps;
            }
            FromRenderer::FindResult { matches, active } => {
                out.push(TabUpdate::FindResult(matches, active));
            }
            FromRenderer::PdfState {
                title,
                page,
                pages,
                zoom,
            } => {
                out.push(TabUpdate::PdfState((pages > 0).then_some(
                    rustomium_ui::PdfState {
                        title,
                        page,
                        pages,
                        zoom,
                    },
                )));
            }
            FromRenderer::SetClipboard { text, html } => {
                out.push(TabUpdate::SetClipboard(text, html));
            }
            FromRenderer::WriteClipboard(w) => out.push(TabUpdate::WriteClipboard(w)),
            FromRenderer::ReadClipboard { id } => out.push(TabUpdate::ReadClipboard(id)),
            FromRenderer::Reload => out.push(TabUpdate::Reload),
            // The host bridge exists only in developer tools renderers,
            // whose page posts protocol messages.
            FromRenderer::HostMessage { data, url } => {
                if self.frontend_document(&url) {
                    out.push(TabUpdate::DevTools(data));
                }
            }
            FromRenderer::HostInvoke { document, id, .. } => {
                if self.frontend {
                    self.send_existing(ToRenderer::HostReply {
                        document,
                        id,
                        result: Err("not supported (use postMessage)".into()),
                    });
                }
            }
            // Embedder-only messages (`rustomium-webview`); the browser
            // never enables console forwarding or evaluation results.
            FromRenderer::EvalResult { .. } | FromRenderer::Console { .. } => {}
            FromRenderer::SlowScript { running } => {
                self.probe.slow_script = running;
                if !running {
                    self.probe.stop_sent = None;
                }
                out.push(TabUpdate::SlowScript(running));
            }
            FromRenderer::TaskStats { js_heap, frames } => {
                self.task_stats = Some((js_heap, frames));
            }
            msg @ (FromRenderer::PrintPage { .. } | FromRenderer::PrintDone { .. }) => {
                self.print_message(msg, out);
            }
            FromRenderer::Pong(seq) => {
                if seq == self.probe.seq {
                    self.probe.sent = None;
                    self.probe.next = Some(Instant::now() + PROBE_INTERVAL);
                    // Back in its event loop: a Stop sent meanwhile was
                    // handled.
                    self.probe.stop_sent = None;
                }
            }
            // Renderer processes' trace chunks are taken by the pump thread.
            FromRenderer::Trace(_) => {}
            FromRenderer::HistoryGo(delta) => out.push(TabUpdate::HistoryGo(delta)),
            FromRenderer::Download {
                url,
                suggested_name,
                referrer: _,
            } => {
                // The browser decides: HTTP(S) and data: only, a few per
                // page at a time, and the referrer is what the tab shows
                // (not what the renderer claims).
                let now = std::time::Instant::now();
                self.download_times
                    .retain(|t| now.duration_since(*t) < DOWNLOAD_WINDOW);
                let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
                if matches!(scheme.as_str(), "http" | "https" | "data")
                    && self.download_times.len() < MAX_PAGE_DOWNLOADS
                {
                    self.download_times.push(now);
                    let referrer = (self.url.starts_with("http://")
                        || self.url.starts_with("https://"))
                    .then(|| self.url.clone());
                    out.push(TabUpdate::Download {
                        url,
                        suggested_name,
                        referrer,
                    });
                }
            }
            FromRenderer::LoginFormsFound { url } => {
                out.push(TabUpdate::Login(LoginEvent::FormsFound(url)));
            }
            FromRenderer::LoginFieldFocused { url, field } => {
                out.push(TabUpdate::Login(LoginEvent::FieldFocused(url, field)));
            }
            FromRenderer::Broker(request) => {
                let verdict = match self.renderer.as_ref() {
                    Some(r) => crate::broadcast::from_renderer(r, request),
                    None => Ok(()),
                };
                if let Err(reason) = verdict {
                    // The renderer broke its site lock (see broadcast.rs).
                    self.kill_renderer(&reason);
                    out.push(TabUpdate::Loading(false));
                    out.push(TabUpdate::Crashed {
                        out_of_memory: false,
                    });
                }
            }
            FromRenderer::WebGlConnect => {
                if let Some(r) = self.renderer.as_ref() {
                    crate::webgl::connect(r);
                }
            }
            FromRenderer::Media(request) => {
                let verdict = match self.renderer.as_ref() {
                    Some(r) => crate::media::from_renderer(r, &self.net, self.id, request),
                    None => Ok(()),
                };
                if let Err(reason) = verdict {
                    // A player key the browser did not create for it (see media.rs).
                    self.kill_renderer(&reason);
                    out.push(TabUpdate::Loading(false));
                    out.push(TabUpdate::Crashed {
                        out_of_memory: false,
                    });
                }
            }
            FromRenderer::CredentialsSubmitted {
                url,
                username,
                password,
                ..
            } => out.push(TabUpdate::Login(LoginEvent::Submitted(
                url, username, password,
            ))),
            FromRenderer::PageRequest { id, request, .. } => {
                out.push(TabUpdate::PageRequest(id, request, self.url.clone()));
            }
            FromRenderer::PopupBlocked { url } => {
                if allowed_page_navigation(&self.url, &url) {
                    out.push(TabUpdate::PopupBlocked(url));
                }
            }
            FromRenderer::AuthRequired { id, url, challenge } => {
                // Only for the navigation in flight (or just committed), and
                // only for a URL of the renderer's site.
                let current = self.pending.as_ref().is_some_and(|p| p.0 == id)
                    || self.reset_scroll_for == Some(id)
                    || self.url == url;
                let site_ok = self
                    .renderer
                    .as_ref()
                    .and_then(RendererHandle::site_lock)
                    .is_some_and(|lock| *lock == SiteLock::for_url_str(&url));
                if current && site_ok && (url.starts_with("http://") || url.starts_with("https://"))
                {
                    out.push(TabUpdate::AuthRequired(url, challenge));
                }
            }
            FromRenderer::UrlChanged { url, replace } => {
                // Only same-origin URL changes are accepted (pushState).
                if !same_origin(&self.url, &url) {
                    return;
                }
                self.traversing = None;
                self.url_changed(&url, replace);
                self.same_document(url, out);
            }
            FromRenderer::Traversed {
                url,
                delta,
                restore_scroll,
            } => {
                self.traversing = None;
                let target = self
                    .history
                    .index()
                    .and_then(|i| i.checked_add_signed(delta as isize))
                    .filter(|&i| self.history.same_document(i));
                let Some(i) = target.filter(|_| same_origin(&self.url, &url)) else {
                    return;
                };
                self.history.traversed(i, &url, self.last_scroll.1);
                self.same_document(url, out);
                if restore_scroll && let Some(e) = self.history.current() {
                    out.push(TabUpdate::ScrollTo(0.0, e.scroll_y));
                }
            }
            FromRenderer::TraverseFailed { index, url } => {
                self.traversing = None;
                let i = index as usize;
                if self.history.get(i).is_some_and(|e| e.url == url) {
                    let scroll = self.last_scroll.1;
                    self.navigate(&url, NavAction::GoTo(i), scroll);
                }
            }
            FromRenderer::HistoryEntry(entry) => self.history.set_data(entry),
            FromRenderer::MayAskToStay(may_ask) => {
                self.leaving.may_ask = may_ask;
                out.push(TabUpdate::AsksBeforeClosing(may_ask));
            }
            FromRenderer::BeforeUnloadDone(ask) => self.page_answered(ask, out),
            FromRenderer::Kept { documents, .. } => self.renderer_keeps(&documents),
            FromRenderer::DevTools(message) => {
                self.devtools_event(match message {
                    DevToolsOut::Reply { request, result } => {
                        rustomium_devtools::TabEvent::Reply { request, result }
                    }
                    DevToolsOut::Event {
                        session,
                        method,
                        params,
                    } => rustomium_devtools::TabEvent::Event {
                        session,
                        method,
                        params,
                    },
                });
            }
        }
    }

    /// The document changed its URL to `url`: a new entry, unless `replace`.
    fn url_changed(&mut self, url: &str, replace: bool) {
        match self.history.current_mut().filter(|_| replace) {
            Some(e) => e.url = url.to_owned(),
            None => self.history.push_same_document(url, self.last_scroll.1),
        }
    }

    /// The document is at `url` now.
    fn same_document(&mut self, url: String, out: &mut Vec<TabUpdate>) {
        self.devtools_event(rustomium_devtools::TabEvent::SameDocument { url: url.clone() });
        self.url.clone_from(&url);
        out.push(TabUpdate::Url(url));
    }

    /// Records an event for DevTools sessions (only while the remote
    /// debugging server runs).
    fn devtools_event(&mut self, event: rustomium_devtools::TabEvent) {
        if crate::devtools::active() && self.devtools.len() < 100_000 {
            self.devtools.push(event);
        }
    }

    /// Makes this tab show the built-in developer tools (before its first
    /// navigation): its renderers get the host bridge, page messages
    /// arrive as [`TabUpdate::DevTools`], and it never navigates away
    /// from `rustomium://devtools`.
    pub(crate) fn set_devtools_frontend(&mut self) {
        self.frontend = true;
    }

    /// Whether this tab shows the developer tools.
    pub(crate) fn is_devtools_frontend(&self) -> bool {
        self.frontend
    }

    /// Whether a host bridge message from the document at `url` comes
    /// from this tab's developer tools page: a frontend tab showing
    /// `rustomium://devtools`, in a renderer locked to internal pages.
    fn frontend_document(&self, url: &str) -> bool {
        use rustomium_features::devtools::is_devtools_url;
        self.frontend
            && is_devtools_url(url)
            && is_devtools_url(&self.url)
            && self
                .renderer
                .as_ref()
                .and_then(RendererHandle::site_lock)
                .is_some_and(|l| *l == SiteLock::Opaque)
    }

    /// Posts protocol messages (a JSON array) to the developer tools page.
    pub(crate) fn devtools_post(&mut self, data: String) {
        if self.frontend {
            self.send_existing(ToRenderer::PostMessage { data });
        }
    }

    /// Takes the events for DevTools sessions.
    pub(crate) fn take_devtools_events(&mut self) -> Vec<rustomium_devtools::TabEvent> {
        std::mem::take(&mut self.devtools)
    }

    /// Sends a DevTools command to the renderer; `false` if there is none.
    pub(crate) fn devtools_send(
        &mut self,
        session: u64,
        request: u64,
        method: &str,
        params: String,
    ) -> bool {
        match self.renderer.as_ref() {
            Some(r) => {
                r.send(ToRenderer::DevTools {
                    session,
                    request,
                    method: method.to_owned(),
                    params,
                });
                true
            }
            None => false,
        }
    }

    /// The navigation in flight (DevTools loader ids).
    pub(crate) fn pending_navigation(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.0.0)
    }

    /// The latest frame of the page.
    pub(crate) fn last_frame(&self) -> Option<&Arc<Frame>> {
        self.last_frame.as_ref()
    }

    /// The viewport.
    pub(crate) fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// The scroll offset last reported to the renderer.
    pub(crate) fn scroll(&self) -> (f32, f32) {
        self.last_scroll
    }

    /// How many renderers this tab has started (tests check that moving a
    /// tab between windows keeps its renderer; answers to page requests
    /// only go to the renderer that asked).
    pub(crate) fn renderer_starts(&self) -> u64 {
        self.renderer_starts
    }

    /// Whether the tab has a running renderer.
    #[cfg(test)]
    pub(crate) fn has_renderer(&self) -> bool {
        self.renderer.is_some()
    }

    /// The renderer's OS process id (out-of-process renderers).
    pub(crate) fn renderer_pid(&self) -> Option<u32> {
        self.renderer.as_ref().and_then(RendererHandle::pid)
    }

    /// The running renderer.
    pub(crate) fn renderer(&self) -> Option<&RendererHandle> {
        self.renderer.as_ref()
    }

    /// The network service this tab's renderers connect to.
    pub(crate) fn net(&self) -> &NetClient {
        &self.net
    }

    /// Frames received from this tab's renderers so far.
    pub(crate) fn frames_presented(&self) -> u64 {
        self.frames_presented
    }

    /// The renderer's last task manager figures: script heap estimate and
    /// frame origins (see [`Tab::request_task_stats`]).
    pub(crate) fn task_stats(&self) -> Option<&(Option<u64>, Vec<String>)> {
        self.task_stats.as_ref()
    }

    /// Asks the renderer for its task manager figures (answered through
    /// [`Tab::poll`]).
    pub(crate) fn request_task_stats(&mut self) {
        self.send_existing(ToRenderer::TaskStats);
        self.request_frame_stats();
    }

    /// Replaces the content of element `element` of the page, if the tab
    /// shows the task manager (the live table of `rustomium://tasks`).
    pub(crate) fn update_task_manager(&mut self, element: &str, html: String) {
        if self.shows_internal_page("rustomium://tasks") {
            self.send_existing(ToRenderer::UpdateInternalPage {
                element: element.to_owned(),
                html,
            });
        }
    }

    /// Whether the tab shows the internal page at `prefix` (in an
    /// internal page renderer).
    fn shows_internal_page(&self, prefix: &str) -> bool {
        self.renderer
            .as_ref()
            .and_then(RendererHandle::site_lock)
            .is_some_and(|l| *l == SiteLock::Opaque)
            && self
                .url
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
    }

    /// Ends the renderer process at once (the task manager's "End
    /// process"); the next [`Tab::poll`] reports the crash (sad tab).
    pub(crate) fn end_renderer(&mut self) {
        if let Some(r) = self.renderer.as_ref() {
            eprintln!(
                "rustomium: ending the renderer of tab {} ({}) from the task manager",
                self.id, self.url
            );
            r.terminate();
        }
    }

    /// Shuts the renderer down without blocking the caller.
    /// Ends a tab that another tab with the same id replaces (the print
    /// preview): like [`Tab::close`], but the id stays registered.
    pub(crate) fn discard(mut self) {
        self.retire_all_frames();
        self.drop_all_parked();
        self.drop_all_frame_sets();
        if let Some(r) = self.renderer.take() {
            retire(r);
        }
    }

    /// Replaces element `element` of internal page `prefix` if the tab
    /// shows it.
    pub(crate) fn update_internal_page(&mut self, prefix: &str, element: &str, html: String) {
        if self.shows_internal_page(prefix.trim_end_matches('/')) {
            self.send_existing(ToRenderer::UpdateInternalPage {
                element: element.to_owned(),
                html,
            });
        }
    }

    pub(crate) fn close(mut self) {
        crate::partition::tab_closed(self.id);
        self.retire_all_frames();
        self.drop_all_parked();
        self.drop_all_frame_sets();
        if let Some(r) = self.renderer.take() {
            // The network service stays until the page sent its last
            // requests (a private session ends with its last window).
            retire_with(r, Some(self.net.clone()));
        }
    }
}

/// Renderers shutting down.
static RETIRING: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static RETIRED: std::sync::Condvar = std::sync::Condvar::new();

/// The browser exits: waits, `limit` at most, for the renderers shutting
/// down (their pages get their last events, and send their last requests).
pub(crate) fn wait_retired(limit: Duration) {
    let retiring = RETIRING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = RETIRED.wait_timeout_while(retiring, limit, |n| *n > 0);
}

/// How often browsing data was cleared.
pub(crate) static CLEARED: AtomicU64 = AtomicU64::new(0);

/// Shuts a renderer down without blocking the caller.
fn retire(renderer: RendererHandle) {
    retire_with(renderer, None);
}

/// [`retire`], keeping `net` until the renderer is gone.
fn retire_with(renderer: RendererHandle, net: Option<NetClient>) {
    let count = |up: bool| {
        let mut n = RETIRING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = if up { *n + 1 } else { n.saturating_sub(1) };
        RETIRED.notify_all();
    };
    count(true);
    crate::broadcast::renderer_gone(renderer.id());
    crate::media::renderer_gone(renderer.id());
    let _ = std::thread::Builder::new()
        .name("rustomium-renderer-shutdown".into())
        .spawn(move || {
            // A stuck renderer never reads the request: do not let it run
            // (and burn a core) forever.
            renderer.shutdown_within(Duration::from_secs(5));
            drop(net);
            count(false);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Site isolation: a navigation to another site gets a new renderer
    /// locked to that site; same-site navigations keep it.
    #[test]
    fn cross_site_navigation_swaps_the_renderer() {
        let net = NetClient::launch_in_process(rustomium_net::NetConfig::default()).unwrap();
        let options = RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        };
        let mut tab = Tab::new(1, net, None, options, Viewport::default());
        assert!(
            tab.renderer.is_none(),
            "no renderer before the first navigation"
        );
        let lock = |t: &Tab| t.renderer.as_ref().and_then(|r| r.site_lock().cloned());
        tab.navigate("https://a.example.com/x", NavAction::Push, 0.0);
        assert_eq!(
            lock(&tab),
            Some(SiteLock::Site("https://example.com".into()))
        );
        tab.navigate("https://b.example.com/y", NavAction::Push, 0.0);
        assert_eq!(
            lock(&tab),
            Some(SiteLock::Site("https://example.com".into()))
        );
        tab.navigate("https://other.test/", NavAction::Push, 0.0);
        assert_eq!(
            lock(&tab),
            Some(SiteLock::Site("https://other.test".into()))
        );
        tab.navigate("data:text/html,hi", NavAction::Push, 0.0);
        assert_eq!(lock(&tab), Some(SiteLock::Opaque));
        tab.close();
    }

    #[test]
    fn page_navigation_policy() {
        assert!(allowed_page_navigation(
            "https://a.example/",
            "https://b.example/"
        ));
        assert!(!allowed_page_navigation(
            "https://a.example/",
            "file:///etc/passwd"
        ));
        assert!(allowed_page_navigation("file:///a.html", "file:///b.html"));
        assert!(!allowed_page_navigation(
            "https://a.example/",
            "rustomium://newtab/"
        ));
        assert!(allowed_page_navigation(
            "rustomium://newtab/",
            "https://example.com/"
        ));
        assert!(!allowed_page_navigation(
            "https://a.example/",
            "javascript:alert(1)"
        ));
        assert!(same_origin("https://a.example/x", "https://a.example/y?z"));
        assert!(!same_origin("https://a.example/x", "https://b.example/x"));
    }

    /// A renderer that stops answering probes counts as unresponsive after
    /// a while; a slow script keeps its own notice until Stop failed.
    #[test]
    fn unresponsive_renderers_are_detected() {
        let now = Instant::now();
        let mut p = Probe::default();
        assert!(!p.unresponsive(now));
        p.sent = Some(now);
        assert!(!p.unresponsive(now + Duration::from_secs(1)));
        assert!(p.unresponsive(now + UNRESPONSIVE_AFTER));
        p.slow_script = true;
        assert!(!p.unresponsive(now + UNRESPONSIVE_AFTER));
        p.stop_sent = Some(now + Duration::from_secs(6));
        assert!(!p.unresponsive(now + Duration::from_secs(7)));
        assert!(p.unresponsive(now + Duration::from_secs(6) + STOP_GRACE));
        // Messages from the renderer show that it is busy, not stuck.
        let p = Probe {
            sent: Some(now),
            heard: Some(now + Duration::from_secs(4)),
            ..Probe::default()
        };
        assert!(!p.unresponsive(now + Duration::from_secs(8)));
        assert!(p.unresponsive(now + Duration::from_secs(9)));
    }

    /// Stop on a silent renderer is sent to it first; only a Stop after the
    /// grace period, with the renderer still silent, terminates it. (Stop
    /// pressed twice on a page busy with one script task after another
    /// used to replace the page with the crash page.)
    #[test]
    fn stop_terminates_only_a_renderer_silent_after_a_stop() {
        let now = Instant::now();
        let s = Duration::from_secs;
        let mut p = Probe {
            sent: Some(now),
            ..Probe::default()
        };
        // Busy for 6 s without a slow-script notice (shorter tasks).
        assert!(p.silent(now + s(6)) && !p.stop_terminates(now + s(6)));
        p.stop_sent = Some(now + s(6));
        assert!(!p.unresponsive(now + s(7)) && !p.stop_terminates(now + s(7)));
        // Still silent after the grace period: stuck.
        assert!(p.stop_terminates(now + s(6) + STOP_GRACE));
        // The stopped slow script ended (its notice went away, clearing the
        // Stop) and the next task runs: a Stop then is sent, not fatal.
        let p = Probe {
            sent: Some(now),
            heard: Some(now + s(7)),
            ..Probe::default()
        };
        assert!(!p.stop_terminates(now + s(10)));
        assert!(!p.stop_terminates(now + s(13)));
    }
}
