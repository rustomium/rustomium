//! A player's video thread (docs/design-media.md §5.3, §5.4): decodes the
//! queued packets a few frames ahead, converts the pictures to the frame
//! ring's layout and presents each frame when the media clock reaches it.
//!
//! Pacing: a frame is written into the ring when its time comes (within
//! [`LEAD`]), so the ring never holds more than one frame ahead of the
//! clock and the compositor simply shows the newest frame. Frames already
//! over when decoded, and frames overtaken by a newer due frame, are dropped
//! and counted; when the next packet to decode is more than
//! [`SKIP_BEHIND`] late and a keyframe is queued after it, the packets up to
//! that keyframe are dropped (counted) instead of decoded.
//!
//! *Targets* show one particular frame as soon as it is decoded, whatever
//! the clock does: after a seek (the frame at the seek target; the earlier
//! frames since the keyframe are decoded and discarded), at the start of a
//! load (the first frame, so a paused element shows a picture), and when
//! the page becomes visible again (catching up with the running clock from
//! the kept packets since the last keyframe).
//!
//! *Resting*: after [`REST_AFTER`] without playing (paused, ended, hidden)
//! the thread gives up its decoder and the frames decoded ahead, which take
//! hundreds of megabytes for a large video. The picture stays (it is in the
//! ring), and playing on starts like becoming visible again; a seek starts
//! from a keyframe anyway.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustomium_media_native::OsCodec;
use rustomium_media_native::av1::Av1Decoder;
use rustomium_media_native::os::OsVideoDecoder;
use rustomium_media_native::video::{Picture, VideoError};
use rustomium_media_native::vpx::{VpxCodec, VpxDecoder};

use super::picture::{color_of, ring_format, to_ring_layout};
use super::{
    DECODED_AHEAD, Flush, Frame, GOP_MAX_BYTES, MediaClock, Now, SKIP_BEHIND, VItem, VideoOut,
    VideoShared, VideoState,
};
use crate::decode::DecodeError;
use crate::demux::avc::{NalCodec, NalConfig};
use crate::demux::{Packet, TrackInfo, VideoCodec};
use crate::player::{DecoderNote, Note};
use crate::ring::video::{ColorInfo, MAX_SIDE};

/// A frame is presented this early (the thread wakes with some jitter).
const LEAD: f64 = 0.004;
/// Frame duration assumed until two frames show the real one.
const DEFAULT_FRAME: f64 = 1.0 / 30.0;
/// Consecutive undecodable packets before giving up (`MEDIA_ERR_DECODE`).
const MAX_BAD: u32 = 16;
/// Packets remembered as in the decoder (more than any decoder's
/// reordering depth: H.264 holds at most 16 frames).
const MAX_INFLIGHT: usize = 32;
/// A video that has not played for this long rests (see the module docs).
const REST_AFTER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// Longest sleep while frames are pending (a bound on missed wake-ups).
const MAX_SLEEP: Duration = Duration::from_millis(250);

/// A video decoder: a bundled one, or an OS decoder (H.264, HEVC) fed
/// Annex B access units converted from the container's samples.
pub(crate) enum Decoder {
    Vpx(VpxDecoder),
    Av1(Av1Decoder),
    Os {
        decoder: OsVideoDecoder,
        /// The track's `avcC`/`hvcC` (`None`: parameter sets in band,
        /// samples with 4-byte lengths).
        config: NalConfig,
        /// The converted access unit.
        scratch: Vec<u8>,
    },
}

/// The OS decoder's codec for a container codec.
fn os_codec(codec: VideoCodec) -> Option<OsCodec> {
    match codec {
        VideoCodec::H264 => Some(OsCodec::H264),
        VideoCodec::Hevc => Some(OsCodec::Hevc),
        _ => None,
    }
}

/// The parameter-set record of an H.264/HEVC track (an empty record:
/// parameter sets in band, 4-byte lengths).
fn nal_config(codec: VideoCodec, private: &[u8]) -> Result<NalConfig, VideoError> {
    if private.is_empty() {
        return Ok(NalConfig {
            codec: if codec == VideoCodec::Hevc {
                NalCodec::Hevc
            } else {
                NalCodec::H264
            },
            profile: 0,
            level: 0,
            nal_length_size: 4,
            parameter_sets: Vec::new(),
        });
    }
    let parsed = match codec {
        VideoCodec::Hevc => NalConfig::parse_hvcc(private),
        _ => NalConfig::parse_avcc(private),
    };
    parsed.map_err(|e| VideoError::Init(e.to_string()))
}

impl Decoder {
    /// A decoder for `codec` with a thread count suited to playback;
    /// `track` gives the OS decoders their setup data (the `avcC`/`hvcC`
    /// record) and the coded size.
    pub(crate) fn new(codec: VideoCodec, track: &TrackInfo) -> Result<Decoder, VideoError> {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        Ok(match codec {
            VideoCodec::Vp8 => Decoder::Vpx(VpxDecoder::new(VpxCodec::Vp8, cores.min(4))?),
            VideoCodec::Vp9 => Decoder::Vpx(VpxDecoder::new(VpxCodec::Vp9, cores.min(4))?),
            VideoCodec::Av1 => Decoder::Av1(Av1Decoder::new(cores.clamp(2, 8))?),
            VideoCodec::H264 | VideoCodec::Hevc => {
                let os = os_codec(codec).unwrap_or(OsCodec::H264);
                if !crate::caps::os_codecs().has(os) {
                    return Err(VideoError::Init(format!(
                        "{codec:?} needs an OS decoder, and this system has none"
                    )));
                }
                Decoder::Os {
                    config: nal_config(codec, &track.codec_private)?,
                    decoder: OsVideoDecoder::new(os, track.width, track.height)?,
                    scratch: Vec::new(),
                }
            }
        })
    }

    pub(crate) fn decode(&mut self, packet: &Packet) -> Result<Vec<Picture>, VideoError> {
        let (data, pts) = (&packet.data, packet.pts_us);
        match self {
            Decoder::Vpx(d) => d.decode(data, pts),
            Decoder::Av1(d) => d.decode(data, pts),
            Decoder::Os {
                decoder,
                config,
                scratch,
            } => {
                config
                    .to_annex_b(data, packet.keyframe, scratch)
                    .map_err(|e| VideoError::Decode(e.to_string()))?;
                decoder.decode(scratch, pts, packet.keyframe)
            }
        }
    }

    /// The pictures still inside the decoder (end of stream).
    pub(crate) fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        match self {
            // libvpx returns every picture from its decode call.
            Decoder::Vpx(_) => Ok(Vec::new()),
            Decoder::Av1(d) => d.drain(),
            Decoder::Os { decoder, .. } => decoder.drain(),
        }
    }

    /// Forgets the frames in flight (the next packet is a keyframe).
    pub(crate) fn flush(&mut self) {
        match self {
            Decoder::Vpx(_) => {}
            Decoder::Av1(d) => d.flush(),
            Decoder::Os { decoder, .. } => decoder.flush(),
        }
    }

    /// A media source sent a new configuration of the same codec: an OS
    /// decoder takes the new parameter sets (in band, before the next key
    /// frame; it follows resolution changes itself). `false`: this decoder
    /// cannot follow, make a new one.
    fn update(&mut self, codec: VideoCodec, track: &TrackInfo) -> bool {
        match self {
            Decoder::Os { config, .. } => match nal_config(codec, &track.codec_private) {
                Ok(c) => {
                    *config = c;
                    true
                }
                Err(_) => false,
            },
            // VP8/VP9/AV1 carry everything in band.
            _ => true,
        }
    }
}

/// A player's decoder, which can be given up and made again.
pub(crate) struct PlayerDecoder {
    /// `None`: given up, made again by the next packet.
    live: Option<Decoder>,
    codec: VideoCodec,
    track: TrackInfo,
}

impl PlayerDecoder {
    pub(crate) fn new(codec: VideoCodec, track: &TrackInfo) -> Result<PlayerDecoder, VideoError> {
        Ok(PlayerDecoder {
            live: Some(Decoder::new(codec, track)?),
            codec,
            track: track.clone(),
        })
    }

    fn decode(&mut self, packet: &Packet) -> Result<Vec<Picture>, VideoError> {
        let decoder = match &mut self.live {
            Some(d) => d,
            none => none.insert(Decoder::new(self.codec, &self.track)?),
        };
        decoder.decode(packet)
    }

    fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        self.live.as_mut().map_or(Ok(Vec::new()), Decoder::drain)
    }

    fn flush(&mut self) {
        if let Some(d) = &mut self.live {
            d.flush();
        }
    }

    /// Takes a new configuration of the track. Returns whether that took a
    /// new decoder.
    fn update(&mut self, codec: VideoCodec, track: &TrackInfo) -> Result<bool, VideoError> {
        let follows = match &mut self.live {
            Some(d) => codec == self.codec && d.update(codec, track),
            None => true,
        };
        if !follows {
            self.live = Some(Decoder::new(codec, track)?);
        }
        self.codec = codec;
        self.track = track.clone();
        Ok(!follows)
    }
}

/// What the video thread needs from the container's track.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VideoTrack {
    /// The track number packets refer to.
    pub id: u64,
    /// The codec (a media source may switch it).
    pub codec: Option<VideoCodec>,
    /// Coded size, for the pixel aspect ratio.
    pub coded: (u32, u32),
    /// Display size (coded size if unknown).
    pub display: (u32, u32),
    /// The container's colour description.
    pub color: ColorInfo,
}

impl VideoTrack {
    pub(crate) fn from_info(t: &TrackInfo) -> VideoTrack {
        let display = if t.display_width > 0 && t.display_height > 0 {
            (t.display_width, t.display_height)
        } else {
            (t.width, t.height)
        };
        VideoTrack {
            id: t.id,
            codec: match t.codec {
                crate::demux::TrackCodec::Video(c) => Some(c),
                _ => None,
            },
            coded: (t.width, t.height),
            display,
            color: t.color,
        }
    }

    /// The display size of a `w` × `h` picture: the container's pixel
    /// aspect ratio applied to the width.
    pub(crate) fn display_size(&self, w: u32, h: u32) -> (u32, u32) {
        let ((cw, ch), (dw, dh)) = (self.coded, self.display);
        if cw > 0 && ch > 0 && dw > 0 && dh > 0 {
            let par = (f64::from(dw) * f64::from(ch)) / (f64::from(dh) * f64::from(cw));
            if (par - 1.0).abs() > 0.01 {
                let width = (f64::from(w) * par).round().clamp(1.0, f64::from(MAX_SIDE));
                return (width as u32, h);
            }
        }
        (w, h)
    }
}

/// A frame to show as soon as it is decoded.
#[derive(Debug, Clone, Copy)]
struct Target {
    /// The seek it completes, if any.
    seq: Option<u64>,
    epoch: u64,
    /// The time to show; `None`: the clock's (catching up after hidden).
    time: Option<f64>,
}

struct Worker<'a> {
    shared: &'a VideoShared,
    decoder: PlayerDecoder,
    track: VideoTrack,
    clock: &'a MediaClock,
    out: &'a Mutex<VideoOut>,
    note: &'a Note,
    decoded: VecDeque<Frame>,
    /// Packets in the decoder: (pts µs, duration µs, epoch).
    inflight: VecDeque<(i64, Option<u32>, u64)>,
    /// The packets since the last keyframe (for resuming after hidden).
    gop: Vec<VItem>,
    gop_bytes: usize,
    gop_lost: bool,
    hidden: bool,
    /// Since when there has been nothing to do and the clock stood still.
    idle_since: Option<Instant>,
    /// The decoder and the frames ahead were given up (see [`REST_AFTER`]).
    resting: bool,
    target: Option<Target>,
    /// The last frame before the target (shown if none starts at it).
    candidate: Option<Frame>,
    /// Drop packets until the next keyframe (after a decode error).
    skip_to_key: bool,
    bad: u32,
    /// Frame interval seen in the stream, seconds.
    interval: f64,
    last_out: Option<(u64, f64)>,
    /// The end of the packets of an epoch: (epoch, seconds).
    end: (u64, f64),
}

/// Runs the video thread until `shared` says stop.
pub(crate) fn run(
    shared: &VideoShared,
    decoder: PlayerDecoder,
    track: VideoTrack,
    clock: &MediaClock,
    out: &Mutex<VideoOut>,
    note: &Note,
) {
    let epoch = clock.epoch();
    let mut w = Worker {
        shared,
        decoder,
        track,
        clock,
        out,
        note,
        decoded: VecDeque::new(),
        inflight: VecDeque::new(),
        gop: Vec::new(),
        gop_bytes: 0,
        gop_lost: false,
        hidden: false,
        idle_since: None,
        resting: false,
        // The first frame is shown at once, so a paused element has a
        // picture.
        target: Some(Target {
            seq: None,
            epoch,
            time: Some(0.0),
        }),
        candidate: None,
        skip_to_key: false,
        bad: 0,
        interval: DEFAULT_FRAME,
        last_out: None,
        end: (epoch, 0.0),
    };
    w.run();
}

fn lock(m: &Mutex<VideoOut>) -> MutexGuard<'_, VideoOut> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a frame (or packet) of `epoch` at `pts` is due at `now`.
fn due(epoch: u64, pts: f64, now: &Now) -> bool {
    epoch < now.epoch || (epoch == now.epoch && pts <= now.time + LEAD)
}

impl<'a> Worker<'a> {
    fn note(&self) {
        (self.note)(DecoderNote::Data);
    }

    fn run(&mut self) {
        let mut st = self.shared.lock();
        loop {
            if st.stop {
                return;
            }
            if let Some(f) = st.flush.take() {
                self.flush(&mut st, f);
                continue;
            }
            if st.hidden {
                if !self.hidden {
                    self.hide(&mut st);
                }
                while let Some(item) = st.items.pop_front() {
                    st.bytes = st.bytes.saturating_sub(item.bytes());
                    if let VItem::End { epoch } = item {
                        self.finish_epoch(&mut st, epoch);
                    }
                    self.keep(item);
                }
                // (Shown again, decoding starts from the kept packets.)
                if self.idle_for() >= REST_AFTER {
                    self.decoder.live = None;
                }
                st = self.wait_idle(st);
                continue;
            }
            if self.hidden {
                self.show(&mut st);
                continue;
            }
            let now = self.clock.now();
            if now.running {
                self.idle_since = None;
            }
            if self.resting {
                if now.running {
                    self.resting = false;
                    self.show(&mut st);
                } else {
                    st = self.wait_idle(st);
                }
                continue;
            }
            if self.present_due(&mut st, &now) {
                continue;
            }
            if self.decoded.len() < DECODED_AHEAD
                && let Some(item) = self.next_item(&mut st, &now)
            {
                self.idle_since = None;
                st = self.process(st, item);
                continue;
            }
            if !now.running && self.idle_for() >= REST_AFTER && self.rest(&mut st, &now) {
                continue;
            }
            // Sleep until the next frame is due, or until something changes.
            let wait = match self.decoded.front() {
                Some(f) if f.epoch == now.epoch => now.until(f.pts - LEAD),
                // The next loop iteration: the control thread wraps the
                // clock (and notifies) at the end of this one.
                Some(_) => now.running.then_some(MAX_SLEEP),
                None => None,
            };
            st = match wait {
                Some(d) => {
                    self.shared
                        .cv
                        .wait_timeout(st, d.clamp(Duration::from_millis(1), MAX_SLEEP))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None if now.running => self
                    .shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner),
                None => self.wait_idle(st),
            };
        }
    }

    /// How long there has been nothing to do.
    fn idle_for(&mut self) -> Duration {
        self.idle_since.get_or_insert_with(Instant::now).elapsed()
    }

    /// Waits for a change, or until it is time to rest.
    fn wait_idle(&mut self, st: MutexGuard<'a, VideoState>) -> MutexGuard<'a, VideoState> {
        let left = REST_AFTER.saturating_sub(self.idle_for());
        if left.is_zero() || self.decoder.live.is_none() {
            return self
                .shared
                .cv
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
        self.shared
            .cv
            .wait_timeout(st, left.max(Duration::from_millis(1)))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// Gives up the decoder and the frames ahead of the stopped clock.
    /// Returns whether it did: not when the packets kept do not lead up to
    /// the clock (too many, or the next keyframe is decoded already).
    fn rest(&mut self, st: &mut VideoState, now: &Now) -> bool {
        let covered = matches!(
            self.gop.first(),
            Some(VItem::Packet { packet, epoch })
                if packet.keyframe && due(*epoch, packet.pts_us as f64 / 1e6, now)
        );
        if self.decoder.live.is_none()
            || self.gop_lost
            || !covered
            || self.target.is_some()
            || self.skip_to_key
        {
            return false;
        }
        self.decoder.live = None;
        self.decoded = VecDeque::new();
        self.inflight.clear();
        self.resting = true;
        st.rests += 1;
        true
    }

    /// Starts over after a seek: decode from the queued keyframe and show
    /// the frame at the target.
    fn flush(&mut self, st: &mut VideoState, f: Flush) {
        self.decoder.flush();
        self.decoded.clear();
        self.inflight.clear();
        self.gop.clear();
        self.gop_bytes = 0;
        self.gop_lost = false;
        self.candidate = None;
        self.skip_to_key = false;
        self.last_out = None;
        self.end = (f.epoch, 0.0);
        self.idle_since = None;
        self.resting = false;
        st.presented = false;
        st.ends.clear();
        if st.hidden {
            // Nothing to show: the seek is done as far as video goes.
            self.target = None;
            st.prerolled = Some(f.seq);
            self.note();
        } else {
            self.target = Some(Target {
                seq: Some(f.seq),
                epoch: f.epoch,
                time: Some(f.target),
            });
        }
    }

    fn hide(&mut self, st: &mut VideoState) {
        self.hidden = true;
        self.resting = false;
        self.idle_since = None;
        self.decoded.clear();
        self.inflight.clear();
        self.candidate = None;
        if let Some(Target { seq: Some(seq), .. }) = self.target.take() {
            st.prerolled = Some(seq);
            self.note();
        }
    }

    /// Visible again: decode the kept packets from their keyframe and
    /// catch up with the clock.
    fn show(&mut self, st: &mut VideoState) {
        self.hidden = false;
        self.idle_since = None;
        self.decoder.flush();
        self.last_out = None;
        if self.gop_lost {
            // Too much to keep: the control thread seeks instead.
            self.gop_lost = false;
            st.resync = true;
            self.note();
            return;
        }
        let epoch = self.gop.iter().find_map(|i| match i {
            VItem::Packet { epoch, .. } => Some(*epoch),
            VItem::End { .. } => None,
        });
        for item in self.gop.drain(..).rev() {
            st.bytes += item.bytes();
            st.items.push_front(item);
        }
        self.gop_bytes = 0;
        self.target = Some(Target {
            seq: None,
            epoch: epoch.unwrap_or_else(|| self.clock.epoch()),
            time: None,
        });
    }

    /// Keeps `item` as part of the current group of pictures.
    fn keep(&mut self, item: VItem) {
        if let VItem::Packet { packet, epoch } = &item {
            self.track_end(*epoch, packet);
            if packet.keyframe {
                self.gop.clear();
                self.gop_bytes = 0;
                self.gop_lost = false;
            }
        }
        if self.gop_lost {
            return;
        }
        self.gop_bytes += item.bytes();
        if self.gop_bytes > GOP_MAX_BYTES {
            self.gop.clear();
            self.gop_bytes = 0;
            self.gop_lost = true;
            return;
        }
        self.gop.push(item);
    }

    fn track_end(&mut self, epoch: u64, packet: &Packet) {
        let duration = packet
            .duration_us
            .map_or(self.interval, |d| f64::from(d) / 1e6);
        let end = packet.pts_us as f64 / 1e6 + duration;
        if self.end.0 != epoch {
            self.end = (epoch, end);
        } else {
            self.end.1 = self.end.1.max(end);
        }
    }

    /// Records that every packet of `epoch` went through.
    fn finish_epoch(&mut self, st: &mut VideoState, epoch: u64) {
        let end = if self.end.0 == epoch { self.end.1 } else { 0.0 };
        st.ends.retain(|(e, _)| *e != epoch);
        st.ends.push_back((epoch, end));
        while st.ends.len() > 4 {
            st.ends.pop_front();
        }
        self.note();
    }

    /// Presents the newest due frame (the older due ones are dropped).
    /// Returns whether it presented anything.
    fn present_due(&mut self, st: &mut VideoState, now: &Now) -> bool {
        let mut presented = false;
        while let Some(f) = self.decoded.front() {
            if !due(f.epoch, f.pts, now) {
                break;
            }
            let Some(f) = self.decoded.pop_front() else {
                break;
            };
            if self
                .decoded
                .front()
                .is_some_and(|n| due(n.epoch, n.pts, now))
            {
                // Overtaken by a newer due frame.
                st.total += 1;
                st.dropped += 1;
                continue;
            }
            self.present(st, f);
            presented = true;
        }
        presented
    }

    fn present(&mut self, st: &mut VideoState, f: Frame) {
        st.total += 1;
        st.presented = true;
        if st.size != Some(f.display) {
            st.size = Some(f.display);
            self.note();
        }
        lock(self.out).present(f);
    }

    /// The next queued item to decode, after skipping what is too late to
    /// decode.
    fn next_item(&mut self, st: &mut VideoState, now: &Now) -> Option<VItem> {
        let catching_up = self.target.is_none_or(|t| t.time.is_none());
        if catching_up
            && now.running
            && let Some(VItem::Packet { packet, epoch }) = st.items.front()
            && *epoch == now.epoch
            && now.time - packet.pts_us as f64 / 1e6 > SKIP_BEHIND
            && let Some(key) = st.items.iter().skip(1).position(|i| {
                matches!(i, VItem::Packet { packet, epoch } if packet.keyframe && *epoch == now.epoch)
            })
        {
            // Too far behind: skip to the next keyframe. What is in the
            // decoder is late too.
            let mut skipped = self.inflight.len() as u64;
            self.inflight.clear();
            self.decoder.flush();
            for _ in 0..=key {
                if let Some(item) = st.items.pop_front() {
                    st.bytes = st.bytes.saturating_sub(item.bytes());
                    if matches!(item, VItem::Packet { .. }) {
                        skipped += 1;
                    }
                    self.keep(item);
                }
            }
            st.total += skipped;
            st.dropped += skipped;
        }
        if self.skip_to_key {
            while let Some(VItem::Packet { packet, .. }) = st.items.front() {
                if packet.keyframe {
                    self.skip_to_key = false;
                    break;
                }
                if let Some(item) = st.items.pop_front() {
                    st.bytes = st.bytes.saturating_sub(item.bytes());
                    st.total += 1;
                    st.dropped += 1;
                    self.keep(item);
                }
            }
        }
        let item = st.items.pop_front()?;
        st.bytes = st.bytes.saturating_sub(item.bytes());
        Some(item)
    }

    /// Decodes a packet (or drains at the end of an epoch) without holding
    /// the lock, then takes in the frames.
    fn process(
        &mut self,
        st: MutexGuard<'a, VideoState>,
        item: VItem,
    ) -> MutexGuard<'a, VideoState> {
        drop(st);
        match item {
            VItem::Packet { packet, epoch } => {
                if let Some(info) = &packet.config {
                    self.reconfigure(info);
                }
                self.track_end(epoch, &packet);
                self.inflight
                    .push_back((packet.pts_us, packet.duration_us, epoch));
                let mut span = rustomium_base::trace::span(
                    rustomium_base::trace::Category::Media,
                    "Decode video frame",
                );
                span.arg("bytes", packet.data.len());
                let result = self.decoder.decode(&packet);
                drop(span);
                let frames = self.convert(result.as_deref().unwrap_or_default(), epoch);
                let key = packet.keyframe;
                let item = VItem::Packet { packet, epoch };
                let mut st = self.shared.lock();
                if key {
                    self.gop.clear();
                    self.gop_bytes = 0;
                    self.gop_lost = false;
                }
                self.keep_decoded(item);
                if result.is_err() {
                    self.bad += 1;
                    self.skip_to_key = true;
                    st.total += 1;
                    st.dropped += 1;
                    if self.bad > MAX_BAD {
                        st.error = Some(DecodeError::Corrupt("too many bad video frames".into()));
                        self.note();
                    }
                } else if !frames.is_empty() {
                    self.bad = 0;
                }
                self.accept(&mut st, frames);
                st
            }
            VItem::End { epoch } => {
                let result = self.decoder.drain();
                self.decoder.flush();
                self.inflight.clear();
                // (Decoding the kept packets again must also drain.)
                self.keep_decoded(VItem::End { epoch });
                let frames = self.convert(result.as_deref().unwrap_or_default(), epoch);
                let mut st = self.shared.lock();
                self.accept(&mut st, frames);
                // Nothing at the target: show what came last.
                if self.target.is_some_and(|t| t.epoch == epoch) {
                    if let Some(c) = self.candidate.take() {
                        self.present(&mut st, c);
                    }
                    self.finish_target(&mut st);
                }
                self.finish_epoch(&mut st, epoch);
                st
            }
        }
    }

    /// A media source changed the track's configuration at this packet: a
    /// new decoder when the codec changed (the packet is a keyframe).
    fn reconfigure(&mut self, info: &TrackInfo) {
        let track = VideoTrack::from_info(info);
        if let Some(codec) = track.codec {
            match self.decoder.update(codec, info) {
                Ok(true) => self.inflight.clear(),
                Ok(false) => {}
                Err(e) => eprintln!("rustomium: media: cannot switch the video decoder: {e}"),
            }
        }
        self.track = track;
    }

    /// Keeps a decoded packet in the group of pictures (no end tracking:
    /// done before decoding).
    fn keep_decoded(&mut self, item: VItem) {
        if self.gop_lost {
            return;
        }
        self.gop_bytes += item.bytes();
        if self.gop_bytes > GOP_MAX_BYTES {
            self.gop.clear();
            self.gop_bytes = 0;
            self.gop_lost = true;
            return;
        }
        self.gop.push(item);
    }

    /// Converts decoded pictures to frames, with their times.
    fn convert(&mut self, pictures: &[Picture], fallback_epoch: u64) -> Vec<Frame> {
        let mut frames = Vec::with_capacity(pictures.len());
        for p in pictures {
            // The packet that produced it. Decoders that reorder (H.264,
            // HEVC B-frames) return pictures in presentation order, not in
            // the packets' order: take the matching entry wherever it is,
            // and forget the oldest entries beyond any reordering depth
            // (packets that produced nothing).
            let meta = self
                .inflight
                .iter()
                .position(|(pts, _, _)| *pts == p.pts)
                .and_then(|i| self.inflight.remove(i))
                .map(|(_, duration, epoch)| (duration, epoch));
            while self.inflight.len() > MAX_INFLIGHT {
                self.inflight.pop_front();
            }
            let (duration, epoch) = meta.unwrap_or((None, fallback_epoch));
            let pts = p.pts as f64 / 1e6;
            if let Some((e, last)) = self.last_out
                && e == epoch
                && pts > last
            {
                self.interval = (pts - last).clamp(0.001, 1.0);
            }
            self.last_out = Some((epoch, pts));
            frames.push(Frame {
                epoch,
                pts,
                duration: duration.map_or(self.interval, |d| f64::from(d) / 1e6),
                size: (p.width, p.height),
                display: self.track.display_size(p.width, p.height),
                format: ring_format(p.bit_depth),
                color: color_of(p, self.track.color),
                data: to_ring_layout(p),
            });
        }
        frames
    }

    /// Takes in decoded frames: the target's frame is shown at once, late
    /// frames are dropped, the rest wait for their time.
    fn accept(&mut self, st: &mut VideoState, frames: Vec<Frame>) {
        for f in frames {
            let now = self.clock.now();
            if let Some(t) = self.target {
                let time = t.time.unwrap_or(now.time);
                if f.epoch < t.epoch {
                    continue;
                }
                if f.epoch == t.epoch && f.end() <= time {
                    // Before the target: decoded only to get there.
                    self.candidate = Some(f);
                    continue;
                }
                let starts_after = f.epoch > t.epoch || f.pts > time + 1e-6;
                match self.candidate.take() {
                    Some(c) if starts_after => {
                        self.present(st, c);
                        self.decoded.push_back(f);
                    }
                    _ => self.present(st, f),
                }
                self.finish_target(st);
                continue;
            }
            if now.running && (f.epoch < now.epoch || (f.epoch == now.epoch && f.end() <= now.time))
            {
                // Already over.
                st.total += 1;
                st.dropped += 1;
                continue;
            }
            self.decoded.push_back(f);
        }
    }

    fn finish_target(&mut self, st: &mut VideoState) {
        if let Some(Target { seq: Some(seq), .. }) = self.target {
            st.prerolled = Some(seq);
        }
        self.target = None;
        self.candidate = None;
        self.note();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::player::DecoderNote;

    const VECTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../media-native/tests/vectors");

    /// The frames of an IVF file: (pts in frame units, data).
    fn ivf(name: &str) -> Vec<Vec<u8>> {
        let bytes = std::fs::read(format!("{VECTORS}/{name}")).unwrap();
        let mut frames = Vec::new();
        let mut i = usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        while i + 12 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
            i += 12;
            frames.push(bytes[i..i + size].to_vec());
            i += size;
        }
        frames
    }

    struct Rig {
        shared: Arc<VideoShared>,
        clock: Arc<MediaClock>,
        out: Arc<Mutex<VideoOut>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Rig {
        fn new(codec: VideoCodec) -> Rig {
            let shared = Arc::new(VideoShared::new(false));
            let clock = Arc::new(MediaClock::new(1.0));
            let out = Arc::new(Mutex::new(VideoOut::new(Arc::new(|_, _, _| {}))));
            let decoder = PlayerDecoder::new(codec, &TrackInfo::video(1, codec, 8, 8)).unwrap();
            let track = VideoTrack {
                id: 1,
                codec: Some(codec),
                coded: (8, 8),
                display: (8, 8),
                color: ColorInfo::default(),
            };
            let (s, c, o) = (shared.clone(), clock.clone(), out.clone());
            let note: Note = Arc::new(|_: DecoderNote| {});
            let thread = std::thread::spawn(move || run(&s, decoder, track, &c, &o, &note));
            Rig {
                shared,
                clock,
                out,
                thread: Some(thread),
            }
        }

        /// Queues `frames` at 30 fps from `first`, the first of each
        /// `gop` a keyframe.
        fn push(&self, frames: &[Vec<u8>], first: usize, gop: usize) {
            self.shared.update(|v| {
                for (i, data) in frames.iter().enumerate() {
                    let n = first + i;
                    v.bytes += data.len();
                    v.items.push_back(VItem::Packet {
                        packet: Packet {
                            track: 1,
                            pts_us: n as i64 * 33_333,
                            duration_us: Some(33_333),
                            keyframe: n.is_multiple_of(gop),
                            data: data.clone(),
                            ..Packet::default()
                        },
                        epoch: 0,
                    });
                }
            });
        }

        fn wait(&self, what: &str, f: impl Fn(&VideoState) -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !f(&self.shared.lock()) {
                assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn last_pts(&self) -> Option<i64> {
            lock(&self.out).last().map(|f| f.info.pts_us)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.shared.update(|v| v.stop = true);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    #[test]
    fn frames_follow_the_clock_and_late_ones_are_dropped() {
        let frames = ivf("vp90-2-02-size-08x08.ivf");
        let rig = Rig::new(VideoCodec::Vp9);
        rig.push(&frames, 0, frames.len());
        // Paused at 0: the first frame is shown, nothing else.
        rig.wait("the first frame", |v| v.presented);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rig.last_pts(), Some(0));
        // The clock jumps to the 7th frame: the frames before it were not
        // shown in time and are dropped.
        rig.clock.set(6.5 * 0.033_333, true);
        rig.shared.cv.notify_all();
        rig.wait("frame 7", |_| {
            rig.last_pts().is_some_and(|p| p >= 6 * 33_333)
        });
        let v = rig.shared.lock();
        assert!(v.dropped >= 4, "dropped {} of {}", v.dropped, v.total);
        assert!(v.dropped <= v.total);
    }

    #[test]
    fn a_seek_shows_the_frame_at_the_target_and_hidden_resumes_from_kept_packets() {
        let frames = ivf("vp90-2-02-size-08x08.ivf");
        let rig = Rig::new(VideoCodec::Vp9);
        rig.wait("idle", |v| v.items.is_empty());
        let epoch = rig.clock.seek(0.2);
        rig.shared.update(|v| {
            v.flush = Some(Flush {
                seq: 1,
                target: 0.2,
                epoch,
            });
        });
        // Re-queued in the new epoch from the keyframe.
        rig.shared.update(|v| {
            for (n, data) in frames.iter().enumerate() {
                v.bytes += data.len();
                v.items.push_back(VItem::Packet {
                    packet: Packet {
                        track: 1,
                        pts_us: n as i64 * 33_333,
                        duration_us: Some(33_333),
                        keyframe: n == 0,
                        data: data.clone(),
                        ..Packet::default()
                    },
                    epoch,
                });
            }
        });
        rig.wait("the seek's frame", |v| v.prerolled == Some(1));
        // 0.2 s is in the 7th frame (6 × 33.3 ms = 0.2).
        assert_eq!(rig.last_pts(), Some(6 * 33_333));
        assert_eq!(rig.shared.lock().dropped, 0);
        // Hidden: nothing is decoded; shown again at 0.25 s, the frame
        // there is decoded from the kept keyframe.
        rig.shared.update(|v| v.hidden = true);
        std::thread::sleep(Duration::from_millis(20));
        rig.clock.set(0.25, false);
        rig.shared.update(|v| v.hidden = false);
        rig.wait("caught up", |_| rig.last_pts() == Some(7 * 33_333));
    }

    #[test]
    fn a_paused_video_gives_up_its_decoder_and_plays_on_from_the_same_frame() {
        let frames = ivf("vp90-2-02-size-08x08.ivf");
        let rig = Rig::new(VideoCodec::Vp9);
        rig.push(&frames, 0, frames.len());
        rig.wait("the first frame", |v| v.presented);
        rig.clock.set(3.0 * 0.033_333, false);
        rig.shared.cv.notify_all();
        rig.wait("frame 3", |_| rig.last_pts() == Some(3 * 33_333));
        rig.wait("resting", |v| v.rests == 1);
        // News for a paused video does not wake the decoder.
        rig.shared.cv.notify_all();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rig.last_pts(), Some(3 * 33_333));
        // Playing on: the frames after it, up to the last one (which the
        // decoder may hold back until it is drained).
        rig.shared
            .update(|v| v.items.push_back(VItem::End { epoch: 0 }));
        rig.clock.set(3.0 * 0.033_333, true);
        rig.shared.cv.notify_all();
        let last = (frames.len() as i64 - 1) * 33_333;
        rig.wait("the last frame", |_| rig.last_pts() == Some(last));
        rig.wait("the end", |v| v.ends.iter().any(|(e, _)| *e == 0));
        assert!(rig.shared.lock().error.is_none());
        // A seek of a resting video starts over as always.
        rig.clock.set(0.4, false);
        rig.shared.cv.notify_all();
        rig.wait("resting again", |v| v.rests == 2);
        let epoch = rig.clock.seek(0.0);
        rig.shared.update(|v| {
            v.flush = Some(Flush {
                seq: 7,
                target: 0.0,
                epoch,
            });
            for (n, data) in frames.iter().enumerate() {
                v.bytes += data.len();
                v.items.push_back(VItem::Packet {
                    packet: Packet {
                        track: 1,
                        pts_us: n as i64 * 33_333,
                        duration_us: Some(33_333),
                        keyframe: n == 0,
                        data: data.clone(),
                        ..Packet::default()
                    },
                    epoch,
                });
            }
        });
        rig.wait("the seek's frame", |v| v.prerolled == Some(7));
        assert_eq!(rig.last_pts(), Some(0));
    }
}
