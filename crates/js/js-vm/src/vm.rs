//! The agent: heap, realms, frames, job queue and GC integration.

use crate::value::Raw;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub use oxide_js_gc::{CollectionKind, HeapStats};
use oxide_js_gc::{Handle, Heap, PersistentRoots, RootStack, Tracer};

use crate::compact::ObjView;
use crate::heap::{Cell, DeclEnv, Env, EnvKind, trace_active_frame, trace_raw, trace_value};
use crate::interp::ActiveFrame;
use crate::object::{CallCtx, JsObject, NativeData, NativeFn, ObjectKind, Reaction, RealmId};
use crate::promise::RejectionOperation;
use crate::realm::{Intrinsics, Realm, WellKnownSymbols};
use crate::shape::{ShapeId, Shapes, Slot, attrs};
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, RawValue, Symbol, Value};

/// Why execution was stopped without a catchable exception.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    /// The step budget was exhausted.
    StepLimit,
    /// The heap limit was reached.
    HeapLimit,
    /// [`Vm::interrupt_handle`] was set.
    Interrupted,
}

/// The dense elements of an Array, for the built-ins' packed fast paths
/// (see [`Vm::with_packed_array`]); holes read as `Value::Empty`.
#[derive(Debug)]
pub struct DenseElems<'a> {
    v: &'a mut Vec<RawValue>,
    prims: &'a mut crate::prims::Prims,
}

impl DenseElems<'_> {
    /// Number of elements.
    pub fn len(&self) -> usize {
        self.v.len()
    }

    /// Whether there are no elements.
    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    /// Removes and returns the last element.
    pub fn pop(&mut self) -> Option<Value> {
        let r = self.v.pop()?;
        Some(self.prims.val(&r))
    }

    /// Appends `values`.
    pub fn extend_from_slice(&mut self, values: &[Value]) {
        self.v.reserve(values.len());
        for x in values {
            let r = self.prims.raw_heap(x);
            self.v.push(r);
        }
    }

    /// Removes and returns element `i` (shifting the rest down).
    pub fn remove(&mut self, i: usize) -> Value {
        let r = self.v.remove(i);
        self.prims.val(&r)
    }

    /// Replaces the elements in `range` by `items`; returns the removed
    /// ones.
    pub fn splice(&mut self, range: std::ops::Range<usize>, items: &[Value]) -> Vec<Value> {
        let new: Vec<RawValue> = items.iter().map(|x| self.prims.raw_heap(x)).collect();
        let removed: Vec<RawValue> = self.v.splice(range, new).collect();
        removed.iter().map(|r| self.prims.val(r)).collect()
    }
}

/// A piece of a new Array (see [`Vm::new_array_from_parts`]).
#[derive(Debug, Clone)]
pub enum ArrayPart<'a> {
    /// The dense elements `range` of an object with dense elements (holes
    /// stay holes).
    Dense(ObjRef, std::ops::Range<usize>),
    /// This many holes.
    Holes(usize),
    /// One value.
    Value(&'a Value),
}

/// An abrupt completion propagating through Rust code.
#[derive(Debug, Clone)]
pub enum Throw {
    /// A thrown JS value (catchable).
    Value(Value),
    /// Termination (not catchable by scripts).
    Halt(Halt),
}

/// Result of an operation that may throw.
pub type JsResult<T> = Result<T, Throw>;

/// Code that is about to be generated from data (see
/// [`Vm::code_generation_hook`]).
#[derive(Debug, Clone, Copy)]
pub enum CodeGeneration<'a> {
    /// The source given to `eval()`; whether as a value of
    /// [`Vm::code_like_hook`].
    Eval(&'a JsStr, bool),
    /// The source `Function()` and the like put together; whether all of it
    /// was given as such values.
    Function(&'a str, bool),
    /// The bytes of a WebAssembly module.
    Wasm,
}

/// Decides whether a realm may compile a string (see [`CodeGeneration`]).
pub type CodeGenerationHook = fn(&mut Vm, RealmId, CodeGeneration<'_>) -> JsResult<()>;

/// Native error constructors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorType {
    /// `Error`
    Error,
    /// `TypeError`
    Type,
    /// `RangeError`
    Range,
    /// `ReferenceError`
    Reference,
    /// `SyntaxError`
    Syntax,
    /// `EvalError`
    Eval,
    /// `URIError`
    Uri,
}

/// A pending job ([§9.5 Jobs](https://tc39.es/ecma262/#sec-jobs)).
#[derive(Debug, Clone)]
pub enum Job {
    /// NewPromiseReactionJob.
    Reaction {
        /// The reaction.
        reaction: Reaction,
        /// Settlement value.
        argument: Value,
    },
    /// NewPromiseResolveThenableJob.
    ResolveThenable {
        /// Promise to resolve.
        promise: Value,
        /// The thenable.
        thenable: Value,
        /// Its `then` method.
        then: Value,
    },
    /// A job queued while the host's continuation data was set: runs
    /// with it ([`Vm::continuation_data`]).
    InContext {
        /// The job.
        job: Box<Job>,
        /// The continuation data.
        context: Value,
    },
    /// A host callback.
    Callback {
        /// Function.
        f: Value,
        /// Arguments.
        args: Vec<Value>,
    },
}

/// Host hooks.
#[derive(Clone, Copy)]
pub struct HostHooks {
    /// Installs the built-ins into a new realm (called by [`Vm::create_realm`]).
    pub init_realm: fn(&mut Vm, RealmId),
    /// Called for `print(…)` output and similar host logging.
    pub print: Option<fn(&mut Vm, &str)>,
}

impl std::fmt::Debug for HostHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostHooks")
    }
}

/// Marks what a queued job holds.
pub(crate) fn trace_job(j: &Job, t: &mut Tracer) {
    match j {
        Job::Reaction { reaction, argument } => {
            trace_value(argument, t);
            trace_value(&reaction.context, t);
            if let Some(h) = &reaction.handler {
                trace_value(h, t);
            }
            if let Some((a, b, c)) = &reaction.capability {
                trace_value(a, t);
                trace_value(b, t);
                trace_value(c, t);
            }
        }
        Job::ResolveThenable {
            promise,
            thenable,
            then,
        } => {
            trace_value(promise, t);
            trace_value(thenable, t);
            trace_value(then, t);
        }
        Job::Callback { f, args } => {
            trace_value(f, t);
            for a in args {
                trace_value(a, t);
            }
        }
        Job::InContext { job, context } => {
            trace_value(context, t);
            trace_job(job, t);
        }
    }
}

fn no_init(_: &mut Vm, _: RealmId) {}

/// Marks values (and reports external ids) on behalf of [`GcHooks`].
pub struct GcMarker<'a> {
    pub(crate) tracer: &'a mut oxide_js_gc::Tracer,
    /// Diagnostics ([`Vm::retention`]): the names given with
    /// [`GcMarker::section`] and how much had been marked before each.
    pub(crate) sections: Option<&'a mut Vec<(&'static str, (usize, usize))>>,
}

impl std::fmt::Debug for GcMarker<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GcMarker")
    }
}

impl GcMarker<'_> {
    /// Whether this is a minor collection: only objects allocated since the
    /// previous collection are traced (and may be freed); older ones count
    /// as reachable. Host objects with an external id
    /// ([`crate::object::HostData::external`]) allocated since then are
    /// kept alive by minor collections whatever refers to them.
    pub fn is_minor(&self) -> bool {
        self.tracer.is_minor()
    }

    /// Marks a value as reachable.
    pub fn mark(&mut self, v: &Value) {
        trace_value(v, self.tracer);
    }

    /// Marks an object as reachable.
    pub fn mark_object(&mut self, o: ObjRef) {
        self.tracer.mark(o.0);
    }

    /// Reports an external id as reachable (it is passed back to
    /// [`GcHooks::trace_external`]).
    pub fn external(&mut self, id: u64) {
        self.tracer.external(id);
    }

    /// Names the roots marked from here on (until the next call), for the
    /// retaining paths of [`Vm::retention`]: "timers", "listeners of
    /// window 3", … Free during collections.
    #[inline]
    pub fn section(&mut self, name: &'static str) {
        if let Some(s) = self.sections.as_deref_mut() {
            s.push((name, self.tracer.pending()));
        }
    }

    /// Whether this marking is a retention walk ([`Vm::retention`]), not a
    /// collection: the embedder may mark its roots kind by kind, with a
    /// [`GcMarker::section`] before each, so that paths name them.
    #[inline]
    pub fn is_diagnostic(&self) -> bool {
        self.sections.is_some()
    }

    /// Reports `units` of tracing work done by the embedder (for example
    /// one per external object visited). Minor collections with much such
    /// work get a larger nursery, so that it is done less often.
    pub fn add_work(&mut self, units: usize) {
        self.tracer.add_work(units);
    }
}

/// Embedder hooks into garbage collection (installed in [`Vm::gc_hooks`]).
///
/// A collection marks the VM's roots plus [`GcHooks::roots`], then
/// repeatedly hands the external ids reported by marked host objects
/// ([`crate::HostData::external`]) to [`GcHooks::trace_external`] until no new
/// ones appear, sweeps, and finally calls [`GcHooks::after_collection`].
///
/// Minor collections ([`GcMarker::is_minor`], run at the VM's own
/// safepoints, never by [`Vm::collect_garbage`]) do the same but trace only
/// young objects: objects that survived a collection count as reachable
/// and their external ids are not reported again. They also keep every
/// young host object with an external id. An embedder whose external
/// objects keep JS values alive must therefore hold those values either in
/// such host objects (wrappers) or in objects reachable from
/// [`GcHooks::roots`] during minor collections.
pub trait GcHooks: std::fmt::Debug {
    /// Whether a collection may run now. Returning false skips it (the next
    /// safepoint tries again).
    fn can_collect(&self) -> bool {
        true
    }
    /// Marks extra roots held by the embedder.
    fn roots(&mut self, marker: &mut GcMarker<'_>);
    /// Called with external ids reported by newly marked host objects (each
    /// id may be reported more than once). Mark what they keep alive.
    fn trace_external(&mut self, ids: &[u64], marker: &mut GcMarker<'_>);
    /// Called after sweeping. `is_live` tells whether an object survived.
    fn after_collection(&mut self, is_live: &dyn Fn(ObjRef) -> bool);
    /// Describes the external object `id` for diagnostics (the retaining
    /// paths of [`Vm::retention`]).
    fn describe_external(&self, _id: u64) -> String {
        String::new()
    }
    /// One line about the embedder's objects (how many exist), for the
    /// per-collection line of `OXJS_GC_RETAIN`.
    fn describe_state(&self) -> String {
        String::new()
    }
}

/// Property keys used often by the VM.
#[derive(Debug, Clone)]
pub(crate) struct CommonKeys {
    pub length: PropertyKey,
    pub name: PropertyKey,
    pub prototype: PropertyKey,
    pub constructor: PropertyKey,
    pub caller: PropertyKey,
    pub arguments: PropertyKey,
    pub value: PropertyKey,
    pub done: PropertyKey,
    pub next: PropertyKey,
    pub enumerable: PropertyKey,
    pub configurable: PropertyKey,
    pub writable: PropertyKey,
    pub get: PropertyKey,
    pub set: PropertyKey,
}

impl Default for CommonKeys {
    fn default() -> Self {
        CommonKeys {
            length: PropertyKey::from_static("length"),
            name: PropertyKey::from_static("name"),
            prototype: PropertyKey::from_static("prototype"),
            constructor: PropertyKey::from_static("constructor"),
            caller: PropertyKey::from_static("caller"),
            arguments: PropertyKey::from_static("arguments"),
            value: PropertyKey::from_static("value"),
            done: PropertyKey::from_static("done"),
            next: PropertyKey::from_static("next"),
            enumerable: PropertyKey::from_static("enumerable"),
            configurable: PropertyKey::from_static("configurable"),
            writable: PropertyKey::from_static("writable"),
            get: PropertyKey::from_static("get"),
            set: PropertyKey::from_static("set"),
        }
    }
}

/// Strings the VM returns often, built once per VM: returning one costs a
/// reference count instead of an allocation (`typeof`, ToString of
/// `true` / `false` / `null` / `undefined`, `Object.prototype.toString`).
#[derive(Debug)]
pub(crate) struct CommonStrs {
    /// The results of `typeof`, in the order of [`TYPEOF_NAMES`].
    pub type_names: [JsStr; 8],
    /// Their pinned entries of the primitive table (entered on first use).
    pub type_raws: Option<[RawValue; 8]>,
    pub true_: JsStr,
    pub false_: JsStr,
    pub null: JsStr,
    /// `[object <tag>]` for the built-in tags of [`OBJECT_TAGS`].
    pub object_tags: [JsStr; OBJECT_TAGS.len()],
}

/// The results of `typeof` (the baseline JIT's constant pools hold the first
/// seven, which are those of primitives, in this order).
pub const TYPEOF_NAMES: [&str; 8] = [
    "undefined",
    "object",
    "boolean",
    "number",
    "string",
    "symbol",
    "bigint",
    "function",
];

/// The built-in tags `Object.prototype.toString` answers without building a
/// string (see [`Vm::object_tag_string`]).
const OBJECT_TAGS: [&str; 12] = [
    "Object",
    "Array",
    "Function",
    "Undefined",
    "Null",
    "Arguments",
    "Error",
    "Boolean",
    "Number",
    "String",
    "Date",
    "RegExp",
];

impl Default for CommonStrs {
    fn default() -> Self {
        CommonStrs {
            type_names: TYPEOF_NAMES.map(JsStr::from),
            type_raws: None,
            true_: JsStr::from("true"),
            false_: JsStr::from("false"),
            null: JsStr::from("null"),
            object_tags: OBJECT_TAGS.map(|t| JsStr::from(format!("[object {t}]").as_str())),
        }
    }
}

/// One ECMAScript agent.
pub struct Vm {
    pub(crate) heap: Heap<Cell>,
    /// Hidden classes.
    pub shapes: Shapes,
    /// All realms (never freed).
    pub realms: Vec<Realm>,
    /// The current realm.
    pub realm: RealmId,
    pub(crate) frames: Vec<ActiveFrame>,
    /// Arguments and registers of the active frames (see `interp`).
    pub(crate) stack: Vec<RawValue>,
    /// The accumulator of the executing frame.
    pub(crate) acc: RawValue,
    /// The strings, symbols and BigInts raw values refer to.
    /// Reusable argument vectors for native calls.
    pub(crate) arg_pool: Vec<Vec<Value>>,
    pub(crate) roots: RootStack<Value>,
    /// Long-lived embedder roots.
    pub persistent: PersistentRoots<Value>,
    pub(crate) jobs: VecDeque<Job>,
    /// The host's continuation data (HTML's "continuation preserved
    /// embedder data", e.g. the scheduling state of `scheduler.yield()`):
    /// promise reactions and host jobs keep the value it has when they are
    /// created and run with it. `undefined` when unset.
    pub continuation_data: Value,
    /// `[[KeptAlive]]`: WeakRef targets created or dereferenced by the
    /// current job, strong until [`Vm::clear_kept_objects`].
    pub(crate) kept_objects: Vec<Value>,
    /// FinalizationRegistries with collected targets, waiting for their
    /// cleanup task ([`Vm::run_finalization_cleanup`]). Weak: a registry
    /// that dies before its task runs is dropped, and its callback never
    /// called (as in V8; the spec does not promise the call).
    pub(crate) finalization_queue: VecDeque<ObjRef>,
    /// Well-known symbols.
    pub symbols: WellKnownSymbols,
    /// Property keys the VM uses often (built once).
    pub(crate) keys: CommonKeys,
    /// Strings the VM returns often (built once).
    pub(crate) strs: CommonStrs,
    /// Shapes of fresh closures: `(length, name)`, `(length, name,
    /// prototype)` and of their prototype objects `(constructor)`.
    pub(crate) closure_shapes: Option<(ShapeId, ShapeId, ShapeId)>,
    /// Shape of closures whose `prototype` object is not created yet: the
    /// properties `(length, name)` like a plain closure, but a distinct
    /// shape (see `Vm::proto_pending`). `ShapeId::MAX` until created.
    pub(crate) lazy_proto_shape: ShapeId,
    /// Like `lazy_proto_shape`, for sloppy ordinary functions, whose own
    /// `arguments` and `caller` properties are pending too (see
    /// `Vm::proto_pending`). `ShapeId::MAX` until created.
    pub(crate) lazy_sloppy_shape: ShapeId,
    /// Shapes of materialized sloppy functions: `(length, name,
    /// arguments)`, `(.., caller)` and `(.., prototype)`.
    pub(crate) sloppy_shapes: (ShapeId, ShapeId, ShapeId),
    /// Shapes of unmapped / mapped arguments objects (learned from the
    /// first one created).
    pub(crate) arguments_shapes: [Option<ShapeId>; 2],
    /// `instanceof`: a function shape without an own `@@hasInstance` and
    /// the %Function.prototype% its functions inherit the default one from
    /// (non-writable, non-configurable), see `Vm::instance_of`.
    pub(crate) has_instance_default: Option<(ShapeId, ObjRef)>,
    /// `instanceof`: function shapes whose own `@@hasInstance` is absent
    /// (checked as for `has_instance_default`) with the slot of their
    /// `prototype` data property, so that `Vm::instance_of_cached` reads
    /// it in place; `ShapeId::MAX`: a free entry. Filled in turn.
    pub(crate) instanceof_slots: [(ShapeId, u32); 4],
    pub(crate) instanceof_next: u8,
    /// Shape of iterator result objects `{value, done}`.
    pub(crate) iter_result_shape: Option<ShapeId>,
    /// The megamorphic property cache (see `ic`; allocated on first use).
    pub(crate) mega: Vec<crate::ic::MegaEntry>,
    /// The megamorphic cache of keyed loads with string keys (see
    /// `Vm::keyed_site_load`; allocated on first use).
    pub(crate) keyed_mega: Vec<crate::ic::MegaEntry>,
    /// The prototype chains extended inline-cache sites guard on (see
    /// `ic`).
    pub(crate) ic_chains: crate::ic::IcChains,
    /// Where `Vm::array_iteration_is_builtin` found the two methods it
    /// checks last time: `Array.prototype` (its bits), then the layout
    /// guard and position of its `@@iterator`, then those of `next` in
    /// `%ArrayIteratorPrototype%`. All zero: nothing.
    pub(crate) array_iter_cache: std::cell::Cell<[u64; 3]>,
    /// The `Symbol.for` registry.
    pub symbol_registry: HashMap<JsStr, Symbol>,
    /// Output of the host `print` function.
    pub printed: Vec<String>,
    /// Remaining steps before [`Halt::StepLimit`] (`u64::MAX` = unlimited).
    pub steps_left: u64,
    pub(crate) interrupt: Arc<AtomicBool>,
    /// The opt-in sampling profiler (see [`Vm::enable_profiler`]).
    pub(crate) profiler: Option<Box<crate::stack::Profiler>>,
    pub(crate) stack_base: usize,
    /// Maximum native stack (bytes) used by nested calls before a
    /// RangeError.
    pub stack_limit: usize,
    /// Maximum interpreter frames.
    pub max_frames: usize,
    /// Host hooks.
    pub hooks: HostHooks,
    /// Module records.
    pub modules: Vec<crate::module::ModuleRecord>,
    /// Scripts (for `[[ScriptOrModule]]` of dynamic import).
    pub scripts: Vec<crate::module::ScriptRecord>,
    /// Module loader: maps (referrer path, specifier) to source text.
    pub module_loader: Option<crate::module::ModuleLoader>,
    /// Lets an `import()` wait until the host has its module graph.
    pub import_gate: Option<crate::module::ImportGate>,
    /// The `import()`s that do.
    pub(crate) waiting_imports: Vec<crate::module::WaitingImport>,
    pub(crate) import_seq: u64,
    /// Refuses `import()` (it is not available in service workers).
    pub no_dynamic_import: bool,
    pub(crate) gc_count: usize,
    /// Collection pause times.
    pub(crate) gc_pauses: GcPauseStats,
    /// Phases of the last collection in ns (`OXJS_EVENT_LOG`): marking
    /// (with the weak fix-point), sweeping, and the weak containers.
    /// Also the start of the buffer pools' cycle (part of the sweep).
    gc_phase_ns: [u64; 4],
    /// Parts of the marking phase of the last collection in ns
    /// (`OXJS_EVENT_LOG`): roots, draining what they reach, the weak and
    /// external fix-point, the primitive table.
    gc_mark_ns: [u64; 4],
    /// Parts of the weak and external fix-point of the last collection in
    /// ns (`OXJS_EVENT_LOG`): detached realms, external references, weak
    /// maps (each with the marking it led to).
    gc_fix_ns: [u64; 3],
    /// Full collections mark incrementally once this many old cells are
    /// live (`None`: never; see [`Vm::set_gc_incremental`]).
    gc_incremental: Option<usize>,
    /// The incremental collection in progress (marking or lazy sweep):
    /// its next step waits for this instant, so that the program runs at
    /// least as long as each step took.
    gc_step_next: Option<std::time::Instant>,
    /// The incremental marking found no gray cell: its next step ends it.
    gc_marked: bool,
    /// The embedder ends the incremental marking in progress itself, at a
    /// point of its choice ([`Vm::start_full_collection`]): the safepoints
    /// only end it once the program allocated too much.
    gc_hold_end: bool,
    /// Cells allocated since the marking started (see
    /// `Heap::marking_allocated`) past which a marking that is done ends
    /// at a safepoint even though the embedder wanted to end it.
    gc_hold_cells: usize,
    /// [`Vm::gc_idle_step`] is running (names its steps in the event log).
    gc_idle: bool,
    /// Steps and their time since the incremental collection in progress
    /// started (`OXJS_EVENT_LOG`).
    gc_steps: (u32, u64),
    /// Event log: what asked for the next collection (the safepoint's
    /// trigger, or the embedder's reason for an explicit one, see
    /// [`Vm::note_gc_reason`]).
    gc_ev_reason: &'static str,
    /// Old cells when the incremental marking in progress started.
    gc_incremental_start_old: usize,
    /// Detached realms the incremental marking in progress traced (see
    /// `Vm::gc_mark_detached_realms`).
    gc_inc_realms: Vec<bool>,
    /// Parts of the last lazy sweep step in ns (`OXJS_EVENT_LOG`).
    gc_step_parts: [u64; 5],
    /// Objects realm setup built in dictionary mode, to go back to shaped
    /// mode when it ends (see [`Vm::begin_building`]).
    pub(crate) built: Vec<ObjRef>,
    /// Whether minor collections are verified (see [`Vm::set_gc_verify`]).
    pub(crate) gc_verify: bool,
    /// Whether compact objects are allocated (see [`Vm::set_compact`]).
    pub(crate) compact_on: bool,
    /// Counters of compact objects.
    pub(crate) compact_counters: crate::compact::CompactCounters,
    /// Receiver sizing per prototype (see `Vm::new_receiver`).
    pub(crate) recv_sizes: crate::compact::RecvSizes,
    /// Moves on whenever a capacity `recv_sizes` gives may change (the
    /// receiver sites' caches check it).
    pub(crate) recv_epoch: u32,
    /// Shapes known to have no `length` key (`Vm::typed_length_fast`;
    /// shape ids are never reused), direct-mapped by the id's low bits.
    pub(crate) no_length_shapes: [crate::shape::ShapeId; 8],
    /// What [`Vm::obj_for_kind`] answers for a compact object: an ordinary
    /// object (only its kind is meaningful).
    pub(crate) kind_template: JsObject,
    /// Arbitrary host data keyed by name (e.g. the test262 `$262` agent).
    pub host_data: HashMap<&'static str, Value>,
    /// Called by [`Vm::run_jobs`] once the job queue is empty (`true`)
    /// and, without blocking, every 256 jobs (`false`): a host with work
    /// that is not a promise job (timers, `Atomics.waitAsync` waiters woken
    /// by other agents) runs or queues it there and answers whether it did;
    /// with `true` it may block until such work is due. `None` (default):
    /// `run_jobs` returns when the queue is empty.
    pub idle_hook: Option<fn(&mut Vm, bool) -> JsResult<bool>>,
    /// Asked before a string is compiled (`eval`, `Function`) or bytes are
    /// ([`CodeGeneration::Wasm`]) for the given realm: an exception refuses
    /// it (HostEnsureCanCompileStrings, HostEnsureCanCompileWasmBytes).
    /// Scripts the embedder runs itself are not asked about. `None`
    /// (default): everything may be compiled.
    pub code_generation_hook: Option<CodeGenerationHook>,
    /// The code an object given to `eval` or `Function` stands for
    /// (HostGetCodeForEval), if it does. `None` (default): none does.
    pub code_like_hook: Option<fn(&mut Vm, &Value) -> Option<JsStr>>,
    /// Allocates the zeroed memory of a fixed-length `SharedArrayBuffer`
    /// of the given length so that other agents can map it (see
    /// [`ExternalBytes::share`](crate::object::ExternalBytes::share)).
    /// `None` (default): such buffers live in this agent only.
    pub shared_memory: Option<fn(usize) -> Box<dyn crate::object::ExternalBytes>>,
    /// Path used as the referrer for `import()` in scripts.
    pub script_path: String,
    /// Where in that file (line and column, from 1) the text of the next script
    /// to run starts: an inline script (see [`Vm::script_location`]).
    pub script_start: Option<(u32, u32)>,
    /// Scripts and modules whose path starts with this prefix implement
    /// built-ins in JavaScript (an embedder's platform APIs): their
    /// functions read as `function name() { [native code] }` through
    /// `Function.prototype.toString` and their frames are left out of stack
    /// traces, as for functions implemented natively (V8 shows neither for
    /// Blink's bindings).
    pub builtin_script_prefix: Option<std::rc::Rc<str>>,
    /// Where script code ran (`path:line:col` of the innermost frame not
    /// of a built-in script) when it was last stopped by the step budget or
    /// an interrupt: embedders name it in their slow-script reports.
    pub halt_location: Option<String>,
    /// Maximum live heap cells before [`Halt::HeapLimit`].
    pub heap_limit: Option<usize>,
    /// Embedder GC hooks (tracing of data outside the heap).
    pub gc_hooks: Option<Box<dyn GcHooks>>,
    /// Arbitrary embedder state, reachable from native functions (see
    /// [`Vm::embedder`]).
    pub embedder: Option<std::rc::Rc<dyn std::any::Any>>,
    /// Stack trace captured where a value without `[[ErrorData]]` was last
    /// thrown by a `throw` statement (for hosts reporting uncaught
    /// exceptions).
    pub last_throw_stack: Option<Box<crate::stack::ErrorStack>>,
    /// Private name under which the `stack` value of an object is kept when
    /// it is not in `[[ErrorData]]`: a value assigned to `error.stack`, or
    /// the trace `Error.captureStackTrace` gave an ordinary object (V8's
    /// `error_stack_symbol`).
    pub(crate) stack_private: Symbol,
    /// Whether promises rejected without a handler are recorded (see
    /// [`Vm::take_unhandled_rejections`]). Off by default.
    pub track_rejections: bool,
    /// Rejected promises without a handler, not yet taken by the host, with
    /// the realm that was running.
    pub(crate) unhandled_rejections: Vec<(Value, RealmId)>,
    /// Asked, with [`Vm::track_rejections`] on, whether to record a promise
    /// that is rejected without a handler, and told of a promise reported
    /// to be so ([`Vm::mark_rejection_reported`]) that gets one.
    pub rejection_hook: Option<fn(&mut Vm, ObjRef, RejectionOperation) -> bool>,
    /// `OXJS_GC_RETAIN`: the detached realms whose retaining path was
    /// printed (see [`crate::retain`]).
    pub(crate) retain_seen: Vec<RealmId>,
    /// The baseline JIT, if installed (see [`crate::jit`]).
    pub(crate) jit: Option<std::rc::Rc<dyn crate::jit::JitBackend>>,
    /// Calls plus loop iterations before a code block is compiled.
    pub(crate) jit_threshold: u32,
    /// An exception raised while compiled code ran (see `jit::EXIT_THROW`).
    pub(crate) jit_pending: Option<Throw>,
    /// Root-stack mark of the interpreter activation running compiled code.
    pub(crate) jit_roots_mark: usize,
    /// Instructions compiled code may still run before its next safepoint
    /// (shared by all compiled activations, see [`Vm::jit_budget`]).
    pub(crate) jit_budget: i64,
    /// The value of `jit_budget` at the last safepoint.
    pub(crate) jit_quantum: i64,
    /// Id of the backend whose compiled code is running (0: none).
    pub(crate) jit_running: u32,
    /// Whether an object with `[[IsHTMLDDA]]` was ever created (see
    /// [`Vm::set_html_dda`]); while false, compiled code may treat every
    /// object as truthy and loosely unequal to `null` / `undefined`.
    pub(crate) html_dda_used: bool,
    /// Compiled scripts, eval code and dynamic functions by source text
    /// (see [`crate::codecache`]).
    pub(crate) code_cache: crate::codecache::CodeCache,
    /// Allocation and collection counters, while they are on (see
    /// [`Vm::set_gc_counters`]).
    pub(crate) gc_counters: Option<Box<crate::gcstats::GcCounters>>,
}

impl std::fmt::Debug for Vm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vm")
            .field("heap", &self.heap)
            .field("realms", &self.realms.len())
            .field("frames", &self.frames.len())
            .finish()
    }
}

#[inline(never)]
pub(crate) fn stack_position() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

impl Default for Vm {
    fn default() -> Self {
        Self::new(HostHooks {
            init_realm: no_init,
            print: None,
        })
    }
}

impl Vm {
    /// Creates an agent with no realms.
    pub fn new(hooks: HostHooks) -> Vm {
        crate::icstats::init();
        // Dead scripts' syntax trees are released between safepoints (see
        // `Vm::release_dead_code`); any agent of the thread drains them.
        oxide_js_bytecode::defer_tree_drops();
        let mut vm = Vm::new_inner(hooks);
        vm.set_gc_incremental(Some(GC_INCREMENTAL_MIN));
        if env_flag("OXJS_GC_GENERATIONAL") == Some(false) {
            vm.set_gc_generational(false);
        }
        if env_flag("OXJS_GC_VERIFY") == Some(true) {
            vm.set_gc_verify(true);
        }
        match std::env::var("OXJS_GC_INCREMENTAL")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("0" | "off" | "false") => vm.set_gc_incremental(None),
            Some(v) => {
                if let Ok(n) = v.parse() {
                    vm.set_gc_incremental(Some(n));
                }
            }
            None => {}
        }
        if let Some(n) = std::env::var("OXJS_GC_NURSERY")
            .ok()
            .and_then(|v| v.trim().parse().ok())
        {
            vm.set_gc_nursery(Some(n));
        }
        if gc_stats_level() >= 2 {
            vm.set_gc_counters(true);
        }
        if env_flag("OXJS_COMPACT") == Some(true) {
            vm.set_compact(true);
        }
        vm
    }

    fn new_inner(hooks: HostHooks) -> Vm {
        Vm {
            heap: Heap::new(),
            shapes: Shapes::default(),
            realms: Vec::new(),
            realm: 0,
            frames: Vec::new(),
            stack: Vec::new(),
            acc: RawValue::Undefined,
            arg_pool: Vec::new(),
            roots: RootStack::default(),
            persistent: PersistentRoots::default(),
            jobs: VecDeque::new(),
            continuation_data: Value::Undefined,
            kept_objects: Vec::new(),
            finalization_queue: VecDeque::new(),
            symbols: WellKnownSymbols::default(),
            keys: CommonKeys::default(),
            strs: CommonStrs::default(),
            closure_shapes: None,
            lazy_proto_shape: ShapeId::MAX,
            lazy_sloppy_shape: ShapeId::MAX,
            sloppy_shapes: (ShapeId::MAX, ShapeId::MAX, ShapeId::MAX),
            arguments_shapes: [None; 2],
            has_instance_default: None,
            instanceof_slots: [(ShapeId::MAX, 0); 4],
            instanceof_next: 0,
            iter_result_shape: None,
            mega: Vec::new(),
            keyed_mega: Vec::new(),
            ic_chains: crate::ic::IcChains::default(),
            array_iter_cache: std::cell::Cell::new([0; 3]),
            symbol_registry: HashMap::new(),
            printed: Vec::new(),
            steps_left: u64::MAX,
            interrupt: Arc::new(AtomicBool::new(false)),
            profiler: None,
            stack_base: stack_position(),
            stack_limit: 4 * 1024 * 1024,
            max_frames: 20_000,
            hooks,
            modules: Vec::new(),
            scripts: Vec::new(),
            module_loader: None,
            import_gate: None,
            waiting_imports: Vec::new(),
            import_seq: 0,
            no_dynamic_import: false,
            gc_count: 0,
            gc_pauses: GcPauseStats::default(),
            gc_phase_ns: [0; 4],
            gc_mark_ns: [0; 4],
            gc_fix_ns: [0; 3],
            gc_incremental: None,
            gc_step_next: None,
            gc_marked: false,
            gc_hold_end: false,
            gc_hold_cells: usize::MAX,
            gc_idle: false,
            gc_steps: (0, 0),
            gc_ev_reason: "",
            gc_incremental_start_old: 0,
            gc_step_parts: [0; 5],
            gc_inc_realms: Vec::new(),
            built: Vec::new(),
            gc_verify: false,
            compact_on: false,
            compact_counters: Default::default(),
            recv_sizes: Default::default(),
            recv_epoch: 0,
            no_length_shapes: [crate::shape::ShapeId::MAX; 8],
            kind_template: JsObject::new(None, ObjectKind::Ordinary),
            host_data: HashMap::new(),
            idle_hook: None,
            code_generation_hook: None,
            code_like_hook: None,
            shared_memory: None,
            script_path: String::new(),
            script_start: None,
            builtin_script_prefix: None,
            halt_location: None,
            heap_limit: None,
            gc_hooks: None,
            embedder: None,
            last_throw_stack: None,
            stack_private: Symbol::new_private(JsStr::from("stack")),
            track_rejections: false,
            unhandled_rejections: Vec::new(),
            rejection_hook: None,
            retain_seen: Vec::new(),
            jit: None,
            jit_threshold: crate::jit::DEFAULT_THRESHOLD,
            jit_pending: None,
            jit_roots_mark: 0,
            html_dda_used: false,
            code_cache: crate::codecache::CodeCache::new(),
            gc_counters: None,
            jit_budget: i64::from(crate::interp::QUANTUM),
            jit_quantum: i64::from(crate::interp::QUANTUM),
            jit_running: 0,
        }
    }

    /// The embedder state, if it is a `T`.
    pub fn embedder<T: 'static>(&self) -> Option<std::rc::Rc<T>> {
        self.embedder.clone()?.downcast().ok()
    }

    /// The embedder state, if it is a `T`, borrowed for as long as the VM
    /// is (no reference count is touched; for hot paths).
    pub fn embedder_ref<T: 'static>(&self) -> Option<&T> {
        self.embedder.as_deref()?.downcast_ref()
    }

    /// Whether `r` refers to a live object (not collected, not an
    /// environment).
    pub fn is_live_object(&self, r: ObjRef) -> bool {
        if r.0.is_compact() {
            return self.heap.contains(r.0);
        }
        matches!(self.heap.try_get(r.0), Some(Cell::Object(_)))
    }

    /// Borrows an object, or `None` if `r` is stale (see [`Vm::obj`]).
    pub fn try_obj(&self, r: ObjRef) -> Option<ObjView<'_>> {
        if r.0.is_compact() {
            if !self.heap.contains(r.0) {
                return None;
            }
            return Some(self.obj(r));
        }
        match self.heap.try_get(r.0) {
            Some(Cell::Object(o)) => Some(ObjView::Fat(o)),
            _ => None,
        }
    }

    /// The host data of `o`, if it is a host object.
    pub fn host_data(&self, o: ObjRef) -> Option<&crate::object::HostData> {
        // Compact objects are ordinary.
        match self.heap.try_get(o.0)? {
            Cell::Object(ob) => match &ob.kind {
                ObjectKind::Host(h) => Some(h),
                _ => None,
            },
            Cell::Env(_) => None,
        }
    }

    /// The host data of `o`, mutably.
    pub fn host_data_mut(&mut self, o: ObjRef) -> Option<&mut crate::object::HostData> {
        match self.heap.try_get(o.0) {
            Some(Cell::Object(_)) => {}
            _ => return None,
        }
        match &mut self.obj_mut(o).kind {
            ObjectKind::Host(h) => Some(h),
            _ => None,
        }
    }

    /// A handle that can be set from another thread to stop execution with
    /// [`Halt::Interrupted`].
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.interrupt.clone()
    }

    /// The interrupt flag itself (see [`Vm::interrupt_handle`]), whose
    /// address stays the same for the VM's life: compiled code polls it.
    pub fn interrupt_flag(&self) -> &AtomicBool {
        &self.interrupt
    }

    /// Re-anchors the native stack measurement at the current position.
    pub fn reset_stack_base(&mut self) {
        self.stack_base = stack_position();
    }

    /// Enables GC stress mode (collect at every safepoint).
    pub fn set_gc_stress(&mut self, on: bool) {
        self.heap.set_stress(on);
        self.shapes.prims.set_stress(on);
    }

    /// Sets a maximum number of live heap cells (checked at safepoints).
    pub fn set_heap_limit(&mut self, cells: Option<usize>) {
        self.heap_limit = cells;
    }

    /// Number of live heap cells.
    pub fn heap_live(&self) -> usize {
        // Compact objects count as cells: those that survived the last
        // collection and those allocated since.
        let c = self.heap.compact().stats();
        self.heap.stats().live + c.live_cells + c.allocated_since_gc
    }

    /// Turns the cache of compiled code (scripts, `eval` code and dynamic
    /// functions with the same source text reuse their bytecode) on or
    /// off; it is on unless the environment variable `OXJS_CODE_CACHE` is
    /// `0`.
    pub fn set_code_cache(&mut self, on: bool) {
        self.code_cache.set_enabled(on);
    }

    /// How many scripts, `eval` calls and dynamic functions reused cached
    /// code (see [`Vm::set_code_cache`]).
    pub fn code_cache_hits(&self) -> u64 {
        self.code_cache.hits()
    }

    /// Number of garbage collections so far.
    pub fn heap_collections(&self) -> usize {
        self.heap.stats().collections
    }

    /// Number of heap cells allocated since the last collection.
    pub fn heap_allocated_since_gc(&self) -> usize {
        self.heap.stats().allocated_since_gc
    }

    /// The number of realms that are alive (not freed after
    /// [`Vm::detach_realm`]).
    pub fn live_realm_count(&self) -> usize {
        self.realms.iter().filter(|r| !r.dead).count()
    }

    /// The host no longer uses realm `id` (a discarded window): its global
    /// object, intrinsics and modules stop being roots of full
    /// collections. The realm stays alive while anything reachable refers
    /// to it: every marked cell that stores a realm id reports it (closures,
    /// built-in functions, global environments, suspended generator and
    /// async frames, module namespaces through their module), as do running
    /// frames, the current realm, and objects inheriting from its
    /// `Object.prototype`/`Function.prototype` or holding its global. The
    /// first full collection that finds none of these frees it, so a freed
    /// realm can never be reached again.
    pub fn detach_realm(&mut self, id: RealmId) {
        if let Some(r) = self.realms.get_mut(id as usize) {
            r.detached = true;
        }
    }

    /// Whether realm `id` exists and was not freed after being detached.
    pub fn is_realm_alive(&self, id: RealmId) -> bool {
        self.realms.get(id as usize).is_some_and(|r| !r.dead)
    }

    /// Heap statistics (live cells, collections, allocation counts).
    pub fn heap_stats(&self) -> HeapStats {
        self.heap.stats()
    }

    /// Enables or disables generational collection (on unless the
    /// environment variable `OXJS_GC_GENERATIONAL` is `0`). Disabled, every
    /// collection marks and sweeps the whole heap.
    pub fn set_gc_generational(&mut self, on: bool) {
        self.heap.set_generational(on);
    }

    /// Whether generational collection is enabled.
    pub fn gc_generational(&self) -> bool {
        self.heap.generational()
    }

    /// Enables or disables GC verification (on if the environment variable
    /// `OXJS_GC_VERIFY` is `1`): after every minor collection a full
    /// marking pass checks that no reachable object was freed, and panics
    /// otherwise. Slow; for tests.
    pub fn set_gc_verify(&mut self, on: bool) {
        self.gc_verify = on;
        self.heap.set_verify(on);
        // Every full collection is incremental then, in small steps, and
        // verified too.
        if on {
            self.set_gc_incremental(Some(0));
        }
    }

    /// Sets the live old cells from which full collections are incremental
    /// (`None`: never; the environment variable `OXJS_GC_INCREMENTAL` sets
    /// it, `0` turning it off; 64 Ki by default, 0 under verification):
    /// marking runs in steps of about 1.5 ms at safepoints between a short
    /// first pause (the roots) and a last one, with the program running at
    /// least as long as each step. Only generational heaps.
    pub fn set_gc_incremental(&mut self, min_old_cells: Option<usize>) {
        self.gc_incremental = min_old_cells;
        // Minor collections stay short too.
        let cap = std::env::var("OXJS_GC_YOUNG_CAP")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(GC_YOUNG_CAP);
        self.heap.set_young_cap(min_old_cells.map(|_| cap));
    }

    /// Fixes the number of objects allocated between minor collections
    /// (`None`: adaptive, the default; the environment variable
    /// `OXJS_GC_NURSERY` sets it). Small values make minor collections
    /// frequent, for tests.
    pub fn set_gc_nursery(&mut self, cells: Option<usize>) {
        self.heap.set_nursery(cells);
    }

    /// Pause times of the collections so far.
    pub fn gc_pause_stats(&self) -> GcPauseStats {
        self.gc_pauses
    }

    // ------------------------------------------------------------ heap

    /// Allocates an object. In native code the new object is rooted until
    /// the native call returns.
    pub fn alloc(&mut self, mut obj: JsObject) -> ObjRef {
        // The shape implies the prototype (`docs/design-jsir.md` §15).
        let heap = &self.heap;
        obj.props.rebase(&mut self.shapes, obj.proto, || {
            obj.proto.is_some_and(|p| heap.is_old(p.0))
        });
        // Moved into its cell once (`alloc` would copy it twice more).
        let h = self.heap.alloc_with(move || Cell::Object(obj));
        self.allocated(h)
    }

    /// Sets the `[[Prototype]]` of object `o` to `proto`, with none of the
    /// checks of `[[SetPrototypeOf]]` (see
    /// [`Vm::ordinary_set_prototype_of`]): for built-ins and embedders
    /// that set up objects. The object moves to the shape for its new
    /// prototype (the shape implies the prototype; `docs/design-jsir.md`
    /// §15), so every inline cache that guards on its old shape misses.
    /// For the shape table's guards this is part of setting up the object,
    /// like an allocation with that prototype; `[[SetPrototypeOf]]` goes
    /// through [`Vm::ordinary_set_prototype_of`], under the churn guard.
    pub fn set_proto_raw(&mut self, o: ObjRef, proto: Option<ObjRef>) {
        self.set_proto_of(o, proto, false);
    }

    /// [`Vm::set_proto_raw`]; `churn`: a change by `[[SetPrototypeOf]]`
    /// (see `PropertyMap::set_proto`).
    pub(crate) fn set_proto_of(&mut self, o: ObjRef, proto: Option<ObjRef>, churn: bool) {
        let old = proto.is_some_and(|p| self.heap.is_old(p.0));
        let h = self.fat_mut(o);
        let Vm { heap, shapes, .. } = self;
        match heap.get_mut(h) {
            Cell::Object(ob) => {
                if ob.proto != proto {
                    ob.proto = proto;
                    ob.props.set_proto(shapes, proto, churn, || old);
                }
            }
            Cell::Env(_) => unreachable!("object handle refers to an environment"),
        }
    }

    /// The second half of SetIntegrityLevel (the properties; the object
    /// is already not extensible) for an ordinary object that stays in
    /// shaped mode (see `PropertyMap::restrict`); `false` (nothing done)
    /// for any other.
    pub fn restrict_plain(&mut self, o: ObjRef, frozen: bool) -> bool {
        if !matches!(self.obj_for_kind(o).kind, ObjectKind::Ordinary) {
            return false;
        }
        let h = self.fat_mut(o);
        let proto = self.obj(o).proto;
        let old = proto.is_some_and(|p| self.heap.is_old(p.0));
        let Vm { heap, shapes, .. } = self;
        match heap.get_mut(h) {
            Cell::Object(ob) => ob.props.restrict(shapes, frozen, proto, || old),
            Cell::Env(_) => unreachable!("object handle refers to an environment"),
        }
    }

    /// Starts the setup of a realm by native code (nested calls count):
    /// until the matching [`Vm::end_building`], an object with a
    /// prototype that is given more than a few properties through
    /// [`Vm::define_value`] or [`Vm::define_accessor`] is built in
    /// dictionary mode, and goes back to shaped mode with one prototype
    /// shape at the end (see `PropertyMap::start_building`). A realm's
    /// prototype objects, namespaces and constructors then cost one
    /// prototype shape each instead of one per member: the shapes all die
    /// with the realm, and their records stay. Scripts that run before the
    /// end see these objects in dictionary mode and then in shaped mode
    /// (their inline caches miss once, as for any other change of
    /// representation).
    pub fn begin_building(&mut self) {
        self.shapes.building += 1;
    }

    /// Ends what [`Vm::begin_building`] started.
    pub fn end_building(&mut self) {
        self.shapes.building = self.shapes.building.saturating_sub(1);
        if self.shapes.building > 0 {
            return;
        }
        for o in std::mem::take(&mut self.built) {
            self.finish_building_one(o);
        }
    }

    /// Gives object `o`, built in dictionary mode by realm setup or
    /// `CreateClass`, its shape (see `PropertyMap::finish_building`; a
    /// no-op for other objects).
    pub(crate) fn finish_building_one(&mut self, o: ObjRef) {
        if o.0.is_compact() {
            return;
        }
        let Vm { heap, shapes, .. } = self;
        let proto = match heap.try_get(o.0) {
            Some(Cell::Object(ob)) => ob.proto,
            _ => return,
        };
        let old = proto.is_some_and(|p| heap.is_old(p.0));
        if let Cell::Object(ob) = heap.get_mut(o.0) {
            ob.props.finish_building(shapes, proto, || old);
        }
    }

    /// Realm setup is about to add own property `key` (attributes `a`) to
    /// `o` (see [`Vm::begin_building`]).
    #[inline]
    pub(crate) fn building_define(&mut self, o: ObjRef, key: &PropertyKey, a: u8) {
        if self.shapes.building == 0 {
            return;
        }
        let h = self.fat_mut(o);
        let Vm { heap, shapes, .. } = self;
        if let Cell::Object(obj) = heap.get_mut(h)
            && obj.props.start_building(shapes, key, a)
        {
            self.built.push(o);
        }
    }

    /// The bookkeeping of [`Vm::alloc`] for an object cell `h` allocated
    /// with the heap directly (counters, rooting).
    #[inline]
    pub(crate) fn allocated(&mut self, h: oxide_js_gc::Handle) -> ObjRef {
        if self.gc_counters.is_some() {
            self.count_alloc(h);
        }
        let r = ObjRef(h);
        self.roots.push(Value::Object(r));
        r
    }

    /// Makes room for `cells` cells in the heap's slot table at once (see
    /// [`oxide_js_gc::Heap::reserve`]): for embedders about to allocate
    /// many cells, such as the setup of a window realm (about 12 000
    /// cells), whose table would otherwise be reallocated and copied a
    /// dozen times on the way.
    pub fn reserve_cells(&mut self, cells: usize) {
        self.heap.reserve(cells);
    }

    pub(crate) fn alloc_env(&mut self, env: Env) -> EnvRef {
        let h = self.heap.alloc_with(move || Cell::Env(env));
        if self.gc_counters.is_some() {
            self.count_alloc(h);
        }
        EnvRef(h)
    }

    /// Borrows an object: a slot-table object in place; a compact object
    /// (`docs/design-nursery.md` §3.3) in place once forwarded, otherwise
    /// as a snapshot of its words (see [`ObjView`]).
    ///
    /// # Panics
    /// If `r` is stale (the object was collected): a missing root.
    #[inline]
    pub fn obj(&self, r: ObjRef) -> ObjView<'_> {
        let h = match self.fat_of(r) {
            Some(h) => h,
            None => {
                let hd = self.c_head(r);
                return ObjView::Snap(self.c_snapshot(r, hd));
            }
        };
        match self.heap.get(h) {
            Cell::Object(o) => ObjView::Fat(o),
            Cell::Env(_) => unreachable!("object handle refers to an environment"),
        }
    }

    /// Borrows an object to read its kind (only `kind` is meaningful: a
    /// compact object that is not forwarded is answered by an ordinary
    /// object that is not it, without a snapshot).
    #[inline]
    pub fn obj_for_kind(&self, r: ObjRef) -> &JsObject {
        match self.fat_of(r) {
            Some(h) => match self.heap.get(h) {
                Cell::Object(o) => o,
                Cell::Env(_) => unreachable!("object handle refers to an environment"),
            },
            None => &self.kind_template,
        }
    }

    /// Mutably borrows an object (a compact object is forwarded to a
    /// slot-table cell first).
    pub fn obj_mut(&mut self, r: ObjRef) -> &mut JsObject {
        let h = self.fat_mut(r);
        match self.heap.get_mut(h) {
            Cell::Object(o) => o,
            Cell::Env(_) => unreachable!("object handle refers to an environment"),
        }
    }

    /// [`Vm::obj_mut_storing`], with the shape table.
    pub(crate) fn obj_mut_storing_shapes(
        &mut self,
        r: ObjRef,
        v: &Value,
    ) -> (&mut JsObject, &mut Shapes) {
        let h = self.fat_mut(r);
        let cell = match v {
            Value::Object(s) => self.heap.get_mut_storing(h, Some(s.0)),
            // Raw storage of a primitive table entry: an old cell must be
            // traced by the next minor collection (see `cell_mut_storing_raw`).
            Value::String(_) | Value::Symbol(_) | Value::BigInt(_) => self.heap.get_mut(h),
            _ => self.heap.get_mut_storing(h, None),
        };
        match cell {
            Cell::Object(o) => (o, &mut self.shapes),
            Cell::Env(_) => unreachable!("object handle refers to an environment"),
        }
    }

    /// Makes room for one more named slot of object `r` (the baseline
    /// JIT's property-add fast path appends it). The caller has run the
    /// write barrier.
    pub fn jit_reserve_named_slot(&mut self, r: ObjRef) {
        if self.heap.contains(r.0)
            && let Some(h) = self.fat_of(r)
            && let Cell::Object(o) = self.heap.get_mut_storing(h, None)
        {
            o.props.reserve_named_slot(&mut self.shapes);
        }
    }

    /// Mutably borrows an object to store `v` into it (and no other
    /// object): the write barrier only records `o` if `v` is a young object
    /// (see `Heap::get_mut_storing`) or a string, symbol or BigInt (raw
    /// storage, see [`Vm::cell_mut_storing_raw`]).
    pub(crate) fn obj_mut_storing(&mut self, r: ObjRef, v: &Value) -> &mut JsObject {
        self.obj_mut_storing_shapes(r, v).0
    }

    /// Mutably borrows cell `h` to store the raw value `r` (and nothing
    /// else) into it: the write barrier of raw heap storage. A young object
    /// makes an old cell remembered (as [`Heap::get_mut_storing`]); a
    /// string, symbol or BigInt is marked escaped in the primitive table
    /// and an old cell remembered, so that the next minor collection finds
    /// the entry (`docs/design-optjit.md` §16.5).
    #[inline]
    pub(crate) fn cell_mut_storing_raw(
        &mut self,
        h: oxide_js_gc::Handle,
        r: &RawValue,
    ) -> &mut Cell {
        match r.unpack() {
            Raw::Object(o) => self.heap.get_mut_storing(h, Some(o.0)),
            Raw::String(p) | Raw::Symbol(p) | Raw::BigInt(p) => {
                self.shapes.prims.escape(p);
                self.heap.get_mut(h)
            }
            _ => self.heap.get_mut_storing(h, None),
        }
    }

    /// Stores raw value `r` (valid) into data slot `i` of shaped object
    /// `o` (through the write barrier); false if `o` has no such slot.
    #[inline]
    pub(crate) fn obj_set_slot_raw(&mut self, o: ObjRef, i: u32, r: RawValue) -> bool {
        if let Some((w, h)) = self.c_unforwarded(o) {
            if i >= self.shapes.nslots(oxide_js_gc::header::shape(h)) {
                return false;
            }
            self.c_store(w, i, r);
            return true;
        }
        let h = self.fat_mut(o);
        match self.cell_mut_storing_raw(h, &r) {
            Cell::Object(ob) => ob.props.set_slot_raw(i, r),
            Cell::Env(_) => false,
        }
    }

    /// Shaped property storage with shape `shape` and its slot values (one
    /// per property of the shape, in order), for a new object.
    pub fn props_from_shape(
        &mut self,
        shape: crate::shape::ShapeId,
        slots: Vec<crate::shape::Slot>,
    ) -> crate::shape::PropertyMap {
        let mut words = Vec::with_capacity(slots.len());
        for s in slots {
            match s {
                crate::shape::Slot::Data(v) => words.push(self.shapes.prims.raw_heap(&v)),
                crate::shape::Slot::Accessor(g, s) => {
                    words.extend(crate::shape::AccessorPair::new(g, s).words());
                }
            }
        }
        crate::shape::PropertyMap::from_shape(&mut self.shapes, shape, &words)
    }

    /// The value of data slot `i` of shaped object `o`, if it has one.
    pub fn named_slot_value(&self, o: ObjRef, i: u32) -> Option<Value> {
        let r = self.slot_of(o, i)?;
        Some(self.shapes.prims.val(&r))
    }

    /// Stores `v` into data slot `i` of shaped object `o`; false if `o` has
    /// no such slot.
    pub fn set_named_slot_value(&mut self, o: ObjRef, i: u32, v: &Value) -> bool {
        let r = self.shapes.prims.raw_heap(v);
        self.obj_set_slot_raw(o, i, r)
    }

    pub(crate) fn env(&self, r: EnvRef) -> &Env {
        match self.heap.get(r.0) {
            Cell::Env(e) => e,
            Cell::Object(_) => unreachable!("environment handle refers to an object"),
        }
    }

    pub(crate) fn env_mut(&mut self, r: EnvRef) -> &mut Env {
        match self.heap.get_mut(r.0) {
            Cell::Env(e) => e,
            Cell::Object(_) => unreachable!("environment handle refers to an object"),
        }
    }

    pub(crate) fn new_decl_env(
        &mut self,
        parent: Option<EnvRef>,
        scope: std::rc::Rc<oxide_js_bytecode::code::ScopeInfo>,
    ) -> EnvRef {
        let mut slots = self.shapes.bufs.raws.take(scope.kinds.len());
        slots.extend(scope.kinds.iter().map(|k| {
            if k.is_lexical()
                || matches!(
                    k,
                    oxide_js_bytecode::code::BindKind::ClassInner
                        | oxide_js_bytecode::code::BindKind::Import
                )
            {
                RawValue::Empty
            } else {
                RawValue::Undefined
            }
        }));
        // Built in its cell (see `Heap::alloc_with`).
        let h = self.heap.alloc_with(move || {
            Cell::Env(Env {
                parent,
                kind: EnvKind::Decl(DeclEnv {
                    scope,
                    slots,
                    dynamic: Vec::new(),
                    imports: Vec::new(),
                }),
            })
        });
        if self.gc_counters.is_some() {
            self.count_alloc(h);
        }
        EnvRef(h)
    }

    /// Roots a value until the current native call returns.
    pub fn root(&mut self, v: &Value) {
        if let Value::Object(_) = v {
            self.roots.push(v.clone());
        }
    }

    /// The height of the temporary root stack (values rooted by
    /// [`Vm::alloc`], [`Vm::root`] and returned from calls). Embedders that
    /// call into the VM outside of a native function (where nothing pops
    /// these roots) record a mark before and pass it to
    /// [`Vm::truncate_roots`] afterwards, once every value they still need
    /// is rooted elsewhere (e.g. in [`Vm::persistent`]).
    pub fn root_stack_mark(&self) -> usize {
        self.roots.mark()
    }

    /// Drops the temporary roots above `mark` (from
    /// [`Vm::root_stack_mark`]). Objects only reachable from those roots may
    /// be collected at the next safepoint.
    pub fn truncate_roots(&mut self, mark: usize) {
        self.roots.truncate(mark);
    }

    pub(crate) fn roots_mark(&self) -> usize {
        self.roots.mark()
    }

    pub(crate) fn roots_truncate(&mut self, mark: usize) {
        self.roots.truncate(mark);
    }

    /// Releases memory the agent can rebuild on demand (and drops the code
    /// of dead functions still queued): the syntax trees
    /// kept for lazily compiled functions (all of them, or with
    /// `only_unused` those no function was compiled from since the last
    /// call; see [`oxide_js_bytecode::release_syntax_trees`]), the
    /// compiled code cache (with `only_unused` or `keep_code`, its entries
    /// not reused for a trim interval; else all of it) and (without
    /// `only_unused`) the free slots at the end of the cell table, down to
    /// the live cells (call it after a full collection; see
    /// `oxide_js_gc::Heap::shrink_table`). Trees are per thread: this also
    /// releases those of other agents on the same thread.
    pub fn trim_memory(
        &mut self,
        only_unused: bool,
        keep_code: bool,
    ) -> oxide_js_bytecode::ReleasedTrees {
        // The collection in progress first: its sweep frees cells, and
        // dead code with them.
        if self.heap.marking() {
            self.collect_garbage_of(CollectionKind::Full);
        }
        self.finish_lazy_sweep();
        // The code of dead functions not dropped yet (see `Bufs::dead_code`).
        while self.shapes.bufs.release_dead_code(4096, None) {}
        if only_unused || keep_code {
            self.code_cache.trim_unused();
        } else {
            self.code_cache.trim();
            crate::imagestore::clear();
        }
        if !only_unused {
            self.heap.shrink_table();
        }
        oxide_js_bytecode::release_syntax_trees(only_unused)
    }

    /// See [`oxide_js_bytecode::syntax_tree_epoch`].
    pub fn syntax_tree_epoch() -> u64 {
        oxide_js_bytecode::syntax_tree_epoch()
    }

    /// Runs a full garbage collection now. Only call at a safepoint (no
    /// unrooted handles in Rust locals).
    pub fn collect_garbage(&mut self) {
        self.collect_garbage_of(CollectionKind::Full);
    }

    /// Names why the embedder asks for the collection it requests next,
    /// for the event log (`OXJS_EVENT_LOG`).
    pub fn note_gc_reason(&mut self, reason: &'static str) {
        self.gc_ev_reason = reason;
    }

    /// Runs a garbage collection of the given kind now (a minor one is full
    /// when generational collection is off). Only call at a safepoint.
    pub fn collect_garbage_of(&mut self, kind: CollectionKind) {
        let ev_reason = std::mem::take(&mut self.gc_ev_reason);
        if !self.heap.marking() && gc_defer() > self.heap.stats().live {
            return;
        }
        let kind = if gc_no_full() && !self.heap.marking() {
            CollectionKind::Minor
        } else {
            kind
        };
        // An incremental marking in progress ends (that collection is the
        // one asked for); a full collection waits for the lazy sweep of
        // the last one.
        let kind = if self.heap.marking() {
            CollectionKind::Full
        } else {
            if kind == CollectionKind::Full || !self.heap.generational() {
                self.finish_lazy_sweep();
            }
            kind
        };
        let incremental_end = self.heap.marking();
        if incremental_end {
            self.gc_hold_end = false;
            self.gc_hold_cells = usize::MAX;
            self.gc_marked = false;
        }
        let (alloc_steps, alloc_ns) = self.heap.marking_alloc_steps();
        if let Some(p) = &mut self.profiler {
            p.gc_nanos += alloc_ns;
        }
        // A collection the safepoint did not announce is explicit.
        let trigger = match &mut self.gc_counters {
            Some(c) => std::mem::replace(&mut c.next_trigger, crate::gcstats::Trigger::Explicit),
            None => crate::gcstats::Trigger::Explicit,
        };
        let mut hooks = self.gc_hooks.take();
        if hooks.as_ref().is_some_and(|h| !h.can_collect()) {
            self.gc_hooks = hooks;
            return;
        }
        let start = std::time::Instant::now();
        let live_realms = self.live_realm_count();
        let (kind, _) = self.gc_pass(&mut hooks, Some(kind), false);
        if let Some(h) = hooks.as_mut() {
            let heap = &self.heap;
            h.after_collection(&|o: ObjRef| {
                if o.0.is_compact() {
                    heap.contains(o.0)
                } else {
                    matches!(heap.try_get(o.0), Some(Cell::Object(_)))
                }
            });
        }
        if kind == CollectionKind::Full {
            let heap = &self.heap;
            let freed = live_realms.saturating_sub(self.realms.iter().filter(|r| !r.dead).count());
            self.shapes.prune_protos(
                |bits| {
                    let h = ObjRef::from_bits(bits).0;
                    if h.is_compact() {
                        heap.contains(h)
                    } else {
                        matches!(heap.try_get(h), Some(Cell::Object(_)))
                    }
                },
                freed,
            );
            // A realm died (a frame of a page, a benchmark's test): the
            // shape table's numbers, prototype shape guards included.
            if freed > 0 && gc_stats_level() >= 1 {
                gc_stats_emit(&format!("oxjs-shapes {}", self.shapes.stats_json()));
            }
        }
        // Units that died in the collection (code held by swept cells other
        // than functions) may have queued their syntax trees.
        self.shapes.bufs.dead_trees |= oxide_js_bytecode::dead_trees_pending();
        let mut ns = start.elapsed().as_nanos() as u64;
        if let Some(c) = &mut self.gc_counters {
            // Reading the cells for the counters is not part of the pause.
            ns = ns.saturating_sub(std::mem::take(&mut c.census_ns));
            c.pause(trigger, kind, ns);
        }
        match kind {
            CollectionKind::Minor => self.gc_pauses.minor.add(ns),
            CollectionKind::Full => self.gc_pauses.full.add(ns),
        }
        if let Some(path) = gc_worst_path() {
            self.gc_worst_record(path, kind, ns);
        }
        if crate::evlog::enabled() {
            let [mark, sweep, weak, cycle] = self.gc_phase_ns.map(|n| n as f64 / 1e6);
            let [roots, drain, fix, prims] = self.gc_mark_ns.map(|n| n as f64 / 1e6);
            let [fix_realms, fix_ext, fix_weak] = self.gc_fix_ns.map(|n| n as f64 / 1e6);
            let table = self.heap.stats().last_table_ns as f64 / 1e6;
            let trim = self.heap.stats().last_trim_ns as f64 / 1e6;
            let (decommitted, recommitted) = (
                self.heap.stats().chunks_decommitted,
                self.heap.stats().chunks_recommitted,
            );
            let reclaim = self.shapes.bufs.flush_ns as f64 / 1e6;
            let dead_code = self.shapes.bufs.dead_code.len();
            let inc = match (incremental_end, self.heap.sweeping()) {
                (true, _) => "end",
                (false, true) => "lazy",
                (false, false) => "stw",
            };
            let (steps, step_ns) = std::mem::take(&mut self.gc_steps);
            let hs = self.heap.stats();
            let [young, remembered, sticky, young_roots] = hs.last_scan;
            let (prim_entries, prim_pinned) = self.shapes.prims.counts();
            crate::evlog::event(
                "gc",
                format_args!(
                    "kind={kind:?}\twhy={}\tvm={:x}\tyoung={young}\tremembered={remembered}\tsticky={sticky}\tyoung_roots={young_roots}\troot_work={}\tstack={}\tframes={}\tnative_roots={}\tpersistent={}\trealms={}\tprim_entries={prim_entries}\tprim_pinned={prim_pinned}\told={}\tinc={inc}\tsteps={steps}\tsteps_ms={:.3}\talloc_steps={alloc_steps}\talloc_steps_ms={:.3}\tms={:.3}\tmark={mark:.3}\troots={roots:.3}\tdrain={drain:.3}\tfix={fix:.3}\tfix_realms={fix_realms:.3}\tfix_ext={fix_ext:.3}\tfix_weak={fix_weak:.3}\tprims={prims:.3}\tsweep={sweep:.3}\tweak={weak:.3}\tpools={cycle:.3}\ttable={table:.3}\ttrim={trim:.3}\tdecommitted={decommitted}\trecommitted={recommitted}\treclaim={reclaim:.3}\tdead_code={dead_code}\tlive={}\tslots={}\tcompact_bytes={}\ttable_bytes={}\tfreed={}\tpromoted={}\tnext_nursery={}\tpacing={}",
                    if ev_reason.is_empty() {
                        "explicit"
                    } else {
                        ev_reason
                    },
                    std::ptr::from_ref(self) as usize,
                    hs.last_root_work,
                    self.stack.len(),
                    self.frames.len(),
                    self.roots.len(),
                    self.persistent.iter().count(),
                    self.realms.iter().filter(|r| !r.dead).count(),
                    hs.old,
                    step_ns as f64 / 1e6,
                    alloc_ns as f64 / 1e6,
                    ns as f64 / 1e6,
                    self.heap.stats().live,
                    self.heap.slot_count(),
                    self.heap.compact().bytes(),
                    self.heap.table_bytes(),
                    self.heap.stats().last_freed,
                    self.heap.stats().last_promoted,
                    self.heap.nursery(),
                    self.heap.full_pacing()
                ),
            );
        }
        if let Some(h) = crate::trace::active() {
            let work = match kind {
                CollectionKind::Minor => crate::trace::EngineWork::MinorGc,
                CollectionKind::Full => crate::trace::EngineWork::FullGc,
            };
            (h.record)(work, start, std::time::Instant::now(), "", 0);
        }
        if self.gc_verify && (kind == CollectionKind::Minor || self.heap.sweeping()) {
            let (_, bad) = self.gc_pass(&mut hooks, None, false);
            assert!(
                bad.is_empty(),
                "oxide-js-gc verification: a {} collection freed {} reachable cells: {:?}",
                if kind == CollectionKind::Minor {
                    "minor"
                } else if incremental_end {
                    "incremental full"
                } else {
                    "full"
                },
                bad.len(),
                &bad[..bad.len().min(16)]
            );
        }
        self.gc_hooks = hooks;
        self.gc_count += 1;
        if kind == CollectionKind::Full && gc_retain() {
            let count = |f: fn(&Realm) -> bool| self.realms.iter().filter(|r| f(r)).count();
            let (prims, pinned) = self.shapes.prims.counts();
            gc_stats_emit(&format!(
                "oxjs-retain full collection {}: live {} cells; realms: {} in use, {} detached and alive, {} freed; primitive table {} entries, {} pinned; {} shapes; {:?}; {}",
                self.heap.stats().full_collections,
                self.heap.stats().live,
                count(|r| !r.detached && !r.dead),
                count(|r| r.detached && !r.dead),
                count(|r| r.dead),
                prims,
                pinned,
                self.shapes.len(),
                self.code_cache,
                self.gc_hooks
                    .as_ref()
                    .map(|h| h.describe_state())
                    .unwrap_or_default(),
            ));
        }
        if kind == CollectionKind::Full
            && gc_retain()
            && self.realms.iter().any(|r| r.detached && !r.dead)
        {
            let seen = std::mem::take(&mut self.retain_seen);
            let report = self.detached_realms_report(&|id| seen.contains(&id));
            self.retain_seen = self
                .realms
                .iter()
                .enumerate()
                .filter(|(_, r)| r.detached && !r.dead)
                .map(|(i, _)| i as RealmId)
                .collect();
            for line in report.lines() {
                gc_stats_emit(&format!("oxjs-retain {line}"));
            }
        }
        if crate::icstats::on()
            && crate::icstats::every() != 0
            && self.gc_count.is_multiple_of(crate::icstats::every())
        {
            crate::icstats::emit();
        }
        if let Some(c) = &self.gc_counters
            && c.every != 0
            && self.gc_count.is_multiple_of(c.every)
            && let Some(json) = self.gc_counters_json()
        {
            gc_stats_emit(&format!("oxjs-gc-counters {json}"));
        }
    }

    /// Marks from every root and sweeps (`kind`), or with `None` runs a
    /// verification pass (see [`Heap::begin_verification`]) and returns the
    /// reachable cells the last minor collection freed.
    /// With `start`, starts an incremental marking from the roots instead
    /// (see [`Heap::start_marking`]); a collection while one runs ends it.
    fn gc_pass(
        &mut self,
        hooks: &mut Option<Box<dyn GcHooks>>,
        kind: Option<CollectionKind>,
        start: bool,
    ) -> (CollectionKind, Vec<Handle>) {
        let Vm {
            heap,
            realms,
            frames,
            stack,
            acc,
            roots,
            persistent,
            jobs,
            waiting_imports,
            kept_objects,
            continuation_data,
            modules,
            host_data,
            unhandled_rejections,
            realm: current_realm,
            shapes,
            gc_counters,
            ..
        } = self;
        let current_realm = *current_realm;
        let mut mark_roots = |t: &mut Tracer| {
            if let Some(h) = hooks.as_mut() {
                h.roots(&mut GcMarker {
                    tracer: t,
                    sections: None,
                });
            }
            // Detached realms are roots of minor collections only (old
            // cells are not traced then, so their reachability is unknown);
            // full collections keep them only when reachable (below).
            let full = !t.is_minor();
            for r in realms.iter() {
                if !(r.dead || (full && r.detached)) {
                    r.trace(t);
                }
            }
            for f in frames.iter() {
                trace_active_frame(f, t);
            }
            for v in stack.iter() {
                trace_raw(v, t);
            }
            trace_raw(acc, t);
            for v in roots.iter() {
                trace_value(v, t);
            }
            for v in persistent.iter() {
                trace_value(v, t);
            }
            for v in host_data
                .values()
                .chain(unhandled_rejections.iter().map(|(p, _)| p))
                .chain(kept_objects.iter())
            {
                trace_value(v, t);
            }
            trace_value(continuation_data, t);
            for w in waiting_imports.iter() {
                trace_value(&w.job, t);
                trace_value(&w.context, t);
            }
            for j in jobs.iter() {
                trace_job(j, t);
            }
            for m in modules.iter() {
                let r = &realms[m.realm as usize];
                if !(r.dead || (full && r.detached)) {
                    m.trace(t);
                }
            }
        };
        let verify = kind.is_none();
        let trace = gc_trace();
        let t0 = std::time::Instant::now();
        let stats0 = heap.stats();
        let young_groups = if trace { heap.young_groups() } else { 0 };
        let roots_end = std::cell::Cell::new(t0);
        let mark_roots = |t: &mut Tracer| {
            mark_roots(t);
            roots_end.set(std::time::Instant::now());
        };
        let mut collection = match kind {
            _ if start => {
                heap.start_marking(mark_roots);
                return (CollectionKind::Full, Vec::new());
            }
            Some(_) if heap.marking() => heap.finish_marking(mark_roots),
            Some(k) => heap.begin_collection_of(k, mark_roots),
            None => heap.begin_verification(mark_roots),
        };
        let t_drain = std::time::Instant::now();
        let kind = collection.kind();
        // Detached realms not known to be alive yet (full collections). The
        // current realm and those of running frames are alive.
        let mut detached: Vec<usize> = Vec::new();
        if kind == CollectionKind::Full {
            for (i, r) in realms.iter().enumerate() {
                if r.detached && !r.dead {
                    detached.push(i);
                }
            }
        }
        let active =
            |i: usize| i == current_realm as usize || frames.iter().any(|f| f.realm as usize == i);
        // Detached realms that a marked cell refers to (a function, scope,
        // suspended frame or module namespace of the realm).
        let mut referred: Vec<usize> = Vec::new();
        // Fix-point over the embedder's external references, the
        // ephemeron tables (WeakMap / WeakSet; a weak entry's value is
        // marked once its key is found reachable) and the detached realms
        // (traced once one of their anchors is found reachable).
        let mut weak = Vec::new();
        let mut to_mark = Vec::new();
        // The fix-point's parts in ns (`OXJS_EVENT_LOG`): detached realms,
        // external references, weak maps.
        let mut fix_ns = [0u64; 3];
        loop {
            let tf = std::time::Instant::now();
            let mut progress = false;
            for (kind, id) in collection.take_referred() {
                let realm = match kind {
                    crate::heap::REFER_REALM => Some(id as usize),
                    _ => modules.get(id as usize).map(|m| m.realm as usize),
                };
                if let Some(r) = realm
                    && detached.contains(&r)
                {
                    referred.push(r);
                }
            }
            let mut i = 0;
            while i < detached.len() {
                let id = detached[i];
                let r = &realms[id];
                if active(id)
                    || referred.contains(&id)
                    || r.anchors().iter().any(|&h| collection.is_marked(h))
                {
                    collection.with_tracer(|t| {
                        r.trace(t);
                        for m in modules.iter().filter(|m| m.realm as usize == id) {
                            m.trace(t);
                        }
                    });
                    detached.swap_remove(i);
                    progress = true;
                } else {
                    i += 1;
                }
            }
            let te = std::time::Instant::now();
            fix_ns[0] += (te - tf).as_nanos() as u64;
            let ids = collection.take_externals();
            if !ids.is_empty()
                && let Some(h) = hooks.as_mut()
            {
                collection.with_tracer(|t| {
                    h.trace_external(
                        &ids,
                        &mut GcMarker {
                            tracer: t,
                            sections: None,
                        },
                    );
                });
                progress = true;
            }
            let tw = std::time::Instant::now();
            fix_ns[1] += (tw - te).as_nanos() as u64;
            weak.extend(collection.take_weak_containers());
            for &w in &weak {
                if let Some(Cell::Object(o)) = collection.heap().try_get(w)
                    && let ObjectKind::WeakMap(m) = &o.kind
                {
                    for (k, v) in m.entries.iter().flatten() {
                        let key_live = match k {
                            Value::Object(k) => collection.is_marked(k.0),
                            // Symbols are not heap cells.
                            _ => true,
                        };
                        if key_live
                            && let Value::Object(v) = v
                            && !collection.is_marked(v.0)
                        {
                            to_mark.push(v.0);
                        }
                    }
                }
            }
            for h in to_mark.drain(..) {
                progress |= collection.mark(h);
            }
            fix_ns[2] += tw.elapsed().as_nanos() as u64;
            if !progress {
                break;
            }
        }
        if verify {
            let bad = shapes.prims.verify(collection.aux_marks());
            assert!(
                bad.is_empty(),
                "oxide-js-gc verification: reachable cells refer to freed primitive table entries: {:?}",
                &bad[..bad.len().min(16)]
            );
            return (kind, collection.finish_verification());
        }
        // The primitive table: the roots' raw values (the value stack, the
        // accumulator, the frames) and the entries the traced cells refer
        // to (`docs/design-optjit.md` §16.5).
        let t_fix = std::time::Instant::now();
        let minor = kind == CollectionKind::Minor;
        let prims = &mut shapes.prims;
        prims.begin_collection(minor);
        for v in stack.iter() {
            prims.mark(v);
        }
        prims.mark(acc);
        for f in frames.iter() {
            prims.mark(&f.this);
            prims.mark(&f.new_target);
        }
        prims.finish_collection(minor, collection.aux_marks());
        let t1 = std::time::Instant::now();
        // The counters read every cell this collection decides about
        // (survival is only defined per cell on a generational heap).
        let mut census = std::time::Duration::ZERO;
        if let Some(c) = gc_counters.as_deref_mut()
            && collection.heap().generational()
        {
            collection.census(|h, cell, old, marked| c.decide(shapes, h, cell, old, marked, minor));
            census = t1.elapsed();
        }
        let bufs = &mut shapes.bufs;
        bufs.start_cycle();
        let cycle_ns = t1.elapsed().saturating_sub(census).as_nanos() as u64;
        if kind == CollectionKind::Full && collection.heap().generational() {
            // The dead cells' slots are freed by the next safepoints (and
            // by allocation): see `Vm::gc_lazy_step`.
            collection.finish_lazily();
        } else if kind == CollectionKind::Full {
            collection.finish_with(|cell| bufs.defer(cell));
            bufs.flush();
        } else {
            // Young cells are still in the caches.
            collection.finish_in_place(|cell| bufs.reclaim_in_place(cell));
        }
        let t2 = std::time::Instant::now();
        let sweep = (t2 - t1).saturating_sub(census);
        if let Some(c) = gc_counters.as_deref_mut() {
            c.phases(kind, (t1 - t0).as_nanos() as u64, sweep.as_nanos() as u64);
            c.census_ns += census.as_nanos() as u64;
        }
        // Detached realms nothing reachable belongs to are gone.
        for id in detached {
            self.realms[id].release();
            for m in self.modules.iter_mut().filter(|m| m.realm as usize == id) {
                m.release();
            }
        }
        self.sweep_weak_containers(&weak);
        let heap = &self.heap;
        self.finalization_queue.retain(|r| heap.contains(r.0));
        self.gc_phase_ns = [
            (t1 - t0).as_nanos() as u64,
            sweep.as_nanos() as u64,
            t2.elapsed().as_nanos() as u64,
            cycle_ns,
        ];
        self.gc_fix_ns = fix_ns;
        let rt = roots_end.get();
        self.gc_mark_ns = [
            (rt - t0).as_nanos() as u64,
            (t_drain - rt).as_nanos() as u64,
            (t_fix - t_drain).as_nanos() as u64,
            (t1 - t_fix).as_nanos() as u64,
        ];
        if trace {
            let s = self.heap.stats();
            eprintln!(
                "oxjs-gc {:?}: mark {:.2} ms, sweep {:.2} ms, weak {:.2} ms; young {} remembered {} -> freed {} promoted {}, live {}, realms {}, t {}, table {}, young groups {}",
                kind,
                (t1 - t0).as_secs_f64() * 1e3,
                sweep.as_secs_f64() * 1e3,
                t2.elapsed().as_secs_f64() * 1e3,
                stats0.allocated_since_gc,
                stats0.remembered,
                s.last_freed,
                s.last_promoted,
                s.live,
                self.realms.iter().filter(|r| !r.dead).count(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis()),
                self.heap.slot_count(),
                young_groups
            );
        }
        (kind, Vec::new())
    }

    /// Removes the entries of the (live) ephemeron tables `weak` whose key
    /// was just collected, compacting tables with many tombstones (weak
    /// collections are not iterable, so entry positions may change);
    /// empties the WeakRefs whose target was collected; and empties the
    /// cells of FinalizationRegistries whose target was collected (and the
    /// unregister tokens that were), queueing each such registry for its
    /// cleanup task ([`Vm::run_finalization_cleanup`]).
    fn sweep_weak_containers(&mut self, weak: &[oxide_js_gc::Handle]) {
        for &w in weak {
            let dead: Vec<usize> = match self.heap.try_get(w) {
                Some(Cell::Object(o)) => match &o.kind {
                    ObjectKind::WeakRef(t) => {
                        let dead = matches!(**t, Value::Object(t) if !self.heap.contains(t.0));
                        if dead
                            && let Cell::Object(o) = self.heap.get_mut(w)
                            && let ObjectKind::WeakRef(t) = &mut o.kind
                        {
                            **t = Value::Undefined;
                        }
                        continue;
                    }
                    ObjectKind::FinalizationRegistry(r) => {
                        let dead =
                            |v: &Value| matches!(v, Value::Object(o) if !self.heap.contains(o.0));
                        if !r.cells.iter().any(|c| dead(&c.target) || dead(&c.token)) {
                            continue;
                        }
                        let tokens: Vec<bool> = r.cells.iter().map(|c| dead(&c.token)).collect();
                        let targets: Vec<bool> = r.cells.iter().map(|c| dead(&c.target)).collect();
                        let Cell::Object(o) = self.heap.get_mut(w) else {
                            continue;
                        };
                        let ObjectKind::FinalizationRegistry(r) = &mut o.kind else {
                            continue;
                        };
                        let mut emptied = false;
                        for ((c, token), target) in r.cells.iter_mut().zip(tokens).zip(targets) {
                            if token {
                                c.token = Value::Undefined;
                            }
                            if target {
                                c.target = Value::Undefined;
                                emptied = true;
                            }
                        }
                        if emptied && !r.scheduled {
                            r.scheduled = true;
                            self.finalization_queue.push_back(ObjRef(w));
                        }
                        continue;
                    }
                    ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m) => m
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(i, e)| match e {
                            Some((Value::Object(k), _)) if !self.heap.contains(k.0) => Some(i),
                            _ => None,
                        })
                        .collect(),
                    _ => continue,
                },
                _ => continue,
            };
            let Cell::Object(o) = self.heap.get_mut(w) else {
                continue;
            };
            let (ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m)) = &mut o.kind else {
                continue;
            };
            for i in dead {
                if let Some((k, _)) = m.entries[i].take() {
                    m.index.remove(&crate::object::MapKey::from_value(&k));
                    m.size -= 1;
                }
            }
            if m.entries.len() > 16 && m.entries.len() > 2 * m.size {
                m.entries.retain(Option::is_some);
                m.index.clear();
                for (i, e) in m.entries.iter().enumerate() {
                    if let Some((k, _)) = e {
                        m.index.insert(crate::object::MapKey::from_value(k), i);
                    }
                }
            }
        }
    }

    /// The raw form of `v`, for the VM's raw storage (strings, symbols and
    /// BigInts are entered in the primitive table; see [`RawValue`]).
    #[inline]
    pub fn raw(&mut self, v: &Value) -> RawValue {
        self.shapes.prims.raw(v)
    }

    /// The raw form of `v` for a constant of compiled code: a string,
    /// symbol or BigInt stays in the primitive table as long as the VM
    /// (compiled code copies the raw value without entering it).
    pub fn jit_pin(&mut self, v: &Value) -> RawValue {
        self.shapes.prims.pin(v)
    }

    /// The results of `typeof` as pinned raw values, in the order of
    /// [`TYPEOF_NAMES`] (one entry of the primitive table per name for the
    /// VM's lifetime: the interpreter and compiled code share them).
    pub fn typeof_raws(&mut self) -> [RawValue; 8] {
        if let Some(r) = self.strs.type_raws {
            return r;
        }
        let names = self.strs.type_names.clone();
        let r = names.map(|n| self.shapes.prims.pin(&Value::String(n)));
        self.strs.type_raws = Some(r);
        r
    }

    /// `[object <tag>]` for a built-in tag of `Object.prototype.toString`
    /// (a shared string), or `None` for other tags.
    pub fn object_tag_string(&self, tag: &str) -> Option<Value> {
        let i = OBJECT_TAGS.iter().position(|t| *t == tag)?;
        Some(Value::String(self.strs.object_tags[i].clone()))
    }

    /// The value raw value `r` stands for.
    #[inline]
    pub fn val(&self, r: &RawValue) -> Value {
        self.shapes.prims.val(r)
    }

    /// The string raw value `r` refers to, if it is one.
    #[inline]
    pub fn raw_str(&self, r: &RawValue) -> Option<&JsStr> {
        match r.unpack() {
            Raw::String(p) => Some(self.shapes.prims.str(p)),
            _ => None,
        }
    }

    /// ToBoolean of a raw value (see [`Vm::truthy`]).
    #[inline]
    pub(crate) fn truthy_raw(&self, r: &RawValue) -> bool {
        match r.unpack() {
            Raw::Bool(b) => b,
            Raw::Number(n) => !(n == 0.0 || n.is_nan()),
            Raw::Undefined | Raw::Null | Raw::Empty => false,
            // Every empty string is entry `EMPTY_STRING`.
            Raw::String(p) => p.0 != crate::prims::EMPTY_STRING,
            _ => self.truthy(&self.shapes.prims.val(r)),
        }
    }

    /// The accumulator.
    #[inline]
    pub(crate) fn acc_val(&self) -> Value {
        self.shapes.prims.val(&self.acc)
    }

    /// Sets the accumulator.
    #[inline]
    pub(crate) fn set_acc(&mut self, v: &Value) {
        self.acc = self.shapes.prims.raw(v);
    }

    /// Frees the primitive table entries no raw value refers to, without
    /// tracing the heap: entries stored into heap storage (escaped) are
    /// kept, the others are referenced only from roots (the value stack,
    /// the accumulator, the frames; `docs/design-optjit.md` §16).
    fn sweep_prims(&mut self) {
        let Vm {
            stack,
            acc,
            frames,
            shapes,
            ..
        } = self;
        let prims = &mut shapes.prims;
        prims.begin_mark();
        for v in stack.iter() {
            prims.mark(v);
        }
        prims.mark(acc);
        for f in frames.iter() {
            prims.mark(&f.this);
            prims.mark(&f.new_target);
        }
        prims.sweep();
    }

    /// Drops a slice of the code that died in a collection (see
    /// `Bufs::dead_code`), at a safepoint.
    #[cold]
    #[inline(never)]
    fn release_dead_code(&mut self) {
        // A code block with its vectors, constants and caches: a few
        // microseconds each; the syntax tree of a big script dead with
        // its last block is released in slices within the budget.
        let t = std::time::Instant::now();
        self.shapes
            .bufs
            .release_dead_code(DEAD_CODE_PER_SAFEPOINT, Some(t + DEAD_CODE_BUDGET));
        if crate::evlog::enabled() {
            let ms = t.elapsed().as_secs_f64() * 1e3;
            if ms > 1.0 {
                crate::evlog::event(
                    "dead_code",
                    format_args!(
                        "ms={ms:.3}\tleft={}\ttrees={}",
                        self.shapes.bufs.dead_code.len(),
                        self.shapes.bufs.dead_trees
                    ),
                );
            }
        }
    }

    /// Runs the lazy sweep of the last full collection to its end (see
    /// [`Collection::finish_lazily`](oxide_js_gc::Collection::finish_lazily)).
    fn finish_lazy_sweep(&mut self) {
        let Vm { heap, shapes, .. } = self;
        if heap.sweeping() || heap.has_swept() {
            heap.finish_sweep(|cell| shapes.bufs.defer(cell));
            shapes.bufs.flush();
        }
        shapes.prims.release_dying(None);
    }

    /// Whether a step of the incremental collection in progress may run
    /// now (see `gc_step_next`); in stress and verification modes, always.
    fn gc_step_due(&self, now: std::time::Instant) -> bool {
        self.heap.stress() || self.gc_verify || self.gc_step_next.is_none_or(|t| now >= t)
    }

    /// Ends a step that started at `t`: the next waits as long as it took.
    fn gc_step_done(&mut self, t: std::time::Instant, what: &str) {
        let now = std::time::Instant::now();
        let d = now - t;
        self.gc_step_next = Some(now + d);
        self.gc_steps.0 += 1;
        self.gc_steps.1 += d.as_nanos() as u64;
        if let Some(p) = &mut self.profiler {
            p.gc_nanos += d.as_nanos() as u64;
        }
        if crate::evlog::enabled() {
            crate::evlog::event(
                "gc_step",
                format_args!(
                    "phase={what}\tms={:.3}\tswept={:.3}\tsweep={:.3}\tflush={:.3}\tprims={:.3}\ttable={:.3}\tlive={}\tallocated={}",
                    crate::evlog::ms(d),
                    self.gc_step_parts[0] as f64 / 1e6,
                    self.gc_step_parts[1] as f64 / 1e6,
                    self.gc_step_parts[2] as f64 / 1e6,
                    self.gc_step_parts[3] as f64 / 1e6,
                    self.gc_step_parts[4] as f64 / 1e6,
                    self.heap.stats().live,
                    self.heap.marking_allocated()
                ),
            );
            self.gc_step_parts = [0; 5];
        }
        if let Some(h) = crate::trace::active() {
            (h.record)(crate::trace::EngineWork::FullGc, t, now, what, 0);
        }
    }

    /// Safepoint work of the lazy sweep: reclaims the cells allocation
    /// swept, and frees dead slots and primitive-table values for up to
    /// `GC_STEP` (see `gc_step_next`).
    #[cold]
    #[inline(never)]
    fn gc_lazy_step(&mut self) {
        let t = std::time::Instant::now();
        let Vm { heap, shapes, .. } = self;
        let ns = |a: std::time::Instant, b: std::time::Instant| (b - a).as_nanos() as u64;
        // Parts of the step (`OXJS_EVENT_LOG`): the cells allocation swept,
        // the sweep, the pools' flush, the primitive table, the table trim.
        let mut parts = [0u64; 5];
        if heap.has_swept() {
            for cell in heap.take_swept() {
                shapes.bufs.defer(cell);
            }
            shapes.bufs.flush();
            parts[0] = ns(t, std::time::Instant::now());
        }
        if !self.gc_step_due(t) {
            return;
        }
        let deadline = t + GC_STEP;
        let Vm { heap, shapes, .. } = self;
        let mut swept = false;
        if heap.sweeping() {
            swept = true;
            let t1 = std::time::Instant::now();
            if heap.sweep_step(Some(deadline), |cell| shapes.bufs.defer(cell)) {
                parts[4] = heap.stats().last_table_ns;
            }
            let t2 = std::time::Instant::now();
            shapes.bufs.flush();
            parts[1] = ns(t1, t2);
            parts[2] = ns(t2, std::time::Instant::now());
        }
        if shapes.prims.dying() && std::time::Instant::now() < deadline {
            swept = true;
            let t1 = std::time::Instant::now();
            shapes.prims.release_dying(Some(deadline));
            parts[3] = ns(t1, std::time::Instant::now());
        }
        if swept {
            self.gc_step_parts = parts;
            self.gc_step_done(t, if self.gc_idle { "sweep_idle" } else { "sweep" });
        }
    }

    /// Safepoint work of the incremental marking in progress: a step of
    /// up to `GC_STEP`, or the last pause once no gray cell is left (or
    /// the program allocated too much since the marking started).
    #[cold]
    #[inline(never)]
    fn gc_mark_step(&mut self) {
        let t = std::time::Instant::now();
        if !self.gc_step_due(t) {
            return;
        }
        let limit = self
            .gc_incremental_start_old
            .max(GC_INCREMENTAL_ALLOCATION_MIN);
        let allocated = self.heap.marking_allocated();
        if self.gc_marked && self.gc_hold_end && self.gc_hold_cells == usize::MAX {
            // Done: the embedder gets a while to end it (every cell
            // allocated until then is kept by this collection).
            self.gc_hold_cells = allocated + GC_HOLD_CELLS;
        }
        let over = allocated > limit || allocated > self.gc_hold_cells;
        if over || (self.gc_marked && !self.gc_hold_end) {
            self.gc_marked = false;
            self.gc_ev_reason = if over { "inc_limit" } else { "inc_end" };
            self.collect_garbage_of(CollectionKind::Full);
            return;
        }
        let (deadline, cells) = if self.heap.stress() || self.gc_verify {
            (None, 64)
        } else {
            (Some(t + GC_STEP), usize::MAX)
        };
        self.gc_marked = self.heap.mark_step(deadline, cells);
        if self.gc_marked && self.gc_mark_detached_realms() {
            self.gc_marked = false;
        }
        self.gc_step_done(t, "mark");
        // Behind (the program allocates faster than the marking, at half
        // its time, would trace the old cells before half the allocation
        // budget is used): the next step does not wait.
        let traced = self.heap.marking_traced() as u128;
        let allocated = self.heap.marking_allocated() as u128;
        if traced * (limit as u128) < 2 * allocated * self.gc_incremental_start_old.max(1) as u128 {
            self.gc_step_next = None;
        }
        if self.gc_marked && self.gc_hold_end {
            // Done, and waiting for the embedder: the next steps only
            // trace the cells allocated since (a step that short would
            // otherwise come back at every safepoint).
            self.gc_step_next = Some(std::time::Instant::now() + GC_STEP);
        }
    }

    /// Grays the roots of the detached realms an incremental marking found
    /// alive (their anchors marked), for its next steps: else the last
    /// pause traces them all (`Vm::gc_pass`). Returns whether it found any.
    fn gc_mark_detached_realms(&mut self) -> bool {
        let Vm {
            heap,
            realms,
            modules,
            gc_inc_realms,
            ..
        } = self;
        let mut any = false;
        heap.marking_with(|c| {
            for (i, r) in realms.iter().enumerate() {
                if !r.detached || r.dead || gc_inc_realms.get(i).is_some_and(|&d| d) {
                    continue;
                }
                if r.anchors().iter().any(|&h| c.is_marked(h)) {
                    if gc_inc_realms.len() <= i {
                        gc_inc_realms.resize(i + 1, false);
                    }
                    gc_inc_realms[i] = true;
                    c.gray_with(|t| {
                        r.trace(t);
                        for m in modules.iter().filter(|m| m.realm as usize == i) {
                            m.trace(t);
                        }
                    });
                    any = true;
                }
            }
        });
        any
    }

    /// Starts an incremental full collection: its first pause marks the
    /// roots (see [`Heap::start_marking`]).
    fn start_incremental(&mut self) {
        let mut hooks = self.gc_hooks.take();
        if hooks.as_ref().is_some_and(|h| !h.can_collect()) {
            self.gc_hooks = hooks;
            return;
        }
        self.finish_lazy_sweep();
        let t = std::time::Instant::now();
        self.gc_incremental_start_old = self.heap.stats().old;
        self.gc_steps = (0, 0);
        self.gc_marked = false;
        self.gc_inc_realms.clear();
        self.gc_pass(&mut hooks, Some(CollectionKind::Full), true);
        self.gc_hooks = hooks;
        let ns = t.elapsed().as_nanos() as u64;
        self.gc_pauses.full.add(ns);
        if let Some(p) = &mut self.profiler {
            p.gc_nanos += ns;
        }
        self.gc_step_next = Some(std::time::Instant::now() + t.elapsed());
        if crate::evlog::enabled() {
            crate::evlog::event(
                "gc",
                format_args!(
                    "kind=Full\twhy={}\tvm={:x}\tinc=start\tms={:.3}\tlive={}\told={}\tslots={}",
                    std::mem::take(&mut self.gc_ev_reason),
                    std::ptr::from_ref(self) as usize,
                    ns as f64 / 1e6,
                    self.heap.stats().live,
                    self.gc_incremental_start_old,
                    self.heap.slot_count()
                ),
            );
        }
        if let Some(h) = crate::trace::active() {
            (h.record)(
                crate::trace::EngineWork::FullGc,
                t,
                std::time::Instant::now(),
                "start",
                0,
            );
        }
    }

    /// Starts a full collection for an embedder that can end it at a
    /// point of its own choice (a page between two tasks, where its
    /// collections also reclaim what only it knows to be dead). On a heap
    /// large enough for incremental marking (see
    /// [`Vm::set_gc_incremental`]) this is only the first pause: the
    /// marking then runs in steps at the safepoints and in
    /// [`Vm::gc_idle_step`], and does not end by itself when it is done
    /// ([`Vm::gc_marking_done`]): the embedder ends it with
    /// [`Vm::collect_garbage`]. It still ends at a safepoint once the
    /// program allocated as much as the heap held when it started, or
    /// 32 Ki cells after the marking was done.
    /// Returns whether a marking is in progress now; if not (a small heap,
    /// a collection that cannot run now), nothing was done and the caller
    /// collects as it did before. Only call at a safepoint.
    pub fn start_full_collection(&mut self) -> bool {
        if !self.heap.marking() {
            if !self.gc_incremental_wanted()
                || self.heap.stress()
                || gc_defer() > self.heap.stats().live
                || gc_no_full()
            {
                return false;
            }
            self.start_incremental();
        }
        if self.heap.marking() {
            self.gc_hold_end = true;
        }
        self.heap.marking()
    }

    /// Whether an incremental marking is in progress.
    pub fn gc_marking(&self) -> bool {
        self.heap.marking()
    }

    /// Whether the incremental marking in progress found nothing left to
    /// trace at its last step: [`Vm::collect_garbage`] ends it in a short
    /// pause.
    pub fn gc_marking_done(&self) -> bool {
        self.heap.marking() && self.gc_marked
    }

    /// Whether work of a collection is left that [`Vm::gc_idle_step`] can
    /// do: an incremental marking that is not done, the lazy sweep of the
    /// last full collection, or dead code to drop.
    pub fn gc_idle_work(&self) -> bool {
        (self.heap.marking() && !self.gc_marked)
            || self.heap.sweeping()
            || self.heap.has_swept()
            || self.shapes.prims.dying()
            || self.shapes.bufs.dead_code_pending()
    }

    /// Does work the safepoints of a running program would otherwise do,
    /// for an embedder with nothing else to run, until `deadline`: steps
    /// of the incremental marking in progress (never its last pause: see
    /// [`Vm::gc_marking_done`]), else of the lazy sweep, and drops dead
    /// code. Returns whether more is left ([`Vm::gc_idle_work`]). Only
    /// call at a safepoint.
    pub fn gc_idle_step(&mut self, deadline: std::time::Instant) -> bool {
        if self.shapes.bufs.dead_code_pending() {
            self.release_dead_code();
        }
        if self.heap.marking() {
            if !self.gc_marked {
                let t = std::time::Instant::now();
                self.gc_marked = self.heap.mark_step(Some(deadline), usize::MAX);
                if self.gc_marked && self.gc_mark_detached_realms() {
                    self.gc_marked = false;
                }
                self.gc_step_done(t, "mark_idle");
            }
            return self.gc_idle_work();
        }
        while (self.heap.sweeping() || self.heap.has_swept() || self.shapes.prims.dying())
            && std::time::Instant::now() < deadline
        {
            // Not paced: nothing else is running.
            self.gc_step_next = None;
            self.gc_idle = true;
            self.gc_lazy_step();
            self.gc_idle = false;
        }
        self.gc_idle_work()
    }

    /// Whether the full collection due now should be incremental.
    fn gc_incremental_wanted(&self) -> bool {
        self.heap.generational()
            && self
                .gc_incremental
                .is_some_and(|min| self.heap.stats().old >= min)
    }

    /// Safepoint: collects if the heap asks for it.
    pub(crate) fn maybe_gc(&mut self) {
        if self.shapes.bufs.dead_code_pending() {
            self.release_dead_code();
        }
        if self.heap.sweeping() || self.heap.has_swept() || self.shapes.prims.dying() {
            self.gc_lazy_step();
        }
        if self.heap.marking() {
            // No minor collection runs while marking: new cells are old.
            if self
                .shapes
                .prims
                .due(self.stack.len() + 2 * self.frames.len())
            {
                self.sweep_prims();
            }
            self.gc_mark_step();
            return;
        }
        if gc_defer() > self.heap.stats().live {
            return;
        }
        let heap_due = self.heap.collection_due();
        let due = match heap_due {
            _ if self.shapes.prims.full_due() => Some(CollectionKind::Full),
            None if self.shapes.prims.minor_due() => Some(CollectionKind::Minor),
            d => d,
        };
        let due = if gc_no_full() {
            (heap_due.is_some() || self.shapes.prims.minor_due()).then_some(CollectionKind::Minor)
        } else {
            due
        };
        if due.is_none()
            && self
                .shapes
                .prims
                .due(self.stack.len() + 2 * self.frames.len())
        {
            if self.gc_counters.is_some() {
                let by_bytes = self.shapes.prims.sweep_wanted();
                let t = std::time::Instant::now();
                self.sweep_prims();
                let ns = t.elapsed().as_nanos() as u64;
                if let Some(c) = &mut self.gc_counters {
                    c.table_sweep(ns, by_bytes);
                }
            } else if crate::evlog::enabled() {
                let t = std::time::Instant::now();
                let by_bytes = self.shapes.prims.sweep_wanted();
                let before = self.shapes.prims.counts().0;
                self.sweep_prims();
                let live = self.shapes.prims.counts().0;
                crate::evlog::event(
                    "prim_sweep",
                    format_args!(
                        "ms={:.3}\tby_bytes={by_bytes}\tfreed={}\tlive={live}\troots={}",
                        crate::evlog::ms(t.elapsed()),
                        before.saturating_sub(live),
                        self.stack.len() + 2 * self.frames.len(),
                    ),
                );
            } else {
                self.sweep_prims();
            }
            return;
        }
        if due.is_some() && crate::evlog::enabled() {
            self.gc_ev_reason = match self.gc_trigger(heap_due) {
                crate::gcstats::Trigger::Cells => "cells",
                crate::gcstats::Trigger::OldCells => "old_cells",
                crate::gcstats::Trigger::Pacing => "pacing",
                crate::gcstats::Trigger::PrimEscaped => "prim_escaped",
                crate::gcstats::Trigger::PrimOld => "prim_old",
                crate::gcstats::Trigger::Explicit => "explicit",
                crate::gcstats::Trigger::Stress => "stress",
            };
        }
        if due == Some(CollectionKind::Full) && self.gc_incremental_wanted() {
            self.start_incremental();
            return;
        }
        if let Some(kind) = due {
            if self.gc_counters.is_some() {
                let trigger = self.gc_trigger(heap_due);
                if let Some(c) = &mut self.gc_counters {
                    c.next_trigger = trigger;
                }
            }
            if self.profiler.is_some() {
                let t = std::time::Instant::now();
                self.collect_garbage_of(kind);
                if let Some(p) = &mut self.profiler {
                    p.gc_count += 1;
                    p.gc_nanos += t.elapsed().as_nanos() as u64;
                }
            } else {
                self.collect_garbage_of(kind);
            }
        }
    }

    /// Checks the step budget and interrupt flag.
    pub(crate) fn check_halt(&mut self) -> JsResult<()> {
        if self.interrupt.load(Ordering::Relaxed) {
            if self.profiler.is_some() && self.take_profile_sample() {
                self.interrupt.store(false, Ordering::Relaxed);
                return Ok(());
            }
            return Err(self.halt(Halt::Interrupted));
        }
        Ok(())
    }

    /// Consumes `n` steps of the budget (for long-running built-ins).
    pub fn tick(&mut self, n: u64) -> JsResult<()> {
        if self.steps_left != u64::MAX {
            if self.steps_left <= n {
                self.steps_left = 0;
                return Err(self.halt(Halt::StepLimit));
            }
            self.steps_left -= n;
        }
        self.check_halt()
    }

    /// Native stack guard: RangeError when nested too deeply.
    pub fn check_stack(&mut self) -> JsResult<()> {
        if stack_position().abs_diff(self.stack_base) > self.stack_limit
            || self.frames.len() > self.max_frames
        {
            return Err(self.throw_error(ErrorType::Range, "Maximum call stack size exceeded"));
        }
        Ok(())
    }

    // ---------------------------------------------------------- realms

    /// The current realm.
    pub fn current_realm(&self) -> &Realm {
        &self.realms[self.realm as usize]
    }

    /// Intrinsics of the current realm.
    pub fn intrinsics(&self) -> &Intrinsics {
        &self.realms[self.realm as usize].intrinsics
    }

    /// Mutable intrinsics of the current realm (realm setup).
    pub fn intrinsics_mut(&mut self) -> &mut Intrinsics {
        let r = self.realm as usize;
        &mut self.realms[r].intrinsics
    }

    /// An extra intrinsic registered by name in the current realm.
    pub fn intrinsic(&self, name: &str) -> Option<ObjRef> {
        self.intrinsics().extra.get(name).copied()
    }

    /// Creates a realm with fresh intrinsics and global object, runs the
    /// host's realm initializer and returns its id.
    pub fn create_realm(&mut self) -> RealmId {
        // The intrinsics are built as one batch (see `Vm::begin_building`).
        self.begin_building();
        let object_prototype = self.alloc(JsObject::new(None, ObjectKind::Ordinary));
        let function_prototype = self.alloc(JsObject::new(
            Some(object_prototype),
            ObjectKind::Native(Box::new(NativeData {
                f: |_, _| Ok(Value::Undefined),
                realm: self.realms.len() as RealmId,
                is_constructor: false,
                slots: Vec::new(),
                special: crate::object::NativeSpecial::None,
            })),
        ));
        let global = self.alloc(JsObject::new(Some(object_prototype), ObjectKind::Ordinary));
        let id = self.realms.len() as RealmId;
        let global_env = self.alloc_env(Env {
            parent: None,
            kind: EnvKind::Global(id),
        });
        let mut intrinsics = Intrinsics::new(object_prototype);
        intrinsics.function_prototype = function_prototype;
        self.realms.push(Realm {
            intrinsics,
            global,
            global_this: global,
            global_env,
            global_lex: Default::default(),
            global_lex_values: Vec::new(),
            var_names: Default::default(),
            templates: HashMap::new(),
            host: Vec::new(),
            guards: Default::default(),
            detached: false,
            dead: false,
        });
        let saved = self.realm;
        self.realm = id;
        let init = self.hooks.init_realm;
        init(self, id);
        self.end_building();
        self.realm = saved;
        id
    }

    // ---------------------------------------------------------- errors

    /// Allocates an object with `[[ErrorData]]` and prototype `proto`,
    /// capturing the current stack trace.
    pub fn new_error_object(&mut self, proto: ObjRef) -> ObjRef {
        let st = self.capture_stack(None);
        let o = self.alloc(JsObject::new(Some(proto), ObjectKind::Error(st)));
        self.define_stack_accessor(o);
        o
    }

    /// Creates an error object of the given type in the current realm.
    pub fn make_error(&mut self, ty: ErrorType, msg: &str) -> Value {
        let i = self.intrinsics();
        let proto = match ty {
            ErrorType::Error => i.error_prototype,
            ErrorType::Type => i.type_error_prototype,
            ErrorType::Range => i.range_error_prototype,
            ErrorType::Reference => i.reference_error_prototype,
            ErrorType::Syntax => i.syntax_error_prototype,
            ErrorType::Eval => i.eval_error_prototype,
            ErrorType::Uri => i.uri_error_prototype,
        };
        let o = self.new_error_object(proto);
        self.define_value(o, "message", Value::str(msg), attrs::WC);
        Value::Object(o)
    }

    /// Creates and returns a throw completion of a new error.
    pub fn throw_error(&mut self, ty: ErrorType, msg: &str) -> Throw {
        let e = self.make_error(ty, msg);
        if self.profiler.is_some() {
            self.profile_throw(&e);
        }
        Throw::Value(e)
    }

    /// `throw new TypeError(msg)`.
    pub fn type_error(&mut self, msg: &str) -> Throw {
        self.throw_error(ErrorType::Type, msg)
    }

    /// `throw new RangeError(msg)`.
    pub fn range_error(&mut self, msg: &str) -> Throw {
        self.throw_error(ErrorType::Range, msg)
    }

    // -------------------------------------------------- object helpers

    /// A new ordinary object with %Object.prototype%.
    pub fn new_object(&mut self) -> ObjRef {
        let p = self.intrinsics().object_prototype;
        self.alloc_fresh(
            p,
            ObjectKind::Ordinary,
            crate::shape::Elements::Dense(Vec::new()),
        )
    }

    /// [`Vm::alloc`] of `JsObject::new(Some(proto), kind)` with elements
    /// `elements`, built in its cell: the shape for the prototype is found
    /// first (what [`Vm::alloc`] does after building the object), so the
    /// object is not built elsewhere and copied into the cell.
    #[inline]
    pub(crate) fn alloc_fresh(
        &mut self,
        proto: ObjRef,
        kind: ObjectKind,
        elements: crate::shape::Elements,
    ) -> ObjRef {
        let heap = &self.heap;
        let Some(shape) = self
            .shapes
            .alloc_shape(0, Some(proto), || heap.is_old(proto.0))
        else {
            // Dictionary mode (the shape table's memory guard), as
            // `PropertyMap::rebase` makes it.
            let mut o = JsObject::new(Some(proto), kind);
            o.props.elements = elements;
            o.props.make_dict(&self.shapes);
            let h = self.heap.alloc_with(move || Cell::Object(o));
            return self.allocated(h);
        };
        let h = self.heap.alloc_with(move || {
            Cell::Object(JsObject {
                proto: Some(proto),
                extensible: true,
                props: crate::shape::PropertyMap::empty_of_shape(shape, elements),
                kind,
                privates: crate::object::PrivateElements::default(),
                html_dda: false,
            })
        });
        self.allocated(h)
    }

    /// A new object with the given prototype and kind.
    pub fn new_object_with(&mut self, proto: Option<ObjRef>, kind: ObjectKind) -> ObjRef {
        match proto {
            Some(p) => self.alloc_fresh(p, kind, crate::shape::Elements::Dense(Vec::new())),
            None => self.alloc(JsObject::new(None, kind)),
        }
    }

    /// Creates an array from values (`CreateArrayFromList`).
    pub fn new_array(&mut self, values: Vec<Value>) -> ObjRef {
        let p = self.intrinsics().array_prototype;
        let len = values.len() as u32;
        let elements = self.dense_elements(values);
        self.alloc_fresh(
            p,
            ObjectKind::Array {
                length: len,
                length_writable: true,
            },
            elements,
        )
    }

    /// Runs `f` on the dense elements of Array `o` when they are packed
    /// in the sense of the built-ins' fast paths: `o` is extensible with a
    /// writable `length` equal to the number of dense elements. Afterwards
    /// `length` is set to the new number of elements. `None` (nothing run)
    /// otherwise. The caller checks that no prototype has elements.
    pub fn with_packed_array<T>(
        &mut self,
        o: ObjRef,
        f: impl FnOnce(&mut DenseElems<'_>) -> T,
    ) -> Option<T> {
        // Compact objects are ordinary, never Arrays.
        let h = self.fat_of(o)?;
        let Vm { heap, shapes, .. } = self;
        // `get_mut`: the write barrier (stored values may be young objects
        // or primitive table entries).
        let Cell::Object(ob) = heap.get_mut(h) else {
            return None;
        };
        let ObjectKind::Array {
            length,
            length_writable: true,
        } = ob.kind
        else {
            return None;
        };
        if !ob.extensible {
            return None;
        }
        let d = ob.props.dense_mut()?;
        if d.len() != length as usize {
            return None;
        }
        let mut e = DenseElems {
            v: d,
            prims: &mut shapes.prims,
        };
        let r = f(&mut e);
        let n = u32::try_from(e.v.len()).ok()?;
        if let ObjectKind::Array { length, .. } = &mut ob.kind {
            *length = n;
        }
        Some(r)
    }

    /// The last steps of `Array.prototype.sort` in place, for an Array `o`
    /// with dense elements: Set(`o`, `j`, `items[j]`, true) for each `j`
    /// below `items.len()`, then DeletePropertyOrThrow(`o`, `j`) for each
    /// `j` from there up to `len`. Done only when every position below
    /// `len` is a dense position (element or hole), so that no write grows
    /// `length` and no position lies past the dense part: a dense element
    /// is a writable, configurable data property (the Set replaces its
    /// value, the delete removes it); deleting a hole does nothing; a Set
    /// on a hole defines the element, which needs `o` extensible and, as
    /// the Set first walks the prototype chain, `holes_ok` (the caller
    /// checked that no prototype can have indexed properties). Returns
    /// false (nothing done) otherwise.
    pub fn sort_write_dense(
        &mut self,
        o: ObjRef,
        items: &[Value],
        len: u32,
        holes_ok: bool,
    ) -> bool {
        let n = items.len();
        if n > len as usize {
            return false;
        }
        // Compact objects are ordinary, never Arrays.
        let Some(h) = self.fat_of(o) else {
            return false;
        };
        let Vm { heap, shapes, .. } = self;
        // `get_mut`: the write barrier.
        let Cell::Object(ob) = heap.get_mut(h) else {
            return false;
        };
        if !matches!(ob.kind, ObjectKind::Array { .. }) {
            return false;
        }
        let extensible = ob.extensible;
        let Some(d) = ob.props.dense_mut() else {
            return false;
        };
        if d.len() < len as usize {
            return false;
        }
        if d[..n].iter().any(|r| matches!(r, &RawValue::Empty)) && !(holes_ok && extensible) {
            return false;
        }
        for (slot, v) in d.iter_mut().zip(items) {
            *slot = shapes.prims.raw_heap(v);
        }
        d[n..len as usize].fill(RawValue::Empty);
        true
    }

    /// CreateDataProperty(`o`, `i`, `v`) in place for an extensible Array
    /// `o` with dense elements when `i` is an existing dense position
    /// (element or hole) or the first position past them: dense elements
    /// are writable, enumerable, configurable data properties and
    /// positions past them are absent, so `[[DefineOwnProperty]]` would
    /// replace or create the element, growing `length` past `i` (which
    /// needs a writable `length`). Returns false (nothing done) otherwise.
    pub fn create_dense_element(&mut self, o: ObjRef, i: u32, v: &Value) -> bool {
        if i >= u32::MAX - 1 {
            return false;
        }
        // Compact objects are ordinary, never Arrays.
        let Some(h) = self.fat_of(o) else {
            return false;
        };
        let Vm { heap, shapes, .. } = self;
        // `get_mut`: the write barrier.
        let Cell::Object(ob) = heap.get_mut(h) else {
            return false;
        };
        let ObjectKind::Array {
            length,
            length_writable,
        } = ob.kind
        else {
            return false;
        };
        if !ob.extensible || (i >= length && !length_writable) {
            return false;
        }
        let Some(d) = ob.props.dense_mut() else {
            return false;
        };
        let idx = i as usize;
        let r = shapes.prims.raw_heap(v);
        if idx < d.len() {
            d[idx] = r;
        } else if idx == d.len() {
            shapes.bufs.raws.reserve(d, 1);
            d.push(r);
        } else {
            return false;
        }
        if i >= length
            && let ObjectKind::Array { length, .. } = &mut ob.kind
        {
            *length = i + 1;
        }
        true
    }

    /// Dense element storage holding `values` (in order; `Value::Empty`
    /// for holes), for a new object.
    /// A new Array of the values of `values` (as [`Vm::new_array`],
    /// without a vector of them).
    pub fn new_array_from_slice(&mut self, values: &[Value]) -> ObjRef {
        let p = self.intrinsics().array_prototype;
        let mut raws = self.shapes.bufs.raws.take(values.len());
        for v in values {
            raws.push(self.shapes.prims.raw_heap(v));
        }
        self.alloc_fresh(
            p,
            ObjectKind::Array {
                length: values.len() as u32,
                length_writable: true,
            },
            crate::shape::Elements::Dense(raws),
        )
    }

    /// A new Array of the current realm (prototype %Array.prototype%)
    /// whose elements are those of `parts` in order, with `length`
    /// (positions past the parts are holes): what a sequence of
    /// CreateDataProperty calls on a fresh ArrayCreate(`length`) makes,
    /// with dense elements copied as raw words. `None` (nothing allocated)
    /// when a [`ArrayPart::Dense`] source has no dense elements (or is a
    /// compact object) or its range is past them, or when the parts are
    /// longer than `length`.
    ///
    /// Only reads `parts` and allocates the result: no JavaScript runs,
    /// and the sources stay reachable from the caller while their words
    /// are copied.
    pub fn new_array_from_parts(&mut self, parts: &[ArrayPart<'_>], length: u32) -> Option<ObjRef> {
        let n: usize = parts
            .iter()
            .map(|p| match p {
                ArrayPart::Dense(_, r) => r.len(),
                ArrayPart::Holes(k) => *k,
                ArrayPart::Value(_) => 1,
            })
            .sum();
        if n > length as usize {
            return None;
        }
        // Check the sources before taking a buffer.
        for p in parts {
            if let ArrayPart::Dense(src, r) = p {
                let h = self.fat_of(*src)?;
                let Cell::Object(ob) = self.heap.get(h) else {
                    return None;
                };
                if r.start > r.end || ob.props.dense()?.len() < r.end {
                    return None;
                }
            }
        }
        let mut raws = self.shapes.bufs.raws.take(n);
        for p in parts {
            match p {
                ArrayPart::Dense(src, r) => {
                    let h = self.fat_of(*src)?;
                    let Vm { heap, shapes, .. } = self;
                    let Cell::Object(ob) = heap.get(h) else {
                        return None;
                    };
                    let s = ob.props.dense()?.get(r.clone())?;
                    for x in s {
                        shapes.prims.escape_raw(x);
                    }
                    raws.extend_from_slice(s);
                }
                ArrayPart::Holes(k) => raws.resize(raws.len() + k, RawValue::Empty),
                ArrayPart::Value(v) => raws.push(self.shapes.prims.raw_heap(v)),
            }
        }
        let p = self.intrinsics().array_prototype;
        Some(self.alloc_fresh(
            p,
            ObjectKind::Array {
                length,
                length_writable: true,
            },
            crate::shape::Elements::Dense(raws),
        ))
    }

    pub fn dense_elements(&mut self, values: Vec<Value>) -> crate::shape::Elements {
        let mut raws = self.shapes.bufs.raws.take(values.len());
        for v in &values {
            raws.push(self.shapes.prims.raw_heap(v));
        }
        crate::shape::Elements::Dense(raws)
    }

    /// Defines (or replaces) an own data property without checks.
    pub fn define_value(&mut self, o: ObjRef, key: impl Into<PropertyKey>, v: Value, a: u8) {
        let key = key.into();
        // A pending `prototype` (see `Vm::proto_pending`) is created first,
        // unless this only replaces the value of `length` or `name`.
        if self.proto_pending(o)
            && self
                .obj(o)
                .props
                .get(&self.shapes, &key)
                .is_none_or(|(old, _)| old != a)
        {
            self.materialize_proto(o);
        }
        self.building_define(o, &key, a & !attrs::ACCESSOR);
        let h = self.fat_mut(o);
        let Vm { heap, shapes, .. } = self;
        if let Cell::Object(obj) = heap.get_mut(h) {
            obj.props.set(shapes, key, a, Slot::Data(v));
        }
    }

    /// Defines (or replaces) an own accessor property without checks.
    pub fn define_accessor(
        &mut self,
        o: ObjRef,
        key: impl Into<PropertyKey>,
        get: Option<ObjRef>,
        set: Option<ObjRef>,
        a: u8,
    ) {
        let key = key.into();
        if self.proto_pending(o) {
            self.materialize_proto(o);
        }
        let a = (a & !attrs::WRITABLE) | attrs::ACCESSOR;
        self.building_define(o, &key, a);
        let h = self.fat_mut(o);
        let Vm { heap, shapes, .. } = self;
        if let Cell::Object(obj) = heap.get_mut(h) {
            obj.props.set(shapes, key, a, Slot::Accessor(get, set));
        }
    }

    /// Creates a built-in function object.
    pub fn new_native(
        &mut self,
        name: impl Into<PropertyKey>,
        length: u32,
        f: NativeFn,
        ctor: bool,
    ) -> ObjRef {
        let proto = self.intrinsics().function_prototype;
        let o = self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Native(Box::new(NativeData {
                f,
                realm: self.realm,
                is_constructor: ctor,
                slots: Vec::new(),
                special: crate::object::NativeSpecial::None,
            })),
        ));
        self.define_value(
            o,
            "length",
            Value::Number(f64::from(length)),
            attrs::CONFIGURABLE,
        );
        let name = match name.into() {
            PropertyKey::Symbol(s) => {
                let mut v: Vec<u16> = "[".encode_utf16().collect();
                if let Some(d) = s.description() {
                    v.extend_from_slice(d.units());
                }
                v.push(u16::from(b']'));
                if s.description().is_none() {
                    v.clear();
                }
                JsStr::from_vec(v)
            }
            k => k.to_js_string(),
        };
        self.define_value(o, "name", Value::String(name), attrs::CONFIGURABLE);
        o
    }

    /// Creates a named built-in function carrying host data in its slots
    /// (read them back with [`Vm::native_slots`] on `CallCtx::callee`).
    pub fn new_native_with_slots(
        &mut self,
        name: impl Into<PropertyKey>,
        length: u32,
        f: NativeFn,
        ctor: bool,
        slots: Vec<Value>,
    ) -> ObjRef {
        let o = self.new_native(name, length, f, ctor);
        if let ObjectKind::Native(n) = &mut self.obj_mut(o).kind {
            n.slots = slots;
        }
        o
    }

    /// Marks built-in `f` as one the interpreter's `Call` may perform
    /// itself (see [`NativeSpecial`](crate::object::NativeSpecial)).
    pub fn set_native_special(&mut self, f: ObjRef, special: crate::object::NativeSpecial) {
        if let ObjectKind::Native(n) = &mut self.obj_mut(f).kind {
            n.special = special;
        }
    }

    /// Creates a built-in function with captured slots (no name/length).
    pub fn new_native_closure(&mut self, f: NativeFn, slots: Vec<Value>, length: u32) -> ObjRef {
        let proto = self.intrinsics().function_prototype;
        let o = self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Native(Box::new(NativeData {
                f,
                realm: self.realm,
                is_constructor: false,
                slots,
                special: crate::object::NativeSpecial::None,
            })),
        ));
        self.define_value(
            o,
            "length",
            Value::Number(f64::from(length)),
            attrs::CONFIGURABLE,
        );
        self.define_value(
            o,
            "name",
            Value::String(JsStr::empty()),
            attrs::CONFIGURABLE,
        );
        o
    }

    /// The captured slots of the native function being called.
    pub fn native_slots(&self, callee: ObjRef) -> &[Value] {
        match &self.obj_for_kind(callee).kind {
            ObjectKind::Native(n) => &n.slots,
            _ => &[],
        }
    }

    /// Defines a built-in method `name` on `o`.
    pub fn define_method(
        &mut self,
        o: ObjRef,
        name: impl Into<PropertyKey>,
        length: u32,
        f: NativeFn,
    ) -> ObjRef {
        let key = name.into();
        let func = self.new_native(key.clone(), length, f, false);
        self.define_value(o, key, Value::Object(func), attrs::WC);
        func
    }

    /// Defines a built-in getter (and optional setter) on `o`.
    pub fn define_getter(
        &mut self,
        o: ObjRef,
        name: impl Into<PropertyKey>,
        get: NativeFn,
        set: Option<NativeFn>,
    ) {
        let key = name.into();
        let base = key.to_js_string();
        let gname = match &key {
            PropertyKey::Symbol(s) => {
                format!(
                    "get [{}]",
                    s.description()
                        .map(|d| d.to_rust_string())
                        .unwrap_or_default()
                )
            }
            _ => format!("get {base}"),
        };
        let g = self.new_native(JsStr::from(gname), 0, get, false);
        let s = set.map(|sf| {
            let sname = match &key {
                PropertyKey::Symbol(s) => format!(
                    "set [{}]",
                    s.description()
                        .map(|d| d.to_rust_string())
                        .unwrap_or_default()
                ),
                _ => format!("set {base}"),
            };
            self.new_native(JsStr::from(sname), 1, sf, false)
        });
        self.define_accessor(o, key, Some(g), s, attrs::CONFIGURABLE);
    }

    /// Calls a native function with rooting and realm switching.
    /// [`Vm::call_native`] for a call whose callee, `this` and arguments
    /// are kept alive by the caller (copies of a frame's registers) and
    /// whose result the caller stores in a root: nothing to root here.
    #[inline]
    pub(crate) fn call_native_rooted(
        &mut self,
        callee: ObjRef,
        f: NativeFn,
        realm: RealmId,
        this: Value,
        args: &[Value],
    ) -> JsResult<Value> {
        self.check_stack()?;
        let saved = self.realm;
        self.realm = realm;
        let ctx = CallCtx {
            this,
            args,
            new_target: None,
            callee,
        };
        let r = if crate::icstats::on() {
            let prev = crate::icstats::set_native(Some(callee.0));
            let r = f(self, &ctx);
            crate::icstats::set_native(prev);
            r
        } else {
            f(self, &ctx)
        };
        self.realm = saved;
        r
    }

    pub(crate) fn call_native(
        &mut self,
        callee: ObjRef,
        f: NativeFn,
        realm: RealmId,
        this: Value,
        args: &[Value],
        new_target: Option<ObjRef>,
    ) -> JsResult<Value> {
        self.check_stack()?;
        let mark = self.roots.mark();
        self.roots.push(Value::Object(callee));
        self.roots.push(this.clone());
        for a in args {
            self.root(a);
        }
        if let Some(nt) = new_target {
            self.roots.push(Value::Object(nt));
        }
        let saved = self.realm;
        self.realm = realm;
        let ctx = CallCtx {
            this,
            args,
            new_target,
            callee,
        };
        let r = if crate::icstats::on() {
            let prev = crate::icstats::set_native(Some(callee.0));
            let r = f(self, &ctx);
            crate::icstats::set_native(prev);
            r
        } else {
            f(self, &ctx)
        };
        self.realm = saved;
        self.roots.truncate(mark);
        if let Ok(v) = &r {
            self.root(v);
        }
        r
    }

    // ------------------------------------------------------------ jobs

    /// HostEnqueuePromiseJob.
    pub fn enqueue_job(&mut self, job: Job) {
        // Host jobs (`queueMicrotask`) and thenable jobs keep the
        // continuation data (reactions keep theirs: `Reaction::context`).
        let job = match job {
            Job::Callback { .. } | Job::ResolveThenable { .. }
                if !self.continuation_data.is_undefined() =>
            {
                Job::InContext {
                    job: Box::new(job),
                    context: self.continuation_data.clone(),
                }
            }
            job => job,
        };
        self.jobs.push_back(job);
    }

    /// Runs queued jobs until the queue is empty. Stops at the first
    /// uncatchable halt; JS exceptions in jobs are reported to `on_error`.
    /// Once the queue is empty, the synchronous sequence of executions
    /// that ran ends: the WeakRef targets it kept alive are released
    /// ([`Vm::clear_kept_objects`]; HTML does the same at the end of a
    /// microtask checkpoint).
    pub fn run_jobs(&mut self) -> JsResult<()> {
        let mut ran = 0u32;
        loop {
            while let Some(job) = self.jobs.pop_front() {
                self.run_job(job)?;
                self.maybe_gc();
                if let Some(idle) = self.idle_hook {
                    ran = ran.wrapping_add(1);
                    if ran.is_multiple_of(256) {
                        idle(self, false)?;
                    }
                }
            }
            let Some(idle) = self.idle_hook else { break };
            if !idle(self, true)? {
                break;
            }
        }
        self.clear_kept_objects();
        Ok(())
    }

    /// AddToKeptObjects ([§9.10.1](https://tc39.es/ecma262/#sec-addtokeptobjects)):
    /// keeps the target of a WeakRef that was just created or dereferenced
    /// alive until the end of the current synchronous sequence of jobs
    /// ([§9.10.2](https://tc39.es/ecma262/#sec-clear-kept-objects)).
    pub fn keep_during_job(&mut self, target: &Value) {
        if let Value::Object(_) = target {
            self.kept_objects.push(target.clone());
        }
    }

    /// ClearKeptObjects ([§9.10.2](https://tc39.es/ecma262/#sec-clear-kept-objects)):
    /// releases the WeakRef targets kept since the last call. Called by
    /// [`Vm::run_jobs`] once the job queue is empty; a host that ends a
    /// synchronous sequence of executions another way calls it itself.
    pub fn clear_kept_objects(&mut self) {
        self.kept_objects.clear();
    }

    /// How many FinalizationRegistries wait for their cleanup task
    /// ([`Vm::run_finalization_cleanup`]).
    pub fn pending_finalization_cleanups(&self) -> usize {
        self.finalization_queue.len()
    }

    /// Runs the cleanup task of the first FinalizationRegistry queued by
    /// a collection (HostEnqueueFinalizationRegistryCleanupJob: the host
    /// runs it as a task of its own, not as a microtask, and runs the
    /// microtasks it queues afterwards). Calls the registry's callback with
    /// the held value of each cell whose target was collected, removing
    /// the cell first
    /// ([CleanupFinalizationRegistry](https://tc39.es/ecma262/#sec-cleanup-finalization-registry)).
    /// Returns false if no registry was queued. An exception from the
    /// callback ends the task; the cells not cleaned up yet wait for the
    /// next one.
    pub fn run_finalization_cleanup(&mut self) -> JsResult<bool> {
        let Some(registry) = self.finalization_queue.pop_front() else {
            return Ok(false);
        };
        let mark = self.roots.mark();
        self.roots.push(Value::Object(registry));
        let callback = match &mut self.obj_mut(registry).kind {
            ObjectKind::FinalizationRegistry(r) => {
                r.scheduled = false;
                r.callback.clone()
            }
            _ => Value::Undefined,
        };
        self.roots.push(callback.clone());
        let mut result = Ok(true);
        // The next cell whose target was collected, removed.
        let next = |vm: &mut Vm| match &mut vm.obj_mut(registry).kind {
            ObjectKind::FinalizationRegistry(r) => r
                .cells
                .iter()
                .position(|c| c.target.is_undefined())
                .map(|i| r.cells.swap_remove(i).held),
            _ => None,
        };
        while let Some(held) = next(self) {
            self.roots.push(held.clone());
            if let Err(e) = self.call(&callback, Value::Undefined, std::slice::from_ref(&held)) {
                result = Err(e);
                break;
            }
        }
        if result.is_err()
            && let ObjectKind::FinalizationRegistry(r) = &mut self.obj_mut(registry).kind
            && !r.scheduled
            && r.cells.iter().any(|c| c.target.is_undefined())
        {
            r.scheduled = true;
            self.finalization_queue.push_back(registry);
        }
        self.roots.truncate(mark);
        result
    }

    fn run_job(&mut self, job: Job) -> JsResult<()> {
        let mark = self.roots.mark();
        // The job left the (rooted) queue: root everything it refers to.
        self.root_job(&job);
        let saved = self.continuation_data.clone();
        self.root(&saved);
        self.continuation_data = Value::Undefined;
        let r = self.run_job_in_context(job);
        self.continuation_data = saved;
        self.roots.truncate(mark);
        r
    }

    fn root_job(&mut self, job: &Job) {
        match job {
            Job::Reaction { reaction, argument } => {
                self.root(argument);
                self.root(&reaction.context);
                if let Some(h) = &reaction.handler {
                    self.root(h);
                }
                if let Some((a, b, c)) = &reaction.capability {
                    self.root(a);
                    self.root(b);
                    self.root(c);
                }
            }
            Job::ResolveThenable {
                promise,
                thenable,
                then,
            } => {
                self.root(promise);
                self.root(thenable);
                self.root(then);
            }
            Job::Callback { f, args } => {
                self.root(f);
                for a in args {
                    self.root(a);
                }
            }
            Job::InContext { job, context } => {
                self.root(context);
                self.root_job(job);
            }
        }
    }

    /// Runs `job` with the continuation data it was queued with.
    fn run_job_in_context(&mut self, job: Job) -> JsResult<()> {
        match job {
            Job::Reaction { reaction, argument } => {
                self.continuation_data = reaction.context.clone();
                self.promise_reaction_job(reaction, argument)
            }
            Job::ResolveThenable {
                promise,
                thenable,
                then,
            } => self.promise_resolve_thenable_job(promise, thenable, then),
            Job::Callback { f, args } => self.call(&f, Value::Undefined, &args).map(drop),
            Job::InContext { job, context } => {
                self.continuation_data = context;
                self.run_job_in_context(*job)
            }
        }
    }

    /// Prints a line through the host `print` hook.
    pub fn host_print(&mut self, s: &str) {
        match self.hooks.print {
            Some(p) => p(self, s),
            None => self.printed.push(s.to_owned()),
        }
    }
}

/// Pause statistics of one kind of collection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PauseStats {
    /// Number of collections.
    pub count: u64,
    /// Total pause time (nanoseconds).
    pub total_ns: u64,
    /// Longest pause (nanoseconds).
    pub max_ns: u64,
}

impl PauseStats {
    fn add(&mut self, ns: u64) {
        self.count += 1;
        self.total_ns += ns;
        self.max_ns = self.max_ns.max(ns);
    }
}

/// Garbage collection pause times (see [`Vm::gc_pause_stats`]). With the
/// environment variable `OXJS_GC_STATS=1`, a VM prints them to stderr when
/// dropped, as one line `oxjs-gc-stats {json}`. `OXJS_GC_STATS=2` also
/// switches the allocation and collection counters on
/// ([`Vm::set_gc_counters`]) and prints them as a second line,
/// `oxjs-gc-counters {json}`; with `OXJS_GC_STATS_EVERY=<n>` that line is
/// also written after every `n`-th collection (for VMs that are never
/// dropped). With `OXJS_GC_STATS_FILE=<path>` the lines are appended to
/// that file instead (for processes whose stderr is not at hand).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcPauseStats {
    /// Minor (young-generation) collections.
    pub minor: PauseStats,
    /// Full collections.
    pub full: PauseStats,
}

impl GcPauseStats {
    /// The statistics as a JSON object (times in milliseconds).
    pub fn to_json(&self) -> String {
        let ms = |ns: u64| ns as f64 / 1e6;
        format!(
            "{{\"minor\":{},\"minor_ms\":{:.3},\"minor_max_ms\":{:.3},\"full\":{},\"full_ms\":{:.3},\"full_max_ms\":{:.3}}}",
            self.minor.count,
            ms(self.minor.total_ns),
            ms(self.minor.max_ns),
            self.full.count,
            ms(self.full.total_ns),
            ms(self.full.max_ns)
        )
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let level = gc_stats_level();
        if self.gc_count > 0 && level >= 1 {
            gc_stats_emit(&format!("oxjs-gc-stats {}", self.gc_pauses.to_json()));
        }
        if level >= 1 {
            gc_stats_emit(&format!("oxjs-shapes {}", self.shapes.stats_json()));
            if self.compact_on || self.heap.compact().stats().allocated > 0 {
                gc_stats_emit(&format!("oxjs-compact {}", self.compact_stats_json()));
            }
        }
        if level >= 2
            && let Some(json) = self.gc_counters_json()
        {
            gc_stats_emit(&format!("oxjs-gc-counters {json}"));
        }
        crate::icstats::emit();
        interp_profile::dump();
        // If this is the thread's last agent, the queued dead trees are
        // dropped now, and the units its fields still hold drop theirs
        // at once.
        oxide_js_bytecode::end_tree_drop_deferral();
    }
}

/// `OXJS_INTERP_PROFILE=1`: which code the interpreter runs. At each
/// interpreter safepoint the instructions of the quantum just run are
/// charged to the top frame's code block (a sampling profile at no cost
/// when off), and when the interpreter returns to its caller the rest of
/// the quantum is charged too (so short runs, such as an interpreted
/// callee of compiled code, count); the blocks with the most are printed
/// to stderr when the VM is dropped, with their JIT state (code the
/// baseline JIT never compiled shows up here).
///
/// `OXJS_INTERP_PROFILE=<file>` appends the output to that file instead
/// (`{pid}` in the name is replaced by the process id), for processes whose
/// stderr is not kept or that exit without dropping their VMs; with
/// `OXJS_INTERP_PROFILE_EVERY_MS=<ms>` it also gets a line of the running
/// totals at most every `<ms>` milliseconds while the interpreter runs
/// (`oxjs-interp-snapshot`, tab-separated: Unix time in ms, instructions,
/// below threshold, of which later compiled, waiting, compiled,
/// failed/other, then the entries by class and their instruction-weighted
/// counts).
pub(crate) mod interp_profile {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use oxide_js_bytecode::code::{CodeBlock, JitInfo};

    /// Per code block: name, instructions, sampled steps, last JIT state,
    /// steps by JIT class at the sample (see [`crate::Vm::jit_class`]),
    /// whether the block was compiled at some point.
    struct Entry {
        name: String,
        insns: usize,
        steps: u64,
        state: u64,
        by_class: [u64; 4],
        compiled: bool,
        /// Steps charged while the interpreter loop was entered by native
        /// code ([`ORIGIN_NATIVE`]).
        native: u64,
    }

    thread_local! {
        static COUNTS: RefCell<HashMap<usize, Entry>> = RefCell::new(HashMap::new());
        /// Frame entries plus back-edges seen by `Vm::jit_function`, by
        /// class (and instruction-weighted: times the block's size).
        static ENTRIES: RefCell<[(u64, u64); 4]> = const { RefCell::new([(0, 0); 4]) };
        /// When the last snapshot line was written.
        static LAST: Cell<Option<Instant>> = const { Cell::new(None) };
        /// Who entered the running interpreter loop ([`ORIGIN_NATIVE`],
        /// [`ORIGIN_NESTED`] or [`ORIGIN_OTHER`]), and the steps charged by
        /// origin, plus the native origin's steps by class.
        static ORIGIN: Cell<u8> = const { Cell::new(ORIGIN_OTHER) };
        static BY_ORIGIN: Cell<[u64; 7]> = const { Cell::new([0; 7]) };
        /// Snapshot lines written so far.
        static SNAPSHOTS: Cell<u32> = const { Cell::new(0) };
    }

    /// The interpreter loop was entered by a call from native code (a
    /// built-in's callback, `Vm::call`: accessors, `call`/`apply`, event
    /// listeners, the embedder).
    pub(crate) const ORIGIN_NATIVE: u8 = 0;
    /// Entered by compiled code for a callee without compiled code
    /// (`jit_interpret_nested`).
    pub(crate) const ORIGIN_NESTED: u8 = 1;
    /// Anything else (scripts, modules, jobs, generators).
    pub(crate) const ORIGIN_OTHER: u8 = 2;

    /// Sets who entered the interpreter loop about to run; returns the
    /// previous origin, to restore when it returns.
    pub(crate) fn set_origin(o: u8) -> u8 {
        ORIGIN.replace(o)
    }

    /// Where the profile goes: `None` (off), `Some(None)` (stderr) or a
    /// file.
    fn target() -> Option<&'static Option<Mutex<std::fs::File>>> {
        static TARGET: std::sync::OnceLock<Option<Option<Mutex<std::fs::File>>>> =
            std::sync::OnceLock::new();
        TARGET
            .get_or_init(|| {
                let v = std::env::var("OXJS_INTERP_PROFILE").ok()?;
                match v.trim() {
                    "" | "0" => None,
                    "1" => Some(None),
                    path => {
                        let path = path.replace("{pid}", &std::process::id().to_string());
                        let f = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                            .ok()?;
                        Some(Some(Mutex::new(f)))
                    }
                }
            })
            .as_ref()
    }

    /// Whether the profile is on.
    pub(crate) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| target().is_some())
    }

    /// Writes one line of the profile (see [`target`]).
    fn line(s: &str) {
        use std::io::Write as _;
        match target() {
            Some(Some(f)) => {
                if let Ok(mut f) = f.lock() {
                    let _ = writeln!(f, "{s}");
                }
            }
            Some(None) => eprintln!("{s}"),
            None => {}
        }
    }

    /// The snapshot interval (`OXJS_INTERP_PROFILE_EVERY_MS`), if any.
    fn every() -> Option<Duration> {
        static EVERY: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
        *EVERY.get_or_init(|| {
            std::env::var("OXJS_INTERP_PROFILE_EVERY_MS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&ms: &u64| ms > 0)
                .map(Duration::from_millis)
        })
    }

    /// The running totals: instructions, by class (0 below, 1 below and
    /// compiled later, 2 waiting, 3 compiled, 4 failed/other), entries by
    /// class and instruction-weighted entries by class.
    fn totals(c: &HashMap<usize, Entry>) -> (u64, [u64; 5], [(u64, u64); 4]) {
        let mut k = [0u64; 5];
        let mut total = 0;
        for e in c.values() {
            total += e.steps;
            k[0] += e.by_class[0];
            if e.compiled {
                k[1] += e.by_class[0];
            }
            k[2] += e.by_class[1];
            k[3] += e.by_class[2];
            k[4] += e.by_class[3];
        }
        (total, k, ENTRIES.with(|e| *e.borrow()))
    }

    /// The `oxjs-interp-snapshot` line of `c` (see the module docs).
    fn snapshot_line(c: &HashMap<usize, Entry>) -> String {
        let (total, k, e) = totals(c);
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        format!(
            "oxjs-interp-snapshot\t{ms}\t{total}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            k[0],
            k[1],
            k[2],
            k[3],
            k[4],
            e[0].0,
            e[1].0,
            e[2].0,
            e[3].0,
            e[0].1,
            e[1].1,
            e[2].1,
            e[3].1,
        ) + &BY_ORIGIN
            .get()
            .iter()
            .fold(String::new(), |s, n| s + "\t" + &n.to_string())
    }

    /// Writes a snapshot line if the interval passed (see [`every`]).
    fn maybe_snapshot(c: &HashMap<usize, Entry>) {
        let Some(every) = every() else {
            return;
        };
        let now = Instant::now();
        if LAST.get().is_some_and(|t| now - t < every) {
            return;
        }
        LAST.set(Some(now));
        line(&snapshot_line(c));
        let n = SNAPSHOTS.get() + 1;
        SNAPSHOTS.set(n);
        if n.is_multiple_of(REPORT_EVERY) {
            report(c);
        }
    }

    /// See [`report`].
    const REPORT_EVERY: u32 = 250;

    fn entry<'a>(c: &'a mut HashMap<usize, Entry>, code: &CodeBlock) -> &'a mut Entry {
        c.entry(std::ptr::from_ref(code) as usize)
            .or_insert_with(|| Entry {
                name: code.name.to_rust_string(),
                insns: code.insns.len(),
                steps: 0,
                state: 0,
                by_class: [0; 4],
                compiled: false,
                native: 0,
            })
    }

    /// Charges `steps` interpreted instructions to `code`, whose JIT class
    /// is `class` (0 below the threshold, 1 waiting for its background
    /// compilation, 2 compiled, 3 failed or not compilable).
    #[cold]
    pub(crate) fn add(code: &CodeBlock, steps: u32, class: u8) {
        if steps == 0 {
            return;
        }
        COUNTS.with(|c| {
            let mut c = c.borrow_mut();
            let e = entry(&mut c, code);
            e.steps += u64::from(steps);
            e.state = code.jit.state.get();
            e.by_class[usize::from(class.min(3))] += u64::from(steps);
            let mut o = BY_ORIGIN.get();
            let origin = usize::from(ORIGIN.get().min(2));
            o[origin] += u64::from(steps);
            if origin == usize::from(ORIGIN_NATIVE) {
                o[3 + usize::from(class.min(3))] += u64::from(steps);
                e.native += u64::from(steps);
            }
            BY_ORIGIN.set(o);
            maybe_snapshot(&c);
        });
    }

    /// Notes that `code` was submitted for compilation.
    #[cold]
    pub(crate) fn compiled(code: &CodeBlock) {
        COUNTS.with(|c| entry(&mut c.borrow_mut(), code).compiled = true);
    }

    /// Counts one entry (frame entry or back-edge) into `code` of `class`.
    #[cold]
    pub(crate) fn entered(code: &CodeBlock, class: u8) {
        ENTRIES.with(|e| {
            let mut e = e.borrow_mut();
            let k = usize::from(class.min(3));
            e[k].0 += 1;
            e[k].1 += code.insns.len() as u64;
        });
    }

    pub(super) fn dump() {
        if !on() {
            return;
        }
        COUNTS.with(|c| {
            let c = c.borrow();
            if every().is_some() {
                line(&snapshot_line(&c));
            }
            report(&c);
        });
    }

    /// The summary and the 40 code blocks with the most interpreted
    /// instructions (at the end, and with snapshots every
    /// `REPORT_EVERY` of them, for processes that never drop their VM).
    fn report(c: &HashMap<usize, Entry>) {
        {
            let (total, k, e) = totals(c);
            let pct = |n: u64| 100.0 * n as f64 / total.max(1) as f64;
            line(&format!(
                "oxjs-interp-profile: {total} interpreted instructions sampled"
            ));
            line(&format!(
                "oxjs-interp-profile: classes: below threshold {:.1}% (later compiled {:.1}%), waiting {:.1}%, compiled {:.1}%, failed/other {:.1}%",
                pct(k[0]),
                pct(k[1]),
                pct(k[2]),
                pct(k[3]),
                pct(k[4])
            ));
            let o = BY_ORIGIN.get();
            line(&format!(
                "oxjs-interp-profile: entered by native code {:.1}% (below {:.1}%, waiting {:.1}%, compiled {:.1}%, failed/other {:.1}%), nested for compiled code {:.1}%, other {:.1}%",
                pct(o[0]),
                pct(o[3]),
                pct(o[4]),
                pct(o[5]),
                pct(o[6]),
                pct(o[1]),
                pct(o[2])
            ));
            line(&format!(
                "oxjs-interp-profile: entries (insn-weighted): below {} ({}), waiting {} ({}), compiled {} ({}), failed/other {} ({})",
                e[0].0, e[0].1, e[1].0, e[1].1, e[2].0, e[2].1, e[3].0, e[3].1
            ));
            let mut v: Vec<_> = c.values().collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.steps));
            for e in v.into_iter().take(40) {
                let jit = match e.state {
                    0 => "not compiled",
                    JitInfo::FAILED => "compile failed",
                    _ => "compiled",
                };
                line(&format!(
                    "oxjs-interp-profile: {:6.2}% {:>6} insns  {jit:<14} native {:5.1}%  {}",
                    pct(e.steps),
                    e.insns,
                    100.0 * e.native as f64 / e.steps.max(1) as f64,
                    e.name
                ));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn totals_and_snapshot_line() {
            let mut c = HashMap::new();
            let e = |by_class: [u64; 4], compiled| Entry {
                name: String::new(),
                insns: 10,
                steps: by_class.iter().sum(),
                state: 0,
                by_class,
                compiled,
                native: 0,
            };
            c.insert(1, e([100, 20, 0, 1], true));
            c.insert(2, e([50, 0, 3, 0], false));
            let (total, k, _) = totals(&c);
            assert_eq!(total, 174);
            assert_eq!(k, [150, 100, 20, 3, 1]);
            let l = snapshot_line(&c);
            let f: Vec<&str> = l.split('\t').collect();
            assert_eq!(f.len(), 23);
            assert_eq!(f[0], "oxjs-interp-snapshot");
            assert_eq!(&f[2..8], ["174", "150", "100", "20", "3", "1"]);
        }
    }
}

/// Dead code blocks dropped per safepoint (see `Vm::release_dead_code`).
const DEAD_CODE_PER_SAFEPOINT: usize = 64;

/// Live old cells from which full collections are incremental by default
/// (see [`Vm::set_gc_incremental`]): marking that many takes a few
/// milliseconds.
const GC_INCREMENTAL_MIN: usize = 64 * 1024;

/// Young cells at most between minor collections while full collections
/// are incremental (see [`Heap::set_young_cap`]; the environment variable
/// `OXJS_GC_YOUNG_CAP` sets it): the largest adaptive nursery, so that only
/// the nursery of twice the live heap while most young cells survive is
/// bounded (its minor collections took 45 to 80 ms on JetStream 2). A
/// minor collection of 256 Ki young cells takes up to about 30 ms; 128 Ki
/// bound it to about 20 ms, but cost 15 % more minor collection time.
const GC_YOUNG_CAP: usize = 256 * 1024;

/// Cells the program may allocate while an incremental marking runs, at
/// least (or as many as the old cells when it started): past that, the
/// marking ends in one pause (new cells are old until it ends).
const GC_INCREMENTAL_ALLOCATION_MIN: usize = 256 * 1024;

/// Cells the program may allocate after an incremental marking was done
/// while the embedder that started it has not ended it (see
/// [`Vm::start_full_collection`]): a few tasks of a page; a long task
/// ends the marking itself, and keeps no more garbage for it.
const GC_HOLD_CELLS: usize = 32 * 1024;

/// The length of a step of an incremental collection (marking or lazy
/// sweep) at a safepoint.
const GC_STEP: std::time::Duration = std::time::Duration::from_micros(1500);

/// Time a safepoint may spend dropping dead code and releasing dead
/// syntax trees (see `Vm::release_dead_code`); the last block or tree
/// slice may overrun it by some tens of microseconds.
const DEAD_CODE_BUDGET: std::time::Duration = std::time::Duration::from_micros(750);

/// `OXJS_GC_WORST=<file>`: where the slowest collections are written.
fn gc_worst_path() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        std::env::var("OXJS_GC_WORST")
            .ok()
            .filter(|s| !s.is_empty())
    })
    .as_deref()
}

impl Vm {
    /// Keeps the 24 slowest collections with their phase times and
    /// rewrites `path` when the list changes (rarely once warm, so the
    /// counter costs nothing per collection, unlike the event log).
    #[cold]
    fn gc_worst_record(&self, path: &str, kind: CollectionKind, ns: u64) {
        const N: usize = 32;
        // One list per process: a renderer runs several heaps (frames,
        // workers).
        static WORST: std::sync::Mutex<Vec<(u64, String)>> = std::sync::Mutex::new(Vec::new());
        let mut worst = WORST.lock().unwrap_or_else(|e| e.into_inner());
        if worst.len() >= N && worst.last().is_some_and(|w| w.0 >= ns) {
            return;
        }
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let t = START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_secs_f64();
        let [mark, sweep, weak, cycle] = self.gc_phase_ns.map(|n| n as f64 / 1e6);
        let [roots, drain, fix, prims] = self.gc_mark_ns.map(|n| n as f64 / 1e6);
        let s = self.heap.stats();
        let line = format!(
            "t={t:.2}s\tvm={:x}\tkind={kind:?}\tms={:.3}\tmark={mark:.3}\troots={roots:.3}\tdrain={drain:.3}\tfix={fix:.3}\tprims={prims:.3}\tsweep={sweep:.3}\tweak={weak:.3}\tpools={cycle:.3}\ttable={:.3}\treclaim={:.3}\tlive={}\tslots={}",
            std::ptr::from_ref(self) as usize,
            ns as f64 / 1e6,
            s.last_table_ns as f64 / 1e6,
            self.shapes.bufs.flush_ns as f64 / 1e6,
            s.live,
            self.heap.slot_count(),
        );
        let at = worst.partition_point(|w| w.0 >= ns);
        worst.insert(at, (ns, line));
        worst.truncate(N);
        let text: String = worst.iter().map(|w| format!("{}\n", w.1)).collect();
        let _ = std::fs::write(format!("{path}.{}", std::process::id()), text);
    }
}

/// `OXJS_GC_DEFER=<cells>`, for measurements only: no collection of any
/// kind runs while fewer cells are live (an upper bound on what pacing
/// can save; primitive-table entries are not swept either).
fn gc_defer() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_GC_DEFER")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    })
}

/// `OXJS_GC_NO_FULL=1`, for measurements only: every collection is a
/// minor one (what a page would pay if no full collection fell into its
/// load; old garbage and DOM nodes are never reclaimed).
fn gc_no_full() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_GC_NO_FULL") == Some(true))
}

/// Whether `OXJS_GC_TRACE=1` (one stderr line per collection).
fn gc_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_GC_TRACE") == Some(true))
}

/// Whether `OXJS_GC_RETAIN=1` (see [`crate::retain`]).
fn gc_retain() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_GC_RETAIN") == Some(true))
}

/// The value of `OXJS_GC_STATS`: 1 (pause times), 2 (also the counters of
/// [`Vm::set_gc_counters`]), else 0.
fn gc_stats_level() -> u8 {
    match std::env::var("OXJS_GC_STATS")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// Writes a line of GC statistics: to stderr, or appended to the file
/// `OXJS_GC_STATS_FILE` names.
fn gc_stats_emit(line: &str) {
    use std::io::Write as _;
    if let Some(path) = std::env::var_os("OXJS_GC_STATS_FILE")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(f, "{line}");
        return;
    }
    eprintln!("{line}");
}

/// An environment variable read as a switch: `Some(true)` for `1`,
/// `Some(false)` for `0`, `None` otherwise.
fn env_flag(name: &str) -> Option<bool> {
    match std::env::var(name).ok()?.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Helper: a `Value::String` from Rust text.
pub fn js_str(s: &str) -> Value {
    Value::String(JsStr::from(s))
}
