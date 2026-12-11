//! `cargo xtask browse`: a real-window browsing smoke test on live sites.
//!
//! Starts the release browser with a fresh temporary profile,
//! `--enable-logging` and its test automation channel
//! (`RUSTOMIUM_AUTOMATION=stdin`, see `apps/browser/src/window/automation.rs`):
//! clicks, keys and typing go through the same input path as the user's.
//! It drives a session over about ten real sites (a search and a click on a
//! result, several tabs, back and forward, tab switches by click and by
//! keyboard, scrolling) and checks what only shows in a real window:
//!
//! - every tab switch and scroll repaints the window: captures of the
//!   browser window (Windows: `PrintWindow`, the window only) must change in
//!   the tab strip (or the page, for scrolls); a renderer that silently drops
//!   frames leaves them unchanged;
//! - no renderer crash, termination or panic (tab state and the log);
//! - every tab's renderer process is alive;
//! - with several background tabs, idle CPU of every process is under a
//!   limit, and the browser's private memory too.
//!
//! Live sites are flaky: a site that fails to load (an error page, or no
//! page at all) is retried once and then skipped as a network failure, with
//! a `curl` probe of the URL in the report. Crashes and frozen paints are
//! never skipped. Results go to `target/browse/<date>-<time>/` (report,
//! log, captures).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;

const USAGE: &str = "\
usage: cargo xtask browse [options]

Real-window smoke test: drives the release browser over live sites through
its automation channel and checks repaints, crashes, idle CPU and memory.

options:
  --exe <path>             browser to test (default: build and use the release build)
  --no-build               use the existing release build
  --sites <a,b,...>        only these sites (names from the list below)
  --settle <s>             seconds to wait before measuring idle CPU (default 20)
  --idle <s>               seconds over which idle CPU is measured (default 30)
  --cpu-limit <pct>        idle CPU limit of the browser process, % of one core (default 5)
  --child-cpu-limit <pct>  idle CPU limit of every renderer/network process (default 5)
  --memory-limit <MB>      browser process private memory limit (default 1536)
  --load-timeout <s>       page load timeout (default 45)
  --out <dir>              results directory (default target/browse/<date>-<time>)
  --keep-profile           keep the temporary profile
  --verify                 check every restyle and relayout against full ones
                           (RUSTOMIUM_VERIFY_STYLE / RUSTOMIUM_VERIFY_LAYOUT)
                           and list the mismatches in the report

sites: duckduckgo, ansa, wikipedia, github, corriere, mdn, rust-lang,
hackernews, bbc, guardian";

/// Smallest number of changed pixels that counts as a repaint.
const MIN_CHANGED: u64 = 20;
/// How long a repaint may take after a tab switch or scroll.
const REPAINT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct Opts {
    exe: Option<PathBuf>,
    build: bool,
    sites: Option<Vec<String>>,
    settle: u64,
    idle: u64,
    cpu_limit: f64,
    child_cpu_limit: f64,
    memory_limit_mb: f64,
    load_timeout: u64,
    out: Option<PathBuf>,
    keep_profile: bool,
    verify: bool,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        exe: None,
        build: true,
        sites: None,
        settle: 20,
        idle: 30,
        cpu_limit: 5.0,
        child_cpu_limit: 5.0,
        memory_limit_mb: 1536.0,
        load_timeout: 45,
        out: None,
        keep_profile: false,
        verify: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("missing value for {a}"));
        fn num<T: std::str::FromStr>(s: String, a: &str) -> Result<T, String> {
            s.parse()
                .map_err(|_| format!("invalid value {s:?} for {a}"))
        }
        match a.as_str() {
            "--exe" => o.exe = Some(PathBuf::from(value()?)),
            "--no-build" => o.build = false,
            "--sites" => {
                o.sites = Some(value()?.split(',').map(|s| s.trim().to_owned()).collect());
            }
            "--settle" => o.settle = num(value()?, a)?,
            "--idle" => o.idle = num::<u64>(value()?, a)?.max(1),
            "--cpu-limit" => o.cpu_limit = num(value()?, a)?,
            "--child-cpu-limit" => o.child_cpu_limit = num(value()?, a)?,
            "--memory-limit" => o.memory_limit_mb = num(value()?, a)?,
            "--load-timeout" => o.load_timeout = num::<u64>(value()?, a)?.max(1),
            "--out" => o.out = Some(PathBuf::from(value()?)),
            "--keep-profile" => o.keep_profile = true,
            "--verify" => o.verify = true,
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("unknown option {other}")),
        }
    }
    if let Some(sites) = &o.sites {
        for s in sites {
            if !SITES.iter().any(|site| site.name == s) {
                return Err(format!("unknown site {s:?}"));
            }
        }
    }
    Ok(o)
}

/// What to do on a site after it loaded.
#[derive(Debug, Clone, Copy)]
enum Follow {
    /// Nothing.
    None,
    /// Click a link whose URL passes the filter, then go back and forward.
    /// `strict`: back and forward must return to exactly the same URLs.
    Link {
        filter: fn(&str) -> bool,
        strict: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct Site {
    name: &'static str,
    /// The URL, or for a search the query typed into the omnibox.
    url: &'static str,
    /// Typed as a search (the omnibox sends it to the search provider).
    search: bool,
    /// Open in a new tab (otherwise navigate the current tab).
    new_tab: bool,
    follow: Follow,
}

/// The search provider for the session: DuckDuckGo's HTML version (no
/// scripts, results are plain links).
const SEARCH_URL: &str = "https://html.duckduckgo.com/html/?q=%s";

const SITES: &[Site] = &[
    Site {
        name: "duckduckgo",
        url: "rust programming language",
        search: true,
        new_tab: false,
        follow: Follow::Link {
            filter: |u| {
                u.starts_with("http")
                    && !u.contains("duckduckgo.com/y.js")
                    && (u.contains("uddg=") || !u.contains("duckduckgo.com"))
            },
            strict: false,
        },
    },
    Site {
        name: "ansa",
        url: "https://www.ansa.it/",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
    Site {
        name: "wikipedia",
        url: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        search: false,
        new_tab: true,
        follow: Follow::Link {
            filter: |u| {
                u.split_once("en.wikipedia.org/wiki/")
                    .is_some_and(|(_, page)| {
                        !page.is_empty()
                            && !page.contains(':')
                            && !page.contains('#')
                            && !page.starts_with("Rust_(programming_language)")
                    })
            },
            strict: true,
        },
    },
    Site {
        name: "github",
        url: "https://github.com/rust-lang/rust",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
    Site {
        name: "corriere",
        url: "https://www.corriere.it/",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
    Site {
        name: "mdn",
        url: "https://developer.mozilla.org/en-US/docs/Web/JavaScript",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
    Site {
        name: "rust-lang",
        url: "https://www.rust-lang.org/",
        search: false,
        new_tab: false,
        follow: Follow::None,
    },
    Site {
        name: "hackernews",
        url: "https://news.ycombinator.com/",
        search: false,
        new_tab: true,
        follow: Follow::Link {
            filter: |u| u.starts_with("http") && !u.contains("ycombinator.com"),
            strict: false,
        },
    },
    Site {
        name: "bbc",
        url: "https://www.bbc.com/news",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
    Site {
        name: "guardian",
        url: "https://www.theguardian.com/international",
        search: false,
        new_tab: true,
        follow: Follow::None,
    },
];

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("xtask browse: {e}\n");
            }
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let exe = match &opts.exe {
        Some(e) => e.clone(),
        None => {
            if opts.build {
                let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
                eprintln!("xtask browse: building the release browser");
                let ok = Command::new(cargo)
                    .args(["build", "--release", "-p", "rustomium"])
                    .status()
                    .is_ok_and(|s| s.success());
                if !ok {
                    eprintln!("xtask browse: release build failed");
                    return ExitCode::FAILURE;
                }
            }
            crate::bench::release_exe("rustomium")
        }
    };
    if !exe.is_file() {
        eprintln!("xtask browse: {} does not exist", exe.display());
        return ExitCode::FAILURE;
    }
    let out = opts
        .out
        .clone()
        .unwrap_or_else(|| workspace_root().join("target/browse").join(stamp()));
    match session(&opts, &exe, &out) {
        Ok(report) => {
            println!("{}", report.text);
            let path = out.join("report.md");
            if let Err(e) = std::fs::write(&path, &report.text) {
                eprintln!("xtask browse: cannot write {}: {e}", path.display());
            }
            eprintln!("xtask browse: results in {}", out.display());
            match report.verdict {
                Verdict::Pass => ExitCode::SUCCESS,
                Verdict::Fail(why) => {
                    eprintln!("xtask browse: FAILED: {why}");
                    ExitCode::FAILURE
                }
                Verdict::Inconclusive(why) => {
                    eprintln!("xtask browse: INCONCLUSIVE (network, not a browser failure): {why}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("xtask browse: {e}");
            ExitCode::FAILURE
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// `YYYY-MM-DD-HHMMSS` (UTC).
fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let t = secs % 86_400;
    format!(
        "{}-{:02}{:02}{:02}",
        crate::bench::date_today(),
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

// ---------------------------------------------------------------------------
// Child processes with line-based protocols.

/// A child process whose standard output is read line by line.
struct LineChild {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl LineChild {
    fn spawn(mut cmd: Command) -> Result<Self, String> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {cmd:?}: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            // Lossy: window titles need not be valid UTF-8.
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']).to_owned();
                buf.clear();
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    fn send(&mut self, line: &str) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("input closed")?;
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("cannot write to process {}: {e}", self.child.id()))
    }

    fn next_line(&self, deadline: Instant) -> Result<String, String> {
        let left = deadline.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(left) {
            Ok(l) => Ok(l),
            Err(RecvTimeoutError::Timeout) => Err("timed out".into()),
            Err(RecvTimeoutError::Disconnected) => Err("process exited".into()),
        }
    }

    /// Kills the process and its descendants (by our child's PID only).
    fn kill_tree(&mut self) {
        if cfg!(windows) {
            let _ = Command::new("taskkill")
                .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The browser and its automation channel.
struct Browser {
    proc: LineChild,
    pid: u32,
}

impl Browser {
    /// Sends one automation command and returns its reply.
    fn command(&mut self, cmd: &str) -> Result<String, String> {
        self.proc.send(cmd)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let line = self
                .proc
                .next_line(deadline)
                .map_err(|e| format!("browser did not answer {cmd:?}: {e}"))?;
            if let Some(rest) = line.strip_prefix("rustomium-automation: ") {
                let reply = rest.split_once(' ').map_or("", |(_, r)| r);
                if let Some(e) = reply.strip_prefix("error ") {
                    return Err(format!("{cmd:?}: {e}"));
                }
                return Ok(reply.to_owned());
            }
        }
    }

    fn state(&mut self) -> Result<Value, String> {
        let reply = self.command("state")?;
        serde_json::from_str(&reply).map_err(|e| format!("bad state reply: {e}"))
    }

    fn alive(&mut self) -> bool {
        matches!(self.proc.child.try_wait(), Ok(None))
    }
}

/// The platform's window capture and process listing.
enum Platform {
    /// The PowerShell helper (`browse/win_helper.ps1`).
    Windows(LineChild),
    /// No window capture; processes from `/proc`.
    Other,
}

impl Platform {
    fn start(out: &Path) -> Result<Self, String> {
        if !cfg!(windows) {
            return Ok(Platform::Other);
        }
        let script = out.join("win_helper.ps1");
        std::fs::write(&script, include_str!("browse/win_helper.ps1"))
            .map_err(|e| format!("cannot write {}: {e}", script.display()))?;
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .stderr(Stdio::inherit());
        let mut helper = Platform::Windows(LineChild::spawn(cmd)?);
        // Compiling the helper takes a few seconds.
        helper
            .request("find 0", Duration::from_secs(60))
            .map_err(|e| format!("window helper did not start: {e}"))?;
        Ok(helper)
    }

    fn can_capture(&self) -> bool {
        matches!(self, Platform::Windows(_))
    }

    fn request(&mut self, cmd: &str, timeout: Duration) -> Result<Vec<String>, String> {
        let Platform::Windows(helper) = self else {
            return Err("not supported on this platform".into());
        };
        helper.send(cmd)?;
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        loop {
            let line = helper
                .next_line(deadline)
                .map_err(|e| format!("window helper, {cmd:?}: {e}"))?;
            if line == "." {
                break;
            }
            out.push(line);
        }
        if let Some(e) = out.first().and_then(|l| l.strip_prefix("error ")) {
            return Err(e.to_owned());
        }
        Ok(out)
    }

    /// The largest visible top-level window of `pid`: (handle, left, top).
    fn find_window(&mut self, pid: u32) -> Result<(i64, i32, i32), String> {
        let lines = self.request(&format!("find {pid}"), Duration::from_secs(10))?;
        let mut best: Option<(i64, i32, i32, i64)> = None;
        for l in lines {
            let f: Vec<&str> = l.splitn(6, ' ').collect();
            let n = |i: usize| f.get(i).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            let area = (n(3) - n(1)) * (n(4) - n(2));
            if best.is_none_or(|b| area > b.3) {
                best = Some((n(0), n(1) as i32, n(2) as i32, area));
            }
        }
        best.map(|b| (b.0, b.1, b.2))
            .ok_or_else(|| format!("no visible window of process {pid}"))
    }

    fn shot(&mut self, hwnd: i64, slot: &str, file: Option<&Path>) -> Result<(), String> {
        let file = file.map_or(String::new(), |f| format!(" {}", f.display()));
        self.request(
            &format!("shot {hwnd} {slot}{file}"),
            Duration::from_secs(15),
        )
        .map(drop)
    }

    /// Changed pixels in `rect` (physical, window-relative) between two slots.
    fn diff(&mut self, a: &str, b: &str, rect: [i32; 4]) -> Result<u64, String> {
        let [x, y, w, h] = rect;
        let lines = self.request(
            &format!("diff {a} {b} {x} {y} {w} {h}"),
            Duration::from_secs(15),
        )?;
        lines
            .first()
            .and_then(|l| l.split(' ').next())
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| "bad diff reply".to_owned())
    }

    /// Processes of the executable `name`: pid → info.
    fn procs(&mut self, name: &str) -> Result<HashMap<u32, ProcInfo>, String> {
        match self {
            Platform::Windows(_) => {
                let lines = self.request(&format!("procs {name}"), Duration::from_secs(30))?;
                Ok(lines.iter().filter_map(|l| parse_proc_line(l)).collect())
            }
            Platform::Other => linux_procs(),
        }
    }

    fn close(self) {
        if let Platform::Windows(mut helper) = self {
            helper.stdin = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = helper.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            helper.kill_tree();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ProcInfo {
    ppid: u32,
    /// CPU time, 100 ns units.
    cpu: u64,
    private: u64,
    working_set: u64,
    kind: String,
}

fn parse_proc_line(l: &str) -> Option<(u32, ProcInfo)> {
    let f: Vec<&str> = l.split_whitespace().collect();
    Some((
        f.first()?.parse().ok()?,
        ProcInfo {
            ppid: f.get(1)?.parse().ok()?,
            cpu: f.get(2)?.parse().ok()?,
            private: f.get(3)?.parse().ok()?,
            working_set: f.get(4)?.parse().ok()?,
            kind: f.get(5).unwrap_or(&"?").to_string(),
        },
    ))
}

/// Processes from `/proc` (Linux): CPU in 100 ns units assuming 100 Hz
/// clock ticks, private memory as `RssAnon`.
fn linux_procs() -> Result<HashMap<u32, ProcInfo>, String> {
    let mut out = HashMap::new();
    let dir = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?;
    for entry in dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        let field = |i: usize| f.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        let kb = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        let kind = cmdline
            .split_once("--process-type=")
            .map_or("browser", |(_, k)| k.split(' ').next().unwrap_or("?"));
        out.insert(
            pid,
            ProcInfo {
                ppid: field(1) as u32,
                cpu: (field(11) + field(12)) * 100_000,
                private: kb("RssAnon:"),
                working_set: kb("VmRSS:"),
                kind: kind.to_owned(),
            },
        );
    }
    Ok(out)
}

/// `root` and its descendants in `procs`.
fn tree(procs: &HashMap<u32, ProcInfo>, root: u32) -> Vec<u32> {
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        let parent = out[i];
        let mut kids: Vec<u32> = procs
            .iter()
            .filter(|(pid, p)| p.ppid == parent && !out.contains(pid))
            .map(|(pid, _)| *pid)
            .collect();
        kids.sort_unstable();
        out.extend(kids);
        i += 1;
    }
    out.retain(|p| procs.contains_key(p));
    out
}

// ---------------------------------------------------------------------------
// The session.

#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    Pass,
    Fail(String),
    Inconclusive(String),
}

struct Report {
    text: String,
    verdict: Verdict,
}

#[derive(Debug, Clone)]
struct SiteResult {
    name: String,
    status: String,
    load_ms: u128,
    url: String,
    title: String,
    note: String,
}

#[derive(Debug, Clone)]
struct PaintCheck {
    what: String,
    frames: i64,
    changed: Option<u64>,
    ms: u128,
    ok: bool,
}

/// Failures (browser bugs) and warnings collected during the session.
#[derive(Default)]
struct Findings {
    failures: Vec<String>,
    warnings: Vec<String>,
    /// What the window drew with (the browser's "window ... on ..." line).
    compositor: Option<String>,
    /// `--verify`: the renderers' `rustomium-verify:` mismatch lines and
    /// their `totals` lines.
    verify: Vec<String>,
    verify_totals: Vec<String>,
}

struct Session<'a> {
    opts: &'a Opts,
    out: PathBuf,
    browser: Browser,
    platform: Platform,
    hwnd: Option<i64>,
    exe_name: String,
    sites: Vec<SiteResult>,
    paints: Vec<PaintCheck>,
    findings: Findings,
    /// Tab index → site name, for tabs that loaded.
    tab_sites: BTreeMap<usize, String>,
    shot_count: u32,
}

fn session(opts: &Opts, exe: &Path, out: &Path) -> Result<Report, String> {
    std::fs::create_dir_all(out.join("shots"))
        .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    // A copy of the binary: a concurrent build must not replace it mid-run.
    let frozen = out
        .join("bin")
        .join(exe.file_name().ok_or("bad --exe path")?);
    std::fs::create_dir_all(out.join("bin")).map_err(|e| e.to_string())?;
    std::fs::copy(exe, &frozen).map_err(|e| format!("cannot copy {}: {e}", exe.display()))?;
    crate::bench::copy_shipped_dlls(exe, &out.join("bin")).map_err(|e| e.to_string())?;
    let profile = out.join("profile");
    let _ = std::fs::remove_dir_all(&profile);
    let log_path = out.join("browser.log");
    let log = std::fs::File::create(&log_path)
        .map_err(|e| format!("cannot create {}: {e}", log_path.display()))?;
    let platform = Platform::start(out)?;
    let mut cmd = crate::bench::browser_command(&frozen);
    cmd.arg("--profile")
        .arg(&profile)
        .args(["--enable-logging", "--search-url", SEARCH_URL])
        .env("RUSTOMIUM_AUTOMATION", "stdin")
        .env("RUSTOMIUM_LOG_DIR", out.join("crash-logs"))
        .stderr(Stdio::from(log));
    if opts.verify {
        cmd.env("RUSTOMIUM_VERIFY_STYLE", "1")
            .env("RUSTOMIUM_VERIFY_LAYOUT", "1");
    }
    eprintln!("xtask browse: starting {}", frozen.display());
    let proc = LineChild::spawn(cmd)?;
    let pid = proc.child.id();
    let exe_name = frozen
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut s = Session {
        opts,
        out: out.to_path_buf(),
        browser: Browser { proc, pid },
        platform,
        hwnd: None,
        exe_name,
        sites: Vec::new(),
        paints: Vec::new(),
        findings: Findings::default(),
        tab_sites: BTreeMap::new(),
        shot_count: 0,
    };
    let result = s.drive();
    if let Err(e) = &result {
        s.findings.failures.push(format!("session aborted: {e}"));
    }
    let procs_table = result.as_ref().ok().cloned();
    let leftovers = s.shut_down();
    if !leftovers.is_empty() {
        s.findings.failures.push(format!(
            "processes still running 10 s after the browser exited (killed): {leftovers:?}"
        ));
    }
    s.scan_log(&log_path);
    if !opts.keep_profile {
        let _ = std::fs::remove_dir_all(&profile);
    }
    let _ = std::fs::remove_dir_all(out.join("bin"));
    let Session {
        platform,
        sites,
        paints,
        findings,
        ..
    } = s;
    platform.close();
    Ok(report(
        opts,
        &sites,
        &paints,
        &findings,
        procs_table.as_deref(),
    ))
}

impl Session<'_> {
    fn drive(&mut self) -> Result<String, String> {
        // The window.
        let started = Instant::now();
        loop {
            if !self.browser.alive() {
                return Err("the browser exited at startup (see browser.log)".into());
            }
            if let Ok(state) = self.browser.state()
                && state["windows"][0]["frames"].as_u64().unwrap_or(0) > 0
            {
                break;
            }
            if started.elapsed() > Duration::from_secs(30) {
                return Err("no window after 30 s".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if self.platform.can_capture() {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match self.platform.find_window(self.browser.pid) {
                    Ok((hwnd, _, _)) => {
                        self.hwnd = Some(hwnd);
                        break;
                    }
                    Err(e) if Instant::now() > deadline => return Err(e),
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        } else {
            self.findings.warnings.push(
                "window capture is not implemented on this platform: repaint checks skipped".into(),
            );
        }
        eprintln!(
            "xtask browse: browser pid {}, window ready after {} ms",
            self.browser.pid,
            started.elapsed().as_millis()
        );

        // Sites.
        let wanted: Vec<Site> = SITES
            .iter()
            .filter(|s| {
                self.opts
                    .sites
                    .as_ref()
                    .is_none_or(|w| w.iter().any(|n| n == s.name))
            })
            .copied()
            .collect();
        let mut first = true;
        for site in wanted {
            self.visit(site, first)?;
            first = false;
            self.check_crashes()?;
        }

        // Tab switches.
        let state = self.browser.state()?;
        let n = tabs(&state).len();
        if n >= 2 {
            let mut active = active_index(&state);
            // Click every tab, right to left, then left to right.
            let order: Vec<usize> = (0..n).rev().chain(0..n).collect();
            for i in order {
                if i != active {
                    self.switch_by_click(i)?;
                    active = i;
                }
            }
            // Keyboard.
            for (key, label) in [
                ("ctrl+tab", "Ctrl+Tab"),
                ("ctrl+tab", "Ctrl+Tab"),
                ("ctrl+shift+tab", "Ctrl+Shift+Tab"),
                ("ctrl+9", "Ctrl+9"),
                ("ctrl+1", "Ctrl+1"),
                ("ctrl+shift+tab", "Ctrl+Shift+Tab"),
            ] {
                self.switch_by_key(key, label, n)?;
            }
            // The heavy page in and out (the frozen-window bug of
            // 55de98a showed on switching to ansa.it).
            let heavy = self.tab_of("ansa");
            let light = self.tab_of("wikipedia").or(self.tab_of("github"));
            if let (Some(h), Some(l)) = (heavy, light) {
                for _ in 0..3 {
                    self.switch_by_click(h)?;
                    self.scroll_check("ansa")?;
                    self.switch_by_click(l)?;
                }
            }
            self.check_crashes()?;
        } else {
            self.findings
                .warnings
                .push("fewer than two tabs: tab switches not tested".into());
        }

        // Idle: every site in a background tab, the New Tab page in front
        // (pages in front may animate: Wikipedia's article page does).
        self.switch("key ctrl+t", "Ctrl+T (new tab)", None)?;
        let state = self.browser.state()?;
        self.tab_sites
            .insert(active_index(&state), "new tab".to_owned());
        let tab_count = tabs(&self.browser.state()?).len();
        eprintln!(
            "xtask browse: idle with {tab_count} tabs: settling {} s, measuring {} s",
            self.opts.settle, self.opts.idle
        );
        std::thread::sleep(Duration::from_secs(self.opts.settle));
        let state0 = self.browser.state()?;
        let p0 = self.platform.procs(&self.exe_name)?;
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_secs(self.opts.idle));
        let p1 = self.platform.procs(&self.exe_name)?;
        let wall = t0.elapsed().as_secs_f64();
        let state1 = self.browser.state()?;
        self.check_crashes()?;
        let idle = self.measure(&state0, &state1, &p0, &p1, wall);
        // The browser's own task manager (sampling since the start in
        // automation mode): peak CPU and memory of every process.
        let processes = self
            .browser
            .command("tasks")
            .ok()
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
            .map(|v| processes_summary(&v));
        Ok(match processes {
            Some(p) => {
                format!("{idle}\n## Processes: peaks over the session (task manager)\n\n{p}")
            }
            None => idle,
        })
    }

    fn tab_of(&self, site: &str) -> Option<usize> {
        self.tab_sites
            .iter()
            .find(|(_, s)| s.as_str() == site)
            .map(|(i, _)| *i)
    }

    /// Loads `site`, retrying once and classifying failures.
    fn visit(&mut self, site: Site, first: bool) -> Result<(), String> {
        eprintln!("xtask browse: {} ({})", site.name, site.url);
        if site.new_tab && !first {
            self.browser.command("key ctrl+t")?;
            std::thread::sleep(Duration::from_millis(300));
        }
        let mut result = SiteResult {
            name: site.name.to_owned(),
            status: String::new(),
            load_ms: 0,
            url: String::new(),
            title: String::new(),
            note: String::new(),
        };
        let mut outcome = Load::Timeout;
        for attempt in 0..2 {
            let before = self.active_tab()?;
            if attempt == 0 {
                self.browser.command("key ctrl+l")?;
                self.browser.command(&format!("type {}", site.url))?;
                self.browser.command("key enter")?;
            } else {
                self.browser.command("key f5")?;
            }
            let t = Instant::now();
            outcome = self.wait_load(&before["url"], attempt == 1)?;
            result.load_ms = t.elapsed().as_millis();
            let tab = self.active_tab()?;
            result.url = tab["url"].as_str().unwrap_or("").to_owned();
            result.title = tab["title"].as_str().unwrap_or("").to_owned();
            if outcome == Load::Loaded {
                break;
            }
        }
        match outcome {
            Load::Loaded => {
                result.status = "ok".into();
                let state = self.browser.state()?;
                self.tab_sites
                    .insert(active_index(&state), site.name.to_owned());
                self.capture_file(&format!("site-{}", site.name));
                if let Follow::Link { filter, strict } = site.follow {
                    result.note = self.follow_link(filter, strict)?;
                }
            }
            Load::Crashed => {
                result.status = "CRASH".into();
                self.findings.failures.push(format!(
                    "{}: the renderer crashed or was terminated (\"Aw, Snap!\")",
                    site.name
                ));
            }
            Load::ErrorPage | Load::Timeout => {
                let probe = curl_probe(if site.search {
                    "https://html.duckduckgo.com/html/"
                } else {
                    site.url
                });
                result.status = "skip (network)".into();
                result.note = format!(
                    "{} after a retry; curl: {probe}",
                    if outcome == Load::ErrorPage {
                        "error page"
                    } else {
                        "no page"
                    }
                );
                self.findings.warnings.push(format!(
                    "{}: did not load ({}), skipped",
                    site.name, result.note
                ));
            }
        }
        self.sites.push(result);
        Ok(())
    }

    fn active_tab(&mut self) -> Result<Value, String> {
        let state = self.browser.state()?;
        let i = active_index(&state);
        Ok(tabs(&state).get(i).cloned().unwrap_or(Value::Null))
    }

    /// Waits for the active tab to commit a new URL (unless `reload`) and
    /// stop loading.
    fn wait_load(&mut self, before_url: &Value, reload: bool) -> Result<Load, String> {
        let start = Instant::now();
        let timeout = Duration::from_secs(self.opts.load_timeout);
        let mut committed = reload;
        let mut idle_since: Option<Instant> = None;
        loop {
            if !self.browser.alive() {
                return Err("the browser exited".into());
            }
            let tab = self.active_tab()?;
            if tab["crashes"].as_u64().unwrap_or(0) > 0 || tab["title"] == "Aw, Snap!" {
                return Ok(Load::Crashed);
            }
            let url = tab["url"].as_str().unwrap_or("");
            if !url.is_empty() && (tab["url"] != *before_url || tab["loading"] == true) {
                committed = true;
            }
            let loading = tab["loading"].as_bool().unwrap_or(true);
            if committed && !loading {
                // Settled for half a second (redirects start new loads).
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(500) {
                    let title = tab["title"].as_str().unwrap_or("");
                    return Ok(if is_error_page(url, title) {
                        Load::ErrorPage
                    } else {
                        Load::Loaded
                    });
                }
            } else {
                idle_since = None;
            }
            if start.elapsed() > timeout {
                // Still loading but showing a document: good enough.
                let title = tab["title"].as_str().unwrap_or("");
                return Ok(
                    if committed && !title.is_empty() && !is_error_page(url, title) {
                        Load::Loaded
                    } else {
                        Load::Timeout
                    },
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Fails right away if any tab crashed.
    fn check_crashes(&mut self) -> Result<(), String> {
        let state = self.browser.state()?;
        for t in tabs(&state) {
            if t["crashes"].as_u64().unwrap_or(0) > 0 {
                let msg = format!(
                    "the renderer of tab {:?} ({}) crashed or was terminated",
                    t["title"].as_str().unwrap_or(""),
                    t["url"].as_str().unwrap_or("")
                );
                if !self.findings.failures.contains(&msg) {
                    self.findings.failures.push(msg);
                }
            }
        }
        Ok(())
    }

    /// Hovers over the page to find a link passing `filter`, clicks it, then
    /// checks back and forward. Returns a note for the report.
    fn follow_link(&mut self, filter: fn(&str) -> bool, strict: bool) -> Result<String, String> {
        let state = self.browser.state()?;
        let content = rect(&state["windows"][0]["content"]);
        let page_url = self.active_tab()?["url"].clone();
        let mut found = None;
        'scan: for fx in [0.12, 0.25, 0.4] {
            let x = content[0] + content[2] * fx;
            let mut y = content[1] + 40.0;
            while y < content[1] + content[3] - 20.0 {
                self.browser.command(&format!("move {x:.0} {y:.0}"))?;
                std::thread::sleep(Duration::from_millis(40));
                let tab = self.active_tab()?;
                if let Some(h) = tab["hover"].as_str()
                    && filter(h)
                {
                    // Confirm (the hover reply lags the pointer).
                    self.browser.command(&format!("move {x:.0} {y:.0}"))?;
                    std::thread::sleep(Duration::from_millis(300));
                    let tab = self.active_tab()?;
                    if let Some(h) = tab["hover"].as_str()
                        && filter(h)
                    {
                        found = Some((x, y, h.to_owned()));
                        break 'scan;
                    }
                }
                y += 16.0;
            }
        }
        let Some((x, y, link)) = found else {
            self.findings
                .warnings
                .push("no matching link found to click".into());
            return Ok("no link found to click".into());
        };
        self.browser.command(&format!("click {x:.0} {y:.0}"))?;
        let load = self.wait_load(&page_url, false)?;
        if load == Load::Crashed {
            self.findings
                .failures
                .push(format!("crash after clicking {link}"));
            return Ok(format!("CRASH after clicking {link}"));
        }
        let target = self.active_tab()?["url"].clone();
        if target == page_url || load != Load::Loaded {
            self.findings
                .warnings
                .push(format!("clicking {link} did not load a page ({load:?})"));
            return Ok(format!("click on {link}: {load:?}"));
        }
        self.capture_file("followed");
        // Back and forward.
        self.browser.command("key alt+left")?;
        let back = self.wait_load(&target, false)?;
        let back_url = self.active_tab()?["url"].clone();
        self.browser.command("key alt+right")?;
        let fwd = self.wait_load(&back_url, false)?;
        let fwd_url = self.active_tab()?["url"].clone();
        let back_ok = back == Load::Loaded && back_url == page_url;
        let fwd_ok = fwd == Load::Loaded && fwd_url == target;
        if !back_ok || !fwd_ok {
            let msg = format!(
                "back/forward: back to {back_url} ({back:?}, expected {page_url}), forward to \
                 {fwd_url} ({fwd:?}, expected {target})"
            );
            if strict && back != Load::Timeout && fwd != Load::Timeout {
                self.findings.failures.push(msg.clone());
            } else {
                self.findings.warnings.push(msg.clone());
            }
            return Ok(format!("followed {}; {msg}", short(&link)));
        }
        // End on the original page (the tab is checked as that site).
        self.browser.command("key alt+left")?;
        self.wait_load(&target, false)?;
        Ok(format!("followed {}, back and forward ok", short(&link)))
    }

    /// Saves a capture of the window under `shots/`.
    fn capture_file(&mut self, name: &str) {
        let Some(hwnd) = self.hwnd else { return };
        self.shot_count += 1;
        let file = self
            .out
            .join("shots")
            .join(format!("{:02}-{name}.png", self.shot_count));
        if let Err(e) = self.platform.shot(hwnd, "file", Some(&file)) {
            self.findings
                .warnings
                .push(format!("capture {name} failed: {e}"));
        }
    }

    fn switch_by_click(&mut self, index: usize) -> Result<(), String> {
        let state = self.browser.state()?;
        let r = rect(&tabs(&state)[index]["rect"]);
        let label = format!("click tab {} ({})", index + 1, self.label(index));
        let cmd = format!("click {:.0} {:.0}", r[0] + r[2] * 0.4, r[1] + r[3] / 2.0);
        self.switch(&cmd, &label, Some(index))
    }

    fn switch_by_key(&mut self, key: &str, label: &str, n: usize) -> Result<(), String> {
        let state = self.browser.state()?;
        let a = active_index(&state);
        let expected = match key {
            "ctrl+tab" => (a + 1) % n,
            "ctrl+shift+tab" => (a + n - 1) % n,
            "ctrl+9" => n - 1,
            "ctrl+1" => 0,
            _ => a,
        };
        if expected == a {
            return Ok(());
        }
        let label = format!("{label} to tab {} ({})", expected + 1, self.label(expected));
        self.switch(&format!("key {key}"), &label, Some(expected))
    }

    fn label(&self, index: usize) -> String {
        self.tab_sites
            .get(&index)
            .cloned()
            .unwrap_or_else(|| "?".into())
    }

    /// Sends `cmd`, checks that tab `expected` became active and that the
    /// tab strip of the window repainted.
    fn switch(&mut self, cmd: &str, label: &str, expected: Option<usize>) -> Result<(), String> {
        let before = self.browser.state()?;
        let frames0 = before["windows"][0]["frames"].as_i64().unwrap_or(0);
        let band = strip_band(&before, self.window_origin()?);
        if let Some(hwnd) = self.hwnd {
            self.platform.shot(hwnd, "before", None)?;
        }
        self.browser.command(cmd)?;
        let t = Instant::now();
        let after = self.browser.state()?;
        if let Some(e) = expected
            && active_index(&after) != e
        {
            self.findings.failures.push(format!(
                "{label}: tab {} is active instead of tab {}",
                active_index(&after) + 1,
                e + 1
            ));
        }
        self.repaint_check(label, frames0, band, t)
    }

    /// Scrolls the active page and checks that its area repainted.
    fn scroll_check(&mut self, label: &str) -> Result<(), String> {
        let before = self.browser.state()?;
        let frames0 = before["windows"][0]["frames"].as_i64().unwrap_or(0);
        let c = rect(&before["windows"][0]["content"]);
        let origin = self.window_origin()?;
        let scale = before["windows"][0]["scale"].as_f64().unwrap_or(1.0);
        let band = [
            origin.0 + (c[0] * scale) as i32,
            origin.1 + (c[1] * scale) as i32,
            (c[2] * scale) as i32,
            (c[3] * scale) as i32,
        ];
        if let Some(hwnd) = self.hwnd {
            self.platform.shot(hwnd, "before", None)?;
        }
        let x = c[0] + c[2] / 2.0;
        let y = c[1] + c[3] / 2.0;
        self.browser.command(&format!("wheel {x:.0} {y:.0} 600"))?;
        let t = Instant::now();
        self.repaint_check(&format!("scroll {label}"), frames0, band, t)?;
        self.browser.command(&format!("wheel {x:.0} {y:.0} -600"))?;
        Ok(())
    }

    /// Captures the window until `band` differs from the "before" capture.
    fn repaint_check(
        &mut self,
        label: &str,
        frames0: i64,
        band: [i32; 4],
        t: Instant,
    ) -> Result<(), String> {
        let mut changed = None;
        if let Some(hwnd) = self.hwnd {
            loop {
                std::thread::sleep(Duration::from_millis(150));
                self.platform.shot(hwnd, "after", None)?;
                let n = self.platform.diff("before", "after", band)?;
                changed = Some(n);
                if n >= MIN_CHANGED || t.elapsed() > REPAINT_TIMEOUT {
                    break;
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(500));
        }
        let ms = t.elapsed().as_millis();
        let frames = self.browser.state()?["windows"][0]["frames"]
            .as_i64()
            .unwrap_or(0)
            - frames0;
        let ok = changed.is_none_or(|n| n >= MIN_CHANGED);
        if !ok {
            let why = if frames > 0 {
                format!("{frames} frames rendered but the window did not change (frames dropped?)")
            } else {
                "no frame rendered".to_owned()
            };
            self.findings.failures.push(format!(
                "{label}: the window did not repaint within {} s: {why}",
                REPAINT_TIMEOUT.as_secs()
            ));
            self.capture_file(&format!("frozen-{}", sanitize(label)));
        }
        eprintln!(
            "xtask browse:   {label}: {} px changed, {frames} frames, {ms} ms{}",
            changed.map_or("-".into(), |n| n.to_string()),
            if ok { "" } else { "  FROZEN" }
        );
        self.paints.push(PaintCheck {
            what: label.to_owned(),
            frames,
            changed,
            ms,
            ok,
        });
        Ok(())
    }

    /// Where the client area starts in window captures (physical pixels).
    fn window_origin(&mut self) -> Result<(i32, i32), String> {
        if self.hwnd.is_none() {
            return Ok((0, 0));
        }
        let (_, left, top) = self.platform.find_window(self.browser.pid)?;
        let state = self.browser.state()?;
        let inner = &state["windows"][0]["inner_position"];
        let ix = inner[0].as_i64().unwrap_or(left as i64) as i32;
        let iy = inner[1].as_i64().unwrap_or(top as i64) as i32;
        Ok((ix - left, iy - top))
    }

    /// CPU and memory of every process over the idle period.
    fn measure(
        &mut self,
        state0: &Value,
        state1: &Value,
        p0: &HashMap<u32, ProcInfo>,
        p1: &HashMap<u32, ProcInfo>,
        wall: f64,
    ) -> String {
        let pid = self.browser.pid;
        let mut tab_of: HashMap<u32, String> = HashMap::new();
        for (i, t) in tabs(state1).iter().enumerate() {
            if let Some(p) = t["renderer_pid"].as_u64() {
                let entry = tab_of.entry(p as u32).or_default();
                if !entry.is_empty() {
                    entry.push(',');
                }
                entry.push_str(&format!("{}:{}", i + 1, self.label(i)));
            }
        }
        // Every tab has a live renderer, before and after.
        for state in [state0, state1] {
            for (i, t) in tabs(state).iter().enumerate() {
                match t["renderer_pid"].as_u64() {
                    Some(p) if p1.contains_key(&(p as u32)) || p0.contains_key(&(p as u32)) => {}
                    Some(p) => self.findings.failures.push(format!(
                        "tab {} ({}): renderer process {p} is not running",
                        i + 1,
                        self.label(i)
                    )),
                    // A crashed tab is reported as such.
                    None if t["crashes"].as_u64().unwrap_or(0) > 0 => {}
                    None => {
                        let msg = format!("tab {} ({}): no renderer process", i + 1, self.label(i));
                        if !self.findings.failures.contains(&msg) {
                            self.findings.failures.push(msg);
                        }
                    }
                }
            }
        }
        let frames = |s: &Value| s["windows"][0]["frames"].as_i64().unwrap_or(0);
        let front = active_index(state1);
        let mut table = format!(
            "Foreground tab {} ({}); the window rendered {} frames while idle.\n\n",
            front + 1,
            self.label(front),
            frames(state1) - frames(state0)
        );
        table.push_str(
            "| pid | process | tab | idle CPU (% of a core) | private MB | working set MB |\n\
             |---:|---|---|---:|---:|---:|\n",
        );
        for p in tree(p1, pid) {
            let now = &p1[&p];
            let cpu = p0
                .get(&p)
                .map(|was| now.cpu.saturating_sub(was.cpu) as f64 / 1e7 / wall * 100.0);
            let kind = if p == pid {
                "browser".to_owned()
            } else {
                now.kind.clone()
            };
            let tab = tab_of.get(&p).cloned().unwrap_or_default();
            let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
            table.push_str(&format!(
                "| {p} | {kind} | {tab} | {} | {:.0} | {:.0} |\n",
                cpu.map_or("new".into(), |c| format!("{c:.1}")),
                mb(now.private),
                mb(now.working_set),
            ));
            let cpu = cpu.unwrap_or(0.0);
            let limit = if p == pid {
                self.opts.cpu_limit
            } else {
                self.opts.child_cpu_limit
            };
            if cpu > limit {
                self.findings.failures.push(format!(
                    "{kind} process {p}{} uses {cpu:.1} % CPU while idle (limit {limit} %)",
                    if tab.is_empty() {
                        String::new()
                    } else {
                        format!(" (tab {tab})")
                    }
                ));
            }
            if p == pid && mb(now.private) > self.opts.memory_limit_mb {
                self.findings.failures.push(format!(
                    "browser process uses {:.0} MB private memory (limit {} MB)",
                    mb(now.private),
                    self.opts.memory_limit_mb
                ));
            }
        }
        table
    }

    /// Closes the browser; returns descendants still running afterwards
    /// (which are then killed by PID).
    fn shut_down(&mut self) -> Vec<u32> {
        let pid = self.browser.pid;
        let before = self
            .platform
            .procs(&self.exe_name)
            .map(|p| tree(&p, pid))
            .unwrap_or_default();
        let _ = self.browser.command("quit");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && self.browser.alive() {
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.browser.alive() {
            self.findings
                .failures
                .push("the browser did not exit within 15 s of quit (killed)".into());
            self.browser.proc.kill_tree();
        } else {
            let _ = self.browser.proc.child.wait();
        }
        // Children exit when their pipes close.
        let ours: HashSet<u32> = before.into_iter().filter(|p| *p != pid).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut left: Vec<u32> = Vec::new();
        while Instant::now() < deadline {
            let now = self.platform.procs(&self.exe_name).unwrap_or_default();
            left = ours
                .iter()
                .copied()
                .filter(|p| now.contains_key(p))
                .collect();
            if left.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        for p in &left {
            kill_pid(*p);
        }
        left.sort_unstable();
        left
    }

    /// Fails on crash and panic lines of the browser log.
    fn scan_log(&mut self, path: &Path) {
        let text = std::fs::read(path).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        const PATTERNS: &[&str] = &[
            "renderer terminated",
            "terminating the renderer",
            "panicked at",
            "rustOmium crashed",
            "stopped because of an error",
            "render error:",
        ];
        let mut seen = 0;
        for line in text.lines() {
            // "rustomium: window 1920x1200 @1.5x on <adapter>": the CPU
            // compositor makes the run unrepresentative of the GPU path
            // (e.g. the GPU crash guard fell back after failed starts).
            if self.findings.compositor.is_none()
                && let Some(rest) = line.strip_prefix("rustomium: window ")
                && let Some((_, on)) = rest.split_once(" on ")
            {
                let on = on.trim().to_owned();
                if on.starts_with("CPU") {
                    let why = if text.contains("GPU rendering did not complete") {
                        " because of the GPU crash guard (Settings → Graphics or RUSTOMIUM_GPU=gpu re-enables the GPU)"
                    } else {
                        ""
                    };
                    self.findings
                        .warnings
                        .push(format!("the window drew on the CPU compositor{why}: {on}"));
                }
                self.findings.compositor = Some(on);
            }
            if let Some(rest) = line.trim().strip_prefix("rustomium-verify: ") {
                if let Some(totals) = rest.strip_prefix("totals: ") {
                    self.findings.verify_totals.push(totals.to_owned());
                } else {
                    self.findings.verify.push(rest.to_owned());
                }
            }
            if PATTERNS.iter().any(|p| line.contains(p)) {
                seen += 1;
                if seen <= 5 {
                    self.findings
                        .failures
                        .push(format!("browser.log: {}", line.trim()));
                }
            }
        }
        if seen > 5 {
            self.findings
                .failures
                .push(format!("browser.log: {} more crash lines", seen - 5));
        }
        if let Ok(dir) = std::fs::read_dir(self.out.join("crash-logs"))
            && dir.flatten().next().is_some()
        {
            self.findings
                .failures
                .push("crash logs were written to crash-logs/".into());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Load {
    Loaded,
    ErrorPage,
    Timeout,
    Crashed,
}

/// The `tasks` automation reply's peaks as a Markdown table.
fn processes_summary(tasks: &Value) -> String {
    let mut t = String::from(
        "| pid | process | task | peak CPU (% of a core) | peak private MB | peak working set MB | samples | at the end |\n\
         |---:|---|---|---:|---:|---:|---:|---|\n",
    );
    let mb = |v: &Value| v.as_f64().unwrap_or(0.0) / (1024.0 * 1024.0);
    for p in tasks["peaks"].as_array().into_iter().flatten() {
        t.push_str(&format!(
            "| {} | {} | {} | {:.1} | {:.0} | {:.0} | {} | {} |\n",
            p["pid"].as_u64().map_or("-".into(), |p| p.to_string()),
            p["kind"].as_str().unwrap_or("?"),
            short(p["task"].as_str().unwrap_or("")).replace('|', r"\|"),
            p["cpu"].as_f64().unwrap_or(0.0),
            mb(&p["private_bytes"]),
            mb(&p["working_set"]),
            p["samples"].as_u64().unwrap_or(0),
            if p["running"].as_bool().unwrap_or(false) {
                "running"
            } else {
                "exited"
            },
        ));
    }
    t
}

fn tabs(state: &Value) -> Vec<Value> {
    state["windows"][0]["tabs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn active_index(state: &Value) -> usize {
    state["windows"][0]["active"].as_u64().unwrap_or(0) as usize
}

fn rect(v: &Value) -> [f64; 4] {
    let n = |i: usize| v[i].as_f64().unwrap_or(0.0);
    [n(0), n(1), n(2), n(3)]
}

/// The tab strip (physical pixels, window-relative): the tabs' row across
/// the whole client width.
fn strip_band(state: &Value, origin: (i32, i32)) -> [i32; 4] {
    let w = &state["windows"][0];
    let scale = w["scale"].as_f64().unwrap_or(1.0);
    let width = w["inner_size"][0].as_i64().unwrap_or(0) as i32;
    let r = tabs(state)
        .first()
        .map_or([0.0, 0.0, 0.0, 34.0], |t| rect(&t["rect"]));
    [
        origin.0,
        origin.1 + (r[1] * scale) as i32,
        width,
        ((r[3]) * scale).ceil() as i32,
    ]
}

/// Our error pages are titled with the bare host name.
fn is_error_page(url: &str, title: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .and_then(|r| r.split(['/', '?', '#']).next())
        .unwrap_or("");
    !host.is_empty() && title == host
}

/// Whether the URL answers outside the browser (HTTP status, or the error).
fn curl_probe(url: &str) -> String {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    match Command::new("curl")
        .args([
            "-sS",
            "-L",
            "-o",
            null,
            "-w",
            "%{http_code}",
            "--max-time",
            "15",
            url,
        ])
        .output()
    {
        Ok(o) if o.status.success() => format!("HTTP {}", String::from_utf8_lossy(&o.stdout)),
        Ok(o) => format!(
            "failed ({})",
            String::from_utf8_lossy(&o.stderr)
                .trim()
                .lines()
                .next()
                .unwrap_or("")
        ),
        Err(e) => format!("not run ({e})"),
    }
}

fn kill_pid(pid: u32) {
    let _ = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    } else {
        Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
    };
}

fn short(url: &str) -> String {
    let s: String = url.chars().take(70).collect();
    if s.len() < url.len() {
        format!("{s}…")
    } else {
        s
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `s` cut to at most `max` bytes (at a character boundary).
fn short_line(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn report(
    opts: &Opts,
    sites: &[SiteResult],
    paints: &[PaintCheck],
    findings: &Findings,
    procs_table: Option<&str>,
) -> Report {
    let mut t = String::from("# cargo xtask browse\n\n");
    t.push_str(&format!(
        "Compositor: {}\n\n## Sites\n\n",
        findings
            .compositor
            .as_deref()
            .unwrap_or("unknown (no window line in browser.log)")
    ));
    t.push_str("| site | status | load ms | title | note |\n|---|---|---:|---|---|\n");
    for s in sites {
        t.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            s.name,
            s.status,
            s.load_ms,
            short(&s.title).replace('|', "\\|"),
            s.note.replace('|', "\\|")
        ));
    }
    let frozen = paints.iter().filter(|p| !p.ok).count();
    t.push_str(&format!(
        "\n## Repaints ({} checks, {frozen} frozen)\n\n| action | frames | changed px | ms | result |\n|---|---:|---:|---:|---|\n",
        paints.len()
    ));
    for p in paints {
        t.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            p.what,
            p.frames,
            p.changed.map_or("-".into(), |n| n.to_string()),
            p.ms,
            if p.ok { "ok" } else { "FROZEN" }
        ));
    }
    if let Some(procs_table) = procs_table {
        t.push_str(&format!(
            "\n## Idle processes (after {} s, over {} s; limits: browser {} %, others {} %, browser private {} MB)\n\n{procs_table}",
            opts.settle, opts.idle, opts.cpu_limit, opts.child_cpu_limit, opts.memory_limit_mb
        ));
    }
    if opts.verify {
        t.push_str(&format!(
            "\n## Restyle and relayout verification ({} distinct mismatches)\n\n",
            findings.verify.len()
        ));
        for totals in &findings.verify_totals {
            t.push_str(&format!("- renderer totals: {totals}\n"));
        }
        if findings.verify_totals.is_empty() {
            t.push_str("- no renderer totals (renderers did not shut down cleanly)\n");
        }
        t.push('\n');
        for line in findings.verify.iter().take(100) {
            t.push_str(&format!("- {}\n", short_line(line, 600)));
        }
        if findings.verify.len() > 100 {
            t.push_str(&format!(
                "- ... {} more in browser.log\n",
                findings.verify.len() - 100
            ));
        }
    }
    let loaded = sites.iter().filter(|s| s.status == "ok").count();
    let skipped = sites
        .iter()
        .filter(|s| s.status.starts_with("skip"))
        .count();
    t.push_str("\n## Result\n\n");
    for f in &findings.failures {
        t.push_str(&format!("- FAIL: {f}\n"));
    }
    for w in &findings.warnings {
        t.push_str(&format!("- warning: {w}\n"));
    }
    let verdict = if let Some(first) = findings.failures.first() {
        Verdict::Fail(if findings.failures.len() > 1 {
            format!("{first} (and {} more)", findings.failures.len() - 1)
        } else {
            first.clone()
        })
    } else if loaded < 3.min(sites.len()) || (sites.len() > 1 && loaded * 2 < sites.len()) {
        Verdict::Inconclusive(format!("only {loaded} of {} sites loaded", sites.len()))
    } else {
        Verdict::Pass
    };
    t.push_str(&format!(
        "\n**{}**: {loaded} sites loaded, {skipped} skipped (network), {} repaint checks, {frozen} frozen, {} failures, {} warnings.\n",
        match &verdict {
            Verdict::Pass => "PASS",
            Verdict::Fail(_) => "FAIL",
            Verdict::Inconclusive(_) => "INCONCLUSIVE",
        },
        paints.len(),
        findings.failures.len(),
        findings.warnings.len()
    ));
    Report { text: t, verdict }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let o =
            parse_opts(&["--no-build".into(), "--sites".into(), "ansa,mdn".into()]).expect("valid");
        assert!(!o.build);
        assert_eq!(
            o.sites.as_deref(),
            Some(&["ansa".to_owned(), "mdn".to_owned()][..])
        );
        assert!(parse_opts(&["--sites".into(), "nope".into()]).is_err());
        assert!(parse_opts(&["--idle".into(), "x".into()]).is_err());
    }

    #[test]
    fn error_pages_and_links() {
        assert!(is_error_page("https://www.ansa.it/", "www.ansa.it"));
        assert!(!is_error_page("https://www.ansa.it/", "ANSA.it"));
        let Follow::Link { filter, .. } = SITES[2].follow else {
            panic!("wikipedia follows a link");
        };
        assert!(filter("https://en.wikipedia.org/wiki/Mozilla"));
        assert!(!filter("https://en.wikipedia.org/wiki/Help:Contents"));
        assert!(!filter(
            "https://en.wikipedia.org/wiki/Rust_(programming_language)#History"
        ));
    }

    #[test]
    fn processes_summary_lists_peaks() {
        let v: Value = serde_json::from_str(
            r#"{"rows":[],"peaks":[{"kind":"renderer","pid":42,"task":"Tab: A|B","cpu":12.34,
            "private_bytes":10485760,"working_set":20971520,"samples":3,"running":false}]}"#,
        )
        .unwrap();
        let t = processes_summary(&v);
        assert!(
            t.contains(r"| 42 | renderer | Tab: A\|B | 12.3 | 10 | 20 | 3 | exited |"),
            "{t}"
        );
    }

    #[test]
    fn process_tree() {
        let line = |pid: u32, ppid: u32| {
            parse_proc_line(&format!("{pid} {ppid} 100 2048 4096 renderer")).expect("valid")
        };
        let procs: HashMap<u32, ProcInfo> = [line(10, 1), line(11, 10), line(12, 11), line(13, 99)]
            .into_iter()
            .collect();
        assert_eq!(tree(&procs, 10), [10, 11, 12]);
        assert_eq!(procs[&11].private, 2048);
    }

    #[test]
    fn verdicts() {
        let site = |status: &str| SiteResult {
            name: "x".into(),
            status: status.into(),
            load_ms: 1,
            url: String::new(),
            title: String::new(),
            note: String::new(),
        };
        let opts = parse_opts(&[]).expect("valid");
        let ok: Vec<_> = (0..4).map(|_| site("ok")).collect();
        let f = Findings::default();
        assert_eq!(report(&opts, &ok, &[], &f, None).verdict, Verdict::Pass);
        let net: Vec<_> = (0..4).map(|_| site("skip (network)")).collect();
        assert!(matches!(
            report(&opts, &net, &[], &f, None).verdict,
            Verdict::Inconclusive(_)
        ));
        let f = Findings {
            failures: vec!["crash".into()],
            ..Findings::default()
        };
        assert!(matches!(
            report(&opts, &net, &[], &f, None).verdict,
            Verdict::Fail(_)
        ));
    }
}
