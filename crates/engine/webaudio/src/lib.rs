//! The Web Audio rendering engine (docs/design-media.md §8, milestone M5):
//! the audio graph, AudioParam automation and the standard nodes, written
//! from the Web Audio API 1.1 specification.
//!
//! A [`Context`] owns a graph behind a mutex. The control thread (the
//! page's JavaScript, through `rustomium-bindings`) changes it directly;
//! a render thread takes the lock for one render quantum (128 frames) at
//! a time, so changes apply between quanta. Two kinds:
//!
//! - **real time** (`AudioContext`): its thread renders while the context
//!   runs and hands each quantum to a [`Sink`] (the renderer's PCM ring to
//!   the browser's audio service, whose free space paces rendering);
//!   without a sink it paces itself by the wall clock and plays nothing.
//! - **offline** (`OfflineAudioContext`): [`Context::start_rendering`]
//!   renders the whole length on a thread as fast as it can, stopping at
//!   the frames given to [`Context::suspend_at`], and delivers the result
//!   as [`Event::Complete`].
//!
//! Rendering is deterministic: the same graph renders the same samples
//! (fingerprinting scripts compare `OfflineAudioContext` output).
//!
//! The engine never panics on page-controlled values: the bindings check
//! the spec's argument rules (and throw), and everything here clamps.

#![forbid(unsafe_code)]

pub mod fft;
mod graph;
mod mix;
pub mod nodes;
pub mod param;
pub mod periodic;
pub mod resample;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use graph::{LISTENER_BASE, NodeId, ParamId};
pub use mix::{ChannelConfig, CountMode, Interpretation};
pub use nodes::convolver::Response;
pub use nodes::{
    BiquadType, DistanceModel, External, NodeKind, OscType, OutputChannels, Oversample,
    PannerSettings, Tap, WorkletHandle, WorkletIo, WorkletOutcome, WorkletParam, WorkletRender,
};
pub use param::{ParamError, Rate};
pub use periodic::WaveTables;

use graph::Graph;

/// Frames per render quantum.
pub const QUANTUM: usize = 128;

/// Lowest sample rate a context may have.
pub const MIN_SAMPLE_RATE: f32 = 3_000.0;
/// Highest sample rate a context may have.
pub const MAX_SAMPLE_RATE: f32 = 768_000.0;
/// Most channels of a buffer or a node.
pub const MAX_CHANNELS: usize = 32;

/// Decoded or generated audio: planar channels at a sample rate (an
/// `AudioBuffer`'s contents).
#[derive(Debug, Clone, Default)]
pub struct AudioData {
    /// The channels (all the same length).
    pub channels: Vec<Vec<f32>>,
    /// Frames per second.
    pub sample_rate: f32,
}

impl AudioData {
    /// Frames per channel.
    pub fn length(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }
}

/// A context's state (`AudioContextState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `suspended`.
    Suspended,
    /// `running`.
    Running,
    /// `closed`.
    Closed,
}

/// Something the control thread must hear about (delivered on the render
/// thread through the context's [`EventSink`]).
#[derive(Debug, Clone)]
pub enum Event {
    /// A source node ended (`ended` event).
    Ended(NodeId),
    /// A real-time context started or stopped rendering.
    State(State),
    /// An offline context stopped at a `suspend()` frame.
    Suspended {
        /// The frame.
        frame: u64,
    },
    /// An offline context finished: its rendered channels.
    Complete(Vec<Vec<f32>>),
    /// A `ScriptProcessorNode` collected a buffer of input: the page's
    /// `audioprocess` handler runs and answers with
    /// [`Context::script_output`].
    AudioProcess {
        /// The node.
        node: NodeId,
        /// The input (one buffer per input channel).
        input: Vec<Vec<f32>>,
        /// When the answer will be heard (`playbackTime`).
        time: f64,
    },
}

/// Receives a context's events (on its render thread).
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Where a real-time context's output goes.
pub trait Sink: Send {
    /// Takes one render quantum (`channels` interleaved channels). May
    /// block while the output is full (that paces rendering); must return
    /// soon once `cancel` is set.
    fn write(&mut self, interleaved: &[f32], channels: usize, cancel: &AtomicBool);
    /// The context started (`true`) or stopped (`false`) rendering.
    fn set_running(&mut self, _running: bool) {}
    /// The context closed.
    fn close(&mut self) {}
    /// Seconds between rendering a frame and hearing it.
    fn latency(&self) -> f64 {
        0.0
    }
}

/// A rejected call (the bindings throw the matching exception).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// `IndexSizeError`: no such input or output.
    IndexSize,
    /// `InvalidAccessError`: not connected / wrong node.
    InvalidAccess,
    /// `InvalidStateError`: the operation is not allowed now.
    InvalidState,
    /// `NotSupportedError`.
    NotSupported,
    /// `RangeError`.
    Range,
}

impl From<ParamError> for Error {
    fn from(e: ParamError) -> Error {
        match e {
            ParamError::Overlap => Error::NotSupported,
            ParamError::Range => Error::Range,
        }
    }
}

/// An AudioParam's fixed attributes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamInfo {
    /// The param.
    pub id: ParamId,
    /// `defaultValue`.
    pub default: f32,
    /// `minValue`.
    pub min: f32,
    /// `maxValue`.
    pub max: f32,
    /// `automationRate`.
    pub rate: Rate,
}

/// An automation method call.
#[derive(Debug, Clone)]
pub enum Automation {
    /// `setValueAtTime(value, time)`.
    Set(f32, f64),
    /// `linearRampToValueAtTime` / `exponentialRampToValueAtTime`
    /// (`true`).
    Ramp(f32, f64, bool),
    /// `setTargetAtTime(target, time, timeConstant)`.
    Target(f32, f64, f64),
    /// `setValueCurveAtTime(values, time, duration)`.
    Curve(Arc<[f32]>, f64, f64),
    /// `cancelScheduledValues(time)`.
    Cancel(f64),
    /// `cancelAndHoldAtTime(time)`.
    CancelAndHold(f64),
}

/// What the render thread is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    Run,
    Suspend,
    Close,
}

struct Locked {
    graph: Graph,
    want: Want,
    /// `resume`/`suspend`/`close` calls so far: each is answered by an
    /// [`Event::State`] (calls the thread sees together share one).
    requests: u64,
    /// Offline: frames to stop at.
    suspends: Vec<u64>,
    /// Offline: stopped at a suspend frame.
    paused: bool,
}

struct Shared {
    state: Mutex<Locked>,
    wake: Condvar,
    sink: Mutex<Option<Box<dyn Sink>>>,
    cancel: AtomicBool,
    frames: AtomicU64,
    latency_ns: AtomicU64,
    sample_rate: f32,
    channels: usize,
    events: EventSink,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Locked> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sets a real-time context's [`Sink`] once it exists (see
/// [`Context::output`]).
pub struct OutputHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for OutputHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputHandle").finish_non_exhaustive()
    }
}

impl OutputHandle {
    /// Feeds an [`NodeKind::External`] node, from any thread.
    pub fn set_external(&self, node: NodeId, source: Option<Box<dyn External>>) {
        let mut g = self.shared.lock();
        if let Some(p) = g.graph.proc::<nodes::basic::ExternalSource>(node) {
            p.source = source;
        }
    }

    /// Adds a [`Tap`] to a [`NodeKind::StreamSink`] node, from any thread
    /// (dropped at once when `node` is not one).
    pub fn add_tap(&self, node: NodeId, tap: Box<dyn Tap>) {
        let mut g = self.shared.lock();
        if let Some(p) = g.graph.proc::<nodes::basic::StreamSink>(node) {
            p.taps.push(tap);
        }
    }

    /// Gives the context its output (replacing any earlier one).
    pub fn set_sink(&self, mut sink: Box<dyn Sink>) {
        self.shared
            .latency_ns
            .store((sink.latency() * 1e9) as u64, Ordering::Relaxed);
        let running = self.shared.lock().want == Want::Run;
        sink.set_running(running);
        *self
            .shared
            .sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }
}

/// Reads a context's rendered frame count from any thread (see
/// [`Context::clock`]).
#[derive(Clone)]
pub struct FrameClock {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for FrameClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameClock")
            .field("frames", &self.frames())
            .finish()
    }
}

impl FrameClock {
    /// Frames rendered (the frame of the next render quantum).
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Acquire)
    }
}

/// An `AudioContext` or `OfflineAudioContext`'s engine.
pub struct Context {
    shared: Arc<Shared>,
    offline: Option<usize>,
    started: bool,
    destination: NodeId,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("sample_rate", &self.shared.sample_rate)
            .field("offline", &self.offline)
            .finish_non_exhaustive()
    }
}

impl Context {
    fn new(
        sample_rate: f32,
        channels: usize,
        events: EventSink,
        offline: Option<usize>,
    ) -> Context {
        let sample_rate = sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE);
        let channels = channels.clamp(1, MAX_CHANNELS);
        let mut graph = Graph::new(sample_rate);
        let (destination, _) = graph.add_node(
            Box::new(nodes::basic::Destination),
            1,
            1,
            ChannelConfig::new(channels, CountMode::Explicit, Interpretation::Speakers),
            Vec::new(),
        );
        graph.destination = destination;
        Context {
            shared: Arc::new(Shared {
                state: Mutex::new(Locked {
                    graph,
                    want: Want::Suspend,
                    requests: 0,
                    suspends: Vec::new(),
                    paused: false,
                }),
                wake: Condvar::new(),
                sink: Mutex::new(None),
                cancel: AtomicBool::new(false),
                frames: AtomicU64::new(0),
                latency_ns: AtomicU64::new(0),
                sample_rate,
                channels,
                events,
            }),
            offline,
            started: false,
            destination,
        }
    }

    /// A real-time context (suspended until [`Context::resume`]) with
    /// `channels` output channels; its render thread starts now.
    pub fn realtime(sample_rate: f32, channels: usize, events: EventSink) -> Context {
        let mut ctx = Context::new(sample_rate, channels, events, None);
        let shared = ctx.shared.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-webaudio".into())
            .spawn(move || realtime_thread(&shared));
        ctx.started = true;
        ctx
    }

    /// An offline context rendering `length` frames of `channels`.
    pub fn offline(sample_rate: f32, channels: usize, length: usize, events: EventSink) -> Context {
        Context::new(sample_rate, channels, events, Some(length.max(1)))
    }

    /// The sample rate.
    pub fn sample_rate(&self) -> f32 {
        self.shared.sample_rate
    }

    /// The destination's channel count limit (`maxChannelCount`).
    pub fn channels(&self) -> usize {
        self.shared.channels
    }

    /// The destination node.
    pub fn destination(&self) -> NodeId {
        self.destination
    }

    /// Frames rendered (`currentTime × sampleRate`).
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Acquire)
    }

    /// A handle reading [`Context::frames`] from other threads.
    pub fn clock(&self) -> FrameClock {
        FrameClock {
            shared: self.shared.clone(),
        }
    }

    /// `currentTime`.
    pub fn current_time(&self) -> f64 {
        self.frames() as f64 / f64::from(self.shared.sample_rate)
    }

    /// The output latency the sink reported (seconds).
    pub fn output_latency(&self) -> f64 {
        self.shared.latency_ns.load(Ordering::Relaxed) as f64 / 1e9
    }

    /// Gives a real-time context its output.
    pub fn set_sink(&self, sink: Box<dyn Sink>) {
        self.output().set_sink(sink);
    }

    /// A handle that sets the output later, from any thread.
    pub fn output(&self) -> OutputHandle {
        OutputHandle {
            shared: self.shared.clone(),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Graph) -> R) -> R {
        let mut g = self.shared.lock();
        f(&mut g.graph)
    }

    /// The time automation calls are relative to (the next quantum).
    fn now(g: &Graph) -> f64 {
        g.frame as f64 / f64::from(g.sample_rate)
    }

    // ---------------------------------------------------------------- state

    /// Starts (or continues) rendering a real-time context.
    pub fn resume(&self) {
        let mut g = self.shared.lock();
        g.requests += 1;
        if g.want != Want::Close {
            g.want = Want::Run;
        }
        self.shared.wake.notify_all();
    }

    /// Stops rendering a real-time context.
    pub fn suspend(&self) {
        let mut g = self.shared.lock();
        g.requests += 1;
        if g.want != Want::Close {
            g.want = Want::Suspend;
        }
        self.shared.wake.notify_all();
    }

    /// Ends a real-time context for good (its thread exits).
    pub fn close(&self) {
        let mut g = self.shared.lock();
        g.requests += 1;
        g.want = Want::Close;
        self.shared.cancel.store(true, Ordering::Release);
        self.shared.wake.notify_all();
    }

    /// Offline: stops at `frame` (a multiple of the quantum). Refused for
    /// a frame already rendered or scheduled.
    pub fn suspend_at(&self, frame: u64) -> Result<(), Error> {
        let mut g = self.shared.lock();
        let Some(len) = self.offline else {
            return Err(Error::InvalidState);
        };
        if frame >= len as u64
            || (self.started && frame < g.graph.frame)
            || g.suspends.contains(&frame)
        {
            return Err(Error::InvalidState);
        }
        if self.started && frame == g.graph.frame && !g.paused {
            return Err(Error::InvalidState);
        }
        g.suspends.push(frame);
        g.suspends.sort_unstable();
        Ok(())
    }

    /// Offline: continues after a suspend.
    pub fn resume_offline(&self) -> bool {
        let mut g = self.shared.lock();
        if !g.paused {
            return false;
        }
        g.paused = false;
        self.shared.wake.notify_all();
        true
    }

    /// Offline: starts rendering (once).
    pub fn start_rendering(&mut self) -> Result<(), Error> {
        let Some(len) = self.offline else {
            return Err(Error::InvalidState);
        };
        if self.started {
            return Err(Error::InvalidState);
        }
        self.started = true;
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("rustomium-webaudio-offline".into())
            .spawn(move || offline_thread(&shared, len))
            .map(|_| ())
            .map_err(|_| Error::InvalidState)
    }

    // ---------------------------------------------------------------- nodes

    /// Creates a node; returns it and its AudioParams.
    pub fn create(&self, kind: NodeKind) -> (NodeId, Vec<ParamInfo>) {
        let parts = nodes::build(kind, self.shared.sample_rate);
        self.with(|g| {
            let infos: Vec<(f32, f32, f32, Rate)> = parts
                .params
                .iter()
                .map(|p| (p.default, p.min, p.max, p.rate))
                .collect();
            let (id, params) = g.add_node(
                parts.proc,
                parts.inputs,
                parts.outputs,
                parts.config,
                parts.params,
            );
            let infos = params
                .into_iter()
                .zip(infos)
                .map(|(id, (default, min, max, rate))| ParamInfo {
                    id,
                    default,
                    min,
                    max,
                    rate,
                })
                .collect();
            (id, infos)
        })
    }

    /// The listener's params (positionX/Y/Z, forwardX/Y/Z, upX/Y/Z).
    pub fn listener_params(&self) -> Vec<ParamInfo> {
        self.with(|g| {
            (0..9)
                .map(|i| {
                    let p = &g.listener[i];
                    ParamInfo {
                        id: ParamId(LISTENER_BASE + i as u32),
                        default: p.default,
                        min: p.min,
                        max: p.max,
                        rate: p.rate,
                    }
                })
                .collect()
        })
    }

    /// The node's JavaScript object is gone (it is removed once silent and
    /// unconnected).
    pub fn release(&self, node: NodeId) {
        if node != self.destination {
            self.with(|g| g.release(node));
        }
    }

    /// Nodes in the graph (tests).
    pub fn node_count(&self) -> usize {
        self.with(|g| g.node_count())
    }

    /// `connect(destinationNode, output, input)`.
    pub fn connect(
        &self,
        src: NodeId,
        output: usize,
        dst: NodeId,
        input: usize,
    ) -> Result<(), Error> {
        self.with(|g| {
            if g.connect(src, output, dst, input) {
                Ok(())
            } else {
                Err(Error::IndexSize)
            }
        })
    }

    /// `connect(destinationParam, output)`.
    pub fn connect_param(&self, src: NodeId, output: usize, param: ParamId) -> Result<(), Error> {
        self.with(|g| {
            if g.connect_param(src, output, param) {
                Ok(())
            } else {
                Err(Error::IndexSize)
            }
        })
    }

    /// `disconnect(...)` towards nodes: `None` filters match anything.
    /// Returns the connections removed.
    pub fn disconnect(
        &self,
        src: NodeId,
        output: Option<usize>,
        dst: Option<NodeId>,
        input: Option<usize>,
    ) -> usize {
        self.with(|g| g.disconnect(src, output, dst, input, false, None))
    }

    /// `disconnect(destinationParam[, output])`.
    pub fn disconnect_param(&self, src: NodeId, output: Option<usize>, param: ParamId) -> usize {
        self.with(|g| g.disconnect(src, output, None, None, true, Some(param)))
    }

    /// Whether `src` (output `output`) feeds `dst` (input `input`).
    pub fn is_connected(
        &self,
        src: NodeId,
        output: Option<usize>,
        dst: NodeId,
        input: Option<usize>,
    ) -> bool {
        self.with(|g| g.is_connected(src, output, dst, input))
    }

    /// Whether `src` (output `output`) feeds `param`.
    pub fn is_connected_param(&self, src: NodeId, output: Option<usize>, param: ParamId) -> bool {
        self.with(|g| g.is_connected_param(src, output, param))
    }

    /// Sets `channelCount`, `channelCountMode`, `channelInterpretation`
    /// (checked by the caller).
    pub fn set_channel_config(&self, node: NodeId, config: ChannelConfig) {
        self.with(|g| {
            if let Some(n) = g.node_mut(node) {
                n.config = config;
            }
        });
    }

    // ---------------------------------------------------------------- params

    /// `value` (the param's current value).
    pub fn param_value(&self, param: ParamId) -> f32 {
        self.with(|g| g.param(param).map_or(0.0, |p| p.current))
    }

    /// Sets `value`: the current value, and `setValueAtTime(v, now)`.
    pub fn set_param_value(&self, param: ParamId, value: f32) -> Result<(), Error> {
        self.with(|g| {
            let now = Self::now(g);
            let Some(p) = g.param_mut(param) else {
                return Ok(());
            };
            // The value reads back clamped to the nominal range.
            p.current = value.clamp(p.min, p.max);
            if !p.timeline.has_events() {
                p.timeline.set_intrinsic(value);
                return Ok(());
            }
            p.timeline.set_value_at(value, now).map_err(Error::from)
        })
    }

    /// Sets a param's value before any rendering (a constructor option).
    pub fn init_param(&self, param: ParamId, value: f32) {
        self.with(|g| {
            if let Some(p) = g.param_mut(param) {
                p.current = value.clamp(p.min, p.max);
                p.timeline.set_intrinsic(value);
            }
        });
    }

    /// An automation method; times before now are clamped to now.
    pub fn automate(&self, param: ParamId, a: Automation) -> Result<(), Error> {
        self.with(|g| {
            let now = Self::now(g);
            let Some(p) = g.param_mut(param) else {
                return Ok(());
            };
            let t = &mut p.timeline;
            match a {
                Automation::Set(v, time) => t.set_value_at(v, time.max(now)),
                Automation::Ramp(v, time, exp) => t.ramp_to(v, time.max(now), exp, now),
                Automation::Target(v, time, tau) => t.set_target_at(v, time.max(now), tau),
                Automation::Curve(c, time, d) => t.set_curve_at(c, time.max(now), d),
                Automation::Cancel(time) => {
                    t.cancel(time);
                    Ok(())
                }
                Automation::CancelAndHold(time) => {
                    t.cancel_and_hold(time);
                    Ok(())
                }
            }
            .map_err(Error::from)
        })
    }

    /// `automationRate`; `false` if the param's rate is fixed.
    pub fn set_param_rate(&self, param: ParamId, rate: Rate) -> bool {
        self.with(|g| match g.param_mut(param) {
            Some(p) if p.fixed_rate => p.rate == rate,
            Some(p) => {
                p.rate = rate;
                true
            }
            None => false,
        })
    }

    // ---------------------------------------------------------------- sources

    /// `start(when, offset, duration)` of a scheduled source.
    pub fn start(&self, node: NodeId, when: f64, offset: f64, duration: Option<f64>) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::sources::BufferSource>(node) {
                p.schedule.start = Some(when);
                p.offset = offset;
                p.duration = duration;
            } else if let Some(p) = g.proc::<nodes::sources::Oscillator>(node) {
                p.schedule.start = Some(when);
            } else if let Some(p) = g.proc::<nodes::basic::Constant>(node) {
                p.schedule.start = Some(when);
            }
        });
    }

    /// `stop(when)` (a later call replaces the time).
    pub fn stop(&self, node: NodeId, when: f64) {
        self.with(|g| {
            let s = if let Some(p) = g.proc::<nodes::sources::BufferSource>(node) {
                &mut p.schedule
            } else if let Some(p) = g.proc::<nodes::sources::Oscillator>(node) {
                &mut p.schedule
            } else if let Some(p) = g.proc::<nodes::basic::Constant>(node) {
                &mut p.schedule
            } else {
                return;
            };
            s.stop = Some(when);
        });
    }

    /// `AudioBufferSourceNode.buffer`.
    pub fn set_buffer(&self, node: NodeId, data: Option<Arc<AudioData>>) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::sources::BufferSource>(node) {
                p.buffer = data;
            }
        });
    }

    /// `loop`, `loopStart`, `loopEnd`.
    pub fn set_loop(&self, node: NodeId, looping: bool, start: f64, end: f64) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::sources::BufferSource>(node) {
                p.looping = looping;
                p.loop_start = start;
                p.loop_end = end;
            }
        });
    }

    /// `OscillatorNode.type` / `setPeriodicWave`.
    pub fn set_oscillator(&self, node: NodeId, kind: OscType, wave: Option<Arc<WaveTables>>) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::sources::Oscillator>(node) {
                p.set_type(kind, wave);
            }
        });
    }

    // ---------------------------------------------------------------- effects

    /// `BiquadFilterNode.type`.
    pub fn set_biquad_type(&self, node: NodeId, kind: BiquadType) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::filters::Biquad>(node) {
                p.kind = kind;
            }
        });
    }

    /// `BiquadFilterNode.getFrequencyResponse` with the params' current
    /// values.
    pub fn biquad_response(
        &self,
        node: NodeId,
        params: &[ParamId],
        freqs: &[f32],
        mag: &mut [f32],
        phase: &mut [f32],
    ) {
        self.with(|g| {
            let vals: Vec<f64> = params
                .iter()
                .map(|p| g.param(*p).map_or(0.0, |p| f64::from(p.current)))
                .collect();
            let sr = f64::from(g.sample_rate);
            let Some(p) = g.proc::<nodes::filters::Biquad>(node) else {
                return;
            };
            if vals.len() < 4 {
                return;
            }
            let c = nodes::filters::coefficients(p.kind, sr, vals[0], vals[1], vals[2], vals[3]);
            nodes::filters::frequency_response(
                &[c.b0, c.b1, c.b2],
                &[1.0, c.a1, c.a2],
                sr,
                freqs,
                mag,
                phase,
            );
        });
    }

    /// `IIRFilterNode.getFrequencyResponse`.
    pub fn iir_response(&self, node: NodeId, freqs: &[f32], mag: &mut [f32], phase: &mut [f32]) {
        self.with(|g| {
            let sr = f64::from(g.sample_rate);
            if let Some(p) = g.proc::<nodes::filters::Iir>(node) {
                nodes::filters::frequency_response(&p.b, &p.a, sr, freqs, mag, phase);
            }
        });
    }

    /// `WaveShaperNode.curve` and `oversample`.
    pub fn set_wave_shaper(&self, node: NodeId, curve: Option<Arc<[f32]>>, oversample: Oversample) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::basic::WaveShaper>(node) {
                p.curve = curve;
                p.oversample = oversample;
            }
        });
    }

    /// `ConvolverNode.buffer` (prepare the response with
    /// [`Response::new`] outside the lock).
    pub fn set_convolver(&self, node: NodeId, response: Option<Arc<Response>>) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::convolver::Convolver>(node) {
                p.set_response(response);
            }
        });
    }

    /// The `PannerNode` attributes that are not params.
    pub fn set_panner(&self, node: NodeId, settings: PannerSettings) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::panner::Panner>(node) {
                p.settings = settings;
            }
        });
    }

    /// A `ScriptProcessorNode`'s `outputBuffer` for its last
    /// [`Event::AudioProcess`].
    pub fn script_output(&self, node: NodeId, output: Vec<Vec<f32>>) {
        self.with(|g| {
            if let Some(p) = g.proc::<nodes::script::ScriptProcessor>(node) {
                p.push_output(output);
            }
        });
    }

    /// Feeds an [`NodeKind::External`] node (`None`: silence).
    pub fn set_external(&self, node: NodeId, source: Option<Box<dyn External>>) {
        self.output().set_external(node, source);
    }

    /// `DynamicsCompressorNode.reduction`.
    pub fn compressor_reduction(&self, node: NodeId) -> f32 {
        self.with(|g| {
            g.proc::<nodes::compressor::Compressor>(node)
                .map_or(0.0, |p| p.reduction)
        })
    }

    /// Sets the analyser's `fftSize`, decibel range and smoothing.
    pub fn set_analyser(
        &self,
        node: NodeId,
        fft_size: usize,
        min_db: f64,
        max_db: f64,
        smoothing: f64,
    ) {
        self.with(|g| {
            if let Some(a) = g.proc::<nodes::analyser::Analyser>(node) {
                a.set_fft_size(fft_size);
                a.min_db = min_db;
                a.max_db = max_db;
                a.smoothing = smoothing;
            }
        });
    }

    /// `getFloatFrequencyData` / `getFloatTimeDomainData` (`time`).
    pub fn analyser_float(&self, node: NodeId, time: bool, out: &mut [f32]) {
        self.with(|g| {
            if let Some(a) = g.proc::<nodes::analyser::Analyser>(node) {
                if time {
                    a.float_time(out);
                } else {
                    a.float_frequency(out);
                }
            }
        });
    }

    /// `getByteFrequencyData` / `getByteTimeDomainData` (`time`).
    pub fn analyser_byte(&self, node: NodeId, time: bool, out: &mut [u8]) {
        self.with(|g| {
            if let Some(a) = g.proc::<nodes::analyser::Analyser>(node) {
                if time {
                    a.byte_time(out);
                } else {
                    a.byte_frequency(out);
                }
            }
        });
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // The render thread holds its own reference; tell it to stop.
        self.close();
    }
}

/// Copies the destination's output into `out` (interleaved).
fn interleave(bus: &mix::Bus, channels: usize, out: &mut [f32]) {
    out.fill(0.0);
    if bus.silent {
        return;
    }
    for (c, ch) in bus.ch.iter().enumerate().take(channels) {
        for (i, v) in ch.iter().enumerate() {
            out[i * channels + c] = *v;
        }
    }
}

/// How far ahead of the wall clock a context without a sink renders.
const AHEAD: Duration = Duration::from_millis(30);

fn realtime_thread(shared: &Arc<Shared>) {
    let channels = shared.channels;
    let mut buf = vec![0f32; QUANTUM * channels];
    let mut running = false;
    // The requests answered so far.
    let mut acked = 0u64;
    let quantum = Duration::from_secs_f64(QUANTUM as f64 / f64::from(shared.sample_rate));
    let mut deadline = Instant::now();
    loop {
        let events;
        {
            let mut g = shared.lock();
            loop {
                match g.want {
                    Want::Close => {
                        drop(g);
                        if let Some(s) = shared
                            .sink
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .as_mut()
                        {
                            s.close();
                        }
                        (shared.events)(Event::State(State::Closed));
                        return;
                    }
                    Want::Suspend => {
                        if running {
                            running = false;
                            if let Some(s) = shared
                                .sink
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .as_mut()
                            {
                                s.set_running(false);
                            }
                            acked = g.requests;
                            (shared.events)(Event::State(State::Suspended));
                        } else if acked < g.requests {
                            acked = g.requests;
                            (shared.events)(Event::State(State::Suspended));
                        }
                        g = shared.wake.wait(g).unwrap_or_else(PoisonError::into_inner);
                    }
                    Want::Run => break,
                }
            }
            if !running {
                running = true;
                deadline = Instant::now();
                if let Some(s) = shared
                    .sink
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
                {
                    s.set_running(true);
                }
                acked = g.requests;
                (shared.events)(Event::State(State::Running));
            } else if acked < g.requests {
                acked = g.requests;
                (shared.events)(Event::State(State::Running));
            }
            let out = g.graph.render();
            interleave(out, channels, &mut buf);
            shared.frames.store(g.graph.frame, Ordering::Release);
            events = std::mem::take(&mut g.graph.events);
        }
        for e in events {
            (shared.events)(e);
        }
        let mut sink = shared.sink.lock().unwrap_or_else(PoisonError::into_inner);
        match sink.as_mut() {
            Some(s) => s.write(&buf, channels, &shared.cancel),
            None => {
                drop(sink);
                deadline += quantum;
                let now = Instant::now();
                if deadline > now + AHEAD {
                    std::thread::sleep(deadline - now - AHEAD);
                } else if now > deadline + AHEAD * 4 {
                    // Far behind (the machine was busy): do not catch up.
                    deadline = now;
                }
            }
        }
    }
}

fn offline_thread(shared: &Arc<Shared>, length: usize) {
    let channels = shared.channels;
    let mut out = vec![vec![0f32; length]; channels];
    let mut frame = 0usize;
    while frame < length {
        let events;
        {
            let mut g = shared.lock();
            if g.suspends.first() == Some(&(frame as u64)) {
                g.suspends.remove(0);
                g.paused = true;
                shared.frames.store(frame as u64, Ordering::Release);
                (shared.events)(Event::Suspended {
                    frame: frame as u64,
                });
                while g.paused && g.want != Want::Close {
                    g = shared.wake.wait(g).unwrap_or_else(PoisonError::into_inner);
                }
                if g.want == Want::Close {
                    return;
                }
            }
            let bus = g.graph.render();
            let n = QUANTUM.min(length - frame);
            for (c, o) in out.iter_mut().enumerate() {
                if let Some(ch) = bus.ch.get(c).filter(|_| !bus.silent) {
                    o[frame..frame + n].copy_from_slice(&ch[..n]);
                }
            }
            frame += QUANTUM;
            shared.frames.store(g.graph.frame, Ordering::Release);
            events = std::mem::take(&mut g.graph.events);
        }
        for e in events {
            (shared.events)(e);
        }
    }
    // The current time ends at the last quantum rendered.
    let rendered = length.div_ceil(QUANTUM) * QUANTUM;
    shared.frames.store(rendered as u64, Ordering::Release);
    (shared.events)(Event::Complete(out));
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests;
