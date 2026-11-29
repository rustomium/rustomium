//! Messages of WebRTC peer connections (`docs/design-webrtc.md` §4):
//! `ToNetwork::Rtc` (rustomium-net) carries an
//! [`RtcCommand`] for one peer connection of the sending connection,
//! `FromNetwork::Rtc` an [`RtcEvent`].
//!
//! The renderer runs signalling (SDP, JSEP) and sends the service only
//! validated transport parameters; the service runs ICE, DTLS and SCTP
//! (str0m) on its own UDP sockets and never reports a local IP address:
//! host candidates carry mDNS names.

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
/// The largest data channel message a page may send (Chrome's limit:
/// `RTCSctpTransport.maxMessageSize` is the remote's `max-message-size`
/// capped at this, 262144 against Chrome).
pub const MAX_SEND_MESSAGE: usize = 262_144;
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
    /// The remote's `a=max-message-size` (0: any size).
    pub max_message_size: u32,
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
    /// The DTLS version (`FEFD`: DTLS 1.2, `FEFC`: DTLS 1.3), if known.
    pub tls_version: String,
    /// The SRTP protection profile (`SRTP_AEAD_AES_128_GCM`, ...), if known.
    pub srtp_cipher: String,
    /// The receiving media sections (`inbound-rtp`, `remote-outbound-rtp`).
    pub inbound: Vec<InboundStats>,
    /// The sending media sections (`outbound-rtp`, `remote-inbound-rtp`,
    /// `media-source`; WebRTC v3).
    pub outbound: Vec<OutboundStats>,
    /// The bandwidth estimate (bit/s; `availableOutgoingBitrate`), if any.
    pub available_outgoing_bitrate: Option<u64>,
}

// ------------------------------------------------------------------ media (v2)
//
// Receiving media (`docs/design-webrtc.md` §3.3): the renderer tells the
// service which sections receive and with which codecs
// ([`RtcCommand::SetMedia`]); the service answers each new receiving
// section with an unguessable [`TrackToken`] ([`RtcEvent::Receiver`]).
// The renderer hands the token to its media process, which subscribes on
// its own site-locked connection ([`RtcCommand::Subscribe`]) and gets the
// depacketized frames ([`RtcEvent::Frame`]) straight from the service:
// the renderer never handles media and needs no new privilege.

/// Most media sections a peer connection receives on.
pub const MAX_MEDIA_SECTIONS: usize = 128;
/// Most codecs of one section.
pub const MAX_SECTION_CODECS: usize = 64;
/// Most header extensions of one section.
pub const MAX_SECTION_EXTENSIONS: usize = 16;
/// Most announced SSRCs of one section.
pub const MAX_SECTION_SSRCS: usize = 16;
/// Largest frame forwarded to a subscriber (larger ones are dropped).
pub const MAX_FRAME_BYTES: usize = 4 << 20;
/// Most subscribers (players) of one receiving section.
pub const MAX_SUBSCRIBERS: usize = 16;
/// Most entries of [`RtcEvent::Sources`].
pub const MAX_SOURCES: usize = 32;

/// Audio or video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    /// `audio`.
    Audio,
    /// `video`.
    Video,
}

/// A codec of a receiving section as negotiated (both sides use the
/// answer's payload types).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCodec {
    /// The payload type.
    pub pt: u8,
    /// The encoding name of `a=rtpmap` (`opus`, `VP8`, `H264`, ...).
    pub name: String,
    /// The RTP clock rate.
    pub clock: u32,
    /// Audio channels.
    pub channels: Option<u8>,
    /// `a=fmtp`.
    pub fmtp: Option<String>,
    /// The `rtx` payload type that retransmits it.
    pub rtx: Option<u8>,
    /// The `red` payload type that wraps it (audio).
    pub red: Option<u8>,
    /// `a=rtcp-fb` values (`nack`, `nack pli`, `ccm fir`, `transport-cc`,
    /// `goog-remb`).
    pub feedback: Vec<String>,
}

/// A media section of the negotiated descriptions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSection {
    /// The mid.
    pub mid: String,
    /// Audio or video.
    pub kind: MediaKind,
    /// The remote sends on it (`currentDirection` receives).
    pub receive: bool,
    /// The primary codecs (RTX and RED are their fields).
    pub codecs: Vec<MediaCodec>,
    /// `a=extmap`: (id, URI).
    pub extensions: Vec<(u8, String)>,
    /// The remote's announced streams: (SSRC, RTX SSRC) from `a=ssrc` and
    /// `a=ssrc-group:FID`.
    pub ssrcs: Vec<(u32, Option<u32>)>,
    /// We send on it (`currentDirection` sends; WebRTC v3): our streams.
    pub send: Option<SendSection>,
}

/// The sending side of a section (WebRTC v3, `docs/design-webrtc.md`
/// §13): the streams our description announced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendSection {
    /// The media SSRC (`a=ssrc`).
    pub ssrc: u32,
    /// The RTX SSRC (`a=ssrc-group:FID`), when RTX was negotiated.
    pub rtx: Option<u32>,
    /// The RTCP CNAME.
    pub cname: String,
}

/// The capability naming one receiving section: 128 random bits, valid
/// only for connections with the owner's site lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackToken(pub [u8; 16]);

/// The codec of a [`MediaFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameCodec {
    /// Opus (RFC 7587).
    Opus,
    /// G.711 µ-law.
    Pcmu,
    /// G.711 A-law.
    Pcma,
    /// G.722 (16 kHz audio, 8 kHz RTP clock).
    G722,
    /// VP8.
    Vp8,
    /// VP9.
    Vp9,
    /// AV1.
    Av1,
    /// H.264 (Annex B access units).
    H264,
}

impl FrameCodec {
    /// The codec of an `a=rtpmap` encoding name.
    pub fn from_name(name: &str) -> Option<FrameCodec> {
        Some(match name.to_ascii_lowercase().as_str() {
            "opus" => FrameCodec::Opus,
            "pcmu" => FrameCodec::Pcmu,
            "pcma" => FrameCodec::Pcma,
            "g722" => FrameCodec::G722,
            "vp8" => FrameCodec::Vp8,
            "vp9" => FrameCodec::Vp9,
            "av1" => FrameCodec::Av1,
            "h264" => FrameCodec::H264,
            _ => return None,
        })
    }

    /// A video codec.
    pub fn is_video(self) -> bool {
        matches!(
            self,
            FrameCodec::Vp8 | FrameCodec::Vp9 | FrameCodec::Av1 | FrameCodec::H264
        )
    }

    /// The MIME type (`audio/opus`, `video/VP8`, ...).
    pub fn mime(self) -> &'static str {
        match self {
            FrameCodec::Opus => "audio/opus",
            FrameCodec::Pcmu => "audio/PCMU",
            FrameCodec::Pcma => "audio/PCMA",
            FrameCodec::G722 => "audio/G722",
            FrameCodec::Vp8 => "video/VP8",
            FrameCodec::Vp9 => "video/VP9",
            FrameCodec::Av1 => "video/AV1",
            FrameCodec::H264 => "video/H264",
        }
    }
}

/// A depacketized frame for a subscriber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFrame {
    /// The codec.
    pub codec: FrameCodec,
    /// The payload type it arrived with.
    pub pt: u8,
    /// The RTP timestamp, extended to 64 bits (in `clock` units).
    pub rtp_time: u64,
    /// The RTP clock rate (G.722: 8000).
    pub clock: u32,
    /// Audio channels the section negotiated (Opus: 2).
    pub channels: u8,
    /// When its first packet arrived: µs since the peer connection started
    /// (one clock for all of a connection's sections).
    pub arrival_us: u64,
    /// A key frame (video).
    pub keyframe: bool,
    /// No packets are missing since the previous frame.
    pub contiguous: bool,
    /// The sender's clock from its last RTCP sender report: (its NTP wall
    /// clock as µs since the Unix epoch, the RTP timestamp at that time).
    pub sender_clock: Option<(u64, u32)>,
    /// The `ssrc-audio-level` value (0–127, -dBov).
    pub audio_level: Option<u8>,
    /// The stream's SSRC.
    pub ssrc: u32,
    /// The encoded frame (at most [`MAX_FRAME_BYTES`]).
    pub data: Vec<u8>,
}

/// What a subscriber (the media process) reports about decoding and
/// playout, for `inbound-rtp` statistics (cumulative). Times in µs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DecodeStats {
    /// Video frames decoded.
    pub frames_decoded: u64,
    /// Key frames decoded.
    pub key_frames_decoded: u64,
    /// Frames dropped before decoding or presentation.
    pub frames_dropped: u64,
    /// Frames presented.
    pub frames_rendered: u64,
    /// The last decoded frame's width.
    pub frame_width: u32,
    /// Its height.
    pub frame_height: u32,
    /// Decoding time of all frames.
    pub total_decode_time_us: u64,
    /// Time between consecutive presented frames, summed.
    pub total_inter_frame_delay_us: u64,
    /// The squares of those delays, summed (ms²).
    pub total_squared_inter_frame_delay_ms2: u64,
    /// Audio samples produced (decoded plus concealed).
    pub total_samples_received: u64,
    /// Samples concealed (loss or late packets).
    pub concealed_samples: u64,
    /// Concealed samples that were silent.
    pub silent_concealed_samples: u64,
    /// Concealment episodes.
    pub concealment_events: u64,
    /// Samples inserted to slow playout down.
    pub inserted_samples_for_deceleration: u64,
    /// Samples removed to speed playout up.
    pub removed_samples_for_acceleration: u64,
    /// The level of the last samples (0–32767, linear).
    pub audio_level: u32,
    /// Audio energy: sum of (level² × duration), × 10⁹.
    pub total_audio_energy_e9: u64,
    /// Duration of the samples received.
    pub total_samples_duration_us: u64,
    /// Time frames or samples spent in the jitter buffer, summed (per
    /// emitted frame or sample).
    pub jitter_buffer_delay_us: u64,
    /// The jitter buffer's target delay, summed like the delay.
    pub jitter_buffer_target_delay_us: u64,
    /// The minimum delay, summed like the delay.
    pub jitter_buffer_minimum_delay_us: u64,
    /// Frames or samples that left the jitter buffer.
    pub jitter_buffer_emitted_count: u64,
    /// Video freezes.
    pub freeze_count: u64,
    /// Their total duration.
    pub total_freezes_duration_us: u64,
}

/// The sender's report (`remote-outbound-rtp`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteOutbound {
    /// Packets sent (the sender's count).
    pub packets_sent: u64,
    /// Bytes sent.
    pub bytes_sent: u64,
    /// The report's NTP time as ms since the Unix epoch.
    pub remote_timestamp_ms: u64,
    /// Reports received.
    pub reports_sent: u64,
}

/// `inbound-rtp` of one receiving section.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InboundStats {
    /// The section.
    pub mid: String,
    /// Audio or video.
    pub kind: Option<MediaKind>,
    /// The stream's SSRC (0: no packet yet).
    pub ssrc: u32,
    /// The payload type of the last frame.
    pub pt: Option<u8>,
    /// Packets received (with retransmissions).
    pub packets_received: u64,
    /// Payload bytes received.
    pub bytes_received: u64,
    /// RTP header bytes received.
    pub header_bytes_received: u64,
    /// Packets lost (expected minus received, as RTCP's cumulative count).
    pub packets_lost: i64,
    /// Interarrival jitter, µs.
    pub jitter_us: u64,
    /// NACKs sent.
    pub nack_count: u64,
    /// PLIs sent.
    pub pli_count: u64,
    /// FIRs sent.
    pub fir_count: u64,
    /// Frames received.
    pub frames_received: u64,
    /// Key frames received.
    pub key_frames_received: u64,
    /// When the last packet arrived, ms since the Unix epoch.
    pub last_packet_received_ms: u64,
    /// The sender's last report.
    pub remote: Option<RemoteOutbound>,
    /// What the media process decoded and played.
    pub decode: DecodeStats,
}

/// A source of a receiver (`RTCRtpSynchronizationSource` /
/// `RTCRtpContributingSource`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInfo {
    /// The SSRC (or CSRC).
    pub source: u32,
    /// A contributing source (CSRC).
    pub contributing: bool,
    /// When its last frame arrived, ms since the Unix epoch.
    pub timestamp_ms: u64,
    /// That frame's RTP timestamp.
    pub rtp_timestamp: u32,
    /// `ssrc-audio-level` (0–127, -dBov).
    pub audio_level: Option<u8>,
}

// ------------------------------------------------------------------ sending (v3)
//
// Sending media (`docs/design-webrtc.md` §13): the renderer's sections
// name our SSRCs ([`MediaSection::send`]); the service answers each new
// sending section with a [`TrackToken`] ([`RtcEvent::Sender`]). The
// renderer hands it to its media process, which publishes on its own
// site-locked connection ([`RtcCommand::Publish`]) and sends encoded
// frames ([`RtcCommand::SendFrame`]); the service packetizes, paces and
// retransmits them and tells the publisher the bandwidth estimate and key
// frame requests ([`RtcEvent::EncoderControl`]).

/// An encoded frame from a publisher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutFrame {
    /// The negotiated payload type it is encoded for.
    pub pt: u8,
    /// Its RTP time in the codec's clock (the service adds the stream's
    /// random offset).
    pub rtp_time: u32,
    /// A key frame (video).
    pub keyframe: bool,
    /// The `ssrc-audio-level` value (0–127, -dBov), audio.
    pub audio_level: Option<u8>,
    /// The frame (at most [`MAX_FRAME_BYTES`]).
    pub data: Vec<u8>,
}

/// What a publisher (the media process) reports about its source and
/// encoder, for `outbound-rtp` and `media-source` (cumulative). Times in
/// µs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EncodeStats {
    /// Frames encoded.
    pub frames_encoded: u64,
    /// Key frames encoded.
    pub key_frames_encoded: u64,
    /// Time spent encoding.
    pub total_encode_time_us: u64,
    /// The last encoded frame's width.
    pub frame_width: u32,
    /// Its height.
    pub frame_height: u32,
    /// Encoded frames per second × 1000 (recent).
    pub frames_per_second_milli: u32,
    /// The encoder's target bitrate (bit/s).
    pub target_bitrate: u32,
    /// `libvpx`, `libopus`, `MediaFoundationVideoEncodeAccelerator`.
    pub encoder_implementation: String,
    /// `none`, `bandwidth`, `cpu`.
    pub quality_limitation: String,
    /// The encoding is active (`setParameters`).
    pub active: bool,
    /// Samples (audio frames) encoded.
    pub samples_encoded: u64,
    /// `media-source`: the track's identifier.
    pub track_identifier: String,
    /// `media-source`: the source's audio level (0–32767, linear).
    pub source_audio_level: u32,
    /// `media-source`: audio energy × 10⁹.
    pub source_total_audio_energy_e9: u64,
    /// `media-source`: duration of the samples captured.
    pub source_total_samples_duration_us: u64,
    /// `media-source`: the source's frame size.
    pub source_width: u32,
    /// See `source_width`.
    pub source_height: u32,
    /// `media-source`: frames captured.
    pub source_frames: u64,
    /// `media-source`: frames per second × 1000.
    pub source_fps_milli: u32,
}

/// The receiver's report of a sending section (`remote-inbound-rtp`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteInbound {
    /// Packets lost (the remote's cumulative count).
    pub packets_lost: i64,
    /// Fraction lost × 1000 (last report).
    pub fraction_lost_milli: u32,
    /// Jitter, µs.
    pub jitter_us: u64,
    /// The last round trip time, µs.
    pub round_trip_time_us: Option<u64>,
    /// Round trip times measured, summed (µs).
    pub total_round_trip_time_us: u64,
    /// Round trip times measured.
    pub round_trip_time_measurements: u64,
    /// Reports received.
    pub reports_received: u64,
}

/// `outbound-rtp` of one sending section.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutboundStats {
    /// The section.
    pub mid: String,
    /// Audio or video.
    pub kind: Option<MediaKind>,
    /// The media SSRC.
    pub ssrc: u32,
    /// The RTX SSRC.
    pub rtx_ssrc: Option<u32>,
    /// The payload type of the last frame.
    pub pt: Option<u8>,
    /// Packets sent (with retransmissions).
    pub packets_sent: u64,
    /// Bytes sent (payload, with retransmissions).
    pub bytes_sent: u64,
    /// RTP header bytes sent.
    pub header_bytes_sent: u64,
    /// Frames sent.
    pub frames_sent: u64,
    /// NACKs received.
    pub nack_count: u64,
    /// PLIs received.
    pub pli_count: u64,
    /// FIRs received.
    pub fir_count: u64,
    /// The receiver's reports.
    pub remote: Option<RemoteInbound>,
    /// What the publisher reported.
    pub encode: EncodeStats,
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
    /// The negotiated media sections (all of them, after each completed
    /// negotiation); answered with [`RtcEvent::Receiver`] for each new
    /// receiving one.
    SetMedia(Vec<MediaSection>),
    /// Subscribes this id to a receiving section of a peer connection of
    /// a connection with the same site lock (the media process's own
    /// connection): [`RtcEvent::Subscribed`] and [`RtcEvent::Frame`]s
    /// follow, or [`RtcEvent::Closed`] for an unknown token.
    Subscribe {
        /// The section's token ([`RtcEvent::Receiver`]).
        token: TrackToken,
    },
    /// A subscriber's decoder needs a key frame (a decode error or a gap
    /// it cannot conceal): the service sends a PLI (or FIR).
    RequestKeyframe,
    /// A subscriber's decode and playout counters (cumulative).
    ReportDecode(Box<DecodeStats>),
    /// Publishes to a sending section of a peer connection of a connection
    /// with the same site lock (the media process's own connection, v3):
    /// [`RtcEvent::Subscribed`] and [`RtcEvent::EncoderControl`]s follow,
    /// or [`RtcEvent::Closed`] for an unknown token.
    Publish {
        /// The section's token ([`RtcEvent::Sender`]).
        token: TrackToken,
    },
    /// An encoded frame of a publisher.
    SendFrame(Box<OutFrame>),
    /// A publisher's source and encoder counters (cumulative).
    ReportEncode(Box<EncodeStats>),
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
    /// A receiving section's token (once per section).
    Receiver {
        /// The section.
        mid: String,
        /// Its token for [`RtcCommand::Subscribe`].
        token: TrackToken,
    },
    /// The first frame of a section arrived (the remote track unmutes).
    Flowing {
        /// The section.
        mid: String,
    },
    /// A section's synchronization and contributing sources (at most a
    /// few times a second while media flows).
    Sources {
        /// The section.
        mid: String,
        /// Its sources.
        sources: Vec<SourceInfo>,
    },
    /// The subscription exists (to the subscriber).
    Subscribed {
        /// The section's kind.
        kind: MediaKind,
    },
    /// A frame for a subscriber.
    Frame(Box<MediaFrame>),
    /// A sending section's token (once per section, v3).
    Sender {
        /// The section.
        mid: String,
        /// Its token for [`RtcCommand::Publish`].
        token: TrackToken,
    },
    /// For a publisher: encode at this bitrate (the bandwidth estimate's
    /// share), and send a key frame now (a PLI or FIR arrived, or the
    /// publisher just started).
    EncoderControl {
        /// Target bitrate, bit/s.
        bitrate: u32,
        /// Send a key frame.
        keyframe: bool,
    },
}

/// A mid the transport takes (RFC 8843 `token` characters, at most 16).
pub fn is_mid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 16
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`{|}~".contains(&b))
}

impl MediaSection {
    fn validate(&self) -> Result<(), &'static str> {
        check(is_mid(&self.mid), "bad mid")?;
        check(
            self.codecs.len() <= MAX_SECTION_CODECS
                && self.extensions.len() <= MAX_SECTION_EXTENSIONS
                && self.ssrcs.len() <= MAX_SECTION_SSRCS,
            "media section too large",
        )?;
        for c in &self.codecs {
            check(
                c.pt < 128
                    && c.rtx.is_none_or(|p| p < 128)
                    && c.red.is_none_or(|p| p < 128)
                    && !c.name.is_empty()
                    && c.name.len() <= 32
                    && c.name.bytes().all(|b| b.is_ascii_graphic())
                    && c.fmtp.as_ref().is_none_or(|f| f.len() <= 1024)
                    && c.feedback.len() <= 16
                    && c.feedback.iter().all(|f| f.len() <= 64),
                "bad media codec",
            )?;
        }
        check(
            self.extensions
                .iter()
                .all(|(id, uri)| *id >= 1 && uri.len() <= 256),
            "bad header extension",
        )?;
        check(
            self.send.as_ref().is_none_or(|s| {
                s.ssrc != 0
                    && s.rtx.is_none_or(|r| r != 0 && r != s.ssrc)
                    && s.cname.len() <= 64
                    && s.cname.bytes().all(|b| b.is_ascii_graphic())
            }),
            "bad send streams",
        )
    }
}

fn check(ok: bool, reason: &'static str) -> Result<(), &'static str> {
    if ok { Ok(()) } else { Err(reason) }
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
    pub fn validate(&self) -> Result<(), &'static str> {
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
            RtcCommand::SetMedia(sections) => {
                check(
                    sections.len() <= MAX_MEDIA_SECTIONS,
                    "too many media sections",
                )?;
                sections.iter().try_for_each(MediaSection::validate)
            }
            RtcCommand::SendFrame(f) => check(
                f.pt < 128
                    && f.data.len() <= MAX_FRAME_BYTES
                    && f.audio_level.is_none_or(|l| l <= 127),
                "bad frame",
            ),
            RtcCommand::ReportEncode(e) => check(
                e.encoder_implementation.len() <= 64
                    && e.quality_limitation.len() <= 16
                    && e.track_identifier.len() <= 64,
                "bad encoder report",
            ),
            RtcCommand::DropCertificate
            | RtcCommand::Gather
            | RtcCommand::CloseChannel { .. }
            | RtcCommand::Consumed { .. }
            | RtcCommand::GetStats { .. }
            | RtcCommand::Close
            | RtcCommand::Subscribe { .. }
            | RtcCommand::Publish { .. }
            | RtcCommand::RequestKeyframe
            | RtcCommand::ReportDecode(_) => Ok(()),
        }
    }
}

impl RtcEvent {
    /// Bounds and formats (the service is less trusted than the browser
    /// and its consumers).
    pub fn validate(&self) -> Result<(), &'static str> {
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
                stats.dtls_state.len() <= 32
                    && stats.dtls_cipher.len() <= 128
                    && stats.tls_version.len() <= 8
                    && stats.srtp_cipher.len() <= 64
                    && stats.inbound.len() <= MAX_MEDIA_SECTIONS
                    && stats.inbound.iter().all(|s| is_mid(&s.mid))
                    && stats.outbound.len() <= MAX_MEDIA_SECTIONS
                    && stats.outbound.iter().all(|s| {
                        is_mid(&s.mid)
                            && s.encode.encoder_implementation.len() <= 64
                            && s.encode.quality_limitation.len() <= 16
                            && s.encode.track_identifier.len() <= 64
                    }),
                "bad stats",
            ),
            RtcEvent::Receiver { mid, .. }
            | RtcEvent::Flowing { mid }
            | RtcEvent::Sender { mid, .. } => check(is_mid(mid), "bad mid"),
            RtcEvent::Sources { mid, sources } => {
                check(is_mid(mid) && sources.len() <= MAX_SOURCES, "bad sources")
            }
            RtcEvent::Frame(f) => check(
                f.data.len() <= MAX_FRAME_BYTES && f.clock > 0 && f.pt < 128,
                "bad frame",
            ),
            RtcEvent::GatheringDone
            | RtcEvent::Ice(_)
            | RtcEvent::Connected
            | RtcEvent::Sent { .. }
            | RtcEvent::ChannelClosed { .. }
            | RtcEvent::Subscribed { .. }
            | RtcEvent::EncoderControl { .. } => Ok(()),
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
            max_message_size: 262_144,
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
