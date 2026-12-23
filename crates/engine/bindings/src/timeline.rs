//! The performance timeline: `PerformanceObserver`, User Timing,
//! Navigation and Resource Timing, and the entries the engine measures
//! (the script side is [`PERFORMANCE_PRELUDE`]).
//!
//! - **Paint Timing, Largest Contentful Paint, Layout Instability.**
//!   After each rendered frame the embedder calls [`update_rendering`],
//!   which asks the view host what the frame painted
//!   ([`ViewHost::painted`]): the first frame that paints anything gives
//!   `first-paint`, the first with contentful content (text, a loaded
//!   image, a canvas, an SVG) `first-contentful-paint`; new image and
//!   text candidates larger than the largest so far give
//!   `largest-contentful-paint` entries, until the first input; elements
//!   whose layout position moved by 3 px or more between two frames give
//!   a `layout-shift` entry (impact fraction × distance fraction, with up
//!   to five sources). Times are the frame's time.
//! - **Long tasks.** The event loop times its tasks ([`task_ran`]): one
//!   of 50 ms or more is a `longtask` of the windows.
//! - **Event timing.** Trusted input events (see [`EVENT_TYPES`]) are
//!   timed while they are dispatched (`event_dispatched`); their
//!   duration ends at the next frame, when the entries (and
//!   `first-input`) are queued.
//!
//! Specs: <https://w3c.github.io/performance-timeline/>,
//! <https://w3c.github.io/paint-timing/>,
//! <https://w3c.github.io/largest-contentful-paint/>,
//! <https://wicg.github.io/layout-instability/>,
//! <https://w3c.github.io/longtasks/>, <https://w3c.github.io/event-timing/>.
//!
//! [`ViewHost::painted`]: crate::view::ViewHost::painted

use std::collections::{HashMap, HashSet};

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_dom::{NodeId, NodeMap};

use crate::state::{Env, env};
use crate::view::{PaintedContentKind, RectF};

/// The script-facing implementation, in JavaScript.
pub const PERFORMANCE_PRELUDE: &str = include_str!("performance.js");

/// The input events Event Timing measures.
pub const EVENT_TYPES: &[&str] = &[
    "auxclick",
    "beforeinput",
    "click",
    "compositionend",
    "compositionstart",
    "compositionupdate",
    "contextmenu",
    "dblclick",
    "dragend",
    "dragenter",
    "dragleave",
    "dragover",
    "dragstart",
    "drop",
    "gotpointercapture",
    "input",
    "keydown",
    "keypress",
    "keyup",
    "lostpointercapture",
    "mousedown",
    "mouseenter",
    "mouseleave",
    "mouseout",
    "mouseover",
    "mouseup",
    "pointercancel",
    "pointerdown",
    "pointerenter",
    "pointerleave",
    "pointerout",
    "pointerover",
    "pointerup",
    "touchcancel",
    "touchend",
    "touchstart",
];

/// A task of at least this many ms is a long task.
const LONG_TASK_MS: f64 = 50.0;
/// A layout shift within this many ms of an input "had recent input".
const RECENT_INPUT_MS: f64 = 500.0;
/// The lowest `durationThreshold` of Event Timing (ms): shorter event
/// entries are observed by nobody.
const MIN_EVENT_DURATION: f64 = 16.0;
/// The most elements whose rectangles go into an exact impact region.
const MAX_REGION_RECTS: usize = 1000;

/// An event being timed (see [`event_dispatched`]).
#[derive(Debug, Clone)]
struct PendingEvent {
    type_: String,
    target: NodeId,
    start: f64,
    processing_start: f64,
    processing_end: f64,
    cancelable: bool,
    interaction_id: u64,
    first_input: bool,
    /// The frame that ended its duration (realm time), once one did.
    end: Option<f64>,
}

/// The timeline state of one window.
#[derive(Debug, Default)]
struct WindowTimeline {
    realm: Option<RealmId>,
    document: Option<NodeId>,
    key: u64,
    first_paint: bool,
    first_contentful_paint: bool,
    /// LCP: the size of the largest candidate so far.
    lcp_size: f64,
    /// LCP stopped (an input came).
    lcp_done: bool,
    /// LCP: the content already painted (element, background image URL).
    lcp_seen: HashSet<(NodeId, Option<String>)>,
    /// The elements' layout positions and unclipped rectangles in the
    /// last frame.
    boxes: NodeMap<crate::view::PaintedBox>,
    /// The viewport of the last frame (document coordinates).
    viewport: RectF,
    /// Whether `boxes` holds a frame.
    measured: bool,
    /// The last input (realm time; `None`: none yet).
    last_input: Option<f64>,
    /// Events dispatched since the last frame.
    events: Vec<PendingEvent>,
    /// Event counts to deliver (type, events, new interactions).
    counts: Vec<(String, u32, u32)>,
    /// A first input was seen.
    first_input: bool,
    /// The last interaction id given out.
    interaction: u64,
    /// A `pointerdown` waiting for its `pointerup` (which decides its
    /// interaction; the pointer id is not known here: one per window).
    held_pointerdown: Option<PendingEvent>,
    /// The interaction of the last pointer press (0: none).
    pointer_interaction: u64,
    /// The interaction of the last `keydown`.
    last_key_interaction: u64,
    /// The interaction of each pressed key (by `key`).
    key_interactions: HashMap<String, u64>,
}

/// The timeline state of a page (see [`crate::state::LoopState`]).
#[derive(Debug, Default)]
pub struct TimelineState {
    windows: Vec<WindowTimeline>,
    /// A task is being timed (see [`begin_task`]).
    timing: bool,
    /// The number of canvases with a context when the timeline last ran
    /// (a new one may be the first contentful paint).
    canvases: usize,
}

impl TimelineState {
    fn window(&mut self, realm: RealmId) -> &mut WindowTimeline {
        if let Some(i) = self.windows.iter().position(|w| w.realm == Some(realm)) {
            return &mut self.windows[i];
        }
        self.windows.push(WindowTimeline {
            realm: Some(realm),
            ..Default::default()
        });
        self.windows.last_mut().expect("just pushed")
    }
}

/// The realm time (ms since its time origin) of the shared clock time `t`.
fn realm_time(env: &Env, realm: RealmId, t: f64) -> f64 {
    let origin = env
        .state
        .borrow()
        .time_origins
        .get(&realm)
        .copied()
        .unwrap_or(0.0);
    t - origin
}

fn area(r: &RectF) -> f64 {
    if r.width <= 0.0 || r.height <= 0.0 {
        0.0
    } else {
        r.width * r.height
    }
}

fn intersect(a: &RectF, b: &RectF) -> RectF {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    RectF {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0.0),
        height: (y1 - y0).max(0.0),
    }
}

fn union(a: &RectF, b: &RectF) -> RectF {
    if area(a) == 0.0 {
        return *b;
    }
    if area(b) == 0.0 {
        return *a;
    }
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.width).max(b.x + b.width);
    let y1 = (a.y + a.height).max(b.y + b.height);
    RectF {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    }
}

/// The area of the union of `rects` (exact up to [`MAX_REGION_RECTS`]
/// rectangles, their bounding box beyond).
fn region_area(rects: &[RectF]) -> f64 {
    let rects: Vec<&RectF> = rects.iter().filter(|r| area(r) > 0.0).collect();
    if rects.len() > MAX_REGION_RECTS {
        let b = rects.iter().fold(RectF::default(), |acc, r| union(&acc, r));
        return area(&b);
    }
    let mut xs: Vec<f64> = rects.iter().flat_map(|r| [r.x, r.x + r.width]).collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    let mut total = 0.0;
    for w in xs.windows(2) {
        let (x0, x1) = (w[0], w[1]);
        let mut spans: Vec<(f64, f64)> = rects
            .iter()
            .filter(|r| r.x <= x0 && r.x + r.width >= x1)
            .map(|r| (r.y, r.y + r.height))
            .collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut covered = 0.0;
        let mut cur: Option<(f64, f64)> = None;
        for (a, b) in spans {
            match cur {
                Some((c0, c1)) if a <= c1 => cur = Some((c0, c1.max(b))),
                Some((c0, c1)) => {
                    covered += c1 - c0;
                    cur = Some((a, b));
                }
                None => cur = Some((a, b)),
            }
        }
        if let Some((c0, c1)) = cur {
            covered += c1 - c0;
        }
        total += covered * (x1 - x0);
    }
    total
}

/// A node of an entry, for the script side: its id as a number, which
/// `N.node()` turns into the node while it lives (a wrapper made here
/// would keep the node, and the detached tree it may end up in, alive as
/// long as the entry is buffered). Ids that do not fit in a number go as
/// the wrapper.
fn node_ref(vm: &mut Vm, node: NodeId) -> Value {
    let bits = node.to_bits();
    if bits < (1 << 53) {
        Value::Number(bits as f64)
    } else {
        crate::wrap(vm, node)
    }
}

/// `N.node(ref, connected)`: the node of a [`node_ref`] number, if it
/// still lives (and, with `connected`, is connected); else `null`.
fn n_node(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Number(n) = c.arg(0) else {
        return Ok(Value::Null);
    };
    if !(0.0..9_007_199_254_740_992.0).contains(&n) || n.fract() != 0.0 {
        return Ok(Value::Null);
    }
    let node = NodeId::from_bits(n as u64);
    let connected = matches!(c.arg(1), Value::Bool(true));
    let env = env(vm);
    let alive = {
        let dom = env.dom.borrow();
        dom.contains(node) && (!connected || dom.is_connected(node))
    };
    Ok(if alive {
        crate::wrap(vm, node)
    } else {
        Value::Null
    })
}

fn rect_value(vm: &mut Vm, r: &RectF) -> Value {
    let v = vec![
        Value::Number(r.x),
        Value::Number(r.y),
        Value::Number(r.width),
        Value::Number(r.height),
    ];
    Value::Object(vm.new_array(v))
}

/// Whether the timeline wants a rendering opportunity even if nothing
/// else needs one: a window has not had its first contentful paint and
/// the DOM changed, or input events wait for the frame that ends them.
pub fn timeline_due(env: &Env) -> bool {
    let st = env.state.borrow();
    let version = env.dom.borrow().version();
    let waiting = |w: &WindowTimeline| w.document.is_some() && !w.first_contentful_paint;
    st.timeline.windows.iter().any(|w| {
        !w.events.is_empty()
            || !w.counts.is_empty()
            || w.held_pointerdown.as_ref().is_some_and(|d| d.end.is_none())
            || (waiting(w) && st.timeline_version != version)
    }) || (st.timeline.windows.iter().any(waiting)
        && crate::canvas::canvas_count(env) != st.timeline.canvases)
        || (st.timeline_version != version
            && env
                .windows
                .borrow()
                .iter()
                .any(|w| !st.timeline.windows.iter().any(|t| t.realm == Some(w.realm))))
}

/// "Update the rendering", after a frame was painted: queues the paint
/// timing, largest contentful paint, layout shift and event timing entries
/// of every window for that frame (see the module docs).
pub fn update_rendering(vm: &mut Vm) -> JsResult<()> {
    let env = env(vm);
    let host = crate::view::host(vm);
    let version = env.dom.borrow().version();
    let windows: Vec<(RealmId, Option<NodeId>, bool)> = env
        .windows
        .borrow()
        .iter()
        .map(|w| {
            (
                w.realm,
                w.document.get(),
                w.remote.get() != 0 || w.fallback.get(),
            )
        })
        .collect();
    {
        let canvases = crate::canvas::canvas_count(&env);
        let mut st = env.state.borrow_mut();
        st.timeline_version = version;
        st.timeline.canvases = canvases;
        // Windows that went away.
        st.timeline
            .windows
            .retain(|t| windows.iter().any(|w| Some(w.0) == t.realm));
    }
    let clock = crate::dom::events::clock(vm);
    for (realm, document, remote) in windows {
        // Every window is known from now on, also those that have no
        // timeline (`timeline_due` waits for new windows only).
        env.state.borrow_mut().timeline.window(realm);
        if remote {
            continue;
        }
        let Some(document) = document else { continue };
        if crate::frames::realm_hook(vm, realm, "timeline").is_none() {
            continue;
        }
        let now = realm_time(&env, realm, clock);
        let mut batch: Vec<Value> = Vec::new();
        {
            let (key, content) = {
                let mut st = env.state.borrow_mut();
                let w = st.timeline.window(realm);
                if w.document.is_some_and(|d| d != document) {
                    // A new document in this window.
                    *w = WindowTimeline {
                        realm: Some(realm),
                        document: Some(document),
                        ..Default::default()
                    };
                }
                w.document = Some(document);
                // What shows is not looked at once the paint entries are
                // out (a scroll then takes no scan of the page).
                let content = !(w.first_paint && w.first_contentful_paint && w.lcp_done);
                // (Until something contentful is painted, every frame is
                // looked at in full: a `<canvas>` counts from when it has a
                // context.)
                let key = if w.measured && w.first_contentful_paint {
                    w.key
                } else {
                    0
                };
                (key, content)
            };
            let painted = host.as_ref().and_then(|h| {
                let dom = env.dom.borrow();
                if !dom.contains(document) {
                    return None;
                }
                h.painted(&dom, document, key, content)
            });
            if let Some(frame) = painted {
                if frame.unchanged {
                    let mut st = env.state.borrow_mut();
                    st.timeline.window(realm).viewport = frame.viewport;
                } else {
                    frame_entries(vm, &env, realm, now, &frame, &mut batch);
                }
            }
        }
        event_entries(vm, &env, realm, now, &mut batch);
        if batch.is_empty() {
            continue;
        }
        deliver(vm, realm, batch)?;
    }
    // Events of windows without a timeline (no documents, other
    // processes) are dropped.
    for t in &mut env.state.borrow_mut().timeline.windows {
        t.events.clear();
        t.counts.clear();
    }
    Ok(())
}

/// Calls the `timeline` hook of `realm` with `batch`.
fn deliver(vm: &mut Vm, realm: RealmId, batch: Vec<Value>) -> JsResult<()> {
    let Some(f) = crate::frames::realm_hook(vm, realm, "timeline") else {
        return Ok(());
    };
    let list = Value::Object(vm.new_array(batch));
    vm.root(&list);
    let saved = vm.realm;
    vm.realm = realm;
    let r = vm.call(&f, Value::Undefined, &[list]);
    vm.realm = saved;
    match r {
        Ok(_) => Ok(()),
        Err(oxide_js::vm::Throw::Halt(h)) => Err(oxide_js::vm::Throw::Halt(h)),
        Err(t) => crate::dom::events::report_exception(vm, t),
    }
}

fn list(vm: &mut Vm, items: Vec<Value>) -> Value {
    Value::Object(vm.new_array(items))
}

/// A layout shift source: the element, its rects before and after
/// (viewport coordinates).
type ShiftSource = (NodeId, RectF, RectF);

/// The paint, LCP and layout shift entries of a new frame.
fn frame_entries(
    vm: &mut Vm,
    env: &Env,
    realm: RealmId,
    now: f64,
    frame: &crate::view::PaintedFrame,
    batch: &mut Vec<Value>,
) {
    let (first_paint, fcp, lcp_done, lcp_size, measured, last_input) = {
        let mut st = env.state.borrow_mut();
        let w = st.timeline.window(realm);
        w.key = frame.key;
        (
            w.first_paint,
            w.first_contentful_paint,
            w.lcp_done,
            w.lcp_size,
            w.measured,
            w.last_input,
        )
    };
    // Paint timing. A `<canvas>` with a context is contentful.
    let canvases = || {
        let mut c = crate::canvas::canvas_nodes(env);
        c.extend(
            crate::webgl::webgl_canvases(env)
                .into_iter()
                .map(|(n, _)| n),
        );
        c
    };
    let contentful = frame
        .content
        .iter()
        .any(|c| c.kind != PaintedContentKind::Decoration)
        || (!fcp && {
            let list = canvases();
            frame.content.iter().any(|c| list.contains(&c.node))
        });
    let paints = !frame.content.is_empty();
    if !first_paint && (paints || contentful) {
        batch.push(list(
            vm,
            vec![
                Value::str("paint"),
                Value::str("first-paint"),
                Value::Number(now),
            ],
        ));
    }
    if !fcp && contentful {
        batch.push(list(
            vm,
            vec![
                Value::str("paint"),
                Value::str("first-contentful-paint"),
                Value::Number(now),
            ],
        ));
    }
    // Largest contentful paint.
    let mut lcp: Option<(f64, NodeId, Option<String>, bool)> = None;
    let mut seen: HashSet<(NodeId, Option<String>)> = HashSet::new();
    if !lcp_done {
        let dom = env.dom.borrow();
        let st = env.state.borrow();
        let w = st.timeline.windows.iter().find(|w| w.realm == Some(realm));
        let already = |k: &(NodeId, Option<String>)| w.is_some_and(|w| w.lcp_seen.contains(k));
        // Text: the union of an element's visible text.
        // (In paint order; `text_at` indexes it by element.)
        let mut text: Vec<(NodeId, RectF)> = Vec::new();
        let mut text_at: NodeMap<usize> = NodeMap::default();
        for c in &frame.content {
            match c.kind {
                // (Text of an element already painted is no candidate.)
                PaintedContentKind::Text if already(&(c.node, None)) => {}
                PaintedContentKind::Text => match text_at.get(&c.node) {
                    Some(&i) => text[i].1 = union(&text[i].1, &c.visible),
                    None => {
                        text_at.insert(c.node, text.len());
                        text.push((c.node, c.visible));
                    }
                },
                PaintedContentKind::Image => {
                    // Background images of the root and the body paint
                    // the page's background, not content.
                    if c.url.is_some()
                        && dom
                            .element(c.node)
                            .is_some_and(|e| e.is_html("html") || e.is_html("body"))
                    {
                        continue;
                    }
                    let key = (c.node, c.url.clone());
                    if already(&key) || seen.contains(&key) {
                        continue;
                    }
                    let visible = area(&c.visible);
                    let shown = area(&c.rect);
                    // An image that fills the whole viewport is treated as
                    // a background (as in current engines), not content.
                    let vp = &frame.viewport;
                    if visible > 0.0 && visible >= vp.width * vp.height - 0.5 {
                        seen.insert(key.clone());
                        continue;
                    }
                    let mut size = visible;
                    if let Some((nw, nh)) = c.natural
                        && shown > 0.0
                    {
                        // Upscaled images count with their natural size.
                        size = size.min(visible * (nw * nh) / shown);
                    }
                    // Not painted while out of the viewport: considered
                    // again once it shows.
                    if visible > 0.0 {
                        seen.insert(key.clone());
                    }
                    if size > 0.0 && lcp.as_ref().is_none_or(|l| size > l.0) {
                        lcp = Some((size, c.node, c.url.clone(), true));
                    }
                }
                PaintedContentKind::Contentful | PaintedContentKind::Decoration => {}
            }
        }
        for (node, r) in text {
            let key = (node, None);
            if already(&key) || seen.contains(&key) {
                continue;
            }
            let size = area(&r);
            if size > 0.0 {
                seen.insert(key);
            }
            if size > 0.0 && lcp.as_ref().is_none_or(|l| size > l.0) {
                lcp = Some((size, node, None, false));
            }
        }
    }
    let lcp = lcp.filter(|l| l.0 > lcp_size);
    // Layout shifts (https://wicg.github.io/layout-instability/): elements
    // whose layout position and visual position both moved by 3 px or
    // more (a transform or a scroll that counters a move is no shift, nor
    // a transform change alone), visible before or after.
    let mut shift: Option<(f64, Vec<ShiftSource>)> = None;
    if measured {
        let st = env.state.borrow();
        if let Some(w) = st.timeline.windows.iter().find(|w| w.realm == Some(realm)) {
            let moved = |a: &RectF, b: &RectF| (b.x - a.x).abs() >= 3.0 || (b.y - a.y).abs() >= 3.0;
            let mut unstable: Vec<(NodeId, RectF, RectF, f64)> = Vec::new();
            for b in &frame.boxes {
                let Some(old) = w.boxes.get(&b.node) else {
                    continue;
                };
                if !moved(&old.layout, &b.layout) || !moved(&old.visual, &b.visual) {
                    continue;
                }
                let was = intersect(&old.visible, &w.viewport);
                let is = intersect(&b.visible, &frame.viewport);
                if area(&was) == 0.0 && area(&is) == 0.0 {
                    continue;
                }
                let dx = b.visual.x - old.visual.x;
                let dy = b.visual.y - old.visual.y;
                unstable.push((b.node, was, is, dx.abs().max(dy.abs())));
            }
            if !unstable.is_empty() {
                let vw = frame.viewport.width;
                let vh = frame.viewport.height;
                let rects: Vec<RectF> = unstable
                    .iter()
                    .flat_map(|(_, a, b, _)| [*a, *b])
                    .map(|r| intersect(&r, &frame.viewport))
                    .collect();
                let impact = region_area(&rects) / (vw * vh).max(1.0);
                // The move distance counts within the viewport.
                let distance = unstable
                    .iter()
                    .map(|u| u.3)
                    .fold(0.0, f64::max)
                    .min(vw.max(vh))
                    / vw.max(vh).max(1.0);
                let score = impact * distance;
                if score > 0.0 {
                    // Sources: largest impact first, without those whose
                    // rectangles another source encloses, at most five.
                    let mut all: Vec<(NodeId, RectF, RectF, f64)> = unstable
                        .iter()
                        .map(|(n, a, b, _)| (*n, *a, *b, area(a) + area(b)))
                        .collect();
                    all.sort_by(|a, b| b.3.total_cmp(&a.3));
                    let encloses = |o: &RectF, r: &RectF| {
                        area(r) == 0.0
                            || (o.x <= r.x
                                && o.y <= r.y
                                && o.x + o.width >= r.x + r.width
                                && o.y + o.height >= r.y + r.height)
                    };
                    let mut sources: Vec<(NodeId, RectF, RectF, f64)> = Vec::new();
                    for s in all {
                        if sources
                            .iter()
                            .any(|o| encloses(&o.1, &s.1) && encloses(&o.2, &s.2))
                        {
                            continue;
                        }
                        sources.push(s);
                        if sources.len() == 5 {
                            break;
                        }
                    }
                    // Rectangles in viewport coordinates.
                    let to_viewport = |r: &RectF| RectF {
                        x: r.x - frame.viewport.x,
                        y: r.y - frame.viewport.y,
                        ..*r
                    };
                    shift = Some((
                        score,
                        sources
                            .into_iter()
                            .map(|(n, a, b, _)| (n, to_viewport(&a), to_viewport(&b)))
                            .collect(),
                    ));
                }
            }
        }
    }
    // Store this frame.
    {
        let mut st = env.state.borrow_mut();
        let w = st.timeline.window(realm);
        w.first_paint |= paints || contentful;
        w.first_contentful_paint |= contentful;
        if w.lcp_done {
            // (Not needed any more.)
            w.lcp_seen = HashSet::new();
        } else {
            w.lcp_seen.extend(seen);
        }
        if let Some(l) = &lcp {
            w.lcp_size = l.0;
        }
        if frame.partial {
            for n in &frame.gone {
                w.boxes.remove(n);
            }
        } else {
            w.boxes.clear();
        }
        w.boxes.extend(frame.boxes.iter().map(|b| (b.node, *b)));
        w.viewport = frame.viewport;
        w.measured = true;
    }
    if let Some((size, node, url, image)) = lcp {
        let element = node_ref(vm, node);
        batch.push(list(
            vm,
            vec![
                Value::str("lcp"),
                Value::Number(now),
                Value::Number(0.0),
                Value::Number(size.round()),
                Value::Bool(image),
                url.map_or(Value::Null, |u| Value::str(&u)),
                element,
            ],
        ));
    }
    if let Some((score, sources)) = shift {
        let recent = last_input.is_some_and(|t| now - t <= RECENT_INPUT_MS);
        let mut src = Vec::new();
        for (n, a, b) in sources {
            let node = node_ref(vm, n);
            let a = rect_value(vm, &a);
            let b = rect_value(vm, &b);
            src.push(list(vm, vec![node, a, b]));
        }
        let src = list(vm, src);
        batch.push(list(
            vm,
            vec![
                Value::str("layout-shift"),
                Value::Number(now),
                Value::Number(score),
                Value::Bool(recent),
                Value::Number(last_input.unwrap_or(0.0)),
                src,
            ],
        ));
    }
}

/// The event timing entries of the events dispatched since the last
/// frame, which ends their duration (`now`).
fn event_entries(vm: &mut Vm, env: &Env, realm: RealmId, now: f64, batch: &mut Vec<Value>) {
    let (events, counts) = {
        let mut st = env.state.borrow_mut();
        let w = st.timeline.window(realm);
        if let Some(down) = &mut w.held_pointerdown {
            down.end.get_or_insert(now);
        }
        (std::mem::take(&mut w.events), std::mem::take(&mut w.counts))
    };
    for (type_, events, interactions) in counts {
        batch.push(list(
            vm,
            vec![
                Value::str("count"),
                Value::str(&type_),
                Value::Number(f64::from(interactions)),
                Value::Number(f64::from(events)),
            ],
        ));
    }
    for e in events {
        // Durations are rounded to 8 ms (and end no earlier than the
        // processing did).
        let end = e.end.unwrap_or(now).max(e.processing_end);
        let duration = ((end - e.start) / 8.0).round() * 8.0;
        // An entry shorter than the lowest duration threshold is seen by
        // no observer, and the buffer keeps only longer ones (104 ms and
        // more): only a first input goes on (its `first-input` entry).
        // Script that clicks a hundred checkboxes dispatches a hundred
        // trusted `input` events.
        if duration < MIN_EVENT_DURATION && !e.first_input {
            continue;
        }
        let target = if env.dom.borrow().contains(e.target) {
            node_ref(vm, e.target)
        } else {
            Value::Null
        };
        batch.push(list(
            vm,
            vec![
                Value::str("event"),
                Value::str(&e.type_),
                Value::Number(e.start),
                Value::Number(duration),
                Value::Number(e.processing_start),
                Value::Number(e.processing_end),
                Value::Bool(e.cancelable),
                target,
                Value::Number(e.interaction_id as f64),
                Value::Bool(e.first_input),
            ],
        ));
    }
}

/// A trusted event of one of the [`EVENT_TYPES`] was dispatched at
/// `target` (a node), from `processing_start` to `processing_end` (realm
/// times; `start` is its time stamp).
#[allow(clippy::too_many_arguments)]
pub(crate) fn event_dispatched(
    vm: &Vm,
    target: NodeId,
    type_: &str,
    key: Option<String>,
    start: f64,
    processing_start: f64,
    processing_end: f64,
    cancelable: bool,
) {
    let env = env(vm);
    let document = env.dom.borrow().node_document(target);
    let Some(w) = crate::frames::window_for_document(&env, document) else {
        return;
    };
    let mut st = env.state.borrow_mut();
    let t = st.timeline.window(w.realm);
    // Interactions (https://w3c.github.io/event-timing/#sec-increasing-interaction-count).
    let mut interaction_id = 0;
    let mut new_interactions = 0;
    match type_ {
        "keydown" => {
            t.interaction += 7;
            interaction_id = t.interaction;
            new_interactions = 1;
            if let Some(k) = key {
                t.key_interactions.insert(k, interaction_id);
            }
        }
        "keyup" => {
            if let Some(id) = key.and_then(|k| t.key_interactions.remove(&k)) {
                interaction_id = id;
            }
        }
        "keypress" | "input" | "beforeinput" | "compositionstart" | "compositionupdate"
        | "compositionend" => {
            if let Some(id) = t.key_interactions.values().max() {
                interaction_id = *id;
            }
        }
        "pointerdown" => {
            // Its interaction is decided by the pointerup: the entry waits
            // for it (an earlier one that got none has no interaction).
            if let Some(old) = t.held_pointerdown.take() {
                t.events.push(old);
            }
            t.pointer_interaction = 0;
        }
        "pointerup" => {
            if let Some(mut down) = t.held_pointerdown.take() {
                t.interaction += 7;
                interaction_id = t.interaction;
                new_interactions = 1;
                t.pointer_interaction = interaction_id;
                down.interaction_id = interaction_id;
                if !t.first_input {
                    t.first_input = true;
                    down.first_input = true;
                }
                t.events.push(down);
            }
        }
        "pointercancel" => {
            if let Some(old) = t.held_pointerdown.take() {
                t.events.push(old);
            }
        }
        "click" | "contextmenu" | "auxclick" => {
            interaction_id = t.pointer_interaction;
            if interaction_id == 0 && type_ == "click" {
                // A click without a pointer: the keyboard's (Enter on a
                // link, space on a button), or one of its own.
                interaction_id = t.key_interactions.values().max().copied().unwrap_or(0);
                if interaction_id == 0 {
                    interaction_id = t.last_key_interaction;
                }
                if interaction_id == 0 {
                    t.interaction += 7;
                    interaction_id = t.interaction;
                    new_interactions = 1;
                }
            }
        }
        _ => {}
    }
    if type_ == "keydown" {
        t.last_key_interaction = interaction_id;
    }
    let first_input = !t.first_input && matches!(type_, "keydown" | "mousedown" | "click");
    if first_input {
        t.first_input = true;
    }
    if matches!(
        type_,
        "keydown" | "mousedown" | "pointerdown" | "pointerup" | "click"
    ) {
        t.last_input = Some(processing_start);
        t.lcp_done = true;
    }
    let event = PendingEvent {
        type_: type_.to_string(),
        target,
        start,
        processing_start,
        processing_end,
        cancelable,
        interaction_id,
        first_input,
        end: None,
    };
    match t.counts.iter_mut().find(|c| c.0 == type_) {
        Some(c) => {
            c.1 += 1;
            c.2 += new_interactions;
        }
        None => t.counts.push((type_.to_string(), 1, new_interactions)),
    }
    if type_ == "pointerdown" {
        t.held_pointerdown = Some(event);
        return;
    }
    t.events.push(event);
}

/// Starts timing a task for long tasks: its start on the shared clock,
/// or `None` if a task around it is being timed already. End it with
/// [`end_task`].
pub fn begin_task(vm: &Vm) -> Option<f64> {
    let env = env(vm);
    if std::mem::replace(&mut env.state.borrow_mut().timeline.timing, true) {
        return None;
    }
    Some(crate::dom::events::clock(vm))
}

/// Ends the task [`begin_task`] started (`None`: nothing to do); one
/// that `ran` is reported (see [`task_ran`]).
pub fn end_task(vm: &mut Vm, start: Option<f64>, ran: bool) -> JsResult<()> {
    let Some(start) = start else { return Ok(()) };
    env(vm).state.borrow_mut().timeline.timing = false;
    if !ran {
        return Ok(());
    }
    let end = crate::dom::events::clock(vm);
    task_ran(vm, start, end)
}

/// The event loop ran a task from `start` to `end` (shared clock): a task
/// of `LONG_TASK_MS` or more is a long task of every window of the page
/// that is still alive (attributed to the top-level window as `self`, to
/// the others as an ancestor's work).
pub fn task_ran(vm: &mut Vm, start: f64, end: f64) -> JsResult<()> {
    if end - start < LONG_TASK_MS {
        return Ok(());
    }
    let env = env(vm);
    let windows: Vec<(RealmId, bool, bool)> = {
        let list = env.windows.borrow();
        let top_origin = list.first().map(|w| w.origin.borrow().clone());
        list.iter()
            .enumerate()
            .map(|(i, w)| {
                (
                    w.realm,
                    i == 0,
                    top_origin.as_deref() == Some(w.origin.borrow().as_str()),
                )
            })
            .collect()
    };
    for (realm, top, same_origin) in windows {
        if crate::frames::realm_hook(vm, realm, "timeline").is_none() {
            continue;
        }
        let s = realm_time(&env, realm, start);
        let name = if top {
            "self"
        } else if same_origin {
            "same-origin-ancestor"
        } else {
            "cross-origin-ancestor"
        };
        let entry = vec![
            Value::str("longtask"),
            Value::Number(s),
            Value::Number((end - start).round()),
            Value::str(name),
            Value::str("window"),
            Value::str(""),
            Value::str(""),
            Value::str(""),
        ];
        let entry = list(vm, entry);
        deliver(vm, realm, vec![entry])?;
    }
    Ok(())
}

/// `N.input()`: a trusted input that ends largest contentful paint
/// (`wheel`, scrolling keys) in the current realm.
fn n_input(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let now = crate::dom::events::now(vm);
    let mut st = env.state.borrow_mut();
    let w = st.timeline.window(vm.realm);
    w.lcp_done = true;
    w.last_input = Some(now);
    Ok(Value::Undefined)
}

/// Notes that the resource of `element` is requested now (its resource
/// timing entry starts here).
pub fn load_started(env: &crate::state::Env, element: rustomium_dom::NodeId) {
    let now = crate::dom::events::env_clock(env);
    let mut st = env.state.borrow_mut();
    // (Of elements that are gone before their resource arrives.)
    if st.load_starts.len() >= 4096 {
        let dom = env.dom.borrow();
        st.load_starts.retain(|&n, _| dom.contains(n));
    }
    st.load_starts.insert(element, now);
}

/// `N.loadStart(element)`: when its resource was requested, on the clock of
/// `performance.now()` (`undefined`: not noted); forgets it.
fn n_load_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::view::node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    let origin = st.time_origins.get(&vm.realm).copied().unwrap_or(0.0);
    Ok(match st.load_starts.remove(&node) {
        Some(t) => Value::Number((((t - origin) * 10.0).floor() / 10.0).max(0.0)),
        None => Value::Undefined,
    })
}

fn n_is_window(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(true))
}

fn n_is_worker(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(false))
}

const WINDOW_NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("queueTask", 1, crate::storage::n_queue_task),
    ("stepMark", 1, crate::compat::n_step_mark),
    ("isWindow", 0, n_is_window),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("input", 0, n_input),
    ("node", 2, n_node),
    ("loadStart", 1, n_load_start),
];

const WORKER_NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("queueTask", 1, crate::storage::n_queue_task),
    ("stepMark", 1, crate::compat::n_step_mark),
    ("isWindow", 0, n_is_worker),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("input", 0, n_input),
];

/// Runs [`PERFORMANCE_PRELUDE`] in the current realm (a window's, or a
/// worker's when `worker`).
pub(crate) fn install_performance_prelude(vm: &mut Vm, worker: bool) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:performance",
        PERFORMANCE_PRELUDE,
        if worker {
            WORKER_NATIVES
        } else {
            WINDOW_NATIVES
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> RectF {
        RectF {
            x,
            y,
            width: w,
            height: h,
        }
    }

    #[test]
    fn region_area_counts_overlaps_once() {
        assert_eq!(region_area(&[r(0.0, 0.0, 10.0, 10.0)]), 100.0);
        assert_eq!(
            region_area(&[r(0.0, 0.0, 10.0, 10.0), r(5.0, 0.0, 10.0, 10.0)]),
            150.0
        );
        assert_eq!(
            region_area(&[r(0.0, 0.0, 10.0, 10.0), r(20.0, 20.0, 10.0, 10.0)]),
            200.0
        );
        assert_eq!(region_area(&[r(0.0, 0.0, 0.0, 10.0)]), 0.0);
    }
}
