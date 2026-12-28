//! Renderer process main: hosts one site's documents.
//!
//! A renderer loads documents and turns them into display lists:
//!
//! ```text
//! navigate(url) ─► fetch (network service) ─► encoding sniff ─► incremental HTML parse
//!   (with script execution: rustomium_script::Page)
//!   ─► <link rel=stylesheet>/@import fetches ─► Stylist
//!   ─► <img>/<picture> fetches ─► decode (PNG/JPEG/GIF/WebP) ─► IntrinsicSizes/ImageProvider
//!   ─► style ─► layout ─► paint ─► Frame (display list) ─► browser
//! ```
//!
//! It runs as [`ProcessKind::Renderer`] through a [`ProcessLauncher`] and
//! talks to the browser with the typed messages in [`protocol`]: navigate,
//! stop, resize, scroll, pointer moves and clicks in; commits, titles, load
//! states, frame notifications, hover/link requests out.
//!
//! **Processes.** [`spawn_site_renderer`] starts a renderer for one site
//! ([`SiteLock`]) with its own site-locked network connection. With an
//! out-of-process launcher (`rustomium_sandbox::OsProcessLauncher`) the
//! renderer is a sandboxed process: the connection and a shared-memory
//! frame buffer are transferred to it, and frames cross the boundary
//! encoded (see [`remote`]). With [`rustomium_ipc::ThreadLauncher`]
//! (`--single-process`, tests) things that need not cross a process
//! boundary use an in-process handoff: the browser registers a
//! [`NetClient`], a [`FrameSlot`] and a wake-up callback under a token, and
//! the renderer claims them with its first message ([`ToRenderer::Init`]).
//! Either way frames ([`Frame`]: an `Arc<DisplayList>` with fonts and
//! images) end up in the handle's slot and are announced with
//! [`FromRenderer::FrameReady`].
//!
//! While a parser-blocking script downloads, a preload scanner (`preload`)
//! starts the downloads of the scripts and stylesheets further down the
//! markup. Layouts are kept when DOM changes cannot affect them
//! (`layout_reuse`); `RUSTOMIUM_LOAD_STATS=1` reports where the renderer's
//! time went (`stats`, used by `cargo xtask bench loadtime`).
//!
//! Progressive rendering: the first frame is painted once the HTML is
//! parsed (or after a short delay for slow documents) and the render-blocking
//! stylesheets arrived (or timed out); later frames follow as images arrive
//! or scripts change the DOM, throttled by the measured cost of a render.
//! Viewport changes re-run style (media queries) and layout.
//!
//! **Scripts.** With JavaScript on ([`RendererOptions::javascript`]), each
//! HTML document is a [`rustomium_script::Page`]: parser-inserted classic
//! scripts (inline, external parser-blocking, `defer`, `async`), module
//! scripts, `document.write`, `DOMContentLoaded`/`load` (which waits for
//! images and stylesheets). The renderer thread drives the HTML event loop
//! with a real clock (see `renderer.rs`), dispatches input events to the
//! page (with default actions such as following links unless
//! `preventDefault()` was called), answers layout queries from scripts with
//! its current layout (forcing a synchronous restyle + relayout when the DOM
//! changed), runs `fetch()`/XHR through the network service (which
//! enforces CORS, including preflights), loads `@font-face` web fonts
//! (`webfonts`), renders `<iframe>` documents inside their boxes
//! (`frames`), and forwards navigations, history
//! traversals, popups (only with a user gesture) and scrolls requested by
//! scripts to the browser. Each script task has a wall-clock budget; a
//! runaway script is stopped and reported, and the page keeps running.
//! With JavaScript off, the parser's scripting flag is off, so `<noscript>`
//! content shows.

#![forbid(unsafe_code)]

mod animations;
pub mod answer;
mod box_inputs;
#[cfg(test)]
mod box_tree_tests;
mod computed_rest;
mod css_images;
mod document;
mod element_state;
pub mod encoding;
mod engine;
mod favicon;
pub mod fonts;
mod forms;
#[cfg(test)]
mod frame_geometry_tests;
mod frames;
mod headless;
pub mod image_decode;
#[cfg(test)]
mod incremental_tests;
mod inner_text;
mod layout_host;
mod layout_reuse;
mod loader;
mod memstats;
mod netapi;
mod netstream;
mod observers;
pub mod pages;
mod paint_timing;
pub mod pdf;
pub mod pdf_vector;
mod preload;
pub mod print;
pub mod protocol;
pub mod remote;
mod renderer;
mod scroll_timelines;
mod selection;
mod sheet_cache;
mod snap;
pub mod srcset;
mod stats;
mod style_check;
pub mod svg;
pub mod system_info;
mod view;
mod webfonts;
mod webgl;
mod webrtc;
mod websocket;
mod workers;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use rustomium_gfx::{Color, DisplayList};
use rustomium_ipc::os::SharedMemory;
use rustomium_ipc::{ChildExit, ChildProcess, Killer, LaunchError, ProcessKind, ProcessLauncher};
use rustomium_net::{NetClient, SiteLock};

pub use headless::{
    LoadOutcome, Services, load_blocking, load_blocking_with, refuse_page_request, refuse_services,
    settle_after_load, settle_after_load_with,
};
pub use layout_host::LayoutHost;
pub use protocol::{
    ClickModifiers, Disposition, EmbedderSettings, FromRenderer, LoadState, MouseButton,
    NavigationId, PageCursor, PdfCommand, RendererOptions, ScreenInfo, ToRenderer, TouchPhase,
    Viewport,
};
pub use remote::FrameStats;
pub use renderer::{AUTOPLAY_POLICY_ENV, renderer_main};

/// One rendered picture of a document.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Increasing frame number (matches [`FromRenderer::FrameReady`]).
    pub id: u64,
    /// The navigation that produced the document.
    pub navigation: NavigationId,
    /// The display list in document coordinates (CSS px).
    pub list: Arc<DisplayList>,
    /// Scrollable size of the document.
    pub document_width: f32,
    /// Scrollable height of the document.
    pub document_height: f32,
    /// The viewport the frame was laid out for.
    pub viewport: Viewport,
    /// Colour to fill the viewport with before drawing the list.
    pub background: Color,
    /// Areas (document coordinates) where wheel input scrolls a nested
    /// frame instead of the document (scrollable iframes).
    pub scroll_regions: Vec<rustomium_gfx::Rect>,
    /// The `overflow` scrollers the user can scroll (their content is in
    /// `PushScroller` groups of `list`), outermost first: the browser's
    /// compositor scrolls them (see `rustomium_gfx::scroll`).
    pub scrollers: Vec<rustomium_gfx::ScrollNode>,
    /// The last [`ToRenderer::ScrollElements`] update applied before the
    /// frame was painted (0: none).
    pub scroll_seq: u64,
}

/// The latest frame of a renderer, shared between the renderer (writer) and
/// the browser (reader). Newer frames replace unread older ones.
#[derive(Clone, Default)]
pub struct FrameSlot(Arc<Mutex<Option<Arc<Frame>>>>);

impl fmt::Debug for FrameSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameSlot").finish_non_exhaustive()
    }
}

impl FrameSlot {
    /// Stores a new frame.
    pub fn put(&self, frame: Arc<Frame>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
    }

    /// Takes the newest frame, if one arrived since the last call.
    pub fn take(&self) -> Option<Arc<Frame>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Called by the renderer after it sent messages, so the browser's event
/// loop can wake up and read them.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Time limits of page script tasks (see [`set_script_limits`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptLimits {
    /// A task running longer is stopped (runaway loops); after a few
    /// stopped tasks the page's scripts are disabled.
    pub hard: std::time::Duration,
    /// A task running longer than this (and shorter than `hard`) shows a
    /// non-blocking "page is slow" notice ([`FromRenderer::SlowScript`]);
    /// `None`: no notice.
    pub slow_notice: Option<std::time::Duration>,
}

impl ScriptLimits {
    /// Interactive browsing: a notice after 5 s, stopped after 30 s.
    pub const INTERACTIVE: ScriptLimits = ScriptLimits {
        hard: std::time::Duration::from_secs(30),
        slow_notice: Some(std::time::Duration::from_secs(5)),
    };
    /// Headless loads (screenshots, tests, embedders): stopped after 15 s,
    /// no notice (nobody could act on it, and a bounded load time matters).
    /// Long legitimate start-up tasks on the interpreter (microsoft.com
    /// runs one of about 15 s) still complete.
    pub const HEADLESS: ScriptLimits = ScriptLimits {
        hard: std::time::Duration::from_secs(15),
        slow_notice: None,
    };

    /// The limits in force: those set with [`set_script_limits`] (else
    /// [`ScriptLimits::HEADLESS`]), overridden by the environment
    /// variables `RUSTOMIUM_SCRIPT_TIMEOUT_MS` (hard limit) and
    /// `RUSTOMIUM_SCRIPT_SLOW_MS` (notice; `0` disables it).
    pub fn current() -> ScriptLimits {
        let mut l = SCRIPT_LIMITS
            .get()
            .copied()
            .unwrap_or(ScriptLimits::HEADLESS);
        let ms = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        if let Some(v) = ms("RUSTOMIUM_SCRIPT_TIMEOUT_MS") {
            l.hard = std::time::Duration::from_millis(v.max(1));
        }
        if let Some(v) = ms("RUSTOMIUM_SCRIPT_SLOW_MS") {
            l.slow_notice = (v > 0).then(|| std::time::Duration::from_millis(v));
        }
        l
    }
}

static SCRIPT_LIMITS: std::sync::OnceLock<ScriptLimits> = std::sync::OnceLock::new();

/// Sets the script time limits of the renderers of this process (once, at
/// startup; later calls are ignored). Without a call, renderers use
/// [`ScriptLimits::HEADLESS`]. The browser forwards its choice to renderer
/// processes on their command line.
pub fn set_script_limits(limits: ScriptLimits) {
    let _ = SCRIPT_LIMITS.set(limits);
}

/// Turns the JavaScript baseline JIT of this process's renderers on (the
/// default) or off; the browser forwards `--no-jit` to renderer processes
/// on their command line.
pub use rustomium_script::set_jit_enabled;

/// Where a renderer puts its frames.
#[derive(Clone)]
pub(crate) enum FrameSink {
    /// The browser's slot (same process).
    Slot(FrameSlot),
    /// Encoded through the IPC layer (renderer process).
    Remote(Arc<remote::RemoteFrames>),
}

impl FrameSink {
    /// Delivers a frame; `false` if it was not sent (unchanged, or the
    /// browser is gone).
    pub(crate) fn put(&self, frame: Arc<Frame>) -> bool {
        match self {
            FrameSink::Slot(slot) => {
                slot.put(frame);
                true
            }
            FrameSink::Remote(remote) => remote.put(&frame),
        }
    }

    /// Whether the last frame left out images to stay within the size of
    /// one message (see [`rustomium_gfx::transfer::ListEncoder::deferred`]):
    /// another frame must follow to send them.
    pub(crate) fn images_pending(&self) -> bool {
        match self {
            FrameSink::Slot(_) => false,
            FrameSink::Remote(remote) => remote.images_pending(),
        }
    }

    /// Where frame acknowledgements go (renderer processes).
    pub(crate) fn acks(&self) -> Option<Arc<AtomicU64>> {
        match self {
            FrameSink::Slot(_) => None,
            FrameSink::Remote(r) => Some(r.acks()),
        }
    }

    /// See [`remote::RemoteFrames::release_images`] (renderer processes
    /// only: an in-process browser shares the renderer's images).
    pub(crate) fn release_images(&self, id: u64) -> bool {
        match self {
            FrameSink::Slot(_) => false,
            FrameSink::Remote(remote) => remote.release_images(id),
        }
    }
}

/// Browser-side services a renderer may use.
#[derive(Clone)]
pub(crate) struct Resources {
    pub(crate) net: NetClient,
    pub(crate) frames: FrameSink,
    pub(crate) waker: Option<Waker>,
    pub(crate) storage: Option<rustomium_storage::StorageClient>,
    /// The browser's font service (renderer processes; in-process
    /// renderers use this process's [`rustomium_text::LocalSystemFonts`]).
    pub(crate) fonts: Option<Arc<dyn rustomium_text::SystemFontProvider>>,
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static HANDOFF: Mutex<Option<HashMap<u64, Resources>>> = Mutex::new(None);

fn register(resources: Resources) -> u64 {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    HANDOFF
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(token, resources);
    token
}

pub(crate) fn claim(token: u64) -> Option<Resources> {
    HANDOFF
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()?
        .remove(&token)
}

/// The browser's handle to a running renderer.
pub struct RendererHandle {
    child: ChildProcess<ToRenderer, FromRenderer>,
    frames: FrameSlot,
    /// Messages forwarded by the pump thread (renderer processes).
    local: Option<mpsc::Receiver<FromRenderer>>,
    /// Set when the renderer broke the rules (site lock, broken frames):
    /// it is treated as crashed.
    broken: Arc<AtomicBool>,
    stats: Arc<Mutex<FrameStats>>,
    lock: Option<SiteLock>,
    /// Unique among the renderers of this process (see [`RendererHandle::id`]).
    id: u64,
    /// The video players its display lists may name.
    players: rustomium_gfx::transfer::VideoPlayers,
    /// Its connection to the network service (site-locked renderers).
    net_connection: Option<rustomium_net::ConnectionId>,
    /// Its registration with the browser's tracing (renderer processes).
    _trace: Option<rustomium_base::trace::RemoteControl>,
}

/// Terminates a renderer (see [`RendererHandle::terminator`]).
#[derive(Debug, Clone)]
pub struct Terminator {
    broken: Arc<AtomicBool>,
    killer: Killer,
}

impl Terminator {
    /// Terminates the renderer.
    pub fn terminate(&self) {
        self.broken.store(true, Ordering::Release);
        self.killer.kill();
    }
}

/// The next [`RendererHandle::id`].
static NEXT_RENDERER_ID: AtomicU64 = AtomicU64::new(1);

impl fmt::Debug for RendererHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RendererHandle")
            .field("child", &self.child)
            .field("lock", &self.lock)
            .finish_non_exhaustive()
    }
}

impl RendererHandle {
    /// Sends a message; returns `false` if the renderer is gone.
    pub fn send(&self, msg: ToRenderer) -> bool {
        self.child.endpoint.sender.send(msg).is_ok()
    }

    /// An id for this renderer, unique within the browser process (the
    /// browser's message broker keys renderers by it).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The video players this renderer's display lists may name: the
    /// browser allows a key here before the renderer learns it (frames
    /// naming other keys are rejected when decoded, SEC-004).
    pub fn video_players(&self) -> rustomium_gfx::transfer::VideoPlayers {
        self.players.clone()
    }

    /// A sender of messages to this renderer, for browser components that
    /// talk to it outside its tab (the message broker).
    pub fn sender(&self) -> rustomium_ipc::Sender<ToRenderer> {
        self.child.endpoint.sender.clone()
    }

    /// Moves link ends and shared memory into the renderer (the browser's
    /// media broker hands it the link to its media process).
    pub fn transferer(&self) -> &rustomium_ipc::os::Transferer {
        self.child.transferer()
    }

    /// A handle that terminates the renderer from any thread, for a
    /// protocol violation found outside its tab (a media process reporting
    /// it): its messages stop, as for a crash, and its process is killed.
    pub fn terminator(&self) -> Terminator {
        Terminator {
            broken: self.broken.clone(),
            killer: self.child.killer(),
        }
    }

    fn next(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> Result<Option<FromRenderer>, rustomium_ipc::RecvError> {
        use rustomium_ipc::RecvError;
        if self.broken.load(Ordering::Acquire) {
            return Err(RecvError::Disconnected);
        }
        match (&self.local, timeout) {
            (Some(rx), None) => match rx.try_recv() {
                Ok(m) => Ok(Some(m)),
                Err(mpsc::TryRecvError::Empty) => Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => Err(RecvError::Disconnected),
            },
            (Some(rx), Some(t)) => match rx.recv_timeout(t) {
                Ok(m) => Ok(Some(m)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(RecvError::Disconnected),
            },
            (None, None) => self.child.endpoint.receiver.try_recv(),
            (None, Some(t)) => self.child.endpoint.receiver.recv_timeout(t),
        }
    }

    /// The next validated message from the renderer, if one is queued.
    /// `Err` means the renderer exited, crashed or was terminated.
    pub fn try_recv(&self) -> Result<Option<FromRenderer>, rustomium_ipc::RecvError> {
        use rustomium_ipc::Validate;
        loop {
            match self.next(None)? {
                None => return Ok(None),
                // A renderer is untrusted: drop invalid messages.
                Some(msg) if msg.validate().is_ok() => return Ok(Some(msg)),
                Some(_) => {}
            }
        }
    }

    /// Waits up to `timeout` for the next validated message.
    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<Option<FromRenderer>, rustomium_ipc::RecvError> {
        use rustomium_ipc::Validate;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.next(Some(left))? {
                None => return Ok(None),
                Some(msg) if msg.validate().is_ok() => return Ok(Some(msg)),
                Some(_) => {}
            }
        }
    }

    /// The renderer's frame slot.
    pub fn frames(&self) -> &FrameSlot {
        &self.frames
    }

    /// The site this renderer is locked to (`None` for renderers started
    /// with [`spawn_renderer`]).
    pub fn site_lock(&self) -> Option<&SiteLock> {
        self.lock.as_ref()
    }

    /// Whether the renderer runs in its own OS process.
    pub fn is_out_of_process(&self) -> bool {
        self.child.is_out_of_process()
    }

    /// The renderer's OS process id (out-of-process renderers).
    pub fn pid(&self) -> Option<u32> {
        self.child.pid()
    }

    /// The renderer's connection to the network service (renderers
    /// started with [`spawn_site_renderer`]), to find its bytes in a
    /// [`rustomium_net::TrafficReport`].
    pub fn net_connection(&self) -> Option<rustomium_net::ConnectionId> {
        self.net_connection
    }

    /// Why the renderer process ended, waiting at most `wait` for it to
    /// exit (`None`: still running, or an in-process renderer). Reasons of
    /// a renderer that ran out of memory start with
    /// [`rustomium_ipc::OUT_OF_MEMORY`].
    pub fn exit_reason(&self, wait: std::time::Duration) -> Option<String> {
        if self.broken.load(Ordering::Acquire) {
            // Terminated by the browser (the reason was logged then).
            return Some("terminated by the browser".into());
        }
        match self.child.exit_status(wait)? {
            rustomium_ipc::ChildExit::Normal => Some("exited".into()),
            rustomium_ipc::ChildExit::Crashed(reason) => Some(reason),
        }
    }

    /// Frame transfer measurements (out-of-process renderers).
    pub fn frame_stats(&self) -> FrameStats {
        *self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Terminates the renderer at once (e.g. an unresponsive page). The
    /// handle then reports it as gone. In-process renderers cannot be
    /// killed; they are only disowned.
    pub fn terminate(&self) {
        self.broken.store(true, Ordering::Release);
        self.child.killer().kill();
    }

    /// Asks the renderer to exit and waits for it.
    pub fn shutdown(self) -> ChildExit {
        let _ = self.child.endpoint.sender.send(ToRenderer::Shutdown);
        self.child.join()
    }

    /// Asks the renderer to exit and waits for it, terminating it if it
    /// has not exited after `grace` (a renderer stuck in a loop never
    /// reads the request).
    pub fn shutdown_within(self, grace: std::time::Duration) -> ChildExit {
        let killer = self.child.killer();
        let (done, exited) = mpsc::channel::<()>();
        let _ = std::thread::Builder::new()
            .name("rustomium-renderer-reaper".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = exited.recv_timeout(grace) {
                    killer.kill();
                }
            });
        let exit = self.shutdown();
        let _ = done.send(());
        exit
    }
}

fn handle(child: ChildProcess<ToRenderer, FromRenderer>, frames: FrameSlot) -> RendererHandle {
    RendererHandle {
        child,
        frames,
        local: None,
        broken: Arc::default(),
        stats: Arc::default(),
        lock: None,
        id: NEXT_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
        players: Default::default(),
        net_connection: None,
        _trace: None,
    }
}

/// Starts a renderer with `launcher`, giving it `net` for fetches.
/// `waker` is called (from the renderer's thread) after it sends messages.
///
/// The renderer is not site-locked: use this for tests and tools; the
/// browser uses [`spawn_site_renderer`].
pub fn spawn_renderer(
    launcher: &impl ProcessLauncher,
    net: NetClient,
    options: RendererOptions,
    waker: Option<Waker>,
) -> Result<RendererHandle, LaunchError> {
    let frames = FrameSlot::default();
    let child =
        launcher.launch::<ToRenderer, FromRenderer>(ProcessKind::Renderer, renderer_main)?;
    if child.is_out_of_process() {
        return Err(LaunchError::new(
            "an out-of-process renderer needs spawn_site_renderer",
        ));
    }
    let token = register(Resources {
        net,
        frames: FrameSink::Slot(frames.clone()),
        waker,
        storage: None,
        fonts: None,
    });
    if child
        .endpoint
        .sender
        .send(ToRenderer::Init {
            token,
            options,
            remote: None,
        })
        .is_err()
    {
        claim(token);
        return Err(LaunchError::new("renderer exited during startup"));
    }
    Ok(handle(child, frames))
}

/// Starts a renderer for documents of `lock`'s site with `launcher`.
///
/// The browser opens a new connection to the network service bound to the
/// lock (`net` must be the browser's control client), so the renderer can
/// only fetch as its own site (see [`rustomium_net::site_lock`]). If the
/// service reports that the renderer broke its lock, the renderer is
/// terminated and the handle reports it as crashed. With an out-of-process
/// launcher the connection and a shared frame buffer are transferred to the
/// new process ([`remote`]); `waker` is then called from the handle's pump
/// thread.
pub fn spawn_site_renderer(
    launcher: &impl ProcessLauncher,
    net: &NetClient,
    lock: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
) -> Result<RendererHandle, LaunchError> {
    spawn_site_renderer_with_storage(launcher, net, None, lock, options, waker)
}

/// [`spawn_site_renderer`] with a storage service connection: `storage`
/// is the browser's [`rustomium_storage::StorageHandle`] and the tab's
/// session storage namespace. The connection is bound to the same site
/// lock; a renderer that breaks it is terminated like for the network.
pub fn spawn_site_renderer_with_storage(
    launcher: &impl ProcessLauncher,
    net: &NetClient,
    storage: Option<(&rustomium_storage::StorageHandle, u64)>,
    lock: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
) -> Result<RendererHandle, LaunchError> {
    spawn_frame_renderer(launcher, net, storage, lock, None, options, waker)
}

/// [`spawn_site_renderer_with_storage`] for a renderer that runs an
/// out-of-process iframe (docs/design-oopif.md): its network and storage
/// connections are bound to `lock` *and* the tab's top-level site
/// `top_level` (`None`: a top-level renderer), so a cross-site frame's
/// requests claim its own origin but stay third-party (no cookies, cache
/// and storage partitioned by the top-level site).
pub fn spawn_frame_renderer(
    launcher: &impl ProcessLauncher,
    net: &NetClient,
    storage: Option<(&rustomium_storage::StorageHandle, u64)>,
    lock: SiteLock,
    top_level: Option<SiteLock>,
    options: RendererOptions,
    waker: Option<Waker>,
) -> Result<RendererHandle, LaunchError> {
    let bound = match top_level.clone() {
        Some(top) => rustomium_net::BoundLock::frame(lock.clone(), top),
        None => rustomium_net::BoundLock::top(lock.clone()),
    };
    use rustomium_base::trace::{Category, span};
    let _span = span(Category::Browser, "Start renderer");
    let err = |e: std::io::Error| LaunchError::new(e.to_string());
    let launch_span = span(Category::Browser, "Launch renderer process");
    let mut child =
        launcher.launch::<ToRenderer, FromRenderer>(ProcessKind::Renderer, renderer_main)?;
    drop(launch_span);
    let frames = FrameSlot::default();
    let broken: Arc<AtomicBool> = Arc::default();
    let stats: Arc<Mutex<FrameStats>> = Arc::default();
    let players = rustomium_gfx::transfer::VideoPlayers::default();
    let killer = child.killer();
    let watch = |connection| {
        let (broken, killer) = (broken.clone(), killer.clone());
        net.watch_connection(
            connection,
            Box::new(move |violation| {
                if let Some(v) = violation {
                    eprintln!("rustomium: renderer terminated: network protocol violation: {v}");
                    broken.store(true, Ordering::Release);
                    killer.kill();
                }
            }),
        );
    };
    let watch_storage = |connection, handle: &rustomium_storage::StorageHandle| {
        let (broken, killer) = (broken.clone(), killer.clone());
        handle.watch_connection(
            connection,
            Box::new(move |violation| {
                if let Some(v) = violation {
                    eprintln!("rustomium: renderer terminated: {v}");
                    broken.store(true, Ordering::Release);
                    killer.kill();
                }
            }),
        );
    };
    let net_connection;
    let local = if child.is_out_of_process() {
        let _connect = span(Category::Browser, "Connect renderer services");
        let (connection, link) = net.connect_link_bound(bound.clone()).map_err(err)?;
        net_connection = Some(connection);
        watch(connection);
        let transferer = child.transferer().clone();
        let shm = SharedMemory::create(remote::FRAME_BUFFER_SIZE).map_err(err)?;
        let storage = match storage {
            Some((handle, session)) => {
                // The service may hand this renderer the open files of its
                // synchronous access handles (`rustomium_storage::fs`).
                let (connection, link) = handle
                    .connect_link_brokered(
                        lock.clone(),
                        top_level.clone(),
                        session,
                        transferer.clone(),
                    )
                    .map_err(err)?;
                watch_storage(connection, handle);
                Some((transferer.link(link).map_err(err)?, lock.clone()))
            }
            None => None,
        };
        // Installed fonts come from the browser's font service (the
        // sandbox keeps the renderer out of the font directories).
        let fonts = if options.system_fonts {
            Some(fonts::start_service(&transferer).map_err(err)?)
        } else {
            None
        };
        let remote = remote::RemoteResources {
            net: transferer.link(link).map_err(err)?,
            frames: transferer.shared_memory(&shm).map_err(err)?,
            storage,
            lock: lock.clone(),
            fonts,
        };
        let (tx, rx) = mpsc::channel();
        let (_, dummy) = rustomium_ipc::channel(rustomium_ipc::Transport::InProcess);
        let pump = remote::Pump {
            receiver: std::mem::replace(&mut child.endpoint.receiver, dummy),
            acks: child.endpoint.sender.clone(),
            forward: tx,
            slot: frames.clone(),
            shm,
            waker,
            killer: killer.clone(),
            stats: stats.clone(),
            broken: broken.clone(),
            players: players.clone(),
            pid: child.pid(),
        };
        std::thread::Builder::new()
            .name("rustomium-renderer-pump".into())
            .spawn(move || pump.run())
            .map_err(err)?;
        if child
            .endpoint
            .sender
            .send(ToRenderer::Init {
                token: 0,
                options,
                remote: Some(remote),
            })
            .is_err()
        {
            return Err(LaunchError::new("renderer exited during startup"));
        }
        Some(rx)
    } else {
        let (connection, client) = net.connect_bound(bound.clone()).map_err(err)?;
        net_connection = Some(connection);
        client.set_site_lock(lock.clone());
        watch(connection);
        let storage = match storage {
            Some((handle, session)) => {
                let (connection, client) = match top_level.clone() {
                    Some(top) => handle.connect_partitioned(lock.clone(), top, session),
                    None => handle.connect(lock.clone(), session),
                }
                .map_err(err)?;
                watch_storage(connection, handle);
                Some(client)
            }
            None => None,
        };
        let token = register(Resources {
            net: client,
            frames: FrameSink::Slot(frames.clone()),
            waker,
            storage,
            fonts: None,
        });
        if child
            .endpoint
            .sender
            .send(ToRenderer::Init {
                token,
                options,
                remote: None,
            })
            .is_err()
        {
            claim(token);
            return Err(LaunchError::new("renderer exited during startup"));
        }
        None
    };
    // Renderer processes record traces of their own (threads share this
    // process's buffers).
    let trace = child.is_out_of_process().then(|| {
        let sender = child.endpoint.sender.clone();
        rustomium_base::trace::register_remote(move |c| sender.send(ToRenderer::Trace(c)).is_ok())
    });
    Ok(RendererHandle {
        child,
        frames,
        local,
        broken,
        stats,
        lock: Some(lock),
        id: NEXT_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
        players,
        net_connection,
        _trace: trace,
    })
}
