//! The JSEP offer/answer state machine (RFC 9429) behind one
//! `RTCPeerConnection`: transceivers and the data section, offers and
//! answers in Chrome's format, local/remote descriptions with the signaling
//! state, candidates added to descriptions, and the transport parameters a
//! completed negotiation gives the network service.
//!
//! Everything uses one transport (BUNDLE with every section, as Chrome
//! does with the default `balanced` policy once the answer accepts
//! BUNDLE, which every current browser does). Media sections are
//! negotiated (codecs, directions, mids) but no RTP flows yet (WebRTC v2).

use crate::candidate::Candidate;
use crate::caps::{Capabilities, Codec, Kind, mime_type};
use crate::error::{Error, ErrorKind};
use crate::sdp::{Direction, Fingerprint, Line, Media, MediaLine, Sdp, Setup, attr_line};

/// Our SCTP port and `max-message-size` (Chrome's).
pub const SCTP_PORT: u16 = 5000;
/// The largest message we receive (Chrome's `a=max-message-size`).
pub const MAX_MESSAGE_SIZE: u32 = 262_144;
/// Most transceivers per connection.
pub const MAX_TRANSCEIVERS: usize = 128;
/// Most remote candidates kept per connection.
pub const MAX_REMOTE_CANDIDATES: usize = 256;
/// Most local candidates kept.
pub const MAX_LOCAL_CANDIDATES: usize = 64;

/// The local half of the transport (from the network service).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTransport {
    /// `a=ice-ufrag`.
    pub ufrag: String,
    /// `a=ice-pwd`.
    pub pwd: String,
    /// The DTLS certificate's fingerprint.
    pub fingerprint: Fingerprint,
}

/// `RTCSdpType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdpType {
    /// `offer`.
    Offer,
    /// `pranswer`.
    Pranswer,
    /// `answer`.
    Answer,
    /// `rollback`.
    Rollback,
}

impl SdpType {
    /// Parses an `RTCSdpType`.
    pub fn parse(s: &str) -> Option<SdpType> {
        Some(match s {
            "offer" => SdpType::Offer,
            "pranswer" => SdpType::Pranswer,
            "answer" => SdpType::Answer,
            "rollback" => SdpType::Rollback,
            _ => return None,
        })
    }

    /// The `RTCSdpType` value.
    pub fn as_str(self) -> &'static str {
        match self {
            SdpType::Offer => "offer",
            SdpType::Pranswer => "pranswer",
            SdpType::Answer => "answer",
            SdpType::Rollback => "rollback",
        }
    }
}

/// `RTCSignalingState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalingState {
    /// `stable`.
    Stable,
    /// `have-local-offer`.
    HaveLocalOffer,
    /// `have-remote-offer`.
    HaveRemoteOffer,
    /// `have-local-pranswer`.
    HaveLocalPranswer,
    /// `have-remote-pranswer`.
    HaveRemotePranswer,
    /// `closed`.
    Closed,
}

impl SignalingState {
    /// The `RTCSignalingState` value.
    pub fn as_str(self) -> &'static str {
        match self {
            SignalingState::Stable => "stable",
            SignalingState::HaveLocalOffer => "have-local-offer",
            SignalingState::HaveRemoteOffer => "have-remote-offer",
            SignalingState::HaveLocalPranswer => "have-local-pranswer",
            SignalingState::HaveRemotePranswer => "have-remote-pranswer",
            SignalingState::Closed => "closed",
        }
    }
}

/// A description as applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// Its type.
    pub kind: SdpType,
    /// Its parsed form (candidates added later are in it).
    pub sdp: Sdp,
}

impl Description {
    /// The text.
    pub fn text(&self) -> String {
        self.sdp.to_text()
    }
}

/// A transceiver's signalling state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transceiver {
    /// Audio or video.
    pub kind: Kind,
    /// The negotiated mid.
    pub mid: Option<String>,
    /// `direction` (what the page wants).
    pub direction: Direction,
    /// `currentDirection` (the last negotiated one).
    pub current_direction: Option<Direction>,
    /// `stop()` was called, or the section was rejected.
    pub stopped: bool,
    /// Created by a remote offer (not by the page).
    pub from_remote: bool,
    /// The section index in the descriptions.
    pub mline: Option<usize>,
    /// The negotiated codecs (`getParameters().codecs`): (pt, mime, clock,
    /// channels, fmtp).
    pub codecs: Vec<NegotiatedCodec>,
    /// Our streams when it sends (v3): SSRCs and `a=msid`.
    pub sender: SenderIds,
}

/// A transceiver's sending identity (WebRTC v3): what a sending section of
/// our descriptions announces (`a=msid`, `a=ssrc`, `a=ssrc-group:FID`),
/// as Chrome writes it for every sending transceiver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenderIds {
    /// The media SSRC (0: not set; nothing is announced).
    pub ssrc: u32,
    /// The RTX SSRC (video).
    pub rtx: u32,
    /// The sender's track id (`a=msid` appdata).
    pub track: String,
    /// The streams (`addTrack(track, ...streams)`; empty: `-`).
    pub streams: Vec<String>,
}

/// A codec of a negotiated section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedCodec {
    /// The payload type.
    pub pt: u8,
    /// `audio/opus`, …
    pub mime: String,
    /// The clock rate.
    pub clock: u32,
    /// Channels.
    pub channels: Option<u8>,
    /// `a=fmtp`.
    pub fmtp: Option<String>,
}

/// What a section of an offer stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Transceiver `i`.
    Transceiver(usize),
    /// The data section.
    Data,
    /// A rejected section that keeps its place.
    Rejected,
}

/// What a completed negotiation gives the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    /// The remote `ice-ufrag`.
    pub remote_ufrag: String,
    /// The remote `ice-pwd`.
    pub remote_pwd: String,
    /// The remote certificate's fingerprint.
    pub remote_fingerprint: Fingerprint,
    /// We are the DTLS client.
    pub dtls_client: bool,
    /// We are the controlling ICE agent.
    pub ice_controlling: bool,
    /// The remote is an ICE lite agent.
    pub remote_ice_lite: bool,
    /// The data section was accepted: (remote SCTP port, remote
    /// `max-message-size`, 0: unlimited).
    pub sctp: Option<(u16, u32)>,
}

/// What applying a description did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The negotiation completed (signaling state `stable` with both
    /// descriptions): the transport parameters, when they changed.
    pub negotiated: Option<Negotiated>,
    /// Candidates in a remote description.
    pub remote_candidates: Vec<Candidate>,
    /// The remote description ended its candidates (`a=end-of-candidates`).
    pub remote_candidates_done: bool,
    /// Transceivers created by a remote offer (indices).
    pub new_transceivers: Vec<usize>,
    /// Transceivers whose remote side started sending (fire `track`).
    pub tracks: Vec<usize>,
    /// The local description needs candidate gathering to start.
    pub start_gathering: bool,
    /// A negotiation completed (the media sections may have changed:
    /// see [`Session::media_sections`]).
    pub completed: bool,
}

/// `RTCOfferOptions` (with the legacy `offerToReceive*`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OfferOptions {
    /// `iceRestart` (not supported yet: ignored).
    pub ice_restart: bool,
    /// `offerToReceiveAudio`.
    pub receive_audio: Option<bool>,
    /// `offerToReceiveVideo`.
    pub receive_video: Option<bool>,
}

/// A remote candidate placed into the remote description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePlace {
    /// The section's mid.
    pub mid: String,
    /// The section's index.
    pub mline: usize,
}

/// One connection's signalling.
#[derive(Debug)]
pub struct Session {
    caps: Capabilities,
    session_id: u64,
    version: u64,
    transport: Option<LocalTransport>,
    signaling: SignalingState,
    transceivers: Vec<Transceiver>,
    /// A data channel was created (or offered by the remote).
    data_wanted: bool,
    /// The data section's (mid, index), once negotiated or offered.
    data: Option<(String, usize)>,
    /// The sections of the last negotiation, by index.
    slots: Vec<Slot>,
    /// The sections of the offer being negotiated, by index.
    pending_slots: Option<Vec<Slot>>,
    /// The last offer or answer made (`setLocalDescription` checks it).
    last_created: Option<(SdpType, String)>,
    /// The sections of the last offer made.
    offer_plan: Option<Vec<Slot>>,
    current_local: Option<Description>,
    pending_local: Option<Description>,
    current_remote: Option<Description>,
    pending_remote: Option<Description>,
    local_candidates: Vec<Candidate>,
    gathering_complete: bool,
    remote_candidates: usize,
    next_mid: u32,
    /// What the last completed negotiation gave the transport.
    negotiated: Option<Negotiated>,
    /// We made the offer of the negotiation in progress (or the last one).
    offerer: bool,
    /// The RTCP CNAME of our sending streams (v3).
    cname: String,
}

fn state_error(op: &str, kind: SdpType, state: SignalingState) -> Error {
    Error::new(
        ErrorKind::InvalidState,
        format!(
            "Failed to set {op} {} sdp: Called in wrong state: {}",
            kind.as_str(),
            state.as_str()
        ),
    )
}

impl Session {
    /// A new session; `session_id` is random (`o=` line).
    pub fn new(caps: Capabilities, session_id: u64) -> Session {
        Session {
            caps,
            // The `o=` session id is a positive 63-bit number in Chrome.
            session_id: session_id & (u64::MAX >> 1),
            version: 2,
            transport: None,
            signaling: SignalingState::Stable,
            transceivers: Vec::new(),
            data_wanted: false,
            data: None,
            slots: Vec::new(),
            pending_slots: None,
            last_created: None,
            offer_plan: None,
            current_local: None,
            pending_local: None,
            current_remote: None,
            pending_remote: None,
            local_candidates: Vec::new(),
            gathering_complete: false,
            remote_candidates: 0,
            next_mid: 0,
            negotiated: None,
            offerer: false,
            cname: String::new(),
        }
    }

    /// Sets the local ICE credentials and certificate fingerprint.
    pub fn set_transport(&mut self, transport: LocalTransport) {
        self.transport = Some(transport);
    }

    /// The local transport, once known.
    pub fn transport(&self) -> Option<&LocalTransport> {
        self.transport.as_ref()
    }

    /// The signaling state.
    pub fn signaling(&self) -> SignalingState {
        self.signaling
    }

    /// The capabilities.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// `close()`.
    pub fn close(&mut self) {
        self.signaling = SignalingState::Closed;
        for t in &mut self.transceivers {
            t.stopped = true;
            t.current_direction = None;
        }
    }

    /// The transceivers.
    pub fn transceivers(&self) -> &[Transceiver] {
        &self.transceivers
    }

    /// `addTransceiver(kind, {direction})`; returns its index.
    pub fn add_transceiver(&mut self, kind: Kind, direction: Direction) -> Result<usize, Error> {
        if self.transceivers.len() >= MAX_TRANSCEIVERS {
            return Err(Error::new(ErrorKind::Operation, "Too many transceivers."));
        }
        self.transceivers.push(Transceiver {
            kind,
            mid: None,
            direction,
            current_direction: None,
            stopped: false,
            from_remote: false,
            mline: None,
            codecs: Vec::new(),
            sender: SenderIds::default(),
        });
        Ok(self.transceivers.len() - 1)
    }

    /// The sending identity of transceiver `index` (its SSRCs are kept
    /// once set; the track and streams follow `addTrack`/`setStreams`).
    pub fn set_sender(&mut self, index: usize, ids: SenderIds) {
        if let Some(t) = self.transceivers.get_mut(index) {
            let keep = t.sender.ssrc != 0;
            let (ssrc, rtx) = (t.sender.ssrc, t.sender.rtx);
            t.sender = ids;
            if keep {
                t.sender.ssrc = ssrc;
                t.sender.rtx = rtx;
            }
        }
    }

    /// The RTCP CNAME of our streams.
    pub fn set_cname(&mut self, cname: &str) {
        self.cname = cname
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(32)
            .collect();
    }

    /// The RTCP CNAME of our streams.
    pub fn cname(&self) -> &str {
        &self.cname
    }

    /// `transceiver.direction = …`.
    pub fn set_direction(&mut self, index: usize, direction: Direction) {
        if let Some(t) = self.transceivers.get_mut(index) {
            t.direction = direction;
        }
    }

    /// `transceiver.stop()`.
    pub fn stop_transceiver(&mut self, index: usize) {
        if let Some(t) = self.transceivers.get_mut(index) {
            t.stopped = true;
            t.direction = Direction::Inactive;
        }
    }

    /// The page created a data channel: offers get a data section.
    pub fn want_data(&mut self) {
        self.data_wanted = true;
    }

    /// Whether the data section was negotiated.
    pub fn data_negotiated(&self) -> bool {
        self.data.is_some() && self.negotiated.as_ref().is_some_and(|n| n.sctp.is_some())
    }

    /// Whether a new offer would differ from the current local
    /// description (`negotiationneeded`, JSEP §4.1.8).
    pub fn negotiation_needed(&self) -> bool {
        if self.signaling == SignalingState::Closed {
            return false;
        }
        if self.data_wanted && self.data.is_none() {
            return true;
        }
        let (Some(local), Some(remote)) = (&self.current_local, &self.current_remote) else {
            return self.transceivers.iter().any(|t| !t.stopped);
        };
        // WebRTC §4.7.3 "check if negotiation is needed".
        for t in &self.transceivers {
            let Some(i) = t.mline.filter(|_| t.mid.is_some()) else {
                if !t.stopped {
                    return true;
                }
                continue;
            };
            let (Some(lm), Some(rm)) = (local.sdp.media.get(i), remote.sdp.media.get(i)) else {
                return true;
            };
            if t.stopped {
                if !lm.rejected() {
                    return true;
                }
                continue;
            }
            if lm.rejected() {
                continue;
            }
            let matches = if local.kind == SdpType::Offer {
                lm.direction() == t.direction || rm.direction().reverse() == t.direction
            } else {
                lm.direction() == intersect(t.direction, rm.direction().reverse())
            };
            if !matches {
                return true;
            }
        }
        false
    }

    /// An unused mid; `counter` starts at `next_mid` for each offer (mids
    /// are committed when the offer is applied, so offers made twice name
    /// sections alike).
    fn fresh_mid(&self, counter: &mut u32, taken: &[String]) -> String {
        loop {
            let mid = counter.to_string();
            *counter += 1;
            let in_use = taken.contains(&mid)
                || self
                    .transceivers
                    .iter()
                    .any(|t| t.mid.as_deref() == Some(&mid))
                || self.data.as_ref().is_some_and(|(m, _)| *m == mid);
            if !in_use {
                return mid;
            }
        }
    }

    fn transport_or_placeholder(&self) -> LocalTransport {
        self.transport.clone().unwrap_or_else(|| LocalTransport {
            ufrag: "0000".into(),
            pwd: "000000000000000000000000".into(),
            fingerprint: Fingerprint {
                algorithm: "sha-256".into(),
                value: vec![0; 32],
            },
        })
    }

    fn session_lines(&self, version: u64, bundle: &[String]) -> Vec<Line> {
        let mut s = vec![
            Line {
                kind: 'v',
                value: "0".into(),
            },
            Line {
                kind: 'o',
                value: format!("- {} {version} IN IP4 127.0.0.1", self.session_id),
            },
            Line {
                kind: 's',
                value: "-".into(),
            },
            Line {
                kind: 't',
                value: "0 0".into(),
            },
        ];
        if !bundle.is_empty() {
            s.push(attr_line(
                "group",
                Some(&format!("BUNDLE {}", bundle.join(" "))),
            ));
        }
        s.push(attr_line("extmap-allow-mixed", None));
        s.push(attr_line("msid-semantic", Some(" WMS")));
        s
    }

    /// `createOffer()`.
    pub fn create_offer(&mut self, options: OfferOptions) -> Result<String, Error> {
        if self.signaling == SignalingState::Closed {
            return Err(Error::new(
                ErrorKind::InvalidState,
                "The RTCPeerConnection's signalingState is 'closed'.",
            ));
        }
        if !matches!(
            self.signaling,
            SignalingState::Stable | SignalingState::HaveLocalOffer
        ) {
            return Err(Error::new(
                ErrorKind::InvalidState,
                format!("Cannot create offer in state {}", self.signaling.as_str()),
            ));
        }
        self.apply_legacy_options(options);
        let slots = self.offer_slots();
        let transport = self.transport_or_placeholder();
        let mut mids: Vec<String> = Vec::new();
        let mut media = Vec::new();
        let mut counter = self.next_mid;
        for slot in &slots {
            let section = match *slot {
                Slot::Data => {
                    let mid = match &self.data {
                        Some((m, _)) => m.clone(),
                        None => self.fresh_mid(&mut counter, &mids),
                    };
                    let s = data_section(&mid, &transport, Setup::ActPass, 9);
                    mids.push(mid);
                    s
                }
                Slot::Transceiver(i) => {
                    let mid = match self.transceivers[i].mid.clone() {
                        Some(m) => m,
                        None => self.fresh_mid(&mut counter, &mids),
                    };
                    let t = &self.transceivers[i];
                    let s = if t.stopped {
                        rejected_section(t.kind.as_str(), "UDP/TLS/RTP/SAVPF", &mid)
                    } else {
                        let codecs: Vec<WriteCodec> =
                            self.caps.codecs(t.kind).map(WriteCodec::from).collect();
                        let exts: Vec<(u8, &str)> = self
                            .caps
                            .extensions(t.kind)
                            .iter()
                            .map(|e| (e.id, e.uri))
                            .collect();
                        let mut m = rtp_section(
                            t.kind,
                            &mid,
                            &transport,
                            Setup::ActPass,
                            t.direction,
                            &codecs,
                            &exts,
                            true,
                        );
                        if t.direction.sends() {
                            add_send_lines(&mut m, &t.sender, &self.cname);
                        }
                        m
                    };
                    if !t.stopped {
                        mids.push(mid.clone());
                    } else {
                        mids.push(String::new());
                    }
                    s
                }
                Slot::Rejected => rejected_section("audio", "UDP/TLS/RTP/SAVPF", ""),
            };
            media.push(section);
        }
        let bundle: Vec<String> = mids.iter().filter(|m| !m.is_empty()).cloned().collect();
        let mut sdp = Sdp {
            session: self.session_lines(self.version, &bundle),
            media,
        };
        if let Some(local) = &self.current_local
            && strip_origin(&local.sdp) != strip_origin(&sdp)
        {
            self.version += 1;
            sdp.session = self.session_lines(self.version, &bundle);
        }
        let text = sdp.to_text();
        self.last_created = Some((SdpType::Offer, text.clone()));
        self.offer_plan = Some(slots);
        Ok(text)
    }

    fn apply_legacy_options(&mut self, options: OfferOptions) {
        for (kind, want) in [
            (Kind::Audio, options.receive_audio),
            (Kind::Video, options.receive_video),
        ] {
            match want {
                Some(true) => {
                    let receiving = self
                        .transceivers
                        .iter()
                        .any(|t| t.kind == kind && !t.stopped && t.direction.receives());
                    if !receiving {
                        if let Some(t) = self
                            .transceivers
                            .iter_mut()
                            .find(|t| t.kind == kind && !t.stopped)
                        {
                            t.direction = Direction::from_flags(t.direction.sends(), true);
                        } else {
                            let _ = self.add_transceiver(kind, Direction::RecvOnly);
                        }
                    }
                }
                Some(false) => {
                    for t in self
                        .transceivers
                        .iter_mut()
                        .filter(|t| t.kind == kind && !t.stopped)
                    {
                        t.direction = Direction::from_flags(t.direction.sends(), false);
                    }
                }
                None => {}
            }
        }
    }

    /// The sections of a new offer: the negotiated ones in place, then new
    /// transceivers, then the data section.
    fn offer_slots(&self) -> Vec<Slot> {
        let mut slots = self.slots.clone();
        for (i, t) in self.transceivers.iter().enumerate() {
            if t.mline.is_none() && !t.stopped && !slots.contains(&Slot::Transceiver(i)) {
                slots.push(Slot::Transceiver(i));
            }
        }
        if self.data_wanted && !slots.contains(&Slot::Data) {
            slots.push(Slot::Data);
        }
        slots
    }

    /// `createAnswer()`.
    pub fn create_answer(&mut self) -> Result<String, Error> {
        if !matches!(
            self.signaling,
            SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer
        ) {
            return Err(Error::new(
                ErrorKind::InvalidState,
                "PeerConnection cannot create an answer in a state other than have-remote-offer or have-local-pranswer.".to_string(),
            ));
        }
        let Some(remote) = self.pending_remote.clone() else {
            return Err(Error::new(ErrorKind::InvalidState, "No remote offer."));
        };
        let transport = self.transport_or_placeholder();
        let remote_setup = remote
            .sdp
            .media
            .iter()
            .find(|m| !m.rejected())
            .and_then(|m| m.attr("setup"))
            .or_else(|| remote.sdp.session_attr("setup"))
            .and_then(Setup::parse)
            .unwrap_or(Setup::ActPass);
        let setup = match remote_setup {
            Setup::Active => Setup::Passive,
            Setup::Passive | Setup::ActPass => Setup::Active,
        };
        let remote_bundle = remote.sdp.bundle();
        let slots = self.pending_slots.clone().unwrap_or_default();
        let mut media = Vec::new();
        let mut bundle = Vec::new();
        for (i, rm) in remote.sdp.media.iter().enumerate() {
            let mid = rm.mid().unwrap_or("").to_owned();
            let section = match slots.get(i) {
                Some(Slot::Data) if !rm.rejected() => {
                    if remote_bundle.contains(&mid) {
                        bundle.push(mid.clone());
                    }
                    data_section(&mid, &transport, setup, 9)
                }
                Some(Slot::Transceiver(t)) if !rm.rejected() && !self.transceivers[*t].stopped => {
                    let tr = &self.transceivers[*t];
                    let kind = tr.kind;
                    let accepted = answer_codecs(&self.caps, kind, rm);
                    if accepted.is_empty() {
                        rejected_section(&rm.line.kind, &rm.line.proto, &mid)
                    } else {
                        if remote_bundle.contains(&mid) {
                            bundle.push(mid.clone());
                        }
                        let direction = intersect(tr.direction, rm.direction().reverse());
                        let exts: Vec<(u8, String)> = rm
                            .attrs("extmap")
                            .filter_map(|v| {
                                let (id, uri) = v.split_once(' ')?;
                                let id: u8 = id.split('/').next()?.parse().ok()?;
                                let uri = uri.split_ascii_whitespace().next()?;
                                self.caps
                                    .extensions(kind)
                                    .iter()
                                    .any(|e| e.uri == uri)
                                    .then(|| (id, uri.to_owned()))
                            })
                            .collect();
                        let exts: Vec<(u8, &str)> =
                            exts.iter().map(|(i, u)| (*i, u.as_str())).collect();
                        let mut m = rtp_section(
                            kind,
                            &mid,
                            &transport,
                            setup,
                            direction,
                            &accepted,
                            &exts,
                            rm.attr("rtcp-rsize").is_some(),
                        );
                        if direction.sends() {
                            add_send_lines(&mut m, &tr.sender, &self.cname);
                        }
                        m
                    }
                }
                _ => rejected_section(&rm.line.kind, &rm.line.proto, &mid),
            };
            media.push(section);
        }
        let mut sdp = Sdp {
            session: self.session_lines(self.version, &bundle),
            media,
        };
        if let Some(local) = &self.current_local
            && strip_origin(&local.sdp) != strip_origin(&sdp)
        {
            self.version += 1;
            sdp.session = self.session_lines(self.version, &bundle);
        }
        let text = sdp.to_text();
        self.last_created = Some((SdpType::Answer, text.clone()));
        Ok(text)
    }

    /// `setLocalDescription({type, sdp})`.
    pub fn set_local(&mut self, kind: SdpType, text: &str) -> Result<Applied, Error> {
        let state = self.signaling;
        if state == SignalingState::Closed {
            return Err(Error::new(
                ErrorKind::InvalidState,
                "The RTCPeerConnection's signalingState is 'closed'.",
            ));
        }
        if kind == SdpType::Rollback {
            return self.rollback(true);
        }
        // Chrome parses before it checks the state.
        let sdp = Sdp::parse(text)?;
        let ok_state = match kind {
            SdpType::Offer => matches!(
                state,
                SignalingState::Stable | SignalingState::HaveLocalOffer
            ),
            SdpType::Answer | SdpType::Pranswer => matches!(
                state,
                SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer
            ),
            SdpType::Rollback => true,
        };
        if !ok_state {
            return Err(state_error("local", kind, state));
        }
        // The description must be one we made (munging is limited to what
        // keeps its structure, as in Chrome).
        let created = match &self.last_created {
            Some((k, t)) if (*k == SdpType::Offer) == (kind == SdpType::Offer) => {
                Sdp::parse(t).ok()
            }
            _ => None,
        };
        let Some(created) = created else {
            return Err(Error::new(
                ErrorKind::InvalidModification,
                format!(
                    "Failed to set local {} sdp: The SDP does not match the previously generated SDP for this type",
                    kind.as_str()
                ),
            ));
        };
        if created.media.len() != sdp.media.len()
            || created
                .media
                .iter()
                .zip(&sdp.media)
                .any(|(a, b)| a.line.kind != b.line.kind || a.mid() != b.mid())
        {
            return Err(Error::new(
                ErrorKind::InvalidModification,
                format!(
                    "Failed to set local {} sdp: The SDP does not match the previously generated SDP for this type",
                    kind.as_str()
                ),
            ));
        }
        let mut applied = Applied::default();
        let first_local = self.current_local.is_none() && self.pending_local.is_none();
        match kind {
            SdpType::Offer => {
                let slots = self.offer_plan.clone().unwrap_or_default();
                if slots.len() != sdp.media.len() {
                    return Err(Error::new(
                        ErrorKind::InvalidModification,
                        "Failed to set local offer sdp: The SDP does not match the previously generated SDP for this type",
                    ));
                }
                // Assign mids and section indices.
                for (i, (slot, m)) in slots.iter().zip(&sdp.media).enumerate() {
                    let mid = m.mid().unwrap_or("").to_owned();
                    if let Ok(n) = mid.parse::<u32>() {
                        self.next_mid = self.next_mid.max(n.saturating_add(1));
                    }
                    match *slot {
                        Slot::Data => self.data = Some((mid, i)),
                        Slot::Transceiver(t) => {
                            let tr = &mut self.transceivers[t];
                            if tr.mid.is_none() && !mid.is_empty() {
                                tr.mid = Some(mid);
                            }
                            tr.mline = Some(i);
                        }
                        Slot::Rejected => {}
                    }
                }
                self.pending_slots = Some(slots);
                self.pending_local = Some(Description { kind, sdp });
                self.signaling = SignalingState::HaveLocalOffer;
                self.offerer = true;
            }
            SdpType::Pranswer => {
                self.pending_local = Some(Description { kind, sdp });
                self.signaling = SignalingState::HaveLocalPranswer;
            }
            SdpType::Answer => {
                if let Some(slots) = self.pending_slots.take() {
                    self.slots = slots;
                }
                self.apply_answer_directions(&sdp, true);
                self.current_local = Some(Description { kind, sdp });
                self.pending_local = None;
                if let Some(r) = self.pending_remote.take() {
                    self.current_remote = Some(r);
                }
                self.signaling = SignalingState::Stable;
                applied.negotiated = self.complete_negotiation()?;
                applied.completed = true;
                applied.tracks = self.receiving_transceivers();
            }
            SdpType::Rollback => {}
        }
        self.last_created = None;
        applied.start_gathering = first_local;
        // Candidates gathered so far belong in the new description.
        let gathered = std::mem::take(&mut self.local_candidates);
        for c in gathered {
            self.add_local_candidate(c);
        }
        Ok(applied)
    }

    fn rollback(&mut self, local: bool) -> Result<Applied, Error> {
        let ok = if local {
            matches!(
                self.signaling,
                SignalingState::HaveLocalOffer | SignalingState::HaveLocalPranswer
            )
        } else {
            matches!(
                self.signaling,
                SignalingState::HaveRemoteOffer | SignalingState::HaveRemotePranswer
            )
        };
        if !ok {
            return Err(Error::new(
                ErrorKind::InvalidState,
                format!(
                    "Failed to rollback: Called in wrong state: {}",
                    self.signaling.as_str()
                ),
            ));
        }
        // Undo what the offer assigned.
        if let Some(slots) = self.pending_slots.take() {
            for (i, slot) in slots.iter().enumerate() {
                match *slot {
                    Slot::Transceiver(t) if !self.slots.contains(slot) => {
                        let tr = &mut self.transceivers[t];
                        tr.mid = None;
                        tr.mline = None;
                    }
                    Slot::Data
                        if !self.slots.contains(&Slot::Data)
                            && self.data.as_ref().is_some_and(|(_, m)| *m == i) =>
                    {
                        self.data = None;
                    }
                    _ => {}
                }
            }
        }
        if !local {
            // Transceivers the remote offer created go away.
            while self
                .transceivers
                .last()
                .is_some_and(|t| t.from_remote && t.current_direction.is_none())
            {
                self.transceivers.pop();
            }
        }
        self.pending_local = None;
        self.pending_remote = None;
        self.signaling = SignalingState::Stable;
        Ok(Applied::default())
    }

    /// `setRemoteDescription({type, sdp})`.
    pub fn set_remote(&mut self, kind: SdpType, text: &str) -> Result<Applied, Error> {
        let state = self.signaling;
        if state == SignalingState::Closed {
            return Err(Error::new(
                ErrorKind::InvalidState,
                "The RTCPeerConnection's signalingState is 'closed'.",
            ));
        }
        if kind == SdpType::Rollback {
            return self.rollback(false);
        }
        let sdp = Sdp::parse(text)?;
        let ok_state = match kind {
            SdpType::Offer => matches!(
                state,
                SignalingState::Stable | SignalingState::HaveRemoteOffer
            ),
            SdpType::Answer | SdpType::Pranswer => matches!(
                state,
                SignalingState::HaveLocalOffer | SignalingState::HaveRemotePranswer
            ),
            SdpType::Rollback => true,
        };
        if !ok_state {
            return Err(state_error("remote", kind, state));
        }
        let what = format!("Failed to set remote {} sdp:", kind.as_str());
        check_remote(&sdp, &what)?;
        let mut applied = Applied::default();
        // Candidates that came in the description.
        for m in &sdp.media {
            for c in m.attrs("candidate") {
                if applied.remote_candidates.len() >= MAX_REMOTE_CANDIDATES {
                    break;
                }
                if let Ok(c) = Candidate::parse(&format!("candidate:{c}")) {
                    applied.remote_candidates.push(c);
                }
            }
            if m.attr("end-of-candidates").is_some() {
                applied.remote_candidates_done = true;
            }
        }
        self.remote_candidates = applied.remote_candidates.len();
        match kind {
            SdpType::Offer => {
                // Match the remote sections to ours.
                let mut slots = Vec::new();
                for (i, m) in sdp.media.iter().enumerate() {
                    let mid = m.mid().unwrap_or("").to_owned();
                    if m.is_data() {
                        if m.line.proto.contains("SCTP")
                            && !slots.contains(&Slot::Data)
                            && self.data.as_ref().is_none_or(|(dm, _)| *dm == mid)
                        {
                            self.data_wanted = true;
                            self.data = Some((mid, i));
                            slots.push(Slot::Data);
                        } else {
                            slots.push(Slot::Rejected);
                        }
                        continue;
                    }
                    let Some(kind) =
                        Kind::parse(&m.line.kind).filter(|_| m.line.proto.contains("RTP"))
                    else {
                        slots.push(Slot::Rejected);
                        continue;
                    };
                    // A transceiver of this mid, else an unused one of the
                    // kind (JSEP §5.10), else a new one.
                    let existing = self
                        .transceivers
                        .iter()
                        .position(|t| t.mid.as_deref() == Some(mid.as_str()))
                        .or_else(|| {
                            self.transceivers.iter().position(|t| {
                                t.kind == kind && t.mid.is_none() && !t.stopped && !t.from_remote
                            })
                        });
                    let index = match existing {
                        Some(e) => e,
                        None => {
                            if m.rejected() {
                                slots.push(Slot::Rejected);
                                continue;
                            }
                            let i = self.add_transceiver(kind, Direction::RecvOnly)?;
                            self.transceivers[i].from_remote = true;
                            applied.new_transceivers.push(i);
                            i
                        }
                    };
                    let t = &mut self.transceivers[index];
                    t.mid = Some(mid);
                    t.mline = Some(i);
                    if m.rejected() {
                        t.stopped = true;
                    }
                    slots.push(Slot::Transceiver(index));
                }
                // A remote offer that sends on a section adds its remote
                // track right away (webrtc-pc §4.4.1.6, "process the
                // addition of a remote track"): `track` fires before the
                // answer, which callers often wait for.
                applied.tracks = slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, slot)| match *slot {
                        Slot::Transceiver(t)
                            if !sdp.media[i].rejected()
                                && sdp.media[i].direction().sends()
                                && !self.transceivers[t].stopped =>
                        {
                            Some(t)
                        }
                        _ => None,
                    })
                    .collect();
                self.pending_slots = Some(slots);
                self.pending_remote = Some(Description { kind, sdp });
                self.signaling = SignalingState::HaveRemoteOffer;
                self.offerer = false;
            }
            SdpType::Pranswer => {
                self.pending_remote = Some(Description { kind, sdp });
                self.signaling = SignalingState::HaveRemotePranswer;
            }
            SdpType::Answer => {
                let offer_sections = self.pending_local.as_ref().map_or(0, |d| d.sdp.media.len());
                if sdp.media.len() != offer_sections {
                    return Err(Error::new(
                        ErrorKind::InvalidAccess,
                        format!(
                            "{what} The order of m-lines in answer doesn't match order in offer. Rejecting answer."
                        ),
                    ));
                }
                if let Some(local) = &self.pending_local {
                    for (a, o) in sdp.media.iter().zip(&local.sdp.media) {
                        if a.line.kind != o.line.kind || (a.mid().is_some() && a.mid() != o.mid()) {
                            return Err(Error::new(
                                ErrorKind::InvalidAccess,
                                format!(
                                    "{what} The order of m-lines in answer doesn't match order in offer. Rejecting answer."
                                ),
                            ));
                        }
                    }
                }
                if let Some(slots) = self.pending_slots.take() {
                    // A rejected data section is no data section.
                    for (i, slot) in slots.iter().enumerate() {
                        if *slot == Slot::Data && sdp.media[i].rejected() {
                            self.data = None;
                        }
                        if let Slot::Transceiver(t) = *slot
                            && sdp.media[i].rejected()
                        {
                            self.transceivers[t].stopped = true;
                        }
                    }
                    self.slots = slots;
                }
                self.apply_answer_directions(&sdp, false);
                self.current_remote = Some(Description { kind, sdp });
                self.pending_remote = None;
                if let Some(l) = self.pending_local.take() {
                    self.current_local = Some(l);
                }
                self.signaling = SignalingState::Stable;
                applied.negotiated = self.complete_negotiation()?;
                applied.completed = true;
                applied.tracks = self.receiving_transceivers();
            }
            SdpType::Rollback => {}
        }
        Ok(applied)
    }

    /// Records codecs and `currentDirection` from an answer (`local`: the
    /// answer is ours).
    fn apply_answer_directions(&mut self, answer: &Sdp, local: bool) {
        for (i, m) in answer.media.iter().enumerate() {
            let Some(t) = self.transceivers.iter_mut().find(|t| t.mline == Some(i)) else {
                continue;
            };
            if m.rejected() {
                t.stopped = true;
                t.current_direction = None;
                t.codecs.clear();
                continue;
            }
            let d = m.direction();
            t.current_direction = Some(if local { d } else { d.reverse() });
            t.codecs = section_codecs(t.kind, m);
        }
    }

    fn receiving_transceivers(&self) -> Vec<usize> {
        self.transceivers
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.stopped && t.current_direction.is_some_and(Direction::receives))
            .map(|(i, _)| i)
            .collect()
    }

    /// The transport parameters of the negotiation that just completed
    /// (`None` when they did not change).
    fn complete_negotiation(&mut self) -> Result<Option<Negotiated>, Error> {
        let (Some(local), Some(remote)) = (&self.current_local, &self.current_remote) else {
            return Ok(None);
        };
        let what = format!("Failed to set remote {} sdp:", remote.kind.as_str());
        // The first accepted section carries the BUNDLE transport.
        let Some((index, rm)) =
            remote.sdp.media.iter().enumerate().find(|(i, m)| {
                !m.rejected() && local.sdp.media.get(*i).is_some_and(|l| !l.rejected())
            })
        else {
            return Ok(None);
        };
        let get = |name: &str| rm.attr(name).or_else(|| remote.sdp.session_attr(name));
        let ufrag = get("ice-ufrag").unwrap_or_default().to_owned();
        let pwd = get("ice-pwd").unwrap_or_default().to_owned();
        let fingerprint = get("fingerprint")
            .and_then(Fingerprint::parse)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Operation,
                    format!("{what} Called with SDP without DTLS fingerprint."),
                )
            })?;
        let local_setup = local
            .sdp
            .media
            .get(index)
            .and_then(|m| m.attr("setup"))
            .and_then(Setup::parse)
            .unwrap_or(Setup::ActPass);
        let remote_setup = get("setup")
            .and_then(Setup::parse)
            .unwrap_or(Setup::ActPass);
        let dtls_client = match (local_setup, remote_setup) {
            (Setup::Active, _) => true,
            (Setup::Passive, _) => false,
            // Our offer said actpass: the answer decides.
            (Setup::ActPass, Setup::Passive) => true,
            (Setup::ActPass, _) => false,
        };
        let remote_ice_lite = remote.sdp.session_attr("ice-lite").is_some();
        let ice_controlling = if remote_ice_lite { true } else { self.offerer };
        let sctp = self.data.as_ref().and_then(|(_, i)| {
            let m = remote.sdp.media.get(*i)?;
            if m.rejected() {
                return None;
            }
            let port = m
                .attr("sctp-port")
                .and_then(|p| p.trim().parse().ok())
                .or_else(|| {
                    // Legacy `a=sctpmap:5000 webrtc-datachannel 1024`.
                    m.attr("sctpmap")
                        .and_then(|v| v.split_ascii_whitespace().next()?.parse().ok())
                })
                .unwrap_or(SCTP_PORT);
            let max = m
                .attr("max-message-size")
                .and_then(|p| p.trim().parse().ok())
                .unwrap_or(65_536);
            Some((port, max))
        });
        let n = Negotiated {
            remote_ufrag: ufrag,
            remote_pwd: pwd,
            remote_fingerprint: fingerprint,
            dtls_client,
            ice_controlling,
            remote_ice_lite,
            sctp,
        };
        if self.negotiated.as_ref() == Some(&n) {
            return Ok(None);
        }
        self.negotiated = Some(n.clone());
        Ok(Some(n))
    }

    /// The last negotiated transport parameters.
    pub fn negotiated(&self) -> Option<&Negotiated> {
        self.negotiated.as_ref()
    }

    /// The media sections of the last completed negotiation, for the
    /// transport's receive side: codecs, RTCP feedback and header
    /// extensions from the answer (both sides use its payload types and
    /// extension ids), the remote's announced SSRCs from its description.
    pub fn media_sections(&self) -> Vec<crate::transport::MediaSection> {
        use crate::transport::{MediaCodec, MediaKind, MediaSection};
        let (Some(local), Some(remote)) = (&self.current_local, &self.current_remote) else {
            return Vec::new();
        };
        let answer = if local.kind == SdpType::Offer {
            remote
        } else {
            local
        };
        let mut out = Vec::new();
        for t in &self.transceivers {
            let (Some(mid), Some(i), false) = (&t.mid, t.mline, t.stopped) else {
                continue;
            };
            let (Some(am), Some(rm)) = (answer.sdp.media.get(i), remote.sdp.media.get(i)) else {
                continue;
            };
            if am.rejected() || rm.rejected() || !crate::transport::is_mid(mid) {
                continue;
            }
            let helper = |name: &str| {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "rtx" | "red" | "ulpfec" | "flexfec-03"
                )
            };
            let feedback = |pt: u8| -> Vec<String> {
                am.attrs("rtcp-fb")
                    .filter_map(|v| {
                        let (p, fb) = v.split_once(' ')?;
                        (p == "*" || p.parse::<u8>().ok() == Some(pt)).then(|| fb.trim().to_owned())
                    })
                    .take(16)
                    .collect()
            };
            let mut codecs: Vec<MediaCodec> = t
                .codecs
                .iter()
                .filter(|c| {
                    let name = c.mime.split('/').nth(1).unwrap_or("");
                    !helper(name) && c.pt < 128
                })
                .map(|c| MediaCodec {
                    pt: c.pt,
                    name: c.mime.split('/').nth(1).unwrap_or("").to_owned(),
                    clock: c.clock,
                    channels: c.channels,
                    fmtp: c.fmtp.clone(),
                    rtx: None,
                    red: None,
                    feedback: feedback(c.pt),
                })
                .collect();
            for c in &t.codecs {
                let name = c.mime.split('/').nth(1).unwrap_or("").to_ascii_lowercase();
                let fmtp = c.fmtp.as_deref().unwrap_or("");
                match name.as_str() {
                    "rtx" => {
                        let apt = fmtp_param(fmtp, "apt").and_then(|a| a.parse::<u8>().ok());
                        if let Some(p) = codecs.iter_mut().find(|p| Some(p.pt) == apt) {
                            p.rtx = Some(c.pt);
                        }
                    }
                    // Audio RED (RFC 2198): `a=fmtp:63 111/111`.
                    "red" if t.kind == Kind::Audio => {
                        let primary = fmtp
                            .split('/')
                            .next()
                            .and_then(|a| a.trim().parse::<u8>().ok());
                        if let Some(p) = codecs.iter_mut().find(|p| Some(p.pt) == primary) {
                            p.red = Some(c.pt);
                        }
                    }
                    _ => {}
                }
            }
            codecs.truncate(crate::transport::MAX_SECTION_CODECS);
            let extensions: Vec<(u8, String)> = am
                .attrs("extmap")
                .filter_map(|v| {
                    let mut parts = v.split_ascii_whitespace();
                    let id = parts.next()?.split('/').next()?.parse::<u8>().ok()?;
                    let uri = parts.next()?;
                    (id >= 1 && uri.len() <= 256).then(|| (id, uri.to_owned()))
                })
                .take(crate::transport::MAX_SECTION_EXTENSIONS)
                .collect();
            // a=ssrc-group:FID <media> <rtx>, then plain a=ssrc lines.
            let mut ssrcs: Vec<(u32, Option<u32>)> = Vec::new();
            for g in rm.attrs("ssrc-group") {
                let mut p = g.split_ascii_whitespace();
                if p.next() != Some("FID") {
                    continue;
                }
                if let (Some(Ok(m)), Some(Ok(r))) =
                    (p.next().map(str::parse), p.next().map(str::parse))
                    && !ssrcs.iter().any(|(s, _)| *s == m)
                {
                    ssrcs.push((m, Some(r)));
                }
            }
            for s in rm.attrs("ssrc") {
                let Some(Ok(ssrc)) = s.split_ascii_whitespace().next().map(str::parse::<u32>)
                else {
                    continue;
                };
                if !ssrcs.iter().any(|(m, r)| *m == ssrc || *r == Some(ssrc)) {
                    ssrcs.push((ssrc, None));
                }
            }
            ssrcs.truncate(crate::transport::MAX_SECTION_SSRCS);
            let has_rtx = t
                .codecs
                .iter()
                .any(|c| c.mime.eq_ignore_ascii_case("video/rtx"));
            let send = (t.current_direction.is_some_and(Direction::sends) && t.sender.ssrc != 0)
                .then(|| crate::transport::SendSection {
                    ssrc: t.sender.ssrc,
                    rtx: (has_rtx && t.sender.rtx != 0 && t.sender.rtx != t.sender.ssrc)
                        .then_some(t.sender.rtx),
                    cname: self.cname.clone(),
                });
            out.push(MediaSection {
                mid: mid.clone(),
                kind: match t.kind {
                    Kind::Audio => MediaKind::Audio,
                    Kind::Video => MediaKind::Video,
                },
                receive: t.current_direction.is_some_and(Direction::receives),
                codecs,
                extensions,
                ssrcs,
                send,
            });
            if out.len() >= crate::transport::MAX_MEDIA_SECTIONS {
                break;
            }
        }
        out
    }

    /// `localDescription`.
    pub fn local_description(&self) -> Option<&Description> {
        self.pending_local.as_ref().or(self.current_local.as_ref())
    }

    /// `currentLocalDescription`.
    pub fn current_local(&self) -> Option<&Description> {
        self.current_local.as_ref()
    }

    /// `pendingLocalDescription`.
    pub fn pending_local(&self) -> Option<&Description> {
        self.pending_local.as_ref()
    }

    /// `remoteDescription`.
    pub fn remote_description(&self) -> Option<&Description> {
        self.pending_remote
            .as_ref()
            .or(self.current_remote.as_ref())
    }

    /// `currentRemoteDescription`.
    pub fn current_remote(&self) -> Option<&Description> {
        self.current_remote.as_ref()
    }

    /// `pendingRemoteDescription`.
    pub fn pending_remote(&self) -> Option<&Description> {
        self.pending_remote.as_ref()
    }

    /// The first section's (mid, index): where local candidates go.
    fn candidate_section(&self) -> Option<(String, usize)> {
        let local = self.local_description()?;
        local
            .sdp
            .media
            .iter()
            .enumerate()
            .find(|(_, m)| !m.rejected())
            .map(|(i, m)| (m.mid().unwrap_or("").to_owned(), i))
    }

    /// A gathered local candidate: adds it to the local description and
    /// returns `(mid, mline index)` for the `icecandidate` event (`None`
    /// before a local description).
    pub fn add_local_candidate(&mut self, candidate: Candidate) -> Option<(String, usize)> {
        if self.local_candidates.len() >= MAX_LOCAL_CANDIDATES {
            return None;
        }
        self.local_candidates.push(candidate.clone());
        let (mid, index) = self.candidate_section()?;
        for d in [self.pending_local.as_mut(), self.current_local.as_mut()]
            .into_iter()
            .flatten()
        {
            if let Some(m) = d.sdp.media.get_mut(index) {
                insert_candidate(m, &candidate);
            }
        }
        Some((mid, index))
    }

    /// Gathering finished.
    pub fn gathering_done(&mut self) {
        self.gathering_complete = true;
    }

    /// Whether gathering finished.
    pub fn gathering_complete(&self) -> bool {
        self.gathering_complete
    }

    /// `addIceCandidate()`: checks where the candidate goes and adds it to
    /// the remote description. `mid`/`mline` as in `RTCIceCandidateInit`.
    pub fn add_remote_candidate(
        &mut self,
        candidate: &Candidate,
        mid: Option<&str>,
        mline: Option<usize>,
        ufrag: Option<&str>,
    ) -> Result<CandidatePlace, Error> {
        let fail = |m: &str| {
            Error::new(
                ErrorKind::Operation,
                format!("Error processing ICE candidate: {m}"),
            )
        };
        let Some(remote) = self.remote_description() else {
            return Err(Error::new(
                ErrorKind::InvalidState,
                "The remote description was null",
            ));
        };
        let index = match (mid, mline) {
            (Some(mid), _) => remote
                .sdp
                .media
                .iter()
                .position(|m| m.mid() == Some(mid))
                .ok_or_else(|| fail("the candidate's sdpMid matches no section"))?,
            (None, Some(i)) if i < remote.sdp.media.len() => i,
            _ => return Err(fail("the candidate's sdpMLineIndex matches no section")),
        };
        let m = &remote.sdp.media[index];
        let remote_ufrag = m
            .attr("ice-ufrag")
            .or_else(|| remote.sdp.session_attr("ice-ufrag"));
        if let (Some(u), Some(r)) = (ufrag.or(candidate.ufrag.as_deref()), remote_ufrag)
            && u != r
        {
            return Err(fail("the candidate's usernameFragment does not match"));
        }
        if self.remote_candidates >= MAX_REMOTE_CANDIDATES {
            return Err(fail("too many candidates"));
        }
        let place = CandidatePlace {
            mid: m.mid().unwrap_or("").to_owned(),
            mline: index,
        };
        self.remote_candidates += 1;
        for d in [self.pending_remote.as_mut(), self.current_remote.as_mut()]
            .into_iter()
            .flatten()
        {
            if let Some(m) = d.sdp.media.get_mut(index) {
                m.push_attr(
                    "candidate",
                    Some(candidate.to_sdp().trim_start_matches("candidate:")),
                );
            }
        }
        Ok(place)
    }

    /// The remote description's `max-message-size` for the data section
    /// (`None`: no data section; 0: unlimited).
    pub fn remote_max_message_size(&self) -> Option<u32> {
        self.negotiated.as_ref()?.sctp.map(|(_, m)| m)
    }
}

/// Puts a candidate line after the section's `c=` line (Chrome's place)
/// and, for a server-reflexive or relay candidate, makes it the default
/// address of the section.
fn insert_candidate(m: &mut Media, c: &Candidate) {
    let line = attr_line(
        "candidate",
        Some(c.to_sdp().trim_start_matches("candidate:")),
    );
    if m.lines.contains(&line) {
        return;
    }
    let at = m
        .lines
        .iter()
        .rposition(|l| l.kind == 'c' || l.value.starts_with("candidate:"))
        .map_or(0, |i| i + 1);
    m.lines.insert(at, line);
    if matches!(
        c.kind,
        crate::candidate::CandidateType::ServerReflexive | crate::candidate::CandidateType::Relay
    ) && c.address.parse::<std::net::IpAddr>().is_ok()
        && m.line.port == 9
    {
        m.line.port = c.port;
        let family = if c.address.contains(':') {
            "IP6"
        } else {
            "IP4"
        };
        for l in &mut m.lines {
            if l.kind == 'c' {
                l.value = format!("IN {family} {}", c.address);
            }
        }
    }
}

fn strip_origin(sdp: &Sdp) -> Sdp {
    let mut s = sdp.clone();
    s.session.retain(|l| l.kind != 'o');
    for m in &mut s.media {
        m.lines.retain(|l| !l.value.starts_with("candidate:"));
        m.line.port = if m.line.port == 0 { 0 } else { 9 };
    }
    s
}

fn intersect(a: Direction, b: Direction) -> Direction {
    Direction::from_flags(a.sends() && b.sends(), a.receives() && b.receives())
}

/// Checks a remote description for what every section needs.
fn check_remote(sdp: &Sdp, what: &str) -> Result<(), Error> {
    let session_ufrag = sdp.session_attr("ice-ufrag");
    let session_fp = sdp.session_attr("fingerprint");
    for m in &sdp.media {
        if m.rejected() {
            continue;
        }
        if m.mid().is_none() {
            return Err(Error::new(
                ErrorKind::InvalidAccess,
                format!("{what} A BUNDLE group contains a MID='' matching no m= section."),
            ));
        }
        if m.attr("ice-ufrag").or(session_ufrag).is_none()
            || m.attr("ice-pwd").or(sdp.session_attr("ice-pwd")).is_none()
        {
            return Err(Error::new(
                ErrorKind::InvalidAccess,
                format!(
                    "{what} Failed to apply the description for m= section with mid='{}': Local fingerprint does not match identity. Expected: ICE ufrag and pwd.",
                    m.mid().unwrap_or("")
                ),
            ));
        }
        let fp = m.attr("fingerprint").or(session_fp);
        if fp.and_then(Fingerprint::parse).is_none() {
            return Err(Error::new(
                ErrorKind::InvalidAccess,
                format!("{what} Called with SDP without DTLS fingerprint."),
            ));
        }
        if !m.line.proto.contains("DTLS") && !m.line.proto.contains("TLS") {
            // Plain RTP/AVP (no DTLS-SRTP) is refused by browsers.
            return Err(Error::new(
                ErrorKind::InvalidAccess,
                format!(
                    "{what} Failed to apply the description for m= section with mid='{}': SDES not supported.",
                    m.mid().unwrap_or("")
                ),
            ));
        }
        let u = m.attr("ice-ufrag").or(session_ufrag).unwrap_or("");
        let p = m
            .attr("ice-pwd")
            .or(sdp.session_attr("ice-pwd"))
            .unwrap_or("");
        // RFC 8839: ufrag 4–256 chars, pwd 22–256.
        if !(4..=256).contains(&u.len()) || !(22..=256).contains(&p.len()) {
            return Err(Error::new(
                ErrorKind::InvalidAccess,
                format!(
                    "{what} Failed to apply the description for m= section with mid='{}': Invalid ICE credentials.",
                    m.mid().unwrap_or("")
                ),
            ));
        }
    }
    Ok(())
}

fn data_section(mid: &str, t: &LocalTransport, setup: Setup, port: u16) -> Media {
    let mut m = Media {
        line: MediaLine {
            kind: "application".into(),
            port,
            proto: "UDP/DTLS/SCTP".into(),
            formats: vec!["webrtc-datachannel".into()],
        },
        lines: vec![Line {
            kind: 'c',
            value: "IN IP4 0.0.0.0".into(),
        }],
    };
    push_transport(&mut m, t, setup);
    m.push_attr("mid", Some(mid));
    m.push_attr("sctp-port", Some(&SCTP_PORT.to_string()));
    m.push_attr("max-message-size", Some(&MAX_MESSAGE_SIZE.to_string()));
    m
}

fn push_transport(m: &mut Media, t: &LocalTransport, setup: Setup) {
    m.push_attr("ice-ufrag", Some(&t.ufrag));
    m.push_attr("ice-pwd", Some(&t.pwd));
    m.push_attr("ice-options", Some("trickle"));
    m.push_attr("fingerprint", Some(&t.fingerprint.to_attr()));
    m.push_attr("setup", Some(setup.as_str()));
}

fn rejected_section(kind: &str, proto: &str, mid: &str) -> Media {
    let format = if kind == "application" {
        "webrtc-datachannel"
    } else {
        "0"
    };
    let mut m = Media {
        line: MediaLine {
            kind: kind.to_owned(),
            port: 0,
            proto: proto.to_owned(),
            formats: vec![format.into()],
        },
        lines: vec![Line {
            kind: 'c',
            value: "IN IP4 0.0.0.0".into(),
        }],
    };
    if !mid.is_empty() {
        m.push_attr("mid", Some(mid));
    }
    if kind != "application" {
        m.push_attr("inactive", None);
    }
    m
}

#[allow(clippy::too_many_arguments)]
fn rtp_section(
    kind: Kind,
    mid: &str,
    t: &LocalTransport,
    setup: Setup,
    direction: Direction,
    codecs: &[WriteCodec],
    exts: &[(u8, &str)],
    rsize: bool,
) -> Media {
    let mut m = Media {
        line: MediaLine {
            kind: kind.as_str().into(),
            port: 9,
            proto: "UDP/TLS/RTP/SAVPF".into(),
            formats: codecs.iter().map(|c| c.pt.to_string()).collect(),
        },
        lines: vec![Line {
            kind: 'c',
            value: "IN IP4 0.0.0.0".into(),
        }],
    };
    m.push_attr("rtcp", Some("9 IN IP4 0.0.0.0"));
    push_transport(&mut m, t, setup);
    m.push_attr("mid", Some(mid));
    for (id, uri) in exts {
        m.push_attr("extmap", Some(&format!("{id} {uri}")));
    }
    m.push_attr(direction.as_str(), None);
    m.push_attr("rtcp-mux", None);
    if rsize {
        m.push_attr("rtcp-rsize", None);
    }
    m.push_attr("rtcp-xr", Some("rcvr-rtt=all"));
    for c in codecs {
        let mut map = format!("{} {}/{}", c.pt, c.name, c.clock);
        if let Some(ch) = c.channels {
            map.push_str(&format!("/{ch}"));
        }
        m.push_attr("rtpmap", Some(&map));
        for fb in c.feedback {
            m.push_attr("rtcp-fb", Some(&format!("{} {fb}", c.pt)));
        }
        if let Some(f) = &c.fmtp {
            m.push_attr("fmtp", Some(&format!("{} {f}", c.pt)));
        }
    }
    m
}

/// Chrome's lines for a sending section: `a=msid` after the direction,
/// then `a=ssrc-group:FID` (when the section has RTX) and the `a=ssrc`
/// lines at the end.
fn add_send_lines(m: &mut Media, sender: &SenderIds, cname: &str) {
    if sender.ssrc == 0 || sender.track.is_empty() {
        return;
    }
    let streams: Vec<&str> = if sender.streams.is_empty() {
        vec!["-"]
    } else {
        sender.streams.iter().map(String::as_str).collect()
    };
    let at = m
        .lines
        .iter()
        .position(|l| l.kind == 'a' && matches!(l.value.as_str(), "sendrecv" | "sendonly"))
        .map_or(m.lines.len(), |i| i + 1);
    for (k, s) in streams.iter().enumerate() {
        m.lines.insert(
            at + k,
            attr_line("msid", Some(&format!("{s} {}", sender.track))),
        );
    }
    let rtx = m.attrs("rtpmap").any(|v| {
        v.split_ascii_whitespace()
            .nth(1)
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("rtx/"))
    }) && sender.rtx != 0
        && sender.rtx != sender.ssrc;
    let mut ssrcs = vec![sender.ssrc];
    if rtx {
        m.push_attr(
            "ssrc-group",
            Some(&format!("FID {} {}", sender.ssrc, sender.rtx)),
        );
        ssrcs.push(sender.rtx);
    }
    for ssrc in ssrcs {
        m.push_attr("ssrc", Some(&format!("{ssrc} cname:{cname}")));
        for s in &streams {
            m.push_attr("ssrc", Some(&format!("{ssrc} msid:{s} {}", sender.track)));
        }
    }
}

/// A section's codecs as (pt, name, clock, channels, fmtp).
/// (pt, name, clock, channels, fmtp).
type RemoteCodec = (u8, String, u32, Option<u8>, Option<String>);

fn remote_codecs(m: &Media) -> Vec<RemoteCodec> {
    let mut out = Vec::new();
    for f in &m.line.formats {
        let Ok(pt) = f.parse::<u8>() else { continue };
        let map = m
            .attrs("rtpmap")
            .find_map(|v| v.strip_prefix(&format!("{pt} ")).map(str::to_owned));
        let (name, clock, channels) = match map {
            Some(map) => {
                let mut p = map.trim().split('/');
                let name = p.next().unwrap_or("").to_owned();
                let clock = p.next().and_then(|c| c.parse().ok()).unwrap_or(0);
                let channels = p.next().and_then(|c| c.parse().ok());
                (name, clock, channels)
            }
            // Static payload types (RFC 3551).
            None => match pt {
                0 => ("PCMU".into(), 8000, None),
                8 => ("PCMA".into(), 8000, None),
                9 => ("G722".into(), 8000, None),
                13 => ("CN".into(), 8000, None),
                _ => continue,
            },
        };
        let fmtp = m.attrs("fmtp").find_map(|v| {
            v.strip_prefix(&format!("{pt} "))
                .map(|s| s.trim().to_owned())
        });
        out.push((pt, name, clock, channels, fmtp));
    }
    out
}

fn fmtp_param<'a>(fmtp: &'a str, name: &str) -> Option<&'a str> {
    fmtp.split(';').find_map(|p| {
        let (n, v) = p.trim().split_once('=')?;
        (n.trim().eq_ignore_ascii_case(name)).then_some(v.trim())
    })
}

/// Whether a remote codec is one of ours (`ours`).
fn same_codec(ours: &Codec, name: &str, clock: u32, fmtp: Option<&str>) -> bool {
    if !ours.name.eq_ignore_ascii_case(name) || ours.clock != clock {
        return false;
    }
    let ofmtp = ours.fmtp.unwrap_or("");
    let rfmtp = fmtp.unwrap_or("");
    match ours.name {
        "VP9" => {
            fmtp_param(ofmtp, "profile-id").unwrap_or("0")
                == fmtp_param(rfmtp, "profile-id").unwrap_or("0")
        }
        "AV1" => {
            fmtp_param(ofmtp, "profile").unwrap_or("0")
                == fmtp_param(rfmtp, "profile").unwrap_or("0")
        }
        "H264" => {
            let pm = |f: &str| {
                fmtp_param(f, "packetization-mode")
                    .unwrap_or("0")
                    .to_owned()
            };
            let profile = |f: &str| {
                fmtp_param(f, "profile-level-id")
                    .map(|p| p.get(..4).unwrap_or(p).to_ascii_lowercase())
                    .unwrap_or_else(|| "4200".into())
            };
            pm(ofmtp) == pm(rfmtp) && profile(ofmtp) == profile(rfmtp)
        }
        _ => true,
    }
}

/// A codec to write into a section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteCodec {
    pt: u8,
    name: &'static str,
    clock: u32,
    channels: Option<u8>,
    fmtp: Option<String>,
    feedback: &'static [&'static str],
}

impl From<&Codec> for WriteCodec {
    fn from(c: &Codec) -> WriteCodec {
        WriteCodec {
            pt: c.pt,
            name: c.name,
            clock: c.clock,
            channels: c.channels,
            fmtp: c.fmtp.map(str::to_owned),
            feedback: c.feedback,
        }
    }
}

/// The codecs of an answer to section `m`: ours that the remote offered,
/// with the remote's payload types, in the remote's order; `rtx`, `red`
/// and `ulpfec` only when a codec they protect is in.
fn answer_codecs(caps: &Capabilities, kind: Kind, m: &Media) -> Vec<WriteCodec> {
    let remote = remote_codecs(m);
    let helper = |name: &str| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "rtx" | "red" | "ulpfec" | "flexfec-03"
        )
    };
    let mut primary: Vec<(u8, &'static Codec)> = Vec::new();
    for (pt, name, clock, _, fmtp) in &remote {
        if helper(name) || primary.iter().any(|(p, _)| p == pt) {
            continue;
        }
        if let Some(ours) = caps
            .codecs(kind)
            .find(|c| same_codec(c, name, *clock, fmtp.as_deref()))
        {
            primary.push((*pt, ours));
        }
    }
    if primary.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (pt, name, clock, _, fmtp) in &remote {
        if let Some((_, ours)) = primary.iter().find(|(p, _)| p == pt) {
            out.push(WriteCodec {
                pt: *pt,
                ..WriteCodec::from(*ours)
            });
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let Some(ours) = caps
            .codecs(kind)
            .find(|c| c.name.eq_ignore_ascii_case(name) && c.clock == *clock)
        else {
            continue;
        };
        match lower.as_str() {
            "rtx" => {
                let apt = fmtp
                    .as_deref()
                    .and_then(|f| fmtp_param(f, "apt"))
                    .and_then(|a| a.parse::<u8>().ok());
                if let Some(apt) = apt.filter(|a| primary.iter().any(|(p, _)| p == a)) {
                    out.push(WriteCodec {
                        pt: *pt,
                        fmtp: Some(format!("apt={apt}")),
                        ..WriteCodec::from(ours)
                    });
                }
            }
            // Audio RED names the remote's payload types.
            "red" if kind == Kind::Audio => out.push(WriteCodec {
                pt: *pt,
                fmtp: fmtp.clone(),
                ..WriteCodec::from(ours)
            }),
            "red" | "ulpfec" => out.push(WriteCodec {
                pt: *pt,
                ..WriteCodec::from(ours)
            }),
            _ => {}
        }
    }
    out
}

/// The codecs a negotiated section lists (`getParameters().codecs`).
fn section_codecs(kind: Kind, m: &Media) -> Vec<NegotiatedCodec> {
    remote_codecs(m)
        .into_iter()
        .map(|(pt, name, clock, channels, fmtp)| NegotiatedCodec {
            pt,
            mime: format!("{}/{}", kind.as_str(), name),
            clock,
            channels,
            fmtp,
        })
        .collect()
}

/// `getCapabilities(kind).codecs` entries: (mimeType, clockRate, channels,
/// sdpFmtpLine).
pub fn capability_entries(
    caps: &Capabilities,
    kind: Kind,
    sender: bool,
) -> Vec<(String, u32, Option<u8>, Option<&'static str>)> {
    caps.capability_codecs(kind, sender)
        .into_iter()
        .map(|c| {
            let channels = match kind {
                Kind::Audio => Some(c.channels.unwrap_or(1)),
                Kind::Video => None,
            };
            (mime_type(kind, c), c.clock, channels, c.fmtp)
        })
        .collect()
}

#[cfg(test)]
mod tests;
