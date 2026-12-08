//! The cross-process message broker: `BroadcastChannel`, shared workers and
//! message ports between the renderers of one site (API-006, SEC-001).
//!
//! Every tab has its own renderer process, locked to one site, so two tabs
//! of the same site cannot reach each other directly. Each renderer's
//! worker layer (`rustomium_bindings::workers::remote`) sends
//! [`BrokerRequest`]s here; the broker relays structured-clone payloads
//! (opaque bytes, never decoded) to the other renderers **of the same
//! storage key** — the origin partitioned by the renderer's site — as
//! [`BrokerEvent`]s.
//!
//! # Security
//!
//! Renderers are untrusted. The partition of everything a renderer
//! registers, posts or connects to is its **site lock**, not anything it
//! says: a renderer can only ever reach renderers locked to the same site.
//! On top of that every request is checked, and a renderer that breaks the
//! rules is terminated (like the password manager does, see
//! `passwords.rs`):
//!
//! - an origin must be a tuple origin of the renderer's locked site (the
//!   renderer relays only those);
//! - a shared worker's script URL must be of that origin;
//! - posting on a broadcast channel needs a prior subscription;
//! - link ids a renderer introduces must be new and below
//!   [`BROKER_LINK_BASE`] (the broker's own range), and links are keyed by
//!   (renderer, id): a renderer can only post on or close its own end of a
//!   link, never another renderer's;
//! - subscriptions and links per renderer are bounded.
//!
//! Messages on links that are gone (the other end closed, its renderer
//! exited) are dropped quietly: such races are normal.
//!
//! # Shared workers
//!
//! A shared worker runs in one renderer of its site, the *host* (the first
//! renderer that asked for it). Clients in other renderers connect through
//! the broker: the client's port and the worker's end of the `connect`
//! channel are entangled through a link. When the host exits (tab closed,
//! navigated to another site), its clients' ports are closed and the next
//! connection makes a new host.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use rustomium_net::SiteLock;
use rustomium_renderer::protocol::{BrokerEvent, BrokerRequest};

/// Link ids from this value up are assigned by the broker (renderers
/// allocate theirs below it; `rustomium_bindings::workers::remote` uses the
/// same value).
pub(crate) const BROKER_LINK_BASE: u64 = 1 << 62;
/// Broadcast channels one renderer may subscribe to.
const MAX_SUBSCRIPTIONS: usize = 4096;
/// Links one renderer may have introduced over its lifetime.
const MAX_LINKS: usize = 1 << 20;

/// Delivers events to one renderer.
pub(crate) type Deliver = Box<dyn Fn(BrokerEvent) + Send>;

struct Peer {
    deliver: Deliver,
    site: String,
    subscriptions: HashSet<(String, String)>,
    /// Link ids this renderer introduced (never reusable).
    used: HashSet<u64>,
}

/// (site, origin, script URL, name) of a shared worker.
type SharedKey = (String, String, String, String);

/// The broker's state (see the module docs).
#[derive(Default)]
pub(crate) struct Broker {
    peers: HashMap<u64, Peer>,
    /// The top-level site of renderers that run out-of-process iframes of
    /// another site (D-26): their broadcasts and shared workers are keyed
    /// by it too (storage partitioning), so a frame never talks to the
    /// frame site's own tabs.
    partitions: HashMap<u64, String>,
    /// Renderers of private windows' tabs (`crate::partition`): they only
    /// ever meet each other.
    private: HashSet<u64>,
    /// (renderer, its link id) → (other renderer, its link id).
    links: HashMap<(u64, u64), (u64, u64)>,
    hosts: HashMap<SharedKey, u64>,
    next_link: u64,
}

/// The site of a tuple `http(s)` origin, if `origin` is one (serialized as
/// site locks name sites).
fn site_of(origin: &str) -> Option<String> {
    if !(origin.starts_with("https://") || origin.starts_with("http://")) {
        return None;
    }
    let u = rustomium_url::Url::parse(origin).ok()?;
    let o = u.origin();
    if o.ascii_serialization() != origin {
        return None;
    }
    o.site().map(|s| s.to_string())
}

/// Whether a renderer may ask for a shared worker at `url` on behalf of
/// `origin` (already checked against its site lock): the script must be of
/// that origin, or a `data:` URL (HTML "SharedWorker(scriptURL)" allows
/// those: the worker gets an opaque origin of its own and is matched by its
/// constructor's origin, which is part of the broker's key; object URLs are
/// data: URLs in this engine too). Such a worker can reach nothing of
/// another site, so it is no reason to terminate the renderer.
fn shared_worker_url_allowed(url: &str, origin: &str) -> bool {
    rustomium_url::Url::parse(url).is_ok_and(|u| {
        u.scheme().eq_ignore_ascii_case("data") || u.origin().ascii_serialization() == origin
    })
}

impl Broker {
    fn send(&self, to: u64, event: BrokerEvent) {
        if let Some(p) = self.peers.get(&to) {
            (p.deliver)(event);
        }
    }

    fn new_link(&mut self) -> u64 {
        self.next_link += 1;
        BROKER_LINK_BASE + self.next_link
    }

    /// Checks that `origin` belongs to the renderer's site.
    fn check_origin(site: &str, origin: &str) -> Result<(), String> {
        match site_of(origin) {
            Some(s) if s == site => Ok(()),
            _ => Err(format!(
                "broker message for origin {origin:?} from a renderer locked to {site}"
            )),
        }
    }

    /// Records a link id the renderer introduces.
    fn introduce(&mut self, from: u64, link: u64) -> Result<(), String> {
        let peer = self.peers.get_mut(&from).ok_or("unknown renderer")?;
        if link >= BROKER_LINK_BASE || peer.used.len() >= MAX_LINKS || !peer.used.insert(link) {
            return Err(format!("invalid or reused message port link {link}"));
        }
        Ok(())
    }

    /// Handles a request of renderer `from`, locked to `lock`. `deliver`
    /// makes the renderer's event sink (used the first time it talks to
    /// the broker). `Err` means the renderer lied: terminate it.
    pub(crate) fn handle(
        &mut self,
        from: u64,
        lock: Option<&SiteLock>,
        deliver: impl FnOnce() -> Deliver,
        request: BrokerRequest,
    ) -> Result<(), String> {
        let real = match lock {
            Some(SiteLock::Site(s)) => s.clone(),
            // Only site-locked renderers are told about the broker.
            _ => return Err("broker message from a renderer without a site lock".into()),
        };
        // Peers and shared workers are keyed by the partition; origins are
        // checked against the lock.
        let site = self.key_of(from, real.clone());
        self.peers.entry(from).or_insert_with(|| Peer {
            deliver: deliver(),
            site: site.clone(),
            subscriptions: HashSet::new(),
            used: HashSet::new(),
        });
        match request {
            BrokerRequest::Subscribe { origin, name } => {
                Self::check_origin(&real, &origin)?;
                let peer = self.peers.get_mut(&from).ok_or("unknown renderer")?;
                if peer.subscriptions.len() >= MAX_SUBSCRIPTIONS {
                    return Err("too many broadcast channels".into());
                }
                peer.subscriptions.insert((origin, name));
            }
            BrokerRequest::Unsubscribe { origin, name } => {
                Self::check_origin(&real, &origin)?;
                if let Some(p) = self.peers.get_mut(&from) {
                    p.subscriptions.remove(&(origin, name));
                }
            }
            BrokerRequest::Broadcast {
                origin,
                name,
                payload,
            } => {
                Self::check_origin(&real, &origin)?;
                let key = (origin, name);
                if !self
                    .peers
                    .get(&from)
                    .is_some_and(|p| p.subscriptions.contains(&key))
                {
                    return Err(format!("broadcast on channel {:?} it never opened", key.1));
                }
                for (id, peer) in &self.peers {
                    if *id != from && peer.site == site && peer.subscriptions.contains(&key) {
                        (peer.deliver)(BrokerEvent::Broadcast {
                            origin: key.0.clone(),
                            name: key.1.clone(),
                            payload: payload.clone(),
                        });
                    }
                }
            }
            BrokerRequest::SharedConnect {
                origin,
                url,
                name,
                module,
                credentials,
                link,
            } => {
                Self::check_origin(&real, &origin)?;
                if !shared_worker_url_allowed(&url, &origin) {
                    return Err(format!("shared worker script {url} is not of {origin}"));
                }
                if !matches!(credentials.as_str(), "omit" | "same-origin" | "include") {
                    return Err("invalid credentials mode".into());
                }
                self.introduce(from, link)?;
                let key = (site, origin, url, name);
                match self.hosts.get(&key).copied() {
                    Some(host) if host != from && self.peers.contains_key(&host) => {
                        let theirs = self.new_link();
                        self.links.insert((from, link), (host, theirs));
                        self.links.insert((host, theirs), (from, link));
                        let (_, origin, url, name) = key;
                        self.send(
                            host,
                            BrokerEvent::SharedConnect {
                                origin,
                                url,
                                name,
                                module,
                                credentials,
                                link: theirs,
                            },
                        );
                        self.send(from, BrokerEvent::SharedConnected { link });
                    }
                    _ => {
                        self.hosts.insert(key, from);
                        self.send(from, BrokerEvent::SharedHost { link });
                    }
                }
            }
            BrokerRequest::SharedHosted { origin, url, name } => {
                Self::check_origin(&real, &origin)?;
                let alive = |h: &u64| self.peers.contains_key(h);
                let key = (site, origin, url, name);
                if !self.hosts.get(&key).is_some_and(alive) {
                    self.hosts.insert(key, from);
                }
            }
            BrokerRequest::SharedGone { origin, url, name } => {
                Self::check_origin(&real, &origin)?;
                let key = (site, origin, url, name);
                if self.hosts.get(&key) == Some(&from) {
                    self.hosts.remove(&key);
                }
            }
            BrokerRequest::LinkPost {
                link,
                payload,
                links,
            } => {
                if crate::tab::oopif_tracing() {
                    eprintln!(
                        "rustomium oopif: port message from renderer {from} on link {link:#x} ({} bytes) -> {:?}",
                        payload.len(),
                        self.links.get(&(from, link))
                    );
                }
                for l in &links {
                    self.introduce(from, *l)?;
                }
                match self.links.get(&(from, link)).copied() {
                    Some((to, their_link)) => {
                        let mut theirs = Vec::with_capacity(links.len());
                        for l in links {
                            let t = self.new_link();
                            self.links.insert((from, l), (to, t));
                            self.links.insert((to, t), (from, l));
                            theirs.push(t);
                        }
                        self.send(
                            to,
                            BrokerEvent::LinkPost {
                                link: their_link,
                                payload,
                                links: theirs,
                            },
                        );
                    }
                    None => {
                        // The other end is gone: so are the ports this
                        // message would have moved.
                        for l in links {
                            self.send(from, BrokerEvent::LinkClose { link: l });
                        }
                    }
                }
            }
            BrokerRequest::LinkClose { link } => {
                if crate::tab::oopif_tracing() {
                    eprintln!("rustomium oopif: renderer {from} closes link {link:#x}");
                }
                if let Some((to, their_link)) = self.links.remove(&(from, link)) {
                    self.links.remove(&(to, their_link));
                    self.send(to, BrokerEvent::LinkClose { link: their_link });
                }
            }
        }
        Ok(())
    }

    /// Registers renderer `id` (so that window messages from other
    /// processes can hand it message ports) with its event sink.
    /// The key of renderer `id` locked to `site`: its peers are the
    /// renderers with the same key (top-level site partition, private or
    /// normal profile partition).
    fn key_of(&self, id: u64, site: String) -> String {
        let site = match self.partitions.get(&id) {
            Some(top) => format!("{site}^{top}"),
            None => site,
        };
        if self.private.contains(&id) {
            format!("{site}^private")
        } else {
            site
        }
    }

    /// Marks renderer `id` as one of a private window's tabs (before it
    /// first talks to the broker).
    pub(crate) fn set_private(&mut self, id: u64) {
        self.private.insert(id);
    }

    fn ensure_peer(&mut self, id: u64, site: String, deliver: impl FnOnce() -> Deliver) {
        let site = self.key_of(id, site);
        self.peers.entry(id).or_insert_with(|| Peer {
            deliver: deliver(),
            site,
            subscriptions: HashSet::new(),
            used: HashSet::new(),
        });
    }

    /// Entangles the message ports a window message from renderer `from`
    /// transfers to renderer `to` (out-of-process iframes): `links` are
    /// the sender's new link ids; returns the receiver's. `Err`: the
    /// sender reused or forged a link id (terminate it). If the receiver
    /// is not registered, the sender's ports are closed and nothing is
    /// returned.
    fn entangle(&mut self, from: u64, links: &[u64], to: u64) -> Result<Vec<u64>, String> {
        // A renderer without a broker (`file:` and opaque documents): its
        // ports cannot travel (they stay closed on its side).
        if !self.peers.contains_key(&from) {
            return Ok(Vec::new());
        }
        for l in links {
            self.introduce(from, *l)?;
        }
        if !self.peers.contains_key(&to) {
            for l in links {
                self.send(from, BrokerEvent::LinkClose { link: *l });
            }
            return Ok(Vec::new());
        }
        let mut theirs = Vec::with_capacity(links.len());
        for &l in links {
            let t = self.new_link();
            self.links.insert((from, l), (to, t));
            self.links.insert((to, t), (from, l));
            theirs.push(t);
        }
        Ok(theirs)
    }

    /// A renderer exited or was retired: its links close and it hosts
    /// nothing any more.
    pub(crate) fn renderer_gone(&mut self, id: u64) {
        self.partitions.remove(&id);
        self.private.remove(&id);
        if self.peers.remove(&id).is_none() {
            return;
        }
        let ends: Vec<(u64, u64)> = self
            .links
            .iter()
            .filter(|(k, _)| k.0 == id)
            .map(|(_, v)| *v)
            .collect();
        self.links.retain(|k, v| k.0 != id && v.0 != id);
        for (to, link) in ends {
            self.send(to, BrokerEvent::LinkClose { link });
        }
        self.hosts.retain(|_, h| *h != id);
    }

    /// Number of live links (tests).
    #[cfg(test)]
    fn link_count(&self) -> usize {
        self.links.len()
    }
}

static BROKER: Mutex<Option<Broker>> = Mutex::new(None);

fn with_broker<R>(f: impl FnOnce(&mut Broker) -> R) -> R {
    let mut guard = BROKER.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(Broker::default))
}

/// A broker request from the renderer `renderer` (see [`Broker::handle`]).
pub(crate) fn from_renderer(
    renderer: &rustomium_renderer::RendererHandle,
    request: BrokerRequest,
) -> Result<(), String> {
    let id = renderer.id();
    let lock = renderer.site_lock().cloned();
    let sender = renderer.sender();
    let private = crate::partition::of_renderer(id).is_private();
    with_broker(|b| {
        if private {
            b.set_private(id);
        }
        b.handle(
            id,
            lock.as_ref(),
            move || {
                let sender = std::sync::Mutex::new(sender);
                Box::new(move |event| {
                    let _ = sender
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .send(rustomium_renderer::ToRenderer::Broker(event));
                })
            },
            request,
        )
    })
}

fn sink_for(renderer: &rustomium_renderer::RendererHandle) -> impl FnOnce() -> Deliver + use<> {
    let sender = renderer.sender();
    move || {
        let sender = std::sync::Mutex::new(sender);
        Box::new(move |event| {
            let _ = sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send(rustomium_renderer::ToRenderer::Broker(event));
        })
    }
}

/// Registers a renderer that takes part in out-of-process iframes (window
/// messages may hand it message ports); `top_level` is the tab's
/// top-level site for a frame renderer of another site (its partition).
pub(crate) fn register_frame_renderer(
    renderer: &rustomium_renderer::RendererHandle,
    top_level: Option<&SiteLock>,
) {
    let Some(SiteLock::Site(site)) = renderer.site_lock().cloned() else {
        return;
    };
    let id = renderer.id();
    let deliver = sink_for(renderer);
    let private = crate::partition::of_renderer(id).is_private();
    with_broker(|b| {
        if private {
            b.set_private(id);
        }
        if let Some(SiteLock::Site(top)) = top_level
            && *top != site
        {
            b.partitions.insert(id, top.clone());
        }
        b.ensure_peer(id, site, deliver);
    });
}

/// Entangles the ports of a window message (see [`Broker::entangle`]).
pub(crate) fn entangle(from: u64, links: &[u64], to: u64) -> Result<Vec<u64>, String> {
    if links.is_empty() {
        return Ok(Vec::new());
    }
    with_broker(|b| b.entangle(from, links, to))
}

/// The renderer `id` is gone.
pub(crate) fn renderer_gone(id: u64) {
    with_broker(|b| b.renderer_gone(id));
    crate::partition::renderer_gone(id);
}

/// The message that tells a new renderer locked to `lock` to use the
/// broker (`None` for renderers that do not take part: `file:` and opaque
/// documents).
pub(crate) fn connect_message(lock: Option<&SiteLock>) -> Option<rustomium_renderer::ToRenderer> {
    match lock {
        Some(SiteLock::Site(site)) => Some(rustomium_renderer::ToRenderer::Broker(
            BrokerEvent::Connect { site: site.clone() },
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Inbox = Arc<Mutex<Vec<BrokerEvent>>>;

    fn sink(inbox: &Inbox) -> impl FnOnce() -> Deliver + use<> {
        let inbox = inbox.clone();
        move || Box::new(move |e| inbox.lock().unwrap().push(e))
    }

    fn site(s: &str) -> SiteLock {
        SiteLock::Site(s.into())
    }

    fn take(inbox: &Inbox) -> Vec<BrokerEvent> {
        std::mem::take(&mut *inbox.lock().unwrap())
    }

    /// Out-of-process iframes: a frame renderer of c.test inside a page of
    /// a.test is partitioned (it never hears c.test's own tabs), and the
    /// ports a window message transfers are entangled across sites.
    #[test]
    fn frame_renderers_are_partitioned_and_ports_cross_sites() {
        let mut b = Broker::default();
        let (top, frame, tab) = (Inbox::default(), Inbox::default(), Inbox::default());
        let lock_a = site("https://a.test");
        let lock_c = site("https://c.test");
        b.partitions.insert(2, "https://a.test".into());
        b.ensure_peer(1, "https://a.test".into(), sink(&top));
        b.ensure_peer(2, "https://c.test".into(), sink(&frame));
        let sub = |o: &str| BrokerRequest::Subscribe {
            origin: o.into(),
            name: "ch".into(),
        };
        b.handle(2, Some(&lock_c), sink(&frame), sub("https://c.test"))
            .unwrap();
        b.handle(3, Some(&lock_c), sink(&tab), sub("https://c.test"))
            .unwrap();
        b.handle(
            3,
            Some(&lock_c),
            sink(&tab),
            BrokerRequest::Broadcast {
                origin: "https://c.test".into(),
                name: "ch".into(),
                payload: vec![1],
            },
        )
        .unwrap();
        assert!(
            take(&frame).is_empty(),
            "the partitioned frame hears nothing"
        );
        // A port from the page to the frame: a link the frame can post on.
        let theirs = b.entangle(1, &[5], 2).unwrap();
        assert_eq!(theirs.len(), 1);
        b.handle(
            2,
            Some(&lock_c),
            sink(&frame),
            BrokerRequest::LinkPost {
                link: theirs[0],
                payload: vec![9],
                links: vec![],
            },
        )
        .unwrap();
        assert!(matches!(
            take(&top).as_slice(),
            [BrokerEvent::LinkPost { link: 5, .. }]
        ));
        // Reusing a link id is a violation; an unknown receiver closes it.
        assert!(b.entangle(1, &[5], 2).is_err());
        assert!(b.entangle(1, &[6], 99).unwrap().is_empty());
        assert!(matches!(
            take(&top).as_slice(),
            [BrokerEvent::LinkClose { link: 6 }]
        ));
        let _ = lock_a;
    }

    #[test]
    fn broadcasts_reach_subscribed_renderers_of_the_same_site_only() {
        let mut b = Broker::default();
        let (a, a2, a3, c) = (
            Inbox::default(),
            Inbox::default(),
            Inbox::default(),
            Inbox::default(),
        );
        let lock_a = site("https://a.test");
        let lock_c = site("https://c.test");
        let sub = |o: &str| BrokerRequest::Subscribe {
            origin: o.into(),
            name: "ch".into(),
        };
        b.handle(1, Some(&lock_a), sink(&a), sub("https://a.test"))
            .unwrap();
        b.handle(2, Some(&lock_a), sink(&a2), sub("https://www.a.test"))
            .unwrap();
        b.handle(3, Some(&lock_a), sink(&a3), sub("https://a.test"))
            .unwrap();
        b.handle(4, Some(&lock_c), sink(&c), sub("https://c.test"))
            .unwrap();
        b.handle(
            1,
            Some(&lock_a),
            sink(&a),
            BrokerRequest::Broadcast {
                origin: "https://a.test".into(),
                name: "ch".into(),
                payload: vec![1, 2],
            },
        )
        .unwrap();
        // Renderer 3 (same origin) gets it; 2 (another origin of the site)
        // and 4 (another site) do not; nor does the sender.
        assert_eq!(take(&a3).len(), 1);
        assert!(take(&a).is_empty());
        assert!(take(&a2).is_empty());
        assert!(take(&c).is_empty());
        // A renderer cannot claim another site's origin, nor post without
        // a subscription: both terminate it.
        assert!(
            b.handle(4, Some(&lock_c), sink(&c), sub("https://a.test"))
                .is_err()
        );
        assert!(
            b.handle(
                4,
                Some(&lock_c),
                sink(&c),
                BrokerRequest::Broadcast {
                    origin: "https://c.test".into(),
                    name: "other".into(),
                    payload: vec![],
                },
            )
            .is_err()
        );
        assert!(
            b.handle(5, Some(&SiteLock::Opaque), sink(&c), sub("https://a.test"))
                .is_err()
        );
        assert!(b.handle(1, Some(&lock_a), sink(&a), sub("null")).is_err());
    }

    /// Private windows' renderers (`crate::partition`) never meet the
    /// profile's renderers of the same site: no broadcasts, no shared
    /// worker host in common.
    #[test]
    fn private_renderers_only_meet_each_other() {
        let mut b = Broker::default();
        let (normal, private, private2) = (Inbox::default(), Inbox::default(), Inbox::default());
        let lock = site("https://a.test");
        let sub = || BrokerRequest::Subscribe {
            origin: "https://a.test".into(),
            name: "ch".into(),
        };
        let cast = |payload: u8| BrokerRequest::Broadcast {
            origin: "https://a.test".into(),
            name: "ch".into(),
            payload: vec![payload],
        };
        b.set_private(2);
        b.set_private(3);
        b.handle(1, Some(&lock), sink(&normal), sub()).unwrap();
        b.handle(2, Some(&lock), sink(&private), sub()).unwrap();
        b.handle(3, Some(&lock), sink(&private2), sub()).unwrap();
        b.handle(1, Some(&lock), sink(&normal), cast(1)).unwrap();
        assert!(take(&private).is_empty() && take(&private2).is_empty());
        b.handle(2, Some(&lock), sink(&private), cast(2)).unwrap();
        assert!(take(&normal).is_empty(), "nothing leaks out of private");
        assert_eq!(take(&private2).len(), 1);
        // Shared workers: each partition gets its own host.
        let connect = |link: u64| BrokerRequest::SharedConnect {
            origin: "https://a.test".into(),
            url: "https://a.test/w.js".into(),
            name: String::new(),
            module: false,
            credentials: "same-origin".into(),
            link,
        };
        b.handle(1, Some(&lock), sink(&normal), connect(1)).unwrap();
        b.handle(2, Some(&lock), sink(&private), connect(1))
            .unwrap();
        assert!(matches!(
            take(&normal).as_slice(),
            [BrokerEvent::SharedHost { .. }]
        ));
        assert!(matches!(
            take(&private).as_slice(),
            [BrokerEvent::SharedHost { .. }]
        ));
        b.renderer_gone(2);
        assert!(!b.private.contains(&2));
    }

    #[test]
    fn broadcast_delivery_payload_and_unsubscribe() {
        let mut b = Broker::default();
        let (x, y) = (Inbox::default(), Inbox::default());
        let lock = site("https://a.test");
        for (id, inbox) in [(1, &x), (2, &y)] {
            b.handle(
                id,
                Some(&lock),
                sink(inbox),
                BrokerRequest::Subscribe {
                    origin: "https://a.test".into(),
                    name: "n".into(),
                },
            )
            .unwrap();
        }
        let post = BrokerRequest::Broadcast {
            origin: "https://a.test".into(),
            name: "n".into(),
            payload: vec![7],
        };
        b.handle(1, Some(&lock), sink(&x), post.clone()).unwrap();
        assert_eq!(
            take(&y),
            vec![BrokerEvent::Broadcast {
                origin: "https://a.test".into(),
                name: "n".into(),
                payload: vec![7],
            }]
        );
        b.handle(
            2,
            Some(&lock),
            sink(&y),
            BrokerRequest::Unsubscribe {
                origin: "https://a.test".into(),
                name: "n".into(),
            },
        )
        .unwrap();
        b.handle(1, Some(&lock), sink(&x), post).unwrap();
        assert!(take(&y).is_empty());
    }

    #[test]
    fn shared_workers_have_one_host_and_links_are_per_renderer() {
        let mut b = Broker::default();
        let (h, c) = (Inbox::default(), Inbox::default());
        let lock = site("https://a.test");
        let connect = |link| BrokerRequest::SharedConnect {
            origin: "https://a.test".into(),
            url: "https://a.test/w.js".into(),
            name: "".into(),
            module: false,
            credentials: "same-origin".into(),
            link,
        };
        b.handle(1, Some(&lock), sink(&h), connect(10)).unwrap();
        assert_eq!(take(&h), vec![BrokerEvent::SharedHost { link: 10 }]);
        b.handle(2, Some(&lock), sink(&c), connect(5)).unwrap();
        assert_eq!(take(&c), vec![BrokerEvent::SharedConnected { link: 5 }]);
        let host_link = match take(&h).as_slice() {
            [BrokerEvent::SharedConnect { link, .. }] => *link,
            other => panic!("{other:?}"),
        };
        assert!(host_link >= BROKER_LINK_BASE);
        // The client posts on its end, moving a port (new link 6).
        b.handle(
            2,
            Some(&lock),
            sink(&c),
            BrokerRequest::LinkPost {
                link: 5,
                payload: vec![1],
                links: vec![6],
            },
        )
        .unwrap();
        let moved = match take(&h).as_slice() {
            [BrokerEvent::LinkPost { link, links, .. }] if *link == host_link => links[0],
            other => panic!("{other:?}"),
        };
        // The host answers on the moved port's link.
        b.handle(
            1,
            Some(&lock),
            sink(&h),
            BrokerRequest::LinkPost {
                link: moved,
                payload: vec![2],
                links: vec![],
            },
        )
        .unwrap();
        assert_eq!(
            take(&c),
            vec![BrokerEvent::LinkPost {
                link: 6,
                payload: vec![2],
                links: vec![],
            }]
        );
        // Reusing a link id, or using the broker's range, is a lie.
        assert!(b.handle(2, Some(&lock), sink(&c), connect(6)).is_err());
        assert!(
            b.handle(2, Some(&lock), sink(&c), connect(BROKER_LINK_BASE + 1))
                .is_err()
        );
        // A script of another origin is refused.
        assert!(
            b.handle(
                2,
                Some(&lock),
                sink(&c),
                BrokerRequest::SharedConnect {
                    origin: "https://a.test".into(),
                    url: "https://b.a.test/w.js".into(),
                    name: "".into(),
                    module: false,
                    credentials: "omit".into(),
                    link: 99,
                },
            )
            .is_err()
        );
        // Posting on someone else's link id does nothing (it is not this
        // renderer's link).
        b.handle(
            2,
            Some(&lock),
            sink(&c),
            BrokerRequest::LinkPost {
                link: host_link,
                payload: vec![],
                links: vec![],
            },
        )
        .unwrap();
        assert!(take(&h).is_empty());
        // The host exits: the client's links close; the next connection
        // makes a new host.
        assert_eq!(b.link_count(), 4);
        b.renderer_gone(1);
        let mut closed: Vec<BrokerEvent> = take(&c);
        closed.sort_by_key(|e| format!("{e:?}"));
        assert_eq!(
            closed,
            vec![
                BrokerEvent::LinkClose { link: 5 },
                BrokerEvent::LinkClose { link: 6 }
            ]
        );
        assert_eq!(b.link_count(), 0);
        b.handle(2, Some(&lock), sink(&c), connect(7)).unwrap();
        assert_eq!(take(&c), vec![BrokerEvent::SharedHost { link: 7 }]);
    }

    /// `new SharedWorker('data:...')` is allowed (www.amd.com runs one):
    /// asking the broker for it must not terminate the renderer, and it is
    /// shared by clients of the same constructor origin only.
    #[test]
    fn data_url_shared_workers_are_allowed() {
        let mut b = Broker::default();
        let (h, c, o) = (Inbox::default(), Inbox::default(), Inbox::default());
        let lock = site("https://a.test");
        let data = "data:application/javascript;base64,b25jb25uZWN0PWU9Pnt9";
        let connect = |origin: &str, url: &str, link| BrokerRequest::SharedConnect {
            origin: origin.into(),
            url: url.into(),
            name: "".into(),
            module: false,
            credentials: "same-origin".into(),
            link,
        };
        b.handle(
            1,
            Some(&lock),
            sink(&h),
            connect("https://www.a.test", data, 1),
        )
        .unwrap();
        assert_eq!(take(&h), vec![BrokerEvent::SharedHost { link: 1 }]);
        b.handle(
            2,
            Some(&lock),
            sink(&c),
            connect("https://www.a.test", data, 1),
        )
        .unwrap();
        assert_eq!(take(&c), vec![BrokerEvent::SharedConnected { link: 1 }]);
        assert!(matches!(
            take(&h).as_slice(),
            [BrokerEvent::SharedConnect { url, .. }] if url == data
        ));
        // Another origin of the site gets a worker of its own.
        b.handle(3, Some(&lock), sink(&o), connect("https://a.test", data, 1))
            .unwrap();
        assert_eq!(take(&o), vec![BrokerEvent::SharedHost { link: 1 }]);
        // Other schemes are still refused.
        for url in [
            "about:blank",
            "https://b.test/w.js",
            "javascript:1",
            "not a url",
        ] {
            assert!(
                b.handle(3, Some(&lock), sink(&o), connect("https://a.test", url, 2))
                    .is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn closing_a_link_reaches_the_other_end() {
        let mut b = Broker::default();
        let (h, c) = (Inbox::default(), Inbox::default());
        let lock = site("http://127.0.0.1");
        let connect = |link| BrokerRequest::SharedConnect {
            origin: "http://127.0.0.1:8000".into(),
            url: "http://127.0.0.1:8000/w.js".into(),
            name: "x".into(),
            module: true,
            credentials: "omit".into(),
            link,
        };
        b.handle(1, Some(&lock), sink(&h), connect(1)).unwrap();
        b.handle(2, Some(&lock), sink(&c), connect(1)).unwrap();
        take(&c);
        let host_link = match take(&h).as_slice() {
            [_, BrokerEvent::SharedConnect { link, .. }] => *link,
            other => panic!("{other:?}"),
        };
        b.handle(
            2,
            Some(&lock),
            sink(&c),
            BrokerRequest::LinkClose { link: 1 },
        )
        .unwrap();
        assert_eq!(take(&h), vec![BrokerEvent::LinkClose { link: host_link }]);
        assert_eq!(b.link_count(), 0);
    }

    /// Serves `files` (path → (content type, body)) on 127.0.0.1; returns
    /// the origin.
    fn serve(files: Vec<(&'static str, &'static str, &'static str)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut s = stream;
                match files.iter().find(|f| f.0 == path) {
                    Some((_, ct, body)) => {
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    None => {
                        let _ = write!(
                            s,
                            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                    }
                }
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    const PAGE_A: &str = "<!doctype html><title>a</title><script>
const keep = setInterval(() => {}, 20);
const state = [];
const show = () => { document.title = state.join(' '); };
const bc = new BroadcastChannel('ch');
bc.onmessage = (e) => { if (e.data === 'ping') { if (!state.includes('A got ping')) { state.push('A got ping'); show(); } bc.postMessage('pong'); } };
const w = new SharedWorker('/sw.js');
w.port.onmessage = (e) => { state.push(String(e.data)); show(); };
</script>";

    const PAGE_B: &str = "<!doctype html><title>b</title><script>
const keep = setInterval(() => {}, 20);
let state = [];
const show = () => { document.title = state.join(' '); };
const bc = new BroadcastChannel('ch');
const ping = setInterval(() => bc.postMessage('ping'), 50);
bc.onmessage = (e) => { if (e.data === 'pong' && !state.includes('pong')) { clearInterval(ping); state.push('pong'); show(); } };
const w = new SharedWorker('/sw.js');
w.port.onmessage = (e) => {
  state.push(String(e.data));
  show();
  if (String(e.data).startsWith('n=')) {
    w.port.postMessage('x');
    const ch = new MessageChannel();
    ch.port1.onmessage = (ev) => { state.push(String(ev.data)); show(); };
    w.port.postMessage('port', [ch.port2]);
  }
};
</script>";

    const SHARED_WORKER: &str = "let n = 0;
onconnect = (e) => {
  n++;
  const p = e.ports[0];
  p.onmessage = (ev) => {
    if (ev.ports.length) ev.ports[0].postMessage('via port');
    else p.postMessage('echo ' + ev.data);
  };
  p.postMessage('n=' + n);
};";

    /// Two tabs of one site, each with its own renderer: a broadcast
    /// channel and a shared worker (with a port transferred across
    /// processes) work between them through the broker.
    #[test]
    fn broadcast_and_shared_workers_cross_renderers() {
        use crate::tab::{NavAction, Tab};
        use rustomium_renderer::{RendererOptions, Viewport};
        let origin = serve(vec![
            ("/a.html", "text/html", PAGE_A),
            ("/b.html", "text/html", PAGE_B),
            ("/sw.js", "text/javascript", SHARED_WORKER),
        ]);
        let net = rustomium_net::NetClient::launch_in_process(rustomium_net::NetConfig::default())
            .unwrap();
        let options = RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        };
        let mut a = Tab::new(9001, net.clone(), None, options, Viewport::default());
        let mut b = Tab::new(9002, net, None, options, Viewport::default());
        a.navigate(&format!("{origin}/a.html"), NavAction::Push, 0.0);
        // The first page hosts the shared worker; let it start first.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !a.title.contains("n=1") && std::time::Instant::now() < deadline {
            a.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        b.navigate(&format!("{origin}/b.html"), NavAction::Push, 0.0);
        while !(done_title(&b.title) && a.title.contains("A got ping"))
            && std::time::Instant::now() < deadline
        {
            a.poll();
            b.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (ta, tb) = (a.title.clone(), b.title.clone());
        a.close();
        b.close();
        assert!(ta.contains("A got ping"), "tab a: {ta}");
        assert!(ta.contains("n=1"), "tab a: {ta}");
        assert!(done_title(&tb), "tab b: {tb}");
    }

    /// A page that connects to a data: shared worker (as www.amd.com does)
    /// and shows what it answers in its title.
    const PAGE_DATA: &str = "<!doctype html><title>d</title><script>
const keep = setInterval(() => {}, 20);
const src = 'let n = 0; onconnect = (e) => { n++; e.ports[0].postMessage(\"n=\" + n + \" \" + self.origin); };';
const w = new SharedWorker('data:text/javascript,' + encodeURIComponent(src));
w.port.onmessage = (e) => { document.title = String(e.data); };
</script>";

    /// Two tabs of one site connect to the same data: shared worker: the
    /// broker lets them (it used to terminate the renderer, an "Aw, snap!"
    /// on www.amd.com), the second tab reaches the worker hosted by the
    /// first, and the worker runs with an opaque origin.
    #[test]
    fn data_url_shared_worker_across_renderers() {
        use crate::tab::{NavAction, Tab};
        use rustomium_renderer::{RendererOptions, Viewport};
        let origin = serve(vec![("/d.html", "text/html", PAGE_DATA)]);
        let net = rustomium_net::NetClient::launch_in_process(rustomium_net::NetConfig::default())
            .unwrap();
        let options = RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        };
        let mut a = Tab::new(9011, net.clone(), None, options, Viewport::default());
        let mut b = Tab::new(9012, net, None, options, Viewport::default());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        a.navigate(&format!("{origin}/d.html"), NavAction::Push, 0.0);
        while !a.title.starts_with("n=") && std::time::Instant::now() < deadline {
            a.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        b.navigate(&format!("{origin}/d.html"), NavAction::Push, 0.0);
        while !b.title.starts_with("n=") && std::time::Instant::now() < deadline {
            a.poll();
            b.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (ta, tb) = (a.title.clone(), b.title.clone());
        a.close();
        b.close();
        assert_eq!(ta, "n=1 null");
        assert_eq!(tb, "n=2 null");
    }

    fn done_title(t: &str) -> bool {
        ["pong", "n=2", "echo x", "via port"]
            .iter()
            .all(|w| t.contains(w))
    }
}
