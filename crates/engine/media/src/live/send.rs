//! Senders (WebRTC v3, docs/design-webrtc.md §13.1): each `RTCRtpSender`
//! with a local track gets a thread here that takes the capture source's
//! frames from this process's hub, scales and encodes them (Opus; VP8 and
//! VP9 through libvpx; H.264 through the OS encoder) and publishes them on
//! this process's own site-locked network connection with the sending
//! section's token. The network service answers with the bitrate to use
//! (its bandwidth estimate's share) and key frame requests (PLI/FIR).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rustomium_net::rtc_protocol::{
    EncodeStats, MediaKind, OutFrame, RtcCommand, RtcEvent, TrackToken,
};
use rustomium_net::{NetClient, RtcHandle};

use crate::capture::hub::{Hub, LocalFrame};
use crate::protocol::{RendererToMedia, SendCodec, SendEncoding};

/// Encoder statistics to the network service.
const STATS_EVERY: Duration = Duration::from_secs(1);

/// What a sender thread is told.
enum SIn {
    /// A frame of the current source (its generation).
    Frame(u64, LocalFrame),
    /// The renderer changed the source, enabled flag, codecs or encoding.
    Update(Box<Config>),
    /// The network service: bitrate and key frame.
    Control {
        bitrate: u32,
        keyframe: bool,
    },
    /// The publication ended (the peer connection closed).
    Closed,
    Stop,
}

#[derive(Clone)]
struct Config {
    kind: MediaKind,
    source: Option<u64>,
    enabled: bool,
    codecs: Vec<SendCodec>,
    encoding: SendEncoding,
    track_id: String,
}

struct SenderHandle {
    token: TrackToken,
    tx: mpsc::Sender<SIn>,
}

/// The renderer's senders in this process.
#[derive(Default)]
pub(crate) struct Senders {
    map: HashMap<u64, SenderHandle>,
}

impl Senders {
    /// Handles a sender command; any other command is given back.
    pub(crate) fn command(
        &mut self,
        msg: RendererToMedia,
        net: Option<&NetClient>,
        hub: &Arc<Hub>,
    ) -> Option<RendererToMedia> {
        match msg {
            RendererToMedia::Send {
                sender,
                token,
                kind,
                source,
                enabled,
                codecs,
                encoding,
                track_id,
            } => {
                let config = Config {
                    kind,
                    source,
                    enabled,
                    codecs,
                    encoding,
                    track_id,
                };
                if let Some(h) = self.map.get(&sender)
                    && h.token == token
                {
                    let _ = h.tx.send(SIn::Update(Box::new(config)));
                    return None;
                }
                if self.map.len() >= crate::protocol::MAX_SENDERS && !self.map.contains_key(&sender)
                {
                    return None;
                }
                if let Some(old) = self.map.remove(&sender) {
                    let _ = old.tx.send(SIn::Stop);
                }
                if let Some(net) = net {
                    let tx = start(net, token, config, hub.clone());
                    self.map.insert(sender, SenderHandle { token, tx });
                }
                None
            }
            RendererToMedia::StopSend { sender } => {
                if let Some(h) = self.map.remove(&sender) {
                    let _ = h.tx.send(SIn::Stop);
                }
                None
            }
            // The renderer's own sources (Web Audio stream destinations).
            RendererToMedia::PushSource { source } => {
                hub.add_pushed(source, crate::protocol::MAX_PUSHED_SOURCES);
                None
            }
            RendererToMedia::SourceAudio { source, samples } => {
                hub.push(source, &samples);
                None
            }
            RendererToMedia::PushVideo { source } => {
                hub.add_pushed_video(source, crate::protocol::MAX_PUSHED_SOURCES);
                None
            }
            RendererToMedia::SourceVideo {
                source,
                width,
                height,
                data,
            } => {
                hub.push_video(source, width, height, data);
                None
            }
            RendererToMedia::EndSource { source } => {
                hub.remove_pushed(source);
                None
            }
            other => Some(other),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        for (_, h) in self.map.drain() {
            let _ = h.tx.send(SIn::Stop);
        }
    }
}

fn start(net: &NetClient, token: TrackToken, config: Config, hub: Arc<Hub>) -> mpsc::Sender<SIn> {
    let (tx, rx) = mpsc::channel();
    let events = tx.clone();
    let handle = Arc::new(net.open_rtc(
        Arc::new(move |e| match e {
            RtcEvent::EncoderControl { bitrate, keyframe } => {
                let _ = events.send(SIn::Control { bitrate, keyframe });
            }
            RtcEvent::Closed { .. } => {
                let _ = events.send(SIn::Closed);
            }
            _ => {}
        }),
        false,
    ));
    handle.send(RtcCommand::Publish { token });
    let me = tx.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-media-sender".into())
        .spawn(move || Sender::new(config, handle, hub, me).run(&rx));
    tx
}

/// A source subscription's forwarder (stopped when the source changes).
struct Subscription {
    stop: Arc<AtomicBool>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn subscribe(
    hub: &Hub,
    source: u64,
    generation: u64,
    tx: mpsc::Sender<SIn>,
) -> Option<Subscription> {
    let frames = hub.subscribe(source)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-media-sender-source".into())
        .spawn(move || {
            while let Ok(f) = frames.recv() {
                if flag.load(Ordering::Acquire) || tx.send(SIn::Frame(generation, f)).is_err() {
                    return;
                }
            }
        });
    Some(Subscription { stop })
}

struct Sender {
    config: Config,
    handle: Arc<RtcHandle>,
    hub: Arc<Hub>,
    me: mpsc::Sender<SIn>,
    generation: u64,
    subscription: Option<Subscription>,
    bitrate: u32,
    keyframe: bool,
    closed: bool,
    #[cfg(feature = "native")]
    encoder: Option<enc::Encoder>,
    stats: EncodeStats,
    last_stats: Instant,
    /// Frames sent and when (frame rate over the last second).
    recent: std::collections::VecDeque<Instant>,
    source_recent: std::collections::VecDeque<Instant>,
    /// The last frame sent (`maxFramerate`).
    last_sent: Option<Instant>,
    /// Audio waiting for a whole 20 ms frame, and its first sample index.
    pcm: Vec<f32>,
    pcm_start: Option<u64>,
    bad: u32,
}

impl Sender {
    fn new(config: Config, handle: Arc<RtcHandle>, hub: Arc<Hub>, me: mpsc::Sender<SIn>) -> Sender {
        let mut s = Sender {
            config,
            handle,
            hub,
            me,
            generation: 0,
            subscription: None,
            bitrate: 0,
            keyframe: true,
            closed: false,
            #[cfg(feature = "native")]
            encoder: None,
            stats: EncodeStats {
                active: true,
                quality_limitation: "none".into(),
                ..EncodeStats::default()
            },
            last_stats: Instant::now(),
            recent: std::collections::VecDeque::new(),
            source_recent: std::collections::VecDeque::new(),
            last_sent: None,
            pcm: Vec::new(),
            pcm_start: None,
            bad: 0,
        };
        s.resubscribe();
        s
    }

    fn resubscribe(&mut self) {
        self.generation += 1;
        self.subscription = self
            .config
            .source
            .and_then(|id| subscribe(&self.hub, id, self.generation, self.me.clone()));
        self.pcm.clear();
        self.pcm_start = None;
        self.keyframe = true;
    }

    fn run(mut self, rx: &mpsc::Receiver<SIn>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(SIn::Frame(g, f)) if g == self.generation => self.frame(f),
                Ok(SIn::Frame(..)) => {}
                Ok(SIn::Update(c)) => {
                    let source_changed = c.source != self.config.source;
                    self.config = *c;
                    self.stats.active = self.config.encoding.active;
                    if source_changed {
                        self.resubscribe();
                    }
                }
                Ok(SIn::Control { bitrate, keyframe }) => {
                    self.bitrate = bitrate;
                    self.keyframe |= keyframe;
                }
                Ok(SIn::Closed) => self.closed = true,
                Ok(SIn::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            self.periodic();
        }
    }

    /// The bitrate to encode at: the service's share, capped by
    /// `maxBitrate`.
    fn target(&self) -> u32 {
        let default = match self.config.kind {
            MediaKind::Audio => 32_000,
            MediaKind::Video => 300_000,
        };
        let b = if self.bitrate == 0 {
            default
        } else {
            self.bitrate
        };
        match self.config.encoding.max_bitrate {
            Some(m) if m > 0 => b.min(m),
            _ => b,
        }
    }

    fn frame(&mut self, f: LocalFrame) {
        let now = Instant::now();
        self.source_recent.push_back(now);
        match &f {
            LocalFrame::Audio(pcm, _) => {
                let duration = pcm.len() as f64 / 48_000.0;
                let peak = pcm.iter().fold(0f32, |m, v| m.max(v.abs())).min(1.0);
                self.stats.source_audio_level = (f64::from(peak) * 32767.0) as u32;
                self.stats.source_total_audio_energy_e9 +=
                    (f64::from(peak) * f64::from(peak) * duration * 1e9) as u64;
                self.stats.source_total_samples_duration_us += (duration * 1e6) as u64;
            }
            LocalFrame::Video(v) => {
                self.stats.source_width = v.info.width;
                self.stats.source_height = v.info.height;
                self.stats.source_frames += 1;
            }
        }
        if self.closed || !self.config.encoding.active {
            return;
        }
        #[cfg(feature = "native")]
        self.encode(f);
        #[cfg(not(feature = "native"))]
        let _ = f;
    }

    fn send(&mut self, frame: OutFrame) {
        self.recent.push_back(Instant::now());
        self.handle.send(RtcCommand::SendFrame(Box::new(frame)));
    }

    fn periodic(&mut self) {
        let now = Instant::now();
        for q in [&mut self.recent, &mut self.source_recent] {
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1))
            {
                q.pop_front();
            }
        }
        if now.duration_since(self.last_stats) < STATS_EVERY {
            return;
        }
        self.last_stats = now;
        if self.config.kind == MediaKind::Video {
            self.stats.frames_per_second_milli = (self.recent.len() * 1000) as u32;
            self.stats.source_fps_milli = (self.source_recent.len() * 1000) as u32;
        }
        self.stats.target_bitrate = self.target();
        self.stats.track_identifier = self.config.track_id.chars().take(64).collect();
        self.handle
            .send(RtcCommand::ReportEncode(Box::new(self.stats.clone())));
    }
}

/// The `ssrc-audio-level` of samples (0–127, -dBov).
fn audio_level(pcm: &[f32]) -> u8 {
    if pcm.is_empty() {
        return 127;
    }
    let rms = (pcm.iter().map(|v| v * v).sum::<f32>() / pcm.len() as f32).sqrt();
    if rms <= 0.0 {
        return 127;
    }
    (-20.0 * rms.log10()).clamp(0.0, 127.0) as u8
}

/// Downscales an I420 picture by an integer-free factor (area average of
/// the covered source pixels; box filter).
pub(crate) fn scale_i420(src: &[u8], (sw, sh): (u32, u32), (dw, dh): (u32, u32)) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let (scw, sch, dcw, dch) = (
        sw.div_ceil(2),
        sh.div_ceil(2),
        dw.div_ceil(2),
        dh.div_ceil(2),
    );
    let mut out = vec![0u8; dw * dh + 2 * dcw * dch];
    let plane = |src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize| {
        for y in 0..dh {
            let y0 = y * sh / dh;
            let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
            for x in 0..dw {
                let x0 = x * sw / dw;
                let x1 = ((x + 1) * sw / dw).max(x0 + 1).min(sw);
                let mut sum = 0u32;
                for yy in y0..y1 {
                    for xx in x0..x1 {
                        sum += u32::from(src[yy * sw + xx]);
                    }
                }
                dst[y * dw + x] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
            }
        }
    };
    let (dy, drest) = out.split_at_mut(dw * dh);
    let (du, dv) = drest.split_at_mut(dcw * dch);
    let sy = &src[..sw * sh];
    let su = &src[sw * sh..sw * sh + scw * sch];
    let sv = &src[sw * sh + scw * sch..sw * sh + 2 * scw * sch];
    plane(sy, sw, sh, dy, dw, dh);
    plane(su, scw, sch, du, dcw, dch);
    plane(sv, scw, sch, dv, dcw, dch);
    out
}

/// The size a picture is encoded at: `scaleResolutionDownBy`, then halved
/// while the bitrate is far below what the size needs (Chrome's
/// resolution-first degradation), even sides, at least 16.
fn encode_size(src: (u32, u32), scale: f64, bitrate: u32) -> ((u32, u32), bool) {
    let even = |v: f64| ((v as u32) & !1).max(16);
    let mut w = f64::from(src.0) / scale.max(1.0);
    let mut h = f64::from(src.1) / scale.max(1.0);
    let mut limited = false;
    // About 0.08 bit per pixel at 30 fps is the least that looks right.
    while w * h * 30.0 * 0.04 > f64::from(bitrate) && w > 160.0 {
        w /= 2.0;
        h /= 2.0;
        limited = true;
    }
    (
        (
            even(w).min(src.0 & !1).max(2),
            even(h).min(src.1 & !1).max(2),
        ),
        limited,
    )
}

#[cfg(feature = "native")]
mod enc {
    //! The encoders (native codecs).

    use rustomium_media_native::opus_enc::{FRAME_SAMPLES, OpusEncoder, OpusEncoderConfig};
    use rustomium_media_native::os::OsH264Encoder;
    use rustomium_media_native::vpx::VpxCodec;
    use rustomium_media_native::vpx_enc::{EncodedVideo, I420, VpxEncoder};

    pub(super) enum Encoder {
        Opus {
            pt: u8,
            enc: OpusEncoder,
        },
        Vpx {
            pt: u8,
            enc: VpxEncoder,
        },
        H264 {
            pt: u8,
            enc: Box<OsH264Encoder>,
            /// The last SPS and PPS (repeated before key frames that lack
            /// them).
            params: Vec<u8>,
        },
    }

    pub(super) const OPUS_FRAME: usize = FRAME_SAMPLES;

    impl Encoder {
        pub(super) fn pt(&self) -> u8 {
            match self {
                Encoder::Opus { pt, .. } | Encoder::Vpx { pt, .. } | Encoder::H264 { pt, .. } => {
                    *pt
                }
            }
        }

        pub(super) fn implementation(&self) -> &'static str {
            match self {
                Encoder::Opus { .. } => "libopus",
                Encoder::Vpx { .. } => "libvpx",
                Encoder::H264 { .. } => "MediaFoundationVideoEncodeAccelerator",
            }
        }

        pub(super) fn size(&self) -> Option<(u32, u32)> {
            match self {
                Encoder::Opus { .. } => None,
                Encoder::Vpx { enc, .. } => Some(enc.size()),
                Encoder::H264 { enc, .. } => Some(enc.size()),
            }
        }

        pub(super) fn set_bitrate(&mut self, b: u32) {
            match self {
                Encoder::Opus { enc, .. } => enc.set_bitrate(b),
                Encoder::Vpx { enc, .. } => enc.set_bitrate(b),
                Encoder::H264 { enc, .. } => enc.set_bitrate(b),
            }
        }

        /// An audio encoder for the first codec of `codecs` it supports.
        pub(super) fn audio(
            codecs: &[crate::protocol::SendCodec],
            bitrate: u32,
        ) -> Option<Encoder> {
            let c = codecs
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case("opus"))?;
            let fec = c
                .fmtp
                .as_deref()
                .is_some_and(|f| f.contains("useinbandfec=1"));
            let enc = OpusEncoder::new(OpusEncoderConfig {
                channels: 1,
                bitrate,
                fec,
                dtx: c.fmtp.as_deref().is_some_and(|f| f.contains("usedtx=1")),
                music: false,
            })
            .ok()?;
            Some(Encoder::Opus { pt: c.pt, enc })
        }

        /// A video encoder for `size` and the first codec of `codecs` it
        /// supports.
        pub(super) fn video(
            codecs: &[crate::protocol::SendCodec],
            size: (u32, u32),
            bitrate: u32,
        ) -> Option<Encoder> {
            let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
            for c in codecs {
                let name = c.name.to_ascii_lowercase();
                let fmtp = c.fmtp.as_deref().unwrap_or("");
                let made = match name.as_str() {
                    "vp8" => VpxEncoder::new(VpxCodec::Vp8, size.0, size.1, bitrate, cores.min(4))
                        .ok()
                        .map(|enc| Encoder::Vpx { pt: c.pt, enc }),
                    // Profile 0 only (Chrome sends profile 0).
                    "vp9" if !fmtp.contains("profile-id=") || fmtp.contains("profile-id=0") => {
                        VpxEncoder::new(VpxCodec::Vp9, size.0, size.1, bitrate, cores.min(4))
                            .ok()
                            .map(|enc| Encoder::Vpx { pt: c.pt, enc })
                    }
                    "h264"
                        if fmtp.contains("packetization-mode=1")
                            && crate::caps::os_codecs().h264 =>
                    {
                        OsH264Encoder::new(size.0, size.1, bitrate, 30)
                            .ok()
                            .map(|enc| Encoder::H264 {
                                pt: c.pt,
                                enc: Box::new(enc),
                                params: Vec::new(),
                            })
                    }
                    _ => None,
                };
                if made.is_some() {
                    return made;
                }
            }
            None
        }

        pub(super) fn encode_audio(&mut self, pcm: &[f32]) -> Option<Vec<u8>> {
            match self {
                Encoder::Opus { enc, .. } => enc.encode(pcm).ok(),
                _ => None,
            }
        }

        pub(super) fn encode_video(
            &mut self,
            data: &[u8],
            size: (u32, u32),
            pts_us: i64,
            keyframe: bool,
        ) -> Result<Vec<EncodedVideo>, String> {
            let (w, h) = (size.0 as usize, size.1 as usize);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            if data.len() < w * h + 2 * cw * ch {
                return Err("short picture".into());
            }
            let pic = I420 {
                width: size.0,
                height: size.1,
                y: (&data[..w * h], w),
                u: (&data[w * h..w * h + cw * ch], cw),
                v: (&data[w * h + cw * ch..w * h + 2 * cw * ch], cw),
            };
            match self {
                Encoder::Vpx { enc, .. } => enc
                    .encode(&pic, pts_us * 9 / 100, 3000, keyframe)
                    .map_err(|e| e.to_string()),
                Encoder::H264 { enc, params, .. } => {
                    let mut out = enc
                        .encode(&pic, pts_us, 33_333, keyframe)
                        .map_err(|e| e.to_string())?;
                    for f in &mut out {
                        let units = nal_units(&f.data);
                        let has_params = units.iter().any(|u| matches!(u[0] & 0x1f, 7 | 8));
                        if has_params {
                            params.clear();
                            for u in units.iter().filter(|u| matches!(u[0] & 0x1f, 7 | 8)) {
                                params.extend_from_slice(&[0, 0, 0, 1]);
                                params.extend_from_slice(u);
                            }
                        }
                        let idr = units.iter().any(|u| u[0] & 0x1f == 5);
                        f.keyframe |= idr;
                        if idr && !has_params && !params.is_empty() {
                            let mut d = params.clone();
                            d.extend_from_slice(&f.data);
                            f.data = d;
                        }
                    }
                    Ok(out)
                }
                Encoder::Opus { .. } => Err("not a video encoder".into()),
            }
        }
    }

    /// The NAL units of an Annex B access unit (without start codes).
    pub(super) fn nal_units(data: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut out = Vec::new();
        for (k, &s) in starts.iter().enumerate() {
            let mut end = starts.get(k + 1).map_or(data.len(), |n| n - 3);
            while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
                end -= 1;
            }
            if end > s {
                out.push(&data[s..end]);
            }
        }
        out
    }
}

#[cfg(feature = "native")]
impl Sender {
    fn encode(&mut self, f: LocalFrame) {
        match f {
            LocalFrame::Audio(pcm, index) => self.encode_audio(&pcm, index),
            LocalFrame::Video(v) => self.encode_video(&v),
        }
    }

    fn encode_audio(&mut self, pcm: &[f32], index: u64) {
        if self.config.kind != MediaKind::Audio {
            return;
        }
        let target = self.target();
        if self.encoder.is_none() {
            self.encoder = enc::Encoder::audio(&self.config.codecs, target);
            if let Some(e) = &self.encoder {
                self.stats.encoder_implementation = e.implementation().into();
            }
        }
        if let Some(e) = &mut self.encoder {
            e.set_bitrate(target);
        }
        if self.pcm_start.is_none() {
            self.pcm_start = Some(index);
        }
        if self.config.enabled {
            self.pcm.extend_from_slice(pcm);
        } else {
            // A disabled track sends silence.
            self.pcm.extend(std::iter::repeat_n(0.0, pcm.len()));
        }
        while self.pcm.len() >= enc::OPUS_FRAME {
            let frame: Vec<f32> = self.pcm.drain(..enc::OPUS_FRAME).collect();
            let start = self.pcm_start.unwrap_or(0);
            self.pcm_start = Some(start + enc::OPUS_FRAME as u64);
            let started = Instant::now();
            let Some(e) = &mut self.encoder else { return };
            let pt = e.pt();
            let Some(packet) = e.encode_audio(&frame) else {
                continue;
            };
            self.stats.total_encode_time_us += started.elapsed().as_micros() as u64;
            self.stats.samples_encoded += enc::OPUS_FRAME as u64;
            self.stats.frames_encoded += 1;
            let level = audio_level(&frame);
            self.send(OutFrame {
                pt,
                rtp_time: start as u32,
                keyframe: false,
                audio_level: Some(level),
                data: packet,
            });
        }
    }

    fn encode_video(&mut self, v: &crate::ring::video::VideoFrame) {
        if self.config.kind != MediaKind::Video {
            return;
        }
        let now = Instant::now();
        if let (Some(max), Some(last)) = (self.config.encoding.max_framerate, self.last_sent)
            && max > 0.0
            && now.duration_since(last).as_secs_f64() < 1.0 / max * 0.9
        {
            return;
        }
        if self.config.encoding.max_framerate == Some(0.0) {
            return;
        }
        let src = (v.info.width, v.info.height);
        let target = self.target();
        // `maintain-resolution`: the bitrate never shrinks the picture.
        let sizing = if self.config.encoding.maintain_resolution {
            u32::MAX
        } else {
            target
        };
        let (size, limited) = encode_size(src, self.config.encoding.scale_down, sizing);
        self.stats.quality_limitation = if limited { "bandwidth" } else { "none" }.into();
        if self.encoder.as_ref().and_then(enc::Encoder::size) != Some(size) {
            self.encoder = enc::Encoder::video(&self.config.codecs, size, target);
            self.keyframe = true;
            match &self.encoder {
                Some(e) => self.stats.encoder_implementation = e.implementation().into(),
                None => {
                    if self.bad == 0 {
                        eprintln!("rustomium: media: no encoder for the negotiated video codecs");
                    }
                    self.bad += 1;
                    return;
                }
            }
        }
        let Some(e) = &mut self.encoder else { return };
        e.set_bitrate(target);
        let pt = e.pt();
        let mut data = if size == src {
            v.data.clone()
        } else {
            scale_i420(&v.data, src, size)
        };
        if !self.config.enabled {
            let y = (size.0 * size.1) as usize;
            data[..y].fill(16);
            data[y..].fill(128);
        }
        let started = Instant::now();
        let keyframe = std::mem::take(&mut self.keyframe);
        let out = match e.encode_video(&data, size, v.info.pts_us, keyframe) {
            Ok(o) => o,
            Err(err) => {
                self.bad += 1;
                if self.bad <= 3 {
                    eprintln!("rustomium: media: video encode error: {err}");
                }
                self.keyframe = true;
                return;
            }
        };
        self.stats.total_encode_time_us += started.elapsed().as_micros() as u64;
        let rtp = (v.info.pts_us.max(0) as u64 * 9 / 100) as u32;
        for f in out {
            self.stats.frames_encoded += 1;
            if f.keyframe {
                self.stats.key_frames_encoded += 1;
            }
            self.stats.frame_width = size.0;
            self.stats.frame_height = size.1;
            self.last_sent = Some(now);
            self.send(OutFrame {
                pt,
                rtp_time: rtp,
                keyframe: f.keyframe,
                audio_level: None,
                data: f.data,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_halves_and_averages() {
        let (w, h) = (4u32, 4u32);
        let mut src = vec![0u8; 16 + 8];
        for (i, v) in src.iter_mut().take(16).enumerate() {
            *v = if i % 2 == 0 { 100 } else { 200 };
        }
        src[16..].fill(128);
        let out = scale_i420(&src, (w, h), (2, 2));
        assert_eq!(out.len(), 4 + 2);
        assert!(out[..4].iter().all(|v| *v == 150));
        assert!(out[4..].iter().all(|v| *v == 128));
    }

    #[test]
    fn sizes_follow_scale_and_bitrate() {
        assert_eq!(encode_size((640, 480), 1.0, 1_000_000), ((640, 480), false));
        assert_eq!(encode_size((640, 480), 2.0, 1_000_000), ((320, 240), false));
        let ((w, _), limited) = encode_size((1280, 720), 1.0, 100_000);
        assert!(limited && w < 1280);
        assert_eq!(audio_level(&[0.0; 10]), 127);
        assert!(audio_level(&[0.5; 10]) < 10);
    }

    #[cfg(feature = "native")]
    #[test]
    fn nal_units_are_split() {
        let d = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        let u = enc::nal_units(&d);
        assert_eq!(u, vec![&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 9]]);
    }
}
