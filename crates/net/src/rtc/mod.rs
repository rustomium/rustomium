//! WebRTC peer connections in the network service (`docs/design-webrtc.md`).
//!
//! Each `RTCPeerConnection` of a renderer is one Tokio task here owning a
//! str0m [`Rtc`] driven through its direct API (signalling is the
//! renderer's: it sends the negotiated [`RemoteParams`]), its UDP
//! sockets, and the data channels' send queues. Packets, commands, mDNS
//! resolutions and timers feed the task; str0m's outputs become datagrams
//! and [`RtcEvent`]s for the renderer.
//!
//! Privacy: host candidates go to the page as mDNS names ([`mdns`]);
//! server-reflexive candidates hide their base (`raddr 0.0.0.0`), and one
//! equal to a host address is dropped (it would name the host address).
//! Abuse: a connection sends nothing but STUN checks before ICE succeeds
//! (str0m's consent rules), to at most [`MAX_REMOTE_CANDIDATES`]
//! addresses; peers, channels, certificates, queued and unconsumed bytes
//! are bounded per renderer connection.

mod consent;
mod crypto;
mod mdns;
mod media;
mod send;
mod stun;

use media::{PeerInput, Receive as MediaReceive};
use send::Send as MediaSend;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::config::{DtlsCert, Fingerprint};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, IceCreds, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use rustomium_ipc::Sender;

use crate::protocol::FromNetwork;
use crate::rtc_protocol::{
    CandidateKind, ChannelOptions, IceState, LocalCandidate, PeerConfig, PeerStats,
    REMOTE_CHANNEL_BASE, RemoteCandidate, RemoteParams, RtcCommand, RtcEvent, RtcId,
};

/// Most peer connections per renderer connection.
pub(crate) const MAX_PEERS: usize = 500;
/// Most generated certificates kept per renderer connection.
pub(crate) const MAX_CERTIFICATES: usize = 64;
/// Most data channels per peer connection.
pub(crate) const MAX_CHANNELS: usize = 1024;
/// Most remote candidates per peer connection.
pub(crate) const MAX_REMOTE_CANDIDATES: usize = 256;
/// Received bytes the page may leave unconsumed before the peer stops
/// reading its sockets (SCTP then slows the remote down).
pub(crate) const RECEIVE_WINDOW: u64 = 16 * 1024 * 1024;
/// The send and receive buffer size asked for the UDP sockets.
const SOCKET_BUFFER: usize = 4 * 1024 * 1024;
/// Bytes queued for sending per peer connection before sends fail.
pub(crate) const MAX_QUEUED: u64 = 64 * 1024 * 1024;
/// The largest message we accept (our `a=max-message-size`).
const LOCAL_MAX_MESSAGE: u32 = 262_144;
/// STUN server transactions: retransmissions after these delays, then
/// failure.
const STUN_RETRIES: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(750),
    Duration::from_millis(1750),
];
const STUN_GIVE_UP: Duration = Duration::from_millis(3750);

/// What a peer task needs from its connection.
#[derive(Clone)]
pub(crate) struct Env {
    /// The connection's sender.
    pub(crate) sender: Sender<FromNetwork>,
    /// Counts bytes (received, sent) for the task manager.
    pub(crate) account: Arc<dyn Fn(u64, u64) + Send + Sync>,
    /// The runtime.
    pub(crate) runtime: tokio::runtime::Handle,
}

struct PeerSlot {
    commands: mpsc::UnboundedSender<PeerInput>,
    task: AbortHandle,
}

/// The peer connections, subscriptions and certificates of one client
/// connection.
pub(crate) struct Peers {
    /// A process-wide number naming the connection (subscriber keys).
    conn: u64,
    peers: Mutex<HashMap<RtcId, PeerSlot>>,
    certificates: Mutex<HashMap<RtcId, (DtlsCert, u64)>>,
    /// This connection's subscriptions to receiving sections (the media
    /// process's): id to the peer it subscribed to.
    subs: Mutex<HashMap<RtcId, mpsc::UnboundedSender<PeerInput>>>,
    /// This connection's publications to sending sections (v3).
    pubs: Mutex<HashMap<RtcId, mpsc::UnboundedSender<PeerInput>>>,
}

impl Default for Peers {
    fn default() -> Peers {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Peers {
            conn: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            peers: Mutex::default(),
            certificates: Mutex::default(),
            subs: Mutex::default(),
            pubs: Mutex::default(),
        }
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        for (_, p) in self
            .peers
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            p.task.abort();
        }
        let key = self.conn;
        for (id, peer) in self
            .subs
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            let _ = peer.send(PeerInput::Unsubscribe { key: (key, id) });
        }
        for (id, peer) in self
            .pubs
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            let _ = peer.send(PeerInput::Unpublish { key: (key, id) });
        }
    }
}

fn send(sender: &Sender<FromNetwork>, id: RtcId, event: RtcEvent) -> bool {
    sender
        .send(FromNetwork::Rtc {
            id,
            event: Box::new(event),
        })
        .is_ok()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Chrome-like ICE credentials: a 4-character ufrag and a 24-character
/// password of `ice-char`s.
fn ice_credentials() -> IceCreds {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b = [0u8; 28];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    let s: String = b
        .iter()
        .map(|x| CHARS[usize::from(*x) % 64] as char)
        .collect();
    IceCreds {
        ufrag: s[..4].to_owned(),
        pass: s[4..].to_owned(),
    }
}

impl Peers {
    /// Handles a command for `id`; `Err` is a violation of the site lock.
    pub(crate) fn command(
        &self,
        env: &Env,
        lock: Option<&crate::site_lock::BoundLock>,
        id: RtcId,
        command: RtcCommand,
    ) -> Result<(), String> {
        match command {
            RtcCommand::GenerateCertificate { days } => {
                let mut certs = self
                    .certificates
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let made = (certs.len() < MAX_CERTIFICATES && !certs.contains_key(&id))
                    .then(|| crypto::generate_certificate(i64::from(days)))
                    .flatten();
                let expires = now_ms() + u64::from(days) * 86_400_000;
                let fingerprint = made
                    .as_ref()
                    .map(|c| crypto::sha256(&c.certificate).to_vec());
                if let Some(c) = made {
                    certs.insert(id, (c, expires));
                }
                send(
                    &env.sender,
                    id,
                    RtcEvent::Certificate {
                        fingerprint,
                        expires_ms: expires,
                    },
                );
            }
            RtcCommand::DropCertificate => {
                self.certificates
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
            }
            RtcCommand::Create(config) => {
                if let (Some(lock), Some(origin)) = (lock, &config.origin)
                    && !lock.allows_origin(origin)
                {
                    let v = format!(
                        "claimed origin {origin} is outside the renderer's site lock {}",
                        lock.lock
                    );
                    send(
                        &env.sender,
                        id,
                        RtcEvent::Closed {
                            error: Some(v.clone()),
                        },
                    );
                    return Err(v);
                }
                let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
                let fail = |why: &str| {
                    send(
                        &env.sender,
                        id,
                        RtcEvent::Closed {
                            error: Some(why.into()),
                        },
                    );
                };
                if peers.contains_key(&id) {
                    fail("peer connection id already in use");
                    return Ok(());
                }
                if peers.len() >= MAX_PEERS {
                    fail("too many peer connections");
                    return Ok(());
                }
                let cert = match config.certificate {
                    Some(c) => {
                        let certs = self
                            .certificates
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        match certs.get(&c) {
                            Some((cert, expires)) if *expires > now_ms() => Some(cert.clone()),
                            _ => {
                                fail("unknown or expired certificate");
                                return Ok(());
                            }
                        }
                    }
                    None => crypto::generate_certificate(30),
                };
                let Some(cert) = cert else {
                    fail("could not generate a certificate");
                    return Ok(());
                };
                let (tx, rx) = mpsc::unbounded_channel();
                let sender = env.sender.clone();
                let receive = MediaReceive::new(lock.map(|l| l.lock.clone()), tx.clone());
                let sending = MediaSend::new(lock.map(|l| l.lock.clone()), tx.clone());
                let task =
                    env.runtime
                        .spawn(run(id, *config, cert, env.clone(), rx, receive, sending));
                let abort = task.abort_handle();
                // A panic in the stack ends this connection only.
                env.runtime.spawn(async move {
                    if let Err(e) = task.await
                        && e.is_panic()
                    {
                        send(
                            &sender,
                            id,
                            RtcEvent::Closed {
                                error: Some("internal error".into()),
                            },
                        );
                    }
                });
                peers.insert(
                    id,
                    PeerSlot {
                        commands: tx,
                        task: abort,
                    },
                );
            }
            RtcCommand::Publish { token } => {
                let found = media::find_track(&token, lock.map(|l| &l.lock), true);
                let mut pubs = self.pubs.lock().unwrap_or_else(PoisonError::into_inner);
                match found {
                    Some((peer, mid, _)) if !pubs.contains_key(&id) && pubs.len() < MAX_PEERS => {
                        let _ = peer.send(PeerInput::Publish {
                            key: (self.conn, id),
                            sender: env.sender.clone(),
                            mid,
                        });
                        pubs.insert(id, peer);
                    }
                    _ => {
                        send(
                            &env.sender,
                            id,
                            RtcEvent::Closed {
                                error: Some("no such track".into()),
                            },
                        );
                    }
                }
            }
            RtcCommand::SendFrame(frame) => {
                if let Some(p) = self
                    .pubs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    let _ = p.send(PeerInput::OutFrame {
                        key: (self.conn, id),
                        frame,
                    });
                }
            }
            RtcCommand::ReportEncode(stats) => {
                if let Some(p) = self
                    .pubs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    let _ = p.send(PeerInput::Encode {
                        key: (self.conn, id),
                        stats,
                    });
                }
            }
            RtcCommand::Subscribe { token } => {
                let found = media::find_track(&token, lock.map(|l| &l.lock), false);
                let mut subs = self.subs.lock().unwrap_or_else(PoisonError::into_inner);
                match found {
                    Some((peer, mid, _)) if !subs.contains_key(&id) && subs.len() < MAX_PEERS => {
                        let _ = peer.send(PeerInput::Subscribe {
                            key: (self.conn, id),
                            sender: env.sender.clone(),
                            mid,
                        });
                        subs.insert(id, peer);
                    }
                    // Unknown, stale, or another site's token.
                    _ => {
                        send(
                            &env.sender,
                            id,
                            RtcEvent::Closed {
                                error: Some("no such track".into()),
                            },
                        );
                    }
                }
            }
            RtcCommand::RequestKeyframe => {
                if let Some(p) = self
                    .subs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    let _ = p.send(PeerInput::Keyframe {
                        key: (self.conn, id),
                    });
                }
            }
            RtcCommand::ReportDecode(stats) => {
                if let Some(p) = self
                    .subs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    let _ = p.send(PeerInput::Decode {
                        key: (self.conn, id),
                        stats,
                    });
                }
            }
            RtcCommand::Close => {
                if let Some(p) = self
                    .subs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id)
                {
                    let _ = p.send(PeerInput::Unsubscribe {
                        key: (self.conn, id),
                    });
                    return Ok(());
                }
                if let Some(p) = self
                    .pubs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id)
                {
                    let _ = p.send(PeerInput::Unpublish {
                        key: (self.conn, id),
                    });
                    return Ok(());
                }
                let slot = self
                    .peers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if let Some(slot) = slot {
                    // The task's drop releases names and sockets; a
                    // graceful close is sent first.
                    let _ = slot.commands.send(PeerInput::Command(RtcCommand::Close));
                    let task = slot.task;
                    env.runtime.spawn(async move {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        task.abort();
                    });
                }
            }
            other => {
                let peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(p) = peers.get(&id) {
                    let _ = p.commands.send(PeerInput::Command(other));
                }
            }
        }
        Ok(())
    }
}

/// What tests need to run a str0m peer of their own against the service
/// (a sending peer for the media tests); not an API.
#[doc(hidden)]
pub mod test_support {
    /// The crypto provider the service uses.
    pub fn crypto_provider() -> std::sync::Arc<str0m::config::CryptoProvider> {
        super::crypto::provider()
    }

    /// A fresh DTLS certificate and its SHA-256 fingerprint.
    pub fn certificate() -> (str0m::config::DtlsCert, Vec<u8>) {
        let c = super::crypto::generate_certificate(30).expect("certificate");
        let fp = super::crypto::sha256(&c.certificate).to_vec();
        (c, fp)
    }
}

/// The names a peer registered and its socket readers, released when it
/// goes (also when its task is aborted).
struct Names(Vec<String>, Vec<AbortHandle>);

impl Drop for Names {
    fn drop(&mut self) {
        for n in &self.0 {
            mdns::unregister(n);
        }
        for t in &self.1 {
            t.abort();
        }
    }
}

/// A STUN server transaction (for a server-reflexive candidate).
struct StunTxn {
    tid: [u8; 12],
    url: String,
    server: SocketAddr,
    socket: usize,
    started: Instant,
    retries: usize,
}

/// A remote candidate and what its name resolved to.
type Resolved = (RemoteCandidate, Option<IpAddr>);
/// A STUN server URL and its addresses.
type StunResolved = (String, Vec<SocketAddr>);
/// A datagram from one of the peer's sockets: (socket index, source, bytes).
type Datagram = (usize, SocketAddr, Vec<u8>);

struct Peer {
    id: RtcId,
    rtc: Rtc,
    env: Env,
    config: PeerConfig,
    sockets: Vec<(Arc<UdpSocket>, SocketAddr)>,
    packets: (mpsc::Sender<Datagram>, mpsc::Receiver<Datagram>),
    resolved: (
        mpsc::UnboundedSender<Resolved>,
        mpsc::UnboundedReceiver<Resolved>,
    ),
    stun_resolved: (
        mpsc::UnboundedSender<StunResolved>,
        mpsc::UnboundedReceiver<StunResolved>,
    ),
    names: Names,
    /// Our channel ids ↔ str0m's.
    channels: HashMap<u32, ChannelId>,
    by_str0m: HashMap<ChannelId, u32>,
    open: HashMap<u32, bool>,
    queues: HashMap<u32, VecDeque<(bool, Vec<u8>)>>,
    /// Channels closed by the page whose queued messages are still being
    /// sent: they close once everything went out (`close()` delivers
    /// what was sent before it).
    closing_channels: std::collections::HashSet<u32>,
    queued: u64,
    next_remote: u32,
    stun: Vec<StunTxn>,
    /// STUN servers still resolving.
    stun_pending: usize,
    gathering: bool,
    gathered: bool,
    started: bool,
    remote_candidates: usize,
    unconsumed: u64,
    host_ips: Vec<IpAddr>,
    /// The state reported to the page (see `set_ice`).
    ice: IceState,
    /// The ICE agent's own state.
    agent_ice: IceState,
    /// A remote candidate was added or a peer's packet arrived (a
    /// peer-reflexive candidate): only then is the connection "checking".
    remote_seen: bool,
    /// Consent freshness of the connected pair (RFC 7675).
    consent: consent::Consent,
    connected: bool,
    stats: PeerStats,
    local_reported: HashMap<SocketAddr, LocalCandidate>,
    closing: bool,
    /// Receiving media.
    media: MediaReceive,
    /// Sending media (v3).
    send: MediaSend,
}

/// Origins with camera or microphone permission (the browser's list).
static MEDIA_ACCESS: std::sync::RwLock<Option<std::collections::HashSet<String>>> =
    std::sync::RwLock::new(None);

/// Sets the origins whose peer connections expose host addresses (WebRTC
/// v3: after camera or microphone permission, as Chrome).
pub(crate) fn set_media_access(origins: Vec<String>) {
    *MEDIA_ACCESS.write().unwrap_or_else(PoisonError::into_inner) =
        Some(origins.into_iter().collect());
}

fn has_media_access(origin: Option<&str>) -> bool {
    let Some(origin) = origin else { return false };
    MEDIA_ACCESS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|s| s.contains(origin))
}

/// The local addresses to gather on: the default-route IPv4 and IPv6
/// addresses (as Chrome's default "default route only" policy for pages
/// without media permission), or loopback when there is no network.
fn local_addresses() -> Vec<IpAddr> {
    let probe = |bind: IpAddr, to: SocketAddr| -> Option<IpAddr> {
        let s = std::net::UdpSocket::bind((bind, 0)).ok()?;
        // `connect` on UDP sends nothing; it picks the route's source.
        s.connect(to).ok()?;
        let ip = s.local_addr().ok()?.ip();
        (!ip.is_unspecified()).then_some(ip)
    };
    let mut out = Vec::new();
    if let Some(v4) = probe(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
    ) {
        out.push(v4);
    }
    if let Some(v6) = probe(
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
            53,
        ),
    ) && !v6.is_loopback()
        && matches!(v6, IpAddr::V6(a) if (a.segments()[0] & 0xffc0) != 0xfe80)
    {
        out.push(v6);
    }
    if out.is_empty() {
        out.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    out
}

/// A foundation: a hash of type and base address (RFC 8445 §5.1.1.3).
fn foundation(kind: CandidateKind, base: IpAddr) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in format!("{kind:?}{base}udp").bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    h.to_string()
}

fn ice_state(s: IceConnectionState) -> IceState {
    match s {
        IceConnectionState::New => IceState::New,
        IceConnectionState::Checking => IceState::Checking,
        IceConnectionState::Connected => IceState::Connected,
        IceConnectionState::Completed => IceState::Completed,
        IceConnectionState::Disconnected => IceState::Disconnected,
    }
}

async fn run(
    id: RtcId,
    config: PeerConfig,
    cert: DtlsCert,
    env: Env,
    mut commands: mpsc::UnboundedReceiver<PeerInput>,
    media: MediaReceive,
    sending: MediaSend,
) {
    let fingerprint = crypto::sha256(&cert.certificate).to_vec();
    let creds = ice_credentials();
    let rtc = RtcConfig::new()
        .set_crypto_provider(crypto::provider())
        .set_dtls_cert(cert)
        .set_local_ice_credentials(creds.clone())
        .set_sctp_max_message_size(LOCAL_MAX_MESSAGE)
        // Any message a page may send fits (the default 128 KiB would
        // never take a larger one).
        .set_sctp_max_buffered_amount(crate::rtc_protocol::MAX_CHANNEL_MESSAGE)
        // Receive and send statistics for getStats() (inbound-rtp,
        // outbound-rtp).
        .set_stats_interval(Some(Duration::from_millis(500)))
        // Bandwidth estimation for sending (TWCC, when negotiated; v3).
        .enable_bwe(Some(str0m::bwe::Bitrate::bps(send::START_BITRATE)))
        .build(Instant::now());
    if !send(
        &env.sender,
        id,
        RtcEvent::Created {
            ufrag: creds.ufrag.clone(),
            pwd: creds.pass.clone(),
            fingerprint,
        },
    ) {
        return;
    }
    let mut peer = Peer {
        id,
        rtc,
        env,
        config,
        sockets: Vec::new(),
        packets: mpsc::channel(1024),
        resolved: mpsc::unbounded_channel(),
        stun_resolved: mpsc::unbounded_channel(),
        names: Names(Vec::new(), Vec::new()),
        channels: HashMap::new(),
        by_str0m: HashMap::new(),
        open: HashMap::new(),
        queues: HashMap::new(),
        closing_channels: std::collections::HashSet::new(),
        queued: 0,
        next_remote: REMOTE_CHANNEL_BASE,
        stun: Vec::new(),
        stun_pending: 0,
        gathering: false,
        gathered: false,
        started: false,
        remote_candidates: 0,
        unconsumed: 0,
        host_ips: Vec::new(),
        ice: IceState::New,
        agent_ice: IceState::New,
        remote_seen: false,
        consent: consent::Consent::new(Instant::now()),
        connected: false,
        stats: PeerStats {
            dtls_state: "new".into(),
            ..PeerStats::default()
        },
        local_reported: HashMap::new(),
        closing: false,
        media,
        send: sending,
    };
    let error = peer.serve(&mut commands).await;
    if !peer.closing {
        send(&peer.env.sender, id, RtcEvent::Closed { error });
    }
}

impl Peer {
    fn emit(&self, event: RtcEvent) -> bool {
        send(&self.env.sender, self.id, event)
    }

    /// Runs until the renderer closes the connection (`None`) or it fails.
    async fn serve(&mut self, commands: &mut mpsc::UnboundedReceiver<PeerInput>) -> Option<String> {
        loop {
            // Channels with messages waiting: str0m applies a buffered-low
            // threshold only on its next poll, so acks handled before then
            // can drain the buffer past it with no event. Retry on every
            // turn instead of relying on the event alone.
            let waiting: Vec<u32> = self
                .queues
                .iter()
                .filter(|(_, q)| !q.is_empty())
                .map(|(c, _)| *c)
                .chain(self.closing_channels.iter().copied())
                .collect();
            for c in waiting {
                self.flush(c);
            }
            self.media.request_keyframes(&mut self.rtc);
            for e in self.media.due_sources() {
                self.emit(e);
            }
            let deadline = match self.drive() {
                Ok(t) => t,
                Err(e) => return Some(e),
            };
            let deadline = self.media.deadline().map_or(deadline, |d| d.min(deadline));
            if self.closing {
                return None;
            }
            if !self.rtc.is_alive() {
                self.set_ice(IceState::Failed);
                return Some("the connection failed".into());
            }
            // Consent freshness: re-evaluate the shown state, and wake
            // when it would next change.
            let deadline = if matches!(self.agent_ice, IceState::Connected | IceState::Completed) {
                let now = Instant::now();
                if self.consent.verdict(now) == consent::Verdict::Expired {
                    self.set_ice(IceState::Failed);
                    return Some("consent expired".into());
                }
                self.set_ice(self.agent_ice);
                deadline.min(self.consent.next_change(now))
            } else {
                deadline
            };
            let deadline = self
                .stun
                .iter()
                .map(|t| t.started + STUN_RETRIES.get(t.retries).copied().unwrap_or(STUN_GIVE_UP))
                .fold(deadline, Instant::min);
            let receive = self.unconsumed < RECEIVE_WINDOW;
            tokio::select! {
                c = commands.recv() => match c {
                    Some(PeerInput::Command(c)) => self.command(c),
                    Some(PeerInput::Subscribe { key, sender, mid }) => {
                        let id = key.1;
                        match self.media.subscribe(key, sender.clone(), &mid) {
                            Some(kind) => {
                                send(&sender, id, RtcEvent::Subscribed { kind });
                            }
                            None => {
                                send(&sender, id, RtcEvent::Closed {
                                    error: Some("no such track".into()),
                                });
                            }
                        }
                    }
                    Some(PeerInput::Unsubscribe { key }) => self.media.unsubscribe(key),
                    Some(PeerInput::Keyframe { key }) => self.media.keyframe(key),
                    Some(PeerInput::Decode { key, stats }) => self.media.decode(key, *stats),
                    Some(PeerInput::Publish { key, sender, mid }) => {
                        let id = key.1;
                        match self.send.publish(key, sender.clone(), &mid) {
                            Some(kind) => {
                                send(&sender, id, RtcEvent::Subscribed { kind });
                                self.send.announce(&mid);
                                if self.send.wants_bwe() {
                                    self.rtc.bwe().set_bitrate(
                                        str0m::bwe::Bitrate::bps(0),
                                        str0m::bwe::Bitrate::bps(2_500_000),
                                    );
                                }
                            }
                            None => {
                                send(&sender, id, RtcEvent::Closed {
                                    error: Some("no such track".into()),
                                });
                            }
                        }
                    }
                    Some(PeerInput::OutFrame { key, frame }) => {
                        self.send.frame(&mut self.rtc, key, *frame);
                    }
                    Some(PeerInput::Encode { key, stats }) => self.send.encode(key, *stats),
                    Some(PeerInput::Unpublish { key }) => self.send.unpublish(key),
                    // The client is gone.
                    None => return None,
                },
                Some((socket, from, bytes)) = self.packets.1.recv(), if receive => {
                    self.receive(socket, from, &bytes);
                }
                Some((c, ip)) = self.resolved.1.recv() => self.add_resolved(c, ip),
                Some((url, addrs)) = self.stun_resolved.1.recv() => self.start_stun(url, addrs),
                () = tokio::time::sleep_until(deadline.into()) => {
                    let _ = self.rtc.handle_input(Input::Timeout(Instant::now()));
                    self.stun_timers();
                }
            }
        }
    }

    /// Hands str0m's output to the sockets and the renderer; returns when
    /// str0m wants a timeout.
    fn drive(&mut self) -> Result<Instant, String> {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => return Ok(t),
                Ok(Output::Transmit(t)) => {
                    if let Some((s, _)) = self.sockets.iter().find(|(_, a)| *a == t.source) {
                        let n = t.contents.len() as u64;
                        if s.try_send_to(&t.contents, t.destination).is_ok() {
                            self.stats.bytes_sent += n;
                            self.stats.packets_sent += 1;
                            (self.env.account)(0, n);
                        }
                    }
                }
                Ok(Output::Event(e)) => self.event(e),
                Err(e) => return Err(format!("the connection failed: {e}")),
            }
        }
    }

    /// Follows the ICE agent's state. The agent leaves "new" for
    /// "checking" as soon as it runs, but "checking" means it has a remote
    /// candidate to check (added by the page, or peer-reflexive: the peer's
    /// checks arrived), so until then the page still sees "new".
    fn set_ice(&mut self, state: IceState) {
        let now = Instant::now();
        let live = |s| matches!(s, IceState::Connected | IceState::Completed);
        if live(state) && !live(self.agent_ice) {
            // Consent starts with the connection.
            self.consent.received(now);
        }
        self.agent_ice = state;
        let shown = if state == IceState::Checking && !self.remote_seen {
            IceState::New
        } else if live(state) {
            // A connected pair that went silent shows "disconnected"
            // (and comes back when packets do).
            match self.consent.verdict(now) {
                consent::Verdict::Fresh => state,
                consent::Verdict::Disconnected => IceState::Disconnected,
                consent::Verdict::Expired => IceState::Failed,
            }
        } else {
            state
        };
        if self.ice != shown {
            self.ice = shown;
            self.emit(RtcEvent::Ice(shown));
        }
    }

    /// A remote candidate became known: a "checking" agent now shows so.
    fn saw_remote(&mut self) {
        if !self.remote_seen {
            self.remote_seen = true;
            self.set_ice(self.agent_ice);
        }
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::IceConnectionStateChange(s) => self.set_ice(ice_state(s)),
            Event::Connected => {
                self.connected = true;
                self.stats.dtls_state = "connected".into();
                self.emit(RtcEvent::Connected);
            }
            Event::ChannelOpen(cid, label) => {
                let ours = match self.by_str0m.get(&cid) {
                    Some(c) => *c,
                    None => {
                        if self.channels.len() >= MAX_CHANNELS {
                            self.rtc.direct_api().close_data_channel(cid);
                            return;
                        }
                        let c = self.next_remote;
                        self.next_remote =
                            self.next_remote.wrapping_add(1).max(REMOTE_CHANNEL_BASE);
                        self.channels.insert(c, cid);
                        self.by_str0m.insert(cid, c);
                        c
                    }
                };
                let stream = self
                    .rtc
                    .direct_api()
                    .sctp_stream_id_by_channel_id(cid)
                    .unwrap_or(0);
                let config = self.rtc.channel(cid).and_then(|ch| ch.config().cloned());
                let options = match config {
                    Some(c) => ChannelOptions {
                        label: c.label,
                        protocol: c.protocol,
                        ordered: c.ordered,
                        max_packet_life_time: match c.reliability {
                            Reliability::MaxPacketLifetime { lifetime } => Some(lifetime),
                            _ => None,
                        },
                        max_retransmits: match c.reliability {
                            Reliability::MaxRetransmits { retransmits } => Some(retransmits),
                            _ => None,
                        },
                        negotiated: c.negotiated,
                    },
                    None => ChannelOptions {
                        label,
                        ordered: true,
                        ..ChannelOptions::default()
                    },
                };
                self.open.insert(ours, true);
                self.stats.channels_opened += 1;
                self.emit(RtcEvent::ChannelOpen {
                    channel: ours,
                    stream,
                    options: Box::new(options),
                });
                self.flush(ours);
            }
            Event::ChannelData(d) => {
                let Some(&c) = self.by_str0m.get(&d.id) else {
                    return;
                };
                let n = d.data.len() as u64;
                self.unconsumed += n.max(1);
                self.stats.messages_received += 1;
                self.emit(RtcEvent::Message {
                    channel: c,
                    binary: d.binary,
                    data: d.data,
                });
            }
            Event::ChannelClose(cid) => {
                if let Some(c) = self.by_str0m.remove(&cid) {
                    self.channels.remove(&c);
                    self.open.remove(&c);
                    self.closing_channels.remove(&c);
                    if let Some(q) = self.queues.remove(&c) {
                        self.queued -= q.iter().map(|(_, d)| d.len() as u64).sum::<u64>();
                    }
                    self.stats.channels_closed += 1;
                    self.emit(RtcEvent::ChannelClosed { channel: c });
                }
            }
            Event::ChannelBufferedAmountLow(cid) => {
                if let Some(&c) = self.by_str0m.get(&cid) {
                    self.flush(c);
                }
            }
            Event::MediaData(d) => {
                for e in self.media.frame(&mut self.rtc, d) {
                    self.emit(e);
                }
            }
            Event::MediaIngressStats(s) => self.media.ingress(&s),
            Event::MediaEgressStats(s) => self.send.egress(&s),
            Event::KeyframeRequest(r) => self.send.keyframe_request(&r.mid.to_string()),
            Event::EgressBitrateEstimate(e) => match e {
                str0m::bwe::BweKind::Twcc { estimate, .. } => self.send.estimate(estimate),
                str0m::bwe::BweKind::Remb { estimate, .. } => self.send.estimate(estimate),
                _ => {}
            },
            _ => {}
        }
    }

    /// Sends queued messages of `channel` while SCTP takes them, then
    /// closes it if the page closed it and nothing is left to send.
    fn flush(&mut self, channel: u32) {
        self.flush_queue(channel);
        self.finish_close(channel);
    }

    /// Closes a closing channel once its queue and SCTP buffer are empty.
    fn finish_close(&mut self, channel: u32) {
        if !self.closing_channels.contains(&channel) {
            return;
        }
        let Some(&cid) = self.channels.get(&channel) else {
            self.closing_channels.remove(&channel);
            return;
        };
        if self.queues.get(&channel).is_some_and(|q| !q.is_empty()) {
            return;
        }
        if let Some(mut ch) = self.rtc.channel(cid) {
            if ch.buffered_amount() > 0 {
                // Hear when SCTP has sent the rest.
                ch.set_buffered_amount_low_threshold(0);
                return;
            }
        }
        self.closing_channels.remove(&channel);
        self.rtc.direct_api().close_data_channel(cid);
    }

    fn flush_queue(&mut self, channel: u32) {
        let Some(&cid) = self.channels.get(&channel) else {
            return;
        };
        if !self.open.get(&channel).copied().unwrap_or(false) {
            return;
        }
        loop {
            let Some(q) = self.queues.get_mut(&channel) else {
                return;
            };
            let Some((binary, data)) = q.front() else {
                return;
            };
            let Some(mut ch) = self.rtc.channel(cid) else {
                return;
            };
            match ch.write(*binary, data) {
                Ok(true) => {
                    let n = data.len() as u64;
                    q.pop_front();
                    self.queued -= n;
                    self.stats.messages_sent += 1;
                    self.emit(RtcEvent::Sent { channel, bytes: n });
                }
                Ok(false) => {
                    // Ask to hear when the buffer drains.
                    ch.set_buffered_amount_low_threshold(64 * 1024);
                    return;
                }
                Err(_) => {
                    let n = data.len() as u64;
                    q.pop_front();
                    self.queued -= n;
                    self.emit(RtcEvent::Sent { channel, bytes: n });
                }
            }
        }
    }

    fn command(&mut self, c: RtcCommand) {
        match c {
            RtcCommand::Gather => self.gather(),
            RtcCommand::SetRemote(p) => self.set_remote(*p),
            RtcCommand::AddCandidate(c) => self.add_candidate(*c),
            RtcCommand::CreateChannel { channel, options } => {
                if self.channels.contains_key(&channel) || self.channels.len() >= MAX_CHANNELS {
                    self.emit(RtcEvent::ChannelClosed { channel });
                    return;
                }
                let reliability = match (options.max_packet_life_time, options.max_retransmits) {
                    (Some(lifetime), _) => Reliability::MaxPacketLifetime { lifetime },
                    (None, Some(retransmits)) => Reliability::MaxRetransmits { retransmits },
                    (None, None) => Reliability::Reliable,
                };
                let cid = self.rtc.direct_api().create_data_channel(ChannelConfig {
                    label: options.label,
                    ordered: options.ordered,
                    reliability,
                    negotiated: options.negotiated,
                    protocol: options.protocol,
                });
                self.channels.insert(channel, cid);
                self.by_str0m.insert(cid, channel);
            }
            RtcCommand::Send {
                channel,
                binary,
                data,
            } => {
                if !self.channels.contains_key(&channel) {
                    return;
                }
                let n = data.len() as u64;
                if self.queued + n > MAX_QUEUED {
                    self.rtc
                        .direct_api()
                        .close_data_channel(self.channels[&channel]);
                    return;
                }
                self.queued += n;
                self.queues
                    .entry(channel)
                    .or_default()
                    .push_back((binary, data));
                self.flush(channel);
            }
            RtcCommand::CloseChannel { channel } => {
                if let Some(cid) = self.channels.get(&channel).copied() {
                    if self.open.get(&channel).copied().unwrap_or(false) {
                        self.closing_channels.insert(channel);
                        self.flush(channel);
                    } else {
                        // Never opened: nothing to tell the remote.
                        self.channels.remove(&channel);
                        self.by_str0m.remove(&cid);
                        self.emit(RtcEvent::ChannelClosed { channel });
                    }
                }
            }
            RtcCommand::Consumed { bytes } => {
                self.unconsumed = self.unconsumed.saturating_sub(bytes);
            }
            RtcCommand::SetMedia(sections) => {
                let sending = sections.clone();
                for e in self.media.set(&mut self.rtc, sections) {
                    self.emit(e);
                }
                for e in self.send.set(&mut self.rtc, &sending) {
                    self.emit(e);
                }
            }
            RtcCommand::GetStats { request } => {
                let mut stats = self.stats.clone();
                stats.local = self.local_reported.values().next().cloned();
                stats.inbound = self.media.stats();
                stats.outbound = self.send.stats();
                stats.available_outgoing_bitrate = self.send.available();
                let api = self.rtc.direct_api();
                if let Some(v) = api.dtls_protocol_version() {
                    let v = format!("{v:?}");
                    stats.tls_version = if v.contains("13") { "FEFC" } else { "FEFD" }.into();
                }
                if let Some(p) = api.srtp_profile() {
                    stats.srtp_cipher = match p {
                        "SRTP_AES128_CM_SHA1_80" => "SRTP_AES128_CM_HMAC_SHA1_80",
                        other => other,
                    }
                    .chars()
                    .take(64)
                    .collect();
                }
                self.emit(RtcEvent::Stats {
                    request,
                    stats: Box::new(stats),
                });
            }
            RtcCommand::Close => {
                self.closing = true;
                self.rtc.disconnect();
            }
            RtcCommand::GenerateCertificate { .. }
            | RtcCommand::DropCertificate
            | RtcCommand::Create(_)
            | RtcCommand::Subscribe { .. }
            | RtcCommand::Publish { .. }
            | RtcCommand::SendFrame(_)
            | RtcCommand::ReportEncode(_)
            | RtcCommand::RequestKeyframe
            | RtcCommand::ReportDecode(_) => {}
        }
    }

    fn gather(&mut self) {
        if self.gathering {
            return;
        }
        self.gathering = true;
        if !self.config.relay_only {
            // With camera or microphone permission the real addresses are
            // used (no mDNS names), as Chrome (WebRTC v3).
            let expose = has_media_access(self.config.origin.as_deref());
            for ip in local_addresses() {
                let Ok(std) = std::net::UdpSocket::bind((ip, 0)) else {
                    continue;
                };
                let _ = std.set_nonblocking(true);
                // Room for a burst of SCTP or video packets: with the
                // system default (64 KiB on Windows) a data channel
                // sending as fast as it can overflows the receiver's
                // buffer, and every lost packet costs a retransmission
                // timeout (a second or more).
                let s2 = socket2::SockRef::from(&std);
                let _ = s2.set_recv_buffer_size(SOCKET_BUFFER);
                let _ = s2.set_send_buffer_size(SOCKET_BUFFER);
                let Ok(sock) = UdpSocket::from_std(std) else {
                    continue;
                };
                let Ok(addr) = sock.local_addr() else {
                    continue;
                };
                let Ok(c) = Candidate::host(addr, "udp") else {
                    continue;
                };
                let Some(priority) = self.rtc.add_local_candidate(c).map(Candidate::prio) else {
                    continue;
                };
                let name = if expose {
                    ip.to_string()
                } else {
                    let Some(name) = mdns::register(ip) else {
                        continue;
                    };
                    self.names.0.push(name.clone());
                    name
                };
                self.host_ips.push(ip);
                let sock = Arc::new(sock);
                let index = self.sockets.len();
                self.sockets.push((sock.clone(), addr));
                let tx = self.packets.0.clone();
                let account = self.env.account.clone();
                let reader = tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    loop {
                        let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                            // Windows reports ICMP port unreachable as an error.
                            tokio::task::yield_now().await;
                            if tx.is_closed() {
                                return;
                            }
                            continue;
                        };
                        account(n as u64, 0);
                        // A full queue drops the datagram (UDP semantics).
                        if tx.try_send((index, from, buf[..n].to_vec())).is_err() && tx.is_closed()
                        {
                            return;
                        }
                    }
                });
                self.names.1.push(reader.abort_handle());
                let c = LocalCandidate {
                    foundation: foundation(CandidateKind::Host, ip),
                    priority,
                    address: name,
                    port: addr.port(),
                    kind: CandidateKind::Host,
                    related: None,
                };
                self.local_reported.insert(addr, c.clone());
                self.emit(RtcEvent::Candidate(Box::new(c)));
            }
            // Server-reflexive candidates from the STUN servers.
            let servers: Vec<String> = self
                .config
                .ice_servers
                .iter()
                .map(|s| s.url.clone())
                .filter(|u| u.starts_with("stun:"))
                .collect();
            for url in servers {
                if let Some(why) = crate::rtc_protocol::ice_server_problem(&url) {
                    self.emit(RtcEvent::CandidateError {
                        url,
                        code: 701,
                        text: format!("STUN server refused: {why}."),
                    });
                    continue;
                }
                let Some((host, port)) = stun_host_port(&url) else {
                    continue;
                };
                self.stun_pending += 1;
                let tx = self.stun_resolved.0.clone();
                tokio::spawn(async move {
                    let addrs = tokio::time::timeout(
                        Duration::from_secs(5),
                        tokio::net::lookup_host((host.as_str(), port)),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|a| a.collect())
                    .unwrap_or_default();
                    let _ = tx.send((url, addrs));
                });
            }
        }
        self.check_gathered();
    }

    fn check_gathered(&mut self) {
        if self.gathering && !self.gathered && self.stun_pending == 0 && self.stun.is_empty() {
            self.gathered = true;
            self.emit(RtcEvent::GatheringDone);
        }
    }

    fn start_stun(&mut self, url: String, addrs: Vec<SocketAddr>) {
        self.stun_pending = self.stun_pending.saturating_sub(1);
        let mut started = false;
        for (i, (sock, local)) in self.sockets.iter().enumerate() {
            let Some(server) = addrs.iter().find(|a| a.is_ipv4() == local.is_ipv4()) else {
                continue;
            };
            if server.ip().is_loopback() != local.ip().is_loopback() {
                continue;
            }
            let mut tid = [0u8; 12];
            let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut tid);
            let _ = sock.try_send_to(&stun::binding_request(tid), *server);
            self.stun.push(StunTxn {
                tid,
                url: url.clone(),
                server: *server,
                socket: i,
                started: Instant::now(),
                retries: 0,
            });
            started = true;
        }
        if !started {
            self.emit(RtcEvent::CandidateError {
                url,
                code: 701,
                text: "STUN host lookup received error.".into(),
            });
        }
        self.check_gathered();
    }

    fn stun_timers(&mut self) {
        let now = Instant::now();
        let mut failed = Vec::new();
        for t in &mut self.stun {
            let elapsed = now.duration_since(t.started);
            if elapsed >= STUN_GIVE_UP {
                failed.push(t.tid);
            } else if let Some(at) = STUN_RETRIES.get(t.retries)
                && elapsed >= *at
            {
                t.retries += 1;
                if let Some((s, _)) = self.sockets.get(t.socket) {
                    let _ = s.try_send_to(&stun::binding_request(t.tid), t.server);
                }
            }
        }
        for tid in failed {
            if let Some(i) = self.stun.iter().position(|t| t.tid == tid) {
                let t = self.stun.remove(i);
                self.emit(RtcEvent::CandidateError {
                    url: t.url,
                    code: 701,
                    text: "STUN binding request timed out.".into(),
                });
            }
        }
        self.check_gathered();
    }

    fn receive(&mut self, socket: usize, from: SocketAddr, bytes: &[u8]) {
        let Some(&(_, local)) = self.sockets.get(socket) else {
            return;
        };
        self.stats.bytes_received += bytes.len() as u64;
        self.stats.packets_received += 1;
        if let Some(tid) = stun::transaction_id(bytes)
            && let Some(i) = self
                .stun
                .iter()
                .position(|t| t.tid == tid && t.server == from)
        {
            let t = self.stun.remove(i);
            if let Some(mapped) = stun::mapped_address(bytes) {
                self.add_srflx(mapped, local);
            }
            let _ = t;
            self.check_gathered();
            return;
        }
        if let Ok(r) = Receive::new(Protocol::Udp, from, local, bytes) {
            let now = Instant::now();
            let _ = self.rtc.handle_input(Input::Receive(now, r));
            self.consent.received(now);
            self.saw_remote();
        }
    }

    fn add_srflx(&mut self, mapped: SocketAddr, base: SocketAddr) {
        // Equal to a host address (no NAT): it would name the host address.
        if self.host_ips.contains(&mapped.ip()) {
            return;
        }
        let Ok(c) = Candidate::server_reflexive(mapped, base, "udp") else {
            return;
        };
        let Some(priority) = self.rtc.add_local_candidate(c).map(Candidate::prio) else {
            return;
        };
        let c = LocalCandidate {
            foundation: foundation(CandidateKind::ServerReflexive, base.ip()),
            priority,
            address: mapped.ip().to_string(),
            port: mapped.port(),
            kind: CandidateKind::ServerReflexive,
            related: Some(("0.0.0.0".into(), 0)),
        };
        self.emit(RtcEvent::Candidate(Box::new(c)));
    }

    fn set_remote(&mut self, p: RemoteParams) {
        let mut api = self.rtc.direct_api();
        api.set_ice_controlling(p.ice_controlling || p.ice_lite);
        api.set_remote_ice_credentials(IceCreds {
            ufrag: p.ufrag,
            pass: p.pwd,
        });
        api.set_remote_fingerprint(Fingerprint {
            hash_func: p.fingerprint_algorithm,
            bytes: p.fingerprint,
        });
        if self.started {
            return;
        }
        self.started = true;
        self.stats.dtls_state = "connecting".into();
        if api.start_dtls(p.dtls_client).is_err() {
            self.stats.dtls_state = "failed".into();
            return;
        }
        if p.sctp_port.is_some() {
            // RFC 8841: 0 is "any size"; our own bound applies then.
            let max = match p.max_message_size {
                0 => crate::rtc_protocol::MAX_CHANNEL_MESSAGE as u32,
                m => m,
            };
            api.start_sctp_with_max_message_size(p.dtls_client, Some(max));
        }
    }

    fn add_candidate(&mut self, c: RemoteCandidate) {
        if c.tcp || c.component != 1 || self.remote_candidates >= MAX_REMOTE_CANDIDATES {
            return;
        }
        self.remote_candidates += 1;
        match c.address.parse::<IpAddr>() {
            Ok(ip) => self.add_resolved(c, Some(ip)),
            Err(_) => {
                let tx = self.resolved.0.clone();
                tokio::spawn(async move {
                    let ip = mdns::resolve(&c.address).await;
                    let _ = tx.send((c, ip));
                });
            }
        }
    }

    fn add_resolved(&mut self, c: RemoteCandidate, ip: Option<IpAddr>) {
        let Some(ip) = ip else { return };
        let typ = match c.kind {
            CandidateKind::Host => "host",
            CandidateKind::ServerReflexive => "srflx",
            CandidateKind::PeerReflexive => "prflx",
            CandidateKind::Relay => "relay",
        };
        let raddr = if c.kind == CandidateKind::Host {
            String::new()
        } else {
            let any = if ip.is_ipv4() { "0.0.0.0" } else { "::" };
            format!(" raddr {any} rport 0")
        };
        let line = format!(
            "candidate:1 1 udp {} {} {} typ {typ}{raddr}",
            c.priority, ip, c.port
        );
        if let Ok(cand) = Candidate::from_sdp_string(&line) {
            self.rtc.add_remote_candidate(cand);
            self.saw_remote();
        }
    }
}

/// The host and port of a `stun:` URL.
fn stun_host_port(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("stun:")?.split('?').next()?;
    if let Some(r) = rest.strip_prefix('[') {
        let (host, after) = r.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .map_or(Some(3478), |p| p.parse().ok())?;
        return Some((host.to_owned(), port));
    }
    match rest.rsplit_once(':') {
        Some((h, p)) => Some((h.to_owned(), p.parse().ok()?)),
        None => Some((rest.to_owned(), 3478)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_urls() {
        assert_eq!(
            stun_host_port("stun:stun.l.google.com:19302"),
            Some(("stun.l.google.com".into(), 19302))
        );
        assert_eq!(
            stun_host_port("stun:example.com"),
            Some(("example.com".into(), 3478))
        );
        assert_eq!(
            stun_host_port("stun:[::1]:5000"),
            Some(("::1".into(), 5000))
        );
        assert_eq!(stun_host_port("turn:x"), None);
    }

    #[test]
    fn credentials_are_chrome_shaped() {
        let c = ice_credentials();
        assert_eq!(c.ufrag.len(), 4);
        assert_eq!(c.pass.len(), 24);
    }
}
