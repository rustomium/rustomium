//! Receiving media in the network service (`docs/design-webrtc.md` §3.3).
//!
//! The renderer sends the negotiated sections ([`RtcCommand::SetMedia`]);
//! the peer configures str0m's payload types and header extensions from
//! them (the remote's numbering, not str0m's defaults), declares each
//! receiving section and expects its announced SSRCs. str0m receives the
//! RTP (SRTP, reordering, NACK with RTX, RTCP receiver reports, TWCC
//! feedback when negotiated) and depacketizes complete frames; each frame
//! goes to the section's subscribers — the renderer's media process, on its
//! own connection — as [`RtcEvent::Frame`]. The renderer gets only
//! [`RtcEvent::Receiver`] (the section's token), [`RtcEvent::Flowing`]
//! (unmute) and throttled [`RtcEvent::Sources`].
//!
//! **Tokens are capabilities**: 128 random bits per receiving section,
//! registered here with the owner connection's site lock. Only a
//! connection with the same lock can subscribe (the media process of the
//! renderer that negotiated it); the token dies with the peer connection.
//!
//! [`RtcCommand::SetMedia`]: crate::rtc_protocol::RtcCommand::SetMedia

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use str0m::Rtc;
use str0m::format::{Codec, CodecConfig, FormatParams, PayloadParams};
use str0m::media::{KeyframeRequestKind, MediaData};
use str0m::rtp::{Extension, ExtensionMap};
use str0m::stats::MediaIngressStats;
use tokio::sync::mpsc;

use rustomium_ipc::Sender;

use crate::protocol::FromNetwork;
use crate::rtc_protocol::{
    DecodeStats, FrameCodec, InboundStats, MAX_FRAME_BYTES, MAX_SOURCES, MAX_SUBSCRIBERS,
    MediaFrame, MediaKind, MediaSection, RemoteOutbound, RtcEvent, RtcId, SourceInfo, TrackToken,
};
use crate::site_lock::SiteLock;

/// A subscriber: its connection (a process-wide number) and its id there.
pub(crate) type SubKey = (u64, RtcId);

/// Inputs of a peer task besides the renderer's commands.
pub(crate) enum PeerInput {
    /// A command of the owner connection.
    Command(crate::rtc_protocol::RtcCommand),
    /// A subscriber for section `mid`.
    Subscribe {
        key: SubKey,
        sender: Sender<FromNetwork>,
        mid: String,
    },
    /// The subscriber is gone.
    Unsubscribe { key: SubKey },
    /// The subscriber's decoder needs a key frame.
    Keyframe { key: SubKey },
    /// The subscriber's counters.
    Decode {
        key: SubKey,
        stats: Box<DecodeStats>,
    },
    /// A publisher for sending section `mid` (v3).
    Publish {
        key: SubKey,
        sender: Sender<FromNetwork>,
        mid: String,
    },
    /// A publisher's encoded frame.
    OutFrame {
        key: SubKey,
        frame: Box<crate::rtc_protocol::OutFrame>,
    },
    /// A publisher's counters.
    Encode {
        key: SubKey,
        stats: Box<crate::rtc_protocol::EncodeStats>,
    },
    /// The publisher is gone.
    Unpublish { key: SubKey },
}

/// A registered token.
struct TrackRef {
    lock: Option<SiteLock>,
    peer: mpsc::UnboundedSender<PeerInput>,
    mid: String,
    kind: MediaKind,
    /// A sending section's token (publish), else a receiving one's.
    send: bool,
}

static TRACKS: LazyLock<Mutex<HashMap<TrackToken, TrackRef>>> = LazyLock::new(Default::default);

/// Looks a token up for a subscriber with site lock `lock`: the peer and
/// the section, if the token exists and was made under the same lock.
pub(crate) fn find_track(
    token: &TrackToken,
    lock: Option<&SiteLock>,
    send: bool,
) -> Option<(mpsc::UnboundedSender<PeerInput>, String, MediaKind)> {
    let tracks = TRACKS.lock().unwrap_or_else(PoisonError::into_inner);
    let t = tracks.get(token)?;
    (t.lock.as_ref() == lock && t.send == send).then(|| (t.peer.clone(), t.mid.clone(), t.kind))
}

/// Registers a token for section `mid` of the peer `peer`.
pub(crate) fn register_token(
    lock: Option<SiteLock>,
    peer: mpsc::UnboundedSender<PeerInput>,
    mid: &str,
    kind: MediaKind,
    send: bool,
) -> TrackToken {
    let token = new_token();
    TRACKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            token,
            TrackRef {
                lock,
                peer,
                mid: mid.to_owned(),
                kind,
                send,
            },
        );
    token
}

/// Forgets tokens (their peer connection is gone).
pub(crate) fn drop_tokens(tokens: &[TrackToken]) {
    let mut tracks = TRACKS.lock().unwrap_or_else(PoisonError::into_inner);
    for t in tokens {
        tracks.remove(t);
    }
}

fn new_token() -> TrackToken {
    let mut b = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    TrackToken(b)
}

fn epoch_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn epoch_us(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// The str0m extension of a header extension URI (`None`: one str0m
/// does not parse; its id is left unmapped).
fn extension(uri: &str) -> Option<Extension> {
    Some(match uri {
        "urn:ietf:params:rtp-hdrext:ssrc-audio-level" => Extension::AudioLevel,
        "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time" => Extension::AbsoluteSendTime,
        "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time" => {
            Extension::AbsoluteCaptureTime
        }
        "urn:ietf:params:rtp-hdrext:toffset" => Extension::TransmissionTimeOffset,
        "urn:3gpp:video-orientation" => Extension::VideoOrientation,
        "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01" => {
            Extension::TransportSequenceNumber
        }
        "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay" => Extension::PlayoutDelay,
        "http://www.webrtc.org/experiments/rtp-hdrext/video-content-type" => {
            Extension::VideoContentType
        }
        "http://www.webrtc.org/experiments/rtp-hdrext/video-timing" => Extension::VideoTiming,
        "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id" => Extension::RtpStreamId,
        "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id" => Extension::RepairedRtpStreamId,
        "urn:ietf:params:rtp-hdrext:sdes:mid" => Extension::RtpMid,
        "http://www.webrtc.org/experiments/rtp-hdrext/color-space" => Extension::ColorSpace,
        _ => return None,
    })
}

fn fmtp_param<'a>(fmtp: &'a str, name: &str) -> Option<&'a str> {
    fmtp.split(';').find_map(|p| {
        let (n, v) = p.trim().split_once('=')?;
        n.trim().eq_ignore_ascii_case(name).then_some(v.trim())
    })
}

/// str0m's payload parameters for a negotiated codec (`None`: a codec
/// str0m does not depacketize).
fn payload_params(c: &crate::rtc_protocol::MediaCodec) -> Option<PayloadParams> {
    use str0m::media::Frequency;
    let codec = match c.name.to_ascii_lowercase().as_str() {
        "opus" => Codec::Opus,
        "pcmu" => Codec::PCMU,
        "pcma" => Codec::PCMA,
        "g722" => Codec::G722,
        "cn" => Codec::CN,
        "telephone-event" => Codec::Tele,
        "vp8" => Codec::Vp8,
        "vp9" => Codec::Vp9,
        "av1" => Codec::Av1,
        "h264" => Codec::H264,
        _ => return None,
    };
    // G.722 is 16 kHz audio on an 8 kHz RTP clock; str0m keeps 16 kHz.
    let clock = if codec == Codec::G722 {
        Frequency::SIXTEEN_KHZ
    } else {
        Frequency::new(c.clock)?
    };
    let fmtp = c.fmtp.as_deref().unwrap_or("");
    let mut format = if fmtp.is_empty() {
        FormatParams::default()
    } else {
        FormatParams::parse_line(fmtp)
    };
    if codec == Codec::H264 && format.packetization_mode.is_none() {
        format.packetization_mode = Some(
            fmtp_param(fmtp, "packetization-mode")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        );
    }
    let spec = str0m::format::CodecSpec {
        codec,
        clock_rate: clock,
        channels: c.channels,
        format,
    };
    let mut p = PayloadParams::new(c.pt.into(), c.rtx.map(Into::into), spec);
    let fb = |name: &str| c.feedback.iter().any(|f| f == name);
    p.set_fb_nack(fb("nack"));
    p.set_fb_pli(fb("nack pli"));
    p.set_fb_fir(fb("ccm fir"));
    p.set_fb_transport_cc(fb("transport-cc"));
    p.set_fb_remb(fb("goog-remb"));
    p.set_red(c.red.map(Into::into));
    Some(p)
}

/// A subscriber of a section.
struct Subscriber {
    key: SubKey,
    sender: Sender<FromNetwork>,
    /// Its decoder waits for a key frame (frames before are not sent).
    wants_key: bool,
}

/// A receiving section.
struct Section {
    kind: MediaKind,
    /// Payload type → (codec, channels).
    codecs: HashMap<u8, (FrameCodec, u8)>,
    subscribers: Vec<Subscriber>,
    flowing: bool,
    stats: InboundStats,
    /// Extended sequence numbers seen: (first, highest).
    seq: Option<(u64, u64)>,
    /// The last sender report's NTP time (to count reports).
    last_report: Option<SystemTime>,
    sources: Vec<SourceInfo>,
    sources_sent: Option<Instant>,
    sources_dirty: bool,
    decode: HashMap<SubKey, DecodeStats>,
    /// Key frame requests not yet sent (rate limited).
    keyframe_wanted: bool,
    last_keyframe_request: Option<Instant>,
}

/// How often sources are reported to the renderer.
const SOURCES_EVERY: Duration = Duration::from_millis(250);
/// Key frame requests are sent at most this often (Chrome: ~300 ms).
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);

/// The receiving side of one peer connection.
pub(crate) struct Receive {
    /// The connection's site lock (for tokens).
    lock: Option<SiteLock>,
    /// The peer's own input (for tokens).
    me: mpsc::UnboundedSender<PeerInput>,
    sections: HashMap<String, Section>,
    tokens: Vec<TrackToken>,
    /// Sections declared in str0m.
    declared: Vec<String>,
    /// TWCC feedback was enabled.
    twcc: bool,
    pub(crate) epoch: Instant,
}

impl Drop for Receive {
    fn drop(&mut self) {
        drop_tokens(&self.tokens);
        for s in self.sections.values() {
            for sub in &s.subscribers {
                let _ = sub.sender.send(FromNetwork::Rtc {
                    id: sub.key.1,
                    event: Box::new(RtcEvent::Closed { error: None }),
                });
            }
        }
    }
}

impl Receive {
    pub(crate) fn new(lock: Option<SiteLock>, me: mpsc::UnboundedSender<PeerInput>) -> Receive {
        Receive {
            lock,
            me,
            sections: HashMap::new(),
            tokens: Vec::new(),
            declared: Vec::new(),
            twcc: false,
            epoch: Instant::now(),
        }
    }

    /// Applies the negotiated sections; returns the events for the
    /// renderer (new tokens).
    pub(crate) fn set(&mut self, rtc: &mut Rtc, sections: Vec<MediaSection>) -> Vec<RtcEvent> {
        // Payload types and extension ids of every section (BUNDLE: one
        // numbering for the transport).
        let mut params: Vec<PayloadParams> = Vec::new();
        let mut exts = ExtensionMap::empty();
        let mut twcc = false;
        for s in &sections {
            for c in &s.codecs {
                if params.iter().any(|p| *p.pt() == c.pt) {
                    continue;
                }
                if let Some(p) = payload_params(c) {
                    twcc |= p.fb_transport_cc();
                    params.push(p);
                }
            }
            for (id, uri) in &s.extensions {
                if let Some(e) = extension(uri)
                    && *id <= 16
                {
                    exts.set(*id, e);
                }
            }
        }
        let mut api = rtc.direct_api();
        api.set_codec_config(CodecConfig::new_from_payload_params(params));
        api.set_extension_map(exts);
        if twcc && !self.twcc {
            self.twcc = true;
            api.enable_twcc_feedback();
        }
        let mut out = Vec::new();
        for s in sections {
            if !s.receive && s.send.is_none() {
                continue;
            }
            let mid: str0m::media::Mid = s.mid.as_str().into();
            if !self.declared.contains(&s.mid) {
                self.declared.push(s.mid.clone());
                api.declare_media(
                    mid,
                    match s.kind {
                        MediaKind::Audio => str0m::media::MediaKind::Audio,
                        MediaKind::Video => str0m::media::MediaKind::Video,
                    },
                );
            }
            api.set_remote_pts(mid, s.codecs.iter().map(|c| c.pt.into()).collect());
            if !s.receive {
                continue;
            }
            for (ssrc, rtx) in &s.ssrcs {
                api.expect_stream_rx((*ssrc).into(), rtx.map(Into::into), mid, None);
            }
            let codecs: HashMap<u8, (FrameCodec, u8)> = s
                .codecs
                .iter()
                .filter_map(|c| {
                    Some((
                        c.pt,
                        (FrameCodec::from_name(&c.name)?, c.channels.unwrap_or(1)),
                    ))
                })
                .collect();
            if let Some(sec) = self.sections.get_mut(&s.mid) {
                sec.codecs = codecs;
                continue;
            }
            let token = register_token(self.lock.clone(), self.me.clone(), &s.mid, s.kind, false);
            self.tokens.push(token);
            self.sections.insert(
                s.mid.clone(),
                Section {
                    kind: s.kind,
                    codecs,
                    subscribers: Vec::new(),
                    flowing: false,
                    stats: InboundStats {
                        mid: s.mid.clone(),
                        kind: Some(s.kind),
                        ..InboundStats::default()
                    },
                    seq: None,
                    last_report: None,
                    sources: Vec::new(),
                    sources_sent: None,
                    sources_dirty: false,
                    decode: HashMap::new(),
                    keyframe_wanted: false,
                    last_keyframe_request: None,
                },
            );
            out.push(RtcEvent::Receiver { mid: s.mid, token });
        }
        out
    }

    pub(crate) fn subscribe(
        &mut self,
        key: SubKey,
        sender: Sender<FromNetwork>,
        mid: &str,
    ) -> Option<MediaKind> {
        let s = self.sections.get_mut(mid)?;
        if s.subscribers.len() >= MAX_SUBSCRIBERS || s.subscribers.iter().any(|x| x.key == key) {
            return None;
        }
        s.subscribers.push(Subscriber {
            key,
            sender,
            wants_key: s.kind == MediaKind::Video,
        });
        // A new decoder starts at a key frame.
        if s.kind == MediaKind::Video {
            s.keyframe_wanted = true;
        }
        Some(s.kind)
    }

    pub(crate) fn unsubscribe(&mut self, key: SubKey) {
        for s in self.sections.values_mut() {
            s.subscribers.retain(|x| x.key != key);
            s.decode.remove(&key);
        }
    }

    pub(crate) fn keyframe(&mut self, key: SubKey) {
        for s in self.sections.values_mut() {
            if let Some(sub) = s.subscribers.iter_mut().find(|x| x.key == key) {
                sub.wants_key = true;
                s.keyframe_wanted = true;
            }
        }
    }

    pub(crate) fn decode(&mut self, key: SubKey, stats: DecodeStats) {
        for s in self.sections.values_mut() {
            if s.subscribers.iter().any(|x| x.key == key) {
                s.decode.insert(key, stats.clone());
            }
        }
    }

    /// Sends due key frame requests (PLI, or FIR when PLI was not
    /// negotiated).
    pub(crate) fn request_keyframes(&mut self, rtc: &mut Rtc) {
        let now = Instant::now();
        for (mid, s) in &mut self.sections {
            if !s.keyframe_wanted
                || s.last_keyframe_request
                    .is_some_and(|t| now.duration_since(t) < KEYFRAME_EVERY)
            {
                continue;
            }
            let m: str0m::media::Mid = mid.as_str().into();
            let mut api = rtc.direct_api();
            let Some(stream) = api.stream_rx_by_mid(m, None) else {
                // No stream yet (the first frames are key frames anyway):
                // look again later rather than at once.
                s.last_keyframe_request = Some(now);
                continue;
            };
            stream.request_keyframe(KeyframeRequestKind::Pli);
            s.keyframe_wanted = false;
            s.last_keyframe_request = Some(now);
        }
    }

    /// When the next key frame request or source report is due.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.sections
            .values()
            .filter_map(|s| {
                let k = s
                    .keyframe_wanted
                    .then(|| s.last_keyframe_request.map(|t| t + KEYFRAME_EVERY));
                let src = s
                    .sources_dirty
                    .then(|| s.sources_sent.map(|t| t + SOURCES_EVERY));
                [k, src]
                    .into_iter()
                    .flatten()
                    .map(|t| t.unwrap_or_else(Instant::now))
                    .min()
            })
            .min()
    }

    /// A depacketized frame: to the subscribers; events for the renderer.
    pub(crate) fn frame(&mut self, rtc: &mut Rtc, d: MediaData) -> Vec<RtcEvent> {
        let mid = d.mid.to_string();
        let mut out = Vec::new();
        let ssrc = rtc
            .direct_api()
            .stream_rx_by_mid(d.mid, d.rid)
            .map_or(0, |s| *s.ssrc());
        let epoch = self.epoch;
        let Some(s) = self.sections.get_mut(&mid) else {
            return out;
        };
        let pt = *d.pt;
        let Some(&(codec, channels)) = s.codecs.get(&pt) else {
            return out;
        };
        let now_wall = SystemTime::now();
        let keyframe = d.is_keyframe();
        // Statistics.
        let first = **d.seq_range.start();
        let last = **d.seq_range.end();
        s.seq = Some(match s.seq {
            None => (first, last),
            Some((f, h)) => (f.min(first), h.max(last)),
        });
        s.stats.ssrc = ssrc;
        s.stats.pt = Some(pt);
        s.stats.frames_received += 1;
        if keyframe {
            s.stats.key_frames_received += 1;
        }
        s.stats.last_packet_received_ms = epoch_ms(now_wall);
        let rtp32 = d.time.numer() as u32;
        let audio_level = d.ext_vals.audio_level.map(|l| l.unsigned_abs().min(127));
        if let Some(info) = &d.last_sender_info
            && s.last_report != Some(info.ntp_time)
        {
            s.last_report = Some(info.ntp_time);
            let r = s.stats.remote.get_or_insert_with(RemoteOutbound::default);
            r.reports_sent += 1;
            r.packets_sent = u64::from(info.sender_packet_count);
            r.bytes_sent = u64::from(info.sender_octet_count);
            r.remote_timestamp_ms = epoch_ms(info.ntp_time);
        }
        // Sources (RTCRtpReceiver.getSynchronizationSources()).
        s.sources.retain(|x| x.source != ssrc || x.contributing);
        s.sources.insert(
            0,
            SourceInfo {
                source: ssrc,
                contributing: false,
                timestamp_ms: epoch_ms(now_wall),
                rtp_timestamp: rtp32,
                audio_level,
            },
        );
        s.sources.truncate(MAX_SOURCES);
        s.sources_dirty = true;
        if !s.flowing {
            s.flowing = true;
            out.push(RtcEvent::Flowing { mid: mid.clone() });
        }
        if d.data.len() > MAX_FRAME_BYTES {
            return out;
        }
        let frame = MediaFrame {
            codec,
            pt,
            rtp_time: d.time.numer(),
            clock: d.time.frequency().get(),
            channels,
            arrival_us: d.network_time.saturating_duration_since(epoch).as_micros() as u64,
            keyframe,
            contiguous: d.contiguous,
            sender_clock: d
                .last_sender_info
                .as_ref()
                .map(|i| (epoch_us(i.ntp_time), i.rtp_time.numer() as u32)),
            audio_level,
            ssrc,
            data: d.data.to_vec(),
        };
        let mut wants_key = false;
        s.subscribers.retain_mut(|sub| {
            if sub.wants_key {
                if !keyframe {
                    wants_key = true;
                    return true;
                }
                sub.wants_key = false;
            }
            sub.sender
                .send(FromNetwork::Rtc {
                    id: sub.key.1,
                    event: Box::new(RtcEvent::Frame(Box::new(frame.clone()))),
                })
                .is_ok()
        });
        // A gap in video: the decoders need a key frame (Chrome asks
        // when its decoder reports one; the decoders here report too).
        if wants_key || (s.kind == MediaKind::Video && !d.contiguous && !keyframe) {
            s.keyframe_wanted = true;
        }
        out
    }

    /// str0m's periodic receive statistics.
    pub(crate) fn ingress(&mut self, st: &MediaIngressStats) {
        let Some(s) = self.sections.get_mut(&st.mid.to_string()) else {
            return;
        };
        s.stats.packets_received = st.packets;
        s.stats.bytes_received = st.bytes;
        s.stats.header_bytes_received = st.packets * 12;
        s.stats.nack_count = st.nacks;
        s.stats.pli_count = st.plis;
        s.stats.fir_count = st.firs;
        let clock = match s.kind {
            MediaKind::Audio => 48_000,
            MediaKind::Video => 90_000,
        };
        s.stats.jitter_us = u64::from(st.jitter) * 1_000_000 / clock;
        if let Some((first, high)) = s.seq {
            let expected = high.saturating_sub(first) + 1;
            s.stats.packets_lost = expected as i64 - st.packets as i64;
        }
        if let Some(r) = &st.remote {
            let o = s.stats.remote.get_or_insert_with(RemoteOutbound::default);
            o.packets_sent = r.packets;
            o.bytes_sent = r.bytes;
            o.reports_sent = o.reports_sent.max(1);
        }
    }

    /// Source reports that are due (throttled).
    pub(crate) fn due_sources(&mut self) -> Vec<RtcEvent> {
        let now = Instant::now();
        let mut out = Vec::new();
        for (mid, s) in &mut self.sections {
            if s.sources_dirty
                && s.sources_sent
                    .is_none_or(|t| now.duration_since(t) >= SOURCES_EVERY)
            {
                s.sources_dirty = false;
                s.sources_sent = Some(now);
                out.push(RtcEvent::Sources {
                    mid: mid.clone(),
                    sources: s.sources.clone(),
                });
            }
        }
        out
    }

    /// `inbound-rtp` of every section.
    pub(crate) fn stats(&self) -> Vec<InboundStats> {
        let mut v: Vec<InboundStats> = self
            .sections
            .values()
            .map(|s| {
                let mut st = s.stats.clone();
                // The first subscriber's decoder (the element playing it).
                if let Some(d) = s
                    .subscribers
                    .first()
                    .and_then(|sub| s.decode.get(&sub.key))
                    .or_else(|| s.decode.values().next())
                {
                    st.decode = d.clone();
                }
                st
            })
            .collect();
        v.sort_by(|a, b| a.mid.cmp(&b.mid));
        v
    }
}
