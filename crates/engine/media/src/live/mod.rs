//! Live playback of a `MediaStream` (`srcObject`) in the media process:
//! remote WebRTC tracks (docs/design-webrtc.md §3.3).
//!
//! The renderer hands the player the tracks' tokens
//! ([`RendererToMedia::LoadStream`](crate::protocol::RendererToMedia));
//! the player subscribes to each (the first audio and the first video
//! track) on this process's own site-locked network connection and gets
//! the depacketized frames straight from the network service. The
//! renderer never sees media.
//!
//! - **Audio** (its own thread): a jitter buffer ordered by RTP time,
//!   with an adaptive target delay (RFC 3550 interarrival jitter), decoded
//!   (Opus, G.711, G.722) into the PCM ring just ahead of the audio
//!   service; a missing frame is concealed (Opus packet loss concealment,
//!   silence otherwise), late frames are dropped, and audio beyond the
//!   target is dropped to catch up (NetEq's acceleration in its simplest
//!   form). The ring's read position, mapped back to RTP time, is the
//!   audio clock.
//! - **Video** (its own thread): frames are decoded in arrival order
//!   (str0m delivers them complete and ordered, after NACK). A frame
//!   after a gap, a decode error or a new subscription waits for a key
//!   frame, which is requested from the sender (PLI). Decoded frames are
//!   presented at their render time: the arrival-smoothed RTP time plus a
//!   small delay, or — when both streams have RTCP sender reports — the
//!   moment the audio clock reaches the frame's NTP time (lip sync).
//! - Both report decode and playout counters to the service for
//!   `getStats()` (`inbound-rtp`), every second.
//! - The element sees a live resource: infinite duration, not seekable,
//!   `HAVE_ENOUGH_DATA` with the first frame (the first video frame for a
//!   `<video>` with a video track), `resize` when the frame size changes,
//!   `currentTime` advancing from 0 while it plays. Pause holds the
//!   output (frames keep arriving and are dropped), play resumes live.

// Without the native codecs only G.711/G.722 decode; the video pipeline
// stays (it drops every frame) so the player compiles the same way.
#![cfg_attr(not(feature = "native"), allow(dead_code))]

mod g7xx;
mod local;
pub(crate) mod send;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustomium_net::rtc_protocol::{
    DecodeStats, FrameCodec, MediaFrame, MediaKind, RtcCommand, RtcEvent,
};
use rustomium_net::{NetClient, RtcHandle};

use crate::av::{Frame, VideoOut};
use crate::player::{EventSink, RingRequest};
use crate::protocol::{MediaErrorCode, PlayerEvent, ReadyState, StreamTrack, TrackSource};
use crate::ring::pcm::{PcmFormat, PcmRingWriter};

/// Audio kept in the PCM ring ahead of the device.
const RING_AHEAD: f64 = 0.04;
/// Below this much audio in the ring a missing frame is concealed.
const MIN_RING: f64 = 0.01;
/// The jitter buffer's target delay bounds.
const MIN_DELAY: f64 = 0.04;
const MAX_DELAY: f64 = 0.4;
/// Audio buffered beyond the target before frames are dropped.
const CATCH_UP: f64 = 0.08;
/// `timeupdate` while playing.
const TIME_EVERY: Duration = Duration::from_millis(250);
/// Decode statistics to the network service.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Decoded video frames kept waiting for their render time.
const MAX_PENDING_FRAMES: usize = 8;
/// The longest a video frame waits for lip sync.
const MAX_SYNC_WAIT: f64 = 1.0;
/// Jitter buffer bound while paused or without a ring (seconds).
const MAX_BUFFERED: f64 = 2.0;

/// What starts a live load.
pub(crate) struct LiveConfig {
    pub load: u64,
    pub net: Option<NetClient>,
    /// The process's capture sources (local tracks, WebRTC v3).
    pub hub: Option<Arc<crate::capture::hub::Hub>>,
    pub events: EventSink,
    pub need_ring: RingRequest,
    pub video_out: Arc<Mutex<VideoOut>>,
    /// The element is a `<video>`.
    pub video_element: bool,
    pub playing: bool,
    pub gain: f32,
}

/// The state the threads share.
struct State {
    playing: bool,
    visible: bool,
    gain: f32,
    /// The local time of the service's arrival clock's zero: the smallest
    /// `receipt - arrival_us` seen (the IPC latency is never negative).
    arrival_zero: Option<Instant>,
    /// The audio clock: (when, RTP time playing, clock rate, the audio
    /// stream's sender report).
    audio_clock: Option<AudioClock>,
    /// Playback position bookkeeping (`currentTime`).
    position: f64,
    since: Option<Instant>,
    /// What the element was told.
    ready: bool,
    video_size: Option<(u32, u32)>,
    /// The load has an audio / video track that plays.
    has_audio: bool,
    has_video: bool,
    audio_started: bool,
    quality: (u64, u64),
}

/// The audio clock: (when, RTP time playing, clock rate, the audio
/// stream's sender report).
type AudioClock = (Instant, u64, u32, Option<(u64, u32)>);

struct Shared {
    load: u64,
    events: EventSink,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, e: PlayerEvent) {
        (self.events)(self.load, e);
    }

    /// The local instant of an arrival time of the service.
    fn arrival(&self, arrival_us: u64, received: Instant) -> Instant {
        let mut st = self.lock();
        let zero = received
            .checked_sub(Duration::from_micros(arrival_us))
            .unwrap_or(received);
        let z = match st.arrival_zero {
            Some(z) if z <= zero => z,
            _ => {
                st.arrival_zero = Some(zero);
                zero
            }
        };
        z + Duration::from_micros(arrival_us)
    }

    fn current_time(st: &State) -> f64 {
        st.position + st.since.map_or(0.0, |s| s.elapsed().as_secs_f64())
    }

    /// Media became ready: metadata and `HAVE_ENOUGH_DATA` once. A
    /// `<video>` with a video track waits for its first frame.
    fn maybe_ready(&self) {
        let (send, video) = {
            let mut st = self.lock();
            if st.ready {
                return;
            }
            let ok = if st.has_video {
                st.video_size.is_some()
            } else {
                st.audio_started
            };
            if !ok {
                return;
            }
            st.ready = true;
            if st.playing {
                st.since = Some(Instant::now());
            }
            (true, st.video_size)
        };
        if send {
            self.emit(PlayerEvent::Metadata {
                duration: f64::INFINITY,
                seekable: false,
                video,
            });
            self.emit(PlayerEvent::ReadyState(ReadyState::EnoughData));
            self.emit(PlayerEvent::Time {
                seconds: 0.0,
                advancing: self.lock().playing,
            });
        }
    }
}

/// An input of a media thread.
enum In {
    Frame(Box<MediaFrame>, Instant),
    /// A frame of a local source.
    Local(crate::capture::hub::LocalFrame),
    Ring(PcmRingWriter),
    /// The track was enabled or disabled.
    Enabled(bool),
    /// Something in the shared state changed (play, pause, gain).
    Wake,
    Stop,
}

/// A subscription and its thread.
struct Track {
    track: StreamTrack,
    /// The remote track's subscription (`None`: a local source).
    handle: Option<Arc<RtcHandle>>,
    tx: mpsc::Sender<In>,
}

/// A live load of a player.
pub(crate) struct Live {
    shared: Arc<Shared>,
    net: Option<NetClient>,
    hub: Option<Arc<crate::capture::hub::Hub>>,
    need_ring: RingRequest,
    video_out: Arc<Mutex<VideoOut>>,
    video_element: bool,
    audio: Option<Track>,
    video: Option<Track>,
}

impl Live {
    /// Starts a live load of `tracks`.
    pub(crate) fn start(cfg: LiveConfig, tracks: &[StreamTrack]) -> Live {
        let shared = Arc::new(Shared {
            load: cfg.load,
            events: cfg.events,
            state: Mutex::new(State {
                playing: cfg.playing,
                visible: true,
                gain: cfg.gain,
                arrival_zero: None,
                audio_clock: None,
                position: 0.0,
                since: None,
                ready: false,
                video_size: None,
                has_audio: false,
                has_video: false,
                audio_started: false,
                quality: (0, 0),
            }),
        });
        let mut live = Live {
            shared,
            net: cfg.net,
            hub: cfg.hub,
            need_ring: cfg.need_ring,
            video_out: cfg.video_out,
            video_element: cfg.video_element,
            audio: None,
            video: None,
        };
        let local_only = tracks
            .iter()
            .all(|t| matches!(t.source, TrackSource::Capture(_)));
        if live.net.is_none() && !(local_only && live.hub.is_some()) {
            live.shared.emit(PlayerEvent::Error {
                code: MediaErrorCode::SrcNotSupported,
                message: "no network connection".into(),
            });
            return live;
        }
        live.set_tracks(tracks);
        live
    }

    /// The stream's tracks changed.
    pub(crate) fn set_tracks(&mut self, tracks: &[StreamTrack]) {
        let audio = tracks.iter().find(|t| t.kind == MediaKind::Audio).copied();
        let video = tracks
            .iter()
            .find(|t| t.kind == MediaKind::Video && self.video_element)
            .copied();
        if self.audio.as_ref().map(|t| t.track.source) != audio.map(|t| t.source) {
            self.audio = audio.and_then(|t| self.subscribe(t));
        }
        if self.video.as_ref().map(|t| t.track.source) != video.map(|t| t.source) {
            self.video = video.and_then(|t| self.subscribe(t));
        }
        // Enabled flags (a disabled track renders silence or black).
        for (slot, new) in [(&mut self.audio, audio), (&mut self.video, video)] {
            if let (Some(t), Some(n)) = (slot.as_mut(), new)
                && t.track.enabled != n.enabled
            {
                t.track.enabled = n.enabled;
                let _ = t.tx.send(In::Enabled(n.enabled));
            }
        }
        {
            let mut st = self.shared.lock();
            st.has_audio = self.audio.is_some();
            st.has_video = self.video.is_some();
        }
        self.shared.maybe_ready();
    }

    fn subscribe(&self, track: StreamTrack) -> Option<Track> {
        let token = match track.source {
            TrackSource::Remote(token) => token,
            TrackSource::Capture(id) => return self.subscribe_local(track, id),
        };
        let net = self.net.as_ref()?;
        let (tx, rx) = mpsc::channel();
        let sink_tx = tx.clone();
        let handle = Arc::new(net.open_rtc(
            Arc::new(move |e| match e {
                RtcEvent::Frame(f) => {
                    let _ = sink_tx.send(In::Frame(f, Instant::now()));
                }
                RtcEvent::Closed { error: Some(e) } => {
                    eprintln!("rustomium: media: remote track unavailable: {e}");
                }
                _ => {}
            }),
            false,
        ));
        handle.send(RtcCommand::Subscribe { token });
        let shared = self.shared.clone();
        let h = handle.clone();
        let enabled = track.enabled;
        match track.kind {
            MediaKind::Audio => {
                let need_ring = self.need_ring.clone();
                let _ = std::thread::Builder::new()
                    .name("rustomium-media-live-audio".into())
                    .spawn(move || AudioThread::new(shared, h, need_ring, enabled).run(&rx));
            }
            MediaKind::Video => {
                let out = self.video_out.clone();
                let _ = std::thread::Builder::new()
                    .name("rustomium-media-live-video".into())
                    .spawn(move || VideoThread::new(shared, h, out, enabled).run(&rx));
            }
        }
        Some(Track {
            track,
            handle: Some(handle),
            tx,
        })
    }

    /// A local source of this process's capture hub (a renderer naming a
    /// source it was not granted gets nothing: the hub does not know it).
    fn subscribe_local(&self, track: StreamTrack, id: u64) -> Option<Track> {
        let hub = self.hub.as_ref()?;
        let video = hub.is_video(id)?;
        if video != (track.kind == MediaKind::Video) {
            return None;
        }
        let frames = hub.subscribe(id)?;
        let (tx, rx) = mpsc::channel();
        local::forward(frames, tx.clone());
        let shared = self.shared.clone();
        let enabled = track.enabled;
        if video {
            let out = self.video_out.clone();
            let _ = std::thread::Builder::new()
                .name("rustomium-media-local-video".into())
                .spawn(move || local::LocalVideo::new(shared, out, enabled).run(&rx));
        } else {
            let need_ring = self.need_ring.clone();
            let _ = std::thread::Builder::new()
                .name("rustomium-media-local-audio".into())
                .spawn(move || local::LocalAudio::new(shared, need_ring, enabled).run(&rx));
        }
        Some(Track {
            track,
            handle: None,
            tx,
        })
    }

    fn wake(&self) {
        for t in [&self.audio, &self.video].into_iter().flatten() {
            let _ = t.tx.send(In::Wake);
        }
    }

    /// `play()` / `pause()`.
    pub(crate) fn set_playing(&self, playing: bool) {
        let t = {
            let mut st = self.shared.lock();
            if st.playing == playing {
                return;
            }
            st.playing = playing;
            if playing {
                if st.ready {
                    st.since = Some(Instant::now());
                }
            } else if let Some(s) = st.since.take() {
                st.position += s.elapsed().as_secs_f64();
            }
            st.ready.then_some(st.position)
        };
        if let Some(t) = t {
            self.shared.emit(PlayerEvent::Time {
                seconds: t,
                advancing: playing,
            });
        }
        self.wake();
    }

    pub(crate) fn set_gain(&self, gain: f32) {
        self.shared.lock().gain = gain;
        self.wake();
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.shared.lock().visible = visible;
        self.wake();
    }

    /// The browser's PCM ring arrived.
    pub(crate) fn ring(&self, ring: PcmRingWriter) {
        if let Some(t) = &self.audio {
            let _ = t.tx.send(In::Ring(ring));
        }
    }

    /// The playback position.
    pub(crate) fn current_time(&self) -> f64 {
        Shared::current_time(&self.shared.lock())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        for t in [self.audio.take(), self.video.take()].into_iter().flatten() {
            let _ = t.tx.send(In::Stop);
            drop(t.handle);
        }
    }
}

/// The RTP difference `a - b` of two 32-bit timestamps (wrapping).
fn rtp_diff32(a: u32, b: u32) -> i64 {
    i64::from(a.wrapping_sub(b) as i32)
}

/// The sender's NTP time (µs) of RTP time `rtp` from its report.
fn sender_ntp(report: (u64, u32), rtp: u64, clock: u32) -> f64 {
    report.0 as f64 + rtp_diff32(rtp as u32, report.1) as f64 * 1e6 / f64::from(clock)
}

// ------------------------------------------------------------------ audio

/// An audio decoder.
enum AudioDecoder {
    #[cfg(feature = "native")]
    Opus(rustomium_media_native::opus::OpusDecoder),
    Pcmu,
    Pcma,
    G722(Box<g7xx::G722Decoder>),
}

impl AudioDecoder {
    fn new(codec: FrameCodec) -> Option<(AudioDecoder, PcmFormat)> {
        let mono = |rate| PcmFormat {
            sample_rate: rate,
            channels: 1,
        };
        Some(match codec {
            #[cfg(feature = "native")]
            FrameCodec::Opus => {
                let layout = rustomium_media_native::opus::OpusLayout::simple(2).ok()?;
                (
                    AudioDecoder::Opus(
                        rustomium_media_native::opus::OpusDecoder::new(&layout).ok()?,
                    ),
                    PcmFormat {
                        sample_rate: 48_000,
                        channels: 2,
                    },
                )
            }
            FrameCodec::Pcmu => (AudioDecoder::Pcmu, mono(8000)),
            FrameCodec::Pcma => (AudioDecoder::Pcma, mono(8000)),
            FrameCodec::G722 => (AudioDecoder::G722(Box::default()), mono(16_000)),
            _ => return None,
        })
    }

    /// Decodes a frame (`None`: conceal one frame of `frames` frames).
    fn decode(&mut self, data: Option<&[u8]>, frames: usize, out: &mut Vec<f32>) -> bool {
        out.clear();
        match (self, data) {
            #[cfg(feature = "native")]
            (AudioDecoder::Opus(d), data) => d.decode(data.unwrap_or(&[]), out).is_ok(),
            (AudioDecoder::Pcmu, Some(b)) => {
                out.extend(b.iter().map(|&c| f32::from(g7xx::ulaw(c)) / 32768.0));
                true
            }
            (AudioDecoder::Pcma, Some(b)) => {
                out.extend(b.iter().map(|&c| f32::from(g7xx::alaw(c)) / 32768.0));
                true
            }
            (AudioDecoder::G722(d), Some(b)) => {
                d.decode(b, out);
                true
            }
            // G.711/G.722 concealment: silence.
            (_, None) => {
                out.resize(frames, 0.0);
                true
            }
        }
    }
}

/// A frame waiting in the jitter buffer.
struct Waiting {
    data: Vec<u8>,
    /// When it arrived (local).
    at: Instant,
}

struct AudioThread {
    shared: Arc<Shared>,
    handle: Arc<RtcHandle>,
    need_ring: RingRequest,
    enabled: bool,
    ring: Option<PcmRingWriter>,
    requested: Option<PcmFormat>,
    codec: Option<FrameCodec>,
    decoder: Option<AudioDecoder>,
    format: PcmFormat,
    clock: u32,
    jb: BTreeMap<u64, Waiting>,
    /// The RTP time of the next frame to play.
    next: Option<u64>,
    /// RTP ticks of a frame (the last one seen).
    frame_ticks: u64,
    started: bool,
    concealed_run: u32,
    /// The ring ran dry with nothing to play, since then.
    underrun_since: Option<Instant>,
    jitter: f64,
    last_transit: Option<f64>,
    target: f64,
    /// Ring segments: (first ring frame, frames, RTP time at its start,
    /// RTP ticks per ring frame).
    segments: VecDeque<(u64, u64, u64, f64)>,
    report: Option<(u64, u32)>,
    stats: DecodeStats,
    out: Vec<f32>,
    last_time: Instant,
    last_stats: Instant,
    /// Is the playback clock owner (no video track decides `timeupdate`).
    applied_gain: Option<(f32, bool)>,
}

impl AudioThread {
    fn new(
        shared: Arc<Shared>,
        handle: Arc<RtcHandle>,
        need_ring: RingRequest,
        enabled: bool,
    ) -> AudioThread {
        AudioThread {
            shared,
            handle,
            need_ring,
            enabled,
            ring: None,
            requested: None,
            codec: None,
            decoder: None,
            format: PcmFormat {
                sample_rate: 48_000,
                channels: 2,
            },
            clock: 48_000,
            jb: BTreeMap::new(),
            next: None,
            frame_ticks: 960,
            started: false,
            concealed_run: 0,
            underrun_since: None,
            jitter: 0.0,
            last_transit: None,
            target: MIN_DELAY,
            segments: VecDeque::new(),
            report: None,
            stats: DecodeStats::default(),
            out: Vec::new(),
            last_time: Instant::now(),
            last_stats: Instant::now(),
            applied_gain: None,
        }
    }

    fn run(mut self, rx: &mpsc::Receiver<In>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(In::Frame(f, at)) => self.frame(*f, at),
                Ok(In::Ring(r)) => self.set_ring(r),
                Ok(In::Enabled(e)) => {
                    self.enabled = e;
                    self.applied_gain = None;
                }
                Ok(In::Wake | In::Local(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(In::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.pump();
            self.periodic();
        }
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
            r.discard_queued();
        }
    }

    fn set_ring(&mut self, mut ring: PcmRingWriter) {
        let format = ring.layout().format;
        if format != self.format {
            return;
        }
        ring.set_hold(false);
        self.segments.clear();
        self.applied_gain = None;
        self.ring = Some(ring);
        self.requested = None;
    }

    fn frame(&mut self, f: MediaFrame, received: Instant) {
        let at = self.shared.arrival(f.arrival_us, received);
        if self.codec != Some(f.codec) {
            let Some((d, format)) = AudioDecoder::new(f.codec) else {
                return;
            };
            self.codec = Some(f.codec);
            self.decoder = Some(d);
            if format != self.format || self.ring.is_none() {
                self.format = format;
                self.ring = None;
                self.segments.clear();
            }
            self.clock = f.clock.max(1);
            self.jb.clear();
            self.next = None;
            self.started = false;
        }
        if let Some(r) = f.sender_clock {
            self.report = Some(r);
        }
        // Jitter (RFC 3550 §6.4.1), in seconds.
        let transit = at
            .duration_since(self.shared.lock().arrival_zero.unwrap_or(at))
            .as_secs_f64()
            - f.rtp_time as f64 / f64::from(self.clock);
        if let Some(last) = self.last_transit {
            let d = (transit - last).abs();
            self.jitter += (d - self.jitter) / 16.0;
        }
        self.last_transit = Some(transit);
        self.target = (0.02 + 3.0 * self.jitter).clamp(MIN_DELAY, MAX_DELAY);
        if let Some(next) = self.next
            && f.rtp_time < next
        {
            // Too late: its time has played.
            self.stats.frames_dropped += 1;
            return;
        }
        if let Some((&last, _)) = self.jb.last_key_value()
            && f.rtp_time > last
        {
            self.frame_ticks = (f.rtp_time - last).clamp(1, u64::from(self.clock) / 4);
        }
        self.jb.insert(f.rtp_time, Waiting { data: f.data, at });
        // Bounded however long playback is held.
        while self.buffered() > MAX_BUFFERED {
            self.jb.pop_first();
        }
    }

    /// Seconds of audio in the jitter buffer from the next frame.
    fn buffered(&self) -> f64 {
        let (Some((&first, _)), Some((&last, _))) =
            (self.jb.first_key_value(), self.jb.last_key_value())
        else {
            return 0.0;
        };
        let from = self.next.unwrap_or(first).min(first);
        (last + self.frame_ticks - from) as f64 / f64::from(self.clock)
    }

    fn ring_ahead(&self) -> f64 {
        self.ring.as_ref().map_or(0.0, |r| {
            (r.written() - r.consumed()) as f64 / f64::from(self.format.sample_rate)
        })
    }

    fn pump(&mut self) {
        let (playing, gain) = {
            let st = self.shared.lock();
            (st.playing, st.gain)
        };
        let Some(_) = self.decoder else { return };
        if self.ring.is_none() {
            if self.requested != Some(self.format) {
                self.requested = Some(self.format);
                (self.need_ring)(self.format);
            }
            return;
        }
        if let Some(r) = &mut self.ring {
            let want = (gain, !playing);
            if self.applied_gain != Some(want) {
                self.applied_gain = Some(want);
                r.set_gain(if self.enabled { gain } else { 0.0 });
                r.set_hold(!playing);
            }
        }
        if !playing {
            // Held: keep the buffer short so playback resumes live.
            while self.buffered() > self.target {
                self.jb.pop_first();
            }
            self.next = None;
            self.started = false;
            return;
        }
        if !self.started {
            let ready = self.buffered() >= self.target
                || self
                    .jb
                    .first_key_value()
                    .is_some_and(|(_, w)| w.at.elapsed().as_secs_f64() >= self.target);
            if !ready {
                return;
            }
            self.started = true;
            self.concealed_run = 0;
            self.next = self.jb.first_key_value().map(|(&k, _)| k);
            let first = !self.shared.lock().audio_started;
            if first {
                self.shared.lock().audio_started = true;
                self.shared.maybe_ready();
            }
        }
        // Catch up when far behind (accumulated delay).
        if self.buffered() > self.target + CATCH_UP
            && self.jb.len() > 1
            && let Some((k, _)) = self.jb.pop_first()
        {
            self.next = Some(k + self.frame_ticks);
            let removed =
                self.frame_ticks * u64::from(self.format.sample_rate) / u64::from(self.clock);
            self.stats.removed_samples_for_acceleration += removed;
        }
        while self.ring_ahead() < RING_AHEAD {
            // The next frame is not here: wait for it while the ring still
            // plays; conceal only when the device is about to starve.
            // A frame waits until it has spent the target delay in the
            // buffers (jitter buffer plus ring), absorbing network jitter.
            let ahead = self.ring_ahead();
            let have_next = self.next.is_some_and(|n| {
                self.jb.first_key_value().is_some_and(|(&k, w)| {
                    k <= n + self.frame_ticks / 2
                        && (w.at.elapsed().as_secs_f64() + ahead >= self.target || ahead < MIN_RING)
                })
            });
            if !have_next && ahead > MIN_RING {
                break;
            }
            if !self.produce() {
                break;
            }
        }
        self.publish_clock();
    }

    /// Writes the next frame (decoded or concealed) into the ring;
    /// `false` when playout stops to rebuffer.
    fn produce(&mut self) -> bool {
        let Some(next) = self.next else { return false };
        let rate = f64::from(self.format.sample_rate);
        let ticks_per_frame = f64::from(self.clock) / rate;
        let conceal_frames = (self.frame_ticks as f64 / ticks_per_frame).round() as usize;
        // Frames whose time has played (a concealment ran past them).
        while let Some((&k, _)) = self.jb.first_key_value()
            && k + self.frame_ticks / 2 < next
        {
            self.jb.pop_first();
            self.stats.frames_dropped += 1;
        }
        let entry = self.jb.first_key_value().map(|(&k, _)| k);
        let (data, waited) = match entry {
            Some(k) if k <= next + self.frame_ticks / 2 => {
                let w = self.jb.remove(&k).map(|w| (w.data, w.at.elapsed()));
                self.next = Some(k);
                match w {
                    Some((d, at)) => (Some(d), Some(at)),
                    None => (None, None),
                }
            }
            // A gap (a lost frame, a later one is here): conceal.
            Some(_) => (None, None),
            // Nothing to play: the ring runs dry (the device plays
            // silence) rather than running ahead of the sender's clock;
            // a long silence rebuffers.
            None => {
                if self.ring_ahead() <= 0.0 {
                    self.underrun_since.get_or_insert_with(Instant::now);
                }
                if self
                    .underrun_since
                    .is_some_and(|t| t.elapsed().as_secs_f64() > MAX_DELAY)
                {
                    self.started = false;
                    self.next = None;
                    self.underrun_since = None;
                }
                return false;
            }
        };
        self.underrun_since = None;
        let start_rtp = self.next.unwrap_or(next);
        let Some(dec) = &mut self.decoder else {
            return false;
        };
        let ok = dec.decode(
            data.as_deref(),
            conceal_frames * self.format.channels as usize,
            &mut self.out,
        );
        let channels = self.format.channels.max(1) as usize;
        if !ok || self.out.is_empty() {
            // Undecodable: conceal its length.
            self.out.clear();
            self.out.resize(conceal_frames * channels, 0.0);
        }
        if !self.enabled {
            self.out.iter_mut().for_each(|s| *s = 0.0);
        }
        let frames = (self.out.len() / channels) as u64;
        let concealed = data.is_none() || !ok;
        if concealed {
            self.concealed_run += 1;
            self.stats.concealed_samples += frames;
            if self.concealed_run == 1 {
                self.stats.concealment_events += 1;
            }
            if self.out.iter().all(|s| *s == 0.0) {
                self.stats.silent_concealed_samples += frames;
            }
        } else {
            self.concealed_run = 0;
        }
        // The time until the device plays it: the jitter buffer's wait
        // plus the audio queued ahead in the ring.
        let queued = self.ring_ahead();
        let Some(ring) = &mut self.ring else {
            return false;
        };
        let at = ring.written();
        let n = ring.write(&self.out) as u64;
        if n == 0 {
            return false;
        }
        self.segments.push_back((at, n, start_rtp, ticks_per_frame));
        while self.segments.len() > 64 {
            self.segments.pop_front();
        }
        let ticks = (frames as f64 * ticks_per_frame).round() as u64;
        self.next = Some(start_rtp + ticks.max(1));
        // Statistics (frames are samples per channel, as Chrome counts).
        let duration = frames as f64 / rate;
        self.stats.total_samples_received += frames;
        self.stats.total_samples_duration_us += (duration * 1e6) as u64;
        let peak = self.out.iter().fold(0.0f32, |m, s| m.max(s.abs())).min(1.0);
        self.stats.audio_level = (f64::from(peak) * 32767.0) as u32;
        self.stats.total_audio_energy_e9 +=
            (f64::from(peak) * f64::from(peak) * duration * 1e9) as u64;
        if let Some(w) = waited {
            self.stats.jitter_buffer_delay_us += ((w.as_secs_f64() + queued) * 1e6) as u64 * frames;
            self.stats.jitter_buffer_target_delay_us += (self.target * 1e6) as u64 * frames;
            self.stats.jitter_buffer_minimum_delay_us += (MIN_DELAY * 1e6) as u64 * frames;
            self.stats.jitter_buffer_emitted_count += frames;
        }
        true
    }

    /// The RTP time now heard, for lip sync.
    fn publish_clock(&mut self) {
        let Some(ring) = &self.ring else { return };
        let consumed = ring.consumed();
        while self
            .segments
            .front()
            .is_some_and(|s| s.0 + s.1 <= consumed && self.segments.len() > 1)
        {
            self.segments.pop_front();
        }
        let Some(&(start, frames, rtp, step)) = self.segments.front() else {
            return;
        };
        let into = consumed.saturating_sub(start).min(frames);
        let now_rtp = rtp + (into as f64 * step) as u64;
        self.shared.lock().audio_clock = Some((Instant::now(), now_rtp, self.clock, self.report));
    }

    fn periodic(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_stats) >= STATS_EVERY {
            self.last_stats = now;
            self.handle
                .send(RtcCommand::ReportDecode(Box::new(self.stats.clone())));
        }
        // The playback position, when no video track reports it.
        if now.duration_since(self.last_time) >= TIME_EVERY {
            self.last_time = now;
            let t = {
                let st = self.shared.lock();
                (!st.has_video && st.ready && st.playing).then(|| Shared::current_time(&st))
            };
            if let Some(t) = t {
                self.shared.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing: true,
                });
            }
        }
    }
}

// ------------------------------------------------------------------ video

#[cfg(feature = "native")]
enum VideoDecoder {
    Vpx(rustomium_media_native::vpx::VpxDecoder),
    Av1(rustomium_media_native::av1::Av1Decoder),
    Os(rustomium_media_native::os::OsVideoDecoder),
}

#[cfg(feature = "native")]
impl VideoDecoder {
    fn new(codec: FrameCodec) -> Result<VideoDecoder, String> {
        use rustomium_media_native::vpx::{VpxCodec, VpxDecoder};
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let e = |e: rustomium_media_native::video::VideoError| e.to_string();
        Ok(match codec {
            FrameCodec::Vp8 => {
                VideoDecoder::Vpx(VpxDecoder::new(VpxCodec::Vp8, cores.min(4)).map_err(e)?)
            }
            FrameCodec::Vp9 => {
                VideoDecoder::Vpx(VpxDecoder::new(VpxCodec::Vp9, cores.min(4)).map_err(e)?)
            }
            FrameCodec::Av1 => VideoDecoder::Av1(
                rustomium_media_native::av1::Av1Decoder::new(cores.clamp(2, 8)).map_err(e)?,
            ),
            FrameCodec::H264 => {
                if !crate::caps::os_codecs().h264 {
                    return Err("H.264 needs an OS decoder, and this system has none".into());
                }
                VideoDecoder::Os(
                    rustomium_media_native::os::OsVideoDecoder::new_low_latency(
                        rustomium_media_native::OsCodec::H264,
                    )
                    .map_err(e)?,
                )
            }
            _ => return Err(format!("{codec:?} is not a video codec")),
        })
    }

    fn decode(
        &mut self,
        data: &[u8],
        pts: i64,
        key: bool,
    ) -> Result<Vec<rustomium_media_native::video::Picture>, String> {
        let r = match self {
            VideoDecoder::Vpx(d) => d.decode(data, pts),
            VideoDecoder::Av1(d) => d.decode(data, pts),
            VideoDecoder::Os(d) => d.decode(data, pts, key),
        };
        r.map_err(|e| e.to_string())
    }
}

/// A decoded frame waiting for its render time.
struct Ready {
    at: Instant,
    frame: Frame,
}

struct VideoThread {
    shared: Arc<Shared>,
    handle: Arc<RtcHandle>,
    out: Arc<Mutex<VideoOut>>,
    enabled: bool,
    codec: Option<FrameCodec>,
    #[cfg(feature = "native")]
    decoder: Option<VideoDecoder>,
    need_key: bool,
    pending: VecDeque<Ready>,
    /// Smallest arrival − RTP time seen recently (µs) and when.
    base: Option<(f64, Instant)>,
    jitter: f64,
    last_transit: Option<f64>,
    stats: DecodeStats,
    last_presented: Option<Instant>,
    avg_interval: f64,
    last_stats: Instant,
    last_time: Instant,
    bad: u32,
}

impl VideoThread {
    fn new(
        shared: Arc<Shared>,
        handle: Arc<RtcHandle>,
        out: Arc<Mutex<VideoOut>>,
        enabled: bool,
    ) -> VideoThread {
        VideoThread {
            shared,
            handle,
            out,
            enabled,
            codec: None,
            #[cfg(feature = "native")]
            decoder: None,
            need_key: true,
            pending: VecDeque::new(),
            base: None,
            jitter: 0.0,
            last_transit: None,
            stats: DecodeStats::default(),
            last_presented: None,
            avg_interval: 1.0 / 30.0,
            last_stats: Instant::now(),
            last_time: Instant::now(),
            bad: 0,
        }
    }

    fn run(mut self, rx: &mpsc::Receiver<In>) {
        loop {
            let wait = self.pending.front().map_or(Duration::from_millis(50), |r| {
                r.at.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50))
            });
            match rx.recv_timeout(wait) {
                Ok(In::Frame(f, at)) => self.frame(*f, at),
                Ok(In::Enabled(e)) => self.enabled = e,
                Ok(In::Ring(_) | In::Wake | In::Local(_))
                | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(In::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.present();
            self.periodic();
        }
    }

    fn request_key(&mut self) {
        self.need_key = true;
        self.handle.send(RtcCommand::RequestKeyframe);
    }

    fn frame(&mut self, f: MediaFrame, received: Instant) {
        let arrived = self.shared.arrival(f.arrival_us, received);
        let rtp_us = f.rtp_time as f64 * 1e6 / f64::from(f.clock.max(1));
        let transit = f.arrival_us as f64 - rtp_us;
        if let Some(last) = self.last_transit {
            self.jitter += ((transit - last).abs() - self.jitter) / 16.0;
        }
        self.last_transit = Some(transit);
        // The base transit: the smallest recently, slowly forgotten (the
        // sender's clock may drift against ours).
        self.base = Some(match self.base {
            Some((b, t)) if b <= transit && t.elapsed() < Duration::from_secs(10) => (b, t),
            _ => (transit, Instant::now()),
        });
        if self.codec != Some(f.codec) {
            self.codec = Some(f.codec);
            #[cfg(feature = "native")]
            {
                self.decoder = match VideoDecoder::new(f.codec) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        eprintln!("rustomium: media: remote video: {e}");
                        None
                    }
                };
            }
            self.need_key = true;
        }
        if !f.contiguous && !f.keyframe {
            // A gap the retransmissions did not fill.
            self.request_key();
        }
        if self.need_key && !f.keyframe {
            self.stats.frames_dropped += 1;
            return;
        }
        self.decode(&f, rtp_us, arrived);
    }

    #[cfg(not(feature = "native"))]
    fn decode(&mut self, _f: &MediaFrame, _rtp_us: f64, _arrived: Instant) {}

    #[cfg(feature = "native")]
    fn decode(&mut self, f: &MediaFrame, rtp_us: f64, arrived: Instant) {
        use crate::av::picture::{color_of, ring_format, to_ring_layout};
        let Some(d) = &mut self.decoder else { return };
        let started = Instant::now();
        let pictures = match d.decode(&f.data, rtp_us as i64, f.keyframe) {
            Ok(p) => p,
            Err(e) => {
                self.bad += 1;
                if self.bad <= 3 {
                    eprintln!("rustomium: media: remote video decode error: {e}");
                }
                self.stats.frames_dropped += 1;
                self.request_key();
                return;
            }
        };
        self.bad = 0;
        self.need_key = false;
        self.stats.total_decode_time_us += started.elapsed().as_micros() as u64;
        for p in pictures {
            if p.width == 0 || p.height == 0 {
                continue;
            }
            self.stats.frames_decoded += 1;
            if f.keyframe {
                self.stats.key_frames_decoded += 1;
            }
            self.stats.frame_width = p.width;
            self.stats.frame_height = p.height;
            let color = color_of(&p, crate::ring::video::ColorInfo::default());
            let pts = p.pts as f64 / 1e6;
            let mut data = to_ring_layout(&p);
            if !self.enabled {
                // A disabled track renders black.
                let y = (p.width * p.height) as usize * if p.bit_depth > 8 { 2 } else { 1 };
                data[..y].fill(if p.bit_depth > 8 { 0 } else { 16 });
                data[y..].fill(128);
            }
            let frame = Frame {
                epoch: 0,
                pts,
                duration: self.avg_interval,
                size: (p.width, p.height),
                display: (p.width, p.height),
                format: ring_format(p.bit_depth),
                color,
                data,
            };
            let at = self.render_time(f, p.pts as f64, arrived);
            self.pending.push_back(Ready { at, frame });
            while self.pending.len() > MAX_PENDING_FRAMES {
                self.pending.pop_front();
                self.stats.frames_dropped += 1;
            }
        }
    }

    /// When a frame of RTP time `rtp_us` should show.
    fn render_time(&self, f: &MediaFrame, rtp_us: f64, arrived: Instant) -> Instant {
        let now = Instant::now();
        let delay = (0.02 + 2.0 * self.jitter / 1e6).min(0.2);
        // Arrival-smoothed: the frame's RTP time on the best transit seen.
        let own = match (self.base, self.shared.lock().arrival_zero) {
            (Some((base, _)), Some(zero)) => {
                let t = rtp_us + base;
                if t >= 0.0 {
                    zero + Duration::from_secs_f64(t / 1e6 + delay)
                } else {
                    arrived
                }
            }
            _ => arrived,
        };
        // Lip sync: when the audio clock reaches the frame's NTP time.
        let audio = self.shared.lock().audio_clock;
        if let (Some(vr), Some((at, a_rtp, a_clock, Some(ar)))) = (f.sender_clock, audio) {
            let v_ntp = sender_ntp(vr, f.rtp_time, f.clock.max(1));
            let a_ntp = sender_ntp(ar, a_rtp, a_clock.max(1)) + at.elapsed().as_secs_f64() * 1e6;
            let ahead = (v_ntp - a_ntp) / 1e6;
            if ahead.abs() < MAX_SYNC_WAIT {
                return if ahead > 0.0 {
                    now + Duration::from_secs_f64(ahead)
                } else {
                    now
                };
            }
        }
        own.max(now - Duration::from_millis(1))
            .min(now + Duration::from_secs(1))
    }

    fn present(&mut self) {
        let (playing, visible) = {
            let st = self.shared.lock();
            (st.playing, st.visible)
        };
        let now = Instant::now();
        let mut due = None;
        while self.pending.front().is_some_and(|r| r.at <= now) {
            if due.is_some() {
                self.stats.frames_dropped += 1;
            }
            due = self.pending.pop_front();
        }
        let Some(r) = due else { return };
        // A paused element keeps its last frame; a hidden page shows none.
        let first = self.shared.lock().video_size.is_none();
        if !playing && !first {
            return;
        }
        if !visible && !first {
            return;
        }
        let size = r.frame.display;
        if let Some(last) = self.last_presented {
            let gap = now.duration_since(last).as_secs_f64();
            if gap > (3.0 * self.avg_interval).max(self.avg_interval + 0.15) {
                self.stats.freeze_count += 1;
                self.stats.total_freezes_duration_us += (gap * 1e6) as u64;
            }
            self.avg_interval += (gap.min(1.0) - self.avg_interval) / 16.0;
            self.stats.total_inter_frame_delay_us += (gap * 1e6) as u64;
            self.stats.total_squared_inter_frame_delay_ms2 += (gap * gap * 1e6) as u64;
        }
        self.last_presented = Some(now);
        self.stats.frames_rendered += 1;
        self.out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .present(r.frame);
        let changed = {
            let mut st = self.shared.lock();
            let old = st.video_size.replace(size);
            st.quality = (
                self.stats.frames_rendered + self.stats.frames_dropped,
                self.stats.frames_dropped,
            );
            // A new size, or the first frame of a video track that joined
            // after the element became ready (audio first).
            (old != Some(size) && st.ready).then_some(size)
        };
        if let Some((width, height)) = changed {
            self.shared.emit(PlayerEvent::VideoSize { width, height });
        } else if first {
            self.shared.maybe_ready();
        }
    }

    fn periodic(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_stats) >= STATS_EVERY {
            self.last_stats = now;
            self.handle
                .send(RtcCommand::ReportDecode(Box::new(self.stats.clone())));
        }
        if now.duration_since(self.last_time) >= TIME_EVERY {
            self.last_time = now;
            let t = {
                let st = self.shared.lock();
                (st.ready && st.playing).then(|| (Shared::current_time(&st), st.quality))
            };
            if let Some((t, (total, dropped))) = t {
                self.shared.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing: true,
                });
                self.shared.emit(PlayerEvent::Quality { total, dropped });
            }
        }
    }
}
