//! `RUSTOMIUM_STYLE_STATS=<file>`: counters of style and layout work
//! (elements styled, rules matched, memo hits, boxes laid out, ...) without
//! the cost of a trace.
//!
//! Each counting site names its counter ([`count`], [`add`]). Counts are
//! kept per thread, and separately for the work done inside a timed step
//! window of the page ([`crate::steps`]: Speedometer's measured steps).
//! [`write_all`] writes everything counted so far to `<file>.<pid>.txt`
//! (one `count name` line per counter, threads and windows in sections,
//! names sorted); it runs when a counting thread exits and can be called by
//! an embedder before it exits (the benchmark harness does).
//!
//! Off (the default), a counting site costs one load and one predicted
//! branch.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// 0 = not read yet, 1 = off, 2 = on.
static STATE: AtomicU8 = AtomicU8::new(0);

#[derive(Default)]
struct Counts {
    all: BTreeMap<&'static str, u64>,
    timed: BTreeMap<&'static str, u64>,
}

type Shared = Arc<Mutex<Counts>>;

/// Every counting thread's counts, by thread name.
static THREADS: Mutex<Vec<(String, Shared)>> = Mutex::new(Vec::new());

/// Writes the counts when the thread exits.
struct Local(Shared);

impl Drop for Local {
    fn drop(&mut self) {
        write_all();
    }
}

thread_local! {
    static LOCAL: Local = {
        let shared = Shared::default();
        let name = std::thread::current().name().unwrap_or("unnamed").to_owned();
        if let Ok(mut t) = THREADS.lock() {
            t.push((name, shared.clone()));
        }
        Local(shared)
    };
}

/// Whether counters are on (`RUSTOMIUM_STYLE_STATS` set), for sites that
/// must compute what they count.
#[inline(always)]
pub fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => read_state(),
    }
}

#[cold]
fn read_state() -> bool {
    let on = std::env::var_os("RUSTOMIUM_STYLE_STATS").is_some_and(|v| !v.is_empty());
    STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

/// Counts one event `name`.
#[inline(always)]
pub fn count(name: &'static str) {
    add(name, 1);
}

/// Adds `n` to the counter `name`.
#[inline(always)]
pub fn add(name: &'static str, n: u64) {
    if STATE.load(Ordering::Relaxed) != 1 {
        add_slow(name, n);
    }
}

#[cold]
#[inline(never)]
fn add_slow(name: &'static str, n: u64) {
    if !enabled() {
        return;
    }
    let timed = crate::steps::in_window();
    let _ = LOCAL.try_with(|l| {
        if let Ok(mut c) = l.0.lock() {
            *c.all.entry(name).or_default() += n;
            if timed {
                *c.timed.entry(name).or_default() += n;
            }
        }
    });
}

/// Writes every thread's counts so far to `<file>.<pid>.txt` (nothing when
/// counters are off or nothing was counted).
pub fn write_all() {
    let Some(prefix) = std::env::var_os("RUSTOMIUM_STYLE_STATS").filter(|v| !v.is_empty()) else {
        return;
    };
    let Ok(threads) = THREADS.lock() else {
        return;
    };
    // (Threads of the same name summed.)
    let mut by_name: BTreeMap<&str, Counts> = BTreeMap::new();
    for (name, shared) in threads.iter() {
        let Ok(c) = shared.lock() else { continue };
        let sum = by_name.entry(name).or_default();
        for (k, v) in &c.all {
            *sum.all.entry(k).or_default() += v;
        }
        for (k, v) in &c.timed {
            *sum.timed.entry(k).or_default() += v;
        }
    }
    let mut out = String::new();
    for (name, c) in &by_name {
        for (section, map) in [("all", &c.all), ("timed steps", &c.timed)] {
            if map.is_empty() {
                continue;
            }
            out.push_str(&format!("## {name}: {section}\n"));
            for (k, v) in map {
                out.push_str(&format!("{v} {k}\n"));
            }
        }
    }
    if out.is_empty() {
        return;
    }
    // (Written aside and renamed: a thread exiting while the process
    // exits must not leave a truncated file.)
    let path = format!("{}.{}.txt", prefix.to_string_lossy(), std::process::id());
    let tmp = format!("{path}.{:?}.tmp", std::thread::current().id());
    if std::fs::write(&tmp, out).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
