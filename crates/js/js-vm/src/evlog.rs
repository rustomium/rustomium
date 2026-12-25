//! A time-stamped event log for diagnosing pauses (`OXJS_EVENT_LOG=<file>`,
//! off by default): one tab-separated line per event, appended to the file
//! from every thread of every process that has the variable set.
//! `OXJS_EVENT_LOG=stderr` writes the lines to standard error instead, each
//! prefixed with `oxjs-ev` and a tab: a sandboxed renderer cannot create
//! files, but its standard error is the browser's.
//!
//! A line is `<ms> <pid> <thread> <event> <fields...>`: milliseconds since
//! the UNIX epoch (three decimals), the process, the thread's name (or
//! its id), the event's name and its fields. Events with a duration give
//! it as `ms=<duration>` and are logged when they end. When the log is off
//! an event costs one load of a cached flag.

use std::fmt::Arguments;
use std::io::Write as _;
use std::sync::{Mutex, OnceLock};

/// Where the log goes.
enum Target {
    File(Mutex<std::fs::File>),
    /// Standard error (`OXJS_EVENT_LOG=stderr`).
    Stderr,
}

fn target() -> Option<&'static Target> {
    static F: OnceLock<Option<Target>> = OnceLock::new();
    F.get_or_init(|| {
        let path = std::env::var_os("OXJS_EVENT_LOG")?;
        if path.is_empty() {
            return None;
        }
        if path == "stderr" {
            return Some(Target::Stderr);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(|f| Target::File(Mutex::new(f)))
    })
    .as_ref()
}

/// Whether the event log is on.
#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| target().is_some())
}

/// Milliseconds since the UNIX epoch.
pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// Logs event `name` with `fields` (already tab-separated by the caller).
pub fn event(name: &str, fields: Arguments<'_>) {
    let Some(f) = target() else {
        return;
    };
    let t = std::thread::current();
    let thread = t
        .name()
        .map_or_else(|| format!("{:?}", t.id()), str::to_string);
    // One write per line, so lines of different threads and processes do
    // not interleave.
    let prefix = match f {
        Target::File(_) => "",
        Target::Stderr => "oxjs-ev\t",
    };
    let line = format!(
        "{prefix}{:.3}\t{}\t{thread}\t{name}\t{fields}\n",
        now_ms(),
        std::process::id()
    );
    match f {
        Target::File(f) => {
            if let Ok(mut f) = f.lock() {
                let _ = f.write_all(line.as_bytes());
            }
        }
        Target::Stderr => {
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
        }
    }
}

/// Milliseconds in `d`, for the `ms=` fields.
pub fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Logs that `bytes` of source of kind `kind` (`script`, `module`, `eval`,
/// `function`) were parsed (from `start` to `parsed`) into a tree of
/// `funcs` functions and compiled (until now) to a top-level code of
/// `insns` instructions.
pub(crate) fn source_compiled(
    kind: &str,
    bytes: usize,
    funcs: usize,
    insns: usize,
    start: std::time::Instant,
    parsed: std::time::Instant,
) {
    event(
        "source_compile",
        format_args!(
            "kind={kind}\tbytes={bytes}\tfuncs={funcs}\tinsns={insns}\tparse_ms={:.3}\tms={:.3}",
            ms(parsed - start),
            ms(start.elapsed())
        ),
    );
}

/// Logs that `bytes` of source of kind `kind` needed no compilation:
/// `how` is `cache` (the VM's code cache) or `image` (decoded in `ms`).
pub(crate) fn source_reused(kind: &str, how: &str, bytes: usize, start: std::time::Instant) {
    event(
        "source_reuse",
        format_args!(
            "kind={kind}\thow={how}\tbytes={bytes}\tms={:.3}",
            ms(start.elapsed())
        ),
    );
}
