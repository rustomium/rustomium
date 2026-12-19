//! Splits the events of one storage connection among the runtimes (page,
//! workers) that share it: IndexedDB results go to the runtime that made the
//! request (by request, connection and transaction id), `storage` events to
//! all. Used by the renderer and the conformance runner.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_storage::StorageBackend;
use rustomium_storage::protocol::{Call, Event as StorageEvent, FsOp, Post, Reply};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who made a request, connection or transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Owned {
    Request(u64),
    Conn(u64),
    Txn(u64),
    /// A Web Locks request (held or queued) or query.
    Lock(u64),
}

pub type ConsumerWaker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct RouterState {
    owners: HashMap<Owned, u64>,
    queues: HashMap<u64, VecDeque<StorageEvent>>,
    wakers: HashMap<u64, ConsumerWaker>,
    /// Open/delete requests of runtimes that are gone: a connection they
    /// still open is closed (and its upgrade aborted) as soon as it opens.
    orphans: HashSet<u64>,
    /// Open writable streams (`false`) and access handles (`true`) of the
    /// file system: their runtime and storage key, so a runtime that goes
    /// away releases their locks.
    fs: HashMap<(bool, u64), (u64, String)>,
    next: u64,
}

/// Splits the events of one storage connection among several runtimes.
pub struct StorageRouter {
    client: Arc<dyn StorageBackend + Send + Sync>,
    state: Mutex<RouterState>,
}

impl std::fmt::Debug for StorageRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageRouter").finish_non_exhaustive()
    }
}

impl StorageRouter {
    /// A router over `client`. Embedders whose backend reports events
    /// asynchronously call [`StorageRouter::distribute`] when they arrive.
    pub fn new(client: Arc<dyn StorageBackend + Send + Sync>) -> Arc<StorageRouter> {
        Arc::new(StorageRouter {
            client,
            state: Mutex::new(RouterState::default()),
        })
    }

    /// A backend for one runtime; `waker` is called when an event for it
    /// arrives.
    pub fn consumer(self: &Arc<Self>, waker: ConsumerWaker) -> RoutedBackend {
        let mut st = lock(&self.state);
        st.next += 1;
        let id = st.next;
        st.queues.insert(id, VecDeque::new());
        st.wakers.insert(id, waker);
        RoutedBackend {
            router: self.clone(),
            id,
        }
    }

    /// Forgets a runtime that is gone (a terminated worker, a closed page)
    /// and releases what it still holds in the backend: its transactions
    /// are aborted and its connections closed, as when the global is
    /// destroyed. Otherwise an upgrade it started would block every later
    /// `open()` of the database forever.
    fn remove(&self, id: u64) {
        let mut cleanup = Vec::new();
        let fs_cleanup;
        {
            let mut st = lock(&self.state);
            st.queues.remove(&id);
            st.wakers.remove(&id);
            let mut txns = Vec::new();
            let mut conns = Vec::new();
            let mut requests = Vec::new();
            let mut locks = Vec::new();
            st.owners.retain(|k, c| {
                if *c != id {
                    return true;
                }
                match *k {
                    Owned::Txn(t) => txns.push(t),
                    Owned::Conn(c) => conns.push(c),
                    Owned::Request(r) => requests.push(r),
                    Owned::Lock(r) => locks.push(r),
                }
                false
            });
            // Requests still unanswered (answered ones were forgotten).
            st.orphans.extend(requests);
            // Its writable streams are dropped, its access handles closed.
            let mut files: Vec<((bool, u64), String)> = Vec::new();
            st.fs.retain(|k, (c, origin)| {
                if *c != id {
                    return true;
                }
                files.push((*k, std::mem::take(origin)));
                false
            });
            files.sort_unstable();
            fs_cleanup = files;
            txns.sort_unstable();
            conns.sort_unstable();
            cleanup.extend(txns.into_iter().map(|txn| Post::Abort { txn }));
            cleanup.extend(conns.into_iter().map(|conn| Post::Close { conn }));
            // Its locks are released, its lock requests dropped.
            locks.sort_unstable();
            cleanup.extend(
                locks
                    .into_iter()
                    .map(|request| Post::LockRelease { request }),
            );
        }
        for ((access, id), origin) in fs_cleanup {
            let op = if access {
                FsOp::AccessClose { id }
            } else {
                FsOp::WritableClose { id, commit: false }
            };
            let _ = self.client.call(Call::Fs { origin, op });
        }
        self.post_cleanup(cleanup);
    }

    /// Sends the releases of a gone runtime (their events have no owner
    /// and are dropped by [`StorageRouter::distribute`]).
    fn post_cleanup(&self, posts: Vec<Post>) {
        if posts.is_empty() {
            return;
        }
        for post in posts {
            self.client.post(post);
        }
        self.distribute();
    }

    fn own(&self, consumer: u64, what: Owned) {
        lock(&self.state).owners.insert(what, consumer);
    }

    /// Moves the connection's events to the queues of their runtimes and
    /// wakes those runtimes.
    pub fn distribute(&self) {
        let mut wake: Vec<ConsumerWaker> = Vec::new();
        let mut cleanup = Vec::new();
        {
            let mut st = lock(&self.state);
            while let Some(ev) = self.client.poll_event() {
                let owner = |st: &RouterState, k: Owned| st.owners.get(&k).copied();
                let targets: Vec<u64> = match &ev {
                    StorageEvent::Storage { .. } => st.queues.keys().copied().collect(),
                    StorageEvent::Opened {
                        request,
                        conn,
                        upgrade,
                        ..
                    } => {
                        if st.orphans.remove(request) {
                            // Opened for a runtime that is gone.
                            cleanup.extend(upgrade.map(|txn| Post::Abort { txn }));
                            cleanup.push(Post::Close { conn: *conn });
                            continue;
                        }
                        // Answered: the request id is not used again.
                        let o = st.owners.remove(&Owned::Request(*request));
                        if let Some(o) = o {
                            st.owners.insert(Owned::Conn(*conn), o);
                            if let Some(t) = upgrade {
                                st.owners.insert(Owned::Txn(*t), o);
                            }
                        }
                        o.into_iter().collect()
                    }
                    StorageEvent::RequestFailed { request, .. }
                    | StorageEvent::Deleted { request, .. } => {
                        st.orphans.remove(request);
                        st.owners
                            .remove(&Owned::Request(*request))
                            .into_iter()
                            .collect()
                    }
                    StorageEvent::Blocked { request, .. } => {
                        owner(&st, Owned::Request(*request)).into_iter().collect()
                    }
                    StorageEvent::VersionChange { conn, .. }
                    | StorageEvent::ForcedClose { conn, .. } => {
                        owner(&st, Owned::Conn(*conn)).into_iter().collect()
                    }
                    StorageEvent::Result { txn, request, .. } => {
                        // Answered (a cursor's next step posts the request
                        // id again, which records its owner again).
                        st.orphans.remove(request);
                        st.owners
                            .remove(&Owned::Request(*request))
                            .or_else(|| owner(&st, Owned::Txn(*txn)))
                            .into_iter()
                            .collect()
                    }
                    StorageEvent::TxnDone { txn, .. } => {
                        owner(&st, Owned::Txn(*txn)).into_iter().collect()
                    }
                    StorageEvent::LockGranted { request } => {
                        owner(&st, Owned::Lock(*request)).into_iter().collect()
                    }
                    StorageEvent::LockNotAvailable { request }
                    | StorageEvent::LockStolen { request }
                    | StorageEvent::LockSnapshot { request, .. } => st
                        .owners
                        .remove(&Owned::Lock(*request))
                        .into_iter()
                        .collect(),
                    #[allow(unreachable_patterns)]
                    _ => st.queues.keys().copied().collect(),
                };
                for t in targets {
                    if let Some(q) = st.queues.get_mut(&t) {
                        q.push_back(ev.clone());
                        if let Some(w) = st.wakers.get(&t) {
                            wake.push(w.clone());
                        }
                    }
                }
            }
        }
        for w in wake {
            w();
        }
        self.post_cleanup(cleanup);
    }
}

/// One runtime's view of the routed storage connection.
pub struct RoutedBackend {
    router: Arc<StorageRouter>,
    id: u64,
}

impl std::fmt::Debug for RoutedBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutedBackend")
            .field("id", &self.id)
            .finish()
    }
}

impl Drop for RoutedBackend {
    fn drop(&mut self) {
        self.router.remove(self.id);
    }
}

impl StorageBackend for RoutedBackend {
    fn call(&self, call: Call) -> Reply {
        // File system streams and access handles: whose they are.
        let fs = match &call {
            Call::Fs { origin, op } => match op {
                FsOp::OpenWritable { .. } => Some((origin.clone(), None, false)),
                FsOp::OpenAccess { .. } => Some((origin.clone(), None, true)),
                FsOp::WritableClose { id, .. } => Some((String::new(), Some(*id), false)),
                FsOp::AccessClose { id } => Some((String::new(), Some(*id), true)),
                _ => None,
            },
            _ => None,
        };
        let reply = self.router.client.call(call);
        if let Some((origin, closed, access)) = fs {
            let mut st = lock(&self.router.state);
            match (closed, &reply) {
                (Some(id), _) => {
                    st.fs.remove(&(access, id));
                }
                (None, Reply::FsStream { id, .. } | Reply::FsAccess { id, .. }) => {
                    st.fs.insert((access, *id), (self.id, origin));
                }
                _ => {}
            }
        }
        reply
    }

    fn post(&self, post: Post) {
        match &post {
            Post::Open { request, .. } | Post::DeleteDatabase { request, .. } => {
                self.router.own(self.id, Owned::Request(*request));
            }
            Post::Begin { conn, txn, .. } => {
                self.router.own(self.id, Owned::Conn(*conn));
                self.router.own(self.id, Owned::Txn(*txn));
            }
            Post::Op { txn, request, .. } => {
                self.router.own(self.id, Owned::Txn(*txn));
                self.router.own(self.id, Owned::Request(*request));
            }
            Post::LockRequest { request, .. } | Post::LockQuery { request, .. } => {
                self.router.own(self.id, Owned::Lock(*request));
            }
            Post::LockRelease { request } => {
                lock(&self.router.state)
                    .owners
                    .remove(&Owned::Lock(*request));
            }
            _ => {}
        }
        self.router.client.post(post);
        // Backends that answer synchronously queued the events already.
        self.router.distribute();
    }

    fn poll_event(&self) -> Option<StorageEvent> {
        self.router.distribute();
        lock(&self.router.state)
            .queues
            .get_mut(&self.id)
            .and_then(VecDeque::pop_front)
    }

    fn allows(&self, origin: &str) -> bool {
        self.router.client.allows(origin)
    }
}
