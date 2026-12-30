//! A tab's out-of-process iframes (docs/design-oopif.md, D-26): starting
//! and retiring frame processes, routing frame messages, splicing frames
//! into the page's picture and routing input to them.
//!
//! The decisions that need no process (splicing, placement, validation)
//! are in [`crate::frame_tree`].

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rustomium_base::load_timing::unix_us;
use rustomium_bindings::oopif::FrameElement;
use rustomium_bindings::state::Sandbox;
use rustomium_gfx::{Point, Rect};
use rustomium_net::{Initiator, SiteLock};
use rustomium_renderer::protocol::{
    CrossMessage, DownloadBody, FrameContext, PageReply, ReplicatedFrame, Submission,
};
use rustomium_renderer::{
    ClickModifiers, Disposition, Frame, FromRenderer, LoadState, MouseButton, NavigationId,
    RendererHandle, ToRenderer, Viewport,
};

use super::{
    DOWNLOAD_WINDOW, MAX_PAGE_DOWNLOADS, Request, Tab, TabUpdate, allowed_page_navigation, retire,
};
use crate::frame_tree::{self, Composer, FrameContent, FrameNode, MAX_FRAME_DEPTH, Placement};
use crate::window::secure_origin;

/// A renderer's answer to the task manager: script heap, frame origins.
pub(crate) type TaskStats = (Option<u64>, Vec<String>);

/// Frame processes running in the browser (all tabs).
static FRAME_PROCESSES: AtomicUsize = AtomicUsize::new(0);

/// Whether out-of-process iframes are on (`RUSTOMIUM_OOPIF=0` turns them
/// off: frames stay in their embedder's process, the P3 behaviour).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_OOPIF").is_none_or(|v| v != "0"))
}

/// Whether `RUSTOMIUM_TRACE_OOPIF` asks for a trace of frame processes,
/// frame messages and navigations on standard error.
pub(crate) fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_TRACE_OOPIF").is_some_and(|v| !v.is_empty()))
}

/// Most frame processes for this machine (see
/// [`frame_tree::max_frame_processes`]); `RUSTOMIUM_MAX_FRAME_PROCESSES`
/// overrides it (tests, low-memory experiments).
pub(crate) fn frame_process_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("RUSTOMIUM_MAX_FRAME_PROCESSES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(
                || frame_tree::max_frame_processes(rustomium_ipc::os::physical_memory()),
            )
    })
}

/// One out-of-process frame of the tab.
pub(crate) struct ChildFrame {
    pub(crate) node: FrameNode,
    /// The frame's renderer (`None` after a crash: the sad frame shows).
    pub(crate) renderer: Option<RendererHandle>,
    /// Its site lock.
    pub(crate) lock: SiteLock,
    /// The URL of its current (or loading) document.
    pub(crate) url: String,
    sandbox: Option<String>,
    /// The iframe's `allow` attribute (permissions policy).
    pub(crate) allow: Option<String>,
    /// The origins of the documents it is in, its parent's first.
    ancestors: Vec<String>,
    /// What the embedding page's policies say about its navigations.
    csp: Option<Box<rustomium_csp::Guard>>,
    element: FrameElement,
    next_nav: u64,
    /// How many of its navigations but the first the embedder asked for.
    asked: u64,
    /// The navigation its document is of.
    committed: Option<NavigationId>,
    /// It had no document in any process of its own yet: the embedder still
    /// has the one from before.
    fresh: bool,
    /// What its last navigation was asked for with, if not by the page it
    /// is in for its `src`.
    request: Option<Request>,
    /// Its newest picture.
    last: Option<Arc<Frame>>,
    /// Its document's scroll offset (it scrolls itself and reports it).
    scroll: (f32, f32),
    /// The viewport size last sent.
    size_sent: Option<(f32, f32, f32, bool)>,
    visibility_sent: Option<Option<[f32; 4]>>,
    crashed: bool,
    /// Video players its last picture shows.
    pub(crate) video_players: Vec<u64>,
    /// Its answer to the task manager's question.
    pub(crate) task_stats: Option<(Option<u64>, Vec<String>)>,
    /// When the user last pressed a button or key in the frame (transient
    /// activation), and whether they ever did (sticky activation); the
    /// browser's own record, for top navigations (D-26/Q4).
    activated_at: Option<std::time::Instant>,
    ever_activated: bool,
}

impl ChildFrame {
    fn renderer_id(&self) -> Option<u64> {
        self.renderer.as_ref().map(RendererHandle::id)
    }

    /// Ends the frame's process.
    pub(super) fn stop(&mut self) {
        if let Some(r) = self.renderer.take() {
            FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
            retire(r);
        }
    }

    pub(super) fn end(mut self) {
        self.stop();
    }
}

/// Has `r` load `url` for `request`.
fn load(r: &RendererHandle, id: NavigationId, url: &str, request: Option<&Request>) {
    let post = request.and_then(|q| q.announce(r, id, url));
    r.send(post.unwrap_or_else(|| ToRenderer::Navigate {
        id,
        url: url.to_owned(),
    }));
}

/// The ASCII origin of `url` (`null` if opaque).
fn origin_of(url: &str) -> String {
    rustomium_url::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| "null".into())
}

/// What renderers of web pages are told of the browser.
fn browser_settings() -> rustomium_renderer::protocol::EmbedderSettings {
    rustomium_renderer::protocol::EmbedderSettings {
        video_windows: crate::window::pip::available(),
        // (Neither has a headless browser.)
        speech: crate::window::pip::available() && crate::speech::available(),
        desktop: crate::window::eyedropper::available() && crate::idle::available(),
        ..Default::default()
    }
}

impl Tab {
    /// The main renderer's id.
    pub(crate) fn main_id(&self) -> Option<u64> {
        self.renderer.as_ref().map(RendererHandle::id)
    }

    /// The window id of the tab's top-level window.
    pub(super) fn top_window(&self) -> u64 {
        self.main_id().map_or(0, frame_tree::id_base)
    }

    /// The renderer with id `id` (the main one or a frame's).
    fn renderer_by_id(&self, id: u64) -> Option<&RendererHandle> {
        if self.main_id() == Some(id) {
            return self.renderer.as_ref();
        }
        self.frames
            .iter()
            .filter_map(|f| f.renderer.as_ref())
            .find(|r| r.id() == id)
    }

    /// The root window id of renderer `id` (its frame's id; the top window
    /// for the main renderer).
    fn root_of(&self, id: u64) -> Option<u64> {
        if self.main_id() == Some(id) {
            return Some(frame_tree::id_base(id));
        }
        self.frames
            .iter()
            .find(|f| f.renderer_id() == Some(id))
            .map(|f| f.node.window)
    }

    /// The renderer that hosts window `window`.
    fn renderer_of_window(&self, window: u64) -> Option<u64> {
        if let Some(f) = self.frames.iter().find(|f| f.node.window == window) {
            return f.renderer_id();
        }
        let owner = frame_tree::range_owner(window);
        self.renderer_by_id(owner).map(RendererHandle::id)
    }

    fn nodes(&self) -> Vec<FrameNode> {
        self.frames.iter().map(|f| f.node.clone()).collect()
    }

    fn send_to(&self, renderer: u64, msg: ToRenderer) {
        if let Some(r) = self.renderer_by_id(renderer) {
            r.send(msg);
        }
    }

    fn frame_mut(&mut self, window: u64) -> Option<&mut ChildFrame> {
        self.frames.iter_mut().find(|f| f.node.window == window)
    }

    /// Prepares a new main renderer for out-of-process iframes.
    pub(super) fn setup_main_renderer(&self, r: &RendererHandle) {
        if !self.frontend {
            r.send(ToRenderer::Embedder(browser_settings()));
        }
        if !enabled() || self.frontend {
            return;
        }
        r.send(ToRenderer::FrameSetup {
            id_base: frame_tree::id_base(r.id()),
        });
        if self.ax_enabled {
            r.send(ToRenderer::Accessibility(
                rustomium_accessibility::AxRequest::Enable(true),
            ));
        }
        crate::broadcast::register_frame_renderer(r, None);
    }

    /// The tab's frames as every renderer knows them.
    fn replicated(&self) -> Vec<ReplicatedFrame> {
        self.frames
            .iter()
            .map(|f| ReplicatedFrame {
                window: f.node.window,
                parent: f.node.parent,
                name: f.node.name.clone(),
                origin: f.node.origin.clone(),
            })
            .collect()
    }

    /// Sends the frame tree to every renderer of the tab.
    fn send_tree(&self) {
        let tree = self.replicated();
        if let Some(r) = &self.renderer {
            r.send(ToRenderer::FrameTree(tree.clone()));
        }
        for f in &self.frames {
            if let Some(r) = &f.renderer {
                r.send(ToRenderer::FrameTree(tree.clone()));
            }
        }
    }

    /// `getUserMedia()` (and `getDisplayMedia()` with a picker without UI)
    /// of an out-of-process frame (WebRTC v3): allowed
    /// when the iframe's `allow` attribute delegates the permission to
    /// the frame's committed origin and the **top-level** origin holds it
    /// (permission delegation, as Chrome); no prompt is shown for frames
    /// yet (a top-level page must have been granted it). The devices open
    /// for the frame's renderer; the answer arrives through the capture
    /// poll. Returns an immediate answer.
    fn frame_media(
        &mut self,
        sender: u64,
        window: u64,
        id: u64,
        origin: &str,
        request: &rustomium_media::capture::request::CaptureRequest,
    ) -> Option<rustomium_renderer::protocol::PageReply> {
        use rustomium_media::capture::request::CaptureError;
        use rustomium_renderer::protocol::PageReply;
        let denied = Some(PageReply::Media(Err(CaptureError::denied())));
        let f = self.frames.iter().find(|f| f.node.window == window)?;
        let top = origin_of(&self.url);
        let names = crate::capture::permissions_of(request);
        let delegated = f.node.origin == origin
            && names.iter().all(|n| {
                rustomium_bindings::browser::allow_delegates(f.allow.as_deref(), n, origin)
            });
        // Screen capture needs the picker, which frames do not show yet:
        // only a picker without UI grants it.
        let granted = crate::capture::fake_ui() == Some(true)
            || (crate::capture::fake_ui().is_none()
                && !request.is_display()
                && names
                    .iter()
                    .all(|n| crate::capture::granted(self.partition, &top, n)));
        if !delegated || !granted {
            return denied;
        }
        let r = self.renderer_by_id(sender)?;
        let waker = self.waker.clone()?;
        if !crate::media::ensure_host(r, &self.net, self.id) {
            return denied;
        }
        crate::capture::open(
            self.id,
            sender,
            id,
            origin.to_owned(),
            request.clone(),
            waker,
        );
        None
    }

    /// Whether the tab's page may have the position: a secure context whose
    /// site the user allowed it.
    fn may_locate(&self) -> bool {
        let top = origin_of(&self.url);
        secure_origin(&top)
            && crate::profile::permission(self.partition, &top, "geolocation").as_deref()
                == Some("granted")
    }

    /// Whether the frame `window` in the renderer `sender` may have it: its
    /// `allow` attribute delegates the page's permission.
    fn frame_may_locate(&self, window: u64) -> bool {
        self.may_locate()
            && self.frames.iter().any(|f| {
                let origin = &f.node.origin;
                f.node.window == window
                    && secure_origin(origin)
                    && rustomium_bindings::browser::allow_delegates(
                        f.allow.as_deref(),
                        "geolocation",
                        origin,
                    )
            })
    }

    /// The tab's page waits for a position (`active`) or no longer does.
    pub(crate) fn watch_position(
        &mut self,
        active: bool,
        high: bool,
        waker: &rustomium_renderer::Waker,
    ) {
        let Some(renderer) = self.main_id() else {
            return;
        };
        self.watch_position_in(renderer, active, self.may_locate(), high, waker);
    }

    fn watch_position_in(
        &mut self,
        renderer: u64,
        active: bool,
        allowed: bool,
        high: bool,
        waker: &rustomium_renderer::Waker,
    ) {
        crate::geolocation::watch(self.id, renderer, active && allowed, high, waker);
        if active && !allowed {
            let denied = Err(rustomium_bindings::geolocation::GeoError::Denied);
            self.reply_to_renderer(renderer, 0, PageReply::Geolocation(denied));
        }
    }

    /// Sends a position to the renderer that waits for it (or that the user
    /// denied it meanwhile).
    pub(crate) fn position(&mut self, renderer: u64, reading: crate::geolocation::Reading) {
        let reading = if self.may_locate() {
            reading
        } else {
            Err(rustomium_bindings::geolocation::GeoError::Denied)
        };
        self.reply_to_renderer(renderer, 0, PageReply::Geolocation(reading));
    }

    /// Whether `renderer` is one of this tab's.
    pub(crate) fn owns_renderer(&self, renderer: u64) -> bool {
        self.main_id() == Some(renderer) || self.renderer_by_id(renderer).is_some()
    }

    /// Sends `reply` to the renderer `renderer` of this tab (its main one
    /// or a frame's); `false` if the tab has no such renderer.
    pub(crate) fn reply_to_renderer(
        &mut self,
        renderer: u64,
        id: u64,
        reply: rustomium_renderer::protocol::PageReply,
    ) -> bool {
        if self.main_id() == Some(renderer) {
            self.page_reply(id, reply);
            return true;
        }
        if self.renderer_by_id(renderer).is_none() {
            return false;
        }
        self.send_to(renderer, ToRenderer::PageReply { id, reply });
        true
    }

    /// A renderer asks for an out-of-process frame. `Err`: it lied.
    #[allow(clippy::too_many_arguments)]
    fn create_frame(
        &mut self,
        sender: u64,
        frame: u64,
        element: FrameElement,
        parent: u64,
        url: String,
        name: String,
        sandbox: Option<String>,
        allow: Option<String>,
        mut ancestors: Vec<String>,
        csp: Option<Box<rustomium_csp::Guard>>,
        submission: Option<Box<Submission>>,
    ) -> Result<(), String> {
        if tracing() {
            eprintln!(
                "rustomium oopif: renderer {sender} creates frame {frame:#x} ({name:?}) of {parent:#x}: {url}"
            );
        }
        let nodes = self.nodes();
        let sender_root = self.root_of(sender);
        frame_tree::check_create(&nodes, sender, sender_root, frame, parent, &url)?;
        let lock = SiteLock::for_url_str(&url);
        if self
            .renderer_by_id(sender)
            .and_then(RendererHandle::site_lock)
            == Some(&lock)
        {
            return Err("out-of-process frame of the renderer's own site".into());
        }
        let depth = {
            let mut d = 0;
            let mut cur = self.frames.iter().find(|f| f.renderer_id() == Some(sender));
            while let Some(f) = cur {
                d += 1;
                if d > MAX_FRAME_DEPTH {
                    break;
                }
                cur = self
                    .frames
                    .iter()
                    .find(|g| g.renderer_id() == Some(f.node.embedder));
            }
            d
        };
        // (Those of kept pages give way.)
        while FRAME_PROCESSES.load(Ordering::Relaxed) >= frame_process_limit() {
            if !self.drop_oldest_frames() {
                break;
            }
        }
        let full = FRAME_PROCESSES.load(Ordering::Relaxed) >= frame_process_limit()
            || depth >= MAX_FRAME_DEPTH;
        if full {
            eprintln!(
                "rustomium: tab {}: frame {url} stays in its embedder's process (process limit)",
                self.id
            );
            self.send_to(sender, ToRenderer::RemoteFrameRefused { frame, submission });
            return Ok(());
        }
        // A renderer cannot hide the tab's page from the frame.
        let top_origin = origin_of(&self.url);
        if ancestors.last().is_none_or(|a| *a != top_origin) {
            ancestors.push(top_origin);
        }
        let node = FrameNode {
            window: frame,
            parent,
            embedder: sender,
            name,
            origin: "null".into(),
        };
        self.frames.push(ChildFrame {
            node,
            renderer: None,
            lock: lock.clone(),
            url: url.clone(),
            sandbox,
            allow,
            ancestors,
            csp,
            element,
            next_nav: 1,
            asked: 0,
            committed: None,
            fresh: true,
            request: None,
            last: None,
            scroll: (0.0, 0.0),
            size_sent: None,
            visibility_sent: None,
            crashed: false,
            video_players: Vec::new(),
            task_stats: None,
            activated_at: None,
            ever_activated: false,
        });
        let request = (submission.clone()).map(|s| self.submitted_by(sender, *s));
        if !self.start_frame(frame, lock, &url, request) {
            // No process: the embedder keeps the frame after all.
            self.frames.retain(|f| f.node.window != frame);
            self.send_to(sender, ToRenderer::RemoteFrameRefused { frame, submission });
        }
        self.send_tree();
        Ok(())
    }

    /// Starts (or restarts) the process of frame `window` for `lock` and
    /// navigates it to `url`. Returns whether a process runs.
    /// `request`: what for, if not for the page the frame is in.
    fn start_frame(
        &mut self,
        window: u64,
        lock: SiteLock,
        url: &str,
        request: Option<Request>,
    ) -> bool {
        let started = unix_us();
        let top_lock = self
            .renderer
            .as_ref()
            .and_then(RendererHandle::site_lock)
            .cloned()
            .unwrap_or(SiteLock::Opaque);
        let top_origin = origin_of(&self.url);
        let (top, tree) = (self.top_window(), self.replicated());
        // The embedding document's origin is the frame's referrer.
        let embedder = self
            .frames
            .iter()
            .find(|f| f.node.window == window)
            .map(|f| f.node.embedder);
        let embedder_url = self
            .frames
            .iter()
            .find(|f| f.renderer_id().is_some() && f.renderer_id() == embedder)
            .map_or_else(|| self.url.clone(), |f| f.url.clone());
        let referrer = match origin_of(&embedder_url).as_str() {
            "null" => String::new(),
            o => format!("{o}/"),
        };
        let viewport = self.viewport;
        let screen = self.screen_info();
        let hidden = self.hidden;
        let r = match crate::process::spawn_frame_renderer(
            &self.net,
            lock.clone(),
            top_lock.clone(),
            self.options,
            self.waker.clone(),
            self.id,
            self.partition,
        ) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rustomium: cannot start a frame renderer: {e}");
                return false;
            }
        };
        FRAME_PROCESSES.fetch_add(1, Ordering::Relaxed);
        r.send(ToRenderer::Embedder(browser_settings()));
        let Some(f) = self.frame_mut(window) else {
            retire(r);
            FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
            return false;
        };
        f.lock = lock.clone();
        f.url = url.to_owned();
        f.crashed = false;
        f.last = None;
        f.scroll = (0.0, 0.0);
        let (w, h) = f.size_sent.map_or((300.0, 150.0), |s| (s.0, s.1));
        f.size_sent = None;
        f.visibility_sent = None;
        r.send(ToRenderer::FrameSetup {
            id_base: frame_tree::id_base(r.id()),
        });
        r.send(ToRenderer::FrameContext(FrameContext {
            window,
            parent: f.node.parent,
            top,
            name: f.node.name.clone(),
            element: if f.fresh {
                f.element
            } else {
                FrameElement::Frame
            },
            sandbox: f.sandbox.clone(),
            allow: f.allow.clone(),
            top_origin,
            referrer,
            ancestors: f.ancestors.clone(),
            csp: f.csp.clone(),
        }));
        r.send(ToRenderer::FrameTree(tree));
        crate::broadcast::register_frame_renderer(&r, Some(&top_lock));
        if let Some(m) = crate::broadcast::connect_message(r.site_lock()) {
            r.send(m);
        }
        r.send(ToRenderer::Resize(
            Viewport {
                width: w,
                height: h,
                scale: viewport.scale,
                dark: viewport.dark,
            }
            .sanitized(),
        ));
        r.send(ToRenderer::Screen(screen));
        if hidden {
            r.send(ToRenderer::SetHidden(true));
        }
        // Stored permission decisions are for top-level documents: a
        // frame gets none (and its prompts are denied, see `child_message`).
        r.send(ToRenderer::Permissions(Vec::new()));
        let id = NavigationId(f.next_nav);
        f.next_nav += 1;
        r.send(ToRenderer::NavigationStart(started));
        load(&r, id, url, request.as_ref());
        f.request = request;
        f.renderer = Some(r);
        true
    }

    /// Ends the process of frame `window` and of the frames inside it, and
    /// forgets them (`keep`: the frame itself stays, without a process).
    fn retire_frames(&mut self, window: u64, keep: bool) {
        if tracing() {
            eprintln!("rustomium oopif: frame {window:#x} retired");
        }
        let nodes = self.nodes();
        let renderer_of = |w: u64| {
            self.frames
                .iter()
                .find(|f| f.node.window == w)
                .and_then(ChildFrame::renderer_id)
        };
        let gone = frame_tree::subtree(&nodes, window, &renderer_of);
        for w in &gone {
            if let Some(f) = self.frame_mut(*w)
                && let Some(r) = f.renderer.take()
            {
                FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
                retire(r);
            }
        }
        self.frames
            .retain(|f| !gone.contains(&f.node.window) || (keep && f.node.window == window));
        if self.focused_frame.is_some_and(|f| gone.contains(&f)) {
            self.focused_frame = None;
        }
        if self.hovered_frame.is_some_and(|f| gone.contains(&f)) {
            self.hovered_frame = None;
        }
        if self.captured_frame.is_some_and(|f| gone.contains(&f)) {
            self.captured_frame = None;
        }
        self.send_tree();
    }

    /// The frames embedded by renderer `renderer`'s previous document are
    /// gone (it committed a new one).
    fn document_replaced(&mut self, renderer: u64) {
        let roots: Vec<u64> = self
            .frames
            .iter()
            .filter(|f| f.node.embedder == renderer)
            .map(|f| f.node.window)
            .collect();
        for w in roots {
            self.retire_frames(w, false);
        }
    }

    /// The tab's frames, which are not shown any more.
    pub(super) fn take_frames(&mut self) -> Vec<ChildFrame> {
        self.focused_frame = None;
        self.hovered_frame = None;
        self.captured_frame = None;
        self.placements.clear();
        let frames = std::mem::take(&mut self.frames);
        if !frames.is_empty() {
            self.send_tree();
        }
        frames
    }

    /// Shows the frames of a kept page again; their processes are gone if
    /// they are `stopped`.
    pub(super) fn show_frames(&mut self, frames: Vec<ChildFrame>, stopped: bool) {
        self.frames = frames;
        if stopped {
            // The page's own frames load again, and those in them with them.
            let main = self.main_id();
            self.frames.retain(|f| Some(f.node.embedder) == main);
            let again: Vec<_> = (self.frames.iter())
                .map(|f| (f.node.window, f.lock.clone(), f.url.clone()))
                .collect();
            for (window, lock, url) in again {
                if !self.start_frame(window, lock, &url, None)
                    && let Some(f) = self.frame_mut(window)
                {
                    f.crashed = true;
                }
            }
        } else {
            let screen = self.screen_info();
            for r in self.frames.iter().filter_map(|f| f.renderer.as_ref()) {
                r.send(ToRenderer::Screen(screen));
                r.send(ToRenderer::SetHidden(self.hidden));
                r.send(ToRenderer::Accessibility(
                    rustomium_accessibility::AxRequest::Enable(self.ax_enabled),
                ));
                r.send(ToRenderer::Thaw);
            }
        }
        self.send_tree();
        self.compose_pending = true;
    }

    /// Ends every frame process (the tab closes or its renderer is gone).
    pub(super) fn retire_all_frames(&mut self) {
        let roots: Vec<u64> = self.frames.iter().map(|f| f.node.window).collect();
        for w in roots {
            self.retire_frames(w, false);
        }
        self.placements.clear();
    }

    /// Navigates frame `window` to `url` (its embedder changed its `src`,
    /// or the frame navigated itself): in its process if the site stays,
    /// back in its embedder for the embedder's site, else in a new process.
    /// `request`: what for, if not for the page the frame is in.
    fn navigate_frame(&mut self, window: u64, url: &str, request: Option<Request>) {
        if tracing() {
            eprintln!("rustomium oopif: frame {window:#x} navigates to {url}");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            // `data:`/`about:` documents are not cross-site: the embedder
            // takes the frame back.
            if let Some(embedder) = self
                .frames
                .iter()
                .find(|f| f.node.window == window)
                .map(|f| f.node.embedder)
            {
                self.send_to(
                    embedder,
                    ToRenderer::FrameNavigateLocal {
                        frame: window,
                        url: url.to_owned(),
                        submission: request.map(|r| r.into_submission(url)),
                    },
                );
                self.retire_frames(window, false);
            }
            return;
        }
        let lock = SiteLock::for_url_str(url);
        let Some((embedder, same, alive)) = self
            .frames
            .iter()
            .find(|f| f.node.window == window)
            .map(|f| (f.node.embedder, f.lock == lock, f.renderer.is_some()))
        else {
            return;
        };
        let embedder_lock = self
            .renderer_by_id(embedder)
            .and_then(RendererHandle::site_lock)
            .cloned();
        if embedder_lock.as_ref() == Some(&lock) {
            self.send_to(
                embedder,
                ToRenderer::FrameNavigateLocal {
                    frame: window,
                    url: url.to_owned(),
                    submission: request.map(|r| r.into_submission(url)),
                },
            );
            self.retire_frames(window, false);
            return;
        }
        if same && alive {
            // Frames it embedded belong to the document being replaced
            // (retired when the new one commits).
            if let Some(f) = self.frame_mut(window) {
                let id = NavigationId(f.next_nav);
                f.next_nav += 1;
                f.url = url.to_owned();
                if let Some(r) = &f.renderer {
                    r.send(ToRenderer::NavigationStart(unix_us()));
                    load(r, id, url, request.as_ref());
                }
                f.request = request;
            }
            self.tell_busy(window, true);
            return;
        }
        // Another site: a new process (the old one and its frames go).
        let nodes = self.nodes();
        let renderer_of = |w: u64| {
            self.frames
                .iter()
                .find(|f| f.node.window == w)
                .and_then(ChildFrame::renderer_id)
        };
        let inner: Vec<u64> = frame_tree::subtree(&nodes, window, &renderer_of)
            .into_iter()
            .filter(|w| *w != window)
            .collect();
        for w in inner {
            self.retire_frames(w, false);
        }
        if let Some(f) = self.frame_mut(window)
            && let Some(r) = f.renderer.take()
        {
            FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
            retire(r);
        }
        let started = self.start_frame(window, lock, url, request);
        if !started && let Some(f) = self.frame_mut(window) {
            f.crashed = true;
        }
        self.tell_busy(window, started);
        self.send_tree();
    }

    /// The navigation of frame `window` was redirected to another site.
    fn frame_redirected(&mut self, window: u64, url: &str, keeps_body: bool) {
        let Some(f) = self.frames.iter().find(|f| f.node.window == window) else {
            return;
        };
        // (Without a request the page the frame is in started it.)
        let embedder = f.ancestors.first().map_or("null", String::as_str);
        let request = f.request.clone().unwrap_or_else(|| {
            Request::by(Initiator {
                origin: Some(embedder.to_owned()),
                referrer: (embedder != "null").then(|| format!("{embedder}/")),
                user: false,
                ..Initiator::default()
            })
        });
        match request.redirected(keeps_body) {
            Some(request) => self.navigate_frame(window, url, Some(request)),
            None => {
                eprintln!("rustomium: tab {}: too many redirects ({url})", self.id);
                self.tell_busy(window, false);
            }
        }
    }

    /// A window message between renderers. `Err`: the sender lied.
    fn route_message(&mut self, sender: u64, m: CrossMessage) -> Result<(), String> {
        if tracing() {
            eprintln!(
                "rustomium oopif: message {:#x} ({}) -> {:#x} (target origin {}, {} bytes, {} ports)",
                m.source,
                m.source_origin,
                m.target,
                m.target_origin,
                m.payload.len(),
                m.links.len()
            );
        }
        let owns_source =
            frame_tree::range_owner(m.source) == sender || self.root_of(sender) == Some(m.source);
        if !owns_source {
            return Err(format!(
                "window message from window {:#x} it does not host",
                m.source
            ));
        }
        let lock = self
            .renderer_by_id(sender)
            .and_then(RendererHandle::site_lock)
            .cloned();
        let origin_ok = m.source_origin == "null"
            || lock
                .as_ref()
                .is_some_and(|l| l.allows_origin(&m.source_origin));
        if !origin_ok {
            return Err(format!(
                "window message claiming origin {} outside the renderer's lock",
                m.source_origin
            ));
        }
        let Some(target) = self.renderer_of_window(m.target) else {
            // Gone: the ports it carried close.
            crate::broadcast::entangle(sender, &m.links, u64::MAX)?;
            return Ok(());
        };
        let sent = m.links.clone();
        let links = crate::broadcast::entangle(sender, &m.links, target)?;
        if !links.is_empty() {
            // The sender's ports may carry messages now (they waited for
            // their links to exist, see `Cluster::export_ports`).
            for link in sent {
                self.send_to(
                    sender,
                    ToRenderer::Broker(
                        rustomium_renderer::protocol::BrokerEvent::SharedConnected { link },
                    ),
                );
            }
        }
        self.send_to(
            target,
            ToRenderer::FrameMessage(CrossMessage { links, ..m }),
        );
        Ok(())
    }

    /// The download of `url` a renderer locked to `lock` asks for, if it
    /// may start: HTTP(S) and data: only, and a few per page at a time.
    /// `from` is the page the browser knows is there (not what the renderer
    /// claims).
    pub(super) fn download(
        &mut self,
        url: String,
        suggested_name: Option<String>,
        body: Option<Box<DownloadBody>>,
        from: String,
        lock: Option<&SiteLock>,
    ) -> Option<TabUpdate> {
        let now = std::time::Instant::now();
        self.download_times
            .retain(|t| now.duration_since(*t) < DOWNLOAD_WINDOW);
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https" | "data")
            || self.download_times.len() >= MAX_PAGE_DOWNLOADS
        {
            return None;
        }
        self.download_times.push(now);
        // (Nor is a file said to come from where the renderer cannot have
        // it from.)
        let vouched = body.is_none() || lock.is_none_or(|l| *l == SiteLock::for_url_str(&url));
        let web = from.starts_with("http://") || from.starts_with("https://");
        Some(TabUpdate::Download {
            url: if vouched { url } else { from.clone() },
            suggested_name,
            referrer: web.then_some(from),
            body,
        })
    }

    /// The request of a form that renderer `sender` says was submitted.
    fn submitted_by(&self, sender: u64, form: Submission) -> Request {
        let user = if self.main_id() == Some(sender) {
            self.user_activation()
        } else {
            let mut frames = self.frames.iter();
            let f = frames.find(|f| f.renderer_id() == Some(sender));
            f.and_then(|f| f.activated_at)
                .is_some_and(|t| t.elapsed() < super::USER_ACTIVATION)
        };
        let lock = self
            .renderer_by_id(sender)
            .and_then(RendererHandle::site_lock);
        Request::of(form, lock, user)
    }

    /// Frame `window` as the one who starts a navigation.
    fn frame_starts(&self, window: u64) -> Option<Request> {
        let f = self.frames.iter().find(|f| f.node.window == window)?;
        let user = f
            .activated_at
            .is_some_and(|t| t.elapsed() < super::USER_ACTIVATION);
        Some(Request::by(Initiator::document(&f.url, user)))
    }

    /// `NavigateWindow` from renderer `sender`. `Err`: it lied.
    fn navigate_window(
        &mut self,
        sender: u64,
        target: u64,
        url: String,
        replace: bool,
        submission: Option<Box<Submission>>,
        out: &mut Vec<TabUpdate>,
    ) -> Result<(), String> {
        let nodes = self.nodes();
        let top = self.top_window();
        let Some(root) = self.root_of(sender) else {
            return Ok(());
        };
        if let Some(f) = self.frame_mut(target)
            && f.node.embedder == sender
        {
            f.asked += 1;
        }
        if !frame_tree::may_navigate(&nodes, sender, root, top, target) {
            self.tell_busy(target, false);
            // Not an error: a script may name any window it can reach.
            return Ok(());
        }
        let request = submission.map(|s| self.submitted_by(sender, *s));
        if target == top {
            // A frame busting out: only with user activation (or the
            // sandbox's `allow-top-navigation`), as in Chrome (D-26/Q4).
            if let Some(f) = self.frames.iter().find(|f| f.renderer_id() == Some(sender)) {
                let transient = f
                    .activated_at
                    .is_some_and(|t| t.elapsed() < super::USER_ACTIVATION);
                let allowed = rustomium_renderer::protocol::top_navigation_allowed(
                    f.sandbox.as_deref(),
                    f.ever_activated,
                    transient,
                );
                if !allowed {
                    if tracing() {
                        eprintln!(
                            "rustomium oopif: frame {:#x} may not navigate the top window (no user activation)",
                            f.node.window
                        );
                    }
                    return Ok(());
                }
            }
            if allowed_page_navigation(&self.url, &url) {
                let frame = self.frames.iter().find(|f| f.renderer_id() == Some(sender));
                let by = frame
                    .map(|f| f.node.window)
                    .and_then(|w| self.frame_starts(w));
                let by = request.or(by).map(Box::new);
                out.push(TabUpdate::Navigate(url, replace, by));
            }
            return Ok(());
        }
        self.navigate_frame(target, &url, request);
        Ok(())
    }

    /// Handles the OOPIF messages of renderer `sender` (main or frame);
    /// returns the message if it is another one. `Err`: terminate it.
    pub(super) fn frame_request(
        &mut self,
        sender: u64,
        msg: FromRenderer,
        out: &mut Vec<TabUpdate>,
    ) -> Result<Option<FromRenderer>, String> {
        match msg {
            FromRenderer::CreateRemoteFrame {
                frame,
                element,
                parent,
                url,
                name,
                sandbox,
                allow,
                ancestors,
                csp,
                submission,
            } => self.create_frame(
                sender, frame, element, parent, url, name, sandbox, allow, ancestors, csp,
                submission,
            )?,
            FromRenderer::NavigateWindow {
                target,
                url,
                replace,
                submission,
            } => self.navigate_window(sender, target, url, replace, submission, out)?,
            FromRenderer::RemoteFrameDetached { frame } => {
                let owner = self
                    .frames
                    .iter()
                    .find(|f| f.node.window == frame)
                    .map(|f| f.node.embedder);
                if owner == Some(sender) {
                    self.retire_frames(frame, false);
                    self.recompose(out);
                }
            }
            FromRenderer::FrameMessage(m) => self.route_message(sender, m)?,
            other => return Ok(Some(other)),
        }
        Ok(None)
    }

    /// Terminates frame renderer `window` for a violation (sad frame).
    fn kill_frame(&mut self, window: u64, reason: &str, out: &mut [TabUpdate]) {
        eprintln!("rustomium: terminating the frame renderer of {window:#x}: {reason}");
        if let Some(f) = self.frame_mut(window)
            && let Some(r) = f.renderer.take()
        {
            r.terminate();
            FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
            retire(r);
            f.crashed = true;
        }
        self.tell_busy(window, false);
        self.recompose(out);
    }

    /// Reads the frame renderers' messages.
    pub(super) fn poll_frames(&mut self, out: &mut Vec<TabUpdate>) {
        let mut i = 0;
        while i < self.frames.len() {
            let window = self.frames[i].node.window;
            let mut msgs = Vec::new();
            let mut gone = None;
            if let Some(r) = &self.frames[i].renderer {
                loop {
                    match r.try_recv() {
                        Ok(Some(m)) => msgs.push(m),
                        Ok(None) => break,
                        Err(_) => {
                            gone = Some(r.exit_reason(Duration::from_millis(100)));
                            break;
                        }
                    }
                    if msgs.len() > 256 {
                        break;
                    }
                }
            }
            for m in msgs {
                self.child_message(window, m, out);
            }
            if let Some(reason) = gone {
                eprintln!(
                    "rustomium: the frame renderer of {} in tab {} is gone: {}",
                    self.frames.get(i).map_or("", |f| f.url.as_str()),
                    self.id,
                    reason.as_deref().unwrap_or("reason unknown")
                );
                // Its own frames go; it shows the sad frame.
                let inner: Vec<u64> = {
                    let nodes = self.nodes();
                    let renderer_of = |w: u64| {
                        self.frames
                            .iter()
                            .find(|f| f.node.window == w)
                            .and_then(ChildFrame::renderer_id)
                    };
                    frame_tree::subtree(&nodes, window, &renderer_of)
                        .into_iter()
                        .filter(|w| *w != window)
                        .collect()
                };
                for w in inner {
                    self.retire_frames(w, false);
                }
                if let Some(f) = self.frame_mut(window)
                    && let Some(r) = f.renderer.take()
                {
                    FRAME_PROCESSES.fetch_sub(1, Ordering::Relaxed);
                    crate::broadcast::renderer_gone(r.id());
                    crate::media::renderer_gone(r.id());
                    f.crashed = true;
                    f.video_players.clear();
                }
                self.tell_busy(window, false);
                self.recompose(out);
            }
            i += 1;
        }
    }

    /// One message of frame `window`'s renderer.
    fn child_message(&mut self, window: u64, msg: FromRenderer, out: &mut Vec<TabUpdate>) {
        let Some(sender) = self
            .frames
            .iter()
            .find(|f| f.node.window == window)
            .and_then(ChildFrame::renderer_id)
        else {
            return;
        };
        let msg = match self.frame_request(sender, msg, out) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(reason) => {
                self.kill_frame(window, &reason, out);
                return;
            }
        };
        match msg {
            FromRenderer::AxUpdate(update) => out.push(TabUpdate::Accessibility {
                frame: Some(window),
                update,
            }),
            FromRenderer::FrameReady { .. } => {
                let Some(f) = self.frame_mut(window) else {
                    return;
                };
                let Some(r) = &f.renderer else { return };
                let Some(frame) = r.frames().take() else {
                    return;
                };
                match crate::video::check_list(r.id(), &frame.list) {
                    Ok(players) => f.video_players = players,
                    Err(e) => {
                        self.kill_frame(window, &e, out);
                        return;
                    }
                }
                f.last = Some(frame);
                self.frames_presented += 1;
                self.recompose(out);
            }
            FromRenderer::Committed { id, url, error, .. } => {
                let same_doc = self
                    .frames
                    .iter()
                    .find(|f| f.node.window == window)
                    .is_some_and(|f| super::same_document(&f.url, &url));
                if !same_doc {
                    self.document_replaced(sender);
                }
                if let Some(f) = self.frame_mut(window) {
                    // A redirect may have left the site: that document is
                    // loaded again in a process for its site.
                    let moved = !error && SiteLock::for_url_str(&url) != f.lock;
                    f.url = url.clone();
                    (f.committed, f.fresh) = (Some(id), false);
                    // (An error page is nobody's, whatever kept the document
                    // away.)
                    f.node.origin = if error {
                        "null".to_owned()
                    } else {
                        origin_of(&url)
                    };
                    if moved {
                        // (A redirect to another site.)
                        self.frame_redirected(window, &url, false);
                        return;
                    }
                }
                self.send_tree();
            }
            FromRenderer::LoadState {
                state: LoadState::Complete,
                id,
            } => {
                let Some(f) = self.frames.iter().find(|f| f.node.window == window) else {
                    return;
                };
                let embedder = f.node.embedder;
                let latest = id.0 + 1 == f.next_nav;
                let committed = f.committed == Some(id);
                if committed {
                    self.send_to(embedder, ToRenderer::RemoteFrameLoaded { frame: window });
                }
                if !committed && f.fresh && latest {
                    // (No document came of its first navigation.)
                    self.send_to(embedder, ToRenderer::RemoteFrameEmpty { frame: window });
                    self.retire_frames(window, false);
                } else if latest {
                    self.tell_busy(window, false);
                }
            }
            FromRenderer::Download {
                url,
                suggested_name,
                referrer: _,
                body,
            } => {
                let Some(f) = self.frames.iter().find(|f| f.node.window == window) else {
                    return;
                };
                if Sandbox::parse(f.sandbox.as_deref()).allows_downloads() {
                    let (lock, from) = (f.lock.clone(), f.url.clone());
                    out.extend(self.download(url, suggested_name, body, from, Some(&lock)));
                }
            }
            FromRenderer::ScrollTo { x, y } => {
                let Some(f) = self.frame_mut(window) else {
                    return;
                };
                let (dw, dh) = f
                    .last
                    .as_ref()
                    .map_or((0.0, 0.0), |l| (l.document_width, l.document_height));
                let (vw, vh) = f.size_sent.map_or((0.0, 0.0), |s| (s.0, s.1));
                let pos = (
                    x.clamp(0.0, (dw - vw).max(0.0)),
                    y.clamp(0.0, (dh - vh).max(0.0)),
                );
                if pos != f.scroll {
                    f.scroll = pos;
                    if let Some(r) = &f.renderer {
                        r.send(ToRenderer::Scroll { x: pos.0, y: pos.1 });
                    }
                    self.recompose(out);
                }
            }
            FromRenderer::WheelUnhandled { dx, dy } => {
                // Scroll chaining: a frame of the page scrolls the page.
                let embedder = self
                    .frames
                    .iter()
                    .find(|f| f.node.window == window)
                    .map(|f| f.node.embedder);
                if embedder.is_some() && embedder == self.main_id() {
                    out.push(TabUpdate::ScrollBy(dx, dy));
                }
            }
            FromRenderer::Hover(link) if self.hovered_frame == Some(window) => {
                out.push(TabUpdate::Hover(link));
            }
            FromRenderer::Cursor(c) if self.hovered_frame == Some(window) => {
                out.push(TabUpdate::Cursor(c));
            }
            FromRenderer::TakesKeys(b) if self.focused_frame == Some(window) => {
                out.push(TabUpdate::TakesKeys(b));
            }
            // The frame navigates itself.
            FromRenderer::Navigate { url, .. } => {
                let by = self.frame_starts(window);
                self.navigate_frame(window, &url, by);
            }
            FromRenderer::Submit {
                url,
                replace,
                new_tab,
                submission,
            } => {
                let request = self.submitted_by(sender, *submission);
                if !new_tab {
                    self.navigate_frame(window, &url, Some(request));
                } else if allowed_page_navigation(&self.url, &url) {
                    let request = Some(Box::new(request));
                    out.push(super::submitted(url, replace, new_tab, request));
                }
            }
            FromRenderer::RedirectedAway {
                id,
                url,
                keeps_body,
            } => {
                let f = self.frames.iter().find(|f| f.node.window == window);
                // (Not if it is on its way elsewhere by now.)
                if f.is_some_and(|f| id.0 + 1 == f.next_nav) {
                    self.frame_redirected(window, &url, keeps_body);
                }
            }
            FromRenderer::OpenUrl { url, disposition } => match disposition {
                Disposition::CurrentTab => {
                    let by = self.frame_starts(window);
                    self.navigate_frame(window, &url, by);
                }
                _ => {
                    if allowed_page_navigation(&self.url, &url) {
                        let by = self.frame_starts(window).map(Box::new);
                        out.push(TabUpdate::Open(url, disposition, by));
                    }
                }
            },
            FromRenderer::UrlChanged { url, .. } | FromRenderer::Traversed { url, .. } => {
                if let Some(f) = self.frame_mut(window)
                    && super::same_origin(&f.url, &url)
                {
                    f.url = url;
                }
            }
            FromRenderer::WebGlConnect => {
                // WebGL in out-of-process iframes (maps, viewers).
                if let Some(r) = self
                    .frames
                    .iter()
                    .find(|f| f.node.window == window)
                    .and_then(|f| f.renderer.as_ref())
                {
                    crate::webgl::connect(r);
                }
            }
            FromRenderer::Media(request) => {
                let verdict = match self
                    .frames
                    .iter()
                    .find(|f| f.node.window == window)
                    .and_then(|f| f.renderer.as_ref())
                {
                    Some(r) => crate::media::from_renderer(r, &self.net, self.id, request),
                    None => Ok(()),
                };
                if let Err(reason) = verdict {
                    self.kill_frame(window, &reason, out);
                }
            }
            FromRenderer::Broker(request) => {
                let verdict = match self
                    .frames
                    .iter()
                    .find(|f| f.node.window == window)
                    .and_then(|f| f.renderer.as_ref())
                {
                    Some(r) => crate::broadcast::from_renderer(r, request),
                    None => Ok(()),
                };
                if let Err(reason) = verdict {
                    self.kill_frame(window, &reason, out);
                }
            }
            // Permission prompts, fullscreen, file choosers and printing
            // from frames: denied in v1 (no `allow` delegation yet). The
            // keyboard layout too (the `keyboard-map` policy's default
            // allowlist is 'self'); the battery status is not
            // policy-controlled in Chrome.
            FromRenderer::PageRequest { id, request, .. } => {
                use rustomium_renderer::protocol::PageRequest as R;
                if let R::Media { origin, request } = &request {
                    if let Some(reply) = self.frame_media(sender, window, id, origin, request) {
                        self.send_to(sender, ToRenderer::PageReply { id, reply });
                    }
                    return;
                }
                if let R::StopCapture { source } = &request {
                    crate::capture::stop(sender, *source);
                    return;
                }
                if let R::Geolocation {
                    active,
                    high_accuracy,
                } = request
                {
                    let allowed = self.frame_may_locate(window);
                    if let Some(waker) = self.waker.clone() {
                        self.watch_position_in(sender, active, allowed, high_accuracy, &waker);
                    }
                    return;
                }
                if let R::Speech(s) = request {
                    if let Some(waker) = &self.waker {
                        crate::speech::request(self.id, sender, s, waker);
                    }
                    return;
                }
                // (Only for the page itself.)
                if let R::IdleWatch { id, .. } = request {
                    self.reply_to_renderer(sender, 0, PageReply::Idle { id, state: None });
                    return;
                }
                if let R::PictureInPictureState(video) = request {
                    crate::window::pip::state(sender, video);
                    return;
                }
                // (The permissions policy allows every frame by default.)
                if let R::PictureInPicture(video) = request
                    && self.user_activation()
                {
                    crate::window::pip::open(self.id, sender, id, video);
                    return;
                }
                let reply = match request {
                    R::PictureInPicture(_) => Some(PageReply::PictureInPicture(
                        rustomium_bindings::pip::PipEvent::Refused,
                    )),
                    R::ChooseFiles { .. } => Some(PageReply::Files(Vec::new())),
                    R::EyeDropper => Some(PageReply::EyeDropper(None)),
                    // (Only what the user allowed the page already.)
                    R::Permission { name, .. }
                        if name == "geolocation" && self.frame_may_locate(window) =>
                    {
                        Some(PageReply::Permission("granted".into()))
                    }
                    R::Permission { .. } => Some(PageReply::Permission("denied".into())),
                    R::Fullscreen { .. } => Some(PageReply::Fullscreen(false)),
                    // Frames in other processes do not lock the pointer.
                    R::PointerLock { .. } => Some(PageReply::PointerLock(false)),
                    R::KeyboardLayout => Some(PageReply::KeyboardLayout(Vec::new())),
                    R::Battery => Some(PageReply::Battery(
                        rustomium_renderer::system_info::battery(),
                    )),
                    // Capture in cross-site frames needs `allow` delegation
                    // (not yet: docs/design-webrtc.md §13.3).
                    R::Media { .. } => Some(PageReply::Media(Err(
                        rustomium_media::capture::request::CaptureError::denied(),
                    ))),
                    R::Devices { .. } => Some(PageReply::Devices(Vec::new())),
                    R::StopCapture { .. } => None,
                    // File pickers are for top-level documents (as
                    // Chrome: cross-origin frames may not show them).
                    R::PickEntries(_) => Some(PageReply::Entries(Err((
                        "SecurityError".into(),
                        "Cross origin sub frames aren't allowed to show a file picker.".into(),
                    )))),
                    R::FsWrite { .. } => Some(PageReply::Permission("denied".into())),
                    // Cross-site frames need `allow` delegation of
                    // `publickey-credentials-*` (not replicated yet).
                    R::WebAuthn { op, .. } => Some(PageReply::no_authenticator(&op)),
                    R::WebAuthnCancel => None,
                    _ => Some(PageReply::Done),
                };
                if let (Some(reply), true) = (reply, id != 0) {
                    self.send_to(sender, ToRenderer::PageReply { id, reply });
                }
            }
            FromRenderer::ReadClipboard { id } => {
                self.send_to(sender, ToRenderer::ClipboardData { id, data: None });
            }
            FromRenderer::WriteClipboard(w) => out.push(TabUpdate::WriteClipboard(w)),
            FromRenderer::SetClipboard { text, html } => {
                out.push(TabUpdate::SetClipboard(text, html));
            }
            FromRenderer::TaskStats { js_heap, frames } => {
                if let Some(f) = self.frame_mut(window) {
                    f.task_stats = Some((js_heap, frames));
                }
            }
            FromRenderer::Pong(_)
            | FromRenderer::Title(_)
            | FromRenderer::LoadState { .. }
            | FromRenderer::Hover(_)
            | FromRenderer::Cursor(_)
            | FromRenderer::TakesKeys(_) => {}
            _ => {}
        }
    }

    /// Tells the embedder of frame `window` whether the frame is on its way
    /// to a document: the documents around it wait for it.
    fn tell_busy(&self, window: u64, busy: bool) {
        if let Some(f) = self.frames.iter().find(|f| f.node.window == window) {
            let (frame, asked) = (window, f.asked);
            self.send_to(
                f.node.embedder,
                ToRenderer::RemoteFrameBusy { frame, asked, busy },
            );
        }
    }

    /// Stops what the frames load.
    pub(super) fn stop_frames(&self) {
        for r in self.frames.iter().filter_map(|f| f.renderer.as_ref()) {
            r.send(ToRenderer::Stop);
        }
    }

    /// Asks for a new composed picture (made once per poll, see
    /// [`Tab::compose_now`]).
    pub(super) fn recompose(&mut self, _out: &mut [TabUpdate]) {
        self.compose_pending = true;
    }

    /// Splices the frames into the main renderer's last picture and hands
    /// the result to the window (also updates sizes and visibility).
    pub(super) fn compose_now(&mut self, out: &mut Vec<TabUpdate>) {
        self.compose_pending = false;
        let Some(main) = self.main_frame.clone() else {
            return;
        };
        let contents: Vec<(u64, Option<FrameContent>)> = self
            .frames
            .iter()
            .map(|f| {
                let c = if f.crashed {
                    Some(FrameContent::Crashed)
                } else {
                    f.last.as_ref().map(|l| FrameContent::Page {
                        list: l.list.clone(),
                        scroll: f.scroll,
                        background: l.background,
                    })
                };
                (f.node.window, c)
            })
            .collect();
        let lookup = |w: u64| {
            contents
                .iter()
                .find(|(f, _)| *f == w)
                .and_then(|(_, c)| c.clone())
        };
        let mut composer = Composer {
            content: &lookup,
            placements: Vec::new(),
        };
        let list = if self.frames.is_empty() {
            main.list.clone()
        } else {
            composer.compose(&main.list)
        };
        self.placements = composer.placements;
        let mut scroll_regions = main.scroll_regions.clone();
        let mut players = self.video_players_main.clone();
        let viewport = self.viewport;
        for f in &mut self.frames {
            players.extend(f.video_players.iter().copied());
            let Some((_, p)) = self.placements.iter().find(|(w, _)| *w == f.node.window) else {
                continue;
            };
            let key = (p.size.0, p.size.1, viewport.scale, viewport.dark);
            if f.size_sent != Some(key)
                && let Some(r) = &f.renderer
            {
                f.size_sent = Some(key);
                r.send(ToRenderer::Resize(
                    Viewport {
                        width: p.size.0.max(1.0),
                        height: p.size.1.max(1.0),
                        scale: viewport.scale,
                        dark: viewport.dark,
                    }
                    .sanitized(),
                ));
            }
            if let Some(l) = &f.last
                && (l.document_width > p.size.0 + 0.5 || l.document_height > p.size.1 + 0.5)
                && !p.visible.is_empty()
            {
                scroll_regions.push(p.visible);
            }
        }
        self.video_players = players;
        self.update_frame_visibility();
        let mut frame = (*main).clone();
        frame.list = list;
        frame.scroll_regions = scroll_regions;
        let frame = Arc::new(frame);
        self.last_frame = Some(frame.clone());
        out.push(TabUpdate::Frame(frame));
    }

    /// Sends each frame what of it shows in the tab's viewport.
    pub(super) fn update_frame_visibility(&mut self) {
        let (sx, sy) = self.last_scroll;
        let view = Rect::new(sx, sy, sx + self.viewport.width, sy + self.viewport.height);
        for f in &mut self.frames {
            let v = self
                .placements
                .iter()
                .find(|(w, _)| *w == f.node.window)
                .and_then(|(_, p)| p.local_visible(view))
                .map(|r| [r.x0 + f.scroll.0, r.y0 + f.scroll.1, r.width(), r.height()]);
            if f.visibility_sent != Some(v)
                && let Some(r) = &f.renderer
            {
                f.visibility_sent = Some(v);
                r.send(ToRenderer::FrameVisibility { intersection: v });
            }
        }
    }

    /// The frame (window id, its document coordinates) under the
    /// top-level document point `(x, y)`.
    fn frame_at(&self, x: f32, y: f32) -> Option<(u64, f32, f32)> {
        let (w, local) = frame_tree::hit(&self.placements, Point::new(x, y))?;
        let f = self.frames.iter().find(|f| f.node.window == w)?;
        f.renderer.as_ref()?;
        Some((w, local.x + f.scroll.0, local.y + f.scroll.1))
    }

    /// `(x, y)` in frame `window`'s document coordinates (also outside it,
    /// for a captured pointer).
    fn to_frame(&self, window: u64, x: f32, y: f32) -> Option<(f32, f32)> {
        let p: &Placement = &self.placements.iter().find(|(w, _)| *w == window)?.1;
        let f = self.frames.iter().find(|f| f.node.window == window)?;
        let l = p.to_local.apply(Point::new(x, y));
        Some((l.x + f.scroll.0, l.y + f.scroll.1))
    }

    fn send_frame(&self, window: u64, msg: ToRenderer) -> bool {
        match self
            .frames
            .iter()
            .find(|f| f.node.window == window)
            .and_then(|f| f.renderer.as_ref())
        {
            Some(r) => {
                r.send(msg);
                true
            }
            None => false,
        }
    }

    /// Routes a pointer move: the frame under it (or the one holding the
    /// pointer) gets it in its coordinates; the one it left gets `None`.
    /// Returns `true` if a frame took it.
    pub(super) fn route_pointer(&mut self, pos: Option<(f32, f32)>) -> bool {
        let target = match (self.captured_frame, pos) {
            (Some(c), Some((x, y))) => self.to_frame(c, x, y).map(|p| (c, p.0, p.1)),
            (_, Some((x, y))) => self.frame_at(x, y),
            (_, None) => None,
        };
        let now = target.map(|t| t.0);
        if self.hovered_frame != now {
            match self.hovered_frame {
                Some(old) => {
                    self.send_frame(old, ToRenderer::PointerMove(None));
                }
                None if now.is_some() => {
                    if let Some(r) = &self.renderer {
                        r.send(ToRenderer::PointerMove(None));
                    }
                }
                None => {}
            }
            self.hovered_frame = now;
        }
        match target {
            Some((w, x, y)) => self.send_frame(w, ToRenderer::PointerMove(Some((x, y)))),
            None => false,
        }
    }

    /// Routes a button press or release; `true` if a frame took it.
    pub(super) fn route_button(
        &mut self,
        down: bool,
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: ClickModifiers,
    ) -> bool {
        let target = match self.captured_frame {
            Some(c) => self.to_frame(c, x, y).map(|p| (c, p.0, p.1)),
            None => self.frame_at(x, y),
        };
        if down {
            self.captured_frame = target.map(|t| t.0);
            if let Some((w, _, _)) = target {
                self.frame_activated(w);
            }
            self.focused_frame = target.map(|t| t.0);
        }
        let taken = match target {
            Some((w, fx, fy)) => self.send_frame(
                w,
                ToRenderer::MouseButton {
                    down,
                    x: fx,
                    y: fy,
                    button,
                    modifiers,
                },
            ),
            None => false,
        };
        if !down {
            self.captured_frame = None;
        }
        taken
    }

    /// Routes a click; `true` if a frame took it.
    pub(super) fn route_click(
        &mut self,
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: ClickModifiers,
    ) -> bool {
        match self.frame_at(x, y) {
            Some((w, fx, fy)) => {
                self.focused_frame = Some(w);
                self.frame_activated(w);
                self.send_frame(
                    w,
                    ToRenderer::Click {
                        x: fx,
                        y: fy,
                        button,
                        modifiers,
                    },
                )
            }
            None => {
                self.focused_frame = None;
                false
            }
        }
    }

    /// Routes wheel input; `true` if a frame took it.
    pub(super) fn route_wheel(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        modifiers: ClickModifiers,
    ) -> bool {
        match self.frame_at(x, y) {
            Some((w, fx, fy)) => self.send_frame(
                w,
                ToRenderer::Wheel {
                    x: fx,
                    y: fy,
                    dx,
                    dy,
                    modifiers,
                    browser_scrolled: false,
                },
            ),
            None => false,
        }
    }

    /// Sends keyboard input (and editing commands) to the focused frame;
    /// `false`: the main renderer has the focus.
    /// The user activated frame `window` (a button or key press).
    fn frame_activated(&mut self, window: u64) {
        if let Some(f) = self.frame_mut(window) {
            f.activated_at = Some(std::time::Instant::now());
            f.ever_activated = true;
        }
    }

    pub(super) fn route_focused(&mut self, msg: &ToRenderer) -> bool {
        // Key presses activate the focused frame (Escape does not).
        if let (
            Some(w),
            ToRenderer::Key {
                down: true, key, ..
            },
        ) = (self.focused_frame, msg)
            && key != "Escape"
        {
            self.frame_activated(w);
        }
        match self.focused_frame {
            Some(w) => {
                if self.send_frame(w, msg.clone()) {
                    true
                } else {
                    self.focused_frame = None;
                    false
                }
            }
            None => false,
        }
    }

    /// Shows or hides every frame.
    /// Sends the tab's screen info to every frame renderer.
    pub(super) fn frames_screen(&self, info: rustomium_renderer::ScreenInfo) {
        for f in &self.frames {
            if let Some(r) = &f.renderer {
                r.send(ToRenderer::Screen(info));
            }
        }
    }

    pub(super) fn frames_hidden(&self, hidden: bool) {
        for f in &self.frames {
            if let Some(r) = &f.renderer {
                r.send(ToRenderer::SetHidden(hidden));
            }
        }
    }

    /// The frame renderers (task manager): handle, URL, statistics.
    pub(crate) fn frame_renderers(
        &self,
    ) -> impl Iterator<Item = (&RendererHandle, &str, Option<&TaskStats>)> {
        self.frames
            .iter()
            .filter_map(|f| Some((f.renderer.as_ref()?, f.url.as_str(), f.task_stats.as_ref())))
    }

    /// The renderer of the out-of-process frame `window`.
    pub(crate) fn frame_renderer(&self, window: u64) -> Option<&RendererHandle> {
        self.frames
            .iter()
            .find(|f| f.node.window == window)
            .and_then(|f| f.renderer.as_ref())
    }

    /// The scroll offsets of the out-of-process frames' documents.
    pub(crate) fn frame_scrolls(&self) -> std::collections::HashMap<u64, (f32, f32)> {
        self.frames
            .iter()
            .map(|f| (f.node.window, f.scroll))
            .collect()
    }

    /// Asks the frame renderers for their task manager figures.
    pub(super) fn request_frame_stats(&self) {
        for f in &self.frames {
            if let Some(r) = &f.renderer {
                r.send(ToRenderer::TaskStats);
            }
        }
    }

    /// Ends the frame renderer with process id `pid` (task manager); the
    /// frame shows the sad frame. Returns the frame's URL if one matched.
    pub(crate) fn end_frame_renderer(&mut self, pid: u32) -> Option<String> {
        let f = self
            .frames
            .iter()
            .find(|f| f.renderer.as_ref().and_then(RendererHandle::pid) == Some(pid))?;
        if let Some(r) = &f.renderer {
            r.terminate();
        }
        Some(f.url.clone())
    }

    /// Number of out-of-process frames (tests, automation).
    #[cfg(test)]
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.iter().filter(|f| f.renderer.is_some()).count()
    }
}
