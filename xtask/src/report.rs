//! Shared runner infrastructure: parallel execution, expectations and reports.
//!
//! Expectations live in `tests/expectations/<run>.txt` as a sorted list of
//! test ids that are known to pass. A run fails if any of them stop passing
//! (a regression). New passes are reported and recorded with
//! `--update-expectations`.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::suites::{Suite, workspace_root};

#[derive(Debug)]
pub(crate) enum Outcome {
    Pass,
    Fail(String),
    /// The engine reported that a needed feature does not exist yet.
    Unimplemented,
    /// The code under test panicked.
    Crash(String),
}

#[derive(Debug, Default)]
pub(crate) struct Options {
    pub(crate) filter: Option<String>,
    pub(crate) update_expectations: bool,
    pub(crate) verbose: bool,
    /// `--verify-style`: check incremental restyles against full ones
    /// (see [`crate::stylecheck`]).
    pub(crate) verify_style: bool,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut opts = Options::default();
        for arg in args {
            match arg.as_str() {
                "--update-expectations" => opts.update_expectations = true,
                "--verbose" | "-v" => opts.verbose = true,
                "--verify-style" => opts.verify_style = true,
                flag if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
                filter => {
                    if opts.filter.replace(filter.replace('\\', "/")).is_some() {
                        return Err("only one filter may be given".into());
                    }
                }
            }
        }
        Ok(opts)
    }

    pub(crate) fn matches(&self, id: &str) -> bool {
        self.filter.as_deref().is_none_or(|f| id.contains(f))
    }
}

/// Runs `run` over `jobs` on all cores. Panics are caught and become [`Outcome::Crash`].
pub(crate) fn run_parallel<T: Sync>(
    jobs: &[T],
    run: impl Fn(&T) -> Outcome + Sync,
) -> Vec<Outcome> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let next = AtomicUsize::new(0);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));

    let mut indexed: Vec<(usize, Outcome)> = Vec::with_capacity(jobs.len());
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::Builder::new()
                    // Generous stack: engines under test recurse deeply.
                    .stack_size(64 * 1024 * 1024)
                    .spawn_scoped(s, || {
                        let mut out = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(job) = jobs.get(i) else { break };
                            let outcome = catch_unwind(AssertUnwindSafe(|| run(job)))
                                .unwrap_or_else(|payload| Outcome::Crash(panic_message(&*payload)));
                            out.push((i, outcome));
                        }
                        out
                    })
                    .expect("failed to spawn runner thread")
            })
            .collect();
        for handle in handles {
            indexed.extend(
                handle
                    .join()
                    .expect("runner thread panicked outside a test"),
            );
        }
    });

    std::panic::set_hook(previous_hook);
    indexed.sort_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, o)| o).collect()
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic with non-string payload".into())
}

/// A named result set with its own expectations file, built from one or more pinned suites.
#[derive(Debug)]
pub(crate) struct Run<'a> {
    pub(crate) name: &'static str,
    /// The command that produces this run (shown in the expectations header).
    pub(crate) command: &'static str,
    pub(crate) sources: &'a [&'a Suite],
}

/// Which ids an expectations file lists.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ListMode {
    /// The listed ids pass; everything else is expected not to.
    #[default]
    Passing,
    /// The listed ids do not pass; everything else is expected to.
    Failing,
}

/// Known results. To keep files small, a file lists whichever of the passing
/// or the not-passing ids is shorter, as declared by its `# mode:` line.
#[derive(Debug, Default)]
pub(crate) struct Expectations {
    mode: ListMode,
    ids: BTreeSet<String>,
}

impl Expectations {
    pub(crate) fn expects_pass(&self, id: &str) -> bool {
        match self.mode {
            ListMode::Passing => self.ids.contains(id),
            ListMode::Failing => !self.ids.contains(id),
        }
    }
}

impl Run<'_> {
    fn sources_desc(&self) -> String {
        self.sources
            .iter()
            .map(|s| format!("{} @ {}", s.name, s.revision))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn expectations_path(run: &Run<'_>) -> PathBuf {
    workspace_root()
        .join("tests")
        .join("expectations")
        .join(format!("{}.txt", run.name))
}

pub(crate) fn load_expectations(run: &Run<'_>) -> Result<Expectations, String> {
    let path = expectations_path(run);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        // No file: nothing is expected to pass yet.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Expectations::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut exp = Expectations::default();
    // Ids are kept verbatim: some test names end in whitespace (e.g. WPT
    // subtests named "family: "), so only the line terminator is removed.
    for line in text.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        if let Some(mode) = line.trim().strip_prefix("# mode:") {
            exp.mode = match mode.trim() {
                "passing" => ListMode::Passing,
                "failing" => ListMode::Failing,
                other => return Err(format!("{}: unknown mode {other:?}", path.display())),
            };
        } else if !line.is_empty() && !line.starts_with('#') {
            exp.ids.insert(line.to_owned());
        }
    }
    Ok(exp)
}

fn save_expectations(run: &Run<'_>, exp: &Expectations) -> Result<(), String> {
    let path = expectations_path(run);
    let (mode, meaning) = match exp.mode {
        ListMode::Passing => ("passing", "tests expected to pass (all others are not)"),
        ListMode::Failing => ("failing", "tests expected NOT to pass (all others must)"),
    };
    let mut text = format!(
        "# {}: {meaning}. Sources: {}.\n\
         # Generated by `{} --update-expectations`; do not edit by hand.\n\
         # mode: {mode}\n",
        run.name,
        run.sources_desc(),
        run.command
    );
    for id in &exp.ids {
        text.push_str(id);
        text.push('\n');
    }
    std::fs::create_dir_all(path.parent().expect("expectations path has a parent"))
        .and_then(|()| std::fs::write(&path, text))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Summarizes `ids`/`outcomes`, compares against expectations, writes reports.
pub(crate) fn finish(
    run: &Run<'_>,
    ids: &[String],
    outcomes: &[Outcome],
    opts: &Options,
) -> ExitCode {
    finish_with(run, ids, outcomes, opts, serde_json::json!({}))
}

/// Like [`finish`], adding the fields of the object `extra` (runner-specific
/// details) to the JSON summary.
pub(crate) fn finish_with(
    run: &Run<'_>,
    ids: &[String],
    outcomes: &[Outcome],
    opts: &Options,
    extra: serde_json::Value,
) -> ExitCode {
    let (mut pass, mut fail, mut unimpl, mut crash) = (0usize, 0usize, 0usize, 0usize);
    let mut passing = BTreeSet::new();
    let mut failures = String::new();
    for (id, outcome) in ids.iter().zip(outcomes) {
        match outcome {
            Outcome::Pass => {
                pass += 1;
                passing.insert(id.clone());
            }
            Outcome::Fail(msg) => {
                fail += 1;
                failures.push_str(&format!("FAIL   {id}: {msg}\n"));
            }
            Outcome::Unimplemented => unimpl += 1,
            Outcome::Crash(msg) => {
                crash += 1;
                failures.push_str(&format!("CRASH  {id}: {msg}\n"));
            }
        }
    }
    let total = ids.len();
    let rate = if total == 0 {
        0.0
    } else {
        pass as f64 * 100.0 / total as f64
    };

    let expected = match load_expectations(run) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ran: BTreeSet<&String> = ids.iter().collect();
    let regressions: Vec<&String> = ids
        .iter()
        .filter(|id| expected.expects_pass(id) && !passing.contains(*id))
        .collect();
    let new_passes = passing
        .iter()
        .filter(|id| !expected.expects_pass(id))
        .count();

    // Reports for humans and CI artifacts.
    let out_dir = workspace_root().join("target").join("conformance");
    let summary = serde_json::json!({
        "suite": run.name,
        "sources": run.sources_desc(),
        "filter": opts.filter,
        "total": total,
        "passed": pass,
        "failed": fail,
        "unimplemented": unimpl,
        "crashed": crash,
        "pass_rate": (rate * 100.0).round() / 100.0,
        "regressions": regressions.len(),
        "new_passes": new_passes,
    });
    let mut summary = summary;
    if let (Some(fields), serde_json::Value::Object(extra)) = (summary.as_object_mut(), extra) {
        fields.extend(extra);
    }
    let written = std::fs::create_dir_all(&out_dir)
        .and_then(|()| {
            std::fs::write(
                out_dir.join(format!("{}.json", run.name)),
                serde_json::to_string_pretty(&summary).expect("summary serializes"),
            )
        })
        .and_then(|()| {
            std::fs::write(
                out_dir.join(format!("{}-failures.txt", run.name)),
                &failures,
            )
        })
        .and_then(|()| {
            // Every id with its status (for comparing runs).
            let mut all = String::new();
            for (id, outcome) in ids.iter().zip(outcomes) {
                let status = match outcome {
                    Outcome::Pass => "PASS",
                    Outcome::Fail(_) => "FAIL",
                    Outcome::Unimplemented => "UNIMPL",
                    Outcome::Crash(_) => "CRASH",
                };
                all.push_str(status);
                all.push('\t');
                all.push_str(id);
                all.push('\n');
            }
            std::fs::write(out_dir.join(format!("{}-results.tsv", run.name)), all)
        });
    if let Err(e) = written {
        eprintln!("xtask: cannot write reports to {}: {e}", out_dir.display());
    }
    if opts.verbose {
        eprint!("{failures}");
    }

    println!(
        "{}: {pass}/{total} passed ({rate:.2}%), {fail} failed, {unimpl} unimplemented, {crash} crashed",
        run.name
    );
    println!(
        "{}: {} regressions, {new_passes} new passes",
        run.name,
        regressions.len()
    );
    println!("reports: {}", out_dir.display());

    if opts.update_expectations {
        let not_passing: BTreeSet<String> = ids
            .iter()
            .filter(|id| !passing.contains(*id))
            .cloned()
            .collect();
        let updated = if opts.filter.is_none() {
            // Full run: every id's status is known, so store the shorter list.
            if passing.len() <= not_passing.len() {
                Expectations {
                    mode: ListMode::Passing,
                    ids: passing,
                }
            } else {
                Expectations {
                    mode: ListMode::Failing,
                    ids: not_passing,
                }
            }
        } else {
            // Filtered run: keep the file's mode and the entries of tests that did not run.
            let fresh = match expected.mode {
                ListMode::Passing => passing,
                ListMode::Failing => not_passing,
            };
            Expectations {
                mode: expected.mode,
                ids: expected
                    .ids
                    .into_iter()
                    .filter(|id| !ran.contains(id))
                    .chain(fresh)
                    .collect(),
            }
        };
        if let Err(e) = save_expectations(run, &updated) {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
        println!(
            "{}: expectations updated ({} {} ids listed)",
            run.name,
            updated.ids.len(),
            match updated.mode {
                ListMode::Passing => "passing",
                ListMode::Failing => "failing",
            }
        );
        return ExitCode::SUCCESS;
    }

    if !regressions.is_empty() {
        for id in regressions.iter().take(25) {
            eprintln!("REGRESSION {id}");
        }
        if regressions.len() > 25 {
            eprintln!("... and {} more", regressions.len() - 25);
        }
        return ExitCode::FAILURE;
    }
    if new_passes > 0 {
        println!(
            "{}: run with --update-expectations to record the new passes",
            run.name
        );
    }
    ExitCode::SUCCESS
}

/// Lists the crashed tests (panics with their location, dead worker
/// processes) on stderr and in `target/conformance/<run>-crashes.txt`;
/// returns how many there are.
pub(crate) fn write_crashes(run: &str, ids: &[String], outcomes: &[Outcome]) -> usize {
    let mut text = String::new();
    for (id, o) in ids.iter().zip(outcomes) {
        if let Outcome::Crash(m) = o {
            text.push_str(&format!("{id}: {m}\n"));
        }
    }
    let count = text.lines().count();
    let path = workspace_root()
        .join("target")
        .join("conformance")
        .join(format!("{run}-crashes.txt"));
    let written = std::fs::create_dir_all(path.parent().expect("has a parent"))
        .and_then(|()| std::fs::write(&path, &text));
    if let Err(e) = written {
        eprintln!("xtask: cannot write {}: {e}", path.display());
    }
    if count > 0 {
        eprintln!("{run}: {count} crashed tests (list: {}):", path.display());
        for line in text.lines().take(50) {
            eprintln!("  CRASH {line}");
        }
    }
    count
}

/// An [`Outcome`] as JSON (between worker processes and the runner).
pub(crate) fn outcome_to_json(o: &Outcome) -> serde_json::Value {
    match o {
        Outcome::Pass => serde_json::json!(["pass"]),
        Outcome::Fail(m) => serde_json::json!(["fail", m]),
        Outcome::Unimplemented => serde_json::json!(["unimplemented"]),
        Outcome::Crash(m) => serde_json::json!(["crash", m]),
    }
}

/// The inverse of [`outcome_to_json`].
pub(crate) fn outcome_from_json(v: &serde_json::Value) -> Outcome {
    let msg = || v[1].as_str().unwrap_or("").to_owned();
    match v[0].as_str() {
        Some("pass") => Outcome::Pass,
        Some("unimplemented") => Outcome::Unimplemented,
        Some("crash") => Outcome::Crash(msg()),
        Some("fail") => Outcome::Fail(msg()),
        _ => Outcome::Crash(format!("malformed result from worker: {v}")),
    }
}

/// The reporting area of a test id: `css/<spec>`, `svg/<dir>`,
/// `dom/<dir>`, `html/<dir>` (`html/semantics/<dir>`), else the top-level
/// directory. Files directly in such a directory get `<dir>/(root)`.
pub(crate) fn area_of(id: &str) -> String {
    let file = id.split('#').next().unwrap_or(id);
    // A test's variant (`?…`) is not part of its path.
    let file = file.split('?').next().unwrap_or(file);
    let parts: Vec<&str> = file.split('/').collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    let depth = match dirs.first() {
        Some(&("css" | "svg" | "dom")) => 2,
        Some(&"html") if dirs.get(1) == Some(&"semantics") => 3,
        Some(&"html") => 2,
        _ => 1,
    };
    if dirs.is_empty() {
        return "(root)".to_owned();
    }
    if dirs.len() < depth {
        return format!("{}/(root)", dirs.join("/"));
    }
    dirs[..depth].join("/")
}

/// Interop focus areas, as path prefixes of test ids (directories end in
/// `/`; other prefixes match file names). The Interop 2025 areas
/// (<https://wpt.fyi/interop-2025>) that the checkout covers, plus areas
/// carried forward or proposed for Interop 2026. The authoritative labels
/// live in wpt-metadata (`interop-*`), not in the WPT checkout, so this is
/// a hand-maintained approximation.
pub(crate) const INTEROP_AREAS: &[(&str, &[&str])] = &[
    ("anchor positioning", &["css/css-anchor-position/"]),
    ("backdrop-filter", &["css/filter-effects/backdrop-filter"]),
    (
        "<details> element",
        &[
            "html/semantics/interactive-elements/the-details-element/",
            "css/css-pseudo/details-",
        ],
    ),
    ("layout: flexbox", &["css/css-flexbox/"]),
    ("layout: grid", &["css/css-grid/"]),
    ("subgrid", &["css/css-grid/subgrid/"]),
    (
        "modules (JSON/CSS)",
        &[
            "html/semantics/scripting-1/the-script-element/json-module/",
            "html/semantics/scripting-1/the-script-element/css-module/",
        ],
    ),
    ("navigation API", &["navigation-api/"]),
    ("scrollend", &["dom/events/scrolling/"]),
    ("text-decoration", &["css/css-text-decor/"]),
    ("URLPattern", &["urlpattern/"]),
    ("view transitions", &["css/css-view-transitions/"]),
    ("writing modes", &["css/css-writing-modes/"]),
    ("WebAssembly", &["wasm/"]),
    (
        ":has()",
        &["css/selectors/has-", "css/selectors/invalidation/has-"],
    ),
    (
        "container queries",
        &["css/css-conditional/container-queries/"],
    ),
    ("CSS nesting", &["css/css-nesting/"]),
    ("@scope", &["css/css-cascade/scope-"]),
    (
        "text-wrap",
        &[
            "css/css-text/white-space/text-wrap",
            "css/css-text/text-wrap-style/",
        ],
    ),
    ("popover", &["html/semantics/popovers/"]),
    (
        "<dialog>",
        &["html/semantics/interactive-elements/the-dialog-element/"],
    ),
    ("scroll-driven animations", &["scroll-animations/"]),
    ("scroll snap", &["css/css-scroll-snap/"]),
    ("custom highlights", &["css/css-highlight-api/"]),
    (
        "CSS zoom",
        &[
            "css/css-viewport/zoom/",
            "css/css-viewport/computedStyle-zoom",
        ],
    ),
    ("attr()", &["css/css-values/attr-"]),
    ("shape()", &["css/css-shapes/shape-functions/"]),
    (
        "contrast-color()",
        &[
            "css/css-color/contrast-color",
            "css/css-color/parsing/contrast-color",
        ],
    ),
];

#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    files: usize,
    files_passed: usize,
    subtests: usize,
    passed: usize,
}

/// Per-area pass rates of a run (subtests and test files; a file passes
/// when all of its results pass): printed as tables sorted by the number of
/// failing subtests (the biggest gaps first) and returned as JSON for the
/// summary (`areas`, `interop`).
pub(crate) fn area_report(run: &str, ids: &[String], outcomes: &[Outcome]) -> serde_json::Value {
    use std::collections::BTreeMap;
    // Per file: (subtests, passed).
    let mut files: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (id, o) in ids.iter().zip(outcomes) {
        let file = id.split('#').next().unwrap_or(id);
        let e = files.entry(file).or_default();
        e.0 += 1;
        if matches!(o, Outcome::Pass) {
            e.1 += 1;
        }
    }
    let mut areas: BTreeMap<String, Tally> = BTreeMap::new();
    let mut interop: Vec<Tally> = vec![Tally::default(); INTEROP_AREAS.len()];
    for (file, (n, p)) in &files {
        let add = |t: &mut Tally| {
            t.files += 1;
            t.subtests += n;
            t.passed += p;
            if n == p {
                t.files_passed += 1;
            }
        };
        add(areas.entry(area_of(file)).or_default());
        for (k, (_, prefixes)) in INTEROP_AREAS.iter().enumerate() {
            if prefixes.iter().any(|pre| file.starts_with(pre)) {
                add(&mut interop[k]);
            }
        }
    }
    let rows = |mut list: Vec<(String, Tally)>| -> (String, serde_json::Value) {
        list.sort_by(|a, b| {
            (b.1.subtests - b.1.passed)
                .cmp(&(a.1.subtests - a.1.passed))
                .then_with(|| a.0.cmp(&b.0))
        });
        let mut text = format!(
            "  {:<44} {:>13} {:>17} {:>8} {:>8}\n",
            "area", "files pass", "subtests pass", "rate", "failing"
        );
        let mut json = Vec::new();
        for (name, t) in &list {
            let rate = t.passed as f64 * 100.0 / t.subtests.max(1) as f64;
            text.push_str(&format!(
                "  {:<44} {:>6}/{:<6} {:>8}/{:<8} {:>7.2}% {:>8}\n",
                name,
                t.files_passed,
                t.files,
                t.passed,
                t.subtests,
                rate,
                t.subtests - t.passed
            ));
            json.push(serde_json::json!({
                "area": name,
                "files": t.files,
                "files_passed": t.files_passed,
                "subtests": t.subtests,
                "passed": t.passed,
                "failing": t.subtests - t.passed,
                "pass_rate": (rate * 100.0).round() / 100.0,
            }));
        }
        (text, serde_json::Value::Array(json))
    };
    let (area_text, area_json) = rows(areas.into_iter().collect());
    let (interop_text, interop_json) = rows(
        INTEROP_AREAS
            .iter()
            .zip(interop)
            .filter(|(_, t)| t.files > 0)
            .map(|((name, _), t)| ((*name).to_owned(), t))
            .collect(),
    );
    println!("{run}: pass rates by area (biggest gaps first):\n{area_text}");
    println!("{run}: Interop focus areas (biggest gaps first):\n{interop_text}");
    serde_json::json!({ "areas": area_json, "interop": interop_json })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas() {
        assert_eq!(area_of("css/css-grid/subgrid/a.html#x"), "css/css-grid");
        assert_eq!(area_of("css/a.html"), "css/(root)");
        assert_eq!(area_of("dom/historical.html#x"), "dom/(root)");
        assert_eq!(area_of("dom/nodes/a.html"), "dom/nodes");
        assert_eq!(area_of("html/dom/elements/a.html"), "html/dom");
        assert_eq!(
            area_of("html/semantics/forms/the-input-element/a.html"),
            "html/semantics/forms"
        );
        assert_eq!(area_of("workers/a/b.html"), "workers");
        assert_eq!(area_of("svg/painting/reftests/a.svg"), "svg/painting");
    }

    #[test]
    fn outcomes_round_trip() {
        for o in [
            Outcome::Pass,
            Outcome::Fail("x".into()),
            Outcome::Unimplemented,
            Outcome::Crash("y".into()),
        ] {
            let back = outcome_from_json(&outcome_to_json(&o));
            assert_eq!(format!("{o:?}"), format!("{back:?}"));
        }
    }
}
