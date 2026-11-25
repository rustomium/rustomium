//! Stack traces for `Error.prototype.stack` (V8-style text).
//!
//! A trace is captured cheaply when an error object is created (the code
//! block, instruction offset and function name of up to
//! `Error.stackTraceLimit` interpreter frames) and turned into text only
//! when it is first read:
//!
//! ```text
//! TypeError: x is not a function
//!     at inner (https://example.com/app.js:3:5)
//!     at new Widget (https://example.com/app.js:10:3)
//!     at https://example.com/app.js:20:1
//! ```

use std::fmt::Write as _;
use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, CodeKind};

use crate::object::ObjectKind;
use crate::value::{JsStr, ObjRef, PropertyKey, Value};
use crate::vm::Vm;

/// Default `Error.stackTraceLimit`.
pub const DEFAULT_STACK_TRACE_LIMIT: usize = 10;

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
    pub frames: Vec<StackFrameInfo>,
    /// Text set by `Error.captureStackTrace` or after the first read.
    pub formatted: Option<JsStr>,
}

impl ErrorStack {
    /// The frame lines (`"    at …"`, one per frame, each preceded by a
    /// newline).
    pub fn frames_text(&self) -> String {
        let mut out = String::new();
        for (i, f) in self.frames.iter().enumerate() {
            out.push_str("\n    at ");
            write_frame(&mut out, f, self.frames.get(i + 1));
        }
        out
    }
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
        let mut start = self.frames.len();
        if let Some(f) = skip_until {
            match self.frames.iter().rposition(|fr| fr.func == Some(f)) {
                Some(i) => start = i,
                None => start = 0,
            }
        }
        let mut frames = Vec::new();
        for fr in self.frames[..start].iter().rev() {
            if frames.len() >= limit {
                break;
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
                code: fr.code.clone(),
                name,
                construct: fr.construct,
                path,
            });
        }
        Some(Box::new(ErrorStack {
            frames,
            formatted: None,
        }))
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
        let lookup = |key: &'static str| -> Option<String> {
            let k = PropertyKey::from_static(key);
            let mut cur = Some(o);
            let mut guard = 0;
            while let Some(c) = cur {
                guard += 1;
                if guard > 1000 || matches!(self.obj(c).kind, ObjectKind::Proxy(_)) {
                    return None;
                }
                if let Some(d) = self.ordinary_get_own(c, &k) {
                    return match d.value {
                        Some(Value::String(s)) => Some(s.to_rust_string()),
                        Some(Value::Undefined) => None,
                        Some(Value::Number(n)) => Some(oxide_js_bytecode::number_to_string(n)),
                        _ => None,
                    };
                }
                cur = self.obj(c).proto;
            }
            None
        };
        let name = lookup("name").unwrap_or_else(|| "Error".to_owned());
        let msg = lookup("message").unwrap_or_default();
        match (name.is_empty(), msg.is_empty()) {
            (true, _) => msg,
            (_, true) => name,
            _ => format!("{name}: {msg}"),
        }
    }

    /// The stack text of error object `o` (formats and caches it on first
    /// use). `None` if `o` has no `[[ErrorData]]`.
    pub fn error_stack_string(&mut self, o: ObjRef) -> Option<JsStr> {
        let header = match &self.obj(o).kind {
            ObjectKind::Error(Some(st)) if st.formatted.is_some() => return st.formatted.clone(),
            ObjectKind::Error(_) => self.error_header(o),
            _ => return None,
        };
        let ObjectKind::Error(st) = &mut self.obj_mut(o).kind else {
            return None;
        };
        let text = match st {
            Some(st) => {
                let s = JsStr::from(format!("{header}{}", st.frames_text()));
                st.formatted = Some(s.clone());
                s
            }
            None => JsStr::from(header),
        };
        Some(text)
    }

    /// The frames captured for error object `o`.
    pub fn error_stack_frames(&self, o: ObjRef) -> Option<&ErrorStack> {
        match &self.obj(o).kind {
            ObjectKind::Error(Some(st)) => Some(st),
            _ => None,
        }
    }

    /// The frame lines (`"\n    at …"` each) of the trace of a thrown value
    /// (see [`Vm::thrown_value_stack`]).
    pub fn thrown_value_frames(&self, v: &Value) -> String {
        if let Value::Object(o) = v
            && let ObjectKind::Error(st) = &self.obj(*o).kind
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
        if let Value::Object(o) = v
            && matches!(self.obj(*o).kind, ObjectKind::Error(_))
        {
            // An own `stack` data property (set by user code) wins.
            if let Some(Value::String(s)) = self
                .ordinary_get_own(*o, &PropertyKey::from_static("stack"))
                .and_then(|d| d.value)
            {
                return Some(s.to_rust_string());
            }
            return self.error_stack_string(*o).map(|s| s.to_rust_string());
        }
        if let Value::Object(o) = v
            && let Some(Value::String(s)) = self
                .ordinary_get_own(*o, &PropertyKey::from_static("stack"))
                .and_then(|d| d.value)
        {
            return Some(s.to_rust_string());
        }
        let st = self.last_throw_stack.as_ref()?;
        Some(st.frames_text().trim_start_matches('\n').to_owned())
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
            Value::Object(o) if matches!(self.obj(*o).kind, ObjectKind::Error(_)) => {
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
        let start = self.frames.len().saturating_sub(PROFILE_DEPTH);
        let mut key = String::new();
        for fr in &self.frames[start..] {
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
