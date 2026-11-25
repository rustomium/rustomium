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
