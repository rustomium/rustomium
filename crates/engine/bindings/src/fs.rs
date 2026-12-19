//! The File System Standard (<https://fs.spec.whatwg.org/>) and File System
//! Access (<https://wicg.github.io/file-system-access/>): the native half of
//! [`FS_PRELUDE`].
//!
//! Handles name entries by root and path; every operation is a
//! [`Call::Fs`] to the storage service, which checks the storage key and
//! the grants ([`rustomium_storage::fs`]). Synchronous access handles
//! (dedicated workers) keep the open file the service handed to this
//! process and read and write it directly; they ask the service before
//! growing the file (the quota check) and for `flush()`. Without such a
//! file every call goes through the service.
//!
//! The pickers (`showOpenFilePicker()` and friends) ask the browser
//! ([`crate::browser::BrowserRequest::PickFiles`]), which shows the dialog
//! and makes the grants.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::rc::Rc;

use oxide_js::vm::object::ObjectKind;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_storage::StorageBackend;
use rustomium_storage::protocol::{AccessMode, Call, FsKind, FsOp, FsRoot, Reply};

use crate::storage::{
    backend, element, failure, length, no_backend, ok, reply_value, string, uint,
};

/// The script-facing implementation, in JavaScript.
pub const FS_PRELUDE: &str = include_str!("fs.js");

/// The globals of [`FS_PRELUDE`] in window realms.
pub const WINDOW_GLOBALS: &[&str] = &[
    "FileSystemHandle",
    "FileSystemFileHandle",
    "FileSystemDirectoryHandle",
    "FileSystemWritableFileStream",
    "showOpenFilePicker",
    "showSaveFilePicker",
    "showDirectoryPicker",
    // The hook of `navigator.storage.getDirectory()` (storage.js).
    "__rustomiumFs",
];

/// The globals of [`FS_PRELUDE`] in worker realms.
pub const WORKER_GLOBALS: &[&str] = &[
    "FileSystemHandle",
    "FileSystemFileHandle",
    "FileSystemDirectoryHandle",
    "FileSystemWritableFileStream",
    // Dedicated workers only (the prelude defines it there).
    "FileSystemSyncAccessHandle",
    "__rustomiumFs",
];

/// Most names on a path (as the service accepts).
const MAX_DEPTH: u64 = rustomium_storage::protocol::MAX_PATH_DEPTH as u64;

fn root_arg(v: &Value) -> FsRoot {
    match v {
        Value::Number(n) if *n >= 1.0 && n.is_finite() => FsRoot::Picked(*n as u64),
        _ => FsRoot::Private,
    }
}

fn path_arg(vm: &mut Vm, v: &Value) -> JsResult<Vec<String>> {
    let n = length(vm, v)?.min(MAX_DEPTH);
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let e = element(vm, v, i)?;
        out.push(string(vm, &e)?);
    }
    Ok(out)
}

fn kind_arg(vm: &mut Vm, v: &Value) -> JsResult<FsKind> {
    Ok(if string(vm, v)? == "directory" {
        FsKind::Directory
    } else {
        FsKind::File
    })
}

fn current_origin(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<String> {
    let o = crate::storage::n_origin(vm, c)?;
    string(vm, &o)
}

/// The bytes `[offset, offset + length)` of the `ArrayBuffer` (or
/// `SharedArrayBuffer`) `buf`.
fn slice(vm: &Vm, buf: &Value, offset: u64, length: u64) -> Option<Vec<u8>> {
    let Value::Object(o) = buf else { return None };
    let ObjectKind::ArrayBuffer(b) = &vm.obj_for_kind(*o).kind else {
        return None;
    };
    let bytes = b.bytes.get()?;
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    bytes.get(start..end).map(<[u8]>::to_vec)
}

/// Copies `data` into `buf` at `offset` (as much as fits).
fn fill(vm: &mut Vm, buf: &Value, offset: u64, data: &[u8]) -> usize {
    let Value::Object(o) = buf else { return 0 };
    let ObjectKind::ArrayBuffer(b) = &mut vm.obj_mut(*o).kind else {
        return 0;
    };
    let Some(bytes) = b.bytes.get_mut() else {
        return 0;
    };
    let Ok(start) = usize::try_from(offset) else {
        return 0;
    };
    if start >= bytes.len() {
        return 0;
    }
    let n = data.len().min(bytes.len() - start);
    bytes[start..start + n].copy_from_slice(&data[..n]);
    n
}

fn call(vm: &mut Vm, b: &Rc<dyn StorageBackend>, origin: String, op: FsOp) -> Value {
    let reply = b.call(Call::Fs { origin, op });
    reply_value(vm, reply)
}

/// `N.fs(op, root, path, a, b, c, d)` → `[true, value]` or `[false, name,
/// message]`. Stream operations name the stream in `root`.
fn n_fs(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(no_backend(vm));
    };
    let origin = current_origin(vm, c)?;
    if origin == "null" {
        return Ok(failure(
            vm,
            "SecurityError",
            "The file system is not available in this context.",
        ));
    }
    let what = string(vm, &c.arg(0))?;
    let root = root_arg(&c.arg(1));
    let path_v = c.arg(2);
    let (a, bb, cc, d) = (c.arg(3), c.arg(4), c.arg(5), c.arg(6));
    let id = uint(vm, &c.arg(1))?;
    let op = match what.as_str() {
        "resolve" => FsOp::Resolve {
            root,
            path: path_arg(vm, &path_v)?,
            kind: kind_arg(vm, &a)?,
        },
        "child" => FsOp::Child {
            root,
            path: path_arg(vm, &path_v)?,
            name: string(vm, &a)?,
            kind: kind_arg(vm, &bb)?,
            create: cc.to_boolean(),
        },
        "remove" => FsOp::Remove {
            root,
            path: path_arg(vm, &path_v)?,
            name: match a {
                Value::Undefined | Value::Null => None,
                v => Some(string(vm, &v)?),
            },
            recursive: bb.to_boolean(),
        },
        "list" => FsOp::List {
            root,
            path: path_arg(vm, &path_v)?,
        },
        "move" => FsOp::Move {
            root,
            path: path_arg(vm, &path_v)?,
            kind: kind_arg(vm, &a)?,
            to: match bb {
                Value::Undefined | Value::Null => None,
                ref v => Some((root_arg(v), path_arg(vm, &cc)?)),
            },
            name: string(vm, &d)?,
        },
        "read" => FsOp::Read {
            root,
            path: path_arg(vm, &path_v)?,
        },
        "same" => FsOp::SameEntry {
            root,
            path: path_arg(vm, &path_v)?,
            other_root: root_arg(&a),
            other_path: path_arg(vm, &bb)?,
        },
        "permission" => FsOp::Permission {
            root,
            write: a.to_boolean(),
        },
        "openWritable" => FsOp::OpenWritable {
            root,
            path: path_arg(vm, &path_v)?,
            keep: a.to_boolean(),
            exclusive: bb.to_boolean(),
        },
        // (id, _, buffer, offset, length, at)
        "write" => {
            let (off, len, at) = (uint(vm, &bb)?, uint(vm, &cc)?, uint(vm, &d)?);
            let Some(data) = slice(vm, &a, off, len) else {
                return Ok(failure(vm, "TypeError", "The buffer is detached."));
            };
            FsOp::WritableWrite { id, at, data }
        }
        "truncate" => FsOp::WritableTruncate {
            id,
            size: uint(vm, &a)?,
        },
        "close" => FsOp::WritableClose {
            id,
            commit: a.to_boolean(),
        },
        _ => return Ok(failure(vm, "NotSupportedError", "Unknown operation.")),
    };
    Ok(call(vm, &b, origin, op))
}

// ------------------------------------------------------------ access handles

/// An open synchronous access handle of this thread (a dedicated worker).
struct Sah {
    service: u64,
    origin: String,
    /// The file itself (brokered by the service), else calls go through it.
    file: Option<File>,
    /// How large the file may grow before asking the service again.
    capacity: u64,
    backend: Rc<dyn StorageBackend>,
}

impl Sah {
    fn op(&self, op: FsOp) -> Reply {
        self.backend.call(Call::Fs {
            origin: self.origin.clone(),
            op,
        })
    }

    /// Makes room for the file to reach `size` bytes.
    fn reserve(&mut self, size: u64) -> Result<(), (String, String)> {
        if size <= self.capacity {
            return Ok(());
        }
        match self.op(FsOp::AccessCapacity {
            id: self.service,
            size,
        }) {
            Reply::Count(c) => {
                self.capacity = c;
                Ok(())
            }
            Reply::Error(n, m) => Err((n, m)),
            _ => Err(("InvalidStateError".into(), "Unexpected answer.".into())),
        }
    }
}

impl Drop for Sah {
    /// Closing (also when the worker ends) releases the lock.
    fn drop(&mut self) {
        self.file = None;
        let _ = self.op(FsOp::AccessClose { id: self.service });
    }
}

thread_local! {
    static SAH: RefCell<HashMap<u64, Sah>> = RefCell::new(HashMap::new());
}

fn closed(vm: &mut Vm) -> Value {
    failure(vm, "InvalidStateError", "The access handle is closed.")
}

/// `N.sahOpen(root, path, mode)` → `[true, id]`.
fn n_sah_open(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(b) = backend(vm) else {
        return Ok(no_backend(vm));
    };
    let origin = current_origin(vm, c)?;
    let root = root_arg(&c.arg(0));
    let path = path_arg(vm, &c.arg(1))?;
    let mode = match string(vm, &c.arg(2))?.as_str() {
        "read-only" => AccessMode::ReadOnly,
        "readwrite-unsafe" => AccessMode::ReadWriteUnsafe,
        _ => AccessMode::ReadWrite,
    };
    let reply = b.call(Call::Fs {
        origin: origin.clone(),
        op: FsOp::OpenAccess { root, path, mode },
    });
    let Reply::FsAccess { id, size, file } = reply else {
        return Ok(reply_value(vm, reply));
    };
    let file = file.and_then(|t| rustomium_storage::fs::claim_open_file(t).ok());
    let local = crate::storage::n_next_id(vm, c)?;
    let key = uint(vm, &local)?;
    SAH.with(|m| {
        m.borrow_mut().insert(
            key,
            Sah {
                service: id,
                origin,
                file,
                capacity: size,
                backend: b,
            },
        )
    });
    Ok(ok(vm, Value::Number(key as f64)))
}

fn with_sah<R>(id: u64, f: impl FnOnce(&mut Sah) -> R) -> Option<R> {
    SAH.with(|m| m.borrow_mut().get_mut(&id).map(f))
}

/// `N.sahRead(id, buffer, offset, length, at)` → `[true, bytesRead]`.
fn n_sah_read(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let (off, len, at) = (
        uint(vm, &c.arg(2))?,
        uint(vm, &c.arg(3))?,
        uint(vm, &c.arg(4))?,
    );
    let len = len.min(rustomium_storage::fs::MAX_READ);
    let r = with_sah(id, |s| match &s.file {
        Some(f) => rustomium_storage::fs::read_at(f, at, len as usize)
            .map_err(|e| ("InvalidStateError".to_owned(), e.to_string())),
        None => match s.op(FsOp::AccessRead {
            id: s.service,
            at,
            len,
        }) {
            Reply::Bytes(b) => Ok(b),
            Reply::Error(n, m) => Err((n, m)),
            _ => Err(("InvalidStateError".into(), "Unexpected answer.".into())),
        },
    });
    Ok(match r {
        None => closed(vm),
        Some(Err((n, m))) => failure(vm, &n, &m),
        Some(Ok(data)) => {
            let n = fill(vm, &c.arg(1), off, &data);
            ok(vm, Value::Number(n as f64))
        }
    })
}

/// `N.sahWrite(id, buffer, offset, length, at)` → `[true, bytesWritten]`.
fn n_sah_write(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let (off, len, at) = (
        uint(vm, &c.arg(2))?,
        uint(vm, &c.arg(3))?,
        uint(vm, &c.arg(4))?,
    );
    let Some(data) = slice(vm, &c.arg(1), off, len) else {
        return Ok(failure(vm, "TypeError", "The buffer is detached."));
    };
    let r = with_sah(id, |s| {
        if s.file.is_some() {
            s.reserve(at.saturating_add(data.len() as u64))?;
            let f = s
                .file
                .as_ref()
                .ok_or_else(|| ("InvalidStateError".to_owned(), "closed".to_owned()))?;
            rustomium_storage::fs::write_at(f, at, &data)
                .map(|()| data.len() as u64)
                .map_err(|e| ("InvalidStateError".to_owned(), e.to_string()))
        } else {
            match s.op(FsOp::AccessWrite {
                id: s.service,
                at,
                data: data.clone(),
            }) {
                Reply::Count(n) => Ok(n),
                Reply::Error(n, m) => Err((n, m)),
                _ => Err(("InvalidStateError".into(), "Unexpected answer.".into())),
            }
        }
    });
    Ok(match r {
        None => closed(vm),
        Some(Err((n, m))) => failure(vm, &n, &m),
        Some(Ok(n)) => ok(vm, Value::Number(n as f64)),
    })
}

/// `N.sahTruncate(id, size)`.
fn n_sah_truncate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let size = uint(vm, &c.arg(1))?;
    let r = with_sah(id, |s| {
        if s.file.is_some() {
            s.reserve(size)?;
            let f = s
                .file
                .as_ref()
                .ok_or_else(|| ("InvalidStateError".to_owned(), "closed".to_owned()))?;
            f.set_len(size)
                .map_err(|e| ("InvalidStateError".to_owned(), e.to_string()))
        } else {
            match s.op(FsOp::AccessTruncate {
                id: s.service,
                size,
            }) {
                Reply::Ok => Ok(()),
                Reply::Error(n, m) => Err((n, m)),
                _ => Err(("InvalidStateError".into(), "Unexpected answer.".into())),
            }
        }
    });
    Ok(match r {
        None => closed(vm),
        Some(Err((n, m))) => failure(vm, &n, &m),
        Some(Ok(())) => ok(vm, Value::Undefined),
    })
}

/// `N.sahSize(id)` → `[true, size]`.
fn n_sah_size(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let r = with_sah(id, |s| match &s.file {
        Some(f) => f.metadata().map(|m| m.len()).map_err(|e| e.to_string()),
        None => match s.op(FsOp::AccessSize { id: s.service }) {
            Reply::Count(n) => Ok(n),
            Reply::Error(_, m) => Err(m),
            _ => Err("Unexpected answer.".into()),
        },
    });
    Ok(match r {
        None => closed(vm),
        Some(Err(m)) => failure(vm, "InvalidStateError", &m),
        Some(Ok(n)) => ok(vm, Value::Number(n as f64)),
    })
}

/// `N.sahFlush(id)`: the service flushes its handle to the same file.
fn n_sah_flush(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let r = with_sah(id, |s| s.op(FsOp::AccessFlush { id: s.service }));
    Ok(match r {
        None => closed(vm),
        Some(reply) => reply_value(vm, reply),
    })
}

/// `N.sahClose(id)`.
fn n_sah_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = uint(vm, &c.arg(0))?;
    let sah = SAH.with(|m| m.borrow_mut().remove(&id));
    drop(sah);
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ pickers

/// The document's origin if it may show a picker: a tuple origin, the
/// top-level document's (Chrome refuses cross-origin frames).
fn picker_origin(vm: &Vm) -> Option<String> {
    let (origin, top) = crate::browser::document_origins(vm);
    let origin = crate::frames::display_origin(&origin).to_owned();
    let top = crate::frames::display_origin(&top).to_owned();
    (origin == top && !origin.starts_with("null") && !origin.is_empty()).then_some(origin)
}

/// `N.pickAllowed()`: whether this document may show a picker.
fn n_pick_allowed(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(picker_origin(vm).is_some()))
}

/// `N.pick(kind, json, startRoot, startPath, callback)`: shows a picker
/// (`open`, `open-multiple`, `save`, `directory`); `json` holds the
/// validated options (`types`, `acceptAll`, `startIn`, `id`,
/// `suggestedName`, `write`). `callback(json)` gets `{entries}` or
/// `{error: [name, message]}`. Returns whether it went to the browser.
fn n_pick(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_storage::protocol::{PickKind, PickRequest};
    let Some(origin) = picker_origin(vm) else {
        return Ok(Value::Bool(false));
    };
    let kind = string(vm, &c.arg(0))?;
    let json = string(vm, &c.arg(1))?;
    let Ok(o) = serde_json::from_str::<serde_json::Value>(&json) else {
        return Ok(Value::Bool(false));
    };
    let text = |k: &str| o.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let kind = match kind.as_str() {
        "open" => PickKind::Open { multiple: false },
        "open-multiple" => PickKind::Open { multiple: true },
        "save" => PickKind::Save(text("suggestedName")),
        "directory" => PickKind::Directory,
        _ => return Ok(Value::Bool(false)),
    };
    let types = o
        .get("types")
        .and_then(|t| t.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|t| {
                    let d = t.get(0)?.as_str()?.to_owned();
                    let a = t
                        .get(1)?
                        .as_array()?
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect();
                    Some((d, a))
                })
                .collect()
        })
        .unwrap_or_default();
    let start_in_entry = match c.arg(2) {
        Value::Number(n) if n >= 1.0 && n.is_finite() => Some((n as u64, path_arg(vm, &c.arg(3))?)),
        _ => None,
    };
    let request = PickRequest {
        origin,
        kind,
        types,
        accept_all: o.get("acceptAll").and_then(|v| v.as_bool()).unwrap_or(true),
        start_in: text("startIn"),
        start_in_entry,
        id: text("id"),
        write: o.get("write").and_then(|v| v.as_bool()).unwrap_or(false),
    };
    if !request.valid() {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        crate::browser::BrowserRequest::PickEntries(request),
        c.arg(4),
    )))
}

/// `N.requestWrite(grant, directory, callback)`: asks the user to let the
/// page change a picked entry; `callback(state)`. Returns whether it went.
fn n_request_write(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(origin) = picker_origin(vm) else {
        return Ok(Value::Bool(false));
    };
    let grant = uint(vm, &c.arg(0))?;
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        crate::browser::BrowserRequest::FsWrite { origin, grant },
        c.arg(2),
    )))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("available", 0, crate::storage::n_available),
    ("origin", 0, crate::storage::n_origin),
    ("fs", 7, n_fs),
    ("sahOpen", 3, n_sah_open),
    ("sahRead", 5, n_sah_read),
    ("sahWrite", 5, n_sah_write),
    ("sahTruncate", 2, n_sah_truncate),
    ("sahSize", 1, n_sah_size),
    ("sahFlush", 1, n_sah_flush),
    ("sahClose", 1, n_sah_close),
    ("activation", 1, crate::browser::n_activation),
    ("pickAllowed", 0, n_pick_allowed),
    ("pick", 5, n_pick),
    ("requestWrite", 3, n_request_write),
];

/// Runs [`FS_PRELUDE`] in the current realm.
pub(crate) fn install_fs_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:fs", FS_PRELUDE, NATIVES);
}
