//! Restyle and relayout verification (`RUSTOMIUM_VERIFY_STYLE=1`,
//! `RUSTOMIUM_VERIFY_LAYOUT=1`), a debugging aid for invalidation bugs.
//!
//! With `RUSTOMIUM_VERIFY_STYLE` set, the engine checks its styles against
//! a full resolve of the whole document (a side computation: the live
//! styles, timeline and layout are left alone):
//!
//! - after every **incremental restyle** (DOM changes, size containers),
//!   the result is compared with a full resolve;
//! - at **paints without a restyle**, the styles in use are compared with
//!   a full resolve too (at most once a second unless something was
//!   noted): this finds state changes that invalidated nothing
//!   (`:checked`, `:hover`, ...).
//!
//! Elements whose values depend on animations (themselves animated, or
//! below an animated element) are counted separately and not reported:
//! their values depend on the time they were sampled.
//!
//! With `RUSTOMIUM_VERIFY_LAYOUT` set, kept layouts and incremental
//! relayouts are compared with a full layout (fragment geometry, line
//! boxes, text runs, computed values; [`rustomium_layout::first_difference`]).
//!
//! Each mismatch is logged as one `rustomium-verify:` line on stderr: the
//! element (path, tag, id, classes), the pseudo-element, the differing
//! properties with the incremental and the full value, and what changed
//! since the last check (DOM mutations with old and new attribute values,
//! element state, stylesheet invalidations). Lines are de-duplicated (by
//! element label, pseudo-element and properties) and capped; counters go
//! to a `rustomium-verify: totals` line at shutdown (and after each new
//! mismatch). `cargo xtask browse --verify` and the test runners'
//! `--verify-style` collect these lines into their reports.
//!
//! Off (the default), each hook costs a cached flag test.

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rustomium_dom::{Dom, NodeId};
use rustomium_style::verify::{Change, ChangeJournal, StyleMismatch};

/// Most distinct mismatch lines logged per renderer process.
const MAX_LOGGED: usize = 200;
/// Most noted events kept per check.
const MAX_EVENTS: usize = 16;
/// Paints without a restyle and without noted events are checked at most
/// this often.
const STALE_INTERVAL: Duration = Duration::from_secs(1);
/// Most DOM changes kept per check.
const MAX_RECENT: usize = 20_000;
/// Most related and other changes listed per report.
const MAX_RELATED: usize = 10;
const MAX_OTHERS: usize = 4;

#[cfg(test)]
thread_local! {
    static FORCED: Cell<bool> = const { Cell::new(false) };
}

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

/// Whether restyles are verified (`RUSTOMIUM_VERIFY_STYLE`).
pub(crate) fn style_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_STYLE").is_some());
    *ON || forced()
}

/// Whether paints with the kept display items of stacking contexts are
/// compared with paints without them (`RUSTOMIUM_VERIFY_PAINT`).
pub(crate) fn paint_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_PAINT").is_some());
    *ON || forced()
}

/// Whether two display lists that differ draw the same on a page of `size`
/// (what a filter made of an element depends on which parts of it changed
/// since it was last filtered as a whole, see `crate::svg`). Pages too large
/// to draw here count as different.
pub(crate) fn look_alike(
    a: &rustomium_gfx::DisplayList,
    b: &rustomium_gfx::DisplayList,
    size: rustomium_layout::Size,
) -> bool {
    let (w, h) = (size.width.ceil(), size.height.ceil());
    if !(w >= 1.0 && h >= 1.0 && w <= 16384.0 && h <= 16384.0 && w * h <= 6.4e7) {
        return false;
    }
    let mut cpu = rustomium_gfx::CpuRenderer::new();
    let mut draw = |list| cpu.render(list, w as u32, h as u32, 1.0, rustomium_gfx::Color::WHITE);
    let (a, b) = (draw(a), draw(b));
    // (Rounding, of the filter and of what is drawn with its result.)
    a.data.iter().zip(&b.data).all(|(a, b)| a.abs_diff(*b) <= 2)
}

/// Whether kept and incremental layouts are verified
/// (`RUSTOMIUM_VERIFY_LAYOUT`).
pub(crate) fn layout_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_LAYOUT").is_some());
    *ON || forced()
}

#[cfg(test)]
fn forced() -> bool {
    FORCED.with(Cell::get)
}

#[cfg(not(test))]
fn forced() -> bool {
    false
}

/// Turns both checks on for this thread (tests).
#[cfg(test)]
pub(crate) fn force_on() {
    FORCED.with(|f| f.set(true));
}

#[derive(Default)]
struct Registry {
    page: String,
    style_checks: u64,
    style_mismatches: u64,
    /// Mismatches of animated elements (not reported).
    animated: u64,
    layout_checks: u64,
    layout_mismatches: u64,
    paint_checks: u64,
    paint_mismatches: u64,
    /// Occurrences by signature.
    seen: HashMap<String, u64>,
    /// The distinct report lines (capped).
    reports: Vec<String>,
}

impl Registry {
    fn totals(&self) -> String {
        let paint = if self.paint_checks > 0 {
            format!(
                ", {} paint checks, {} paint mismatches",
                self.paint_checks, self.paint_mismatches
            )
        } else {
            String::new()
        };
        format!(
            "{} style checks, {} style mismatches, {} layout checks, {} layout mismatches, {} distinct, {} animated skipped",
            self.style_checks,
            self.style_mismatches,
            self.layout_checks,
            self.layout_mismatches,
            self.seen.len(),
            self.animated
        ) + &paint
    }

    fn record(&mut self, signature: String, line: impl FnOnce(&str) -> String) {
        let n = self.seen.entry(signature).or_insert(0);
        *n += 1;
        if *n == 1 && self.reports.len() < MAX_LOGGED {
            let line = line(&self.page);
            eprintln!("rustomium-verify: {line}");
            self.reports.push(line);
            if self.reports.len() == MAX_LOGGED {
                eprintln!(
                    "rustomium-verify: {MAX_LOGGED} distinct mismatches logged; counting only"
                );
            }
        }
    }
}

/// A new page was committed (reports name it).
pub(crate) fn set_page(url: &str) {
    if style_enabled() || layout_enabled() || paint_enabled() {
        REGISTRY.with_borrow_mut(|r| r.page = url.to_owned());
    }
}

/// Prints the counters (at shutdown).
pub(crate) fn print_totals() {
    if style_enabled() || layout_enabled() || paint_enabled() {
        REGISTRY.with_borrow(|r| eprintln!("rustomium-verify: totals: {}", r.totals()));
    }
}

/// The distinct report lines so far and the number of style and layout
/// mismatches (tests).
#[cfg(test)]
pub(crate) fn reports() -> (Vec<String>, u64, u64) {
    REGISTRY.with_borrow(|r| (r.reports.clone(), r.style_mismatches, r.layout_mismatches))
}

/// The paint checks and paint mismatches so far (tests).
#[cfg(test)]
pub(crate) fn paint_counts() -> (u64, u64) {
    REGISTRY.with_borrow(|r| (r.paint_checks, r.paint_mismatches))
}

/// Forgets the reports (tests).
#[cfg(test)]
pub(crate) fn clear() {
    REGISTRY.with_borrow_mut(|r| *r = Registry::default());
}

/// Digits replaced (layout differences de-duplicate by shape).
fn without_numbers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_number = false;
    for c in s.chars() {
        if c.is_ascii_digit() || (in_number && c == '.') {
            if !in_number {
                out.push('#');
            }
            in_number = true;
        } else {
            in_number = false;
            out.push(c);
        }
    }
    out
}

/// Per-engine bookkeeping between checks: what changed since the last
/// one (the DOM change log with old attribute values, and noted events).
#[derive(Default)]
pub(crate) struct Journal {
    changes: ChangeJournal,
    /// Events noted since the end of the last frame.
    events: Vec<String>,
    /// The DOM changes of the last restyle (or since the last check).
    recent: Vec<Change>,
    /// Styles were resolved since the end of the last frame (the stale
    /// check is not needed).
    pub(crate) restyled: bool,
    last_stale: Option<Instant>,
    /// The hovered, active and focused elements at the last check.
    observed: HashMap<&'static str, Option<NodeId>>,
}

impl Journal {
    /// Notes something that may invalidate styles (verify mode only).
    pub(crate) fn note(&mut self, what: impl FnOnce() -> String) {
        if !style_enabled() && !layout_enabled() {
            return;
        }
        if self.events.len() < MAX_EVENTS {
            let s = what();
            if !self.events.contains(&s) {
                self.events.push(s);
            }
        }
    }

    /// Notes a change of the element in a state (`:hover`, `:focus`, ...)
    /// since the last check.
    pub(crate) fn observe(&mut self, dom: &Dom, state: &'static str, element: Option<NodeId>) {
        let label = |n: Option<NodeId>| {
            n.map_or("(none)".into(), |n| {
                rustomium_style::verify::element_label(dom, n)
            })
        };
        match self.observed.insert(state, element) {
            Some(old) if old != element => {
                let s = format!("{state}: {} -> {}", label(old), label(element));
                if self.events.len() < MAX_EVENTS {
                    self.events.push(s);
                }
            }
            _ => {}
        }
    }

    /// A restyle starts: the changes it takes on are the ones since the
    /// last restyle.
    pub(crate) fn begin_restyle(&mut self, dom: &Dom, document: NodeId) {
        if style_enabled() {
            self.recent.clear();
            self.update(dom, document);
        }
    }

    /// Brings the change descriptions up to date (call before a check).
    pub(crate) fn update(&mut self, dom: &Dom, document: NodeId) {
        let new = self.changes.changes(dom, document);
        let room = MAX_RECENT.saturating_sub(self.recent.len());
        self.recent.extend(new.into_iter().take(room));
    }

    /// What changed, for a report about `element`: the noted events, the
    /// DOM changes on the element or related to it in the tree first
    /// (labelled), then a few others.
    fn context(&self, dom: &Dom, element: Option<NodeId>) -> String {
        let mut parts: Vec<String> = self.events.clone();
        let mut related = 0;
        let mut others = Vec::new();
        for c in &self.recent {
            match element.and_then(|e| rustomium_style::verify::relation(dom, c.node, e)) {
                Some(r) if related < MAX_RELATED => {
                    related += 1;
                    parts.push(format!("[{r}] {}", c.text));
                }
                Some(_) => related += 1,
                None => others.push(c.text.as_str()),
            }
        }
        if element.is_some() && related == 0 && !self.recent.is_empty() {
            parts.push("no change on the element, its ancestors, siblings or descendants".into());
        } else if related > MAX_RELATED {
            parts.push(format!("(+{} more related)", related - MAX_RELATED));
        }
        let shown = others.len().min(MAX_OTHERS);
        parts.extend(others[..shown].iter().map(|s| (*s).to_owned()));
        if others.len() > shown {
            parts.push(format!("(+{} other changes)", others.len() - shown));
        }
        if parts.is_empty() {
            "nothing noted".into()
        } else {
            parts.join("; ")
        }
    }

    /// The end of a frame: forgets the noted events and changes.
    pub(crate) fn end_frame(&mut self) {
        self.events.clear();
        self.recent.clear();
        self.restyled = false;
    }

    /// Whether a paint without a restyle should check its styles.
    pub(crate) fn wants_stale_check(&mut self) -> bool {
        if self.restyled {
            return false;
        }
        let due = !self.events.is_empty()
            || self
                .last_stale
                .is_none_or(|t| t.elapsed() >= STALE_INTERVAL);
        if due {
            self.last_stale = Some(Instant::now());
        }
        due
    }

    /// Reports the mismatches of a style check (`what`: which kind of
    /// check); `animated` mismatches of animated elements were left out.
    pub(crate) fn report_styles(
        &self,
        dom: &Dom,
        what: &str,
        mismatches: &[StyleMismatch],
        animated: usize,
    ) {
        REGISTRY.with_borrow_mut(|r| {
            r.style_checks += 1;
            r.animated += animated as u64;
            if mismatches.is_empty() {
                return;
            }
            r.style_mismatches += mismatches.len() as u64;
            let elements = mismatches.len();
            for m in mismatches {
                r.record(format!("style {what} {}", m.signature()), |page| {
                    let context = self.context(dom, Some(m.node));
                    format!(
                        "style mismatch after {what} ({elements} differing in this check) on {page}: {m} | changes: {context}"
                    )
                });
            }
        });
    }

    /// Reports the result of a paint check (`difference`: the first
    /// difference between the display list painted with the kept items of
    /// stacking contexts and one painted without them, if any).
    pub(crate) fn report_paint(&self, dom: &Dom, difference: Option<String>) {
        REGISTRY.with_borrow_mut(|r| {
            r.paint_checks += 1;
            let Some(d) = difference else { return };
            r.paint_mismatches += 1;
            r.record(format!("paint {}", without_numbers(&d)), |page| {
                let context = self.context(dom, None);
                format!("paint mismatch on {page}: {d} | changes: {context}")
            });
        });
    }

    /// Reports the result of a layout check (`difference`: the first
    /// difference with a full layout, if any).
    pub(crate) fn report_layout(&self, dom: &Dom, what: &str, difference: Option<String>) {
        REGISTRY.with_borrow_mut(|r| {
            r.layout_checks += 1;
            let Some(d) = difference else { return };
            r.layout_mismatches += 1;
            r.record(format!("layout {what} {}", without_numbers(&d)), |page| {
                let context = self.context(dom, None);
                format!("layout mismatch in {what} on {page}: {d} | changes: {context}")
            });
        });
    }
}

/// The elements whose values depend on animations: animated ones and
/// everything below them (inheritance).
pub(crate) fn animated_subtrees(
    dom: &Dom,
    animated: &std::collections::HashSet<NodeId>,
) -> impl Fn(NodeId) -> bool + use<> {
    let mut memo: HashMap<NodeId, bool> = HashMap::new();
    if !animated.is_empty() {
        // Precompute the flags (the closure must be `Fn`).
        let mut stack: Vec<NodeId> = animated.iter().copied().collect();
        while let Some(n) = stack.pop() {
            if memo.insert(n, true).is_some() || !dom.contains(n) {
                continue;
            }
            stack.extend(dom.flat_tree_children(n));
            if let Some(sr) = dom.shadow_root(n) {
                stack.extend(dom.children(sr));
            }
        }
    }
    move |n| memo.contains_key(&n)
}
