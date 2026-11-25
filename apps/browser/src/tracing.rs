//! Performance tracing sessions (see `rustomium_base::trace`): every
//! process records spans into per-thread ring buffers, and the browser
//! collects them over IPC into one Chrome Trace Event file, which
//! <https://ui.perfetto.dev> and `chrome://tracing` open.
//!
//! Ways to record:
//! - `RUSTOMIUM_TRACE=<file.json>`: from startup until the browser exits;
//! - `rustomium://tracing`: Start, then Stop and save (files go to the
//!   downloads folder as `rustomium-trace-<time>.json`);
//! - Ctrl+Shift+Alt+T: start, or stop and save (then the page opens);
//! - automation (`cargo xtask browse`, agents): `trace start` and
//!   `trace stop <file>`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustomium_base::trace;

/// How long the browser waits for child processes' buffers.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The environment variable for a startup-to-exit trace.
const ENV: &str = "RUSTOMIUM_TRACE";

#[derive(Debug, Default)]
struct Session {
    /// When recording started.
    since: Option<Instant>,
    /// Where `RUSTOMIUM_TRACE` wants the trace written at exit.
    exit_file: Option<PathBuf>,
    /// The files written in this run, newest last.
    saved: Vec<PathBuf>,
}

fn session() -> std::sync::MutexGuard<'static, Session> {
    static SESSION: Mutex<Session> = Mutex::new(Session {
        since: None,
        exit_file: None,
        saved: Vec::new(),
    });
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Names this process and starts recording if `RUSTOMIUM_TRACE` is set.
/// Runs before any child process starts.
pub(crate) fn init() {
    trace::set_process_name("Browser");
    if let Some(file) = std::env::var_os(ENV).filter(|v| !v.is_empty()) {
        let file = PathBuf::from(file);
        eprintln!("rustomium: tracing until exit into {}", file.display());
        session().exit_file = Some(file);
        start();
    }
}

/// Whether a session is recording.
pub(crate) fn recording() -> bool {
    session().since.is_some()
}

/// Starts recording in every process (no-op while recording).
pub(crate) fn start() {
    let mut s = session();
    if s.since.is_none() {
        s.since = Some(Instant::now());
        drop(s);
        trace::begin();
        trace::instant(trace::Category::Browser, "Tracing started", Vec::new());
    }
}

/// Stops recording, collects every process's buffers and writes them to
/// `file` (default: a new file in the downloads folder). Returns the file
/// and the number of events.
pub(crate) fn stop_and_save(file: Option<&Path>) -> Result<(PathBuf, usize), String> {
    let since = session().since.take();
    if since.is_none() {
        return Err("not recording".into());
    }
    let traces = trace::end(COLLECT_TIMEOUT);
    let events: usize = traces
        .iter()
        .flat_map(|p| &p.threads)
        .map(|t| t.events.len())
        .sum();
    let file = file.map_or_else(default_file, Path::to_path_buf);
    let json = trace::to_chrome_json(
        &traces,
        &[
            ("product", rustomium_base::product_token()),
            (
                "processes",
                traces
                    .iter()
                    .filter(|p| p.last)
                    .map(|p| format!("{} {}", p.name, p.pid))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        ],
    );
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&file, json).map_err(|e| format!("{}: {e}", file.display()))?;
    eprintln!(
        "rustomium: trace with {events} events written to {}",
        file.display()
    );
    session().saved.push(file.clone());
    Ok((file, events))
}

/// Writes the `RUSTOMIUM_TRACE` file if that session still records (the
/// browser is about to close its tabs). Idempotent.
pub(crate) fn before_exit() {
    let file = {
        let s = session();
        if s.since.is_none() {
            return;
        }
        s.exit_file.clone()
    };
    if let Some(file) = file
        && let Err(e) = stop_and_save(Some(&file))
    {
        eprintln!("rustomium: cannot write the trace: {e}");
    }
}

/// `rustomium-trace-<unix seconds>.json` in the downloads folder.
fn default_file() -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    crate::downloads::downloads_dir().join(format!("rustomium-trace-{secs}.json"))
}

/// `rustomium://tracing/<action>`: `start`, `stop` (saves) or the page.
pub(crate) fn internal_page(path: &str, message: Option<&str>) -> crate::profile::Internal {
    use crate::profile::Internal;
    let back = |m: &str| {
        Internal::Redirect(format!(
            "rustomium://tracing/?message={}",
            rustomium_features::pages::encode_component(m)
        ))
    };
    match path {
        "start" => {
            start();
            back("Recording in every process")
        }
        "stop" => match stop_and_save(None) {
            Ok((file, events)) => back(&format!(
                "Saved {events} events to {} (open it in https://ui.perfetto.dev)",
                file.display()
            )),
            Err(e) => back(&format!("Cannot save the trace: {e}")),
        },
        _ => {
            let s = session();
            let recording = s.since.map(|t| t.elapsed());
            let saved: Vec<String> = s.saved.iter().map(|p| p.display().to_string()).collect();
            drop(s);
            Internal::Html(rustomium_features::pages::tracing_page(
                recording, &saved, message,
            ))
        }
    }
}
