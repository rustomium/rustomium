//! Headless WPT testharness.js runner (`cargo xtask wpt [filter]`).
//!
//! Each test (`.html`/`.htm`, and the window variant of `.any.js` /
//! `.window.js`) is loaded through the HTML parser and the script runtime
//! (`rustomium_script::Page`, no layout or rendering) at a
//! `http://web-platform.test:8000/` URL. Subresources (`/resources/…`,
//! `/common/…`, test-relative scripts) are served from the WPT checkout,
//! except `/resources/testharnessreport.js`, which is replaced by a reporter
//! that serializes the results through `console.log`. Timers run on
//! virtual time, and every test has a step budget (its timeout).
//!
//! Every subtest is one result id, `dom/nodes/Node-appendChild.html#<name>`.
//! A test that produces no results (harness error, budget exhausted, crash)
//! is recorded as a single failing id without `#`. XML tests (`.xhtml`,
//! `.xml`, `.svg`) are parsed with the XML parser and their scripts run in
//! document order after parsing. Expectations:
//! `tests/expectations/wpt.txt`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};
use serde_json::Value;

use crate::report::{self, Options, Outcome};
use crate::suites::{self, WPT};

/// Directories run by default.
const DIRS: &[&str] = &[
    "dom/nodes",
    "dom/events",
    "custom-elements",
    "custom-elements/parser",
    "custom-elements/reactions",
    "custom-elements/state",
    "custom-elements/upgrading",
    "shadow-dom",
    "shadow-dom/declarative",
    "shadow-dom/untriaged/events/event-dispatch",
    "shadow-dom/untriaged/events/event-retargeting",
    "shadow-dom/untriaged/shadow-trees/upper-boundary-encapsulation",
    // Forms (rustomium-forms).
    "html/semantics/forms",
    "html/semantics/forms/attributes-common-to-form-controls",
    "html/semantics/forms/constraints",
    "html/semantics/forms/form-control-infrastructure",
    "html/semantics/forms/form-submission-0",
    "html/semantics/forms/form-submission-target",
    "html/semantics/forms/resetting-a-form",
    "html/semantics/forms/textfieldselection",
    "html/semantics/forms/the-button-element",
    "html/semantics/forms/the-datalist-element",
    "html/semantics/forms/the-fieldset-element",
    "html/semantics/forms/the-form-element",
    "html/semantics/forms/the-input-element",
    "html/semantics/forms/the-label-element",
    "html/semantics/forms/the-legend-element",
    "html/semantics/forms/the-meter-element",
    "html/semantics/forms/the-optgroup-element",
    "html/semantics/forms/the-option-element",
    "html/semantics/forms/the-output-element",
    "html/semantics/forms/the-progress-element",
    "html/semantics/forms/the-select-element",
    "html/semantics/forms/the-textarea-element",
    // Web Crypto (secure context: `.https.` tests run at an https: URL).
    "WebCryptoAPI",
    "WebCryptoAPI/digest",
    "WebCryptoAPI/derive_bits_keys",
    "WebCryptoAPI/encrypt_decrypt",
    "WebCryptoAPI/generateKey",
    "WebCryptoAPI/import_export",
    "WebCryptoAPI/sign_verify",
    "WebCryptoAPI/wrapKey_unwrapKey",
    // Frames, postMessage and structured clone.
    "html/browsers/windows",
    "html/browsers/windows/browsing-context-names",
    "html/browsers/windows/nested-browsing-contexts",
    "html/infrastructure/safe-passing-of-structured-data",
    "webmessaging",
    // CSS Font Loading.
    "css/css-font-loading",
    // Ranges, selection, editing and the top layer.
    "dom/ranges",
    "selection",
    "selection/caret",
    "selection/contenteditable",
    "selection/shadow-dom",
    "html/semantics/popovers",
    "html/semantics/interactive-elements/the-dialog-element",
    "editing",
    "editing/other",
    "editing/plaintext-only",
    "editing/run",
];

/// Steps per test file (the per-test timeout).
const STEP_BUDGET: u64 = 400_000_000;

const ORIGIN: &str = "http://web-platform.test:8000";
/// Tests named `*.https.*` run in a secure context (as wptserve serves
/// them over HTTPS); nothing is actually encrypted here.
const HTTPS_ORIGIN: &str = "https://web-platform.test:8443";

const REPORTER: &str = r#"
(function () {
  if (typeof setup === "function") { setup({ output: false }); }
  add_completion_callback(function (tests, status) {
    var out = { status: status.status, message: status.message || null, tests: [] };
    for (var i = 0; i < tests.length; i++) {
      var t = tests[i];
      out.tests.push([String(t.name), t.status, t.message === undefined || t.message === null ? null : String(t.message)]);
    }
    console.log("__WPT_RESULTS__" + JSON.stringify(out));
  });
})();
"#;

#[derive(Debug)]
struct WptHost {
    root: PathBuf,
}

impl WptHost {
    fn path_for(&self, url: &str) -> Option<PathBuf> {
        // Every `*.web-platform.test` origin (other subdomains and ports
        // stand in for cross-origin servers) serves the checkout.
        let after_scheme = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))?;
        let slash = after_scheme.find('/').unwrap_or(after_scheme.len());
        let host = after_scheme[..slash].split(':').next().unwrap_or("");
        if !host.ends_with("web-platform.test") {
            return None;
        }
        let rest = &after_scheme[slash..];
        let rest = rest.split(['?', '#']).next()?;
        let mut path = self.root.clone();
        for seg in rest.split('/').filter(|s| !s.is_empty()) {
            if seg == ".." {
                path.pop();
            } else if seg != "." {
                path.push(seg);
            }
        }
        path.starts_with(&self.root).then_some(path)
    }
}

impl Host for WptHost {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if path == format!("{ORIGIN}/resources/testharnessreport.js")
            || path == format!("{HTTPS_ORIGIN}/resources/testharnessreport.js")
        {
            return FetchResponse::Ready(REPORTER.to_owned());
        }
        match self
            .path_for(url)
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            Some(s) if path.contains(".sub.") => FetchResponse::Ready(substitute(&s, path)),
            Some(s) => FetchResponse::Ready(s),
            None => FetchResponse::Failed,
        }
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        match self.fetch(url, FetchId(0)) {
            FetchResponse::Ready(s) => Some(s),
            _ => None,
        }
    }
}

/// wptserve's `.sub.` template substitution (the subset tests here use).
fn substitute(source: &str, url: &str) -> String {
    let https = url.starts_with("https:");
    let (scheme, port) = if https {
        ("https", "8443")
    } else {
        ("http", "8000")
    };
    let path = url
        .split_once("://")
        .and_then(|(_, r)| r.find('/').map(|i| &r[i..]))
        .unwrap_or("/");
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let pairs = [
        ("{{location[scheme]}}", scheme.to_owned()),
        ("{{location[host]}}", format!("web-platform.test:{port}")),
        ("{{location[port]}}", port.to_owned()),
        ("{{location[path]}}", path.to_owned()),
        ("{{host}}", "web-platform.test".to_owned()),
        ("{{domains[www]}}", "www.web-platform.test".to_owned()),
        ("{{domains[www1]}}", "www1.web-platform.test".to_owned()),
        ("{{domains[www2]}}", "www2.web-platform.test".to_owned()),
        (
            "{{hosts[alt][www]}}",
            "www.not-web-platform.test".to_owned(),
        ),
        ("{{hosts[alt][]}}", "not-web-platform.test".to_owned()),
        ("{{ports[http][0]}}", "8000".to_owned()),
        ("{{ports[https][0]}}", "8443".to_owned()),
    ];
    let mut out = source.to_owned();
    for (k, v) in pairs {
        out = out.replace(k, &v);
    }
    out
}

#[derive(Debug)]
struct Job {
    /// Test id (path relative to the WPT root, e.g. `dom/nodes/x.html`).
    id: String,
    /// The test's HTML.
    html: String,
}

/// The generated HTML for `.any.js` / `.window.js` tests, or `None` if the
/// test does not run in a window.
fn wrapper_for_js(rel: &str, source: &str) -> Option<String> {
    let mut scripts = Vec::new();
    let mut title = None;
    for line in source.lines() {
        let Some(meta) = line.trim().strip_prefix("// META:") else {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            break;
        };
        let meta = meta.trim();
        if let Some(s) = meta.strip_prefix("script=") {
            scripts.push(s.trim().to_owned());
        } else if let Some(t) = meta.strip_prefix("title=") {
            title = Some(t.trim().to_owned());
        } else if let Some(g) = meta.strip_prefix("global=")
            && rel.ends_with(".any.js")
        {
            let globals: Vec<&str> = g.split(',').map(str::trim).collect();
            if !globals
                .iter()
                .any(|g| matches!(*g, "window" | "default" | "*"))
            {
                return None;
            }
        }
    }
    let file = rel.rsplit('/').next().unwrap_or(rel);
    let mut html = String::from("<!doctype html>\n<meta charset=utf-8>\n");
    if let Some(t) = title {
        html.push_str(&format!("<title>{t}</title>\n"));
    }
    html.push_str("<script src=\"/resources/testharness.js\"></script>\n");
    html.push_str("<script src=\"/resources/testharnessreport.js\"></script>\n");
    for s in scripts {
        html.push_str(&format!("<script src=\"{s}\"></script>\n"));
    }
    html.push_str("<div id=log></div>\n");
    html.push_str(&format!("<script src=\"{file}\"></script>\n"));
    Some(html)
}

fn collect(
    root: &Path,
    opts: &Options,
    jobs: &mut Vec<Job>,
    skipped: &mut usize,
) -> Result<(), String> {
    for dir in DIRS {
        let full = root.join(dir);
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&full)
            .map_err(|e| format!("cannot read {}: {e}", full.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = format!("{dir}/{name}");
            let (id, html) = if name.ends_with(".any.js") || name.ends_with(".window.js") {
                let id = if let Some(base) = name.strip_suffix(".any.js") {
                    format!("{dir}/{base}.any.html")
                } else {
                    format!("{dir}/{}.html", name.trim_end_matches(".js"))
                };
                if !opts.matches(&id) {
                    continue;
                }
                let src = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                match wrapper_for_js(&rel, &src) {
                    Some(h) => (id, h),
                    None => continue,
                }
            } else if name.ends_with(".html") || name.ends_with(".htm") {
                if !opts.matches(&rel) || name.contains("-manual") {
                    continue;
                }
                let html = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                if !html.contains("testharness.js") {
                    continue;
                }
                (rel, html)
            } else if name.ends_with(".xhtml")
                || name.ends_with(".xht")
                || name.ends_with(".xml")
                || name.ends_with(".svg")
            {
                if !opts.matches(&rel) {
                    continue;
                }
                let src = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                if !src.contains("testharness.js") {
                    *skipped += 1;
                    continue;
                }
                (rel, src)
            } else {
                continue;
            };
            jobs.push(Job { id, html });
        }
    }
    Ok(())
}

/// The subtest results of one test file (by job index).
type FileResults = (usize, Vec<(String, Outcome)>);

fn status_name(s: i64) -> &'static str {
    match s {
        0 => "PASS",
        1 => "FAIL",
        2 => "TIMEOUT",
        3 => "NOTRUN",
        4 => "PRECONDITION_FAILED",
        _ => "?",
    }
}

fn run_test(root: &Path, job: &Job) -> Vec<(String, Outcome)> {
    let origin = if job.id.contains(".https.") {
        HTTPS_ORIGIN
    } else {
        ORIGIN
    };
    let mut page = Page::new(PageOptions {
        url: format!("{origin}/{}", job.id),
        scripting: true,
        host: Box::new(WptHost {
            root: root.to_path_buf(),
        }),
        console_to_stderr: std::env::var_os("WPT_LOG").is_some(),
        view: None,
    });
    page.set_step_limit(Some(STEP_BUDGET));
    let ct = if job.id.ends_with(".svg") {
        Some("image/svg+xml")
    } else if job.id.ends_with(".xml") {
        Some("application/xml")
    } else if job.id.ends_with(".xhtml") || job.id.ends_with(".xht") {
        Some("application/xhtml+xml")
    } else {
        None
    };
    let html = if job.id.contains(".sub.") {
        substitute(&job.html, &format!("{origin}/{}", job.id))
    } else {
        job.html.clone()
    };
    match ct {
        Some(ct) => page.load_xml(&html, ct, 120_000.0),
        None => page.load(&html, 120_000.0),
    }
    let console = page.take_console();
    let results = console
        .iter()
        .find_map(|m| m.text.strip_prefix("__WPT_RESULTS__"))
        .and_then(|j| serde_json::from_str::<Value>(j).ok());
    let Some(results) = results else {
        let why = if page.is_halted() {
            "step budget exhausted (timeout)".to_owned()
        } else {
            let errors = page.env().state.borrow().reported_errors.join("; ");
            format!("no results (harness did not complete); errors: {errors}")
        };
        return vec![(job.id.clone(), Outcome::Fail(why))];
    };
    let mut out = Vec::new();
    if let Some(tests) = results["tests"].as_array() {
        for t in tests {
            let name = t[0].as_str().unwrap_or("");
            let status = t[1].as_i64().unwrap_or(1);
            let id = format!("{}#{}", job.id, name.replace('\n', " "));
            let outcome = if status == 0 {
                Outcome::Pass
            } else {
                Outcome::Fail(format!(
                    "{}: {}",
                    status_name(status),
                    t[2].as_str().unwrap_or("")
                ))
            };
            out.push((id, outcome));
        }
    }
    let harness = results["status"].as_i64().unwrap_or(0);
    if harness != 0 || out.is_empty() {
        out.push((
            job.id.clone(),
            Outcome::Fail(format!(
                "harness status {harness}: {}",
                results["message"].as_str().unwrap_or("")
            )),
        ));
    }
    out
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let root = match suites::require(&WPT) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut jobs = Vec::new();
    let mut skipped = 0;
    if let Err(e) = collect(&root, &opts, &mut jobs, &mut skipped) {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "xtask: collected {} WPT test files ({skipped} non-testharness XML files skipped)",
        jobs.len()
    );
    let results: Mutex<Vec<FileResults>> = Mutex::new(Vec::new());
    let crashes = report::run_parallel(&jobs, |job| {
        let r = run_test(&root, job);
        let i = jobs
            .iter()
            .position(|j| std::ptr::eq(j, job))
            .unwrap_or(usize::MAX);
        if let Ok(mut v) = results.lock() {
            v.push((i, r));
        }
        Outcome::Pass
    });
    let mut results = results.into_inner().unwrap_or_default();
    for (i, c) in crashes.into_iter().enumerate() {
        if let Outcome::Crash(m) = c {
            results.push((i, vec![(jobs[i].id.clone(), Outcome::Crash(m))]));
        }
    }
    results.sort_by_key(|(i, _)| *i);
    let mut ids = Vec::new();
    let mut outcomes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut duplicates = 0usize;
    for (_, r) in results {
        for (id, o) in r {
            // Duplicate subtest names get a counter.
            let mut unique = id.clone();
            let mut n = 1;
            while !seen.insert(unique.clone()) {
                n += 1;
                unique = format!("{id} ({n})");
            }
            if n > 1 {
                duplicates += 1;
            }
            ids.push(unique);
            outcomes.push(o);
        }
    }
    // Many duplicate names usually mean a test re-ran itself (e.g. scripts
    // executing twice), which inflates the counts; make that visible.
    if duplicates > 0 {
        eprintln!(
            "xtask: warning: {duplicates} subtests had duplicate names (each counted separately with a \" (n)\" suffix)"
        );
    }
    let mut per_dir: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (id, o) in ids.iter().zip(&outcomes) {
        let dir = DIRS
            .iter()
            .find(|d| id.starts_with(&format!("{d}/")))
            .copied()
            .unwrap_or("other");
        let e = per_dir.entry(dir).or_default();
        e.1 += 1;
        if matches!(o, Outcome::Pass) {
            e.0 += 1;
        }
    }
    for (dir, (pass, total)) in &per_dir {
        println!(
            "  {dir}: {pass}/{total} subtests ({:.2}%)",
            *pass as f64 * 100.0 / (*total).max(1) as f64
        );
    }
    let run = report::Run {
        name: "wpt",
        command: "cargo xtask wpt",
        sources: &[&WPT],
    };
    report::finish(&run, &ids, &outcomes, &opts)
}
