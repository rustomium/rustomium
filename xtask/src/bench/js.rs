//! JavaScript benchmark suites (Speedometer 3.1, JetStream 2.2,
//! MotionMark 1.3.2): where they come from, and the scripts that start them
//! and read their results, shared by the Chrome (CDP `Runtime.evaluate`)
//! and rustOmium (`rustomium-webview` `evaluate_js`) drivers.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A benchmark suite.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Suite {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    /// Official upstream repository and branch.
    pub(crate) repo: &'static str,
    pub(crate) branch: &'static str,
    pub(crate) license: &'static str,
    /// Page under `suites/<id>/`.
    pub(crate) path: &'static str,
    /// Truthy once the suite's page is ready to start.
    pub(crate) ready: &'static str,
    /// Starts the run (must return promptly).
    pub(crate) start: &'static str,
    /// Returns `{state: "running"|"done"|"error", score?, progress?, message?}`.
    pub(crate) poll: &'static str,
    /// Unit of the score.
    pub(crate) unit: &'static str,
    /// Unit of the per-subtest values `poll` reports (`subtests`), and
    /// whether higher values are better.
    pub(crate) subtest_unit: &'static str,
    pub(crate) subtests_higher_better: bool,
}

pub(crate) const SUITES: &[Suite] = &[
    Suite {
        id: "speedometer3",
        name: "Speedometer 3.1",
        repo: "https://github.com/WebKit/Speedometer.git",
        branch: "release/3.1",
        license: "BSD-2-Clause (see LICENSE in the checkout)",
        path: "index.html?startAutomatically=true",
        ready: "!!globalThis.benchmarkClient",
        start: "'auto-started'",
        poll: r#"(() => { const c = globalThis.benchmarkClient;
            if (!c) return {state: 'error', message: 'benchmarkClient missing'};
            if (!c._hasResults) return {state: 'running', progress: `${c._finishedTestCount ?? 0}/${c.stepCount ?? '?'}`};
            const s = c._metrics && c._metrics.Score;
            if (!s) return {state: 'error', message: 'run failed (no Score metric)'};
            const subtests = {};
            for (const [k, m] of Object.entries(c._metrics))
                if (!k.includes('/') && !/^(Iteration-|Geomean$|Score$)/.test(k)) subtests[k] = m.mean;
            const values = {};
            for (const [k, m] of Object.entries(c._metrics))
                if (!/^(Geomean$|Score$)/.test(k) && Array.isArray(m.values)) values[k] = m.values.map(v => Math.round(v * 10) / 10);
            const t0 = performance.timeOrigin;
            const marks = performance.getEntriesByType('measure').filter(e => /^(iteration-|suite-)/.test(e.name))
                .map(e => [e.name, Math.round(t0 + e.startTime), Math.round(e.duration * 10) / 10]);
            return {state: 'done', score: s.mean, delta: s.delta, subtests, values, marks};
        })()"#,
        unit: "runs/min",
        subtest_unit: "ms",
        subtests_higher_better: false,
    },
    Suite {
        id: "jetstream2",
        name: "JetStream 2.2",
        repo: "https://github.com/WebKit/JetStream.git",
        branch: "JetStream2.2",
        license: "BSD-2-Clause and per-benchmark licences (see the checkout)",
        path: "index.html",
        ready: r#"(() => { const s = document.getElementById('status');
            return !!s && (s.classList.contains('error') || !!s.querySelector('a') || /start/i.test(s.textContent)); })()"#,
        start: r#"(() => { const s = document.getElementById('status');
            if (s.classList.contains('error')) throw new Error(s.textContent.trim() + ` (typeof WebAssembly: ${typeof WebAssembly})`);
            // Keep each benchmark's iteration times (first, worst 4 and
            // average are scored from them) for the results' `values`.
            if (typeof DefaultBenchmark !== 'undefined' && !DefaultBenchmark.prototype.__kept) {
                const o = DefaultBenchmark.prototype.processResults;
                DefaultBenchmark.prototype.processResults = function (r) { this.__times = Array.from(r); return o.call(this, r); };
                DefaultBenchmark.prototype.__kept = true; }
            JetStream.start(); return 'started'; })()"#,
        poll: r#"(() => { const r = document.getElementById('result-summary');
            const s = document.getElementById('status');
            const subtests = {};
            for (const b of JetStream.benchmarks || []) {
                if (!b.endTime) continue;
                try { const v = b.score; if (Number.isFinite(v)) subtests[b.name] = v; } catch (e) {}
            }
            if (s && s.classList.contains('error')) return {state: 'error', message: s.textContent.trim().slice(0, 300), subtests};
            if (r && r.classList.contains('done')) { const e = r.querySelector('.score');
                const values = {};
                for (const b of JetStream.benchmarks || []) {
                    if (b.firstIteration != null) values[`${b.name}/first,worst4,average`] = [b.firstIteration, b.worst4, b.average].map(v => Math.round(v * 100) / 100);
                    if (Array.isArray(b.__times)) values[`${b.name}/ms`] = b.__times.map(v => Math.round(v * 10) / 10);
                }
                return {state: 'done', score: parseFloat(e ? e.textContent : r.textContent), subtests, values}; }
            const done = (JetStream.benchmarks || []).filter(b => b.endTime).length;
            const cur = (JetStream.benchmarks || []).find(b => b.startTime && !b.endTime);
            return {state: 'running', progress: `${done}/${(JetStream.benchmarks || []).length}`, subtests,
                message: (cur ? `running ${cur.name}; ` : '') + (s ? s.textContent.trim().slice(0, 120) : '')};
        })()"#,
        unit: "score",
        subtest_unit: "score",
        subtests_higher_better: true,
    },
    Suite {
        id: "motionmark",
        name: "MotionMark 1.3.2",
        repo: "https://github.com/WebKit/MotionMark.git",
        branch: "motionmark-release-1.3.2",
        license: "BSD-2-Clause (see LICENSE in the checkout)",
        path: "MotionMark/index.html",
        // (Also after the frame-rate detection, which would otherwise
        // switch the target frame rate while the first test runs.)
        ready: "typeof benchmarkController !== 'undefined' && typeof Suites !== 'undefined' && typeof benchmarkRunnerClient !== 'undefined' && typeof Strings !== 'undefined' && document.getElementById('start-button')?.textContent === Strings.text.runBenchmark",
        start: r#"(() => { window.__mmDone = false;
            const orig = benchmarkRunnerClient.didFinishLastIteration;
            benchmarkRunnerClient.didFinishLastIteration = function () { window.__mmDone = true;
                try { orig.call(this); } catch (e) { window.__mmErr = String(e); } };
            benchmarkController.startBenchmark(); return 'started'; })()"#,
        poll: r#"(() => { if (window.__mmDone) { const r = benchmarkRunnerClient.results;
                // Per-test scores of the first iteration.
                const subtests = {};
                try { const suites = r.results[0][Strings.json.results.tests];
                    for (const s in suites) for (const t in suites[s]) subtests[t] = suites[s][t][Strings.json.score];
                } catch (e) {}
                return {state: 'done', score: r ? r.score : null, subtests, message: window.__mmErr || ''}; }
            return {state: 'running', progress: document.body.className}; })()"#,
        unit: "score",
        subtest_unit: "score",
        subtests_higher_better: true,
    },
];

/// Clones the suites that are missing into `dir` (shallow, official
/// upstream branches). Returns one message per suite.
pub(crate) fn fetch_suites(dir: &Path) -> Vec<(String, Result<(), String>)> {
    let _ = std::fs::create_dir_all(dir);
    SUITES
        .iter()
        .map(|s| {
            let target = dir.join(s.id);
            if target
                .join(s.path.split('?').next().unwrap_or(s.path))
                .is_file()
            {
                return (s.id.to_owned(), Ok(()));
            }
            eprintln!(
                "xtask bench: downloading {} from {} (branch {})",
                s.name, s.repo, s.branch
            );
            let _ = std::fs::remove_dir_all(&target);
            let ok = Command::new("git")
                .args([
                    "clone", "--quiet", "--depth", "1", "--branch", s.branch, s.repo,
                ])
                .arg(&target)
                .status()
                .map_err(|e| format!("cannot run git: {e}"))
                .and_then(|st| {
                    if st.success() {
                        Ok(())
                    } else {
                        Err(format!("git clone failed ({st})"))
                    }
                });
            (s.id.to_owned(), ok)
        })
        .collect()
}

/// One suite run's outcome.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SuiteResult {
    pub(crate) completed: bool,
    pub(crate) score: Option<f64>,
    pub(crate) seconds: f64,
    pub(crate) message: String,
    pub(crate) progress: String,
    /// Per-subtest values (see [`Suite::subtest_unit`]); on a time-out,
    /// the subtests that completed.
    pub(crate) subtests: serde_json::Map<String, Value>,
    /// Per-iteration values of every metric the suite reports (steps and
    /// their sync/async parts included), when it reports them.
    pub(crate) values: serde_json::Map<String, Value>,
    /// The suite's own phase marks, when it reports them (Speedometer:
    /// `[name, start as Unix ms, duration ms]` of its iteration and suite
    /// measures, to line up engine statistics with time stamps).
    pub(crate) marks: Vec<Value>,
}

impl SuiteResult {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "completed": self.completed,
            "score": self.score,
            "seconds": (self.seconds * 10.0).round() / 10.0,
            "message": self.message,
            "last_progress": self.progress,
            "subtests": self.subtests,
            "values": self.values,
            "marks": self.marks,
        })
    }

    pub(crate) fn failed(message: impl Into<String>, seconds: f64) -> SuiteResult {
        SuiteResult {
            completed: false,
            score: None,
            seconds,
            message: message.into(),
            progress: String::new(),
            subtests: serde_json::Map::new(),
            values: serde_json::Map::new(),
            marks: Vec::new(),
        }
    }
}

/// Drives a suite through `eval` (a JS evaluation function with a timeout)
/// once its page has loaded: waits for `ready`, runs `start`, polls `poll`.
pub(crate) fn drive(
    suite: &Suite,
    timeout: Duration,
    interval: Duration,
    eval: &mut dyn FnMut(&str, Duration) -> Result<Value, String>,
) -> SuiteResult {
    let start = Instant::now();
    let deadline = start + timeout;
    let secs = || start.elapsed().as_secs_f64();
    // Ready.
    loop {
        match eval(suite.ready, Duration::from_secs(30)) {
            Ok(v) if truthy(&v) => break,
            Ok(_) => {}
            Err(e) if Instant::now() > deadline => {
                return SuiteResult::failed(format!("not ready: {e}"), secs());
            }
            Err(_) => {}
        }
        if Instant::now() > deadline {
            return SuiteResult::failed(
                "timed out waiting for the suite page to become ready",
                secs(),
            );
        }
        std::thread::sleep(interval / 4);
    }
    if let Err(e) = eval(suite.start, Duration::from_secs(60)) {
        return SuiteResult::failed(format!("start failed: {e}"), secs());
    }
    let mut progress = String::new();
    let mut status = String::new();
    let mut subtests = serde_json::Map::new();
    let mut last_report = Instant::now();
    loop {
        std::thread::sleep(interval);
        match eval(suite.poll, Duration::from_secs(120)) {
            Ok(v) => {
                if let Some(p) = v.get("progress").and_then(Value::as_str) {
                    progress = p.to_owned();
                }
                if let Some(m) = v.get("message").and_then(Value::as_str) {
                    log_subtest(&status, m);
                    status = m.to_owned();
                }
                if let Some(t) = v.get("subtests").and_then(Value::as_object)
                    && !t.is_empty()
                {
                    subtests = t.clone();
                }
                match v.get("state").and_then(Value::as_str) {
                    Some("done") => {
                        let score = v
                            .get("score")
                            .and_then(Value::as_f64)
                            .filter(|s| s.is_finite() && *s > 0.0);
                        return SuiteResult {
                            completed: score.is_some(),
                            score,
                            seconds: secs(),
                            message: match score {
                                Some(_) => v
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                None => format!("finished without a valid score: {v}"),
                            },
                            progress,
                            subtests,
                            values: v
                                .get("values")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default(),
                            marks: v
                                .get("marks")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default(),
                        };
                    }
                    Some("error") => {
                        let mut r = SuiteResult::failed(
                            v.get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("error")
                                .to_owned(),
                            secs(),
                        );
                        r.progress = progress;
                        r.subtests = subtests;
                        return r;
                    }
                    _ => {}
                }
            }
            Err(e) => {
                if Instant::now() > deadline {
                    let mut r = SuiteResult::failed(format!("poll failed: {e}"), secs());
                    r.progress = progress;
                    r.subtests = subtests;
                    return r;
                }
            }
        }
        if last_report.elapsed() > Duration::from_secs(30) {
            eprintln!(
                "xtask bench:   {} running {:.0}s, progress {progress} {status}",
                suite.id,
                secs()
            );
            last_report = Instant::now();
        }
        if Instant::now() > deadline {
            let mut r = SuiteResult::failed(
                match status.is_empty() {
                    true => format!("timed out after {}s", timeout.as_secs()),
                    false => format!(
                        "timed out after {}s (page status: {status})",
                        timeout.as_secs()
                    ),
                },
                secs(),
            );
            r.progress = progress;
            r.subtests = subtests;
            return r;
        }
    }
}

/// With `OXJS_EVENT_LOG` set, appends a `subtest` event to the engine's
/// event log when the suite starts running another subtest (its status
/// message `running <name>; ...` changed), so that the engine's events
/// (garbage collections, compilations) can be told apart by subtest.
fn log_subtest(old: &str, new: &str) {
    let name = |m: &str| {
        m.strip_prefix("running ")
            .and_then(|r| r.split(';').next())
            .map(str::to_owned)
    };
    let Some(n) = name(new) else {
        return;
    };
    if name(old).as_deref() == Some(n.as_str()) {
        return;
    }
    let Some(path) = std::env::var_os("OXJS_EVENT_LOG").filter(|p| !p.is_empty()) else {
        return;
    };
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3);
    let line = format!(
        "{ms:.3}\t{}\txtask\tsubtest\tname={n}\n",
        std::process::id()
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = f.write_all(line.as_bytes());
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_reads_scores_and_errors() {
        let suite = &SUITES[0];
        let mut polls = 0;
        let r = drive(
            suite,
            Duration::from_secs(30),
            Duration::from_millis(1),
            &mut |script, _| {
                if script == suite.ready {
                    return Ok(json!(true));
                }
                if script == suite.start {
                    return Ok(json!("ok"));
                }
                polls += 1;
                Ok(if polls < 2 {
                    json!({"state": "running", "progress": "1/2"})
                } else {
                    json!({"state": "done", "score": 12.5, "marks": [["iteration-0", 1_700_000_000_000_u64, 812.5]]})
                })
            },
        );
        assert!(r.completed);
        assert_eq!(r.score, Some(12.5));
        assert_eq!(r.progress, "1/2");
        assert_eq!(
            r.marks,
            vec![json!(["iteration-0", 1_700_000_000_000_u64, 812.5])]
        );
        assert_eq!(r.to_json()["marks"][0][0], "iteration-0");

        let r = drive(
            suite,
            Duration::from_secs(30),
            Duration::from_millis(1),
            &mut |script, _| {
                if script == suite.poll {
                    Ok(json!({"state": "error", "message": "no WebAssembly"}))
                } else {
                    Ok(json!(1))
                }
            },
        );
        assert!(!r.completed);
        assert_eq!(r.message, "no WebAssembly");

        let r = drive(
            suite,
            Duration::from_secs(30),
            Duration::from_millis(1),
            &mut |script, _| {
                if script == suite.start {
                    Err("ReferenceError: JetStream is not defined".into())
                } else {
                    Ok(json!(true))
                }
            },
        );
        assert!(r.message.starts_with("start failed"));
        assert!(truthy(&json!("x")) && !truthy(&json!(0)) && !truthy(&Value::Null));
    }
}
