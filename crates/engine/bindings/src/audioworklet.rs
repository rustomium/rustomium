//! AudioWorklet (Web Audio §1.31–1.34, docs/design-media.md §18.5): the
//! bridge between a context's render thread and its
//! `AudioWorkletGlobalScope`.
//!
//! **Threads.** The scope is a separate agent: an `oxide-js` runtime on its
//! own thread (a worker of kind [`AgentKind::AudioWorklet`], started by the
//! script runtime's spawner the first time a context needs its worklet),
//! not the render thread itself. Each render quantum an `AudioWorkletNode`
//! hands its inputs and AudioParam values to [`WorkletBridge`] (the
//! engine's [`WorkletRender`]), which wakes the scope's thread and waits
//! for the answer — at most [`REALTIME_WAIT`] for an `AudioContext`. A late
//! answer is a quantum of silence and the next quanta are skipped while
//! the scope is still busy, so a slow processor glitches and never stalls
//! the render thread (or the page's calls, which wait for the graph
//! between quanta) for longer. A processor that does not return for
//! [`STUCK`] stops the scope (its runtime is interrupted; its nodes fire
//! `processorerror`). Offline contexts wait for every answer (up to
//! [`OFFLINE_WAIT`]), so their output is complete and deterministic.
//!
//! **Messages.** The page's calls reach the scope as [`Control`]s in
//! order: the global scope's port, `addModule()` (the scope fetches and
//! runs the module), processor construction (the serialized
//! `AudioWorkletNodeOptions` and the processor's end of the node's
//! `MessagePort`) and removal. Registrations, module results and processor
//! errors come back through the page's inbox as [`AudioEvent`]s. Message
//! ports are the cluster's ordinary entangled ports, so `node.port` and
//! `processor.port` (and `audioWorklet.port` and the scope's `port`)
//! message each other like any `MessageChannel`.
//!
//! The scope side ([`setup`], [`control`], [`serve`]) runs on the
//! worklet's thread; the script runtime drives it
//! (`rustomium_script::workers`).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_webaudio::{NodeId, QUANTUM, WorkletIo, WorkletOutcome, WorkletRender};

use crate::webaudio::AudioEvent;
use crate::workers::{AgentKind, AgentMessage, Cluster, Inbox, SerializedMessage, WorkerControl};

/// The scope's script-facing half (`registerProcessor`,
/// `AudioWorkletProcessor`, ...), in JavaScript.
pub const AUDIOWORKLET_PRELUDE: &str = include_str!("audioworklet.js");

/// How long a real-time context's render quantum waits for a processor.
pub const REALTIME_WAIT: Duration = Duration::from_millis(15);
/// How long a real-time context's render quantum waits for a processor
/// that missed its last deadline.
pub const LATE_WAIT: Duration = Duration::from_millis(3);
/// How long an offline context's render quantum waits for a processor.
pub const OFFLINE_WAIT: Duration = Duration::from_secs(30);
/// How long after its last render quantum a real-time scope counts as
/// rendering (see [`WorkletBridge::is_rendering`]).
pub const RENDERING_GRACE: Duration = Duration::from_millis(100);
/// How long after a processor's creation (or the scope's last message) a
/// rendering real-time scope counts as busy.
pub const WATCH: Duration = Duration::from_secs(3);
/// A processor call running this long stops the scope.
pub const STUCK: Duration = Duration::from_secs(5);

/// One channel of one render quantum.
type Block = [f32; QUANTUM];

/// An `AudioParamDescriptor` of a registered processor.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamDescriptor {
    /// `name`.
    pub name: String,
    /// `defaultValue`.
    pub default: f32,
    /// `minValue`.
    pub min: f32,
    /// `maxValue`.
    pub max: f32,
    /// `automationRate` is `k-rate`.
    pub k_rate: bool,
}

/// Why a processor failed (the `processorerror` event's members).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProcessorFailure {
    /// The exception, described.
    pub message: String,
    /// Where it was thrown: the script URL ...
    pub filename: String,
    /// ... line ...
    pub lineno: u32,
    /// ... and column.
    pub colno: u32,
}

impl ProcessorFailure {
    fn message(message: &str) -> ProcessorFailure {
        ProcessorFailure {
            message: message.to_owned(),
            ..ProcessorFailure::default()
        }
    }
}

/// Work for the scope, in the order the page asked for it.
#[derive(Debug)]
pub enum Control {
    /// The scope's end of `audioWorklet.port` (the first control).
    Init {
        /// The port (in `ports`).
        port: SerializedMessage,
    },
    /// `addModule()`: fetch and run the module at `url`.
    AddModule {
        /// The page's request id (answered by [`AudioEvent::ModuleLoaded`]).
        request: u64,
        /// The absolute module URL.
        url: String,
        /// `credentials` (`omit`, `same-origin`, `include`).
        credentials: String,
        /// What its redirects and imports are checked against.
        csp: Option<Box<crate::csp::Guard>>,
    },
    /// Construct the processor of a new `AudioWorkletNode`.
    Create {
        /// The engine node.
        node: u32,
        /// The registered processor name.
        name: String,
        /// The serialized options; the last port is the processor's
        /// `port`.
        options: SerializedMessage,
    },
    /// The node left the graph.
    Remove {
        /// The engine node.
        node: u32,
    },
}

struct Request {
    seq: u64,
    node: u32,
    frame: u64,
    inputs: Vec<Vec<Block>>,
    params: Vec<Vec<f32>>,
    outputs: Vec<usize>,
}

struct Reply {
    seq: u64,
    outputs: Vec<Vec<Block>>,
    outcome: WorkletOutcome,
}

#[derive(Default)]
struct BridgeState {
    controls: VecDeque<Control>,
    request: Option<Request>,
    /// The request the scope is running, since when.
    running: Option<(u64, Instant)>,
    reply: Option<Reply>,
    seq: u64,
    closed: bool,
    /// Nodes whose processor failed.
    failed: HashSet<u32>,
    /// Nodes the scope constructed (or failed to).
    known: HashSet<u32>,
    /// When the scope last served a render quantum.
    last_served: Option<Instant>,
    /// Until when a rendering real-time scope counts as busy.
    watch_until: Option<Instant>,
    /// A render quantum with requests is under way (the scope waits for
    /// its end before it runs microtasks or tasks, so they run between
    /// quanta).
    in_quantum: bool,
    /// The last real-time request was not answered in time: wait less
    /// until one is.
    late: bool,
}

/// The link between a context (its page and render thread) and its
/// AudioWorkletGlobalScope's thread.
pub struct WorkletBridge {
    state: Mutex<BridgeState>,
    answered: Condvar,
    inbox: Arc<Inbox>,
    parent: Arc<Inbox>,
    cluster: Arc<Cluster>,
    control: Arc<WorkerControl>,
    context: u64,
    sample_rate: f32,
    offline: bool,
    clock: rustomium_webaudio::FrameClock,
}

impl std::fmt::Debug for WorkletBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkletBridge")
            .field("context", &self.context)
            .field("offline", &self.offline)
            .finish_non_exhaustive()
    }
}

/// What a context's worklet scope is made with (see
/// `crate::workers::spawn_audio_worklet`).
#[derive(Debug, Clone)]
pub struct WorkletSpec {
    /// The context id (events carry it).
    pub context: u64,
    /// The context's sample rate (`sampleRate`).
    pub sample_rate: f32,
    /// An `OfflineAudioContext`.
    pub offline: bool,
    /// The context's frame count (`currentFrame` outside `process()`).
    pub clock: rustomium_webaudio::FrameClock,
}

impl WorkletBridge {
    pub(crate) fn new(
        spec: &WorkletSpec,
        inbox: Arc<Inbox>,
        parent: Arc<Inbox>,
        cluster: Arc<Cluster>,
        control: Arc<WorkerControl>,
    ) -> WorkletBridge {
        WorkletBridge {
            state: Mutex::new(BridgeState::default()),
            answered: Condvar::new(),
            inbox,
            parent,
            cluster,
            control,
            context: spec.context,
            sample_rate: spec.sample_rate,
            offline: spec.offline,
            clock: spec.clock.clone(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BridgeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The context's sample rate.
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// The scope's thread's inbox.
    pub fn inbox(&self) -> &Arc<Inbox> {
        &self.inbox
    }

    /// Queues work for the scope (the page's agent counts as busy until
    /// the scope took care of it, so the virtual-time harness waits).
    pub(crate) fn push(&self, control: Control) -> bool {
        {
            let mut st = self.lock();
            if st.closed {
                return false;
            }
            if let Control::Create { node, .. } = &control {
                st.known.insert(*node);
                st.watch_until = Some(Instant::now() + WATCH);
            }
            st.controls.push_back(control);
        }
        self.cluster.add_busy();
        self.inbox.push(AgentMessage::Wake);
        true
    }

    /// The queued controls (scope thread). Call [`WorkletBridge::done`]
    /// once for each after handling it.
    pub fn take_controls(&self) -> Vec<Control> {
        self.lock().controls.drain(..).collect()
    }

    /// A control taken with [`WorkletBridge::take_controls`] was handled.
    pub fn done(&self) {
        self.cluster.remove_busy();
    }

    /// Whether work waits for the scope (a render request or controls).
    pub fn wanted(&self) -> bool {
        let st = self.lock();
        st.request.is_some() || !st.controls.is_empty() || st.closed
    }

    /// Whether a real-time context is rendering through the scope (it
    /// served a quantum lately) and a processor was created or the scope
    /// posted a message in the last [`WATCH`]: its processors may post messages any time, so the agent
    /// counts as busy for embedders on virtual time (for a while: a
    /// context playing forever must not hold virtual time back for good).
    pub fn is_rendering(&self) -> bool {
        if self.offline {
            return false;
        }
        let st = self.lock();
        st.last_served
            .is_some_and(|t| t.elapsed() < RENDERING_GRACE)
            && st.watch_until.is_some_and(|t| Instant::now() < t)
    }

    /// Whether a render quantum is under way: more requests may come
    /// before it ends (scope thread: hold microtasks and tasks).
    pub fn in_quantum(&self) -> bool {
        let st = self.lock();
        st.in_quantum && !st.closed
    }

    /// Whether the context is gone (the scope's thread ends).
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// The context is gone: the scope stops.
    pub fn close(&self) {
        let pending = {
            let mut st = self.lock();
            st.closed = true;
            st.request = None;
            std::mem::take(&mut st.controls)
        };
        self.answered.notify_all();
        // Pending controls will not be handled.
        for _ in 0..pending.len() {
            self.cluster.remove_busy();
        }
        self.control.terminate();
        self.inbox.push(AgentMessage::Wake);
    }

    /// Sends an event to the page.
    pub fn send(&self, event: AudioEvent) {
        self.parent.push(AgentMessage::WebAudio {
            context: self.context,
            event,
        });
    }

    fn fail_node(&self, node: u32, error: ProcessorFailure) {
        self.lock().failed.insert(node);
        self.send(AudioEvent::ProcessorError { node, error });
    }

    /// The scope's runtime stopped (terminated, out of memory, stuck):
    /// every processor fails.
    pub fn scope_ended(&self, reason: &str) {
        let nodes: Vec<u32> = {
            let mut st = self.lock();
            st.closed = true;
            let nodes = st
                .known
                .iter()
                .filter(|n| !st.failed.contains(n))
                .copied()
                .collect();
            let known = st.known.clone();
            st.failed.extend(known);
            nodes
        };
        self.answered.notify_all();
        for node in nodes {
            self.send(AudioEvent::ProcessorError {
                node,
                error: ProcessorFailure::message(reason),
            });
        }
    }
}

impl WorkletRender for WorkletBridge {
    fn process(&self, node: NodeId, io: &mut WorkletIo<'_>) -> WorkletOutcome {
        let seq = {
            let mut st = self.lock();
            if st.failed.contains(&node.0) {
                return WorkletOutcome::Failed;
            }
            if st.closed {
                return WorkletOutcome::Skipped;
            }
            if let Some((_, since)) = st.running {
                // Still busy with an earlier quantum.
                let limit = if self.offline { OFFLINE_WAIT } else { STUCK };
                if since.elapsed() >= limit {
                    drop(st);
                    self.control.terminate();
                    self.scope_ended("The AudioWorkletProcessor did not return.");
                    return WorkletOutcome::Failed;
                }
                return WorkletOutcome::Skipped;
            }
            st.seq += 1;
            st.in_quantum = true;
            let seq = st.seq;
            st.reply = None;
            st.request = Some(Request {
                seq,
                node: node.0,
                frame: io.frame,
                inputs: io.inputs.to_vec(),
                params: io.params.iter().map(|p| p.to_vec()).collect(),
                outputs: io.outputs.iter().map(Vec::len).collect(),
            });
            seq
        };
        let wait = if self.offline {
            OFFLINE_WAIT
        } else if self.lock().late {
            LATE_WAIT
        } else {
            REALTIME_WAIT
        };
        self.inbox.push(AgentMessage::Wake);
        let deadline = Instant::now() + wait;
        let mut st = self.lock();
        loop {
            if st.reply.as_ref().is_some_and(|r| r.seq == seq) {
                let Some(reply) = st.reply.take() else {
                    return WorkletOutcome::Skipped;
                };
                st.late = false;
                drop(st);
                for (dst, src) in io.outputs.iter_mut().zip(&reply.outputs) {
                    for (d, s) in dst.iter_mut().zip(src) {
                        d.copy_from_slice(s);
                    }
                }
                return reply.outcome;
            }
            if st.closed {
                return if st.failed.contains(&node.0) {
                    WorkletOutcome::Failed
                } else {
                    WorkletOutcome::Skipped
                };
            }
            let now = Instant::now();
            if now >= deadline {
                if st.request.as_ref().is_some_and(|r| r.seq == seq) {
                    st.request = None;
                }
                st.late = true;
                return WorkletOutcome::Skipped;
            }
            st = self
                .answered
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn quantum_end(&self) {
        let ended = std::mem::take(&mut self.lock().in_quantum);
        if ended {
            self.inbox.push(AgentMessage::Wake);
        }
    }

    fn removed(&self, node: NodeId) {
        let gone = {
            let mut st = self.lock();
            st.failed.remove(&node.0);
            st.known.remove(&node.0)
        };
        if gone {
            self.push(Control::Remove { node: node.0 });
        }
    }
}

// ------------------------------------------------------------------ scope side

/// The request being served (scope thread).
struct Current {
    request: Request,
    outputs: Vec<Vec<Block>>,
}

thread_local! {
    static BRIDGE: RefCell<Option<Arc<WorkletBridge>>> = const { RefCell::new(None) };
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

fn bridge() -> Option<Arc<WorkletBridge>> {
    BRIDGE.with(|b| b.borrow().clone())
}

/// Makes the current realm (already a worklet scope, see
/// [`crate::workers::become_worker_scope`] with
/// [`AgentKind::AudioWorklet`]) an `AudioWorkletGlobalScope` served by
/// `bridge`.
pub fn setup(vm: &mut Vm, bridge: &Arc<WorkletBridge>) {
    BRIDGE.with(|b| *b.borrow_mut() = Some(bridge.clone()));
    crate::view::run_prelude_module(vm, "rustomium:audioworklet", AUDIOWORKLET_PRELUDE, NATIVES);
}

/// The kind of agent a worklet scope is.
pub const KIND: AgentKind = AgentKind::AudioWorklet;

/// Handles a control other than [`Control::AddModule`] (the runtime runs
/// modules) in the scope.
pub fn control(vm: &mut Vm, control: Control) -> JsResult<()> {
    let Some(agent) = crate::workers::agent(vm) else {
        return Ok(());
    };
    match control {
        Control::Init { port } => {
            let (_, ports) = crate::workers::message_args(vm, &agent, vm.realm, &port);
            crate::view::call_hook(vm, "awInit", &[ports]).map(drop)
        }
        Control::Create {
            node,
            name,
            options,
        } => {
            if !deserializable(&options.value) {
                // A platform object the scope does not expose (a `Blob`,
                // an `ImageBitmap`, ...): the processor cannot be made.
                if let Some(b) = bridge() {
                    b.fail_node(
                        node,
                        ProcessorFailure::message(
                            "DataCloneError: The AudioWorkletNodeOptions could not be deserialized.",
                        ),
                    );
                }
                return Ok(());
            }
            let (record, ports) = crate::workers::message_args(vm, &agent, vm.realm, &options);
            crate::view::call_hook(
                vm,
                "awCreate",
                &[
                    Value::Number(f64::from(node)),
                    Value::str(&name),
                    record,
                    ports,
                ],
            )
            .map(drop)
        }
        Control::Remove { node } => {
            crate::view::call_hook(vm, "awRemove", &[Value::Number(f64::from(node))]).map(drop)
        }
        Control::AddModule { .. } => Ok(()),
    }
}

/// Whether a value can be deserialized in an AudioWorkletGlobalScope
/// (which exposes none of the serializable platform objects but
/// `DOMException` and `WebAssembly.Module`).
fn deserializable(v: &crate::workers::SerializedValue) -> bool {
    use crate::workers::SerializedValue as V;
    match v {
        V::Object(props) | V::Array(_, props) => props.iter().all(|(_, v)| deserializable(v)),
        V::Map(entries) => entries
            .iter()
            .all(|(k, v)| deserializable(k) && deserializable(v)),
        V::Set(items) => items.iter().all(deserializable),
        V::TypedArray { buffer, .. } | V::DataView { buffer, .. } => deserializable(buffer),
        V::Blob { .. }
        | V::File { .. }
        | V::ImageData { .. }
        | V::ImageBitmap { .. }
        | V::CryptoKey(_)
        | V::FsHandle(_)
        | V::Geometry(..)
        | V::OffscreenCanvas { .. } => false,
        _ => true,
    }
}

/// Runs the pending render request, if any (scope thread). Returns
/// whether one ran.
pub fn serve(vm: &mut Vm) -> JsResult<bool> {
    let Some(b) = bridge() else {
        return Ok(false);
    };
    let request = {
        let mut st = b.lock();
        let Some(r) = st.request.take() else {
            return Ok(false);
        };
        let now = Instant::now();
        st.running = Some((r.seq, now));
        st.last_served = Some(now);
        r
    };
    let (seq, node) = (request.seq, request.node);
    let outputs = request
        .outputs
        .iter()
        .map(|&n| vec![[0.0; QUANTUM]; n])
        .collect();
    CURRENT.with(|c| *c.borrow_mut() = Some(Current { request, outputs }));
    let r = crate::view::call_hook(vm, "awRender", &[Value::Number(f64::from(node))]);
    let current = CURRENT.with(|c| c.borrow_mut().take());
    let outcome = match &r {
        Ok(Some(Value::Number(n))) if *n >= 2.0 => WorkletOutcome::Ran(true),
        Ok(Some(Value::Number(n))) if *n >= 1.0 => WorkletOutcome::Ran(false),
        Ok(Some(Value::Number(n))) if *n < 0.0 => WorkletOutcome::Failed,
        _ => WorkletOutcome::Skipped,
    };
    {
        let mut st = b.lock();
        st.running = None;
        st.reply = Some(Reply {
            seq,
            outputs: current.map(|c| c.outputs).unwrap_or_default(),
            outcome,
        });
    }
    b.answered.notify_all();
    r.map(|_| true)
}

/// The scope's module `url` ran (`error`: why not, as an error name and
/// message): the page's `addModule()` promise settles.
pub fn module_loaded(b: &WorkletBridge, request: u64, error: Option<(String, String)>) {
    b.send(AudioEvent::ModuleLoaded { request, error });
}

// ------------------------------------------------------------------ natives

fn number(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

/// `N.rate()`: `sampleRate`.
fn n_rate(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(
        bridge().map_or(0.0, |b| f64::from(b.sample_rate)),
    ))
}

/// `N.frame()`: `currentFrame`: the frame of the quantum being rendered,
/// or between quanta the context's next one.
fn n_frame(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let rendering = CURRENT.with(|c| c.borrow().as_ref().map(|c| c.request.frame));
    let frame = rendering.or_else(|| bridge().map(|b| b.clock.frames()));
    Ok(Value::Number(frame.unwrap_or(0) as f64))
}

/// `N.register(name, descriptors)`: tells the page about a processor
/// (descriptors: `[name, default, min, max, kRate]` arrays).
fn n_register(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?.to_rust_string();
    let list = crate::webaudio::js_list(vm, &c.arg(1), 4096)?;
    let mut params = Vec::with_capacity(list.len());
    for d in &list {
        let f = crate::webaudio::js_list(vm, d, 5)?;
        let get = |i: usize| f.get(i).cloned().unwrap_or(Value::Undefined);
        params.push(ParamDescriptor {
            name: vm.to_string(&get(0))?.to_rust_string(),
            default: number(vm, &get(1))? as f32,
            min: number(vm, &get(2))? as f32,
            max: number(vm, &get(3))? as f32,
            k_rate: get(4).to_boolean(),
        });
    }
    if let Some(b) = bridge() {
        b.send(AudioEvent::Registered { name, params });
    }
    Ok(Value::Undefined)
}

/// `N.failed(node, exception)`: the processor broke (`processorerror`);
/// call it right after catching (where it was thrown comes from the
/// exception, or for other values from the VM's last throw).
fn n_failed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let node = number(vm, &c.arg(0))? as u32;
    let e = c.arg(1);
    let (filename, lineno, colno) = crate::dom::events::top_frame_location(vm, &e);
    let message = crate::dom::events::describe(vm, &e);
    if let Some(b) = bridge() {
        b.fail_node(
            node,
            ProcessorFailure {
                message,
                filename,
                lineno,
                colno,
            },
        );
    }
    Ok(Value::Undefined)
}

/// `N.activity()`: the scope posted a message (a page waiting for its
/// processors' messages keeps waiting a while longer).
fn n_activity(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(b) = bridge() {
        b.lock().watch_until = Some(Instant::now() + WATCH);
    }
    Ok(Value::Undefined)
}

/// `N.layout()`: the current quantum's shape: `[inputs, ...channels,
/// outputs, ...channels, params, ...lengths]`.
fn n_layout(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let v = CURRENT.with(|c| {
        let c = c.borrow();
        let mut v = Vec::new();
        if let Some(c) = c.as_ref() {
            let r = &c.request;
            v.push(Value::Number(r.inputs.len() as f64));
            v.extend(r.inputs.iter().map(|i| Value::Number(i.len() as f64)));
            v.push(Value::Number(r.outputs.len() as f64));
            v.extend(r.outputs.iter().map(|n| Value::Number(*n as f64)));
            v.push(Value::Number(r.params.len() as f64));
            v.extend(r.params.iter().map(|p| Value::Number(p.len() as f64)));
        }
        v
    });
    Ok(Value::Object(vm.new_array(v)))
}

/// `N.load(arrays)`: copies the quantum's input channels, then its param
/// values, into these `Float32Array`s.
fn n_load(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let arrays = crate::webaudio::js_list(vm, &c.arg(0), 1 << 16)?;
    CURRENT.with(|cur| {
        let cur = cur.borrow();
        let Some(cur) = cur.as_ref() else { return };
        let r = &cur.request;
        let mut i = 0;
        for input in &r.inputs {
            for ch in input {
                if let Some(a) = arrays.get(i) {
                    let bytes = crate::webaudio::f32_bytes(ch);
                    crate::webaudio::write_typed(vm, a, &|_| Some(bytes.clone()));
                }
                i += 1;
            }
        }
        for p in &r.params {
            if let Some(a) = arrays.get(i) {
                let bytes = crate::webaudio::f32_bytes(p);
                crate::webaudio::write_typed(vm, a, &|_| Some(bytes.clone()));
            }
            i += 1;
        }
    });
    Ok(Value::Undefined)
}

/// `N.store(arrays)`: takes the output channels from these
/// `Float32Array`s.
fn n_store(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let arrays = crate::webaudio::js_list(vm, &c.arg(0), 1 << 16)?;
    let data: Vec<Option<Vec<f32>>> = arrays
        .iter()
        .map(|a| crate::webaudio::f32s(vm, a))
        .collect();
    CURRENT.with(|cur| {
        let mut cur = cur.borrow_mut();
        let Some(cur) = cur.as_mut() else { return };
        let mut i = 0;
        for out in &mut cur.outputs {
            for ch in out.iter_mut() {
                if let Some(Some(src)) = data.get(i) {
                    let n = src.len().min(QUANTUM);
                    ch[..n].copy_from_slice(&src[..n]);
                }
                i += 1;
            }
        }
    });
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("rate", 0, n_rate),
    ("frame", 0, n_frame),
    ("register", 2, n_register),
    ("failed", 2, n_failed),
    ("layout", 0, n_layout),
    ("activity", 0, n_activity),
    ("load", 1, n_load),
    ("store", 1, n_store),
    ("setHook", 2, crate::view::n_set_hook),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge(offline: bool) -> (Arc<WorkletBridge>, Arc<Inbox>, Arc<Inbox>) {
        let cluster = Arc::new(Cluster::default());
        let inbox = cluster.new_inbox();
        let parent = cluster.new_inbox();
        let control = WorkerControl::new(&inbox);
        let ctx = rustomium_webaudio::Context::offline(48_000.0, 1, 128, Arc::new(|_| {}));
        let b = Arc::new(WorkletBridge::new(
            &WorkletSpec {
                context: 7,
                sample_rate: 48_000.0,
                offline,
                clock: ctx.clock(),
            },
            inbox.clone(),
            parent.clone(),
            cluster,
            control,
        ));
        (b, inbox, parent)
    }

    fn io_call(b: &WorkletBridge, node: u32) -> (WorkletOutcome, Vec<Vec<Block>>) {
        let inputs = vec![vec![[0.5; QUANTUM]]];
        let p = [1.0f32];
        let params: Vec<&[f32]> = vec![&p];
        let mut outputs = vec![vec![[0.0; QUANTUM]; 2]];
        let mut io = WorkletIo {
            frame: 128,
            inputs: &inputs,
            params: &params,
            outputs: &mut outputs,
        };
        let o = b.process(NodeId(node), &mut io);
        (o, outputs)
    }

    /// A fake scope thread: answers requests by doubling the input.
    fn answer(b: &Arc<WorkletBridge>, delay: Duration) -> std::thread::JoinHandle<()> {
        let b = b.clone();
        std::thread::spawn(move || {
            let r = loop {
                let mut st = b.lock();
                if let Some(r) = st.request.take() {
                    st.running = Some((r.seq, Instant::now()));
                    break r;
                }
                drop(st);
                std::thread::sleep(Duration::from_millis(1));
            };
            std::thread::sleep(delay);
            let x = r.inputs[0][0][0] * 2.0 + r.params[0][0];
            let outputs = r.outputs.iter().map(|&n| vec![[x; QUANTUM]; n]).collect();
            let mut st = b.lock();
            st.running = None;
            st.reply = Some(Reply {
                seq: r.seq,
                outputs,
                outcome: WorkletOutcome::Ran(true),
            });
            drop(st);
            b.answered.notify_all();
        })
    }

    #[test]
    fn answer_in_time_is_played() {
        let (b, _inbox, _) = bridge(false);
        let t = answer(&b, Duration::ZERO);
        let (o, out) = io_call(&b, 3);
        t.join().unwrap();
        assert_eq!(o, WorkletOutcome::Ran(true));
        assert_eq!(out[0][1][5], 2.0);
    }

    #[test]
    fn late_answer_is_silence_and_skips_while_busy() {
        let (b, _inbox, _) = bridge(false);
        let t = answer(&b, REALTIME_WAIT * 4);
        let start = Instant::now();
        let (o, out) = io_call(&b, 3);
        assert!(
            start.elapsed() < REALTIME_WAIT * 3,
            "the render thread waited too long"
        );
        assert_eq!(o, WorkletOutcome::Skipped);
        assert_eq!(out[0][0][0], 0.0);
        // The scope is still running the late quantum: skipped at once.
        std::thread::sleep(Duration::from_millis(5));
        let start = Instant::now();
        assert_eq!(io_call(&b, 3).0, WorkletOutcome::Skipped);
        assert!(start.elapsed() < REALTIME_WAIT);
        t.join().unwrap();
    }

    #[test]
    fn unanswered_request_is_withdrawn() {
        let (b, _inbox, _) = bridge(false);
        assert_eq!(io_call(&b, 3).0, WorkletOutcome::Skipped);
        assert!(b.lock().request.is_none());
    }

    #[test]
    fn failures_and_close() {
        let (b, _inbox, parent) = bridge(false);
        b.lock().known.insert(4);
        b.fail_node(4, ProcessorFailure::message("boom"));
        assert_eq!(io_call(&b, 4).0, WorkletOutcome::Failed);
        assert!(matches!(
            parent.drain().as_slice(),
            [AgentMessage::WebAudio {
                context: 7,
                event: AudioEvent::ProcessorError { node: 4, .. }
            }]
        ));
        b.lock().known.insert(5);
        b.scope_ended("gone");
        assert_eq!(io_call(&b, 5).0, WorkletOutcome::Failed);
        assert!(b.is_closed());
        assert!(!b.push(Control::Remove { node: 5 }));
    }

    #[test]
    fn controls_keep_the_cluster_busy() {
        let (b, inbox, _) = bridge(true);
        assert!(!b.cluster.is_busy());
        assert!(b.push(Control::Remove { node: 1 }));
        // The wake-up message is taken at once; the control stays busy.
        assert_eq!(inbox.drain().len(), 1);
        assert!(b.cluster.is_busy());
        assert!(b.wanted());
        assert_eq!(b.take_controls().len(), 1);
        b.done();
        assert!(!b.cluster.is_busy());
    }
}
