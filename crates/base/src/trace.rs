//! Performance tracing across processes (`RUSTOMIUM_TRACE=<file.json>`,
//! `rustomium://tracing`, the automation command `trace`).
//!
//! Code marks spans ([`span`]), instants ([`instant`]), counters
//! ([`counter`]) and asynchronous intervals ([`async_begin`] /
//! [`async_end`], such as network requests) with a [`Category`]. Each
//! thread records into its own ring buffer ([`CAPACITY`] events; the
//! oldest are dropped when it is full). While tracing is off every entry
//! point costs one relaxed atomic load ([`enabled`]); while it is on, an
//! event costs a clock read, an uncontended lock and a buffer push (about
//! 0.15 µs; `cargo test -p rustomium-base --release -- --ignored cost`).
//!
//! Every process records into its own buffers. The browser drives a
//! session ([`begin`] / [`end`]): child processes register a
//! [`RemoteControl`] (the browser side of their IPC link), receive
//! [`Control`] messages over the existing protocols and answer
//! [`Control::Collect`] with [`ProcessTrace`] chunks, which the browser's
//! IPC threads pass to [`deliver`]. [`to_chrome_json`] writes the Chrome
//! Trace Event format, which <https://ui.perfetto.dev> and
//! `chrome://tracing` open: real process and thread ids (see
//! [`set_thread_id_source`]), process and thread names, and the URLs a
//! renderer shows as process labels.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Events each thread keeps (the oldest are dropped beyond this).
pub const CAPACITY: usize = 1 << 18;

/// Most events in one [`ProcessTrace`] chunk sent over IPC.
pub const CHUNK_EVENTS: usize = 100_000;

/// Most threads, events per thread, and bytes per string a received chunk
/// may hold (see [`ProcessTrace::check`]).
const MAX_THREADS: usize = 4096;
const MAX_STRING: usize = 64 * 1024;
const MAX_ARGS: usize = 64;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether tracing is on in this process: one relaxed load, so callers can
/// skip building arguments.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// What a traced event is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Category {
    /// Script tasks, timers, microtasks, `requestAnimationFrame`, parsing.
    Js,
    /// Style resolution: rule collection, invalidation, matching, cascade.
    Style,
    /// Box tree construction and layout.
    Layout,
    /// Display list construction.
    Paint,
    /// Inter-process messages.
    Ipc,
    /// Compositing, rasterization and presentation (browser, GPU).
    Gpu,
    /// Network requests.
    Net,
    /// Input events.
    Input,
    /// Garbage collection.
    Gc,
    /// JIT and bytecode compilation.
    Jit,
    /// Media demuxing and decoding.
    Media,
    /// Navigation and loading milestones.
    Loading,
    /// Browser shell work (event loop, tabs, windows).
    Browser,
}

impl Category {
    /// The `cat` name in trace files.
    pub fn name(self) -> &'static str {
        match self {
            Category::Js => "js",
            Category::Style => "style",
            Category::Layout => "layout",
            Category::Paint => "paint",
            Category::Ipc => "ipc",
            Category::Gpu => "gpu",
            Category::Net => "net",
            Category::Input => "input",
            Category::Gc => "gc",
            Category::Jit => "jit",
            Category::Media => "media",
            Category::Loading => "loading",
            Category::Browser => "browser",
        }
    }
}

/// The kind of an [`Event`] (Chrome's `ph`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// A span with a duration (`X`).
    Complete,
    /// A point in time (`i`).
    Instant,
    /// A counter sample (`C`); its value is the first argument.
    Counter,
    /// Start of an asynchronous interval (`b`), matched by `id`.
    AsyncBegin,
    /// End of an asynchronous interval (`e`).
    AsyncEnd,
}

/// An argument value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Arg {
    /// An integer.
    Int(i64),
    /// A number.
    Float(f64),
    /// Text.
    Str(Cow<'static, str>),
}

impl From<i64> for Arg {
    fn from(v: i64) -> Arg {
        Arg::Int(v)
    }
}
impl From<u64> for Arg {
    fn from(v: u64) -> Arg {
        Arg::Int(i64::try_from(v).unwrap_or(i64::MAX))
    }
}
impl From<usize> for Arg {
    fn from(v: usize) -> Arg {
        Arg::Int(i64::try_from(v).unwrap_or(i64::MAX))
    }
}
impl From<u32> for Arg {
    fn from(v: u32) -> Arg {
        Arg::Int(i64::from(v))
    }
}
impl From<i32> for Arg {
    fn from(v: i32) -> Arg {
        Arg::Int(i64::from(v))
    }
}
impl From<bool> for Arg {
    fn from(v: bool) -> Arg {
        Arg::Int(i64::from(v))
    }
}
impl From<f64> for Arg {
    fn from(v: f64) -> Arg {
        Arg::Float(v)
    }
}
impl From<f32> for Arg {
    fn from(v: f32) -> Arg {
        Arg::Float(f64::from(v))
    }
}
impl From<&'static str> for Arg {
    fn from(v: &'static str) -> Arg {
        Arg::Str(Cow::Borrowed(v))
    }
}
impl From<String> for Arg {
    fn from(v: String) -> Arg {
        Arg::Str(Cow::Owned(v))
    }
}
impl From<Duration> for Arg {
    /// Milliseconds.
    fn from(v: Duration) -> Arg {
        Arg::Float(v.as_secs_f64() * 1e3)
    }
}

/// Named arguments of an event.
pub type Args = Vec<(Cow<'static, str>, Arg)>;

/// One recorded event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Start time: nanoseconds since the Unix epoch in collected traces
    /// (since this process's anchor while buffered).
    pub ts: i64,
    /// Duration in nanoseconds ([`Phase::Complete`]).
    pub dur: i64,
    /// The kind.
    pub phase: Phase,
    /// The category.
    pub cat: Category,
    /// The name.
    pub name: Cow<'static, str>,
    /// Matches [`Phase::AsyncBegin`] with [`Phase::AsyncEnd`].
    pub id: u64,
    /// Arguments.
    pub args: Args,
}

/// The events of one thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadTrace {
    /// The OS thread id (see [`set_thread_id_source`]).
    pub tid: u64,
    /// The thread's name.
    pub name: String,
    /// Events oldest first.
    pub events: Vec<Event>,
    /// Events dropped because the ring buffer was full.
    pub dropped: u64,
}

/// What one process recorded (or one chunk of it, see [`CHUNK_EVENTS`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessTrace {
    /// The OS process id (the browser replaces a child's claim with the
    /// id it knows).
    pub pid: u32,
    /// The process's name (`Browser`, `Renderer`, `Network`, `Media`).
    pub name: String,
    /// Labels shown next to the name (a renderer's document URLs).
    pub labels: Vec<String>,
    /// The threads.
    pub threads: Vec<ThreadTrace>,
    /// Whether this is the process's last chunk for the request.
    pub last: bool,
}

impl ProcessTrace {
    /// Checks the sizes of a chunk received from a less-privileged process.
    pub fn check(&self) -> Result<(), String> {
        let long = |s: &str| s.len() > MAX_STRING;
        if self.threads.len() > MAX_THREADS {
            return Err("too many threads".into());
        }
        if long(&self.name) || self.labels.len() > 64 || self.labels.iter().any(|l| long(l)) {
            return Err("names too long".into());
        }
        let events: usize = self.threads.iter().map(|t| t.events.len()).sum();
        if events > CHUNK_EVENTS {
            return Err("too many events".into());
        }
        for t in &self.threads {
            if long(&t.name) {
                return Err("thread name too long".into());
            }
            for e in &t.events {
                if long(&e.name)
                    || e.args.len() > MAX_ARGS
                    || e.args
                        .iter()
                        .any(|(k, v)| long(k) || matches!(v, Arg::Str(s) if long(s)))
                {
                    return Err("event too large".into());
                }
            }
        }
        Ok(())
    }
}

/// Messages from the browser to a child process's tracing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    /// Start recording (buffers start empty).
    Start,
    /// Send what was recorded ([`ProcessTrace`] chunks, the last one with
    /// `last` set), stopping first with `stop`.
    Collect {
        /// Stop recording.
        stop: bool,
    },
}

// ---------------------------------------------------------------------
// Clock

/// This process's clock anchor: an `Instant` and the Unix time (ns) it
/// corresponds to, so traces of several processes share a time base.
fn anchor() -> &'static (Instant, i64) {
    static ANCHOR: OnceLock<(Instant, i64)> = OnceLock::new();
    ANCHOR.get_or_init(|| {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        (Instant::now(), unix)
    })
}

fn since_anchor(t: Instant) -> i64 {
    i64::try_from(t.saturating_duration_since(anchor().0).as_nanos()).unwrap_or(i64::MAX)
}

/// The current time in trace units (nanoseconds since the Unix epoch).
pub fn now_ns() -> i64 {
    since_anchor(Instant::now()) + anchor().1
}

// ---------------------------------------------------------------------
// Thread buffers

#[derive(Debug, Default)]
struct Ring {
    events: VecDeque<Event>,
    dropped: u64,
}

#[derive(Debug)]
struct ThreadBuf {
    tid: u64,
    name: String,
    ring: Mutex<Ring>,
}

fn registry() -> &'static Mutex<Vec<Arc<ThreadBuf>>> {
    static THREADS: Mutex<Vec<Arc<ThreadBuf>>> = Mutex::new(Vec::new());
    &THREADS
}

static TID_SOURCE: OnceLock<fn() -> u64> = OnceLock::new();

/// Sets the function that gives the calling thread's OS id (crates that
/// may use `unsafe` provide it; see `rustomium_ipc::os::current_thread_id`).
/// Without it threads get sequential ids.
pub fn set_thread_id_source(f: fn() -> u64) {
    let _ = TID_SOURCE.set(f);
}

fn current_tid() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    match TID_SOURCE.get() {
        Some(f) => f(),
        None => NEXT.fetch_add(1, Ordering::Relaxed),
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Arc<ThreadBuf>>> = const { RefCell::new(None) };
}

fn push(event: Event) {
    let _ = LOCAL.try_with(|local| {
        let mut local = local.borrow_mut();
        let buf = local.get_or_insert_with(|| {
            let tid = current_tid();
            let name = std::thread::current()
                .name()
                .map_or_else(|| format!("thread {tid}"), str::to_owned);
            let buf = Arc::new(ThreadBuf {
                tid,
                name,
                ring: Mutex::default(),
            });
            registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(buf.clone());
            buf
        });
        let mut ring = buf.ring.lock().unwrap_or_else(PoisonError::into_inner);
        if ring.events.len() >= CAPACITY {
            ring.events.pop_front();
            ring.dropped += 1;
        }
        ring.events.push_back(event);
    });
}

// ---------------------------------------------------------------------
// Recording

/// A span in progress; recorded as one complete event when dropped.
/// Inert (and free) while tracing is off.
#[must_use = "a span measures until it is dropped"]
#[derive(Debug)]
pub struct Span(Option<Open>);

#[derive(Debug)]
struct Open {
    start: Instant,
    cat: Category,
    name: Cow<'static, str>,
    args: Args,
}

impl Span {
    /// A span that records nothing.
    pub const fn none() -> Span {
        Span(None)
    }

    /// Whether this span will be recorded.
    pub fn is_recording(&self) -> bool {
        self.0.is_some()
    }

    /// Adds an argument (ignored while not recording).
    pub fn arg(&mut self, key: &'static str, value: impl Into<Arg>) -> &mut Span {
        if let Some(o) = &mut self.0 {
            o.args.push((Cow::Borrowed(key), value.into()));
        }
        self
    }

    /// Adds an argument computed only while recording.
    pub fn arg_with<A: Into<Arg>>(&mut self, key: &'static str, value: impl FnOnce() -> A) {
        if let Some(o) = &mut self.0 {
            o.args.push((Cow::Borrowed(key), value().into()));
        }
    }

    /// Replaces the name (while recording).
    pub fn rename(&mut self, name: impl Into<Cow<'static, str>>) {
        if let Some(o) = &mut self.0 {
            o.name = name.into();
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(o) = self.0.take()
            && enabled()
        {
            let end = Instant::now();
            push(Event {
                ts: since_anchor(o.start),
                dur: i64::try_from(end.saturating_duration_since(o.start).as_nanos())
                    .unwrap_or(i64::MAX),
                phase: Phase::Complete,
                cat: o.cat,
                name: o.name,
                id: 0,
                args: o.args,
            });
        }
    }
}

/// Starts a span named `name`.
#[inline]
pub fn span(cat: Category, name: &'static str) -> Span {
    if !enabled() {
        return Span(None);
    }
    Span(Some(Open {
        start: Instant::now(),
        cat,
        name: Cow::Borrowed(name),
        args: Vec::new(),
    }))
}

/// Starts a span whose name is computed only while tracing.
#[inline]
pub fn span_with(cat: Category, name: impl FnOnce() -> String) -> Span {
    if !enabled() {
        return Span(None);
    }
    Span(Some(Open {
        start: Instant::now(),
        cat,
        name: Cow::Owned(name()),
        args: Vec::new(),
    }))
}

thread_local! {
    /// What forced the synchronous work in progress on this thread (see
    /// [`forced_by`]).
    static FORCED_BY: RefCell<Option<Cow<'static, str>>> = const { RefCell::new(None) };
}

/// Marks what is forcing the work done until the guard drops (the
/// web API a script called that needs current styles or layout, such as
/// `offsetWidth` or `getComputedStyle`): style and layout spans recorded
/// meanwhile carry it ([`forcing`]). Free while tracing is off.
pub fn forced_by(what: impl FnOnce() -> Cow<'static, str>) -> ForcedBy {
    if !enabled() {
        return ForcedBy(None);
    }
    let previous = FORCED_BY.with(|f| f.borrow_mut().replace(what()));
    ForcedBy(Some(previous))
}

/// The innermost [`forced_by`] in effect on this thread, if tracing.
pub fn forcing() -> Option<Cow<'static, str>> {
    if !enabled() {
        return None;
    }
    FORCED_BY.with(|f| f.borrow().clone())
}

/// Restores the previous [`forced_by`] mark when dropped.
#[must_use = "the mark lasts until the guard drops"]
#[derive(Debug)]
pub struct ForcedBy(Option<Option<Cow<'static, str>>>);

impl Drop for ForcedBy {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            FORCED_BY.with(|f| *f.borrow_mut() = previous);
        }
    }
}

/// Records a span that already happened (from `start` to `end`).
pub fn complete(
    cat: Category,
    name: impl Into<Cow<'static, str>>,
    start: Instant,
    end: Instant,
    args: Args,
) {
    if !enabled() {
        return;
    }
    push(Event {
        ts: since_anchor(start),
        dur: i64::try_from(end.saturating_duration_since(start).as_nanos()).unwrap_or(i64::MAX),
        phase: Phase::Complete,
        cat,
        name: name.into(),
        id: 0,
        args,
    });
}

/// Records a point in time.
pub fn instant(cat: Category, name: impl Into<Cow<'static, str>>, args: Args) {
    if !enabled() {
        return;
    }
    push(Event {
        ts: since_anchor(Instant::now()),
        dur: 0,
        phase: Phase::Instant,
        cat,
        name: name.into(),
        id: 0,
        args,
    });
}

/// Records a counter sample.
pub fn counter(cat: Category, name: &'static str, value: f64) {
    if !enabled() {
        return;
    }
    push(Event {
        ts: since_anchor(Instant::now()),
        dur: 0,
        phase: Phase::Counter,
        cat,
        name: Cow::Borrowed(name),
        id: 0,
        args: vec![(Cow::Borrowed("value"), Arg::Float(value))],
    });
}

/// Starts an asynchronous interval `id` (it may end on another thread).
pub fn async_begin(cat: Category, name: impl Into<Cow<'static, str>>, id: u64, args: Args) {
    if !enabled() {
        return;
    }
    push(Event {
        ts: since_anchor(Instant::now()),
        dur: 0,
        phase: Phase::AsyncBegin,
        cat,
        name: name.into(),
        id,
        args,
    });
}

/// Ends the asynchronous interval `id` (same category and name).
pub fn async_end(cat: Category, name: impl Into<Cow<'static, str>>, id: u64, args: Args) {
    if !enabled() {
        return;
    }
    push(Event {
        ts: since_anchor(Instant::now()),
        dur: 0,
        phase: Phase::AsyncEnd,
        cat,
        name: name.into(),
        id,
        args,
    });
}

/// Builds an [`Args`] list: `args![("bytes", n), ("url", url)]`.
#[macro_export]
macro_rules! trace_args {
    ($(($k:expr, $v:expr)),* $(,)?) => {
        vec![$((::std::borrow::Cow::Borrowed($k), $crate::trace::Arg::from($v))),*]
    };
}

// ---------------------------------------------------------------------
// Process state

#[derive(Debug, Default)]
struct ProcessMeta {
    name: String,
    labels: Vec<String>,
}

fn meta() -> &'static Mutex<ProcessMeta> {
    static META: Mutex<ProcessMeta> = Mutex::new(ProcessMeta {
        name: String::new(),
        labels: Vec::new(),
    });
    &META
}

/// Names this process in traces (`Browser`, `Renderer`, ...).
pub fn set_process_name(name: &str) {
    meta().lock().unwrap_or_else(PoisonError::into_inner).name = name.to_owned();
}

/// Sets the labels shown next to the process name (a renderer's URLs).
pub fn set_process_labels(labels: Vec<String>) {
    meta().lock().unwrap_or_else(PoisonError::into_inner).labels = labels;
}

/// Starts recording in this process (buffers start empty). Does nothing
/// if already recording.
pub fn start() {
    if ENABLED.load(Ordering::Acquire) {
        return;
    }
    let _ = anchor();
    for t in registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        *t.ring.lock().unwrap_or_else(PoisonError::into_inner) = Ring::default();
    }
    ENABLED.store(true, Ordering::Release);
}

/// Stops recording in this process (the buffers are kept for [`collect`]).
pub fn stop() {
    ENABLED.store(false, Ordering::Release);
}

/// Takes everything this process recorded, in chunks of at most
/// [`CHUNK_EVENTS`] events (the last one has `last` set; there is always
/// at least one).
pub fn collect() -> Vec<ProcessTrace> {
    let base = anchor().1;
    let (name, labels) = {
        let m = meta().lock().unwrap_or_else(PoisonError::into_inner);
        (m.name.clone(), m.labels.clone())
    };
    let pid = std::process::id();
    let mut chunks = Vec::new();
    let mut current = ProcessTrace {
        pid,
        name: name.clone(),
        labels: labels.clone(),
        threads: Vec::new(),
        last: false,
    };
    let mut in_current = 0;
    let mut reg = registry().lock().unwrap_or_else(PoisonError::into_inner);
    for t in reg.iter() {
        let (events, dropped) = {
            let mut ring = t.ring.lock().unwrap_or_else(PoisonError::into_inner);
            let r = std::mem::take(&mut *ring);
            (r.events, r.dropped)
        };
        let mut events: Vec<Event> = events.into();
        for e in &mut events {
            e.ts = e.ts.saturating_add(base);
            // Chunks with longer strings are rejected (`ProcessTrace::check`).
            clip(&mut e.name);
            e.args.truncate(MAX_ARGS);
            for (k, v) in &mut e.args {
                clip(k);
                if let Arg::Str(s) = v {
                    clip(s);
                }
            }
        }
        let mut first = true;
        while first || !events.is_empty() {
            let room = CHUNK_EVENTS - in_current;
            let rest = if events.len() > room {
                events.split_off(room)
            } else {
                Vec::new()
            };
            in_current += events.len();
            current.threads.push(ThreadTrace {
                tid: t.tid,
                name: t.name.clone(),
                events: std::mem::replace(&mut events, rest),
                dropped: if first { dropped } else { 0 },
            });
            first = false;
            if in_current >= CHUNK_EVENTS {
                chunks.push(std::mem::replace(
                    &mut current,
                    ProcessTrace {
                        pid,
                        name: name.clone(),
                        labels: labels.clone(),
                        threads: Vec::new(),
                        last: false,
                    },
                ));
                in_current = 0;
            }
        }
    }
    // Threads that exited: forget their (now empty) buffers.
    reg.retain(|t| Arc::strong_count(t) > 1);
    drop(reg);
    current.last = true;
    chunks.push(current);
    chunks
}

/// Shortens `s` to at most [`MAX_STRING`] bytes (on a character boundary).
fn clip(s: &mut Cow<'static, str>) {
    if s.len() > MAX_STRING {
        *s = Cow::Owned(short(s, MAX_STRING - 3));
    }
}

/// `s` shortened to at most `max` bytes (on a character boundary) plus
/// `...`, for arguments such as URLs (`data:` URLs can be megabytes long).
pub fn short(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Handles a [`Control`] message in a child process: returns the chunks to
/// send back (none for [`Control::Start`]).
pub fn handle_control(control: Control) -> Vec<ProcessTrace> {
    match control {
        Control::Start => {
            start();
            Vec::new()
        }
        Control::Collect { stop: s } => {
            if s {
                stop();
            }
            collect()
        }
    }
}

// ---------------------------------------------------------------------
// Sessions (browser side)

type RemoteFn = Box<dyn Fn(Control) -> bool + Send + Sync>;

fn remotes() -> &'static Mutex<Vec<(u64, RemoteFn)>> {
    static REMOTES: Mutex<Vec<(u64, RemoteFn)>> = Mutex::new(Vec::new());
    &REMOTES
}

fn sink() -> &'static Mutex<Option<mpsc::Sender<ProcessTrace>>> {
    static SINK: Mutex<Option<mpsc::Sender<ProcessTrace>>> = Mutex::new(None);
    &SINK
}

/// A child process registered with [`register_remote`]; unregistered when
/// dropped.
#[derive(Debug)]
pub struct RemoteControl(u64);

impl Drop for RemoteControl {
    fn drop(&mut self) {
        remotes()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _)| *id != self.0);
    }
}

/// Registers a child process: `send` passes a [`Control`] message to it
/// (returning `false` if it is gone). A child registered while a session
/// runs is started at once. Its answers go to [`deliver`].
pub fn register_remote(send: impl Fn(Control) -> bool + Send + Sync + 'static) -> RemoteControl {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    if enabled() {
        send(Control::Start);
    }
    remotes()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((id, Box::new(send)));
    RemoteControl(id)
}

/// Passes a chunk received from a child process to the session collecting
/// it (dropped when none is). The caller checks it ([`ProcessTrace::check`])
/// and sets its `pid`.
pub fn deliver(chunk: ProcessTrace) {
    if let Some(tx) = sink()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        let _ = tx.send(chunk);
    }
}

/// [`deliver`] for a chunk received from child process `pid` (`None`:
/// keep the claimed id): one that fails [`ProcessTrace::check`] is replaced
/// by an empty one, so the session still learns that the process answered.
pub fn deliver_from(mut chunk: ProcessTrace, pid: Option<u32>) {
    if let Err(e) = chunk.check() {
        eprintln!("rustomium: dropped a trace chunk from process {pid:?}: {e}");
        chunk = ProcessTrace {
            pid: chunk.pid,
            name: String::new(),
            labels: Vec::new(),
            threads: Vec::new(),
            last: chunk.last,
        };
    }
    if let Some(pid) = pid {
        chunk.pid = pid;
    }
    deliver(chunk);
}

/// Starts a session: this process and every registered child process
/// record from now on.
pub fn begin() {
    start();
    for (_, send) in remotes()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        send(Control::Start);
    }
}

/// Ends the session: stops recording everywhere and returns what every
/// process recorded, waiting at most `timeout` for the child processes.
pub fn end(timeout: Duration) -> Vec<ProcessTrace> {
    stop();
    let (tx, rx) = mpsc::channel();
    *sink().lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    let mut expected = 0usize;
    for (_, send) in remotes()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        if send(Control::Collect { stop: true }) {
            expected += 1;
        }
    }
    let mut out = collect();
    let deadline = Instant::now() + timeout;
    while expected > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => {
                if chunk.last {
                    expected -= 1;
                }
                out.push(chunk);
            }
            Err(_) => break,
        }
    }
    *sink().lock().unwrap_or_else(PoisonError::into_inner) = None;
    out
}

// ---------------------------------------------------------------------
// Output

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_number(out: &mut String, v: f64) {
    if v.is_finite() {
        let _ = write!(out, "{v}");
    } else {
        out.push('0');
    }
}

fn json_args(out: &mut String, args: &Args) {
    out.push('{');
    for (i, (k, v)) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(out, k);
        out.push(':');
        match v {
            Arg::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Arg::Float(f) => json_number(out, *f),
            Arg::Str(s) => json_string(out, s),
        }
    }
    out.push('}');
}

fn micros(out: &mut String, ns: i64) {
    let _ = write!(out, "{}.{:03}", ns.div_euclid(1000), ns.rem_euclid(1000));
}

/// Writes `traces` in the Chrome Trace Event JSON format (times relative
/// to the earliest event; `metadata` goes into the top-level `metadata`
/// object).
pub fn to_chrome_json(traces: &[ProcessTrace], metadata: &[(&str, String)]) -> String {
    let origin = traces
        .iter()
        .flat_map(|p| p.threads.iter())
        .flat_map(|t| t.events.iter().map(|e| e.ts))
        .min()
        .unwrap_or(0);
    let mut out = String::with_capacity(
        64 * traces
            .iter()
            .flat_map(|p| &p.threads)
            .map(|t| t.events.len() + 1)
            .sum::<usize>(),
    );
    out.push_str("{\"traceEvents\":[\n");
    let mut first = true;
    let mut sep = |out: &mut String| {
        if !first {
            out.push_str(",\n");
        }
        first = false;
    };
    // Process and thread names, once per id.
    let mut named_pids = std::collections::HashSet::new();
    let mut named_tids = std::collections::HashSet::new();
    for p in traces {
        if named_pids.insert(p.pid) {
            sep(&mut out);
            let _ = write!(
                out,
                "{{\"ph\":\"M\",\"name\":\"process_name\",\"pid\":{},\"tid\":0,\"args\":{{\"name\":",
                p.pid
            );
            json_string(
                &mut out,
                if p.name.is_empty() {
                    "Process"
                } else {
                    &p.name
                },
            );
            out.push_str("}}");
            let sort = match p.name.as_str() {
                "Browser" => 0,
                "Renderer" => 1,
                "Media" => 2,
                "Network" => 3,
                _ => 4,
            };
            sep(&mut out);
            let _ = write!(
                out,
                "{{\"ph\":\"M\",\"name\":\"process_sort_index\",\"pid\":{},\"tid\":0,\"args\":{{\"sort_index\":{sort}}}}}",
                p.pid
            );
        }
        if !p.labels.is_empty() {
            sep(&mut out);
            let _ = write!(
                out,
                "{{\"ph\":\"M\",\"name\":\"process_labels\",\"pid\":{},\"tid\":0,\"args\":{{\"labels\":",
                p.pid
            );
            json_string(&mut out, &p.labels.join(", "));
            out.push_str("}}");
        }
        for t in &p.threads {
            if named_tids.insert((p.pid, t.tid)) {
                sep(&mut out);
                let _ = write!(
                    out,
                    "{{\"ph\":\"M\",\"name\":\"thread_name\",\"pid\":{},\"tid\":{},\"args\":{{\"name\":",
                    p.pid, t.tid
                );
                json_string(&mut out, &t.name);
                out.push_str("}}");
            }
            if t.dropped > 0 {
                sep(&mut out);
                let _ = write!(
                    out,
                    "{{\"ph\":\"i\",\"s\":\"t\",\"name\":\"trace buffer full: older events dropped\",\"cat\":\"browser\",\"pid\":{},\"tid\":{},\"ts\":",
                    p.pid, t.tid
                );
                micros(&mut out, t.events.first().map_or(0, |e| e.ts - origin));
                let _ = write!(out, ",\"args\":{{\"dropped\":{}}}}}", t.dropped);
            }
            for e in &t.events {
                sep(&mut out);
                let ph = match e.phase {
                    Phase::Complete => "X",
                    Phase::Instant => "i",
                    Phase::Counter => "C",
                    Phase::AsyncBegin => "b",
                    Phase::AsyncEnd => "e",
                };
                out.push_str("{\"name\":");
                json_string(&mut out, &e.name);
                let _ = write!(
                    out,
                    ",\"cat\":\"{}\",\"ph\":\"{ph}\",\"pid\":{},\"tid\":{},\"ts\":",
                    e.cat.name(),
                    p.pid,
                    t.tid
                );
                micros(&mut out, e.ts - origin);
                match e.phase {
                    Phase::Complete => {
                        out.push_str(",\"dur\":");
                        micros(&mut out, e.dur);
                    }
                    Phase::Instant => out.push_str(",\"s\":\"t\""),
                    Phase::AsyncBegin | Phase::AsyncEnd => {
                        let _ = write!(out, ",\"id\":\"0x{:x}\"", e.id);
                    }
                    Phase::Counter => {}
                }
                if !e.args.is_empty() {
                    out.push_str(",\"args\":");
                    json_args(&mut out, &e.args);
                }
                out.push('}');
            }
        }
    }
    out.push_str("\n],\"displayTimeUnit\":\"ms\",\"metadata\":{");
    let _ = write!(out, "\"trace-origin-unix-ns\":{origin}");
    for (k, v) in metadata {
        out.push(',');
        json_string(&mut out, k);
        out.push(':');
        json_string(&mut out, v);
    }
    out.push_str("}}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests share the process-wide switch: one test drives it.
    #[test]
    fn records_collects_and_writes_chrome_json() {
        assert!(!enabled());
        {
            let mut s = span(Category::Style, "off");
            assert!(!s.is_recording());
            s.arg("x", 1u64);
        }
        start();
        set_process_name("Renderer");
        set_process_labels(vec!["https://example.com/".into()]);
        {
            let mut s = span(Category::Style, "Restyle");
            s.arg("elements", 12usize).arg("incremental", true);
        }
        assert_eq!(forcing(), None);
        {
            let _outer = forced_by(|| "offsetWidth".into());
            {
                let _inner = forced_by(|| "getComputedStyle".into());
                assert_eq!(forcing().as_deref(), Some("getComputedStyle"));
            }
            assert_eq!(forcing().as_deref(), Some("offsetWidth"));
        }
        assert_eq!(forcing(), None);
        instant(Category::Input, "click", trace_args![("x", 3.5f64)]);
        async_begin(
            Category::Net,
            "Request",
            7,
            trace_args![("url", "https://a/\"q\"")],
        );
        async_end(Category::Net, "Request", 7, Vec::new());
        counter(Category::Gc, "heap", 42.0);
        std::thread::Builder::new()
            .name("worker".into())
            .spawn(|| {
                let _s = span_with(Category::Js, || "Task: timer".to_owned());
            })
            .expect("spawn")
            .join()
            .expect("join");
        stop();
        {
            let _s = span(Category::Paint, "after stop");
            let _f = forced_by(|| unreachable!("not built while tracing is off"));
            assert_eq!(forcing(), None);
        }
        let chunks = collect();
        assert_eq!(chunks.len(), 1);
        let p = &chunks[0];
        assert!(p.last);
        assert_eq!(p.name, "Renderer");
        let names: Vec<&str> = p
            .threads
            .iter()
            .flat_map(|t| t.events.iter().map(|e| &*e.name))
            .collect();
        assert_eq!(
            names,
            [
                "Restyle",
                "click",
                "Request",
                "Request",
                "heap",
                "Task: timer"
            ]
        );
        assert!(p.threads.iter().any(|t| t.name == "worker"));
        p.check().expect("valid");
        let json = to_chrome_json(&chunks, &[("product", "rustOmium".into())]);
        assert!(
            json.contains("\"name\":\"Restyle\",\"cat\":\"style\",\"ph\":\"X\""),
            "{json}"
        );
        assert!(
            json.contains("\"args\":{\"elements\":12,\"incremental\":1}"),
            "{json}"
        );
        assert!(json.contains("\"process_labels\""), "{json}");
        assert!(json.contains("\"url\":\"https://a/\\\"q\\\"\""), "{json}");
        assert!(json.contains("\"ph\":\"b\""), "{json}");
        assert!(json.contains("\"thread_name\""), "{json}");
        assert!(json.contains("\"product\":\"rustOmium\""), "{json}");
        // A second collection is empty; the exited thread is forgotten.
        let again = collect();
        assert!(again[0].threads.iter().all(|t| t.events.is_empty()));
        assert!(again[0].threads.iter().all(|t| t.name != "worker"));
    }

    /// Prints the cost of a span while tracing is off and on
    /// (`cargo test -p rustomium-base --release -- --ignored --nocapture cost`).
    #[test]
    #[ignore = "measurement"]
    fn cost_of_a_span() {
        const N: u32 = 2_000_000;
        let time = |label: &str| {
            let t = Instant::now();
            for i in 0..N {
                let mut s = span(Category::Style, "x");
                s.arg("i", i);
            }
            println!(
                "{label}: {:.1} ns per span",
                t.elapsed().as_nanos() as f64 / f64::from(N)
            );
        };
        time("off");
        start();
        time("on");
        stop();
        let _ = collect();
    }

    #[test]
    fn long_strings_are_shortened() {
        assert_eq!(short("abcdef", 3), "abc...");
        assert_eq!(short("abc", 3), "abc");
        assert_eq!(short("\u{e9}\u{e9}", 3), "\u{e9}...");
        let mut c: Cow<'static, str> = Cow::Owned("x".repeat(MAX_STRING + 10));
        clip(&mut c);
        assert!(c.len() <= MAX_STRING);
    }

    #[test]
    fn check_rejects_oversized_chunks() {
        let events: Vec<Event> = Vec::new();
        let p = ProcessTrace {
            pid: 1,
            name: "x".repeat(MAX_STRING + 1),
            labels: Vec::new(),
            threads: vec![ThreadTrace {
                tid: 1,
                name: String::new(),
                events,
                dropped: 0,
            }],
            last: true,
        };
        assert!(p.check().is_err());
    }
}
