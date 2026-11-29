//! The audio service (docs/design-media.md §5.5, decision D8): mixes the
//! PCM rings of every player in the browser process and plays the result.
//!
//! - A **mixer thread** keeps an output queue filled to the target latency:
//!   it reads each stream's [`PcmRingReader`], converts it to the output's
//!   rate and channels (windowed-sinc resampling with `rubato`), applies
//!   the stream's own gain (the element's `volume`/`muted`, set in its
//!   ring) and its group (tab) gain and mute, sums and clamps. While no
//!   stream has audio to play (all paused or drained) the mixer idles and
//!   wakes only to look for work, so paused media costs almost nothing.
//! - A **sink** drains the queue: the system's default output device
//!   through `cpal` (feature `cpal`, Windows and macOS), or the **null
//!   sink**, which consumes the queue at real-time pace and plays nothing.
//!   The null sink is used when no device can be opened, in tests and CI,
//!   and when [`AUDIO_SINK_ENV`] is `null`.
//!
//! Only decoded samples reach this process, and they are scrubbed by the
//! ring reader: the privileged process parses nothing untrusted. Moving
//! the service into its own process later keeps the same rings.

pub mod resample;
pub(crate) mod stretch;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::ring::pcm::{PcmFormat, PcmRingReader};
use resample::Resampler;

/// Environment variable that chooses the sink: `null` (never open a
/// device; tests and CI), `device` or `auto` (the default: the device,
/// else the null sink).
pub const AUDIO_SINK_ENV: &str = "RUSTOMIUM_AUDIO_SINK";

/// Which sink to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SinkChoice {
    /// The output device if one can be opened, else the null sink.
    #[default]
    Auto,
    /// The null sink.
    Null,
    /// The output device (falls back to the null sink, with a warning).
    Device,
}

/// Audio service settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    /// The sink.
    pub sink: SinkChoice,
    /// Output queue target (media playback: 40–80 ms is power friendly).
    pub latency: Duration,
}

impl Default for AudioConfig {
    fn default() -> Self {
        AudioConfig {
            sink: SinkChoice::Auto,
            latency: Duration::from_millis(60),
        }
    }
}

impl AudioConfig {
    /// The default settings with the sink from [`AUDIO_SINK_ENV`].
    pub fn from_env() -> AudioConfig {
        let sink = match std::env::var(AUDIO_SINK_ENV).as_deref() {
            Ok("null") => SinkChoice::Null,
            Ok("device") => SinkChoice::Device,
            _ => SinkChoice::Auto,
        };
        AudioConfig {
            sink,
            ..AudioConfig::default()
        }
    }
}

/// Identifies a stream in the audio service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(u64);

/// Counters of the audio service (for `xtask browse --media` and tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStats {
    /// Output frames the mixer produced.
    pub frames_mixed: u64,
    /// Output frames the sink consumed.
    pub frames_played: u64,
    /// Times the sink found the queue empty.
    pub sink_underruns: u64,
    /// Times a playing stream had less data than the mixer needed.
    pub stream_underruns: u64,
    /// Streams currently mixed.
    pub streams: usize,
    /// The mixer is idle (no stream has audio to play).
    pub idle: bool,
}

struct Stream {
    id: StreamId,
    group: u64,
    reader: PcmRingReader,
    resampler: Resampler,
    input: Vec<f32>,
    out: Vec<f32>,
    /// Has produced data (underruns before the first data are not counted).
    started: bool,
    /// Its producer marked the end and the converter was flushed.
    flushed: bool,
}

#[derive(Debug, Clone, Copy)]
struct Group {
    gain: f32,
    muted: bool,
    /// Peak of the group's signal (after each stream's own gain, before
    /// the group's gain and mute), decaying.
    peak: f32,
}

impl Default for Group {
    fn default() -> Self {
        Group {
            gain: 1.0,
            muted: false,
            peak: 0.0,
        }
    }
}

/// Mixes streams into the output format; deterministic (tests drive it
/// directly).
pub(crate) struct Mixer {
    output: PcmFormat,
    streams: Vec<Stream>,
    groups: HashMap<u64, Group>,
    stream_underruns: u64,
    frames_mixed: u64,
}

impl Mixer {
    pub(crate) fn new(output: PcmFormat) -> Mixer {
        Mixer {
            output,
            streams: Vec::new(),
            groups: HashMap::new(),
            stream_underruns: 0,
            frames_mixed: 0,
        }
    }

    fn add(&mut self, id: StreamId, group: u64, reader: PcmRingReader) {
        let f = reader.layout().format;
        self.streams.push(Stream {
            id,
            group,
            resampler: Resampler::new(
                f.sample_rate,
                f.channels,
                self.output.sample_rate,
                self.output.channels,
            ),
            reader,
            input: Vec::new(),
            out: Vec::new(),
            started: false,
            flushed: false,
        });
    }

    /// Whether any stream has audio to play now (not held, data queued or
    /// buffered in its converter).
    pub(crate) fn active(&mut self) -> bool {
        self.streams
            .iter_mut()
            .any(|s| s.resampler.ready() > 0 || s.reader.available() > 0)
    }

    /// Mixes into `out` (interleaved, the output's channel count; it is
    /// overwritten).
    pub(crate) fn render(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let oc = self.output.channels as usize;
        let frames = out.len() / oc;
        for g in self.groups.values_mut() {
            // About -60 dB per second at 100 renders per second.
            g.peak *= 0.93;
        }
        for s in &mut self.streams {
            let ic = s.reader.layout().format.channels as usize;
            let need = s.resampler.input_needed(frames);
            s.input.resize(need * ic, 0.0);
            let got = s.reader.read(&mut s.input);
            s.resampler.push(&s.input[..got * ic]);
            let ended = s.reader.ended();
            if ended && !s.flushed {
                s.resampler.flush();
                s.flushed = true;
            } else if got > 0 {
                s.flushed = false;
            }
            s.out.resize(frames * oc, 0.0);
            let made = s.resampler.pull(&mut s.out);
            if made > 0 {
                s.started = true;
            } else if s.started && !ended && !s.reader.held() {
                self.stream_underruns += 1;
            }
            let stream_gain = s.reader.gain();
            let group = self.groups.entry(s.group).or_default();
            let peak = s.out[..made * oc].iter().fold(0f32, |m, v| m.max(v.abs())) * stream_gain;
            group.peak = group.peak.max(peak);
            let gain = if group.muted {
                0.0
            } else {
                group.gain * stream_gain
            };
            if gain > 0.0 {
                for (o, v) in out.iter_mut().zip(&s.out[..made * oc]) {
                    *o += v * gain;
                }
            }
        }
        for o in out.iter_mut() {
            *o = o.clamp(-1.0, 1.0);
        }
        self.frames_mixed += frames as u64;
    }
}

/// What the sink threads share with the service.
struct Shared {
    mixer: Mutex<Mixer>,
    queue: Mutex<VecDeque<f32>>,
    output: PcmFormat,
    sink: &'static str,
    target_frames: usize,
    /// The queue target while an interactive (Web Audio) stream plays.
    interactive_frames: usize,
    /// The interactive streams.
    interactive: Mutex<std::collections::HashSet<StreamId>>,
    next_id: AtomicU64,
    frames_played: AtomicU64,
    sink_underruns: AtomicU64,
    stop: AtomicBool,
    /// No stream has audio: the mixer does not fill the queue and the sink
    /// plays silence without counting underruns.
    idle: AtomicBool,
}

impl Shared {
    /// The output queue's current target.
    fn target(&self) -> usize {
        let interactive = !self
            .interactive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if interactive {
            self.interactive_frames
        } else {
            self.target_frames
        }
    }

    fn lock_mixer(&self) -> std::sync::MutexGuard<'_, Mixer> {
        self.mixer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, VecDeque<f32>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves queued samples into `out`; the rest is silence (an underrun).
    fn drain_into(&self, out: &mut [f32]) {
        let mut q = self.lock_queue();
        let n = out.len().min(q.len());
        for (o, v) in out.iter_mut().zip(q.drain(..n)) {
            *o = v;
        }
        drop(q);
        if n < out.len() {
            out[n..].fill(0.0);
            if !self.idle.load(Ordering::Relaxed) {
                self.sink_underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        let frames = n / self.output.channels.max(1) as usize;
        self.frames_played
            .fetch_add(frames as u64, Ordering::Relaxed);
    }
}

/// The browser's audio service. Cheap to clone; the threads stop when the
/// last clone is dropped or [`AudioService::shutdown`] is called.
#[derive(Clone)]
pub struct AudioService {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for AudioService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioService")
            .field("sink", &self.shared.sink)
            .field("output", &self.shared.output)
            .finish_non_exhaustive()
    }
}

/// Length of one mixer render.
const PERIOD: Duration = Duration::from_millis(10);

/// The output queue's target while a Web Audio context plays (games and
/// instruments need sound soon after input; media playback uses the
/// larger, power-friendlier [`AudioConfig::latency`]).
pub const INTERACTIVE_LATENCY: Duration = Duration::from_millis(30);

impl AudioService {
    /// Starts the service with `config`. Never fails: without a usable
    /// output device it runs the null sink.
    pub fn start(config: AudioConfig) -> AudioService {
        #[cfg(feature = "cpal")]
        if config.sink != SinkChoice::Null {
            match device::open() {
                Ok(dev) => return AudioService::run(config, dev.format, "device", Some(dev)),
                Err(e) => eprintln!("rustomium: no audio output device ({e}); audio is muted"),
            }
        }
        #[cfg(not(feature = "cpal"))]
        if config.sink == SinkChoice::Device {
            eprintln!("rustomium: this build has no audio output; audio is muted");
        }
        let format = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        AudioService::run(config, format, "null", None::<device::Device>)
    }

    fn run(
        config: AudioConfig,
        output: PcmFormat,
        sink: &'static str,
        device: Option<device::Device>,
    ) -> AudioService {
        let target_frames =
            ((f64::from(output.sample_rate) * config.latency.as_secs_f64()) as usize).max(256);
        let shared = Arc::new(Shared {
            mixer: Mutex::new(Mixer::new(output)),
            queue: Mutex::new(VecDeque::new()),
            output,
            sink,
            target_frames,
            interactive_frames:
                ((f64::from(output.sample_rate) * INTERACTIVE_LATENCY.as_secs_f64()) as usize)
                    .clamp(256, target_frames),
            interactive: Mutex::new(std::collections::HashSet::new()),
            next_id: AtomicU64::new(1),
            frames_played: AtomicU64::new(0),
            sink_underruns: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            idle: AtomicBool::new(true),
        });
        let weak = Arc::downgrade(&shared);
        let _ = std::thread::Builder::new()
            .name("rustomium-audio-mixer".into())
            .spawn(move || mixer_thread(&weak));
        let weak = Arc::downgrade(&shared);
        match device {
            Some(dev) => device::spawn(dev, weak),
            None => {
                let _ = std::thread::Builder::new()
                    .name("rustomium-audio-null".into())
                    .spawn(move || null_sink_thread(&weak));
            }
        }
        AudioService { shared }
    }

    /// How long a sample takes from a stream's ring to the sink: the
    /// output queue's target (plus the device's own buffer, not known).
    pub fn latency(&self) -> Duration {
        Duration::from_secs_f64(
            self.shared.target() as f64 / f64::from(self.shared.output.sample_rate.max(1)),
        )
    }

    /// Like [`AudioService::add_stream`] for an interactive stream (an
    /// `AudioContext`): while one is mixed, the output queue's target drops
    /// to [`INTERACTIVE_LATENCY`].
    pub fn add_interactive_stream(&self, group: u64, reader: PcmRingReader) -> StreamId {
        let id = self.add_stream(group, reader);
        self.shared
            .interactive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
        id
    }

    /// `"device"` or `"null"`.
    pub fn sink_name(&self) -> &'static str {
        self.shared.sink
    }

    /// The output's rate and channels.
    pub fn output_format(&self) -> PcmFormat {
        self.shared.output
    }

    /// Mixes `reader`'s stream into the output, under `group` (a tab).
    pub fn add_stream(&self, group: u64, reader: PcmRingReader) -> StreamId {
        let id = StreamId(self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        self.shared.lock_mixer().add(id, group, reader);
        id
    }

    /// Stops mixing a stream.
    pub fn remove_stream(&self, id: StreamId) {
        self.shared
            .interactive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        self.shared.lock_mixer().streams.retain(|s| s.id != id);
    }

    /// Sets the gain of a group's streams (clamped to 0–1).
    pub fn set_group_gain(&self, group: u64, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared
            .lock_mixer()
            .groups
            .entry(group)
            .or_default()
            .gain = gain;
    }

    /// Mutes or unmutes a group ("mute site", UI-002).
    pub fn set_group_muted(&self, group: u64, muted: bool) {
        self.shared
            .lock_mixer()
            .groups
            .entry(group)
            .or_default()
            .muted = muted;
    }

    /// The recent peak level of a group's audio before gain and mute (0
    /// when silent): whether the tab is audible.
    pub fn group_peak(&self, group: u64) -> f32 {
        self.shared
            .lock_mixer()
            .groups
            .get(&group)
            .map_or(0.0, |g| g.peak)
    }

    /// Forgets a group's settings and streams (its tab closed).
    pub fn remove_group(&self, group: u64) {
        let mut m = self.shared.lock_mixer();
        m.groups.remove(&group);
        m.streams.retain(|s| s.group != group);
    }

    /// The counters.
    pub fn stats(&self) -> AudioStats {
        let m = self.shared.lock_mixer();
        AudioStats {
            frames_mixed: m.frames_mixed,
            frames_played: self.shared.frames_played.load(Ordering::Relaxed),
            sink_underruns: self.shared.sink_underruns.load(Ordering::Relaxed),
            stream_underruns: m.stream_underruns,
            streams: m.streams.len(),
            idle: self.shared.idle.load(Ordering::Relaxed),
        }
    }

    /// Stops the threads (also when the last clone is dropped).
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn alive(weak: &Weak<Shared>) -> Option<Arc<Shared>> {
    weak.upgrade().filter(|s| !s.stop.load(Ordering::Relaxed))
}

/// How often an idle mixer looks for streams with audio.
const IDLE_POLL: Duration = Duration::from_millis(40);

fn mixer_thread(weak: &Weak<Shared>) {
    let mut buf = Vec::new();
    while let Some(shared) = alive(weak) {
        let channels = shared.output.channels as usize;
        let period = (f64::from(shared.output.sample_rate) * PERIOD.as_secs_f64()) as usize;
        let mut idle = false;
        loop {
            let queued = shared.lock_queue().len() / channels;
            if queued >= shared.target() {
                break;
            }
            let mut mixer = shared.lock_mixer();
            if !mixer.active() {
                // Nothing to play: let the queue drain (the sink plays
                // silence) instead of mixing silence. Once it has drained
                // nothing is audible; before, a live stream refilled in
                // small pieces (WebRTC) is still playing.
                idle = queued == 0;
                if idle {
                    for g in mixer.groups.values_mut() {
                        g.peak = 0.0;
                    }
                }
                break;
            }
            shared.idle.store(false, Ordering::Relaxed);
            buf.resize(period * channels, 0.0);
            mixer.render(&mut buf);
            drop(mixer);
            shared.lock_queue().extend(buf.iter().copied());
        }
        if idle {
            shared.idle.store(true, Ordering::Relaxed);
        }
        drop(shared);
        std::thread::sleep(if idle { IDLE_POLL } else { PERIOD / 2 });
    }
}

/// Consumes the queue at real-time pace.
fn null_sink_thread(weak: &Weak<Shared>) {
    let start = Instant::now();
    let mut consumed: u64 = 0;
    let mut buf = Vec::new();
    while let Some(shared) = alive(weak) {
        let due = (start.elapsed().as_secs_f64() * f64::from(shared.output.sample_rate)) as u64;
        let frames = due.saturating_sub(consumed) as usize;
        if frames > 0 {
            buf.resize(frames * shared.output.channels as usize, 0.0);
            shared.drain_into(&mut buf);
            consumed += frames as u64;
        }
        drop(shared);
        std::thread::sleep(PERIOD);
    }
}

#[cfg(feature = "cpal")]
mod device {
    //! The system's default output device through `cpal`.

    use std::sync::Weak;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SizedSample};

    use super::{PcmFormat, Shared, alive};

    pub(super) struct Device {
        device: cpal::Device,
        config: cpal::StreamConfig,
        sample: cpal::SampleFormat,
        pub(super) format: PcmFormat,
    }

    pub(super) fn open() -> Result<Device, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("no default output device")?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let config = supported.config();
        let format = PcmFormat {
            sample_rate: config.sample_rate,
            channels: u32::from(config.channels),
        };
        format
            .validate()
            .map_err(|e| format!("unusable device format: {e}"))?;
        Ok(Device {
            device,
            sample: supported.sample_format(),
            config,
            format,
        })
    }

    fn build<T: SizedSample + FromSample<f32>>(
        dev: &Device,
        weak: Weak<Shared>,
    ) -> Result<cpal::Stream, String> {
        let mut buf = Vec::new();
        dev.device
            .build_output_stream::<T, _, _>(
                dev.config,
                move |out: &mut [T], _| {
                    buf.resize(out.len(), 0.0);
                    match weak.upgrade() {
                        Some(shared) => shared.drain_into(&mut buf),
                        None => buf.fill(0.0),
                    }
                    for (o, v) in out.iter_mut().zip(&buf) {
                        *o = T::from_sample(*v);
                    }
                },
                |e| eprintln!("rustomium: audio output error: {e}"),
                None,
            )
            .map_err(|e| e.to_string())
    }

    /// Runs the device on its own thread (`cpal` streams are not `Send` on
    /// every platform) until the service stops.
    pub(super) fn spawn(dev: Device, weak: Weak<Shared>) {
        let _ = std::thread::Builder::new()
            .name("rustomium-audio-device".into())
            .spawn(move || {
                let stream = match dev.sample {
                    cpal::SampleFormat::F32 => build::<f32>(&dev, weak.clone()),
                    cpal::SampleFormat::I16 => build::<i16>(&dev, weak.clone()),
                    cpal::SampleFormat::U16 => build::<u16>(&dev, weak.clone()),
                    cpal::SampleFormat::I32 => build::<i32>(&dev, weak.clone()),
                    other => Err(format!("unsupported sample format {other:?}")),
                };
                let stream =
                    match stream.and_then(|s| s.play().map(|()| s).map_err(|e| e.to_string())) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("rustomium: cannot start audio output: {e}");
                            return;
                        }
                    };
                while alive(&weak).is_some() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                drop(stream);
            });
    }
}

#[cfg(not(feature = "cpal"))]
mod device {
    //! No device output in this build.

    use std::sync::Weak;

    use super::Shared;

    pub(super) enum Device {}

    pub(super) fn spawn(dev: Device, _: Weak<Shared>) {
        match dev {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::pcm::{PcmLayout, PcmRingWriter, create};

    fn ring(rate: u32, channels: u32) -> (PcmRingWriter, PcmRingReader) {
        let format = PcmFormat {
            sample_rate: rate,
            channels,
        };
        let (shm, reader) = create(PcmLayout::for_duration(format, 1.0).unwrap()).unwrap();
        (PcmRingWriter::open(shm).unwrap(), reader)
    }

    fn stereo48() -> PcmFormat {
        PcmFormat {
            sample_rate: 48_000,
            channels: 2,
        }
    }

    #[test]
    fn streams_are_mixed_with_group_gain_and_mute() {
        let mut mixer = Mixer::new(stereo48());
        let (mut a, ra) = ring(48_000, 2);
        let (mut b, rb) = ring(48_000, 1);
        mixer.add(StreamId(1), 10, ra);
        mixer.add(StreamId(2), 20, rb);
        a.write(&[0.25; 2000]);
        b.write(&[0.5; 1000]);
        mixer.groups.entry(20).or_default().gain = 0.5;
        let mut out = vec![0f32; 960];
        mixer.render(&mut out);
        // 0.25 + 0.5 × 0.5.
        assert!((out[10] - 0.5).abs() < 1e-6, "{}", out[10]);
        assert!((mixer.groups[&10].peak - 0.25).abs() < 1e-6);
        assert!((mixer.groups[&20].peak - 0.5).abs() < 1e-6);
        mixer.groups.entry(10).or_default().muted = true;
        mixer.render(&mut out);
        assert!((out[10] - 0.25).abs() < 1e-6, "{}", out[10]);
        // The stream's own gain (its element's volume) applies too.
        mixer.groups.entry(10).or_default().muted = false;
        a.set_gain(0.5);
        b.set_gain(0.0);
        mixer.render(&mut out);
        assert!((out[10] - 0.125).abs() < 1e-6, "{}", out[10]);
    }

    #[test]
    fn held_streams_are_not_read_and_not_underruns() {
        let mut mixer = Mixer::new(stereo48());
        let (mut w, r) = ring(48_000, 2);
        mixer.add(StreamId(1), 1, r);
        w.write(&[0.5; 4000]);
        let mut out = vec![0f32; 960];
        mixer.render(&mut out);
        assert!(out[10] > 0.4);
        w.set_hold(true);
        assert!(!mixer.active());
        for _ in 0..3 {
            mixer.render(&mut out);
        }
        assert!(out.iter().all(|v| *v == 0.0));
        assert_eq!(mixer.stream_underruns, 0);
        w.set_hold(false);
        assert!(mixer.active());
        mixer.render(&mut out);
        assert!(out[10] > 0.4);
    }

    #[test]
    fn the_sum_is_clamped_and_hostile_samples_are_silenced() {
        let mut mixer = Mixer::new(stereo48());
        for i in 0..3 {
            let (mut w, r) = ring(48_000, 2);
            mixer.add(StreamId(i), 1, r);
            w.write(&[0.9; 400]);
        }
        let (mut w, r) = ring(48_000, 2);
        mixer.add(StreamId(9), 2, r);
        w.write(&[f32::NAN; 400]);
        let mut out = vec![0f32; 200];
        mixer.render(&mut out);
        assert!(
            out.iter()
                .all(|v| v.is_finite() && (-1.0..=1.0).contains(v))
        );
        assert_eq!(out[50], 1.0);
    }

    #[test]
    fn other_rates_are_resampled_and_underruns_counted() {
        let mut mixer = Mixer::new(stereo48());
        let (mut w, r) = ring(44_100, 2);
        mixer.add(StreamId(1), 1, r);
        // 0.1 s at 44.1 kHz.
        w.write(&vec![0.5; 4410 * 2]);
        let mut out = vec![0f32; 480 * 2];
        w.end_of_stream();
        let mut frames = 0;
        for _ in 0..12 {
            mixer.render(&mut out);
            frames += out.chunks(2).filter(|f| f[0] > 0.4).count();
        }
        // About 0.1 s of output at 48 kHz (the sinc filter's ringing at
        // the edges aside).
        assert!((4650..=4850).contains(&frames), "{frames}");
        assert_eq!(mixer.stream_underruns, 0);
        // More data that then runs out is an underrun.
        w.resume_stream();
        w.write(&vec![0.5; 2000]);
        for _ in 0..4 {
            mixer.render(&mut out);
        }
        assert!(mixer.stream_underruns >= 1);
    }

    #[test]
    fn the_null_sink_plays_in_real_time() {
        let service = AudioService::start(AudioConfig {
            sink: SinkChoice::Null,
            latency: Duration::from_millis(40),
        });
        assert_eq!(service.sink_name(), "null");
        let (mut w, r) = ring(48_000, 2);
        let id = service.add_stream(5, r);
        w.write(&vec![0.3; 48_000]);
        service.set_group_gain(5, 0.5);
        let start = Instant::now();
        while service.stats().frames_played < 9_600 && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let stats = service.stats();
        assert!(stats.frames_played >= 9_600, "{stats:?}");
        assert!(stats.frames_mixed >= stats.frames_played);
        assert_eq!(stats.streams, 1);
        assert!(service.group_peak(5) > 0.2);
        service.remove_stream(id);
        assert_eq!(service.stats().streams, 0);
        service.remove_group(5);
        assert_eq!(service.group_peak(5), 0.0);
        service.shutdown();
    }

    #[test]
    fn the_sink_is_chosen_by_the_environment() {
        // Only parsing: the variable is process-wide and tests run in
        // parallel, so it is not set here.
        assert_eq!(AudioConfig::default().sink, SinkChoice::Auto);
        let c = AudioConfig::from_env();
        assert!(matches!(
            c.sink,
            SinkChoice::Auto | SinkChoice::Null | SinkChoice::Device
        ));
    }
}
