//! Stack traces for `Error.prototype.stack` (V8-style text).
//!
//! A trace is captured cheaply when an error object is created (the code
//! block, instruction offset and function name of up to
//! `Error.stackTraceLimit` interpreter frames) and turned into text only
//! when it is first read. `Error.captureStackTrace` stores a lazy string
//! ([`JsStr::lazy`]) whose text is produced the first time it is used, so
//! libraries that create many errors (assertion libraries, parsers that
//! backtrack with exceptions) never format traces nobody reads:
//!
//! ```text
//! TypeError: x is not a function
//!     at inner (https://example.com/app.js:3:5)
//!     at new Widget (https://example.com/app.js:10:3)
//!     at https://example.com/app.js:20:1
//! ```

use std::cell::Cell;
use std::fmt::Write as _;
use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, CodeKind};

use crate::object::ObjectKind;
use crate::value::{JsStr, ObjRef, PropertyKey, Value};
use crate::vm::Vm;
use crate::{Halt, RealmId, Throw};

/// Default `Error.stackTraceLimit`.
pub const DEFAULT_STACK_TRACE_LIMIT: usize = 10;

thread_local! {
    static FRAMES_FORMATTED: Cell<u64> = const { Cell::new(0) };
}

/// How many traces this thread has turned into text so far (tests check
/// that creating and throwing errors formats nothing).
pub fn frames_formatted() -> u64 {
    FRAMES_FORMATTED.with(Cell::get)
}

/// One captured frame.
#[derive(Debug, Clone)]
pub struct StackFrameInfo {
    /// The frame's code.
    pub code: Rc<CodeBlock>,
    /// Byte offset in `code.source` of the active instruction.
    pub offset: u32,
    /// Function name (empty for anonymous functions and top-level code).
    pub name: JsStr,
    /// Called as a constructor.
    pub construct: bool,
    /// Script URL / module path.
    pub path: Option<Rc<str>>,
}

impl StackFrameInfo {
    /// `(line, column)`, both 1-based.
    pub fn line_col(&self) -> (u32, u32) {
        self.code.line_col(self.offset)
    }
}

/// A captured stack trace (the `[[ErrorData]]` of an error object).
#[derive(Debug, Clone, Default)]
pub struct ErrorStack {
    /// Frames, innermost first.
    pub frames: Rc<[StackFrameInfo]>,
    /// Text set by `Error.captureStackTrace` or after the first read.
    pub formatted: Option<JsStr>,
}

impl ErrorStack {
    /// The frame lines (`"    at …"`, one per frame, each preceded by a
    /// newline).
    pub fn frames_text(&self) -> String {
        frames_text(&self.frames)
    }
}

fn frames_text(frames: &[StackFrameInfo]) -> String {
    FRAMES_FORMATTED.with(|c| c.set(c.get() + 1));
    let mut out = String::new();
    for (i, f) in frames.iter().enumerate() {
        out.push_str("\n    at ");
        write_frame(&mut out, f, frames.get(i + 1));
    }
    out
}

/// The text of a trace: `header` followed by the frame lines, produced
/// on first use.
struct LazyStackText {
    header: JsStr,
    frames: Rc<[StackFrameInfo]>,
}

impl oxide_js_bytecode::string::LazyText for LazyStackText {
    fn produce(&self) -> Vec<u16> {
        let mut out = self.header.units().to_vec();
        out.extend(frames_text(&self.frames).encode_utf16());
        out
    }
}

/// The stack string `header` + frame lines of `frames`, formatted the
/// first time it is used.
pub fn lazy_stack_string(header: JsStr, frames: Rc<[StackFrameInfo]>) -> JsStr {
    JsStr::lazy(Box::new(LazyStackText { header, frames }))
}

fn location(f: &StackFrameInfo, out: &mut String) {
    let (line, col) = f.line_col();
    let path = match (&f.path, f.code.kind) {
        (_, CodeKind::Eval) => "<anonymous>",
        (Some(p), _) if !p.is_empty() => p,
        _ => "<anonymous>",
    };
    let _ = write!(out, "{path}:{line}:{col}");
}

fn write_frame(out: &mut String, f: &StackFrameInfo, caller: Option<&StackFrameInfo>) {
    if f.code.kind == CodeKind::Eval {
        out.push_str("eval (eval at ");
        match caller {
            Some(c) => {
                let name = c.name.to_rust_string();
                if name.is_empty() {
                    location(c, out);
                } else {
                    let _ = write!(out, "{name} (");
                    location(c, out);
                    out.push(')');
                }
            }
            None => out.push_str("<anonymous>"),
        }
        out.push_str(", ");
        location(f, out);
        out.push(')');
        return;
    }
    let name = f.name.to_rust_string();
    let is_top = matches!(f.code.kind, CodeKind::Script | CodeKind::Module);
    if is_top || (name.is_empty() && !f.construct) {
        location(f, out);
        return;
    }
    if f.construct {
        out.push_str("new ");
    }
    if f.code.is_async {
        out.push_str("async ");
    }
    out.push_str(if name.is_empty() {
        "<anonymous>"
    } else {
        &name
    });
    out.push_str(" (");
    location(f, out);
    out.push(')');
}

impl Vm {
    /// `Error.stackTraceLimit` of the current realm (`None` when it is not
    /// a number: no trace is captured).
    pub fn stack_trace_limit(&self) -> Option<usize> {
        let err = self.intrinsics().error;
        let desc = self.ordinary_get_own(err, &PropertyKey::from_static("stackTraceLimit"));
        match desc.and_then(|d| d.value) {
            None => Some(DEFAULT_STACK_TRACE_LIMIT),
            Some(Value::Number(n)) if n.is_nan() || n <= 0.0 => Some(0),
            Some(Value::Number(n)) => Some(if n >= 1000.0 { 1000 } else { n as usize }),
            Some(_) => None,
        }
    }

    /// Captures the current interpreter stack. With `skip_until`, frames up
    /// to and including the innermost activation of that function are
    /// left out (`Error.captureStackTrace(obj, fn)`).
    pub fn capture_stack(&self, skip_until: Option<ObjRef>) -> Option<Box<ErrorStack>> {
        let limit = self.stack_trace_limit()?;
        // Virtual frames of optimized code included (design-jsir.md §14.25).
        let mut walk = self.frames_top_down();
        if let Some(f) = skip_until {
            // Frames up to and including the innermost activation of `f`
            // are left out; all of them if it is not active.
            if !walk.by_ref().any(|fr| fr.func == Some(f)) {
                return Some(Box::new(ErrorStack {
                    frames: Vec::new().into(),
                    formatted: None,
                }));
            }
        }
        let mut frames = Vec::new();
        for fr in walk {
            if frames.len() >= limit {
                break;
            }
            if let Some(sm) = fr.script_or_module
                && self.is_builtin_script(sm)
            {
                continue;
            }
            // `pc` is the next instruction; the active one precedes it.
            let pc = fr.pc.saturating_sub(1);
            let name = match fr.func {
                Some(func) => self.function_debug_name(func, &fr.code),
                None => JsStr::empty(),
            };
            let path = fr.script_or_module.map(|sm| self.script_or_module_path(sm));
            frames.push(StackFrameInfo {
                offset: fr.code.position_at(pc),
                code: fr.code,
                name,
                construct: fr.construct,
                path,
            });
        }
        Some(Box::new(ErrorStack {
            frames: frames.into(),
            formatted: None,
        }))
    }

    /// The realm of the innermost frame of script code that is not a built-in
    /// script (see [`Vm::script_location`]), if any.
    pub fn script_realm(&self) -> Option<RealmId> {
        let frame = self.frames_top_down().find(|fr| {
            !fr.script_or_module
                .is_some_and(|sm| self.is_builtin_script(sm))
        })?;
        match (frame.at, frame.func) {
            (crate::jit::WalkAt::Frame(i), _) => Some(self.frames[i].realm),
            // (Inlined code is of functions of script.)
            (_, Some(f)) => match &self.obj_for_kind(f).kind {
                ObjectKind::Function(fd) => Some(fd.realm),
                _ => None,
            },
            _ => None,
        }
    }

    /// The path of the script or module whose code is running, not counting
    /// built-in scripts (see [`Vm::script_location`]), if any.
    pub fn running_script_path(&self) -> Option<Rc<str>> {
        self.frames_top_down()
            .filter_map(|fr| fr.script_or_module)
            .find(|&sm| !self.is_builtin_script(sm))
            .map(|sm| self.script_or_module_path(sm))
    }

    /// Whether a built-in script (see [`Vm::script_location`]) called the
    /// native function that is running, or no script at all did.
    pub fn called_by_builtin(&self) -> bool {
        self.frames_top_down().next().is_none_or(|fr| {
            fr.script_or_module
                .is_some_and(|sm| self.is_builtin_script(sm))
        })
    }

    /// `path:line:col` of the innermost frame of script code that is not a
    /// built-in script (see [`Vm::builtin_script_prefix`]), if any.
    pub fn script_location(&self) -> Option<String> {
        for fr in self.frames_top_down() {
            if fr
                .script_or_module
                .is_some_and(|sm| self.is_builtin_script(sm))
            {
                continue;
            }
            let pc = fr.pc.saturating_sub(1);
            let (mut line, mut col) = fr.code.line_col(fr.code.position_at(pc));
            let path = match (fr.script_or_module, fr.code.kind) {
                (_, CodeKind::Eval) | (None, _) => Rc::from("<anonymous>"),
                (Some(sm), _) => {
                    let start = (sm & 0x8000_0000 != 0)
                        .then(|| self.scripts.get((sm & 0x7fff_ffff) as usize))
                        .flatten()
                        .map_or((1, 1), |s| s.start);
                    if line == 1 {
                        col += start.1 - 1;
                    }
                    line += start.0 - 1;
                    self.script_or_module_path(sm)
                }
            };
            let path = if path.is_empty() {
                "<anonymous>"
            } else {
                &path
            };
            return Some(format!("{path}:{line}:{col}"));
        }
        None
    }

    /// A halt of running script ([`Halt::StepLimit`], [`Halt::Interrupted`]),
    /// noting where it stopped ([`Vm::halt_location`]). Cold.
    #[cold]
    pub(crate) fn halt(&mut self, halt: Halt) -> Throw {
        self.halt_location = self.script_location();
        Throw::Halt(halt)
    }

    pub(crate) fn function_debug_name(&self, func: ObjRef, code: &CodeBlock) -> JsStr {
        if let Some(Value::String(s)) = self
            .ordinary_get_own(func, &PropertyKey::from_static("name"))
            .and_then(|d| d.value)
            && !s.is_empty()
        {
            return s;
        }
        code.name.clone()
    }

    /// Whether script or module `sm` implements built-ins (see
    /// [`Vm::builtin_script_prefix`]).
    pub(crate) fn is_builtin_script(&self, sm: u32) -> bool {
        self.builtin_script_prefix
            .as_ref()
            .is_some_and(|p| self.script_or_module_path(sm).starts_with(&**p))
    }

    /// Whether function `f` is defined by a script that implements built-ins
    /// (see [`Vm::builtin_script_prefix`]).
    pub fn is_builtin_function(&self, f: ObjRef) -> bool {
        if self.builtin_script_prefix.is_none() {
            return false;
        }
        match &self.obj_for_kind(f).kind {
            ObjectKind::Function(fd) => fd
                .script_or_module
                .is_some_and(|sm| self.is_builtin_script(sm)),
            _ => false,
        }
    }

    pub(crate) fn script_or_module_path(&self, sm: u32) -> Rc<str> {
        if sm & 0x8000_0000 != 0 {
            self.scripts
                .get((sm & 0x7fff_ffff) as usize)
                .map_or_else(|| Rc::from(""), |s| s.path.clone())
        } else {
            self.modules
                .get(sm as usize)
                .map_or_else(|| Rc::from(""), |m| Rc::from(m.path.as_str()))
        }
    }

    /// `name: message` of an error object without running user code (data
    /// properties found on the prototype chain only), as
    /// `Error.prototype.toString` would usually produce it.
    pub fn error_header(&self, o: ObjRef) -> String {
        self.error_header_str(o).to_rust_string()
    }

    /// [`Vm::error_header`] as a JS string (no UTF-8 round trip: cheap
    /// enough to take whenever a trace is captured).
    pub fn error_header_str(&self, o: ObjRef) -> JsStr {
        let lookup = |key: &'static str| -> Option<JsStr> {
            let k = PropertyKey::from_static(key);
            let mut cur = Some(o);
            let mut guard = 0;
            while let Some(c) = cur {
                guard += 1;
                if guard > 1000 || matches!(self.obj_for_kind(c).kind, ObjectKind::Proxy(_)) {
                    return None;
                }
                if let Some(d) = self.ordinary_get_own(c, &k) {
                    return match d.value {
                        Some(Value::String(s)) => Some(s),
                        Some(Value::Undefined) => None,
                        Some(Value::Number(n)) => {
                            Some(JsStr::from(oxide_js_bytecode::number_to_string(n)))
                        }
                        _ => None,
                    };
                }
                cur = self.obj(c).proto;
            }
            None
        };
        let name = lookup("name").unwrap_or_else(|| JsStr::from("Error"));
        let msg = lookup("message").unwrap_or_else(JsStr::empty);
        match (name.is_empty(), msg.is_empty()) {
            (true, _) => msg,
            (_, true) => name,
            _ => name.concat(&JsStr::from(": ")).concat(&msg),
        }
    }

    /// The stack text of error object `o` (formats and caches it on first
    /// use). `None` if `o` has no `[[ErrorData]]`.
    pub fn error_stack_string(&mut self, o: ObjRef) -> Option<JsStr> {
        let header = match &self.obj_for_kind(o).kind {
            ObjectKind::Error(Some(st)) if st.formatted.is_some() => return st.formatted.clone(),
            ObjectKind::Error(_) => self.error_header_str(o),
            _ => return None,
        };
        let ObjectKind::Error(st) = &mut self.obj_mut(o).kind else {
            return None;
        };
        let text = match st {
            Some(st) => {
                let s = header.concat(&JsStr::from(st.frames_text()));
                st.formatted = Some(s.clone());
                s
            }
            None => header,
        };
        Some(text)
    }

    /// The frames captured for error object `o`.
    pub fn error_stack_frames(&self, o: ObjRef) -> Option<&ErrorStack> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Error(Some(st)) => Some(st),
            _ => None,
        }
    }

    /// The frame lines (`"\n    at …"` each) of the trace of a thrown value
    /// (see [`Vm::thrown_value_stack`]).
    pub fn thrown_value_frames(&self, v: &Value) -> String {
        if let Value::Object(o) = v
            && let ObjectKind::Error(st) = &self.obj_for_kind(*o).kind
        {
            return st.as_ref().map(|s| s.frames_text()).unwrap_or_default();
        }
        self.last_throw_stack
            .as_ref()
            .map(|s| s.frames_text())
            .unwrap_or_default()
    }

    /// Stack text for a thrown value: the `stack` of an error object, or
    /// the trace captured where a non-error value was last thrown.
    pub fn thrown_value_stack(&mut self, v: &Value) -> Option<String> {
        if let Value::Object(o) = v {
            // A string assigned to `stack` (or captured for an ordinary
            // object by `Error.captureStackTrace`) wins.
            if let Some(Value::String(s)) = self.stack_value(*o) {
                return Some(s.to_rust_string());
            }
            if let Some(Value::String(s)) = self
                .ordinary_get_own(*o, &PropertyKey::from_static("stack"))
                .and_then(|d| d.value)
            {
                return Some(s.to_rust_string());
            }
            if matches!(self.obj_for_kind(*o).kind, ObjectKind::Error(_)) {
                return self.error_stack_string(*o).map(|s| s.to_rust_string());
            }
        }
        let st = self.last_throw_stack.as_ref()?;
        Some(st.frames_text().trim_start_matches('\n').to_owned())
    }

    // V8's `stack` property: every error object (and every object given to
    // `Error.captureStackTrace`) has an own accessor `stack`, non-enumerable
    // and configurable, whose getter and setter are shared by all errors of
    // a realm. The getter returns the value kept for its receiver (the
    // trace, formatted on first read, or what was assigned); the setter
    // replaces that value with any value. Receivers that never had a trace
    // read `undefined` and ignore assignments. There is no
    // `Error.prototype.stack`.

    /// Gives `o` the own `stack` accessor, without checks (fresh objects).
    pub fn define_stack_accessor(&mut self, o: ObjRef) {
        let i = self.intrinsics();
        let (get, set) = (i.error_stack_getter, i.error_stack_setter);
        if get == i.object_prototype {
            return; // the error built-ins are not set up yet
        }
        self.define_accessor(
            o,
            PropertyKey::from_static("stack"),
            Some(get),
            Some(set),
            crate::shape::attrs::CONFIGURABLE,
        );
    }

    /// Gives the fresh host object `o` (a `DOMException`) a trace of the
    /// current stack with `header` as its first line, behind the own
    /// `stack` accessor of errors (formatted on first read, as V8 does for
    /// platform exceptions).
    pub fn attach_stack_trace(&mut self, o: ObjRef, header: JsStr) {
        let text = self.capture_stack(None).map_or(Value::Undefined, |st| {
            Value::String(lazy_stack_string(header, st.frames))
        });
        self.define_stack_accessor(o);
        self.set_stack_value(o, Some(text));
    }

    /// The own `stack` accessor descriptor (for `Error.captureStackTrace`,
    /// which defines it with the checks of `[[DefineOwnProperty]]`).
    pub fn stack_accessor_descriptor(&self) -> crate::PropertyDescriptor {
        let i = self.intrinsics();
        crate::PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Object(i.error_stack_getter)),
            set: Some(Value::Object(i.error_stack_setter)),
            enumerable: Some(false),
            configurable: Some(true),
        }
    }

    /// The value kept for `o` outside `[[ErrorData]]` (see
    /// [`Vm::set_stack_value`]).
    pub fn stack_value(&self, o: ObjRef) -> Option<Value> {
        let key = &self.stack_private;
        self.obj(o).privates.iter().find_map(|(k, e)| match e {
            crate::object::PrivateElement::Field(v) if k == key => Some(v.clone()),
            _ => None,
        })
    }

    /// Keeps `v` as the `stack` value of `o` (`None` removes it, so an
    /// error object reads its `[[ErrorData]]` trace again).
    pub fn set_stack_value(&mut self, o: ObjRef, v: Option<Value>) {
        let key = self.stack_private.clone();
        let privates = &mut self.obj_mut(o).privates;
        let pos = privates.iter().position(|(k, _)| *k == key);
        match (pos, v) {
            (Some(i), Some(v)) => {
                privates.as_vec_mut()[i].1 = crate::object::PrivateElement::Field(v);
            }
            (Some(i), None) => {
                privates.as_vec_mut().remove(i);
            }
            (None, Some(v)) => privates.push((key, crate::object::PrivateElement::Field(v))),
            (None, None) => {}
        }
    }

    /// The getter of the `stack` accessor.
    pub fn stack_getter(&mut self, this: &Value) -> Value {
        let Value::Object(o) = *this else {
            return Value::Undefined;
        };
        if let Some(v) = self.stack_value(o) {
            return v;
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Error(Some(_)) => self
                .error_stack_string(o)
                .map_or(Value::Undefined, Value::String),
            // No trace (`Error.stackTraceLimit` was not a number).
            _ => Value::Undefined,
        }
    }

    /// The setter of the `stack` accessor: any value is kept, for
    /// receivers that have a `stack` value.
    pub fn stack_setter(&mut self, this: &Value, v: Value) {
        let Value::Object(o) = *this else {
            return;
        };
        if matches!(self.obj_for_kind(o).kind, ObjectKind::Error(_))
            || self.stack_value(o).is_some()
        {
            self.set_stack_value(o, Some(v));
        }
    }
}

/// An opt-in sampling profiler (see [`Vm::enable_profiler`]): another
/// thread sets the request flag and then the interrupt flag; the next
/// interpreter safepoint records the current stack instead of halting.
#[derive(Debug, Default)]
pub struct Profiler {
    /// Set by the sampling thread before it raises the interrupt.
    pub request: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Sample counts by folded stack (outermost first, `;`-separated).
    pub samples: std::collections::HashMap<String, u64>,
    /// Garbage collections run at safepoints while profiling.
    pub gc_count: u64,
    /// Time spent in those collections.
    pub gc_nanos: u64,
    /// Exceptions thrown while profiling, by description and location.
    pub throws: std::collections::HashMap<String, u64>,
}

/// A script path shortened for profiles: the host and the file name.
fn profile_path(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let file: String = path
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    match path.split_once("://") {
        Some((_, rest)) => {
            let host = rest.split('/').next().unwrap_or("");
            format!("{host}/{file}")
        }
        None => file,
    }
}

/// Frames kept per profiler sample.
const PROFILE_DEPTH: usize = 24;

impl Vm {
    /// Enables the sampling profiler and returns its request flag: setting
    /// the flag and then the interrupt handle takes one sample at the next
    /// safepoint (the interrupt is consumed).
    pub fn enable_profiler(&mut self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let p = self.profiler.get_or_insert_with(Default::default);
        p.request.clone()
    }

    /// Takes the samples collected so far (folded stack, count) and the
    /// safepoint collections (count, nanoseconds).
    pub fn take_profile(&mut self) -> (Vec<(String, u64)>, (u64, u64)) {
        self.profiler
            .as_mut()
            .map(|p| {
                let gc = (
                    std::mem::take(&mut p.gc_count),
                    std::mem::take(&mut p.gc_nanos),
                );
                (std::mem::take(&mut p.samples).into_iter().collect(), gc)
            })
            .unwrap_or_default()
    }

    /// Takes the exceptions counted while profiling (description, count).
    pub fn take_profile_throws(&mut self) -> Vec<(String, u64)> {
        self.profiler
            .as_mut()
            .map(|p| std::mem::take(&mut p.throws).into_iter().collect())
            .unwrap_or_default()
    }

    /// Counts a thrown value for the profiler.
    pub(crate) fn profile_throw(&mut self, v: &Value) {
        let mut key = match v {
            Value::Object(o) if matches!(self.obj_for_kind(*o).kind, ObjectKind::Error(_)) => {
                self.error_header(*o)
            }
            Value::Object(_) => "<object>".to_owned(),
            Value::String(s) => s.to_rust_string(),
            _ => "<primitive>".to_owned(),
        };
        key.truncate(160);
        if let Some(fr) = self.frames.last() {
            let path = fr
                .script_or_module
                .map(|sm| self.script_or_module_path(sm))
                .unwrap_or_else(|| Rc::from(""));
            let short = profile_path(&path);
            let _ = write!(
                key,
                " @{short}+{}",
                fr.code.position_at(fr.pc.saturating_sub(1))
            );
        }
        if let Some(p) = &mut self.profiler
            && (p.throws.len() < 10_000 || p.throws.contains_key(&key))
        {
            *p.throws.entry(key).or_insert(0) += 1;
        }
    }

    /// Consumes a pending profiler sample request; `true` if one was taken
    /// (the interrupt that carried it must then be ignored).
    pub(crate) fn take_profile_sample(&mut self) -> bool {
        use std::sync::atomic::Ordering;
        let Some(p) = &self.profiler else {
            return false;
        };
        if !p.request.swap(false, Ordering::Relaxed) {
            return false;
        }
        let mut walk: Vec<crate::jit::WalkFrame> =
            self.frames_top_down().take(PROFILE_DEPTH).collect();
        walk.reverse();
        let mut key = String::new();
        for fr in &walk {
            if !key.is_empty() {
                key.push(';');
            }
            let pc = fr.pc.saturating_sub(1);
            let name = match fr.func {
                Some(func) => self.function_debug_name(func, &fr.code).to_rust_string(),
                None => String::new(),
            };
            let path = fr
                .script_or_module
                .map(|sm| self.script_or_module_path(sm))
                .unwrap_or_else(|| Rc::from(""));
            let short = profile_path(&path);
            let offset = fr.code.position_at(pc);
            let _ = write!(
                key,
                "{}@{short}+{offset}",
                if name.is_empty() { "?" } else { &name }
            );
        }
        if let Some(p) = &mut self.profiler {
            *p.samples.entry(key).or_insert(0) += 1;
        }
        true
    }
}

/// Longest callee text quoted in a "… is not a function" message.
const MAX_CALLEE_TEXT: usize = 200;

/// The source text of the callee of the call (or `new`) expression that
/// starts at byte `at` of `src`, for V8's messages (`a.b is not a
/// function`, `new X is not a constructor` names `X`). Only a member chain
/// (`a`, `a.b`, `a?.b`, `a[k]`, `this.#p`) followed by the call's
/// arguments is named; `None` for anything else, and when the arguments
/// are followed by more of the chain (`a.b().c()`: which call failed is not
/// known from the start position alone).
pub(crate) fn callee_text(src: &str, at: usize, construct: bool) -> Option<String> {
    let s = src.get(at..)?.as_bytes();
    let mut i = 0;
    if construct {
        s.strip_prefix(b"new")?;
        i = 3;
        let ws = s[i..]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        if ws == 0 {
            return None;
        }
        i += ws;
    }
    let start = i;
    let ident = |i: usize| -> usize {
        let mut j = i;
        if s.get(j) == Some(&b'#') {
            j += 1;
        }
        let first = j;
        while j < s.len()
            && (s[j].is_ascii_alphanumeric() || matches!(s[j], b'_' | b'$') || s[j] >= 0x80)
        {
            j += 1;
        }
        if j == first || s[first].is_ascii_digit() {
            i
        } else {
            j
        }
    };
    let j = ident(i);
    if j == i || s[i] == b'#' {
        return None;
    }
    i = j;
    let end = loop {
        if i - start > MAX_CALLEE_TEXT {
            return None;
        }
        match s.get(i)? {
            b'.' => {
                let j = ident(i + 1);
                if j == i + 1 {
                    return None;
                }
                i = j;
            }
            b'?' if s.get(i + 1) == Some(&b'.') => match s.get(i + 2)? {
                b'(' => break i,
                b'[' => i = skip_balanced(s, i + 2)?,
                _ => {
                    let j = ident(i + 2);
                    if j == i + 2 {
                        return None;
                    }
                    i = j;
                }
            },
            b'[' => i = skip_balanced(s, i)?,
            b'(' => break i,
            // `new X;` constructs without arguments.
            _ if construct => break i,
            _ => return None,
        }
    };
    // The call's arguments must end the chain.
    let open = if s[end] == b'?' { end + 2 } else { end };
    if s.get(open) == Some(&b'(') {
        let close = skip_balanced(s, open)?;
        let next = s[close..].iter().find(|b| !b.is_ascii_whitespace());
        if matches!(next, Some(b'.' | b'[' | b'(' | b'?' | b'`')) {
            return None;
        }
    }
    let text = std::str::from_utf8(&s[start..end]).ok()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// The index after the bracket that closes the one at `s[open]`, skipping
/// nested brackets and string literals (`None` if not found nearby).
fn skip_balanced(s: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    let limit = (open + 4096).min(s.len());
    while i < limit {
        match s[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < limit && s[i] != q {
                    if s[i] == b'\\' || (q == b'`' && s[i] == b'$') {
                        // Escapes and template substitutions: give up on
                        // substitutions, skip escaped characters.
                        if q == b'`' && s.get(i + 1) == Some(&b'{') {
                            return None;
                        }
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'/' => return None, // a comment or a regular expression
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod callee_tests {
    use super::callee_text;

    fn call(src: &str) -> Option<String> {
        callee_text(src, 0, false)
    }

    #[test]
    fn names_member_chains() {
        assert_eq!(
            call("window.turner_getGuid()").as_deref(),
            Some("window.turner_getGuid")
        );
        assert_eq!(
            call("a.getComputedTextLength();return").as_deref(),
            Some("a.getComputedTextLength")
        );
        assert_eq!(call("f(1, [2], {a: ')'})").as_deref(), Some("f"));
        assert_eq!(call("o[\"x]\"].y (z)").as_deref(), None);
        assert_eq!(call("o[\"x]\"].y(z)").as_deref(), Some("o[\"x]\"].y"));
        assert_eq!(call("a?.b(1)").as_deref(), Some("a?.b"));
        assert_eq!(call("a.b?.(1)").as_deref(), Some("a.b"));
        assert_eq!(call("this.#p()").as_deref(), Some("this.#p"));
        assert_eq!(call("$.fn.x()").as_deref(), Some("$.fn.x"));
        assert_eq!(call("a.b(1)\n;c()").as_deref(), Some("a.b"));
        // Which call of a chain failed is not known.
        assert_eq!(call("a.b().c()"), None);
        assert_eq!(call("a.b()()"), None);
        assert_eq!(call("a.b(x)`t`"), None);
        // Not a member chain.
        assert_eq!(call("(0, a.b)()"), None);
        assert_eq!(call("1()"), None);
        assert_eq!(call("a.b`t`"), None);
        assert_eq!(call("f(/)/)"), None);
        assert_eq!(callee_text("x = a.b()", 4, false).as_deref(), Some("a.b"));
    }

    #[test]
    fn names_constructors() {
        assert_eq!(
            callee_text("new Foo.Bar(1)", 0, true).as_deref(),
            Some("Foo.Bar")
        );
        assert_eq!(callee_text("new X;", 0, true).as_deref(), Some("X"));
        assert_eq!(callee_text("newX()", 0, true), None);
        assert_eq!(callee_text("new (a.b)()", 0, true), None);
    }
}
