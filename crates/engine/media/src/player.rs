//! One media element's pipeline in the media process
//! (docs/design-media.md §5): download ([`crate::source`]), demux and
//! decode ([`crate::decode`]) on their own threads, and a control thread
//! that feeds the PCM ring to the browser's audio service, follows the
//! audio clock and reports to the renderer.
//!
//! - **Clock.** The audio service's read position in the ring is the
//!   clock: the player maps ring frames back to media time (a list of
//!   written segments), so `currentTime` is the time of the audio being
//!   mixed. Nothing here depends on the renderer's timers: a hidden tab's
//!   audio keeps playing, and `timeupdate` comes from here at 4 Hz.
//! - **Pause** holds the ring (the queued audio waits), **seek** discards
//!   it, **volume** is the ring's gain: all take effect at once.
//! - **`playbackRate`** time-stretches with WSOLA (the pitch stays, as
//!   `preservesPitch` asks by default), or resamples when `preservesPitch`
//!   is false (the pitch follows the rate).
//! - **`loop`** is gapless: the decoder starts over at the end and the
//!   renderer learns when the audible position wraps.
//! - Idle players cost nothing: a paused player's threads block.

use std::collections::VecDeque;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustomium_net::{Destination, NetClient};

use crate::audio::resample::Resampler;
use crate::audio::stretch::Stretch;
use crate::decode::{AudioDecoder, DecodeError, Decoded, StreamInfo};
use crate::protocol::{
    MAX_RANGES, MediaErrorCode, NetworkActivity, PlayerEvent, Preload, ReadyState, RendererToMedia,
};
use crate::ring::pcm::{PcmFormat, PcmRingWriter};
use crate::source::{self, SourceConfig, SourceEvent, SourceHandle};

/// Seconds of decoded audio kept ready ahead of the ring.
const DECODE_AHEAD: f64 = 2.0;
/// `timeupdate` while playing: every 250 ms.
const TIME_EVERY: Duration = Duration::from_millis(250);
/// How often a playing player tops up its ring.
const PUMP_EVERY: Duration = Duration::from_millis(40);
/// How often the download is checked for stalls while loading.
const STALL_CHECK: Duration = Duration::from_millis(500);
/// Buffered audio for `HAVE_FUTURE_DATA` and `HAVE_ENOUGH_DATA`.
const FUTURE_SECONDS: f64 = 0.25;
const ENOUGH_SECONDS: f64 = 1.0;

/// Sends a player's events (with the load they belong to) to the renderer.
pub type EventSink = Arc<dyn Fn(u64, PlayerEvent) + Send + Sync>;
/// Asks the browser for a PCM ring of this format.
pub type RingRequest = Arc<dyn Fn(PcmFormat) + Send + Sync>;

/// Inputs of the control thread.
#[derive(Debug)]
enum Input {
    /// A renderer command.
    Command(RendererToMedia),
    /// The browser's PCM ring arrived.
    Ring(PcmRingWriter),
    /// The download of load `.0`.
    Source(u64, SourceEvent),
    /// The decoder of load `.0`.
    Decoder(u64, DecoderNote),
    /// End the player.
    Stop,
}

/// What the decode thread tells the control thread.
#[derive(Debug)]
enum DecoderNote {
    /// The resource was probed.
    Opened(StreamInfo),
    /// It cannot be played.
    Failed(DecodeError),
    /// New decoded data or a finished seek.
    Data,
}

/// The decode thread's queue, shared with the control thread.
#[derive(Default)]
struct Queue {
    chunks: VecDeque<Decoded>,
    frames: usize,
    /// Decoded to the end (and not looping).
    eof: bool,
    /// A seek for the decode thread: (sequence, seconds).
    seek: Option<(u64, f64)>,
    /// The last finished seek: (sequence, position reached).
    seeked: Option<(u64, f64)>,
    looping: bool,
    stop: bool,
    error: Option<DecodeError>,
    /// Frames of the format, for the queue limit.
    max_frames: usize,
}

struct DecodeShared {
    queue: Mutex<Queue>,
    cv: Condvar,
}

impl DecodeShared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The decode thread of one load.
fn decode_thread(
    shared: &DecodeShared,
    source: Box<dyn symphonia::core::io::MediaSource>,
    hint: Option<String>,
    handle: &SourceHandle,
    note: &dyn Fn(DecoderNote),
) {
    let mut decoder = match AudioDecoder::open(source, hint.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            if !shared.lock().stop {
                note(DecoderNote::Failed(e));
            }
            return;
        }
    };
    let info = decoder.info().clone();
    shared.lock().max_frames = (f64::from(info.format.sample_rate) * DECODE_AHEAD) as usize;
    note(DecoderNote::Opened(info));
    let mut q = shared.lock();
    loop {
        if q.stop {
            return;
        }
        if let Some((seq, t)) = q.seek.take() {
            drop(q);
            handle.resume();
            let result = decoder.seek(t);
            q = shared.lock();
            match result {
                Ok(reached) => {
                    q.chunks.clear();
                    q.frames = 0;
                    q.eof = false;
                    q.error = None;
                    if q.seek.is_none() {
                        q.seeked = Some((seq, reached));
                    }
                    drop(q);
                    note(DecoderNote::Data);
                    q = shared.lock();
                }
                Err(DecodeError::Interrupted) => {
                    // A newer seek or the end interrupted this one.
                    if q.seek.is_none() && !q.stop {
                        q.seek = Some((seq, t));
                    }
                }
                Err(e) => {
                    q.error = Some(e);
                    drop(q);
                    note(DecoderNote::Data);
                    q = shared.lock();
                }
            }
            continue;
        }
        if q.eof && q.looping {
            // Gapless loop: start over right after the end.
            q.eof = false;
            drop(q);
            handle.resume();
            let r = decoder.seek(0.0);
            q = shared.lock();
            if let Err(e) = r
                && e != DecodeError::Interrupted
            {
                q.error = Some(e);
            }
            continue;
        }
        if q.eof || q.error.is_some() || q.frames >= q.max_frames {
            q = shared.cv.wait(q).unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        drop(q);
        let result = decoder.next_chunk();
        q = shared.lock();
        match result {
            Ok(Some(chunk)) => {
                if q.seek.is_none() {
                    q.frames +=
                        chunk.samples.len() / decoder.info().format.channels.max(1) as usize;
                    q.chunks.push_back(chunk);
                    drop(q);
                    note(DecoderNote::Data);
                    q = shared.lock();
                }
            }
            Ok(None) => {
                q.eof = true;
                drop(q);
                note(DecoderNote::Data);
                q = shared.lock();
            }
            Err(DecodeError::Interrupted) => {
                if q.seek.is_none() && !q.stop {
                    // Interrupted without a seek (a stale interrupt): go on.
                    handle.resume();
                }
            }
            Err(e) => {
                q.error = Some(e);
                drop(q);
                note(DecoderNote::Data);
                q = shared.lock();
            }
        }
    }
}

/// A run of ring frames and the media time they play.
#[derive(Debug, Clone, Copy)]
struct Segment {
    ring_start: u64,
    frames: u64,
    media_start: f64,
    /// Media seconds per ring frame.
    step: f64,
}

/// How audio is played at a rate other than 1.
enum RateEngine {
    /// Pitch follows the rate.
    Resample(Resampler),
    /// Pitch kept.
    Stretch(Stretch),
}

impl RateEngine {
    fn new(format: PcmFormat, rate: f64, preserves_pitch: bool) -> RateEngine {
        if preserves_pitch {
            RateEngine::Stretch(Stretch::new(format.sample_rate, format.channels, rate))
        } else {
            let mut r = Resampler::variable(format.channels);
            r.set_ratio(1.0 / rate);
            RateEngine::Resample(r)
        }
    }

    fn push(&mut self, samples: &[f32]) {
        match self {
            RateEngine::Resample(r) => r.push(samples),
            RateEngine::Stretch(s) => s.push(samples),
        }
    }

    fn take(&mut self, channels: usize) -> Vec<f32> {
        let ready = match self {
            RateEngine::Resample(r) => r.ready(),
            RateEngine::Stretch(s) => s.ready(),
        };
        let mut out = vec![0.0; ready * channels];
        let n = match self {
            RateEngine::Resample(r) => r.pull(&mut out),
            RateEngine::Stretch(s) => s.pull(&mut out),
        };
        out.truncate(n * channels);
        out
    }

    fn reset(&mut self) {
        match self {
            RateEngine::Resample(r) => r.reset(),
            RateEngine::Stretch(s) => s.reset(),
        }
    }
}

/// One load: its download and decoder.
struct Session {
    load: u64,
    source: SourceHandle,
    decode: Arc<DecodeShared>,
    info: Option<StreamInfo>,
    video_element: bool,
    metadata_sent: bool,
    seek_seq: u64,
    /// Waiting for the decode thread to finish seek `seek_seq`.
    seeking: bool,
    /// Something was decoded since the load or the last seek.
    had_data: bool,
    failed: bool,
    last_stall_check: Instant,
    complete: bool,
}

/// The control thread's state.
struct Player {
    events: EventSink,
    need_ring: RingRequest,
    net: Option<NetClient>,
    ring: Option<PcmRingWriter>,
    ring_format: Option<PcmFormat>,
    ring_requested: Option<PcmFormat>,
    session: Option<Session>,
    playing: bool,
    volume: f32,
    muted: bool,
    rate: f64,
    looping: bool,
    preload: Preload,
    /// Position when no audio is queued (seconds).
    position: f64,
    segments: VecDeque<Segment>,
    /// Ring indices where playback wraps to the start (`loop`).
    wraps: VecDeque<u64>,
    /// Converted samples waiting for ring space: (samples, media start,
    /// step).
    pending: Option<(Vec<f32>, f64, f64)>,
    resampler: Option<RateEngine>,
    preserves_pitch: bool,
    /// Media time of the next frame out of the resampler.
    resampled_pos: f64,
    /// End of the last chunk taken from the queue (to detect loops).
    last_end: Option<f64>,
    ready: ReadyState,
    ended: bool,
    last_time: Option<Instant>,
    tx: mpsc::Sender<Input>,
}

impl Player {
    fn emit(&self, event: PlayerEvent) {
        let load = self.session.as_ref().map_or(0, |s| s.load);
        (self.events)(load, event);
    }

    fn format(&self) -> Option<PcmFormat> {
        self.session.as_ref()?.info.as_ref().map(|i| i.format)
    }

    fn gain(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    /// The current playback position (the audio clock).
    fn current_time(&self) -> f64 {
        let Some(ring) = &self.ring else {
            return self.position;
        };
        let consumed = ring.consumed();
        let mut t = self.position;
        for s in &self.segments {
            if consumed < s.ring_start {
                break;
            }
            let into = (consumed - s.ring_start).min(s.frames);
            t = s.media_start + into as f64 * s.step;
        }
        t
    }

    fn duration(&self) -> Option<f64> {
        self.session.as_ref()?.info.as_ref()?.duration
    }

    fn stop_session(&mut self) {
        if let Some(s) = self.session.take() {
            {
                let mut q = s.decode.lock();
                q.stop = true;
            }
            s.decode.cv.notify_all();
            s.source.close();
        }
        self.discard_queued();
        self.ready = ReadyState::Nothing;
        self.ended = false;
        self.position = 0.0;
        self.last_end = None;
    }

    /// Drops everything queued for the ring (a seek or a new load).
    fn discard_queued(&mut self) {
        if let Some(r) = &mut self.ring {
            r.discard_queued();
            r.resume_stream();
        }
        self.segments.clear();
        self.wraps.clear();
        self.pending = None;
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
    }

    fn load(&mut self, cmd: RendererToMedia) {
        let RendererToMedia::Load {
            load,
            url,
            cors,
            origin,
            referrer,
            preload,
            video,
            play,
            ..
        } = cmd
        else {
            return;
        };
        self.stop_session();
        self.playing = play;
        self.preload = if play { Preload::Auto } else { preload };
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
        }
        let Some(net) = self.net.clone() else {
            (self.events)(
                load,
                PlayerEvent::Error {
                    code: MediaErrorCode::SrcNotSupported,
                    message: "no network connection".into(),
                },
            );
            return;
        };
        let tx = self.tx.clone();
        let (handle, reader) = source::open(
            net,
            SourceConfig {
                url: url.clone(),
                cors,
                origin,
                referrer,
                destination: if video {
                    Destination::Video
                } else {
                    Destination::Audio
                },
            },
            self.preload,
            Box::new(move |e| {
                let _ = tx.send(Input::Source(load, e));
            }),
        );
        let decode = Arc::new(DecodeShared {
            queue: Mutex::new(Queue {
                looping: self.looping,
                max_frames: 48_000,
                ..Queue::default()
            }),
            cv: Condvar::new(),
        });
        let hint = extension_hint(&url);
        let d = decode.clone();
        let h = handle.clone();
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-media-decode".into())
            .spawn(move || {
                decode_thread(&d, Box::new(reader), hint, &h, &|n| {
                    let _ = tx.send(Input::Decoder(load, n));
                });
            });
        self.session = Some(Session {
            load,
            source: handle,
            decode,
            info: None,
            video_element: video,
            metadata_sent: false,
            seek_seq: 0,
            seeking: false,
            had_data: false,
            failed: false,
            last_stall_check: Instant::now(),
            complete: false,
        });
    }

    fn fail(&mut self, code: MediaErrorCode, message: String) {
        let Some(s) = &mut self.session else { return };
        if s.failed {
            return;
        }
        s.failed = true;
        s.source.close();
        {
            let mut q = s.decode.lock();
            q.stop = true;
        }
        s.decode.cv.notify_all();
        self.playing = false;
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
        }
        let message: String = message.chars().take(512).collect();
        self.emit(PlayerEvent::Error { code, message });
    }

    fn command(&mut self, cmd: RendererToMedia) {
        match cmd {
            RendererToMedia::Load { .. } => self.load(cmd),
            RendererToMedia::Reset { .. } => {
                self.stop_session();
                self.playing = false;
                if let Some(r) = &mut self.ring {
                    r.set_hold(true);
                }
            }
            RendererToMedia::Play { .. } => {
                self.playing = true;
                self.ended = false;
                if self.preload != Preload::Auto {
                    self.preload = Preload::Auto;
                    if let Some(s) = &self.session {
                        s.source.set_preload(Preload::Auto);
                    }
                }
                if let Some(r) = &mut self.ring {
                    r.set_hold(false);
                }
                self.last_time = None;
                self.pump();
            }
            RendererToMedia::Pause { .. } => {
                if let Some(r) = &mut self.ring {
                    r.set_hold(true);
                }
                self.playing = false;
                let t = self.current_time();
                self.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing: false,
                });
            }
            RendererToMedia::Seek { seconds, .. } => self.seek(seconds),
            RendererToMedia::SetVolume { volume, muted, .. } => {
                self.volume = volume;
                self.muted = muted;
                let g = self.gain();
                if let Some(r) = &mut self.ring {
                    r.set_gain(g);
                }
            }
            RendererToMedia::SetRate {
                rate,
                preserves_pitch,
                ..
            } => self.set_rate(rate, preserves_pitch),
            RendererToMedia::SetPreload { preload, .. } => {
                if !self.playing {
                    self.preload = preload;
                }
                if let Some(s) = &self.session {
                    s.source.set_preload(self.preload);
                }
            }
            RendererToMedia::SetLoop { looping, .. } => {
                self.looping = looping;
                if let Some(s) = &self.session {
                    s.decode.lock().looping = looping;
                    s.decode.cv.notify_all();
                }
            }
        }
    }

    fn set_rate(&mut self, rate: f64, preserves_pitch: bool) {
        let rate = if rate > 0.0 { rate } else { 1.0 };
        if (rate - self.rate).abs() < 1e-9 && preserves_pitch == self.preserves_pitch {
            return;
        }
        self.rate = rate;
        self.preserves_pitch = preserves_pitch;
        self.resampler = match self.format() {
            Some(f) if (rate - 1.0).abs() >= 1e-9 => {
                Some(RateEngine::new(f, rate, preserves_pitch))
            }
            _ => None,
        };
        // Audio already queued plays at the old rate; drop it so the change
        // is heard at once, and continue from the current position.
        let t = self.current_time();
        if self.session.as_ref().is_some_and(|s| s.info.is_some()) {
            self.seek_internal(t, false);
        }
    }

    fn seek(&mut self, seconds: f64) {
        let mut t = seconds.max(0.0);
        if let Some(d) = self.duration() {
            t = t.min(d);
        }
        self.seek_internal(t, true);
    }

    fn seek_internal(&mut self, t: f64, report: bool) {
        let Some(s) = &mut self.session else { return };
        if s.info.is_none() {
            return;
        }
        s.seek_seq += 1;
        s.seeking = report;
        s.had_data = false;
        {
            let mut q = s.decode.lock();
            q.seek = Some((s.seek_seq, t));
            q.chunks.clear();
            q.frames = 0;
            q.eof = false;
            q.seeked = None;
        }
        s.decode.cv.notify_all();
        s.source.interrupt();
        self.discard_queued();
        self.position = t;
        self.resampled_pos = t;
        self.last_end = None;
        self.ended = false;
        if report {
            self.set_ready(ReadyState::Metadata);
        }
    }

    fn set_ready(&mut self, state: ReadyState) {
        if state != self.ready {
            self.ready = state;
            self.emit(PlayerEvent::ReadyState(state));
        }
    }

    fn decoder_note(&mut self, note: DecoderNote) {
        match note {
            DecoderNote::Opened(info) => {
                let Some(s) = &mut self.session else { return };
                if info.has_video && s.video_element {
                    self.fail(
                        MediaErrorCode::SrcNotSupported,
                        "video decoding is not supported yet".into(),
                    );
                    return;
                }
                let duration = info.duration;
                let format = info.format;
                s.info = Some(info);
                if let (Some(d), Some(total)) = (duration, s.source.total()) {
                    s.source.set_bytes_per_second(total as f64 / d.max(0.001));
                }
                let seekable = s.source.seekable() && duration.is_some();
                s.metadata_sent = true;
                if self.rate != 1.0 {
                    self.resampler = Some(RateEngine::new(format, self.rate, self.preserves_pitch));
                }
                self.emit(PlayerEvent::Metadata {
                    duration: duration.unwrap_or(f64::INFINITY),
                    seekable,
                    video: None,
                });
                self.set_ready(ReadyState::Metadata);
                if self.ring_format != Some(format) && self.ring_requested != Some(format) {
                    self.ring_requested = Some(format);
                    (self.need_ring)(format);
                }
                self.report_buffered();
            }
            DecoderNote::Failed(e) => self.decode_failed(e),
            DecoderNote::Data => {}
        }
        self.pump();
    }

    fn decode_failed(&mut self, e: DecodeError) {
        let metadata = self.session.as_ref().is_some_and(|s| s.metadata_sent);
        let (code, message) = match e {
            DecodeError::Interrupted => return,
            DecodeError::Unsupported(m) => (MediaErrorCode::SrcNotSupported, m),
            DecodeError::Corrupt(m) if metadata => (MediaErrorCode::Decode, m),
            DecodeError::Network(m) if metadata => (MediaErrorCode::Network, m),
            DecodeError::Corrupt(m) | DecodeError::Network(m) => {
                (MediaErrorCode::SrcNotSupported, m)
            }
        };
        self.fail(code, message);
    }

    fn source_event(&mut self, event: SourceEvent) {
        match event {
            SourceEvent::Head { .. } => {}
            SourceEvent::Progress => {
                self.emit(PlayerEvent::Network(NetworkActivity::Progress));
                self.report_buffered();
            }
            SourceEvent::Suspended => self.emit(PlayerEvent::Network(NetworkActivity::Suspended)),
            SourceEvent::Stalled => self.emit(PlayerEvent::Network(NetworkActivity::Stalled)),
            SourceEvent::Complete => {
                if let Some(s) = &mut self.session {
                    s.complete = true;
                }
                self.report_buffered();
                self.emit(PlayerEvent::Network(NetworkActivity::Complete));
            }
            SourceEvent::Failed(e) => {
                let metadata = self.session.as_ref().is_some_and(|s| s.metadata_sent);
                let code = if metadata {
                    MediaErrorCode::Network
                } else {
                    MediaErrorCode::SrcNotSupported
                };
                self.fail(code, e.to_string());
            }
        }
    }

    /// Reports the downloaded byte ranges as time ranges (a byte maps to
    /// its share of the duration: exact for constant bit rates).
    fn report_buffered(&self) {
        let Some(s) = &self.session else { return };
        let (Some(duration), Some(total)) = (self.duration(), s.source.total()) else {
            return;
        };
        if total == 0 {
            return;
        }
        let mut ranges: Vec<(f64, f64)> = Vec::new();
        for (a, b) in s.source.buffered() {
            let ta = a as f64 / total as f64 * duration;
            let tb = (b as f64 / total as f64 * duration).min(duration);
            match ranges.last_mut() {
                // Ranges closer than 0.1 s merge (the mapping is
                // approximate anyway).
                Some(last) if ta <= last.1 + 0.1 => last.1 = last.1.max(tb),
                _ => ranges.push((ta, tb)),
            }
        }
        if s.complete {
            ranges = vec![(0.0, duration)];
        }
        ranges.truncate(MAX_RANGES);
        self.emit(PlayerEvent::Buffered(ranges));
    }

    /// Frames queued but not yet played (ring + pending + decoded).
    fn ahead_seconds(&self) -> f64 {
        let Some(f) = self.format() else { return 0.0 };
        let rate = f64::from(f.sample_rate);
        let channels = f.channels.max(1) as usize;
        let ring = self.ring.as_ref().map_or(0, |r| r.written() - r.consumed());
        let pending = self.pending.as_ref().map_or(0, |p| p.0.len() / channels);
        let queued = self.session.as_ref().map_or(0, |s| s.decode.lock().frames);
        (ring as f64 + pending as f64 + queued as f64) / rate
    }

    /// Moves decoded audio into the ring and updates the ready state, the
    /// end, loops and `timeupdate`.
    fn pump(&mut self) {
        let Some(s) = &mut self.session else { return };
        if s.failed || s.info.is_none() {
            return;
        }
        let channels = s.info.as_ref().map_or(1, |i| i.format.channels.max(1)) as usize;
        let sample_rate = f64::from(s.info.as_ref().map_or(48_000, |i| i.format.sample_rate));
        // A finished seek.
        let (seeked, error, eof) = {
            let mut q = s.decode.lock();
            let seeked = q.seeked.take().filter(|&(seq, _)| seq == s.seek_seq);
            (seeked, q.error.take(), q.eof)
        };
        if let Some(e) = error {
            self.decode_failed(e);
            return;
        }
        let mut seek_done = None;
        if let Some((_, reached)) = seeked {
            self.position = reached;
            self.resampled_pos = reached;
            if self.session.as_ref().is_some_and(|s| s.seeking) {
                seek_done = Some(reached);
            }
        }
        // Fill the ring.
        if let Some(ring) = &mut self.ring {
            loop {
                if self.pending.is_none() {
                    let Some(s) = &self.session else { break };
                    let chunk = {
                        let mut q = s.decode.lock();
                        let c = q.chunks.pop_front();
                        if let Some(c) = &c {
                            q.frames = q.frames.saturating_sub(c.samples.len() / channels);
                        }
                        c
                    };
                    let Some(chunk) = chunk else { break };
                    s.decode.cv.notify_all();
                    let frames = chunk.samples.len() / channels;
                    // A jump back to the start: the loop wrapped.
                    if self
                        .last_end
                        .is_some_and(|end| chunk.start + 0.05 < end && chunk.start < 0.05)
                    {
                        self.wraps.push_back(ring.written());
                    }
                    self.last_end = Some(chunk.start + frames as f64 / sample_rate);
                    match &mut self.resampler {
                        Some(r) => {
                            r.push(&chunk.samples);
                            let out = r.take(channels);
                            let n = out.len() / channels;
                            let step = self.rate / sample_rate;
                            let start = if chunk.start + 0.05 < self.resampled_pos {
                                chunk.start
                            } else {
                                self.resampled_pos
                            };
                            self.resampled_pos = start + n as f64 * step;
                            self.pending = Some((out, start, step));
                        }
                        None => {
                            self.pending = Some((chunk.samples, chunk.start, 1.0 / sample_rate));
                        }
                    }
                }
                let Some((samples, start, step)) = self.pending.take() else {
                    break;
                };
                let at = ring.written();
                let wrote = ring.write(&samples);
                if wrote > 0 {
                    let seg = Segment {
                        ring_start: at,
                        frames: wrote as u64,
                        media_start: start,
                        step,
                    };
                    match self.segments.back_mut() {
                        Some(last)
                            if last.ring_start + last.frames == at
                                && (last.step - step).abs() < 1e-12
                                && (last.media_start + last.frames as f64 * last.step - start)
                                    .abs()
                                    < 1e-3 =>
                        {
                            last.frames += wrote as u64;
                        }
                        _ => self.segments.push_back(seg),
                    }
                    if let Some(s) = &mut self.session {
                        s.had_data = true;
                    }
                }
                if wrote * channels < samples.len() {
                    let rest = samples[wrote * channels..].to_vec();
                    self.pending = Some((rest, start + wrote as f64 * step, step));
                    break;
                }
            }
            // Forget segments the clock has passed (keep the current one).
            let consumed = ring.consumed();
            while self.segments.len() > 1
                && self
                    .segments
                    .get(1)
                    .is_some_and(|s| s.ring_start <= consumed)
            {
                if let Some(s) = self.segments.pop_front() {
                    self.position = s.media_start + s.frames as f64 * s.step;
                }
            }
        } else if let Some(s) = &mut self.session
            && s.decode.lock().frames > 0
        {
            s.had_data = true;
        }
        // Ready state.
        let ahead = self.ahead_seconds();
        let (had_data, complete) = self
            .session
            .as_ref()
            .map_or((false, false), |s| (s.had_data, s.complete));
        let ready = if seek_done.is_none() && self.session.as_ref().is_some_and(|s| s.seeking) {
            ReadyState::Metadata
        } else if eof || complete || ahead >= ENOUGH_SECONDS {
            if had_data || eof {
                ReadyState::EnoughData
            } else {
                ReadyState::Metadata
            }
        } else if ahead >= FUTURE_SECONDS {
            ReadyState::FutureData
        } else if ahead > 0.0 || had_data {
            ReadyState::CurrentData
        } else {
            ReadyState::Metadata
        };
        self.set_ready(ready);
        if let Some(t) = seek_done {
            if let Some(s) = &mut self.session {
                s.seeking = false;
            }
            self.emit(PlayerEvent::Seeked { seconds: t });
        }
        // Loops that became audible.
        if let Some(ring) = &self.ring {
            let consumed = ring.consumed();
            while self.wraps.front().is_some_and(|&w| w <= consumed) {
                self.wraps.pop_front();
                self.emit(PlayerEvent::Looped);
            }
        }
        // The end: everything decoded and played.
        let drained = self.pending.is_none()
            && self
                .ring
                .as_ref()
                .is_none_or(|r| r.consumed() >= r.written())
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.decode.lock().chunks.is_empty());
        if eof && drained && !self.ended && !self.looping && ready == ReadyState::EnoughData {
            self.ended = true;
            if let Some(r) = &mut self.ring {
                r.end_of_stream();
                r.set_hold(true);
            }
            let end = self.duration().unwrap_or_else(|| self.current_time());
            self.position = end;
            self.segments.clear();
            self.playing = false;
            self.emit(PlayerEvent::Time {
                seconds: end,
                advancing: false,
            });
            self.emit(PlayerEvent::Ended);
            return;
        }
        // `timeupdate`.
        if self.playing && self.ring.is_some() {
            let due = self.last_time.is_none_or(|t| t.elapsed() >= TIME_EVERY);
            if due {
                self.last_time = Some(Instant::now());
                let advancing = ready >= ReadyState::FutureData || ahead > 0.0;
                let t = self.current_time();
                self.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing,
                });
            }
        }
    }

    fn tick(&mut self) {
        self.pump();
        if let Some(s) = &mut self.session
            && s.last_stall_check.elapsed() >= STALL_CHECK
        {
            s.last_stall_check = Instant::now();
            let tx = self.tx.clone();
            let load = s.load;
            source::check_stall(&s.source, &|e| {
                let _ = tx.send(Input::Source(load, e));
            });
        }
    }

    fn timeout(&self) -> Option<Duration> {
        let session = self.session.as_ref()?;
        if session.failed {
            return None;
        }
        if self.playing && self.ring.is_some() && !self.ended {
            return Some(PUMP_EVERY);
        }
        // Seeking, or about to play: watch the download. A paused player
        // waits for messages only (no timer).
        if session.seeking || (self.playing && !session.complete) {
            return Some(STALL_CHECK);
        }
        None
    }

    fn set_ring(&mut self, mut ring: PcmRingWriter) {
        let format = ring.layout().format;
        ring.set_gain(self.gain());
        ring.set_hold(!self.playing);
        self.ring_format = Some(format);
        self.ring_requested = None;
        self.segments.clear();
        self.wraps.clear();
        self.ring = Some(ring);
        self.pump();
    }
}

/// Guesses the container from a URL's file extension (a hint only; the
/// probe decides).
fn extension_hint(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    (ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric())).then_some(ext)
}

/// A running player (owned by the media process).
pub struct PlayerHandle {
    tx: mpsc::Sender<Input>,
}

impl std::fmt::Debug for PlayerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayerHandle").finish_non_exhaustive()
    }
}

impl PlayerHandle {
    /// Starts a player's control thread.
    pub fn start(
        net: Option<NetClient>,
        events: EventSink,
        need_ring: RingRequest,
    ) -> PlayerHandle {
        let (tx, rx) = mpsc::channel();
        let mut player = Player {
            events,
            need_ring,
            net,
            ring: None,
            ring_format: None,
            ring_requested: None,
            session: None,
            playing: false,
            volume: 1.0,
            muted: false,
            rate: 1.0,
            looping: false,
            preload: Preload::Metadata,
            position: 0.0,
            segments: VecDeque::new(),
            wraps: VecDeque::new(),
            pending: None,
            resampler: None,
            preserves_pitch: true,
            resampled_pos: 0.0,
            last_end: None,
            ready: ReadyState::Nothing,
            ended: false,
            last_time: None,
            tx: tx.clone(),
        };
        let _ = std::thread::Builder::new()
            .name("rustomium-media-player".into())
            .spawn(move || {
                loop {
                    let input = match player.timeout() {
                        Some(t) => match rx.recv_timeout(t) {
                            Ok(i) => Some(i),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        },
                        None => match rx.recv() {
                            Ok(i) => Some(i),
                            Err(_) => break,
                        },
                    };
                    let current = player.session.as_ref().map(|s| s.load);
                    match input {
                        None => player.tick(),
                        Some(Input::Stop) => break,
                        Some(Input::Command(cmd)) => player.command(cmd),
                        Some(Input::Ring(ring)) => player.set_ring(ring),
                        Some(Input::Source(load, e)) if Some(load) == current => {
                            player.source_event(e);
                        }
                        Some(Input::Decoder(load, n)) if Some(load) == current => {
                            player.decoder_note(n);
                        }
                        // A previous load's news.
                        Some(Input::Source(..) | Input::Decoder(..)) => {}
                    }
                }
                player.stop_session();
            });
        PlayerHandle { tx }
    }

    /// Passes a renderer command.
    pub fn command(&self, cmd: RendererToMedia) {
        let _ = self.tx.send(Input::Command(cmd));
    }

    /// Hands over the browser's PCM ring.
    pub fn ring(&self, ring: PcmRingWriter) {
        let _ = self.tx.send(Input::Ring(ring));
    }
}

impl Drop for PlayerHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Input::Stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_hints() {
        assert_eq!(
            extension_hint("https://a/b/c.MP3?x=1#t"),
            Some("mp3".into())
        );
        assert_eq!(extension_hint("https://a/b/c"), None);
        assert_eq!(extension_hint("https://a/b.c/d"), None);
        assert_eq!(extension_hint("data:audio/wav;base64,AAAA"), None);
    }
}
