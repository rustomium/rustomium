//! The storage service's IPC protocol.
//!
//! The service ([`ProcessKind::Storage`](rustomium_ipc::ProcessKind::Storage))
//! has one **control connection** (the browser's) and one **site-locked
//! connection** per renderer, opened by the browser with
//! [`ToStorage::Connect`] exactly like the network service's
//! ([`rustomium_net::site_lock`]). On a renderer connection every message
//! names the origin it acts for (directly, or through an IndexedDB
//! connection opened for an origin), and the service rejects origins
//! outside the connection's [`SiteLock`]: the connection is closed and the
//! browser terminates the renderer.
//!
//! Two kinds of requests:
//!
//! - [`ToStorage::Call`]: synchronous operations (Web Storage, the Cache
//!   API, quota queries), answered by one [`FromStorage::Reply`];
//! - [`ToStorage::Post`]: IndexedDB requests, answered later by
//!   [`FromStorage::Event`]s (results, transaction completion, version
//!   change notifications), so a transaction waiting for another renderer
//!   never blocks a renderer thread.

use rustomium_ipc::{Validate, ValidationError};
use rustomium_net::SiteLock;
use serde::{Deserialize, Serialize};

use crate::idb::KeyPath;

/// Identifies a renderer connection (chosen by the browser).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConnectionId(pub u64);

/// Longest origin accepted.
pub const MAX_ORIGIN: usize = 2048;
/// Longest Web Storage key or value accepted (larger ones exceed the quota anyway).
pub const MAX_STRING: usize = 16 * 1024 * 1024;
/// Longest IndexedDB name (database, store, index) accepted.
pub const MAX_NAME: usize = 64 * 1024;
/// Largest IndexedDB value or Cache API body accepted in one message.
pub const MAX_BLOB: usize = 256 * 1024 * 1024;
/// Most entries in one batch.
pub const MAX_ITEMS: usize = 100_000;
/// Most names on a file system path.
pub const MAX_PATH_DEPTH: usize = 1024;

/// What a File System Access picker shows
/// (`showOpenFilePicker()`, `showSaveFilePicker()`, `showDirectoryPicker()`).
/// The renderer validated the options as the spec says; the browser shows
/// the dialog, checks what the user picked and makes the grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickRequest {
    /// The requesting document's origin (the browser checks it is the
    /// tab's top-level origin).
    pub origin: String,
    /// The picker.
    pub kind: PickKind,
    /// File types: a description and accepted MIME types and extensions
    /// (`.txt`).
    pub types: Vec<(String, Vec<String>)>,
    /// Offer "All files" too.
    pub accept_all: bool,
    /// Where to start: a well-known directory (`documents`), or empty.
    pub start_in: String,
    /// Or the entry of a handle (grant, path inside it).
    pub start_in_entry: Option<(u64, Vec<String>)>,
    /// The picker's id (remembers its last directory); may be empty.
    pub id: String,
    /// A directory picker asks for write access too (`mode: 'readwrite'`).
    pub write: bool,
}

/// The kind of picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickKind {
    /// Open file(s).
    Open {
        /// Several files.
        multiple: bool,
    },
    /// Save a file (`suggestedName`, may be empty).
    Save(String),
    /// A directory.
    Directory,
}

/// Most file types of a picker, and accepted MIME types and extensions
/// of each.
pub const MAX_PICK_TYPES: usize = 64;

/// A picked file or directory: its grant and name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickedEntry {
    /// The grant ([`FsRoot::Picked`]).
    pub grant: u64,
    /// Its name.
    pub name: String,
    /// A directory.
    pub directory: bool,
}

impl PickRequest {
    /// Size limits (the renderer validated the contents).
    pub fn valid(&self) -> bool {
        let short = |s: &str| s.len() <= 1024;
        short(&self.origin)
            && short(&self.start_in)
            && self.id.len() <= 32
            && self.types.len() <= MAX_PICK_TYPES
            && self.types.iter().all(|(d, a)| {
                short(d) && a.len() <= MAX_PICK_TYPES && a.iter().all(|x| x.len() <= 256)
            })
            && self
                .start_in_entry
                .as_ref()
                .is_none_or(|(_, p)| p.len() <= MAX_PATH_DEPTH && p.iter().all(|n| short(n)))
            && match &self.kind {
                PickKind::Save(name) => name.len() <= 4096,
                _ => true,
            }
    }
}

/// A Web Storage area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Area {
    /// `localStorage`: persistent, per origin.
    Local,
    /// `sessionStorage`: per tab (session namespace) and origin.
    Session,
}

/// A Web Storage operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageOp {
    /// `length`.
    Length,
    /// `key(index)`.
    Key(u32),
    /// `getItem(key)`.
    Get(String),
    /// All keys, in `key()` order (supported property names).
    Keys,
    /// `setItem(key, value)`.
    Set(String, String),
    /// `removeItem(key)`.
    Remove(String),
    /// `clear()`.
    Clear,
}

/// A request of the Cache API (<https://w3c.github.io/ServiceWorker/#cache-interface>).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheRequest {
    /// URL without fragment.
    pub url: String,
    /// Method.
    pub method: String,
    /// Header list (lower-case names).
    pub headers: Vec<(String, String)>,
}

/// A response stored in the Cache API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheResponse {
    /// Status.
    pub status: u16,
    /// Status text.
    pub status_text: String,
    /// Header list.
    pub headers: Vec<(String, String)>,
    /// Response type (`basic`, `cors`, `default`, `opaque`).
    pub kind: String,
    /// Response URL (last of the URL list), may be empty.
    pub url: String,
    /// Body bytes.
    pub body: Vec<u8>,
}

/// Matching options (<https://w3c.github.io/ServiceWorker/#dictdef-cachequeryoptions>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QueryOptions {
    /// `ignoreSearch`.
    pub ignore_search: bool,
    /// `ignoreMethod`.
    pub ignore_method: bool,
    /// `ignoreVary`.
    pub ignore_vary: bool,
}

/// A Cache API operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheOp {
    /// `caches.open(name)` (creates the cache).
    Open(String),
    /// `caches.has(name)`.
    Has(String),
    /// `caches.delete(name)`.
    Delete(String),
    /// `caches.keys()`.
    Names,
    /// `match`/`matchAll` in one cache (`Some`) or all caches in creation
    /// order (`None`); `request: None` matches everything.
    Match {
        /// Cache name.
        cache: Option<String>,
        /// The request to match.
        request: Option<CacheRequest>,
        /// Options.
        options: QueryOptions,
        /// Return only the first match.
        first: bool,
    },
    /// `put`/`add`/`addAll`: stores all entries atomically.
    Put {
        /// Cache name.
        cache: String,
        /// Entries.
        entries: Vec<(CacheRequest, CacheResponse)>,
    },
    /// `cache.delete(request)`.
    DeleteEntries {
        /// Cache name.
        cache: String,
        /// The request.
        request: CacheRequest,
        /// Options.
        options: QueryOptions,
    },
    /// `cache.keys(request?)`.
    Keys {
        /// Cache name.
        cache: String,
        /// The request to match.
        request: Option<CacheRequest>,
        /// Options.
        options: QueryOptions,
    },
}

/// The tree a file system entry is in ([`crate::fs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FsRoot {
    /// The origin private file system of the request's storage key.
    Private,
    /// A file or directory the user picked (a grant the browser made for
    /// the storage key).
    Picked(u64),
}

/// The kind of a file system entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FsKind {
    /// A file.
    File,
    /// A directory.
    Directory,
}

/// The lock mode of a synchronous access handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    /// `readwrite` (exclusive).
    ReadWrite,
    /// `read-only` (shared with other read-only handles).
    ReadOnly,
    /// `readwrite-unsafe` (shared with other such handles).
    ReadWriteUnsafe,
}

/// A file system operation (see [`crate::fs`]). Entries are named by their
/// root and the names below it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FsOp {
    /// The entry exists and has `kind`.
    Resolve {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// Kind.
        kind: FsKind,
    },
    /// `getFileHandle`/`getDirectoryHandle` of directory `path`.
    Child {
        /// Root.
        root: FsRoot,
        /// The directory.
        path: Vec<String>,
        /// The child's name.
        name: String,
        /// The child's kind.
        kind: FsKind,
        /// `create`.
        create: bool,
    },
    /// `removeEntry(name)` of directory `path`, or `remove()` of `path`
    /// itself (`name: None`).
    Remove {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// The child to remove.
        name: Option<String>,
        /// `recursive`.
        recursive: bool,
    },
    /// The children of directory `path` ([`Reply::FsEntries`]).
    List {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
    },
    /// `move()`: to directory `to` (`None`: the same) under `name`.
    Move {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// Kind of the entry.
        kind: FsKind,
        /// The destination directory.
        to: Option<(FsRoot, Vec<String>)>,
        /// The new name.
        name: String,
    },
    /// `getFile()` ([`Reply::FsFile`]).
    Read {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
    },
    /// `isSameEntry()` ([`Reply::Bool`]).
    SameEntry {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// The other root.
        other_root: FsRoot,
        /// The other path.
        other_path: Vec<String>,
    },
    /// `queryPermission()` ([`Reply::Value`]: `granted`, `prompt`, `denied`).
    Permission {
        /// Root.
        root: FsRoot,
        /// `mode: "readwrite"`.
        write: bool,
    },
    /// `createWritable()` ([`Reply::FsStream`]).
    OpenWritable {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// `keepExistingData`.
        keep: bool,
        /// `mode: "exclusive"` (else `siloed`).
        exclusive: bool,
    },
    /// Writes to a stream's swap file.
    WritableWrite {
        /// Stream.
        id: u64,
        /// Position.
        at: u64,
        /// Bytes.
        data: Vec<u8>,
    },
    /// Truncates (or extends) a stream's swap file.
    WritableTruncate {
        /// Stream.
        id: u64,
        /// New size.
        size: u64,
    },
    /// Closes a stream: commits (replaces the file) or aborts.
    WritableClose {
        /// Stream.
        id: u64,
        /// Commit.
        commit: bool,
    },
    /// `createSyncAccessHandle()` ([`Reply::FsAccess`]).
    OpenAccess {
        /// Root.
        root: FsRoot,
        /// Path.
        path: Vec<String>,
        /// Lock mode.
        mode: AccessMode,
    },
    /// Reads through the service ([`Reply::Bytes`]).
    AccessRead {
        /// Handle.
        id: u64,
        /// Position.
        at: u64,
        /// Most bytes.
        len: u64,
    },
    /// Writes through the service ([`Reply::Count`]).
    AccessWrite {
        /// Handle.
        id: u64,
        /// Position.
        at: u64,
        /// Bytes.
        data: Vec<u8>,
    },
    /// Truncates (or extends) through the service.
    AccessTruncate {
        /// Handle.
        id: u64,
        /// New size.
        size: u64,
    },
    /// `flush()`.
    AccessFlush {
        /// Handle.
        id: u64,
    },
    /// `getSize()` through the service ([`Reply::Count`]).
    AccessSize {
        /// Handle.
        id: u64,
    },
    /// A brokered handle may grow its file to `size` ([`Reply::Count`]:
    /// the size it may now reach).
    AccessCapacity {
        /// Handle.
        id: u64,
        /// The size needed.
        size: u64,
    },
    /// `close()`.
    AccessClose {
        /// Handle.
        id: u64,
    },
}

impl FsOp {
    /// The paths the operation names.
    fn paths(&self) -> Vec<&[String]> {
        match self {
            FsOp::Resolve { path, .. }
            | FsOp::Child { path, .. }
            | FsOp::Remove { path, .. }
            | FsOp::List { path, .. }
            | FsOp::Read { path, .. }
            | FsOp::OpenWritable { path, .. }
            | FsOp::OpenAccess { path, .. } => vec![path],
            FsOp::Move { path, to, .. } => {
                let mut v: Vec<&[String]> = vec![path];
                if let Some((_, p)) = to {
                    v.push(p);
                }
                v
            }
            FsOp::SameEntry {
                path, other_path, ..
            } => vec![path, other_path],
            _ => Vec::new(),
        }
    }
}

/// A synchronous request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Call {
    /// A Web Storage operation. Changes are reported to other documents of
    /// the origin as [`Event::Storage`] (with `url` and `source`).
    Storage {
        /// The document's origin.
        origin: String,
        /// The area.
        area: Area,
        /// The operation.
        op: StorageOp,
        /// The document URL (for `storage` events).
        url: String,
        /// The document (renderer-chosen id, echoed in events so the
        /// renderer can skip the document that made the change).
        source: u64,
    },
    /// A Cache API operation.
    Cache {
        /// The origin.
        origin: String,
        /// The operation.
        op: CacheOp,
    },
    /// `indexedDB.databases()`.
    Databases {
        /// The origin.
        origin: String,
    },
    /// `navigator.storage.estimate()`.
    Estimate {
        /// The origin.
        origin: String,
    },
    /// `navigator.storage.persist()` (`true`) or `persisted()` (`false`).
    Persist {
        /// The origin.
        origin: String,
        /// Request persistence (else only query).
        request: bool,
    },
    /// Browser only: deletes site data (all origins, or the listed ones)
    /// modified since `since` (ms since the epoch; `None`: everything).
    ClearSiteData {
        /// Lower bound of the time range.
        since: Option<i64>,
        /// Only these origins.
        origins: Option<Vec<String>>,
    },
    /// Browser only: copies a session namespace (`window.open`).
    CloneSession {
        /// Source namespace.
        from: u64,
        /// New namespace.
        to: u64,
    },
    /// Browser only: forgets a session namespace (tab closed).
    DropSession(u64),
    /// Browser only: origins with stored data and their usage in bytes.
    Usage,
    /// A service worker registration operation (see
    /// [`crate::service_workers`]).
    ServiceWorkers {
        /// The origin.
        origin: String,
        /// The operation.
        op: crate::service_workers::SwOp,
    },
    /// A file system operation ([`crate::fs`]).
    Fs {
        /// The origin.
        origin: String,
        /// The operation.
        op: FsOp,
    },
    /// Browser only: the user picked `path` for `origin` (a top-level
    /// document's): answers [`Reply::Count`] with the grant id
    /// ([`FsRoot::Picked`]).
    FsGrant {
        /// The origin.
        origin: String,
        /// The picked file or directory (absolute).
        path: String,
        /// A directory (else a file).
        directory: bool,
        /// Write permission too (a save picker, or the user allowed it).
        write: bool,
    },
    /// Browser only: gives (or takes back) a grant's write permission.
    FsSetWrite {
        /// The origin.
        origin: String,
        /// The grant.
        grant: u64,
        /// Write permission.
        write: bool,
    },
    /// Browser only: the path of a grant ([`Reply::Value`]; `None`: no
    /// such grant for the origin).
    FsGrantPath {
        /// The origin.
        origin: String,
        /// The grant.
        grant: u64,
    },
}

/// The answer to a [`Call`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    /// Done.
    Ok,
    /// A boolean answer.
    Bool(bool),
    /// A count.
    Count(u64),
    /// A string or nothing.
    Value(Option<String>),
    /// Strings (keys, cache names).
    Strings(Vec<String>),
    /// Database names and versions.
    Databases(Vec<(String, u64)>),
    /// Cache matches.
    Responses(Vec<(CacheRequest, CacheResponse)>),
    /// Cache keys.
    Requests(Vec<CacheRequest>),
    /// Usage and quota in bytes.
    Estimate {
        /// Bytes used.
        usage: u64,
        /// Bytes available.
        quota: u64,
    },
    /// Usage per origin.
    Usage(Vec<(String, u64)>),
    /// The entries of a directory, sorted by name.
    FsEntries(Vec<(String, FsKind)>),
    /// A file's contents (`getFile()`).
    FsFile {
        /// The bytes.
        data: Vec<u8>,
        /// Last modification (ms since the epoch).
        modified_ms: i64,
    },
    /// Bytes read.
    Bytes(Vec<u8>),
    /// A writable stream was opened.
    FsStream {
        /// Its id.
        id: u64,
        /// The size of its swap file (the file's, with `keepExistingData`).
        size: u64,
    },
    /// A synchronous access handle was opened.
    FsAccess {
        /// Its id.
        id: u64,
        /// The file's size.
        size: u64,
        /// The renderer's own handle to the open file, if the service
        /// could hand it over (else every call goes through the service).
        file: Option<rustomium_ipc::os::TransferToken>,
    },
    /// The operation failed with a `DOMException` name (`QuotaExceededError`,
    /// `SecurityError`, `InvalidStateError`, …) and message.
    Error(String, String),
}

/// A key range (encoded keys, see [`crate::idb::key`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeyRange {
    /// Lower bound.
    pub lower: Option<Vec<u8>>,
    /// Upper bound.
    pub upper: Option<Vec<u8>>,
    /// The lower bound is excluded.
    pub lower_open: bool,
    /// The upper bound is excluded.
    pub upper_open: bool,
}

impl KeyRange {
    /// The range containing exactly `key`.
    pub fn only(key: Vec<u8>) -> KeyRange {
        KeyRange {
            lower: Some(key.clone()),
            upper: Some(key),
            ..KeyRange::default()
        }
    }
}

/// Transaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxnMode {
    /// `readonly`.
    ReadOnly,
    /// `readwrite`.
    ReadWrite,
    /// `versionchange` (only created by the service).
    VersionChange,
}

/// Cursor direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// `next`.
    Next,
    /// `nextunique`.
    NextUnique,
    /// `prev`.
    Prev,
    /// `prevunique`.
    PrevUnique,
}

/// What a get-style operation returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fetch {
    /// Values.
    Values,
    /// Primary keys.
    Keys,
    /// Records: key, primary key and value (`getAllRecords`).
    Records,
}

/// An IndexedDB operation inside a transaction. Stores and indexes are
/// named; names are resolved when the operation runs (operations run in
/// order, so renames earlier in the transaction apply).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdbOp {
    /// `createObjectStore`.
    CreateStore {
        /// Name.
        name: String,
        /// Key path.
        key_path: Option<KeyPath>,
        /// Key generator.
        auto_increment: bool,
    },
    /// `deleteObjectStore`.
    DeleteStore(String),
    /// Renames a store.
    RenameStore(String, String),
    /// `createIndex` (fails with `ConstraintError` if existing records
    /// violate `unique`; the transaction must then abort).
    CreateIndex {
        /// Store.
        store: String,
        /// Name.
        name: String,
        /// Key path.
        key_path: KeyPath,
        /// Unique.
        unique: bool,
        /// Multi-entry.
        multi_entry: bool,
    },
    /// `deleteIndex`.
    DeleteIndex(String, String),
    /// Renames an index of a store.
    RenameIndex(String, String, String),
    /// `put`/`add`. Result: the key.
    Put {
        /// Store.
        store: String,
        /// Serialized value ([`crate::idb::value`]).
        value: Vec<u8>,
        /// Out-of-line or extracted key; `None` to generate one.
        key: Option<Vec<u8>>,
        /// `put` (else `add`).
        overwrite: bool,
    },
    /// `delete(range)`.
    Delete(String, KeyRange),
    /// `clear()`.
    Clear(String),
    /// `get`/`getKey` (on an index: the first record in the range).
    Get {
        /// Store.
        store: String,
        /// Index.
        index: Option<String>,
        /// Range.
        range: KeyRange,
        /// Value or primary key.
        fetch: Fetch,
    },
    /// `getAll`/`getAllKeys`.
    GetAll {
        /// Store.
        store: String,
        /// Index.
        index: Option<String>,
        /// Range.
        range: KeyRange,
        /// Most results (0: all).
        count: u32,
        /// Values or primary keys.
        fetch: Fetch,
        /// Direction.
        direction: Direction,
    },
    /// `count`.
    Count {
        /// Store.
        store: String,
        /// Index.
        index: Option<String>,
        /// Range.
        range: KeyRange,
    },
    /// Moves a cursor: the `advance`-th record after `position` (the
    /// current key and primary key; `None` for the first record) in
    /// `range` and `direction`, at or after `key` (`continue(key)`) and
    /// `primary_key` (`continuePrimaryKey`).
    Cursor {
        /// Store.
        store: String,
        /// Index.
        index: Option<String>,
        /// Range.
        range: KeyRange,
        /// Direction.
        direction: Direction,
        /// Only keys (`openKeyCursor`).
        keys_only: bool,
        /// Current position (key, primary key).
        position: Option<(Vec<u8>, Vec<u8>)>,
        /// Target key.
        key: Option<Vec<u8>>,
        /// Target primary key (with `key`).
        primary_key: Option<Vec<u8>>,
        /// Records to move (at least 1).
        advance: u32,
    },
}

/// An asynchronous IndexedDB request (results come as [`Event`]s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Post {
    /// `indexedDB.open(name, version)`.
    Open {
        /// Request id (renderer-chosen).
        request: u64,
        /// The origin.
        origin: String,
        /// Database name.
        name: String,
        /// Requested version (`None`: current, or 1 for a new database).
        version: Option<u64>,
    },
    /// `indexedDB.deleteDatabase(name)`.
    DeleteDatabase {
        /// Request id.
        request: u64,
        /// The origin.
        origin: String,
        /// Database name.
        name: String,
    },
    /// `IDBDatabase.close()`.
    Close {
        /// Connection id (from [`Event::Opened`]).
        conn: u64,
    },
    /// A `versionchange` event was delivered for `conn`.
    VersionChangeDone {
        /// Connection id.
        conn: u64,
    },
    /// A transaction was created (renderer-chosen id below [`SERVICE_TXN_BASE`]).
    Begin {
        /// Connection.
        conn: u64,
        /// Transaction id.
        txn: u64,
        /// Store names in scope.
        scope: Vec<String>,
        /// Mode.
        mode: TxnMode,
    },
    /// An operation in a transaction.
    Op {
        /// Transaction id.
        txn: u64,
        /// Request id (echoed in [`Event::Result`]).
        request: u64,
        /// The operation.
        op: IdbOp,
    },
    /// Commit when all operations ran.
    Commit {
        /// Transaction id.
        txn: u64,
    },
    /// Abort (roll back).
    Abort {
        /// Transaction id.
        txn: u64,
    },
    /// Web Locks: `navigator.locks.request()` (see [`crate::locks`]).
    LockRequest {
        /// Request id (renderer-chosen; names the lock once granted).
        request: u64,
        /// The origin.
        origin: String,
        /// The lock name.
        name: String,
        /// `mode: "exclusive"` (otherwise shared).
        exclusive: bool,
        /// `ifAvailable`: not granted at once, [`Event::LockNotAvailable`].
        if_available: bool,
        /// `steal`: the held locks of the name are released.
        steal: bool,
        /// The requesting environment (`clientId` in `query()`).
        client_id: String,
    },
    /// Web Locks: releases a held lock or drops a queued request.
    LockRelease {
        /// The request.
        request: u64,
    },
    /// Web Locks: `navigator.locks.query()` ([`Event::LockSnapshot`]).
    LockQuery {
        /// Request id.
        request: u64,
        /// The origin.
        origin: String,
    },
}

/// A held lock or a pending lock request (Web Locks `query()`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// The lock name.
    pub name: String,
    /// `exclusive` (otherwise `shared`).
    pub exclusive: bool,
    /// The environment that asked for it.
    pub client_id: String,
}

/// The schema of a store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreSchema {
    /// Name.
    pub name: String,
    /// Key path.
    pub key_path: Option<KeyPath>,
    /// Key generator.
    pub auto_increment: bool,
    /// Indexes.
    pub indexes: Vec<IndexSchema>,
}

/// The schema of an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSchema {
    /// Name.
    pub name: String,
    /// Key path.
    pub key_path: KeyPath,
    /// Unique.
    pub unique: bool,
    /// Multi-entry.
    pub multi_entry: bool,
}

/// A record returned by a cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorRecord {
    /// The key (index key for index cursors).
    pub key: Vec<u8>,
    /// The primary key.
    pub primary_key: Vec<u8>,
    /// The value (not for key cursors).
    pub value: Option<Vec<u8>>,
}

/// The result of an [`IdbOp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpResult {
    /// Done (no value).
    Done,
    /// A key (`put`/`add`).
    Key(Vec<u8>),
    /// A key, or nothing.
    Item(Option<Vec<u8>>),
    /// A record (primary key, value), or nothing.
    Record(Option<(Vec<u8>, Vec<u8>)>),
    /// Records (primary key, value).
    Records(Vec<(Vec<u8>, Vec<u8>)>),
    /// Records with their (index) key: key, primary key, value.
    Triples(Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>),
    /// Values or keys.
    List(Vec<Vec<u8>>),
    /// A count.
    Count(u64),
    /// A cursor position, or the end.
    Cursor(Option<CursorRecord>),
    /// The request failed (`DOMException` name and message).
    Error(String, String),
}

/// Something the service tells a renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// A Web Storage area changed (sent to the other connections of the
    /// origin, and to the changing one, which skips `source`).
    Storage {
        /// The origin.
        origin: String,
        /// The area.
        area: Area,
        /// The key (`None`: `clear()`).
        key: Option<String>,
        /// The old value.
        old: Option<String>,
        /// The new value.
        new: Option<String>,
        /// The URL of the changing document.
        url: String,
        /// The changing document.
        source: u64,
    },
    /// An open request succeeded. With `upgrade`, the connection runs the
    /// `versionchange` transaction of that id first (`upgradeneeded`); the
    /// open request succeeds when it completes.
    Opened {
        /// The open request.
        request: u64,
        /// The new connection.
        conn: u64,
        /// Its version.
        version: u64,
        /// The version before the upgrade.
        old_version: u64,
        /// The upgrade transaction.
        upgrade: Option<u64>,
        /// The schema (before the upgrade).
        stores: Vec<StoreSchema>,
    },
    /// An open or delete request failed.
    RequestFailed {
        /// The request.
        request: u64,
        /// `DOMException` name.
        name: String,
        /// Message.
        message: String,
    },
    /// Other connections stay open after their `versionchange` events.
    Blocked {
        /// The request.
        request: u64,
        /// Current version.
        old_version: u64,
        /// Requested version (`None` for a deletion).
        new_version: Option<u64>,
    },
    /// Another request wants to change the version (`versionchange` event).
    VersionChange {
        /// The connection to notify.
        conn: u64,
        /// Its version.
        old_version: u64,
        /// The new version (`None` for a deletion).
        new_version: Option<u64>,
    },
    /// The connection was closed by the browser (site data cleared).
    ForcedClose {
        /// The connection.
        conn: u64,
    },
    /// A database was deleted.
    Deleted {
        /// The request.
        request: u64,
        /// The version it had (0 if it did not exist).
        old_version: u64,
    },
    /// The result of an operation.
    Result {
        /// Transaction.
        txn: u64,
        /// Request.
        request: u64,
        /// Result.
        result: OpResult,
    },
    /// A transaction finished: committed (`None`) or aborted with an error.
    TxnDone {
        /// Transaction.
        txn: u64,
        /// The error if aborted (`DOMException` name, message).
        error: Option<(String, String)>,
    },
    /// Web Locks: the lock of a request was granted.
    LockGranted {
        /// The request.
        request: u64,
    },
    /// Web Locks: an `ifAvailable` request could not be granted at once.
    LockNotAvailable {
        /// The request.
        request: u64,
    },
    /// Web Locks: a held lock was released by a `steal` request.
    LockStolen {
        /// The request.
        request: u64,
    },
    /// Web Locks: the answer to [`Post::LockQuery`] (`None` lists: the
    /// origin may not use locks).
    LockSnapshot {
        /// The request.
        request: u64,
        /// Held locks, by name, in grant order.
        held: Option<Vec<LockInfo>>,
        /// Pending requests, by name, in queue order.
        pending: Option<Vec<LockInfo>>,
    },
}

/// Messages to the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToStorage {
    /// First message on the control connection: where data lives
    /// (`None`: in memory) and the per-origin quota in bytes.
    Configure {
        /// The `Site Storage` directory of the profile.
        dir: Option<String>,
        /// Bytes per origin.
        quota: u64,
    },
    /// Opens a renderer connection bound to `lock`, with session storage
    /// namespace `session` (the tab's). Control connection only.
    Connect {
        /// Id reported in [`FromStorage::ConnectionClosed`].
        connection: ConnectionId,
        /// The renderer's site lock.
        lock: SiteLock,
        /// The tab's top-level site when the renderer runs an
        /// out-of-process iframe of another site (D-26): every origin it
        /// names is keyed by this site (third-party storage partitioning).
        top_level: Option<SiteLock>,
        /// Session storage namespace.
        session: u64,
        /// The service's end of the link.
        link: rustomium_ipc::os::TransferToken,
        /// A transferer to the renderer's process registered with
        /// [`crate::service::register_broker`] (0: none): the service may
        /// hand that renderer open files (synchronous access handles).
        broker: u64,
    },
    /// A synchronous request.
    Call {
        /// Echoed in the reply.
        id: u64,
        /// The request.
        call: Call,
    },
    /// An asynchronous request.
    Post(Post),
    /// Stops the service (control) or closes the connection.
    Shutdown,
}

/// Messages from the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromStorage {
    /// The answer to a [`ToStorage::Call`].
    Reply {
        /// The call's id.
        id: u64,
        /// The answer.
        reply: Reply,
    },
    /// An event.
    Event(Event),
    /// A renderer connection ended (control connection). With a violation
    /// the renderer broke its site lock: terminate it.
    ConnectionClosed {
        /// The connection.
        connection: ConnectionId,
        /// Why the service closed it.
        violation: Option<String>,
    },
}

fn check(ok: bool, what: &str) -> Result<(), ValidationError> {
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(what))
    }
}

fn origin_ok(o: &str) -> Result<(), ValidationError> {
    check(!o.is_empty() && o.len() <= MAX_ORIGIN, "bad origin")
}

fn name_ok(n: &str) -> Result<(), ValidationError> {
    check(n.len() <= MAX_NAME, "name too long")
}

fn key_ok(k: &[u8]) -> Result<(), ValidationError> {
    check(crate::idb::key::is_valid(k), "malformed key")
}

fn range_ok(r: &KeyRange) -> Result<(), ValidationError> {
    if let Some(k) = &r.lower {
        key_ok(k)?;
    }
    if let Some(k) = &r.upper {
        key_ok(k)?;
    }
    Ok(())
}

fn key_path_ok(p: &KeyPath) -> Result<(), ValidationError> {
    match p {
        KeyPath::String(s) => name_ok(s),
        KeyPath::Array(v) => {
            check(!v.is_empty() && v.len() <= 1024, "bad key path")?;
            v.iter().try_for_each(|s| name_ok(s))
        }
    }
}

fn cache_request_ok(r: &CacheRequest) -> Result<(), ValidationError> {
    check(
        r.url.len() <= rustomium_net::protocol::MAX_URL_LENGTH
            && r.method.len() <= 64
            && r.headers.len() <= 1024,
        "bad cache request",
    )
}

impl Validate for Call {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Call::Storage {
                origin, op, url, ..
            } => {
                origin_ok(origin)?;
                check(
                    url.len() <= rustomium_net::protocol::MAX_URL_LENGTH,
                    "URL too long",
                )?;
                match op {
                    StorageOp::Get(k) | StorageOp::Remove(k) => {
                        check(k.len() <= MAX_STRING, "key too long")
                    }
                    StorageOp::Set(k, v) => check(
                        k.len() <= MAX_STRING && v.len() <= MAX_STRING,
                        "item too long",
                    ),
                    _ => Ok(()),
                }
            }
            Call::Cache { origin, op } => {
                origin_ok(origin)?;
                match op {
                    CacheOp::Open(n) | CacheOp::Has(n) | CacheOp::Delete(n) => name_ok(n),
                    CacheOp::Names => Ok(()),
                    CacheOp::Match { cache, request, .. } => {
                        if let Some(c) = cache {
                            name_ok(c)?;
                        }
                        request.as_ref().map_or(Ok(()), cache_request_ok)
                    }
                    CacheOp::Put { cache, entries } => {
                        name_ok(cache)?;
                        check(entries.len() <= MAX_ITEMS, "too many entries")?;
                        let mut total = 0usize;
                        for (req, res) in entries {
                            cache_request_ok(req)?;
                            check(res.headers.len() <= 1024, "too many headers")?;
                            total = total.saturating_add(res.body.len());
                        }
                        check(total <= MAX_BLOB, "bodies too large")
                    }
                    CacheOp::DeleteEntries { cache, request, .. } => {
                        name_ok(cache)?;
                        cache_request_ok(request)
                    }
                    CacheOp::Keys { cache, request, .. } => {
                        name_ok(cache)?;
                        request.as_ref().map_or(Ok(()), cache_request_ok)
                    }
                }
            }
            Call::Databases { origin }
            | Call::Estimate { origin }
            | Call::Persist { origin, .. } => origin_ok(origin),
            Call::ClearSiteData { origins, .. } => check(
                origins.as_ref().is_none_or(|o| o.len() <= MAX_ITEMS),
                "too many origins",
            ),
            Call::CloneSession { .. } | Call::DropSession(_) | Call::Usage => Ok(()),
            Call::ServiceWorkers { origin, op } => {
                origin_ok(origin)?;
                check(op.size() <= MAX_BLOB, "registration too large")
            }
            Call::Fs { origin, op } => {
                origin_ok(origin)?;
                for p in op.paths() {
                    check(p.len() <= MAX_PATH_DEPTH, "path too deep")?;
                    p.iter().try_for_each(|n| name_ok(n))?;
                }
                match op {
                    FsOp::Child { name, .. } | FsOp::Move { name, .. } => name_ok(name),
                    FsOp::Remove { name, .. } => name.as_deref().map_or(Ok(()), name_ok),
                    FsOp::WritableWrite { data, .. } | FsOp::AccessWrite { data, .. } => {
                        check(data.len() <= MAX_BLOB, "write too large")
                    }
                    _ => Ok(()),
                }
            }
            Call::FsGrant { origin, path, .. } => {
                origin_ok(origin)?;
                check(path.len() <= 32 * 1024, "path too long")
            }
            Call::FsSetWrite { origin, .. } | Call::FsGrantPath { origin, .. } => origin_ok(origin),
        }
    }
}

impl Validate for IdbOp {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            IdbOp::CreateStore { name, key_path, .. } => {
                name_ok(name)?;
                key_path.as_ref().map_or(Ok(()), key_path_ok)
            }
            IdbOp::DeleteStore(n) | IdbOp::Clear(n) => name_ok(n),
            IdbOp::RenameStore(a, b) | IdbOp::DeleteIndex(a, b) => {
                name_ok(a)?;
                name_ok(b)
            }
            IdbOp::RenameIndex(a, b, c) => {
                name_ok(a)?;
                name_ok(b)?;
                name_ok(c)
            }
            IdbOp::CreateIndex {
                store,
                name,
                key_path,
                ..
            } => {
                name_ok(store)?;
                name_ok(name)?;
                key_path_ok(key_path)
            }
            IdbOp::Put {
                store, value, key, ..
            } => {
                name_ok(store)?;
                check(value.len() <= MAX_BLOB, "value too large")?;
                key.as_deref().map_or(Ok(()), key_ok)
            }
            IdbOp::Delete(s, r) => {
                name_ok(s)?;
                range_ok(r)
            }
            IdbOp::Get {
                store,
                index,
                range,
                ..
            }
            | IdbOp::GetAll {
                store,
                index,
                range,
                ..
            }
            | IdbOp::Count {
                store,
                index,
                range,
            } => {
                name_ok(store)?;
                index.as_deref().map_or(Ok(()), name_ok)?;
                range_ok(range)
            }
            IdbOp::Cursor {
                store,
                index,
                range,
                position,
                key,
                primary_key,
                ..
            } => {
                name_ok(store)?;
                index.as_deref().map_or(Ok(()), name_ok)?;
                range_ok(range)?;
                if let Some((k, p)) = position {
                    key_ok(k)?;
                    key_ok(p)?;
                }
                key.as_deref().map_or(Ok(()), key_ok)?;
                primary_key.as_deref().map_or(Ok(()), key_ok)
            }
        }
    }
}

/// Transaction ids at or above this are chosen by the service (upgrades);
/// below 2^53 so that they survive the trip through JavaScript numbers.
pub const SERVICE_TXN_BASE: u64 = 1 << 52;

impl Validate for Post {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Post::Open {
                origin,
                name,
                version,
                ..
            } => {
                origin_ok(origin)?;
                name_ok(name)?;
                check(
                    version.is_none_or(|v| (1..=(1u64 << 53)).contains(&v)),
                    "bad version",
                )
            }
            Post::DeleteDatabase { origin, name, .. } => {
                origin_ok(origin)?;
                name_ok(name)
            }
            Post::Close { .. }
            | Post::VersionChangeDone { .. }
            | Post::Commit { .. }
            | Post::Abort { .. } => Ok(()),
            Post::Begin {
                txn, scope, mode, ..
            } => {
                check(*txn < SERVICE_TXN_BASE, "bad transaction id")?;
                check(*mode != TxnMode::VersionChange, "bad mode")?;
                check(scope.len() <= MAX_ITEMS, "scope too large")?;
                scope.iter().try_for_each(|s| name_ok(s))
            }
            Post::Op { op, .. } => op.validate(),
            Post::LockRequest {
                origin,
                name,
                client_id,
                ..
            } => {
                origin_ok(origin)?;
                check(name.len() <= MAX_STRING, "lock name too long")?;
                check(client_id.len() <= 256, "client id too long")
            }
            Post::LockQuery { origin, .. } => origin_ok(origin),
            Post::LockRelease { .. } => Ok(()),
        }
    }
}

impl Validate for ToStorage {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            ToStorage::Connect {
                lock, top_level, ..
            } => lock
                .validate()
                .and_then(|()| top_level.as_ref().map_or(Ok(()), SiteLock::validate)),
            ToStorage::Call { call, .. } => call.validate(),
            ToStorage::Post(p) => p.validate(),
            ToStorage::Configure { .. } | ToStorage::Shutdown => Ok(()),
        }
    }
}

/// Storage access as the script bindings see it: implemented by the
/// renderer's connection ([`crate::StorageClient`]) and by in-process
/// backends ([`crate::LocalBackend`]).
pub trait StorageBackend: std::fmt::Debug {
    /// Runs a synchronous request.
    fn call(&self, call: Call) -> Reply;
    /// Sends an asynchronous request.
    fn post(&self, post: Post);
    /// The next event, if one arrived.
    fn poll_event(&self) -> Option<Event>;
    /// Whether documents of `origin` may use storage here (a renderer may
    /// only use storage for origins within its site lock; other origins,
    /// e.g. cross-site frames it hosts, get `SecurityError`).
    fn allows(&self, origin: &str) -> bool;
}
