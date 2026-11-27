//! The network service's side of the HTTP cache: the memory tier and the
//! broker to the persistent tier the browser keeps (see
//! [`crate::http_cache`] for the design).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rustomium_ipc::Sender;
use rustomium_url::Url;
use tokio::sync::oneshot;

use crate::http_cache::{CachedResponse, MemoryCache, cache_key};
use crate::protocol::{CacheLookupId, FetchRequest, FromNetwork, RequestMode};
use crate::site_lock::SiteLock;

/// How long a lookup in the browser's store may take before the fetch
/// goes to the network.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug)]
struct State {
    /// Off until the browser enables the cache (tests, embedders and
    /// headless runs without a profile start without one).
    enabled: bool,
    /// Entries also go to (and come from) the browser's store.
    persistent: bool,
    memory: MemoryCache,
}

/// The cache state shared by all connections of a service.
pub(crate) struct CacheService {
    state: Mutex<State>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Option<CachedResponse>>>>,
    next: AtomicU64,
    /// The control connection (the browser).
    control: Sender<FromNetwork>,
}

impl std::fmt::Debug for CacheService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheService").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The site part of a cache partition for a URL or origin string.
fn site_of(url: &str) -> Option<String> {
    match SiteLock::for_url_str(url) {
        SiteLock::Site(s) => Some(s),
        SiteLock::File | SiteLock::Opaque => None,
    }
}

impl CacheService {
    pub(crate) fn new(control: Sender<FromNetwork>) -> CacheService {
        CacheService {
            state: Mutex::new(State {
                enabled: false,
                persistent: false,
                memory: MemoryCache::new(crate::http_cache::DEFAULT_MEMORY_CACHE_BYTES),
            }),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            control,
        }
    }

    /// Turns the cache on (`ToNetwork::EnableHttpCache`).
    pub(crate) fn enable(&self, persistent: bool, memory_bytes: u64) {
        let mut s = lock(&self.state);
        s.enabled = true;
        s.persistent = persistent;
        s.memory.set_max_bytes(memory_bytes.max(1024 * 1024));
    }

    /// Whether the cache is on.
    pub(crate) fn enabled(&self) -> bool {
        lock(&self.state).enabled
    }

    /// The cache key for `request` to `url` on a connection with `lock`,
    /// or `None` if the request does not use the cache (opaque or `file:`
    /// documents, non-HTTP URLs, the cache is off).
    pub(crate) fn key_for(
        &self,
        request: &FetchRequest,
        url: &Url,
        lock: Option<&crate::site_lock::BoundLock>,
    ) -> Option<String> {
        if !self.enabled() || !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let top = match lock.map(crate::site_lock::BoundLock::top_level) {
            // The connection's top-level site, never what the renderer
            // claims.
            Some(SiteLock::Site(s)) => s.clone(),
            Some(SiteLock::File | SiteLock::Opaque) => return None,
            None => match &request.origin {
                Some(o) if o != "null" => site_of(o)?,
                Some(_) => return None,
                None => site_of(&url.href())?,
            },
        };
        let frame = match &request.origin {
            Some(o) if o == "null" => return None,
            Some(o) => site_of(o)?,
            None if request.mode == RequestMode::Navigate => top.clone(),
            None => return None,
        };
        Some(cache_key(&top, &frame, &url.href()))
    }

    /// The stored response for `key`: the memory tier, then the browser's
    /// store (persistent mode).
    pub(crate) async fn lookup(&self, key: &str) -> Option<CachedResponse> {
        let persistent = {
            let mut s = lock(&self.state);
            if let Some(e) = s.memory.get(key) {
                return Some(e);
            }
            s.persistent
        };
        if !persistent {
            return None;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        rustomium_base::trace::async_begin(
            rustomium_base::trace::Category::Net,
            "CacheLookup",
            id | 1 << 48,
            Vec::new(),
        );
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let sent = self
            .control
            .send(FromNetwork::HttpCacheLookup {
                id: CacheLookupId(id),
                key: key.to_owned(),
            })
            .is_ok();
        let entry = if sent {
            tokio::time::timeout(LOOKUP_TIMEOUT, rx)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        } else {
            None
        };
        lock(&self.pending).remove(&id);
        rustomium_base::trace::async_end(
            rustomium_base::trace::Category::Net,
            "CacheLookup",
            id | 1 << 48,
            rustomium_base::trace_args![("hit", entry.is_some())],
        );
        let entry = entry.filter(CachedResponse::is_sane)?;
        lock(&self.state).memory.put(key.to_owned(), entry.clone());
        Some(entry)
    }

    /// The browser's answer to a lookup.
    pub(crate) fn answer(&self, id: CacheLookupId, entry: Option<CachedResponse>) {
        if let Some(tx) = lock(&self.pending).remove(&id.0) {
            let _ = tx.send(entry);
        }
    }

    /// Stores `entry` under `key` (memory tier and, in persistent mode, the
    /// browser's store).
    pub(crate) fn store(&self, key: &str, entry: CachedResponse) {
        let persistent = {
            let mut s = lock(&self.state);
            if !s.enabled {
                return;
            }
            s.memory.put(key.to_owned(), entry.clone());
            s.persistent
        };
        if persistent && entry.is_sane() {
            let _ = self.control.send(FromNetwork::HttpCacheStore {
                key: key.to_owned(),
                entry: Box::new(entry),
            });
        }
    }

    /// Removes the entry for `key` everywhere.
    pub(crate) fn remove(&self, key: &str) {
        let persistent = {
            let mut s = lock(&self.state);
            s.memory.remove(key);
            s.persistent
        };
        if persistent {
            let _ = self.control.send(FromNetwork::HttpCacheRemove {
                key: key.to_owned(),
            });
        }
    }

    /// Clears the memory tier (`ToNetwork::ClearHttpCache`; the browser
    /// clears its store itself).
    pub(crate) fn clear(&self, since_ms: Option<i64>) {
        lock(&self.state).memory.clear_since(since_ms);
    }
}
