//! Where the browser process's diagnostics go, and crash reporting.
//!
//! - Command-line modes (`--version`, `--help`, `--screenshot`,
//!   `--enable-logging`, usage errors) write to the terminal (see
//!   [`crate::console`]).
//! - The windowed browser started without a terminal (Explorer, a
//!   shortcut, the installer) has nowhere to write: its standard output and
//!   error, and those of its child processes, go to a log file in
//!   `%LOCALAPPDATA%\rustOmium\logs` (`RUSTOMIUM_LOG_DIR` overrides; the
//!   newest [`KEEP_LOGS`] are kept).
//! - A panic of the main thread, or a fatal startup error, is reported in a
//!   message box naming the log file when there is no terminal. Panics of
//!   other threads are logged only; crashed child processes show a sad tab
//!   as before.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rustomium_gfx::{RenderPath, WindowRenderer};

use crate::console;

/// Log files kept in the log directory (older ones are deleted at startup).
const KEEP_LOGS: usize = 10;

const TITLE: &str = "rustOmium";

#[derive(Debug, Default)]
struct State {
    /// Standard output/error go to this file.
    log: Option<PathBuf>,
    /// No terminal shows our output: report fatal errors in a message box.
    silent: bool,
}

static STATE: OnceLock<State> = OnceLock::new();
/// The last panic message of the main thread.
static MAIN_PANIC: Mutex<Option<String>> = Mutex::new(None);

fn state() -> &'static State {
    STATE.get_or_init(State::default)
}

/// Sets up the browser process's output (once, after parsing the command
/// line) and the panic hook. `cli`: a command-line mode, which writes to
/// the terminal that started it.
pub(crate) fn init(cli: bool) {
    let mut st = State::default();
    if cli {
        st.silent = !console::attach_parent_console();
    } else if !console::has_stderr() {
        st.silent = true;
        if let Some((path, file)) = open_log() {
            console::redirect_output(file);
            st.log = Some(path);
        }
    }
    crate::native_crash::install(st.silent);
    let _ = STATE.set(st);
    let default = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // Standard error is the log file when there is no terminal.
        default(info);
        if std::thread::current().name() == Some("main") {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown error".to_owned());
            let location = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            *MAIN_PANIC.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(format!("{message}{location}"));
        }
    }));
}

/// Runs the browser, reporting a panic that unwinds out of it.
pub(crate) fn run(main: impl FnOnce() -> ExitCode) -> ExitCode {
    let main = || {
        // Test hook for the crash report (packaging smoke tests).
        if std::env::var_os("RUSTOMIUM_TEST_CRASH").is_some_and(|v| v == "panic") {
            panic!("RUSTOMIUM_TEST_CRASH=panic");
        }
        if std::env::var_os("RUSTOMIUM_TEST_CRASH").is_some_and(|v| v == "native") {
            crate::native_crash::fault();
        }
        main()
    };
    match panic::catch_unwind(AssertUnwindSafe(main)) {
        Ok(code) => code,
        Err(_) => {
            let message = MAIN_PANIC
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .unwrap_or_else(|| "unknown error".to_owned());
            fatal(&format!("rustOmium crashed: {message}"));
            ExitCode::from(101)
        }
    }
}

/// Reports a fatal error in a message box when no terminal shows our
/// output (it was already written to standard error / the log).
pub(crate) fn fatal(text: &str) {
    let st = state();
    if !st.silent {
        return;
    }
    let mut text = text.to_owned();
    match &st.log {
        Some(log) => text.push_str(&format!("\n\nDetails were written to:\n{}", log.display())),
        None => {
            if let Some(dir) = log_dir() {
                text.push_str(&format!(
                    "\n\n(No log could be written to {}.)",
                    dir.display()
                ));
            }
        }
    }
    console::message_box(TITLE, &text, true);
}

/// Shows command-line output (help, version, usage errors) in a message box
/// when no terminal shows it.
pub(crate) fn notify(text: &str, error: bool) {
    if state().silent {
        console::message_box(TITLE, text, error);
    }
}

/// After the window closed: reports a failure exit of the windowed browser
/// with the last lines it logged.
pub(crate) fn window_exit(code: ExitCode) -> ExitCode {
    if code != ExitCode::SUCCESS && state().silent {
        let tail = state()
            .log
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|log| {
                let lines: Vec<&str> = log.lines().filter(|l| l.starts_with("rustomium")).collect();
                lines[lines.len().saturating_sub(6)..].join("\n")
            })
            .unwrap_or_default();
        fatal(&format!("rustOmium stopped because of an error.\n\n{tail}"));
    }
    code
}

/// The window renderer for `path`, with the GPU crash guard (a status file
/// in the app's local data directory): a start that died during GPU
/// rendering makes the next default starts use the CPU; an explicit
/// `RUSTOMIUM_GPU=gpu` start that works re-enables the GPU (see
/// `rustomium_gfx::WindowRenderer::with_crash_guard`).
pub(crate) fn window_renderer(path: RenderPath) -> WindowRenderer {
    let renderer = WindowRenderer::new(path);
    match local_data_dir() {
        Some(dir) if matches!(path, RenderPath::Auto | RenderPath::Hardware) => {
            let renderer = renderer.with_crash_guard(dir.join("gpu-status.txt"), &guard_build());
            GPU_FALLBACK.store(
                renderer.crash_guard_fallback(),
                std::sync::atomic::Ordering::Release,
            );
            renderer
        }
        _ => renderer,
    }
}

/// The crash guard of a GPU process (docs/design-gpu-process.md §7): the
/// same status file as [`window_renderer`]'s, kept by the browser.
pub(crate) fn process_crash_guard(path: RenderPath) -> Option<rustomium_gfx::ProcessCrashGuard> {
    let dir = local_data_dir()?;
    if !matches!(path, RenderPath::Auto | RenderPath::Hardware) {
        return None;
    }
    let guard =
        rustomium_gfx::ProcessCrashGuard::load(dir.join("gpu-status.txt"), &guard_build(), path);
    GPU_FALLBACK.store(guard.fell_back(), std::sync::atomic::Ordering::Release);
    Some(guard)
}

/// The crash guard chose the CPU for this start (shown in Settings →
/// Graphics, which offers to try the GPU again).
static GPU_FALLBACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether pages are drawn on the CPU because GPU rendering failed in
/// earlier starts.
pub(crate) fn gpu_fallback() -> bool {
    GPU_FALLBACK.load(std::sync::atomic::Ordering::Acquire)
}

/// Lets the next start use the GPU again.
pub(crate) fn retry_gpu() -> bool {
    local_data_dir().is_some_and(|dir| {
        rustomium_gfx::reset_crash_guard(&dir.join("gpu-status.txt"), &guard_build()).is_ok()
    })
}

/// This build for the GPU crash guard: the version and a build id made of
/// the executable's size and modification time (kept by copies). Every
/// build starts afresh: an update, or a rebuild, tries the GPU again, and
/// development builds sharing the local data directory do not disable the
/// GPU of the installed browser (or the reverse).
fn guard_build() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let Some(meta) = std::env::current_exe()
        .ok()
        .and_then(|exe| fs::metadata(exe).ok())
    else {
        return version.to_owned();
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    build_id(version, meta.len(), modified)
}

/// `<version>+<hex>` for an executable of `len` bytes modified at
/// `modified` (Unix seconds).
fn build_id(version: &str, len: u64, modified: u64) -> String {
    // FNV-1a: stable across runs and Rust versions (unlike `DefaultHasher`).
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in len.to_le_bytes().into_iter().chain(modified.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{version}+{:08x}", hash >> 32)
}

/// `%LOCALAPPDATA%\rustOmium` on Windows, `$XDG_STATE_HOME/rustomium` (or
/// `~/.local/state/rustomium`) elsewhere; `RUSTOMIUM_DATA_DIR` replaces it
/// (test and benchmark harnesses: a crash there must not change the GPU
/// status of the user's browser).
pub(crate) fn local_data_dir() -> Option<PathBuf> {
    if let Some(dir) = rustomium_features::profile::data_dir_override() {
        return Some(dir);
    }
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        var("LOCALAPPDATA").map(|d| d.join("rustOmium"))
    } else {
        var("XDG_STATE_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".local").join("state")))
            .map(|d| d.join("rustomium"))
    }
}

/// The directory for log files.
fn log_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTOMIUM_LOG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    local_data_dir().map(|d| d.join("logs"))
}

/// Creates this run's log file (deleting the oldest ones first).
fn open_log() -> Option<(PathBuf, File)> {
    let dir = log_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let mut old: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rustomium-") && n.ends_with(".log"))
        })
        .collect();
    // Names start with a sortable timestamp: oldest first.
    old.sort();
    let excess = (old.len() + 1).saturating_sub(KEEP_LOGS);
    for p in old.into_iter().take(excess) {
        let _ = fs::remove_file(p);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stamp = timestamp(secs);
    let path = dir.join(format!("rustomium-{stamp}-{}.log", std::process::id()));
    // Append mode: child processes inherit the handle and write to it
    // concurrently; appends never overwrite each other.
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = writeln!(
        file,
        "rustomium {} ({}) started {stamp} UTC, pid {}, args {args:?}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        std::process::id()
    );
    Some((path, file))
}

/// `YYYYMMDD-HHMMSS` (UTC) for seconds since the Unix epoch.
fn timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_builds_differ_by_executable() {
        let a = build_id("1.0", 82_145_792, 1_796_000_000);
        assert!(a.starts_with("1.0+") && a.len() == "1.0+".len() + 8, "{a}");
        assert_eq!(a, build_id("1.0", 82_145_792, 1_796_000_000));
        assert_ne!(a, build_id("1.0", 82_145_792, 1_796_000_001));
        assert_ne!(a, build_id("1.0", 83_244_032, 1_796_000_000));
        assert!(!a.contains(char::is_whitespace));
        assert!(guard_build().starts_with(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn timestamps() {
        assert_eq!(timestamp(0), "19700101-000000");
        assert_eq!(timestamp(951_782_400), "20000229-000000");
        assert_eq!(timestamp(1_795_000_000), "20261118-110640");
    }
}
