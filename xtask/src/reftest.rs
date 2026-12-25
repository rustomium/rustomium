//! WPT CSS reftest runner (`cargo xtask reftest [filter]`).
//!
//! Every reftest (a `.html`/`.htm`/`.xht`/`.xhtml`/`.svg` file with
//! `<link rel=match|mismatch>`, in SVG as `<h:link>`) under [`DIRS`] (or,
//! with a filter, anywhere under `css/` or `svg/`) is rendered headlessly
//! through the engine
//! (HTML/XML parser → `Stylist` → layout → paint → `CpuRenderer`) into an
//! 800×600 image on a white canvas, and compared with its references
//! following <https://web-platform-tests.org/writing-tests/reftests.html>:
//!
//! - **Relations.** All `mismatch` references must differ; if there are
//!   `match` references, at least one must match (as in wptrunner, multiple
//!   match references are alternatives). A reference with references of its
//!   own forms a chain: the reference must in turn satisfy them.
//! - **Fuzzy.** `<meta name=fuzzy content="[url:]maxDifference=A-B;totalPixels=C-D">`
//!   in the test or a reference allows a range of per-channel difference and
//!   differing pixel count. Without one, images must be identical.
//! - **No scripting.** Pages are parsed with scripting off and scripts never
//!   run. `reftest-wait` pages are rendered after load when they have no
//!   `<script>`; with scripts they are reported as unimplemented (counted,
//!   never passing). Other scripted pages are rendered as if scripts did
//!   nothing, and fail if the script mattered.
//! - **Skipped** (not counted): print reftests (`-print.` / `/print/`),
//!   manual tests, testharness.js tests, references and support files.
//!
//! Pages are loaded from the WPT checkout as
//! `http://web-platform.test:8000/<path>` URLs, with their `.headers`
//! charset, `<base href>`, `<link rel=stylesheet>` (media, `@import`
//! chains), `<style>` (`@import`), `<img src/srcset>` (PNG/JPEG/GIF/WebP,
//! SVG drawn as vectors) and `@font-face` TrueType/OpenType sources (also
//! `data:` URLs). Inline `<svg>` (and `.svg` documents, parsed as XML) is
//! rendered by `rustomium-svg`.
//! Fonts come only from [`FontSource::BundledOnly`] plus `fonts/Ahem.ttf`,
//! registered as a system font, so results do not depend on the machine.
//!
//! Tests run in worker processes (see [`crate::pool`]: a crash or hang
//! costs one test, not the run), each test on its own thread with a time
//! limit ([`TIME_LIMIT`]); panics are reported as crashes (with their
//! location). With `-v`, images of failing tests are written to
//! `target/reftest-failures/`. Expectations:
//! `tests/expectations/reftest.txt`.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustomium_css_parser::{ComponentValue, Token};
use rustomium_dom::{Dom, Namespace, NodeData, NodeId, ParseOptions, parse_xml_document};
use rustomium_gfx::{Color, CpuRenderer, Image, RgbaImage};
use rustomium_layout::{IntrinsicSizes, LayoutOptions, Size};
use rustomium_paint::{ImageProvider, PaintOptions};
use rustomium_renderer::{encoding, image_decode, srcset};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_style::media::{MediaContext, MediaQueryList};
use rustomium_style::stylesheet::{FontFaceRule, FontFaceSource, Origin, Stylesheet};
use rustomium_text::{FontContext, FontSource};
use rustomium_url::Url;

use crate::report::{self, Options, Outcome};
use crate::suites::{self, WPT, workspace_root};

/// Directories run by default, recursively: every reftest in `css/` and
/// `svg/` (including proposals such as `css/css-grid/grid-lanes`), and the
/// Canvas 2D reftests. Not run, everywhere: [`SKIP_DIRS`], print reftests
/// (`-print.`), manual tests, testharness.js tests and references.
const DIRS: &[&str] = &[
    "css",
    "svg",
    // Canvas 2D reftests (drawing compared with static references).
    "html/canvas/element",
];

/// Searched (instead of [`DIRS`]) when a filter is given.
const FILTER_ROOTS: &[&str] = &["css", "svg", "html/canvas/element"];

const ORIGIN: &str = "http://web-platform.test:8000";

/// The WPT reftest viewport.
const WIDTH: u32 = 800;
const HEIGHT: u32 = 600;

/// Wall-clock limit for one test (its references included).
const TIME_LIMIT: Duration = Duration::from_secs(30);

/// Deepest reference chain followed.
const MAX_CHAIN: usize = 4;
/// Deepest `@import` chain followed.
const MAX_IMPORT_DEPTH: usize = 8;

/// Directories never searched for tests: support files and references,
/// tooling, print reftests (need paged media output) and crash tests (no
/// reference to compare with).
const SKIP_DIRS: &[&str] = &[
    "support",
    "reference",
    "references",
    "resources",
    "tools",
    "print",
    "crashtests",
];

#[derive(Debug)]
struct Job {
    /// Path relative to the WPT root, e.g. `css/CSS2/floats/floats-001.xht`.
    id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    Match,
    Mismatch,
}

impl Relation {
    fn symbol(self) -> &'static str {
        match self {
            Relation::Match => "==",
            Relation::Mismatch => "!=",
        }
    }
}

/// A `<meta name=fuzzy>` annotation.
#[derive(Debug, Clone, PartialEq)]
struct Fuzzy {
    /// The resolved URL of the reference it applies to (`None`: all).
    url: Option<String>,
    max_difference: (u8, u8),
    total_pixels: (u64, u64),
}

impl Fuzzy {
    const EXACT: Fuzzy = Fuzzy {
        url: None,
        max_difference: (0, 0),
        total_pixels: (0, 0),
    };

    /// Whether two screenshots count as equal (wptrunner's rule).
    fn allows(&self, max_diff: u8, pixels: u64) -> bool {
        (pixels == 0 && self.total_pixels.0 == 0)
            || (max_diff == 0 && self.max_difference.0 == 0)
            || ((self.max_difference.0..=self.max_difference.1).contains(&max_diff)
                && (self.total_pixels.0..=self.total_pixels.1).contains(&pixels))
    }

    fn describe(&self) -> String {
        if *self == Fuzzy::EXACT {
            "exact".into()
        } else {
            format!(
                "fuzzy maxDifference={}-{};totalPixels={}-{}",
                self.max_difference.0,
                self.max_difference.1,
                self.total_pixels.0,
                self.total_pixels.1
            )
        }
    }
}

/// Parses `[url:]maxDifference=A[-B];totalPixels=C[-D]` (names optional).
fn parse_fuzzy(content: &str, base: &Url) -> Option<Fuzzy> {
    let (url, values) = match content.rsplit_once(':') {
        Some((u, v)) if !u.trim().is_empty() => {
            (Some(base.join(u.trim()).ok()?.without_fragment().href()), v)
        }
        _ => (None, content),
    };
    fn range<T: std::str::FromStr + Copy>(s: &str) -> Option<(T, T)> {
        match s.split_once('-') {
            Some((a, b)) => Some((a.trim().parse().ok()?, b.trim().parse().ok()?)),
            None => {
                let v = s.trim().parse().ok()?;
                Some((v, v))
            }
        }
    }
    let mut max_difference = None;
    let mut total_pixels = None;
    for (i, part) in values.split(';').map(str::trim).enumerate() {
        let (name, value) = match part.split_once('=') {
            Some((n, v)) => (n.trim(), v),
            None if i == 0 => ("maxDifference", part),
            None => ("totalPixels", part),
        };
        match name {
            "maxDifference" => max_difference = Some(range::<u8>(value)?),
            "totalPixels" => total_pixels = Some(range::<u64>(value)?),
            _ => return None,
        }
    }
    Some(Fuzzy {
        url,
        max_difference: max_difference?,
        total_pixels: total_pixels?,
    })
}

/// A rendered document and its reftest metadata.
#[derive(Debug)]
struct Page {
    image: Arc<RgbaImage>,
    /// Resolved reference URLs.
    refs: Vec<(String, Relation)>,
    fuzzy: Vec<Fuzzy>,
    /// `reftest-wait` on a page with scripts: needs JavaScript.
    needs_script: bool,
}

/// State shared by all tests.
#[derive(Debug)]
struct Ctx {
    root: PathBuf,
    ahem: Vec<u8>,
    /// Rendered references by URL (many tests share references). Images
    /// are run-length encoded: they are mostly flat colour, and thousands
    /// of raw 800×600 screenshots would not fit in memory.
    pages: Mutex<HashMap<String, Arc<Result<CachedPage, String>>>>,
    /// Where failure images go (`-v`).
    failures_dir: Option<PathBuf>,
}

/// Why a check did not pass.
#[derive(Debug)]
enum Failure {
    Fail {
        message: String,
        images: Option<(Arc<RgbaImage>, Arc<RgbaImage>)>,
    },
    Unsupported,
}

impl Failure {
    fn fail(message: String) -> Self {
        Failure::Fail {
            message,
            images: None,
        }
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--worker") {
        return worker(args.iter().any(|a| a == "-v" || a == "--verbose"));
    }
    let opts = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask reftest: {e}");
            return ExitCode::FAILURE;
        }
    };
    if opts.verify_style {
        crate::stylecheck::enable();
    }
    let root = match suites::require(&WPT) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xtask reftest: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ahem = match std::fs::read(root.join("fonts").join("Ahem.ttf")) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "xtask reftest: cannot read fonts/Ahem.ttf: {e}; run `cargo xtask fetch wpt`"
            );
            return ExitCode::FAILURE;
        }
    };

    let start = Instant::now();
    let mut jobs = Vec::new();
    let roots: Vec<&str> = if opts.filter.is_some() {
        FILTER_ROOTS.to_vec()
    } else {
        DIRS.to_vec()
    };
    for dir in roots {
        if let Err(e) = collect(&root, dir, &opts, &mut jobs) {
            eprintln!("xtask reftest: {e}");
            return ExitCode::FAILURE;
        }
    }
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
    jobs.dedup_by(|a, b| a.id == b.id);

    let failures_dir = opts
        .verbose
        .then(|| workspace_root().join("target").join("reftest-failures"));
    if let Some(dir) = &failures_dir {
        // Stale images from earlier runs would be misleading.
        let _ = std::fs::remove_dir_all(dir);
    }
    let ctx = Arc::new(Ctx {
        root,
        ahem,
        pages: Mutex::new(HashMap::new()),
        failures_dir,
    });

    eprintln!(
        "xtask reftest: running {} reftests (found in {:.1}s)",
        jobs.len(),
        start.elapsed().as_secs_f64()
    );
    let outcomes = if opts.verify_style {
        // The style checker's records are process-global: in process,
        // without crash isolation.
        report::run_parallel(&jobs, |job| run_with_limit(&ctx, job).0)
    } else {
        run_isolated(&jobs, opts.verbose)
    };
    let seconds = start.elapsed().as_secs_f64();
    eprintln!("xtask reftest: finished in {seconds:.1}s");

    let ids: Vec<String> = jobs.into_iter().map(|j| j.id).collect();
    write_directory_summary(&ids, &outcomes);
    let run = report::Run {
        name: "reftest",
        command: "cargo xtask reftest",
        sources: &[&WPT],
    };
    report_uniform_passes();
    let crashed = report::write_crashes("reftest", &ids, &outcomes);
    let mut extra = report::area_report("reftest", &ids, &outcomes);
    extra["crashed_tests"] = crashed.into();
    extra["seconds"] = seconds.round().into();
    let code = report::finish_with(&run, &ids, &outcomes, &opts, extra);
    if opts.verify_style && crate::stylecheck::summarize("reftest") > 0 {
        return ExitCode::FAILURE;
    }
    code
}

/// The worker process side of [`run_isolated`] (`xtask reftest --worker`):
/// runs the tests it is sent with a reference cache of its own.
fn worker(verbose: bool) -> ExitCode {
    let root = match suites::require(&WPT) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xtask reftest: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ahem = match std::fs::read(root.join("fonts").join("Ahem.ttf")) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("xtask reftest: cannot read fonts/Ahem.ttf: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ctx = Arc::new(Ctx {
        root,
        ahem,
        pages: Mutex::new(HashMap::new()),
        failures_dir: verbose.then(|| workspace_root().join("target").join("reftest-failures")),
    });
    crate::pool::serve(
        move |job| {
            let id = job.as_str().unwrap_or("").to_owned();
            let (outcome, timed_out) = run_with_limit(&ctx, &Job { id: id.clone() });
            let uniform = take_uniform_pass(&id);
            // A timed-out test thread cannot be stopped: the worker exits
            // and a fresh one continues.
            (
                serde_json::json!({ "outcome": report::outcome_to_json(&outcome), "uniform": uniform }),
                timed_out,
            )
        },
        |_, panic| serde_json::json!({ "outcome": ["crash", format!("panic: {panic}")] }),
    )
}

/// Runs `jobs` in worker processes (crash and hang isolation, see
/// [`crate::pool`]). Neighbouring tests go to the same worker in chunks,
/// so they share its reference cache.
fn run_isolated(jobs: &[Job], verbose: bool) -> Vec<Outcome> {
    let payloads: Vec<serde_json::Value> = jobs.iter().map(|j| j.id.clone().into()).collect();
    let mut args = vec!["reftest".to_owned(), "--worker".to_owned()];
    if verbose {
        args.push("-v".to_owned());
    }
    let deadline = |_| TIME_LIMIT + Duration::from_secs(60);
    let label = |i: usize| jobs[i].id.clone();
    let results = crate::pool::run(
        &args,
        &payloads,
        crate::pool::worker_count(),
        16,
        &deadline,
        &label,
    );
    results
        .into_iter()
        .zip(jobs)
        .map(|(r, job)| match r {
            crate::pool::JobResult::Done(v) => {
                if v["uniform"].as_bool() == Some(true) {
                    record_uniform_pass(&job.id);
                }
                report::outcome_from_json(&v["outcome"])
            }
            crate::pool::JobResult::Died(m) => Outcome::Crash(m),
            crate::pool::JobResult::Killed(m) => Outcome::Fail(m),
        })
        .collect()
}

/// Finds reftests under `dir` (relative to the WPT root), recursively:
/// candidates by name, then their contents are checked on all cores.
fn collect(root: &Path, dir: &str, opts: &Options, jobs: &mut Vec<Job>) -> Result<(), String> {
    let mut candidates = Vec::new();
    candidates_in(root, dir, opts, &mut candidates)?;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let keep: Vec<std::sync::atomic::AtomicBool> = candidates
        .iter()
        .map(|_| std::sync::atomic::AtomicBool::new(false))
        .collect();
    std::thread::scope(|s| {
        for _ in 0..crate::pool::worker_count() {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((path, _)) = candidates.get(i) else {
                        break;
                    };
                    let Ok(bytes) = std::fs::read(path) else {
                        continue;
                    };
                    let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                    if !text.contains("testharness.js") && has_reference_link(&text) {
                        keep[i].store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    for ((_, rel), k) in candidates.into_iter().zip(keep) {
        if k.into_inner() {
            jobs.push(Job { id: rel });
        }
    }
    Ok(())
}

/// The files under `dir` that may be reftests (by name): (path, id).
fn candidates_in(
    root: &Path,
    dir: &str,
    opts: &Options,
    out: &mut Vec<(PathBuf, String)>,
) -> Result<(), String> {
    let full = root.join(dir);
    let mut entries: Vec<(PathBuf, bool)> = std::fs::read_dir(&full)
        .map_err(|e| format!("cannot read {}: {e}", full.display()))?
        .flatten()
        .map(|e| (e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
        .collect();
    entries.sort();
    for (path, is_dir) in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let rel = format!("{dir}/{name}");
        if is_dir {
            if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                candidates_in(root, &rel, opts, out)?;
            }
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let is_page = [".html", ".htm", ".xht", ".xhtml", ".svg"]
            .iter()
            .any(|ext| lower.ends_with(ext));
        let is_ref_name = lower.contains("-ref.")
            || lower.contains("-ref-")
            || lower.starts_with("ref-")
            || lower.contains("-notref")
            || lower.contains("-noref");
        if !is_page
            || is_ref_name
            || lower.contains("-manual")
            || lower.contains("-print.")
            || !opts.matches(&rel)
        {
            continue;
        }
        out.push((path, rel));
    }
    Ok(())
}

/// A cheap textual check for `rel=match` / `rel=mismatch` (lowercased input).
fn has_reference_link(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(i) = rest.find("rel") {
        let after = rest[i + 3..].trim_start();
        if let Some(v) = after.strip_prefix('=') {
            let v = v.trim_start().trim_start_matches(['"', '\'']);
            if v.starts_with("match") || v.starts_with("mismatch") {
                return true;
            }
        }
        rest = &rest[i + 3..];
    }
    false
}

/// Runs one test on its own thread, giving up after [`TIME_LIMIT`] (the
/// flag is set then: the thread is still running).
fn run_with_limit(ctx: &Arc<Ctx>, job: &Job) -> (Outcome, bool) {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    let id = job.id.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("reftest {id}"))
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let outcome =
                catch_unwind(AssertUnwindSafe(|| run_test(&ctx, &id))).unwrap_or_else(|p| {
                    Outcome::Crash(
                        crate::pool::take_last_panic().unwrap_or_else(|| panic_message(&*p)),
                    )
                });
            let _ = tx.send(outcome);
        });
    if let Err(e) = spawned {
        return (
            Outcome::Crash(format!("cannot spawn test thread: {e}")),
            false,
        );
    }
    match rx.recv_timeout(TIME_LIMIT) {
        Ok(outcome) => (outcome, false),
        // The thread is left running; it cannot be stopped from outside.
        Err(mpsc::RecvTimeoutError::Timeout) => (
            Outcome::Fail(format!("timed out after {}s", TIME_LIMIT.as_secs())),
            true,
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => (
            Outcome::Crash("test thread exited without a result".into()),
            false,
        ),
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic with non-string payload".into())
}

fn run_test(ctx: &Ctx, id: &str) -> Outcome {
    let url = format!("{ORIGIN}/{id}");
    let page = ctx.load_page(&url);
    let page = match &page {
        Ok(p) => p,
        Err(e) => return Outcome::Fail(format!("cannot load test: {e}")),
    };
    if page.needs_script {
        return Outcome::Unimplemented;
    }
    if page.refs.is_empty() {
        return Outcome::Fail("no usable rel=match/mismatch reference".into());
    }
    match check_refs(ctx, &url, page, &mut vec![url.clone()]) {
        Ok(()) => {
            if is_uniform(&page.image) {
                record_uniform_pass(id);
            }
            Outcome::Pass
        }
        Err(Failure::Unsupported) => Outcome::Unimplemented,
        Err(Failure::Fail { message, images }) => {
            if let (Some(dir), Some((a, b))) = (&ctx.failures_dir, images) {
                save_failure(dir, id, &a, &b);
            }
            Outcome::Fail(message)
        }
    }
}

/// Passing tests whose rendering is a single colour. A test and its reference
/// can both come out blank when something fails to load (a font, a sheet),
/// which would pass without testing anything; some tests are legitimately
/// "nothing visible", so these are reported for review, not failed.
static UNIFORM_PASSES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn is_uniform(image: &RgbaImage) -> bool {
    let (pixels, _) = image.data.as_chunks::<4>();
    let Some(first) = pixels.first() else {
        return true;
    };
    pixels.iter().all(|p| p == first)
}

fn record_uniform_pass(id: &str) {
    if let Ok(mut v) = UNIFORM_PASSES.lock() {
        v.push(id.to_owned());
    }
}

/// Whether `id` was recorded as a uniform pass (in a worker process),
/// forgetting it.
fn take_uniform_pass(id: &str) -> bool {
    let Ok(mut v) = UNIFORM_PASSES.lock() else {
        return false;
    };
    let before = v.len();
    v.retain(|x| x != id);
    v.len() != before
}

/// Prints and writes (to `target/conformance/reftest-blank-passes.txt`) the
/// passing tests that rendered a single-colour page.
fn report_uniform_passes() {
    let mut ids = UNIFORM_PASSES.lock().map(|v| v.clone()).unwrap_or_default();
    ids.sort();
    let path = crate::suites::workspace_root()
        .join("target")
        .join("conformance")
        .join("reftest-blank-passes.txt");
    let _ = std::fs::write(&path, ids.join("\n") + "\n");
    eprintln!(
        "xtask: {} passing tests rendered a single-colour page (review list: {})",
        ids.len(),
        path.display()
    );
}

/// Checks the references of `page` (at `url`): every mismatch must hold
/// and, if there are match references, at least one must.
/// `chain` holds the URLs from the test down to `page` (inclusive).
fn check_refs(ctx: &Ctx, url: &str, page: &Page, chain: &mut Vec<String>) -> Result<(), Failure> {
    let mut first_match_failure = None;
    let mut any_match = false;
    let mut has_match = false;
    for (ref_url, relation) in &page.refs {
        // A reference that points back into the chain (references of
        // references often link to each other) adds nothing.
        if chain.iter().any(|u| u == ref_url) {
            continue;
        }
        let result = check_pair(ctx, page, ref_url, *relation, chain);
        match relation {
            Relation::Match => {
                has_match = true;
                match result {
                    Ok(()) => {
                        any_match = true;
                        break;
                    }
                    Err(f) => {
                        first_match_failure.get_or_insert(f);
                    }
                }
            }
            Relation::Mismatch => result?,
        }
    }
    if has_match && !any_match {
        return Err(first_match_failure
            .unwrap_or_else(|| Failure::fail(format!("{url}: no match reference passed"))));
    }
    Ok(())
}

fn check_pair(
    ctx: &Ctx,
    page: &Page,
    ref_url: &str,
    relation: Relation,
    chain: &mut Vec<String>,
) -> Result<(), Failure> {
    let short = ref_url.strip_prefix(ORIGIN).unwrap_or(ref_url);
    if chain.len() > MAX_CHAIN {
        return Err(Failure::fail(format!(
            "reference chain too deep at {short}"
        )));
    }
    let reference = ctx.reference(ref_url);
    let reference = match &reference {
        Ok(r) => r,
        Err(e) => return Err(Failure::fail(format!("cannot load reference {short}: {e}"))),
    };
    if reference.needs_script {
        return Err(Failure::Unsupported);
    }
    let diff = page
        .image
        .compare(&reference.image, 0)
        .expect("all screenshots have the viewport size");
    let fuzzy = page
        .fuzzy
        .iter()
        .find(|f| f.url.as_deref() == Some(ref_url))
        .or_else(|| page.fuzzy.iter().find(|f| f.url.is_none()))
        .or_else(|| reference.fuzzy.iter().find(|f| f.url.is_none()))
        .unwrap_or(&Fuzzy::EXACT);
    let equal = fuzzy.allows(diff.max_channel_diff, diff.differing_pixels);
    let ok = match relation {
        Relation::Match => equal,
        Relation::Mismatch => !equal,
    };
    if !ok {
        let message = match relation {
            Relation::Match => format!(
                "== {short}: {} pixels differ, max channel difference {} ({})",
                diff.differing_pixels,
                diff.max_channel_diff,
                fuzzy.describe()
            ),
            Relation::Mismatch => format!(
                "!= {short}: rendered equal ({} pixels differ, max channel difference {}; {})",
                diff.differing_pixels,
                diff.max_channel_diff,
                fuzzy.describe()
            ),
        };
        return Err(Failure::Fail {
            message,
            images: Some((page.image.clone(), reference.image.clone())),
        });
    }
    if !reference.refs.is_empty() {
        chain.push(ref_url.to_owned());
        let result = check_refs(ctx, ref_url, reference, chain);
        chain.pop();
        result.map_err(|f| match f {
            Failure::Fail { message, images } => Failure::Fail {
                message: format!("{} {short}, then {message}", relation.symbol()),
                images,
            },
            other => other,
        })?;
    }
    Ok(())
}

fn save_failure(dir: &Path, id: &str, test: &RgbaImage, reference: &RgbaImage) {
    let stem = id.replace(['/', '\\'], "__");
    let mut diff = RgbaImage::new(test.width, test.height);
    for ((d, a), b) in diff
        .data
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(test.data.as_chunks::<4>().0)
        .zip(reference.data.as_chunks::<4>().0)
    {
        *d = if a == b {
            // Faded copy of the test for orientation.
            let l = ((u16::from(a[0]) + u16::from(a[1]) + u16::from(a[2])) / 3) as u8;
            let l = 192 + l / 4;
            [l, l, l, 255]
        } else {
            [255, 0, 0, 255]
        };
    }
    let written = std::fs::create_dir_all(dir).is_ok()
        && test.save_png(dir.join(format!("{stem}-test.png"))).is_ok()
        && reference
            .save_png(dir.join(format!("{stem}-ref.png")))
            .is_ok()
        && diff.save_png(dir.join(format!("{stem}-diff.png"))).is_ok();
    if !written {
        eprintln!("xtask reftest: cannot write failure images for {id}");
    }
}

/// Writes `target/conformance/reftest-directories.json` (pass counts by
/// area; the printed tables come from [`report::area_report`]).
fn write_directory_summary(ids: &[String], outcomes: &[Outcome]) {
    let mut dirs: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (id, outcome) in ids.iter().zip(outcomes) {
        let e = dirs.entry(report::area_of(id)).or_default();
        e.1 += 1;
        if matches!(outcome, Outcome::Pass) {
            e.0 += 1;
        }
    }
    let mut json = serde_json::Map::new();
    for (dir, (pass, total)) in &dirs {
        json.insert(
            dir.clone(),
            serde_json::json!({ "passed": pass, "total": total }),
        );
    }
    let out = workspace_root().join("target").join("conformance");
    let written = std::fs::create_dir_all(&out).and_then(|()| {
        std::fs::write(
            out.join("reftest-directories.json"),
            serde_json::to_string_pretty(&json).expect("summary serializes"),
        )
    });
    if let Err(e) = written {
        eprintln!("xtask reftest: cannot write directory summary: {e}");
    }
}

/// A [`Page`] with a run-length encoded image.
#[derive(Debug)]
struct CachedPage {
    runs: Vec<(u32, [u8; 4])>,
    refs: Vec<(String, Relation)>,
    fuzzy: Vec<Fuzzy>,
    needs_script: bool,
}

impl CachedPage {
    fn new(page: &Page) -> Self {
        let mut runs: Vec<(u32, [u8; 4])> = Vec::new();
        for px in page.image.data.as_chunks::<4>().0 {
            match runs.last_mut() {
                Some((n, last)) if last == px => *n += 1,
                _ => runs.push((1, *px)),
            }
        }
        CachedPage {
            runs,
            refs: page.refs.clone(),
            fuzzy: page.fuzzy.clone(),
            needs_script: page.needs_script,
        }
    }

    fn page(&self) -> Page {
        let mut image = RgbaImage::new(WIDTH, HEIGHT);
        image.data.clear();
        for (n, px) in &self.runs {
            for _ in 0..*n {
                image.data.extend_from_slice(px);
            }
        }
        Page {
            image: Arc::new(image),
            refs: self.refs.clone(),
            fuzzy: self.fuzzy.clone(),
            needs_script: self.needs_script,
        }
    }
}

impl Ctx {
    /// The rendered reference at `url`, from the cache or freshly loaded.
    fn reference(&self, url: &str) -> Result<Page, String> {
        let cached = self
            .pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(url)
            .cloned();
        if let Some(c) = cached {
            return match &*c {
                Ok(p) => Ok(p.page()),
                Err(e) => Err(e.clone()),
            };
        }
        let page = self.load_page(url);
        let cached = Arc::new(page.as_ref().map(CachedPage::new).map_err(Clone::clone));
        self.pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(url.to_owned(), cached);
        page
    }

    /// The checkout file for an `ORIGIN` URL.
    fn local_path(&self, url: &str) -> Option<PathBuf> {
        let rest = url.strip_prefix(ORIGIN)?;
        let rest = rest.split(['?', '#']).next()?;
        let mut path = self.root.clone();
        for seg in rest.split('/').filter(|s| !s.is_empty()) {
            let seg = percent_decode(seg);
            if seg == ".." {
                path.pop();
            } else if seg != "." {
                path.push(seg);
            }
        }
        path.starts_with(&self.root).then_some(path)
    }

    /// Fetches a subresource: its bytes and `Content-Type` charset.
    fn fetch(&self, url: &Url) -> Option<(Vec<u8>, Option<String>)> {
        if url.scheme() == "data" {
            return rustomium_net::data_url::process(url).map(|d| (d.body, None));
        }
        let path = self.local_path(&url.href())?;
        let bytes = std::fs::read(&path).ok()?;
        Some((bytes, header_charset(&path)))
    }

    fn load_page(&self, url: &str) -> Result<Page, String> {
        let doc_url = Url::parse(url).map_err(|_| format!("bad URL {url}"))?;
        let path = self
            .local_path(url)
            .ok_or_else(|| format!("{url} is outside the checkout"))?;
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {url}: {e}"))?;
        let lower = path.to_string_lossy().to_ascii_lowercase();
        let charset = header_charset(&path);
        let svg_doc = lower.ends_with(".svg");
        let xml = [".xht", ".xhtml", ".xml", ".svg"]
            .iter()
            .any(|e| lower.ends_with(e));
        let (mut dom, document, doc_encoding) = if xml {
            let enc = encoding::bom(&bytes).unwrap_or(encoding_rs::UTF_8);
            let (text, _, _) = enc.decode(&bytes);
            let text = expand_xhtml_entities(&text);
            let mut dom = Dom::new();
            let content_type = if svg_doc {
                "image/svg+xml"
            } else {
                "application/xhtml+xml"
            };
            let (document, error) = parse_xml_document(&mut dom, &text, content_type);
            if let Some(e) = error {
                return Err(format!("XML parse error: {e}"));
            }
            (dom, document, enc)
        } else {
            let head = &bytes[..bytes.len().min(1024)];
            let sniffed = encoding::sniff_html(head, charset.as_deref());
            let text = encoding::StreamDecoder::new(sniffed.encoding).decode(&bytes, true);
            let (dom, document) = Dom::parse_html(
                &text,
                ParseOptions {
                    scripting: false,
                    ..ParseOptions::default()
                },
            );
            (dom, document, sniffed.encoding)
        };

        let device = Device {
            viewport_width: WIDTH as f32,
            viewport_height: HEIGHT as f32,
            device_pixel_ratio: 1.0,
            color_scheme: ColorScheme::Light,
        };
        let media = MediaContext {
            device,
            scripting: false,
            screen: None,
            print: false,
        };

        // Metadata and subresources, in document order.
        let mut base = doc_url.clone();
        let mut base_set = false;
        let mut refs = Vec::new();
        let mut fuzzy = Vec::new();
        let mut wait = false;
        let mut scripted = false;
        let mut stylist = Stylist::new();
        let mut faces: Vec<(FontFaceRule, Url)> = Vec::new();
        let mut images: HashMap<NodeId, (Image, Size)> = HashMap::new();
        // SVG images with only a `viewBox`: natural ratio, no natural size.
        let mut ratio_only: HashMap<NodeId, f32> = HashMap::new();
        if let Some(root) = dom.document_element(document)
            && let Some(class) = dom.element(root).and_then(|e| e.attribute("class"))
        {
            wait = class.split_ascii_whitespace().any(|c| c == "reftest-wait");
        }
        let nodes: Vec<NodeId> = dom.descendants(document).collect();
        for n in nodes {
            let Some(e) = dom.element(n) else { continue };
            if e.namespace != Some(Namespace::Html) && e.namespace != Some(Namespace::Svg) {
                continue;
            }
            match &*e.local_name {
                "script" => scripted = true,
                "base" if !base_set => {
                    if let Some(href) = e.attribute("href") {
                        base_set = true;
                        if let Ok(u) = doc_url.join(href.trim()) {
                            base = u;
                        }
                    }
                }
                "meta" => {
                    if e.attribute("name")
                        .is_some_and(|v| v.eq_ignore_ascii_case("fuzzy"))
                        && let Some(f) = e.attribute("content").and_then(|c| parse_fuzzy(c, &base))
                    {
                        fuzzy.push(f);
                    }
                }
                "link" => {
                    let rel = e.attribute("rel").unwrap_or("").to_ascii_lowercase();
                    let has = |t: &str| rel.split_ascii_whitespace().any(|r| r == t);
                    let href = e.attribute("href").map(str::trim).unwrap_or("");
                    if href.is_empty() {
                        continue;
                    }
                    let relation = if has("match") {
                        Some(Relation::Match)
                    } else if has("mismatch") {
                        Some(Relation::Mismatch)
                    } else {
                        None
                    };
                    if let Some(relation) = relation {
                        if let Ok(u) = base.join(href) {
                            refs.push((u.without_fragment().href(), relation));
                        }
                        continue;
                    }
                    let css_type = e
                        .attribute("type")
                        .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("text/css"));
                    let media_ok = e
                        .attribute("media")
                        .is_none_or(|m| MediaQueryList::parse_str(m).evaluate(&media));
                    if !has("stylesheet") || has("alternate") || !css_type || !media_ok {
                        continue;
                    }
                    let Ok(u) = base.join(href) else { continue };
                    let Some((bytes, cs)) = self.fetch(&u) else {
                        continue;
                    };
                    let text =
                        encoding::decode_stylesheet(&bytes, cs.as_deref(), Some(doc_encoding));
                    let sheet = self.load_sheet(&text, &u, 0, doc_encoding, &media, &mut faces);
                    stylist.set_external_stylesheet_parsed(n, Arc::new(sheet));
                }
                "style" => {
                    if let Some(t) = e.attribute("type")
                        && !t.is_empty()
                        && !t.eq_ignore_ascii_case("text/css")
                    {
                        continue;
                    }
                    // The same text the stylist reads for the element.
                    let text: String = dom
                        .children(n)
                        .filter_map(|c| {
                            dom.character_data(c)
                                .filter(|_| matches!(dom.data(c), NodeData::Text(_)))
                        })
                        .collect();
                    let sheet = self.load_sheet(&text, &base, 0, doc_encoding, &media, &mut faces);
                    stylist.set_style_element_sheet(&text, Arc::new(sheet));
                }
                "img" if e.namespace == Some(Namespace::Html) => {
                    let candidates = e
                        .attribute("srcset")
                        .map(srcset::parse_srcset)
                        .unwrap_or_default();
                    let Some(sel) =
                        srcset::select(&candidates, e.attribute("src"), 1.0, device.viewport_width)
                    else {
                        continue;
                    };
                    let Ok(u) = base.join(sel.url.trim()) else {
                        continue;
                    };
                    let Some((bytes, _)) = self.fetch(&u) else {
                        continue;
                    };
                    let Some((decoded, ratio)) = image_decode::decode_image(&bytes).ok() else {
                        continue;
                    };
                    if let Some(r) = ratio {
                        ratio_only.insert(n, r);
                    }
                    let d = if sel.density > 0.0 { sel.density } else { 1.0 };
                    let size = Size::new(decoded.width() as f32 / d, decoded.height() as f32 / d);
                    images.insert(n, (decoded, size));
                }
                _ => {}
            }
        }

        if wait && scripted {
            return Ok(Page {
                image: Arc::new(RgbaImage::new(WIDTH, HEIGHT)),
                refs,
                fuzzy,
                needs_script: true,
            });
        }

        let mut fonts = FontContext::new(FontSource::BundledOnly);
        fonts
            .register_font(self.ahem.as_slice())
            .map_err(|e| format!("cannot register Ahem: {e}"))?;
        for (face, sheet_base) in &faces {
            self.register_face(&mut fonts, face, sheet_base);
        }

        // Animations run on a document timeline at time 0 (as when a
        // browser takes the screenshot right after load).
        // Container queries: restyle and relayout while the size
        // containers' sizes change (as the renderer does).
        let mut container_sizes: HashMap<NodeId, (f32, f32)> = HashMap::new();
        let mut passes = 0;
        let (styles, tree) = loop {
            let timeline = std::cell::RefCell::new(rustomium_style::timeline::Timeline::new());
            let styles = stylist.resolve_with(
                &dom,
                document,
                &device,
                rustomium_style::ResolveOptions {
                    timeline: Some(&timeline),
                    container_sizes: Some(&container_sizes),
                    ..rustomium_style::ResolveOptions::default()
                },
            );
            // Form controls are drawn by the engine, as in the browser.
            let mut widgets = HashMap::new();
            for n in dom.descendants(document) {
                if let Some(w) = rustomium_forms::widget::widget_for(&dom, n)
                    && let Some(es) =
                        rustomium_style::computed::StyleLookup::element_styles(&styles, n)
                {
                    let m = rustomium_forms::widget::measure(&dom, n, w, &es.primary, &mut fonts);
                    widgets.insert(
                        n,
                        rustomium_layout::WidgetSize {
                            size: Size::new(m.width, m.height),
                            baseline: m.baseline,
                        },
                    );
                }
            }
            let sizes = ImageSizes(&images, &widgets, &ratio_only);
            let tree = rustomium_layout::layout_with_options(
                &dom,
                document,
                &styles,
                &mut fonts,
                LayoutOptions {
                    viewport: Size::new(WIDTH as f32, HEIGHT as f32),
                    intrinsic_sizes: Some(&sizes),
                },
            );
            passes += 1;
            let measured = rustomium_layout::container_sizes(&tree);
            if measured == container_sizes || passes >= 4 {
                break (styles, tree);
            }
            container_sizes = measured;
        };
        // CSS images (backgrounds, masks) used by the rendered boxes.
        let mut css_images: HashMap<Arc<str>, Image> = HashMap::new();
        for u in rustomium_paint::css_image_urls(&tree) {
            let Ok(abs) = base.join(u.trim()) else {
                continue;
            };
            if let Some((decoded, _)) = self
                .fetch(&abs)
                .and_then(|(bytes, _)| image_decode::decode_image(&bytes).ok())
            {
                css_images.insert(u, decoded);
            }
        }
        let painter = Widgets {
            dom: &dom,
            fonts: std::cell::RefCell::new(fonts),
        };
        let ids = rustomium_svg::IdMap::build(&dom, document);
        let svg_loader = SvgImages(&css_images, &base);
        let provider = Images {
            images: &images,
            css_images: &css_images,
            dom: &dom,
            styles: &styles,
            ids: &ids,
            fonts: &painter.fonts,
            loader: &svg_loader,
        };
        let options = PaintOptions {
            images: Some(&provider),
            widgets: Some(&painter),
            device_scale: 1.0,
            skip_backgrounds: false,
        };
        let list = rustomium_paint::paint_with_options(&tree, options);
        if crate::stylecheck::paint_enabled() {
            crate::stylecheck::check_paint(url, &tree, options);
        }
        let bg = tree.canvas_background;
        let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let a = bg.a.clamp(0.0, 1.0);
        // The canvas colour over the white page background.
        let mix = |c: f32| ch(c * a + (1.0 - a));
        let background = Color::rgba(mix(bg.r), mix(bg.g), mix(bg.b), 255);
        let image = CpuRenderer::deterministic().render(&list, WIDTH, HEIGHT, 1.0, background);
        if crate::stylecheck::enabled() {
            let mut fonts = painter.fonts.into_inner();
            verify_page(
                url,
                &mut dom,
                document,
                &mut stylist,
                device,
                &container_sizes,
                &images,
                &ratio_only,
                &mut fonts,
            );
        }
        Ok(Page {
            image: Arc::new(image),
            refs,
            fuzzy,
            needs_script: false,
        })
    }

    /// Parses a stylesheet and loads its `@import`s; collects `@font-face`
    /// rules with the URL their sources resolve against.
    fn load_sheet(
        &self,
        text: &str,
        base: &Url,
        depth: usize,
        env: &'static encoding_rs::Encoding,
        media: &MediaContext,
        faces: &mut Vec<(FontFaceRule, Url)>,
    ) -> Stylesheet {
        let mut sheet = Stylesheet::parse(text, Origin::Author, Some(&base.href()));
        if depth < MAX_IMPORT_DEPTH {
            let imports: Vec<(usize, Url, Option<Arc<str>>)> = sheet
                .imports
                .iter()
                .enumerate()
                .filter(|(_, i)| i.supports && i.media.evaluate(media))
                .filter_map(|(index, i)| {
                    let url = base.join(i.source.url.trim()).ok()?;
                    Some((index, url, i.source.modifiers.integrity.clone()))
                })
                .collect();
            for (index, url, integrity) in imports {
                let Some((bytes, cs)) = self.fetch(&url) else {
                    continue;
                };
                let integrity = integrity.as_deref().unwrap_or_default();
                if !rustomium_bindings::integrity::matches(integrity, &bytes) {
                    continue;
                }
                let text = encoding::decode_stylesheet(&bytes, cs.as_deref(), Some(env));
                let child = self.load_sheet(&text, &url, depth + 1, env, media, faces);
                sheet.set_import(index, Arc::new(child));
            }
        }
        faces.extend(sheet.font_faces.iter().map(|f| (f.clone(), base.clone())));
        sheet
    }

    /// Registers the first loadable source of an `@font-face` rule.
    fn register_face(&self, fonts: &mut FontContext, face: &FontFaceRule, base: &Url) {
        register_font_face(
            fonts,
            face,
            base,
            &|u| self.fetch(u).map(|(b, _)| b),
            &self.ahem,
        );
    }
}

/// Registers the first loadable source of an `@font-face` rule (sources
/// resolve against `base` and load with `fetch`; `local(Ahem)` is `ahem`).
pub(crate) fn register_font_face(
    fonts: &mut FontContext,
    face: &FontFaceRule,
    base: &Url,
    fetch: &dyn Fn(&Url) -> Option<Vec<u8>>,
    ahem: &[u8],
) -> bool {
    let Some(family) = face.family.as_deref() else {
        return false;
    };
    let weight = descriptor(face, "font-weight").and_then(|v| match v {
        Token::Number(n) => Some(n.value as f32),
        Token::Ident(i) if i.eq_ignore_ascii_case("bold") => Some(700.0),
        Token::Ident(i) if i.eq_ignore_ascii_case("normal") => Some(400.0),
        _ => None,
    });
    let italic = descriptor(face, "font-style").and_then(|v| match v {
        Token::Ident(i) if i.eq_ignore_ascii_case("normal") => Some(false),
        Token::Ident(i)
            if i.eq_ignore_ascii_case("italic") || i.eq_ignore_ascii_case("oblique") =>
        {
            Some(true)
        }
        _ => None,
    });
    for source in &face.sources {
        let data = match source {
            FontFaceSource::Url {
                url,
                format,
                modifiers,
            } => {
                // WOFF/WOFF2 cannot be decoded yet.
                if format
                    .as_deref()
                    .is_some_and(|f| f.starts_with("woff") || f == "embedded-opentype")
                {
                    continue;
                }
                let Some(bytes) = base.join(url.trim()).ok().and_then(|u| fetch(&u)) else {
                    continue;
                };
                let integrity = modifiers.integrity.as_deref().unwrap_or_default();
                if !rustomium_bindings::integrity::matches(integrity, &bytes) {
                    continue;
                }
                bytes
            }
            // Ahem is the only "system" font.
            FontFaceSource::Local(name) if name.trim().eq_ignore_ascii_case("ahem") => {
                if ahem.is_empty() {
                    continue;
                }
                ahem.to_vec()
            }
            FontFaceSource::Local(_) => continue,
        };
        // `font-feature-settings` / `font-variation-settings` descriptors
        // need a web font face; others register as before.
        let raw = |name: &str| {
            face.descriptors
                .iter()
                .find(|(n, _)| &**n == name)
                .map(|(_, v)| rustomium_css_parser::serialize_component_values(v))
        };
        let features = raw("font-feature-settings")
            .and_then(|t| rustomium_style::font_features::parse_feature_settings_text(&t))
            .unwrap_or_default();
        let variations = raw("font-variation-settings")
            .and_then(|t| rustomium_style::font_features::parse_variation_settings_text(&t))
            .unwrap_or_default();
        // (WOFF data stays unsupported here, as for other faces.)
        let woff = data.starts_with(b"wOFF") || data.starts_with(b"wOF2");
        if (!features.is_empty() || !variations.is_empty()) && !woff {
            let mut web = rustomium_text::WebFontFace::new(family);
            web.weight = weight.map(|w| (w, w));
            web.italic = italic;
            web.features = features
                .iter()
                .map(|(t, v)| rustomium_text::FontFeature::new(t, *v))
                .collect();
            web.variations = variations
                .iter()
                .map(|(t, v)| rustomium_text::FontVariation::new(t, *v))
                .collect();
            if fonts.register_web_font(&data, &web).is_ok() {
                return true;
            }
            continue;
        }
        if fonts.register_font_as(data, family, weight, italic).is_ok() {
            return true;
        }
    }
    false
}

/// Replaces HTML named character references (`&nbsp;`) in an XHTML
/// document with numeric ones. Browsers resolve them from the XHTML DTD;
/// the XML parser only knows the five predefined XML entities.
fn expand_xhtml_entities(text: &str) -> std::borrow::Cow<'_, str> {
    let head = &text[..text.len().min(512)];
    if !head.contains("<!DOCTYPE") || !head.contains("XHTML") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let name_len = rest[1..]
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len() - 1);
        let name = &rest[1..1 + name_len];
        let terminated = rest[1 + name_len..].starts_with(';');
        let predefined = matches!(name, "amp" | "lt" | "gt" | "quot" | "apos");
        if terminated
            && !name.is_empty()
            && !predefined
            && let Some(value) = html_entity(name)
        {
            for c in value.chars() {
                let _ = write!(out, "&#x{:X};", u32::from(c));
            }
            rest = &rest[name_len + 2..];
            changed = true;
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    if changed { out.into() } else { text.into() }
}

/// The value of HTML named character reference `&name;`, decoded by the
/// HTML parser.
fn html_entity(name: &str) -> Option<String> {
    let (dom, document) = Dom::parse_html(&format!("<p>&{name};</p>"), ParseOptions::default());
    let value: String = dom
        .descendants(document)
        .filter(|&n| matches!(dom.data(n), NodeData::Text(_)))
        .filter_map(|n| dom.character_data(n))
        .collect();
    (!value.is_empty() && value != format!("&{name};")).then_some(value)
}

/// The first token of descriptor `name` (whitespace skipped).
fn descriptor<'a>(face: &'a FontFaceRule, name: &str) -> Option<&'a Token> {
    let (_, values) = face.descriptors.iter().find(|(n, _)| &**n == name)?;
    values
        .iter()
        .filter_map(ComponentValue::token)
        .find(|t| !matches!(t, Token::Whitespace))
}

/// The charset from a WPT `<file>.headers` `Content-Type` line.
fn header_charset(path: &Path) -> Option<String> {
    let mut headers = path.as_os_str().to_owned();
    headers.push(".headers");
    let text = std::fs::read_to_string(PathBuf::from(headers)).ok()?;
    text.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("content-type"))
        .find_map(|(_, value)| {
            value.split(';').find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim()
                    .eq_ignore_ascii_case("charset")
                    .then(|| v.trim().trim_matches('"').to_owned())
            })
        })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `--verify-style`: makes the page dynamic (removes and re-inserts
/// elements, clears and restores classes; see
/// [`crate::stylecheck::mutate_and_check`]), checking each incremental
/// restyle and incremental layout against full ones.
#[allow(clippy::too_many_arguments)]
fn verify_page(
    url: &str,
    dom: &mut Dom,
    document: NodeId,
    stylist: &mut Stylist,
    device: Device,
    container_sizes: &HashMap<NodeId, (f32, f32)>,
    images: &HashMap<NodeId, (Image, Size)>,
    ratio_only: &HashMap<NodeId, f32>,
    fonts: &mut FontContext,
) {
    let id = url
        .strip_prefix(ORIGIN)
        .unwrap_or(url)
        .trim_start_matches('/');
    let mut checker = crate::stylecheck::StyleChecker::new(stylist, device);
    checker.set_container_sizes(container_sizes.clone());
    // Partial builds of the box tree, each checked against a full build.
    let mut cache = rustomium_layout::LayoutCache::new();
    cache.set_partial_builds(true);
    cache.set_verify(true);
    let mut widget_nodes: Vec<NodeId> = Vec::new();
    let mut layouts = 0;
    let mut reports: Vec<String> = Vec::new();
    let mut lay = |dom: &Dom, styles: &rustomium_style::ComputedStyles, what: &str| {
        let mut widgets = HashMap::new();
        for n in dom.descendants(document) {
            if let Some(w) = rustomium_forms::widget::widget_for(dom, n)
                && let Some(es) = rustomium_style::computed::StyleLookup::element_styles(styles, n)
            {
                let m = rustomium_forms::widget::measure(dom, n, w, &es.primary, fonts);
                widgets.insert(
                    n,
                    rustomium_layout::WidgetSize {
                        size: Size::new(m.width, m.height),
                        baseline: m.baseline,
                    },
                );
            }
        }
        // Which elements are form controls is not something the layout
        // crate can see.
        let mut nodes: Vec<NodeId> = widgets.keys().copied().collect();
        nodes.sort_unstable_by_key(|n| (n.index(), n.generation()));
        if nodes != widget_nodes {
            widget_nodes = nodes;
            cache.rebuild_box_tree();
        }
        let sizes = ImageSizes(images, &widgets, ratio_only);
        let options = LayoutOptions {
            viewport: Size::new(WIDTH as f32, HEIGHT as f32),
            intrinsic_sizes: Some(&sizes),
        };
        let incremental =
            rustomium_layout::layout_incremental(dom, document, styles, fonts, options, &mut cache);
        if what == "initial" {
            return;
        }
        layouts += 1;
        if let Some(Err(d)) = cache.take_box_tree_check()
            && reports.len() < 5
        {
            reports.push(format!("box tree after {what}: {d}"));
        }
        let full = rustomium_layout::layout_with_options(dom, document, styles, fonts, options);
        if let Some(d) = rustomium_layout::first_difference(&incremental, &full, dom)
            && reports.len() < 5
        {
            reports.push(format!("layout after {what}: {d}"));
        }
    };
    crate::stylecheck::mutate_and_check(&mut checker, dom, document, &mut lay);
    crate::stylecheck::record(id, &checker, layouts, reports);
}

struct ImageSizes<'a>(
    &'a HashMap<NodeId, (Image, Size)>,
    &'a HashMap<NodeId, rustomium_layout::WidgetSize>,
    &'a HashMap<NodeId, f32>,
);

impl IntrinsicSizes for ImageSizes<'_> {
    fn intrinsic_size(&self, node: NodeId) -> Option<Size> {
        self.0.get(&node).map(|(_, s)| *s)
    }
    fn natural_dimensions(&self, node: NodeId) -> Option<rustomium_layout::NaturalDimensions> {
        if let Some(r) = self.2.get(&node) {
            return Some(rustomium_layout::NaturalDimensions::ratio_only(*r));
        }
        self.intrinsic_size(node)
            .map(rustomium_layout::NaturalDimensions::from_size)
    }
    fn widget(&self, node: NodeId) -> Option<rustomium_layout::WidgetSize> {
        self.1.get(&node).copied()
    }
}

/// Paints form controls (no focus or hover in reftests).
struct Widgets<'a> {
    dom: &'a rustomium_dom::Dom,
    fonts: std::cell::RefCell<FontContext>,
}

impl rustomium_paint::WidgetPainter for Widgets<'_> {
    fn paint_widget(
        &self,
        node: NodeId,
        style: &rustomium_style::computed::ComputedValues,
        border_box: rustomium_gfx::Rect,
        content_box: rustomium_gfx::Rect,
        list: &mut rustomium_gfx::DisplayList,
    ) -> bool {
        rustomium_forms::widget::paint(
            self.dom,
            node,
            style,
            border_box,
            content_box,
            &rustomium_forms::PaintState::default(),
            &mut self.fonts.borrow_mut(),
            list,
        )
    }
}

/// Images for replaced elements and CSS, with SVG drawn as vectors
/// (inline `<svg>` roots and SVG images) as in the browser.
struct Images<'a> {
    images: &'a HashMap<NodeId, (Image, Size)>,
    css_images: &'a HashMap<Arc<str>, Image>,
    dom: &'a Dom,
    styles: &'a rustomium_style::ComputedStyles,
    ids: &'a rustomium_svg::IdMap,
    fonts: &'a std::cell::RefCell<FontContext>,
    loader: &'a SvgImages<'a>,
}

impl ImageProvider for Images<'_> {
    fn image(&self, node: NodeId) -> Option<Image> {
        self.images.get(&node).map(|(i, _)| i.clone())
    }

    fn css_image(&self, url: &str) -> Option<Image> {
        self.css_images.get(url).cloned()
    }

    fn vector_image(
        &self,
        node: NodeId,
        width: f32,
        height: f32,
    ) -> Option<Arc<rustomium_gfx::DisplayList>> {
        let options = rustomium_svg::RenderOptions {
            fonts: Some(self.fonts),
            images: Some(self.loader),
            foreign: Some(self),
            document_url: None,
            raster_scale: 1.0,
        };
        if self
            .dom
            .element(node)
            .is_some_and(|e| e.namespace == Some(Namespace::Svg) && &*e.local_name == "svg")
        {
            return Some(Arc::new(rustomium_svg::render_inline(
                self.dom,
                node,
                self.styles,
                self.ids,
                width,
                height,
                &options,
            )));
        }
        let image = self.image(node)?;
        let svg = rustomium_renderer::svg::vector_source(&image)?;
        // `<foreignObject>` of an SVG image: its own document.
        let foreign = rustomium_renderer::svg::ImageForeign {
            svg: &svg,
            fonts: self.fonts,
        };
        let options = rustomium_svg::RenderOptions {
            foreign: Some(&foreign),
            ..options
        };
        Some(Arc::new(svg.render(width, height, &options)))
    }

    fn filter(
        &self,
        node: NodeId,
        content: &rustomium_gfx::DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<rustomium_gfx::DisplayList> {
        let options = rustomium_svg::RenderOptions {
            fonts: Some(self.fonts),
            images: Some(self.loader),
            foreign: Some(self),
            document_url: None,
            raster_scale: 1.0,
        };
        rustomium_svg::filter_html(
            self.dom,
            node,
            self.styles,
            self.ids,
            content,
            border_box,
            transform,
            Some(viewport),
            &options,
        )
        .map(|(list, _)| list)
    }

    fn backdrop_filter(
        &self,
        node: NodeId,
        backdrop: &rustomium_gfx::DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<rustomium_gfx::DisplayList> {
        let filters = rustomium_style::computed::StyleLookup::element_styles(self.styles, node)?
            .primary
            .compositing
            .backdrop_filter
            .clone()?;
        let options = rustomium_svg::RenderOptions {
            fonts: Some(self.fonts),
            images: Some(self.loader),
            foreign: Some(self),
            document_url: None,
            raster_scale: 1.0,
        };
        rustomium_svg::filter_html_with(
            self.dom,
            node,
            self.styles,
            self.ids,
            &filters,
            backdrop,
            border_box,
            transform,
            Some(viewport),
            true,
            None,
            &options,
        )
        .map(|(list, _)| list)
    }

    fn css_image_sized(&self, url: &str, width: f32, height: f32) -> Option<Image> {
        let image = self.css_image(url)?;
        let svg = rustomium_renderer::svg::vector_source(&image)?;
        let options = rustomium_svg::RenderOptions::default();
        let (pw, ph) = (width.ceil(), height.ceil());
        if !(pw >= 1.0 && ph >= 1.0 && pw.is_finite() && ph.is_finite()) {
            return None;
        }
        svg.rasterize(pw, ph, 1.0, &options).map(Image::from_rgba)
    }
}

impl rustomium_layout::IntrinsicSizes for Images<'_> {
    fn intrinsic_size(&self, node: NodeId) -> Option<Size> {
        self.images.get(&node).map(|(_, s)| *s)
    }
}

impl rustomium_svg::ForeignObjects for Images<'_> {
    fn paint(
        &self,
        node: NodeId,
        width: f32,
        height: f32,
    ) -> Option<Arc<rustomium_gfx::DisplayList>> {
        let tree = {
            let mut fonts = self.fonts.try_borrow_mut().ok()?;
            rustomium_layout::layout_with_options(
                self.dom,
                node,
                self.styles,
                &mut fonts,
                rustomium_layout::LayoutOptions {
                    viewport: Size::new(width, height),
                    intrinsic_sizes: Some(self),
                },
            )
        };
        Some(Arc::new(rustomium_paint::paint_with_options(
            &tree,
            PaintOptions {
                images: Some(self),
                widgets: None,
                device_scale: 1.0,
                skip_backgrounds: false,
            },
        )))
    }
}

/// `<image>` sources of inline SVG: `data:` URLs and checkout files.
struct SvgImages<'a>(&'a HashMap<Arc<str>, Image>, &'a Url);

impl rustomium_svg::ImageLoader for SvgImages<'_> {
    fn image(&self, href: &str) -> Option<Image> {
        if let Some(i) = self.0.get(href) {
            return Some(i.clone());
        }
        let url = self.1.join(href.trim()).ok()?;
        let bytes = if url.scheme() == "data" {
            rustomium_net::data_url::process(&url)?.body
        } else {
            let href = url.href();
            let rest = href.strip_prefix(ORIGIN)?.split(['?', '#']).next()?;
            let root = suites::checkout_dir(&WPT);
            std::fs::read(root.join(rest.trim_start_matches('/'))).ok()?
        };
        image_decode::decode_image(&bytes).ok().map(|(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fuzzy_annotations() {
        let base = Url::parse("http://web-platform.test:8000/css/a/test.html").unwrap();
        let f = parse_fuzzy("maxDifference=0-2;totalPixels=0-300", &base).unwrap();
        assert_eq!(
            f,
            Fuzzy {
                url: None,
                max_difference: (0, 2),
                total_pixels: (0, 300)
            }
        );
        let f = parse_fuzzy("ref.html:5;10-20", &base).unwrap();
        assert_eq!(
            f.url.as_deref(),
            Some("http://web-platform.test:8000/css/a/ref.html")
        );
        assert_eq!((f.max_difference, f.total_pixels), ((5, 5), (10, 20)));
        assert!(parse_fuzzy("bogus", &base).is_none());
        assert!(f.allows(5, 15));
        assert!(!f.allows(6, 15));
        assert!(Fuzzy::EXACT.allows(0, 0));
        assert!(!Fuzzy::EXACT.allows(1, 1));
    }

    #[test]
    fn finds_reference_links() {
        assert!(has_reference_link(r#"<link rel="match" href="a.html">"#));
        assert!(has_reference_link("<link rel=mismatch href=a.html>"));
        assert!(has_reference_link("<link href='a' rel = 'match'>"));
        assert!(!has_reference_link(
            r#"<link rel="stylesheet" href="a.css">"#
        ));
    }
}
