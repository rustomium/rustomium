//! Streamed network requests: the response head, then the body in chunks
//! as they arrive, then the end or an error — for `fetch()` response bodies
//! (`Response.body` before the whole body is there) and `EventSource`
//! (whose stream never ends).
//!
//! The request goes to the embedder ([`crate::ViewHost::net_stream`]; in
//! the browser the renderer applies the page's request policy — mixed
//! content, schemes, CORS mode, credentials — and the network service
//! streams the response under the renderer's site lock and enforces CORS).
//! Its events come back on any thread through a [`StreamSink`] that queues
//! them in the agent's inbox
//! ([`crate::workers::agent::AgentMessage::NetStream`]), so they become
//! tasks of the event loop that started the request, in windows and
//! workers alike.
//!
//! Flow control: the embedder delivers at most [`INITIAL_CREDIT`] bytes of
//! body (plus one chunk) that the script has not acknowledged
//! (`N.netStreamAck`, [`StreamHandle::consumed`]); the network service stops
//! reading the socket meanwhile, so a page that stops reading a body does
//! not buffer it without bound.
//!
//! The callback of a stream (`callback(kind, ...)`) is rooted here while
//! the stream runs (see `trace_roots`, the garbage collector's "network
//! callbacks"). Streams are aborted — dropping a [`StreamHandle`] cancels the
//! request and closes its connection — by `N.netStreamAbort`, when their
//! window is discarded (navigation, frame removal: `discard_realm`) and
//! when the runtime goes away (worker termination, the page closing).
//!
//! Script interface (main prelude and the event source prelude):
//!
//! - `N.netStream(method, url, headers, body, mode, credentials, cache,
//!   callback, kind, lastEventId, integrity, keepalive, initiator)` starts a stream; returns its id. `kind`
//!   is `'body'` (raw chunks; the page is busy until the stream ends) or
//!   `'events'` (a long-lived `text/event-stream`: chunks are parsed into
//!   events here; the page may go idle while it is open).
//! - `callback('head', response)` (status, statusText, url, redirected,
//!   type, headers), then `callback('chunk', arrayBuffer, n)` or
//!   `callback('events', items, n)` — items are `[type, data, lastEventId]`
//!   arrays, a string (a new last event ID without an event) or a number (a
//!   `retry` time) — then `callback('end')` or `callback('error', message)`.
//!   `n` bytes are acknowledged with `N.netStreamAck(id, n)`.
//! - `N.netStreamAbort(id)` cancels the stream (no more callbacks).

use std::collections::HashMap;
use std::sync::Arc;

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, RealmId, Value, Vm};

use crate::eventsource::{EventStreamParser, StreamItem};
use crate::state::env;
use crate::view::{NetRequest, NetResponse};

/// Body bytes the embedder may deliver before the script acknowledges
/// them (the flow control window).
pub const INITIAL_CREDIT: u64 = 256 * 1024;

/// How a stream is used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamOptions {
    /// The stream may stay open and silent indefinitely (`EventSource`):
    /// no body idle timeout, no total size limit (the flow control bounds
    /// what is buffered).
    pub long_lived: bool,
    /// Body bytes delivered before the first acknowledgement.
    pub credit: u64,
}

/// What happened to a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// The response head (`body` is empty), already filtered for the
    /// script (an opaque response has no status, headers or body).
    Head(NetResponse),
    /// A chunk of the body.
    Chunk(Vec<u8>),
    /// When the steps of the fetch happened, before the end.
    Timing(Box<rustomium_base::load_timing::LoadTiming>),
    /// The body is complete (terminal).
    End,
    /// A network error (terminal).
    Error {
        /// Why (for the console).
        message: String,
        /// Trying again would fail the same way (blocked by CORS or the
        /// request policy, an invalid URL...): an event source fails
        /// instead of reconnecting.
        fatal: bool,
    },
}

impl StreamEvent {
    fn is_terminal(&self) -> bool {
        matches!(self, StreamEvent::End | StreamEvent::Error { .. })
    }

    /// A network error that may not happen again (a connection failure,
    /// a broken stream).
    pub fn error(message: impl Into<String>) -> StreamEvent {
        StreamEvent::Error {
            message: message.into(),
            fatal: false,
        }
    }

    /// A network error that would happen again.
    pub fn fatal(message: impl Into<String>) -> StreamEvent {
        StreamEvent::Error {
            message: message.into(),
            fatal: true,
        }
    }
}

/// Receives a stream's events (on any thread, in order).
pub type StreamSink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// The embedder's side of a stream. Dropping it cancels the request (and
/// closes its connection) unless it already ended; no events follow.
pub trait StreamHandle: std::fmt::Debug {
    /// The script consumed `bytes` of the body: more may come.
    fn consumed(&self, bytes: u64);
    /// The script gave the stream up: the handle is dropped next. (One that
    /// is only dropped went with its page.)
    fn abort(&self) {}
}

/// The handle of a stream that was answered at once (nothing to cancel).
#[derive(Debug, Clone, Copy, Default)]
pub struct Finished;

impl StreamHandle for Finished {
    fn consumed(&self, _bytes: u64) {}
}

/// Sends a complete response as stream events: its head, its body (unless
/// it is opaque) as one chunk, the end.
pub fn send_whole(sink: &StreamSink, mut response: NetResponse) {
    let body = std::mem::take(&mut response.body);
    let opaque = matches!(response.kind.as_str(), "opaque" | "opaqueredirect");
    let timing = response.timing.take();
    sink(StreamEvent::Head(response));
    if !body.is_empty() && !opaque {
        sink(StreamEvent::Chunk(body));
    }
    if let Some(t) = timing {
        sink(StreamEvent::Timing(t));
    }
    sink(StreamEvent::End);
}

struct Entry {
    handle: Option<Box<dyn StreamHandle>>,
    /// The id of the ordinary request standing in for the stream (a host
    /// that does not stream), until its response arrived.
    fallback: Option<u64>,
    realm: RealmId,
    callback: Value,
    /// Keeps the page busy until it ends (a `fetch()` body), unless the
    /// page stopped reading it (see `unacked`).
    busy: bool,
    /// Body bytes handed to the script and not acknowledged yet: at
    /// [`INITIAL_CREDIT`] the stream waits for the page, which is idle.
    unacked: u64,
    /// `text/event-stream` parsing (an event source).
    parser: Option<EventStreamParser>,
    /// For its Resource Timing entry.
    begun: Option<crate::loadtiming::Started>,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("realm", &self.realm)
            .field("busy", &self.busy)
            .field("events", &self.parser.is_some())
            .finish_non_exhaustive()
    }
}

/// The streams of one runtime.
#[derive(Debug, Default)]
pub struct Streams {
    map: HashMap<u64, Entry>,
    /// Ordinary request id → the stream it stands in for.
    fallbacks: HashMap<u64, u64>,
}

impl Streams {
    /// Whether one is an event source.
    pub(crate) fn has_event_source(&self) -> bool {
        self.map.values().any(|e| e.parser.is_some())
    }
}

/// Cancels what stands in for the stream of `entry` (its handle is dropped
/// with it).
fn cancel(vm_host: Option<std::rc::Rc<dyn crate::ViewHost>>, env: &crate::Env, entry: &Entry) {
    if let Some(net_id) = entry.fallback {
        env.net_streams.borrow_mut().fallbacks.remove(&net_id);
        if let Some(h) = vm_host {
            h.net_abort(net_id);
        }
    }
}

/// Stream ids are unique in the process (events travel through inboxes).
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn id_of(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n as u64
    } else {
        0
    })
}

/// Queues `event` for stream `id` in this runtime's inbox.
fn sink_for(vm: &Vm, id: u64) -> Option<StreamSink> {
    let agent = crate::workers::agent(vm)?;
    let inbox = agent.inbox.clone();
    Some(Arc::new(move |event| {
        inbox.push(crate::workers::agent::AgentMessage::NetStream { stream: id, event });
    }))
}

/// `N.netStream(...)`: see the module docs.
pub(crate) fn n_net_stream(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut request: NetRequest = crate::view::net_request_from_args(vm, c, 6)?;
    if let Value::String(s) = c.arg(10) {
        request.integrity = s.to_rust_string();
    }
    request.keepalive = c.arg(11).to_boolean();
    let callback = c.arg(7);
    let events = matches!(c.arg(8), Value::String(s) if s.to_rust_string() == "events");
    let last_event_id = match c.arg(9) {
        Value::String(s) => s.to_rust_string(),
        _ => String::new(),
    };
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let options = StreamOptions {
        long_lived: events,
        credit: INITIAL_CREDIT,
    };
    let Some(sink) = sink_for(vm, id) else {
        return Ok(Value::Number(0.0));
    };
    let refused = crate::csp::connect(vm, &mut request.url, &mut request.csp);
    let initiator = match c.arg(12) {
        _ if events => "other",
        Value::String(s) if s.to_rust_string() == "beacon" => "beacon",
        _ => "fetch",
    };
    let begun = (!refused).then(|| crate::loadtiming::Started::now(vm, &request.url, initiator));
    let mut fallback = None;
    let handle = match crate::view::host_of(vm) {
        _ if refused => Err(crate::csp::CONNECTION_REFUSED.into()),
        Some(host) => match host.net_stream(request.clone(), options, sink.clone()) {
            Some(r) => r.map(Some),
            None => {
                // A host that does not stream: an ordinary request whose
                // response becomes the stream's events
                // (`deliver_fallback`).
                let net_id = {
                    let env = env(vm);
                    let mut st = env.state.borrow_mut();
                    st.next_net_id += 1;
                    st.next_net_id
                };
                if host.net_request(net_id, request) {
                    fallback = Some(net_id);
                    env(vm)
                        .net_streams
                        .borrow_mut()
                        .fallbacks
                        .insert(net_id, id);
                    Ok(None)
                } else {
                    Err("network requests are not available".to_owned())
                }
            }
        },
        None => Err("network requests are not available".into()),
    };
    let handle = match handle {
        Ok(h) => h,
        Err(error) => {
            // Fails asynchronously, like a network error.
            sink(StreamEvent::fatal(error));
            None
        }
    };
    env(vm).net_streams.borrow_mut().map.insert(
        id,
        Entry {
            handle,
            fallback,
            realm: vm.realm,
            callback,
            busy: !events,
            unacked: 0,
            parser: events.then(|| EventStreamParser::new(&last_event_id)),
            begun,
        },
    );
    Ok(Value::Number(id as f64))
}

/// Delivers the response of request `net_id` if it is the fallback of a
/// stream (see [`n_net_stream`]); returns whether it was.
pub(crate) fn deliver_fallback(
    vm: &mut Vm,
    net_id: u64,
    result: &mut Option<Result<NetResponse, String>>,
) -> bool {
    let env = env(vm);
    let Some(id) = env.net_streams.borrow_mut().fallbacks.remove(&net_id) else {
        return false;
    };
    let events = match result.take() {
        Some(Ok(mut r)) => {
            let begun = env
                .net_streams
                .borrow_mut()
                .map
                .get_mut(&id)
                .and_then(|e| e.begun.take());
            if let Some(b) = begun {
                b.answered(&env, &mut r);
            }
            let body = std::mem::take(&mut r.body);
            let opaque = matches!(r.kind.as_str(), "opaque" | "opaqueredirect");
            let mut v = vec![StreamEvent::Head(r)];
            if !body.is_empty() && !opaque {
                v.push(StreamEvent::Chunk(body));
            }
            v.push(StreamEvent::End);
            v
        }
        Some(Err(e)) => vec![StreamEvent::fatal(e)],
        None => Vec::new(),
    };
    if let Some(e) = env.net_streams.borrow_mut().map.get_mut(&id) {
        e.fallback = None;
    }
    for event in events {
        deliver(vm, id, event);
    }
    true
}

/// `N.netStreamAck(id, bytes)`.
pub(crate) fn n_net_stream_ack(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let bytes = id_of(vm, &c.arg(1))?;
    let env = env(vm);
    let mut streams = env.net_streams.borrow_mut();
    if let Some(e) = streams.map.get_mut(&id)
        && bytes > 0
    {
        e.unacked = e.unacked.saturating_sub(bytes);
        if let Some(h) = e.handle.as_deref() {
            h.consumed(bytes);
        }
    }
    Ok(Value::Undefined)
}

/// `N.netStreamAbort(id)`: cancels the stream; its callback is not called
/// again.
pub(crate) fn n_net_stream_abort(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let env = env(vm);
    let gone = env.net_streams.borrow_mut().map.remove(&id);
    if let Some(e) = &gone {
        if let Some(h) = &e.handle {
            h.abort();
        }
        cancel(crate::view::host_of(vm), &env, e);
    }
    drop(gone);
    Ok(Value::Undefined)
}

/// The natives of the event source prelude.
pub(crate) const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("netStream", 13, n_net_stream),
    ("netStreamAck", 2, n_net_stream_ack),
    ("netStreamAbort", 1, n_net_stream_abort),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

fn set(vm: &mut Vm, o: oxide_js::vm::ObjRef, name: &'static str, v: Value) {
    vm.define_value(o, PropertyKey::from_static(name), v, crate::rt::attrs::WEC);
}

fn head_object(vm: &mut Vm, r: &NetResponse) -> Value {
    let o = vm.new_object();
    vm.root(&Value::Object(o));
    set(vm, o, "status", Value::Number(f64::from(r.status)));
    set(vm, o, "statusText", Value::str(&r.status_text));
    set(vm, o, "url", Value::str(&r.url));
    set(vm, o, "redirected", Value::Bool(r.redirected));
    set(vm, o, "type", Value::str(&r.kind));
    set(vm, o, "source", Value::str(&r.source));
    let mut flat = Vec::with_capacity(r.headers.len() * 2);
    for (k, v) in &r.headers {
        flat.push(Value::str(k));
        flat.push(Value::str(v));
    }
    let headers = Value::Object(vm.new_array(flat));
    set(vm, o, "headers", headers);
    Value::Object(o)
}

fn items_array(vm: &mut Vm, items: Vec<StreamItem>) -> Value {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(match item {
            StreamItem::Event { kind, data, id } => {
                let a = Value::Object(vm.new_array(vec![
                    Value::str(&kind),
                    Value::str(&data),
                    Value::str(&id),
                ]));
                vm.root(&a);
                a
            }
            StreamItem::Id(id) => Value::str(&id),
            StreamItem::Retry(ms) => Value::Number(ms as f64),
        });
    }
    let a = Value::Object(vm.new_array(out));
    vm.root(&a);
    a
}

/// Turns an event of stream `id` (from the inbox) into a task of the
/// stream's realm.
pub(crate) fn deliver(vm: &mut Vm, id: u64, event: StreamEvent) {
    let env = env(vm);
    let event = match event {
        StreamEvent::Timing(t) => {
            let begun = env
                .net_streams
                .borrow_mut()
                .map
                .get_mut(&id)
                .and_then(|e| e.begun.take());
            if let Some(b) = begun {
                b.ended(&env, Some(*t));
            }
            return;
        }
        other => other,
    };
    if let StreamEvent::Error { .. } = &event {
        // (One that failed before the network measured it.)
        let begun = env
            .net_streams
            .borrow_mut()
            .map
            .get_mut(&id)
            .and_then(|e| e.begun.take());
        if let Some(b) = begun {
            b.ended(&env, None);
        }
    }
    // Take what is needed out of the entry (no borrow is held while
    // creating objects, which may collect garbage).
    let (realm, callback, mut parser, handle_ack) = {
        let mut streams = env.net_streams.borrow_mut();
        let Some(entry) = streams.map.get_mut(&id) else {
            return;
        };
        let realm = entry.realm;
        let callback = entry.callback.clone();
        if event.is_terminal() {
            let e = streams.map.remove(&id);
            (realm, callback, e.and_then(|e| e.parser), false)
        } else {
            let parser = match &event {
                StreamEvent::Chunk(c) => {
                    if entry.parser.is_none() {
                        entry.unacked += c.len() as u64;
                    }
                    entry.parser.take()
                }
                _ => None,
            };
            (realm, callback, parser, true)
        }
    };
    let saved = vm.realm;
    vm.realm = realm;
    let args = match event {
        StreamEvent::Head(r) => {
            let head = head_object(vm, &r);
            Some(vec![Value::str("head"), head])
        }
        StreamEvent::Chunk(bytes) => {
            let n = Value::Number(bytes.len() as f64);
            match parser.as_mut() {
                Some(p) => {
                    let items = p.feed(&bytes);
                    // Give the parser back.
                    if let Some(e) = env.net_streams.borrow_mut().map.get_mut(&id) {
                        e.parser = parser.take();
                    }
                    if items.is_empty() {
                        // Nothing for the script: more may come at once.
                        if handle_ack {
                            let streams = env.net_streams.borrow();
                            if let Some(h) = streams.map.get(&id).and_then(|e| e.handle.as_deref())
                            {
                                h.consumed(bytes.len() as u64);
                            }
                        }
                        None
                    } else {
                        let items = items_array(vm, items);
                        Some(vec![Value::str("events"), items, n])
                    }
                }
                None => {
                    let buffer = array_buffer(vm, bytes);
                    vm.root(&buffer);
                    Some(vec![Value::str("chunk"), buffer, n])
                }
            }
        }
        StreamEvent::Timing(_) => None,
        StreamEvent::End => Some(vec![Value::str("end")]),
        StreamEvent::Error { message, fatal } => Some(vec![
            Value::str("error"),
            Value::str(&message),
            Value::Bool(fatal),
        ]),
    };
    if let Some(args) = args {
        crate::workers::queue_task(vm, callback, args);
    }
    vm.realm = saved;
}

/// Marks the callbacks of running streams (garbage collection roots).
pub(crate) fn trace_roots(env: &crate::Env, marker: &mut oxide_js::vm::GcMarker<'_>) {
    let Ok(streams) = env.net_streams.try_borrow() else {
        return;
    };
    for e in streams.map.values() {
        marker.mark(&e.callback);
    }
}

/// Aborts the streams of a discarded realm (its document's fetch group).
pub(crate) fn discard_realm(env: &crate::Env, realm: RealmId) {
    let gone: Vec<Entry> = {
        let mut streams = env.net_streams.borrow_mut();
        let ids: Vec<u64> = streams
            .map
            .iter()
            .filter(|(_, e)| e.realm == realm)
            .map(|(id, _)| *id)
            .collect();
        ids.iter().filter_map(|id| streams.map.remove(id)).collect()
    };
    for e in &gone {
        // (The ordinary request's response is dropped when it arrives.)
        cancel(None, env, e);
    }
    drop(gone);
}

/// Fails the streams that keep the page busy (`fetch()` bodies) with
/// `reason`, as when the user stops the load; event sources stay open.
pub fn fail_busy(env: &crate::Env, reason: &str) {
    abort_where(env, |e| e.busy, || StreamEvent::error(reason));
}

/// Aborts the streams of the window of `realm` (`window.stop()`): each
/// ends with an "aborted" network error (fatal: an event source fails).
pub(crate) fn abort_realm(env: &crate::Env, realm: RealmId) {
    abort_where(env, |e| e.realm == realm, || StreamEvent::fatal("aborted"));
}

/// Cancels the streams for which `which` holds; `event` (an error) is
/// queued for each, as the network's events are.
fn abort_where(env: &crate::Env, which: impl Fn(&Entry) -> bool, event: impl Fn() -> StreamEvent) {
    let ids: Vec<u64> = env
        .net_streams
        .borrow()
        .map
        .iter()
        .filter(|(_, e)| which(e))
        .map(|(id, _)| *id)
        .collect();
    let agent = crate::workers::agent_of_env(env);
    for id in ids {
        let taken = {
            let mut streams = env.net_streams.borrow_mut();
            let fallback = streams.map.get_mut(&id).and_then(|e| e.fallback.take());
            if let Some(f) = fallback {
                streams.fallbacks.remove(&f);
            }
            streams.map.get_mut(&id).map(|e| e.handle.take())
        };
        drop(taken);
        if let Some(agent) = &agent {
            agent
                .inbox
                .push(crate::workers::agent::AgentMessage::NetStream {
                    stream: id,
                    event: event(),
                });
        }
    }
}

/// Whether a stream keeps the page busy (a `fetch()` body still arriving).
pub fn busy(env: &crate::Env) -> bool {
    env.net_streams
        .try_borrow()
        .is_ok_and(|s| s.map.values().any(|e| e.busy && e.unacked < INITIAL_CREDIT))
}

/// The number of running streams of this runtime (tests).
pub fn open_streams(env: &crate::Env) -> usize {
    env.net_streams.borrow().map.len()
}
