//! rustOmium side of the JS benchmarks: `xtask bench __js <suite> <url>
//! <timeout-s>` runs one suite in a [`rustomium_webview::WebView`] (the
//! engine on threads of this process) and prints one JSON line. The
//! harness runs it as a child process so a crash or hang cannot take the
//! whole benchmark run down.

use std::collections::VecDeque;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustomium_webview::{ConsoleLevel, WebView, WebViewEvent, WebViewOptions};
use serde_json::json;

use super::js;

/// Console errors kept for the report.
const KEEP_ERRORS: usize = 20;

pub(crate) fn run_js_child(args: &[String]) -> ExitCode {
    let (Some(id), Some(url), Some(timeout)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("usage: xtask bench __js <suite> <url> <timeout-s>");
        return ExitCode::FAILURE;
    };
    let Some(suite) = js::SUITES.iter().find(|s| s.id == id) else {
        eprintln!("unknown suite {id}");
        return ExitCode::FAILURE;
    };
    let timeout = Duration::from_secs(timeout.parse().unwrap_or(600));
    let throttling = power_throttling_off();
    let start = Instant::now();
    // `RUSTOMIUM_TRACE=<file.json>`: a performance trace of the run (the
    // engine runs on threads of this process).
    let trace_file = std::env::var_os("RUSTOMIUM_TRACE").filter(|f| !f.is_empty());
    if trace_file.is_some() {
        rustomium_base::trace::begin();
    }
    let mut view = match WebView::new(WebViewOptions {
        size: (1280.0, 800.0),
        forward_console: true,
        ..WebViewOptions::default()
    }) {
        Ok(v) => v,
        Err(e) => {
            println!(
                "{}",
                js::SuiteResult::failed(format!("cannot start the engine: {e}"), 0.0).to_json()
            );
            return ExitCode::SUCCESS;
        }
    };
    let mut errors: VecDeque<String> = VecDeque::new();
    let collect = |view: &mut WebView, errors: &mut VecDeque<String>| {
        for event in view.poll_events() {
            match event {
                WebViewEvent::Console {
                    level: ConsoleLevel::Error,
                    message,
                } => {
                    if errors.len() == KEEP_ERRORS {
                        errors.pop_front();
                    }
                    errors.push_back(message.chars().take(300).collect());
                }
                WebViewEvent::Crashed => errors.push_back("renderer crashed".into()),
                _ => {}
            }
        }
    };
    let result = match view.load_url(url) {
        Err(e) => js::SuiteResult::failed(format!("cannot load {url}: {e}"), 0.0),
        Ok(()) => {
            let load = view.wait_until_loaded(Duration::from_secs(180));
            collect(&mut view, &mut errors);
            match load {
                Err(e) if e.to_string().contains("crash") => js::SuiteResult::failed(
                    format!("page load failed: {e}"),
                    start.elapsed().as_secs_f64(),
                ),
                _ => js::drive(suite, timeout, Duration::from_secs(2), &mut |script, t| {
                    let r = view
                        .evaluate_js_blocking(script, t)
                        .map_err(|e| e.to_string());
                    collect(&mut view, &mut errors);
                    r
                }),
            }
        }
    };
    let mut out = result.to_json();
    out["console_errors"] = json!(errors);
    out["engine_seconds"] = json!(start.elapsed().as_secs());
    out["power_throttling"] = json!(throttling);
    if let Some(file) = trace_file {
        let traces = rustomium_base::trace::end(Duration::from_secs(10));
        let json = rustomium_base::trace::to_chrome_json(&traces, &[]);
        if let Err(e) = std::fs::write(&file, json) {
            eprintln!("cannot write {}: {e}", file.to_string_lossy());
        }
    }
    // (With `RUSTOMIUM_VERIFY_STYLE`, the renderer prints its totals when
    // it exits: wait for it.)
    if std::env::var_os("RUSTOMIUM_VERIFY_STYLE").is_some() {
        view.close(Duration::from_secs(60));
    }
    println!("{out}");
    ExitCode::SUCCESS
}

/// Opts the benchmark child out of Windows' execution-speed power
/// throttling (EcoQoS), which can slow a whole run by ~40 % when the
/// system considers the window in the background: `"off"`, or `"on"` if
/// the request failed (`"n/a"` elsewhere).
fn power_throttling_off() -> &'static str {
    match (cfg!(windows), rustomium_ipc::os::disable_power_throttling()) {
        (false, _) => "n/a",
        (true, true) => "off",
        (true, false) => "on",
    }
}

/// `xtask bench __jspage <url> <timeout-s>`: loads a test bench JS page
/// (see `jsbench.rs`) in a web view and prints `{"result": ...}` once the
/// page's harness has left its result in `__tbResult`.
pub(crate) fn run_jspage_child(args: &[String]) -> ExitCode {
    let (Some(url), Some(timeout)) = (args.first(), args.get(1)) else {
        eprintln!("usage: xtask bench __jspage <url> <timeout-s>");
        return ExitCode::FAILURE;
    };
    let timeout = Duration::from_secs(timeout.parse().unwrap_or(120));
    power_throttling_off();
    let report = |result: serde_json::Value, error: Option<String>, errors: &VecDeque<String>| {
        println!(
            "{}",
            json!({ "result": result, "error": error, "console_errors": errors })
        );
        ExitCode::SUCCESS
    };
    let mut errors: VecDeque<String> = VecDeque::new();
    let mut view = match WebView::new(WebViewOptions {
        size: (1280.0, 800.0),
        forward_console: true,
        ..WebViewOptions::default()
    }) {
        Ok(v) => v,
        Err(e) => {
            return report(
                json!(null),
                Some(format!("cannot start the engine: {e}")),
                &errors,
            );
        }
    };
    let collect = |view: &mut WebView, errors: &mut VecDeque<String>| {
        for event in view.poll_events() {
            match event {
                WebViewEvent::Console {
                    level: ConsoleLevel::Error,
                    message,
                } => {
                    if errors.len() == KEEP_ERRORS {
                        errors.pop_front();
                    }
                    errors.push_back(message.chars().take(300).collect());
                }
                WebViewEvent::Crashed => errors.push_back("renderer crashed".into()),
                _ => {}
            }
        }
    };
    if let Err(e) = view.load_url(url) {
        return report(
            json!(null),
            Some(format!("cannot load {url}: {e}")),
            &errors,
        );
    }
    let start = Instant::now();
    let _ = view.wait_until_loaded(Duration::from_secs(60));
    collect(&mut view, &mut errors);
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            let first = errors.front().cloned().unwrap_or_default();
            return report(
                json!(null),
                Some(format!("timed out ({} s) {first}", timeout.as_secs())),
                &errors,
            );
        }
        let r =
            view.evaluate_js_blocking("globalThis.__tbResult", left.min(Duration::from_secs(30)));
        collect(&mut view, &mut errors);
        match r {
            Ok(serde_json::Value::String(s)) => {
                let v = serde_json::from_str(&s).unwrap_or(json!(null));
                return report(v, None, &errors);
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) if errors.iter().any(|m| m == "renderer crashed") => {
                return report(json!(null), Some(format!("renderer crashed: {e}")), &errors);
            }
            Err(_) => {}
        }
    }
}
