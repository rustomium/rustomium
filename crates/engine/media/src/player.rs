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
//! - **Video** (`<video>` with WebM/MP4): the `av` pipeline
//!   replaces the decode thread (a demux thread feeding the same audio
//!   queue, plus a video thread writing the frame ring). The control thread
//!   publishes its clock to the video thread (a shared anchored clock). Without an
//!   audio track (or with one we cannot decode, which is logged and
//!   skipped) a wall clock drives playback: ready states come from the
//!   decoded video, `ended` from the end of the last frame, and `loop`
//!   wraps the clock when the video's last frame ends (the demuxer has
//!   already started over, as for audio).

use std::collections::VecDeque;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustomium_net::{Destination, NetClient};

use crate::audio::resample::Resampler;
use crate::audio::stretch::Stretch;
use crate::av::{MediaClock, OpenedVideo, VideoOut};
use crate::decode::{AudioDecoder, DecodeError, Decoded};
use crate::mse::MseShared;
use crate::protocol::MseCommand;
use crate::protocol::{
    GrabbedFrame, MAX_GRAB_BYTES, MAX_RANGES, MediaErrorCode, NetworkActivity, PlayerEvent,
    Preload, ReadyState, RendererToMedia,
};
use crate::ring::convert::frame_to_rgba;
use crate::ring::pcm::{PcmFormat, PcmRingWriter};
use crate::ring::video::VideoRingWriter;
use crate::source::{self, NetSource, SourceConfig, SourceEvent, SourceHandle};

pub use crate::av::VideoRingRequest;

/// Seconds of decoded audio kept ready ahead of the ring.
pub(crate) const DECODE_AHEAD: f64 = 2.0;
/// `timeupdate` while playing: every 250 ms.
const TIME_EVERY: Duration = Duration::from_millis(250);
/// How often a playing player tops up its ring.
const PUMP_EVERY: Duration = Duration::from_millis(40);
/// How often the download is checked for stalls while loading.
const STALL_CHECK: Duration = Duration::from_millis(500);
/// How often a player at rest looks at its paused download.
const HOLD_CHECK: Duration = Duration::from_secs(5);
/// Buffered media for `HAVE_FUTURE_DATA` and `HAVE_ENOUGH_DATA`.
const FUTURE_SECONDS: f64 = 0.25;
const ENOUGH_SECONDS: f64 = 1.0;

/// Sends a player's events (with the load they belong to) to the renderer.
pub type EventSink = Arc<dyn Fn(u64, PlayerEvent) + Send + Sync>;
/// Asks the browser for a PCM ring of this format.
pub type RingRequest = Arc<dyn Fn(PcmFormat) + Send + Sync>;
/// How the decode and video threads reach the control thread.
pub(crate) type Note = Arc<dyn Fn(DecoderNote) + Send + Sync>;

/// Inputs of the control thread.
#[derive(Debug)]
enum Input {
    /// A renderer command.
    Command(RendererToMedia),
    /// The browser's PCM ring arrived.
    Ring(PcmRingWriter),
    /// The browser's frame ring arrived.
    VideoRing(VideoRingWriter),
    /// The download of load `.0`.
    Source(u64, SourceEvent),
    /// The decoder of load `.0`.
    Decoder(u64, DecoderNote),
    /// End the player.
    Stop,
}

/// What a load's resource turned out to be.
#[derive(Debug, Clone)]
pub(crate) struct Opened {
    /// The decoded audio's format, if there is an audio track we play.
    pub audio: Option<PcmFormat>,
    /// Duration in seconds, if known.
    pub duration: Option<f64>,
    /// The resource has a video track (decoded or not).
    pub has_video: bool,
    /// The video pipeline, if the video track is decoded.
    pub video: Option<OpenedVideo>,
}

/// What the decode (and video) threads tell the control thread.
#[derive(Debug)]
pub(crate) enum DecoderNote {
    /// The resource was probed.
    Opened(Opened),
    /// It cannot be played.
    Failed(DecodeError),
    /// New decoded data, a finished seek, or news from the video thread.
    Data,
}

/// The decode thread's queue, shared with the control thread.
#[derive(Default)]
pub(crate) struct Queue {
    pub chunks: VecDeque<Decoded>,
    pub frames: usize,
    /// Decoded to the end (and not looping).
    pub eof: bool,
    /// A seek for the decode thread: (sequence, seconds).
    pub seek: Option<(u64, f64)>,
    /// The last finished seek: (sequence, position reached).
    pub seeked: Option<(u64, f64)>,
    pub looping: bool,
    pub stop: bool,
    pub error: Option<DecodeError>,
    /// Frames of the format, for the queue limit.
    pub max_frames: usize,
}

pub(crate) struct DecodeShared {
    queue: Mutex<Queue>,
    pub cv: Condvar,
}

impl DecodeShared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a decode thread works with besides its queue.
struct DecodeContext {
    reader: NetSource,
    hint: Option<String>,
    handle: SourceHandle,
    /// The element is a `<video>`: try the A/V pipeline first.
    video: bool,
    clock: Arc<MediaClock>,
    out: Arc<Mutex<VideoOut>>,
    hidden: bool,
    note: Note,
}

/// The decode thread of one load: the A/V pipeline for `<video>` elements
/// playing WebM/MP4 with a video track we decode, symphonia otherwise.
fn decode_thread(shared: &Arc<DecodeShared>, cx: DecodeContext) {
    let DecodeContext {
        reader,
        hint,
        handle,
        video,
        clock,
        out,
        hidden,
        note,
    } = cx;
    #[cfg(not(feature = "native"))]
    let source = {
        // Only the A/V pipeline uses these.
        let _ = (video, clock, out, hidden);
        reader
    };
    // `<audio>` too: MP4 audio (AAC, Opus) only plays through the A/V
    // pipeline (its video tracks, if any, are ignored then).
    #[cfg(feature = "native")]
    let source = {
        match crate::av::open(Box::new(reader), video) {
            crate::av::AvOpen::Av(setup) => {
                crate::av::run(
                    *setup,
                    crate::av::RunContext {
                        shared: shared.clone(),
                        handle: Feed::Net(handle),
                        clock,
                        out,
                        hidden,
                        note,
                    },
                );
                return;
            }
            crate::av::AvOpen::Failed(e) => {
                if !shared.lock().stop {
                    note(DecoderNote::Failed(e));
                }
                return;
            }
            // Read again from the start by the audio path.
            crate::av::AvOpen::NotAv => handle.reader(),
        }
    };
    let mut decoder = match AudioDecoder::open(Box::new(source), hint.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            if !shared.lock().stop {
                note(DecoderNote::Failed(e));
            }
            return;
        }
    };
    // Seeks behind what was read must work without ranges too.
    handle.decoder_opened();
    let info = decoder.info().clone();
    shared.lock().max_frames = (f64::from(info.format.sample_rate) * DECODE_AHEAD) as usize;
    note(DecoderNote::Opened(Opened {
        audio: Some(info.format),
        duration: info.duration,
        has_video: info.has_video,
        video: None,
    }));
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

/// Whether `RUSTOMIUM_MEDIA_LOG` asks for a log of media source
/// operations (on standard error).
fn mse_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_MEDIA_LOG").is_some_and(|v| !v.is_empty()))
}

/// What a media source's decode thread works with.
struct MseContext {
    mse: Arc<MseShared>,
    /// The element is a `<video>` (its video track is decoded).
    video: bool,
    clock: Arc<MediaClock>,
    out: Arc<Mutex<VideoOut>>,
    hidden: bool,
    note: Note,
}

/// The decode thread of a media source: the A/V pipeline over the
/// media source's demuxer.
fn mse_decode_thread(shared: &Arc<DecodeShared>, cx: MseContext) {
    #[cfg(feature = "native")]
    {
        let containers: Vec<(u64, crate::demux::Container)> = cx
            .mse
            .lock()
            .engine
            .tracks()
            .into_iter()
            .map(|(t, c)| (t.id, c))
            .collect();
        let demuxer = crate::mse::MseDemuxer::new(cx.mse.clone());
        match crate::av::open_demuxer(Box::new(demuxer), &containers, cx.video) {
            crate::av::AvOpen::Av(setup) => crate::av::run(
                *setup,
                crate::av::RunContext {
                    shared: shared.clone(),
                    handle: Feed::Mse(cx.mse),
                    clock: cx.clock,
                    out: cx.out,
                    hidden: cx.hidden,
                    note: cx.note,
                },
            ),
            crate::av::AvOpen::Failed(e) => {
                if !shared.lock().stop {
                    (cx.note)(DecoderNote::Failed(e));
                }
            }
            crate::av::AvOpen::NotAv => {
                (cx.note)(DecoderNote::Failed(DecodeError::Unsupported(
                    "no playable track".into(),
                )));
            }
        }
    }
    #[cfg(not(feature = "native"))]
    {
        let _ = (shared, cx.mse, cx.video, cx.clock, cx.out, cx.hidden);
        (cx.note)(DecoderNote::Failed(DecodeError::Unsupported(
            "this build has no MediaSource decoders".into(),
        )));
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

/// The control thread's view of a load's video.
struct VideoPipe {
    opened: OpenedVideo,
    /// The display size last reported (`Metadata` or `VideoSize`).
    size: (u32, u32),
    /// The frame counters last reported.
    quality: (u64, u64),
}

/// Where a load's bytes come from: a download, or the page's appends to a
/// `MediaSource`.
#[derive(Debug, Clone)]
pub(crate) enum Feed {
    /// A progressive download.
    Net(SourceHandle),
    /// A media source.
    Mse(Arc<MseShared>),
}

impl Feed {
    /// Makes blocked and later reads fail with `Interrupted` (a seek).
    pub(crate) fn interrupt(&self) {
        match self {
            Feed::Net(h) => h.interrupt(),
            Feed::Mse(m) => m.interrupt(),
        }
    }

    /// Lets reads proceed again.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) fn resume(&self) {
        match self {
            Feed::Net(h) => h.resume(),
            Feed::Mse(m) => m.resume(),
        }
    }

    fn close(&self) {
        match self {
            Feed::Net(h) => h.close(),
            Feed::Mse(m) => m.close(),
        }
    }

    fn set_preload(&self, preload: Preload) {
        if let Feed::Net(h) = self {
            h.set_preload(preload);
        }
    }

    fn total(&self) -> Option<u64> {
        match self {
            Feed::Net(h) => h.total(),
            Feed::Mse(_) => None,
        }
    }

    fn seekable(&self) -> bool {
        match self {
            Feed::Net(h) => h.seekable(),
            Feed::Mse(_) => true,
        }
    }

    fn set_bytes_per_second(&self, bps: f64) {
        if let Feed::Net(h) = self {
            h.set_bytes_per_second(bps);
        }
    }
}

/// One load: its download and decoder.
struct Session {
    load: u64,
    source: Feed,
    /// The media source's pipeline was started (`MediaSource` loads start
    /// it once every source buffer has its initialization segment).
    mse_started: bool,
    decode: Arc<DecodeShared>,
    /// This load's media clock (shared with the video thread).
    clock: Arc<MediaClock>,
    opened: Option<Opened>,
    video: Option<VideoPipe>,
    video_element: bool,
    metadata_sent: bool,
    seek_seq: u64,
    /// Waiting for the decode thread to finish seek `seek_seq`.
    seeking: bool,
    /// The demuxer finished the reported seek at this position; waiting
    /// for the video's frame at it.
    seek_reached: Option<f64>,
    /// Something was decoded since the load or the last seek.
    had_data: bool,
    failed: bool,
    last_stall_check: Instant,
    complete: bool,
}

impl Session {
    fn audio(&self) -> Option<PcmFormat> {
        self.opened.as_ref()?.audio
    }

    /// Wakes the decode and video threads (the clock or a request changed).
    fn wake(&self) {
        self.decode.cv.notify_all();
        if let Some(v) = &self.video {
            v.opened.shared.cv.notify_all();
        }
    }
}

/// The control thread's state.
struct Player {
    events: EventSink,
    need_ring: RingRequest,
    net: Option<NetClient>,
    /// The process's capture sources (local `MediaStream` tracks).
    hub: Option<Arc<crate::capture::hub::Hub>>,
    ring: Option<PcmRingWriter>,
    ring_format: Option<PcmFormat>,
    ring_requested: Option<PcmFormat>,
    /// Frames to the browser (kept across loads).
    video_out: Arc<Mutex<VideoOut>>,
    /// The page is visible (video is decoded).
    visible: bool,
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
    /// A `MediaStream` load (instead of `session`): its load id and
    /// pipeline.
    live: Option<(u64, crate::live::Live)>,
    /// `requestVideoFrameCallback()` waits: report presented frames.
    watch_frames: bool,
}

fn lock_out(out: &Mutex<VideoOut>) -> MutexGuard<'_, VideoOut> {
    out.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Player {
    fn emit(&self, event: PlayerEvent) {
        let load = match &self.live {
            Some((load, _)) => *load,
            None => self.session.as_ref().map_or(0, |s| s.load),
        };
        (self.events)(load, event);
    }

    /// The audio format, if the current load plays audio.
    fn format(&self) -> Option<PcmFormat> {
        self.session.as_ref()?.audio()
    }

    fn has_audio(&self) -> bool {
        self.format().is_some()
    }

    fn gain(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    /// The current playback position: the audio clock, or the wall clock
    /// of a load without audio.
    fn current_time(&self) -> f64 {
        if let Some(s) = &self.session
            && s.opened.is_some()
            && s.audio().is_none()
        {
            return s.clock.now().time;
        }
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
        self.session.as_ref()?.opened.as_ref()?.duration
    }

    fn stop_session(&mut self) {
        if let Some(s) = self.session.take() {
            {
                let mut q = s.decode.lock();
                q.stop = true;
            }
            if let Some(v) = &s.video {
                v.opened.shared.update(|v| v.stop = true);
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
            mse,
            csp,
            ..
        } = cmd
        else {
            return;
        };
        self.stop_session();
        lock_out(&self.video_out).forget();
        self.playing = play;
        self.preload = if play { Preload::Auto } else { preload };
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
        }
        if mse {
            self.load_mse(load, video);
            return;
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
                csp,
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
        let clock = Arc::new(MediaClock::new(self.rate));
        let tx = self.tx.clone();
        let cx = DecodeContext {
            reader,
            hint: extension_hint(&url),
            handle: handle.clone(),
            video,
            clock: clock.clone(),
            out: self.video_out.clone(),
            hidden: !self.visible,
            note: Arc::new(move |n| {
                let _ = tx.send(Input::Decoder(load, n));
            }),
        };
        let d = decode.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-media-decode".into())
            .spawn(move || decode_thread(&d, cx));
        self.session = Some(Session {
            load,
            source: Feed::Net(handle),
            mse_started: false,
            decode,
            clock,
            opened: None,
            video: None,
            video_element: video,
            metadata_sent: false,
            seek_seq: 0,
            seeking: false,
            seek_reached: None,
            had_data: false,
            failed: false,
            last_stall_check: Instant::now(),
            complete: false,
        });
    }

    /// A `MediaSource` load: nothing is fetched; the pipeline starts once
    /// every source buffer has its initialization segment.
    fn load_mse(&mut self, load: u64, video: bool) {
        let decode = Arc::new(DecodeShared {
            queue: Mutex::new(Queue {
                looping: self.looping,
                max_frames: 48_000,
                ..Queue::default()
            }),
            cv: Condvar::new(),
        });
        self.session = Some(Session {
            load,
            source: Feed::Mse(MseShared::new()),
            mse_started: false,
            decode,
            clock: Arc::new(MediaClock::new(self.rate)),
            opened: None,
            video: None,
            video_element: video,
            metadata_sent: false,
            seek_seq: 0,
            seeking: false,
            seek_reached: None,
            had_data: false,
            failed: false,
            last_stall_check: Instant::now(),
            complete: false,
        });
    }

    /// A `MediaSource` command of load `load`.
    fn mse_command(&mut self, load: u64, cmd: MseCommand) {
        if mse_log() {
            match &cmd {
                MseCommand::Append {
                    id,
                    seq,
                    data,
                    last,
                } => eprintln!(
                    "rustomium: mse: append buffer {id} #{seq}: {} bytes{}",
                    data.len(),
                    if *last { "" } else { " (more)" }
                ),
                other => eprintln!("rustomium: mse: {other:?} at {:.3}", self.current_time()),
            }
        } else if let MseCommand::AddSourceBuffer { mime, .. }
        | MseCommand::ChangeType { mime, .. } = &cmd
        {
            eprintln!("rustomium: media: source buffer of type {mime}");
        }
        let current = crate::mse::micros(self.current_time());
        let Some(s) = &mut self.session else { return };
        if s.load != load || s.failed {
            return;
        }
        let Feed::Mse(shared) = &s.source else { return };
        let shared = shared.clone();
        let eos_error = match &cmd {
            MseCommand::EndOfStream(e) => *e,
            _ => None,
        };
        let changes = !matches!(cmd, MseCommand::Append { last: false, .. });
        let (report, duration, initialized) = {
            let mut st = shared.lock();
            let report = st.engine.command(cmd, current);
            (report, st.engine.duration(), st.engine.initialized())
        };
        shared.notify();
        // The element's buffered ranges and duration first, so that the
        // page's `updateend` handlers see them.
        if changes {
            self.report_buffered();
        }
        if let Some(s) = &mut self.session
            && s.metadata_sent
            && !duration.is_nan()
            && let Some(o) = &mut s.opened
        {
            let new = duration.is_finite().then_some(duration);
            if new != o.duration {
                o.duration = new;
                self.emit(PlayerEvent::Duration(duration));
            }
        }
        if let Some(r) = report {
            if let Some(e) = &r.error {
                eprintln!("rustomium: media: append error: {e}");
            }
            if mse_log() {
                for b in &r.buffers {
                    eprintln!(
                        "rustomium: mse: buffer {} {:?} {} bytes, duration {}",
                        b.id, b.ranges, b.bytes, r.duration
                    );
                }
            }
            self.emit(PlayerEvent::Mse(r));
        }
        if let Some(e) = eos_error {
            let metadata = self.session.as_ref().is_some_and(|s| s.metadata_sent);
            let code = match (metadata, e) {
                (false, _) => MediaErrorCode::SrcNotSupported,
                (true, crate::protocol::EndOfStreamError::Network) => MediaErrorCode::Network,
                (true, crate::protocol::EndOfStreamError::Decode) => MediaErrorCode::Decode,
            };
            self.fail(code, "MediaSource.endOfStream() reported an error".into());
            return;
        }
        if initialized {
            self.start_mse();
        }
        self.pump();
    }

    /// Starts the A/V pipeline of a media source (once).
    fn start_mse(&mut self) {
        let Some(s) = &mut self.session else { return };
        if s.mse_started {
            return;
        }
        let Feed::Mse(shared) = &s.source else { return };
        s.mse_started = true;
        let load = s.load;
        let tx = self.tx.clone();
        let note: Note = Arc::new(move |n| {
            let _ = tx.send(Input::Decoder(load, n));
        });
        let cx = MseContext {
            mse: shared.clone(),
            video: s.video_element,
            clock: s.clock.clone(),
            out: self.video_out.clone(),
            hidden: !self.visible,
            note,
        };
        let d = s.decode.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-media-decode".into())
            .spawn(move || mse_decode_thread(&d, cx));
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
        if let Some(v) = &s.video {
            v.opened.shared.update(|v| v.stop = true);
        }
        s.clock.set_running(false);
        self.playing = false;
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
        }
        let message: String = message.chars().take(512).collect();
        self.emit(PlayerEvent::Error { code, message });
    }

    /// A command for a `MediaStream` load; `false` if it is not one.
    fn live_command(&mut self, cmd: &RendererToMedia) -> bool {
        match cmd {
            RendererToMedia::LoadStream {
                load,
                tracks,
                video,
                play,
                ..
            } => {
                self.stop_session();
                self.live = None;
                lock_out(&self.video_out).forget();
                if let Some(r) = &mut self.ring {
                    r.set_hold(true);
                    r.discard_queued();
                }
                // The live pipeline asks for a ring of its own format.
                self.ring = None;
                self.ring_format = None;
                self.ring_requested = None;
                self.playing = *play;
                let gain = self.gain();
                let live = crate::live::Live::start(
                    crate::live::LiveConfig {
                        load: *load,
                        net: self.net.clone(),
                        hub: self.hub.clone(),
                        events: self.events.clone(),
                        need_ring: self.need_ring.clone(),
                        video_out: self.video_out.clone(),
                        video_element: *video,
                        playing: *play,
                        gain,
                    },
                    tracks,
                );
                live.set_visible(self.visible);
                self.live = Some((*load, live));
                true
            }
            RendererToMedia::StreamTracks { load, tracks, .. } => {
                if let Some((l, live)) = &mut self.live
                    && l == load
                {
                    live.set_tracks(tracks);
                }
                true
            }
            _ => {
                if self.live.is_none() {
                    return false;
                }
                match cmd {
                    RendererToMedia::Play { .. } => {
                        self.playing = true;
                        if let Some((_, live)) = &self.live {
                            live.set_playing(true);
                        }
                    }
                    RendererToMedia::Pause { .. } => {
                        self.playing = false;
                        if let Some((load, live)) = &self.live {
                            live.set_playing(false);
                            let t = live.current_time();
                            (self.events)(
                                *load,
                                PlayerEvent::Time {
                                    seconds: t,
                                    advancing: false,
                                },
                            );
                        }
                    }
                    RendererToMedia::SetVolume { volume, muted, .. } => {
                        self.volume = *volume;
                        self.muted = *muted;
                        let g = self.gain();
                        if let Some((_, live)) = &self.live {
                            live.set_gain(g);
                        }
                    }
                    RendererToMedia::SetVisible { visible, .. } => {
                        self.visible = *visible;
                        if let Some((_, live)) = &self.live {
                            live.set_visible(*visible);
                        }
                    }
                    RendererToMedia::GrabFrame { request, .. } => self.grab_frame(*request),
                    // A new resource ends the stream's load.
                    RendererToMedia::Load { .. } | RendererToMedia::Reset { .. } => {
                        self.live = None;
                        return false;
                    }
                    // Live media: no seeking, rate, preload or loop.
                    _ => {}
                }
                true
            }
        }
    }

    fn command(&mut self, cmd: RendererToMedia) {
        if let RendererToMedia::WatchFrames { watch, .. } = cmd {
            self.watch_frames = watch;
        } else {
            self.command_inner(cmd);
        }
        self.update_watch();
    }

    /// Points the frame reports (`requestVideoFrameCallback`) at the
    /// current load, or stops them.
    fn update_watch(&mut self) {
        let load = match &self.live {
            Some((load, _)) => Some(*load),
            None => self.session.as_ref().map(|s| s.load),
        };
        let want = if self.watch_frames { load } else { None };
        let mut out = lock_out(&self.video_out);
        if out.watched_load() != want {
            out.set_watch(want.map(|l| (self.events.clone(), l)));
        }
    }

    fn command_inner(&mut self, cmd: RendererToMedia) {
        if self.live_command(&cmd) {
            return;
        }
        match cmd {
            RendererToMedia::LoadStream { .. } | RendererToMedia::StreamTracks { .. } => {}
            RendererToMedia::Load { .. } => self.load(cmd),
            RendererToMedia::Reset { .. } => {
                self.stop_session();
                lock_out(&self.video_out).forget();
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
                if let Some(s) = &self.session {
                    s.clock.set(t, false);
                    s.wake();
                }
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
            RendererToMedia::SetVisible { visible, .. } => {
                self.visible = visible;
                if let Some(v) = self.session.as_ref().and_then(|s| s.video.as_ref()) {
                    v.opened.shared.update(|v| v.hidden = !visible);
                }
            }
            RendererToMedia::GrabFrame { request, .. } => self.grab_frame(request),
            RendererToMedia::WatchFrames { .. } => {}
            RendererToMedia::Mse { load, cmd, .. } => self.mse_command(load, cmd),
            // Handled by the process (the decoder runs beside the player;
            // senders are the process's).
            RendererToMedia::DecodeAudio { .. }
            | RendererToMedia::Send { .. }
            | RendererToMedia::StopSend { .. }
            | RendererToMedia::PushSource { .. }
            | RendererToMedia::SourceAudio { .. }
            | RendererToMedia::PushVideo { .. }
            | RendererToMedia::SourceVideo { .. }
            | RendererToMedia::Job { .. }
            | RendererToMedia::EndSource { .. } => {}
            RendererToMedia::SetLoop { looping, .. } => {
                self.looping = looping;
                if let Some(s) = &self.session {
                    s.decode.lock().looping = looping;
                    s.decode.cv.notify_all();
                }
            }
        }
    }

    /// Answers `GrabFrame` with the last presented frame as RGBA.
    fn grab_frame(&self, request: u64) {
        // Copied out so the video thread is not held up by the conversion.
        let frame = lock_out(&self.video_out).last().cloned();
        let frame = frame.and_then(|f| {
            let (width, height, rgba) = frame_to_rgba(&f, MAX_GRAB_BYTES)?;
            Some(GrabbedFrame {
                width,
                height,
                pts_us: f.info.pts_us,
                rgba,
            })
        });
        self.emit(PlayerEvent::FrameGrab { request, frame });
    }

    fn set_rate(&mut self, rate: f64, preserves_pitch: bool) {
        let rate = if rate > 0.0 { rate } else { 1.0 };
        if (rate - self.rate).abs() < 1e-9 && preserves_pitch == self.preserves_pitch {
            return;
        }
        self.rate = rate;
        self.preserves_pitch = preserves_pitch;
        if let Some(s) = &self.session {
            s.clock.set_rate(rate);
            s.wake();
        }
        self.resampler = match self.format() {
            Some(f) if (rate - 1.0).abs() >= 1e-9 => {
                Some(RateEngine::new(f, rate, preserves_pitch))
            }
            _ => None,
        };
        // Audio already queued plays at the old rate; drop it so the change
        // is heard at once, and continue from the current position (the
        // video restarts from its keyframe, quietly).
        if self.has_audio() {
            let t = self.current_time();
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
        if s.opened.is_none() {
            return;
        }
        s.seek_seq += 1;
        s.seeking = report;
        s.seek_reached = None;
        s.had_data = false;
        // A new epoch first: the demux thread tags what it reads after the
        // seek with it.
        s.clock.seek(t);
        {
            let mut q = s.decode.lock();
            q.seek = Some((s.seek_seq, t));
            q.chunks.clear();
            q.frames = 0;
            q.eof = false;
            q.seeked = None;
        }
        s.wake();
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
            if mse_log() {
                eprintln!(
                    "rustomium: mse: ready state {state:?} at {:.3}",
                    self.current_time()
                );
            }
            self.ready = state;
            self.emit(PlayerEvent::ReadyState(state));
        }
    }

    fn decoder_note(&mut self, note: DecoderNote) {
        match note {
            DecoderNote::Opened(opened) => {
                let Some(s) = &mut self.session else { return };
                if opened.has_video && s.video_element && opened.video.is_none() {
                    self.fail(
                        MediaErrorCode::SrcNotSupported,
                        "the video track cannot be decoded".into(),
                    );
                    return;
                }
                let duration = opened.duration;
                let format = opened.audio;
                s.video = opened.video.clone().map(|v| VideoPipe {
                    size: v.size,
                    opened: v,
                    quality: (0, 0),
                });
                s.opened = Some(opened);
                if let (Some(d), Some(total)) = (duration, s.source.total()) {
                    s.source.set_bytes_per_second(total as f64 / d.max(0.001));
                }
                let seekable = s.source.seekable() && duration.is_some();
                s.metadata_sent = true;
                let video = s.video.as_ref().map(|v| v.size);
                if let Some(format) = format
                    && self.rate != 1.0
                {
                    self.resampler = Some(RateEngine::new(format, self.rate, self.preserves_pitch));
                }
                self.emit(PlayerEvent::Metadata {
                    duration: duration.unwrap_or(f64::INFINITY),
                    seekable,
                    video,
                });
                self.set_ready(ReadyState::Metadata);
                if let Some(format) = format
                    && self.ring_format != Some(format)
                    && self.ring_requested != Some(format)
                {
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
        if let Feed::Mse(m) = &s.source {
            let ranges = m.lock().engine.buffered();
            self.emit(PlayerEvent::Buffered(ranges));
            return;
        }
        let (Some(duration), Some(total)) = (self.duration(), s.source.total()) else {
            return;
        };
        if total == 0 {
            return;
        }
        let mut ranges: Vec<(f64, f64)> = Vec::new();
        let Feed::Net(net) = &s.source else { return };
        for (a, b) in net.buffered() {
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

    /// Audio frames queued but not yet played (ring + pending + decoded),
    /// in seconds.
    fn ahead_seconds(&self) -> f64 {
        let Some(f) = self.format() else { return 0.0 };
        let rate = f64::from(f.sample_rate);
        let channels = f.channels.max(1) as usize;
        let ring = self.ring.as_ref().map_or(0, |r| r.written() - r.consumed());
        let pending = self.pending.as_ref().map_or(0, |p| p.0.len() / channels);
        let queued = self.session.as_ref().map_or(0, |s| s.decode.lock().frames);
        (ring as f64 + pending as f64 + queued as f64) / rate
    }

    /// Moves decoded audio into the ring.
    fn fill_ring(&mut self, format: PcmFormat) {
        let channels = format.channels.max(1) as usize;
        let sample_rate = f64::from(format.sample_rate);
        let Some(ring) = &mut self.ring else {
            if let Some(s) = &mut self.session
                && s.decode.lock().frames > 0
            {
                s.had_data = true;
            }
            return;
        };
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
    }

    /// The ready state of the audio: from the audio queued ahead.
    fn audio_ready(&self, eof: bool) -> ReadyState {
        let ahead = self.ahead_seconds();
        let (had_data, complete) = self
            .session
            .as_ref()
            .map_or((false, false), |s| (s.had_data, s.complete));
        if eof || complete || ahead >= ENOUGH_SECONDS {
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
        }
    }

    /// The ready state of the video: a frame for the current position is
    /// needed for `HAVE_CURRENT_DATA` (unless hidden), then the video
    /// demuxed ahead counts.
    fn video_ready(s: &Session, v: &VideoPipe) -> ReadyState {
        let st = v.opened.shared.lock();
        let ahead = st.ahead(
            &s.clock.now(),
            s.opened.as_ref().and_then(|o| o.duration).unwrap_or(0.0),
        );
        if !st.presented && !st.hidden {
            ReadyState::Metadata
        } else if st.eos || s.complete || ahead >= ENOUGH_SECONDS {
            ReadyState::EnoughData
        } else if ahead >= FUTURE_SECONDS {
            ReadyState::FutureData
        } else {
            ReadyState::CurrentData
        }
    }

    /// Moves decoded audio into the ring and updates the ready state, the
    /// clock, the end, loops and `timeupdate`.
    fn pump(&mut self) {
        let Some(s) = &mut self.session else { return };
        if s.failed || s.opened.is_none() {
            return;
        }
        let audio = s.audio();
        // News from the video thread.
        let news = s.video.as_ref().map(|v| {
            let mut st = v.opened.shared.lock();
            (st.error.take(), std::mem::take(&mut st.resync))
        });
        if let Some((error, resync)) = news {
            if let Some(e) = error {
                self.decode_failed(e);
                return;
            }
            if resync {
                // Back from hidden without the packets to catch up from:
                // a quiet seek to where playback is.
                let t = self.current_time();
                self.seek_internal(t, false);
            }
        }
        let Some(s) = &mut self.session else { return };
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
        if let Some((_, reached)) = seeked {
            self.position = reached;
            self.resampled_pos = reached;
            if s.seeking {
                s.seek_reached = Some(reached);
            }
        }
        // The seek completes when the video shows the frame at the target
        // too (so `seeked` handlers drawing the video get the new frame).
        let mut seek_done = None;
        if let Some(reached) = s.seek_reached {
            let shown = s.video.as_ref().is_none_or(|v| {
                let st = v.opened.shared.lock();
                st.hidden || st.prerolled.is_some_and(|p| p >= s.seek_seq)
            });
            if shown {
                s.seek_reached = None;
                seek_done = Some(reached);
            }
        }
        if let Some(format) = audio {
            self.fill_ring(format);
        }
        // Ready state: the lower of the audio's and the video's.
        let Some(s) = &self.session else { return };
        let mut ready = if audio.is_some() {
            self.audio_ready(eof)
        } else {
            ReadyState::EnoughData
        };
        if let Some(v) = &s.video {
            ready = ready.min(Self::video_ready(s, v));
        }
        if seek_done.is_none() && s.seeking {
            ready = ReadyState::Metadata;
        }
        self.set_ready(ready);
        if let Some(t) = seek_done {
            if let Some(s) = &mut self.session {
                s.seeking = false;
            }
            self.emit(PlayerEvent::Seeked { seconds: t });
        }
        // Loops that became audible.
        if let Some(ring) = &self.ring
            && audio.is_some()
        {
            let consumed = ring.consumed();
            while self.wraps.front().is_some_and(|&w| w <= consumed) {
                self.wraps.pop_front();
                let t = self.current_time();
                if let Some(s) = &self.session {
                    s.clock.wrap(t);
                    s.wake();
                }
                self.emit(PlayerEvent::Looped);
            }
        }
        if audio.is_some() {
            self.follow_audio_clock();
            if self.audio_end(eof, ready) {
                return;
            }
        } else if self.video_clock(ready) {
            return;
        }
        // `timeupdate`.
        if self.playing && (self.ring.is_some() || audio.is_none()) {
            let due = self.last_time.is_none_or(|t| t.elapsed() >= TIME_EVERY);
            if due {
                self.last_time = Some(Instant::now());
                let advancing = ready >= ReadyState::FutureData || self.ahead_seconds() > 0.0;
                let t = self.current_time();
                self.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing,
                });
                self.report_quality();
            }
        }
        self.report_video_size();
    }

    /// Publishes the audio clock to the video thread.
    fn follow_audio_clock(&self) {
        let Some(s) = &self.session else { return };
        if s.video.is_none() {
            return;
        }
        let running = self.playing
            && !self.ended
            && !s.seeking
            && self
                .ring
                .as_ref()
                .is_some_and(|r| r.written() > r.consumed());
        if s.clock.follow(self.current_time(), running) {
            s.wake();
        }
    }

    /// The end of a load with audio: everything decoded and played.
    /// Returns whether it ended now.
    fn audio_end(&mut self, eof: bool, ready: ReadyState) -> bool {
        let drained = self.pending.is_none()
            && self
                .ring
                .as_ref()
                .is_none_or(|r| r.consumed() >= r.written())
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.decode.lock().chunks.is_empty());
        if !(eof && drained && !self.ended && !self.looping && ready == ReadyState::EnoughData) {
            return false;
        }
        if let Some(r) = &mut self.ring {
            r.end_of_stream();
            r.set_hold(true);
        }
        let end = self.duration().unwrap_or_else(|| self.current_time());
        self.segments.clear();
        self.finish(end);
        true
    }

    /// Runs the wall clock of a load without audio, wraps it at the end of
    /// a loop and ends playback after the last frame. Returns whether it
    /// ended now.
    fn video_clock(&mut self, ready: ReadyState) -> bool {
        let Some(s) = &self.session else { return false };
        let Some(v) = &s.video else { return false };
        let running = self.playing && !self.ended && !s.seeking && ready >= ReadyState::FutureData;
        if s.clock.set_running(running) {
            s.wake();
        }
        let now = s.clock.now();
        let end = {
            let st = v.opened.shared.lock();
            st.ends
                .iter()
                .find(|(e, _)| *e == now.epoch)
                .map(|&(_, end)| end)
        };
        let Some(end) = end.filter(|&end| now.time >= end) else {
            return false;
        };
        if self.looping {
            s.clock.wrap((now.time - end).clamp(0.0, 0.5));
            s.wake();
            self.emit(PlayerEvent::Looped);
            return false;
        }
        if self.ended || !self.playing {
            return false;
        }
        let end = self.duration().map_or(end, |d| d.max(end));
        self.finish(end);
        true
    }

    /// Playback reached the end at `end` seconds.
    fn finish(&mut self, end: f64) {
        self.ended = true;
        self.position = end;
        self.playing = false;
        if let Some(s) = &self.session {
            s.clock.set(end, false);
            s.wake();
        }
        self.report_quality();
        self.emit(PlayerEvent::Time {
            seconds: end,
            advancing: false,
        });
        self.emit(PlayerEvent::Ended);
    }

    /// `getVideoPlaybackQuality()` counters, when they changed.
    fn report_quality(&mut self) {
        let Some(v) = self.session.as_mut().and_then(|s| s.video.as_mut()) else {
            return;
        };
        let quality = {
            let st = v.opened.shared.lock();
            (st.total, st.dropped)
        };
        if quality != v.quality {
            v.quality = quality;
            self.emit(PlayerEvent::Quality {
                total: quality.0,
                dropped: quality.1,
            });
        }
    }

    /// `resize`: the decoded frames' display size differs from the last
    /// reported one.
    fn report_video_size(&mut self) {
        let Some(v) = self.session.as_mut().and_then(|s| s.video.as_mut()) else {
            return;
        };
        let size = v.opened.shared.lock().size;
        if let Some(size) = size
            && size != v.size
        {
            v.size = size;
            self.emit(PlayerEvent::VideoSize {
                width: size.0,
                height: size.1,
            });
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
            if let Feed::Net(net) = &s.source {
                source::check_stall(net, &|e| {
                    let _ = tx.send(Input::Source(load, e));
                });
            }
        }
    }

    fn timeout(&self) -> Option<Duration> {
        if self.live.is_some() {
            // The live pipeline's threads keep their own time.
            return None;
        }
        let session = self.session.as_ref()?;
        if session.failed {
            return None;
        }
        let audio = session.audio().is_some();
        if self.playing && (self.ring.is_some() || !audio) && !self.ended {
            return Some(PUMP_EVERY);
        }
        // Seeking, or about to play: watch the download. A paused player
        // waits for messages only (no timer).
        if session.seeking || (self.playing && !session.complete) {
            return Some(STALL_CHECK);
        }
        // A paused download is ended after a while.
        if matches!(&session.source, Feed::Net(net) if net.holds_paused()) {
            return Some(HOLD_CHECK);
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
    /// Starts a player's control thread. `need_ring` and `need_video_ring`
    /// ask the browser for the PCM and frame rings, which arrive through
    /// [`PlayerHandle::ring`] and [`PlayerHandle::video_ring`].
    pub fn start(
        net: Option<NetClient>,
        hub: Option<Arc<crate::capture::hub::Hub>>,
        events: EventSink,
        need_ring: RingRequest,
        need_video_ring: VideoRingRequest,
    ) -> PlayerHandle {
        let (tx, rx) = mpsc::channel();
        let mut player = Player {
            events,
            need_ring,
            net,
            hub,
            ring: None,
            ring_format: None,
            ring_requested: None,
            video_out: Arc::new(Mutex::new(VideoOut::new(need_video_ring))),
            watch_frames: false,
            visible: true,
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
            live: None,
        };
        let _ = std::thread::Builder::new()
            .name("rustomium-media-player".into())
            .spawn(move || {
                let mut ticked = Instant::now();
                loop {
                    // Counted from the last tick, not the last message:
                    // messages coming all the time (a page that draws the
                    // video on every frame) must not stop playback.
                    let wait = player.timeout().map(|t| t.saturating_sub(ticked.elapsed()));
                    let input = match wait {
                        Some(Duration::ZERO) => None,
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
                        None => {
                            player.tick();
                            ticked = Instant::now();
                        }
                        Some(Input::Stop) => break,
                        Some(Input::Command(cmd)) => player.command(cmd),
                        Some(Input::Ring(ring)) => match &player.live {
                            Some((_, live)) => live.ring(ring),
                            None => player.set_ring(ring),
                        },
                        Some(Input::VideoRing(ring)) => lock_out(&player.video_out).set_ring(ring),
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

    /// Hands over the browser's frame ring.
    pub fn video_ring(&self, ring: VideoRingWriter) {
        let _ = self.tx.send(Input::VideoRing(ring));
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
