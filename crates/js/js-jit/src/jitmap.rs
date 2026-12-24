//! `OXJS_JIT_MAP=<prefix>`: a map of the installed machine code, for
//! attributing a sampling profiler's addresses in compiled code to a tier
//! and a function (`docs/design-jsir.md` §10.1, measurement M1).
//!
//! Each process appends to `<prefix>.<pid>.map`, one tab-separated line per
//! event, written as it happens (renderer processes may exit without
//! dropping their VMs):
//!
//! ```text
//! func   <jit> <index> <insns> <name>          a code block got a baseline function index
//! code   <jit> <index> <tier> <start> <bytes>  machine code installed (tier: base or opt; start in hex)
//! noopt  <jit> <index> <reason>                the optimizing tier will not compile it (size, regs,
//!                                              generator, async, eval, window, tier-off)
//! useless <jit> <index>                        `Plan::useful` refused the plan (never retried)
//! optfail <jit> <index>                        the analysis or compilation of the optimized code failed
//! queued <jit> <index>                         optimized compilation submitted to the background
//! deopt  <jit> <index> <reason> <invalidations> <disabled>
//! free   <jit>                                 the JIT was dropped (its code memory released)
//! drop   <jit> <index> <tier> <start> <bytes>  replaced optimized code freed (the range may be reused)
//! stub   <jit> <name> <start> <bytes>          a shared stub installed (codegen::stubs)
//! ```
//!
//! `OXJS_JIT_MAP=stderr` writes the same lines to standard error instead,
//! each prefixed with `oxjs-jit-map <pid>` and a tab: a sandboxed renderer
//! cannot create files, but its standard error is the browser's, and
//! whoever keeps that can split it into the per-process files.
//!
//! Off by default; when off, every hook is one test of a lazily initialized
//! static.

use std::io::Write as _;

/// Where the map goes.
enum Target {
    /// `<prefix>.<pid>.map`.
    File(std::sync::Mutex<std::fs::File>),
    /// Standard error (`OXJS_JIT_MAP=stderr`).
    Stderr,
}

/// The map's target, if `OXJS_JIT_MAP` is set (the file is opened on first
/// use).
fn target() -> Option<&'static Target> {
    static TARGET: std::sync::OnceLock<Option<Target>> = std::sync::OnceLock::new();
    TARGET
        .get_or_init(|| {
            let prefix = std::env::var_os("OXJS_JIT_MAP")?;
            if prefix.is_empty() || prefix == "0" {
                return None;
            }
            if prefix == "stderr" {
                return Some(Target::Stderr);
            }
            let mut path = prefix;
            path.push(format!(".{}.map", std::process::id()));
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
                .map(|f| Target::File(std::sync::Mutex::new(f)))
        })
        .as_ref()
}

/// Whether the map is being written.
pub(crate) fn enabled() -> bool {
    target().is_some()
}

/// Appends one line (fields joined by tabs) if the map is on.
pub(crate) fn line(fields: std::fmt::Arguments<'_>) {
    match target() {
        Some(Target::File(f)) => {
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "{fields}");
            }
        }
        Some(Target::Stderr) => {
            // One write per line: several processes share the stream.
            let line = format!("oxjs-jit-map {}\t{fields}\n", std::process::id());
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        None => {}
    }
}

/// Logs installed machine code.
pub(crate) fn code(jit: u32, index: u32, tier: &str, start: *const u8, bytes: usize) {
    if enabled() && !start.is_null() {
        line(format_args!(
            "code\t{jit}\t{index}\t{tier}\t{:x}\t{bytes}",
            start as usize
        ));
    }
}

/// Tab and newline characters of a function name, replaced (one field).
pub(crate) fn clean(name: &str) -> String {
    name.replace(['\t', '\n', '\r'], " ")
}
