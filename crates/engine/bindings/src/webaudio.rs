//! The Web Audio API (docs/design-media.md §8, milestone M5) — the native
//! half, for window realms.
//!
//! The interfaces are JavaScript ([`WEBAUDIO_PRELUDE`], loaded on first
//! use of `AudioContext` and friends); they check arguments as WebIDL and
//! the spec require and drive the engine ([`rustomium_webaudio`]) through
//! the natives below. Each context's graph renders on its own thread:
//!
//! - an `AudioContext` renders into a shared-memory PCM ring that the
//!   embedder obtains from the browser's audio service
//!   ([`crate::ViewHost::webaudio_output`]; the same rings `<audio>` uses
//!   from the media process), so its sound is mixed with the tab's other
//!   audio, shows in the tab's audio indicator and follows its mute. The
//!   ring's free space paces rendering. Without one the context renders
//!   in silence at real-time pace.
//! - an `OfflineAudioContext` renders as fast as it can on a thread.
//!
//! Engine events (a source ended, a state change, an offline context
//! suspended or finished) and `decodeAudioData` results arrive on other
//! threads; they go through the agent's inbox
//! ([`crate::workers::agent::AgentMessage::WebAudio`]) and become tasks of
//! the context's realm (`deliver`). While an offline context renders or
//! a decode runs, the agent counts as busy, so the virtual-time test
//! harness waits for it.
//!
//! **Lifetime.** A context's script object stays alive until it is
//! closed (or, offline, until rendering finished), a started source node
//! until it ended. Other nodes may be collected like any object: the
//! engine then removes them once they are silent and unconnected
//! (`after_collection`). An `AudioParam` keeps its node alive (in
//! JavaScript), so param ids stay valid while a script can use them.
//!
//! **Autoplay** (D13): a context created without a user gesture starts
//! `suspended` (Chrome's behaviour); `resume()` and `start()` on a source
//! resume it once the page has had a gesture or the site is allowed
//! ([`crate::ViewHost::autoplay_allowed`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use oxide_js::vm::object::{ArrayBufferData, ObjectKind, TypedKind};
use oxide_js::vm::{CallCtx, JsResult, ObjRef, PropertyKey, RealmId, Value, Vm};
use rustomium_media::audio::resample::Resampler;
use rustomium_media::ring::pcm::{PcmRingReader, PcmRingWriter};
pub use rustomium_webaudio::AudioData;
use rustomium_webaudio::{
    Automation, BiquadType, ChannelConfig, Context, CountMode, DistanceModel, Error, Event,
    EventSink, Interpretation, NodeId, NodeKind, OscType, Oversample, PannerSettings, ParamId,
    ParamInfo, Rate, Response, Sink, State, WaveTables,
};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const WEBAUDIO_PRELUDE: &str = include_str!("webaudio.js");

/// The globals [`WEBAUDIO_PRELUDE`] defines (stubbed until first use).
pub const GLOBALS: &[&str] = &[
    "BaseAudioContext",
    "AudioContext",
    "webkitAudioContext",
    "OfflineAudioContext",
    "OfflineAudioCompletionEvent",
    "AudioBuffer",
    "AudioNode",
    "AudioParam",
    "AudioScheduledSourceNode",
    "AudioDestinationNode",
    "AudioListener",
    "AudioBufferSourceNode",
    "OscillatorNode",
    "ConstantSourceNode",
    "GainNode",
    "DelayNode",
    "BiquadFilterNode",
    "IIRFilterNode",
    "WaveShaperNode",
    "StereoPannerNode",
    "PannerNode",
    "ConvolverNode",
    "DynamicsCompressorNode",
    "AnalyserNode",
    "ChannelSplitterNode",
    "ChannelMergerNode",
    "MediaElementAudioSourceNode",
    "MediaStreamAudioSourceNode",
    "MediaStreamTrackAudioSourceNode",
    "MediaStreamAudioDestinationNode",
    "AudioSinkInfo",
    "PeriodicWave",
    "ScriptProcessorNode",
    "AudioProcessingEvent",
    "Worklet",
    "AudioWorklet",
    "AudioWorkletNode",
    "AudioParamMap",
];

/// The sample rate of an `AudioContext` without a `sampleRate` option
/// (the audio service resamples to the device's rate).
pub const DEFAULT_SAMPLE_RATE: f32 = 48_000.0;

/// What arrives for a context from another thread.
#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// From the engine.
    Engine(Event),
    /// A `decodeAudioData` finished (already at the context's rate).
    Decoded {
        /// The request.
        request: u64,
        /// The audio, or why it failed.
        result: Result<AudioData, String>,
    },
    /// The worklet scope registered a processor (`registerProcessor`).
    Registered {
        /// The processor name.
        name: String,
        /// Its `parameterDescriptors`.
        params: Vec<crate::audioworklet::ParamDescriptor>,
    },
    /// An `addModule()` finished.
    ModuleLoaded {
        /// The request.
        request: u64,
        /// Why it failed: the error's name and message.
        error: Option<(String, String)>,
    },
    /// Audio of a stream destination's media-process source (48 kHz
    /// mono): forwarded to the media process.
    SourceAudio {
        /// The source.
        source: u64,
        /// The samples.
        samples: Vec<f32>,
    },
    /// A processor failed (`processorerror`).
    ProcessorError {
        /// The engine node.
        node: u32,
        /// What failed: the exception's message and where it was thrown.
        error: crate::audioworklet::ProcessorFailure,
    },
}

/// A decoder of compressed audio for `decodeAudioData`: given the file's
/// bytes and the context's sample rate, it calls `done` (on any thread)
/// with the decoded audio at that rate.
pub type DecodeDone = Box<dyn FnOnce(Result<AudioData, String>) + Send>;

/// Receives an `AudioContext`'s PCM ring (on any thread) and the output
/// latency of the audio service in seconds.
pub type OutputDone = Box<dyn FnOnce(PcmRingWriter, f64) + Send>;

/// Receives the PCM rings of a captured media element (on any thread).
pub type CaptureSink = Arc<dyn Fn(PcmRingReader) + Send + Sync>;

/// A captured element's audio for its `MediaElementAudioSourceNode`: the
/// player's PCM ring read at the context's pace and rate.
struct RingSource {
    reader: PcmRingReader,
    resampler: Option<Resampler>,
    channels: usize,
    /// Cross-origin media without CORS: silence (but still consumed, so
    /// the element plays on).
    silent: bool,
    input: Vec<f32>,
    output: Vec<f32>,
}

impl RingSource {
    fn new(reader: PcmRingReader, rate: f32, silent: bool) -> RingSource {
        let f = reader.layout().format;
        let rate = rate as u32;
        RingSource {
            resampler: (f.sample_rate != rate)
                .then(|| Resampler::new(f.sample_rate, f.channels, rate, f.channels)),
            channels: f.channels as usize,
            reader,
            silent,
            input: Vec::new(),
            output: Vec::new(),
        }
    }
}

impl rustomium_webaudio::External for RingSource {
    fn render(&mut self, out: &mut Vec<[f32; rustomium_webaudio::QUANTUM]>) -> bool {
        const Q: usize = rustomium_webaudio::QUANTUM;
        let ch = self.channels.max(1);
        self.output.resize(Q * ch, 0.0);
        let got = match &mut self.resampler {
            None => self.reader.read(&mut self.output),
            Some(r) => {
                let need = r.input_needed(Q);
                self.input.resize(need * ch, 0.0);
                let n = self.reader.read(&mut self.input);
                r.push(&self.input[..n * ch]);
                r.pull(&mut self.output)
            }
        };
        if got == 0 || self.silent {
            return false;
        }
        self.output[got * ch..].fill(0.0);
        let gain = self.reader.gain();
        out.resize(ch, [0.0; Q]);
        for (i, frame) in self.output.chunks_exact(ch).enumerate() {
            for (c, v) in frame.iter().enumerate() {
                out[c][i] = v * gain;
            }
        }
        true
    }
}

/// A `MediaStreamAudioDestinationNode`'s audio on its way to one consumer
/// (a `MediaStreamAudioSourceNode` of this runtime): stereo frames,
/// interleaved, at the producing context's rate.
struct TapQueue {
    frames: std::sync::Mutex<std::collections::VecDeque<f32>>,
}

/// Frames a [`TapQueue`] holds at most (the oldest are dropped).
const TAP_CAPACITY: usize = 8192;
/// Frames a [`TapSource`] waits for before it starts playing (the two
/// contexts render on their own threads: this absorbs their jitter).
const TAP_PRIME: usize = 1536;

/// The producing end of a [`TapQueue`] (on the producer's render thread).
struct TapWriter(Arc<TapQueue>);

impl rustomium_webaudio::Tap for TapWriter {
    fn write(&mut self, input: &[[f32; rustomium_webaudio::QUANTUM]], silent: bool) -> bool {
        if Arc::strong_count(&self.0) < 2 {
            return false;
        }
        let mut q = self
            .0
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let left = input.first();
        let right = input.get(1).or(left);
        for i in 0..rustomium_webaudio::QUANTUM {
            let (l, r) = match (silent, left, right) {
                (false, Some(l), Some(r)) => (l[i], r[i]),
                _ => (0.0, 0.0),
            };
            q.push_back(l);
            q.push_back(r);
        }
        let over = q.len().saturating_sub(TAP_CAPACITY * 2);
        q.drain(..over);
        true
    }
}

/// Samples per [`AudioEvent::SourceAudio`] (10 ms at 48 kHz).
const PUSH_CHUNK: usize = 480;

/// Feeds a stream destination's input to a source of the renderer's media
/// process (RTP senders, `<audio>` playing the track): mixed to mono,
/// resampled to 48 kHz and sent in 10 ms chunks through the page's inbox.
struct PushTap {
    inbox: Arc<crate::workers::agent::Inbox>,
    context: u64,
    source: u64,
    resampler: Option<Resampler>,
    mono: Vec<f32>,
    pending: Vec<f32>,
    /// Cleared when the source ends.
    alive: Arc<AtomicBool>,
}

impl rustomium_webaudio::Tap for PushTap {
    fn write(&mut self, input: &[[f32; rustomium_webaudio::QUANTUM]], silent: bool) -> bool {
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        const Q: usize = rustomium_webaudio::QUANTUM;
        self.mono.clear();
        let n = input.len().max(1) as f32;
        self.mono.extend((0..Q).map(|i| {
            if silent {
                0.0
            } else {
                input.iter().map(|c| c[i]).sum::<f32>() / n
            }
        }));
        match &mut self.resampler {
            Some(r) => {
                r.push(&self.mono);
                let at = self.pending.len();
                self.pending.resize(at + r.ready(), 0.0);
                let got = r.pull(&mut self.pending[at..]);
                self.pending.truncate(at + got);
            }
            None => self.pending.extend_from_slice(&self.mono),
        }
        while self.pending.len() >= PUSH_CHUNK {
            let samples: Vec<f32> = self.pending.drain(..PUSH_CHUNK).collect();
            self.inbox
                .push(crate::workers::agent::AgentMessage::WebAudio {
                    context: self.context,
                    event: AudioEvent::SourceAudio {
                        source: self.source,
                        samples,
                    },
                });
        }
        true
    }
}

/// The consuming end of a [`TapQueue`]: an [`External`] source, resampled
/// to the consumer's rate.
struct TapSource {
    queue: Arc<TapQueue>,
    resampler: Option<Resampler>,
    input: Vec<f32>,
    output: Vec<f32>,
    /// Started playing: from now on a short queue plays as silence (the
    /// track stays live) instead of making the node inactive.
    primed: bool,
    /// Has played a quantum (the queue was trimmed once).
    started: bool,
    /// The track is enabled (else it plays silence).
    enabled: Arc<AtomicBool>,
}

impl TapSource {
    fn take(&mut self, n: usize) -> usize {
        let mut q = self
            .queue
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.primed {
            if q.len() / 2 < TAP_PRIME {
                return 0;
            }
            self.primed = true;
        }
        // Keep the delay bounded (the producer ran ahead, or its clock is
        // faster).
        let queued = q.len() / 2;
        if queued > TAP_PRIME * 4 || (queued > TAP_PRIME && !self.started) {
            q.drain(..(queued - TAP_PRIME) * 2);
        }
        self.started = true;
        let frames = n.min(q.len() / 2);
        for (o, v) in self.input.iter_mut().zip(q.drain(..frames * 2)) {
            *o = v;
        }
        frames
    }
}

impl rustomium_webaudio::External for TapSource {
    fn render(&mut self, out: &mut Vec<[f32; rustomium_webaudio::QUANTUM]>) -> bool {
        const Q: usize = rustomium_webaudio::QUANTUM;
        self.output.resize(Q * 2, 0.0);
        let got = match self.resampler.take() {
            None => {
                self.input.resize(Q * 2, 0.0);
                let n = self.take(Q);
                self.output[..n * 2].copy_from_slice(&self.input[..n * 2]);
                n
            }
            Some(mut r) => {
                let need = r.input_needed(Q);
                self.input.resize(need * 2, 0.0);
                let n = self.take(need);
                r.push(&self.input[..n * 2]);
                let got = r.pull(&mut self.output);
                self.resampler = Some(r);
                got
            }
        };
        if !self.primed || Arc::strong_count(&self.queue) < 2 {
            // Not started yet, or the producing node is gone.
            return false;
        }
        if self.enabled.load(Ordering::Relaxed) {
            self.output[got * 2..].fill(0.0);
        } else {
            self.output.fill(0.0);
        }
        out.resize(2, [0.0; Q]);
        for (i, [l, r]) in self.output.as_chunks::<2>().0.iter().enumerate() {
            out[0][i] = *l;
            out[1][i] = *r;
        }
        true
    }
}

struct NodeEntry {
    obj: ObjRef,
    /// Kept alive (a started source that has not ended).
    rooted: bool,
}

struct CtxEntry {
    ctx: Context,
    offline: bool,
    /// A state change was asked for and not answered yet (the agent is
    /// busy meanwhile, so the virtual-time harness waits for it).
    pending: Arc<AtomicBool>,
    /// The embedder's output id (0: none).
    output: u64,
    obj: ObjRef,
    realm: RealmId,
    /// Kept alive (not closed; offline: not finished).
    rooted: bool,
    nodes: HashMap<u32, NodeEntry>,
    /// The AudioWorkletGlobalScope, once started.
    worklet: Option<Worklet>,
    /// Its output plays nothing (`sinkId` `{type: 'none'}`).
    muted: Arc<AtomicBool>,
    /// Its `MediaStreamAudioSourceNode`s fed by a stream destination:
    /// node → whether the track is enabled.
    taps: HashMap<u32, Arc<AtomicBool>>,
    /// It has played a stream destination's track (see [`streaming`]).
    streamed: bool,
    /// Its stream destinations' media-process sources: id → fed.
    pushed: Vec<(u64, Arc<AtomicBool>)>,
}

/// A context's worklet scope (stopped when the context goes away).
struct Worklet {
    bridge: Arc<crate::audioworklet::WorkletBridge>,
    /// This side of `audioWorklet.port`.
    port: u64,
    /// Processors to construct once the constructing task's script ends
    /// (see `n_worklet_start`).
    pending: HashMap<u32, crate::audioworklet::Control>,
}

impl Drop for Worklet {
    fn drop(&mut self) {
        self.bridge.close();
    }
}

/// The Web Audio state of one runtime.
#[derive(Default)]
pub struct WebAudio {
    contexts: HashMap<u64, CtxEntry>,
    waves: HashMap<u64, (ObjRef, Arc<WaveTables>)>,
}

impl WebAudio {
    /// Whether there are none.
    pub(crate) fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }
}

impl std::fmt::Debug for WebAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebAudio")
            .field("contexts", &self.contexts.len())
            .finish_non_exhaustive()
    }
}

/// Most real-time contexts a runtime may have open (each has a render
/// thread and an output ring).
pub const MAX_REALTIME_CONTEXTS: usize = 64;
/// Most samples (frames x channels) an offline context may render.
pub const MAX_OFFLINE_SAMPLES: usize = 1 << 28;

/// Context ids are unique in the process (events travel through inboxes).
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn id_of(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() && n >= 0.0 {
        n as u64
    } else {
        0
    })
}

fn index(vm: &mut Vm, v: &Value) -> JsResult<Option<usize>> {
    let n = vm.to_number(v)?;
    Ok((n.is_finite() && n >= 0.0).then_some(n as usize))
}

fn num(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

fn text(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// The elements of a `Float32Array` or `Float64Array` as `f64`.
fn floats(vm: &Vm, v: &Value) -> Option<Vec<f64>> {
    let Value::Object(o) = v else { return None };
    let ObjectKind::TypedArray(t) = &vm.obj_for_kind(*o).kind else {
        return None;
    };
    let (kind, buf, off, len) = (t.kind, t.buffer, t.offset, t.length);
    let ObjectKind::ArrayBuffer(b) = &vm.obj_for_kind(buf).kind else {
        return None;
    };
    let bytes = b.bytes.get()?;
    let size = kind.size();
    let n = len.unwrap_or(bytes.len().saturating_sub(off) / size);
    let slice = bytes.get(off..off + n * size)?;
    Some(match kind {
        TypedKind::Float32 => slice
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f64::from(f32::from_le_bytes(*c)))
            .collect(),
        TypedKind::Float64 => slice
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect(),
        _ => return None,
    })
}

pub(crate) fn f32s(vm: &Vm, v: &Value) -> Option<Vec<f32>> {
    let Value::Object(o) = v else { return None };
    if let ObjectKind::TypedArray(t) = &vm.obj_for_kind(*o).kind
        && t.kind == TypedKind::Float32
    {
        let (buf, off, len) = (t.buffer, t.offset, t.length);
        let ObjectKind::ArrayBuffer(b) = &vm.obj_for_kind(buf).kind else {
            return None;
        };
        let bytes = b.bytes.get()?;
        let n = len.unwrap_or(bytes.len().saturating_sub(off) / 4);
        let slice = bytes.get(off..off + n * 4)?;
        return Some(
            slice
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect(),
        );
    }
    floats(vm, v).map(|v| v.into_iter().map(|x| x as f32).collect())
}

/// The typed array's element count and kind.
fn typed_len(vm: &Vm, v: &Value) -> Option<(usize, TypedKind)> {
    let Value::Object(o) = v else { return None };
    let ObjectKind::TypedArray(t) = &vm.obj_for_kind(*o).kind else {
        return None;
    };
    let (kind, buf, off, len) = (t.kind, t.buffer, t.offset, t.length);
    let ObjectKind::ArrayBuffer(b) = &vm.obj_for_kind(buf).kind else {
        return None;
    };
    let total = b.bytes.get()?.len();
    Some((len.unwrap_or(total.saturating_sub(off) / kind.size()), kind))
}

/// Writes `data` into the typed array `v` (as many elements as fit).
pub(crate) fn write_typed(vm: &mut Vm, v: &Value, f: &dyn Fn(usize) -> Option<Vec<u8>>) {
    let Value::Object(o) = v else { return };
    let ObjectKind::TypedArray(t) = &vm.obj_for_kind(*o).kind else {
        return;
    };
    let (kind, buf, off, len) = (t.kind, t.buffer, t.offset, t.length);
    let ObjectKind::ArrayBuffer(b) = &mut vm.obj_mut(buf).kind else {
        return;
    };
    let Some(bytes) = b.bytes.get_mut() else {
        return;
    };
    let size = kind.size();
    let n = len.unwrap_or(bytes.len().saturating_sub(off) / size);
    let Some(data) = f(n) else { return };
    let end = (off + data.len()).min(bytes.len()).min(off + n * size);
    if end > off {
        bytes[off..end].copy_from_slice(&data[..end - off]);
    }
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

pub(crate) fn f32_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// A JS array of values.
fn js_array(vm: &mut Vm, items: Vec<Value>) -> JsResult<Value> {
    Ok(Value::Object(vm.new_array(items)))
}

/// The elements of a JS array (up to `max`).
pub(crate) fn js_list(vm: &mut Vm, v: &Value, max: u32) -> JsResult<Vec<Value>> {
    let Value::Object(list) = v else {
        return Ok(Vec::new());
    };
    let recv = Value::Object(*list);
    let len = vm.get(*list, &PropertyKey::from_static("length"), &recv)?;
    let len = vm.to_number(&len)?;
    let len = if len.is_finite() && len > 0.0 {
        (len as u32).min(max)
    } else {
        0
    };
    let mut out = Vec::with_capacity(len as usize);
    for i in 0..len {
        out.push(vm.get(*list, &PropertyKey::from(i), &recv)?);
    }
    Ok(out)
}

/// Planar channels from a JS array of `Float32Array`s.
fn channels(vm: &mut Vm, v: &Value) -> JsResult<Option<Vec<Vec<f32>>>> {
    if matches!(v, Value::Null | Value::Undefined) {
        return Ok(None);
    }
    let list = js_list(vm, v, rustomium_webaudio::MAX_CHANNELS as u32)?;
    Ok(Some(
        list.iter()
            .map(|c| f32s(vm, c).unwrap_or_default())
            .collect(),
    ))
}

fn error_name(e: Error) -> &'static str {
    match e {
        Error::IndexSize => "IndexSizeError",
        Error::InvalidAccess => "InvalidAccessError",
        Error::InvalidState => "InvalidStateError",
        Error::NotSupported => "NotSupportedError",
        Error::Range => "RangeError",
    }
}

fn result(r: Result<(), Error>) -> Value {
    match r {
        Ok(()) => Value::str(""),
        Err(e) => Value::str(error_name(e)),
    }
}

fn param_infos(vm: &mut Vm, infos: &[ParamInfo], out: &mut Vec<Value>) {
    let _ = vm;
    for p in infos {
        out.push(Value::Number(f64::from(p.id.0)));
        out.push(Value::Number(f64::from(p.default)));
        out.push(Value::Number(f64::from(p.min)));
        out.push(Value::Number(f64::from(p.max)));
        out.push(Value::Bool(p.rate == Rate::K));
    }
}

/// Runs `f` with context `id`.
fn with_ctx<R>(vm: &Vm, id: u64, f: impl FnOnce(&mut CtxEntry) -> R) -> Option<R> {
    let env = env(vm);
    let mut wa = env.webaudio.borrow_mut();
    wa.contexts.get_mut(&id).map(f)
}

/// The sink of events for context `id`: they go to this runtime's inbox.
fn event_sink(vm: &Vm, id: u64, pending: Arc<AtomicBool>) -> EventSink {
    let agent = crate::workers::agent(vm);
    let inbox = agent.as_ref().map(|a| a.inbox.clone());
    let cluster = agent.as_ref().map(|a| a.cluster());
    Arc::new(move |event: Event| {
        let done = match event {
            Event::Complete(_) | Event::Suspended { .. } => true,
            Event::State(_) => pending.swap(false, Ordering::AcqRel),
            _ => false,
        };
        if done && let Some(c) = &cluster {
            c.remove_busy();
        }
        if let Some(inbox) = &inbox {
            inbox.push(crate::workers::agent::AgentMessage::WebAudio {
                context: id,
                event: AudioEvent::Engine(event),
            });
        }
    })
}

fn add_busy(vm: &Vm) {
    if let Some(a) = crate::workers::agent(vm) {
        a.cluster().add_busy();
    }
}

/// An `AudioContext`'s output: the PCM ring to the audio service.
struct RingSink {
    writer: PcmRingWriter,
    latency: f64,
    /// `sinkId` is `{type: 'none'}`: the context renders, nothing plays.
    muted: Arc<AtomicBool>,
    /// What the ring's gain says now.
    gain_muted: bool,
}

impl Sink for RingSink {
    fn write(&mut self, interleaved: &[f32], channels: usize, cancel: &AtomicBool) {
        let muted = self.muted.load(Ordering::Relaxed);
        if muted != self.gain_muted {
            self.gain_muted = muted;
            self.writer.set_gain(if muted { 0.0 } else { 1.0 });
        }
        let frames = interleaved.len() / channels.max(1);
        let mut done = 0;
        while done < frames {
            done += self.writer.write(&interleaved[done * channels..]);
            if done < frames {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
    fn set_running(&mut self, running: bool) {
        if !running {
            self.writer.discard_queued();
        }
        self.writer.set_hold(!running);
    }
    fn close(&mut self) {
        self.writer.discard_queued();
        self.writer.end_of_stream();
    }
    fn latency(&self) -> f64 {
        self.latency
    }
}

// ------------------------------------------------------------------ natives

/// `N.ctx(obj, offline, sampleRate, channels, length)`: a new context;
/// returns `[id, destination, ...listener params]` (5 values per param:
/// id, default, min, max, k-rate).
fn n_ctx(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(obj) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    let offline = c.arg(1).to_boolean();
    let rate = num(vm, &c.arg(2))? as f32;
    let channels = index(vm, &c.arg(3))?.unwrap_or(2);
    let length = index(vm, &c.arg(4))?.unwrap_or(1);
    {
        let env = env(vm);
        let wa = env.webaudio.borrow();
        let open = wa
            .contexts
            .values()
            .filter(|e| e.rooted && !e.offline)
            .count();
        if (!offline && open >= MAX_REALTIME_CONTEXTS)
            || (offline && length.saturating_mul(channels.max(1)) > MAX_OFFLINE_SAMPLES)
        {
            return Ok(Value::Null);
        }
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let pending = Arc::new(AtomicBool::new(false));
    let sink = event_sink(vm, id, pending.clone());
    let ctx = if offline {
        Context::offline(rate, channels, length, sink)
    } else {
        Context::realtime(rate, channels, sink)
    };
    let mut output = 0;
    let muted = Arc::new(AtomicBool::new(false));
    if !offline && let Some(host) = crate::view::host_of(vm) {
        let handle = ctx.output();
        let muted = muted.clone();
        let done: OutputDone = Box::new(move |writer, latency| {
            handle.set_sink(Box::new(RingSink {
                writer,
                latency,
                muted,
                gain_muted: false,
            }));
        });
        output = host.webaudio_output(ctx.sample_rate() as u32, ctx.channels() as u32, done);
    }
    let mut out = vec![
        Value::Number(id as f64),
        Value::Number(f64::from(ctx.destination().0)),
    ];
    let listener = ctx.listener_params();
    param_infos(vm, &listener, &mut out);
    let realm = vm.realm;
    env(vm).webaudio.borrow_mut().contexts.insert(
        id,
        CtxEntry {
            ctx,
            offline,
            pending,
            output,
            obj,
            realm,
            rooted: true,
            nodes: HashMap::new(),
            worklet: None,
            muted,
            taps: HashMap::new(),
            streamed: false,
            pushed: Vec::new(),
        },
    );
    js_array(vm, out)
}

fn osc_type(s: &str) -> OscType {
    match s {
        "square" => OscType::Square,
        "sawtooth" => OscType::Sawtooth,
        "triangle" => OscType::Triangle,
        "custom" => OscType::Custom,
        _ => OscType::Sine,
    }
}

fn biquad_type(s: &str) -> BiquadType {
    match s {
        "highpass" => BiquadType::Highpass,
        "bandpass" => BiquadType::Bandpass,
        "lowshelf" => BiquadType::Lowshelf,
        "highshelf" => BiquadType::Highshelf,
        "peaking" => BiquadType::Peaking,
        "notch" => BiquadType::Notch,
        "allpass" => BiquadType::Allpass,
        _ => BiquadType::Lowpass,
    }
}

fn wave(vm: &Vm, id: u64) -> Option<Arc<WaveTables>> {
    env(vm)
        .webaudio
        .borrow()
        .waves
        .get(&id)
        .map(|w| w.1.clone())
}

/// `N.node(ctx, obj, kind, a, b)`: a new node; returns `[id, ...params]`.
fn n_node(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let Value::Object(obj) = c.arg(1) else {
        return Ok(Value::Undefined);
    };
    let kind = text(vm, &c.arg(2))?;
    let (a, b) = (c.arg(3), c.arg(4));
    let kind = match kind.as_str() {
        "gain" => NodeKind::Gain,
        "delay" => NodeKind::Delay {
            max_delay: num(vm, &a)?.clamp(1e-6, 180.0),
        },
        "oscillator" => {
            let t = text(vm, &a)?;
            let w = id_of(vm, &b)?;
            NodeKind::Oscillator {
                kind: osc_type(&t),
                wave: wave(vm, w),
            }
        }
        "buffer" => NodeKind::BufferSource,
        "constant" => NodeKind::ConstantSource,
        "biquad" => NodeKind::Biquad {
            kind: biquad_type(&text(vm, &a)?),
        },
        "stereo" => NodeKind::StereoPanner,
        "panner" => NodeKind::Panner,
        "compressor" => NodeKind::Compressor,
        "convolver" => NodeKind::Convolver,
        "analyser" => NodeKind::Analyser,
        "splitter" => NodeKind::Splitter {
            outputs: index(vm, &a)?.unwrap_or(6).clamp(1, 32),
        },
        "merger" => NodeKind::Merger {
            inputs: index(vm, &a)?.unwrap_or(6).clamp(1, 32),
        },
        "shaper" => NodeKind::WaveShaper,
        "external" => NodeKind::External,
        "streamdest" => NodeKind::StreamSink,
        "script" => {
            let size = index(vm, &a)?.unwrap_or(1024);
            let io = index(vm, &b)?.unwrap_or(202);
            NodeKind::ScriptProcessor {
                buffer_size: size,
                inputs: (io / 100).min(32),
                outputs: (io % 100).min(32),
            }
        }
        "iir" => NodeKind::Iir {
            feedforward: floats(vm, &a).unwrap_or_else(|| vec![1.0]),
            feedback: floats(vm, &b).unwrap_or_else(|| vec![1.0]),
        },
        _ => return Ok(Value::Undefined),
    };
    // A script processor lives as long as its context (its handler runs).
    let rooted = matches!(kind, NodeKind::ScriptProcessor { .. });
    let made = with_ctx(vm, ctx, |e| {
        let (id, params) = e.ctx.create(kind);
        e.nodes.insert(id.0, NodeEntry { obj, rooted });
        (id, params)
    });
    let Some((id, params)) = made else {
        return Ok(Value::Undefined);
    };
    let mut out = vec![Value::Number(f64::from(id.0))];
    param_infos(vm, &params, &mut out);
    js_array(vm, out)
}

fn node_arg(vm: &mut Vm, v: &Value) -> JsResult<NodeId> {
    Ok(NodeId(id_of(vm, v)? as u32))
}

fn param_arg(vm: &mut Vm, v: &Value) -> JsResult<ParamId> {
    Ok(ParamId(id_of(vm, v)? as u32))
}

fn opt_index(vm: &mut Vm, v: &Value) -> JsResult<Option<usize>> {
    let n = vm.to_number(v)?;
    Ok((n.is_finite() && n >= 0.0).then_some(n as usize))
}

/// `N.connect(ctx, src, output, dst, input)` → bool.
fn n_connect(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = index(vm, &c.arg(2))?.unwrap_or(0);
    let dst = node_arg(vm, &c.arg(3))?;
    let input = index(vm, &c.arg(4))?.unwrap_or(0);
    let ok = with_ctx(vm, ctx, |e| e.ctx.connect(src, out, dst, input).is_ok());
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.connectParam(ctx, src, output, param)` → bool.
fn n_connect_param(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = index(vm, &c.arg(2))?.unwrap_or(0);
    let param = param_arg(vm, &c.arg(3))?;
    let ok = with_ctx(vm, ctx, |e| e.ctx.connect_param(src, out, param).is_ok());
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.disconnect(ctx, src, output, dst, input)` (-1: any) → removed.
fn n_disconnect(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = opt_index(vm, &c.arg(2))?;
    let dst = opt_index(vm, &c.arg(3))?.map(|d| NodeId(d as u32));
    let input = opt_index(vm, &c.arg(4))?;
    let n = with_ctx(vm, ctx, |e| e.ctx.disconnect(src, out, dst, input)).unwrap_or(0);
    Ok(Value::Number(n as f64))
}

/// `N.disconnectParam(ctx, src, output, param)` → removed.
fn n_disconnect_param(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = opt_index(vm, &c.arg(2))?;
    let param = param_arg(vm, &c.arg(3))?;
    let n = with_ctx(vm, ctx, |e| e.ctx.disconnect_param(src, out, param)).unwrap_or(0);
    Ok(Value::Number(n as f64))
}

/// `N.connected(ctx, src, output, dst, input)` (-1: any) → bool.
fn n_connected(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = opt_index(vm, &c.arg(2))?;
    let dst = node_arg(vm, &c.arg(3))?;
    let input = opt_index(vm, &c.arg(4))?;
    let ok = with_ctx(vm, ctx, |e| e.ctx.is_connected(src, out, dst, input));
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.connectedParam(ctx, src, output, param)` → bool.
fn n_connected_param(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let src = node_arg(vm, &c.arg(1))?;
    let out = opt_index(vm, &c.arg(2))?;
    let param = param_arg(vm, &c.arg(3))?;
    let ok = with_ctx(vm, ctx, |e| e.ctx.is_connected_param(src, out, param));
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.channels(ctx, node, count, mode, interpretation)`.
fn n_channels(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let count = index(vm, &c.arg(2))?.unwrap_or(2).clamp(1, 32);
    let mode = match text(vm, &c.arg(3))?.as_str() {
        "clamped-max" => CountMode::ClampedMax,
        "explicit" => CountMode::Explicit,
        _ => CountMode::Max,
    };
    let interp = match text(vm, &c.arg(4))?.as_str() {
        "discrete" => Interpretation::Discrete,
        _ => Interpretation::Speakers,
    };
    with_ctx(vm, ctx, |e| {
        e.ctx
            .set_channel_config(node, ChannelConfig::new(count, mode, interp));
    });
    Ok(Value::Undefined)
}

/// `N.pget(ctx, param)` → value.
fn n_pget(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let p = param_arg(vm, &c.arg(1))?;
    let v = with_ctx(vm, ctx, |e| e.ctx.param_value(p)).unwrap_or(0.0);
    Ok(Value::Number(f64::from(v)))
}

/// `N.pset(ctx, param, value)` → '' or an error name.
fn n_pset(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let p = param_arg(vm, &c.arg(1))?;
    let v = num(vm, &c.arg(2))? as f32;
    let r = with_ctx(vm, ctx, |e| e.ctx.set_param_value(p, v)).unwrap_or(Ok(()));
    Ok(result(r))
}

/// `N.pinit(ctx, param, value)`: a constructor option.
fn n_pinit(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let p = param_arg(vm, &c.arg(1))?;
    let v = num(vm, &c.arg(2))? as f32;
    with_ctx(vm, ctx, |e| e.ctx.init_param(p, v));
    Ok(Value::Undefined)
}

/// `N.auto(ctx, param, op, a, b, c)` → '' or an error name.
fn n_auto(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let p = param_arg(vm, &c.arg(1))?;
    let op = text(vm, &c.arg(2))?;
    let a = c.arg(3);
    let b = num(vm, &c.arg(4))?;
    let x = num(vm, &c.arg(5))?;
    let auto = match op.as_str() {
        "set" => Automation::Set(num(vm, &a)? as f32, b),
        "linear" => Automation::Ramp(num(vm, &a)? as f32, b, false),
        "exp" => Automation::Ramp(num(vm, &a)? as f32, b, true),
        "target" => Automation::Target(num(vm, &a)? as f32, b, x),
        "curve" => Automation::Curve(Arc::from(f32s(vm, &a).unwrap_or_default()), b, x),
        "cancel" => Automation::Cancel(num(vm, &a)?),
        "hold" => Automation::CancelAndHold(num(vm, &a)?),
        _ => return Ok(Value::str("")),
    };
    let r = with_ctx(vm, ctx, |e| e.ctx.automate(p, auto)).unwrap_or(Ok(()));
    Ok(result(r))
}

/// `N.prate(ctx, param, rate)` → bool.
fn n_prate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let p = param_arg(vm, &c.arg(1))?;
    let rate = if text(vm, &c.arg(2))? == "k-rate" {
        Rate::K
    } else {
        Rate::A
    };
    let ok = with_ctx(vm, ctx, |e| e.ctx.set_param_rate(p, rate));
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.start(ctx, node, when, offset, duration)` (duration < 0: none).
fn n_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let when = num(vm, &c.arg(2))?;
    let offset = num(vm, &c.arg(3))?;
    let d = num(vm, &c.arg(4))?;
    let duration = (d >= 0.0).then_some(d);
    with_ctx(vm, ctx, |e| {
        e.ctx.start(node, when, offset, duration);
        if let Some(n) = e.nodes.get_mut(&node.0) {
            n.rooted = true;
        }
    });
    Ok(Value::Undefined)
}

/// `N.stop(ctx, node, when)`.
fn n_stop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let when = num(vm, &c.arg(2))?;
    with_ctx(vm, ctx, |e| e.ctx.stop(node, when));
    Ok(Value::Undefined)
}

/// `N.buffer(ctx, node, channels | null, sampleRate)`.
fn n_buffer(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let chans = channels(vm, &c.arg(2))?;
    let rate = num(vm, &c.arg(3))? as f32;
    let data = chans.map(|channels| {
        Arc::new(AudioData {
            channels,
            sample_rate: rate,
        })
    });
    with_ctx(vm, ctx, |e| e.ctx.set_buffer(node, data));
    Ok(Value::Undefined)
}

/// `N.loop(ctx, node, loop, loopStart, loopEnd)`.
fn n_loop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let looping = c.arg(2).to_boolean();
    let start = num(vm, &c.arg(3))?;
    let end = num(vm, &c.arg(4))?;
    with_ctx(vm, ctx, |e| e.ctx.set_loop(node, looping, start, end));
    Ok(Value::Undefined)
}

/// `N.capture(ctx, node, element)`: routes the media element's audio into
/// the node (`MediaElementAudioSourceNode`).
fn n_capture(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let Some((element, clean)) = crate::media::element_for_capture(vm, &c.arg(2)) else {
        return Ok(Value::Undefined);
    };
    let Some((handle, rate)) = with_ctx(vm, ctx, |e| (e.ctx.output(), e.ctx.sample_rate())) else {
        return Ok(Value::Undefined);
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Undefined);
    };
    let handle = Arc::new(handle);
    let sink: CaptureSink = Arc::new(move |reader| {
        handle.set_external(node, Some(Box::new(RingSource::new(reader, rate, !clean))));
    });
    host.webaudio_capture(element, sink);
    Ok(Value::Undefined)
}

/// `N.tap(fromCtx, fromNode, toCtx, toNode, enabled)`: the audio reaching
/// `MediaStreamAudioDestinationNode` `fromNode` feeds the source node
/// `toNode` (a `MediaStreamAudioSourceNode` playing its track).
fn n_tap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let from_ctx = id_of(vm, &c.arg(0))?;
    let from = node_arg(vm, &c.arg(1))?;
    let to_ctx = id_of(vm, &c.arg(2))?;
    let to = node_arg(vm, &c.arg(3))?;
    let Some(from_rate) = with_ctx(vm, from_ctx, |e| e.ctx.sample_rate()) else {
        return Ok(Value::Undefined);
    };
    let Some(to_rate) = with_ctx(vm, to_ctx, |e| e.ctx.sample_rate()) else {
        return Ok(Value::Undefined);
    };
    let queue = Arc::new(TapQueue {
        frames: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    let (from_rate, to_rate) = (from_rate as u32, to_rate as u32);
    let enabled = Arc::new(AtomicBool::new(c.arg(4).to_boolean()));
    let source = TapSource {
        queue: queue.clone(),
        resampler: (from_rate != to_rate).then(|| Resampler::new(from_rate, 2, to_rate, 2)),
        input: Vec::new(),
        output: Vec::new(),
        primed: false,
        started: false,
        enabled: enabled.clone(),
    };
    with_ctx(vm, to_ctx, |e| {
        e.ctx.set_external(to, Some(Box::new(source)));
        e.taps.insert(to.0, enabled);
        e.streamed = true;
    });
    with_ctx(vm, from_ctx, |e| {
        e.ctx.output().add_tap(from, Box::new(TapWriter(queue)));
    });
    Ok(Value::Undefined)
}

/// `N.untap(ctx, node)`: the source node's track stopped (silence from
/// now on; its producer drops the tap once it notices).
fn n_untap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    with_ctx(vm, ctx, |e| {
        e.ctx.set_external(node, None);
        e.taps.remove(&node.0);
    });
    Ok(Value::Undefined)
}

/// `N.tapEnabled(ctx, node, enabled)`: the source node's track was
/// enabled or disabled (a disabled track plays silence).
fn n_tap_enabled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let enabled = c.arg(2).to_boolean();
    with_ctx(vm, ctx, |e| {
        if let Some(f) = e.taps.get(&node.0) {
            f.store(enabled, Ordering::Relaxed);
        }
    });
    Ok(Value::Undefined)
}

/// `N.sinkMuted(ctx, muted)`: whether the context's output plays (its
/// `sinkId` is `{type: 'none'}`: the graph still renders, silently).
fn n_sink_muted(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let muted = c.arg(1).to_boolean();
    with_ctx(vm, ctx, |e| e.muted.store(muted, Ordering::Relaxed));
    Ok(Value::Undefined)
}

/// `N.scriptOutput(ctx, node, channels)`: a script processor's
/// `outputBuffer`.
fn n_script_output(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let chans = channels(vm, &c.arg(2))?.unwrap_or_default();
    with_ctx(vm, ctx, |e| e.ctx.script_output(node, chans));
    Ok(Value::Undefined)
}

/// `N.osc(ctx, node, type, wave)`.
fn n_osc(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let t = osc_type(&text(vm, &c.arg(2))?);
    let w = id_of(vm, &c.arg(3))?;
    let w = wave(vm, w);
    with_ctx(vm, ctx, |e| e.ctx.set_oscillator(node, t, w));
    Ok(Value::Undefined)
}

/// `N.wave(obj, real, imag, normalize)` → wave id.
fn n_wave(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(obj) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    let real = f32s(vm, &c.arg(1)).unwrap_or_default();
    let imag = f32s(vm, &c.arg(2)).unwrap_or_default();
    let normalize = c.arg(3).to_boolean();
    let tables = Arc::new(WaveTables::new(&real, &imag, normalize));
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    env(vm)
        .webaudio
        .borrow_mut()
        .waves
        .insert(id, (obj, tables));
    Ok(Value::Number(id as f64))
}

/// `N.biquad(ctx, node, type)`.
fn n_biquad(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let t = biquad_type(&text(vm, &c.arg(2))?);
    with_ctx(vm, ctx, |e| e.ctx.set_biquad_type(node, t));
    Ok(Value::Undefined)
}

/// `N.response(ctx, node, params | null, freqs, mag, phase)`.
fn n_response(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let params: Vec<ParamId> = match c.arg(2) {
        Value::Null | Value::Undefined => Vec::new(),
        v => {
            let list = js_list(vm, &v, 8)?;
            let mut out = Vec::new();
            for p in &list {
                out.push(param_arg(vm, p)?);
            }
            out
        }
    };
    let freqs = f32s(vm, &c.arg(3)).unwrap_or_default();
    let mut mag = vec![0f32; freqs.len()];
    let mut phase = vec![0f32; freqs.len()];
    with_ctx(vm, ctx, |e| {
        if params.is_empty() {
            e.ctx.iir_response(node, &freqs, &mut mag, &mut phase);
        } else {
            e.ctx
                .biquad_response(node, &params, &freqs, &mut mag, &mut phase);
        }
    });
    let (mb, pb) = (f32_bytes(&mag), f32_bytes(&phase));
    write_typed(vm, &c.arg(4), &|_| Some(mb.clone()));
    write_typed(vm, &c.arg(5), &|_| Some(pb.clone()));
    Ok(Value::Undefined)
}

/// `N.shaper(ctx, node, curve | null, oversample)`.
fn n_shaper(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let curve = f32s(vm, &c.arg(2)).map(Arc::<[f32]>::from);
    let over = match text(vm, &c.arg(3))?.as_str() {
        "2x" => Oversample::X2,
        "4x" => Oversample::X4,
        _ => Oversample::None,
    };
    with_ctx(vm, ctx, |e| e.ctx.set_wave_shaper(node, curve, over));
    Ok(Value::Undefined)
}

/// `N.convolver(ctx, node, channels | null, sampleRate, normalize)`.
fn n_convolver(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let chans = channels(vm, &c.arg(2))?;
    let rate = num(vm, &c.arg(3))? as f32;
    let normalize = c.arg(4).to_boolean();
    let response = chans.map(|channels| {
        Arc::new(Response::new(
            &AudioData {
                channels,
                sample_rate: rate,
            },
            normalize,
        ))
    });
    with_ctx(vm, ctx, |e| e.ctx.set_convolver(node, response));
    Ok(Value::Undefined)
}

/// `N.panner(ctx, node, distanceModel, ref, max, rolloff, inner, outer,
/// outerGain)`.
fn n_panner(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let model = match text(vm, &c.arg(2))?.as_str() {
        "linear" => DistanceModel::Linear,
        "exponential" => DistanceModel::Exponential,
        _ => DistanceModel::Inverse,
    };
    let s = PannerSettings {
        distance_model: model,
        ref_distance: num(vm, &c.arg(3))?,
        max_distance: num(vm, &c.arg(4))?,
        rolloff: num(vm, &c.arg(5))?,
        cone_inner: num(vm, &c.arg(6))?,
        cone_outer: num(vm, &c.arg(7))?,
        cone_outer_gain: num(vm, &c.arg(8))?,
    };
    with_ctx(vm, ctx, |e| e.ctx.set_panner(node, s));
    Ok(Value::Undefined)
}

/// `N.reduction(ctx, node)`.
fn n_reduction(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let r = with_ctx(vm, ctx, |e| e.ctx.compressor_reduction(node)).unwrap_or(0.0);
    Ok(Value::Number(f64::from(r)))
}

/// `N.analyser(ctx, node, fftSize, minDecibels, maxDecibels, smoothing)`.
fn n_analyser(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let fft = index(vm, &c.arg(2))?.unwrap_or(2048);
    let fft = if fft.is_power_of_two() {
        fft.clamp(32, 32_768)
    } else {
        2048
    };
    let min = num(vm, &c.arg(3))?;
    let max = num(vm, &c.arg(4))?;
    let smoothing = num(vm, &c.arg(5))?;
    with_ctx(vm, ctx, |e| {
        e.ctx.set_analyser(node, fft, min, max, smoothing)
    });
    Ok(Value::Undefined)
}

/// `N.analyserGet(ctx, node, which, array)`: `which` is `ff`, `bf`, `ft`
/// or `bt` (float/byte, frequency/time).
fn n_analyser_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let which = text(vm, &c.arg(2))?;
    let array = c.arg(3);
    let Some((len, _)) = typed_len(vm, &array) else {
        return Ok(Value::Undefined);
    };
    let len = len.min(rustomium_webaudio::nodes::analyser::MAX_FFT);
    let time = which.ends_with('t');
    let bytes = if which.starts_with('f') {
        let mut out = vec![0f32; len];
        with_ctx(vm, ctx, |e| e.ctx.analyser_float(node, time, &mut out));
        f32_bytes(&out)
    } else {
        let mut out = vec![0u8; len];
        with_ctx(vm, ctx, |e| e.ctx.analyser_byte(node, time, &mut out));
        out
    };
    write_typed(vm, &array, &|n| {
        let size = bytes.len() / len.max(1);
        Some(bytes[..bytes.len().min(n * size.max(1))].to_vec())
    });
    Ok(Value::Undefined)
}

/// `N.state(ctx, op)`: `resume`, `suspend` or `close`.
fn n_state(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let op = text(vm, &c.arg(1))?;
    let busy = with_ctx(vm, ctx, |e| {
        !e.offline
            && matches!(op.as_str(), "resume" | "suspend" | "close")
            && !e.pending.swap(true, Ordering::AcqRel)
    });
    if busy == Some(true) {
        add_busy(vm);
    }
    let output = with_ctx(vm, ctx, |e| match op.as_str() {
        "resume" => {
            e.ctx.resume();
            0
        }
        "suspend" => {
            e.ctx.suspend();
            0
        }
        "close" => {
            e.ctx.close();
            e.rooted = false;
            std::mem::take(&mut e.output)
        }
        _ => 0,
    });
    if let Some(id) = output.filter(|id| *id != 0)
        && let Some(host) = crate::view::host_of(vm)
    {
        host.webaudio_output_closed(id);
    }
    Ok(Value::Undefined)
}

/// Tells the embedder that these contexts' outputs are gone.
fn close_outputs(env: &crate::Env, gone: &[CtxEntry]) {
    let host = env.view.borrow().clone();
    if let Some(host) = host {
        for e in gone.iter().filter(|e| e.output != 0) {
            host.webaudio_output_closed(e.output);
        }
        for e in gone {
            end_pushed(&*host, &e.pushed);
        }
    }
}

/// Ends stream destinations' media-process sources.
fn end_pushed(host: &dyn crate::ViewHost, pushed: &[(u64, Arc<AtomicBool>)]) {
    for (source, alive) in pushed {
        alive.store(false, Ordering::Relaxed);
        host.media_send(rustomium_media::protocol::RendererToMedia::EndSource { source: *source });
    }
}

/// `N.pushSource(ctx, node)` → the id of a new media-process source fed
/// by stream destination `node` (RTP senders and media elements play it
/// as a capture source), or 0 (no media process, too many).
fn n_push_source(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_media::protocol::{MAX_PUSHED_SOURCES, RendererToMedia};
    let ctx = id_of(vm, &c.arg(0))?;
    let node = node_arg(vm, &c.arg(1))?;
    let Some(inbox) = crate::workers::agent(vm).map(|a| a.inbox.clone()) else {
        return Ok(Value::Number(0.0));
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Number(0.0));
    };
    let Some((rate, count)) = with_ctx(vm, ctx, |e| (e.ctx.sample_rate(), e.pushed.len())) else {
        return Ok(Value::Number(0.0));
    };
    if count >= MAX_PUSHED_SOURCES {
        return Ok(Value::Number(0.0));
    }
    let source = rustomium_media::capture::random_source_id();
    if !host.media_send(RendererToMedia::PushSource { source }) {
        return Ok(Value::Number(0.0));
    }
    let rate = rate as u32;
    let alive = Arc::new(AtomicBool::new(true));
    let tap = PushTap {
        inbox,
        context: ctx,
        source,
        resampler: (rate != 48_000).then(|| Resampler::new(rate, 1, 48_000, 1)),
        mono: Vec::new(),
        pending: Vec::new(),
        alive: alive.clone(),
    };
    with_ctx(vm, ctx, |e| {
        e.pushed.push((source, alive));
        e.ctx.output().add_tap(node, Box::new(tap));
    });
    Ok(Value::Number(source as f64))
}

/// `N.time(ctx)` → `currentTime`.
fn n_time(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let t = with_ctx(vm, ctx, |e| e.ctx.current_time()).unwrap_or(0.0);
    Ok(Value::Number(t))
}

/// `N.latency(ctx)` → output latency (seconds).
fn n_latency(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let t = with_ctx(vm, ctx, |e| e.ctx.output_latency()).unwrap_or(0.0);
    Ok(Value::Number(t))
}

/// `N.render(ctx)`: starts an offline context → bool.
fn n_render(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let ok = with_ctx(vm, ctx, |e| e.ctx.start_rendering().is_ok()) == Some(true);
    if ok {
        add_busy(vm);
    }
    Ok(Value::Bool(ok))
}

/// `N.suspendAt(ctx, frame)` → bool.
fn n_suspend_at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let frame = id_of(vm, &c.arg(1))?;
    let ok = with_ctx(vm, ctx, |e| e.ctx.suspend_at(frame).is_ok());
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.resumeOffline(ctx)` → bool.
fn n_resume_offline(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    add_busy(vm);
    let ok = with_ctx(vm, ctx, |e| e.ctx.resume_offline()) == Some(true);
    if !ok && let Some(a) = crate::workers::agent(vm) {
        a.cluster().remove_busy();
    }
    Ok(Value::Bool(ok))
}

/// `N.autoplay()`: may audio start without a new gesture?
fn n_autoplay(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let origin = crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_default();
    let ok = crate::view::host_of(vm).is_some_and(|h| h.autoplay_allowed(&origin));
    Ok(Value::Bool(ok))
}

/// `N.decode(ctx, arrayBuffer, request)` → whether a decoder runs (the
/// result arrives as a `decoded` event).
fn n_decode(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let bytes = match c.arg(1) {
        Value::Object(o) => match &vm.obj_for_kind(o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let request = id_of(vm, &c.arg(2))?;
    let Some(rate) = with_ctx(vm, ctx, |e| e.ctx.sample_rate()) else {
        return Ok(Value::Bool(false));
    };
    let Some(agent) = crate::workers::agent(vm) else {
        return Ok(Value::Bool(false));
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    let inbox = agent.inbox.clone();
    let cluster = agent.cluster();
    cluster.add_busy();
    let done: DecodeDone = Box::new(move |result| {
        let result = result.map(|d| rustomium_webaudio::resample::to_rate(&d, rate));
        inbox.push(crate::workers::agent::AgentMessage::WebAudio {
            context: ctx,
            event: AudioEvent::Decoded { request, result },
        });
        cluster.remove_busy();
    });
    if let Err(done) = host.webaudio_decode(bytes, done) {
        done(Err("decoding is not available here".into()));
    }
    Ok(Value::Bool(true))
}

/// `N.worklet(ctx)`: starts the context's AudioWorkletGlobalScope if it
/// is not running; returns the id of this side of `audioWorklet.port`
/// (-1: no worklet here).
fn n_worklet(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let Some((port, offline, rate, clock)) = with_ctx(vm, ctx, |e| {
        (
            e.worklet.as_ref().map(|w| w.port),
            e.offline,
            e.ctx.sample_rate(),
            e.ctx.clock(),
        )
    }) else {
        return Ok(Value::Number(-1.0));
    };
    if let Some(p) = port {
        return Ok(Value::Number(p as f64));
    }
    let spec = crate::audioworklet::WorkletSpec {
        context: ctx,
        sample_rate: rate,
        offline,
        clock,
    };
    let Some(bridge) = crate::workers::spawn_audio_worklet(vm, &spec) else {
        return Ok(Value::Number(-1.0));
    };
    let Some((mine, theirs)) = crate::workers::port_pair(vm) else {
        bridge.close();
        return Ok(Value::Number(-1.0));
    };
    bridge.push(crate::audioworklet::Control::Init {
        port: crate::workers::SerializedMessage {
            value: crate::workers::SerializedValue::Undefined,
            ports: vec![theirs],
        },
    });
    with_ctx(vm, ctx, |e| {
        e.worklet = Some(Worklet {
            bridge,
            port: mine.0,
            pending: HashMap::new(),
        });
    });
    Ok(Value::Number(mine.0 as f64))
}

/// `N.addModule(ctx, url, credentials, request)` → whether the scope got
/// it (the result arrives as a `module` event).
fn n_add_module(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let mut url = text(vm, &c.arg(1))?;
    let credentials = text(vm, &c.arg(2))?;
    let request = id_of(vm, &c.arg(3))?;
    let mut csp = None;
    let blocked = crate::csp::imported_script(vm, &mut url, &mut csp);
    let ok = with_ctx(vm, ctx, |e| {
        e.worklet.as_ref().is_some_and(|w| {
            if blocked {
                let why = format!("{url} was blocked by the Content Security Policy");
                let error = Some(("AbortError".to_owned(), why));
                crate::audioworklet::module_loaded(&w.bridge, request, error);
                return true;
            }
            w.bridge.push(crate::audioworklet::Control::AddModule {
                request,
                url,
                credentials,
                csp,
            })
        })
    });
    Ok(Value::Bool(ok == Some(true)))
}

/// `N.workletNode(ctx, obj, name, inputs, outputs, outputChannelCount |
/// null, descriptors, record)`: a new `AudioWorkletNode` (descriptors:
/// `[default, min, max, kRate]` arrays; `record`: the serialized options).
/// Returns `[id, port, ...params]` (5 values per param) or `undefined`.
fn n_worklet_node(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_webaudio::{OutputChannels, WorkletHandle, WorkletParam};
    let ctx = id_of(vm, &c.arg(0))?;
    let Value::Object(obj) = c.arg(1) else {
        return Ok(Value::Undefined);
    };
    let name = text(vm, &c.arg(2))?;
    let inputs = index(vm, &c.arg(3))?.unwrap_or(1).min(MAX_WORKLET_IO);
    let outputs = index(vm, &c.arg(4))?.unwrap_or(1).min(MAX_WORKLET_IO);
    let channels = match c.arg(5) {
        Value::Null | Value::Undefined => {
            if inputs == 1 && outputs == 1 {
                OutputChannels::FollowInput
            } else {
                OutputChannels::Mono
            }
        }
        v => {
            let list = js_list(vm, &v, MAX_WORKLET_IO as u32)?;
            let mut out = Vec::with_capacity(list.len());
            for x in &list {
                out.push(
                    index(vm, x)?
                        .unwrap_or(1)
                        .clamp(1, rustomium_webaudio::MAX_CHANNELS),
                );
            }
            out.resize(outputs, 1);
            OutputChannels::Fixed(out)
        }
    };
    let mut params = Vec::new();
    for d in js_list(vm, &c.arg(6), 4096)? {
        let f = js_list(vm, &d, 4)?;
        let get = |i: usize| f.get(i).cloned().unwrap_or(Value::Undefined);
        params.push(WorkletParam {
            default: num(vm, &get(0))? as f32,
            min: num(vm, &get(1))? as f32,
            max: num(vm, &get(2))? as f32,
            rate: if get(3).to_boolean() {
                Rate::K
            } else {
                Rate::A
            },
        });
    }
    let Some(bridge) =
        with_ctx(vm, ctx, |e| e.worklet.as_ref().map(|w| w.bridge.clone())).flatten()
    else {
        return Ok(Value::Undefined);
    };
    let mut options = crate::workers::serialize_message(vm, &c.arg(7), &Value::Undefined)?;
    let Some((mine, theirs)) = crate::workers::port_pair(vm) else {
        return Ok(Value::Undefined);
    };
    options.ports.push(theirs);
    let kind = NodeKind::Worklet {
        inputs,
        outputs,
        channels,
        params,
        render: WorkletHandle(bridge.clone()),
    };
    let made = with_ctx(vm, ctx, |e| {
        let (id, params) = e.ctx.create(kind);
        e.nodes.insert(id.0, NodeEntry { obj, rooted: false });
        if let Some(w) = e.worklet.as_mut() {
            w.pending.insert(
                id.0,
                crate::audioworklet::Control::Create {
                    node: id.0,
                    name,
                    options,
                },
            );
        }
        (id, params)
    });
    let Some((id, params)) = made else {
        return Ok(Value::Undefined);
    };
    let mut out = vec![Value::Number(f64::from(id.0)), Value::Number(mine.0 as f64)];
    param_infos(vm, &params, &mut out);
    js_array(vm, out)
}

/// `N.workletStart(ctx, node)`: constructs the node's processor in the
/// scope. The page calls it in a microtask after the constructor, so that
/// the graph changes the constructing script makes with it (`connect()`,
/// a source's `start()`) are in place by its first `process()`, as when
/// a browser applies a task's graph changes together.
fn n_worklet_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ctx = id_of(vm, &c.arg(0))?;
    let node = id_of(vm, &c.arg(1))? as u32;
    with_ctx(vm, ctx, |e| {
        if let Some(w) = e.worklet.as_mut()
            && let Some(control) = w.pending.remove(&node)
        {
            w.bridge.push(control);
        }
    });
    Ok(Value::Undefined)
}

/// Most inputs or outputs of an `AudioWorkletNode`.
pub const MAX_WORKLET_IO: usize = 32;

const HOOK: &str = "webaudioDeliver";

/// `N.hook(fn)`: the realm's event handler (`fn(kind, ctx, ...)`).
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
    ("ctx", 5, n_ctx),
    ("node", 5, n_node),
    ("connect", 5, n_connect),
    ("connectParam", 4, n_connect_param),
    ("disconnect", 5, n_disconnect),
    ("disconnectParam", 4, n_disconnect_param),
    ("connected", 5, n_connected),
    ("connectedParam", 4, n_connected_param),
    ("channels", 5, n_channels),
    ("pget", 2, n_pget),
    ("pset", 3, n_pset),
    ("pinit", 3, n_pinit),
    ("auto", 6, n_auto),
    ("prate", 3, n_prate),
    ("start", 5, n_start),
    ("stop", 3, n_stop),
    ("buffer", 4, n_buffer),
    ("loop", 5, n_loop),
    ("osc", 4, n_osc),
    ("scriptOutput", 3, n_script_output),
    ("capture", 3, n_capture),
    ("tap", 5, n_tap),
    ("untap", 2, n_untap),
    ("tapEnabled", 3, n_tap_enabled),
    ("pushSource", 2, n_push_source),
    ("sinkMuted", 2, n_sink_muted),
    ("rtcShared", 1, crate::media::n_rtc_shared),
    ("wave", 4, n_wave),
    ("biquad", 3, n_biquad),
    ("response", 6, n_response),
    ("shaper", 4, n_shaper),
    ("convolver", 5, n_convolver),
    ("panner", 9, n_panner),
    ("reduction", 2, n_reduction),
    ("analyser", 6, n_analyser),
    ("analyserGet", 4, n_analyser_get),
    ("state", 2, n_state),
    ("time", 1, n_time),
    ("latency", 1, n_latency),
    ("render", 1, n_render),
    ("suspendAt", 2, n_suspend_at),
    ("resumeOffline", 1, n_resume_offline),
    ("autoplay", 0, n_autoplay),
    ("decode", 3, n_decode),
    ("worklet", 1, n_worklet),
    ("addModule", 4, n_add_module),
    ("workletNode", 8, n_worklet_node),
    ("workletStart", 2, n_worklet_start),
    ("hook", 1, n_hook),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`WEBAUDIO_PRELUDE`] in the current realm.
pub(crate) fn install_webaudio_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:webaudio", WEBAUDIO_PRELUDE, NATIVES);
}

fn planar(vm: &mut Vm, channels: &[Vec<f32>]) -> JsResult<Value> {
    let mut list = Vec::with_capacity(channels.len());
    for c in channels {
        let ab = array_buffer(vm, f32_bytes(c));
        vm.root(&ab);
        list.push(ab);
    }
    js_array(vm, list)
}

/// Turns an event of context `id` (from the inbox) into a task of the
/// context's realm.
pub(crate) fn deliver(vm: &mut Vm, id: u64, event: AudioEvent) {
    if let AudioEvent::SourceAudio { source, samples } = event {
        if let Some(host) = crate::view::host_of(vm) {
            host.media_send(rustomium_media::protocol::RendererToMedia::SourceAudio {
                source,
                samples,
            });
        }
        return;
    }
    let env = env(vm);
    let mut ended: Vec<(u64, Arc<AtomicBool>)> = Vec::new();
    // A closed context's worklet scope stops (dropped after the borrow:
    // its thread and worker slot are freed now, not when the context's
    // object is collected).
    let mut stopped_worklet: Option<Worklet> = None;
    let (realm, ctx_obj, node_obj) = {
        let mut wa = env.webaudio.borrow_mut();
        let Some(e) = wa.contexts.get_mut(&id) else {
            return;
        };
        let node_obj = match &event {
            AudioEvent::Engine(Event::Ended(n)) => match e.nodes.get_mut(&n.0) {
                Some(entry) => {
                    entry.rooted = false;
                    Some(entry.obj)
                }
                None => return,
            },
            AudioEvent::Engine(Event::AudioProcess { node, .. }) => match e.nodes.get(&node.0) {
                Some(entry) => Some(entry.obj),
                None => return,
            },
            AudioEvent::ProcessorError { node, .. } => match e.nodes.get(node) {
                Some(entry) => Some(entry.obj),
                None => return,
            },
            _ => None,
        };
        match &event {
            AudioEvent::Engine(Event::Complete(_)) => e.rooted = false,
            AudioEvent::Engine(Event::State(State::Closed)) => {
                e.rooted = false;
                stopped_worklet = e.worklet.take();
                ended = std::mem::take(&mut e.pushed);
            }
            _ => {}
        }
        (e.realm, e.obj, node_obj)
    };
    drop(stopped_worklet);
    if !ended.is_empty()
        && let Some(host) = crate::view::host_of(vm)
    {
        end_pushed(&*host, &ended);
    }
    let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) else {
        return;
    };
    let saved = vm.realm;
    vm.realm = realm;
    let ctx = Value::Object(ctx_obj);
    let args = match event {
        AudioEvent::Engine(Event::Ended(_)) => {
            vec![
                Value::str("ended"),
                ctx,
                node_obj.map_or(Value::Null, Value::Object),
            ]
        }
        AudioEvent::Engine(Event::State(s)) => vec![
            Value::str("state"),
            ctx,
            Value::str(match s {
                State::Running => "running",
                State::Suspended => "suspended",
                State::Closed => "closed",
            }),
        ],
        AudioEvent::Engine(Event::AudioProcess { input, time, .. }) => match planar(vm, &input) {
            Ok(list) => vec![
                Value::str("audioprocess"),
                ctx,
                node_obj.map_or(Value::Null, Value::Object),
                list,
                Value::Number(time),
            ],
            Err(_) => {
                vm.realm = saved;
                return;
            }
        },
        AudioEvent::Engine(Event::Suspended { frame }) => {
            vec![Value::str("suspended"), ctx, Value::Number(frame as f64)]
        }
        AudioEvent::Engine(Event::Complete(channels)) => match planar(vm, &channels) {
            Ok(list) => vec![Value::str("complete"), ctx, list],
            Err(_) => {
                vm.realm = saved;
                return;
            }
        },
        AudioEvent::Decoded { request, result } => match result {
            Ok(data) => match planar(vm, &data.channels) {
                Ok(list) => vec![
                    Value::str("decoded"),
                    ctx,
                    Value::Number(request as f64),
                    list,
                    Value::Number(f64::from(data.sample_rate)),
                    Value::Null,
                ],
                Err(_) => {
                    vm.realm = saved;
                    return;
                }
            },
            Err(message) => vec![
                Value::str("decoded"),
                ctx,
                Value::Number(request as f64),
                Value::Null,
                Value::Number(0.0),
                Value::str(&message),
            ],
        },
        AudioEvent::Registered { name, params } => {
            let mut list = Vec::with_capacity(params.len());
            for p in &params {
                let d = vec![
                    Value::str(&p.name),
                    Value::Number(f64::from(p.default)),
                    Value::Number(f64::from(p.min)),
                    Value::Number(f64::from(p.max)),
                    Value::Bool(p.k_rate),
                ];
                let a = Value::Object(vm.new_array(d));
                vm.root(&a);
                list.push(a);
            }
            let list = Value::Object(vm.new_array(list));
            vm.root(&list);
            vec![Value::str("registered"), ctx, Value::str(&name), list]
        }
        AudioEvent::ModuleLoaded { request, error } => {
            let (n, m) = error.map_or((Value::Null, Value::Null), |(n, m)| {
                (Value::str(&n), Value::str(&m))
            });
            vec![
                Value::str("module"),
                ctx,
                Value::Number(request as f64),
                n,
                m,
            ]
        }
        AudioEvent::ProcessorError { error, .. } => vec![
            Value::str("processorerror"),
            ctx,
            node_obj.map_or(Value::Null, Value::Object),
            Value::str(&error.message),
            Value::str(&error.filename),
            Value::Number(f64::from(error.lineno)),
            Value::Number(f64::from(error.colno)),
        ],
        // Handled above.
        AudioEvent::SourceAudio { .. } => {
            vm.realm = saved;
            return;
        }
    };
    crate::workers::queue_task(vm, hook, args);
    vm.realm = saved;
}

/// Keeps running contexts and playing sources alive.
pub(crate) fn trace_roots(env: &crate::Env, marker: &mut oxide_js::vm::GcMarker<'_>) {
    let Ok(wa) = env.webaudio.try_borrow() else {
        return;
    };
    for e in wa.contexts.values() {
        if e.rooted {
            marker.mark(&Value::Object(e.obj));
        }
        for n in e.nodes.values() {
            if n.rooted {
                marker.mark(&Value::Object(n.obj));
            }
        }
    }
}

/// Releases the engine nodes (and contexts) whose script objects were
/// collected.
pub(crate) fn after_collection(env: &crate::Env, is_live: &dyn Fn(ObjRef) -> bool) {
    let Ok(mut wa) = env.webaudio.try_borrow_mut() else {
        return;
    };
    let dead: Vec<u64> = wa
        .contexts
        .iter()
        .filter(|(_, e)| !is_live(e.obj))
        .map(|(id, _)| *id)
        .collect();
    let gone: Vec<CtxEntry> = dead
        .iter()
        .filter_map(|id| wa.contexts.remove(id))
        .collect();
    wa.contexts.retain(|_, e| {
        let ctx = &e.ctx;
        e.nodes.retain(|id, n| {
            let live = is_live(n.obj);
            if !live {
                ctx.release(NodeId(*id));
            }
            live
        });
        true
    });
    wa.waves.retain(|_, w| is_live(w.0));
    drop(wa);
    close_outputs(env, &gone);
}

/// Whether an open real-time context has played audio from another
/// graph through a stream (a `MediaStreamAudioSourceNode` playing a
/// `MediaStreamAudioDestinationNode`'s track): pages watch such audio on
/// the wall clock (an analyser polled by timers), so embedders on virtual
/// time keep their clock to real time meanwhile.
pub fn streaming(env: &crate::Env) -> bool {
    env.webaudio
        .try_borrow()
        .is_ok_and(|wa| wa.contexts.values().any(|e| e.rooted && e.streamed))
}

/// Closes the contexts of a discarded window realm.
pub(crate) fn discard_realm(env: &crate::Env, realm: RealmId) {
    let gone: Vec<CtxEntry> = {
        let Ok(mut wa) = env.webaudio.try_borrow_mut() else {
            return;
        };
        let ids: Vec<u64> = wa
            .contexts
            .iter()
            .filter(|(_, e)| e.realm == realm)
            .map(|(id, _)| *id)
            .collect();
        ids.iter().filter_map(|id| wa.contexts.remove(id)).collect()
    };
    close_outputs(env, &gone);
    drop(gone);
}

/// The number of live contexts of this runtime (tests).
pub fn contexts(env: &crate::Env) -> usize {
    env.webaudio.borrow().contexts.len()
}
