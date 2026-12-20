//! `MediaRecorder` recordings: the first video and audio track of the
//! stream, taken from the hub, encoded (VP8/VP9 with libvpx, Opus with
//! libopus, or 32-bit float PCM) and written as live WebM.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::webm::{LiveWebm, WebmTrack};
use super::{
    JobCommand, JobEvent, JobEvents, MAX_JOB_DATA, RecordAudioCodec, RecordConfig, RecordVideoCodec,
};
use crate::capture::hub::{Hub, LocalFrame};
use crate::ring::video::{PixelFormat, VideoFrame};

/// Samples of one Opus frame (20 ms at 48 kHz).
const OPUS_FRAME: usize = 960;
/// Samples of one PCM block (10 ms at 48 kHz).
const PCM_BLOCK: usize = 480;
/// Opus pre-skip (the encoder's look-ahead at 48 kHz).
const OPUS_PRE_SKIP: u16 = 312;
/// Default key frame distance.
const KEY_FRAMES: u32 = 100;
/// The shortest chunk (`start(0)` asks for chunks as small as possible).
const MIN_SLICE: Duration = Duration::from_millis(10);

enum RIn {
    Cmd(JobCommand),
    Video(Arc<VideoFrame>),
    Audio(Arc<[f32]>),
}

/// A source's frames forwarded into the recorder's input (until `stop`).
struct Forward(Arc<AtomicBool>);

impl Drop for Forward {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// How long a recording waits for a source the page has not announced
/// yet (its `PushVideo` and the recording travel separately).
const SOURCE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

fn forward(hub: &Arc<Hub>, source: u64, tx: mpsc::Sender<RIn>) -> Forward {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let hub = hub.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-media-record-source".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + SOURCE_WAIT;
            let frames = loop {
                if let Some(f) = hub.subscribe(source) {
                    break f;
                }
                if flag.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            drop(hub);
            while let Ok(f) = frames.recv() {
                if flag.load(Ordering::Acquire) {
                    return;
                }
                let msg = match f {
                    LocalFrame::Video(v) => RIn::Video(v),
                    LocalFrame::Audio(a, _) => RIn::Audio(a),
                };
                if tx.send(msg).is_err() {
                    return;
                }
            }
        });
    Forward(stop)
}

/// Starts recording job `job`; returns its command input.
pub(super) fn start(
    job: u64,
    config: RecordConfig,
    hub: Arc<Hub>,
    events: JobEvents,
) -> mpsc::Sender<JobCommand> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<JobCommand>();
    let (tx, rx) = mpsc::channel::<RIn>();
    // Commands join the frames in one queue.
    let cmds = tx.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-media-record-cmd".into())
        .spawn(move || {
            while let Ok(c) = cmd_rx.recv() {
                let close = matches!(c, JobCommand::Close);
                if cmds.send(RIn::Cmd(c)).is_err() || close {
                    return;
                }
            }
        });
    let _ = std::thread::Builder::new()
        .name("rustomium-media-record".into())
        .spawn(move || {
            let send = |e: JobEvent| events(job, e);
            let mut forwards = Vec::new();
            for source in [
                config.video.as_ref().map(|v| v.source),
                config.audio.as_ref().map(|a| a.source),
            ]
            .into_iter()
            .flatten()
            .filter(|&s| s != 0)
            {
                forwards.push(forward(&hub, source, tx.clone()));
            }
            drop(tx);
            match Recorder::new(config) {
                Ok(mut r) => {
                    // Tracks with no source here (remote WebRTC tracks)
                    // give no frames: the recording starts anyway.
                    if forwards.is_empty() {
                        r.announced = true;
                        send(JobEvent::RecordStarted);
                    }
                    r.run(&rx, &send);
                }
                Err(e) => {
                    send(e);
                    send(JobEvent::Data {
                        bytes: Vec::new(),
                        timecode_ms: 0.0,
                        last: true,
                    });
                }
            }
            drop(forwards);
        });
    cmd_tx
}

/// The encoders of a recording.
#[cfg(feature = "native")]
mod enc {
    use rustomium_media_native::opus_enc::{OpusEncoder, OpusEncoderConfig};
    use rustomium_media_native::vpx::VpxCodec;
    use rustomium_media_native::vpx_enc::{I420, VpxEncoder};

    pub(super) struct Video(VpxEncoder);
    pub(super) struct Audio(OpusEncoder);

    impl Video {
        pub(super) fn new(vp9: bool, w: u32, h: u32, bitrate: u32) -> Result<Video, String> {
            let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
            let codec = if vp9 { VpxCodec::Vp9 } else { VpxCodec::Vp8 };
            VpxEncoder::new(codec, w, h, bitrate, cores.min(4))
                .map(Video)
                .map_err(|e| e.to_string())
        }

        /// Encodes a packed I420 picture of the encoder's size.
        pub(super) fn encode(
            &mut self,
            data: &[u8],
            ms: i64,
            key: bool,
        ) -> Result<Vec<(Vec<u8>, bool)>, String> {
            let (w, h) = self.0.size();
            let (w, h) = (w as usize, h as usize);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            if data.len() < w * h + 2 * cw * ch {
                return Err("short picture".into());
            }
            let pic = I420 {
                width: w as u32,
                height: h as u32,
                y: (&data[..w * h], w),
                u: (&data[w * h..w * h + cw * ch], cw),
                v: (&data[w * h + cw * ch..w * h + 2 * cw * ch], cw),
            };
            self.0
                .encode(&pic, ms * 90, 3000, key)
                .map(|v| v.into_iter().map(|e| (e.data, e.keyframe)).collect())
                .map_err(|e| e.to_string())
        }
    }

    impl Audio {
        pub(super) fn new(bitrate: u32) -> Result<Audio, String> {
            OpusEncoder::new(OpusEncoderConfig {
                channels: 1,
                bitrate,
                fec: false,
                dtx: false,
                music: false,
            })
            .map(Audio)
            .map_err(|e| format!("{e:?}"))
        }

        pub(super) fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
            self.0.encode(pcm).map_err(|e| format!("{e:?}"))
        }
    }
}

#[cfg(not(feature = "native"))]
mod enc {
    pub(super) struct Video;
    pub(super) struct Audio;

    impl Video {
        pub(super) fn new(_vp9: bool, _w: u32, _h: u32, _bitrate: u32) -> Result<Video, String> {
            Err("no video encoder in this build".into())
        }

        pub(super) fn encode(
            &mut self,
            _data: &[u8],
            _ms: i64,
            _key: bool,
        ) -> Result<Vec<(Vec<u8>, bool)>, String> {
            Err("no video encoder in this build".into())
        }
    }

    impl Audio {
        pub(super) fn new(_bitrate: u32) -> Result<Audio, String> {
            Err("no audio encoder in this build".into())
        }

        pub(super) fn encode(&mut self, _pcm: &[f32]) -> Result<Vec<u8>, String> {
            Err("no audio encoder in this build".into())
        }
    }
}

struct VideoTrack {
    vp9: bool,
    bitrate: u32,
    size: (u32, u32),
    enc: Option<enc::Video>,
    enabled: bool,
    frames_since_key: u32,
    last_key_ms: i64,
    key_ms: i64,
    key_frames: u32,
    /// The last picture's time (pictures keep increasing times).
    last_ms: i64,
}

struct AudioTrack {
    pcm: bool,
    enc: Option<enc::Audio>,
    enabled: bool,
    pending: Vec<f32>,
    /// Samples written (the track's clock).
    written: u64,
}

struct Recorder {
    mux: Option<LiveWebm>,
    matroska: bool,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    slice: Option<Duration>,
    /// Recording time: wall time since the start without the pauses.
    started: Instant,
    /// `RecordStarted` was sent.
    announced: bool,
    paused_total: Duration,
    paused_at: Option<Instant>,
}

impl Recorder {
    fn new(c: RecordConfig) -> Result<Recorder, JobEvent> {
        let video = match c.video {
            Some(v) => {
                let size = (v.width & !1, v.height & !1);
                let mut t = VideoTrack {
                    vp9: v.codec == RecordVideoCodec::Vp9,
                    bitrate: v.bitrate.clamp(100_000, 50_000_000),
                    size,
                    enc: None,
                    enabled: true,
                    frames_since_key: 0,
                    last_key_ms: 0,
                    key_ms: i64::from(v.key_interval_ms),
                    key_frames: if v.key_interval_frames > 0 {
                        v.key_interval_frames
                    } else {
                        KEY_FRAMES
                    },
                    last_ms: -1,
                };
                if size.0 >= 2 && size.1 >= 2 {
                    t.enc = Some(
                        enc::Video::new(t.vp9, size.0, size.1, t.bitrate)
                            .map_err(|e| JobEvent::error("NotSupportedError", e))?,
                    );
                }
                Some(t)
            }
            None => None,
        };
        let audio = match c.audio {
            Some(a) => {
                let pcm = a.codec == RecordAudioCodec::Pcm;
                let enc = if pcm {
                    None
                } else {
                    Some(
                        enc::Audio::new(a.bitrate.clamp(6_000, 510_000))
                            .map_err(|e| JobEvent::error("NotSupportedError", e))?,
                    )
                };
                Some(AudioTrack {
                    pcm,
                    enc,
                    enabled: true,
                    pending: Vec::new(),
                    written: 0,
                })
            }
            None => None,
        };
        let mut r = Recorder {
            mux: None,
            matroska: c.matroska,
            video,
            audio,
            slice: c
                .timeslice_ms
                .map(|t| Duration::from_millis(u64::from(t)).max(MIN_SLICE)),
            started: Instant::now(),
            announced: false,
            paused_total: Duration::ZERO,
            paused_at: None,
        };
        // The header is known unless the picture size comes with the
        // first picture.
        if r.video.as_ref().is_none_or(|v| v.enc.is_some()) {
            r.open_mux();
        }
        Ok(r)
    }

    fn open_mux(&mut self) {
        if self.mux.is_some() {
            return;
        }
        let mut tracks = Vec::new();
        if let Some(v) = &self.video {
            tracks.push(WebmTrack::Video {
                codec_id: if v.vp9 { "V_VP9" } else { "V_VP8" },
                width: v.size.0.max(2),
                height: v.size.1.max(2),
            });
        }
        if let Some(a) = &self.audio {
            tracks.push(if a.pcm {
                WebmTrack::Audio {
                    codec_id: "A_PCM/FLOAT/IEEE",
                    private: Vec::new(),
                    rate: 48_000,
                    channels: 1,
                    bit_depth: Some(32),
                    delay_ns: 0,
                }
            } else {
                WebmTrack::Audio {
                    codec_id: "A_OPUS",
                    private: crate::demux::testmux::opus_head(1, OPUS_PRE_SKIP),
                    rate: 48_000,
                    channels: 1,
                    bit_depth: None,
                    delay_ns: u64::from(OPUS_PRE_SKIP) * 1_000_000_000 / 48_000,
                }
            });
        }
        self.mux = Some(LiveWebm::new(&tracks, self.matroska));
    }

    fn audio_track(&self) -> u64 {
        if self.video.is_some() { 2 } else { 1 }
    }

    fn now_ms(&self) -> i64 {
        let paused = self.paused_total + self.paused_at.map_or(Duration::ZERO, |p| p.elapsed());
        (self.started.elapsed().saturating_sub(paused)).as_millis() as i64
    }

    /// Records until stopped. `RecordStarted` comes with the first
    /// encoded frame (or before the first data).
    fn run(&mut self, rx: &mpsc::Receiver<RIn>, send: &dyn Fn(JobEvent)) {
        let mut next_slice = self.slice.map(|s| Instant::now() + s);
        loop {
            if !self.announced && self.mux.as_ref().is_some_and(LiveWebm::started) {
                self.announced = true;
                send(JobEvent::RecordStarted);
            }
            let msg = match next_slice {
                Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return,
                },
            };
            if let (Some(at), Some(s)) = (next_slice, self.slice)
                && Instant::now() >= at
            {
                if self.paused_at.is_none() {
                    self.emit(send, false, false);
                }
                next_slice = Some(Instant::now() + s);
            }
            let Some(msg) = msg else { continue };
            match msg {
                RIn::Cmd(JobCommand::Pause) => {
                    if self.paused_at.is_none() {
                        self.paused_at = Some(Instant::now());
                    }
                }
                RIn::Cmd(JobCommand::Resume) => {
                    if let Some(p) = self.paused_at.take() {
                        self.paused_total += p.elapsed();
                    }
                }
                RIn::Cmd(JobCommand::RequestData) => self.emit(send, false, true),
                RIn::Cmd(JobCommand::Enabled { video, audio }) => {
                    if let Some(v) = &mut self.video {
                        v.enabled = video;
                    }
                    if let Some(a) = &mut self.audio {
                        a.enabled = audio;
                    }
                }
                RIn::Cmd(JobCommand::Stop) => {
                    self.emit(send, true, true);
                    return;
                }
                RIn::Cmd(JobCommand::Close) => return,
                RIn::Cmd(_) => {}
                RIn::Video(f) if self.paused_at.is_none() => {
                    if let Err(e) = self.video_frame(&f) {
                        send(JobEvent::error("EncodingError", e));
                        self.emit(send, true, true);
                        return;
                    }
                    if self.slice == Some(MIN_SLICE) {
                        self.emit(send, false, false);
                    }
                }
                RIn::Audio(a) if self.paused_at.is_none() => {
                    if let Err(e) = self.audio_samples(&a) {
                        send(JobEvent::error("EncodingError", e));
                        self.emit(send, true, true);
                        return;
                    }
                }
                RIn::Video(_) | RIn::Audio(_) => {}
            }
        }
    }

    fn video_frame(&mut self, f: &VideoFrame) -> Result<(), String> {
        let ms = self.now_ms();
        let Some(v) = &mut self.video else {
            return Ok(());
        };
        let Some(mut pic) = packed_i420(f) else {
            return Ok(());
        };
        let src = (f.info.width, f.info.height);
        if v.enc.is_none() {
            v.size = ((src.0 & !1).max(2), (src.1 & !1).max(2));
            v.enc = Some(enc::Video::new(v.vp9, v.size.0, v.size.1, v.bitrate)?);
        }
        if src != v.size {
            pic = crate::live::send::scale_i420(&pic, src, v.size);
        }
        if !v.enabled {
            black_i420(&mut pic, v.size);
        }
        // Times keep increasing.
        let ms = ms.max(v.last_ms + 1);
        v.last_ms = ms;
        let key = v.frames_since_key == 0
            || v.frames_since_key >= v.key_frames
            || (v.key_ms > 0 && ms - v.last_key_ms >= v.key_ms);
        let Some(e) = &mut v.enc else {
            return Ok(());
        };
        let out = e.encode(&pic, ms, key)?;
        let mut frames = Vec::new();
        for (data, keyframe) in out {
            if keyframe {
                v.frames_since_key = 0;
                v.last_key_ms = ms;
            }
            v.frames_since_key += 1;
            frames.push((data, keyframe));
        }
        self.open_mux();
        if let Some(m) = &mut self.mux {
            for (data, keyframe) in frames {
                m.push(1, ms, keyframe, &data);
            }
        }
        Ok(())
    }

    fn audio_samples(&mut self, samples: &[f32]) -> Result<(), String> {
        let track = self.audio_track();
        let Some(a) = &mut self.audio else {
            return Ok(());
        };
        if a.enabled {
            a.pending.extend_from_slice(samples);
        } else {
            a.pending.extend(std::iter::repeat_n(0.0, samples.len()));
        }
        let block = if a.pcm { PCM_BLOCK } else { OPUS_FRAME };
        let mut out = Vec::new();
        while a.pending.len() >= block {
            let chunk: Vec<f32> = a.pending.drain(..block).collect();
            let ms = (a.written * 1000 / 48_000) as i64;
            a.written += block as u64;
            let data = match &mut a.enc {
                Some(e) => e.encode(&chunk)?,
                None => chunk.iter().flat_map(|s| s.to_le_bytes()).collect(),
            };
            out.push((ms, data));
        }
        if out.is_empty() {
            return Ok(());
        }
        // Audio waits for the header of a recording whose picture size
        // is not known yet.
        if let Some(m) = &mut self.mux {
            for (ms, data) in out {
                m.push(track, ms, true, &data);
            }
        }
        Ok(())
    }

    /// Hands out the data so far (`last`: the recording ended; `forced`:
    /// even if there is none, as `requestData()` wants).
    fn emit(&mut self, send: &dyn Fn(JobEvent), last: bool, forced: bool) {
        if last {
            self.open_mux();
        }
        let (bytes, time) = match &mut self.mux {
            Some(m) => m.take(last),
            None => (Vec::new(), 0),
        };
        if bytes.is_empty() && !forced {
            return;
        }
        if !self.announced {
            self.announced = true;
            send(JobEvent::RecordStarted);
        }
        let mut chunks = bytes.chunks(MAX_JOB_DATA).peekable();
        if chunks.peek().is_none() {
            send(JobEvent::Data {
                bytes: Vec::new(),
                timecode_ms: time as f64,
                last,
            });
            return;
        }
        while let Some(c) = chunks.next() {
            send(JobEvent::Data {
                bytes: c.to_vec(),
                timecode_ms: time as f64,
                last: last && chunks.peek().is_none(),
            });
        }
    }
}

/// A picture as packed I420 (8-bit I420 or NV12 sources).
fn packed_i420(f: &VideoFrame) -> Option<Vec<u8>> {
    let (w, h) = (f.info.width as usize, f.info.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = Vec::with_capacity(w * h + 2 * cw * ch);
    let rows = |p: usize, row: usize, n: usize, out: &mut Vec<u8>| -> Option<()> {
        let plane = f.plane(p)?;
        let stride = f.info.planes[p].stride as usize;
        for r in 0..n {
            out.extend_from_slice(plane.get(r * stride..r * stride + row)?);
        }
        Some(())
    };
    match f.info.format {
        PixelFormat::I420 => {
            rows(0, w, h, &mut out)?;
            rows(1, cw, ch, &mut out)?;
            rows(2, cw, ch, &mut out)?;
        }
        PixelFormat::Nv12 => {
            rows(0, w, h, &mut out)?;
            let mut uv = Vec::with_capacity(2 * cw * ch);
            rows(1, 2 * cw, ch, &mut uv)?;
            out.extend(uv.iter().step_by(2));
            out.extend(uv.iter().skip(1).step_by(2));
        }
        _ => return None,
    }
    Some(out)
}

fn black_i420(pic: &mut [u8], (w, h): (u32, u32)) {
    let y = w as usize * h as usize;
    let (luma, chroma) = pic.split_at_mut(y.min(pic.len()));
    luma.fill(16);
    chroma.fill(128);
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::jobs::{RecordAudio, RecordVideo};

    #[test]
    fn records_pushed_sources() {
        let hub = Arc::new(Hub::default());
        assert!(hub.add_pushed(1, 8));
        assert!(hub.add_pushed_video(2, 8));
        let (tx, rx) = mpsc::channel();
        let events: JobEvents = Arc::new(move |_, e| {
            let _ = tx.send(e);
        });
        let cmd = start(
            7,
            RecordConfig {
                matroska: false,
                video: Some(RecordVideo {
                    source: 2,
                    codec: RecordVideoCodec::Vp8,
                    bitrate: 500_000,
                    width: 64,
                    height: 48,
                    key_interval_ms: 0,
                    key_interval_frames: 0,
                }),
                audio: Some(RecordAudio {
                    source: 1,
                    codec: RecordAudioCodec::Opus,
                    bitrate: 64_000,
                }),
                timeslice_ms: None,
            },
            hub.clone(),
            events,
        );
        // (The recorder subscribes to its sources on its own threads.)
        std::thread::sleep(Duration::from_millis(100));
        for i in 0..5u8 {
            let mut pic = vec![i * 40; 64 * 48];
            pic.extend(vec![128u8; 2 * 32 * 24]);
            hub.push_video(2, 64, 48, pic);
            hub.push(1, &[0.1; 480]);
            std::thread::sleep(Duration::from_millis(20));
        }
        cmd.send(JobCommand::Stop).unwrap();
        let mut file = Vec::new();
        let mut started = false;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                JobEvent::RecordStarted => started = true,
                JobEvent::Data { bytes, last, .. } => {
                    assert!(started);
                    file.extend(bytes);
                    if last {
                        break;
                    }
                }
                e => panic!("{e:?}"),
            }
        }
        let mut d = crate::demux::open(Box::new(std::io::Cursor::new(file))).unwrap();
        assert_eq!(d.tracks().len(), 2);
        let mut packets = 0;
        while let Ok(Some(_)) = d.next_packet() {
            packets += 1;
        }
        assert!(packets >= 5, "{packets} packets");
    }
}
