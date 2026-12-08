//! Profile partitions: the profile's own data, and the private (incognito)
//! partition of private windows.
//!
//! A private window's tabs use a partition that lives in memory only and
//! shares nothing with the profile's:
//!
//! - their own **network service** (its own cookie jar, HTTP cache in
//!   memory, HTTP sign-ins, HSTS and connection pools): a private tab's
//!   renderers connect to it, so the site-lock binding of every renderer
//!   connection is to a service of the tab's partition, and no cookie jar
//!   is ever shared;
//! - their own **storage service** in memory (`localStorage`, IndexedDB,
//!   the Cache API, session storage);
//! - their own **site permissions** (in memory; nothing is saved);
//! - renderers are never shared between tabs (one per tab and site), and
//!   a tab never moves between a private and a normal window; the
//!   cross-renderer broker (`BroadcastChannel`, shared workers) keys
//!   peers by partition as well.
//!
//! Private tabs record no history and no session-restore entries, offer
//! no password saving or filling, and their downloads are saved to disk
//! but listed in memory only (`downloads.rs`). Everything is dropped when
//! the last private window closes ([`end_private_session`]).

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustomium_features::prefs::Values;
use rustomium_net::NetClient;
use rustomium_storage::{Config, StorageHandle};

/// Which partition a window, tab or renderer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum Partition {
    /// The profile's own data (itself in memory with `--incognito`).
    #[default]
    Normal,
    /// The in-memory partition of private windows.
    Private,
}

impl Partition {
    /// Whether this is the private partition.
    pub(crate) fn is_private(self) -> bool {
        self == Partition::Private
    }
}

/// The private partition's state while a private window is open.
#[derive(Default)]
struct PrivateSession {
    /// The network service (started with the first private tab).
    net: Option<NetClient>,
    /// The storage service (in memory).
    storage: Option<StorageHandle>,
    /// Site permission decisions (in memory).
    permissions: Values,
}

#[derive(Default)]
struct State {
    session: Option<PrivateSession>,
    /// Private tabs (shell tab ids).
    tabs: HashSet<u64>,
    /// Renderers of private tabs.
    renderers: HashSet<u64>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard: MutexGuard<'_, Option<State>> =
        STATE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(State::default))
}

fn session(s: &mut State) -> &mut PrivateSession {
    s.session.get_or_insert_with(PrivateSession::default)
}

/// Marks tab `id` as belonging to `partition`.
pub(crate) fn register_tab(id: u64, partition: Partition) {
    with(|s| {
        if partition.is_private() {
            s.tabs.insert(id);
        } else {
            s.tabs.remove(&id);
        }
    });
}

/// Tab `id` closed.
pub(crate) fn tab_closed(id: u64) {
    with(|s| s.tabs.remove(&id));
}

/// The partition of tab `id` (normal for unknown tabs).
pub(crate) fn of_tab(id: u64) -> Partition {
    if with(|s| s.tabs.contains(&id)) {
        Partition::Private
    } else {
        Partition::Normal
    }
}

/// Marks renderer `id` as belonging to `partition`.
pub(crate) fn register_renderer(id: u64, partition: Partition) {
    if partition.is_private() {
        with(|s| s.renderers.insert(id));
    }
}

/// Renderer `id` is gone.
pub(crate) fn renderer_gone(id: u64) {
    with(|s| s.renderers.remove(&id));
}

/// The partition of renderer `id`.
pub(crate) fn of_renderer(id: u64) -> Partition {
    if with(|s| s.renderers.contains(&id)) {
        Partition::Private
    } else {
        Partition::Normal
    }
}

/// The storage service of `partition` (the private one starts in memory
/// on first use).
pub(crate) fn storage(partition: Partition) -> Option<StorageHandle> {
    match partition {
        Partition::Normal => crate::profile::storage(),
        Partition::Private => with(|s| {
            let session = session(s);
            if session.storage.as_ref().is_none_or(|h| !h.is_alive()) {
                session.storage = StorageHandle::launch_in_process(Config::new(None))
                    .inspect_err(|e| eprintln!("rustomium: no private storage service: {e}"))
                    .ok();
            }
            session.storage.clone()
        }),
    }
}

/// The private partition's network service, started if needed (`None` if
/// it cannot start).
pub(crate) fn private_net() -> Option<NetClient> {
    if let Some(net) = running_private_net() {
        return Some(net);
    }
    // Started outside the lock: launching takes a while.
    let net = match crate::process::launch_network_for(Partition::Private) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("rustomium: cannot start the private network service: {e}");
            return None;
        }
    };
    with(|s| {
        let session = session(s);
        match session.net.as_ref().filter(|n| n.is_alive()) {
            // Another caller won the race: use its service.
            Some(existing) => Some(existing.clone()),
            None => {
                session.net = Some(net.clone());
                Some(net)
            }
        }
    })
    .inspect(|_| {
        // The new service learns the media permissions (window/page.rs).
        crate::profile::bump_permissions();
    })
}

/// The private partition's network service if it runs.
pub(crate) fn running_private_net() -> Option<NetClient> {
    with(|s| {
        s.session
            .as_ref()
            .and_then(|p| p.net.clone())
            .filter(NetClient::is_alive)
    })
}

/// The private partition's service replaced a dead one (see
/// `process::replace_dead_network`).
pub(crate) fn set_private_net(net: NetClient) {
    with(|s| session(s).net = Some(net));
}

/// Runs `f` with the private partition's permission decisions.
pub(crate) fn with_private_permissions<R>(f: impl FnOnce(&mut Values) -> R) -> R {
    with(|s| f(&mut session(s).permissions))
}

/// The last private window closed: drops everything of the private
/// partition (cookies, storage, cache, permissions) and stops its
/// services. Running private downloads are cancelled (their partial files
/// deleted); finished files stay.
pub(crate) fn end_private_session() {
    let session = with(|s| {
        s.tabs.clear();
        s.session.take()
    });
    let Some(session) = session else {
        return;
    };
    crate::downloads::manager().end_private();
    crate::process::forget_private_network();
    if let Some(net) = session.net {
        net.clear_http_auth();
        let _ = net.shutdown();
    }
    if let Some(storage) = session.storage {
        storage.shutdown();
    }
    crate::profile::bump_permissions();
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use rustomium_net::FetchRequest;

    use super::*;

    /// A server that sets `name=value` on `/set/<name>/<value>` and
    /// records the `Cookie` header of every request.
    /// Requests seen: (path, `Cookie` header).
    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    fn cookie_server() -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                let _ = reader.read_line(&mut request);
                let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
                let mut cookie = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("cookie")
                    {
                        cookie = v.trim().to_owned();
                    }
                }
                log.lock().unwrap().push((path.clone(), cookie));
                let set = path
                    .strip_prefix("/set/")
                    .and_then(|r| r.split_once('/'))
                    .map(|(n, v)| format!("Set-Cookie: {n}={v}; Path=/\r\n"))
                    .unwrap_or_default();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{set}Content-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
            }
        });
        (base, seen)
    }

    fn cookie_sent(seen: &Mutex<Vec<(String, String)>>, path: &str) -> String {
        seen.lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.clone())
            .expect("the request reached the server")
    }

    fn get(net: &NetClient, url: &str) {
        let r = net.fetch(FetchRequest::get(url)).expect("fetch");
        assert_eq!(r.status, 200);
    }

    /// Cookies set in the private partition never reach the normal one
    /// and the other way round; a new private session starts empty.
    /// The tests share the process-wide private session.
    pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn private_and_normal_partitions_do_not_share_cookies() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let (base, seen) = cookie_server();
        let normal = crate::process::launch_network_for(Partition::Normal).expect("normal net");
        let private = private_net().expect("private net");

        get(&private, &format!("{base}/set/p/1"));
        get(&normal, &format!("{base}/set/n/2"));
        // Later private tabs get the same service (and jar).
        get(&private_net().unwrap(), &format!("{base}/check-private"));
        get(&normal, &format!("{base}/check-normal"));
        assert_eq!(cookie_sent(&seen, "/check-private"), "p=1");
        assert_eq!(cookie_sent(&seen, "/check-normal"), "n=2");

        // The last private window closed: its cookies are gone.
        end_private_session();
        assert!(running_private_net().is_none());
        let again = private_net().expect("a new private net");
        get(&again, &format!("{base}/check-again"));
        assert_eq!(cookie_sent(&seen, "/check-again"), "");
        get(&normal, &format!("{base}/check-normal-2"));
        assert_eq!(cookie_sent(&seen, "/check-normal-2"), "n=2");
        end_private_session();
        let _ = normal.shutdown();
    }

    #[test]
    fn private_storage_is_its_own_service_and_ends_with_the_session() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let a = storage(Partition::Private).expect("private storage");
        let b = storage(Partition::Private).expect("same storage");
        assert!(a.is_alive() && b.is_alive());
        register_tab(u64::MAX - 1, Partition::Private);
        register_renderer(u64::MAX - 3, Partition::Private);
        assert_eq!(of_tab(u64::MAX - 1), Partition::Private);
        assert_eq!(of_tab(u64::MAX - 2), Partition::Normal);
        assert_eq!(of_renderer(u64::MAX - 3), Partition::Private);
        with_private_permissions(|v| {
            v.set_permission("https://a.test", "notifications", Some("granted"))
        });
        end_private_session();
        assert!(!a.is_alive(), "the private storage service stopped");
        assert_eq!(of_tab(u64::MAX - 1), Partition::Normal);
        assert!(with_private_permissions(|v| v
            .permission_entries()
            .is_empty()));
        renderer_gone(u64::MAX - 3);
        end_private_session();
    }
}
