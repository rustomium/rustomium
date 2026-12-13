//! A time-stamped event log for diagnosing pauses (`OXJS_EVENT_LOG=<file>`,
//! off by default): one tab-separated line per event, appended to the file
//! from every thread of every process that has the variable set.
//!
//! A line is `<ms> <pid> <thread> <event> <fields...>`: milliseconds since
//! the UNIX epoch (three decimals), the process, the thread's name (or
//! its id), the event's name and its fields. Events with a duration give
//! it as `ms=<duration>` and are logged when they end. When the log is off
//! an event costs one load of a cached flag.

use std::fmt::Arguments;
use std::io::Write as _;
use std::sync::{Mutex, OnceLock};

fn target() -> Option<&'static Mutex<std::fs::File>> {
    static F: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    F.get_or_init(|| {
        let path = std::env::var_os("OXJS_EVENT_LOG")?;
        if path.is_empty() {
            return None;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(Mutex::new)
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
    let line = format!(
        "{:.3}\t{}\t{thread}\t{name}\t{fields}\n",
        now_ms(),
        std::process::id()
    );
    if let Ok(mut f) = f.lock() {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Milliseconds in `d`, for the `ms=` fields.
pub fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}
