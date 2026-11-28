//! Messages of WebRTC peer connections (`docs/design-webrtc.md` §4):
//! [`ToNetwork::Rtc`](crate::protocol::ToNetwork::Rtc) carries an
//! [`RtcCommand`] for one peer connection of the sending connection,
//! [`FromNetwork::Rtc`](crate::protocol::FromNetwork::Rtc) an [`RtcEvent`].
//!
//! The renderer runs signalling (SDP, JSEP) and sends the service only
//! validated transport parameters; the service runs ICE, DTLS and SCTP
//! (str0m) on its own UDP sockets and never reports a local IP address:
//! host candidates carry mDNS names.

use rustomium_ipc::ValidationError;
use serde::{Deserialize, Serialize};

/// A peer connection (or a generated certificate) of one client
/// connection; the client picks ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RtcId(pub u64);

/// Most ICE servers in a configuration (Chrome has no fixed limit; 32 URLs
/// are far more than any page uses).
pub const MAX_ICE_SERVERS: usize = 32;
/// Most URLs of all ICE servers together.
pub const MAX_ICE_URLS: usize = 32;
/// Largest data channel message sent (the remote's `max-message-size`
/// bounds it further).
pub const MAX_CHANNEL_MESSAGE: usize = 16 * 1024 * 1024;
/// The largest data channel message the transport sends today: str0m's
/// direct API keeps the remote `max-message-size` at its 64 KiB default
/// (`docs/design-webrtc.md`, open questions); `RTCSctpTransport.maxMessageSize`
/// reports at most this.
pub const MAX_SEND_MESSAGE: usize = 64 * 1024;
/// Data channel ids the service allocates for channels the remote opened
/// start here; the client uses ids below.
pub const REMOTE_CHANNEL_BASE: u32 = 0x8000_0000;

/// An ICE server (`RTCIceServer`, one entry per URL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    /// `stun:host[:port]`, `stuns:`, `turn:`, `turns:` (with `?transport=`).
    pub url: String,
    /// TURN username.
    pub username: String,
    /// TURN credential.
    pub credential: String,
}

/// What a peer connection is created with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PeerConfig {
    /// ICE servers.
    pub ice_servers: Vec<IceServer>,
    /// `iceTransportPolicy: 'relay'`: no host or server-reflexive
    /// candidates.
    pub relay_only: bool,
    /// A certificate made with [`RtcCommand::GenerateCertificate`] on this
    /// connection (`None`: a new one).
    pub certificate: Option<RtcId>,
    /// The page's origin (checked against the site lock; `None`: opaque).
    pub origin: Option<String>,
}

/// The remote half of a negotiated transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteParams {
    /// The remote `ice-ufrag`.
    pub ufrag: String,
    /// The remote `ice-pwd`.
    pub pwd: String,
    /// The fingerprint's hash function (`sha-256`, …).
    pub fingerprint_algorithm: String,
    /// The remote certificate's fingerprint.
    pub fingerprint: Vec<u8>,
    /// We are the DTLS client (`a=setup:active` on our side).
    pub dtls_client: bool,
    /// We are the controlling ICE agent.
    pub ice_controlling: bool,
    /// The remote is an ICE lite agent.
    pub ice_lite: bool,
    /// The data section's remote SCTP port, when negotiated.
    pub sctp_port: Option<u16>,
}

/// A candidate's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateKind {
    /// `host`.
    Host,
    /// `srflx`.
    ServerReflexive,
    /// `prflx`.
    PeerReflexive,
    /// `relay`.
    Relay,
}

/// A remote candidate (`addIceCandidate`, or in a remote description).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCandidate {
    /// An IP address or an mDNS name (`<uuid>.local`).
    pub address: String,
    /// The port.
    pub port: u16,
    /// UDP (TCP candidates are not used yet).
    pub tcp: bool,
    /// The type.
    pub kind: CandidateKind,
    /// The priority.
    pub priority: u32,
    /// The component (1).
    pub component: u16,
}

/// A local candidate as pages see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalCandidate {
    /// The foundation.
    pub foundation: String,
    /// The priority.
    pub priority: u32,
    /// An mDNS name for host candidates; the public address for
    /// server-reflexive ones.
    pub address: String,
    /// The port.
    pub port: u16,
    /// The type.
    pub kind: CandidateKind,
    /// `raddr`/`rport` (`0.0.0.0`/0 when the base is hidden, as Chrome).
    pub related: Option<(String, u16)>,
}

/// `RTCDataChannelInit` as negotiated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChannelOptions {
    /// The label.
    pub label: String,
    /// The subprotocol.
    pub protocol: String,
    /// Ordered delivery.
    pub ordered: bool,
    /// `maxPacketLifeTime` (ms).
    pub max_packet_life_time: Option<u16>,
    /// `maxRetransmits`.
    pub max_retransmits: Option<u16>,
    /// `negotiated: true` with this `id` (no in-band open).
    pub negotiated: Option<u16>,
}

/// `RTCIceConnectionState` as the transport sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IceState {
    /// `new`.
    New,
    /// `checking`.
    Checking,
    /// `connected`.
    Connected,
    /// `completed`.
    Completed,
    /// `disconnected`.
    Disconnected,
    /// `failed`.
    Failed,
}

/// Transport statistics (`getStats()`); addresses are as pages see them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PeerStats {
    /// Bytes sent on the transport.
    pub bytes_sent: u64,
    /// Bytes received.
    pub bytes_received: u64,
    /// Packets sent.
    pub packets_sent: u64,
    /// Packets received.
    pub packets_received: u64,
    /// Data channels opened so far.
    pub channels_opened: u32,
    /// Data channels closed so far.
    pub channels_closed: u32,
    /// Messages sent on data channels.
    pub messages_sent: u64,
    /// Messages received.
    pub messages_received: u64,
    /// The selected pair's local candidate (as reported to the page).
    pub local: Option<LocalCandidate>,
    /// The selected pair's remote address and port.
    pub remote: Option<(String, u16)>,
    /// The DTLS state (`new`, `connecting`, `connected`, `failed`).
    pub dtls_state: String,
    /// The negotiated DTLS cipher suite, if any.
    pub dtls_cipher: String,
}

/// A command for one peer connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RtcCommand {
    /// Generates a certificate (`RTCPeerConnection.generateCertificate`)
    /// kept under this id for the connection's lifetime; answered with
    /// [`RtcEvent::Certificate`].
    GenerateCertificate {
        /// Validity in days (`expires`), at most 365.
        days: u16,
    },
    /// Forgets a certificate.
    DropCertificate,
    /// Creates the peer connection; answered with [`RtcEvent::Created`].
    Create(Box<PeerConfig>),
    /// Starts gathering candidates (the first `setLocalDescription`).
    Gather,
    /// The negotiation completed: connect to the remote.
    SetRemote(Box<RemoteParams>),
    /// A remote candidate.
    AddCandidate(Box<RemoteCandidate>),
    /// Opens a data channel (`createDataChannel`); `channel` is the
    /// client's id (below [`REMOTE_CHANNEL_BASE`]).
    CreateChannel {
        /// Client id.
        channel: u32,
        /// Its options.
        options: Box<ChannelOptions>,
    },
    /// Sends a message.
    Send {
        /// The channel.
        channel: u32,
        /// Binary (else UTF-8 text).
        binary: bool,
        /// The payload.
        data: Vec<u8>,
    },
    /// Closes a data channel.
    CloseChannel {
        /// The channel.
        channel: u32,
    },
    /// The page handled `bytes` of received messages (receive credit).
    Consumed {
        /// Bytes.
        bytes: u64,
    },
    /// Asks for [`RtcEvent::Stats`].
    GetStats {
        /// Echoed.
        request: u32,
    },
    /// Closes the peer connection (no events follow).
    Close,
}

/// What happened to a peer connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RtcEvent {
    /// A generated certificate (`None`: generation failed).
    Certificate {
        /// SHA-256 fingerprint.
        fingerprint: Option<Vec<u8>>,
        /// Expiry, ms since the epoch.
        expires_ms: u64,
    },
    /// The connection exists: its local ICE credentials and certificate.
    Created {
        /// `ice-ufrag`.
        ufrag: String,
        /// `ice-pwd`.
        pwd: String,
        /// SHA-256 fingerprint of the certificate.
        fingerprint: Vec<u8>,
    },
    /// A local candidate.
    Candidate(Box<LocalCandidate>),
    /// A STUN/TURN server failed (`icecandidateerror`).
    CandidateError {
        /// The server URL.
        url: String,
        /// STUN error code (701: unreachable).
        code: u16,
        /// The reason.
        text: String,
    },
    /// Gathering finished.
    GatheringDone,
    /// The ICE state changed.
    Ice(IceState),
    /// DTLS connected (the transport is up).
    Connected,
    /// A data channel opened (ours or the remote's).
    ChannelOpen {
        /// The channel id (≥ [`REMOTE_CHANNEL_BASE`] for remote ones).
        channel: u32,
        /// The SCTP stream id (`RTCDataChannel.id`).
        stream: u16,
        /// Its options (remote ones: as announced).
        options: Box<ChannelOptions>,
    },
    /// A message arrived (grant it back with [`RtcCommand::Consumed`]).
    Message {
        /// The channel.
        channel: u32,
        /// Binary (else UTF-8 text).
        binary: bool,
        /// The payload.
        data: Vec<u8>,
    },
    /// `bytes` of sent messages left the channel's buffer.
    Sent {
        /// The channel.
        channel: u32,
        /// Bytes.
        bytes: u64,
    },
    /// A data channel closed.
    ChannelClosed {
        /// The channel.
        channel: u32,
    },
    /// The answer to [`RtcCommand::GetStats`].
    Stats {
        /// The request.
        request: u32,
        /// The statistics.
        stats: Box<PeerStats>,
    },
    /// The connection failed or ended (terminal).
    Closed {
        /// Why it failed.
        error: Option<String>,
    },
}

fn check(ok: bool, reason: &str) -> Result<(), ValidationError> {
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(reason))
    }
}

/// `ice-char` (RFC 8839): ALPHA / DIGIT / "+" / "/".
fn ice_chars(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// Whether `s` is an IP address or an mDNS host name.
pub fn is_candidate_address(s: &str) -> bool {
    if s.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    lower.strip_suffix(".local").is_some_and(|l| {
        !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

impl RtcCommand {
    /// Bounds and formats (a renderer's message is untrusted).
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            RtcCommand::GenerateCertificate { days } => {
                check((1..=365).contains(days), "bad certificate validity")
            }
            RtcCommand::Create(c) => {
                check(c.ice_servers.len() <= MAX_ICE_URLS, "too many ICE servers")?;
                for s in &c.ice_servers {
                    check(
                        s.url.len() <= 2048
                            && s.username.len() <= 1024
                            && s.credential.len() <= 1024
                            && ["stun:", "stuns:", "turn:", "turns:"]
                                .iter()
                                .any(|p| s.url.starts_with(p)),
                        "bad ICE server",
                    )?;
                }
                check(
                    c.origin.as_ref().is_none_or(|o| o.len() <= 2048),
                    "bad origin",
                )
            }
            RtcCommand::SetRemote(p) => check(
                (4..=256).contains(&p.ufrag.len())
                    && (22..=256).contains(&p.pwd.len())
                    && ice_chars(&p.ufrag)
                    && ice_chars(&p.pwd)
                    && matches!(
                        p.fingerprint_algorithm.as_str(),
                        "sha-1" | "sha-224" | "sha-256" | "sha-384" | "sha-512"
                    )
                    && (20..=64).contains(&p.fingerprint.len()),
                "bad remote transport parameters",
            ),
            RtcCommand::AddCandidate(c) => check(
                c.address.len() <= 255 && is_candidate_address(&c.address) && c.component >= 1,
                "bad candidate",
            ),
            RtcCommand::CreateChannel { channel, options } => check(
                *channel < REMOTE_CHANNEL_BASE
                    && options.label.len() <= 65_535
                    && options.protocol.len() <= 65_535
                    && !(options.max_packet_life_time.is_some()
                        && options.max_retransmits.is_some())
                    && options.negotiated.is_none_or(|id| id <= 65_534),
                "bad data channel options",
            ),
            RtcCommand::Send { data, .. } => {
                check(data.len() <= MAX_CHANNEL_MESSAGE, "message too large")
            }
            RtcCommand::DropCertificate
            | RtcCommand::Gather
            | RtcCommand::CloseChannel { .. }
            | RtcCommand::Consumed { .. }
            | RtcCommand::GetStats { .. }
            | RtcCommand::Close => Ok(()),
        }
    }
}

impl RtcEvent {
    /// Bounds and formats (the service is less trusted than the browser
    /// and its consumers).
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            RtcEvent::Created {
                ufrag,
                pwd,
                fingerprint,
            } => check(
                ufrag.len() <= 256
                    && pwd.len() <= 256
                    && ice_chars(ufrag)
                    && ice_chars(pwd)
                    && fingerprint.len() == 32,
                "bad local transport",
            ),
            RtcEvent::Certificate { fingerprint, .. } => check(
                fingerprint.as_ref().is_none_or(|f| f.len() == 32),
                "bad certificate",
            ),
            RtcEvent::Candidate(c) => check(
                c.address.len() <= 255
                    && is_candidate_address(&c.address)
                    && c.foundation.len() <= 32
                    && c.foundation.bytes().all(|b| b.is_ascii_alphanumeric())
                    && c.related
                        .as_ref()
                        .is_none_or(|(a, _)| a.parse::<std::net::IpAddr>().is_ok()),
                "bad local candidate",
            ),
            RtcEvent::CandidateError { url, text, .. } => check(
                url.len() <= 2048 && text.len() <= 1024,
                "bad candidate error",
            ),
            RtcEvent::ChannelOpen { options, .. } => check(
                options.label.len() <= 65_535 && options.protocol.len() <= 65_535,
                "bad channel",
            ),
            RtcEvent::Message { data, .. } => {
                check(data.len() <= MAX_CHANNEL_MESSAGE, "message too large")
            }
            RtcEvent::Closed { error } => {
                check(error.as_ref().is_none_or(|e| e.len() <= 4096), "bad close")
            }
            RtcEvent::Stats { stats, .. } => check(
                stats.dtls_state.len() <= 32 && stats.dtls_cipher.len() <= 128,
                "bad stats",
            ),
            RtcEvent::GatheringDone
            | RtcEvent::Ice(_)
            | RtcEvent::Connected
            | RtcEvent::Sent { .. }
            | RtcEvent::ChannelClosed { .. } => Ok(()),
        }
    }
}

/// Why an ICE server URL is refused (`None`: usable). Chrome's rules:
/// STUN/TURN on ports below 1024 only for 53, 80 and 443.
pub fn ice_server_problem(url: &str) -> Option<&'static str> {
    let (scheme, rest) = url.split_once(':')?;
    if !matches!(scheme, "stun" | "stuns" | "turn" | "turns") {
        return Some("unsupported scheme");
    }
    let rest = rest.split('?').next().unwrap_or("");
    if rest.is_empty() || rest.contains('/') || rest.contains('@') {
        return Some("malformed URL");
    }
    let port = if let Some(r) = rest.strip_prefix('[') {
        let (_, after) = r.split_once(']')?;
        after.strip_prefix(':')
    } else {
        rest.rsplit_once(':').map(|(_, p)| p)
    };
    let port: u16 = match port {
        Some(p) => match p.parse() {
            Ok(p) => p,
            Err(_) => return Some("malformed port"),
        },
        None if scheme.ends_with('s') => 5349,
        None => 3478,
    };
    if port == 0 || (port < 1024 && !matches!(port, 53 | 80 | 443)) {
        return Some("blocked port");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_server_urls() {
        assert_eq!(ice_server_problem("stun:stun.l.google.com:19302"), None);
        assert_eq!(ice_server_problem("stun:example.com"), None);
        assert_eq!(
            ice_server_problem("turns:example.com:443?transport=tcp"),
            None
        );
        assert_eq!(ice_server_problem("stun:[::1]:3478"), None);
        assert_eq!(
            ice_server_problem("stun:example.com:25"),
            Some("blocked port")
        );
        assert_eq!(
            ice_server_problem("stun:example.com:x"),
            Some("malformed port")
        );
        assert_eq!(
            ice_server_problem("http:example.com"),
            Some("unsupported scheme")
        );
        assert_eq!(
            ice_server_problem("stun://example.com"),
            Some("malformed URL")
        );
    }

    #[test]
    fn commands_are_bounded() {
        let bad = RtcCommand::SetRemote(Box::new(RemoteParams {
            ufrag: "a b".into(),
            pwd: "x".repeat(22),
            fingerprint_algorithm: "sha-256".into(),
            fingerprint: vec![0; 32],
            dtls_client: true,
            ice_controlling: true,
            ice_lite: false,
            sctp_port: Some(5000),
        }));
        assert!(bad.validate().is_err());
        assert!(
            RtcCommand::AddCandidate(Box::new(RemoteCandidate {
                address: "evil/../x".into(),
                port: 1,
                tcp: false,
                kind: CandidateKind::Host,
                priority: 1,
                component: 1,
            }))
            .validate()
            .is_err()
        );
        assert!(is_candidate_address(
            "0b1c7bba-0000-4000-8000-000000000001.local"
        ));
        assert!(!is_candidate_address("example.com"));
        assert!(
            RtcCommand::CreateChannel {
                channel: REMOTE_CHANNEL_BASE,
                options: Box::default()
            }
            .validate()
            .is_err()
        );
    }
}
