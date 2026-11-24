//! `HTMLMediaElement` for `<audio>`, `<video>` (audio only until M2) and
//! `new Audio()` (docs/design-media.md, milestone M1).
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
//! Elements stay alive while they may play (HTML: a media element that is
//! potentially playing is not garbage-collected); a collected one's
//! player is destroyed. Autoplay (D13): allowed when muted, after a user
//! gesture on the page, or for sites the user allowed
//! ([`crate::ViewHost::autoplay_allowed`]); otherwise `play()` rejects with
//! `NotAllowedError`.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_media::client::LoadParams;
use rustomium_media::element::{Action, Attributes, Candidate, Candidates, MediaElement};
use rustomium_media::protocol::{CorsMode, Preload};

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
}

struct Entry {
    id: u64,
    state: MediaElement,
    connected: bool,
    /// The `<source>` children of the last candidate list.
    sources: Vec<NodeId>,
    /// `<source>` children last seen (to notice new ones).
    sources_seen: usize,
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
    /// The native function the queued tasks run.
    runner: Option<Value>,
}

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
    let connected = dom.is_connected(el);
    reg.elements.insert(
        el,
        Entry {
            id,
            state,
            connected,
            sources: Vec::new(),
            sources_seen: 0,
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
    });
}

/// Copies the element's state into the DOM for its controls
/// (`<audio controls>` is painted by the engine).
fn sync_ui(vm: &mut Vm, el: NodeId) {
    let env = env(vm);
    let t = env.state.borrow().now;
    let ui = {
        let reg = env.media.borrow();
        let Some(e) = reg.elements.get(&el) else {
            return;
        };
        let s = &e.state;
        let now = s.current_time(t);
        let buffered_end = s
            .buffered()
            .into_iter()
            .find(|r| r.0 <= now + 0.01 && now <= r.1 + 0.01)
            .map_or(0.0, |r| r.1);
        rustomium_dom::forms::MediaUi {
            paused: s.paused(),
            current_time: now,
            duration: s.duration(),
            volume: s.volume(),
            muted: s.muted(),
            buffered_end,
            error: s.error().is_some(),
        }
    };
    let mut dom = env.dom.borrow_mut();
    if !dom.contains(el) || !dom.has_attribute(el, "controls") {
        return;
    }
    let state = dom.control_state_mut(el);
    if state.media != Some(ui) {
        state.media = Some(ui);
    }
}

/// Runs the state machine's actions for `el`.
fn apply(vm: &mut Vm, el: NodeId, actions: Vec<Action>) {
    sync_ui(vm, el);
    for action in actions {
        match action {
            Action::Send(cmd) => {
                let id = env(vm).media.borrow().elements.get(&el).map(|e| e.id);
                if let (Some(id), Some(host)) = (id, crate::view::host_of(vm)) {
                    let params = load_params(vm, el);
                    host.media_command(id, cmd, params);
                }
            }
            Action::FlushTasks => flush(vm, el),
            other => queue(vm, el, other),
        }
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
fn run(vm: &mut Vm, el: NodeId, action: Action) {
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
        run(vm, el, action);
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
    let t = now(vm);
    let allowed_unmuted = autoplay_allowed(vm, false);
    let actions = with_state(vm, el, |s| {
        s.player_event(load, event, t, &|muted| muted || allowed_unmuted)
    });
    if let Some(a) = actions {
        apply(vm, el, a);
    } else {
        sync_ui(vm, el);
    }
}

/// The players of these elements are gone (the media process ended or
/// refused a player).
pub fn players_lost(vm: &mut Vm, ids: &[u64]) {
    let t = now(vm);
    for id in ids {
        let Some(el) = env(vm).media.borrow().by_id.get(id).copied() else {
            continue;
        };
        if let Some(a) = with_state(vm, el, |s| s.player_lost(t)) {
            apply(vm, el, a);
        }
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
}

/// Runs a UA controls action on media element `el`.
pub fn control(vm: &mut Vm, el: NodeId, action: MediaControl) {
    if ensure(vm, el).is_none() {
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
    });
    if let Some(a) = actions {
        apply(vm, el, a);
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
        _ => Value::Undefined,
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
    let allowed = autoplay_allowed(vm, muted);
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

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("get", 2, n_get),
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
];

/// Runs [`MEDIA_PRELUDE`] in the current realm.
pub(crate) fn install_media_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:media", MEDIA_PRELUDE, NATIVES);
}
