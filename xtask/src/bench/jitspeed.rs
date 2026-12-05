//! `cargo xtask bench jitspeed`: the jsspeed tests (SunSpider 1.0.2,
//! JetStream 2.2 subtests, our microbenchmarks) in oxjs with the
//! interpreter only versus the baseline JIT, interleaved.
//!
//! Each test runs `--runs` times (default 3) per configuration, the two
//! configurations alternating (and swapping order every run); a run reports
//! the median time per iteration of the shared harness, and the table shows
//! the median of the runs. Only `target/release/oxjs` is needed (no browser,
//! no Chrome). Results: `target/bench/jitspeed.{json,md}`.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use serde_json::{Value, json};

use super::jsbench::{self, Iters};
use super::stats;
use crate::suites::workspace_root;

const HELP: &str = "\
usage: cargo xtask bench jitspeed [options]

options:
  --runs <n>            runs per test and configuration (default 3)
  --js-filter <s>       only tests whose id (suite/name) contains <s>; repeatable
  --jit-threshold <n>   JIT tier-up threshold (default: the engine's)
  --quick               fewer iterations per run, no heavy JetStream tests
  --no-build            use the existing target/release/oxjs
  --opt                 compare the baseline JIT (OXJS_OPT=0, the \"interpreter\"
                        column) with the optimizing tier (OXJS_OPT=1, the \"jit\"
                        column), both with the JIT's iteration counts
  --jsir                compare opt1 (OXJS_JSIR=0, the \"interpreter\" column)
                        with JSIR (OXJS_JSIR=1, the \"jit\" column), both tiers on
  --against <exe>       compare another oxjs binary (the \"interpreter\" column,
                        e.g. a copy of main's) with target/release/oxjs (the
                        \"jit\" column), both in the configuration --config
  --config <c>          with --against: interp (OXJS_JIT=0), baseline
                        (OXJS_OPT=0) or opt (the default: both tiers)
";

struct Opts {
    runs: usize,
    filter: Vec<String>,
    threshold: Option<u32>,
    quick: bool,
    no_build: bool,
    opt: bool,
    jsir: bool,
    against: Option<std::path::PathBuf>,
    config: String,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        runs: 3,
        filter: Vec::new(),
        threshold: None,
        quick: false,
        no_build: false,
        opt: false,
        jsir: false,
        against: None,
        config: "opt".to_owned(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {a}"))
        };
        match a.as_str() {
            "--runs" => {
                o.runs = value()?
                    .parse::<usize>()
                    .map_err(|e| e.to_string())?
                    .clamp(1, 50);
            }
            "--js-filter" => o.filter.push(value()?),
            "--jit-threshold" => o.threshold = Some(value()?.parse().map_err(|_| "bad threshold")?),
            "--quick" => o.quick = true,
            "--no-build" => o.no_build = true,
            "--opt" => o.opt = true,
            "--jsir" => {
                o.opt = true;
                o.jsir = true;
            }
            "--against" => o.against = Some(value()?.into()),
            "--config" => {
                o.config = value()?;
                if !["interp", "baseline", "opt"].contains(&o.config.as_str()) {
                    return Err(format!("unknown configuration {}", o.config));
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(o)
}

/// One oxjs run of `script`: the median ms per iteration, or an error.
fn run_once(
    oxjs: &Path,
    script: &Path,
    jit: bool,
    threshold: Option<u32>,
    timeout: Duration,
    opts: &Opts,
) -> Result<f64, String> {
    let opt = opts.opt;
    let mut env = if opts.against.is_some() {
        match opts.config.as_str() {
            "interp" => vec![("OXJS_JIT", "0".to_owned())],
            "baseline" => vec![("OXJS_JIT", "1".to_owned()), ("OXJS_OPT", "0".to_owned())],
            _ => vec![("OXJS_JIT", "1".to_owned()), ("OXJS_OPT", "1".to_owned())],
        }
    } else if opts.jsir {
        vec![
            ("OXJS_JIT", "1".to_owned()),
            ("OXJS_OPT", "1".to_owned()),
            ("OXJS_JSIR", if jit { "1" } else { "0" }.to_owned()),
        ]
    } else if opt {
        vec![
            ("OXJS_JIT", "1".to_owned()),
            ("OXJS_OPT", if jit { "1" } else { "0" }.to_owned()),
        ]
    } else {
        vec![("OXJS_JIT", if jit { "1" } else { "0" }.to_owned())]
    };
    if let Some(t) = threshold {
        env.push(("OXJS_JIT_THRESHOLD", t.to_string()));
    }
    let v = jsbench::run_oxjs_env(oxjs, script, timeout, &env);
    match v["median_ms"].as_f64() {
        Some(ms) if v["ok"] == true => Ok(ms),
        _ => Err(v["error"].as_str().unwrap_or("failed").to_owned()),
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask bench jitspeed: {e}\n\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    if !opts.no_build {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        eprintln!("xtask bench jitspeed: building release oxjs");
        let ok = Command::new(cargo)
            .args(["build", "--release", "-p", "oxjs"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("xtask bench jitspeed: release build failed");
            return ExitCode::FAILURE;
        }
    }
    let oxjs = super::release_exe("oxjs");
    if !oxjs.is_file() {
        eprintln!("xtask bench jitspeed: {} is missing", oxjs.display());
        return ExitCode::FAILURE;
    }
    let dir = workspace_root().join("target").join("bench");
    let suites_dir = dir.join("suites");
    let sunspider = jsbench::fetch_sunspider(&suites_dir)
        .map_err(|e| eprintln!("xtask bench jitspeed: SunSpider: {e}"))
        .ok();
    let jetstream = jsbench::fetch_jetstream(&suites_dir)
        .map_err(|e| eprintln!("xtask bench jitspeed: JetStream: {e}"))
        .ok();
    let served = jetstream.as_ref().map(|d| format!("suites/{d}"));
    let jet_dir = jetstream.as_ref().map(|d| suites_dir.join(d));
    let mut tests = jsbench::tests(
        sunspider.as_deref(),
        jet_dir.as_deref().zip(served.as_deref()),
        opts.quick,
    );
    if !opts.filter.is_empty() {
        tests.retain(|t| opts.filter.iter().any(|f| t.id().contains(f.as_str())));
    }
    let iters = if opts.opt || (opts.against.is_some() && opts.config != "interp") {
        Iters::jit(opts.quick)
    } else {
        Iters::interpreter(opts.quick)
    };
    let timeout = Duration::from_secs(if opts.quick { 60 } else { 150 });
    let scripts = dir.join("jsbench").join("jitspeed");
    let _ = std::fs::create_dir_all(&scripts);

    let mut rows = Vec::new();
    for t in &tests {
        let script = scripts.join(format!("{}-{}.js", t.suite, t.name));
        if let Err(e) = jsbench::shell_script(&dir, t, iters)
            .and_then(|s| std::fs::write(&script, s).map_err(|e| e.to_string()))
        {
            eprintln!("xtask bench jitspeed: {}: {e}", t.id());
            continue;
        }
        let mut interp = Vec::new();
        let mut jit = Vec::new();
        let mut error = None;
        for run in 0..opts.runs {
            let order = if run % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            for on in order {
                let exe = match (&opts.against, on) {
                    (Some(a), false) => a.as_path(),
                    _ => oxjs.as_path(),
                };
                match run_once(exe, &script, on, opts.threshold, timeout, &opts) {
                    Ok(ms) if on => jit.push(ms),
                    Ok(ms) => interp.push(ms),
                    Err(e) => {
                        error = Some(format!("{} ({e})", if on { "jit" } else { "interpreter" }))
                    }
                }
            }
        }
        let i = stats::median(&interp);
        let j = stats::median(&jit);
        let speedup = i.zip(j).map(|(i, j)| i / j);
        eprintln!(
            "xtask bench jitspeed:   {:<40} interpreter {:>9} ms  jit {:>9} ms  {}",
            t.id(),
            i.map_or("-".into(), |v| format!("{v:.2}")),
            j.map_or("-".into(), |v| format!("{v:.2}")),
            speedup.map_or_else(|| error.clone().unwrap_or_default(), |s| format!("{s:.2}x")),
        );
        rows.push(json!({
            "suite": t.suite, "name": t.name,
            "interpreter_ms": i, "jit_ms": j, "speedup": speedup,
            "interpreter_runs": interp, "jit_runs": jit, "error": error,
        }));
    }
    let summary = summarize(&rows);
    let md = markdown(&rows, &summary, &opts);
    println!("{md}");
    let out = json!({
        "runs": opts.runs, "quick": opts.quick, "threshold": opts.threshold,
        "tests": rows, "summary": summary,
        "machine": super::machine_info(), "date": super::date_today(),
    });
    let _ = std::fs::write(
        dir.join("jitspeed.json"),
        serde_json::to_string_pretty(&out).unwrap_or_default(),
    );
    let _ = std::fs::write(dir.join("jitspeed.md"), &md);
    ExitCode::SUCCESS
}

/// Per suite: geometric means over the tests both configurations completed.
fn summarize(rows: &[Value]) -> Value {
    let mut out = serde_json::Map::new();
    for suite in jsbench::SOURCES.iter().map(|s| s.id) {
        let both: Vec<(f64, f64)> = rows
            .iter()
            .filter(|r| r["suite"] == suite)
            .filter_map(|r| Some((r["interpreter_ms"].as_f64()?, r["jit_ms"].as_f64()?)))
            .collect();
        if both.is_empty() {
            continue;
        }
        let i: Vec<f64> = both.iter().map(|p| p.0).collect();
        let j: Vec<f64> = both.iter().map(|p| p.1).collect();
        let s: Vec<f64> = both.iter().map(|p| p.0 / p.1).collect();
        out.insert(
            suite.to_owned(),
            json!({
                "tests": both.len(),
                "interpreter_geomean_ms": jsbench::geomean(&i),
                "jit_geomean_ms": jsbench::geomean(&j),
                "speedup_geomean": jsbench::geomean(&s),
            }),
        );
    }
    Value::Object(out)
}

fn markdown(rows: &[Value], summary: &Value, opts: &Opts) -> String {
    let f = |v: &Value| v.as_f64().map_or("—".to_owned(), |x| format!("{x:.2}"));
    let mut md = String::new();
    let title = match &opts.against {
        Some(a) => format!(
            "{} (the interpreter column) vs target/release/oxjs (the jit column), configuration {}",
            a.display(),
            opts.config
        ),
        None if opts.jsir => "opt1 (the interpreter column) vs JSIR (the jit column)".to_owned(),
        None if opts.opt => {
            "baseline JIT (the interpreter column) vs optimizing tier (the jit column)".to_owned()
        }
        None => "interpreter vs baseline JIT".to_owned(),
    };
    let _ = writeln!(
        md,
        "## oxjs: {title}\n\nMedian of {} interleaved runs per test (each run: median ms per iteration). JIT threshold: {}.\n",
        opts.runs,
        opts.threshold
            .map_or_else(|| "engine default".to_owned(), |t| t.to_string())
    );
    let _ = writeln!(
        md,
        "| Suite | Tests | Interpreter (geomean ms) | JIT (geomean ms) | Speedup (geomean) |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|");
    if let Some(m) = summary.as_object() {
        for (suite, s) in m {
            let _ = writeln!(
                md,
                "| {suite} | {} | {} | {} | {}× |",
                s["tests"],
                f(&s["interpreter_geomean_ms"]),
                f(&s["jit_geomean_ms"]),
                f(&s["speedup_geomean"])
            );
        }
    }
    let _ = writeln!(
        md,
        "\n| Test | Interpreter ms | JIT ms | Speedup |\n|---|---|---|---|"
    );
    for r in rows {
        let _ = writeln!(
            md,
            "| {}/{} | {} | {} | {} |",
            r["suite"].as_str().unwrap_or(""),
            r["name"].as_str().unwrap_or(""),
            f(&r["interpreter_ms"]),
            f(&r["jit_ms"]),
            r["speedup"].as_f64().map_or_else(
                || r["error"].as_str().unwrap_or("—").to_owned(),
                |s| format!("{s:.2}×")
            )
        );
    }
    md
}
