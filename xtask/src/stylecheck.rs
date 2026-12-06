//! Incremental restyle checks for the test runners (`--verify-style` of
//! `cargo xtask reftest` and `cargo xtask wpt`).
//!
//! [`StyleChecker::check`] restyles a document incrementally from the
//! styles of its last check (with [`Stylist::resolve_incremental`], as the
//! renderer does after DOM changes) and compares the result with a full
//! resolve ([`rustomium_style::verify::compare_styles`]) without the style
//! sharing cache (the first check of a document compares a full resolve
//! with it). Each check starts from correct (full) styles, so a mismatch
//! belongs to the changes since the previous check, which the report lists.
//!
//! WPT tests are checked after every round of their event loop (script
//! mutations). Reftests have no scripts, so [`mutate_and_check`] makes them
//! dynamic: elements spread over the page are removed and re-inserted,
//! their `class` and `id` cleared and restored, a sibling and a text child
//! added and removed, with a check after each step.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rustomium_dom::{Dom, NodeId};
use rustomium_style::computed::Device;
use rustomium_style::verify::ChangeJournal;
use rustomium_style::{ComputedStyles, ResolveOptions, Stylist};

/// Most distinct reports kept per document.
const MAX_REPORTS: usize = 10;
/// Elements a reftest's mutation check touches.
const MUTATED_ELEMENTS: usize = 6;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Documents with mismatches: (test id, style checks, report lines).
static FOUND: Mutex<Vec<(String, u64, Vec<String>)>> = Mutex::new(Vec::new());
/// (documents checked, incremental restyles checked, layouts checked).
static TOTALS: Mutex<(u64, u64, u64)> = Mutex::new((0, 0, 0));

/// Turns the checks on (`--verify-style`).
pub(crate) fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// Whether the checks are on.
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Paint checks (with `RUSTOMIUM_VERIFY_PAINT` set): (documents checked,
/// stacking contexts reused, documents with mismatches and the first).
static PAINT: Mutex<PaintTotals> = Mutex::new((0, 0, Vec::new()));

/// See [`PAINT`].
type PaintTotals = (u64, u64, Vec<(String, String)>);

/// Whether paints are checked too: `--verify-style` with
/// `RUSTOMIUM_VERIFY_PAINT` set.
pub(crate) fn paint_enabled() -> bool {
    enabled() && std::env::var_os("RUSTOMIUM_VERIFY_PAINT").is_some()
}

/// Paints document `id`'s `tree` twice with a cache of stacking contexts
/// (kept, then reused) and compares each paint with one without the cache
/// ([`rustomium_paint::verify_cached`]).
pub(crate) fn check_paint(
    id: &str,
    tree: &rustomium_layout::FragmentTree,
    options: rustomium_paint::PaintOptions<'_>,
) {
    let mut cache = rustomium_paint::PaintCache::keeping_small_contexts();
    let mut found = None;
    for pass in ["kept", "reused"] {
        if let Some(d) = rustomium_paint::verify_cached(tree, options, &mut cache) {
            found = Some(format!("{pass}: {d}"));
            break;
        }
    }
    let mut p = PAINT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    p.0 += 1;
    p.1 += cache.stats().hits;
    if let Some(f) = found {
        p.2.push((id.to_owned(), f));
    }
}

/// Records the outcome of the checks of one document.
pub(crate) fn record(
    id: &str,
    checker: &StyleChecker<'_>,
    layouts: u64,
    layout_reports: Vec<String>,
) {
    {
        let mut t = TOTALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        t.0 += 1;
        t.1 += checker.checks;
        t.2 += layouts;
    }
    if checker.reports.is_empty() && layout_reports.is_empty() {
        return;
    }
    let mut lines: Vec<String> = checker
        .reports
        .iter()
        .map(|r| format!("style: {r}"))
        .collect();
    lines.extend(layout_reports);
    FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id.to_owned(), checker.mismatches, lines));
}

/// Prints the documents with mismatches and writes them to
/// `target/<suite>-verify-style.txt`; returns how many there are.
pub(crate) fn summarize(suite: &str) -> usize {
    let mut found = std::mem::take(
        &mut *FOUND
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let (docs, checks, layouts) = *TOTALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut text = format!(
        "# {suite} --verify-style: {docs} documents, {checks} incremental restyles and {layouts} incremental layouts checked, {} documents with mismatches\n",
        found.len()
    );
    for (id, n, lines) in &found {
        text.push_str(&format!("\n{id} ({n} differing elements)\n"));
        for l in lines {
            text.push_str(&format!("  {l}\n"));
        }
    }
    let path = crate::suites::workspace_root()
        .join("target")
        .join(format!("{suite}-verify-style.txt"));
    let _ = std::fs::write(&path, &text);
    for (id, n, lines) in found.iter().take(50) {
        eprintln!(
            "verify-style: {id}: {n} differing elements; {}",
            lines.first().map_or("", String::as_str)
        );
    }
    eprintln!(
        "verify-style: {docs} documents, {checks} incremental restyles, {layouts} incremental layouts checked; {} documents with mismatches (details: {})",
        found.len(),
        path.display()
    );
    let mut paint = std::mem::take(
        &mut *PAINT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if paint_enabled() {
        paint.2.sort();
        let path = crate::suites::workspace_root()
            .join("target")
            .join(format!("{suite}-verify-paint.txt"));
        let text: String = paint
            .2
            .iter()
            .map(|(id, d)| {
                format!(
                    "{id}: {d}
"
                )
            })
            .collect();
        let _ = std::fs::write(&path, text);
        for (id, d) in paint.2.iter().take(50) {
            eprintln!("verify-paint: {id}: {d}");
        }
        eprintln!(
            "verify-paint: {} documents painted with kept stacking contexts, {} contexts reused; {} documents with mismatches (details: {})",
            paint.0,
            paint.1,
            paint.2.len(),
            path.display()
        );
    }
    found.len() + paint.2.len()
}

/// Checks incremental restyles of one document.
pub(crate) struct StyleChecker<'a> {
    stylist: &'a mut Stylist,
    device: Device,
    container_sizes: HashMap<NodeId, (f32, f32)>,
    previous: Option<(u64, ComputedStyles)>,
    journal: ChangeJournal,
    /// Checks that ran an incremental restyle.
    pub(crate) checks: u64,
    /// Incremental restyles that fell back to a full one.
    pub(crate) fallbacks: u64,
    /// Differing elements, over all checks.
    pub(crate) mismatches: u64,
    /// Distinct report lines (capped).
    pub(crate) reports: Vec<String>,
}

impl<'a> StyleChecker<'a> {
    pub(crate) fn new(stylist: &'a mut Stylist, device: Device) -> Self {
        StyleChecker {
            stylist,
            device,
            container_sizes: HashMap::new(),
            previous: None,
            journal: ChangeJournal::new(),
            checks: 0,
            fallbacks: 0,
            mismatches: 0,
            reports: Vec::new(),
        }
    }

    /// Size containers' sizes to resolve with (from a layout).
    pub(crate) fn set_container_sizes(&mut self, sizes: HashMap<NodeId, (f32, f32)>) {
        self.container_sizes = sizes;
    }

    /// Restyles incrementally since the last check (if the DOM changed)
    /// and compares with a full resolve; the full styles are the start of
    /// the next check. Returns the styles a renderer would lay out with
    /// (the incremental ones when they are right, else the full ones).
    pub(crate) fn check(&mut self, dom: &Dom, document: NodeId) -> Option<ComputedStyles> {
        dom.document_element(document)?;
        let version = dom.version();
        if self.previous.as_ref().is_some_and(|(v, _)| *v == version) {
            return None;
        }
        let mut use_styles = None;
        let changes = self.journal.describe(dom, document);
        let device = self.device;
        // (Every element matched and every value computed: the style
        // sharing cache and the memos are checked too.)
        let opts = ResolveOptions {
            container_sizes: Some(&self.container_sizes),
            reference: true,
            ..ResolveOptions::default()
        };
        let full = self.stylist.resolve_with(dom, document, &device, opts);
        if self.previous.is_none() {
            // The first styles: a full resolve with the style sharing cache.
            let opts = ResolveOptions {
                container_sizes: Some(&self.container_sizes),
                ..ResolveOptions::default()
            };
            let shared = self.stylist.resolve_with(dom, document, &device, opts);
            self.checks += 1;
            let found =
                rustomium_style::verify::compare_styles(dom, document, &shared, &full, &|_| false);
            self.mismatches += found.len() as u64;
            for m in found {
                let line = format!("{m} | full resolve with style sharing");
                if self.reports.len() < MAX_REPORTS && !self.reports.contains(&line) {
                    self.reports.push(line);
                }
            }
        }
        if let Some((since, previous)) = self.previous.take() {
            let opts = ResolveOptions {
                container_sizes: Some(&self.container_sizes),
                ..ResolveOptions::default()
            };
            match self
                .stylist
                .resolve_incremental(dom, document, &device, opts, &previous, since)
            {
                Some(incremental) => {
                    self.checks += 1;
                    let found = rustomium_style::verify::compare_styles(
                        dom,
                        document,
                        &incremental,
                        &full,
                        &|_| false,
                    );
                    self.mismatches += found.len() as u64;
                    if found.is_empty() {
                        use_styles = Some(incremental);
                    }
                    for m in found {
                        let line = format!("{m} | changes: {}", changes.join("; "));
                        if self.reports.len() < MAX_REPORTS && !self.reports.contains(&line) {
                            self.reports.push(line);
                        }
                    }
                }
                None => self.fallbacks += 1,
            }
        }
        let styles = use_styles.unwrap_or_else(|| full.clone());
        self.previous = Some((version, full));
        Some(styles)
    }
}

/// Elements spread over the document (in tree order) for the mutation
/// check: elements of `<body>` (or the root) other than scripts and
/// styles.
fn mutation_targets(dom: &Dom, document: NodeId) -> Vec<NodeId> {
    let Some(root) = dom.document_element(document) else {
        return Vec::new();
    };
    let start = dom
        .children(root)
        .find(|&c| dom.element(c).is_some_and(|e| &*e.local_name == "body"))
        .unwrap_or(root);
    let all: Vec<NodeId> = dom
        .descendants(start)
        .filter(|&n| {
            n != start
                && dom.element(n).is_some_and(|e| {
                    !matches!(
                        &*e.local_name,
                        "script" | "style" | "link" | "meta" | "title" | "head"
                    )
                })
        })
        .collect();
    if all.len() <= MUTATED_ELEMENTS {
        return all;
    }
    (0..MUTATED_ELEMENTS)
        .map(|i| all[i * all.len() / MUTATED_ELEMENTS])
        .collect()
}

/// Makes a static document dynamic: for a few elements, removes and
/// re-inserts it, clears and restores its `class` and `id` attributes,
/// inserts and removes a sibling before it and a text child in it,
/// checking after each step. The document ends as it started. `after_step` runs
/// after each check with the styles to lay out with (layout
/// checks; first with `initial`).
pub(crate) fn mutate_and_check(
    checker: &mut StyleChecker<'_>,
    dom: &mut Dom,
    document: NodeId,
    after_step: &mut dyn FnMut(&Dom, &ComputedStyles, &str),
) {
    let mut step = |checker: &mut StyleChecker<'_>, dom: &Dom, what: &str| {
        if let Some(mut styles) = checker.check(dom, document) {
            // (An identity: partial box tree builds look only at what the
            // styles' journal says changed, checked against a scan.)
            styles.seal();
            after_step(dom, &styles, what);
        }
    };
    step(checker, dom, "initial");
    for n in mutation_targets(dom, document) {
        let Some(parent) = dom.parent(n) else {
            continue;
        };
        let next = dom.next_sibling(n);
        if dom.remove_child(parent, n).is_err() {
            continue;
        }
        step(checker, dom, "removal");
        if dom.insert_before(parent, n, next).is_err() {
            continue;
        }
        step(checker, dom, "insertion");
        if let Some(class) = dom
            .element(n)
            .and_then(|e| e.attribute("class"))
            .map(str::to_owned)
        {
            dom.set_attribute(n, "class", "");
            step(checker, dom, "class cleared");
            dom.set_attribute(n, "class", &class);
            step(checker, dom, "class restored");
        }
        if let Some(id) = dom
            .element(n)
            .and_then(|e| e.attribute("id"))
            .map(str::to_owned)
        {
            dom.remove_attribute(n, "id");
            step(checker, dom, "id removed");
            dom.set_attribute(n, "id", &id);
            step(checker, dom, "id restored");
        }
        // A sibling element before it (sibling combinators, `:nth-*`),
        // and a text child (`:empty`).
        let ns = dom.element(parent).and_then(|e| e.namespace.clone());
        let extra = dom.create_element(document, ns, None, "span", Vec::new());
        if dom.insert_before(parent, extra, Some(n)).is_ok() {
            step(checker, dom, "sibling inserted");
            let _ = dom.remove_child(parent, extra);
            step(checker, dom, "sibling removed");
        }
        let text = dom.create_text(document, "x");
        if dom.append_child(n, text).is_ok() {
            step(checker, dom, "text appended");
            let _ = dom.remove_child(n, text);
            step(checker, dom, "text removed");
        }
        // Its `style` attribute written as the CSSOM writes it (a change
        // of that attribute alone: values patched from the last cascade),
        // twice, then restored.
        let original = dom
            .element(n)
            .and_then(|e| e.attribute("style"))
            .map(str::to_owned);
        let base = original.clone().unwrap_or_default();
        for (what, extra) in [
            (
                "style written",
                "opacity: 0.5; left: 3px; transform: rotate(10deg); background-color: currentcolor",
            ),
            (
                "style rewritten",
                "opacity: 0.25; left: 1em; transform: translate(2px, 10%); width: 50%; margin-left: 2px",
            ),
        ] {
            write_style_attribute(dom, n, Some(&format!("{base}; {extra}")));
            step(checker, dom, what);
        }
        write_style_attribute(dom, n, original.as_deref());
        step(checker, dom, "style restored");
    }
}

/// Sets (or removes) the `style` attribute of `n` as the CSSOM does: a
/// change of that attribute alone.
fn write_style_attribute(dom: &mut Dom, n: NodeId, text: Option<&str>) {
    let Some(e) = dom.style_attribute_mut(n) else {
        return;
    };
    let at = e.attributes.iter().position(|a| &*a.local_name == "style");
    match (at, text) {
        (Some(i), Some(t)) => e.attributes[i].value = t.to_owned(),
        (Some(i), None) => {
            e.attributes.remove(i);
        }
        (None, Some(t)) => e.attributes.push(rustomium_dom::Attribute::new("style", t)),
        (None, None) => {}
    }
}
