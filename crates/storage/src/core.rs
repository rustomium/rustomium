//! The storage service's state: per-origin databases, Web Storage areas,
//! IndexedDB connections and the transaction scheduler.
//!
//! [`Core`] is protocol-agnostic: the IPC service ([`crate::service`]) and
//! in-process backends ([`crate::LocalBackend`]) both drive it with
//! [`Core::call`] / [`Core::post`] on behalf of a *client* (one renderer
//! connection, or the browser), and it delivers [`Event`]s through each
//! client's sink.
//!
//! **Site locks.** A client may carry a [`SiteLock`]; every origin it names
//! must be a valid tuple origin inside that lock, else the request is a
//! violation ([`Violation`]) and the caller closes the connection (the
//! browser then terminates the renderer).
//!
//! **IndexedDB scheduling.** Each origin has one SQLite connection for its
//! IndexedDB data and runs one IndexedDB transaction at a time (a SQLite
//! transaction), in creation order across all clients; operations of
//! transactions that have not started yet wait in their transaction.
//! Requests to open or delete a database go through a per-database queue
//! ("connection queue"), with `versionchange`/`blocked` notifications as
//! the IndexedDB standard describes.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;
use rustomium_net::SiteLock;

use crate::idb;
use crate::protocol::{
    Area, Call, Event, FsOp, IdbOp, OpResult, Post, Reply, SERVICE_TXN_BASE, StorageOp,
};
use crate::site;

/// Separates the origin from the top-level site in a partitioned storage
/// key (`<origin>^<site>`, see `Core::check_origin`); `^` never occurs in a
/// serialized origin.
const PARTITION_SEP: char = '^';

/// The origin and, for a partitioned key, the top-level site of a storage
/// key.
fn split_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once(PARTITION_SEP) {
        Some((origin, site)) => (origin, Some(site)),
        None => (key, None),
    }
}

/// Whether clearing the data of `origin` covers the storage key `key`: the
/// origin's own data, its data partitioned under other sites, and the
/// third-party data partitioned under the origin's site.
fn key_matches(key: &str, origin: &str) -> bool {
    match split_key(key) {
        (o, None) => o == origin,
        (o, Some(site)) => {
            o == origin || SiteLock::for_url_str(origin) == SiteLock::Site(site.to_owned())
        }
    }
}

/// Where events for a client go.
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// A client broke its site lock (or sent something only the browser may).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation(pub String);

/// Storage configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory for per-origin databases (`<profile>/Site Storage`);
    /// `None` keeps everything in memory (private browsing, tests).
    pub dir: Option<PathBuf>,
    /// Bytes each origin may use (IndexedDB, Cache API, `localStorage`).
    pub quota: u64,
}

impl Config {
    /// Default quota per origin: 10 GiB on disk, 64 MiB in memory.
    ///
    /// The on-disk figure is what Chrome reports for a fresh profile
    /// (`navigator.storage.estimate()`); pages compare it with the memory
    /// size to tell private windows apart (a quota below twice the JS heap
    /// limit reads as incognito, which paywalls and consent tools act on),
    /// so a normal profile must not look like an in-memory one.
    pub fn new(dir: Option<PathBuf>) -> Config {
        let quota = if dir.is_some() { 10 << 30 } else { 64 << 20 };
        Config { dir, quota }
    }
}

struct Client {
    lock: Option<SiteLock>,
    /// The top-level site of an out-of-process iframe's renderer: all its
    /// origins are partitioned by it.
    top_level: Option<SiteLock>,
    session: u64,
    sink: Sink,
}

type TxnKey = (u64, u64);

enum TxnKind {
    /// A page's transaction.
    Normal,
    /// The `versionchange` transaction of an open request.
    Upgrade {
        request: u64,
        name: String,
        new_version: u64,
    },
    /// The deletion of a database (internal).
    Delete { request: u64, name: String },
}

struct Txn {
    client: u64,
    conn: u64,
    origin: String,
    kind: TxnKind,
    ops: VecDeque<(u64, IdbOp)>,
    commit: bool,
    started: bool,
}

struct IdbConn {
    client: u64,
    origin: String,
    name: String,
    db: i64,
    version: u64,
    closed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum QueueState {
    Fresh,
    /// Waiting for `versionchange` acknowledgements / closes.
    Waiting {
        acks: HashSet<u64>,
        blocked_sent: bool,
    },
    /// The upgrade or delete transaction is queued or running.
    Running,
}

struct DbRequest {
    client: u64,
    request: u64,
    /// `Some(version)` for open (`None` inside: no version given), `None` for delete.
    open: Option<Option<u64>>,
    state: QueueState,
}

struct Origin {
    site: Connection,
    idb: Option<Connection>,
    local: Option<BTreeMap<String, String>>,
    local_size: usize,
    queue: VecDeque<TxnKey>,
    running: Option<TxnKey>,
    usage: u64,
}

/// The storage state of one profile (or of one private session).
pub struct Core {
    config: Config,
    origins: HashMap<String, Origin>,
    sessions: HashMap<(u64, String), BTreeMap<String, String>>,
    clients: HashMap<u64, Client>,
    conns: HashMap<u64, IdbConn>,
    txns: HashMap<TxnKey, Txn>,
    db_queues: HashMap<(String, String), VecDeque<DbRequest>>,
    /// The Web Locks lock managers.
    locks: crate::locks::Locks,
    /// Origin private file systems and picked files.
    fs: crate::fs::FsState,
    next_conn: u64,
    next_service_txn: u64,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("dir", &self.config.dir)
            .field("origins", &self.origins.len())
            .finish_non_exhaustive()
    }
}

/// A file-system-safe directory name for an origin (sanitized + hash, so
/// distinct origins never collide).
pub fn origin_dir_name(origin: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in origin.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let clean: String = origin
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    format!("{clean}-{hash:016x}")
}

/// Whether `origin` is the serialization of a tuple origin.
fn tuple_origin(origin: &str) -> bool {
    origin != "null"
        && rustomium_url::Url::parse(origin)
            .is_ok_and(|u| !u.origin().is_opaque() && u.origin().ascii_serialization() == origin)
}

fn err(name: &str, msg: &str) -> Reply {
    Reply::Error(name.into(), msg.into())
}

fn abort_error() -> Option<(String, String)> {
    Some(("AbortError".into(), "The transaction was aborted.".into()))
}

impl Core {
    /// A core for `config`.
    pub fn new(config: Config) -> Core {
        Core {
            config,
            origins: HashMap::new(),
            sessions: HashMap::new(),
            clients: HashMap::new(),
            conns: HashMap::new(),
            txns: HashMap::new(),
            db_queues: HashMap::new(),
            locks: crate::locks::Locks::default(),
            fs: crate::fs::FsState::default(),
            next_conn: 1,
            next_service_txn: SERVICE_TXN_BASE,
        }
    }

    /// Registers a client.
    pub fn add_client(&mut self, id: u64, lock: Option<SiteLock>, session: u64, sink: Sink) {
        self.clients.insert(
            id,
            Client {
                lock,
                top_level: None,
                session,
                sink,
            },
        );
    }

    /// Marks `client` as the renderer of an out-of-process iframe embedded
    /// under the top-level site `top` (D-26): the origins it names, even
    /// those of its own site, get keys partitioned by `top` — the keys the
    /// same frame got while it ran inside its embedder's renderer.
    pub fn set_top_level(&mut self, client: u64, top: SiteLock) {
        if let Some(c) = self.clients.get_mut(&client) {
            c.top_level = (c.lock.as_ref() != Some(&top)).then_some(top);
        }
    }

    /// Lets the service hand open files to `client`'s process (synchronous
    /// access handles, see [`crate::fs`]).
    pub fn set_broker(&mut self, client: u64, transferer: rustomium_ipc::os::Transferer) {
        self.fs.set_broker(client, transferer);
    }

    /// Forgets a client: aborts its transactions, closes its connections,
    /// drops its pending requests, its writable streams and access handles.
    pub fn remove_client(&mut self, id: u64) {
        self.fs.remove_client(id);
        let txns: Vec<TxnKey> = self
            .txns
            .iter()
            .filter(|(_, t)| t.client == id)
            .map(|(k, _)| *k)
            .collect();
        for key in txns {
            self.abort_txn(key, false);
        }
        let conns: Vec<u64> = self
            .conns
            .iter()
            .filter(|(_, c)| c.client == id)
            .map(|(k, _)| *k)
            .collect();
        for c in conns {
            self.close_conn(c);
        }
        let keys: Vec<(String, String)> = self.db_queues.keys().cloned().collect();
        for k in keys {
            if let Some(q) = self.db_queues.get_mut(&k) {
                // A request whose transaction is queued finishes on its own.
                q.retain(|r| r.client != id || r.state == QueueState::Running);
            }
            self.process_queue(&k.0, &k.1);
        }
        // Its locks are released (the requests of others may be granted).
        let mut out = Vec::new();
        self.locks.remove_client(id, &mut out);
        self.clients.remove(&id);
        self.send_all(out);
    }

    fn send(&self, client: u64, event: Event) {
        if let Some(c) = self.clients.get(&client) {
            (c.sink)(event);
        }
    }

    fn send_all(&self, events: crate::locks::Out) {
        for (client, event) in events {
            self.send(client, event);
        }
    }

    /// The storage key under which `client` may act for `origin`: the
    /// origin itself for the renderer's own site, or a key partitioned by
    /// that site (`<origin>^<site>`) for a cross-site frame running in the
    /// renderer (iframes are not out of process yet; this mirrors the
    /// third-party storage partitioning of current browsers). A locked
    /// renderer therefore only ever reaches data created under its own
    /// site. `None`: no storage for this origin (opaque or not a tuple
    /// origin); the caller answers with `SecurityError`.
    fn check_origin(&self, client: u64, origin: &str) -> Result<Option<String>, Violation> {
        let Some(c) = self.clients.get(&client) else {
            return Err(Violation("unknown client".into()));
        };
        if origin == "null" || !tuple_origin(origin) {
            return Ok(None);
        }
        Ok(Self::key_for(c, origin))
    }

    /// The storage key of `origin` for client `c` (see
    /// [`Core::check_origin`]).
    fn key_for(c: &Client, origin: &str) -> Option<String> {
        // An out-of-process iframe: everything under the top-level site.
        if let (Some(lock), Some(SiteLock::Site(top))) = (&c.lock, &c.top_level) {
            return matches!(lock, SiteLock::Site(_))
                .then(|| format!("{origin}{PARTITION_SEP}{top}"));
        }
        match &c.lock {
            None => Some(origin.to_owned()),
            Some(lock) if lock.allows_origin(origin) => Some(origin.to_owned()),
            Some(SiteLock::Site(site)) => Some(format!("{origin}{PARTITION_SEP}{site}")),
            // `file:` and opaque documents have no site to partition by.
            Some(_) => None,
        }
    }

    fn is_browser(&self, client: u64) -> bool {
        self.clients.get(&client).is_some_and(|c| c.lock.is_none())
    }

    fn origin(&mut self, origin: &str) -> Result<&mut Origin, Reply> {
        if !self.origins.contains_key(origin) {
            let path = self
                .config
                .dir
                .as_ref()
                .map(|d| d.join(origin_dir_name(origin)).join("site.sqlite"));
            let conn = crate::db::open(path.as_deref(), site::MIGRATIONS)
                .map_err(|e| err("UnknownError", &e.to_string()))?;
            if let Some(p) = &path
                && let Some(dir) = p.parent()
            {
                let _ = std::fs::write(dir.join("origin"), origin);
            }
            let usage = site::usage(&conn).unwrap_or(0);
            self.origins.insert(
                origin.to_owned(),
                Origin {
                    site: conn,
                    idb: None,
                    local: None,
                    local_size: 0,
                    queue: VecDeque::new(),
                    running: None,
                    usage,
                },
            );
        }
        let o = self
            .origins
            .get_mut(origin)
            .ok_or_else(|| err("UnknownError", "lost"))?;
        if o.idb.is_none() {
            let path = self
                .config
                .dir
                .as_ref()
                .map(|d| d.join(origin_dir_name(origin)).join("indexeddb.sqlite"));
            let conn = crate::db::open(path.as_deref(), idb::MIGRATIONS)
                .map_err(|e| err("UnknownError", &e.to_string()))?;
            o.usage += idb::usage(&conn).unwrap_or(0);
            o.idb = Some(conn);
        }
        Ok(o)
    }

    fn touch(o: &Origin) {
        let _ = site::set_meta(&o.site, "modified", &crate::db::now_ms().to_string());
    }

    /// Runs a synchronous request for `client`.
    pub fn call(&mut self, client: u64, call: Call) -> Result<Reply, Violation> {
        match call {
            Call::Storage {
                origin,
                area,
                op,
                url,
                source,
            } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    return Ok(err(
                        "SecurityError",
                        "Storage is not available for opaque origins.",
                    ));
                };
                Ok(self.storage(client, origin, area, op, url, source))
            }
            Call::Cache { origin, op } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    return Ok(err("SecurityError", "The Cache API is not available here."));
                };
                let quota = self.config.quota;
                let o = match self.origin(&origin) {
                    Ok(o) => o,
                    Err(r) => return Ok(r),
                };
                let left = quota.saturating_sub(o.usage);
                let writes = matches!(
                    op,
                    crate::protocol::CacheOp::Put { .. }
                        | crate::protocol::CacheOp::Delete(_)
                        | crate::protocol::CacheOp::DeleteEntries { .. }
                );
                let reply = site::cache_op(&o.site, &op, left)
                    .unwrap_or_else(|e| err("UnknownError", &e.to_string()));
                if writes {
                    o.usage = site::usage(&o.site).unwrap_or(o.usage)
                        + o.idb.as_ref().and_then(|c| idb::usage(c).ok()).unwrap_or(0);
                    Self::touch(o);
                }
                Ok(reply)
            }
            Call::Databases { origin } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    return Ok(err("SecurityError", "IndexedDB is not available here."));
                };
                let o = match self.origin(&origin) {
                    Ok(o) => o,
                    Err(r) => return Ok(r),
                };
                Ok(match o.idb.as_ref().map(idb::databases) {
                    Some(Ok(list)) => {
                        Reply::Databases(list.into_iter().filter(|(_, v)| *v > 0).collect())
                    }
                    _ => Reply::Databases(Vec::new()),
                })
            }
            Call::Estimate { origin } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    return Ok(err("SecurityError", "Storage is not available here."));
                };
                let quota = self.config.quota;
                let usage = match self.origin(&origin) {
                    Ok(o) => o.usage,
                    Err(r) => return Ok(r),
                };
                let dir = self.origin_dir(&origin);
                let files = self.fs.usage_of(&origin, dir.as_deref());
                Ok(Reply::Estimate {
                    usage: usage + files,
                    quota,
                })
            }
            Call::Persist { origin, request } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    return Ok(err("SecurityError", "Storage is not available here."));
                };
                let persistent = self.config.dir.is_some();
                let o = match self.origin(&origin) {
                    Ok(o) => o,
                    Err(r) => return Ok(r),
                };
                if request && persistent {
                    let _ = site::set_meta(&o.site, "persisted", "1");
                }
                let persisted = site::meta(&o.site, "persisted").ok().flatten().is_some();
                Ok(Reply::Bool(persisted))
            }
            Call::ClearSiteData { since, origins } => {
                if !self.is_browser(client) {
                    return Err(Violation("ClearSiteData from a renderer".into()));
                }
                self.clear(since, origins.as_deref());
                Ok(Reply::Ok)
            }
            Call::CloneSession { from, to } => {
                if !self.is_browser(client) {
                    return Err(Violation("CloneSession from a renderer".into()));
                }
                let copies: Vec<((u64, String), BTreeMap<String, String>)> = self
                    .sessions
                    .iter()
                    .filter(|((ns, _), _)| *ns == from)
                    .map(|((_, o), m)| ((to, o.clone()), m.clone()))
                    .collect();
                self.sessions.extend(copies);
                Ok(Reply::Ok)
            }
            Call::DropSession(ns) => {
                if !self.is_browser(client) {
                    return Err(Violation("DropSession from a renderer".into()));
                }
                self.sessions.retain(|(n, _), _| *n != ns);
                Ok(Reply::Ok)
            }
            Call::ServiceWorkers { origin, op } => {
                // Service workers are first-party only: navigations find
                // registrations by origin, so a partitioned one would never
                // be used.
                let Some(origin) = self
                    .check_origin(client, &origin)?
                    .filter(|k| split_key(k).1.is_none())
                else {
                    return Ok(err(
                        "SecurityError",
                        "Service workers are not available here.",
                    ));
                };
                let o = match self.origin(&origin) {
                    Ok(o) => o,
                    Err(r) => return Ok(r),
                };
                Ok(crate::service_workers::call(&o.site, &origin, op))
            }
            Call::Usage => {
                if !self.is_browser(client) {
                    return Err(Violation("Usage from a renderer".into()));
                }
                Ok(Reply::Usage(self.usage_list()))
            }
            Call::Fs { origin, op } => {
                let Some(key) = self.check_origin(client, &origin)? else {
                    return Ok(err(
                        "SecurityError",
                        "The file system is not available for opaque origins.",
                    ));
                };
                self.fs_call(client, &key, op)
            }
            Call::FsGrant {
                origin,
                path,
                directory,
                write,
            } => {
                if !self.is_browser(client) {
                    return Err(Violation("FsGrant from a renderer".into()));
                }
                if !tuple_origin(&origin) {
                    return Ok(err("SecurityError", "Not a tuple origin."));
                }
                Ok(
                    match self
                        .fs
                        .grant(&origin, std::path::Path::new(&path), directory, write)
                    {
                        Ok(id) => Reply::Count(id),
                        Err(e) => err("NotFoundError", &e),
                    },
                )
            }
            Call::FsSetWrite {
                origin,
                grant,
                write,
            } => {
                if !self.is_browser(client) {
                    return Err(Violation("FsSetWrite from a renderer".into()));
                }
                Ok(Reply::Bool(self.fs.set_write(&origin, grant, write)))
            }
            Call::FsGrantPath { origin, grant } => {
                if !self.is_browser(client) {
                    return Err(Violation("FsGrantPath from a renderer".into()));
                }
                Ok(Reply::Value(
                    self.fs
                        .grant_path(&origin, grant)
                        .map(|(p, _)| p.to_string_lossy().into_owned()),
                ))
            }
        }
    }

    /// The directory of storage key `key` (`None`: in memory).
    fn origin_dir(&self, key: &str) -> Option<PathBuf> {
        self.config
            .dir
            .as_ref()
            .map(|d| d.join(origin_dir_name(key)))
    }

    /// Runs a file system operation for `client` on storage key `key`.
    fn fs_call(&mut self, client: u64, key: &str, op: FsOp) -> Result<Reply, Violation> {
        let quota = self.config.quota;
        let dir = self.origin_dir(key);
        let mutates = !matches!(
            op,
            FsOp::Resolve { .. }
                | FsOp::List { .. }
                | FsOp::Read { .. }
                | FsOp::SameEntry { .. }
                | FsOp::Permission { .. }
                | FsOp::AccessRead { .. }
                | FsOp::AccessSize { .. }
        );
        if let Err(r) = self.origin(key) {
            return Ok(r);
        }
        let Some(o) = self.origins.get(key) else {
            return Ok(err("UnknownError", "lost"));
        };
        let ctx = crate::fs::Ctx {
            client,
            key,
            dir,
            db: &o.site,
            other_usage: o.usage,
            quota,
        };
        let result = self.fs.call(&ctx, op);
        if mutates && ctx.dir.is_some() {
            Self::touch(o);
        }
        match result {
            Ok(r) => Ok(r),
            Err(crate::fs::FsError::Dom(name, msg)) => Ok(err(name, &msg)),
            Err(crate::fs::FsError::Violation(v)) => Err(Violation(v)),
        }
    }

    fn storage(
        &mut self,
        client: u64,
        origin: String,
        area: Area,
        op: StorageOp,
        url: String,
        source: u64,
    ) -> Reply {
        let session = self.clients.get(&client).map_or(0, |c| c.session);
        // The area's map (loaded lazily for localStorage).
        let (map, size): (&mut BTreeMap<String, String>, Option<&mut usize>) = match area {
            Area::Local => {
                let o = match self.origin(&origin) {
                    Ok(o) => o,
                    Err(r) => return r,
                };
                if o.local.is_none() {
                    let items = site::load_local(&o.site).unwrap_or_default();
                    o.local_size = items.iter().map(|(k, v)| site::item_size(k, v)).sum();
                    o.local = Some(items.into_iter().collect());
                }
                let Origin {
                    local, local_size, ..
                } = o;
                let Some(local) = local.as_mut() else {
                    return err("UnknownError", "storage unavailable");
                };
                (local, Some(local_size))
            }
            Area::Session => (
                self.sessions.entry((session, origin.clone())).or_default(),
                None,
            ),
        };
        let mut change: Option<(Option<String>, Option<String>, Option<String>)> = None;
        let reply = match op {
            StorageOp::Length => Reply::Count(map.len() as u64),
            StorageOp::Key(i) => Reply::Value(map.keys().nth(i as usize).cloned()),
            StorageOp::Get(k) => Reply::Value(map.get(&k).cloned()),
            StorageOp::Keys => Reply::Strings(map.keys().cloned().collect()),
            StorageOp::Set(k, v) => {
                let old = map.get(&k).cloned();
                if old.as_deref() == Some(v.as_str()) {
                    return Reply::Ok;
                }
                let current: usize = match &size {
                    Some(s) => **s,
                    None => map.iter().map(|(k, v)| site::item_size(k, v)).sum(),
                };
                let new_total = current
                    .saturating_sub(old.as_ref().map_or(0, |o| site::item_size(&k, o)))
                    + site::item_size(&k, &v);
                if new_total > site::WEB_STORAGE_QUOTA {
                    return err(
                        "QuotaExceededError",
                        "Setting the value exceeded the quota.",
                    );
                }
                map.insert(k.clone(), v.clone());
                if let Some(s) = size {
                    *s = new_total;
                }
                change = Some((Some(k), old, Some(v)));
                Reply::Ok
            }
            StorageOp::Remove(k) => match map.remove(&k) {
                Some(old) => {
                    if let Some(s) = size {
                        *s = s.saturating_sub(site::item_size(&k, &old));
                    }
                    change = Some((Some(k), Some(old), None));
                    Reply::Ok
                }
                None => Reply::Ok,
            },
            StorageOp::Clear => {
                if map.is_empty() {
                    return Reply::Ok;
                }
                map.clear();
                if let Some(s) = size {
                    *s = 0;
                }
                change = Some((None, None, None));
                Reply::Ok
            }
        };
        let Some((key, old, new)) = change else {
            return reply;
        };
        if area == Area::Local
            && let Some(o) = self.origins.get_mut(&origin)
        {
            let r = match &key {
                Some(k) => site::write_local(&o.site, k, new.as_deref()),
                None => site::clear_local(&o.site),
            };
            if let Err(e) = r {
                return err("UnknownError", &e.to_string());
            }
            o.usage = (o.usage as i64 + new.as_ref().map_or(0, |v| v.len() as i64)
                - old.as_ref().map_or(0, |v| v.len() as i64))
            .max(0) as u64;
            Self::touch(o);
        }
        let event = Event::Storage {
            origin: origin.clone(),
            area,
            key,
            old,
            new,
            url,
            source,
        };
        for (id, c) in &self.clients {
            let same_session = area == Area::Local || c.session == session;
            let in_lock = match (&c.lock, &c.top_level) {
                (None, _) => true,
                (Some(l), None) => l.allows_origin(&origin),
                // Frame renderers: other clients of the same partition.
                (Some(_), Some(_)) => {
                    let (o, _) = split_key(&origin);
                    Self::key_for(c, o).as_deref() == Some(origin.as_str())
                }
            };
            // The changing client gets it too (other documents it hosts).
            if same_session && in_lock && (c.lock.is_some() || *id == client) {
                (c.sink)(event.clone());
            }
        }
        reply
    }

    /// Runs an asynchronous IndexedDB request for `client`.
    pub fn post(&mut self, client: u64, post: Post) -> Result<(), Violation> {
        match post {
            Post::Open {
                request,
                origin,
                name,
                version,
            } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    self.send(
                        client,
                        Event::RequestFailed {
                            request,
                            name: "SecurityError".into(),
                            message: "IndexedDB is not available for opaque origins.".into(),
                        },
                    );
                    return Ok(());
                };
                self.enqueue(client, request, origin, name, Some(version));
            }
            Post::DeleteDatabase {
                request,
                origin,
                name,
            } => {
                let Some(origin) = self.check_origin(client, &origin)? else {
                    self.send(
                        client,
                        Event::RequestFailed {
                            request,
                            name: "SecurityError".into(),
                            message: "IndexedDB is not available for opaque origins.".into(),
                        },
                    );
                    return Ok(());
                };
                self.enqueue(client, request, origin, name, None);
            }
            Post::Close { conn } => {
                self.owned_conn(client, conn)?;
                self.close_conn(conn);
            }
            Post::VersionChangeDone { conn } => {
                self.owned_conn(client, conn)?;
                let key = self
                    .conns
                    .get(&conn)
                    .map(|c| (c.origin.clone(), c.name.clone()));
                if let Some((o, n)) = key {
                    if let Some(q) = self.db_queues.get_mut(&(o.clone(), n.clone()))
                        && let Some(head) = q.front_mut()
                        && let QueueState::Waiting { acks, .. } = &mut head.state
                    {
                        acks.remove(&conn);
                    }
                    self.process_queue(&o, &n);
                }
            }
            Post::Begin {
                conn,
                txn,
                scope: _,
                mode,
            } => {
                self.owned_conn(client, conn)?;
                let Some(c) = self.conns.get(&conn) else {
                    return Ok(());
                };
                if self.txns.contains_key(&(client, txn)) {
                    return Err(Violation("transaction id reused".into()));
                }
                if c.closed {
                    self.send(
                        client,
                        Event::TxnDone {
                            txn,
                            error: Some((
                                "InvalidStateError".into(),
                                "The connection is closed.".into(),
                            )),
                        },
                    );
                    return Ok(());
                }
                let _ = mode;
                let origin = c.origin.clone();
                self.txns.insert(
                    (client, txn),
                    Txn {
                        client,
                        conn,
                        origin: origin.clone(),
                        kind: TxnKind::Normal,
                        ops: VecDeque::new(),
                        commit: false,
                        started: false,
                    },
                );
                if let Some(o) = self.origins.get_mut(&origin) {
                    o.queue.push_back((client, txn));
                }
                self.pump(&origin);
            }
            Post::Op { txn, request, op } => {
                let key = self.txn_key(client, txn);
                let Some(t) = self.txns.get_mut(&key) else {
                    self.send(
                        client,
                        Event::Result {
                            txn,
                            request,
                            result: OpResult::Error(
                                "TransactionInactiveError".into(),
                                "The transaction has finished.".into(),
                            ),
                        },
                    );
                    return Ok(());
                };
                if t.client != client {
                    return Err(Violation(
                        "operation on another client's transaction".into(),
                    ));
                }
                t.ops.push_back((request, op));
                let origin = t.origin.clone();
                self.pump(&origin);
            }
            Post::Commit { txn } => {
                let key = self.txn_key(client, txn);
                if let Some(t) = self.txns.get_mut(&key)
                    && t.client == client
                {
                    t.commit = true;
                    let origin = t.origin.clone();
                    self.pump(&origin);
                }
            }
            Post::Abort { txn } => {
                let key = self.txn_key(client, txn);
                if self.txns.get(&key).is_some_and(|t| t.client == client) {
                    self.abort_txn(key, true);
                }
            }
            Post::LockRequest {
                request,
                origin,
                name,
                exclusive,
                if_available,
                steal,
                client_id,
            } => {
                let mut out = Vec::new();
                match self.check_origin(client, &origin)? {
                    Some(key) => self.locks.request(
                        &key,
                        client,
                        request,
                        name,
                        exclusive,
                        if_available,
                        steal,
                        client_id,
                        &mut out,
                    ),
                    // No locks for opaque origins (the page rejects first).
                    None => out.push((client, Event::LockNotAvailable { request })),
                }
                self.send_all(out);
            }
            Post::LockRelease { request } => {
                let mut out = Vec::new();
                self.locks.release(client, request, &mut out);
                self.send_all(out);
            }
            Post::LockQuery { request, origin } => {
                let lists = self
                    .check_origin(client, &origin)?
                    .map(|key| self.locks.snapshot(&key));
                let (held, pending) = match lists {
                    Some((h, p)) => (Some(h), Some(p)),
                    None => (None, None),
                };
                self.send(
                    client,
                    Event::LockSnapshot {
                        request,
                        held,
                        pending,
                    },
                );
            }
        }
        Ok(())
    }

    /// Service-chosen ids (upgrades) are keyed by the service, page ones by client.
    fn txn_key(&self, client: u64, txn: u64) -> TxnKey {
        if txn >= SERVICE_TXN_BASE {
            (0, txn)
        } else {
            (client, txn)
        }
    }

    fn owned_conn(&self, client: u64, conn: u64) -> Result<(), Violation> {
        match self.conns.get(&conn) {
            Some(c) if c.client != client => Err(Violation(
                "use of another client's database connection".into(),
            )),
            _ => Ok(()),
        }
    }

    fn close_conn(&mut self, conn: u64) {
        let Some(c) = self.conns.get_mut(&conn) else {
            return;
        };
        if c.closed {
            return;
        }
        c.closed = true;
        let (o, n) = (c.origin.clone(), c.name.clone());
        if let Some(q) = self.db_queues.get_mut(&(o.clone(), n.clone()))
            && let Some(head) = q.front_mut()
            && let QueueState::Waiting { acks, .. } = &mut head.state
        {
            acks.remove(&conn);
        }
        self.process_queue(&o, &n);
        // Forget it once none of its transactions remain.
        if !self.txns.values().any(|t| t.conn == conn) {
            self.conns.remove(&conn);
        }
    }

    fn enqueue(
        &mut self,
        client: u64,
        request: u64,
        origin: String,
        name: String,
        open: Option<Option<u64>>,
    ) {
        if let Err(reply) = self.origin(&origin) {
            let (n, m) = match reply {
                Reply::Error(n, m) => (n, m),
                _ => ("UnknownError".into(), String::new()),
            };
            self.send(
                client,
                Event::RequestFailed {
                    request,
                    name: n,
                    message: m,
                },
            );
            return;
        }
        self.db_queues
            .entry((origin.clone(), name.clone()))
            .or_default()
            .push_back(DbRequest {
                client,
                request,
                open,
                state: QueueState::Fresh,
            });
        self.process_queue(&origin, &name);
    }

    fn open_conns(&self, origin: &str, name: &str) -> Vec<u64> {
        self.conns
            .iter()
            .filter(|(_, c)| c.origin == origin && c.name == name && !c.closed)
            .map(|(k, _)| *k)
            .collect()
    }

    /// Advances the connection queue of a database.
    fn process_queue(&mut self, origin: &str, name: &str) {
        let qkey = (origin.to_owned(), name.to_owned());
        loop {
            let Some(head) = self.db_queues.get(&qkey).and_then(|q| q.front()) else {
                self.db_queues.remove(&qkey);
                return;
            };
            let (client, request, open) = (head.client, head.request, head.open);
            if head.state == QueueState::Running {
                return;
            }
            let current = self
                .origins
                .get(origin)
                .and_then(|o| o.idb.as_ref())
                .and_then(|c| idb::database(c, name).ok().flatten());
            let current_version = current.map_or(0, |(_, v)| v);
            // Decide what the request needs.
            let target = match open {
                Some(requested) => {
                    let v = requested.unwrap_or(current_version.max(1));
                    if v < current_version {
                        self.send(client, Event::RequestFailed {
                            request,
                            name: "VersionError".into(),
                            message: format!(
                                "The requested version ({v}) is less than the existing version ({current_version})."
                            ),
                        });
                        self.pop_queue(&qkey);
                        continue;
                    }
                    Some(v)
                }
                None => None,
            };
            let needs_change = match target {
                Some(v) => v > current_version,
                None => true,
            };
            if !needs_change {
                // Plain open.
                let Some((db, version)) = current else {
                    self.pop_queue(&qkey);
                    continue;
                };
                let stores = self
                    .origins
                    .get(origin)
                    .and_then(|o| o.idb.as_ref())
                    .and_then(|c| idb::schema(c, db).ok())
                    .unwrap_or_default();
                let conn = self.new_conn(client, origin, name, db, version);
                self.send(
                    client,
                    Event::Opened {
                        request,
                        conn,
                        version,
                        old_version: version,
                        upgrade: None,
                        stores,
                    },
                );
                self.pop_queue(&qkey);
                continue;
            }
            // Other connections must close first.
            let open_now = self.open_conns(origin, name);
            let state = &self
                .db_queues
                .get(&qkey)
                .and_then(|q| q.front())
                .map(|h| &h.state);
            match state {
                Some(QueueState::Fresh) if !open_now.is_empty() => {
                    for c in &open_now {
                        if let Some(info) = self.conns.get(c) {
                            self.send(
                                info.client,
                                Event::VersionChange {
                                    conn: *c,
                                    old_version: info.version,
                                    new_version: target,
                                },
                            );
                        }
                    }
                    if let Some(head) = self.db_queues.get_mut(&qkey).and_then(|q| q.front_mut()) {
                        head.state = QueueState::Waiting {
                            acks: open_now.into_iter().collect(),
                            blocked_sent: false,
                        };
                    }
                    return;
                }
                Some(QueueState::Waiting { acks, blocked_sent }) if !open_now.is_empty() => {
                    if acks.is_empty() && !blocked_sent {
                        self.send(
                            client,
                            Event::Blocked {
                                request,
                                old_version: current_version,
                                new_version: target,
                            },
                        );
                        if let Some(head) =
                            self.db_queues.get_mut(&qkey).and_then(|q| q.front_mut())
                            && let QueueState::Waiting { blocked_sent, .. } = &mut head.state
                        {
                            *blocked_sent = true;
                        }
                    }
                    return;
                }
                _ => {}
            }
            // All closed: queue the upgrade or deletion as a transaction.
            if let Some(head) = self.db_queues.get_mut(&qkey).and_then(|q| q.front_mut()) {
                head.state = QueueState::Running;
            }
            let id = self.next_service_txn;
            self.next_service_txn += 1;
            let (kind, conn) = match target {
                Some(v) => {
                    let conn = self.new_conn(client, origin, name, 0, v);
                    (
                        TxnKind::Upgrade {
                            request,
                            name: name.to_owned(),
                            new_version: v,
                        },
                        conn,
                    )
                }
                None => (
                    TxnKind::Delete {
                        request,
                        name: name.to_owned(),
                    },
                    0,
                ),
            };
            self.txns.insert(
                (0, id),
                Txn {
                    client,
                    conn,
                    origin: origin.to_owned(),
                    kind,
                    ops: VecDeque::new(),
                    commit: false,
                    started: false,
                },
            );
            if let Some(o) = self.origins.get_mut(origin) {
                o.queue.push_back((0, id));
            }
            self.pump(origin);
            return;
        }
    }

    fn pop_queue(&mut self, qkey: &(String, String)) {
        if let Some(q) = self.db_queues.get_mut(qkey) {
            q.pop_front();
        }
    }

    fn new_conn(&mut self, client: u64, origin: &str, name: &str, db: i64, version: u64) -> u64 {
        let id = self.next_conn;
        self.next_conn += 1;
        self.conns.insert(
            id,
            IdbConn {
                client,
                origin: origin.to_owned(),
                name: name.to_owned(),
                db,
                version,
                closed: false,
            },
        );
        id
    }

    /// Runs what can run on an origin's IndexedDB connection.
    fn pump(&mut self, origin: &str) {
        loop {
            let Some(o) = self.origins.get_mut(origin) else {
                return;
            };
            let key = match o.running {
                Some(k) => k,
                None => match o.queue.pop_front() {
                    Some(k) => {
                        o.running = Some(k);
                        if !self.start(k) {
                            continue;
                        }
                        k
                    }
                    None => return,
                },
            };
            // Run queued operations.
            while let Some(t) = self.txns.get_mut(&key) {
                let Some((request, op)) = t.ops.pop_front() else {
                    break;
                };
                let (client, conn, txn_id) = (t.client, t.conn, key.1);
                let db = self.conns.get(&conn).map_or(0, |c| c.db);
                let quota = self.config.quota;
                let Some(o) = self.origins.get_mut(origin) else {
                    return;
                };
                let result = match (&op, o.idb.as_ref()) {
                    (IdbOp::Put { value, .. }, _) if o.usage + value.len() as u64 > quota => {
                        OpResult::Error(
                            "QuotaExceededError".into(),
                            "The origin's storage quota is exceeded.".into(),
                        )
                    }
                    (_, Some(c)) => match idb::run(c, db, &op) {
                        Ok(r) => {
                            if let IdbOp::Put { value, .. } = &op {
                                o.usage += value.len() as u64;
                            }
                            r
                        }
                        Err(e) => OpResult::Error(e.0, e.1),
                    },
                    (_, None) => OpResult::Error("UnknownError".into(), "no database".into()),
                };
                // A failed schema operation (e.g. a unique index over
                // existing records) aborts the upgrade transaction.
                let schema_failure = match (&op, &result) {
                    (
                        IdbOp::CreateIndex { .. }
                        | IdbOp::CreateStore { .. }
                        | IdbOp::RenameStore(..)
                        | IdbOp::RenameIndex(..),
                        OpResult::Error(n, m),
                    ) => Some((n.clone(), m.clone())),
                    _ => None,
                };
                self.send(
                    client,
                    Event::Result {
                        txn: txn_id,
                        request,
                        result,
                    },
                );
                if let Some(error) = schema_failure {
                    self.rollback_with(key, error);
                    break;
                }
            }
            let Some(t) = self.txns.get(&key) else {
                if let Some(o) = self.origins.get_mut(origin) {
                    o.running = None;
                }
                continue;
            };
            if !t.commit {
                return;
            }
            self.finish(key, true);
        }
    }

    /// Starts a transaction (BEGIN, upgrade/delete steps). `false` if it
    /// finished at once.
    fn start(&mut self, key: TxnKey) -> bool {
        let Some(t) = self.txns.get_mut(&key) else {
            return false;
        };
        t.started = true;
        let origin = t.origin.clone();
        let client = t.client;
        let conn_id = t.conn;
        let begin = self
            .origins
            .get(&origin)
            .and_then(|o| o.idb.as_ref())
            .map(|c| c.execute_batch("BEGIN IMMEDIATE"));
        if !matches!(begin, Some(Ok(()))) {
            self.fail_start(key);
            return false;
        }
        let Some(t) = self.txns.get(&key) else {
            return false;
        };
        match &t.kind {
            TxnKind::Normal => true,
            TxnKind::Upgrade {
                request,
                name,
                new_version,
            } => {
                let (request, name, new_version) = (*request, name.clone(), *new_version);
                let Some(c) = self.origins.get(&origin).and_then(|o| o.idb.as_ref()) else {
                    return false;
                };
                let existing = idb::database(c, &name).ok().flatten();
                let prepared =
                    (|| -> rusqlite::Result<(i64, u64, Vec<crate::protocol::StoreSchema>)> {
                        let (db, old) = match existing {
                            Some(d) => d,
                            None => (idb::create_database(c, &name)?, 0),
                        };
                        idb::set_version(c, db, new_version)?;
                        Ok((db, old, idb::schema(c, db)?))
                    })();
                match prepared {
                    Ok((db, old, stores)) => {
                        if let Some(ci) = self.conns.get_mut(&conn_id) {
                            ci.db = db;
                        }
                        self.send(
                            client,
                            Event::Opened {
                                request,
                                conn: conn_id,
                                version: new_version,
                                old_version: old,
                                upgrade: Some(key.1),
                                stores,
                            },
                        );
                        true
                    }
                    Err(e) => {
                        self.send(
                            client,
                            Event::RequestFailed {
                                request,
                                name: "UnknownError".into(),
                                message: e.to_string(),
                            },
                        );
                        self.fail_start(key);
                        false
                    }
                }
            }
            TxnKind::Delete { request, name } => {
                let (request, name) = (*request, name.clone());
                let Some(c) = self.origins.get(&origin).and_then(|o| o.idb.as_ref()) else {
                    return false;
                };
                let old = match idb::database(c, &name).ok().flatten() {
                    Some((db, v)) => {
                        let _ = idb::delete_database(c, db);
                        v
                    }
                    None => 0,
                };
                let ok = c.execute_batch("COMMIT").is_ok();
                if !ok {
                    let _ = c.execute_batch("ROLLBACK");
                }
                if let Some(o) = self.origins.get_mut(&origin) {
                    o.running = None;
                    o.usage = site::usage(&o.site).unwrap_or(0)
                        + o.idb.as_ref().and_then(|c| idb::usage(c).ok()).unwrap_or(0);
                    Self::touch(o);
                }
                self.txns.remove(&key);
                self.send(
                    client,
                    if ok {
                        Event::Deleted {
                            request,
                            old_version: old,
                        }
                    } else {
                        Event::RequestFailed {
                            request,
                            name: "UnknownError".into(),
                            message: "The database could not be deleted.".into(),
                        }
                    },
                );
                let qkey = (origin.clone(), name.clone());
                self.pop_queue(&qkey);
                self.process_queue(&origin, &name);
                false
            }
        }
    }

    fn fail_start(&mut self, key: TxnKey) {
        if let Some(t) = self.txns.get(&key) {
            let origin = t.origin.clone();
            if let Some(o) = self.origins.get_mut(&origin)
                && o.running == Some(key)
            {
                o.running = None;
            }
        }
        self.end_txn(
            key,
            Some((
                "UnknownError".into(),
                "The transaction could not start.".into(),
            )),
        );
    }

    /// Commits (or rolls back on failure) the running transaction `key`.
    fn finish(&mut self, key: TxnKey, commit: bool) {
        let Some(t) = self.txns.get(&key) else {
            return;
        };
        let origin = t.origin.clone();
        let mut error = None;
        if let Some(o) = self.origins.get_mut(&origin) {
            if let Some(c) = o.idb.as_ref() {
                if commit {
                    if let Err(e) = c.execute_batch("COMMIT") {
                        let _ = c.execute_batch("ROLLBACK");
                        error = Some(("UnknownError".into(), format!("commit failed: {e}")));
                    }
                } else {
                    let _ = c.execute_batch("ROLLBACK");
                    error = abort_error();
                }
            }
            if o.running == Some(key) {
                o.running = None;
            }
            if commit && error.is_none() {
                Self::touch(o);
            } else {
                o.usage = site::usage(&o.site).unwrap_or(0)
                    + o.idb.as_ref().and_then(|c| idb::usage(c).ok()).unwrap_or(0);
            }
        }
        self.end_txn(key, error);
    }

    /// Removes a finished transaction and reports it.
    fn end_txn(&mut self, key: TxnKey, error: Option<(String, String)>) {
        let Some(t) = self.txns.remove(&key) else {
            return;
        };
        // Failed requests of the transaction's remaining operations.
        self.send(
            t.client,
            Event::TxnDone {
                txn: key.1,
                error: error.clone(),
            },
        );
        match t.kind {
            TxnKind::Upgrade { name, .. } => {
                if error.is_some() {
                    // The open failed: the connection goes away.
                    if let Some(c) = self.conns.get_mut(&t.conn) {
                        c.closed = true;
                    }
                }
                let qkey = (t.origin.clone(), name.clone());
                self.pop_queue(&qkey);
                self.process_queue(&t.origin, &name);
            }
            TxnKind::Delete { name, .. } => {
                let qkey = (t.origin.clone(), name.clone());
                self.pop_queue(&qkey);
                self.process_queue(&t.origin, &name);
            }
            TxnKind::Normal => {}
        }
        if self
            .conns
            .get(&t.conn)
            .is_some_and(|c| c.closed && !self.txns.values().any(|x| x.conn == t.conn))
        {
            let name = self.conns.get(&t.conn).map(|c| c.name.clone());
            self.conns.remove(&t.conn);
            if let Some(name) = name {
                self.process_queue(&t.origin, &name);
            }
        }
    }

    /// Rolls back the running transaction `key`, reporting `error`.
    fn rollback_with(&mut self, key: TxnKey, error: (String, String)) {
        let Some(t) = self.txns.get(&key) else {
            return;
        };
        let origin = t.origin.clone();
        if let Some(o) = self.origins.get_mut(&origin) {
            if let Some(c) = o.idb.as_ref() {
                let _ = c.execute_batch("ROLLBACK");
            }
            if o.running == Some(key) {
                o.running = None;
            }
        }
        self.end_txn(key, Some(error));
    }

    fn abort_txn(&mut self, key: TxnKey, report: bool) {
        let Some(t) = self.txns.get(&key) else {
            return;
        };
        let origin = t.origin.clone();
        let running = self
            .origins
            .get(&origin)
            .is_some_and(|o| o.running == Some(key));
        if running {
            self.finish(key, false);
        } else {
            if let Some(o) = self.origins.get_mut(&origin) {
                o.queue.retain(|k| *k != key);
            }
            if report {
                self.end_txn(key, abort_error());
            } else {
                // The client is gone: no event, but still clean up.
                let t = self.txns.remove(&key);
                if let Some(TxnKind::Upgrade { name, .. } | TxnKind::Delete { name, .. }) =
                    t.map(|t| t.kind)
                {
                    let qkey = (origin.clone(), name.clone());
                    self.pop_queue(&qkey);
                    self.process_queue(&origin, &name);
                }
            }
        }
        self.pump(&origin);
    }

    fn usage_list(&mut self) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let Some(dir) = self.config.dir.clone() else {
            return self
                .origins
                .iter()
                .map(|(k, o)| (k.clone(), o.usage))
                .collect();
        };
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let Ok(origin) = std::fs::read_to_string(e.path().join("origin")) else {
                    continue;
                };
                // The databases and the OPFS contents (`opfs/`).
                let size: u64 = std::fs::read_dir(e.path())
                    .map(|d| {
                        d.flatten()
                            .filter_map(|f| {
                                let m = f.metadata().ok()?;
                                Some(if m.is_dir() {
                                    std::fs::read_dir(f.path())
                                        .map(|sub| {
                                            sub.flatten()
                                                .filter_map(|x| x.metadata().ok())
                                                .filter(std::fs::Metadata::is_file)
                                                .map(|m| m.len())
                                                .sum()
                                        })
                                        .unwrap_or(0)
                                } else {
                                    m.len()
                                })
                            })
                            .sum()
                    })
                    .unwrap_or(0);
                out.push((origin, size));
            }
        }
        out.sort();
        out
    }

    /// Deletes site data (see [`Call::ClearSiteData`]).
    fn clear(&mut self, since: Option<i64>, only: Option<&[String]>) {
        // Every origin with data: loaded ones and those on disk.
        let mut all: Vec<String> = self.origins.keys().cloned().collect();
        if let Some(dir) = &self.config.dir
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for e in entries.flatten() {
                if let Ok(o) = std::fs::read_to_string(e.path().join("origin"))
                    && !all.contains(&o)
                {
                    all.push(o);
                }
            }
        }
        for origin in all {
            if only.is_some_and(|l| !l.iter().any(|o| key_matches(&origin, o))) {
                continue;
            }
            if let Some(since) = since {
                let modified = match self.origins.get(&origin) {
                    Some(o) => site::meta(&o.site, "modified").ok().flatten(),
                    None => self.config.dir.as_ref().and_then(|d| {
                        let path = d.join(origin_dir_name(&origin)).join("site.sqlite");
                        crate::db::open(Some(&path), site::MIGRATIONS)
                            .ok()
                            .and_then(|c| site::meta(&c, "modified").ok().flatten())
                    }),
                };
                let modified: i64 = modified.and_then(|m| m.parse().ok()).unwrap_or(0);
                if modified < since {
                    continue;
                }
            }
            self.clear_origin(&origin);
        }
        self.sessions.clear();
    }

    fn clear_origin(&mut self, origin: &str) {
        // Close connections and abort transactions of the origin.
        let txns: Vec<TxnKey> = self
            .txns
            .iter()
            .filter(|(_, t)| t.origin == origin)
            .map(|(k, _)| *k)
            .collect();
        for k in txns {
            self.abort_txn(k, true);
        }
        let conns: Vec<(u64, u64)> = self
            .conns
            .iter()
            .filter(|(_, c)| c.origin == origin && !c.closed)
            .map(|(k, c)| (*k, c.client))
            .collect();
        for (conn, client) in conns {
            self.send(client, Event::ForcedClose { conn });
            self.close_conn(conn);
        }
        self.fs.clear_key(origin);
        self.origins.remove(origin);
        if let Some(dir) = &self.config.dir {
            let _ = std::fs::remove_dir_all(dir.join(origin_dir_name(origin)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::idb::key::Key;
    use crate::protocol::{Fetch, KeyRange, TxnMode};

    type Events = Arc<Mutex<Vec<Event>>>;

    fn client(core: &mut Core, id: u64, lock: Option<SiteLock>) -> Events {
        let events: Events = Arc::default();
        let e = events.clone();
        core.add_client(id, lock, id, Arc::new(move |ev| e.lock().unwrap().push(ev)));
        events
    }

    fn take(e: &Events) -> Vec<Event> {
        std::mem::take(&mut *e.lock().unwrap())
    }

    const ORIGIN: &str = "https://example.com";

    fn set(core: &mut Core, c: u64, k: &str, v: &str) -> Result<Reply, Violation> {
        core.call(
            c,
            Call::Storage {
                origin: ORIGIN.into(),
                area: Area::Local,
                op: StorageOp::Set(k.into(), v.into()),
                url: "https://example.com/".into(),
                source: 1,
            },
        )
    }

    #[test]
    fn site_lock_is_enforced() {
        let mut core = Core::new(Config::new(None));
        client(
            &mut core,
            1,
            Some(SiteLock::Site("https://example.com".into())),
        );
        assert_eq!(set(&mut core, 1, "a", "b").unwrap(), Reply::Ok);
        // Browser-only calls are violations from renderers.
        assert!(
            core.call(
                1,
                Call::ClearSiteData {
                    since: None,
                    origins: None
                }
            )
            .is_err()
        );
        // Opaque origins get SecurityError (not a violation).
        let r = core
            .call(
                1,
                Call::Storage {
                    origin: "null".into(),
                    area: Area::Local,
                    op: StorageOp::Length,
                    url: String::new(),
                    source: 0,
                },
            )
            .unwrap();
        assert!(matches!(r, Reply::Error(n, _) if n == "SecurityError"));
    }

    fn local(core: &mut Core, c: u64, origin: &str, op: StorageOp) -> Result<Reply, Violation> {
        core.call(
            c,
            Call::Storage {
                origin: origin.into(),
                area: Area::Local,
                op,
                url: format!("{origin}/"),
                source: 0,
            },
        )
    }

    /// An out-of-process iframe (a renderer locked to the frame's own site,
    /// embedded under another top-level site) gets the same partitioned key
    /// as the frame got inside its embedder's renderer, never the site's
    /// first-party data (D-26).
    #[test]
    fn out_of_process_frames_are_partitioned_by_the_top_level_site() {
        let mut core = Core::new(Config::new(None));
        let cdn = Some(SiteLock::Site("https://cdn.test".into()));
        client(
            &mut core,
            1,
            Some(SiteLock::Site("https://example.com".into())),
        );
        client(&mut core, 2, cdn.clone());
        client(&mut core, 3, cdn);
        core.set_top_level(3, SiteLock::Site("https://example.com".into()));
        let third = "https://cdn.test";
        let set = |k: &str, v: &str| StorageOp::Set(k.into(), v.into());
        let get = || StorageOp::Get("k".into());
        assert_eq!(
            local(&mut core, 2, third, set("k", "first")).unwrap(),
            Reply::Ok
        );
        // The in-process frame of cdn.test inside example.com.
        assert_eq!(
            local(&mut core, 1, third, set("k", "under-example")).unwrap(),
            Reply::Ok
        );
        // The out-of-process frame sees the partition, not first-party data.
        assert_eq!(
            local(&mut core, 3, third, get()).unwrap(),
            Reply::Value(Some("under-example".into()))
        );
        assert_eq!(
            local(&mut core, 2, third, get()).unwrap(),
            Reply::Value(Some("first".into()))
        );
        // It never reaches the embedder's first-party data either.
        let top = "https://example.com";
        assert_eq!(
            local(&mut core, 1, top, set("k", "top")).unwrap(),
            Reply::Ok
        );
        assert_eq!(local(&mut core, 3, top, get()).unwrap(), Reply::Value(None));
    }

    /// A cross-site iframe in a locked renderer (iframes run in their
    /// parent's renderer) gets storage partitioned by the renderer's site,
    /// not a violation: the renderer is not terminated, and it never
    /// reaches the other site's first-party data.
    #[test]
    fn cross_site_frames_get_partitioned_storage() {
        let mut core = Core::new(Config::new(None));
        client(
            &mut core,
            1,
            Some(SiteLock::Site("https://example.com".into())),
        );
        client(
            &mut core,
            2,
            Some(SiteLock::Site("https://cdn.test".into())),
        );
        client(
            &mut core,
            3,
            Some(SiteLock::Site("https://other.test".into())),
        );
        let third = "https://cdn.test";
        // The cdn's own (first-party) data.
        let set = |k: &str, v: &str| StorageOp::Set(k.into(), v.into());
        assert_eq!(
            local(&mut core, 2, third, set("k", "first")).unwrap(),
            Reply::Ok
        );
        // An iframe of cdn.test inside example.com: no violation, its own partition.
        assert_eq!(
            local(&mut core, 1, third, set("k", "under-example")).unwrap(),
            Reply::Ok
        );
        let get = || StorageOp::Get("k".into());
        assert_eq!(
            local(&mut core, 1, third, get()).unwrap(),
            Reply::Value(Some("under-example".into()))
        );
        assert_eq!(
            local(&mut core, 2, third, get()).unwrap(),
            Reply::Value(Some("first".into()))
        );
        // Another embedding site sees neither.
        assert_eq!(
            local(&mut core, 3, third, get()).unwrap(),
            Reply::Value(None)
        );
        // IndexedDB opens too (no violation).
        let r = core.post(
            1,
            Post::Open {
                request: 1,
                origin: third.into(),
                name: "db".into(),
                version: None,
            },
        );
        assert!(r.is_ok());
        // Service workers stay first-party: SecurityError, not a violation.
        let r = core
            .call(
                1,
                Call::ServiceWorkers {
                    origin: third.into(),
                    op: crate::service_workers::SwOp::List,
                },
            )
            .unwrap();
        assert!(matches!(r, Reply::Error(n, _) if n == "SecurityError"));
        // Clearing cdn.test's data also clears its partitions.
        core.clear(None, Some(&[third.to_owned()]));
        assert_eq!(
            local(&mut core, 1, third, get()).unwrap(),
            Reply::Value(None)
        );
        assert_eq!(
            local(&mut core, 2, third, get()).unwrap(),
            Reply::Value(None)
        );
    }

    #[test]
    fn web_storage_quota_and_events() {
        let mut core = Core::new(Config::new(None));
        let lock = Some(SiteLock::Site("https://example.com".into()));
        let e1 = client(&mut core, 1, lock.clone());
        let e2 = client(&mut core, 2, lock);
        set(&mut core, 1, "k", "v").unwrap();
        let ev = take(&e2);
        assert!(
            matches!(&ev[..], [Event::Storage { key: Some(k), new: Some(v), .. }] if k == "k" && v == "v")
        );
        assert_eq!(take(&e1).len(), 1, "the changing renderer gets it too");
        let big = "x".repeat(site::WEB_STORAGE_QUOTA);
        let r = set(&mut core, 1, "big", &big).unwrap();
        assert!(matches!(r, Reply::Error(n, _) if n == "QuotaExceededError"));
        // Session storage is per namespace: client 2 does not see client 1's.
        core.call(
            1,
            Call::Storage {
                origin: ORIGIN.into(),
                area: Area::Session,
                op: StorageOp::Set("s".into(), "1".into()),
                url: String::new(),
                source: 0,
            },
        )
        .unwrap();
        let r = core
            .call(
                2,
                Call::Storage {
                    origin: ORIGIN.into(),
                    area: Area::Session,
                    op: StorageOp::Get("s".into()),
                    url: String::new(),
                    source: 0,
                },
            )
            .unwrap();
        assert_eq!(r, Reply::Value(None));
    }

    #[test]
    fn local_storage_persists() {
        let dir = crate::test_dir("core-persist");
        {
            let mut core = Core::new(Config::new(Some(dir.clone())));
            client(&mut core, 1, None);
            set(&mut core, 1, "k", "v").unwrap();
        }
        let mut core = Core::new(Config::new(Some(dir)));
        client(&mut core, 1, None);
        let r = core
            .call(
                1,
                Call::Storage {
                    origin: ORIGIN.into(),
                    area: Area::Local,
                    op: StorageOp::Get("k".into()),
                    url: String::new(),
                    source: 0,
                },
            )
            .unwrap();
        assert_eq!(r, Reply::Value(Some("v".into())));
    }

    fn opened(events: &[Event]) -> Option<(u64, Option<u64>)> {
        events.iter().find_map(|e| match e {
            Event::Opened { conn, upgrade, .. } => Some((*conn, *upgrade)),
            _ => None,
        })
    }

    #[test]
    fn idb_upgrade_versionchange_and_blocked() {
        let mut core = Core::new(Config::new(None));
        let e = client(&mut core, 1, None);
        let open = |core: &mut Core, req, version| {
            core.post(
                1,
                Post::Open {
                    request: req,
                    origin: ORIGIN.into(),
                    name: "db".into(),
                    version,
                },
            )
            .unwrap()
        };
        open(&mut core, 1, None);
        let (conn, upgrade) = opened(&take(&e)).unwrap();
        let up = upgrade.unwrap();
        core.post(
            1,
            Post::Op {
                txn: up,
                request: 10,
                op: IdbOp::CreateStore {
                    name: "s".into(),
                    key_path: None,
                    auto_increment: true,
                },
            },
        )
        .unwrap();
        core.post(
            1,
            Post::Op {
                txn: up,
                request: 11,
                op: IdbOp::Put {
                    store: "s".into(),
                    value: crate::idb::value::Writer::new().number(1.0).finish(),
                    key: None,
                    overwrite: false,
                },
            },
        )
        .unwrap();
        core.post(1, Post::Commit { txn: up }).unwrap();
        let ev = take(&e);
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::TxnDone { error: None, .. }))
        );
        // A second open at version 2 notifies the first connection.
        open(&mut core, 2, Some(2));
        let ev = take(&e);
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::VersionChange { conn: c, .. } if *c == conn))
        );
        core.post(1, Post::VersionChangeDone { conn }).unwrap();
        let ev = take(&e);
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::Blocked { request: 2, .. }))
        );
        core.post(1, Post::Close { conn }).unwrap();
        let (conn2, up2) = opened(&take(&e)).unwrap();
        assert!(up2.is_some());
        // Abort the upgrade: the version stays 1.
        core.post(1, Post::Abort { txn: up2.unwrap() }).unwrap();
        let _ = take(&e);
        let r = core
            .call(
                1,
                Call::Databases {
                    origin: ORIGIN.into(),
                },
            )
            .unwrap();
        assert_eq!(r, Reply::Databases(vec![("db".into(), 1)]));
        let _ = conn2;
        // A readonly transaction reads the record.
        open(&mut core, 3, None);
        let (conn3, _) = opened(&take(&e)).unwrap();
        core.post(
            1,
            Post::Begin {
                conn: conn3,
                txn: 5,
                scope: vec!["s".into()],
                mode: TxnMode::ReadOnly,
            },
        )
        .unwrap();
        core.post(
            1,
            Post::Op {
                txn: 5,
                request: 20,
                op: IdbOp::Get {
                    store: "s".into(),
                    index: None,
                    range: KeyRange::only(Key::number(1.0)),
                    fetch: Fetch::Values,
                },
            },
        )
        .unwrap();
        let ev = take(&e);
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::Result {
                request: 20,
                result: OpResult::Record(Some(_)),
                ..
            }
        )));
        core.post(1, Post::Commit { txn: 5 }).unwrap();
        // Delete the database (the open connection gets versionchange).
        core.post(
            1,
            Post::DeleteDatabase {
                request: 4,
                origin: ORIGIN.into(),
                name: "db".into(),
            },
        )
        .unwrap();
        core.post(1, Post::Close { conn: conn3 }).unwrap();
        let ev = take(&e);
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::Deleted {
                request: 4,
                old_version: 1
            }
        )));
    }

    #[test]
    fn transactions_of_two_clients_serialize() {
        let mut core = Core::new(Config::new(None));
        let e1 = client(&mut core, 1, None);
        let e2 = client(&mut core, 2, None);
        for (c, e) in [(1, &e1), (2, &e2)] {
            core.post(
                c,
                Post::Open {
                    request: 1,
                    origin: ORIGIN.into(),
                    name: "db".into(),
                    version: None,
                },
            )
            .unwrap();
            let (_, up) = opened(&take(e)).unwrap();
            if let Some(up) = up {
                core.post(
                    c,
                    Post::Op {
                        txn: up,
                        request: 1,
                        op: IdbOp::CreateStore {
                            name: "s".into(),
                            key_path: None,
                            auto_increment: false,
                        },
                    },
                )
                .unwrap();
                core.post(c, Post::Commit { txn: up }).unwrap();
                let _ = take(e);
            }
        }
        // Client 1's transaction is running; client 2's waits.
        let conn_of = |core: &Core, client| {
            core.conns
                .iter()
                .find(|(_, c)| c.client == client && !c.closed)
                .map(|(k, _)| *k)
                .unwrap()
        };
        let (c1, c2) = (conn_of(&core, 1), conn_of(&core, 2));
        core.post(
            1,
            Post::Begin {
                conn: c1,
                txn: 1,
                scope: vec![],
                mode: TxnMode::ReadWrite,
            },
        )
        .unwrap();
        core.post(
            2,
            Post::Begin {
                conn: c2,
                txn: 1,
                scope: vec![],
                mode: TxnMode::ReadWrite,
            },
        )
        .unwrap();
        core.post(
            2,
            Post::Op {
                txn: 1,
                request: 9,
                op: IdbOp::Count {
                    store: "s".into(),
                    index: None,
                    range: KeyRange::default(),
                },
            },
        )
        .unwrap();
        assert!(take(&e2).is_empty(), "waits for client 1");
        // Client 1 disconnects: its transaction rolls back, client 2 runs.
        core.remove_client(1);
        let ev = take(&e2);
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::Result { request: 9, .. }))
        );
    }
}
