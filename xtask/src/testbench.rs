//! `cargo xtask testbench`: one short report over compliance (the
//! conformance suites), page display (offline corpus vs Chrome),
//! JavaScript speed (suites that complete on an interpreter, vs Chrome)
//! and site compatibility (the latest `cargo xtask sitecompat` run).
//!
//! Writes `target/testbench/report.json`, `report.md` and `report.html`.
//! The previous `report.json` is kept as `report.prev.json` and used for
//! deltas; `--baseline <report.json>` flags slowdowns and lost passes
//! beyond a threshold (and fails the command).
//!
//! The measurements reuse `cargo xtask bench` (loopback server, recorded
//! corpus, Chrome over CDP, image diff); see `bench.rs`. The report itself
//! is a pure function of `report.json` (tested with fixtures below).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::bench::{self, proc};
use crate::suites::workspace_root;

const HELP: &str = "\
usage: cargo xtask testbench [options]

Writes target/testbench/report.md, report.html and report.json: compliance (conformance suites),
page display and JavaScript speed vs Chrome, and the latest site compatibility run.

options:
  --quick               fewer runs and iterations, no stress pages and no heavy JS tests
  --runs <n>            page-load runs per page and browser (default 5; --quick: 3)
  --no-chrome           rustOmium only (Chrome columns are marked as skipped)
  --chrome <path>       Chrome/Chromium/Edge executable (default: $CHROME, then auto-detect)
  --run-conformance     run the conformance suites first (default: use the latest results in
                        target/conformance/ and show their date)
  --sitecompat          run `cargo xtask sitecompat` first (live network; default: latest results)
  --only <sections>     comma-separated subset of compliance,display,js,sitecompat
  --baseline <file>     compare with an earlier report.json; slowdowns over the threshold and lost
                        passes are listed and make the command fail
  --threshold <pct>     slowdown threshold for --baseline (default 25)
  --no-build            use the existing target/release binaries
";

/// The conformance suites, in report order: (result file stem, title).
pub(crate) const SUITES: &[(&str, &str)] = &[
    ("test262", "test262 (JavaScript)"),
    ("test262-parse", "test262 parse-only (early errors)"),
    ("html5lib", "html5lib-tests (HTML parsing)"),
    ("url", "WPT URL, IDNA and data: URLs"),
    ("css", "css-parsing-tests"),
    ("wpt", "WPT testharness (DOM, events, forms, …)"),
    ("reftest", "WPT CSS and SVG reftests"),
];

/// `cargo xtask <args>` for each suite when `--run-conformance` is given.
const SUITE_COMMANDS: &[&[&str]] = &[
    &["test262"],
    &["test262", "--parse-only"],
    &["html5lib"],
    &["url"],
    &["css"],
    &["wpt"],
    &["reftest"],
];

#[derive(Debug, Clone, PartialEq)]
struct Opts {
    quick: bool,
    runs: usize,
    no_chrome: bool,
    chrome: Option<String>,
    run_conformance: bool,
    sitecompat: bool,
    only: Vec<String>,
    baseline: Option<PathBuf>,
    threshold: f64,
    no_build: bool,
}

const SECTIONS: &[&str] = &["compliance", "display", "js", "sitecompat"];

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        quick: false,
        runs: 0,
        no_chrome: false,
        chrome: None,
        run_conformance: false,
        sitecompat: false,
        only: Vec::new(),
        baseline: None,
        threshold: 25.0,
        no_build: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {a}"))
        };
        match a.as_str() {
            "--quick" => o.quick = true,
            "--runs" => {
                let v = value()?;
                o.runs = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid number {v:?}"))?
                    .clamp(1, 100);
            }
            "--no-chrome" => o.no_chrome = true,
            "--chrome" => o.chrome = Some(value()?),
            "--run-conformance" => o.run_conformance = true,
            "--sitecompat" => o.sitecompat = true,
            "--only" => {
                for s in value()?.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !SECTIONS.contains(&s) {
                        return Err(format!("unknown section {s} (sections: {SECTIONS:?})"));
                    }
                    o.only.push(s.to_owned());
                }
            }
            "--baseline" => o.baseline = Some(PathBuf::from(value()?)),
            "--threshold" => {
                let v = value()?;
                o.threshold = v
                    .parse::<f64>()
                    .ok()
                    .filter(|t| *t > 0.0)
                    .ok_or_else(|| format!("invalid threshold {v:?}"))?;
            }
            "--no-build" => o.no_build = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    if o.runs == 0 {
        o.runs = if o.quick { 3 } else { 5 };
    }
    Ok(o)
}

impl Opts {
    fn wants(&self, section: &str) -> bool {
        self.only.is_empty() || self.only.iter().any(|s| s == section)
    }

    /// Options for the `bench` sections.
    fn bench_args(&self) -> Vec<String> {
        let mut a = vec![
            "--runs".to_owned(),
            self.runs.to_string(),
            "--skip-reftest".into(),
            "--no-build".into(),
        ];
        if self.quick {
            a.push("--quick".into());
        }
        if self.no_chrome {
            a.push("--no-chrome".into());
        }
        if let Some(c) = &self.chrome {
            a.push("--chrome".into());
            a.push(c.clone());
        }
        a
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask testbench: {e}\n\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    if !opts.no_build
        && let Some(code) = bench::build_release("testbench", args)
    {
        return code;
    }
    let out_dir = workspace_root().join("target").join("testbench");
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("xtask testbench: cannot create {}: {e}", out_dir.display());
        return ExitCode::FAILURE;
    }
    let previous = read_json(&out_dir.join("report.json"));
    let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xtask"));
    let load_start = bench::cpu_load();

    if opts.run_conformance && opts.wants("compliance") {
        for cmd in SUITE_COMMANDS {
            eprintln!("xtask testbench: cargo xtask {}", cmd.join(" "));
            match proc::run(Command::new(&me).args(*cmd), Duration::from_secs(4 * 3600)) {
                Ok(r) => eprintln!(
                    "{}",
                    r.stdout
                        .lines()
                        .filter(|l| l.contains("passed"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                Err(e) => eprintln!("xtask testbench: {e}"),
            }
        }
    }
    if opts.sitecompat && opts.wants("sitecompat") {
        let mut cmd = Command::new(&me);
        cmd.args(["sitecompat", "--no-build"]);
        if opts.no_chrome {
            cmd.arg("--no-chrome");
        }
        if let Some(c) = &opts.chrome {
            cmd.args(["--chrome", c]);
        }
        // sitecompat bounds every capture itself; this is a backstop.
        let _ = cmd.stdin(Stdio::null()).status();
    }

    let mut sections = Vec::new();
    if opts.wants("display") {
        sections.extend(["pageload", "render"]);
    }
    if opts.wants("js") {
        sections.push("jsspeed");
    }
    let results = if sections.is_empty() {
        read_json(&workspace_root().join("target/bench/results.json"))
    } else {
        match bench::run_sections(&opts.bench_args(), &sections) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("xtask testbench: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    let conformance_dir = workspace_root().join("target").join("conformance");
    let sitecompat = read_json(&workspace_root().join("target/sitecompat/latest.json"));
    let header = header(&results, &opts, load_start);
    let mut report = json!({
        "testbench": 1,
        "header": header,
        "compliance": compliance(&conformance_dir, Some(&out_dir.join("conformance")), &previous),
        "display": if opts.wants("display") { display(&results) } else { previous["display"].clone() },
        "js": if opts.wants("js") { js(&results) } else { previous["js"].clone() },
        "sitecompat": sitecompat_summary(&sitecompat),
    });
    if !opts.wants("display") || !opts.wants("js") {
        report["header"]["partial"] = json!(format!(
            "sections not re-measured in this run were copied from the previous report: {}",
            ["display", "js"]
                .iter()
                .filter(|s| !opts.wants(s))
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // The copied measurements ran under the previous run's conditions.
        if !opts.wants("display") && !opts.wants("js") && previous["header"].is_object() {
            for k in [
                "cpu_load_percent_at_start",
                "cpu_load_percent_at_end",
                "runs",
                "quick",
            ] {
                report["header"][k] = previous["header"][k].clone();
            }
        }
    }
    let mut code = ExitCode::SUCCESS;
    if let Some(path) = &opts.baseline {
        let base = read_json(path);
        if base.is_null() {
            eprintln!("xtask testbench: cannot read baseline {}", path.display());
            return ExitCode::FAILURE;
        }
        let regressions = compare_baseline(&report, &base, opts.threshold);
        report["baseline"] = json!({
            "file": path.display().to_string(),
            "date": base["header"]["date"],
            "threshold_pct": opts.threshold,
            "regressions": regressions,
        });
        if !regressions.is_empty() {
            for r in &regressions {
                eprintln!("REGRESSION {r}");
            }
            code = ExitCode::FAILURE;
        }
    }
    if !previous.is_null() {
        let _ = std::fs::write(
            out_dir.join("report.prev.json"),
            serde_json::to_string_pretty(&previous).expect("serializes"),
        );
    }
    let written = std::fs::write(
        out_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serializes"),
    )
    .and_then(|()| std::fs::write(out_dir.join("report.md"), render_markdown(&report)))
    .and_then(|()| std::fs::write(out_dir.join("report.html"), render_html(&report)));
    if let Err(e) = written {
        eprintln!("xtask testbench: cannot write the report: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "xtask testbench: wrote {}",
        out_dir.join("report.md").display()
    );
    code
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// `YYYY-MM-DD` of a file's modification time (UTC).
fn file_date(path: &Path) -> Option<String> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let days = t.duration_since(UNIX_EPOCH).ok()?.as_secs() / 86_400;
    Some(civil_date(days as i64))
}

fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

// ------------------------------------------------------------------ header

fn header(results: &Value, opts: &Opts, load_start: Option<f64>) -> Value {
    let env = &results["environment"];
    let machine = if env["cpu"].is_string() {
        env.clone()
    } else {
        bench::machine_info()
    };
    let rustomium_version = env["rustomium"]["version"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            bench::browser_command(bench::release_exe("rustomium"))
                .arg("--version")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        });
    let rev = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(workspace_root())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    let rustc = Command::new("rustc")
        .arg("-V")
        .current_dir(workspace_root())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let chrome = if opts.no_chrome {
        json!("skipped (--no-chrome)")
    } else if let Some(name) = env["chrome"]["name"].as_str() {
        json!(format!(
            "{name} {}",
            env["chrome"]["version"].as_str().unwrap_or("?")
        ))
    } else {
        match bench::chrome::find(opts.chrome.as_deref()) {
            Ok(c) => json!(format!("{} {}", c.name, c.version)),
            Err(e) => json!(format!("not found ({e})")),
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    json!({
        "date": bench::date_today(),
        "unix_time": now,
        // Hardware and OS only: no host or user names.
        "machine": {
            "cpu": machine["cpu"],
            "cores": machine["cores"],
            "threads": machine["threads"],
            "ram_gb": machine["ram_gb"],
            "gpu": machine["gpu"],
            "os": machine["os"],
        },
        "rustomium": rustomium_version,
        "git_revision": rev,
        "rustc": rustc,
        "chrome": chrome,
        "quick": opts.quick,
        "runs": opts.runs,
        "cpu_load_percent_at_start": load_start,
        "cpu_load_percent_at_end": bench::cpu_load(),
    })
}

// ------------------------------------------------------------------ compliance

/// Pass counts of the conformance suites from `dir/<suite>.json`, with
/// the results' dates and deltas against the previous report. A filtered
/// run (`cargo xtask wpt <filter>`) does not describe the whole suite:
/// the last unfiltered result is used instead: from `cache` (where every
/// unfiltered result read here is saved, with its date), else from the
/// previous report.
pub(crate) fn compliance(dir: &Path, cache: Option<&Path>, previous: &Value) -> Value {
    let prev_rows = previous["compliance"]["suites"].as_array();
    let prev_row = |id: &str| {
        prev_rows
            .into_iter()
            .flatten()
            .find(|r| r["id"] == id)
            .cloned()
    };
    let mut rows = Vec::new();
    // The known suites, then any other suite result found in `dir`.
    let mut suites: Vec<(String, String)> = SUITES
        .iter()
        .map(|(id, t)| ((*id).to_owned(), (*t).to_owned()))
        .collect();
    let mut extra: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter(|p| read_json(p)["suite"].is_string())
        .filter_map(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
        .filter(|stem| !SUITES.iter().any(|(id, _)| id == stem))
        .collect();
    extra.sort();
    suites.extend(extra.into_iter().map(|s| (s.clone(), s)));
    for (id, title) in &suites {
        let (id, title) = (id.as_str(), title.as_str());
        let path = dir.join(format!("{id}.json"));
        let mut v = read_json(&path);
        let mut date = file_date(&path);
        let mut note: Option<String> = None;
        let prev = prev_row(id);
        if let Some(cache) = cache
            && v.is_object()
        {
            let cached = cache.join(format!("{id}.json"));
            match v["filter"].as_str().filter(|f| !f.is_empty()) {
                None => {
                    let mut c = v.clone();
                    c["date"] = json!(date);
                    let _ = std::fs::create_dir_all(cache).and_then(|()| {
                        std::fs::write(&cached, serde_json::to_string_pretty(&c).expect("json"))
                    });
                }
                Some(f) => {
                    let c = read_json(&cached);
                    if c["passed"].is_u64() {
                        note = Some(format!(
                            "latest run was filtered ({f}); last full run shown"
                        ));
                        date = c["date"].as_str().map(str::to_owned);
                        v = c;
                    }
                }
            }
        }
        if v.is_null() {
            rows.push(match prev {
                Some(mut p) => {
                    p["note"] = json!("no current result; copied from the previous report");
                    p["delta_passed"] = Value::Null;
                    p
                }
                None => json!({ "id": id, "title": title, "missing": true }),
            });
            continue;
        }
        let filter = v["filter"].as_str().filter(|f| !f.is_empty());
        if let (Some(f), Some(mut p)) = (filter, prev.clone())
            && p["filter"].is_null()
            && p["passed"].is_u64()
        {
            p["note"] = json!(format!(
                "latest run was filtered ({f}); unfiltered result from the previous report"
            ));
            p["delta_passed"] = Value::Null;
            rows.push(p);
            continue;
        }
        let passed = v["passed"].as_u64().unwrap_or(0);
        let total = v["total"].as_u64().unwrap_or(0);
        let delta = prev
            .as_ref()
            .filter(|p| p["total"].is_u64() && p["filter"].is_null())
            .and_then(|p| p["passed"].as_u64())
            .map(|pp| passed as i64 - pp as i64);
        rows.push(json!({
            "id": id,
            "title": title,
            "passed": passed,
            "total": total,
            "rate": if total > 0 { (passed as f64 * 10000.0 / total as f64).round() / 100.0 } else { 0.0 },
            "failed": v["failed"],
            "regressions": v["regressions"],
            "filter": filter,
            "sources": v["sources"],
            "date": date,
            "delta_passed": delta,
            "note": note.or_else(|| filter.map(|f| format!("filtered run ({f}): not the whole suite"))),
        }));
    }
    let complete: Vec<&Value> = rows.iter().filter(|r| r["passed"].is_u64()).collect();
    let passed: u64 = complete.iter().filter_map(|r| r["passed"].as_u64()).sum();
    let total: u64 = complete.iter().filter_map(|r| r["total"].as_u64()).sum();
    json!({
        "suites": rows,
        "passed": passed,
        "total": total,
        "note": "Pass counts from target/conformance/<suite>.json, written by `cargo xtask <suite>`; dates are the result files' dates.",
    })
}

// ------------------------------------------------------------------ display

fn med(v: &Value) -> Value {
    v["median"].clone()
}

/// Page display summary from bench results (`pageload`, `render`) and the
/// reftest result.
pub(crate) fn display(results: &Value) -> Value {
    let pl = &results["pageload"];
    let render = &results["render"];
    let rpages = render["pages"].as_array();
    let mut pages = Vec::new();
    for p in pl["pages"].as_array().into_iter().flatten() {
        let id = p["id"].as_str().unwrap_or("");
        let r = rpages
            .into_iter()
            .flatten()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap_or(Value::Null);
        pages.push(json!({
            "id": id,
            "name": p["name"],
            "real": p["url"] != "synthetic",
            "rustomium": { "first_paint_ms": med(&p["rustomium"]["first_paint_ms"]), "load_ms": med(&p["rustomium"]["load_ms"]), "errors": p["rustomium"]["errors"].as_array().map_or(0, Vec::len) },
            "chrome": { "first_paint_ms": med(&p["chrome"]["first_paint_ms"]), "load_ms": med(&p["chrome"]["load_ms"]), "skipped": p["chrome"]["skipped"] },
            "ssim": r["ssim"],
            "differing_pct": r["differing_pct"],
        }));
    }
    // Rendering-only pages (synthetic CSS tests).
    for r in rpages.into_iter().flatten() {
        if !pages.iter().any(|p| p["id"] == r["id"]) {
            pages.push(json!({ "id": r["id"], "name": r["name"], "real": false, "render_only": true, "ssim": r["ssim"], "differing_pct": r["differing_pct"] }));
        }
    }
    let real: Vec<&Value> = pages.iter().filter(|p| p["real"] == true).collect();
    let median_of = |who: &str, m: &str| {
        let v: Vec<f64> = real.iter().filter_map(|p| p[who][m].as_f64()).collect();
        bench::stats::median(&v).map(bench::stats::round)
    };
    let reftest = read_json(&workspace_root().join("target/conformance/reftest.json"));
    json!({
        "runs": pl["runs"],
        "pages": pages,
        "real_pages": real.len(),
        "median_real": {
            "rustomium": { "first_paint_ms": median_of("rustomium", "first_paint_ms"), "load_ms": median_of("rustomium", "load_ms") },
            "chrome": { "first_paint_ms": median_of("chrome", "first_paint_ms"), "load_ms": median_of("chrome", "load_ms") },
        },
        "similarity_real": render["summary_real_pages"],
        "similarity_css": render["summary_synthetic_css"],
        "reftest": if reftest["total"].is_u64() { json!({ "passed": reftest["passed"], "total": reftest["total"], "rate": reftest["pass_rate"] }) } else { Value::Null },
        "cpu_load_percent_after": pl["cpu_load_percent_after"],
    })
}

// ------------------------------------------------------------------ js

/// JavaScript speed summary from bench results (`jsspeed`, and the full
/// suites of `bench js` if they were ever run).
pub(crate) fn js(results: &Value) -> Value {
    let speed = &results["jsspeed"];
    let tests: Vec<Value> = speed["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let e = |who: &str| {
                let r = &t[who];
                if r["ok"] == true {
                    json!({ "ms": r["median_ms"], "iterations": r["iterations"], "warning": r["warning"] })
                } else {
                    json!({ "error": r["error"].as_str().or(r["skipped"].as_str()).unwrap_or("failed").chars().take(160).collect::<String>() })
                }
            };
            json!({ "suite": t["suite"], "name": t["name"], "oxjs": e("oxjs"), "rustomium": e("rustomium"), "chrome": e("chrome") })
        })
        .collect();
    let full: Vec<Value> = results["js"]["suites"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, s)| {
            let state = |r: &Value| {
                if r["completed"] == true {
                    json!({ "score": r["score"] })
                } else if let Some(sk) = r["skipped"].as_str() {
                    json!({ "skipped": sk })
                } else {
                    json!({ "did_not_complete": r["message"].as_str().unwrap_or("").chars().take(120).collect::<String>(), "progress": r["last_progress"] })
                }
            };
            json!({ "id": id, "name": s["name"], "unit": s["unit"], "rustomium": state(&s["rustomium"]), "chrome": state(&s["chrome"]) })
        })
        .collect();
    json!({
        "sources": speed["sources"],
        "summary": speed["summary"],
        "tests": tests,
        "full_suites": full,
        "full_suites_date": results["environment"]["date"],
        "method": speed["method"],
        "errors": speed["errors"],
    })
}

// ------------------------------------------------------------------ sitecompat

pub(crate) fn sitecompat_summary(latest: &Value) -> Value {
    if latest.is_null() {
        return Value::Null;
    }
    let sites: Vec<Value> = latest["sites"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            json!({
                "name": s["name"],
                "rustomium": s["rustomium"]["status"],
                "chrome": s["chrome"]["status"],
                "ssim": s["ssim"],
            })
        })
        .collect();
    json!({
        "date": latest["date"],
        "dir": latest["dir"],
        "rustomium": latest["rustomium"],
        "chrome": latest["chrome"],
        "summary": latest["summary"],
        "sites": sites,
    })
}

// ------------------------------------------------------------------ baseline

/// Regressions of `cur` against `base`: JS tests and suite geometric
/// means (oxjs and rustOmium) and real-page loads slower by more than
/// `threshold` percent, fewer conformance passes, sites that stopped
/// loading.
pub(crate) fn compare_baseline(cur: &Value, base: &Value, threshold: f64) -> Vec<String> {
    let mut out = Vec::new();
    let factor = 1.0 + threshold / 100.0;
    let mut slower = |what: String, now: Option<f64>, then: Option<f64>| {
        if let (Some(n), Some(t)) = (now, then)
            && t > 0.0
            && n > t * factor
        {
            out.push(format!(
                "{what}: {n:.1} ms vs {t:.1} ms (+{:.0}%)",
                (n / t - 1.0) * 100.0
            ));
        }
    };
    let find = |v: &Value, key: &str, suite: &Value, name: &Value| {
        v["js"][key]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["suite"] == *suite && t["name"] == *name)
            .cloned()
    };
    for t in cur["js"]["tests"].as_array().into_iter().flatten() {
        if let Some(b) = find(base, "tests", &t["suite"], &t["name"]) {
            for e in ["oxjs", "rustomium"] {
                slower(
                    format!(
                        "JS {}/{} ({e})",
                        t["suite"].as_str().unwrap_or(""),
                        t["name"].as_str().unwrap_or("")
                    ),
                    t[e]["ms"].as_f64(),
                    b[e]["ms"].as_f64(),
                );
            }
        }
    }
    for (id, s) in cur["js"]["summary"].as_object().into_iter().flatten() {
        for e in ["oxjs", "rustomium"] {
            slower(
                format!("JS {id} geometric mean ({e})"),
                s[e]["geomean_ms"].as_f64(),
                base["js"]["summary"][id][e]["geomean_ms"].as_f64(),
            );
        }
    }
    for p in cur["display"]["pages"].as_array().into_iter().flatten() {
        if p["real"] != true {
            continue;
        }
        let b = base["display"]["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|q| q["id"] == p["id"]);
        if let Some(b) = b {
            for m in ["first_paint_ms", "load_ms"] {
                slower(
                    format!("page {} {m}", p["id"].as_str().unwrap_or("")),
                    p["rustomium"][m].as_f64(),
                    b["rustomium"][m].as_f64(),
                );
            }
        }
    }
    for s in cur["compliance"]["suites"].as_array().into_iter().flatten() {
        let b = base["compliance"]["suites"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|q| q["id"] == s["id"]);
        if let (Some(n), Some(t)) = (s["passed"].as_u64(), b.and_then(|b| b["passed"].as_u64()))
            && n < t
            && s["filter"].is_null()
        {
            out.push(format!(
                "{}: {n} passes vs {t}",
                s["id"].as_str().unwrap_or("")
            ));
        }
    }
    for s in cur["sitecompat"]["sites"].as_array().into_iter().flatten() {
        let b = base["sitecompat"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|q| q["name"] == s["name"]);
        if let Some(b) = b
            && b["rustomium"] == "loaded"
            && s["rustomium"] != "loaded"
        {
            out.push(format!(
                "site {}: {} (was loaded)",
                s["name"].as_str().unwrap_or(""),
                s["rustomium"].as_str().unwrap_or("?")
            ));
        }
    }
    out
}

// ------------------------------------------------------------------ rendering

/// A number for tables: integers as is, otherwise 0–3 decimals.
fn num(v: &Value) -> String {
    if let Some(n) = v.as_u64() {
        return n.to_string();
    }
    match v.as_f64() {
        Some(x) if x.abs() >= 100.0 => format!("{x:.0}"),
        Some(x) if x.abs() >= 10.0 => format!("{x:.1}"),
        Some(x) if x.abs() >= 1.0 => format!("{x:.2}"),
        Some(x) => format!("{x:.3}"),
        None => "—".into(),
    }
}

fn ms(v: &Value) -> String {
    if v.is_null() {
        "—".into()
    } else {
        format!("{} ms", num(v))
    }
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn ratio(a: &Value, b: &Value) -> String {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) if b > 0.0 => format!("{}×", num(&json!(a / b))),
        _ => "—".into(),
    }
}

fn s<'a>(v: &'a Value, default: &'a str) -> &'a str {
    v.as_str().unwrap_or(default)
}

/// A rendered table: header and rows of cells (Markdown-safe text).
struct Table {
    head: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn new(head: &[&str]) -> Table {
        Table {
            head: head.iter().map(|h| (*h).to_owned()).collect(),
            rows: Vec::new(),
        }
    }

    fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    fn markdown(&self) -> String {
        let mut out = format!("| {} |\n|", self.head.join(" | "));
        for _ in &self.head {
            out.push_str("---|");
        }
        out.push('\n');
        for r in &self.rows {
            let _ = writeln!(out, "| {} |", r.join(" | ").replace('\n', " "));
        }
        out
    }

    fn html(&self) -> String {
        let mut out = String::from("<div class=wrap><table><thead><tr>");
        for h in &self.head {
            let _ = write!(out, "<th>{}</th>", inline_html(h));
        }
        out.push_str("</tr></thead><tbody>");
        for r in &self.rows {
            out.push_str("<tr>");
            for c in r {
                let _ = write!(out, "<td>{}</td>", inline_html(c));
            }
            out.push_str("</tr>");
        }
        out.push_str("</tbody></table></div>\n");
        out
    }
}

/// A report section: title, paragraphs (Markdown-safe text with `**bold**`
/// and `code` spans) and tables, rendered as Markdown or HTML.
struct Section {
    title: String,
    blocks: Vec<Block>,
}

enum Block {
    Para(String),
    Table(Table),
    List(Vec<String>),
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Minimal Markdown → HTML for table cells and paragraphs: `**bold**` and
/// `` `code` ``.
fn inline_html(text: &str) -> String {
    let mut out = String::new();
    let mut bold = false;
    let mut code = false;
    let mut rest = text;
    while !rest.is_empty() {
        if !code && rest.starts_with("**") {
            out.push_str(if bold { "</b>" } else { "<b>" });
            bold = !bold;
            rest = &rest[2..];
        } else if rest.starts_with('`') {
            out.push_str(if code { "</code>" } else { "<code>" });
            code = !code;
            rest = &rest[1..];
        } else {
            let c = rest.chars().next().expect("non-empty");
            out.push_str(&esc(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    if code {
        out.push_str("</code>");
    }
    if bold {
        out.push_str("</b>");
    }
    out
}

fn sections(r: &Value) -> (String, Vec<Section>) {
    let h = &r["header"];
    let m = &h["machine"];
    let mut intro = format!(
        "{} · rustOmium {} @ `{}` · {} · {} ({} cores / {} threads), {} GB RAM, {}",
        s(&h["date"], "?"),
        s(&h["rustomium"], "?")
            .trim_start_matches("rustomium ")
            .trim_start_matches("rustOmium/"),
        s(&h["git_revision"], "?"),
        s(&h["chrome"], "Chrome: ?"),
        s(&m["cpu"], "?"),
        num(&m["cores"]),
        num(&m["threads"]),
        num(&m["ram_gb"]),
        s(&m["os"], "?"),
    );
    if h["quick"] == true {
        intro.push_str(" · **quick run**");
    }
    let load = [
        &h["cpu_load_percent_at_start"],
        &h["cpu_load_percent_at_end"],
    ];
    if load.iter().any(|l| l.as_f64().is_some_and(|x| x >= 30.0)) {
        let _ = write!(
            intro,
            " · **Busy machine:** CPU load {}% at the start and {}% at the end (other builds were running), so absolute times are pessimistic; medians over {} runs.",
            num(load[0]),
            num(load[1]),
            num(&h["runs"])
        );
    } else {
        let _ = write!(intro, " · medians over {} runs.", num(&h["runs"]));
    }
    if let Some(p) = h["partial"].as_str() {
        let _ = write!(intro, " Note: {p}.");
    }
    let mut out = Vec::new();

    // Compliance.
    let c = &r["compliance"];
    let mut t = Table::new(&["Suite", "Passed", "Rate", "Δ", "Result date"]);
    for row in c["suites"].as_array().into_iter().flatten() {
        let title = s(&row["title"], s(&row["id"], "?")).to_owned();
        if row["missing"] == true {
            t.row(vec![
                title,
                "not run".into(),
                "—".into(),
                "—".into(),
                "—".into(),
            ]);
            continue;
        }
        let delta = match row["delta_passed"].as_i64() {
            Some(0) => "±0".to_owned(),
            Some(d) if d > 0 => format!("+{d}"),
            Some(d) => d.to_string(),
            None => "—".into(),
        };
        let mut date = s(&row["date"], "—").to_owned();
        if let Some(n) = row["note"].as_str() {
            let _ = write!(date, " ({n})");
        }
        t.row(vec![
            title,
            format!(
                "{} / {}",
                thousands(row["passed"].as_u64().unwrap_or(0)),
                thousands(row["total"].as_u64().unwrap_or(0))
            ),
            format!("**{:.2}%**", row["rate"].as_f64().unwrap_or(0.0)),
            delta,
            date,
        ]);
    }
    out.push(Section {
        title: "Compliance".into(),
        blocks: vec![
            Block::Table(t),
            Block::Para(
                "Δ: change in passes since the previous test bench run. Rerun the suites with `cargo xtask testbench --run-conformance` or `cargo xtask <suite>`.".into(),
            ),
        ],
    });

    // Page display.
    let d = &r["display"];
    let mut blocks = Vec::new();
    if d.is_null() || d["pages"].as_array().is_none_or(Vec::is_empty) {
        blocks.push(Block::Para("Not measured.".into()));
    } else {
        let mut t = Table::new(&[
            "Page",
            "rustOmium first paint / load",
            "Chrome first paint / load",
            "SSIM",
            "Pixels differing",
        ]);
        for p in d["pages"].as_array().into_iter().flatten() {
            if p["render_only"] == true {
                continue;
            }
            let pair = |who: &str| {
                if p[who]["skipped"].is_string() {
                    "skipped".to_owned()
                } else {
                    format!(
                        "{} / {}",
                        ms(&p[who]["first_paint_ms"]),
                        ms(&p[who]["load_ms"])
                    )
                }
            };
            t.row(vec![
                s(&p["name"], s(&p["id"], "?")).to_owned(),
                pair("rustomium"),
                pair("chrome"),
                num(&p["ssim"]),
                if p["differing_pct"].is_null() {
                    "—".into()
                } else {
                    format!("{}%", num(&p["differing_pct"]))
                },
            ]);
        }
        let mr = &d["median_real"];
        t.row(vec![
            format!("**Median of {} real pages**", num(&d["real_pages"])),
            format!(
                "**{} / {}**",
                ms(&mr["rustomium"]["first_paint_ms"]),
                ms(&mr["rustomium"]["load_ms"])
            ),
            format!(
                "**{} / {}**",
                ms(&mr["chrome"]["first_paint_ms"]),
                ms(&mr["chrome"]["load_ms"])
            ),
            format!("**{}** (mean)", num(&d["similarity_real"]["mean_ssim"])),
            format!(
                "**{}%** (median)",
                num(&d["similarity_real"]["median_differing_pct"])
            ),
        ]);
        blocks.push(Block::Table(t));
        let css = &d["similarity_css"];
        let mut para = String::new();
        if css["pages"].as_u64().is_some_and(|n| n > 0) {
            let _ = write!(
                para,
                "Synthetic CSS pages ({}): mean SSIM {}, median {}% of pixels differ. ",
                num(&css["pages"]),
                num(&css["mean_ssim"]),
                num(&css["median_differing_pct"])
            );
        }
        if d["reftest"]["total"].is_u64() {
            let _ = write!(
                para,
                "WPT CSS/SVG reftests: **{} / {} ({}%)**. ",
                thousands(d["reftest"]["passed"].as_u64().unwrap_or(0)),
                thousands(d["reftest"]["total"].as_u64().unwrap_or(0)),
                num(&d["reftest"]["rate"])
            );
        }
        para.push_str("Offline corpus replayed from a loopback server, 1280×800. rustOmium's first paint is its first display list, Chrome's is first-contentful-paint; load is the load event. Similarity: viewport screenshots after load, SSIM on luma (1 = identical), pixels whose channels differ by more than 16.");
        blocks.push(Block::Para(para));
    }
    out.push(Section {
        title: "Page display".into(),
        blocks,
    });

    // JavaScript.
    let j = &r["js"];
    let mut blocks = Vec::new();
    if j["summary"].as_object().is_none_or(Map::is_empty) {
        blocks.push(Block::Para("Not measured.".into()));
    } else {
        let mut t = Table::new(&[
            "Suite",
            "Tests",
            "oxjs (engine)",
            "rustOmium (browser)",
            "Chrome",
            "rustOmium / Chrome",
        ]);
        for (_, sm) in j["summary"].as_object().into_iter().flatten() {
            let cell = |who: &str| {
                format!(
                    "{} ({}/{})",
                    ms(&sm[who]["geomean_ms"]),
                    num(&sm[who]["completed"]),
                    num(&sm["tests"])
                )
            };
            let mut ratio_cell = match sm["rustomium_vs_chrome"]["geomean_ratio"].as_f64() {
                Some(x) => format!("**{}× slower**", num(&json!(x))),
                None => "—".into(),
            };
            if sm["checksum_mismatches"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                let _ = write!(
                    ratio_cell,
                    "; wrong result: {}",
                    sm["checksum_mismatches"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            t.row(vec![
                s(&sm["name"], "?").to_owned(),
                num(&sm["tests"]),
                cell("oxjs"),
                cell("rustomium"),
                cell("chrome"),
                ratio_cell,
            ]);
        }
        for fs in j["full_suites"].as_array().into_iter().flatten() {
            let state = |v: &Value| {
                if !v["score"].is_null() {
                    format!("{} {}", num(&v["score"]), s(&fs["unit"], ""))
                } else if v["skipped"].is_string() {
                    "skipped".into()
                } else {
                    "did not complete".into()
                }
            };
            t.row(vec![
                format!("{} (full run)", s(&fs["name"], "?")),
                "—".into(),
                "—".into(),
                state(&fs["rustomium"]),
                state(&fs["chrome"]),
                "—".into(),
            ]);
        }
        blocks.push(Block::Table(t));
        blocks.push(Block::Para(format!(
            "Geometric mean of the per-test median time per iteration (lower is better; completed/total tests in parentheses); the ratio is the geometric mean of per-test ratios. Same harness in all three: `oxjs` runs the engine alone, rustOmium runs the test page in its web view, Chrome (V8, JIT) the same page over CDP. Full-suite runs are from `cargo xtask bench js`{}.",
            j["full_suites_date"]
                .as_str()
                .map(|d| format!(" ({d})"))
                .unwrap_or_default()
        )));
        let srcs: Vec<String> = j["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|src| {
                let commit = src["commit"].as_str().unwrap_or("");
                format!(
                    "{}: {}{} ({})",
                    s(&src["name"], "?"),
                    s(&src["url"], ""),
                    if commit.is_empty() {
                        String::new()
                    } else {
                        format!(" @ `{}`", &commit[..commit.len().min(12)])
                    },
                    s(&src["license"], "?")
                )
            })
            .collect();
        if !srcs.is_empty() {
            blocks.push(Block::List(srcs));
        }
    }
    out.push(Section {
        title: "JavaScript speed".into(),
        blocks,
    });

    // Site compatibility.
    let sc = &r["sitecompat"];
    let mut blocks = Vec::new();
    if sc.is_null() {
        blocks.push(Block::Para(
            "No results yet: run `cargo xtask sitecompat` (live network).".into(),
        ));
    } else {
        let sm = &sc["summary"];
        let mut t = Table::new(&["Status", "rustOmium", "Chrome"]);
        for st in ["loaded", "blank", "error-page", "timeout", "crashed"] {
            if sm["rustomium"][st].as_u64().unwrap_or(0) + sm["chrome"][st].as_u64().unwrap_or(0)
                > 0
                || st == "loaded"
            {
                t.row(vec![
                    st.to_owned(),
                    num(&sm["rustomium"][st]),
                    num(&sm["chrome"][st]),
                ]);
            }
        }
        blocks.push(Block::Table(t));
        let not_loaded: Vec<String> = sc["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| x["rustomium"] != "loaded")
            .map(|x| format!("{} ({})", s(&x["name"], "?"), s(&x["rustomium"], "?")))
            .collect();
        blocks.push(Block::Para(format!(
            "{} live sites captured on {} (1280×900, headless). Mean SSIM vs Chrome over the {} sites both captured: **{}** (median {}).{} Gallery: `{}/index.html`.",
            num(&sm["sites"]),
            s(&sc["date"], "?"),
            num(&sm["compared"]),
            num(&sm["mean_ssim"]),
            num(&sm["median_ssim"]),
            if not_loaded.is_empty() {
                String::new()
            } else {
                format!(" Not loaded in rustOmium: {}.", not_loaded.join(", "))
            },
            s(&sc["dir"], "target/sitecompat")
        )));
    }
    out.push(Section {
        title: "Site compatibility".into(),
        blocks,
    });

    if let Some(b) = r["baseline"].as_object() {
        let regs: Vec<String> = b["regressions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect();
        let mut blocks = vec![Block::Para(format!(
            "Against `{}` ({}), threshold {}%: {}.",
            s(&b["file"], "?"),
            s(&b["date"], "?"),
            num(&b["threshold_pct"]),
            if regs.is_empty() {
                "no regressions".to_owned()
            } else {
                format!("**{} regressions**", regs.len())
            }
        ))];
        if !regs.is_empty() {
            blocks.push(Block::List(regs));
        }
        out.push(Section {
            title: "Regressions vs baseline".into(),
            blocks,
        });
    }

    // Details: per-test JavaScript times.
    if let Some(tests) = j["tests"].as_array().filter(|t| !t.is_empty()) {
        let mut t = Table::new(&["Test", "oxjs", "rustOmium", "Chrome", "rustOmium / Chrome"]);
        for x in tests {
            let cell = |who: &str| {
                if x[who]["ms"].is_null() {
                    format!(
                        "failed: {}",
                        s(&x[who]["error"], "?")
                            .chars()
                            .take(60)
                            .collect::<String>()
                            .replace('|', "/")
                    )
                } else {
                    ms(&x[who]["ms"])
                }
            };
            t.row(vec![
                format!("{}/{}", s(&x["suite"], "?"), s(&x["name"], "?")),
                cell("oxjs"),
                cell("rustomium"),
                cell("chrome"),
                ratio(&x["rustomium"]["ms"], &x["chrome"]["ms"]),
            ]);
        }
        out.push(Section {
            title: "Details: JavaScript tests (median ms per iteration)".into(),
            blocks: vec![Block::Table(t)],
        });
    }
    (intro, out)
}

/// `report.md`.
pub(crate) fn render_markdown(r: &Value) -> String {
    let (intro, secs) = sections(r);
    let mut md = format!("# rustOmium test bench\n\n{intro}\n");
    for sec in secs {
        let _ = write!(md, "\n## {}\n\n", sec.title);
        for b in sec.blocks {
            match b {
                Block::Para(p) => {
                    let _ = writeln!(md, "{p}\n");
                }
                Block::Table(t) => {
                    let _ = writeln!(md, "{}", t.markdown());
                }
                Block::List(items) => {
                    for i in items {
                        let _ = writeln!(md, "- {i}");
                    }
                    md.push('\n');
                }
            }
        }
    }
    md.push_str("Reproduce: `cargo xtask testbench` (see `xtask/src/testbench.rs`).\n");
    md
}

/// `report.html` (self-contained, light and dark).
pub(crate) fn render_html(r: &Value) -> String {
    let (intro, secs) = sections(r);
    let mut h = String::from(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>rustOmium test bench</title><style>\
         :root{color-scheme:light dark;--bg:#fbfbfa;--fg:#1d1d1f;--muted:#5f6368;--line:#dadce0;--head:#f1f3f4}\
         @media (prefers-color-scheme:dark){:root{--bg:#141414;--fg:#e8eaed;--muted:#9aa0a6;--line:#3c4043;--head:#202124}}\
         body{font:15px/1.5 system-ui,sans-serif;margin:0 auto;max-width:1100px;padding:16px;background:var(--bg);color:var(--fg)}\
         h1{font-size:1.6em;margin:.2em 0}h2{font-size:1.2em;margin-top:1.6em;border-bottom:1px solid var(--line)}\
         .intro{color:var(--muted)}.wrap{overflow-x:auto}table{border-collapse:collapse;font-variant-numeric:tabular-nums}\
         th,td{border:1px solid var(--line);padding:4px 8px;text-align:left;vertical-align:top}th{background:var(--head)}\
         code{font-size:.92em}</style>\n<h1>rustOmium test bench</h1>\n",
    );
    let _ = writeln!(h, "<p class=intro>{}</p>", inline_html(&intro));
    for sec in secs {
        let _ = writeln!(h, "<h2>{}</h2>", esc(&sec.title));
        for b in sec.blocks {
            match b {
                Block::Para(p) => {
                    let _ = writeln!(h, "<p>{}</p>", inline_html(&p));
                }
                Block::Table(t) => h.push_str(&t.html()),
                Block::List(items) => {
                    h.push_str("<ul>");
                    for i in items {
                        let _ = write!(h, "<li>{}</li>", inline_html(&i));
                    }
                    h.push_str("</ul>\n");
                }
            }
        }
    }
    h.push_str("<p class=intro>Reproduce: <code>cargo xtask testbench</code>.</p></html>\n");
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report as `run` assembles it, with every section present.
    fn fixture() -> Value {
        json!({
            "testbench": 1,
            "header": {
                "date": "2026-11-22", "machine": { "cpu": "Test CPU", "cores": 8, "threads": 16, "ram_gb": 32.0, "os": "Windows 11 Pro" },
                "rustomium": "rustomium 0.1.0", "git_revision": "abc1234", "chrome": "Google Chrome 157.0", "runs": 5,
                "cpu_load_percent_at_start": 85.0, "cpu_load_percent_at_end": 90.0, "quick": false,
            },
            "compliance": { "suites": [
                { "id": "test262", "title": "test262 (JavaScript)", "passed": 99296, "total": 100569, "rate": 98.73, "date": "2026-11-22", "delta_passed": 12 },
                { "id": "wpt", "title": "WPT testharness", "passed": 16179, "total": 25862, "rate": 62.56, "date": "2026-11-21", "delta_passed": null, "filter": "WebCryptoAPI", "note": "filtered run (WebCryptoAPI): not the whole suite" },
                { "id": "css", "title": "css-parsing-tests", "missing": true },
            ] },
            "display": {
                "runs": 5, "real_pages": 1,
                "pages": [
                    { "id": "wikipedia", "name": "Wikipedia article", "real": true,
                      "rustomium": { "first_paint_ms": 143.0, "load_ms": 941.0 }, "chrome": { "first_paint_ms": 132.0, "load_ms": 120.0 },
                      "ssim": 0.83, "differing_pct": 8.7 },
                    { "id": "css-flex", "name": "Flex", "real": false, "render_only": true, "ssim": 0.99, "differing_pct": 0.7 },
                ],
                "median_real": { "rustomium": { "first_paint_ms": 143.0, "load_ms": 941.0 }, "chrome": { "first_paint_ms": 132.0, "load_ms": 120.0 } },
                "similarity_real": { "pages": 1, "mean_ssim": 0.83, "median_differing_pct": 8.7 },
                "similarity_css": { "pages": 1, "mean_ssim": 0.99, "median_differing_pct": 0.7 },
                "reftest": { "passed": 6501, "total": 8790, "rate": 73.96 },
            },
            "js": {
                "summary": { "micro": {
                    "name": "rustOmium microbenchmarks", "tests": 2,
                    "oxjs": { "completed": 2, "geomean_ms": 200.0 }, "rustomium": { "completed": 1, "geomean_ms": 250.0 }, "chrome": { "completed": 2, "geomean_ms": 2.0 },
                    "rustomium_vs_chrome": { "tests": 1, "geomean_ratio": 125.0 }, "checksum_mismatches": [],
                } },
                "tests": [
                    { "suite": "micro", "name": "calls", "oxjs": { "ms": 200.0 }, "rustomium": { "ms": 250.0 }, "chrome": { "ms": 2.0 } },
                    { "suite": "micro", "name": "json", "oxjs": { "ms": 200.0 }, "rustomium": { "error": "TypeError: x | y" }, "chrome": { "ms": 2.0 } },
                ],
                "full_suites": [ { "id": "speedometer3", "name": "Speedometer 3.1", "unit": "runs/min", "rustomium": { "did_not_complete": "timed out" }, "chrome": { "score": 24.3 } } ],
                "sources": [ { "name": "JetStream 2.2 subtests", "url": "https://github.com/WebKit/JetStream", "commit": "332d8ee1e4d5c40d9492", "license": "BSD-2-Clause" } ],
            },
            "sitecompat": {
                "date": "2026-11-22", "dir": "target/sitecompat/2026-11-22",
                "summary": { "sites": 2, "compared": 1, "mean_ssim": 0.7, "median_ssim": 0.7,
                             "rustomium": { "loaded": 1, "timeout": 1 }, "chrome": { "loaded": 2 } },
                "sites": [ { "name": "wiki", "rustomium": "loaded", "chrome": "loaded", "ssim": 0.7 },
                           { "name": "nyt", "rustomium": "timeout", "chrome": "loaded" } ],
            },
        })
    }

    #[test]
    fn renders_report_from_fixture() {
        let md = render_markdown(&fixture());
        for needle in [
            "# rustOmium test bench",
            "## Compliance",
            "| test262 (JavaScript) | 99,296 / 100,569 | **98.73%** | +12 | 2026-11-22 |",
            "filtered run (WebCryptoAPI)",
            "| css-parsing-tests | not run |",
            "143 ms / 941 ms",
            "**Median of 1 real pages**",
            "WPT CSS/SVG reftests: **6,501 / 8,790 (74.0%)**",
            "| rustOmium microbenchmarks | 2 | 200 ms (2/2) | 250 ms (1/2) | 2.00 ms (2/2) | **125× slower** |",
            "Speedometer 3.1 (full run)",
            "did not complete",
            "24.3 runs/min",
            "@ `332d8ee1e4d5`",
            "Not loaded in rustOmium: nyt (timeout)",
            "**Busy machine:**",
            "failed: TypeError: x / y",
        ] {
            assert!(md.contains(needle), "missing {needle:?} in\n{md}");
        }
        // No machine or user names leak into the report.
        assert!(!md.contains("Users") && !md.contains("C:\\"));
        let html = render_html(&fixture());
        assert!(html.contains("<b>98.73%</b>") && html.contains("<code>332d8ee1e4d5</code>"));
        assert!(html.contains("TypeError: x | y") || html.contains("TypeError: x / y"));
        assert!(html.contains("prefers-color-scheme:dark"));
    }

    #[test]
    fn renders_empty_report() {
        let md = render_markdown(&json!({ "header": {}, "compliance": { "suites": [] } }));
        assert!(md.contains("## Page display\n\nNot measured."));
        assert!(md.contains("No results yet"));
    }

    #[test]
    fn baseline_flags_slowdowns_and_lost_passes() {
        let base = fixture();
        let mut cur = fixture();
        cur["js"]["tests"][0]["oxjs"]["ms"] = json!(300.0); // +50%
        cur["js"]["tests"][0]["rustomium"]["ms"] = json!(260.0); // +4%
        cur["display"]["pages"][0]["rustomium"]["load_ms"] = json!(2000.0);
        cur["compliance"]["suites"][0]["passed"] = json!(99000);
        cur["sitecompat"]["sites"][0]["rustomium"] = json!("blank");
        let r = compare_baseline(&cur, &base, 25.0);
        assert_eq!(r.len(), 4, "{r:?}");
        assert!(r[0].starts_with("JS micro/calls (oxjs): 300.0 ms vs 200.0 ms (+50%)"));
        assert!(r.iter().any(|x| x.starts_with("page wikipedia load_ms")));
        assert!(r.iter().any(|x| x == "test262: 99000 passes vs 99296"));
        assert!(r.iter().any(|x| x == "site wiki: blank (was loaded)"));
        assert!(compare_baseline(&base, &base, 25.0).is_empty());
    }

    #[test]
    fn reads_conformance_results() {
        let dir = std::env::temp_dir().join(format!("rustomium-testbench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("css.json"),
            r#"{"suite":"css","passed":90,"total":100,"failed":10,"filter":null}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("wpt.json"),
            r#"{"suite":"wpt","passed":5,"total":10,"filter":"dom/nodes"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("wpt-extra.json"),
            r#"{"suite":"wpt-extra","passed":1,"total":2}"#,
        )
        .unwrap();
        std::fs::write(dir.join("reftest-directories.json"), r#"{"css/a":{}}"#).unwrap();
        let prev = json!({ "compliance": { "suites": [
            { "id": "css", "passed": 85, "total": 100 },
            { "id": "wpt", "passed": 900, "total": 1000, "rate": 90.0, "filter": null },
        ] } });
        let c = compliance(&dir, None, &prev);
        // With a cache: unfiltered results are saved, filtered ones replaced.
        let cache = dir.join("cache");
        let _ = compliance(&dir, Some(&cache), &Value::Null);
        assert!(cache.join("css.json").is_file() && !cache.join("wpt.json").exists());
        std::fs::write(
            cache.join("wpt.json"),
            r#"{"suite":"wpt","passed":7,"total":10,"date":"2026-01-02"}"#,
        )
        .unwrap();
        let c2 = compliance(&dir, Some(&cache), &Value::Null);
        let w = c2["suites"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "wpt")
            .unwrap()
            .clone();
        assert_eq!(
            (w["passed"].clone(), w["date"].clone()),
            (json!(7), json!("2026-01-02"))
        );
        assert!(w["note"].as_str().unwrap().contains("last full run"));
        let row = |id: &str| {
            c["suites"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(row("css")["delta_passed"], 5);
        assert_eq!(row("css")["rate"], 90.0);
        assert!(row("css")["date"].as_str().is_some_and(|d| d.len() == 10));
        // Filtered run: the previous unfiltered result is kept.
        assert_eq!(row("wpt")["passed"], 900);
        assert!(row("wpt")["note"].as_str().unwrap().contains("filtered"));
        assert_eq!(row("test262")["missing"], true);
        // Unknown suites are listed after the known ones; other JSON is not.
        assert_eq!(c["suites"].as_array().unwrap().len(), SUITES.len() + 1);
        assert_eq!(row("wpt-extra")["rate"], 50.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarizes_bench_results() {
        let results = json!({
            "pageload": { "runs": 3, "pages": [
                { "id": "a", "name": "A", "url": "https://a/", "rustomium": { "first_paint_ms": { "median": 10.0 }, "load_ms": { "median": 20.0 } }, "chrome": { "first_paint_ms": { "median": 5.0 }, "load_ms": { "median": 6.0 } } },
                { "id": "s", "name": "S", "url": "synthetic", "rustomium": { "first_paint_ms": { "median": 1.0 } }, "chrome": { "skipped": "no" } },
            ] },
            "render": { "pages": [ { "id": "a", "ssim": 0.9, "differing_pct": 3.0 }, { "id": "css-x", "name": "X", "ssim": 1.0 } ],
                        "summary_real_pages": { "pages": 1, "mean_ssim": 0.9 } },
            "jsspeed": { "tests": [ { "suite": "micro", "name": "calls", "oxjs": { "ok": true, "median_ms": 3.0 }, "rustomium": { "ok": false, "error": "boom" }, "chrome": { "ok": false, "skipped": "no Chrome" } } ], "summary": {} },
            "js": { "suites": { "jetstream2": { "name": "JetStream 2.2", "unit": "score", "rustomium": { "completed": false, "message": "no WebAssembly" }, "chrome": { "completed": true, "score": 298.4 } } } },
        });
        let d = display(&results);
        assert_eq!(d["real_pages"], 1);
        assert_eq!(d["median_real"]["rustomium"]["load_ms"], 20.0);
        assert_eq!(d["pages"][0]["ssim"], 0.9);
        assert_eq!(d["pages"].as_array().unwrap().len(), 3);
        let j = js(&results);
        assert_eq!(j["tests"][0]["oxjs"]["ms"], 3.0);
        assert_eq!(j["tests"][0]["rustomium"]["error"], "boom");
        assert_eq!(j["tests"][0]["chrome"]["error"], "no Chrome");
        assert_eq!(j["full_suites"][0]["chrome"]["score"], 298.4);
        assert_eq!(
            j["full_suites"][0]["rustomium"]["did_not_complete"],
            "no WebAssembly"
        );
        assert!(sitecompat_summary(&Value::Null).is_null());
    }

    #[test]
    fn parses_options() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse_opts(&a(&["--quick", "--no-chrome", "--only", "js,compliance"])).unwrap();
        assert_eq!((o.quick, o.runs, o.no_chrome), (true, 3, true));
        assert!(o.wants("js") && !o.wants("display"));
        assert!(o.bench_args().contains(&"--quick".to_owned()));
        assert_eq!(parse_opts(&[]).unwrap().runs, 5);
        assert!(parse_opts(&a(&["--only", "bogus"])).is_err());
        assert!(parse_opts(&a(&["--threshold", "-1"])).is_err());
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(
            inline_html("**a** `<b>`"),
            "<b>a</b> <code>&lt;b&gt;</code>"
        );
    }
}
