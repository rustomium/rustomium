//! `RUSTOMIUM_DOM_STATS=<file>`: how often script crosses into the DOM.
//!
//! Every generated binding function (getter, setter, operation,
//! constructor) counts its calls by name, and a few runtime paths count
//! events of their own (`wrap:new`, `wrap:hit`, ...). The counts of a
//! thread are written to `<file>.<pid>.<thread>.txt` (one `count name`
//! line each, most frequent first) at most every 200 ms while it counts
//! (checked every 1024 counts) and when the thread exits; each write holds
//! everything counted so far.
//!
//! Off (the default), a counting site costs one load and one predicted
//! branch.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 = not read yet, 1 = off, 2 = on.
static STATE: AtomicU8 = AtomicU8::new(0);

struct Counts {
    map: HashMap<&'static str, u64>,
    since_check: u32,
    last_write: Option<std::time::Instant>,
}

impl Drop for Counts {
    fn drop(&mut self) {
        write(self);
    }
}

thread_local! {
    static COUNTS: RefCell<Counts> = RefCell::new(Counts { map: HashMap::new(), since_check: 0, last_write: None });
}

/// Counts one event `name` (a binding function or a runtime path).
#[inline(always)]
pub fn hit(name: &'static str) {
    if STATE.load(Ordering::Relaxed) != 1 {
        hit_slow(name);
    }
}

#[cold]
#[inline(never)]
fn hit_slow(name: &'static str) {
    if STATE.load(Ordering::Relaxed) == 0 {
        let on = std::env::var_os("RUSTOMIUM_DOM_STATS").is_some_and(|v| !v.is_empty());
        STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
        if !on {
            return;
        }
    }
    let _ = COUNTS.try_with(|c| {
        let mut c = c.borrow_mut();
        *c.map.entry(name).or_default() += 1;
        c.since_check += 1;
        if c.since_check >= 1024 {
            c.since_check = 0;
            let now = std::time::Instant::now();
            if c.last_write
                .is_none_or(|t| now.duration_since(t).as_millis() >= 200)
            {
                c.last_write = Some(now);
                write(&c);
            }
        }
    });
}

fn write(c: &Counts) {
    let Some(prefix) = std::env::var_os("RUSTOMIUM_DOM_STATS") else {
        return;
    };
    if c.map.is_empty() {
        return;
    }
    let thread = std::thread::current();
    let tname = thread
        .name()
        .unwrap_or("unnamed")
        .replace(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-', "_");
    let path = format!(
        "{}.{}.{tname}.txt",
        prefix.to_string_lossy(),
        std::process::id()
    );
    let mut rows: Vec<(&&str, &u64)> = c.map.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let mut out = String::new();
    for (name, n) in rows {
        out.push_str(&format!("{n} {name}\n"));
    }
    let _ = std::fs::write(path, out);
}
