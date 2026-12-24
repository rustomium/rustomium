//! `HTMLMediaElement` for `<audio>`, `<video>` and `new Audio()`
//! (docs/design-media.md, milestones M1 and M2).
//!
//! The spec's algorithms are the state machine in
//! [`rustomium_media::element`]; this module runs it for each element of
//! the realm: it gathers the resource candidates (`src`, `<source>`
//! children), queues the state machine's events and promise settlements
//! as tasks (one task per event, as "queue a media element task" does),
//! sends player commands through the embedder
//! ([`crate::ViewHost::media_command`]) and feeds the player's events back
//! ([`deliver`]). The script-facing API is JavaScript ([`MEDIA_PRELUDE`]).
//!
//! A `<video>`'s natural size, poster state and player key are copied into
//! the DOM ([`rustomium_dom::forms::MediaUi`]) for layout and painting:
//! the renderer paints a video item for the player, and the browser's
//! compositor puts the frames there.
//!
//! Elements stay alive while they may play (HTML: a media element that is
//! potentially playing is not garbage-collected); a collected one's
//! player is destroyed. Autoplay (D13): allowed when muted, after a user
//! gesture on the page, or for sites the user allowed
//! ([`crate::ViewHost::autoplay_allowed`]); otherwise `play()` rejects with
//! `NotAllowedError`.
//!
//! **Canvas reads** (`drawImage(video)`, `createImageBitmap(video)`,
//! `createPattern(video)`): the frame lives in the media process, which
//! answers `GrabFrame` with the presented frame as RGBA. Each element keeps
//! its last grabbed frame, converted once per presentation time and scaled
//! to `videoWidth` × `videoHeight` when the media process sent it smaller. A frame grabbed while the element is
//! paused (and nothing moved since) is current until the next time change
//! or seek, so repeated draws cost nothing. Without a current frame, a draw
//! asks for one and waits for it at most [`GRAB_WAIT`]
//! ([`crate::ViewHost::media_grab_frame`]: the answer is taken off the
//! media link by another thread, so the wait cannot deadlock); a late
//! answer still lands in the cache. While the video plays, draws use the
//! cached frame and ask for a newer one without waiting, and every time
//! update of a video that was drawn refreshes it, so the frame drawn trails
//! the screen by at most one grab.
//!
//! **Tainting**: a video is origin-clean when it was fetched in CORS mode
//! (`crossorigin`: the media fetch fails if CORS fails), or its URL is a
//! `data:` URL or has the document's origin. Redirects are not seen here
//! (the media process follows them): a same-origin URL redirected to
//! another origin without CORS counts as clean.
//!
//! **Text tracks** (`<track>`, `TextTrack`, `VTTCue`): the objects are
//! JavaScript (media.js); this module parses WebVTT for them
//! ([`rustomium_media::webvtt`]), runs "time marches on"
//! ([`crate::text_tracks`]) and tells them when the playback position
//! changed or `<track>` children came or went. The plain text of the
//! active cues of showing subtitles and captions is copied into the DOM
//! ([`rustomium_dom::forms::ControlState::captions`]), from which the
//! engine paints it over the video.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, RealmId, Value, Vm};
use rustomium_canvas::{CanvasImage, CompositeOp, Context2d};
use rustomium_dom::NodeId;
use rustomium_media::client::LoadParams;
use rustomium_media::element::{Action, Attributes, Candidate, Candidates, MediaElement};
use rustomium_media::protocol::{CorsMode, GrabbedFrame, Preload, ReadyState};

pub use rustomium_media::client::LoadParams as MediaLoadParams;
pub use rustomium_media::element::Command as MediaCommand;
pub use rustomium_media::protocol::PlayerEvent;

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const MEDIA_PRELUDE: &str = include_str!("media.js");

thread_local! {
    /// Element ids are unique in the renderer (its media client routes by
    /// them across documents).
    static NEXT_ELEMENT: Cell<u64> = const { Cell::new(1) };
    /// Frame grab request ids (increasing: older answers are dropped).
    static NEXT_GRAB: Cell<u64> = const { Cell::new(1) };
}

/// How long a canvas read waits for a frame it has none of.
pub const GRAB_WAIT: Duration = Duration::from_millis(10);

/// A grab older than this (event-loop ms) is given up and asked again.
const GRAB_EXPIRY_MS: f64 = 1000.0;

fn next_grab() -> u64 {
    NEXT_GRAB.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    })
}

/// The last video frame grabbed for canvas reads.
struct Frame {
    load: u64,
    pts_us: i64,
    /// `None`: the player had no frame.
    image: Option<CanvasImage>,
    /// Still the presented frame (grabbed while paused, nothing moved).
    fresh: bool,
}

/// A grab on its way.
#[derive(Clone, Copy)]
struct Grab {
    request: u64,
    /// When it was sent (event-loop ms).
    sent: f64,
    /// [`Entry::epoch`] when it was sent.
    epoch: u64,
}

struct Entry {
    id: u64,
    state: MediaElement,
    connected: bool,
    /// The `<source>` children of the last candidate list.
    sources: Vec<NodeId>,
    /// `<source>` children last seen (to notice new ones).
    sources_seen: usize,
    /// The player's key (0: none yet), for painting a `<video>`.
    player: u64,
    /// The last grabbed frame.
    frame: Option<Frame>,
    /// The grab on its way.
    grab: Option<Grab>,
    /// The newest grab answer taken.
    answered: u64,
    /// Bumped whenever the presented frame may have changed.
    epoch: u64,
    /// Scripts drew the video into a canvas: keep its frame current.
    canvas_reader: bool,
    /// media.js has text tracks for the element (time changes are told).
    has_tracks: bool,
    /// The `<track>` children last told to media.js.
    tracks: Vec<NodeId>,
    /// The cue text shown (see [`sync_captions`]).
    captions: Vec<String>,
    /// The `MediaSource` attached by the current load (media.js object)
    /// and the hook of the realm that made it.
    media_source: Option<MediaSourceRef>,
    /// `srcObject` (a `MediaSource`, as the object URL standing for it).
    src_object: Option<String>,
    /// `srcObject` is a `MediaStream` (`src_object` is then an internal
    /// URL standing for it): its tracks.
    stream: Option<Vec<StreamRef>>,
    /// `requestVideoFrameCallback()` callbacks wait: the player reports
    /// presented frames.
    watch_frames: bool,
    /// The last presented frame reported (`requestVideoFrameCallback`).
    presented: Option<Presented>,
}

/// A presented video frame (`VideoFrameCallbackMetadata`).
#[derive(Debug, Clone, Copy)]
struct Presented {
    load: u64,
    /// Frames presented by the player so far.
    count: u64,
    pts_us: i64,
    width: u32,
    height: u32,
    /// When the report arrived (event-loop ms).
    at: f64,
}

/// A track of a `MediaStream` set as `srcObject`: a remote WebRTC track
/// (peer connection, mid) or a local capture source (WebRTC v3), as
/// webrtc.js describes it.
#[derive(Debug, Clone, PartialEq)]
struct StreamRef {
    peer: u64,
    mid: Option<String>,
    /// A local track's capture source.
    source: Option<u64>,
    video: bool,
    enabled: bool,
}

/// Parses webrtc.js's description of a stream's tracks.
fn stream_refs(json: &str) -> Vec<StreamRef> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let source = t.get("source").and_then(serde_json::Value::as_u64);
            Some(StreamRef {
                peer: match source {
                    Some(_) => 0,
                    None => t.get("peer")?.as_u64()?,
                },
                mid: t.get("mid").and_then(|m| m.as_str()).map(str::to_owned),
                source,
                video: t.get("kind")?.as_str()? == "video",
                enabled: t
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
            })
        })
        .take(rustomium_media::protocol::MAX_STREAM_TRACKS)
        .collect()
}

/// The tracks of `refs` whose receiving sections the transport has named
/// (the others join with a later [`n_stream_tracks`]).
fn stream_tracks(vm: &Vm, refs: &[StreamRef]) -> Vec<rustomium_media::protocol::StreamTrack> {
    use rustomium_webrtc::transport::MediaKind;
    let env = env(vm);
    refs.iter()
        .filter_map(|r| {
            let source = match r.source {
                Some(id) => rustomium_media::protocol::TrackSource::Capture(id),
                None => rustomium_media::protocol::TrackSource::Remote(
                    crate::webrtc::receiver_token(&env, r.peer, r.mid.as_deref()?)?,
                ),
            };
            Some(rustomium_media::protocol::StreamTrack {
                kind: if r.video {
                    MediaKind::Video
                } else {
                    MediaKind::Audio
                },
                source,
                enabled: r.enabled,
            })
        })
        .collect()
}

/// Whether element `el` plays a `MediaStream` (Chrome exempts those from
/// the autoplay gesture requirement).
fn plays_stream(vm: &Vm, el: NodeId) -> bool {
    env(vm)
        .media
        .borrow()
        .elements
        .get(&el)
        .is_some_and(|e| e.stream.is_some())
}

/// The media elements of one realm (in [`crate::Env`]).
#[derive(Default)]
pub struct MediaRegistry {
    elements: HashMap<NodeId, Entry>,
    by_id: HashMap<u64, NodeId>,
    /// Queued tasks: (sequence, element, action).
    tasks: VecDeque<(u64, NodeId, Action)>,
    next_seq: u64,
    /// Pending play promises: id → (resolve, reject).
    promises: HashMap<u64, (Value, Value)>,
    next_promise: u64,
    /// The native function the queued tasks run (it runs each task in the
    /// realm of the element's document, see [`realm_of_node`]).
    runner: Option<Value>,
    /// media.js's hooks, per realm: the realms of a page share this
    /// registry, and an element's hooks are those of its document's realm
    /// (its text track state and Fullscreen API live there).
    hooks: HashMap<RealmId, RealmHooks>,
    /// `MediaSource` object URLs (`URL.createObjectURL(mediaSource)`).
    mse_urls: HashMap<String, MediaSourceRef>,
    /// media.js's media source state tables, shared by the page's realms
    /// (a page may use one realm's `MediaSource` with another's `URL` or
    /// media element).
    mse_shared: Option<Value>,
    /// webrtc.js's stream tables (see [`n_rtc_shared`]).
    rtc_shared: Option<Value>,
}

/// media.js's hooks of one realm.
#[derive(Default)]
struct RealmHooks {
    /// The function the controls' fullscreen button calls with the element
    /// (media.js: `requestFullscreen()` / `exitFullscreen()`).
    fullscreen: Option<Value>,
    /// The text track hook: `(kind, node, arg)` (see [`TrackHook`]).
    track: Option<Value>,
}

/// The realm an element's tasks and hooks belong to: its node document's
/// window's (the "relevant realm"), else the main window's, else the
/// current one.
fn realm_of_node(vm: &Vm, node: NodeId) -> RealmId {
    let env = env(vm);
    let doc = {
        let dom = env.dom.borrow();
        dom.contains(node).then(|| dom.node_document(node))
    };
    doc.and_then(|d| crate::frames::window_for_document(&env, d))
        .or_else(|| env.windows.borrow().first().cloned())
        .map_or(vm.realm, |w| w.realm)
}

/// The hook `pick` of `node`'s realm (falling back to the main window's
/// realm, whose media.js always registers its hooks).
fn hook_for(vm: &Vm, node: NodeId, pick: fn(&RealmHooks) -> Option<&Value>) -> Option<Value> {
    let realm = realm_of_node(vm, node);
    let env = env(vm);
    let main = env.windows.borrow().first().map(|w| w.realm);
    let reg = env.media.borrow();
    reg.hooks
        .get(&realm)
        .and_then(pick)
        .or_else(|| main.and_then(|m| reg.hooks.get(&m)).and_then(pick))
        .cloned()
}

/// Drops the hooks of the discarded window realm `realm`.
pub(crate) fn discard_realm(env: &crate::Env, realm: RealmId) {
    env.media.borrow_mut().hooks.remove(&realm);
}

/// Records a hook of the current realm, dropping those of realms whose
/// window is gone.
fn set_hook(vm: &Vm, f: Value, set: fn(&mut RealmHooks, Value)) {
    let env = env(vm);
    let live: Vec<RealmId> = env.windows.borrow().iter().map(|w| w.realm).collect();
    let mut reg = env.media.borrow_mut();
    reg.hooks.retain(|r, _| live.contains(r) || *r == vm.realm);
    set(reg.hooks.entry(vm.realm).or_default(), f);
}

/// A `MediaSource` object and media.js's media source hook of its realm
/// (`(kind, mediaSource, ...args)`; the realms of a page share this
/// registry, so the hook travels with the object).
type MediaSourceRef = (Value, Value);

impl std::fmt::Debug for MediaRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaRegistry")
            .field("elements", &self.elements.len())
            .field("tasks", &self.tasks.len())
            .finish_non_exhaustive()
    }
}

/// Marks what the registry keeps alive: promise callbacks, the task
/// runner, and elements that may play or have tasks queued.
pub(crate) fn trace_roots(env: &crate::Env, marker: &mut oxide_js::vm::GcMarker<'_>) {
    let Ok(reg) = env.media.try_borrow() else {
        return;
    };
    for (res, rej) in reg.promises.values() {
        marker.mark(res);
        marker.mark(rej);
    }
    if let Some(r) = &reg.runner {
        marker.mark(r);
    }
    for h in reg.hooks.values() {
        for f in [&h.fullscreen, &h.track].into_iter().flatten() {
            marker.mark(f);
        }
    }
    if let Some(v) = &reg.mse_shared {
        marker.mark(v);
    }
    if let Some(v) = &reg.rtc_shared {
        marker.mark(v);
    }
    for (ms, hook) in reg.mse_urls.values() {
        marker.mark(ms);
        marker.mark(hook);
    }
    for e in reg.elements.values() {
        if let Some((ms, hook)) = &e.media_source {
            marker.mark(ms);
            marker.mark(hook);
        }
    }
    for (node, e) in &reg.elements {
        if e.state.busy() {
            marker.external(node.to_bits());
        }
    }
    for (_, node, _) in &reg.tasks {
        marker.external(node.to_bits());
    }
}

fn is_media(dom: &rustomium_dom::Dom, n: NodeId) -> bool {
    dom.contains(n) && (dom.is_html_element(n, "audio") || dom.is_html_element(n, "video"))
}

fn attributes(dom: &rustomium_dom::Dom, el: NodeId) -> Attributes {
    Attributes {
        autoplay: dom.has_attribute(el, "autoplay"),
        looping: dom.has_attribute(el, "loop"),
        preload: Preload::parse(dom.get_attribute(el, "preload")),
    }
}

/// Registers `el` (a media element) if needed; returns its id.
fn ensure(vm: &mut Vm, el: NodeId) -> Option<u64> {
    let env = env(vm);
    let dom = env.dom.borrow();
    if !is_media(&dom, el) {
        return None;
    }
    let mut reg = env.media.borrow_mut();
    if let Some(e) = reg.elements.get(&el) {
        return Some(e.id);
    }
    let id = NEXT_ELEMENT.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    });
    let mut state = MediaElement::new(dom.has_attribute(el, "muted"));
    let _ = state.set_attributes(attributes(&dom, el));
    // (Not on screen until told.)
    if dom.is_html_element(el, "video")
        && crate::view::host_of(vm).is_some_and(|h| h.tells_visible_videos())
    {
        let _ = state.set_visible(false, 0.0, &|_| false);
    }
    let connected = dom.is_connected(el);
    reg.elements.insert(
        el,
        Entry {
            id,
            state,
            connected,
            sources: Vec::new(),
            sources_seen: 0,
            player: 0,
            frame: None,
            grab: None,
            answered: 0,
            epoch: 0,
            canvas_reader: false,
            watch_frames: false,
            presented: None,
            has_tracks: false,
            tracks: Vec::new(),
            captions: Vec::new(),
            media_source: None,
            src_object: None,
            stream: None,
        },
    );
    reg.by_id.insert(id, el);
    Some(id)
}

fn with_state<R>(vm: &mut Vm, el: NodeId, f: impl FnOnce(&mut MediaElement) -> R) -> Option<R> {
    ensure(vm, el)?;
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    reg.elements.get_mut(&el).map(|e| f(&mut e.state))
}

fn now(vm: &Vm) -> f64 {
    env(vm).state.borrow().now
}

fn resolve_url(vm: &Vm, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let base = crate::view::document_base(vm);
    rustomium_url::Url::parse(&base)
        .ok()
        .and_then(|b| b.join(value).ok())
        .or_else(|| rustomium_url::Url::parse(value).ok())
        .map(|u| u.href())
}

/// The element's resource candidates now, and its `<source>` children.
fn candidates(vm: &Vm, el: NodeId) -> (Candidates, Vec<NodeId>) {
    let env = env(vm);
    if let Some(url) = env
        .media
        .borrow()
        .elements
        .get(&el)
        .and_then(|e| e.src_object.clone())
    {
        return (Candidates::Attribute(Some(url)), Vec::new());
    }
    let (src, sources) = {
        let dom = env.dom.borrow();
        if !dom.contains(el) {
            return (Candidates::None, Vec::new());
        }
        let src = dom.get_attribute(el, "src").map(str::to_owned);
        let sources: Vec<(NodeId, Option<String>, Option<String>)> = dom
            .children(el)
            .filter(|&c| dom.is_html_element(c, "source"))
            .map(|c| {
                (
                    c,
                    dom.get_attribute(c, "src").map(str::to_owned),
                    dom.get_attribute(c, "type").map(str::to_owned),
                )
            })
            .collect();
        (src, sources)
    };
    if let Some(src) = src {
        return (Candidates::Attribute(resolve_url(vm, &src)), Vec::new());
    }
    if sources.is_empty() {
        return (Candidates::None, Vec::new());
    }
    let nodes = sources.iter().map(|s| s.0).collect();
    let list = sources
        .into_iter()
        .map(|(_, src, mime)| Candidate {
            url: src.and_then(|s| resolve_url(vm, &s)),
            mime,
        })
        .collect();
    (Candidates::Children(list), nodes)
}

fn source_list(vm: &Vm, el: NodeId) -> Vec<Candidate> {
    match candidates(vm, el).0 {
        Candidates::Children(list) => list,
        _ => Vec::new(),
    }
}

fn load_params(vm: &Vm, el: NodeId) -> LoadParams {
    let env = env(vm);
    let (cors, video) = {
        let dom = env.dom.borrow();
        let cors = match dom.get_attribute(el, "crossorigin") {
            None => CorsMode::NoCors,
            Some(v) if v.eq_ignore_ascii_case("use-credentials") => CorsMode::UseCredentials,
            Some(_) => CorsMode::Anonymous,
        };
        (cors, dom.is_html_element(el, "video"))
    };
    let origin = top_origin(vm);
    let referrer = {
        let url = env.url.borrow().clone();
        rustomium_url::Url::parse(&url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.serialize(true))
    };
    LoadParams {
        cors,
        origin: if origin.starts_with("http") {
            origin
        } else {
            String::new()
        },
        referrer,
        video,
        mse: false,
        stream: None,
        csp: None,
    }
}

fn top_origin(vm: &Vm) -> String {
    env(vm)
        .windows
        .borrow()
        .first()
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_default()
}

/// The autoplay policy (D13) for an element that is (or is not) muted.
fn autoplay_allowed(vm: &Vm, muted: bool) -> bool {
    if muted {
        return true;
    }
    let origin = top_origin(vm);
    crate::view::host_of(vm).is_some_and(|h| h.autoplay_allowed(&origin))
}

fn queue(vm: &mut Vm, el: NodeId, action: Action) {
    let env = env(vm);
    let (seq, runner) = {
        let mut reg = env.media.borrow_mut();
        reg.next_seq += 1;
        let seq = reg.next_seq;
        reg.tasks.push_back((seq, el, action));
        (seq, reg.runner.clone())
    };
    let runner = match runner {
        Some(r) => r,
        None => {
            let f = vm.new_native(PropertyKey::from_static("mediaTask"), 1, n_run_task, false);
            let v = Value::Object(f);
            env.media.borrow_mut().runner = Some(v.clone());
            v
        }
    };
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, tseq, due) = (st.next_timer_id, st.timer_seq, st.now);
    st.timers.push(crate::state::Timer {
        id,
        due,
        seq: tseq,
        callback: runner,
        args: vec![Value::Number(seq as f64)],
        repeat: None,
        nesting: 0,
        throttle: false,
        realm: None,
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
}

/// Copies the element's state into the DOM for its controls
/// (`<audio controls>`, `<video controls>`, painted by the engine) and,
/// for a `<video>`, its natural size, poster state and player (layout and
/// painting). Without controls only what a video paints is copied, so
/// that playback does not change the DOM at every `timeupdate`.
fn sync_ui(vm: &mut Vm, el: NodeId) {
    let env = env(vm);
    let t = env.state.borrow().now;
    let (controls, video) = {
        let dom = env.dom.borrow();
        if !dom.contains(el) {
            return;
        }
        (
            dom.has_attribute(el, "controls"),
            dom.is_html_element(el, "video"),
        )
    };
    if !controls && !video {
        return;
    }
    let ui = {
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return;
        };
        let s = &e.state;
        let mut ui = rustomium_dom::forms::MediaUi {
            paused: s.paused(),
            muted: s.muted(),
            volume: s.volume(),
            duration: f64::NAN,
            ..Default::default()
        };
        if controls {
            let now = s.current_time(t);
            ui.current_time = now;
            ui.duration = s.duration();
            ui.buffered_end = s
                .buffered()
                .into_iter()
                .find(|r| r.0 <= now + 0.01 && now <= r.1 + 0.01)
                .map_or(0.0, |r| r.1);
            ui.error = s.error().is_some();
        }
        if video {
            ui.player = e.player;
            ui.video = s.video_size();
            ui.poster = s.shows_poster();
        }
        ui
    };
    let mut dom = env.dom.borrow_mut();
    // (Comparing first: writing bumps the DOM version, which relays out.)
    let same = dom
        .control_state(el)
        .and_then(|c| c.media)
        .is_some_and(|m| same_ui(&m, &ui));
    if !same {
        dom.control_state_mut(el).media = Some(ui);
    }
    drop(dom);
    if video {
        crate::pip::changed(vm, el);
    }
}

/// The player, size and paused state of a `<video>`.
pub(crate) fn shown_video(env: &crate::Env, el: NodeId) -> Option<(u64, (u32, u32), bool)> {
    let reg = env.media.borrow();
    let e = reg.elements.get(&el)?;
    let (w, h) = e.state.video_size();
    Some((e.player, (w, h), e.state.paused()))
}

/// `MediaUi` equality with NaN durations equal.
fn same_ui(a: &rustomium_dom::forms::MediaUi, b: &rustomium_dom::forms::MediaUi) -> bool {
    let d = |x: f64, y: f64| x == y || (x.is_nan() && y.is_nan());
    a.paused == b.paused
        && d(a.current_time, b.current_time)
        && d(a.duration, b.duration)
        && a.volume == b.volume
        && a.muted == b.muted
        && a.buffered_end == b.buffered_end
        && a.error == b.error
        && a.player == b.player
        && a.video == b.video
        && a.poster == b.poster
}

/// Runs the state machine's actions for `el`.
fn apply(vm: &mut Vm, el: NodeId, actions: Vec<Action>) {
    sync_ui(vm, el);
    // The playback position changed (or jumped): text tracks follow.
    let fired = |names: &[&str]| {
        actions
            .iter()
            .any(|a| matches!(a, Action::Fire(n) if names.contains(n)))
    };
    let moved = fired(&[
        "timeupdate",
        "seeked",
        "emptied",
        "play",
        "pause",
        "playing",
        "ended",
    ]);
    let jumped = fired(&["seeking", "seeked", "emptied"]);
    for action in actions {
        match action {
            Action::Send(cmd) => {
                let mut cmd = cmd;
                let mut params = load_params(vm, el);
                match &mut cmd {
                    MediaCommand::Load { url, load, .. } => {
                        detach_media_source(vm, el);
                        let ms = env(vm).media.borrow().mse_urls.get(url).cloned();
                        if media_log() {
                            let u: String = url.chars().take(120).collect();
                            eprintln!(
                                "rustomium: media element: load {load} of {u} (media source: {})",
                                ms.is_some()
                            );
                        }
                        let stream = env(vm).media.borrow().elements.get(&el).and_then(|e| {
                            (e.src_object.as_deref() == Some(url.as_str()))
                                .then(|| e.stream.clone())
                                .flatten()
                        });
                        // (A stream has no URL.)
                        let refused = stream.is_none() && crate::csp::media(vm, el, url);
                        params.csp = crate::csp::media_guard(vm, el);
                        if let Some(refs) = stream {
                            params.stream = Some(stream_tracks(vm, &refs));
                        }
                        if ms.is_some() || refused {
                            let attached =
                                !refused && ms.is_some_and(|ms| attach_media_source(vm, el, ms));
                            if attached {
                                params.mse = true;
                            } else {
                                // The media source is attached elsewhere
                                // (or ended), or the policy forbids the
                                // source: the load fails.
                                let message = if refused {
                                    "blocked by the Content Security Policy"
                                } else {
                                    "the MediaSource is not closed"
                                };
                                let (load, t) = (*load, now(vm));
                                let a = with_state(vm, el, |s| {
                                    s.player_event(
                                        load,
                                        PlayerEvent::Error {
                                            code: rustomium_media::MediaErrorCode::SrcNotSupported,
                                            message: message.into(),
                                        },
                                        t,
                                        &|_| false,
                                    )
                                });
                                if let Some(a) = a {
                                    apply(vm, el, a);
                                }
                                continue;
                            }
                        }
                    }
                    MediaCommand::Reset => detach_media_source(vm, el),
                    _ => {}
                }
                let is_load = matches!(cmd, MediaCommand::Load { .. });
                let (id, watch) = env(vm)
                    .media
                    .borrow()
                    .elements
                    .get(&el)
                    .map_or((None, false), |e| (Some(e.id), e.watch_frames));
                if let (Some(id), Some(host)) = (id, crate::view::host_of(vm)) {
                    // A new load (maybe a new player) keeps reporting
                    // frames for waiting video frame callbacks.
                    let again = (is_load && watch).then(|| params.clone());
                    host.media_command(id, cmd, params);
                    if let Some(params) = again {
                        host.media_command(id, MediaCommand::WatchFrames(true), params);
                    }
                }
            }
            Action::FlushTasks => flush(vm, el),
            other => queue(vm, el, other),
        }
    }
    if moved {
        time_changed(vm, el, !jumped);
    }
}

/// The load algorithm's steps 3–5: settle the element's queued promise
/// tasks now and drop its other queued tasks.
fn flush(vm: &mut Vm, el: NodeId) {
    let env = env(vm);
    let mine: Vec<Action> = {
        let mut reg = env.media.borrow_mut();
        let (mine, rest): (Vec<_>, Vec<_>) = reg.tasks.drain(..).partition(|t| t.1 == el);
        reg.tasks = rest.into();
        mine.into_iter().map(|t| t.2).collect()
    };
    for a in mine {
        if matches!(a, Action::Resolve(_) | Action::Reject(..)) {
            run(vm, el, a);
        }
    }
}

fn settle(vm: &mut Vm, ids: Vec<u64>, error: Option<&'static str>) {
    for id in ids {
        let Some((res, rej)) = env(vm).media.borrow_mut().promises.remove(&id) else {
            continue;
        };
        let r = match error {
            None => vm.call(&res, Value::Undefined, &[Value::Undefined]),
            Some(name) => {
                let message = match name {
                    "NotAllowedError" => {
                        "play() failed because the user didn't interact with the document first."
                    }
                    "NotSupportedError" => "The element has no supported sources.",
                    _ => "The play() request was interrupted.",
                };
                let e = crate::rt::make_dom_exception(vm, name, message);
                vm.call(&rej, Value::Undefined, &[e])
            }
        };
        if let Err(t) = r {
            let _ = crate::dom::events::report_exception(vm, t);
        }
    }
}

/// Runs one queued action.
/// Whether `RUSTOMIUM_MEDIA_LOG` asks for a log of media element events
/// and media source operations (standard error).
fn media_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_MEDIA_LOG").is_some_and(|v| !v.is_empty()))
}

fn run(vm: &mut Vm, el: NodeId, action: Action) {
    if media_log() {
        match &action {
            Action::Fire(name) => {
                let error = env(vm)
                    .media
                    .borrow()
                    .elements
                    .get(&el)
                    .and_then(|e| e.state.error().map(|e| e.1.clone()));
                eprintln!(
                    "rustomium: media element: {name} {}",
                    error.unwrap_or_default()
                );
            }
            Action::Resolve(_) => eprintln!("rustomium: media element: play() resolved"),
            Action::Reject(_, n) => eprintln!("rustomium: media element: play() rejected ({n})"),
            _ => {}
        }
    }
    match action {
        Action::Fire(name) => {
            if env(vm).dom.borrow().contains(el) {
                let w = crate::rt::wrap_node(vm, el);
                if let Err(t) = crate::dom::events::fire_event(vm, w, name, false, false) {
                    let _ = crate::dom::events::report_exception(vm, t);
                }
            }
        }
        Action::Resolve(ids) => settle(vm, ids, None),
        Action::Reject(ids, name) => settle(vm, ids, Some(name)),
        Action::SourceError(index) => {
            let node = env(vm)
                .media
                .borrow()
                .elements
                .get(&el)
                .and_then(|e| e.sources.get(index).copied());
            if let Some(s) = node.filter(|&s| env(vm).dom.borrow().contains(s)) {
                let w = crate::rt::wrap_node(vm, s);
                if let Err(t) = crate::dom::events::fire_event(vm, w, "error", false, false) {
                    let _ = crate::dom::events::report_exception(vm, t);
                }
            }
        }
        Action::Select => {
            let (c, nodes) = candidates(vm, el);
            let count = nodes.len();
            let actions = {
                let env = env(vm);
                let mut reg = env.media.borrow_mut();
                let Some(e) = reg.elements.get_mut(&el) else {
                    return;
                };
                e.sources = nodes;
                e.sources_seen = count;
                e.state.select(c)
            };
            apply(vm, el, actions);
        }
        Action::NextSource => {
            let (c, nodes) = candidates(vm, el);
            let list = match c {
                Candidates::Children(list) => list,
                _ => Vec::new(),
            };
            let actions = {
                let env = env(vm);
                let mut reg = env.media.borrow_mut();
                let Some(e) = reg.elements.get_mut(&el) else {
                    return;
                };
                e.sources_seen = nodes.len();
                e.sources = nodes;
                e.state.next_source(&list)
            };
            if let Some(a) = actions {
                apply(vm, el, a);
            }
        }
        Action::Send(_) | Action::FlushTasks => apply(vm, el, vec![action]),
    }
}

/// The task callback: runs queued action `seq` (if not dropped by a load).
fn n_run_task(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let seq = vm.to_number(&c.arg(0))? as u64;
    let task = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        let i = reg.tasks.iter().position(|t| t.0 == seq);
        i.and_then(|i| reg.tasks.remove(i))
    };
    if let Some((_, el, action)) = task {
        // "Queue a media element task": the element's relevant realm, not
        // that of whichever realm made the runner (events and exceptions
        // get that realm's prototypes).
        let saved = vm.realm;
        vm.realm = realm_of_node(vm, el);
        run(vm, el, action);
        vm.realm = saved;
    }
    Ok(Value::Undefined)
}

/// Runs the media element load algorithm for `el`.
pub fn load(vm: &mut Vm, el: NodeId) {
    let t = now(vm);
    if let Some(actions) = with_state(vm, el, |s| s.load(t)) {
        apply(vm, el, actions);
    }
}

/// A content attribute of an element changed (from script).
pub fn attribute_changed(vm: &mut Vm, el: NodeId, local: &str) {
    if !matches!(local, "src" | "autoplay" | "loop" | "preload" | "controls") {
        return;
    }
    if local == "src" && env(vm).dom.borrow().is_html_element(el, "track") {
        // A `<track>`'s text track reloads.
        call_track_hook(vm, TrackHook::SrcChanged, el, Value::Undefined);
        return;
    }
    let (media, has_src) = {
        let env = env(vm);
        let dom = env.dom.borrow();
        (is_media(&dom, el), dom.has_attribute(el, "src"))
    };
    if !media {
        return;
    }
    if local == "controls" {
        if ensure(vm, el).is_some() {
            sync_ui(vm, el);
        }
        return;
    }
    if local == "src" {
        // Setting or changing `src` (not removing it) loads.
        if has_src {
            load(vm, el);
        }
        return;
    }
    let attrs = attributes(&env(vm).dom.borrow(), el);
    if let Some(actions) = with_state(vm, el, |s| s.set_attributes(attrs)) {
        apply(vm, el, actions);
    }
}

/// Nodes were inserted (by script): new `<source>` children of media
/// elements and media elements with a `src` that never loaded.
pub fn nodes_inserted(vm: &mut Vm, nodes: &[NodeId]) {
    let found: Vec<NodeId> = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let mut out = Vec::new();
        for &n in nodes {
            if !dom.contains(n) {
                continue;
            }
            if dom.is_html_element(n, "source")
                && let Some(p) = dom.parent(n)
                && is_media(&dom, p)
            {
                out.push(p);
            }
            for d in dom.descendants(n) {
                if is_media(&dom, d) {
                    out.push(d);
                }
            }
        }
        out
    };
    for el in found {
        connect(vm, el);
    }
    connected_changed(vm);
}

/// Starts what an element whose markup came from the parser (or that was
/// inserted) needs: its `src` load, or selection when `<source>` children
/// appeared.
fn connect(vm: &mut Vm, el: NodeId) {
    let fresh = !env(vm).media.borrow().elements.contains_key(&el);
    if ensure(vm, el).is_none() {
        return;
    }
    sync_tracks(vm, el);
    let (has_src, sources) = {
        let env = env(vm);
        let dom = env.dom.borrow();
        (
            dom.has_attribute(el, "src"),
            dom.children(el)
                .filter(|&c| dom.is_html_element(c, "source"))
                .count(),
        )
    };
    let (seen, network, loaded) = {
        let env = env(vm);
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return;
        };
        (
            e.sources_seen,
            e.state.network_state(),
            e.state.load_id() > 0,
        )
    };
    use rustomium_media::element::NetworkState;
    if has_src {
        if fresh || (network == NetworkState::Empty && !loaded) {
            load(vm, el);
        }
        return;
    }
    if sources > seen {
        let list = source_list(vm, el);
        let actions = {
            let env = env(vm);
            let mut reg = env.media.borrow_mut();
            let Some(e) = reg.elements.get_mut(&el) else {
                return;
            };
            e.sources_seen = sources;
            e.state.source_inserted(Some(list))
        };
        // Selection re-reads the children when it runs.
        apply(vm, el, actions);
    }
}

/// Media elements of `root`'s subtree that the parser created: their
/// attributes were set without the attribute-change steps.
pub fn connect_media_in(vm: &mut Vm, root: NodeId) {
    let found: Vec<NodeId> = {
        let env = env(vm);
        let dom = env.dom.borrow();
        if !dom.contains(root) {
            return;
        }
        dom.descendants(root)
            .filter(|&n| is_media(&dom, n))
            .collect()
    };
    for el in found {
        connect(vm, el);
    }
}

/// Elements that left their document pause (HTML: the removing steps,
/// after a stable state).
pub fn connected_changed(vm: &mut Vm) {
    let all: Vec<NodeId> = env(vm).media.borrow().elements.keys().copied().collect();
    for el in all {
        sync_tracks(vm, el);
    }
    let changed: Vec<(NodeId, bool)> = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let reg = env.media.borrow();
        if reg.elements.is_empty() {
            return;
        }
        reg.elements
            .iter()
            .filter_map(|(&n, e)| {
                let now = dom.contains(n) && dom.is_connected(n);
                (now != e.connected).then_some((n, now))
            })
            .collect()
    };
    let t = now(vm);
    for (el, connected) in changed {
        let actions = {
            let env = env(vm);
            let mut reg = env.media.borrow_mut();
            let Some(e) = reg.elements.get_mut(&el) else {
                continue;
            };
            e.connected = connected;
            if connected {
                Vec::new()
            } else {
                e.state.removed_from_document(t)
            }
        };
        apply(vm, el, actions);
    }
}

/// Forgets elements the garbage collector reclaimed (destroying their
/// players).
pub fn sweep(vm: &mut Vm) {
    let gone: Vec<(NodeId, u64)> = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let reg = env.media.borrow();
        reg.elements
            .iter()
            .filter(|(n, _)| !dom.contains(**n))
            .map(|(n, e)| (*n, e.id))
            .collect()
    };
    if gone.is_empty() {
        return;
    }
    let host = crate::view::host_of(vm);
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    for (n, id) in gone {
        reg.elements.remove(&n);
        reg.by_id.remove(&id);
        if let Some(h) = &host {
            h.media_destroy(id);
        }
    }
}

/// A player's event for element `id` (from the embedder).
pub fn deliver(vm: &mut Vm, id: u64, load: u64, event: PlayerEvent) {
    sweep(vm);
    let Some(el) = env(vm).media.borrow().by_id.get(&id).copied() else {
        return;
    };
    let event = match event {
        PlayerEvent::FrameGrab { request, frame } => {
            frame_answer(vm, el, load, request, frame);
            return;
        }
        PlayerEvent::Mse(report) => {
            mse_report(vm, el, load, report);
            return;
        }
        PlayerEvent::Frame {
            presented,
            pts_us,
            width,
            height,
        } => {
            let at = now(vm);
            if let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el)
                && load == e.state.load_id()
            {
                e.presented = Some(Presented {
                    load,
                    count: presented,
                    pts_us,
                    width,
                    height,
                    at,
                });
            }
            return;
        }
        e => e,
    };
    // Whether the presented frame may have changed (and a canvas reader's
    // frame wants refreshing).
    let (moves, refresh) = match &event {
        PlayerEvent::Time { .. }
        | PlayerEvent::Seeked { .. }
        | PlayerEvent::Looped
        | PlayerEvent::VideoSize { .. }
        | PlayerEvent::ReadyState(_) => (true, true),
        PlayerEvent::Metadata { .. } | PlayerEvent::Ended | PlayerEvent::Error { .. } => {
            (true, false)
        }
        _ => (false, false),
    };
    if moves && let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el) {
        e.epoch += 1;
        if let Some(f) = &mut e.frame {
            f.fresh = false;
        }
    }
    let t = now(vm);
    let allowed_unmuted = autoplay_allowed(vm, false) || plays_stream(vm, el);
    let actions = with_state(vm, el, |s| {
        s.player_event(load, event, t, &|muted| muted || allowed_unmuted)
    });
    if let Some(a) = actions {
        apply(vm, el, a);
    } else {
        sync_ui(vm, el);
    }
    if refresh {
        refresh_frame(vm, el);
    }
}

// ------------------------------------------------------------ canvas reads

/// `sourceInfo` of a `<video>` for the canvas: `None` when `node` is not
/// one; else (usable, width, height, origin-clean). A video is usable from
/// `HAVE_CURRENT_DATA` with a video track; its size is `videoWidth` ×
/// `videoHeight`.
pub(crate) fn video_source_info(vm: &Vm, node: NodeId) -> Option<(bool, u32, u32, bool)> {
    let env = env(vm);
    if !env.dom.borrow().is_html_element(node, "video") {
        return None;
    }
    let reg = env.media.borrow();
    let Some(e) = reg.elements.get(&node) else {
        return Some((false, 0, 0, true));
    };
    let (w, h) = e.state.video_size();
    let usable = e.state.ready_state() >= ReadyState::CurrentData && w > 0 && h > 0;
    let src = e.state.current_src().to_owned();
    drop(reg);
    Some((usable, w, h, video_origin_clean(vm, node, &src)))
}

/// Whether `<video>` `node` playing `src` leaves a canvas origin-clean
/// (see the module documentation).
fn video_origin_clean(vm: &Vm, node: NodeId, src: &str) -> bool {
    // A MediaStream's remote WebRTC tracks are origin-clean (as Chrome;
    // only peerIdentity-isolated tracks would not be).
    if plays_stream(vm, node) || env(vm).dom.borrow().has_attribute(node, "crossorigin") {
        return true;
    }
    let Ok(url) = rustomium_url::Url::parse(src) else {
        return true;
    };
    if url.scheme() == "data" {
        return true;
    }
    let doc = top_origin(vm);
    let origin = url.origin().ascii_serialization();
    !doc.is_empty() && doc != "null" && origin == doc
}

/// The frame `drawImage(video)` draws now (see the module documentation):
/// `None` draws nothing.
pub(crate) fn video_frame(vm: &Vm, node: NodeId) -> Option<CanvasImage> {
    let env = env(vm);
    let t = now(vm);
    let (id, load, sync) = {
        let mut reg = env.media.borrow_mut();
        let e = reg.elements.get_mut(&node)?;
        let (w, h) = e.state.video_size();
        if e.state.ready_state() < ReadyState::CurrentData || w == 0 || h == 0 {
            return None;
        }
        e.canvas_reader = true;
        let load = e.state.load_id();
        let cached = e.frame.as_ref().filter(|f| f.load == load);
        let pending = e.grab.is_some_and(|g| t - g.sent < GRAB_EXPIRY_MS);
        match cached {
            Some(f) if f.fresh && e.state.paused() && !e.state.seeking() => {
                return f.image.clone();
            }
            // Playing: this frame, and a newer one for the next draw.
            Some(f) if e.state.potentially_playing() && !e.state.seeking() => {
                let image = f.image.clone();
                drop(reg);
                refresh_frame(vm, node);
                return image;
            }
            // A grab is on its way: use what there is meanwhile.
            _ if pending => return cached.and_then(|f| f.image.clone()),
            _ => {}
        }
        let request = next_grab();
        e.grab = Some(Grab {
            request,
            sent: t,
            epoch: e.epoch,
        });
        (e.id, load, request)
    };
    let answer = crate::view::host_of(vm)?.media_grab_frame(id, sync, GRAB_WAIT);
    if let Some((l, frame)) = answer {
        frame_answer(vm, node, l, sync, frame);
    }
    let reg = env.media.borrow();
    reg.elements
        .get(&node)?
        .frame
        .as_ref()
        .filter(|f| f.load == load)
        .and_then(|f| f.image.clone())
}

/// Asks the player of a video that scripts draw for its current frame,
/// unless a grab is on its way.
fn refresh_frame(vm: &Vm, el: NodeId) {
    let t = now(vm);
    let id = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        let Some(e) = reg.elements.get_mut(&el) else {
            return;
        };
        if !e.canvas_reader
            || e.state.ready_state() < ReadyState::CurrentData
            || e.grab.is_some_and(|g| t - g.sent < GRAB_EXPIRY_MS)
        {
            return;
        }
        let request = next_grab();
        e.grab = Some(Grab {
            request,
            sent: t,
            epoch: e.epoch,
        });
        (e.id, request)
    };
    if let Some(host) = crate::view::host_of(vm) {
        let params = load_params(vm, el);
        host.media_command(id.0, MediaCommand::GrabFrame(id.1), params);
    }
}

/// A grab's answer: the element's new frame.
fn frame_answer(vm: &Vm, el: NodeId, load: u64, request: u64, frame: Option<GrabbedFrame>) {
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    let Some(e) = reg.elements.get_mut(&el) else {
        return;
    };
    if load != e.state.load_id() || request <= e.answered {
        return;
    }
    e.answered = request;
    let mut fresh = e.state.paused() && !e.state.seeking();
    match e.grab {
        Some(g) if g.request == request => {
            fresh &= g.epoch == e.epoch;
            e.grab = None;
        }
        // An answer to an earlier grab that was given up.
        _ => fresh = false,
    }
    let target = e.state.video_size();
    let image = frame.as_ref().and_then(|f| {
        // The same frame as before (at the same size): no new copy.
        if let Some(old) = &e.frame
            && old.load == load
            && old.pts_us == f.pts_us
            && let Some(i) = &old.image
            && (i.width(), i.height()) == target
        {
            return Some(i.clone());
        }
        frame_image(f, target)
    });
    e.frame = Some(Frame {
        load,
        pts_us: frame.as_ref().map_or(i64::MIN, |f| f.pts_us),
        image,
        fresh,
    });
}

/// A grabbed frame as a canvas image of `target` size (the video's
/// natural size; frames over [`rustomium_media::protocol::MAX_GRAB_BYTES`]
/// come scaled down).
fn frame_image(f: &GrabbedFrame, target: (u32, u32)) -> Option<CanvasImage> {
    let (w, h) = (f.width, f.height);
    if w == 0 || h == 0 || f.rgba.len() != w as usize * h as usize * 4 {
        return None;
    }
    let mut px = f.rgba.clone();
    for p in px.as_chunks_mut::<4>().0 {
        *p = rustomium_canvas::premultiply(*p);
    }
    let image = CanvasImage::from_premultiplied(w, h, px)?;
    let (tw, th) = target;
    if (tw, th) == (w, h) || tw == 0 || th == 0 || !rustomium_canvas::size_ok(tw, th) {
        return Some(image);
    }
    let mut ctx = Context2d::new(tw, th);
    ctx.state.op = CompositeOp::Copy;
    ctx.draw_image(
        &image,
        [0.0, 0.0, f64::from(w), f64::from(h)],
        [0.0, 0.0, f64::from(tw), f64::from(th)],
    );
    ctx.as_canvas_image()
}

// ------------------------------------------------------------ text tracks

/// What media.js's text track hook is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackHook {
    /// The playback position changed (`arg`: by normal playback, not a
    /// jump): run "time marches on".
    Time = 0,
    /// The element's `<track>` children changed.
    Children = 1,
    /// A `<track>`'s `src` changed.
    SrcChanged = 2,
}

fn call_track_hook(vm: &mut Vm, kind: TrackHook, node: NodeId, arg: Value) {
    let Some(f) = hook_for(vm, node, |h| h.track.as_ref()) else {
        return;
    };
    if !env(vm).dom.borrow().contains(node) {
        return;
    }
    let w = crate::rt::wrap_node(vm, node);
    let args = [Value::Number(f64::from(kind as u8)), Value::Object(w), arg];
    if let Err(t) = vm.call(&f, Value::Undefined, &args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
}

fn time_changed(vm: &mut Vm, el: NodeId, normal: bool) {
    let has = env(vm)
        .media
        .borrow()
        .elements
        .get(&el)
        .is_some_and(|e| e.has_tracks);
    if has {
        call_track_hook(vm, TrackHook::Time, el, Value::Bool(normal));
    }
}

fn track_children(dom: &rustomium_dom::Dom, el: NodeId) -> Vec<NodeId> {
    dom.children(el)
        .filter(|&c| dom.is_html_element(c, "track"))
        .collect()
}

/// Tells media.js when `el`'s `<track>` children changed.
fn sync_tracks(vm: &mut Vm, el: NodeId) {
    let changed = {
        let env = env(vm);
        let dom = env.dom.borrow();
        if !dom.contains(el) {
            return;
        }
        let now = track_children(&dom, el);
        let mut reg = env.media.borrow_mut();
        let Some(e) = reg.elements.get_mut(&el) else {
            return;
        };
        if e.tracks == now {
            false
        } else {
            e.tracks = now;
            true
        }
    };
    if changed {
        call_track_hook(vm, TrackHook::Children, el, Value::Undefined);
    }
}

/// Copies the shown cue text of `el` into the DOM (painted over the video).
fn sync_captions(vm: &Vm, el: NodeId, lines: Vec<String>) {
    let env = env(vm);
    {
        let mut reg = env.media.borrow_mut();
        let Some(e) = reg.elements.get_mut(&el) else {
            return;
        };
        if e.captions == lines {
            return;
        }
        e.captions = lines.clone();
    }
    let mut dom = env.dom.borrow_mut();
    if dom.contains(el) {
        dom.control_state_mut(el).captions = lines;
    }
}

/// The players of these elements are gone (the media process ended or
/// refused a player).
pub fn players_lost(vm: &mut Vm, ids: &[u64]) {
    players_gone(vm, ids, false);
}

/// The browser gave the elements with ids `ids` no player (no media
/// service): they fail with `MEDIA_ERR_SRC_NOT_SUPPORTED`.
pub fn players_refused(vm: &mut Vm, ids: &[u64]) {
    players_gone(vm, ids, true);
}

fn players_gone(vm: &mut Vm, ids: &[u64], refused: bool) {
    let t = now(vm);
    for id in ids {
        let Some(el) = env(vm).media.borrow().by_id.get(id).copied() else {
            continue;
        };
        let a = with_state(vm, el, |s| {
            if refused {
                s.player_refused(t)
            } else {
                s.player_lost(t)
            }
        });
        if let Some(a) = a {
            apply(vm, el, a);
        }
        detach_media_source(vm, el);
    }
}

/// The player of element `id` is now `key` (0: it has none): a `<video>`
/// paints its frames.
pub fn set_player(vm: &mut Vm, id: u64, key: u64) {
    let Some(el) = env(vm).media.borrow().by_id.get(&id).copied() else {
        return;
    };
    let changed = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        match reg.elements.get_mut(&el) {
            Some(e) if e.player != key => {
                e.player = key;
                true
            }
            _ => false,
        }
    };
    if changed {
        sync_ui(vm, el);
    }
}

/// An action on the UA's media controls (pointer or keyboard; always a
/// user gesture).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaControl {
    /// Play or pause.
    Toggle,
    /// Seek to this fraction of the duration.
    SeekFraction(f64),
    /// Seek by this many seconds.
    SeekBy(f64),
    /// Mute or unmute.
    Mute,
    /// Change the volume by this much.
    VolumeBy(f64),
    /// Enter or leave fullscreen (`<video controls>`).
    Fullscreen,
}

/// Runs a UA controls action on media element `el`.
pub fn control(vm: &mut Vm, el: NodeId, action: MediaControl) {
    if ensure(vm, el).is_none() {
        return;
    }
    if action == MediaControl::Fullscreen {
        toggle_fullscreen(vm, el);
        return;
    }
    let t = now(vm);
    let actions = with_state(vm, el, |s| match action {
        // The controls' own play has no promise (`u64::MAX` is never a
        // pending promise id) and is a user gesture.
        MediaControl::Toggle if s.paused() => s.play(u64::MAX, true, t),
        MediaControl::Toggle => s.pause(t),
        MediaControl::SeekFraction(f) if s.duration().is_finite() => {
            let d = s.duration();
            s.seek(f.clamp(0.0, 1.0) * d, t)
        }
        MediaControl::SeekFraction(_) => Vec::new(),
        MediaControl::SeekBy(dt) => {
            let now = s.current_time(t);
            s.seek((now + dt).max(0.0), t)
        }
        MediaControl::Mute => {
            let (v, m) = (s.volume(), s.muted());
            s.set_volume(v, !m)
        }
        MediaControl::VolumeBy(dv) => {
            let (v, m) = (s.volume(), s.muted());
            s.set_volume((v + dv).clamp(0.0, 1.0), m)
        }
        MediaControl::Fullscreen => Vec::new(),
    });
    if let Some(a) = actions {
        apply(vm, el, a);
    }
}

/// The controls' fullscreen button: the Fullscreen API on the element
/// (the click is the user gesture it needs).
fn toggle_fullscreen(vm: &mut Vm, el: NodeId) {
    let Some(f) = hook_for(vm, el, |h| h.fullscreen.as_ref()) else {
        return;
    };
    let w = crate::rt::wrap_node(vm, el);
    if let Err(t) = vm.call(&f, Value::Undefined, &[Value::Object(w)]) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
}

/// The videos that play, or wait to, only while they are on screen
/// (`autoplay` without sound).
pub fn videos_to_watch(env: &crate::Env) -> Vec<NodeId> {
    let reg = env.media.borrow();
    if reg.elements.is_empty() {
        return Vec::new();
    }
    let dom = env.dom.borrow();
    let watched = |n: NodeId, e: &Entry| {
        e.state.watches_visibility() && dom.contains(n) && dom.is_html_element(n, "video")
    };
    reg.elements
        .iter()
        .filter_map(|(&n, e)| watched(n, e).then_some(n))
        .collect()
}

/// Which of [`videos_to_watch`] are on screen now.
pub fn videos_visible(vm: &mut Vm, videos: &[(NodeId, bool)]) {
    let t = now(vm);
    let pip = crate::pip::element(vm);
    for &(el, visible) in videos {
        // (One in Picture-in-Picture is seen wherever its box is.)
        let visible = visible || pip == Some(el);
        let allowed_unmuted = autoplay_allowed(vm, false) || plays_stream(vm, el);
        let actions = with_state(vm, el, |s| {
            s.set_visible(visible, t, &|muted| muted || allowed_unmuted)
        });
        if let Some(a) = actions.filter(|a| !a.is_empty()) {
            apply(vm, el, a);
        }
    }
}

/// Media elements of the realm that may be playing (for the embedder).
pub fn playing_count(vm: &Vm) -> usize {
    env(vm)
        .media
        .borrow()
        .elements
        .values()
        .filter(|e| e.state.potentially_playing())
        .count()
}

// ------------------------------------------------------------ natives

/// The renderer-wide id of the media element `v` and whether its media
/// is origin-clean (for `createMediaElementSource()`).
pub(crate) fn element_for_capture(vm: &mut Vm, v: &Value) -> Option<(u64, bool)> {
    let n = crate::rt::wrap::node_of_value(vm, v)?;
    let id = ensure(vm, n)?;
    let src = with_state(vm, n, |s| s.current_src().to_owned()).unwrap_or_default();
    Some((id, src.is_empty() || video_origin_clean(vm, n, &src)))
}

fn el_arg(vm: &mut Vm, v: &Value) -> Option<NodeId> {
    let n = crate::rt::wrap::node_of_value(vm, v)?;
    ensure(vm, n).map(|_| n)
}

/// `N.get(el, field)`: one state value (see media.js for the fields).
fn n_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let field = vm.to_number(&c.arg(1))? as u32;
    let t = now(vm);
    let env = env(vm);
    let reg = env.media.borrow();
    let Some(e) = reg.elements.get(&el) else {
        return Ok(Value::Undefined);
    };
    let s = &e.state;
    Ok(match field {
        0 => Value::Number(f64::from(s.network_state().dom_value())),
        1 => Value::Number(f64::from(s.ready_state().dom_value())),
        2 => Value::Bool(s.paused()),
        3 => Value::Bool(s.ended()),
        4 => Value::Bool(s.seeking()),
        5 => Value::Number(s.current_time(t)),
        6 => Value::Number(s.duration()),
        7 => Value::Number(s.volume()),
        8 => Value::Bool(s.muted()),
        9 => Value::Number(s.playback_rate()),
        10 => Value::Number(s.default_playback_rate()),
        11 => Value::Bool(s.preserves_pitch()),
        12 => Value::Number(s.error().map_or(0.0, |e| f64::from(e.0.dom_code()))),
        13 => Value::str(s.error().map_or("", |e| e.1.as_str())),
        14 => Value::str(s.current_src()),
        15 => Value::Number(f64::from(s.video_size().0)),
        16 => Value::Number(f64::from(s.video_size().1)),
        17 => Value::Number(s.frame_counts().0 as f64),
        18 => Value::Number(s.frame_counts().1 as f64),
        _ => Value::Undefined,
    })
}

/// `N.watchFrames(el, on)`: `requestVideoFrameCallback()` callbacks wait
/// (the player reports each presented frame) or none do any more.
fn n_watch_frames(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let on = c.arg(1).to_boolean();
    let id = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        let Some(e) = reg.elements.get_mut(&el) else {
            return Ok(Value::Undefined);
        };
        if e.watch_frames == on {
            return Ok(Value::Undefined);
        }
        e.watch_frames = on;
        e.id
    };
    if let Some(host) = crate::view::host_of(vm) {
        let params = load_params(vm, el);
        host.media_command(id, MediaCommand::WatchFrames(on), params);
    }
    Ok(Value::Undefined)
}

/// `N.presented(el)` → `[presentedFrames, mediaTime (s), width, height,
/// age (ms since the report arrived)]` of the last presented frame of the
/// current load, or `null`.
fn n_presented(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let t = now(vm);
    let p = {
        let env = env(vm);
        let reg = env.media.borrow();
        reg.elements
            .get(&el)
            .and_then(|e| e.presented.filter(|p| p.load == e.state.load_id()))
    };
    Ok(match p {
        Some(p) => {
            let vals = vec![
                Value::Number(p.count as f64),
                Value::Number(p.pts_us as f64 / 1e6),
                Value::Number(f64::from(p.width)),
                Value::Number(f64::from(p.height)),
                Value::Number((t - p.at).max(0.0)),
            ];
            Value::Object(vm.new_array(vals))
        }
        None => Value::Null,
    })
}

/// `N.ranges(el, which)`: `buffered` (0), `seekable` (1) or `played` (2)
/// as a flat `[start, end, ...]` array.
fn n_ranges(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let which = vm.to_number(&c.arg(1))? as u32;
    let t = now(vm);
    let ranges = {
        let env = env(vm);
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return Ok(Value::Undefined);
        };
        match which {
            0 => e.state.buffered(),
            1 => e.state.seekable(),
            _ => e.state.played(t),
        }
    };
    let flat: Vec<Value> = ranges
        .into_iter()
        .flat_map(|(a, b)| [Value::Number(a), Value::Number(b)])
        .collect();
    Ok(Value::Object(vm.new_array(flat)))
}

/// `N.play(el, resolve, reject)`.
fn n_play(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let muted = with_state(vm, el, |s| s.muted() || s.volume() == 0.0).unwrap_or(false);
    let allowed = autoplay_allowed(vm, muted) || plays_stream(vm, el);
    if media_log() {
        eprintln!("rustomium: media element: play() muted={muted} allowed={allowed}");
    }
    if !allowed {
        crate::dom::window::console_message(
            vm,
            "warn",
            "Autoplay was blocked: play() needs a user gesture on the page (or muted media).",
        );
    }
    let id = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        reg.next_promise += 1;
        let id = reg.next_promise;
        reg.promises.insert(id, (c.arg(1), c.arg(2)));
        id
    };
    let t = now(vm);
    if let Some(actions) = with_state(vm, el, |s| s.play(id, allowed, t)) {
        apply(vm, el, actions);
    }
    Ok(Value::Undefined)
}

fn simple(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    f: impl FnOnce(&mut MediaElement, f64, &Value) -> Vec<Action>,
) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let t = now(vm);
    let arg = c.arg(1);
    if let Some(actions) = with_state(vm, el, |s| f(s, t, &arg)) {
        apply(vm, el, actions);
    }
    Ok(Value::Undefined)
}

fn n_pause(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    simple(vm, c, |s, t, _| s.pause(t))
}

fn n_load(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    simple(vm, c, |s, t, _| s.load(t))
}

fn n_seek(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let to = vm.to_number(&c.arg(1))?;
    simple(vm, c, |s, t, _| s.seek(to, t))
}

fn n_set_volume(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let v = vm.to_number(&c.arg(1))?;
    simple(vm, c, |s, _, _| s.set_volume(v, s.muted()))
}

fn n_set_muted(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let m = c.arg(1).to_boolean();
    simple(vm, c, |s, _, _| s.set_volume(s.volume(), m))
}

fn n_set_rate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = vm.to_number(&c.arg(1))?;
    simple(vm, c, |s, t, _| s.set_rate(r, t))
}

fn n_set_default_rate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = vm.to_number(&c.arg(1))?;
    simple(vm, c, |s, _, _| s.set_default_rate(r))
}

fn n_set_pitch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let p = c.arg(1).to_boolean();
    simple(vm, c, |s, _, _| s.set_preserves_pitch(p))
}

/// `N.canPlayType(type)`.
fn n_can_play_type(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let t = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::str(rustomium_media::element::can_play_type(&t)))
}

/// `N.setTrackHook(fn)`: media.js's text track hook.
fn n_set_track_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let f = c.arg(0);
    if matches!(f, Value::Object(_)) {
        set_hook(vm, f, |h, f| h.track = Some(f));
    }
    Ok(Value::Undefined)
}

/// `N.tracksActive(el)`: the element has text tracks (tell it about time
/// changes).
fn n_tracks_active(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(el) = el_arg(vm, &c.arg(0))
        && let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el)
    {
        e.has_tracks = true;
    }
    Ok(Value::Undefined)
}

/// `N.trackChildren(el)`: the `<track>` children, in tree order.
fn n_track_children(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let nodes = {
        let env = env(vm);
        let dom = env.dom.borrow();
        track_children(&dom, el)
    };
    if let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el) {
        e.tracks = nodes.clone();
    }
    let list: Vec<Value> = nodes
        .into_iter()
        .map(|n| Value::Object(crate::rt::wrap_node(vm, n)))
        .collect();
    Ok(Value::Object(vm.new_array(list)))
}

/// The elements of an array argument (at most `MAX_ARRAY`).
fn array_values(vm: &mut Vm, list: &Value) -> JsResult<Vec<Value>> {
    const MAX_ARRAY: f64 = 3e6;
    let mut out = Vec::new();
    if let Value::Object(o) = list {
        let len = vm.get(*o, &PropertyKey::from_static("length"), list)?;
        let len = vm.to_number(&len)?.clamp(0.0, MAX_ARRAY) as u32;
        for i in 0..len {
            out.push(vm.get(*o, &PropertyKey::from(i), list)?);
        }
    }
    Ok(out)
}

/// Values per cue in [`n_parse_vtt`]'s result.
const CUE_FIELDS: usize = 13;

/// `N.parseVtt(buffer)` → `null` (not WebVTT) or a flat array of
/// [`CUE_FIELDS`] values per cue: id, start, end, text, vertical, line
/// (number or `"auto"`), snapToLines, lineAlign, position (number or
/// `"auto"`), positionAlign, size, align, region id.
fn n_parse_vtt(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_media::webvtt::{
        self, LineAlign, LinePosition, PositionAlign, TextAlign, Vertical,
    };
    let bytes = {
        let Value::Object(o) = c.arg(0) else {
            return Ok(Value::Null);
        };
        match &vm.obj_for_kind(o).kind {
            oxide_js::vm::object::ObjectKind::ArrayBuffer(b) => {
                b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default()
            }
            _ => return Ok(Value::Null),
        }
    };
    let Ok(file) = webvtt::parse(&bytes) else {
        return Ok(Value::Null);
    };
    let mut out = Vec::with_capacity(file.cues.len() * CUE_FIELDS);
    for cue in file.cues {
        let s = &cue.settings;
        let (line, snap) = match s.line {
            None => (Value::str("auto"), true),
            Some(LinePosition::Lines(n)) => (Value::Number(n), true),
            Some(LinePosition::Percent(p)) => (Value::Number(p), false),
        };
        out.extend([
            Value::str(&cue.id),
            Value::Number(cue.start),
            Value::Number(cue.end),
            Value::str(&cue.text),
            Value::str(match s.vertical {
                None => "",
                Some(Vertical::Rl) => "rl",
                Some(Vertical::Lr) => "lr",
            }),
            line,
            Value::Bool(snap),
            Value::str(match s.line_align {
                LineAlign::Start => "start",
                LineAlign::Center => "center",
                LineAlign::End => "end",
            }),
            s.position.map_or(Value::str("auto"), Value::Number),
            Value::str(match s.position_align {
                PositionAlign::Auto => "auto",
                PositionAlign::LineLeft => "line-left",
                PositionAlign::Center => "center",
                PositionAlign::LineRight => "line-right",
            }),
            Value::Number(s.size),
            Value::str(match s.align {
                TextAlign::Start => "start",
                TextAlign::Center => "center",
                TextAlign::End => "end",
                TextAlign::Left => "left",
                TextAlign::Right => "right",
            }),
            Value::str(s.region.as_deref().unwrap_or("")),
        ]);
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.marches(times, last, now, normal)`: "time marches on" over the cues
/// of the element's enabled tracks (`times`: start, end, active (0/1) per
/// cue, in track then cue order) → `[active flags, events]`, the events
/// flat as time, cue index, enter (1) or exit (0), in firing order; `null`
/// when nothing changed.
fn n_marches(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let flat = array_values(vm, &c.arg(0))?;
    let mut cues = Vec::with_capacity(flat.len() / 3);
    for ch in flat.as_chunks::<3>().0 {
        cues.push(crate::text_tracks::MarchCue {
            start: vm.to_number(&ch[0])?,
            end: vm.to_number(&ch[1])?,
            active: ch[2].to_boolean(),
        });
    }
    let last = vm.to_number(&c.arg(1))?;
    let now = vm.to_number(&c.arg(2))?;
    let normal = c.arg(3).to_boolean();
    let Some(m) = crate::text_tracks::time_marches_on(&cues, last, now, normal) else {
        return Ok(Value::Null);
    };
    let active: Vec<Value> = m.active.into_iter().map(Value::Bool).collect();
    let events: Vec<Value> = m
        .events
        .into_iter()
        .flat_map(|e| {
            [
                Value::Number(e.time),
                Value::Number(e.cue as f64),
                Value::Number(if e.enter { 1.0 } else { 0.0 }),
            ]
        })
        .collect();
    let a = Value::Object(vm.new_array(active));
    let e = Value::Object(vm.new_array(events));
    Ok(Value::Object(vm.new_array(vec![a, e])))
}

/// `N.captions(el, texts)`: the cue texts the element shows now (raw cue
/// text; painted as plain lines).
fn n_captions(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let texts = array_values(vm, &c.arg(1))?;
    let mut lines = Vec::new();
    for t in texts {
        let t = vm.to_string(&t)?.to_rust_string();
        lines.extend(
            rustomium_media::webvtt::cue_plain_lines(&t)
                .into_iter()
                .filter(|l| !l.trim().is_empty()),
        );
    }
    sync_captions(vm, el, lines);
    Ok(Value::Undefined)
}

/// `N.plainCueText(text)`: cue text without its markup.
fn n_plain_cue_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let t = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::str(&rustomium_media::webvtt::cue_plain_text(&t)))
}

/// `N.setFullscreenToggle(fn)`: what the controls' fullscreen button runs.
fn n_set_fullscreen_toggle(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let f = c.arg(0);
    if matches!(f, Value::Object(_)) {
        set_hook(vm, f, |h, f| h.fullscreen = Some(f));
    }
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ media sources

/// Calls media.js's media source hook.
fn call_mse_hook(vm: &mut Vm, kind: &str, src: &MediaSourceRef, args: Vec<Value>) -> Value {
    let (ms, f) = src;
    let mut all = vec![Value::str(kind), ms.clone()];
    all.extend(args);
    match vm.call(f, Value::Undefined, &all) {
        Ok(v) => v,
        Err(t) => {
            let _ = crate::dom::events::report_exception(vm, t);
            Value::Undefined
        }
    }
}

/// The load of `el` attaches media source `ms` (its `readyState` becomes
/// "open"); `false` if it cannot (not closed).
fn attach_media_source(vm: &mut Vm, el: NodeId, ms: MediaSourceRef) -> bool {
    let w = crate::rt::wrap_node(vm, el);
    let ok = call_mse_hook(vm, "attach", &ms, vec![Value::Object(w)]).to_boolean();
    if media_log() {
        eprintln!("rustomium: media source: attach {el:?} {:?} -> {ok}", ms.0);
    }
    if ok && let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el) {
        e.media_source = Some(ms);
    }
    ok
}

/// The element's media source (if any) is detached ("closed").
fn detach_media_source(vm: &mut Vm, el: NodeId) {
    let ms = env(vm)
        .media
        .borrow_mut()
        .elements
        .get_mut(&el)
        .and_then(|e| e.media_source.take());
    if let Some(ms) = ms {
        call_mse_hook(vm, "detach", &ms, Vec::new());
    }
}

/// A media source report for `el`'s load `load`: handed to its
/// `MediaSource` object.
fn mse_report(vm: &mut Vm, el: NodeId, load: u64, r: rustomium_media::protocol::MseReport) {
    let ms = {
        let env = env(vm);
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return;
        };
        if e.state.load_id() != load {
            return;
        }
        e.media_source.clone()
    };
    let Some(ms) = ms else { return };
    if media_log() {
        eprintln!("rustomium: media source: report for {el:?} {:?}", ms.0);
    }
    if media_log() {
        eprintln!(
            "rustomium: media source: report {:?} error {:?} duration {}",
            r.done, r.error, r.duration
        );
    }
    let buffers: Vec<Value> = r
        .buffers
        .iter()
        .map(|b| {
            let mut v = vec![
                Value::Number(f64::from(b.id)),
                Value::Number(b.timestamp_offset),
                Value::Number(b.bytes as f64),
                Value::Number(b.evictable as f64),
                Value::Number(b.quota as f64),
                Value::Bool(b.initialized),
                Value::Number(b.highest_end),
            ];
            v.extend(
                b.ranges
                    .iter()
                    .flat_map(|&(s, e)| [Value::Number(s), Value::Number(e)]),
            );
            Value::Object(vm.new_array(v))
        })
        .collect();
    let buffers = Value::Object(vm.new_array(buffers));
    let (done_id, done_seq) = match r.done {
        Some((id, seq)) => (Value::Number(f64::from(id)), Value::Number(seq as f64)),
        None => (Value::Null, Value::Null),
    };
    let error = r.error.as_deref().map_or(Value::Null, Value::str);
    call_mse_hook(
        vm,
        "report",
        &ms,
        vec![done_id, done_seq, error, Value::Number(r.duration), buffers],
    );
}

/// `N.mediaLog()`: whether `RUSTOMIUM_MEDIA_LOG` is set.
fn n_media_log(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(media_log()))
}

/// `N.debugLog(text)`: a line on standard error (`RUSTOMIUM_MEDIA_LOG`).
fn n_debug_log(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if media_log() {
        let t = vm.to_string(&c.arg(0))?.to_rust_string();
        eprintln!(
            "rustomium: media js: {}",
            t.chars().take(300).collect::<String>()
        );
    }
    Ok(Value::Undefined)
}

/// `N.activation()`: `[isActive, hasBeenActive, autoplayWithSound]`
/// (`navigator.userActivation`, `navigator.getAutoplayPolicy()`).
fn n_activation(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let host = crate::view::host_of(vm);
    let active = host.as_ref().is_some_and(|h| h.has_user_activation());
    let sticky = active || host.as_ref().is_some_and(|h| h.has_sticky_activation());
    let sound = autoplay_allowed(vm, false);
    Ok(Value::Object(vm.new_array(vec![
        Value::Bool(active),
        Value::Bool(sticky),
        Value::Bool(sound),
    ])))
}

/// `N.mseShared(tables?)`: the page's shared media source tables (set by
/// the first realm that asks).
fn n_mse_shared(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    if reg.mse_shared.is_none() && matches!(c.arg(0), Value::Object(_)) {
        reg.mse_shared = Some(c.arg(0));
    }
    Ok(reg.mse_shared.clone().unwrap_or(Value::Undefined))
}

/// `N.mseRegister(url, mediaSource, hook)` / `N.mseRegister(url)` (revoke).
fn n_mse_register(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = vm.to_string(&c.arg(0))?.to_rust_string();
    let (ms, hook) = (c.arg(1), c.arg(2));
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    if matches!(ms, Value::Object(_)) && matches!(hook, Value::Object(_)) {
        // Bounded: a page creating URLs in a loop without revoking them.
        if reg.mse_urls.len() < 1024 {
            reg.mse_urls.insert(url, (ms, hook));
        }
    } else {
        reg.mse_urls.remove(&url);
    }
    Ok(Value::Undefined)
}

/// `N.setSrcObject(el, url | null)`: `srcObject` (then the load runs).
fn n_set_src_object(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let url = match c.arg(1) {
        Value::String(s) => Some(s.to_rust_string()),
        _ => None,
    };
    if let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el) {
        e.src_object = url;
        e.stream = None;
    }
    load(vm, el);
    Ok(Value::Undefined)
}

/// `N.setSrcStream(el, tracksJSON)`: `srcObject` is a `MediaStream` with
/// these tracks (webrtc.js's description); then the load runs.
fn n_set_src_stream(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let json = vm.to_string(&c.arg(1))?.to_rust_string();
    let refs = stream_refs(&json);
    if let Some(e) = env(vm).media.borrow_mut().elements.get_mut(&el) {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Internal: names the stream for the load algorithm only.
        e.src_object = Some(format!("blob:rustomium-media-stream/{n}"));
        e.stream = Some(refs);
    }
    load(vm, el);
    Ok(Value::Undefined)
}

/// `N.streamTracks(el, tracksJSON)`: the `MediaStream` played by `el`
/// gained or lost tracks (or one was enabled, disabled, or named by the
/// transport).
fn n_stream_tracks(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let json = vm.to_string(&c.arg(1))?.to_rust_string();
    let refs = stream_refs(&json);
    let (id, load) = {
        let env = env(vm);
        let mut reg = env.media.borrow_mut();
        let Some(e) = reg.elements.get_mut(&el) else {
            return Ok(Value::Undefined);
        };
        if e.stream.is_none() {
            return Ok(Value::Undefined);
        }
        e.stream = Some(refs.clone());
        (e.id, e.state.load_id())
    };
    if load == 0 {
        return Ok(Value::Undefined);
    }
    let tracks = stream_tracks(vm, &refs);
    if let Some(host) = crate::view::host_of(vm) {
        let params = load_params(vm, el);
        host.media_command(id, MediaCommand::StreamTracks { load, tracks }, params);
    }
    Ok(Value::Undefined)
}

/// `N.rtcShared(tables?)`: webrtc.js's stream tables, shared with
/// media.js (`srcObject = mediaStream`); set by the first prelude that
/// asks.
pub(crate) fn n_rtc_shared(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let mut reg = env.media.borrow_mut();
    if reg.rtc_shared.is_none() && matches!(c.arg(0), Value::Object(_)) {
        reg.rtc_shared = Some(c.arg(0));
    }
    Ok(reg.rtc_shared.clone().unwrap_or(Value::Undefined))
}

/// `N.isTypeSupported(type)`.
fn n_is_type_supported(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let t = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::Bool(rustomium_media::mse::is_type_supported(&t)))
}

/// `N.videoDecoding(type, width, height, framerate)`: `[supported, smooth]`.
fn n_video_decoding(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let t = vm.to_string(&c.arg(0))?.to_rust_string();
    let dim = |v: f64| {
        if v.is_finite() {
            v.clamp(0.0, 1e6) as u32
        } else {
            0
        }
    };
    let w = dim(vm.to_number(&c.arg(1))?);
    let h = dim(vm.to_number(&c.arg(2))?);
    let fps = vm.to_number(&c.arg(3))?;
    let (supported, smooth) = rustomium_media::mse::support::video_decoding(&t, w, h, fps);
    Ok(Value::Object(vm.new_array(vec![
        Value::Bool(supported),
        Value::Bool(smooth),
    ])))
}

/// `N.mseSend(el, kind, ...)`: a media source command for the element's
/// load (see media.js for the kinds). Returns whether it was sent (the
/// media source is attached to `el`).
fn n_mse_send(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_media::protocol::{AppendMode, EndOfStreamError, MAX_APPEND_CHUNK, MseCommand};
    let Some(el) = el_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let (id, load, attached) = {
        let env = env(vm);
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return Ok(Value::Bool(false));
        };
        (e.id, e.state.load_id(), e.media_source.is_some())
    };
    if !attached || load == 0 {
        return Ok(Value::Bool(false));
    }
    let kind = vm.to_number(&c.arg(1))? as u32;
    if media_log() {
        eprintln!("rustomium: media source: command {kind} for load {load}");
    }
    let num = |vm: &mut Vm, i: usize| vm.to_number(&c.arg(i));
    let sb = |vm: &mut Vm| -> JsResult<u32> { Ok(vm.to_number(&c.arg(2))? as u32) };
    let mut cmds = Vec::new();
    match kind {
        0 => cmds.push(MseCommand::AddSourceBuffer {
            id: sb(vm)?,
            mime: vm.to_string(&c.arg(3))?.to_rust_string(),
        }),
        1 => cmds.push(MseCommand::RemoveSourceBuffer { id: sb(vm)? }),
        2 => {
            // (buffer, seq, arrayBuffer, offset, length)
            let id = sb(vm)?;
            let seq = num(vm, 3)? as u64;
            let offset = num(vm, 5)?.max(0.0) as usize;
            let len = num(vm, 6)?.max(0.0) as usize;
            let bytes = {
                let Value::Object(o) = c.arg(4) else {
                    return Ok(Value::Bool(false));
                };
                match &vm.obj_for_kind(o).kind {
                    oxide_js::vm::ObjectKind::ArrayBuffer(b) => b
                        .bytes
                        .get()
                        .and_then(|b| b.get(offset..offset.checked_add(len)?))
                        .map(<[u8]>::to_vec),
                    _ => None,
                }
            };
            let Some(bytes) = bytes else {
                return Ok(Value::Bool(false));
            };
            let chunks: Vec<&[u8]> = if bytes.is_empty() {
                vec![&[]]
            } else {
                bytes.chunks(MAX_APPEND_CHUNK).collect()
            };
            let n = chunks.len();
            for (i, chunk) in chunks.into_iter().enumerate() {
                cmds.push(MseCommand::Append {
                    id,
                    seq,
                    data: chunk.to_vec(),
                    last: i + 1 == n,
                });
            }
        }
        3 => cmds.push(MseCommand::Abort { id: sb(vm)? }),
        4 => cmds.push(MseCommand::Remove {
            id: sb(vm)?,
            seq: num(vm, 3)? as u64,
            start: num(vm, 4)?,
            end: num(vm, 5)?,
        }),
        5 => cmds.push(MseCommand::SetMode {
            id: sb(vm)?,
            mode: if vm.to_string(&c.arg(3))?.to_rust_string() == "sequence" {
                AppendMode::Sequence
            } else {
                AppendMode::Segments
            },
        }),
        6 => cmds.push(MseCommand::SetTimestampOffset {
            id: sb(vm)?,
            offset: num(vm, 3)?,
        }),
        7 => cmds.push(MseCommand::SetAppendWindow {
            id: sb(vm)?,
            start: num(vm, 3)?,
            end: num(vm, 4)?,
        }),
        8 => cmds.push(MseCommand::ChangeType {
            id: sb(vm)?,
            mime: vm.to_string(&c.arg(3))?.to_rust_string(),
        }),
        9 => cmds.push(MseCommand::SetDuration {
            duration: num(vm, 2)?,
            seq: num(vm, 3)? as u64,
        }),
        10 => {
            let e = match c.arg(2) {
                Value::String(s) if s.to_rust_string() == "network" => {
                    Some(EndOfStreamError::Network)
                }
                Value::String(s) if s.to_rust_string() == "decode" => {
                    Some(EndOfStreamError::Decode)
                }
                _ => None,
            };
            cmds.push(MseCommand::EndOfStream(e));
        }
        11 => {
            let range = match c.arg(2) {
                Value::Undefined | Value::Null => None,
                _ => Some((num(vm, 2)?, num(vm, 3)?)),
            };
            cmds.push(MseCommand::LiveSeekable(range));
        }
        _ => return Ok(Value::Bool(false)),
    }
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    let params = load_params(vm, el);
    for cmd in cmds {
        host.media_command(id, MediaCommand::Mse { load, cmd }, params.clone());
    }
    Ok(Value::Bool(true))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("mediaLog", 0, n_media_log),
    ("activation", 0, n_activation),
    ("mseShared", 1, n_mse_shared),
    ("debugLog", 1, n_debug_log),
    ("mseRegister", 3, n_mse_register),
    ("mseSend", 7, n_mse_send),
    ("setSrcObject", 2, n_set_src_object),
    ("setSrcStream", 2, n_set_src_stream),
    ("streamTracks", 2, n_stream_tracks),
    ("rtcShared", 1, n_rtc_shared),
    ("isTypeSupported", 1, n_is_type_supported),
    ("videoDecoding", 4, n_video_decoding),
    ("get", 2, n_get),
    ("watchFrames", 2, n_watch_frames),
    ("presented", 1, n_presented),
    ("ranges", 2, n_ranges),
    ("play", 3, n_play),
    ("pause", 1, n_pause),
    ("load", 1, n_load),
    ("seek", 2, n_seek),
    ("setVolume", 2, n_set_volume),
    ("setMuted", 2, n_set_muted),
    ("setRate", 2, n_set_rate),
    ("setDefaultRate", 2, n_set_default_rate),
    ("setPitch", 2, n_set_pitch),
    ("canPlayType", 1, n_can_play_type),
    ("setFullscreenToggle", 1, n_set_fullscreen_toggle),
    ("allowed", 2, crate::csp::n_allowed),
    ("setTrackHook", 1, n_set_track_hook),
    ("tracksActive", 1, n_tracks_active),
    ("trackChildren", 1, n_track_children),
    ("parseVtt", 1, n_parse_vtt),
    ("marches", 4, n_marches),
    ("captions", 2, n_captions),
    ("plainCueText", 1, n_plain_cue_text),
];

/// Runs [`MEDIA_PRELUDE`] in the current realm.
pub(crate) fn install_media_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:media", MEDIA_PRELUDE, NATIVES);
}
