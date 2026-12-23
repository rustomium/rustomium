//! The WebSockets API (<https://websockets.spec.whatwg.org/>) — the native
//! half, for window and worker realms.
//!
//! `WebSocket` and `CloseEvent` are written in JavaScript
//! ([`WEBSOCKET_PRELUDE`], loaded on first use). The connection itself is
//! the embedder's ([`crate::ViewHost::websocket_connect`]; in the browser
//! the network service runs it, with the renderer's site lock): the
//! natives hand it the URL, subprotocols and the realm's origin, and its
//! events come back on any thread through a [`SocketSink`] that queues
//! them in the agent's inbox ([`crate::workers::agent::AgentMessage::WebSocket`]),
//! so they become tasks of the event loop that created the socket. A
//! message is acknowledged to the embedder ([`SocketHandle::consumed`])
//! once its event was dispatched, which bounds what a slow page buffers.
//!
//! A realm's sockets are aborted when its window is discarded (navigation,
//! frame removal) and when the runtime goes away (worker termination, the
//! page closing): dropping a [`SocketHandle`] ends its connection.

use std::collections::HashMap;
use std::sync::Arc;

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, RealmId, Value, Vm};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const WEBSOCKET_PRELUDE: &str = include_str!("websocket.js");

/// Largest message a script may send; larger ones fail the connection.
pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// Largest `bufferedAmount`: sending more flags the socket as full and
/// fails the connection (WebSockets `send()` step "the buffer is full").
pub const MAX_BUFFERED: u64 = 64 * 1024 * 1024;

/// A connection a script asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketRequest {
    /// The `ws:`/`wss:` URL.
    pub url: String,
    /// Subprotocols offered.
    pub protocols: Vec<String>,
    /// The realm's origin (ASCII serialization, `null` when opaque).
    pub origin: String,
    /// The URL of the creating document or worker.
    pub client: String,
}

/// A data message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketMessage {
    /// Text.
    Text(String),
    /// Binary.
    Binary(Vec<u8>),
}

impl SocketMessage {
    fn len(&self) -> usize {
        match self {
            SocketMessage::Text(t) => t.len(),
            SocketMessage::Binary(b) => b.len(),
        }
    }
}

/// What happened to a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketEvent {
    /// The connection is established.
    Open {
        /// The selected subprotocol.
        protocol: String,
        /// The extensions in use.
        extensions: String,
    },
    /// A message arrived.
    Message(SocketMessage),
    /// Bytes of sent messages left the buffer.
    Sent(u64),
    /// The connection closed (terminal).
    Closed {
        /// The close code.
        code: u16,
        /// The reason.
        reason: String,
        /// The closing handshake completed.
        clean: bool,
        /// The connection failed (an `error` event fires): why.
        error: Option<String>,
    },
}

/// Receives a connection's events (on any thread).
pub type SocketSink = Arc<dyn Fn(SocketEvent) + Send + Sync>;

/// The embedder's side of one connection. Dropping it aborts the
/// connection without events.
pub trait SocketHandle: std::fmt::Debug {
    /// Sends a message (only while open; the caller checks).
    fn send(&self, message: SocketMessage);
    /// Starts the closing handshake (`None`: no code); while connecting,
    /// fails the connection.
    fn close(&self, code: Option<u16>, reason: &str);
    /// The page handled `bytes` of received messages.
    fn consumed(&self, bytes: u64);
}

#[derive(Debug)]
struct Entry {
    handle: Option<Box<dyn SocketHandle>>,
    realm: RealmId,
}

/// The sockets of one runtime.
#[derive(Debug, Default)]
pub struct Sockets {
    map: HashMap<u64, Entry>,
}

impl Sockets {
    /// Whether there are none.
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Socket ids are unique in the process (events travel through inboxes
/// shared by a renderer's runtimes).
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn arg_string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn id_of(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n as u64
    } else {
        0
    })
}

/// The realm's origin for the `Origin` header.
fn realm_origin(vm: &Vm) -> String {
    let origin = crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_default();
    if origin.starts_with("http://") || origin.starts_with("https://") {
        origin
    } else {
        "null".into()
    }
}

/// Queues `event` for socket `id` in this runtime's inbox.
fn sink_for(vm: &Vm, id: u64) -> Option<SocketSink> {
    let agent = crate::workers::agent(vm)?;
    let inbox = agent.inbox.clone();
    Some(Arc::new(move |event| {
        inbox.push(crate::workers::agent::AgentMessage::WebSocket { socket: id, event });
    }))
}

/// `N.open(url, protocols, secure)`: starts a connection; returns its id, or
/// null if the URL is insecure and the page is not. Failures
/// are reported as a close event later (the constructor already checked
/// the URL and protocols).
fn n_open(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut url = arg_string(vm, &c.arg(0))?;
    let mut protocols = Vec::new();
    if let Value::Object(list) = c.arg(1) {
        let recv = Value::Object(list);
        let len = vm.get(list, &PropertyKey::from_static("length"), &recv)?;
        let len = vm.to_number(&len)?;
        let len = if len.is_finite() && len > 0.0 {
            (len as u32).min(1024)
        } else {
            0
        };
        for i in 0..len {
            let p = vm.get(list, &PropertyKey::from(i), &recv)?;
            protocols.push(arg_string(vm, &p)?);
        }
    }
    // (WebSocket handshakes follow no redirects: no guard.)
    let refused = crate::csp::connect(vm, &mut url, &mut None);
    if !refused && url.starts_with("ws:") && matches!(c.arg(2), Value::Bool(true)) {
        return Ok(Value::Null); // mixed content
    }
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let client = env(vm).url.borrow().clone();
    let request = SocketRequest {
        url,
        protocols,
        origin: realm_origin(vm),
        client,
    };
    let sink = sink_for(vm, id);
    let handle = match (&sink, crate::view::host_of(vm)) {
        _ if refused => Err(crate::csp::CONNECTION_REFUSED.into()),
        (Some(sink), Some(host)) => host.websocket_connect(request, sink.clone()),
        _ => Err("WebSockets are not available here".into()),
    };
    let handle = match handle {
        Ok(h) => Some(h),
        Err(error) => {
            if let Some(sink) = sink {
                sink(SocketEvent::Closed {
                    code: 1006,
                    reason: String::new(),
                    clean: false,
                    error: Some(error),
                });
            }
            None
        }
    };
    env(vm).websockets.borrow_mut().map.insert(
        id,
        Entry {
            handle,
            realm: vm.realm,
        },
    );
    Ok(Value::Number(id as f64))
}

/// Calls `f` with socket `id`'s handle, if it is running.
fn with_handle(vm: &Vm, id: u64, f: impl FnOnce(&dyn SocketHandle)) {
    let env = env(vm);
    let sockets = env.websockets.borrow();
    if let Some(h) = sockets.map.get(&id).and_then(|e| e.handle.as_deref()) {
        f(h);
    }
}

/// Fails socket `id` (aborts it and reports `error`).
fn fail(vm: &Vm, id: u64, error: &str) {
    let handle = env(vm)
        .websockets
        .borrow_mut()
        .map
        .get_mut(&id)
        .and_then(|e| e.handle.take());
    if handle.is_some()
        && let Some(sink) = sink_for(vm, id)
    {
        drop(handle);
        sink(SocketEvent::Closed {
            code: 1006,
            reason: String::new(),
            clean: false,
            error: Some(error.to_owned()),
        });
    }
}

/// `N.send(id, data)`: `data` is a string or an `ArrayBuffer`.
fn n_send(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let data = c.arg(1);
    let message = match &data {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::ArrayBuffer(b) => {
                SocketMessage::Binary(b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default())
            }
            _ => SocketMessage::Text(arg_string(vm, &data)?),
        },
        other => SocketMessage::Text(arg_string(vm, other)?),
    };
    if message.len() > MAX_MESSAGE {
        fail(vm, id, "the message is too large");
        return Ok(Value::Undefined);
    }
    with_handle(vm, id, |h| h.send(message));
    Ok(Value::Undefined)
}

/// `N.close(id, code | undefined, reason)`.
fn n_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let code = match c.arg(1) {
        Value::Undefined => None,
        v => Some(vm.to_number(&v)? as u16),
    };
    let reason = arg_string(vm, &c.arg(2))?;
    with_handle(vm, id, |h| h.close(code, &reason));
    Ok(Value::Undefined)
}

/// `N.fail(id, reason)`: fails the connection (the buffer is full).
fn n_fail(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let reason = arg_string(vm, &c.arg(1))?;
    fail(vm, id, &reason);
    Ok(Value::Undefined)
}

/// `N.ack(id, bytes)`: a message event was dispatched.
fn n_ack(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let bytes = id_of(vm, &c.arg(1))?;
    with_handle(vm, id, |h| h.consumed(bytes.max(1)));
    Ok(Value::Undefined)
}

const HOOK: &str = "websocketDeliver";

/// `N.hook(fn)`: the realm's event handler (`fn(kind, id, ...)`).
fn n_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == HOOK));
    st.realm_hooks.push((realm, HOOK.into(), c.arg(0)));
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("open", 3, n_open),
    ("send", 2, n_send),
    ("close", 3, n_close),
    ("fail", 2, n_fail),
    ("ack", 2, n_ack),
    ("hook", 1, n_hook),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`WEBSOCKET_PRELUDE`] in the current realm.
pub(crate) fn install_websocket_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:websocket", WEBSOCKET_PRELUDE, NATIVES);
}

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

/// Turns an event of socket `id` (from the inbox) into a task of the
/// socket's realm.
pub(crate) fn deliver(vm: &mut Vm, id: u64, event: SocketEvent) {
    let env = env(vm);
    let realm = {
        let mut sockets = env.websockets.borrow_mut();
        let Some(entry) = sockets.map.get(&id) else {
            return;
        };
        let realm = entry.realm;
        if matches!(event, SocketEvent::Closed { .. }) {
            sockets.map.remove(&id);
        }
        realm
    };
    let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) else {
        return;
    };
    let saved = vm.realm;
    vm.realm = realm;
    let n = Value::Number(id as f64);
    let args = match event {
        SocketEvent::Open {
            protocol,
            extensions,
        } => vec![
            Value::str("open"),
            n,
            Value::str(&protocol),
            Value::str(&extensions),
        ],
        SocketEvent::Message(m) => {
            let len = Value::Number(m.len() as f64);
            let data = match m {
                SocketMessage::Text(t) => Value::str(&t),
                SocketMessage::Binary(b) => array_buffer(vm, b),
            };
            vm.root(&data);
            vec![Value::str("message"), n, data, len]
        }
        SocketEvent::Sent(bytes) => vec![Value::str("sent"), n, Value::Number(bytes as f64)],
        SocketEvent::Closed {
            code,
            reason,
            clean,
            error,
        } => vec![
            Value::str("close"),
            n,
            Value::Number(f64::from(code)),
            Value::str(&reason),
            Value::Bool(clean),
            error.as_deref().map_or(Value::Null, Value::str),
        ],
    };
    crate::workers::queue_task(vm, hook, args);
    vm.realm = saved;
}

/// Aborts the sockets of a discarded realm.
pub(crate) fn discard_realm(env: &crate::Env, realm: RealmId) {
    let gone: Vec<Entry> = {
        let mut sockets = env.websockets.borrow_mut();
        let ids: Vec<u64> = sockets
            .map
            .iter()
            .filter(|(_, e)| e.realm == realm)
            .map(|(id, _)| *id)
            .collect();
        ids.iter().filter_map(|id| sockets.map.remove(id)).collect()
    };
    drop(gone);
}

/// The number of sockets of this runtime (tests).
pub fn open_sockets(env: &crate::Env) -> usize {
    env.websockets.borrow().map.len()
}
