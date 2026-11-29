//! Sending media in the network service (`docs/design-webrtc.md` §13).
//!
//! The renderer's sections name our streams ([`MediaSection::send`]); the
//! peer declares them in str0m (`declare_stream_tx`: RTX answers NACKs from
//! str0m's send buffer) and registers one token per sending section
//! ([`RtcEvent::Sender`]). The renderer's media process publishes with the
//! token on its own connection (site lock checked as for subscriptions)
//! and sends encoded frames; str0m packetizes (Opus, VP8, VP9, H.264),
//! paces and sends them. Key frame requests (PLI/FIR) and the bandwidth
//! estimate (TWCC, when negotiated) go back to the publisher as
//! [`RtcEvent::EncoderControl`].
//!
//! [`MediaSection::send`]: crate::rtc_protocol::MediaSection

use std::collections::HashMap;
use std::time::{Duration, Instant};

use str0m::Rtc;
use str0m::bwe::Bitrate;
use str0m::media::{Frequency, MediaTime};
use str0m::stats::MediaEgressStats;
use tokio::sync::mpsc;

use rustomium_ipc::Sender;

use super::media::{PeerInput, SubKey, drop_tokens, register_token};
use crate::protocol::FromNetwork;
use crate::rtc_protocol::{
    EncodeStats, MediaKind, MediaSection, OutFrame, OutboundStats, RemoteInbound, RtcEvent,
    TrackToken,
};
use crate::site_lock::SiteLock;

/// Bitrate an audio sender gets out of the estimate.
const AUDIO_SHARE: u64 = 40_000;
/// Video bitrate bounds (bit/s).
const MIN_VIDEO: u64 = 50_000;
/// The highest video bitrate asked for (Chrome's default maximum for 720p
/// and up).
const MAX_VIDEO: u64 = 2_500_000;
/// The starting estimate (Chrome's: 300 kbit/s).
pub(crate) const START_BITRATE: u64 = 300_000;
/// Estimate changes below this fraction are not passed on.
const CHANGE: f64 = 0.05;

struct Publisher {
    key: SubKey,
    sender: Sender<FromNetwork>,
}

/// A sending section.
struct Section {
    kind: MediaKind,
    ssrc: u32,
    rtx: Option<u32>,
    /// Payload type → clock rate (what the publisher may send).
    pts: HashMap<u8, u32>,
    publisher: Option<Publisher>,
    /// The random RTP time offset of the stream.
    offset: u32,
    stats: OutboundStats,
    /// The bitrate last told to the publisher.
    told: Option<u32>,
}

/// The sending side of one peer connection.
pub(crate) struct Send {
    lock: Option<SiteLock>,
    me: mpsc::UnboundedSender<PeerInput>,
    sections: HashMap<String, Section>,
    tokens: Vec<TrackToken>,
    /// The last estimate (bit/s).
    estimate: Option<u64>,
    /// TWCC was negotiated (the estimate is meaningful).
    twcc: bool,
    last_rtt: HashMap<String, Duration>,
}

impl Drop for Send {
    fn drop(&mut self) {
        drop_tokens(&self.tokens);
        for s in self.sections.values() {
            if let Some(p) = &s.publisher {
                let _ = p.sender.send(FromNetwork::Rtc {
                    id: p.key.1,
                    event: Box::new(RtcEvent::Closed { error: None }),
                });
            }
        }
    }
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    u32::from_le_bytes(b)
}

impl Send {
    pub(crate) fn new(lock: Option<SiteLock>, me: mpsc::UnboundedSender<PeerInput>) -> Send {
        Send {
            lock,
            me,
            sections: HashMap::new(),
            tokens: Vec::new(),
            estimate: None,
            twcc: false,
            last_rtt: HashMap::new(),
        }
    }

    /// Applies the negotiated sections (after the receive side declared
    /// their media in str0m); returns the events for the renderer (new
    /// tokens).
    pub(crate) fn set(&mut self, rtc: &mut Rtc, sections: &[MediaSection]) -> Vec<RtcEvent> {
        let mut out = Vec::new();
        for s in sections {
            let Some(send) = &s.send else {
                // A section that stopped sending keeps its token (a later
                // negotiation may resume it); its publisher idles.
                continue;
            };
            self.twcc |= s
                .codecs
                .iter()
                .any(|c| c.feedback.iter().any(|f| f == "transport-cc"));
            let pts: HashMap<u8, u32> = s.codecs.iter().map(|c| (c.pt, c.clock)).collect();
            let mid: str0m::media::Mid = s.mid.as_str().into();
            let mut api = rtc.direct_api();
            if let Some(sec) = self.sections.get_mut(&s.mid) {
                sec.pts = pts;
                if sec.ssrc != send.ssrc {
                    // A new SSRC for the section (renegotiated identity).
                    api.remove_stream_tx(sec.ssrc.into());
                    api.declare_stream_tx(send.ssrc.into(), send.rtx.map(Into::into), mid, None);
                    sec.ssrc = send.ssrc;
                    sec.rtx = send.rtx;
                    sec.stats.ssrc = send.ssrc;
                    sec.stats.rtx_ssrc = send.rtx;
                }
                continue;
            }
            api.declare_stream_tx(send.ssrc.into(), send.rtx.map(Into::into), mid, None);
            let token = register_token(self.lock.clone(), self.me.clone(), &s.mid, s.kind, true);
            self.tokens.push(token);
            self.sections.insert(
                s.mid.clone(),
                Section {
                    kind: s.kind,
                    ssrc: send.ssrc,
                    rtx: send.rtx,
                    pts,
                    publisher: None,
                    offset: random_u32(),
                    stats: OutboundStats {
                        mid: s.mid.clone(),
                        kind: Some(s.kind),
                        ssrc: send.ssrc,
                        rtx_ssrc: send.rtx,
                        ..OutboundStats::default()
                    },
                    told: None,
                },
            );
            out.push(RtcEvent::Sender {
                mid: s.mid.clone(),
                token,
            });
        }
        out
    }

    /// The target bitrate of a section from the estimate.
    fn share(&self, kind: MediaKind) -> u32 {
        let video = self
            .sections
            .values()
            .filter(|s| s.kind == MediaKind::Video && s.publisher.is_some())
            .count()
            .max(1) as u64;
        let audio = self
            .sections
            .values()
            .filter(|s| s.kind == MediaKind::Audio && s.publisher.is_some())
            .count() as u64;
        let estimate = if self.twcc {
            self.estimate.unwrap_or(START_BITRATE)
        } else {
            // No feedback: a fixed rate (Chrome without BWE starts here
            // and REMB, if the remote sends it, raises it).
            self.estimate.unwrap_or(1_000_000)
        };
        match kind {
            MediaKind::Audio => AUDIO_SHARE.min(estimate) as u32,
            MediaKind::Video => (estimate.saturating_sub(audio * AUDIO_SHARE) / video)
                .clamp(MIN_VIDEO, MAX_VIDEO) as u32,
        }
    }

    fn control(&mut self, mid: &str, keyframe: bool) {
        let Some(kind) = self.sections.get(mid).map(|s| s.kind) else {
            return;
        };
        let bitrate = self.share(kind);
        let Some(s) = self.sections.get_mut(mid) else {
            return;
        };
        let Some(p) = &s.publisher else { return };
        let changed = s
            .told
            .is_none_or(|t| (f64::from(t) - f64::from(bitrate)).abs() > f64::from(t) * CHANGE);
        if keyframe || changed {
            s.told = Some(bitrate);
            let _ = p.sender.send(FromNetwork::Rtc {
                id: p.key.1,
                event: Box::new(RtcEvent::EncoderControl { bitrate, keyframe }),
            });
        }
    }

    /// A publisher for `mid`: `Some(kind)` if it took the section.
    pub(crate) fn publish(
        &mut self,
        key: SubKey,
        sender: Sender<FromNetwork>,
        mid: &str,
    ) -> Option<MediaKind> {
        let s = self.sections.get_mut(mid)?;
        // A newer publisher replaces the old one (replaceTrack restarts
        // the media process's sender).
        if let Some(old) = s.publisher.replace(Publisher { key, sender })
            && old.key != key
        {
            {
                let _ = old.sender.send(FromNetwork::Rtc {
                    id: old.key.1,
                    event: Box::new(RtcEvent::Closed { error: None }),
                });
            }
        }
        s.told = None;
        Some(s.kind)
    }

    /// After a new publisher was told it is subscribed: everyone's share
    /// changed, and the new one starts with a key frame.
    pub(crate) fn announce(&mut self, mid: &str) {
        let mids: Vec<String> = self.sections.keys().cloned().collect();
        for m in mids {
            self.control(&m, m == mid);
        }
    }

    pub(crate) fn unpublish(&mut self, key: SubKey) {
        for s in self.sections.values_mut() {
            if s.publisher.as_ref().is_some_and(|p| p.key == key) {
                s.publisher = None;
            }
        }
    }

    /// Writes a publisher's frame into its section's stream.
    pub(crate) fn frame(&mut self, rtc: &mut Rtc, key: SubKey, f: OutFrame) {
        let Some((mid, s)) = self
            .sections
            .iter_mut()
            .find(|(_, s)| s.publisher.as_ref().is_some_and(|p| p.key == key))
        else {
            return;
        };
        let Some(&clock) = s.pts.get(&f.pt) else {
            return;
        };
        let m: str0m::media::Mid = mid.as_str().into();
        let Some(mut w) = rtc.writer(m) else {
            // Not connected yet: dropped, as a browser does.
            return;
        };
        if let Some(level) = f.audio_level {
            w = w.audio_level(-(level.min(127) as i8), level < 127);
        }
        let clock = match Frequency::new(clock) {
            Some(c) => c,
            None => return,
        };
        let rtp = u64::from(f.rtp_time.wrapping_add(s.offset));
        if w.write(
            f.pt.into(),
            Instant::now(),
            MediaTime::new(rtp, clock),
            f.data,
        )
        .is_ok()
        {
            s.stats.pt = Some(f.pt);
            s.stats.frames_sent += 1;
        }
    }

    pub(crate) fn encode(&mut self, key: SubKey, stats: EncodeStats) {
        for s in self.sections.values_mut() {
            if s.publisher.as_ref().is_some_and(|p| p.key == key) {
                s.stats.encode = stats.clone();
            }
        }
    }

    /// A key frame request (PLI/FIR) for `mid`.
    pub(crate) fn keyframe_request(&mut self, mid: &str) {
        self.control(mid, true);
    }

    /// A new bandwidth estimate.
    pub(crate) fn estimate(&mut self, bitrate: Bitrate) {
        self.estimate = Some(bitrate.as_u64());
        let mids: Vec<String> = self.sections.keys().cloned().collect();
        for m in mids {
            self.control(&m, false);
        }
    }

    /// The estimate, for `availableOutgoingBitrate`.
    pub(crate) fn available(&self) -> Option<u64> {
        if self.twcc { self.estimate } else { None }
    }

    /// Whether any section sends with TWCC (BWE wanted).
    pub(crate) fn wants_bwe(&self) -> bool {
        self.twcc && !self.sections.is_empty()
    }

    /// str0m's periodic send statistics.
    pub(crate) fn egress(&mut self, st: &MediaEgressStats) {
        let mid = st.mid.to_string();
        let Some(s) = self.sections.get_mut(&mid) else {
            return;
        };
        s.stats.packets_sent = st.packets;
        s.stats.header_bytes_sent = st.packets * 12;
        s.stats.bytes_sent = st.bytes.saturating_sub(s.stats.header_bytes_sent);
        s.stats.nack_count = st.nacks;
        s.stats.pli_count = st.plis;
        s.stats.fir_count = st.firs;
        let clock = match s.kind {
            MediaKind::Audio => 48_000,
            MediaKind::Video => 90_000,
        };
        if st.remote.is_some() || st.rtt.is_some() || st.loss.is_some() {
            let r = s.stats.remote.get_or_insert_with(RemoteInbound::default);
            if let Some(remote) = &st.remote {
                r.packets_lost = remote.packets_lost as i64;
                r.jitter_us = u64::from(remote.jitter) * 1_000_000 / clock;
                r.reports_received += 1;
            }
            if let Some(loss) = st.loss {
                r.fraction_lost_milli = (loss.clamp(0.0, 1.0) * 1000.0) as u32;
            }
            if let Some(rtt) = st.rtt
                && self.last_rtt.get(&mid) != Some(&rtt)
            {
                self.last_rtt.insert(mid.clone(), rtt);
                r.round_trip_time_us = Some(rtt.as_micros() as u64);
                r.total_round_trip_time_us += rtt.as_micros() as u64;
                r.round_trip_time_measurements += 1;
            }
        }
    }

    /// `outbound-rtp` of every sending section.
    pub(crate) fn stats(&self) -> Vec<OutboundStats> {
        let mut v: Vec<OutboundStats> = self.sections.values().map(|s| s.stats.clone()).collect();
        v.sort_by(|a, b| a.mid.cmp(&b.mid));
        v
    }
}
