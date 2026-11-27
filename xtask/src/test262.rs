//! test262 runner for oxide-js (`cargo xtask test262 [filter]`).
//!
//! Follows test262's INTERPRETING.md: harness includes, `flags`
//! (onlyStrict, noStrict, raw, module, async), and `negative` expectations.
//! Each test runs in a fresh [`oxide_js::Runtime`]; tests without
//! `onlyStrict`/`noStrict`/`raw`/`module` run twice (sloppy and strict).
//!
//! With `--parse-only`, only the test file itself is parsed (no harness):
//! negative `parse` tests pass iff a SyntaxError is reported, all others iff
//! parsing succeeds. Results are recorded under the `test262-parse` name.
//! Tests using proposals the parser intentionally does not implement are
//! skipped (see [`UNSUPPORTED_SYNTAX_FEATURES`]).
//!
//! `--jit` runs every test with the baseline JIT on, `--no-jit` with the
//! interpreter only, `--jit-threshold <n>` sets the JIT's tier-up threshold
//! (`0` compiles every function on its first call, synchronously, the most
//! thorough setting for conformance). Without them the `OXJS_JIT` /
//! `OXJS_JIT_THRESHOLD` environment variables decide (default: JIT on, as
//! in oxide-js). The expectations are the same for all.
//!
//! Deliberate divergences (expected failures in `tests/expectations/test262.txt`
//! that are not to be fixed):
//! - `error-stack-accessor` (`built-ins/Error/prototype/stack/*`): oxide-js
//!   follows V8, where `stack` is an own accessor of each error that stores
//!   any value, not an `Error.prototype.stack` accessor whose setter rejects
//!   non-strings. Pages depend on V8's behaviour (Kasada's bot protection
//!   assigns objects to `stack`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use oxide_js::{FsLoader, JsError, Runtime};

use crate::report::{self, Options, Outcome};
use crate::suites::{self, TEST262};

/// The subset of test262 front-matter the runner needs.
#[derive(Debug, Default)]
struct Meta {
    includes: Vec<String>,
    flags: Vec<String>,
    features: Vec<String>,
    /// `(phase, type)`, e.g. `("parse", "SyntaxError")`.
    negative: Option<(String, String)>,
}

impl Meta {
    fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Sloppy,
    Strict,
    Module,
}

#[derive(Debug)]
struct Job {
    test: usize,
    mode: Mode,
}

#[derive(Debug)]
struct Test {
    id: String,
    path: PathBuf,
    source: String,
    meta: Meta,
}

/// Parses the YAML front-matter between `/*---` and `---*/`.
///
/// Only the shapes test262 uses for the keys we read are supported:
/// inline lists (`flags: [a, b]`), block lists (`includes:` + `- a.js`) and a
/// one-level map (`negative:` + `phase: parse`).
fn parse_meta(source: &str) -> Meta {
    let mut meta = Meta::default();
    let Some(start) = source.find("/*---") else {
        return meta;
    };
    let Some(len) = source[start..].find("---*/") else {
        return meta;
    };
    let yaml = &source[start + 5..start + len];

    let (mut phase, mut ty) = (None, None);
    let mut key = String::new();
    for line in yaml.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        let trimmed = line.trim();
        if !indented {
            let Some((k, v)) = trimmed.split_once(':') else {
                continue;
            };
            key = k.trim().to_owned();
            let v = v.trim();
            if let Some(list) = v.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                let items = list
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                match key.as_str() {
                    "includes" => meta.includes.extend(items),
                    "flags" => meta.flags.extend(items),
                    "features" => meta.features.extend(items),
                    _ => {}
                }
            }
        } else if let Some(item) = trimmed.strip_prefix("- ") {
            match key.as_str() {
                "includes" => meta.includes.push(item.trim().to_owned()),
                "flags" => meta.flags.push(item.trim().to_owned()),
                "features" => meta.features.push(item.trim().to_owned()),
                _ => {}
            }
        } else if key == "negative"
            && let Some((k, v)) = trimmed.split_once(':')
        {
            match k.trim() {
                "phase" => phase = Some(v.trim().to_owned()),
                "type" => ty = Some(v.trim().to_owned()),
                _ => {}
            }
        }
    }
    if let (Some(phase), Some(ty)) = (phase, ty) {
        meta.negative = Some((phase, ty));
    }
    meta
}

fn collect_tests(
    dir: &Path,
    root: &Path,
    opts: &Options,
    out: &mut Vec<Test>,
) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        let id = path
            .strip_prefix(root)
            .expect("walked path is under the suite root")
            .to_string_lossy()
            .replace('\\', "/");
        if path.is_dir() {
            // Staging holds tests for proposals that are not final yet.
            if id != "test/staging" {
                collect_tests(&path, root, opts, out)?;
            }
        } else if id.ends_with(".js") && !id.contains("_FIXTURE") && opts.matches(&id) {
            let source = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let meta = parse_meta(&source);
            out.push(Test {
                id,
                path,
                source,
                meta,
            });
        }
    }
    Ok(())
}

fn load_harness(root: &Path) -> Result<HashMap<String, String>, String> {
    let dir = root.join("harness");
    let mut harness = HashMap::new();
    for entry in
        std::fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?
    {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "js") {
            let name = path
                .file_name()
                .expect("file has a name")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            harness.insert(name, text);
        }
    }
    Ok(harness)
}

fn harness_source(test: &Test, harness: &HashMap<String, String>) -> Result<String, String> {
    let mut names = vec!["assert.js", "sta.js"];
    if test.meta.has_flag("async") {
        names.push("doneprintHandle.js");
    }
    names.extend(test.meta.includes.iter().map(String::as_str));
    let mut src = String::new();
    for name in names {
        let text = harness
            .get(name)
            .ok_or_else(|| format!("missing harness file {name}"))?;
        src.push_str(text);
        src.push('\n');
    }
    Ok(src)
}

/// Syntax proposals (test262 `features`) that are not part of ECMA-262 yet
/// and are not implemented by the parser; parse-only runs skip their tests.
const UNSUPPORTED_SYNTAX_FEATURES: &[&str] = &[
    "decorators",
    "source-phase-imports",
    "source-phase-imports-module-source",
    "import-defer",
    "export-defer",
    "import-text",
    "import-bytes",
];

fn run_parse_job(job: &Job, tests: &[Test]) -> Outcome {
    let test = &tests[job.test];
    let result = match job.mode {
        Mode::Sloppy => oxide_js::parse_script(&test.source),
        Mode::Strict => oxide_js::parse_script(&format!(
            "\"use strict\";
{}",
            test.source
        )),
        Mode::Module => oxide_js::parse_module(&test.source),
    };
    let expect_error = test
        .meta
        .negative
        .as_ref()
        .is_some_and(|(phase, _)| phase == "parse");
    match (expect_error, result) {
        (true, Err(JsError::Syntax(_))) | (false, Ok(())) => Outcome::Pass,
        (true, Ok(())) => Outcome::Fail("expected a SyntaxError, but parsing succeeded".into()),
        (_, Err(err)) => Outcome::Fail(err.to_string()),
    }
}

/// Interpreter steps per test before it counts as a timeout.
const STEP_LIMIT: u64 = 50_000_000;
/// Live heap cells per test.
const HEAP_LIMIT: usize = 4_000_000;

/// Baseline-JIT settings for the runtimes (`None`: from the environment).
#[derive(Debug, Clone, Copy, Default)]
struct JitOpts {
    on: Option<bool>,
    threshold: Option<u32>,
}

fn run_job(job: &Job, tests: &[Test], harness: &HashMap<String, String>, jit: JitOpts) -> Outcome {
    let test = &tests[job.test];
    let raw = test.meta.has_flag("raw");
    let prelude = if raw {
        String::new()
    } else {
        match harness_source(test, harness) {
            Ok(src) => src,
            Err(e) => return Outcome::Fail(e),
        }
    };

    // `$262` host object, `print` for async tests, and file-system module
    // loading relative to each test file.
    let mut builder = Runtime::builder()
        .test262_host(true)
        .module_loader(FsLoader::new("."));
    if let Some(on) = jit.on {
        builder = builder.jit(on);
    }
    if let Some(t) = jit.threshold {
        builder = builder.jit_threshold(t);
    }
    let mut rt = builder.build();
    // Runner threads have 64 MiB stacks; leave headroom for the parser and
    // compiler. Infinite loops become a "timeout" failure via the step
    // budget, runaway allocation via the heap limit.
    rt.set_stack_limit(40 * 1024 * 1024);
    rt.set_step_limit(Some(STEP_LIMIT));
    rt.set_heap_limit(Some(HEAP_LIMIT));
    let file = test.path.to_string_lossy();
    let result = match job.mode {
        Mode::Sloppy => rt.eval_script(&format!("{prelude}{}", test.source), &file),
        Mode::Strict => {
            rt.eval_script(&format!("\"use strict\";\n{prelude}{}", test.source), &file)
        }
        Mode::Module => rt
            .eval_script(&prelude, "harness")
            .and_then(|()| rt.eval_module(&test.path, &test.source)),
    }
    .and_then(|()| rt.run_jobs());

    if let Err(JsError::Unimplemented(_)) = result {
        return Outcome::Unimplemented;
    }

    match (&test.meta.negative, result) {
        (Some((phase, ty)), Err(err)) => {
            let ok = match (&err, phase.as_str()) {
                (JsError::Syntax(_), "parse" | "resolution") => ty == "SyntaxError",
                (JsError::Thrown { name, .. }, "resolution" | "runtime") => name == ty,
                _ => false,
            };
            if ok {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("expected {phase} {ty}, got {err}"))
            }
        }
        (Some((phase, ty)), Ok(())) => {
            Outcome::Fail(format!("expected {phase} {ty}, but completed normally"))
        }
        (None, Err(err)) => Outcome::Fail(err.to_string()),
        (None, Ok(())) if test.meta.has_flag("async") => {
            let printed = rt.take_printed();
            if let Some(failure) = printed
                .iter()
                .find(|l| l.starts_with("Test262:AsyncTestFailure"))
            {
                Outcome::Fail(failure.clone())
            } else if printed.iter().any(|l| l == "Test262:AsyncTestComplete") {
                Outcome::Pass
            } else {
                Outcome::Fail("async test did not call $DONE".into())
            }
        }
        (None, Ok(())) => Outcome::Pass,
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let parse_only = args.iter().any(|a| a == "--parse-only");
    let mut jit = JitOpts::default();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--parse-only" => {}
            "--jit" => jit.on = Some(true),
            "--no-jit" => jit.on = Some(false),
            "--jit-threshold" => match it.next().and_then(|v| v.parse().ok()) {
                Some(t) => jit.threshold = Some(t),
                None => {
                    eprintln!("xtask: --jit-threshold needs a number");
                    return ExitCode::FAILURE;
                }
            },
            _ => rest.push(a.clone()),
        }
    }
    let args = rest;
    if jit.on == Some(true) && !oxide_js::jit_available() {
        eprintln!("xtask: the baseline JIT is not available on this host");
        return ExitCode::FAILURE;
    }
    let opts = match Options::parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Deterministic local time zone (the engine otherwise uses the host's).
    oxide_js::set_default_time_zone(Some("UTC"));
    let started = std::time::Instant::now();
    let prepared = suites::require(&TEST262).and_then(|root| {
        let harness = load_harness(&root)?;
        let mut tests = Vec::new();
        collect_tests(&root.join("test"), &root, &opts, &mut tests)?;
        Ok((harness, tests))
    });
    let (harness, tests) = match prepared {
        Ok(p) => p,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut jobs = Vec::new();
    let mut ids = Vec::new();
    let mut skipped = 0;
    for (i, test) in tests.iter().enumerate() {
        let m = &test.meta;
        if parse_only
            && m.features
                .iter()
                .any(|f| UNSUPPORTED_SYNTAX_FEATURES.contains(&f.as_str()))
        {
            skipped += 1;
            continue;
        }
        let modes: &[Mode] = if m.has_flag("module") {
            &[Mode::Module]
        } else if m.has_flag("onlyStrict") {
            &[Mode::Strict]
        } else if m.has_flag("noStrict") || m.has_flag("raw") {
            &[Mode::Sloppy]
        } else {
            &[Mode::Sloppy, Mode::Strict]
        };
        for &mode in modes {
            ids.push(match mode {
                Mode::Strict => format!("{} (strict)", test.id),
                Mode::Sloppy | Mode::Module => test.id.clone(),
            });
            jobs.push(Job { test: i, mode });
        }
    }

    eprintln!(
        "xtask: collected {} test262 cases from {} files in {:.1?}",
        jobs.len(),
        tests.len(),
        started.elapsed()
    );
    if parse_only {
        eprintln!(
            "xtask: parse-only mode; skipped {skipped} files using unsupported syntax proposals"
        );
    }
    let started = std::time::Instant::now();
    let outcomes = if parse_only {
        report::run_parallel(&jobs, |job| run_parse_job(job, &tests))
    } else {
        report::run_parallel(&jobs, |job| run_job(job, &tests, &harness, jit))
    };
    eprintln!("xtask: ran in {:.1?}", started.elapsed());
    let run = if parse_only {
        report::Run {
            name: "test262-parse",
            command: "cargo xtask test262 --parse-only",
            sources: &[&TEST262],
        }
    } else {
        report::Run {
            name: "test262",
            command: "cargo xtask test262",
            sources: &[&TEST262],
        }
    };
    report::finish(&run, &ids, &outcomes, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_block_metadata() {
        let src = "/*---\nesid: x\nincludes:\n  - compareArray.js\n  - propertyHelper.js\nflags: [onlyStrict, async]\nnegative:\n  phase: parse\n  type: SyntaxError\ndescription: >\n  - not an include\n---*/\nfoo();";
        let meta = parse_meta(src);
        assert_eq!(meta.includes, ["compareArray.js", "propertyHelper.js"]);
        assert_eq!(meta.flags, ["onlyStrict", "async"]);
        assert!(meta.features.is_empty());
        assert_eq!(meta.negative, Some(("parse".into(), "SyntaxError".into())));
    }

    #[test]
    fn missing_metadata_is_empty() {
        let meta = parse_meta("var x = 1;");
        assert!(meta.includes.is_empty() && meta.flags.is_empty() && meta.negative.is_none());
    }
}
