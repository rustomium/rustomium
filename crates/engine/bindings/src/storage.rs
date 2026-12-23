//! Storage APIs: `localStorage`/`sessionStorage`, IndexedDB, the Cache API
//! and `navigator.storage` — the native half.
//!
//! The APIs are written in JavaScript ([`STORAGE_PRELUDE`], run in every
//! window realm). They reach the storage service through the
//! [`StorageBackend`] the embedder installs with [`set_backend`] (the
//! renderer's site-locked connection, or an in-process store for
//! conformance runs). Without a backend the APIs behave as if storage were
//! disabled (`SecurityError`).
//!
//! Synchronous operations (Web Storage, Cache API, quota) are calls that
//! wait for the service's answer; IndexedDB requests are posted and their
//! results arrive as events, which [`pump`] (called by the event loop)
//! turns into tasks for the `storageEvent` hook of every window realm.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_storage::idb::KeyPath;
use rustomium_storage::protocol::{
    Area, CacheOp, CacheRequest, CacheResponse, Call, Direction, Event, Fetch, IdbOp, KeyRange,
    OpResult, Post, QueryOptions, Reply, StorageOp, TxnMode,
};

pub use rustomium_storage::StorageBackend;

use crate::state::{Env, env};

/// The script-facing implementation, in JavaScript.
pub const STORAGE_PRELUDE: &str = include_str!("storage.js");

/// Runtimes (by their binding state) and their backends.
type Backends = Vec<(Weak<Env>, Rc<dyn StorageBackend>)>;

thread_local! {
    /// The backend of each runtime on this thread.
    static BACKENDS: RefCell<Backends> = const { RefCell::new(Vec::new()) };
}

/// Installs (or removes) the storage backend of a runtime.
pub fn set_backend(env: &Rc<Env>, backend: Option<Rc<dyn StorageBackend>>) {
    BACKENDS.with(|b| {
        let mut b = b.borrow_mut();
        b.retain(|(e, _)| e.strong_count() > 0 && !std::ptr::eq(e.as_ptr(), Rc::as_ptr(env)));
        if let Some(backend) = backend {
            b.push((Rc::downgrade(env), backend));
        }
    });
}

pub(crate) fn backend(vm: &Vm) -> Option<Rc<dyn StorageBackend>> {
    let env = vm.embedder::<Env>()?;
    BACKENDS.with(|b| {
        b.borrow()
            .iter()
            .find(|(e, _)| std::ptr::eq(e.as_ptr(), Rc::as_ptr(&env)))
            .map(|(_, s)| s.clone())
    })
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// ------------------------------------------------------------ conversions

pub(crate) fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn opt_string(vm: &mut Vm, v: &Value) -> JsResult<Option<String>> {
    match v {
        Value::Undefined | Value::Null => Ok(None),
        v => Ok(Some(string(vm, v)?)),
    }
}

fn num(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

pub(crate) fn uint(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = num(vm, v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n.min(u64::MAX as f64) as u64
    } else {
        0
    })
}

fn bytes(vm: &Vm, v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::ArrayBuffer(b) => {
                Some(b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default())
            }
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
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

pub(crate) fn element(vm: &mut Vm, v: &Value, i: u64) -> JsResult<Value> {
    match v {
        Value::Object(o) => vm.get(*o, &PropertyKey::from_u64(i), v),
        _ => Ok(Value::Undefined),
    }
}

pub(crate) fn length(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    match v {
        Value::Object(o) => {
            let l = vm.get(*o, &PropertyKey::from_static("length"), v)?;
            Ok(uint(vm, &l)?.min(1_000_000))
        }
        _ => Ok(0),
    }
}

fn strings(vm: &mut Vm, list: &[String]) -> Value {
    let values = list.iter().map(|s| Value::str(s)).collect();
    Value::Object(vm.new_array(values))
}

fn opt_str(s: &Option<String>) -> Value {
    s.as_deref().map_or(Value::Null, Value::str)
}

pub(crate) fn ok(vm: &mut Vm, v: Value) -> Value {
    Value::Object(vm.new_array(vec![Value::Bool(true), v]))
}

pub(crate) fn failure(vm: &mut Vm, name: &str, message: &str) -> Value {
    Value::Object(vm.new_array(vec![
        Value::Bool(false),
        Value::str(name),
        Value::str(message),
    ]))
}

pub(crate) fn no_backend(vm: &mut Vm) -> Value {
    failure(
        vm,
        "SecurityError",
        "Storage is not available in this context.",
    )
}

pub(crate) fn reply_value(vm: &mut Vm, reply: Reply) -> Value {
    let v = match reply {
        Reply::Ok => Value::Undefined,
        Reply::Bool(b) => Value::Bool(b),
        Reply::Count(n) => Value::Number(n as f64),
        Reply::Value(v) => opt_str(&v),
        Reply::Strings(list) => strings(vm, &list),
        Reply::Databases(list) => {
            let items = list
                .into_iter()
                .map(|(n, v)| {
                    Value::Object(vm.new_array(vec![Value::str(&n), Value::Number(v as f64)]))
                })
                .collect();
            Value::Object(vm.new_array(items))
        }
        Reply::Responses(list) => {
            let items = list
                .into_iter()
                .map(|(req, res)| {
                    let a = request_value(vm, &req);
                    let b = response_value(vm, res);
                    Value::Object(vm.new_array(vec![a, b]))
                })
                .collect();
            Value::Object(vm.new_array(items))
        }
        Reply::Requests(list) => {
            let items = list.iter().map(|r| request_value(vm, r)).collect();
            Value::Object(vm.new_array(items))
        }
        Reply::Estimate { usage, quota } => Value::Object(vm.new_array(vec![
            Value::Number(usage as f64),
            Value::Number(quota as f64),
        ])),
        Reply::Usage(list) => {
            let items = list
                .into_iter()
                .map(|(o, n)| {
                    Value::Object(vm.new_array(vec![Value::str(&o), Value::Number(n as f64)]))
                })
                .collect();
            Value::Object(vm.new_array(items))
        }
        Reply::FsEntries(list) => {
            let items = list
                .into_iter()
                .map(|(n, k)| {
                    let kind = if k == rustomium_storage::protocol::FsKind::Directory {
                        "directory"
                    } else {
                        "file"
                    };
                    Value::Object(vm.new_array(vec![Value::str(&n), Value::str(kind)]))
                })
                .collect();
            Value::Object(vm.new_array(items))
        }
        Reply::FsFile { data, modified_ms } => {
            let b = array_buffer(vm, data);
            Value::Object(vm.new_array(vec![b, Value::Number(modified_ms as f64)]))
        }
        Reply::Bytes(data) => array_buffer(vm, data),
        Reply::FsStream { id, size } => {
            Value::Object(vm.new_array(vec![Value::Number(id as f64), Value::Number(size as f64)]))
        }
        // Opened by `fs::n_sah_open`, which claims the file.
        Reply::FsAccess { id, size, .. } => {
            Value::Object(vm.new_array(vec![Value::Number(id as f64), Value::Number(size as f64)]))
        }
        Reply::Error(name, message) => return failure(vm, &name, &message),
    };
    ok(vm, v)
}

fn headers_value(vm: &mut Vm, headers: &[(String, String)]) -> Value {
    let mut flat = Vec::with_capacity(headers.len() * 2);
    for (k, v) in headers {
        flat.push(Value::str(k));
        flat.push(Value::str(v));
    }
    Value::Object(vm.new_array(flat))
}

fn request_value(vm: &mut Vm, r: &CacheRequest) -> Value {
    let h = headers_value(vm, &r.headers);
    Value::Object(vm.new_array(vec![Value::str(&r.url), Value::str(&r.method), h]))
}

fn response_value(vm: &mut Vm, r: CacheResponse) -> Value {
    let h = headers_value(vm, &r.headers);
    let body = array_buffer(vm, r.body);
    Value::Object(vm.new_array(vec![
        Value::Number(f64::from(r.status)),
        Value::str(&r.status_text),
        h,
        Value::str(&r.kind),
        Value::str(&r.url),
        body,
    ]))
}

fn headers_arg(vm: &mut Vm, v: &Value) -> JsResult<Vec<(String, String)>> {
    let n = length(vm, v)?.min(2048);
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < n {
        let k = element(vm, v, i)?;
        let val = element(vm, v, i + 1)?;
        out.push((string(vm, &k)?, string(vm, &val)?));
        i += 2;
    }
    Ok(out)
}

fn request_arg(vm: &mut Vm, v: &Value) -> JsResult<Option<CacheRequest>> {
    if matches!(v, Value::Undefined | Value::Null) {
        return Ok(None);
    }
    let url = element(vm, v, 0)?;
    let method = element(vm, v, 1)?;
    let headers = element(vm, v, 2)?;
    Ok(Some(CacheRequest {
        url: string(vm, &url)?,
        method: string(vm, &method)?,
        headers: headers_arg(vm, &headers)?,
    }))
}

fn response_arg(vm: &mut Vm, v: &Value) -> JsResult<CacheResponse> {
    let status = element(vm, v, 0)?;
    let text = element(vm, v, 1)?;
    let headers = element(vm, v, 2)?;
    let kind = element(vm, v, 3)?;
    let url = element(vm, v, 4)?;
    let body = element(vm, v, 5)?;
    Ok(CacheResponse {
        status: uint(vm, &status)?.min(999) as u16,
        status_text: string(vm, &text)?,
        headers: headers_arg(vm, &headers)?,
        kind: string(vm, &kind)?,
        url: string(vm, &url)?,
        body: bytes(vm, &body).unwrap_or_default(),
    })
}

fn options_arg(vm: &mut Vm, v: &Value) -> JsResult<QueryOptions> {
    let a = element(vm, v, 0)?;
    let b = element(vm, v, 1)?;
    let c = element(vm, v, 2)?;
    Ok(QueryOptions {
        ignore_search: a.to_boolean(),
        ignore_method: b.to_boolean(),
        ignore_vary: c.to_boolean(),
    })
}

fn range_arg(vm: &mut Vm, v: &Value) -> JsResult<KeyRange> {
    if matches!(v, Value::Undefined | Value::Null) {
        return Ok(KeyRange::default());
    }
    let l = element(vm, v, 0)?;
    let u = element(vm, v, 1)?;
    let lo = element(vm, v, 2)?;
    let uo = element(vm, v, 3)?;
    Ok(KeyRange {
        lower: bytes(vm, &l),
        upper: bytes(vm, &u),
        lower_open: lo.to_boolean(),
        upper_open: uo.to_boolean(),
    })
}

fn direction_arg(vm: &mut Vm, v: &Value) -> JsResult<Direction> {
    Ok(match string(vm, v)?.as_str() {
        "nextunique" => Direction::NextUnique,
        "prev" => Direction::Prev,
        "prevunique" => Direction::PrevUnique,
        _ => Direction::Next,
    })
}

fn key_path_arg(vm: &mut Vm, v: &Value) -> JsResult<Option<KeyPath>> {
    Ok(opt_string(vm, v)?.and_then(|s| serde_json::from_str(&s).ok()))
}

// ------------------------------------------------------------ natives

/// `N.available()`: whether a backend is installed.
pub(crate) fn n_available(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(backend(vm).is_some()))
}

/// `N.origin()`: the current window's origin (`null` if opaque or not
/// allowed to use storage here).
pub(crate) fn n_origin(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let origin = crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_else(crate::frames::opaque_origin);
    let origin = crate::frames::display_origin(&origin).to_owned();
    let allowed = backend(vm).is_some_and(|b| b.allows(&origin));
    Ok(Value::str(if allowed { &origin } else { "null" }))
}

/// `N.nextId()`: a process-unique id.
pub(crate) fn n_next_id(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(NEXT_ID.fetch_add(1, Ordering::Relaxed) as f64))
}

/// `N.storage(origin, area, op, a, b, url, doc)` → `[true, value]` or
/// `[false, name, message]`.
fn n_storage(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(no_backend(vm));
    };
    let origin = string(vm, &c.arg(0))?;
    let area = if string(vm, &c.arg(1))? == "session" {
        Area::Session
    } else {
        Area::Local
    };
    let op = match string(vm, &c.arg(2))?.as_str() {
        "length" => StorageOp::Length,
        "key" => StorageOp::Key(uint(vm, &c.arg(3))?.min(u64::from(u32::MAX)) as u32),
        "get" => StorageOp::Get(string(vm, &c.arg(3))?),
        "keys" => StorageOp::Keys,
        "set" => StorageOp::Set(string(vm, &c.arg(3))?, string(vm, &c.arg(4))?),
        "remove" => StorageOp::Remove(string(vm, &c.arg(3))?),
        _ => StorageOp::Clear,
    };
    let url = string(vm, &c.arg(5))?;
    let source = uint(vm, &c.arg(6))?;
    let reply = b.call(Call::Storage {
        origin,
        area,
        op,
        url,
        source,
    });
    pump(vm);
    Ok(reply_value(vm, reply))
}

/// `N.cache(origin, op, a, b, c, d)` → `[true, value]` or `[false, name, message]`.
fn n_cache(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(no_backend(vm));
    };
    let origin = string(vm, &c.arg(0))?;
    let op = match string(vm, &c.arg(1))?.as_str() {
        "open" => CacheOp::Open(string(vm, &c.arg(2))?),
        "has" => CacheOp::Has(string(vm, &c.arg(2))?),
        "delete" => CacheOp::Delete(string(vm, &c.arg(2))?),
        "names" => CacheOp::Names,
        "match" => CacheOp::Match {
            cache: opt_string(vm, &c.arg(2))?,
            request: request_arg(vm, &c.arg(3))?,
            options: options_arg(vm, &c.arg(4))?,
            first: c.arg(5).to_boolean(),
        },
        "put" => {
            let list = c.arg(3);
            let n = length(vm, &list)?;
            let mut entries = Vec::new();
            for i in 0..n {
                let pair = element(vm, &list, i)?;
                let req = element(vm, &pair, 0)?;
                let res = element(vm, &pair, 1)?;
                let Some(req) = request_arg(vm, &req)? else {
                    continue;
                };
                entries.push((req, response_arg(vm, &res)?));
            }
            CacheOp::Put {
                cache: string(vm, &c.arg(2))?,
                entries,
            }
        }
        "deleteEntries" => {
            let Some(request) = request_arg(vm, &c.arg(3))? else {
                return Ok(failure(vm, "TypeError", "missing request"));
            };
            CacheOp::DeleteEntries {
                cache: string(vm, &c.arg(2))?,
                request,
                options: options_arg(vm, &c.arg(4))?,
            }
        }
        _ => CacheOp::Keys {
            cache: string(vm, &c.arg(2))?,
            request: request_arg(vm, &c.arg(3))?,
            options: options_arg(vm, &c.arg(4))?,
        },
    };
    let reply = b.call(Call::Cache { origin, op });
    Ok(reply_value(vm, reply))
}

/// `N.query(kind, origin, flag)`: `databases`, `estimate`, `persist`.
fn n_query(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(no_backend(vm));
    };
    let origin = string(vm, &c.arg(1))?;
    let call = match string(vm, &c.arg(0))?.as_str() {
        "databases" => Call::Databases { origin },
        "estimate" => Call::Estimate { origin },
        _ => Call::Persist {
            origin,
            request: c.arg(2).to_boolean(),
        },
    };
    let reply = b.call(call);
    Ok(reply_value(vm, reply))
}

/// `N.idb(kind, ...)`: posts an IndexedDB request (results come through
/// the `storageEvent` hook). Returns `false` without a backend.
fn n_idb(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(Value::Bool(false));
    };
    let post = match string(vm, &c.arg(0))?.as_str() {
        "open" => Post::Open {
            request: uint(vm, &c.arg(1))?,
            origin: string(vm, &c.arg(2))?,
            name: string(vm, &c.arg(3))?,
            version: match c.arg(4) {
                Value::Undefined | Value::Null => None,
                v => Some(uint(vm, &v)?),
            },
        },
        "deleteDatabase" => Post::DeleteDatabase {
            request: uint(vm, &c.arg(1))?,
            origin: string(vm, &c.arg(2))?,
            name: string(vm, &c.arg(3))?,
        },
        "close" => Post::Close {
            conn: uint(vm, &c.arg(1))?,
        },
        "versionChangeDone" => Post::VersionChangeDone {
            conn: uint(vm, &c.arg(1))?,
        },
        "begin" => {
            let scope_json = string(vm, &c.arg(3))?;
            Post::Begin {
                conn: uint(vm, &c.arg(1))?,
                txn: uint(vm, &c.arg(2))?,
                scope: serde_json::from_str(&scope_json).unwrap_or_default(),
                mode: if c.arg(4).to_boolean() {
                    TxnMode::ReadWrite
                } else {
                    TxnMode::ReadOnly
                },
            }
        }
        "commit" => Post::Commit {
            txn: uint(vm, &c.arg(1))?,
        },
        "abort" => Post::Abort {
            txn: uint(vm, &c.arg(1))?,
        },
        _ => return Ok(Value::Bool(false)),
    };
    b.post(post);
    pump(vm);
    Ok(Value::Bool(true))
}

/// `N.op(txn, request, kind, ...)`: posts an operation of a transaction.
fn n_op(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(Value::Bool(false));
    };
    let txn = uint(vm, &c.arg(0))?;
    let request = uint(vm, &c.arg(1))?;
    let kind = string(vm, &c.arg(2))?;
    let a = |i: usize| c.arg(3 + i);
    let op = match kind.as_str() {
        "createStore" => IdbOp::CreateStore {
            name: string(vm, &a(0))?,
            key_path: key_path_arg(vm, &a(1))?,
            auto_increment: a(2).to_boolean(),
        },
        "deleteStore" => IdbOp::DeleteStore(string(vm, &a(0))?),
        "renameStore" => IdbOp::RenameStore(string(vm, &a(0))?, string(vm, &a(1))?),
        "createIndex" => {
            let Some(key_path) = key_path_arg(vm, &a(2))? else {
                return Ok(Value::Bool(false));
            };
            IdbOp::CreateIndex {
                store: string(vm, &a(0))?,
                name: string(vm, &a(1))?,
                key_path,
                unique: a(3).to_boolean(),
                multi_entry: a(4).to_boolean(),
            }
        }
        "deleteIndex" => IdbOp::DeleteIndex(string(vm, &a(0))?, string(vm, &a(1))?),
        "renameIndex" => {
            IdbOp::RenameIndex(string(vm, &a(0))?, string(vm, &a(1))?, string(vm, &a(2))?)
        }
        "put" => IdbOp::Put {
            store: string(vm, &a(0))?,
            value: bytes(vm, &a(1)).unwrap_or_default(),
            key: bytes(vm, &a(2)),
            overwrite: a(3).to_boolean(),
        },
        "delete" => IdbOp::Delete(string(vm, &a(0))?, range_arg(vm, &a(1))?),
        "clear" => IdbOp::Clear(string(vm, &a(0))?),
        "get" => IdbOp::Get {
            store: string(vm, &a(0))?,
            index: opt_string(vm, &a(1))?,
            range: range_arg(vm, &a(2))?,
            fetch: if a(3).to_boolean() {
                Fetch::Keys
            } else {
                Fetch::Values
            },
        },
        "getAll" => IdbOp::GetAll {
            store: string(vm, &a(0))?,
            index: opt_string(vm, &a(1))?,
            range: range_arg(vm, &a(2))?,
            count: uint(vm, &a(3))?.min(u64::from(u32::MAX)) as u32,
            fetch: if a(6).to_boolean() {
                Fetch::Records
            } else if a(4).to_boolean() {
                Fetch::Keys
            } else {
                Fetch::Values
            },
            direction: direction_arg(vm, &a(5))?,
        },
        "count" => IdbOp::Count {
            store: string(vm, &a(0))?,
            index: opt_string(vm, &a(1))?,
            range: range_arg(vm, &a(2))?,
        },
        "cursor" => {
            let pk = bytes(vm, &a(5));
            let ppk = bytes(vm, &a(6));
            IdbOp::Cursor {
                store: string(vm, &a(0))?,
                index: opt_string(vm, &a(1))?,
                range: range_arg(vm, &a(2))?,
                direction: direction_arg(vm, &a(3))?,
                keys_only: a(4).to_boolean(),
                position: pk.zip(ppk),
                key: bytes(vm, &a(7)),
                primary_key: bytes(vm, &a(8)),
                advance: uint(vm, &a(9))?.clamp(1, u64::from(u32::MAX)) as u32,
            }
        }
        _ => return Ok(Value::Bool(false)),
    };
    b.post(Post::Op { txn, request, op });
    pump(vm);
    Ok(Value::Bool(true))
}

/// `N.queueTask(fn, ...args)`: runs `fn(...args)` as a task.
pub(crate) fn n_queue_task(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let args: Vec<Value> = (1..c.args.len()).map(|i| c.arg(i)).collect();
    queue(vm, c.arg(0), args);
    Ok(Value::Undefined)
}

pub(crate) fn queue(vm: &mut Vm, callback: Value, args: Vec<Value>) {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, seq, due) = (st.next_timer_id, st.timer_seq, st.now);
    st.timers.push(crate::state::Timer {
        id,
        due,
        seq,
        callback,
        args,
        repeat: None,
        nesting: 0,
        throttle: false,
        realm: Some(vm.realm),
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
}

/// `N.microtasks()`: performs a microtask checkpoint (the "clean up after
/// running a callback" step that follows each event listener), so promise
/// continuations of an IndexedDB request's handlers run while its
/// transaction is still active.
pub(crate) fn n_microtasks(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    loop {
        match vm.run_jobs() {
            Ok(()) => return Ok(Value::Undefined),
            Err(oxide_js::vm::Throw::Halt(h)) => return Err(oxide_js::vm::Throw::Halt(h)),
            Err(t) => crate::dom::events::report_exception(vm, t)?,
        }
    }
}

/// `N.registerHook(fn)`: the realm's event handler.
fn n_register_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == "storageEvent"));
    st.realm_hooks
        .push((realm, "storageEvent".into(), c.arg(0)));
    Ok(Value::Undefined)
}

/// `N.registerBusyHook(fn)`: whether the realm has a database open.
fn n_register_busy_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == "storageBusy"));
    st.realm_hooks.push((realm, "storageBusy".into(), c.arg(0)));
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ events

fn op_result_value(vm: &mut Vm, r: OpResult) -> Value {
    let (tag, v) = match r {
        OpResult::Done => ("done", Value::Undefined),
        OpResult::Key(k) => ("key", array_buffer(vm, k)),
        OpResult::Item(v) => (
            "item",
            match v {
                Some(b) => array_buffer(vm, b),
                None => Value::Undefined,
            },
        ),
        OpResult::Record(rec) => (
            "item",
            match rec {
                Some((k, v)) => {
                    let k = array_buffer(vm, k);
                    let v = array_buffer(vm, v);
                    Value::Object(vm.new_array(vec![k, v]))
                }
                None => Value::Undefined,
            },
        ),
        OpResult::Records(list) => {
            let items = list
                .into_iter()
                .map(|(k, v)| {
                    let k = array_buffer(vm, k);
                    let v = array_buffer(vm, v);
                    Value::Object(vm.new_array(vec![k, v]))
                })
                .collect();
            ("list", Value::Object(vm.new_array(items)))
        }
        OpResult::Triples(list) => {
            let items = list
                .into_iter()
                .map(|(k, p, v)| {
                    let k = array_buffer(vm, k);
                    let p = array_buffer(vm, p);
                    let v = array_buffer(vm, v);
                    Value::Object(vm.new_array(vec![k, p, v]))
                })
                .collect();
            ("list", Value::Object(vm.new_array(items)))
        }
        OpResult::List(list) => {
            let items = list.into_iter().map(|b| array_buffer(vm, b)).collect();
            ("list", Value::Object(vm.new_array(items)))
        }
        OpResult::Count(n) => ("count", Value::Number(n as f64)),
        OpResult::Cursor(rec) => (
            "cursor",
            match rec {
                Some(rec) => {
                    let k = array_buffer(vm, rec.key);
                    let p = array_buffer(vm, rec.primary_key);
                    let v = match rec.value {
                        Some(b) => array_buffer(vm, b),
                        None => Value::Undefined,
                    };
                    Value::Object(vm.new_array(vec![k, p, v]))
                }
                None => Value::Null,
            },
        ),
        OpResult::Error(name, message) => {
            let e = Value::Object(vm.new_array(vec![Value::str(&name), Value::str(&message)]));
            ("error", e)
        }
    };
    Value::Object(vm.new_array(vec![Value::str(tag), v]))
}

fn schema_value(_vm: &mut Vm, stores: Vec<rustomium_storage::protocol::StoreSchema>) -> Value {
    Value::str(&serde_json::to_string(&stores).unwrap_or_else(|_| "[]".into()))
}

fn event_value(vm: &mut Vm, e: Event) -> Value {
    let n = |x: u64| Value::Number(x as f64);
    let opt_n = |x: Option<u64>| x.map_or(Value::Null, |v| Value::Number(v as f64));
    let items = match e {
        Event::Storage {
            origin,
            area,
            key,
            old,
            new,
            url,
            source,
        } => vec![
            Value::str("storage"),
            Value::str(&origin),
            Value::str(if area == Area::Local {
                "local"
            } else {
                "session"
            }),
            opt_str(&key),
            opt_str(&old),
            opt_str(&new),
            Value::str(&url),
            n(source),
        ],
        Event::Opened {
            request,
            conn,
            version,
            old_version,
            upgrade,
            stores,
        } => {
            let s = schema_value(vm, stores);
            vec![
                Value::str("opened"),
                n(request),
                n(conn),
                n(version),
                n(old_version),
                opt_n(upgrade),
                s,
            ]
        }
        Event::RequestFailed {
            request,
            name,
            message,
        } => vec![
            Value::str("failed"),
            n(request),
            Value::str(&name),
            Value::str(&message),
        ],
        Event::Blocked {
            request,
            old_version,
            new_version,
        } => vec![
            Value::str("blocked"),
            n(request),
            n(old_version),
            opt_n(new_version),
        ],
        Event::VersionChange {
            conn,
            old_version,
            new_version,
        } => vec![
            Value::str("versionchange"),
            n(conn),
            n(old_version),
            opt_n(new_version),
        ],
        Event::ForcedClose { conn } => vec![Value::str("forcedclose"), n(conn)],
        Event::Deleted {
            request,
            old_version,
        } => vec![Value::str("deleted"), n(request), n(old_version)],
        Event::Result {
            txn,
            request,
            result,
        } => {
            let r = op_result_value(vm, result);
            vec![Value::str("result"), n(txn), n(request), r]
        }
        Event::TxnDone { txn, error } => {
            let err = match error {
                Some((name, message)) => {
                    Value::Object(vm.new_array(vec![Value::str(&name), Value::str(&message)]))
                }
                None => Value::Null,
            };
            vec![Value::str("txndone"), n(txn), err]
        }
        // Handled by `locks::deliver`.
        Event::LockGranted { .. }
        | Event::LockNotAvailable { .. }
        | Event::LockStolen { .. }
        | Event::LockSnapshot { .. } => Vec::new(),
    };
    Value::Object(vm.new_array(items))
}

/// Turns the backend's pending events into tasks (one per event and
/// window realm). Called by the event loop and after every request.
/// Returns whether anything was queued.
pub fn pump(vm: &mut Vm) -> bool {
    let Some(b) = backend(vm) else {
        return false;
    };
    let mut any = false;
    while let Some(event) = b.poll_event() {
        // Web Locks answers go to the realm that asked.
        if crate::locks::deliver(vm, &event) {
            any = true;
            continue;
        }
        // Window realms load the storage prelude lazily: those that have
        // not yet load it now, to take the event (`storage` listeners need
        // no use of the API first).
        let windows: Vec<oxide_js::vm::RealmId> =
            env(vm).windows.borrow().iter().map(|w| w.realm).collect();
        let saved = vm.realm;
        for realm in windows {
            vm.realm = realm;
            crate::workers::lazy::load(vm, crate::workers::lazy::Lazy::WindowStorage);
        }
        vm.realm = saved;
        let env = env(vm);
        let hooks: Vec<(oxide_js::vm::RealmId, Value)> = env
            .state
            .borrow()
            .realm_hooks
            .iter()
            .filter(|(_, n, _)| n == "storageEvent")
            .map(|(r, _, f)| (*r, f.clone()))
            .collect();
        if hooks.is_empty() {
            continue;
        }
        let saved = vm.realm;
        for (realm, hook) in hooks {
            vm.realm = realm;
            let v = event_value(vm, event.clone());
            vm.realm = saved;
            queue(vm, hook, vec![v]);
        }
        any = true;
    }
    any
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("available", 0, n_available),
    ("origin", 0, n_origin),
    ("nextId", 0, n_next_id),
    ("storage", 7, n_storage),
    ("cache", 6, n_cache),
    ("query", 3, n_query),
    ("idb", 5, n_idb),
    ("op", 13, n_op),
    ("queueTask", 1, n_queue_task),
    ("microtasks", 0, n_microtasks),
    ("registerHook", 1, n_register_hook),
    ("registerBusyHook", 1, n_register_busy_hook),
    ("sealedBytes", 1, crate::crypto::n_sealed_bytes),
    ("sealedFromBytes", 1, crate::crypto::n_sealed_from_bytes),
];

/// Runs [`STORAGE_PRELUDE`] in the current realm.
pub(crate) fn install_storage_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:storage", STORAGE_PRELUDE, NATIVES);
}
