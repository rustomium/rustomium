//! The node types: what each one is made of (inputs, outputs, channel
//! configuration, AudioParams) and its processor.

pub mod analyser;
pub(crate) mod basic;
pub(crate) mod compressor;
pub mod convolver;
pub mod filters;
pub mod panner;
pub(crate) mod script;
pub(crate) mod sources;
pub mod worklet;

use std::sync::Arc;

use crate::graph::Processor;
use crate::mix::{ChannelConfig, CountMode, Interpretation};
use crate::param::{Param, Rate};
use crate::periodic::WaveTables;

pub use basic::{External, Oversample, Tap};
pub use filters::BiquadType;
pub use panner::{DistanceModel, PannerSettings};
pub use sources::OscType;
pub use worklet::{
    OutputChannels, WorkletHandle, WorkletIo, WorkletOutcome, WorkletParam, WorkletRender,
};

/// A node to create.
#[derive(Debug, Clone)]
pub enum NodeKind {
    /// `GainNode`.
    Gain,
    /// `DelayNode` with this `maxDelayTime` (seconds, checked by the
    /// caller: (0, 180)).
    Delay {
        /// `maxDelayTime`.
        max_delay: f64,
    },
    /// `OscillatorNode`.
    Oscillator {
        /// `type`.
        kind: OscType,
        /// The `PeriodicWave` for `custom`.
        wave: Option<Arc<WaveTables>>,
    },
    /// `AudioBufferSourceNode`.
    BufferSource,
    /// `ConstantSourceNode`.
    ConstantSource,
    /// `BiquadFilterNode`.
    Biquad {
        /// `type`.
        kind: BiquadType,
    },
    /// `StereoPannerNode`.
    StereoPanner,
    /// `PannerNode`.
    Panner,
    /// `DynamicsCompressorNode`.
    Compressor,
    /// `ConvolverNode`.
    Convolver,
    /// `AnalyserNode`.
    Analyser,
    /// `ChannelSplitterNode` with this many outputs (1..=32).
    Splitter {
        /// `numberOfOutputs`.
        outputs: usize,
    },
    /// `ChannelMergerNode` with this many inputs (1..=32).
    Merger {
        /// `numberOfInputs`.
        inputs: usize,
    },
    /// `WaveShaperNode`.
    WaveShaper,
    /// A source fed from outside the graph (`MediaElementAudioSourceNode`:
    /// an element's decoded audio); silent until
    /// [`crate::Context::set_external`] gives it its [`External`].
    External,
    /// `MediaStreamAudioDestinationNode`: its input goes to the [`Tap`]s
    /// [`crate::Context::add_tap`] gives it.
    StreamSink,
    /// `ScriptProcessorNode` (sizes checked by the caller).
    ScriptProcessor {
        /// `bufferSize` (256 to 16384, a power of two).
        buffer_size: usize,
        /// `numberOfInputChannels` (0 to 32).
        inputs: usize,
        /// `numberOfOutputChannels` (0 to 32).
        outputs: usize,
    },
    /// `IIRFilterNode` (coefficients checked by the caller).
    Iir {
        /// `feedforward`.
        feedforward: Vec<f64>,
        /// `feedback`.
        feedback: Vec<f64>,
    },
    /// `AudioWorkletNode` (options checked by the caller): its processor
    /// runs through `render`.
    Worklet {
        /// `numberOfInputs`.
        inputs: usize,
        /// `numberOfOutputs`.
        outputs: usize,
        /// The output channel counts.
        channels: OutputChannels,
        /// The processor's `parameterDescriptors`, in order.
        params: Vec<WorkletParam>,
        /// Runs the processor.
        render: WorkletHandle,
    },
}

/// The largest single-precision float (`FLT_MAX`), the bound of most
/// params' nominal range.
pub const FLT_MAX: f32 = f32::MAX;

/// The bound of `detune` (`1200 log2(FLT_MAX)`).
pub const DETUNE_MAX: f32 = 153_600.0;

fn p(default: f32, min: f32, max: f32, rate: Rate) -> Param {
    Param::new(default, min, max, rate)
}

fn fixed(mut param: Param) -> Param {
    param.fixed_rate = true;
    param
}

/// The parts of a new node.
pub(crate) struct Parts {
    pub proc: Box<dyn Processor>,
    pub inputs: usize,
    pub outputs: usize,
    pub config: ChannelConfig,
    pub params: Vec<Param>,
}

const MAX_2: ChannelConfig = ChannelConfig::new(2, CountMode::Max, Interpretation::Speakers);
const CLAMPED_2: ChannelConfig =
    ChannelConfig::new(2, CountMode::ClampedMax, Interpretation::Speakers);

pub(crate) fn build(kind: NodeKind, sample_rate: f32) -> Parts {
    let nyquist = sample_rate / 2.0;
    let a = Rate::A;
    let k = Rate::K;
    let parts = |proc: Box<dyn Processor>, inputs, outputs, config, params| Parts {
        proc,
        inputs,
        outputs,
        config,
        params,
    };
    match kind {
        NodeKind::Gain => parts(
            Box::new(basic::Gain),
            1,
            1,
            MAX_2,
            vec![p(1.0, -FLT_MAX, FLT_MAX, a)],
        ),
        NodeKind::Delay { max_delay } => parts(
            Box::new(basic::Delay::new(max_delay, sample_rate)),
            1,
            1,
            MAX_2,
            vec![p(0.0, 0.0, max_delay as f32, a)],
        ),
        NodeKind::Oscillator { kind, wave } => parts(
            Box::new(sources::Oscillator::new(kind, wave)),
            0,
            1,
            MAX_2,
            vec![
                p(440.0, -nyquist, nyquist, a),
                p(0.0, -DETUNE_MAX, DETUNE_MAX, a),
            ],
        ),
        NodeKind::BufferSource => parts(
            Box::<sources::BufferSource>::default(),
            0,
            1,
            MAX_2,
            vec![
                fixed(p(1.0, -FLT_MAX, FLT_MAX, k)),
                fixed(p(0.0, -FLT_MAX, FLT_MAX, k)),
            ],
        ),
        NodeKind::ConstantSource => parts(
            Box::<basic::Constant>::default(),
            0,
            1,
            MAX_2,
            vec![p(1.0, -FLT_MAX, FLT_MAX, a)],
        ),
        NodeKind::Biquad { kind } => parts(
            Box::new(filters::Biquad::new(kind)),
            1,
            1,
            MAX_2,
            vec![
                p(350.0, 0.0, nyquist, a),
                p(0.0, -DETUNE_MAX, DETUNE_MAX, a),
                p(1.0, -FLT_MAX, FLT_MAX, a),
                p(0.0, -FLT_MAX, 1_541.273_7, a),
            ],
        ),
        NodeKind::StereoPanner => parts(
            Box::new(basic::StereoPanner),
            1,
            1,
            CLAMPED_2,
            vec![p(0.0, -1.0, 1.0, a)],
        ),
        NodeKind::Panner => parts(
            Box::<panner::Panner>::default(),
            1,
            1,
            CLAMPED_2,
            vec![
                p(0.0, -FLT_MAX, FLT_MAX, a),
                p(0.0, -FLT_MAX, FLT_MAX, a),
                p(0.0, -FLT_MAX, FLT_MAX, a),
                p(1.0, -FLT_MAX, FLT_MAX, a),
                p(0.0, -FLT_MAX, FLT_MAX, a),
                p(0.0, -FLT_MAX, FLT_MAX, a),
            ],
        ),
        NodeKind::Compressor => parts(
            Box::new(compressor::Compressor::new(sample_rate)),
            1,
            1,
            CLAMPED_2,
            vec![
                fixed(p(-24.0, -100.0, 0.0, k)),
                fixed(p(30.0, 0.0, 40.0, k)),
                fixed(p(12.0, 1.0, 20.0, k)),
                fixed(p(0.003, 0.0, 1.0, k)),
                fixed(p(0.25, 0.0, 1.0, k)),
            ],
        ),
        NodeKind::Convolver => parts(
            Box::new(convolver::Convolver::new()),
            1,
            1,
            CLAMPED_2,
            Vec::new(),
        ),
        NodeKind::Analyser => parts(
            Box::<analyser::Analyser>::default(),
            1,
            1,
            MAX_2,
            Vec::new(),
        ),
        NodeKind::Splitter { outputs } => parts(
            Box::new(basic::Splitter),
            1,
            outputs,
            ChannelConfig::new(outputs, CountMode::Explicit, Interpretation::Discrete),
            Vec::new(),
        ),
        NodeKind::Merger { inputs } => parts(
            Box::new(basic::Merger),
            inputs,
            1,
            ChannelConfig::new(1, CountMode::Explicit, Interpretation::Speakers),
            Vec::new(),
        ),
        NodeKind::WaveShaper => parts(Box::<basic::WaveShaper>::default(), 1, 1, MAX_2, Vec::new()),
        NodeKind::ScriptProcessor {
            buffer_size,
            inputs,
            outputs,
        } => parts(
            Box::new(script::ScriptProcessor::new(buffer_size, inputs, outputs)),
            1,
            1,
            ChannelConfig::new(inputs.max(1), CountMode::Explicit, Interpretation::Speakers),
            Vec::new(),
        ),
        NodeKind::External => parts(
            Box::<basic::ExternalSource>::default(),
            0,
            1,
            MAX_2,
            Vec::new(),
        ),
        NodeKind::StreamSink => parts(
            Box::<basic::StreamSink>::default(),
            1,
            0,
            ChannelConfig::new(2, CountMode::Explicit, Interpretation::Speakers),
            Vec::new(),
        ),
        NodeKind::Iir {
            feedforward,
            feedback,
        } => parts(
            Box::new(filters::Iir::new(&feedforward, &feedback)),
            1,
            1,
            MAX_2,
            Vec::new(),
        ),
        NodeKind::Worklet {
            inputs,
            outputs,
            channels,
            params,
            render,
        } => parts(
            Box::new(worklet::WorkletNode::new(
                render.0, inputs, outputs, channels,
            )),
            inputs,
            outputs,
            MAX_2,
            params
                .iter()
                .map(|w| p(w.default, w.min, w.max, w.rate))
                .collect(),
        ),
    }
}
