//! Page-load time breakdown of the renderer thread, for benchmarks
//! (`RUSTOMIUM_LOAD_STATS=1`).
//!
//! Counters are per thread (the renderer's main thread does all the work
//! measured here) and per navigation ([`reset`] at each commit). With the
//! variable set, the renderer prints one line
//! `rustomium-load-stats {json}` to stderr when the load completes and again
//! when it shuts down (cumulative), which `cargo xtask bench loadtime`
//! parses. Without it the counters still run (a few `Instant::now()` calls
//! per style/layout/paint), but nothing is printed.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// What a span of main-thread time was spent on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Style resolution (full or incremental).
    Style,
    /// Box tree construction and layout.
    Layout,
    /// Display list construction.
    Paint,
    /// Parsing and script execution (exclusive of style/layout/paint run
    /// inside it, such as forced layouts).
    Script,
}

#[derive(Debug, Default)]
struct Stats {
    start: Option<Instant>,
    style: Duration,
    layout: Duration,
    paint: Duration,
    script: Duration,
    busy: Duration,
    restyles: u64,
    incremental_restyles: u64,
    layouts: u64,
    /// Layouts run for script queries (not for a frame).
    forced_layouts: u64,
    /// Layouts kept after DOM changes that could not affect them.
    kept_layouts: u64,
    /// Layouts that reused the previous layout of unchanged subtrees.
    incremental_layouts: u64,
    /// Formatting-context and block layouts kept / computed in them.
    layout_reused: u64,
    layout_computed: u64,
    /// Speculative fetches started by the preload scanner, and used.
    preloads: u64,
    preloads_used: u64,
    frames: u64,
    first_frame: Option<Duration>,
    parse_done: Option<Duration>,
    load_event: Option<Duration>,
    printed_complete: bool,
}

thread_local! {
    static STATS: RefCell<Stats> = RefCell::new(Stats::default());
}

pub(crate) fn enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_LOAD_STATS").is_some());
    *ON
}

/// A new document was committed: counters start over.
pub(crate) fn reset() {
    STATS.with_borrow_mut(|s| {
        *s = Stats {
            start: Some(Instant::now()),
            ..Stats::default()
        };
    });
}

pub(crate) fn add(kind: Kind, d: Duration) {
    STATS.with_borrow_mut(|s| match kind {
        Kind::Style => s.style += d,
        Kind::Layout => s.layout += d,
        Kind::Paint => s.paint += d,
        Kind::Script => s.script += d,
    });
}

/// [`add`] for style and layout work, also counted for the page's timed
/// step window when one is open (see [`rustomium_base::steps`]); `forced`:
/// for a script query, not for a frame.
pub(crate) fn add_engine(kind: Kind, forced: bool, d: Duration) {
    add(kind, d);
    use rustomium_base::steps::{TimeKind, add_time};
    match kind {
        Kind::Style => add_time(TimeKind::Style { forced }, d),
        Kind::Layout => add_time(TimeKind::Layout { forced }, d),
        Kind::Paint | Kind::Script => {}
    }
}

/// Total style + layout + paint time so far (for exclusive script time).
pub(crate) fn engine_total() -> Duration {
    STATS.with_borrow(|s| s.style + s.layout + s.paint)
}

/// Runs `f` and counts its time as [`Kind::Script`], minus the style,
/// layout and paint work done inside it.
pub(crate) fn script<R>(f: impl FnOnce() -> R) -> R {
    let before = engine_total();
    let t = Instant::now();
    let r = f();
    let inner = engine_total().saturating_sub(before);
    add(Kind::Script, t.elapsed().saturating_sub(inner));
    r
}

pub(crate) fn add_busy(d: Duration) {
    STATS.with_borrow_mut(|s| s.busy += d);
}

pub(crate) fn count_restyle(incremental: bool) {
    STATS.with_borrow_mut(|s| {
        s.restyles += 1;
        s.incremental_restyles += u64::from(incremental);
    });
}

pub(crate) fn count_layout(forced: bool) {
    STATS.with_borrow_mut(|s| {
        s.layouts += 1;
        s.forced_layouts += u64::from(forced);
    });
}

pub(crate) fn count_preload(used: bool) {
    STATS.with_borrow_mut(|s| {
        if used {
            s.preloads_used += 1;
        } else {
            s.preloads += 1;
        }
    });
}

/// A layout pass with incremental relayout (see `rustomium_layout::layout_incremental`).
pub(crate) fn count_incremental_layout(stats: &rustomium_layout::IncrementalStats) {
    if rustomium_base::stats::enabled() {
        use rustomium_base::stats::{add, count};
        count("layout.passes");
        // (NewsSite's forced passes lay out a few dozen boxes each.)
        let small = stats.incremental && !stats.full_build && stats.laid_out <= 100;
        if small {
            count("layout.small_passes");
            add(
                "layout.small.replaced_queried",
                stats.replaced_queried as u64,
            );
            add("layout.small.memos_looked_at", stats.memos_looked_at as u64);
        }
        if stats.full_build {
            count("layout.full_builds");
        }
        add("layout.boxes_built", stats.built as u64);
        add("layout.laid_out", stats.laid_out as u64);
        add(
            "layout.kept",
            (stats.kept_contexts + stats.kept_blocks) as u64,
        );
        add("layout.memos_looked_at", stats.memos_looked_at as u64);
        add("layout.replaced_queried", stats.replaced_queried as u64);
        add("layout.prepared", stats.prepared as u64);
        add("layout.prepared_bytes", stats.prepared_bytes as u64);
        add("layout.intrinsic_kept", stats.intrinsic_kept as u64);
        add("layout.intrinsic_computed", stats.intrinsic_computed as u64);
    }
    STATS.with_borrow_mut(|s| {
        s.incremental_layouts += u64::from(stats.incremental);
        s.layout_reused += (stats.kept_contexts + stats.kept_blocks) as u64;
        s.layout_computed += stats.laid_out as u64;
    });
}

pub(crate) fn count_layout_kept() {
    STATS.with_borrow_mut(|s| s.kept_layouts += 1);
}

fn since_start(s: &Stats) -> Option<Duration> {
    s.start.map(|t| t.elapsed())
}

pub(crate) fn frame_rendered() {
    STATS.with_borrow_mut(|s| {
        s.frames += 1;
        if s.first_frame.is_none() {
            s.first_frame = since_start(s);
        }
    });
}

pub(crate) fn parse_done() {
    STATS.with_borrow_mut(|s| {
        if s.parse_done.is_none() {
            s.parse_done = since_start(s);
        }
    });
}

pub(crate) fn load_event() {
    STATS.with_borrow_mut(|s| {
        if s.load_event.is_none() {
            s.load_event = since_start(s);
        }
    });
}

fn json(s: &Stats, when: &str) -> String {
    let ms = |d: Duration| (d.as_secs_f64() * 1e4).round() / 10.0;
    let opt = |d: Option<Duration>| d.map_or("null".to_owned(), |d| ms(d).to_string());
    format!(
        "{{\"when\":\"{when}\",\"elapsed_ms\":{},\"busy_ms\":{},\"style_ms\":{},\"layout_ms\":{},\"paint_ms\":{},\"script_ms\":{},\"restyles\":{},\"incremental_restyles\":{},\"layouts\":{},\"forced_layouts\":{},\"kept_layouts\":{},\"incremental_layouts\":{},\"layout_reused\":{},\"layout_computed\":{},\"preloads\":{},\"preloads_used\":{},\"frames\":{},\"first_frame_ms\":{},\"parse_done_ms\":{},\"load_event_ms\":{}}}",
        opt(since_start(s)),
        ms(s.busy),
        ms(s.style),
        ms(s.layout),
        ms(s.paint),
        ms(s.script),
        s.restyles,
        s.incremental_restyles,
        s.layouts,
        s.forced_layouts,
        s.kept_layouts,
        s.incremental_layouts,
        s.layout_reused,
        s.layout_computed,
        s.preloads,
        s.preloads_used,
        s.frames,
        opt(s.first_frame),
        opt(s.parse_done),
        opt(s.load_event),
    )
}

/// The load completed: prints the counters once (when enabled).
pub(crate) fn print_complete() {
    if !enabled() {
        return;
    }
    STATS.with_borrow_mut(|s| {
        if s.start.is_some() && !s.printed_complete {
            s.printed_complete = true;
            eprintln!("rustomium-load-stats {}", json(s, "complete"));
        }
    });
}

/// The renderer shuts down: prints the cumulative counters (when enabled).
pub(crate) fn print_shutdown() {
    if !enabled() {
        return;
    }
    STATS.with_borrow(|s| {
        if s.start.is_some() {
            eprintln!("rustomium-load-stats {}", json(s, "shutdown"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_time_excludes_engine_work() {
        reset();
        script(|| {
            add(Kind::Layout, Duration::from_millis(5));
        });
        STATS.with_borrow(|s| {
            assert_eq!(s.layout, Duration::from_millis(5));
            assert!(s.script < Duration::from_millis(5));
        });
        let j = STATS.with_borrow(|s| json(s, "x"));
        assert!(j.contains("\"layout_ms\":5"), "{j}");
    }
}
