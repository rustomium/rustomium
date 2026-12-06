//! Timed step windows of a benchmark page, and the engine's style and
//! layout time inside them.
//!
//! Speedometer brackets each measured step with `performance.mark()`
//! labels: `<suite>.<test>-start` … `-sync-end` (the step's synchronous
//! part) and `-async-start` … `-async-end` (until the next layout). The
//! bindings forward every mark to [`mark`], which opens and closes the
//! window of that step. While a window is open:
//!
//! * [`add_time`] adds the style and layout time the renderer reports to
//!   the step's current occurrence (forced by script or at a paint
//!   separately), read back with [`summary`];
//! * [`crate::stats`] counts into its "timed steps" section;
//! * with `RUSTOMIUM_STEP_MARKS=<file>`, the windows are written to that
//!   file as they open and close (`<unix ns> open <step>`, `<unix ns>
//!   close`), for `rustomium-sampler --windows`, which keeps the samples
//!   taken inside them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What a span of engine time was spent on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeKind {
    /// A restyle; `forced`: for a script query, not for a frame.
    Style { forced: bool },
    /// A layout pass.
    Layout { forced: bool },
}

/// Engine time of one occurrence of a step (one iteration).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct StepTimes {
    pub style_forced: Duration,
    pub style_paint: Duration,
    pub layout_forced: Duration,
    pub layout_paint: Duration,
}

#[derive(Default)]
struct State {
    /// The step whose window is open.
    open: Option<String>,
    /// Every occurrence of every step, in order.
    steps: BTreeMap<String, Vec<StepTimes>>,
    marks: Option<std::fs::File>,
    marks_opened: bool,
}

static IN_WINDOW: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    open: None,
    steps: BTreeMap::new(),
    marks: None,
    marks_opened: false,
});

/// Whether a timed step window is open.
#[inline(always)]
pub fn in_window() -> bool {
    IN_WINDOW.load(Ordering::Relaxed)
}

fn unix_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// A `performance.mark(name)` of a page.
pub fn mark(name: &str) {
    enum Edge<'a> {
        Open(&'a str, bool),
        Close,
    }
    let edge = if name.ends_with("-sync-end") {
        Edge::Close
    } else if let Some(step) = name.strip_suffix("-async-start") {
        Edge::Open(step, false)
    } else if name.ends_with("-async-end") {
        Edge::Close
    } else if let Some(step) = name.strip_suffix("-start") {
        // (Speedometer's own phases are `<x>-start` too, but have no dot
        // in the name: `suite-prepare-start`, `warmup-start`.)
        if !step.contains('.') || step.starts_with("suite-") || step.starts_with("iteration-") {
            return;
        }
        Edge::Open(step, true)
    } else {
        return;
    };
    let Ok(mut st) = STATE.lock() else { return };
    let st = &mut *st;
    match edge {
        Edge::Open(step, first) => {
            let list = st.steps.entry(step.to_owned()).or_default();
            if first || list.is_empty() {
                list.push(StepTimes::default());
            }
            st.open = Some(step.to_owned());
            IN_WINDOW.store(true, Ordering::Relaxed);
        }
        Edge::Close => {
            st.open = None;
            IN_WINDOW.store(false, Ordering::Relaxed);
        }
    }
    if !st.marks_opened {
        st.marks_opened = true;
        st.marks = std::env::var_os("RUSTOMIUM_STEP_MARKS")
            .filter(|v| !v.is_empty())
            .and_then(|p| std::fs::File::create(p).ok());
    }
    if let Some(f) = &mut st.marks {
        let line = match &st.open {
            Some(step) => format!("{} open {step}\n", unix_ns()),
            None => format!("{} close\n", unix_ns()),
        };
        let _ = f.write_all(line.as_bytes());
    }
}

/// Engine time spent while a window may be open.
pub fn add_time(kind: TimeKind, d: Duration) {
    if !in_window() {
        return;
    }
    let Ok(mut st) = STATE.lock() else { return };
    let st = &mut *st;
    let Some(step) = &st.open else { return };
    let Some(t) = st.steps.get_mut(step).and_then(|l| l.last_mut()) else {
        return;
    };
    match kind {
        TimeKind::Style { forced: true } => t.style_forced += d,
        TimeKind::Style { forced: false } => t.style_paint += d,
        TimeKind::Layout { forced: true } => t.layout_forced += d,
        TimeKind::Layout { forced: false } => t.layout_paint += d,
    }
}

/// Every step seen so far (`<suite>.<test>`) with the engine time of each
/// of its occurrences, in order.
pub fn summary() -> Vec<(String, Vec<StepTimes>)> {
    STATE
        .lock()
        .map(|st| {
            st.steps
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speedometer_marks_open_and_close_windows() {
        mark("suite-TodoMVC-prepare-start");
        assert!(!in_window());
        mark("TodoMVC.Adding100Items-start");
        assert!(in_window());
        add_time(TimeKind::Style { forced: true }, Duration::from_millis(2));
        mark("TodoMVC.Adding100Items-sync-end");
        assert!(!in_window());
        add_time(TimeKind::Style { forced: true }, Duration::from_millis(50));
        mark("TodoMVC.Adding100Items-async-start");
        add_time(TimeKind::Layout { forced: false }, Duration::from_millis(3));
        mark("TodoMVC.Adding100Items-async-end");
        mark("warmup-start");
        assert!(!in_window());
        let s = summary();
        let (_, list) = s
            .iter()
            .find(|(k, _)| k == "TodoMVC.Adding100Items")
            .expect("step recorded");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].style_forced, Duration::from_millis(2));
        assert_eq!(list[0].layout_paint, Duration::from_millis(3));
    }
}
