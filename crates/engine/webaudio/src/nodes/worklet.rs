//! `AudioWorkletNode` (Web Audio §1.32): the engine half. The processor's
//! `process()` runs in JavaScript, outside this crate: each render quantum
//! the node hands its inputs and AudioParam values to the context's
//! [`WorkletRender`] (the bindings' bridge to the worklet's global scope)
//! and plays what comes back. The renderer answers within its own time
//! limit; a late or missing answer is a quantum of silence, never a stall
//! of the render thread beyond that limit.
//!
//! Lifetime (§1.32.4.3 "process() return value"): while `process()`
//! returns a truthy value the node is an active source and stays in the
//! graph. Once it returns a falsy value the node is only processed while
//! its inputs carry sound, and it is removed when its script object is
//! gone and nothing feeds it. A processor that threw (or could not be
//! constructed) outputs silence from then on.

use std::any::Any;
use std::sync::Arc;

use crate::QUANTUM;
use crate::graph::{NodeId, ProcessCx, Processor};
use crate::param::Rate;

/// One channel of one render quantum.
pub type Block = [f32; QUANTUM];

/// An `AudioParamDescriptor` of a processor (checked by the caller).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkletParam {
    /// `defaultValue`.
    pub default: f32,
    /// `minValue`.
    pub min: f32,
    /// `maxValue`.
    pub max: f32,
    /// `automationRate`.
    pub rate: Rate,
}

/// What a worklet node's processor sees of one render quantum.
#[derive(Debug)]
pub struct WorkletIo<'a> {
    /// The quantum's first frame (`currentFrame`).
    pub frame: u64,
    /// Per input, its channels; empty when no actively processing node is
    /// connected to it (§1.32.4.3: `inputs[n]` is then an empty array).
    pub inputs: &'a [Vec<Block>],
    /// Per AudioParam (in descriptor order), its values for the quantum:
    /// one value when constant, else [`QUANTUM`].
    pub params: &'a [&'a [f32]],
    /// Per output, its channels (counts set by the node), zeroed; the
    /// processor fills them.
    pub outputs: &'a mut [Vec<Block>],
}

/// How a processor's quantum went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkletOutcome {
    /// `process()` ran and returned this (converted to a boolean); the
    /// outputs hold its result.
    Ran(bool),
    /// No answer for this quantum (not constructed yet, the scope is busy
    /// or answered too late): silence, try again next quantum.
    Skipped,
    /// The processor is broken for good (`process` threw, is not callable,
    /// or the constructor failed): silence from now on.
    Failed,
}

/// Runs processors (the context's AudioWorkletGlobalScope), on the render
/// thread. Implementations must bound how long `process` blocks: the
/// render thread holds the graph while it waits.
pub trait WorkletRender: Send + Sync {
    /// Runs the processor of `node` for one quantum.
    fn process(&self, node: NodeId, io: &mut WorkletIo<'_>) -> WorkletOutcome;
    /// `node` left the graph: its processor can go.
    fn removed(&self, _node: NodeId) {}

    /// A render quantum in which nodes of this renderer may have run
    /// ended (called once per node).
    fn quantum_end(&self) {}
}

/// The renderer of a worklet node (shared by the context's worklet nodes).
#[derive(Clone)]
pub struct WorkletHandle(pub Arc<dyn WorkletRender>);

impl std::fmt::Debug for WorkletHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkletHandle")
    }
}

/// The output channel counts of a worklet node (§1.32.3 "Configuring
/// Channels with AudioWorkletNodeOptions").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputChannels {
    /// `outputChannelCount` given: one count per output.
    Fixed(Vec<usize>),
    /// One input and one output without `outputChannelCount`: the output
    /// has the input's computed channel count.
    FollowInput,
    /// Otherwise every output is mono.
    Mono,
}

pub(crate) struct WorkletNode {
    render: Arc<dyn WorkletRender>,
    node: Option<NodeId>,
    channels: OutputChannels,
    inputs: Vec<Vec<Block>>,
    outputs: Vec<Vec<Block>>,
    /// `process()` returned a falsy value last time it ran.
    idle: bool,
    failed: bool,
}

impl std::fmt::Debug for WorkletNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkletNode")
            .field("node", &self.node)
            .field("idle", &self.idle)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl WorkletNode {
    pub(crate) fn new(
        render: Arc<dyn WorkletRender>,
        inputs: usize,
        outputs: usize,
        channels: OutputChannels,
    ) -> WorkletNode {
        WorkletNode {
            render,
            node: None,
            channels,
            inputs: vec![Vec::new(); inputs],
            outputs: vec![Vec::new(); outputs],
            idle: false,
            failed: false,
        }
    }

    fn silence(cx: &mut ProcessCx<'_>, channels: &OutputChannels) {
        for (o, bus) in cx.outputs.iter_mut().enumerate() {
            let n = match channels {
                OutputChannels::Fixed(v) => v.get(o).copied().unwrap_or(1),
                _ => 1,
            };
            bus.reset(n);
        }
    }
}

impl Processor for WorkletNode {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let fed = cx.inputs.iter().any(|b| !b.silent);
        let Some(node) = self.node else {
            Self::silence(cx, &self.channels);
            return false;
        };
        if self.failed || (self.idle && !fed) {
            Self::silence(cx, &self.channels);
            return false;
        }
        for (dst, bus) in self.inputs.iter_mut().zip(cx.inputs) {
            dst.clear();
            if !bus.silent {
                dst.extend_from_slice(&bus.ch);
            }
        }
        for (o, out) in self.outputs.iter_mut().enumerate() {
            let n = match &self.channels {
                OutputChannels::Fixed(v) => v.get(o).copied().unwrap_or(1),
                OutputChannels::FollowInput => cx
                    .inputs
                    .first()
                    .map_or(1, |b| if b.silent { 1 } else { b.channels() }),
                OutputChannels::Mono => 1,
            };
            out.clear();
            out.resize(n, [0.0; QUANTUM]);
        }
        let params: Vec<&[f32]> = cx.params.iter().map(|p| &p.values[..p.len]).collect();
        let mut io = WorkletIo {
            frame: cx.frame,
            inputs: &self.inputs,
            params: &params,
            outputs: &mut self.outputs,
        };
        let outcome = self.render.process(node, &mut io);
        match outcome {
            WorkletOutcome::Ran(keep) => {
                self.idle = !keep;
                for (bus, out) in cx.outputs.iter_mut().zip(&self.outputs) {
                    if out.is_empty() {
                        bus.make_silent();
                        continue;
                    }
                    bus.ch.clear();
                    bus.ch.extend_from_slice(out);
                    bus.silent = false;
                }
                keep || fed
            }
            WorkletOutcome::Skipped => {
                for (bus, out) in cx.outputs.iter_mut().zip(&self.outputs) {
                    bus.reset(out.len());
                }
                true
            }
            WorkletOutcome::Failed => {
                self.failed = true;
                Self::silence(cx, &self.channels);
                false
            }
        }
    }

    fn attached(&mut self, node: NodeId) {
        self.node = Some(node);
    }

    fn wants_quantum_end(&self) -> bool {
        true
    }

    fn quantum_end(&mut self) {
        self.render.quantum_end();
    }

    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

impl Drop for WorkletNode {
    fn drop(&mut self) {
        if let Some(node) = self.node {
            self.render.removed(node);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::{Context, Event, EventSink, NodeKind};

    /// Adds 1 to input 0 (or outputs the first param's values), records
    /// what it saw.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<(u32, u64, usize, usize)>>,
        removed: Mutex<Vec<u32>>,
        keep: AtomicBool,
        fail: AtomicBool,
    }

    impl WorkletRender for Fake {
        fn process(&self, node: NodeId, io: &mut WorkletIo<'_>) -> WorkletOutcome {
            if self.fail.load(Ordering::Relaxed) {
                return WorkletOutcome::Failed;
            }
            let in_ch = io.inputs.first().map_or(0, Vec::len);
            let plen = io.params.first().map_or(0, |p| p.len());
            self.calls
                .lock()
                .unwrap()
                .push((node.0, io.frame, in_ch, plen));
            for (c, out) in io.outputs[0].iter_mut().enumerate() {
                for i in 0..QUANTUM {
                    let x = io.inputs[0].get(c).map_or(0.0, |ch| ch[i]);
                    let p = io.params.first().map_or(0.0, |p| p[i.min(p.len() - 1)]);
                    out[i] = x + 1.0 + p;
                }
            }
            WorkletOutcome::Ran(self.keep.load(Ordering::Relaxed))
        }
        fn removed(&self, node: NodeId) {
            self.removed.lock().unwrap().push(node.0);
        }
    }

    fn render_offline(ctx: &mut Context, rx: &std::sync::mpsc::Receiver<Event>) -> Vec<Vec<f32>> {
        ctx.start_rendering().unwrap();
        loop {
            if let Event::Complete(c) = rx.recv().unwrap() {
                return c;
            }
        }
    }

    fn offline(len: usize, channels: usize) -> (Context, std::sync::mpsc::Receiver<Event>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: EventSink = Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        (Context::offline(48_000.0, channels, len, sink), rx)
    }

    #[test]
    fn processes_inputs_and_params() {
        let fake = Arc::new(Fake::default());
        fake.keep.store(true, Ordering::Relaxed);
        let (mut ctx, rx) = offline(256, 1);
        let (w, params) = ctx.create(NodeKind::Worklet {
            inputs: 1,
            outputs: 1,
            channels: OutputChannels::Fixed(vec![1]),
            params: vec![WorkletParam {
                default: 0.5,
                min: 0.0,
                max: 10.0,
                rate: Rate::A,
            }],
            render: WorkletHandle(fake.clone()),
        });
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].default, 0.5);
        let (src, _) = ctx.create(NodeKind::ConstantSource);
        ctx.start(src, 0.0, 0.0, None);
        ctx.connect(src, 0, w, 0).unwrap();
        ctx.connect(w, 0, ctx.destination(), 0).unwrap();
        ctx.automate(params[0].id, crate::Automation::Set(2.0, 128.0 / 48_000.0))
            .unwrap();
        let out = render_offline(&mut ctx, &rx);
        // 1 (source) + 1 + param.
        assert_eq!(out[0][0], 2.5);
        assert_eq!(out[0][200], 4.0);
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], (w.0, 0, 1, 1));
        assert_eq!(calls[1].1, 128);
    }

    #[test]
    fn falsy_return_stops_processing_without_input() {
        let fake = Arc::new(Fake::default());
        let (mut ctx, rx) = offline(128 * 4, 1);
        let (w, _) = ctx.create(NodeKind::Worklet {
            inputs: 1,
            outputs: 1,
            channels: OutputChannels::FollowInput,
            params: Vec::new(),
            render: WorkletHandle(fake.clone()),
        });
        ctx.connect(w, 0, ctx.destination(), 0).unwrap();
        let out = render_offline(&mut ctx, &rx);
        // Called once (it returned false and nothing feeds it).
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        assert_eq!(out[0][0], 1.0);
        assert_eq!(out[0][300], 0.0);
        // An unconnected input is an empty array.
        assert_eq!(fake.calls.lock().unwrap()[0].2, 0);
    }

    #[test]
    fn failure_is_silence_and_removal_is_reported() {
        let fake = Arc::new(Fake::default());
        fake.fail.store(true, Ordering::Relaxed);
        let (mut ctx, rx) = offline(256, 1);
        let (w, _) = ctx.create(NodeKind::Worklet {
            inputs: 0,
            outputs: 1,
            channels: OutputChannels::Mono,
            params: Vec::new(),
            render: WorkletHandle(fake.clone()),
        });
        ctx.release(w);
        let out = render_offline(&mut ctx, &rx);
        assert!(out[0].iter().all(|v| *v == 0.0));
        assert_eq!(*fake.removed.lock().unwrap(), vec![w.0]);
    }
}
