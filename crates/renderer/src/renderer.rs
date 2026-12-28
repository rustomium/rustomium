//! The renderer's main loop.
//!
//! # Event loop
//!
//! One thread runs everything for the current document: browser messages,
//! network events (document body, subresources, scripts, `fetch()`), the
//! HTML event loop of the page and frame production. Each iteration:
//!
//! 1. waits for the next event or deadline (a due timer, queued tasks, a
//!    pending frame, `requestAnimationFrame`);
//! 2. handles every queued event (input is dispatched to the page; pointer
//!    moves are coalesced);
//! 3. runs the page's event loop (`set_time` with the real clock, due
//!    tasks and timers, microtasks), then hands the page's requests (script
//!    fetches, `fetch()`/XHR, navigations, scrolls) to the loader / browser;
//! 4. discovers new subresources if the DOM changed;
//! 5. produces a frame when the DOM, styles or viewport changed, at most
//!    one per frame interval: `requestAnimationFrame` callbacks run first,
//!    then style + layout (skipped when nothing changed) + paint.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use rustomium_bindings::loadtiming::{Navigation, NavigationType};
use rustomium_dom::NodeId;
use rustomium_ipc::{Endpoint, Sender};
use rustomium_net::{Destination, FetchRequest, NetError, ResponseHead};
use rustomium_script::{InitValue, NavigationRequest};
use rustomium_text::FontContext;
use rustomium_url::Url;

use crate::document::{BodyKind, Document, DocumentContext};
use crate::loader::{DocEvent, Event, Loader};
use crate::pages;
use crate::protocol::{
    ClickModifiers, Disposition, FromRenderer, HistoryStep, LoadState, MouseButton, NavigationId,
    PostBody, RendererOptions, ToRenderer, TouchPhase, Viewport,
};
use crate::{Frame, Resources};

mod accessibility;
mod bfcache;
mod devtools;
mod features;
mod forms_input;
mod frame_clock;
mod history;
mod media;
pub(crate) mod oopif;
mod page_requests;
mod pdf_viewer;
mod printing;
mod task_manager;
mod unload;

pub use media::AUTOPLAY_POLICY_ENV;
pub(crate) use media::{
    JobBroker, autoplay_unrestricted, grab_frame_blocking, install_job_broker, job_broker,
    register_audio_output, register_capture, register_decode,
};
mod selection_input;

/// Shortest interval between two frames (60 Hz), counted from the start of
/// one rendering opportunity to the start of the next.
const MIN_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// Shortest interval between frames while the HTML is still being parsed.
const PARSE_FRAME_INTERVAL: Duration = Duration::from_millis(300);

/// A rendering opportunity later than this after it was due starts a new
/// frame grid (the page was idle, nothing was due): the grid of an old
/// animation has no meaning for a new one.
const GRID_REANCHOR_AFTER: Duration = Duration::from_millis(100);

/// The first tick at or after `t` of the frame grid through `tick` (ticks
/// one [`MIN_FRAME_INTERVAL`] apart).
fn grid_tick_at_or_after(tick: Instant, t: Instant) -> Instant {
    if t <= tick {
        return tick;
    }
    let interval = MIN_FRAME_INTERVAL.as_nanos();
    let skipped = (t - tick).as_nanos().div_ceil(interval);
    // (Bounded: `t - tick` is at most a few frames in practice.)
    let skipped = u32::try_from(skipped).unwrap_or(u32::MAX);
    tick + MIN_FRAME_INTERVAL * skipped
}

/// When the rendering opportunity after one that was due at `due` and
/// started at `now` is due: the next tick after `now` of the 60 Hz grid
/// through `due`, like vsync. A late wake-up or a long task does not
/// shift the grid (skipped ticks are skipped); an opportunity that comes
/// long after it was due (the page was idle) starts a new grid at `now`.
fn frame_cadence(due: Instant, now: Instant) -> Instant {
    let late = now.saturating_duration_since(due);
    if late >= GRID_REANCHOR_AFTER {
        return now + MIN_FRAME_INTERVAL;
    }
    grid_tick_at_or_after(due + MIN_FRAME_INTERVAL, now + Duration::from_nanos(1))
}

/// When the next frame is due after one that rendered in `cost` and
/// ended at `end`, `cadence` being the next opportunity
/// ([`frame_cadence`]). While the HTML is parsed, frames are rare (the
/// parser and scripts come first). After that, frames follow the grid as
/// in Chrome: a frame that fits its interval keeps the cadence, one that
/// overruns is followed by the first grid tick at or after its end
/// (ticks are skipped, the phase is kept). Tasks and input run between
/// frames (the loop drains its queue before rendering), so a frame's cost
/// alone does not push the next one off the grid.
fn next_frame_after(cadence: Instant, end: Instant, cost: Duration, parse_done: bool) -> Instant {
    if !parse_done {
        return end + PARSE_FRAME_INTERVAL.max(cost * 2);
    }
    grid_tick_at_or_after(cadence, end)
}
/// How often a loaded document is checked for having settled.
const SETTLE_POLL: Duration = Duration::from_millis(50);
/// A loaded page gives back memory it can rebuild on demand (see
/// [`Renderer::trim_memory`]) this long after the load completed...
const TRIM_AFTER_LOAD: Duration = Duration::from_secs(10);
/// ...then again at this interval while it holds syntax trees...
const TRIM_INTERVAL: Duration = Duration::from_secs(30);
/// ...and fully once it has been hidden this long.
const TRIM_WHEN_HIDDEN: Duration = Duration::from_secs(30);
/// How long the full trim of a visible page waits for its garbage
/// collection to run in steps, and how often it looks.
const TRIM_COLLECTION_WAIT: Duration = Duration::from_secs(5);
const TRIM_COLLECTION_POLL: Duration = Duration::from_millis(20);
/// Two clicks closer than this (and 4 px) make a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Most queued user input events handled in one loop iteration after the
/// drain budget ran out (see [`Renderer::run`]).
const MAX_DRAINED_INPUT: usize = 64;

/// Whether `event` is user input (pointer, buttons, keys, wheel).
fn is_user_input(event: &Event) -> bool {
    matches!(event, Event::Browser(msg) if is_user_input_message(msg))
}

/// Whether `msg` is user input (pointer, buttons, keys, wheel).
fn is_user_input_message(msg: &ToRenderer) -> bool {
    matches!(
        msg,
        ToRenderer::PointerMove(_)
            | ToRenderer::PointerLockMove { .. }
            | ToRenderer::MouseButton { .. }
            | ToRenderer::Click { .. }
            | ToRenderer::Touch { .. }
            | ToRenderer::Key { .. }
            | ToRenderer::Wheel { .. }
    )
}

/// Whether `RUSTOMIUM_INPUT_LOG` asks for a trace of the input events
/// dispatched to pages (type, target and its ancestors, canceled or not)
/// on standard error.
fn input_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_INPUT_LOG").is_some_and(|v| !v.is_empty()))
}

/// The browser-side policy for `file:` subresources (stand-in for an IPC
/// request the browser process will validate in P3): a `file:` document may
/// load `file:` stylesheets, images and scripts; nothing else may.
pub(crate) fn local_subresource_request(document: &Url, url: &Url) -> Option<FetchRequest> {
    (document.scheme() == "file" && url.scheme() == "file")
        .then(|| FetchRequest::navigate(url.href()).with_destination(Destination::Document))
}

/// A subresource request for an embedder-defined scheme (`app://`): a
/// document of that scheme may load other URLs of the same scheme; nothing
/// else may (web pages cannot reach the embedder's assets).
pub(crate) fn custom_scheme_request(document: &Url, url: &Url) -> Option<FetchRequest> {
    (document.scheme() == url.scheme() && rustomium_net::is_custom_scheme(url.scheme())).then(
        || FetchRequest::get(url.href()).with_credentials(rustomium_net::CredentialsMode::Omit),
    )
}

/// Entry point of a renderer (see [`crate::spawn_renderer`]).
pub fn renderer_main(endpoint: Endpoint<FromRenderer, ToRenderer>) {
    let Endpoint { sender, receiver } = endpoint;
    // The next page of the site runs mostly the same scripts.
    rustomium_script::keep_code_images();
    // `navigator.userAgentData`'s `platformVersion`.
    rustomium_base::client_hints::set_os_build(rustomium_ipc::os::os_build());
    // `prefers-reduced-motion: reduce` (the user's preference, passed down
    // through the environment).
    if std::env::var_os("RUSTOMIUM_REDUCED_MOTION").is_some_and(|v| v != "0") {
        rustomium_style::media::set_prefers_reduced_motion(true);
    }
    // Test hook (out-of-memory reporting): an allocation beyond the
    // process memory limit of the sandbox, which aborts the renderer.
    if std::env::var_os("RUSTOMIUM_TEST_RENDERER_OOM").is_some_and(|v| v == "1") {
        let huge: Vec<u8> = vec![0; 64 << 30];
        std::hint::black_box(&huge);
    }
    let resources = match receiver.recv() {
        Ok(ToRenderer::Init {
            remote: Some(remote),
            options,
            ..
        }) => match crate::remote::claim(remote, sender.clone()) {
            Ok(r) => {
                rustomium_base::trace::set_process_name("Renderer");
                (r, options)
            }
            Err(_) => return,
        },
        Ok(ToRenderer::Init { token, options, .. }) => match crate::claim(token) {
            Some(r) => (r, options),
            None => return,
        },
        _ => return,
    };
    let (resources, options) = resources;
    let acks = resources.frames.acks();
    let (events_tx, events) = mpsc::channel();
    let forward = events_tx.clone();
    // Stop while a slow script runs: the loop thread is busy, so the
    // forwarder raises the flag the script watchdog watches.
    let script_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = script_stop.clone();
    // Counts the user input forwarded: page tasks yield to it (see
    // `Renderer::input_seen`).
    let input_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let input_count = input_epoch.clone();
    let forwarder = std::thread::Builder::new()
        .name("rustomium-renderer-ipc".into())
        .spawn(move || {
            loop {
                match receiver.recv() {
                    Ok(ToRenderer::FrameAck { frame }) => {
                        if let Some(acks) = &acks {
                            acks.fetch_max(frame, std::sync::atomic::Ordering::AcqRel);
                        }
                    }
                    // A WebGL context waits for it on the page thread.
                    Ok(ToRenderer::WebGlLink(token)) => crate::webgl::deliver(token),
                    Ok(msg) => {
                        if matches!(msg, ToRenderer::Stop) {
                            stop_flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        let stop = matches!(msg, ToRenderer::Shutdown);
                        let input = is_user_input_message(&msg);
                        if forward.send(Event::Browser(msg)).is_err() || stop {
                            return;
                        }
                        // After the send: an epoch the loop has seen means
                        // the event is in its queue.
                        if input {
                            input_count.fetch_add(1, std::sync::atomic::Ordering::Release);
                        }
                    }
                    Err(rustomium_ipc::RecvError::Disconnected) => {
                        let _ = forward.send(Event::BrowserGone);
                        return;
                    }
                    Err(_) => {}
                }
            }
        });
    if forwarder.is_err() {
        return;
    }
    if let Some(storage) = &resources.storage {
        // Storage events (IndexedDB results, `storage` events) wake the loop.
        let wake = std::sync::Mutex::new(events_tx.clone());
        storage.set_waker(Some(std::sync::Arc::new(move || {
            let _ = wake
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(Event::Storage);
        })));
    }
    // Workers: the renderer's agent cluster, worker environment and storage
    // routing (replaces the storage waker installed above).
    crate::workers::init(
        resources.net.clone(),
        resources.storage.clone(),
        events_tx.clone(),
    );
    // Cross-process messaging goes through the browser's broker once it
    // says it runs one (`BrokerEvent::Connect`).
    crate::workers::set_broker_sender(sender.clone(), resources.waker.clone());
    crate::webgl::init(sender.clone(), resources.waker.clone());
    let media_tx = events_tx.clone();
    let frame_clock = frame_clock::FrameClock::new(events_tx.clone());
    let Ok(loader) = Loader::new(resources.net.clone(), events_tx) else {
        return;
    };
    let slow_script = {
        let out = std::sync::Mutex::new(sender.clone());
        let waker = resources.waker.clone();
        rustomium_script::SlowScriptNotice {
            after: Duration::MAX,
            callback: Arc::new(move |running: bool| {
                let sent = out
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send(FromRenderer::SlowScript { running })
                    .is_ok();
                if sent && let Some(w) = &waker {
                    w();
                }
            }),
            stop: script_stop,
        }
    };
    let mut renderer = Renderer::new(sender, resources, loader, options);
    // Media events come on the media process's link; they wake this loop
    // like any other message.
    let media_events = std::sync::Mutex::new(media_tx);
    let grabs = Arc::new(media::GrabBroker::default());
    media::install_grab_broker(grabs.clone());
    let decodes = Arc::new(media::DecodeBroker::default());
    media::install_decode_broker(decodes.clone());
    let jobs = media::job_broker();
    renderer.media.set_forwarder(std::sync::Arc::new(move |m| {
        // Answers to a blocking frame grab go to the waiting thread.
        if grabs.intercept(&m) {
            return;
        }
        // Decoded audio goes straight to `decodeAudioData`.
        if decodes.intercept(&m) {
            return;
        }
        // So do recordings' events.
        if jobs.as_ref().is_some_and(|j| j.intercept(&m)) {
            return;
        }
        let _ = media_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send(Event::Media(m));
    }));
    renderer.slow_script = Some(slow_script);
    renderer.input_epoch = input_epoch;
    renderer.run(&events, frame_clock);
    crate::stats::print_shutdown();
    crate::style_check::print_totals();
    renderer.print_mem_stats("shutdown", false, false);
    renderer.print_mem_stats("shutdown-after-gc", true, true);
    // Pages are gone with the renderer: stop their service workers too.
    drop(renderer);
    crate::workers::shutdown();
}

struct PendingNavigation {
    id: NavigationId,
    url: Url,
    generation: u64,
    /// A form was posted.
    post: bool,
    /// Where it comes from, for Navigation Timing (its response is not
    /// there yet).
    navigation: rustomium_bindings::loadtiming::Navigation,
}

/// Pointer and keyboard state for event dispatch.
#[derive(Default)]
struct InputState {
    /// The element under the pointer (target of over/out/enter/leave).
    hover: Option<NodeId>,
    /// Last pointer position (document coordinates).
    pointer: Option<(f32, f32)>,
    /// The element pressed with the primary button (`:active`).
    active: Option<NodeId>,
    /// A pointer move not yet dispatched (coalesced).
    pending_move: Option<Option<(f32, f32)>>,
    /// Pressed buttons (`MouseEvent.buttons`).
    buttons: u16,
    /// Modifiers of the last input event.
    modifiers: ClickModifiers,
    /// Last click: time, position, click count.
    last_click: Option<(Instant, f32, f32, u32)>,
    /// The browser scrolled the document since the last `scroll` event.
    scrolled: bool,
    /// The viewport changed since the last `resize` event.
    resized: bool,
    /// The screen's size changed since `matchMedia` lists were last
    /// checked (the `device-*` media features).
    screen_resized: bool,
    /// A mouse text selection in progress (see `selection_input.rs`).
    select_drag: Option<selection_input::SelectDrag>,
    /// Input changed the `:hover` / `:active` state since the last frame:
    /// the next one goes out before the page's tasks run.
    restyled: bool,
    /// The compatibility mouse events of a touch tap are being dispatched:
    /// no pointer events (the touch contact had its own) and no pointer
    /// capture.
    compat_mouse: bool,
    /// The last move's delta (`movementX`/`movementY` of `mousemove` and
    /// `pointermove`; zero for other events).
    movement: (f64, f64),
}

/// Deadlines nearer than this ask for fine OS timers...
const FINE_TIMERS_BELOW: Duration = Duration::from_millis(50);
/// ...which are given back after this long without one.
const FINE_TIMERS_FOR: Duration = Duration::from_secs(2);

/// The renderer loop's request for fine OS timers (see
/// `rustomium_ipc::os::set_fine_timers`): held while short timers are due
/// (frames have the frame clock), given back when that has not been so for
/// [`FINE_TIMERS_FOR`] and when the loop ends.
#[derive(Default)]
struct FineTimers {
    /// When the last near deadline was seen, while the request is held.
    near_at: Option<Instant>,
}

impl FineTimers {
    fn update(&mut self, timeout: Duration) {
        let now = Instant::now();
        if timeout < FINE_TIMERS_BELOW {
            if self.near_at.is_none() {
                rustomium_ipc::os::set_fine_timers(true);
            }
            self.near_at = Some(now);
        } else if self.near_at.is_some_and(|t| now - t > FINE_TIMERS_FOR) {
            rustomium_ipc::os::set_fine_timers(false);
            self.near_at = None;
        }
    }
}

impl Drop for FineTimers {
    fn drop(&mut self) {
        if self.near_at.take().is_some() {
            rustomium_ipc::os::set_fine_timers(false);
        }
    }
}

/// `RUSTOMIUM_TRACE_FRAMES`: one line per rendering opportunity that ran
/// `requestAnimationFrame` callbacks, with the time since the previous
/// one (what a page measuring its frame length with `performance.now()`
/// sees), how late the loop woke for it and how late the callbacks ran.
#[derive(Default)]
struct FrameTrace {
    /// The deadline the loop last waited for, and when it woke.
    waited_for: Option<Instant>,
    woke_at: Option<Instant>,
    /// When the previous animation frame's callbacks ran.
    last_raf: Option<Instant>,
}

impl FrameTrace {
    fn enabled() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_TRACE_FRAMES").is_some_and(|v| v != "0"))
    }

    /// The loop woke at `woke` after waiting for `deadline`.
    fn woke(&mut self, deadline: Option<Instant>, woke: Instant) {
        if Self::enabled() {
            self.waited_for = deadline;
            self.woke_at = Some(woke);
        }
    }

    /// Animation frame callbacks run at `now` for a frame due at `due`.
    fn animation_frame(&mut self, due: Instant, now: Instant) {
        if !Self::enabled() {
            return;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let interval = self.last_raf.map_or(0.0, |t| ms(now - t));
        // How late the wait returned for this frame's deadline (when the
        // loop waited for it), and how late the callbacks started.
        let wake = match (self.waited_for, self.woke_at) {
            (Some(d), Some(w)) if d == due => ms(w.saturating_duration_since(d)),
            _ => f64::NAN,
        };
        eprintln!(
            "rustomium-frame: interval {interval:.3} late {:.3} wake {wake:.3}",
            ms(now.saturating_duration_since(due)),
        );
        self.last_raf = Some(now);
    }
}

struct Renderer {
    /// What was computed for the last document, not freed yet.
    retired: Option<crate::engine::RetiredEngine>,
    /// Markup for the next internal page navigation (`NavigateHtml`).
    internal_html: Option<String>,
    /// What the redirects of the next navigation are checked against, if it
    /// is to this URL.
    navigation_guard: Option<(String, Box<rustomium_csp::Guard>)>,
    /// Who started the next navigation, if the browser said.
    initiator: Option<rustomium_net::Initiator>,
    /// When the next navigation started
    /// ([`ToRenderer::NavigationStart`]).
    navigation_start: Option<u64>,
    /// The tab's history before the navigation under way (`history.rs`).
    session: Option<crate::protocol::SessionHistory>,
    /// See `unload.rs`.
    leaving_state: unload::Leaving,
    /// Documents kept for Back and Forward (`bfcache.rs`).
    cache: bfcache::Cache,
    out: Sender<FromRenderer>,
    resources: Resources,
    loader: Loader,
    fonts: Rc<RefCell<FontContext>>,
    options: RendererOptions,
    viewport: Viewport,
    generation: u64,
    pending: Option<PendingNavigation>,
    doc: Option<Document>,
    frame_id: u64,
    /// The last [`ToRenderer::ScrollElements`] update applied (reported
    /// with every frame).
    scroll_seq: u64,
    /// Frame timing trace (`RUSTOMIUM_TRACE_FRAMES`, see [`FrameTrace`]).
    frame_trace: FrameTrace,
    hover: Option<String>,
    /// The page cursor last sent to the browser.
    cursor: crate::protocol::PageCursor,
    input: InputState,
    last_title: Option<String>,
    /// The PDF viewer state last reported (`pdf_viewer.rs`).
    pdf_reported: pdf_viewer::PdfReported,
    /// The page icon URL last fetched for the current document.
    last_favicon: Option<String>,
    /// Embedder settings ([`ToRenderer::Embedder`]).
    embedder: crate::protocol::EmbedderSettings,
    /// Downloads, reload cache modes and password hooks (`features.rs`).
    features: features::FeatureState,
    /// Reports slow script tasks (see [`FromRenderer::SlowScript`]).
    slow_script: Option<rustomium_script::SlowScriptNotice>,
    /// User input events forwarded by the IPC thread so far...
    input_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// ...and the count when the loop last took its queued events: page
    /// tasks stop running (between two tasks) once it moves on, so input
    /// is handled before the rest of the page's tasks.
    input_seen: u64,
    /// Loader results that become page tasks (see
    /// [`Loader::task_results`]), and the count when the loop last took its
    /// queued events: like input, a script or response that arrived ends
    /// the run of page tasks early.
    task_results: Arc<std::sync::atomic::AtomicU64>,
    results_seen: u64,
    /// The page is hidden ([`ToRenderer::SetHidden`]): no frames, no
    /// animation frames, throttled timers.
    hidden: bool,
    /// The document generation, DOM version and tree kind (scripted or
    /// not) subresource discovery last ran for: it walks the whole DOM, and
    /// runs again only after a change (the renderer calls it several times
    /// per update, and while hidden nothing renders to clear `dirty`).
    discovered: Option<(u64, u64, bool)>,
    /// The DOM state of the last discovery walk (see
    /// `Document::mark_discovered`).
    discovered_dom: Option<(u64, usize)>,
    /// When to give back memory next (see [`Renderer::trim_memory`]), and
    /// whether that trim is a full one (after loading, when hidden).
    trim_at: Option<Instant>,
    /// Since when the full trim that is due waits for its garbage
    /// collection, which runs in steps (see `maybe_trim_memory`).
    trim_waiting: Option<Instant>,
    /// When the user's scrolls of these boxes (`None`: the document)
    /// settle, so that their snap containers snap (CSS Scroll Snap 1).
    user_snap: Option<(Instant, Vec<Option<NodeId>>)>,
    trim_full: bool,
    /// [`rustomium_script::syntax_tree_epoch`] after the last trim that
    /// kept no syntax tree.
    trim_epoch: Option<u64>,
    /// The browser was told to release this page's images (hidden); the
    /// next frame sends them again.
    images_released: bool,
    /// The link to this renderer's media process and the players of its
    /// media elements.
    media: rustomium_media::MediaClient,
    /// The current document's media elements.
    media_state: media::MediaState,
    /// DevTools sessions' state (see `devtools.rs`).
    devtools: devtools::DevToolsState,
    /// Out-of-process iframes (see `oopif.rs`).
    oopif: oopif::OopifState,
    /// The accessibility tree (see `accessibility.rs`).
    ax: accessibility::AxState,
}

fn keycode(key: &str) -> u32 {
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Escape" => 27,
        " " => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        "F5" => 116,
        "F6" => 117,
        k => {
            let mut chars = k.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => u32::from(c.to_ascii_uppercase()),
                _ => 0,
            }
        }
    }
}

impl Renderer {
    fn new(
        out: Sender<FromRenderer>,
        resources: Resources,
        loader: Loader,
        options: RendererOptions,
    ) -> Renderer {
        let fonts = match (&resources.fonts, &resources.frames) {
            _ if !options.system_fonts => FontContext::bundled_only(),
            // A renderer process asks the browser's font service.
            (Some(service), _) => FontContext::with_provider(service.clone()),
            // In process: the platform's fonts directly.
            (None, crate::FrameSink::Slot(_)) => FontContext::with_system_fonts(),
            (None, crate::FrameSink::Remote(_)) => FontContext::bundled_only(),
        };
        // Compile threads give their buffers back to the OS before they sleep.
        rustomium_script::set_jit_idle_hook(rustomium_alloc::trim_thread);
        let task_results = loader.task_results();
        Renderer {
            internal_html: None,
            navigation_guard: None,
            initiator: None,
            navigation_start: None,
            session: None,
            leaving_state: unload::Leaving::default(),
            out,
            resources,
            loader,
            fonts: Rc::new(RefCell::new(fonts)),
            options,
            viewport: Viewport::default(),
            generation: 0,
            pending: None,
            cache: bfcache::Cache::default(),
            doc: None,
            retired: None,
            frame_id: 0,
            scroll_seq: 0,
            frame_trace: FrameTrace::default(),
            hover: None,
            cursor: crate::protocol::PageCursor::Default,
            input: InputState::default(),
            last_title: None,
            pdf_reported: None,
            last_favicon: None,
            embedder: crate::protocol::EmbedderSettings::default(),
            features: features::FeatureState::default(),
            slow_script: None,
            input_epoch: Arc::default(),
            input_seen: 0,
            task_results,
            results_seen: 0,
            hidden: false,
            discovered: None,
            discovered_dom: None,
            trim_at: None,
            trim_waiting: None,
            user_snap: None,
            trim_full: false,
            trim_epoch: None,
            images_released: false,
            media: rustomium_media::MediaClient::new(),
            media_state: media::MediaState::default(),
            devtools: devtools::DevToolsState::default(),
            oopif: oopif::OopifState::default(),
            ax: accessibility::AxState::default(),
        }
    }

    fn context(&self) -> DocumentContext {
        DocumentContext {
            fonts: self.fonts.clone(),
            viewport: self.viewport,
            net: self.resources.net.clone(),
            // A sandboxed frame without `allow-scripts` runs none.
            javascript: self.options.javascript
                && !self
                    .oopif
                    .context
                    .as_ref()
                    .is_some_and(oopif::sandbox_blocks_scripts),
            logging: self.options.logging,
            embedder: self.embedder.clone(),
            storage: self.resources.storage.clone(),
            slow_script: self.slow_script.clone(),
            hidden: self.hidden,
            oopif: self.page_oopif(),
        }
    }

    fn send(&self, msg: FromRenderer) {
        if self.out.send(msg).is_ok()
            && let Some(w) = &self.resources.waker
        {
            w();
        }
    }

    /// Prints the memory breakdown of the current document (with
    /// `RUSTOMIUM_MEM_STATS`; see [`crate::memstats`]).
    fn print_mem_stats(&mut self, reason: &str, gc: bool, probe: bool) {
        if crate::memstats::enabled()
            && let Some(doc) = self.doc.as_mut()
        {
            eprintln!(
                "rustomium-mem-stats {}",
                doc.mem_stats_json(reason, gc, probe)
            );
        }
    }

    fn run(&mut self, events: &mpsc::Receiver<Event>, mut frame_clock: frame_clock::FrameClock) {
        // An event received after the drain budget ran out, handled first
        // in the next iteration.
        let mut held: Option<Event> = None;
        // Fine OS timers while deadlines other than frames are near (short
        // timers), since the last near one (see
        // `rustomium_ipc::os::set_fine_timers`).
        let mut fine_timers = FineTimers::default();
        loop {
            let deadline = self.next_deadline();
            let timeout = deadline.map_or(Duration::from_secs(3600), |d| {
                d.saturating_duration_since(Instant::now())
            });
            // A rendering opportunity is woken by the frame clock, on
            // time (the timeout below ends on the OS timer tick and stays
            // as a backstop): it needs no fine OS timers, which only
            // short page timers still ask for (an animating page does not
            // hold the 1 ms system tick).
            let clocked =
                deadline.is_some_and(|d| self.frame_deadline() == Some(d) && frame_clock.arm(d));
            fine_timers.update(if clocked { Duration::MAX } else { timeout });
            let event = match held.take() {
                Some(e) => Ok(e),
                None => events.recv_timeout(timeout),
            };
            self.frame_trace.woke(deadline, Instant::now());
            // Input forwarded after this point is still queued (or was
            // just drained below): the page's tasks give way to it.
            self.input_seen = self.input_epoch.load(std::sync::atomic::Ordering::Acquire);
            self.results_seen = self.task_results.load(std::sync::atomic::Ordering::Acquire);
            let busy = Instant::now();
            match event {
                Ok(event) => {
                    if !self.handle(event) {
                        return;
                    }
                    // Drain whatever else is queued before rendering (for a
                    // bounded time: rendering and the event loop must get
                    // their turn even under a flood of events). Queued user
                    // input is always taken: a press, its release and the
                    // click must not have page timers run between them
                    // (a slow press handler would turn a click into a long
                    // press).
                    let drain_until = Instant::now() + Duration::from_millis(50);
                    let mut inputs = 0;
                    while !self.first_frame_due()
                        && inputs < MAX_DRAINED_INPUT
                        && let Ok(event) = events.try_recv()
                    {
                        if Instant::now() >= drain_until {
                            if !is_user_input(&event) {
                                held = Some(event);
                                break;
                            }
                            inputs += 1;
                        }
                        if !self.handle(event) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.update();
            // What the last document left is freed once this one shows and
            // nothing waits.
            if self.retired.is_some()
                && held.is_none()
                && self
                    .doc
                    .as_ref()
                    .is_none_or(|d| d.first_paint_done || self.hidden)
            {
                match events.try_recv() {
                    Ok(event) => held = Some(event),
                    Err(_) => self.retired = None,
                }
            }
            crate::stats::add_busy(busy.elapsed());
        }
    }

    /// Whether the first frame may be painted now and was not yet.
    fn first_frame_due(&self) -> bool {
        !self.hidden
            && self
                .doc
                .as_ref()
                .is_some_and(|d| !d.first_paint_done && d.first_paint_gate(Instant::now()).is_ok())
    }

    /// The next rendering opportunity, while the document waits for one
    /// (see [`Renderer::next_deadline`]).
    fn frame_deadline(&self) -> Option<Instant> {
        let doc = self.doc.as_ref()?;
        (!self.hidden && doc.first_paint_done).then_some(doc.next_render_at)
    }

    /// When the loop must wake up next.
    fn next_deadline(&self) -> Option<Instant> {
        let Some(doc) = self.doc.as_ref() else {
            return self.kept_deadline();
        };
        let now = Instant::now();
        let mut deadline: Option<Instant> = None;
        let mut at = |t: Instant| deadline = Some(deadline.map_or(t, |d| d.min(t)));
        if self.input.pending_move.is_some() || self.input.scrolled || self.input.resized {
            at(now);
        }
        if let Some(t) = doc.next_script_deadline() {
            // (Tasks that wait for the first frame do not spin the loop.)
            let near = (!self.hidden).then(|| doc.first_frame_near(now)).flatten();
            at(near.map_or(t, |n| n.max(t)));
        }
        if doc.holds_scripts() {
            let near = (!self.hidden).then(|| doc.first_frame_near(now)).flatten();
            at(near.unwrap_or(now));
        }
        if let Some(t) = self.forms_deadline() {
            at(t);
        }
        if (doc.first_paint_done || self.hidden) && !doc.settled_sent && doc.parse_done() {
            at(now + SETTLE_POLL);
        }
        if let Some(t) = self.trim_at {
            at(t);
        }
        if let Some(t) = self.kept_deadline() {
            at(t);
        }
        if let Some((t, _)) = &self.user_snap {
            at(*t);
        }
        if let Some(t) = self.ax.deadline() {
            at(t);
        }
        if self.hidden {
            // No rendering opportunities: frames, animation frames and
            // animations wait until the page is shown.
            return deadline;
        }
        // A frame stops waiting for its stylesheets.
        if let Some(t) = doc.frame_blocking_deadline() {
            at(t);
        }
        if let Some(t) = doc.unseen_text_deadline() {
            at(t);
        }
        if doc.dirty {
            let gate = doc.first_paint_gate(now).err();
            at(gate.map_or(doc.next_render_at, |g| g.max(doc.next_render_at)));
        }
        if doc.wants_animation_frame()
            || doc.first_paint_done && (doc.observations_due() || doc.lazy_check)
        {
            at(doc.next_render_at);
        }
        if doc.first_paint_done
            && let Some(t) = doc.animation_due()
        {
            at(t.max(doc.next_render_at));
        }
        if doc.anim_dirty {
            at(doc.next_render_at);
        }
        deadline
    }

    /// Returns `false` to exit.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::BrowserGone => return false,
            Event::Browser(ToRenderer::Shutdown) => {
                self.unload_and_exit();
                return false;
            }
            Event::Browser(msg) => self.browser_message(msg),
            Event::Doc { generation, event } => self.doc_event(generation, event),
            Event::Timed {
                generation,
                load,
                timing,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    doc.load_timed(load, timing);
                }
            }
            Event::Resource {
                generation,
                key,
                payload,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    let requests = doc.resource_loaded(key, payload);
                    for r in requests {
                        self.loader.fetch_resource(generation, r);
                    }
                }
            }
            Event::Favicon {
                generation,
                url,
                image,
            } => {
                let current = self.doc.as_ref().is_some_and(|d| d.loads == generation);
                if current
                    && self.last_favicon.as_deref() == Some(url.as_str())
                    && let Some(image) = image
                {
                    self.send(FromRenderer::Favicon(crate::protocol::FaviconImage {
                        width: image.width,
                        height: image.height,
                        rgba: image.data,
                    }));
                }
            }
            Event::Script {
                generation,
                id,
                body,
                refused,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    if let Some(why) = refused {
                        doc.with_page(|p| p.console_error(&why));
                    }
                    crate::view::script_trace("Script delivered", id, "");
                    doc.script_arrived(id, body, !self.hidden);
                    self.process_outbox();
                }
            }
            Event::FramePdf {
                generation,
                id,
                url,
                bytes,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    doc.frame_pdf_loaded(id, url, bytes);
                    self.process_outbox();
                }
            }
            Event::Frame {
                generation,
                id,
                result,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    doc.frame_loaded(id, result);
                    self.process_outbox();
                }
            }
            Event::FrameRedirected {
                generation,
                id,
                url,
                keeps_body,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    doc.frame_redirected(id, &url, keeps_body);
                    self.process_outbox();
                }
            }
            Event::Net {
                generation,
                id,
                result,
            } => {
                if let Some(doc) = self.doc.as_mut()
                    && doc.loads == generation
                {
                    doc.net_loaded(id, result);
                }
            }
            // Storage results and agent messages are tasks: they run in
            // `update` after the queued events (running them here would let
            // a page that keeps posting messages keep this loop draining
            // its own wake-ups forever).
            Event::Storage => {}
            // Media job commands: sent in `update` (`send_media`).
            Event::MediaJobs => {}
            // Only wakes the loop: `update` renders when the frame is due.
            Event::FrameDue => {}
            Event::Media(msg) => self.media_event(msg),
        }
        true
    }

    fn browser_message(&mut self, msg: ToRenderer) {
        let _span = rustomium_base::trace::enabled().then(|| {
            let (name, input) = msg.trace_name();
            let cat = if input {
                rustomium_base::trace::Category::Input
            } else {
                rustomium_base::trace::Category::Ipc
            };
            rustomium_base::trace::span(cat, name)
        });
        if let ToRenderer::Trace(control) = msg {
            self.trace_control(control);
            return;
        }
        // File chooser, permissions, fullscreen (page_requests.rs).
        let Some(msg) = self.page_message(msg) else {
            return;
        };
        // Out-of-process iframes (oopif.rs).
        let Some(msg) = self.oopif_message(msg) else {
            return;
        };
        match msg {
            ToRenderer::Init { .. }
            | ToRenderer::FrameAck { .. }
            | ToRenderer::Shutdown
            | ToRenderer::PageReply { .. }
            | ToRenderer::Permissions(_)
            | ToRenderer::PrintBegin
            | ToRenderer::PrintLayout { .. }
            | ToRenderer::PrintEnd
            | ToRenderer::Trace(_)
            | ToRenderer::DropFiles { .. }
            | ToRenderer::FrameSetup { .. }
            | ToRenderer::FrameContext(_)
            | ToRenderer::FrameTree(_)
            | ToRenderer::FrameMessage(_)
            | ToRenderer::RemoteFrameLoaded { .. }
            | ToRenderer::RemoteFrameRefused { .. }
            | ToRenderer::FrameNavigateLocal { .. }
            | ToRenderer::FrameVisibility { .. } => {}
            ToRenderer::Accessibility(req) => self.accessibility_request(req),
            ToRenderer::Navigate { id, url } => self.navigate(id, &url),
            ToRenderer::Reload {
                id,
                url,
                bypass_cache,
            } => self.reload(id, &url, bypass_cache),
            ToRenderer::FillCredentials {
                origin,
                username,
                password,
            } => self.fill_credentials(&origin, &username, &password),
            ToRenderer::FillGeneratedPassword { origin, password } => {
                self.fill_generated(&origin, &password);
            }
            ToRenderer::NavigateHtml { id, url, html } => {
                self.internal_html = Some(html);
                self.navigate(id, &url);
                self.internal_html = None;
            }
            ToRenderer::NavigationGuard { url, csp } => {
                self.navigation_guard = Some((url, csp));
            }
            ToRenderer::NavigationInitiator(i) => self.initiator = Some(i),
            ToRenderer::NavigationStart(at) => self.navigation_start = Some(at),
            ToRenderer::BeforeUnload => self.before_unload(),
            ToRenderer::DropKept => self.drop_kept(0),
            ToRenderer::Park(h) => self.park(&h),
            ToRenderer::ForgetKept(document) => self.forget_document(document),
            ToRenderer::Freeze => self.freeze(),
            ToRenderer::Thaw => self.thaw(),
            ToRenderer::SessionHistory(h) => self.session = Some(h),
            ToRenderer::Traverse { index, url } => self.traverse(index, url),
            ToRenderer::NavigatePost {
                id,
                url,
                body,
                content_type,
            } => self.navigate_with(id, &url, Some(PostBody { body, content_type })),
            ToRenderer::Ping(n) => self.send(FromRenderer::Pong(n)),
            ToRenderer::TaskStats => self.task_stats(),
            ToRenderer::UpdateInternalPage { element, html } => {
                self.update_internal_page(&element, &html);
            }
            ToRenderer::SetHidden(hidden) => self.set_hidden(hidden),
            ToRenderer::Stop => self.stop_loading(),
            ToRenderer::Resize(viewport) => {
                let viewport = viewport.sanitized();
                if viewport != self.viewport {
                    self.viewport = viewport;
                    self.discovered = None;
                    if let Some(doc) = self.doc.as_mut() {
                        doc.engine.borrow_mut().viewport = viewport;
                        doc.dirty = true;
                        doc.next_render_at = Instant::now();
                        self.input.resized = true;
                    }
                }
            }
            ToRenderer::Screen(info) => {
                // The `device-*` media features changed: styles and
                // `matchMedia` lists are evaluated again.
                if self.screen_changed(info)
                    && let Some(doc) = self.doc.as_mut()
                {
                    self.discovered = None;
                    doc.engine.borrow_mut().invalidate_style();
                    doc.dirty = true;
                    doc.next_render_at = Instant::now();
                    self.input.screen_resized = true;
                }
            }
            ToRenderer::Scroll { x, y } => {
                let mut moved = false;
                if let Some(doc) = self.doc.as_mut() {
                    let pos = (x.max(0.0), y.max(0.0));
                    let mut engine = doc.engine.borrow_mut();
                    if engine.scroll != pos {
                        engine.scroll = pos;
                        self.input.scrolled = true;
                        moved = true;
                    }
                }
                if moved {
                    self.user_scrolled(None);
                }
            }
            ToRenderer::PointerMove(pos) => {
                self.input.pending_move = Some(pos);
            }
            ToRenderer::PointerLockMove { dx, dy } => {
                self.flush_pointer_move();
                self.pointer_lock_move(f64::from(dx), f64::from(dy));
            }
            ToRenderer::MouseButton {
                down,
                x,
                y,
                button,
                modifiers,
            } => {
                self.flush_pointer_move();
                self.mouse_button(down, x, y, button, modifiers);
            }
            ToRenderer::Touch {
                phase,
                id,
                x,
                y,
                modifiers,
            } => {
                self.flush_pointer_move();
                self.touch(phase, id, x, y, modifiers);
            }
            ToRenderer::Click {
                x,
                y,
                button,
                modifiers,
            } => {
                self.flush_pointer_move();
                self.click(x, y, button, modifiers);
            }
            ToRenderer::Key {
                down,
                key,
                code,
                text,
                modifiers,
                repeat,
            } => self.key(down, &key, &code, text.as_deref(), modifiers, repeat),
            ToRenderer::Wheel {
                x,
                y,
                dx,
                dy,
                modifiers,
                browser_scrolled,
            } => self.wheel(x, y, dx, dy, modifiers, browser_scrolled),
            ToRenderer::ScrollElements { seq, offsets } => self.scroll_elements(seq, &offsets),
            ToRenderer::Edit(cmd) => {
                self.edit_command(cmd);
                self.process_outbox();
            }
            ToRenderer::ClipboardData { id, data } => {
                self.clipboard_data(id, data);
                self.process_outbox();
            }
            ToRenderer::Find {
                query,
                forward,
                next,
            } => self.find(&query, forward, next),
            ToRenderer::StopFind => self.stop_find(),
            ToRenderer::Pdf(command) => self.pdf_command(command),
            ToRenderer::Embedder(settings) => self.embedder = settings,
            ToRenderer::LoadHtml { id, url, html } => self.load_html(id, &url, &html),
            ToRenderer::EvaluateJs { id, script } => self.evaluate_js(id, script),
            ToRenderer::HostReply {
                document,
                id,
                result,
            } => {
                let (ok, payload) = match result {
                    Ok(json) => (true, json),
                    Err(message) => (false, message),
                };
                self.call_bridge_hook(
                    Some(document),
                    "hostReply",
                    &[
                        InitValue::Number(id as f64),
                        InitValue::Bool(ok),
                        InitValue::Str(payload),
                    ],
                );
            }
            ToRenderer::PostMessage { data } => {
                self.call_bridge_hook(None, "hostMessage", &[InitValue::Str(data)]);
            }
            ToRenderer::Broker(event) => crate::workers::broker_event(event),
            ToRenderer::Media(reply) => self.media_reply(&reply),
            // Intercepted by the forwarder (see `webgl`).
            ToRenderer::WebGlLink(token) => crate::webgl::deliver(token),
            ToRenderer::DevTools {
                session,
                request,
                method,
                params,
            } => self.devtools_message(session, request, &method, &params),
        }
    }

    // ------------------------------------------------------------ embedders

    /// Calls a host bridge hook of the current document (only if it is
    /// `document`, when given); returns the hook's result.
    fn call_bridge_hook(
        &mut self,
        document: Option<u64>,
        hook: &str,
        args: &[InitValue],
    ) -> Option<bool> {
        let doc = self.doc.as_mut()?;
        if document.is_some_and(|d| d != doc.generation) {
            return None;
        }
        let r = doc.with_page(|p| p.call_hook(hook, args)).flatten();
        doc.after_script();
        self.process_outbox();
        r
    }

    /// Starts tracing, or sends what was recorded (labelled with the
    /// document's URL).
    fn trace_control(&mut self, control: rustomium_base::trace::Control) {
        if let Some(doc) = &self.doc {
            rustomium_base::trace::set_process_labels(vec![doc.url.href()]);
        }
        for chunk in rustomium_base::trace::handle_control(control) {
            self.send(FromRenderer::Trace(Box::new(chunk)));
        }
    }

    fn evaluate_js(&mut self, id: u64, script: String) {
        let accepted = self.call_bridge_hook(
            None,
            "hostEval",
            &[InitValue::Number(id as f64), InitValue::Str(script)],
        );
        if accepted != Some(true) {
            let reason = if !self.options.javascript {
                "JavaScript is disabled"
            } else if self.embedder.host_bridge.is_none() {
                "the host bridge is not enabled"
            } else {
                "the document has no script context"
            };
            self.send(FromRenderer::EvalResult {
                id,
                result: Err(reason.into()),
            });
        }
    }

    /// Loads `html` as a new document at `url` (embedders).
    fn load_html(&mut self, id: NavigationId, url: &str, html: &str) {
        let Ok(url) = Url::parse(url) else {
            return;
        };
        self.send(FromRenderer::LoadState {
            id,
            state: LoadState::Loading,
        });
        let generation = self.new_generation();
        self.pending = None;
        let ctx = self.context();
        let doc = Document::new(
            id,
            generation,
            url,
            BodyKind::Html,
            Some("utf-8".into()),
            200,
            &ctx,
        );
        self.commit(doc, false);
        if let Some(doc) = self.doc.as_mut()
            && doc.generation == generation
        {
            doc.feed(html.as_bytes());
            doc.finish_body();
        }
        self.process_outbox();
    }

    // ------------------------------------------------------------ input

    /// Init members shared by mouse, pointer and wheel events.
    fn mouse_init(
        &self,
        target: NodeId,
        x: f32,
        y: f32,
        button: i16,
        detail: u32,
        related: Option<NodeId>,
    ) -> Vec<(&'static str, InitValue)> {
        let Some(doc) = self.doc.as_ref() else {
            return Vec::new();
        };
        // Targets inside frames get coordinates of their frame's viewport.
        let ((x, y), (cx, cy)) = doc.local_point(target, x, y);
        let (cx, cy) = (f64::from(cx), f64::from(cy));
        let padding_origin = doc.dom().and_then(|(dom, document)| {
            doc.engine
                .borrow_mut()
                .metrics(&dom, document, target)
                .and_then(|m| m.padding_box)
                .map(|r| (r.x, r.y))
        });
        let (ox, oy) =
            padding_origin.map_or((cx, cy), |(px, py)| (f64::from(x) - px, f64::from(y) - py));
        let m = self.input.modifiers;
        let n = InitValue::Number;
        vec![
            ("clientX", n(cx)),
            ("clientY", n(cy)),
            ("screenX", n(cx)),
            ("screenY", n(cy)),
            ("pageX", n(f64::from(x))),
            ("pageY", n(f64::from(y))),
            ("offsetX", n(ox)),
            ("offsetY", n(oy)),
            ("button", n(f64::from(button))),
            ("buttons", n(f64::from(self.input.buttons))),
            ("detail", n(f64::from(detail))),
            ("ctrlKey", InitValue::Bool(m.ctrl)),
            ("shiftKey", InitValue::Bool(m.shift)),
            ("altKey", InitValue::Bool(m.alt)),
            ("metaKey", InitValue::Bool(m.meta)),
            ("relatedTarget", InitValue::Node(related)),
            ("movementX", n(self.input.movement.0)),
            ("movementY", n(self.input.movement.1)),
            ("pointerId", n(1.0)),
            ("pointerType", InitValue::Str("mouse".into())),
            ("isPrimary", InitValue::Bool(true)),
            ("width", n(1.0)),
            ("height", n(1.0)),
            (
                "pressure",
                n(if self.input.buttons != 0 { 0.5 } else { 0.0 }),
            ),
        ]
    }

    /// Dispatches `type_` at `target`; returns `false` if canceled.
    fn dispatch(&mut self, target: NodeId, type_: &str, init: &[(&str, InitValue)]) -> bool {
        if self.input.compat_mouse && type_.starts_with("pointer") {
            return true;
        }
        let Some(doc) = self.doc.as_mut() else {
            return true;
        };
        let started = Instant::now();
        let r = doc
            .with_page(|p| p.dispatch_input(target, type_, init))
            .unwrap_or(true);
        doc.after_script();
        if input_log() && !type_.ends_with("move") {
            static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            let at = started.duration_since(*EPOCH.get_or_init(Instant::now));
            let path = self.describe_node(target);
            eprintln!(
                "rustomium input: {:.3} s {type_} -> {path} (not canceled: {r}, {:.1} ms)",
                at.as_secs_f64(),
                started.elapsed().as_secs_f64() * 1e3
            );
        }
        r
    }

    /// `tag#id.class` of `n` and its ancestors (`RUSTOMIUM_INPUT_LOG`).
    fn describe_node(&self, n: NodeId) -> String {
        let Some((dom, _)) = self.doc.as_ref().and_then(|d| d.dom()) else {
            return String::new();
        };
        if !dom.contains(n) {
            return "(gone)".into();
        }
        std::iter::once(n)
            .chain(dom.ancestors(n))
            .filter_map(|a| {
                let e = dom.element(a)?;
                let mut s = e.local_name.to_string();
                if let Some(id) = e.attribute("id") {
                    s.push('#');
                    s.push_str(id);
                }
                if let Some(c) = e.attribute("class") {
                    for c in c.split_whitespace().take(2) {
                        s.push('.');
                        s.push_str(c);
                    }
                }
                Some(s)
            })
            .take(8)
            .collect::<Vec<_>>()
            .join(" < ")
    }

    fn has_page(&mut self) -> bool {
        self.doc.as_ref().is_some_and(Document::has_page)
    }

    /// The element under (x, y), or, while the pointer is locked, the lock
    /// target (all mouse events go to it, Pointer Lock 2.0 §4).
    fn element_at(&self, x: f32, y: f32) -> Option<NodeId> {
        let doc = self.doc.as_ref()?;
        if let Some(t) = self.pointer_lock_target() {
            return Some(t);
        }
        doc.element_at(x, y)
    }

    /// The pointer lock target, if the pointer is locked.
    fn pointer_lock_target(&self) -> Option<NodeId> {
        let (dom, _) = self.doc.as_ref()?.dom()?;
        dom.pointer_lock_element()
    }

    /// A move of the locked pointer by (dx, dy): `pointermove` and
    /// `mousemove` at the lock target, with the cursor where it was.
    fn pointer_lock_move(&mut self, dx: f64, dy: f64) {
        let Some(t) = self.pointer_lock_target() else {
            return;
        };
        let (x, y) = self.input.pointer.unwrap_or((0.0, 0.0));
        self.input.movement = (dx, dy);
        let init = self.mouse_init(t, x, y, 0, 0, None);
        self.input.movement = (0.0, 0.0);
        self.dispatch(t, "pointermove", &init);
        self.dispatch(t, "mousemove", &init);
    }

    /// Inclusive ancestor elements of `n`, from `n` up.
    fn element_chain(&self, n: Option<NodeId>) -> Vec<NodeId> {
        let Some(n) = n else { return Vec::new() };
        let Some((dom, _)) = self.doc.as_ref().and_then(|d| d.dom()) else {
            return Vec::new();
        };
        if !dom.contains(n) {
            return Vec::new();
        }
        std::iter::once(n)
            .chain(dom.ancestors(n))
            .filter(|&a| dom.element(a).is_some())
            .collect()
    }

    fn flush_pointer_move(&mut self) {
        let Some(pos) = self.input.pending_move.take() else {
            return;
        };
        // Locked: the move is a delta at the lock target (no hover or
        // boundary changes).
        if self.pointer_lock_target().is_some() {
            if let (Some((x, y)), Some((ox, oy))) = (pos, self.input.pointer) {
                self.pointer_lock_move(f64::from(x - ox), f64::from(y - oy));
                self.input.pointer = pos;
            }
            return;
        }
        let movement = match (pos, self.input.pointer) {
            (Some((x, y)), Some((ox, oy))) => (f64::from(x - ox), f64::from(y - oy)),
            _ => (0.0, 0.0),
        };
        self.input.pointer = pos;
        self.update_hover();
        self.forms_pointer_move();
        if let Some((x, y)) = pos
            && self.input.select_drag.is_some()
        {
            self.selection_drag(x, y);
        }
        if !self.has_page() {
            return;
        }
        let hit = pos.and_then(|(x, y)| self.element_at(x, y));
        let (x, y) = pos.unwrap_or((-1.0, -1.0));
        // A captured pointer is over its capture target (boundary events
        // included), wherever it is.
        let target = self.pointer_capture_target(hit, x, y, false).or(hit);
        self.pointer_moved_to(target, x, y, movement);
    }

    /// Process pending pointer capture before a pointer event of the
    /// mouse at (x, y) over `hit` (after the implicit release of capture
    /// first when `release`): the capture target, if the pointer is
    /// captured. Pointer events and their compatibility mouse events go
    /// to it instead of the hit-test result (Pointer Events 3 §9, §11).
    fn pointer_capture_target(
        &mut self,
        hit: Option<NodeId>,
        x: f32,
        y: f32,
        release: bool,
    ) -> Option<NodeId> {
        if self.input.compat_mouse {
            return None;
        }
        let probe = hit.or(self.input.hover)?;
        let init = self.mouse_init(probe, x, y, 0, 0, None);
        let doc = self.doc.as_mut()?;
        let r = doc
            .with_page(|p| p.process_pointer_capture(&init, release))
            .flatten();
        doc.after_script();
        r
    }

    /// Moves the pointer over `target` (the hit-test result or the capture
    /// target): boundary events from the previous target, then
    /// `pointermove` and `mousemove`.
    fn pointer_moved_to(&mut self, target: Option<NodeId>, x: f32, y: f32, movement: (f64, f64)) {
        self.pointer_boundary(target, x, y);
        if let Some(t) = target {
            self.input.movement = movement;
            let init = self.mouse_init(t, x, y, 0, 0, None);
            self.input.movement = (0.0, 0.0);
            self.dispatch(t, "pointermove", &init);
            self.dispatch(t, "mousemove", &init);
        }
    }

    /// Boundary events (`pointerout`, `pointerleave`, `pointerover`,
    /// `pointerenter` and their mouse events) for the pointer moving from
    /// the previous target to `target`.
    fn pointer_boundary(&mut self, target: Option<NodeId>, x: f32, y: f32) {
        let old = self.input.hover;
        if target != old {
            let old_chain = self.element_chain(old);
            let new_chain = self.element_chain(target);
            if let Some(o) = old_chain.first().copied() {
                let init = self.mouse_init(o, x, y, 0, 0, target);
                self.dispatch(o, "pointerout", &init);
                self.dispatch(o, "mouseout", &init);
                for &a in old_chain.iter().filter(|a| !new_chain.contains(a)) {
                    let init = self.mouse_init(a, x, y, 0, 0, target);
                    self.dispatch(a, "pointerleave", &init);
                    self.dispatch(a, "mouseleave", &init);
                }
            }
            if let Some(t) = new_chain.first().copied() {
                let init = self.mouse_init(t, x, y, 0, 0, old);
                self.dispatch(t, "pointerover", &init);
                self.dispatch(t, "mouseover", &init);
                for &a in new_chain.iter().rev().filter(|a| !old_chain.contains(a)) {
                    let init = self.mouse_init(a, x, y, 0, 0, old);
                    self.dispatch(a, "pointerenter", &init);
                    self.dispatch(a, "mouseenter", &init);
                }
            }
            self.input.hover = target;
        }
        self.update_element_state();
    }

    /// A touch contact (see `ToRenderer::Touch`): the page's `touchInput`
    /// hook dispatches the pointer and touch events and pans; a tap then
    /// gets the compatibility mouse events and `click` (Touch Events §8,
    /// Pointer Events §11.2), as a mouse click there would.
    fn touch(&mut self, phase: TouchPhase, id: u64, x: f32, y: f32, modifiers: ClickModifiers) {
        self.input.modifiers = modifiers;
        let tap = if self.has_page() {
            // A touch's end is activation-triggering (HTML §6.4.1).
            if phase == TouchPhase::End {
                self.activate();
            }
            let hit = self.element_at(x, y);
            let ((px, py), (cx, cy)) = match (hit, self.doc.as_ref()) {
                (Some(h), Some(doc)) => doc.local_point(h, x, y),
                (None, Some(doc)) => {
                    let root = doc
                        .dom()
                        .and_then(|(d, document)| d.document_element(document));
                    match root {
                        Some(r) => doc.local_point(r, x, y),
                        None => ((x, y), (x, y)),
                    }
                }
                _ => ((x, y), (x, y)),
            };
            let n = |v: f32| InitValue::Number(f64::from(v));
            let m = modifiers;
            let args = [
                InitValue::Str(phase.as_str().into()),
                InitValue::Number(id as f64),
                InitValue::Node(hit),
                n(cx),
                n(cy),
                n(px),
                n(py),
                InitValue::Bool(m.ctrl),
                InitValue::Bool(m.shift),
                InitValue::Bool(m.alt),
                InitValue::Bool(m.meta),
            ];
            let Some(doc) = self.doc.as_mut() else { return };
            let tap = doc
                .with_page(|p| {
                    let tap = p.call_hook("touchInput", &args).unwrap_or(false);
                    tap.then(|| p.call_hook("touchTapMouse", &[]).unwrap_or(true))
                })
                .flatten();
            doc.after_script();
            tap
        } else {
            // Pages without scripts: a tap clicks.
            (phase == TouchPhase::End).then_some(true)
        };
        let Some(mouse) = tap else { return };
        self.input.compat_mouse = true;
        // Taps are single clicks (no `dblclick`).
        let last_click = self.input.last_click.take();
        if mouse {
            self.input.pending_move = Some(Some((x, y)));
            self.flush_pointer_move();
            self.mouse_button(true, x, y, MouseButton::Primary, modifiers);
            self.mouse_button(false, x, y, MouseButton::Primary, modifiers);
        }
        self.click(x, y, MouseButton::Primary, modifiers);
        self.input.compat_mouse = false;
        self.input.last_click = last_click;
    }

    fn activate(&mut self) {
        if let Some(doc) = self.doc.as_ref() {
            let mut out = doc.outbox.borrow_mut();
            out.activation = Some(Instant::now());
            out.sticky_activation = true;
            out.activations += 1;
        }
    }

    fn mouse_button(
        &mut self,
        down: bool,
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: ClickModifiers,
    ) {
        self.input.modifiers = modifiers;
        if down {
            self.input.buttons |= button.dom_buttons_bit();
        } else {
            self.input.buttons &= !button.dom_buttons_bit();
        }
        if button == MouseButton::Primary {
            self.input.active = if down { self.element_at(x, y) } else { None };
            self.update_element_state();
        }
        // An open drop-down takes presses (form controls, forms_input.rs).
        if button == MouseButton::Primary && self.forms_popup_mouse(down, x, y) {
            return;
        }
        if !self.has_page() {
            if down && button == MouseButton::Primary {
                self.forms_static_focus(x, y);
            }
            self.forms_mouse(down, x, y, button, modifiers, true);
            return;
        }
        self.activate();
        let hit = self.element_at(x, y);
        let captured = self.pointer_capture_target(hit, x, y, false);
        let Some(target) = captured.or(hit) else {
            return;
        };
        if captured.is_some() {
            self.pointer_boundary(Some(target), x, y);
        }
        let init = self.mouse_init(target, x, y, button.dom_button(), 1, None);
        let (pointer, mouse) = if down {
            ("pointerdown", "mousedown")
        } else {
            ("pointerup", "mouseup")
        };
        let p = self.dispatch(target, pointer, &init);
        if !down {
            self.release_pointer_capture(hit, x, y, captured.is_some());
        }
        if down && button == MouseButton::Primary {
            self.light_dismiss(Some(target));
        }
        let m = self.dispatch(target, mouse, &init);
        if down
            && p
            && m
            && button == MouseButton::Primary
            && let Some(doc) = self.doc.as_mut()
        {
            doc.with_page(|p| p.focus_at(Some(target)));
            doc.after_script();
        }
        self.forms_sync_focus(false);
        self.forms_mouse(down, x, y, button, modifiers, p && m);
        if button == MouseButton::Primary {
            if !down {
                self.selection_release();
            } else if p && m && !self.is_form_control(target) {
                let count = self.press_count(x, y);
                self.selection_press(x, y, modifiers, count);
            }
        }
    }

    /// The implicit release of pointer capture right after `pointerup`:
    /// `lostpointercapture`, then boundary events to where the pointer is
    /// (`hit`) if it was captured.
    fn release_pointer_capture(&mut self, hit: Option<NodeId>, x: f32, y: f32, captured: bool) {
        let after = self.pointer_capture_target(hit, x, y, true);
        if captured && after.is_none() && self.has_page() {
            self.pointer_boundary(hit, x, y);
        }
    }

    /// Whether `n` is (inside) a form control that handles the mouse
    /// itself.
    fn is_form_control(&self, n: NodeId) -> bool {
        let Some((dom, _)) = self.doc.as_ref().and_then(|d| d.dom()) else {
            return false;
        };
        dom.contains(n)
            && std::iter::once(n).chain(dom.ancestors(n)).any(|a| {
                ["input", "textarea", "select", "button", "option"]
                    .iter()
                    .any(|t| dom.is_html_element(a, t))
                    || ((dom.is_html_element(a, "audio") || dom.is_html_element(a, "video"))
                        && dom.has_attribute(a, "controls"))
            })
    }

    /// The click count a press at (x, y) would have (double / triple).
    fn press_count(&self, x: f32, y: f32) -> u32 {
        match self.input.last_click {
            Some((at, lx, ly, n))
                if Instant::now().duration_since(at) < DOUBLE_CLICK
                    && (lx - x).abs() <= 4.0
                    && (ly - y).abs() <= 4.0 =>
            {
                n + 1
            }
            _ => 1,
        }
    }

    fn click(&mut self, x: f32, y: f32, button: MouseButton, modifiers: ClickModifiers) {
        self.input.modifiers = modifiers;
        let target = self.element_at(x, y);
        let mut not_canceled = true;
        if self.has_page()
            && let Some(t) = target
        {
            self.activate();
            let now = Instant::now();
            let count = match self.input.last_click {
                Some((at, lx, ly, n))
                    if button == MouseButton::Primary
                        && now.duration_since(at) < DOUBLE_CLICK
                        && (lx - x).abs() <= 4.0
                        && (ly - y).abs() <= 4.0 =>
                {
                    n + 1
                }
                _ => 1,
            };
            if button == MouseButton::Primary {
                self.input.last_click = Some((now, x, y, count));
            }
            let type_ = match button {
                MouseButton::Primary => "click",
                MouseButton::Middle => "auxclick",
                MouseButton::Secondary => "contextmenu",
            };
            let init = self.mouse_init(t, x, y, button.dom_button(), count, None);
            not_canceled = self.dispatch(t, type_, &init);
            if button == MouseButton::Primary && count == 2 {
                self.dispatch(t, "dblclick", &init);
            }
            // Activation (labels focus their control) may move the focus.
            self.forms_sync_focus(false);
        }
        if !not_canceled || button == MouseButton::Secondary {
            return;
        }
        // The buttons of a PDF viewer's own toolbar (pdf_viewer.rs).
        if button == MouseButton::Primary
            && let Some(t) = target
            && self.pdf_toolbar_click(t)
        {
            return;
        }
        if !self.has_page()
            && button == MouseButton::Primary
            && let Some(t) = target
            && self.forms_static_activate(t)
        {
            return;
        }
        if button == MouseButton::Primary
            && !modifiers.command
            && !modifiers.shift
            && let Some(t) = target
            && let Some(doc) = self.doc.as_mut()
            && doc.is_script_link(t)
        {
            doc.follow_link(t, None, "");
            self.process_outbox();
            return;
        }
        let Some(doc) = self.doc.as_ref() else { return };
        let link = match target {
            Some(t) => doc.link_for(t),
            None => doc.link_at(x, y).map(|u| (u, String::new())),
        };
        let Some((url, target_attr)) = link else {
            return;
        };
        let ancestor = button == MouseButton::Primary
            && !modifiers.command
            && !modifiers.shift
            && self.is_frame()
            && matches!(
                target_attr.trim().to_ascii_lowercase().as_str(),
                "_top" | "_parent"
            );
        if ancestor {
            self.navigate_ancestor(target_attr.trim(), &url);
            return;
        }
        let Some(doc) = self.doc.as_ref() else { return };
        if button == MouseButton::Primary && !modifiers.command && !modifiers.shift {
            let t = target_attr.trim();
            let frame = match t.to_ascii_lowercase().as_str() {
                "_top" | "_blank" | "_parent" => None,
                "" | "_self" => target.and_then(|n| doc.frame_of(n)),
                _ => doc.named_frame(t),
            };
            if let Some(frame) = frame
                && let Some(doc) = self.doc.as_mut()
            {
                match target {
                    Some(t) => {
                        doc.follow_link(t, Some(frame), &url);
                    }
                    None => doc.navigate_frame(frame, &url),
                }
                self.process_outbox();
                return;
            }
        }
        if button == MouseButton::Primary
            && !modifiers.command
            && self.link_download(target, &url, modifiers)
        {
            return;
        }
        let disposition = match (button, modifiers.command, modifiers.shift) {
            (MouseButton::Middle, _, shift) | (MouseButton::Primary, true, shift) => {
                if shift {
                    Disposition::NewForegroundTab
                } else {
                    Disposition::NewBackgroundTab
                }
            }
            (MouseButton::Primary, false, true) => Disposition::NewForegroundTab,
            _ if target_attr.eq_ignore_ascii_case("_blank") => Disposition::NewForegroundTab,
            _ => Disposition::CurrentTab,
        };
        // A link followed in this tab: the page's Navigation API sees it
        // first (fragments stay in the document, `navigate` listeners may
        // cancel or intercept it).
        let url = match (disposition, target) {
            (Disposition::CurrentTab, Some(t)) if !self.is_frame() => {
                let Some(doc) = self.doc.as_mut() else { return };
                let out = doc.follow_link(t, None, &url);
                self.process_outbox();
                match out {
                    Some(u) => u,
                    None => return,
                }
            }
            _ => url,
        };
        self.send(FromRenderer::OpenUrl { url, disposition });
    }

    fn key(
        &mut self,
        down: bool,
        key: &str,
        code: &str,
        text: Option<&str>,
        modifiers: ClickModifiers,
        repeat: bool,
    ) {
        self.input.modifiers = modifiers;
        if down {
            self.note_typing();
        }
        if !self.has_page() {
            // Pages without scripts: form controls and links only.
            if down
                && !self.forms_key(key, text, modifiers)
                && key == "Enter"
                && let Some(f) = self.forms_focused()
                && let Some((url, _)) = self.doc.as_ref().and_then(|d| d.link_for(f))
            {
                self.send(FromRenderer::OpenUrl {
                    url,
                    disposition: Disposition::CurrentTab,
                });
            }
            return;
        }
        let Some(doc) = self.doc.as_mut() else { return };
        let focused = doc.with_page(|p| p.focused()).flatten();
        let target = focused.or_else(|| {
            let (dom, document) = doc.dom()?;
            dom.children(dom.document_element(document)?)
                .find(|&n| dom.is_html_element(n, "body"))
                .or_else(|| dom.document_element(document))
        });
        let Some(target) = target else { return };
        if down && key != "Escape" {
            self.activate();
        }
        let code_num = f64::from(keycode(key));
        let m = modifiers;
        let mut init = vec![
            ("key", InitValue::Str(key.to_owned())),
            ("code", InitValue::Str(code.to_owned())),
            ("location", InitValue::Number(0.0)),
            ("repeat", InitValue::Bool(repeat)),
            ("ctrlKey", InitValue::Bool(m.ctrl)),
            ("shiftKey", InitValue::Bool(m.shift)),
            ("altKey", InitValue::Bool(m.alt)),
            ("metaKey", InitValue::Bool(m.meta)),
            ("keyCode", InitValue::Number(code_num)),
            ("which", InitValue::Number(code_num)),
            ("charCode", InitValue::Number(0.0)),
        ];
        let not_canceled = self.dispatch(target, if down { "keydown" } else { "keyup" }, &init);
        if !down || !not_canceled {
            return;
        }
        if let Some(c) = text.and_then(|t| t.chars().next())
            && !c.is_control()
            && !m.ctrl
            && !m.meta
        {
            let cc = f64::from(u32::from(c));
            for (k, v) in init.iter_mut() {
                if matches!(*k, "keyCode" | "which" | "charCode") {
                    *v = InitValue::Number(cc);
                }
            }
            self.dispatch(target, "keypress", &init);
        }
        // Form controls (forms_input.rs), then page selection, editing and
        // the top layer (selection_input.rs).
        self.forms_sync_focus(false);
        if self.forms_key(key, text, modifiers) {
            return;
        }
        if self.selection_key(key, text, modifiers) {
            self.process_outbox();
            return;
        }
        if key == "Enter"
            && let Some(f) = focused
            && let Some(doc) = self.doc.as_mut()
            && doc.is_script_link(f)
        {
            doc.follow_link(f, None, "");
            self.process_outbox();
            return;
        }
        if key == "Enter"
            && let Some(f) = focused
            && let Some(doc) = self.doc.as_ref()
            && let Some((url, target_attr)) = doc.link_for(f)
        {
            let disposition = if target_attr.eq_ignore_ascii_case("_blank") {
                Disposition::NewForegroundTab
            } else {
                Disposition::CurrentTab
            };
            self.send(FromRenderer::OpenUrl { url, disposition });
        }
    }

    /// The browser's compositor scrolled `overflow` scrollers: their
    /// elements take the offsets (clamped) and get `scroll` events.
    fn scroll_elements(&mut self, seq: u64, offsets: &[(u64, f32, f32)]) {
        self.scroll_seq = self.scroll_seq.max(seq);
        let Some(doc) = self.doc.as_mut() else { return };
        let scrolled: Vec<NodeId> = offsets
            .iter()
            .filter_map(|&(id, x, y)| {
                let node = NodeId::from_bits(id);
                doc.scroll_element_to(node, x, y).then_some(node)
            })
            .collect();
        if input_log() {
            eprintln!("rustomium input: compositor scrolled {offsets:?} (update {seq})");
        }
        if scrolled.is_empty() {
            // Nothing moved, but the browser waits for the number.
            doc.dirty = true;
            return;
        }
        let scrolled_nodes = scrolled.clone();
        for node in scrolled {
            doc.with_page(|p| p.dispatch_simple_event(node, "scroll", false));
        }
        doc.after_script();
        for node in scrolled_nodes {
            self.user_scrolled(Some(node));
        }
    }

    fn wheel(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        modifiers: ClickModifiers,
        browser_scrolled: bool,
    ) {
        self.input.modifiers = modifiers;
        if !self.has_page() {
            return;
        }
        let Some(target) = self.element_at(x, y) else {
            return;
        };
        if browser_scrolled {
            // The browser scrolled the document or a scroller: the page
            // only hears of it (the event cannot be canceled any more).
            let mut init = self.mouse_init(target, x, y, 0, 0, None);
            init.push(("deltaX", InitValue::Number(f64::from(dx))));
            init.push(("deltaY", InitValue::Number(f64::from(dy))));
            init.push(("deltaZ", InitValue::Number(0.0)));
            init.push(("deltaMode", InitValue::Number(0.0)));
            self.dispatch(target, "wheel", &init);
            return;
        }
        // A scrollable frame under the pointer scrolls (the browser leaves
        // the page alone over the frame's scroll region).
        let frame_scrolled = self
            .doc
            .as_mut()
            .is_some_and(|doc| doc.scroll_frame_at(x, y, dx, dy));
        let mut init = self.mouse_init(target, x, y, 0, 0, None);
        init.push(("deltaX", InitValue::Number(f64::from(dx))));
        init.push(("deltaY", InitValue::Number(f64::from(dy))));
        init.push(("deltaZ", InitValue::Number(0.0)));
        init.push(("deltaMode", InitValue::Number(0.0)));
        let not_canceled = self.dispatch(target, "wheel", &init);
        // Then the innermost scroll container under the pointer that can
        // move that way (an `overflow: auto` box; its scrollport is a
        // scroll region too, so the browser leaves the page alone there).
        if !not_canceled || frame_scrolled {
            return;
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if let Some(scrolled) = doc.scroll_box_at(target, x, y, dx, dy) {
            if input_log() {
                let to = self
                    .doc
                    .as_ref()
                    .and_then(|d| d.engine.borrow().element_scroll.get(&scrolled).copied());
                eprintln!(
                    "rustomium input: wheel scrolled {} to {to:?}",
                    self.describe_node(scrolled)
                );
            }
            let Some(doc) = self.doc.as_mut() else { return };
            doc.with_page(|p| p.dispatch_simple_event(scrolled, "scroll", false));
            doc.after_script();
        } else if self.oopif.context.is_some() {
            // An out-of-process iframe scrolls its document itself (the
            // browser shows the offset it reports); at its edge the parent
            // scrolls.
            let to = doc.dom().map(|(dom, document)| {
                let mut engine = doc.engine.borrow_mut();
                let (sx, sy) = engine.scroll;
                engine.clamp_scroll(&dom, document, sx + dx, sy + dy)
            });
            match to {
                Some((sx, sy)) if (sx, sy) != doc.engine.borrow().scroll => {
                    doc.engine.borrow_mut().scroll = (sx, sy);
                    self.input.scrolled = true;
                    self.send(FromRenderer::ScrollTo { x: sx, y: sy });
                    self.user_scrolled(None);
                }
                _ => self.send(FromRenderer::WheelUnhandled { dx, dy }),
            }
        } else if doc.in_scroll_region(x, y) {
            // The browser left the page alone over the scroll container,
            // which cannot move further that way: the page scrolls
            // instead (scroll chaining).
            let to = doc.dom().map(|(dom, document)| {
                let mut engine = doc.engine.borrow_mut();
                let (sx, sy) = engine.scroll;
                engine.clamp_scroll(&dom, document, sx + dx, sy + dy)
            });
            if input_log() {
                let from = doc.engine.borrow().scroll;
                eprintln!("rustomium input: wheel chains to the page: {from:?} -> {to:?}");
            }
            if let Some((sx, sy)) = to
                && (sx, sy) != doc.engine.borrow().scroll
            {
                doc.engine.borrow_mut().scroll = (sx, sy);
                self.send(FromRenderer::ScrollTo { x: sx, y: sy });
            }
        }
    }

    fn update_hover(&mut self) {
        let _forced = rustomium_base::trace::forced_by(|| "hover update".into());
        let link = match (self.input.pointer, self.doc.as_ref()) {
            (Some((x, y)), Some(doc)) => doc.link_at(x, y),
            _ => None,
        };
        let cursor = match (self.input.pointer, self.doc.as_ref()) {
            (Some((x, y)), Some(doc)) => {
                doc.dom()
                    .map_or(crate::protocol::PageCursor::Default, |(dom, document)| {
                        doc.engine
                            .borrow_mut()
                            .cursor_at(&dom, document, x, y, link.is_some())
                    })
            }
            _ => crate::protocol::PageCursor::Default,
        };
        if link != self.hover {
            self.hover = link.clone();
            self.send(FromRenderer::Hover(link));
        }
        if cursor != self.cursor {
            self.cursor = cursor;
            self.send(FromRenderer::Cursor(cursor));
        }
    }

    /// Pushes the hovered/pressed elements to the style engine; a change
    /// schedules a restyle and repaint (pointer moves within the same
    /// element do not).
    fn update_element_state(&mut self) {
        let state = crate::element_state::ElementState {
            hover: self.input.hover,
            active: self.input.active,
        };
        let Some(doc) = self.doc.as_mut() else { return };
        let left = doc.engine.borrow().element_state.hover;
        if doc.engine.borrow().element_state == state {
            return;
        }
        // Only what the change can affect is restyled.
        let engine = doc.engine.clone();
        let changed = doc
            .with_dom_mut(|dom, _| engine.borrow_mut().set_element_state_scoped(dom, state))
            .unwrap_or_else(|| engine.borrow_mut().set_element_state(state));
        if changed {
            // The pointer left a `<video controls>`: its control bar shows
            // a little longer (then hides if the video plays).
            if let Some(v) = left.filter(|&v| Some(v) != state.hover)
                && doc
                    .dom()
                    .is_some_and(|(dom, _)| rustomium_forms::widget::is_video_controls(&dom, v))
            {
                doc.engine.borrow_mut().forms.media_linger =
                    Some((v, Instant::now() + crate::forms::MEDIA_LINGER));
            }
            doc.dirty = true;
            // Feedback for input goes out now: not after the frame
            // interval a slow frame set, nor after the page's tasks.
            doc.next_render_at = Instant::now();
            doc.with_page(|p| p.invalidate_layout());
            self.input.restyled = true;
        }
    }

    // ------------------------------------------------------------ loading

    /// Stop: cancels the loads in flight (a navigation not committed yet,
    /// the document's subresources), ends parsing and reports the load as
    /// complete right away (the browser's loading indicator stops). The
    /// stopped document keeps working: what its scripts load afterwards
    /// runs under the new load generation.
    fn stop_loading(&mut self) {
        self.navigation_stopped();
        let generation = self.new_generation();
        if let Some(p) = self.pending.take() {
            self.send_complete(p.id);
        }
        let Some(doc) = self.doc.as_mut() else { return };
        crate::workers::loads_restamped(doc.loads, generation);
        doc.loads = generation;
        if doc.is_settled() {
            // Nothing of the load left, but requests the page made since
            // were cancelled with it.
            doc.fail_loads_in_flight();
        } else {
            doc.stop();
        }
        let navigation = doc.navigation;
        let complete = std::mem::replace(&mut doc.complete_sent, true);
        let settled = std::mem::replace(&mut doc.settled_sent, true);
        doc.interactive_sent = true;
        if !complete {
            self.send_complete(navigation);
        } else if !settled {
            self.send(FromRenderer::LoadState {
                id: navigation,
                state: LoadState::Settled,
            });
        }
        self.process_outbox();
    }

    /// Reports a load as over, with nothing to wait for.
    fn send_complete(&mut self, id: NavigationId) {
        for state in [LoadState::Complete, LoadState::Settled] {
            self.send(FromRenderer::LoadState { id, state });
        }
    }

    fn new_generation(&mut self) -> u64 {
        self.generation += 1;
        self.loader.set_generation(self.generation);
        self.generation
    }

    fn navigate(&mut self, id: NavigationId, url: &str) {
        self.navigate_with(id, url, None);
    }

    /// Starts a navigation; `post` is a form submission body and its
    /// content type (POST request).
    fn navigate_with(&mut self, id: NavigationId, url: &str, post: Option<PostBody>) {
        let submission = self.navigation_guard.take().filter(|(u, _)| u == url);
        let initiator = self.initiator.take();
        let started = self
            .navigation_start
            .take()
            .unwrap_or_else(rustomium_base::load_timing::unix_us);
        let Ok(url) = Url::parse(url) else {
            return;
        };
        crate::stats::reset();
        crate::style_check::set_page(&url.href());
        // The document is about to go: credentials typed into it may be saved.
        self.capture_credentials();
        self.send(FromRenderer::LoadState {
            id,
            state: LoadState::Loading,
        });
        // Fragment navigation within the current document.
        if let Some(doc) = self.doc.as_mut()
            && post.is_none()
            && url.fragment().is_some()
            && doc.url.without_fragment() == url.without_fragment()
            && self.pending.is_none()
            && self.session.as_ref().is_none_or(|h| h.may_stay())
        {
            let replace = self
                .session
                .take()
                .is_some_and(|h| h.step == HistoryStep::Replace);
            doc.url = url.clone();
            doc.navigation = id;
            doc.with_page(|p| p.navigate_fragment(&url.href(), replace));
            let offset = doc.fragment_offset();
            self.send(FromRenderer::Committed {
                id,
                url: url.href(),
                error: false,
                same_document: true,
                restored: false,
                keeps: false,
            });
            if let Some(y) = offset {
                self.send(FromRenderer::ScrollTo { x: 0.0, y });
            }
            self.send_complete(id);
            return;
        }
        if post.is_none() && self.restore(id, &url) {
            return;
        }
        self.navigation_starts();
        let generation = self.new_generation();
        if url.scheme() == pages::INTERNAL_SCHEME {
            self.pending = None;
            let html = self
                .internal_html
                .take()
                .or_else(|| pages::internal_page(&url))
                .unwrap_or_else(|| {
                    pages::error_page(
                        &url.href(),
                        &NetError::InvalidUrl(format!("unknown page {}", url.href())),
                    )
                });
            let ctx = self.context();
            self.commit(
                Document::from_internal_html(id, generation, url.clone(), &html, &ctx),
                false,
            );
            return;
        }
        // A frame's navigations stay within the embedding page's policy.
        let guard = self.oopif.context.as_ref().and_then(|c| c.csp.clone());
        let mut url = url;
        if let Some(g) = &guard {
            g.upgrade(&mut url);
            if g.blocks(&url) {
                self.refuse_navigation(
                    id,
                    generation,
                    url,
                    "the embedding page's Content Security Policy",
                );
                return;
            }
        }
        // Mixed content: a page over HTTPS shows no frames over HTTP.
        let context = self.oopif.context.as_ref();
        if context.is_some_and(|c| oopif::is_mixed(c, &url)) {
            self.refuse_navigation(id, generation, url, "mixed content");
            return;
        }
        self.pending = Some(PendingNavigation {
            id,
            url: url.clone(),
            generation,
            post: post.is_some(),
            navigation: Navigation {
                started: Some(started),
                kind: match self.session.as_ref().map(|h| h.step) {
                    Some(HistoryStep::Reload) => NavigationType::Reload,
                    Some(HistoryStep::Traverse(_)) => NavigationType::BackForward,
                    _ => NavigationType::Navigate,
                },
                ..Navigation::default()
            },
        });
        let request = {
            let mut request = FetchRequest::navigate(url.href())
                .with_cache(self.features.next_cache.unwrap_or_default())
                .with_csp(guard);
            request.form_csp = submission.map(|(_, csp)| csp);
            // A frame's navigations: the embedding page is the referrer, and
            // started them unless the browser said otherwise.
            if let Some(c) = &self.oopif.context {
                if !c.referrer.is_empty() {
                    request.referrer = Some(c.referrer.clone());
                }
                request.purpose = Some(rustomium_net::Purpose::Iframe);
                request.initiator = rustomium_net::Initiator {
                    origin: Some(c.ancestors.first().map_or("null", String::as_str).into()),
                    ..rustomium_net::Initiator::default()
                };
                request.initiator.user = false;
            }
            if let Some(i) = initiator {
                // (It says who the referrer is.)
                request.referrer = None;
                request.initiator = i;
            }
            match post {
                Some(post) => {
                    crate::loader::with_post(request, post, self.resources.net.site_lock())
                }
                None => request,
            }
        };
        // A service worker controlling the URL answers the navigation.
        if !crate::workers::intercept_navigation(generation, &request) {
            self.loader.fetch_document(generation, request);
        }
    }

    /// A frame may not show `url`: it shows why.
    fn refuse_navigation(&mut self, id: NavigationId, generation: u64, url: Url, why: &str) {
        self.pending = None;
        let html = pages::error_page(&url.href(), &NetError::Blocked(why.into()));
        let ctx = self.context();
        self.commit(Document::from_html(id, generation, url, &html, &ctx), true);
    }

    /// The browser hid or showed the page ([`ToRenderer::SetHidden`]).
    fn set_hidden(&mut self, hidden: bool) {
        if hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        self.discovered = None;
        if hidden {
            // Hidden for a while: give back what can be rebuilt.
            self.trim_at = Some(Instant::now() + TRIM_WHEN_HIDDEN);
            self.trim_full = true;
        } else if self.trim_full && self.doc.as_ref().is_some_and(|d| d.settled_sent) {
            // Shown again before that: only the periodic trim remains.
            self.trim_full = false;
        }
        self.media_visibility(!hidden);
        let Some(doc) = self.doc.as_mut() else { return };
        doc.set_hidden(hidden);
        if !hidden && std::mem::take(&mut self.images_released) {
            // The browser holds the picture without its images: render
            // a frame (which sends them again).
            doc.dirty = true;
        }
        if !hidden {
            // Shown again: render at once (the browser shows the last frame
            // meanwhile), with whatever changed while hidden.
            doc.next_render_at = Instant::now();
        }
    }

    fn commit(&mut self, mut doc: Document, error: bool) {
        let session = self.session.take();
        let same_origin = self
            .doc
            .as_ref()
            .is_some_and(|old| old.url.origin() == doc.url.origin());
        let leaving = rustomium_base::load_timing::unix_us();
        self.leave(session.as_ref());
        doc.start_clock();
        if let Some(mut n) = doc.made_by.take() {
            // (`unload` events of a document that is kept did not happen.)
            if same_origin && !self.cache.keeps_leaving() {
                n.unload = Some((leaving, rustomium_base::load_timing::unix_us()));
            }
            doc.with_page(|p| p.set_navigation(&n));
        }
        // The navigable's target name (`window.name`) stays for the next
        // document of the same site; a cross-site navigation clears it.
        let name = self.doc.as_mut().and_then(|old| {
            let same_site = match (old.url.origin().site(), doc.url.origin().site()) {
                (Some(a), Some(b)) => a == b,
                _ => old.url.scheme() == "file" && doc.url.scheme() == "file",
            };
            if !same_site {
                return None;
            }
            old.with_page(|p| rustomium_bindings::frames::top_name(p.env()))
                .flatten()
        });
        if name.is_some() {
            doc.with_page(|p| rustomium_bindings::frames::set_top_name(p.env(), name));
        }
        if let Some(h) = &session {
            let seed = h.seed(&doc.url);
            doc.with_page(|p| rustomium_bindings::navigation::set_top_session(p.env(), seed));
        }
        self.send(FromRenderer::Committed {
            id: doc.navigation,
            url: doc.url.href(),
            error,
            same_document: false,
            restored: false,
            keeps: self.keeps(),
        });
        self.new_document_state();
        self.keep();
        if let Some(h) = &session {
            self.forget_kept(h);
        }
        doc.screen_seen = self.cache.screen;
        self.doc = Some(doc);
        // An out-of-process iframe's document sees what of it shows.
        self.apply_frame_visibility();
        self.devtools_new_document();
        self.update();
    }

    fn doc_event(&mut self, generation: u64, event: DocEvent) {
        // (A fetch that failed says before how long it took.)
        let answered = matches!(event, DocEvent::Head(_) | DocEvent::Failed(_));
        if let Some(p) = &self.pending
            && p.generation == generation
        {
            if !answered {
                return;
            }
            let p = self.pending.take().expect("checked");
            match event {
                DocEvent::Head(head) => self.commit_response(p, &head),
                DocEvent::Failed(error) => {
                    let html = pages::error_page(&p.url.href(), &error);
                    let ctx = self.context();
                    let doc = Document::from_html(p.id, p.generation, p.url, &html, &ctx);
                    self.commit(doc, true);
                }
                DocEvent::Body(_) | DocEvent::Timing(_) | DocEvent::Done => {}
            }
            return;
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if doc.generation != generation || doc.input_done() {
            return;
        }
        match event {
            DocEvent::Head(_) => {}
            DocEvent::Body(bytes) => doc.feed(&bytes),
            DocEvent::Timing(t) => doc.navigation_timed(&t),
            DocEvent::Done | DocEvent::Failed(_) => doc.finish_body(),
        }
        self.process_outbox();
    }

    fn commit_response(&mut self, p: PendingNavigation, head: &ResponseHead) {
        if head.response_type == rustomium_net::ResponseType::Elsewhere {
            // (The document that is there stays until the other one comes.)
            self.send(FromRenderer::RedirectedAway {
                id: p.id,
                url: head.url().to_owned(),
                keeps_body: crate::loader::keeps_body(head.status),
            });
            return;
        }
        self.report_auth_challenge(p.id, head);
        let url = Url::parse(head.url()).unwrap_or(p.url);
        let mime = head
            .headers
            .get("content-type")
            .and_then(|c| rustomium_net::MimeType::parse(&c));
        let charset = mime
            .as_ref()
            .and_then(|m| m.parameter("charset").map(str::to_owned));
        let essence = mime.as_ref().map(|m| m.essence()).unwrap_or_default();
        let kind =
            if essence.is_empty() || essence == "text/html" || essence == "application/xhtml+xml" {
                BodyKind::Html
            } else if crate::pdf::is_pdf_mime(&essence) {
                BodyKind::Pdf
            } else if essence.starts_with("text/")
                || essence == "application/json"
                || essence == "application/javascript"
                || essence.ends_with("+json")
                || essence == "application/xml"
                || essence.ends_with("+xml")
            {
                BodyKind::Text
            } else {
                BodyKind::Ignore
            };
        // An attachment, or a type we cannot show (except images): a
        // download, which the browser decides on and carries out.
        let attachment = head
            .headers
            .get("content-disposition")
            .is_some_and(|d| features::is_attachment(&d));
        if attachment || (kind == BodyKind::Ignore && !essence.starts_with("image/")) {
            self.request_download_of_response(p.id, &url);
            return;
        }
        let policies = rustomium_bindings::policies::Policies::from_headers(&url.href(), &|name| {
            head.headers.get_combined(name)
        });
        // A frame of another process's page: `frame-ancestors`, else
        // `X-Frame-Options` as for in-process frames (against the
        // top-level origin).
        let refused = self.oopif.context.as_ref().and_then(|c| {
            if oopif::is_mixed(c, &url) {
                return Some("mixed content");
            }
            if policies.csp.overrides_frame_options() {
                let refused = policies.csp.frame_ancestors(&c.ancestors).blocked;
                return refused.then_some("frame-ancestors");
            }
            let xfo = head.headers.get("x-frame-options")?;
            oopif::frame_options_block(&xfo, &url, &c.top_origin).then_some("X-Frame-Options")
        });
        if let Some(why) = refused {
            let ctx = self.context();
            let generation = self.new_generation();
            let html = pages::error_page(&url.href(), &NetError::Blocked(why.into()));
            self.commit(
                Document::from_html(p.id, generation, url, &html, &ctx),
                true,
            );
            return;
        }
        let mut ctx = self.context();
        // (Without scripts, `<noscript>` shows.)
        let sandbox = policies.csp.sandbox();
        if sandbox
            .iter()
            .any(|s| oopif::sandbox_stops_scripts(Some(s)))
        {
            ctx.javascript = false;
        }
        if kind == BodyKind::Ignore {
            // Not displayable as a document: show an internal page and
            // cancel the body download.
            let generation = self.new_generation();
            let html = if essence.starts_with("image/") {
                pages::image_document(&url.href())
            } else {
                pages::unsupported_type_page(&url.href(), &essence)
            };
            self.commit(
                Document::from_html(p.id, generation, url, &html, &ctx),
                false,
            );
            return;
        }
        let html = kind == BodyKind::Html;
        let mut doc = Document::new(p.id, p.generation, url, kind, charset, head.status, &ctx);
        doc.set_policies(policies);
        doc.made_by = Some(Box::new(Navigation {
            timing: (*head.timing).clone(),
            ..p.navigation
        }));
        // (`no-store`: it may show what must be gone after a logout.)
        let no_store = head
            .headers
            .get_combined("cache-control")
            .is_some_and(|v| v.to_ascii_lowercase().contains("no-store"));
        // (As in Chrome, only that of the tab's document counts.)
        let no_store = no_store && !self.is_frame();
        doc.cacheable = html && !p.post && head.status == 200 && !no_store;
        self.commit(doc, false);
    }

    /// Hands the page's queued requests to the loader and the browser.
    fn process_outbox(&mut self) {
        // DevTools events (console calls, exceptions) and late replies.
        self.devtools_flush();
        // Host bridge calls and console output (embedders).
        let (calls, console, document, url) = match self.doc.as_ref() {
            Some(doc) => {
                let mut out = doc.outbox.borrow_mut();
                let calls = std::mem::take(&mut out.host_calls);
                // (This runs after every task: most have no calls.)
                let url = if calls.is_empty() {
                    String::new()
                } else {
                    doc.url.href()
                };
                (calls, std::mem::take(&mut out.console), doc.generation, url)
            }
            None => (Vec::new(), Vec::new(), 0, String::new()),
        };
        for (level, message) in console {
            self.send(FromRenderer::Console { level, message });
        }
        for call in calls {
            self.send(match call {
                rustomium_script::HostCall::Invoke { id, name, args } => FromRenderer::HostInvoke {
                    document,
                    id,
                    name,
                    args,
                    url: url.clone(),
                },
                rustomium_script::HostCall::Message { data } => FromRenderer::HostMessage {
                    data,
                    url: url.clone(),
                },
                rustomium_script::HostCall::EvalResult { id, result } => {
                    FromRenderer::EvalResult { id, result }
                }
            });
        }
        let reports = match self.doc.as_ref() {
            Some(doc) => std::mem::take(&mut doc.outbox.borrow_mut().validity),
            None => Vec::new(),
        };
        for (el, message) in reports {
            self.forms_show_bubble(el, message);
        }
        // Clipboard requests from the page (selection_input.rs).
        let (clipboard, items, reads) = match self.doc.as_ref() {
            Some(doc) => {
                let mut out = doc.outbox.borrow_mut();
                (
                    out.clipboard_write.take(),
                    out.clipboard_items.take(),
                    std::mem::take(&mut out.clipboard_reads),
                )
            }
            None => (None, None, Vec::new()),
        };
        if let Some((text, html)) = clipboard {
            self.send(FromRenderer::SetClipboard { text, html });
        }
        if let Some(items) = items {
            self.send(FromRenderer::WriteClipboard(items));
        }
        self.send_page_requests();
        self.send_media();
        self.send_oopif();
        for id in reads {
            self.send(FromRenderer::ReadClipboard { id });
        }
        // Speculative fetches first: the parser's own requests join them.
        if let Some(doc) = self.doc.as_mut() {
            for r in std::mem::take(&mut doc.preloads) {
                self.loader.preload(doc.loads, r, doc.encoding);
            }
        }
        for _ in 0..32 {
            let Some(doc) = self.doc.as_mut() else { return };
            let (scripts, net, navigations, scroll, frames) = {
                let mut out = doc.outbox.borrow_mut();
                (
                    std::mem::take(&mut out.scripts),
                    std::mem::take(&mut out.net),
                    std::mem::take(&mut out.navigations),
                    out.scroll.take(),
                    std::mem::take(&mut out.frames),
                )
            };
            if scripts.is_empty()
                && net.is_empty()
                && navigations.is_empty()
                && scroll.is_none()
                && frames.is_empty()
            {
                return;
            }
            let generation = doc.loads;
            for (id, url, mut options) in frames {
                let url = Url::parse(&url).ok();
                match url.and_then(|u| doc.frame_request(&u, &mut options)) {
                    Some(mut r) => {
                        if let Some(post) = options.submission.and_then(|s| s.post.clone()) {
                            let net = &self.resources.net;
                            let lock = net.site_lock().filter(|_| self.oopif.id_base.is_some());
                            r = crate::loader::with_post(r, post, lock);
                        }
                        doc.frame_fetches.insert(id);
                        let top = doc.url.origin().ascii_serialization();
                        self.loader
                            .fetch_frame(generation, id, r, top, options.ancestors);
                    }
                    None => doc.frame_loaded(id, None),
                }
            }
            for script in scripts {
                let crate::view::ScriptFetch {
                    id,
                    url,
                    origin,
                    kind,
                    cors,
                    integrity,
                    csp,
                } = script;
                let request = Url::parse(&url)
                    .ok()
                    .and_then(|u| doc.request_for(&u, crate::view::script_destination(kind)))
                    .map(|r| {
                        crate::document::from_origin(r, &origin, cors)
                            .with_integrity(&integrity)
                            .with_csp(csp)
                    });
                match request {
                    Some(r) => {
                        crate::view::script_trace("Script fetch sent", id, &url);
                        doc.script_fetches.insert(id);
                        self.loader
                            .fetch_script(generation, id, r, doc.encoding, integrity);
                    }
                    None => {
                        doc.with_page(|p| p.fetch_complete(id, None));
                        doc.after_script();
                    }
                }
            }
            for (id, request) in net {
                match crate::netapi::prepare(&doc.url, &request) {
                    Ok(prepared) => match crate::netapi::data_response(&prepared) {
                        Some(r) => {
                            doc.with_page(|p| p.net_response(id, r));
                        }
                        None => {
                            doc.net_inflight.insert(id);
                            self.loader.fetch_api(generation, id, prepared);
                        }
                    },
                    Err(e) => {
                        doc.with_page(|p| p.net_response(id, Err(e)));
                    }
                }
            }
            if let Some((x, y)) = scroll {
                self.send(FromRenderer::ScrollTo { x, y });
            }
            for n in navigations {
                match n {
                    NavigationRequest::Navigate { url, replace } => {
                        self.send(FromRenderer::Navigate { url, replace });
                    }
                    NavigationRequest::Submit {
                        url,
                        replace,
                        submission,
                    } => self.send(FromRenderer::Submit {
                        url,
                        replace,
                        new_tab: false,
                        submission,
                    }),
                    NavigationRequest::Reload => self.send(FromRenderer::Reload),
                    NavigationRequest::History(delta) => self.send(FromRenderer::HistoryGo(delta)),
                    NavigationRequest::Open { url, submission } => self.send(match submission {
                        Some(submission) => FromRenderer::Submit {
                            url,
                            replace: false,
                            new_tab: true,
                            submission,
                        },
                        None => FromRenderer::OpenUrl {
                            url,
                            disposition: Disposition::NewForegroundTab,
                        },
                    }),
                    NavigationRequest::UrlChanged { url, replace } => {
                        // A script-driven sign-in often ends with a URL change.
                        self.capture_credentials();
                        if let Some(doc) = self.doc.as_mut()
                            && let Ok(u) = Url::parse(&url)
                        {
                            doc.url = u;
                        }
                        self.send(FromRenderer::UrlChanged { url, replace });
                    }
                    NavigationRequest::Traversed {
                        url,
                        delta,
                        restore_scroll,
                    } => self.traversed(url, delta, restore_scroll),
                    NavigationRequest::HistoryEntry(entry) => self.history_entry(entry),
                }
            }
        }
    }

    /// Runs the page, discovers resources, renders when due, and reports
    /// progress.
    fn update(&mut self) {
        self.flush_pointer_move();
        self.settle_user_scrolls();
        // The document is complete: it shows now, not when the next frame
        // of an unfinished one would have been due.
        if let Some(doc) = self.doc.as_mut()
            && doc.parse_frame
            && doc.parse_done()
        {
            doc.parse_frame = false;
            doc.next_render_at = doc.next_render_at.min(Instant::now());
        }
        // The first frame goes out as soon as it may (stylesheets and the
        // parser allow it), before the next run of script tasks: start-up
        // scripts that arrived together (preloaded) would otherwise hold it
        // back. So does a frame showing what input changed (`:hover`).
        if self.first_frame_due() || std::mem::take(&mut self.input.restyled) {
            self.discover();
            self.maybe_render();
        }
        if std::mem::take(&mut self.input.resized)
            && let Some(doc) = self.doc.as_mut()
        {
            self.input.screen_resized = false;
            doc.with_page(|p| p.notify_viewport_changed());
            doc.after_script();
        }
        if std::mem::take(&mut self.input.screen_resized)
            && let Some(doc) = self.doc.as_mut()
        {
            doc.with_page(|p| p.notify_media_changed());
            doc.after_script();
        }
        if std::mem::take(&mut self.input.scrolled)
            && let Some(doc) = self.doc.as_mut()
        {
            doc.lazy_check = doc.watches_viewport();
            // PDF pages that came near the viewport are rendered by a paint.
            if let Some(pdf) = doc.pdf() {
                let (sy, vh, scale) = {
                    let e = doc.engine.borrow();
                    (e.scroll.1, e.viewport.height, e.viewport.scale)
                };
                if pdf.needs_render(&pdf.pages_near(sy, vh), scale) {
                    doc.dirty = true;
                }
            }
            doc.with_page(|p| {
                p.set_observations_due();
                p.notify_scrolled();
            });
            doc.after_script();
        }
        // (Not while the first frame is about to be ready: it goes first.)
        let hidden = self.hidden;
        if let Some(doc) = self.doc.as_mut()
            && doc.holds_scripts()
            && (hidden || doc.first_frame_near(Instant::now()).is_none())
        {
            doc.deliver_held_scripts();
            self.process_outbox();
        }
        if let Some(doc) = self.doc.as_mut()
            && (hidden || doc.first_frame_near(Instant::now()).is_none())
        {
            let (epoch, seen) = (self.input_epoch.clone(), self.input_seen);
            let (results, results_seen) = (self.task_results.clone(), self.results_seen);
            doc.run_event_loop(
                Instant::now(),
                !hidden,
                &move || epoch.load(std::sync::atomic::Ordering::Acquire) != seen,
                &move || results.load(std::sync::atomic::Ordering::Acquire) != results_seen,
            );
        }
        self.process_outbox();
        self.forms_sync_focus(false);
        self.forms_autofocus();
        self.forms_tick();
        self.discover();
        self.maybe_render();
        self.process_outbox();
        self.report_load_state();
        self.report_may_ask();
        self.pdf_report();
        self.pdf_sync_toolbars();
        self.accessibility_update();
        self.maybe_trim_memory();
        self.expire_kept();
        self.report_kept();
    }

    /// Runs the memory trim when due, and schedules the next one: after
    /// the load completed (full: garbage collection and every syntax
    /// tree), periodically while syntax trees are kept (those not used
    /// since the previous trim), and once the page has been hidden for a
    /// while (full).
    fn maybe_trim_memory(&mut self) {
        let now = Instant::now();
        let Some(doc) = self.doc.as_mut() else { return };
        if !doc.settled_sent {
            return;
        }
        match self.trim_at {
            Some(t) if t <= now => {
                // A visible page stays responsive: the collection of a
                // full trim runs in steps first, for a few seconds at
                // most (the trim then collects in one pause, as it does
                // for a hidden page).
                let waited = self
                    .trim_waiting
                    .map_or(Duration::ZERO, |w| now.saturating_duration_since(w));
                if self.trim_full
                    && !self.hidden
                    && waited < TRIM_COLLECTION_WAIT
                    && doc.collect_before_trim()
                {
                    self.trim_waiting.get_or_insert(now);
                    self.trim_at = Some(now + TRIM_COLLECTION_POLL);
                    return;
                }
                self.trim_waiting = None;
                let full = std::mem::take(&mut self.trim_full);
                // The compiled code cache is emptied only for a hidden
                // page: after loading, the page may well be running (a
                // benchmark cycling through applications in frames, a
                // single-page app) and need its cached code again; its
                // entries not reused for a trim interval are dropped.
                let (released, kept) = doc.trim_memory(full, !self.hidden);
                self.trim_kept(full);
                // Hand what the trim freed back to the OS (a no-op unless
                // rustomium-alloc is the global allocator).
                rustomium_alloc::trim();
                if full && self.hidden && !self.images_released {
                    // The browser keeps a hidden page's last picture for
                    // instant switching; after a while it keeps it without
                    // its images (sent again when shown).
                    self.frame_id += 1;
                    if self.resources.frames.release_images(self.frame_id) {
                        self.images_released = true;
                        self.send(FromRenderer::FrameReady {
                            frame: self.frame_id,
                            endless_animation: false,
                        });
                    }
                }
                if crate::memstats::enabled() {
                    eprintln!(
                        "rustomium-mem-trim {{\"full\":{full},\"released_bytes\":{released},\"kept\":{kept}}}"
                    );
                }
                if kept > 0 {
                    self.trim_at = Some(now + TRIM_INTERVAL);
                    self.trim_epoch = None;
                } else {
                    self.trim_at = None;
                    self.trim_epoch = Some(rustomium_script::syntax_tree_epoch());
                }
            }
            Some(_) => {}
            None => match self.trim_epoch {
                // Load just completed.
                None => {
                    self.trim_at = Some(now + TRIM_AFTER_LOAD);
                    self.trim_full = true;
                }
                // Trees were built again since the last trim.
                Some(e) if e != rustomium_script::syntax_tree_epoch() => {
                    self.trim_at = Some(now + TRIM_INTERVAL);
                }
                Some(_) => {}
            },
        }
    }

    /// Starts fetches for new subresources and reports title changes.
    fn discover(&mut self) {
        let viewport = self.viewport;
        let Some(doc) = self.doc.as_mut() else { return };
        // Discover once per DOM version (a resize or showing the page
        // resets `discovered`), whether or not a frame was rendered since
        // the change: a render clears `dirty`, and a version it hid was
        // never discovered (its new subresources and icon links were
        // missed, and a page with an icon link got `/favicon.ico`).
        let seen = (
            doc.generation,
            doc.dom_version().unwrap_or(0),
            doc.has_page(),
        );
        // Lazy images released since the last discovery load now.
        let lazy = std::mem::take(&mut doc.lazy_ready);
        // Only the DOM changed since, and nothing discovery reads: a frame
        // of a script animating other elements (the walk over the
        // documents is skipped).
        let unchanged = !lazy
            && self
                .discovered
                .is_some_and(|d| d != seen && (d.0, d.2) == (seen.0, seen.2))
            && self
                .discovered_dom
                .is_some_and(|since| !doc.discovery_needed(since));
        if unchanged {
            self.discovered = Some(seen);
            // (Nothing discovery reads changed up to here: the next check
            // reads the log from here, not from the last walk.)
            self.discovered_dom = doc.mark_discovered();
        } else if self.discovered != Some(seen) || lazy {
            self.discovered = Some(seen);
            self.discovered_dom = doc.mark_discovered();
            let generation = doc.loads;
            for r in doc.discover(viewport) {
                let key = r.key;
                if self.loader.fetch_resource(generation, r) {
                    doc.sheet_arrived(key);
                }
            }
        }
        self.update_favicon();
        let Some(doc) = self.doc.as_mut() else { return };
        let title = doc.title().to_owned();
        if self.last_title.as_deref() != Some(title.as_str()) {
            self.last_title = Some(title.clone());
            self.send(FromRenderer::Title(title));
        }
    }

    /// The page icon: fetched again when its URL changes (pages that swap
    /// their `<link rel=icon>`), and `/favicon.ico` once the document is
    /// parsed without one.
    fn update_favicon(&mut self) {
        let Some(doc) = self.doc.as_mut() else { return };
        if let Some(icon) = doc.favicon()
            && self.last_favicon.as_deref() != Some(icon.1.as_str())
        {
            let (url, href) = &*icon;
            self.last_favicon = Some(href.clone());
            if let Some(request) = doc.icon_request(url) {
                self.loader.fetch_favicon(doc.loads, request);
            }
        }
    }

    fn maybe_render(&mut self) {
        let now = Instant::now();
        let viewport = self.viewport;
        let Some(doc) = self.doc.as_mut() else { return };
        doc.expire_frame_blocking(now);
        if doc.unseen_text_deadline().is_some_and(|t| now >= t) {
            doc.update_unseen_families(now);
        }
        // Web fonts needed by the text (`font-display: block` faces hold the
        // first paint for a while).
        // After the first paint, only at rendering opportunities: the
        // discovery lays the document out, which must not happen after
        // every task (the frame rate adapts to the cost of rendering).
        // (`document.fonts.load()` does not wait for a frame.)
        if (!doc.first_paint_done
            && doc.parse_done()
            && (doc.first_paint_gate(now).is_ok() || doc.fonts_blocking()))
            || doc.script_asked_fonts()
        {
            let generation = doc.loads;
            for r in doc.discover_fonts() {
                self.loader.fetch_resource(generation, r);
            }
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if self.hidden || doc.first_paint_gate(now).is_err() || now < doc.next_render_at {
            return;
        }
        // The frame cadence: the next opportunity is the next tick of the
        // 60 Hz grid this one was due on (not after it ended, and not after
        // a late wake-up), so rendering and `requestAnimationFrame`
        // callbacks run at 60 Hz as long as a frame takes less than an
        // interval, and on every other tick (or fewer) when it takes more.
        let cadence = frame_cadence(doc.next_render_at, now);
        if doc.first_paint_done && doc.dirty {
            let generation = doc.loads;
            for r in doc.discover_fonts() {
                self.loader.fetch_resource(generation, r);
            }
        }
        if doc.wants_animation_frame() {
            self.frame_trace
                .animation_frame(doc.next_render_at, Instant::now());
            doc.run_animation_frame(now);
            doc.next_render_at = cadence;
            self.discover();
            // Fetches the callbacks asked for (scripts a loader inserts
            // from `requestAnimationFrame`) start before this frame is
            // painted, not after it.
            self.process_outbox();
        }
        let Some(doc) = self.doc.as_mut() else { return };
        // CSS and script animations (only frames that change something
        // are rendered; an idle timeline schedules none).
        if doc.first_paint_done && doc.animation_due().is_some_and(|t| t <= now) {
            doc.tick_animations(now);
            self.discover();
            // A tick that changed nothing visible (animations of elements
            // without boxes) waits a frame interval for the next one.
            if let Some(doc) = self.doc.as_mut()
                && !doc.dirty
                && !doc.anim_dirty
            {
                doc.next_render_at = cadence;
            }
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if !doc.dirty && !doc.anim_dirty {
            // A rendering opportunity without a new frame: observers whose
            // inputs changed (a scroll, a new observation) still run their
            // steps, on the current layout.
            if doc.observations_due() || doc.lazy_check || doc.timeline_due() {
                doc.run_resize_observers(viewport);
                doc.run_intersection_observers();
                doc.run_timeline();
                doc.release_lazy_images();
                doc.check_videos();
                doc.next_render_at = cadence;
                self.discover();
            }
            return;
        }
        // Resize observations follow style and layout, before paint (their
        // callbacks' changes are painted in this frame and discovered:
        // title, new resources).
        if doc.has_layout_observers() {
            doc.run_resize_observers(viewport);
            self.discover();
        }
        let Some(doc) = self.doc.as_mut() else { return };
        // A frame that only advances animations that never end (nothing
        // else changed): headless screenshots do not wait for those.
        let endless_animation =
            !doc.dirty && doc.anim_dirty && doc.engine.borrow().only_endless_animations();
        let started = Instant::now();
        let parse_done = doc.parse_done();
        let mut span = rustomium_base::trace::span(rustomium_base::trace::Category::Paint, "Frame");
        span.arg("frame", self.frame_id + 1);
        let Some(rendered) = doc.render(viewport) else {
            return;
        };
        // Throttled animations (see `crate::animations`) check again
        // whether they show, with whatever this frame changed.
        doc.engine.borrow_mut().wake_animations();
        span.arg("display_items", rendered.list.len());
        let cost = started.elapsed();
        // Events of transitions and animations the restyle started or
        // cancelled (`transitionrun`, `animationcancel`, ...).
        doc.dispatch_animation_events();
        let generation = doc.loads;
        for r in doc.discover_css_images() {
            self.loader.fetch_resource(generation, r);
        }
        let Some(doc) = self.doc.as_mut() else { return };
        doc.next_render_at = next_frame_after(cadence, Instant::now(), cost, parse_done);
        doc.parse_frame = !parse_done;
        if std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some() {
            eprintln!(
                "rustomium-renderer: frame {} for {} in {} ms ({} display items, {:.0}x{:.0}, {} layouts)",
                self.frame_id + 1,
                doc.url.href(),
                cost.as_millis(),
                rendered.list.len(),
                rendered.width,
                rendered.height,
                doc.engine.borrow().layout_count,
            );
        }
        let scroll_to = if !doc.fragment_scrolled {
            let offset = doc.fragment_offset();
            if offset.is_some() || parse_done {
                doc.fragment_scrolled = true;
            }
            offset.filter(|&y| y > 0.0)
        } else {
            None
        };
        let navigation = doc.navigation;
        crate::stats::frame_rendered();
        self.frame_id += 1;
        let sent = self.resources.frames.put(Arc::new(Frame {
            id: self.frame_id,
            navigation,
            list: rendered.list,
            document_width: rendered.width,
            document_height: rendered.height,
            viewport,
            // A frame's document is transparent where it paints nothing
            // (the embedder shows through, as for in-process frames).
            background: if self.is_frame() {
                rendered.canvas.unwrap_or(rustomium_gfx::Color::TRANSPARENT)
            } else {
                rendered.background
            },
            scroll_regions: rendered
                .scroll_regions
                .iter()
                .map(|r| rustomium_gfx::Rect::new(r.x, r.y, r.x + r.width, r.y + r.height))
                .collect(),
            scrollers: rendered.scrollers,
            scroll_seq: self.scroll_seq,
        }));
        if sent {
            self.send(FromRenderer::FrameReady {
                frame: self.frame_id,
                endless_animation,
            });
        }
        // Images left out of that frame (too many new pixels for one
        // message) go with the next one.
        if self.resources.frames.images_pending()
            && let Some(doc) = self.doc.as_mut()
        {
            doc.dirty = true;
        }
        // "Update the rendering": intersection observations follow the
        // layout that was just painted.
        if let Some(doc) = self.doc.as_mut() {
            doc.run_intersection_observers();
            // The performance timeline: what this frame painted.
            doc.run_timeline();
            // Lazy images that came near the viewport.
            if doc.release_lazy_images() {
                self.discover();
            }
            if let Some(doc) = self.doc.as_mut() {
                doc.check_videos();
            }
        }
        if let Some(y) = scroll_to {
            if let Some(doc) = self.doc.as_mut() {
                doc.engine.borrow_mut().scroll = (0.0, y);
            }
            self.send(FromRenderer::ScrollTo { x: 0.0, y });
        } else if let Some((x, y)) = self
            .doc
            .as_ref()
            .and_then(|d| d.engine.borrow_mut().take_root_snap())
        {
            // The document snapped again after the layout (CSS Scroll
            // Snap): the frame shows it there.
            self.send(FromRenderer::ScrollTo { x, y });
        }
        self.update_hover();
    }

    /// Sends `Interactive`, `Complete` and `Settled` once the first frame is
    /// out.
    fn report_load_state(&mut self) {
        // Whatever ended the parsing since the last discovery in this turn
        // (rendering, the outbox), the icon is decided before the load
        // state that says the document is parsed goes out.
        self.update_favicon();
        let Some(doc) = self.doc.as_mut() else { return };
        if !doc.settled_sent && doc.parse_done() {
            crate::stats::parse_done();
        }
        // Visible pages report progress once the frame showing it is out;
        // hidden ones render nothing until shown.
        if doc.settled_sent || !self.hidden && (!doc.first_paint_done || doc.dirty) {
            return;
        }
        let navigation = doc.navigation;
        let settled = doc.is_settled();
        if (settled || doc.is_complete()) && !std::mem::replace(&mut doc.complete_sent, true) {
            // A document that finished before its parse was reported
            // (fast pages, hidden tabs) still reports `DOMContentLoaded`
            // first: DevTools clients wait for it.
            if !std::mem::replace(&mut doc.interactive_sent, true) {
                self.send(FromRenderer::LoadState {
                    id: navigation,
                    state: LoadState::Interactive,
                });
            }
            self.send(FromRenderer::LoadState {
                id: navigation,
                state: LoadState::Complete,
            });
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if settled {
            doc.settled_sent = true;
            self.loader.forget_sheets_before(doc.loads);
            crate::stats::print_complete();
            if crate::memstats::enabled() {
                eprintln!(
                    "rustomium-mem-stats {}",
                    doc.mem_stats_json("complete", false, false)
                );
            }
            self.send(FromRenderer::LoadState {
                id: navigation,
                state: LoadState::Settled,
            });
            self.report_login_forms();
        } else if doc.parse_done() && !doc.interactive_sent {
            doc.interactive_sent = true;
            self.send(FromRenderer::LoadState {
                id: navigation,
                state: LoadState::Interactive,
            });
        }
    }
}

/// How long a user's scroll stays still before its snap container snaps.
const USER_SNAP_DELAY: Duration = Duration::from_millis(150);

impl Renderer {
    /// The user scrolled `node` (`None`: the document): it snaps once the
    /// scroll settles.
    fn user_scrolled(&mut self, node: Option<NodeId>) {
        let at = Instant::now() + USER_SNAP_DELAY;
        let boxes = match self.user_snap.take() {
            Some((_, mut boxes)) => {
                if !boxes.contains(&node) {
                    boxes.push(node);
                }
                boxes
            }
            None => vec![node],
        };
        self.user_snap = Some((at, boxes));
    }

    /// Snaps the boxes whose user scrolls settled.
    fn settle_user_scrolls(&mut self) {
        match self.user_snap {
            Some((at, _)) if at <= Instant::now() => {}
            _ => return,
        }
        let Some((_, boxes)) = self.user_snap.take() else {
            return;
        };
        let Some(doc) = self.doc.as_mut() else { return };
        let mut scrolled = Vec::new();
        let mut root = None;
        if let Some((dom, document)) = doc.dom() {
            let mut engine = doc.engine.borrow_mut();
            for node in boxes {
                if let Some(to) = engine.settle_user_scroll(&dom, document, node) {
                    match node {
                        None => root = Some(to),
                        Some(n) => scrolled.push(n),
                    }
                }
            }
        }
        if let Some((x, y)) = root {
            self.input.scrolled = true;
            self.send(FromRenderer::ScrollTo { x, y });
        }
        let Some(doc) = self.doc.as_mut() else { return };
        if !scrolled.is_empty() {
            doc.dirty = true;
            for node in scrolled {
                doc.with_page(|p| p.dispatch_simple_event(node, "scroll", false));
            }
            doc.after_script();
        }
    }
}

#[cfg(test)]
mod frame_schedule_tests {
    use super::*;

    const I: Duration = MIN_FRAME_INTERVAL;

    #[test]
    fn cadence_counts_from_when_the_frame_was_due() {
        let due = Instant::now();
        // A wake-up 3 ms late keeps the 60 Hz grid.
        let now = due + Duration::from_millis(3);
        assert_eq!(frame_cadence(due, now), due + I);
        // Woken exactly on time: the next tick, not this one.
        assert_eq!(frame_cadence(due, due), due + I);
        // More than an interval late (a long task): ticks were skipped, the
        // grid is kept.
        let now = due + Duration::from_millis(40);
        assert_eq!(frame_cadence(due, now), due + I * 3);
        // Late by exactly two intervals: the tick after.
        assert_eq!(frame_cadence(due, due + I * 2), due + I * 3);
        // Long after it was due (an idle page): a new grid.
        let now = due + Duration::from_secs(2);
        assert_eq!(frame_cadence(due, now), now + I);
    }

    #[test]
    fn a_frame_that_fits_keeps_the_cadence() {
        let start = Instant::now();
        let cadence = start + I;
        // rAF callbacks and a 4 ms render: the next frame is 16.7 ms after
        // the start of this one, not after its end.
        let end = start + Duration::from_millis(9);
        let next = next_frame_after(cadence, end, Duration::from_millis(4), true);
        assert_eq!(next, cadence);
        // A 12 ms render ending 14 ms in still fits: no back-off by its cost.
        let end = start + Duration::from_millis(14);
        let next = next_frame_after(cadence, end, Duration::from_millis(12), true);
        assert_eq!(next, cadence);
        // Ending exactly on the tick: that tick.
        let next = next_frame_after(cadence, cadence, Duration::from_millis(16), true);
        assert_eq!(next, cadence);
        // While parsing, frames are rare.
        let next = next_frame_after(cadence, end, Duration::from_millis(1), false);
        assert_eq!(next, end + PARSE_FRAME_INTERVAL);
    }

    #[test]
    fn an_overrun_lands_on_the_next_tick() {
        let start = Instant::now();
        let cadence = start + I;
        // A frame of 1.5 intervals ends between the first and second ticks:
        // the next frame is on the second tick, not at end + cost.
        let cost = I * 3 / 2;
        let end = start + cost;
        let next = next_frame_after(cadence, end, cost, true);
        assert_eq!(next, start + I * 2);
        assert!(next < end + cost);
    }

    #[test]
    fn the_grid_phase_is_kept_across_overruns() {
        let origin = Instant::now();
        let mut due = origin;
        // Frames costing 0.5, 1.5, 2.2, 0.3 and 3.9 intervals, each starting
        // when due: every frame starts on a tick of the original grid.
        for frac in [0.5, 1.5, 2.2, 0.3, 3.9] {
            let cadence = frame_cadence(due, due);
            let cost = I.mul_f64(frac);
            let next = next_frame_after(cadence, due + cost, cost, true);
            let since = (next - origin).as_nanos();
            assert_eq!(since % I.as_nanos(), 0, "off the grid after {frac}");
            assert!(next >= due + cost);
            assert!(next - (due + cost) < I);
            due = next;
        }
        // 1 + 2 + 3 + 1 + 4 intervals.
        assert_eq!(due, origin + I * 11);
        // A frame woken 5 ms late is back on the grid after it.
        let now = due + Duration::from_millis(5);
        let cadence = frame_cadence(due, now);
        let next = next_frame_after(
            cadence,
            now + Duration::from_millis(3),
            Duration::from_millis(3),
            true,
        );
        assert_eq!(next, origin + I * 12);
    }
}
