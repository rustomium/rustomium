//! WebRTC (`docs/design-webrtc.md`) — the native half for window realms.
//!
//! `RTCPeerConnection`, `RTCDataChannel` and the other interfaces are
//! written in JavaScript ([`WEBRTC_PRELUDE`], loaded on first use). The
//! signalling of each connection — SDP, JSEP, transceivers, candidates in
//! descriptions — is a [`rustomium_webrtc::Session`] here; the transport
//! (ICE, DTLS, SCTP on UDP sockets) is the embedder's
//! ([`crate::ViewHost::rtc_open`]; in the browser the network service runs
//! it). Commands go to the embedder's [`RtcPort`]; its events come back on
//! any thread through an [`RtcSink`] into the agent's inbox
//! ([`crate::workers::agent::AgentMessage::Rtc`]) and become tasks of the
//! page's event loop, after the session has seen them (local candidates go
//! into the local description first).
//!
//! Without an embedder transport (tests, embedders without a network
//! service) a connection still negotiates: it gets local credentials and a
//! fingerprint of its own and simply never connects.

use std::collections::HashMap;
use std::sync::Arc;

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_webrtc::transport::{
    CandidateKind, ChannelOptions, IceServer, LocalCandidate, PeerConfig, RemoteCandidate,
    RemoteParams, RtcCommand, RtcEvent,
};
use rustomium_webrtc::{
    Candidate, CandidateType, Capabilities, Direction, Fingerprint, Kind, LocalTransport,
    OfferOptions, SdpType, Session,
};
use serde_json::{Value as Json, json};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const WEBRTC_PRELUDE: &str = include_str!("webrtc.js");

/// The globals the prelude defines.
pub const GLOBALS: &[&str] = &[
    "RTCPeerConnection",
    "webkitRTCPeerConnection",
    "RTCSessionDescription",
    "RTCIceCandidate",
    "RTCDataChannel",
    "RTCDataChannelEvent",
    "RTCPeerConnectionIceEvent",
    "RTCPeerConnectionIceErrorEvent",
    "RTCTrackEvent",
    "RTCError",
    "RTCErrorEvent",
    "RTCRtpSender",
    "RTCRtpReceiver",
    "RTCRtpTransceiver",
    "RTCDtlsTransport",
    "RTCIceTransport",
    "RTCSctpTransport",
    "RTCCertificate",
    "RTCStatsReport",
    "RTCDTMFSender",
    "MediaStream",
    "webkitMediaStream",
    "MediaStreamTrack",
    "MediaStreamTrackEvent",
    "MediaDevices",
    "MediaDeviceInfo",
    "InputDeviceInfo",
    "OverconstrainedError",
    "CaptureController",
    "MediaStreamTrackProcessor",
];

/// What the embedder's transport is told (on the page's thread).
pub trait RtcPort: std::fmt::Debug {
    /// Sends a command. Dropping the port closes the connection (or
    /// forgets the certificate).
    fn send(&self, command: RtcCommand);
    /// The embedder's id of this connection (certificates are named by it).
    fn id(&self) -> Option<rustomium_webrtc::transport::RtcId> {
        None
    }
}

/// Receives a connection's transport events (on any thread).
pub type RtcSink = Arc<dyn Fn(RtcEvent) + Send + Sync>;

#[derive(Debug)]
struct Entry {
    port: Option<Box<dyn RtcPort>>,
    realm: RealmId,
    /// `None` for a certificate slot.
    session: Option<Session>,
    /// Waiting for the transport's credentials (`Created`).
    pending: bool,
    ufrag: String,
    /// The receiving sections' tokens (for the media process).
    receivers: HashMap<String, rustomium_webrtc::transport::TrackToken>,
    /// The receiving sections' latest sources (`getSynchronizationSources`).
    sources: HashMap<String, Vec<rustomium_webrtc::transport::SourceInfo>>,
    /// The sending sections' tokens (for the media process's senders).
    senders: HashMap<String, rustomium_webrtc::transport::TrackToken>,
    /// Senders started in the media process (their keys).
    started: std::collections::HashSet<u64>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        stop_senders(self);
    }
}

/// Stops the media process's senders of a connection.
fn stop_senders(e: &mut Entry) {
    if e.started.is_empty() {
        return;
    }
    let keys: Vec<u64> = e.started.drain().collect();
    MEDIA_OUT.with(|m| {
        if let Some(host) = m.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
            for sender in keys {
                host.media_send(rustomium_media::protocol::RendererToMedia::StopSend { sender });
            }
        }
    });
}

thread_local! {
    /// The view host, for stopping senders when a connection is dropped.
    static MEDIA_OUT: std::cell::RefCell<Option<std::rc::Weak<dyn crate::view::ViewHost>>> =
        const { std::cell::RefCell::new(None) };
}

/// A random SSRC (never 0).
fn random_ssrc() -> u32 {
    (random_u64() as u32).max(1)
}

/// A Chrome-shaped RTCP CNAME (16 characters).
fn random_cname() -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut b = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    b.iter()
        .map(|x| CHARS[usize::from(*x) % CHARS.len()] as char)
        .collect()
}

/// The token of receiving section `mid` of peer connection `peer` (the
/// bindings' id), for a media element playing its track.
pub(crate) fn receiver_token(
    env: &crate::Env,
    peer: u64,
    mid: &str,
) -> Option<rustomium_webrtc::transport::TrackToken> {
    env.webrtc
        .borrow()
        .map
        .get(&peer)?
        .receivers
        .get(mid)
        .copied()
}

/// The peer connections and certificates of one runtime.
#[derive(Debug, Default)]
pub struct Peers {
    map: HashMap<u64, Entry>,
}

impl Peers {
    /// Whether there are none.
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Ids are unique in the process (events go through shared inboxes).
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    u64::from_le_bytes(b)
}

fn arg_string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn id_of(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n as u64
    } else {
        0
    })
}

fn json_arg(vm: &mut Vm, v: &Value) -> JsResult<Json> {
    if v.is_nullish() {
        return Ok(Json::Null);
    }
    let s = arg_string(vm, v)?;
    Ok(serde_json::from_str(&s).unwrap_or(Json::Null))
}

fn ret(v: Json) -> Value {
    Value::str(&v.to_string())
}

fn err_json(e: &rustomium_webrtc::Error) -> Json {
    json!({ "error": { "name": e.kind.name(), "message": e.message } })
}

/// The realm's origin (`None`: opaque).
fn realm_origin(vm: &Vm) -> Option<String> {
    let origin = crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_default();
    (origin.starts_with("http://") || origin.starts_with("https://")).then_some(origin)
}

fn sink_for(vm: &Vm, id: u64) -> Option<RtcSink> {
    let agent = crate::workers::agent(vm)?;
    let inbox = agent.inbox.clone();
    Some(Arc::new(move |event| {
        inbox.push(crate::workers::agent::AgentMessage::Rtc { peer: id, event });
    }))
}

fn capabilities() -> Capabilities {
    Capabilities {
        h264: rustomium_media::caps::os_codecs().h264,
    }
}

/// A transport of our own (no embedder): random credentials and a
/// fingerprint that matches no certificate.
fn offline_transport() -> LocalTransport {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b = [0u8; 60];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    let s: String = b[..28]
        .iter()
        .map(|x| CHARS[usize::from(*x) % 64] as char)
        .collect();
    LocalTransport {
        ufrag: s[..4].to_owned(),
        pwd: s[4..].to_owned(),
        fingerprint: Fingerprint {
            algorithm: "sha-256".into(),
            value: b[28..60].to_vec(),
        },
    }
}

fn with_entry<T>(vm: &Vm, id: u64, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
    let env = env(vm);
    let mut peers = env.webrtc.borrow_mut();
    peers.map.get_mut(&id).map(f)
}

fn send_cmd(entry: &Entry, c: RtcCommand) {
    if let Some(p) = &entry.port {
        p.send(c);
    }
}

/// `N.create(configJSON)`: a new connection; returns its id. Its
/// credentials arrive as a `created` event.
fn n_create(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let config = json_arg(vm, &c.arg(0))?;
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut servers = Vec::new();
    if let Some(list) = config.get("iceServers").and_then(Json::as_array) {
        for s in list {
            let username = s.get("username").and_then(Json::as_str).unwrap_or("");
            let credential = s.get("credential").and_then(Json::as_str).unwrap_or("");
            for u in s.get("urls").and_then(Json::as_array).into_iter().flatten() {
                if let Some(url) = u.as_str() {
                    servers.push(IceServer {
                        url: url.to_owned(),
                        username: username.to_owned(),
                        credential: credential.to_owned(),
                    });
                }
            }
        }
    }
    servers.truncate(rustomium_webrtc::transport::MAX_ICE_URLS);
    let certificate = config
        .get("certificate")
        .and_then(Json::as_u64)
        .map(rustomium_webrtc::transport::RtcId);
    let peer = PeerConfig {
        ice_servers: servers,
        relay_only: config.get("iceTransportPolicy").and_then(Json::as_str) == Some("relay"),
        certificate: None,
        origin: realm_origin(vm),
    };
    let sink = sink_for(vm, id);
    let port = match (&sink, crate::view::host_of(vm)) {
        (Some(sink), Some(host)) => host.rtc_open(false, sink.clone()).ok(),
        _ => None,
    };
    // A certificate is named by its port's id in the embedder: the
    // bindings keep their own ids and pass the embedder's.
    let cert_port = certificate.and_then(|c| {
        let env = env(vm);
        let peers = env.webrtc.borrow();
        peers.map.get(&c.0).map(|_| c)
    });
    let mut session = Session::new(capabilities(), random_u64());
    session.set_cname(&random_cname());
    let pending = port.is_some();
    if let Some(p) = &port {
        p.send(RtcCommand::Create(Box::new(PeerConfig {
            certificate: cert_port.and_then(|c| embedder_cert(vm, c.0)),
            ..peer
        })));
    } else {
        session.set_transport(offline_transport());
    }
    let ufrag = session
        .transport()
        .map(|t| t.ufrag.clone())
        .unwrap_or_default();
    env(vm).webrtc.borrow_mut().map.insert(
        id,
        Entry {
            port,
            realm: vm.realm,
            session: Some(session),
            pending,
            ufrag,
            receivers: HashMap::new(),
            sources: HashMap::new(),
            senders: HashMap::new(),
            started: std::collections::HashSet::new(),
        },
    );
    Ok(Value::Number(id as f64))
}

/// Certificates: the embedder's id of a certificate slot (its port knows).
fn embedder_cert(vm: &Vm, id: u64) -> Option<rustomium_webrtc::transport::RtcId> {
    let env = env(vm);
    let peers = env.webrtc.borrow();
    let e = peers.map.get(&id)?;
    e.port.as_ref()?;
    CERT_IDS.with(|m| m.borrow().get(&id).copied())
}

thread_local! {
    /// Bindings certificate id → embedder id (from the port).
    static CERT_IDS: std::cell::RefCell<HashMap<u64, rustomium_webrtc::transport::RtcId>> =
        std::cell::RefCell::new(HashMap::new());
}

/// `N.certificate(days)`: generates a certificate; returns its id (a
/// `certificate` event follows).
fn n_certificate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let days = vm.to_number(&c.arg(0))?;
    let days = if days.is_finite() {
        days.clamp(1.0, 365.0) as u16
    } else {
        30
    };
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let sink = sink_for(vm, id);
    let port = match (&sink, crate::view::host_of(vm)) {
        (Some(sink), Some(host)) => host.rtc_open(true, sink.clone()).ok(),
        _ => None,
    };
    match &port {
        Some(p) => {
            if let Some(eid) = p.id() {
                CERT_IDS.with(|m| m.borrow_mut().insert(id, eid));
            }
            p.send(RtcCommand::GenerateCertificate { days });
        }
        None => {
            if let Some(sink) = &sink {
                let t = offline_transport();
                sink(RtcEvent::Certificate {
                    fingerprint: Some(t.fingerprint.value),
                    expires_ms: 0,
                });
            }
        }
    }
    env(vm).webrtc.borrow_mut().map.insert(
        id,
        Entry {
            port,
            realm: vm.realm,
            session: None,
            pending: false,
            ufrag: String::new(),
            receivers: HashMap::new(),
            sources: HashMap::new(),
            senders: HashMap::new(),
            started: std::collections::HashSet::new(),
        },
    );
    Ok(Value::Number(id as f64))
}

fn offer_options(v: &Json) -> OfferOptions {
    let flag = |name: &str| match v.get(name) {
        Some(Json::Bool(b)) => Some(*b),
        Some(Json::Number(n)) => Some(n.as_f64().unwrap_or(0.0) > 0.0),
        _ => None,
    };
    OfferOptions {
        ice_restart: flag("iceRestart").unwrap_or(false),
        receive_audio: flag("offerToReceiveAudio"),
        receive_video: flag("offerToReceiveVideo"),
    }
}

/// `N.offer(id, optionsJSON)` → `{sdp}` or `{error}`.
fn n_offer(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let opts = offer_options(&json_arg(vm, &c.arg(1))?);
    let r = with_entry(vm, id, |e| e.session.as_mut().map(|s| s.create_offer(opts)));
    Ok(ret(match r.flatten() {
        Some(Ok(sdp)) => json!({ "sdp": sdp }),
        Some(Err(e)) => err_json(&e),
        None => Json::Null,
    }))
}

/// `N.answer(id)` → `{sdp}` or `{error}`.
fn n_answer(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let r = with_entry(vm, id, |e| e.session.as_mut().map(Session::create_answer));
    Ok(ret(match r.flatten() {
        Some(Ok(sdp)) => json!({ "sdp": sdp }),
        Some(Err(e)) => err_json(&e),
        None => Json::Null,
    }))
}

fn transport_kind(c: CandidateType) -> CandidateKind {
    match c {
        CandidateType::Host => CandidateKind::Host,
        CandidateType::ServerReflexive => CandidateKind::ServerReflexive,
        CandidateType::PeerReflexive => CandidateKind::PeerReflexive,
        CandidateType::Relay => CandidateKind::Relay,
    }
}

fn remote_candidate(c: &Candidate) -> RemoteCandidate {
    RemoteCandidate {
        address: c.address.trim_matches(['[', ']']).to_owned(),
        port: c.port,
        tcp: c.protocol == rustomium_webrtc::candidate::Protocol::Tcp,
        kind: transport_kind(c.kind),
        priority: c.priority,
        component: c.component,
    }
}

/// Applies what a description did: transport commands, and the JSON the
/// page's side needs.
fn applied_json(entry: &Entry, a: &rustomium_webrtc::Applied) -> Json {
    if a.start_gathering {
        send_cmd(entry, RtcCommand::Gather);
    }
    if let Some(n) = &a.negotiated {
        send_cmd(
            entry,
            RtcCommand::SetRemote(Box::new(RemoteParams {
                ufrag: n.remote_ufrag.clone(),
                pwd: n.remote_pwd.clone(),
                fingerprint_algorithm: n.remote_fingerprint.algorithm.clone(),
                fingerprint: n.remote_fingerprint.value.clone(),
                dtls_client: n.dtls_client,
                ice_controlling: n.ice_controlling,
                ice_lite: n.remote_ice_lite,
                sctp_port: n.sctp.map(|(p, _)| p),
                max_message_size: n.sctp.map_or(65_536, |(_, m)| m),
            })),
        );
    }
    for c in &a.remote_candidates {
        send_cmd(
            entry,
            RtcCommand::AddCandidate(Box::new(remote_candidate(c))),
        );
    }
    if a.completed
        && let Some(s) = &entry.session
    {
        send_cmd(entry, RtcCommand::SetMedia(s.media_sections()));
    }
    json!({
        "newTransceivers": a.new_transceivers,
        "tracks": a.tracks,
        "negotiated": a.negotiated.is_some(),
        "offline": entry.port.is_none(),
    })
}

fn set_description(vm: &mut Vm, c: &CallCtx<'_>, local: bool) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let kind = arg_string(vm, &c.arg(1))?;
    let sdp = arg_string(vm, &c.arg(2))?;
    let Some(kind) = SdpType::parse(&kind) else {
        return Ok(ret(
            json!({ "error": { "name": "TypeError", "message": format!("The provided value '{kind}' is not a valid enum value of type RTCSdpType.") } }),
        ));
    };
    let r = with_entry(vm, id, |e| {
        let s = e.session.as_mut()?;
        let r = if local {
            s.set_local(kind, &sdp)
        } else {
            s.set_remote(kind, &sdp)
        };
        Some(match r {
            Ok(a) => applied_json(e, &a),
            Err(err) => err_json(&err),
        })
    });
    Ok(ret(r.flatten().unwrap_or(Json::Null)))
}

/// `N.setLocal(id, type, sdp)` → `{…}` or `{error}`.
fn n_set_local(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    set_description(vm, c, true)
}

/// `N.setRemote(id, type, sdp)` → `{…}` or `{error}`.
fn n_set_remote(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    set_description(vm, c, false)
}

fn desc_json(d: Option<&rustomium_webrtc::jsep::Description>) -> Json {
    match d {
        Some(d) => json!({ "type": d.kind.as_str(), "sdp": d.text() }),
        None => Json::Null,
    }
}

/// `N.state(id)` → descriptions, signaling state, transceivers, SCTP.
fn n_state(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let r = with_entry(vm, id, |e| {
        let s = e.session.as_ref()?;
        let transceivers: Vec<Json> = s
            .transceivers()
            .iter()
            .map(|t| {
                json!({
                    "kind": t.kind.as_str(),
                    "mid": t.mid,
                    "streams": remote_streams(s, t.mline),
                    "extensions": negotiated_extensions(s, t.mline),
                    "rsize": answer_section(s, t.mline).is_some_and(|m| m.attr("rtcp-rsize").is_some()),
                    "direction": t.direction.as_str(),
                    "currentDirection": t.current_direction.map(Direction::as_str),
                    "stopped": t.stopped,
                    "codecs": t.codecs.iter().map(|c| json!({
                        "payloadType": c.pt, "mimeType": c.mime, "clockRate": c.clock,
                        "channels": c.channels, "sdpFmtpLine": c.fmtp,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        let trickle = s.remote_description().map(|d| {
            d.sdp.media.iter().any(|m| {
                m.attr("ice-options")
                    .is_some_and(|o| o.split_ascii_whitespace().any(|x| x == "trickle"))
            }) || d
                .sdp
                .session_attr("ice-options")
                .is_some_and(|o| o.contains("trickle"))
        });
        Some(json!({
            "signaling": s.signaling().as_str(),
            "local": desc_json(s.local_description()),
            "currentLocal": desc_json(s.current_local()),
            "pendingLocal": desc_json(s.pending_local()),
            "remote": desc_json(s.remote_description()),
            "currentRemote": desc_json(s.current_remote()),
            "pendingRemote": desc_json(s.pending_remote()),
            "transceivers": transceivers,
            "sctp": s.remote_max_message_size().map(|m| {
                // What the transport sends (see MAX_SEND_MESSAGE).
                let cap = rustomium_webrtc::transport::MAX_SEND_MESSAGE as u32;
                if m == 0 { cap } else { m.min(cap) }
            }),
            "negotiationNeeded": s.negotiation_needed(),
            "cname": s.cname(),
            "canTrickle": trickle,
            "ready": !e.pending,
        }))
    });
    Ok(ret(r.flatten().unwrap_or(Json::Null)))
}

/// The remote streams of section `mline` (`a=msid:<stream> <track>`, or
/// the legacy `a=ssrc:<n> msid:`): `-` names none; a section without any
/// msid gets Chrome's `default` stream.
fn remote_streams(s: &Session, mline: Option<usize>) -> Vec<String> {
    let Some(m) = mline.and_then(|i| s.remote_description()?.sdp.media.get(i)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    let mut any = false;
    let legacy = m.attrs("ssrc").filter_map(|v| {
        let (_, rest) = v.split_once(' ')?;
        rest.strip_prefix("msid:")
    });
    for v in m.attrs("msid").chain(legacy) {
        any = true;
        let id = v.split_ascii_whitespace().next().unwrap_or("-");
        if id != "-" && id.len() <= 256 && !out.iter().any(|x| x == id) && out.len() < 16 {
            out.push(id.to_owned());
        }
    }
    if !any {
        out.push("default".into());
    }
    out
}

/// Section `mline` of the answer of the last completed negotiation.
fn answer_section(s: &Session, mline: Option<usize>) -> Option<&rustomium_webrtc::sdp::Media> {
    let (local, remote) = (s.current_local()?, s.current_remote()?);
    let answer = if local.kind == SdpType::Offer {
        remote
    } else {
        local
    };
    answer.sdp.media.get(mline?)
}

/// The header extensions negotiated for section `mline` (`getParameters()`).
fn negotiated_extensions(s: &Session, mline: Option<usize>) -> Vec<Json> {
    answer_section(s, mline)
        .map(|m| {
            m.attrs("extmap")
                .filter_map(|v| {
                    let mut p = v.split_ascii_whitespace();
                    let id = p.next()?.split('/').next()?.parse::<u8>().ok()?;
                    Some(json!({ "id": id, "uri": p.next()? }))
                })
                .take(32)
                .collect()
        })
        .unwrap_or_default()
}

/// `N.sources(id, mid)` → the section's sources as JSON (newest first).
fn n_sources(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let mid = arg_string(vm, &c.arg(1))?;
    let list = with_entry(vm, id, |e| e.sources.get(&mid).cloned()).flatten();
    let list: Vec<Json> = list
        .unwrap_or_default()
        .iter()
        .map(|s| {
            json!({
                "source": s.source, "contributing": s.contributing,
                "timestamp": s.timestamp_ms, "rtpTimestamp": s.rtp_timestamp,
                "audioLevel": s.audio_level,
            })
        })
        .collect();
    Ok(ret(Json::Array(list)))
}

/// `N.addCandidate(id, candidate, mid, mline, ufrag)` → `{}` or `{error}`.
fn n_add_candidate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let text = arg_string(vm, &c.arg(1))?;
    let mid = if c.arg(2).is_nullish() {
        None
    } else {
        Some(arg_string(vm, &c.arg(2))?)
    };
    let mline = if c.arg(3).is_nullish() {
        None
    } else {
        Some(vm.to_number(&c.arg(3))? as usize)
    };
    let ufrag = if c.arg(4).is_nullish() {
        None
    } else {
        Some(arg_string(vm, &c.arg(4))?)
    };
    let r = with_entry(vm, id, |e| {
        let s = e.session.as_mut()?;
        if s.remote_description().is_none() {
            return Some(
                json!({ "error": { "name": "InvalidStateError", "message": "The remote description was null" } }),
            );
        }
        if text.is_empty() {
            // End of candidates.
            return Some(json!({}));
        }
        let cand = match Candidate::parse(&text) {
            Ok(c) => c,
            Err(err) => return Some(err_json(&err)),
        };
        Some(
            match s.add_remote_candidate(&cand, mid.as_deref(), mline, ufrag.as_deref()) {
                Ok(_) => {
                    send_cmd(
                        e,
                        RtcCommand::AddCandidate(Box::new(remote_candidate(&cand))),
                    );
                    json!({})
                }
                Err(err) => err_json(&err),
            },
        )
    });
    Ok(ret(r.flatten().unwrap_or(Json::Null)))
}

/// `N.parseCandidate(text)` → the `RTCIceCandidate` fields, or `null`.
fn n_parse_candidate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = arg_string(vm, &c.arg(0))?;
    Ok(match Candidate::parse(&text) {
        Ok(c) => ret(json!({
            "foundation": c.foundation,
            "component": if c.component == 1 { "rtp" } else { "rtcp" },
            "priority": c.priority,
            "address": c.address,
            "protocol": c.protocol.as_str(),
            "port": c.port,
            "type": c.kind.as_str(),
            "tcpType": c.tcp_type,
            "relatedAddress": c.related_address,
            "relatedPort": c.related_port,
        })),
        Err(_) => Value::Null,
    })
}

/// `N.addTransceiver(id, kind, direction)` → index or `{error}`.
fn n_add_transceiver(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let kind = Kind::parse(&arg_string(vm, &c.arg(1))?).unwrap_or(Kind::Audio);
    let dir = Direction::parse(&arg_string(vm, &c.arg(2))?).unwrap_or(Direction::SendRecv);
    let r = with_entry(vm, id, |e| {
        e.session.as_mut().map(|s| s.add_transceiver(kind, dir))
    });
    Ok(match r.flatten() {
        Some(Ok(i)) => Value::Number(i as f64),
        Some(Err(e)) => ret(err_json(&e)),
        None => Value::Null,
    })
}

/// `N.setDirection(id, index, direction)`.
fn n_set_direction(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let i = vm.to_number(&c.arg(1))? as usize;
    let dir = Direction::parse(&arg_string(vm, &c.arg(2))?).unwrap_or(Direction::SendRecv);
    with_entry(vm, id, |e| {
        e.session.as_mut().map(|s| s.set_direction(i, dir))
    });
    Ok(Value::Undefined)
}

/// `N.stopTransceiver(id, index)`.
fn n_stop_transceiver(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let i = vm.to_number(&c.arg(1))? as usize;
    with_entry(vm, id, |e| {
        e.session.as_mut().map(|s| s.stop_transceiver(i))
    });
    Ok(Value::Undefined)
}

/// `N.setSender(id, index, trackId, streamsJSON)`: transceiver `index`'s
/// sending identity for our descriptions (its SSRCs are made once).
fn n_set_sender(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let i = vm.to_number(&c.arg(1))? as usize;
    let track: String = arg_string(vm, &c.arg(2))?.chars().take(64).collect();
    let streams: Vec<String> = json_arg(vm, &c.arg(3))?
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter(|v| !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_graphic()))
        .take(8)
        .map(str::to_owned)
        .collect();
    let track = if track.bytes().all(|b| b.is_ascii_graphic()) {
        track
    } else {
        String::new()
    };
    with_entry(vm, id, |e| {
        e.session.as_mut().map(|s| {
            s.set_sender(
                i,
                rustomium_webrtc::jsep::SenderIds {
                    ssrc: random_ssrc(),
                    rtx: random_ssrc(),
                    track,
                    streams,
                },
            );
        })
    });
    Ok(Value::Undefined)
}

/// `N.sendMedia(id, index, key, source, enabled, encodingJSON, trackId)`:
/// tells the media process what sender `key` of transceiver `index` sends
/// (`source` -1: nothing).
fn n_send_media(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_media::protocol::{RendererToMedia, SendCodec, SendEncoding};
    let id = id_of(vm, &c.arg(0))?;
    let i = vm.to_number(&c.arg(1))? as usize;
    let key = id_of(vm, &c.arg(2))?;
    let source = vm.to_number(&c.arg(3))?;
    let source = (source.is_finite() && source > 0.0).then_some(source as u64);
    let enabled = c.arg(4).to_boolean();
    let enc = json_arg(vm, &c.arg(5))?;
    let track_id: String = arg_string(vm, &c.arg(6))?.chars().take(64).collect();
    let num = |k: &str| enc.get(k).and_then(Json::as_f64);
    let encoding = SendEncoding {
        active: enc.get("active").and_then(Json::as_bool).unwrap_or(true),
        max_bitrate: num("maxBitrate").map(|b| b.clamp(0.0, f64::from(u32::MAX)) as u32),
        max_framerate: num("maxFramerate").filter(|f| f.is_finite() && *f >= 0.0),
        scale_down: num("scaleResolutionDownBy")
            .filter(|s| s.is_finite())
            .unwrap_or(1.0)
            .clamp(1.0, 1024.0),
        maintain_resolution: enc.get("degradationPreference").and_then(Json::as_str)
            == Some("maintain-resolution"),
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    MEDIA_OUT.with(|m| *m.borrow_mut() = Some(std::rc::Rc::downgrade(&host)));
    let cmd = with_entry(vm, id, |e| {
        let s = e.session.as_ref()?;
        let t = s.transceivers().get(i)?;
        let mid = t.mid.as_ref()?;
        let token = *e.senders.get(mid)?;
        let kind = match t.kind {
            Kind::Audio => rustomium_webrtc::transport::MediaKind::Audio,
            Kind::Video => rustomium_webrtc::transport::MediaKind::Video,
        };
        let codecs: Vec<SendCodec> = t
            .codecs
            .iter()
            .filter(|c| {
                let name = c.mime.split('/').nth(1).unwrap_or("").to_ascii_lowercase();
                !matches!(
                    name.as_str(),
                    "rtx" | "red" | "ulpfec" | "flexfec-03" | "cn" | "telephone-event"
                ) && c.pt < 128
            })
            .take(rustomium_media::protocol::MAX_SEND_CODECS)
            .map(|c| SendCodec {
                pt: c.pt,
                name: c
                    .mime
                    .split('/')
                    .nth(1)
                    .unwrap_or("")
                    .chars()
                    .take(32)
                    .collect(),
                clock: c.clock.max(1),
                channels: c.channels,
                fmtp: c.fmtp.as_ref().map(|f| f.chars().take(1024).collect()),
            })
            .collect();
        let sends = t.current_direction.is_some_and(Direction::sends) && !t.stopped;
        e.started.insert(key);
        Some(RendererToMedia::Send {
            sender: key,
            token,
            kind,
            source: source.filter(|_| sends),
            enabled,
            codecs,
            encoding,
            track_id,
        })
    })
    .flatten();
    Ok(Value::Bool(cmd.is_some_and(|cmd| host.media_send(cmd))))
}

/// `N.getUserMedia(constraintsJSON, callback)`: asks the browser; `true`
/// if it went, or the error as JSON (the permissions policy refused).
fn n_get_user_media(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let json = arg_string(vm, &c.arg(0))?;
    let cb = c.arg(1);
    let request: rustomium_media::capture::request::CaptureRequest =
        match serde_json::from_str(&json) {
            Ok(r) => r,
            Err(_) => {
                return Ok(ret(
                    json!({ "error": { "name": "TypeError", "message": "Invalid constraints" } }),
                ));
            }
        };
    let (origin, _) = crate::browser::document_origins(vm);
    for (wanted, feature) in [
        (request.video.is_some(), "camera"),
        (request.audio.is_some(), "microphone"),
    ] {
        if wanted && !crate::browser::current_policy_allows(vm, feature) {
            crate::dom::window::console_message(
                vm,
                "warn",
                &format!(
                    "[Violation] Permissions policy violation: {feature} is not allowed in this document."
                ),
            );
            return Ok(ret(
                json!({ "error": { "name": "NotAllowedError", "message": "Permission denied" } }),
            ));
        }
    }
    // Screen capture goes through `N.getDisplayMedia` only.
    if !request.valid() || request.is_display() {
        return Ok(ret(
            json!({ "error": { "name": "TypeError", "message": "Invalid constraints" } }),
        ));
    }
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        crate::browser::BrowserRequest::Media {
            origin,
            request: Box::new(request),
        },
        cb,
    )))
}

/// `N.getDisplayMedia(requestJSON, callback)`: asks the browser for a
/// screen capture (its picker); `true` if it went, or the error as JSON
/// (the `display-capture` permissions policy refused). The page checked
/// the options and the transient activation.
fn n_get_display_media(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let json = arg_string(vm, &c.arg(0))?;
    let cb = c.arg(1);
    let request: rustomium_media::capture::request::CaptureRequest =
        match serde_json::from_str(&json) {
            Ok(r) => r,
            Err(_) => {
                return Ok(ret(
                    json!({ "error": { "name": "TypeError", "message": "Invalid constraints" } }),
                ));
            }
        };
    if !crate::browser::current_policy_allows(vm, "display-capture") {
        crate::dom::window::console_message(
            vm,
            "warn",
            "[Violation] Permissions policy violation: display-capture is not allowed in this document.",
        );
        return Ok(ret(
            json!({ "error": { "name": "NotAllowedError", "message": "Permission denied" } }),
        ));
    }
    if !request.is_display() || !request.valid() {
        return Ok(ret(
            json!({ "error": { "name": "TypeError", "message": "Invalid constraints" } }),
        ));
    }
    let (origin, _) = crate::browser::document_origins(vm);
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        crate::browser::BrowserRequest::Media {
            origin,
            request: Box::new(request),
        },
        cb,
    )))
}

/// `N.enumerateDevices(callback)`.
fn n_enumerate_devices(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (origin, _) = crate::browser::document_origins(vm);
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        crate::browser::BrowserRequest::Devices { origin },
        c.arg(0),
    )))
}

/// `N.stopCapture(source)`: every track of the source stopped.
fn n_stop_capture(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let source = id_of(vm, &c.arg(0))?;
    if source > 0 {
        crate::browser::notify_browser(vm, crate::browser::BrowserRequest::StopCapture { source });
    }
    Ok(Value::Undefined)
}

/// The browser ended capture source `source`: the realms' tracks end.
pub(crate) fn capture_ended(vm: &mut Vm, source: u64) {
    for realm in hook_realms(vm) {
        queue(
            vm,
            realm,
            0,
            "captureended",
            json!({ "source": source }),
            None,
        );
    }
}

/// Devices were added or removed: `devicechange` in every realm.
pub(crate) fn devices_changed(vm: &mut Vm) {
    for realm in hook_realms(vm) {
        queue(vm, realm, 0, "devicechange", json!({}), None);
    }
}

fn hook_realms(vm: &Vm) -> Vec<RealmId> {
    let env = env(vm);
    let st = env.state.borrow();
    st.realm_hooks
        .iter()
        .filter(|(_, n, _)| n == HOOK)
        .map(|(r, _, _)| *r)
        .collect()
}

/// `N.channel(id, channel, optionsJSON)`: opens a data channel.
fn n_channel(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let channel = vm.to_number(&c.arg(1))? as u32;
    let o = json_arg(vm, &c.arg(2))?;
    let u16_of = |n: &str| {
        o.get(n)
            .and_then(Json::as_u64)
            .map(|v| v.min(65_535) as u16)
    };
    let options = ChannelOptions {
        label: o
            .get("label")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned(),
        protocol: o
            .get("protocol")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned(),
        ordered: o.get("ordered").and_then(Json::as_bool).unwrap_or(true),
        max_packet_life_time: u16_of("maxPacketLifeTime"),
        max_retransmits: u16_of("maxRetransmits"),
        negotiated: if o.get("negotiated").and_then(Json::as_bool) == Some(true) {
            u16_of("id")
        } else {
            None
        },
    };
    with_entry(vm, id, |e| {
        if let Some(s) = e.session.as_mut() {
            s.want_data();
        }
        send_cmd(
            e,
            RtcCommand::CreateChannel {
                channel,
                options: Box::new(options),
            },
        );
    });
    Ok(Value::Undefined)
}

/// `N.send(id, channel, data)`: a string or an `ArrayBuffer`.
fn n_send(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let channel = vm.to_number(&c.arg(1))? as u32;
    let data = c.arg(2);
    let (binary, bytes) = match &data {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::ArrayBuffer(b) => {
                (true, b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default())
            }
            _ => (false, arg_string(vm, &data)?.into_bytes()),
        },
        other => (false, arg_string(vm, other)?.into_bytes()),
    };
    with_entry(vm, id, |e| {
        send_cmd(
            e,
            RtcCommand::Send {
                channel,
                binary,
                data: bytes,
            },
        );
    });
    Ok(Value::Undefined)
}

/// `N.closeChannel(id, channel)`.
fn n_close_channel(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let channel = vm.to_number(&c.arg(1))? as u32;
    with_entry(vm, id, |e| {
        send_cmd(e, RtcCommand::CloseChannel { channel })
    });
    Ok(Value::Undefined)
}

/// `N.ack(id, bytes)`: a message event was dispatched.
fn n_ack(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let bytes = id_of(vm, &c.arg(1))?;
    with_entry(vm, id, |e| {
        send_cmd(
            e,
            RtcCommand::Consumed {
                bytes: bytes.max(1),
            },
        )
    });
    Ok(Value::Undefined)
}

/// `N.stats(id, request)`: a `stats` event follows (immediately without a
/// transport).
fn n_stats(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let request = vm.to_number(&c.arg(1))? as u32;
    let has_port = with_entry(vm, id, |e| {
        send_cmd(e, RtcCommand::GetStats { request });
        e.port.is_some()
    })
    .unwrap_or(false);
    if !has_port && let Some(sink) = sink_for(vm, id) {
        sink(RtcEvent::Stats {
            request,
            stats: Box::default(),
        });
    }
    Ok(Value::Undefined)
}

/// `N.close(id)`: closes a connection (or forgets a certificate).
fn n_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = id_of(vm, &c.arg(0))?;
    let gone = {
        let env = env(vm);
        let mut peers = env.webrtc.borrow_mut();
        match peers.map.get_mut(&id) {
            Some(e) if e.session.is_some() => {
                if let Some(s) = e.session.as_mut() {
                    s.close();
                }
                stop_senders(e);
                e.port.take()
            }
            _ => None,
        }
    };
    drop(gone);
    Ok(Value::Undefined)
}

/// `N.capabilities(kind, sender)` → `RTCRtpCapabilities` JSON or `null`.
fn n_capabilities(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = arg_string(vm, &c.arg(0))?;
    let sender = c.arg(1).to_boolean();
    let Some(kind) = Kind::parse(&kind) else {
        return Ok(Value::Null);
    };
    let caps = capabilities();
    let codecs: Vec<Json> = rustomium_webrtc::jsep::capability_entries(&caps, kind, sender)
        .into_iter()
        .map(|(mime, clock, channels, fmtp)| {
            let mut o = serde_json::Map::new();
            if let Some(ch) = channels {
                o.insert("channels".into(), json!(ch));
            }
            o.insert("clockRate".into(), json!(clock));
            o.insert("mimeType".into(), json!(mime));
            if let Some(f) = fmtp {
                o.insert("sdpFmtpLine".into(), json!(f));
            }
            Json::Object(o)
        })
        .collect();
    let exts: Vec<Json> = caps
        .extensions(kind)
        .iter()
        .map(|e| json!({ "direction": "sendrecv", "uri": e.uri }))
        .collect();
    Ok(ret(json!({ "codecs": codecs, "headerExtensions": exts })))
}

const HOOK: &str = "webrtcDeliver";

/// `N.hook(fn)`: the realm's event handler (`fn(kind, id, payload, data)`).
fn n_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == HOOK));
    st.realm_hooks.push((realm, HOOK.into(), c.arg(0)));
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("create", 1, n_create),
    ("certificate", 1, n_certificate),
    ("offer", 2, n_offer),
    ("answer", 1, n_answer),
    ("setLocal", 3, n_set_local),
    ("setRemote", 3, n_set_remote),
    ("state", 1, n_state),
    ("addCandidate", 5, n_add_candidate),
    ("parseCandidate", 1, n_parse_candidate),
    ("addTransceiver", 3, n_add_transceiver),
    ("setDirection", 3, n_set_direction),
    ("stopTransceiver", 2, n_stop_transceiver),
    ("channel", 3, n_channel),
    ("send", 3, n_send),
    ("closeChannel", 2, n_close_channel),
    ("ack", 2, n_ack),
    ("stats", 2, n_stats),
    ("close", 1, n_close),
    ("capabilities", 2, n_capabilities),
    ("sources", 2, n_sources),
    ("setSender", 4, n_set_sender),
    ("sendMedia", 7, n_send_media),
    ("getUserMedia", 2, n_get_user_media),
    ("getDisplayMedia", 2, n_get_display_media),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("isTopLevel", 0, crate::browser::n_is_top_level),
    ("enumerateDevices", 1, n_enumerate_devices),
    ("stopCapture", 1, n_stop_capture),
    ("rtcShared", 1, crate::media::n_rtc_shared),
    ("activation", 1, crate::browser::n_activation),
    ("hook", 1, n_hook),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`WEBRTC_PRELUDE`] in the current realm.
pub(crate) fn install_webrtc_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:webrtc", WEBRTC_PRELUDE, NATIVES);
}

fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

fn kind_name(k: CandidateKind) -> CandidateType {
    match k {
        CandidateKind::Host => CandidateType::Host,
        CandidateKind::ServerReflexive => CandidateType::ServerReflexive,
        CandidateKind::PeerReflexive => CandidateType::PeerReflexive,
        CandidateKind::Relay => CandidateType::Relay,
    }
}

/// The candidate line of a local candidate (Chrome's form).
fn local_candidate(c: &LocalCandidate, ufrag: &str) -> Candidate {
    Candidate {
        foundation: c.foundation.clone(),
        component: 1,
        protocol: rustomium_webrtc::candidate::Protocol::Udp,
        priority: c.priority,
        address: c.address.clone(),
        port: c.port,
        kind: kind_name(c.kind),
        related_address: c.related.as_ref().map(|(a, _)| a.clone()),
        related_port: c.related.as_ref().map(|(_, p)| *p),
        tcp_type: None,
        ufrag: Some(ufrag.to_owned()),
        extensions: vec![
            ("generation".into(), "0".into()),
            ("network-cost".into(), "999".into()),
        ],
    }
}

/// Turns a transport event of connection `id` (from the inbox) into a
/// task of its realm.
pub(crate) fn deliver(vm: &mut Vm, id: u64, event: RtcEvent) {
    let realm;
    let payload: (String, Json, Option<Value>);
    {
        let env = env(vm);
        let mut peers = env.webrtc.borrow_mut();
        let Some(entry) = peers.map.get_mut(&id) else {
            return;
        };
        realm = entry.realm;
        let closed = entry
            .session
            .as_ref()
            .is_some_and(|s| s.signaling() == rustomium_webrtc::SignalingState::Closed);
        if closed && !matches!(event, RtcEvent::Stats { .. }) {
            return;
        }
        payload = match event {
            RtcEvent::Created {
                ufrag,
                pwd,
                fingerprint,
            } => {
                entry.pending = false;
                entry.ufrag = ufrag.clone();
                if let Some(s) = entry.session.as_mut() {
                    s.set_transport(LocalTransport {
                        ufrag,
                        pwd,
                        fingerprint: Fingerprint {
                            algorithm: "sha-256".into(),
                            value: fingerprint,
                        },
                    });
                }
                ("created".into(), json!({}), None)
            }
            RtcEvent::Certificate {
                fingerprint,
                expires_ms,
            } => {
                let fp = fingerprint.map(|f| {
                    Fingerprint {
                        algorithm: "sha-256".into(),
                        value: f,
                    }
                    .hex()
                    .to_ascii_lowercase()
                });
                (
                    "certificate".into(),
                    json!({ "fingerprint": fp, "expires": expires_ms }),
                    None,
                )
            }
            RtcEvent::Candidate(c) => {
                let cand = local_candidate(&c, &entry.ufrag);
                let place = entry
                    .session
                    .as_mut()
                    .and_then(|s| s.add_local_candidate(cand.clone()));
                let Some((mid, index)) = place else { return };
                (
                    "candidate".into(),
                    json!({
                        "candidate": cand.to_sdp(),
                        "sdpMid": mid,
                        "sdpMLineIndex": index,
                        "usernameFragment": entry.ufrag,
                    }),
                    None,
                )
            }
            RtcEvent::CandidateError { url, code, text } => (
                "candidateerror".into(),
                json!({ "url": url, "errorCode": code, "errorText": text }),
                None,
            ),
            RtcEvent::GatheringDone => {
                if let Some(s) = entry.session.as_mut() {
                    s.gathering_done();
                }
                (
                    "gathered".into(),
                    json!({ "offline": entry.port.is_none() }),
                    None,
                )
            }
            RtcEvent::Ice(state) => {
                let s = match state {
                    rustomium_webrtc::transport::IceState::New => "new",
                    rustomium_webrtc::transport::IceState::Checking => "checking",
                    rustomium_webrtc::transport::IceState::Connected => "connected",
                    rustomium_webrtc::transport::IceState::Completed => "completed",
                    rustomium_webrtc::transport::IceState::Disconnected => "disconnected",
                    rustomium_webrtc::transport::IceState::Failed => "failed",
                };
                ("ice".into(), json!({ "state": s }), None)
            }
            RtcEvent::Connected => ("connected".into(), json!({}), None),
            RtcEvent::ChannelOpen {
                channel,
                stream,
                options,
            } => (
                "channelopen".into(),
                json!({
                    "channel": channel, "id": stream, "label": options.label,
                    "protocol": options.protocol, "ordered": options.ordered,
                    "maxPacketLifeTime": options.max_packet_life_time,
                    "maxRetransmits": options.max_retransmits,
                    "negotiated": options.negotiated.is_some(),
                }),
                None,
            ),
            RtcEvent::Message {
                channel,
                binary,
                data,
            } => {
                let len = data.len();
                drop(peers);
                let saved = vm.realm;
                vm.realm = realm;
                let v = if binary {
                    array_buffer(vm, data)
                } else {
                    Value::str(&String::from_utf8_lossy(&data))
                };
                vm.realm = saved;
                vm.root(&v);
                queue(
                    vm,
                    realm,
                    id,
                    "message",
                    json!({ "channel": channel, "bytes": len }),
                    Some(v),
                );
                return;
            }
            RtcEvent::Sent { channel, bytes } => (
                "sent".into(),
                json!({ "channel": channel, "bytes": bytes }),
                None,
            ),
            RtcEvent::ChannelClosed { channel } => {
                ("channelclosed".into(), json!({ "channel": channel }), None)
            }
            RtcEvent::Stats { request, stats } => (
                "stats".into(),
                json!({
                    "request": request,
                    "inbound": stats.inbound.iter().map(inbound_json).collect::<Vec<_>>(),
                    "outbound": stats.outbound.iter().map(outbound_json).collect::<Vec<_>>(),
                    "availableOutgoingBitrate": stats.available_outgoing_bitrate,
                    "bytesSent": stats.bytes_sent, "bytesReceived": stats.bytes_received,
                    "packetsSent": stats.packets_sent, "packetsReceived": stats.packets_received,
                    "dataChannelsOpened": stats.channels_opened, "dataChannelsClosed": stats.channels_closed,
                    "messagesSent": stats.messages_sent, "messagesReceived": stats.messages_received,
                    "dtlsState": stats.dtls_state,
                    "tlsVersion": stats.tls_version, "srtpCipher": stats.srtp_cipher,
                    "dtlsCipher": stats.dtls_cipher,
                    "local": stats.local.as_ref().map(|c| json!({
                        "address": c.address, "port": c.port,
                        "candidateType": local_candidate(c, "").kind.as_str(),
                        "priority": c.priority,
                    })),
                }),
                None,
            ),
            RtcEvent::Closed { error } => {
                entry.port = None;
                ("closed".into(), json!({ "error": error }), None)
            }
            RtcEvent::Receiver { mid, token } => {
                if entry.receivers.len() < rustomium_webrtc::transport::MAX_MEDIA_SECTIONS {
                    entry.receivers.insert(mid.clone(), token);
                }
                ("receiver".into(), json!({ "mid": mid }), None)
            }
            RtcEvent::Flowing { mid } => ("flowing".into(), json!({ "mid": mid }), None),
            RtcEvent::Sender { mid, token } => {
                if entry.senders.len() < rustomium_webrtc::transport::MAX_MEDIA_SECTIONS {
                    entry.senders.insert(mid.clone(), token);
                }
                ("sender".into(), json!({ "mid": mid }), None)
            }
            RtcEvent::Sources { mid, sources } => {
                // Kept for the synchronous getters; no task.
                if entry.receivers.contains_key(&mid) {
                    entry.sources.insert(mid, sources);
                }
                return;
            }
            // Only for subscribers and publishers (the media process).
            RtcEvent::Subscribed { .. } | RtcEvent::Frame(_) | RtcEvent::EncoderControl { .. } => {
                return;
            }
        };
    }
    queue(vm, realm, id, &payload.0, payload.1, payload.2);
}

/// An `outbound-rtp` entry's numbers for the page side (times in seconds).
fn outbound_json(s: &rustomium_webrtc::transport::OutboundStats) -> Json {
    let e = &s.encode;
    let secs = |us: u64| us as f64 / 1e6;
    json!({
        "mid": s.mid,
        "kind": match s.kind {
            Some(rustomium_webrtc::transport::MediaKind::Video) => "video",
            _ => "audio",
        },
        "ssrc": s.ssrc, "rtxSsrc": s.rtx_ssrc, "payloadType": s.pt,
        "packetsSent": s.packets_sent, "bytesSent": s.bytes_sent, "headerBytesSent": s.header_bytes_sent,
        "framesSent": s.frames_sent, "nackCount": s.nack_count, "pliCount": s.pli_count, "firCount": s.fir_count,
        "remote": s.remote.as_ref().map(|r| json!({
            "packetsLost": r.packets_lost, "fractionLost": f64::from(r.fraction_lost_milli) / 1000.0,
            "jitter": secs(r.jitter_us), "roundTripTime": r.round_trip_time_us.map(secs),
            "totalRoundTripTime": secs(r.total_round_trip_time_us),
            "roundTripTimeMeasurements": r.round_trip_time_measurements,
        })),
        "encode": {
            "framesEncoded": e.frames_encoded, "keyFramesEncoded": e.key_frames_encoded,
            "totalEncodeTime": secs(e.total_encode_time_us), "frameWidth": e.frame_width,
            "frameHeight": e.frame_height, "framesPerSecond": f64::from(e.frames_per_second_milli) / 1000.0,
            "targetBitrate": e.target_bitrate, "encoderImplementation": e.encoder_implementation,
            "qualityLimitationReason": e.quality_limitation, "active": e.active,
            "sourceAudioLevel": f64::from(e.source_audio_level) / 32767.0,
            "sourceTotalAudioEnergy": e.source_total_audio_energy_e9 as f64 / 1e9,
            "sourceTotalSamplesDuration": secs(e.source_total_samples_duration_us),
            "sourceWidth": e.source_width, "sourceHeight": e.source_height,
            "sourceFrames": e.source_frames,
            "sourceFramesPerSecond": f64::from(e.source_fps_milli) / 1000.0,
        },
    })
}

/// An `inbound-rtp` entry's numbers for the page side (times in seconds).
fn inbound_json(s: &rustomium_webrtc::transport::InboundStats) -> Json {
    let d = &s.decode;
    let secs = |us: u64| us as f64 / 1e6;
    json!({
        "mid": s.mid,
        "kind": match s.kind {
            Some(rustomium_webrtc::transport::MediaKind::Video) => "video",
            _ => "audio",
        },
        "ssrc": s.ssrc, "payloadType": s.pt,
        "packetsReceived": s.packets_received, "bytesReceived": s.bytes_received,
        "headerBytesReceived": s.header_bytes_received, "packetsLost": s.packets_lost,
        "jitter": secs(s.jitter_us), "nackCount": s.nack_count, "pliCount": s.pli_count,
        "firCount": s.fir_count, "framesReceived": s.frames_received,
        "keyFramesReceived": s.key_frames_received,
        "lastPacketReceivedTimestamp": s.last_packet_received_ms,
        "remote": s.remote.as_ref().map(|r| json!({
            "packetsSent": r.packets_sent, "bytesSent": r.bytes_sent,
            "remoteTimestamp": r.remote_timestamp_ms, "reportsSent": r.reports_sent,
        })),
        "framesDecoded": d.frames_decoded, "keyFramesDecoded": d.key_frames_decoded,
        "framesDropped": d.frames_dropped, "framesRendered": d.frames_rendered,
        "frameWidth": d.frame_width, "frameHeight": d.frame_height,
        "totalDecodeTime": secs(d.total_decode_time_us),
        "totalInterFrameDelay": secs(d.total_inter_frame_delay_us),
        "totalSquaredInterFrameDelay": d.total_squared_inter_frame_delay_ms2 as f64 / 1e6,
        "totalSamplesReceived": d.total_samples_received,
        "concealedSamples": d.concealed_samples,
        "silentConcealedSamples": d.silent_concealed_samples,
        "concealmentEvents": d.concealment_events,
        "insertedSamplesForDeceleration": d.inserted_samples_for_deceleration,
        "removedSamplesForAcceleration": d.removed_samples_for_acceleration,
        "audioLevel": f64::from(d.audio_level) / 32767.0,
        "totalAudioEnergy": d.total_audio_energy_e9 as f64 / 1e9,
        "totalSamplesDuration": secs(d.total_samples_duration_us),
        "jitterBufferDelay": secs(d.jitter_buffer_delay_us),
        "jitterBufferTargetDelay": secs(d.jitter_buffer_target_delay_us),
        "jitterBufferMinimumDelay": secs(d.jitter_buffer_minimum_delay_us),
        "jitterBufferEmittedCount": d.jitter_buffer_emitted_count,
        "freezeCount": d.freeze_count,
        "totalFreezesDuration": secs(d.total_freezes_duration_us),
    })
}

fn queue(vm: &mut Vm, realm: RealmId, id: u64, kind: &str, payload: Json, data: Option<Value>) {
    let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) else {
        return;
    };
    let saved = vm.realm;
    vm.realm = realm;
    let args = vec![
        Value::str(kind),
        Value::Number(id as f64),
        Value::str(&payload.to_string()),
        data.unwrap_or(Value::Undefined),
    ];
    crate::workers::queue_task(vm, hook, args);
    vm.realm = saved;
}

/// Closes the connections of a discarded realm.
pub(crate) fn discard_realm(env: &crate::Env, realm: RealmId) {
    let gone: Vec<Entry> = {
        let mut peers = env.webrtc.borrow_mut();
        let ids: Vec<u64> = peers
            .map
            .iter()
            .filter(|(_, e)| e.realm == realm)
            .map(|(id, _)| *id)
            .collect();
        ids.iter().filter_map(|id| peers.map.remove(id)).collect()
    };
    drop(gone);
}

/// The number of connections and certificates of this runtime (tests).
pub fn open_peers(env: &crate::Env) -> usize {
    env.webrtc.borrow().map.len()
}
