//! Messaging across renderer processes, through the browser's broker
//! (HTML §9.5 `BroadcastChannel`, §10.2.6 shared workers, §9.4.3 message
//! ports; requirement API-006).
//!
//! A renderer is one process per site; two tabs of the same site have two
//! renderers. The browser process runs a broker (`apps/browser/src/
//! broadcast.rs`) that relays messages between the renderers of the same
//! storage key — the origin plus the top-level site, which for a
//! site-locked renderer is always its own site. The embedder connects a
//! [`Cluster`](super::Cluster) to the broker with a [`Relay`]
//! ([`Cluster::set_relay`](super::Cluster::set_relay)); the cluster sends
//! [`RelayOut`] messages and the embedder hands the broker's [`RelayIn`]
//! messages to [`Cluster::relay_in`](super::Cluster::relay_in).
//!
//! - **Broadcast channels.** The cluster announces the (origin, name) pairs
//!   it has subscribers for ([`RelayOut::Subscribe`] /
//!   [`RelayOut::Unsubscribe`]); a post is delivered locally and sent to the
//!   broker ([`RelayOut::Broadcast`]), which forwards it to the other
//!   renderers subscribed to the same pair.
//! - **Message ports** whose two ends live in different renderers are
//!   entangled through a *link*: each side knows the link by its own id. A
//!   port transferred to another renderer stays in the sender's port table
//!   as a forwarder (messages delivered to it go over the link; messages
//!   arriving on the link are posted from it); the receiver creates a port
//!   whose peer is the link. Closing either end closes the link. Link ids
//!   a renderer allocates are below [`BROKER_LINK_BASE`]; ids the broker
//!   assigns (for the receiving side) are at or above it.
//! - **Shared workers.** A shared worker runs in one renderer of its site
//!   (the *host*); see [`RelayOut::SharedConnect`]. A renderer that does
//!   not run the worker asks the broker, which either forwards the
//!   connection to the host (the client's port is then entangled with the
//!   worker's end through a link) or makes the asking renderer the host.
//!
//! Payloads are structured-clone values in the wire format of
//! [`super::clone::encode`]; the broker never decodes them.

use std::sync::Arc;

use super::{Spawner, WorkerEnvironment};

/// Link ids from this value up are assigned by the broker.
pub const BROKER_LINK_BASE: u64 = 1 << 62;

/// A message from a renderer's cluster to the broker.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayOut {
    /// The cluster has subscribers for this broadcast channel now.
    Subscribe {
        /// The origin (ASCII serialization; tuple origins only).
        origin: String,
        /// The channel name.
        name: String,
    },
    /// The cluster no longer has subscribers for this channel.
    Unsubscribe {
        /// The origin.
        origin: String,
        /// The channel name.
        name: String,
    },
    /// A message posted on a broadcast channel.
    Broadcast {
        /// The origin.
        origin: String,
        /// The channel name.
        name: String,
        /// The value ([`super::clone::encode`]).
        payload: Vec<u8>,
    },
    /// Connect to the shared worker (`origin`, `url`, `name`), which does
    /// not run in this renderer. The client's end of the new channel waits
    /// for the answer ([`RelayIn::SharedConnected`] or
    /// [`RelayIn::SharedHost`]) under `link`.
    SharedConnect {
        /// The constructor's origin.
        origin: String,
        /// The script URL.
        url: String,
        /// The worker name.
        name: String,
        /// A module worker.
        module: bool,
        /// Credentials mode of the script fetch.
        credentials: String,
        /// The link id for the client's end.
        link: u64,
    },
    /// This renderer runs the shared worker (it started one after a
    /// [`RelayIn::SharedConnect`] found none running).
    SharedHosted {
        /// The origin.
        origin: String,
        /// The script URL.
        url: String,
        /// The worker name.
        name: String,
    },
    /// The shared worker this renderer hosted has ended.
    SharedGone {
        /// The origin.
        origin: String,
        /// The script URL.
        url: String,
        /// The worker name.
        name: String,
    },
    /// A message for the port at the other end of `link`. `links` are the
    /// links of the ports it transfers (new ids, allocated by the sender).
    LinkPost {
        /// The link.
        link: u64,
        /// The value.
        payload: Vec<u8>,
        /// One new link per transferred port, in order.
        links: Vec<u64>,
    },
    /// The port at this end of `link` is closed (or gone).
    LinkClose {
        /// The link.
        link: u64,
    },
}

/// A message from the broker for a renderer's cluster.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayIn {
    /// A message posted on a broadcast channel in another renderer.
    Broadcast {
        /// The origin.
        origin: String,
        /// The channel name.
        name: String,
        /// The value.
        payload: Vec<u8>,
    },
    /// A client in another renderer connects to a shared worker this
    /// renderer hosts (started if it is not running); its port is at the
    /// other end of `link` (a broker-assigned id).
    SharedConnect {
        /// The origin.
        origin: String,
        /// The script URL.
        url: String,
        /// The worker name.
        name: String,
        /// A module worker.
        module: bool,
        /// Credentials mode.
        credentials: String,
        /// The link.
        link: u64,
    },
    /// Answer to [`RelayOut::SharedConnect`]: the worker runs in another
    /// renderer, connected through `link`.
    SharedConnected {
        /// The link id the request named.
        link: u64,
    },
    /// Answer to [`RelayOut::SharedConnect`]: no renderer runs the worker;
    /// this one hosts it from now on (start it and connect locally).
    SharedHost {
        /// The link id the request named (no longer used).
        link: u64,
    },
    /// A message for the port at this end of `link`.
    LinkPost {
        /// The link.
        link: u64,
        /// The value.
        payload: Vec<u8>,
        /// The links of the transferred ports (broker-assigned ids).
        links: Vec<u64>,
    },
    /// The port at the other end of `link` is closed.
    LinkClose {
        /// The link.
        link: u64,
    },
}

/// Sends a cluster's messages to the broker (implemented by the embedder;
/// called on any thread).
pub trait Relay: Send + Sync + std::fmt::Debug {
    /// Sends one message.
    fn send(&self, message: RelayOut);
}

/// Whether broadcasts and shared workers of `origin` go through the broker
/// of a renderer locked to `site` (`scheme://registrable-domain`): tuple
/// origins of that site. Other origins (opaque ones, and cross-site
/// iframes, whose storage key is partitioned anyway) stay in the renderer.
pub fn relayed_origin(origin: &str, site: &str) -> bool {
    site_of(origin).is_some_and(|s| s == site)
}

/// The site of a tuple `http(s)` origin (as the browser's site locks name
/// it), if `origin` is one.
pub fn site_of(origin: &str) -> Option<String> {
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

/// What a renderer needs to start shared workers for clients in other
/// renderers.
#[derive(Clone)]
pub struct HostRuntime {
    /// Starts worker threads.
    pub spawner: Spawner,
    /// The embedder's worker services.
    pub environment: Arc<dyn WorkerEnvironment>,
}

impl std::fmt::Debug for HostRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRuntime").finish_non_exhaustive()
    }
}

/// A shared worker connection waiting for the broker's answer.
#[derive(Clone, Debug)]
pub(crate) struct PendingShared {
    pub(crate) origin: String,
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) module: bool,
    pub(crate) credentials: String,
    pub(crate) client_url: String,
    /// The client's end of the channel (shipped until claimed).
    pub(crate) port: super::PortId,
    /// The inbox id of the client's agent (an owner of the worker).
    pub(crate) owner: u64,
    pub(crate) console_to_stderr: bool,
    pub(crate) runtime: HostRuntime,
    /// The client's policies (see [`super::WorkerStart::policies`]).
    pub(crate) policies: crate::policies::Policies,
    /// See [`super::WorkerStart::guard`].
    pub(crate) guard: Option<Box<crate::csp::Guard>>,
}
