//! Reports of engine work (garbage collections, compilations) to an
//! embedder's performance trace (see [`set_trace_hook`]). Without a hook,
//! or while its `enabled` returns `false`, a report costs one atomic load
//! and a call.

use std::sync::OnceLock;
use std::time::Instant;

/// What the engine did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineWork {
    /// A minor (young-generation) collection.
    MinorGc,
    /// A full collection.
    FullGc,
    /// Parsing and compiling a classic script to bytecode.
    CompileScript,
    /// Compiling a lazily compiled function's body on its first call.
    CompileFunction,
    /// Compiling a hot function with the baseline JIT.
    JitCompile,
}

/// An embedder's trace hook.
#[derive(Debug, Clone, Copy)]
pub struct TraceHook {
    /// Whether reports are wanted now.
    pub enabled: fn() -> bool,
    /// Records `work` from `start` to `end`; `detail` names what was
    /// compiled (a script's URL, a function's name) and `size` is bytes
    /// of source or instructions.
    pub record: fn(work: EngineWork, start: Instant, end: Instant, detail: &str, size: usize),
}

static HOOK: OnceLock<TraceHook> = OnceLock::new();

/// Installs the process-wide trace hook (the first call wins).
pub fn set_trace_hook(hook: TraceHook) {
    let _ = HOOK.set(hook);
}

/// The hook, if installed and enabled.
#[inline]
pub(crate) fn active() -> Option<&'static TraceHook> {
    HOOK.get().filter(|h| (h.enabled)())
}

impl crate::Vm {
    /// Whether promise jobs or other microtasks are queued.
    pub fn has_pending_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// The name of function `f` and the URL of the script that defined it
    /// (empty for built-ins), for traces.
    pub fn function_origin(&self, f: &crate::Value) -> Option<(String, std::rc::Rc<str>)> {
        let crate::Value::Object(o) = f else {
            return None;
        };
        match &self.obj_for_kind(*o).kind {
            crate::object::ObjectKind::Function(fd) => {
                let name = self.function_debug_name(*o, &fd.code).to_rust_string();
                let path = fd.script_or_module.map_or_else(
                    || std::rc::Rc::from(""),
                    |sm| self.script_or_module_path(sm),
                );
                Some((name, path))
            }
            _ => None,
        }
    }
}
