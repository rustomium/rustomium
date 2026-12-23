//! `cargo xtask bench <startup|pageload|js|memory|render|cache|all>`: compares
//! rustOmium with Chrome (or another Chromium browser) on this machine;
//! `cache` measures rustOmium's HTTP disk cache (cold vs warm loads).
//!
//! - Builds `rustomium` (and this tool) with `--release` and re-runs itself
//!   from `target/release` (benchmarks of a debug build are meaningless).
//! - Serves everything from `target/bench/` on a loopback HTTP server
//!   ([`server`]): the recorded page corpus ([`corpus`]), synthetic pages,
//!   and the JS suites, so both browsers load identical bytes with no
//!   network variance. Chrome resolves only 127.0.0.1.
//! - rustOmium is measured through its own binary (`--screenshot` with the
//!   opt-in `--bench-json`/`--bench-tab`/`--bench-hold` hooks; windowed
//!   startup via `RUSTOMIUM_TRACE_STARTUP`) and, for the JS suites, through
//!   `rustomium-webview` in a child process ([`webview`]). Chrome is driven
//!   over the DevTools Protocol ([`cdp`], [`chrome`]).
//! - Results go to `target/bench/results.json` and `target/bench/report.md`;
//!   the rendering gallery to `target/bench/render/index.html`.
//!
//! A missing Chrome, failed recordings, timeouts and suites that do not
//! complete are recorded as such; they never abort the run.

pub(crate) mod cdp;
pub(crate) mod chrome;
mod corpus;
pub(crate) mod imgdiff;
mod jitspeed;
mod js;
pub(crate) mod jsbench;
mod loadtime;
pub(crate) mod proc;
mod server;
pub(crate) mod stats;
mod webview;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustomium_gfx::RgbaImage;
use serde_json::{Map, Value, json};

use crate::suites::workspace_root;
use chrome::{Browser, ChromeInfo, Launch};
use stats::{round, summary_json};

const HELP: &str = "\
usage: cargo xtask bench <command> [options]

commands:
  startup     cold/warm start to first frame (headless and windowed), both browsers
  pageload    first paint / load / time to screenshot over the offline page corpus
  js          Speedometer 3.1, JetStream 2.2, MotionMark 1.3.2 (downloaded into target/bench/suites)
  memory      working set and private memory of the process tree: empty browser and 10 pages
              (or the --page pages, heavy ones included), with each renderer's breakdown
  render      screenshots in both browsers, pixel diff + SSIM, gallery, WPT reftest subset
  jsspeed     JS suites that complete on an interpreter (SunSpider 1.0.2, JetStream 2.2 subtests,
              our microbenchmarks), test by test: oxjs (engine only), rustOmium (web view), Chrome
  jitspeed    the jsspeed tests in oxjs: interpreter vs baseline JIT, interleaved (oxjs only;
              own options, see `cargo xtask bench jitspeed --help`)
  loadtime    rustOmium only: first frame, load and the renderer's time breakdown (script, style,
              layout, paint) over the corpus plus heavier recorded sites; --compare old binaries
  cache       rustOmium only: cold vs warm (HTTP disk cache) loads of the page corpus, served
              with cacheable headers (fresh: max-age=3600; revalidate: max-age=0 + ETag → 304)
  all         everything; writes target/bench/results.json and report.md

options:
  --runs <n>          runs per measurement (default 5)
  --chrome <path>     Chrome/Chromium/Edge executable (default: $CHROME, then auto-detect)
  --no-chrome         measure rustOmium only
  --no-window         skip windowed startup (no windows open)
  --rerecord          re-record the page corpus from the network
  --suite <id>        js: only this suite (speedometer3, jetstream2, motionmark); repeatable
  --js-timeout <s>    js: time limit per suite and browser (default 1500)
  --js-query <q>      js: append this query to every suite URL (e.g. `test=richards`, `iterationCount=2`);
                      repeatable; both browsers get the same URL
  --verify-style      js: check every incremental restyle of the rustOmium child against a full
                      restyle (RUSTOMIUM_VERIFY_STYLE; slow, timings meaningless); prints the
                      child's `rustomium-verify` lines and records them as `verify_style`
  --skip-reftest      render: do not run `cargo xtask reftest` or the Chrome reftest subset
  --reftest-sample <n> render: reftests in the Chrome subset (default 150)
  --quick             fewer pages (no stress pages), fewer JS iterations, no heavy JS tests
  --js-filter <s>     jsspeed: only tests whose id (suite/name) contains <s>; repeatable
  --no-build          do not build; use the existing target/release binaries
  --compare <exe>     loadtime: also measure this rustomium binary (interleaved); repeatable;
                      <exe>@NAME=VALUE sets environment variables (empty <exe>: the current one)
  --latency <ms>      loadtime: delay every response of the local server by this much
  --page <id>         pageload, loadtime, memory: only this corpus page (e.g. ansa); repeatable;
                      pageload then writes pageload-pages.json instead of results.json
  --log-dir <dir>     loadtime: keep each run's stderr in <dir>/<page>-<binary>-<run>.log
";

#[derive(Debug, Clone)]
struct Opts {
    command: String,
    runs: usize,
    chrome: Option<String>,
    no_chrome: bool,
    no_window: bool,
    no_build: bool,
    rerecord: bool,
    suites: Vec<String>,
    js_timeout: u64,
    js_query: Vec<String>,
    verify_style: bool,
    skip_reftest: bool,
    reftest_sample: usize,
    quick: bool,
    js_filter: Vec<String>,
    compare: Vec<String>,
    latency_ms: u64,
    pages: Vec<String>,
    log_dir: Option<String>,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut it = args.iter();
    let command = it.next().cloned().ok_or("missing command")?;
    let mut o = Opts {
        command,
        runs: 5,
        chrome: None,
        no_chrome: false,
        no_window: false,
        no_build: false,
        rerecord: false,
        suites: Vec::new(),
        js_timeout: 1500,
        js_query: Vec::new(),
        verify_style: false,
        skip_reftest: false,
        reftest_sample: 150,
        quick: false,
        js_filter: Vec::new(),
        compare: Vec::new(),
        latency_ms: 0,
        pages: Vec::new(),
        log_dir: None,
    };
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {a}"))
        };
        let num = |v: String| {
            v.parse::<u64>()
                .map_err(|_| format!("invalid number {v:?} for {a}"))
        };
        match a.as_str() {
            "--runs" => o.runs = num(value()?)?.clamp(1, 100) as usize,
            "--chrome" => o.chrome = Some(value()?),
            "--no-chrome" => o.no_chrome = true,
            "--no-window" => o.no_window = true,
            "--no-build" => o.no_build = true,
            "--rerecord" => o.rerecord = true,
            "--log-dir" => o.log_dir = Some(value()?),
            "--suite" => o.suites.push(value()?),
            "--js-timeout" => o.js_timeout = num(value()?)?.max(10),
            "--js-query" => o.js_query.push(value()?),
            "--verify-style" => o.verify_style = true,
            "--skip-reftest" => o.skip_reftest = true,
            "--reftest-sample" => o.reftest_sample = num(value()?)? as usize,
            "--quick" => o.quick = true,
            "--js-filter" => o.js_filter.push(value()?),
            "--compare" => o.compare.push(value()?),
            "--latency" => o.latency_ms = num(value()?)?.min(10_000),
            "--page" => o.pages.push(value()?),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(o)
}

/// Whether this xtask runs on rustOmium's own allocator (feature
/// `custom-alloc`, on by default), as the browser does.
pub(crate) const OWN_ALLOCATOR: bool = cfg!(feature = "custom-alloc");

/// The bench web view runs the engine in this process: without our
/// allocator every Rust allocation goes to the Windows heap, and timings
/// and profiles say little about the browser (~25 % of the renderer
/// thread in ntdll's heap). Refuses, with a loud message, unless
/// `RUSTOMIUM_BENCH_SYSTEM_ALLOC=1` asks for the system heap on purpose.
fn check_allocator(what: &str) -> Result<(), ExitCode> {
    if OWN_ALLOCATOR {
        return Ok(());
    }
    let allowed = std::env::var("RUSTOMIUM_BENCH_SYSTEM_ALLOC").is_ok_and(|v| v == "1");
    eprintln!(
        "\n*** xtask bench {what}: this xtask was built WITHOUT rustOmium's allocator \
         (feature `custom-alloc`): the web view would run on the system heap, unlike the \
         browser. Rebuild with `cargo build --release -p xtask` (the feature is on by \
         default; do not pass --no-default-features).{} ***\n",
        if allowed {
            " Going on: RUSTOMIUM_BENCH_SYSTEM_ALLOC=1."
        } else {
            " Set RUSTOMIUM_BENCH_SYSTEM_ALLOC=1 to measure the system heap on purpose."
        }
    );
    if allowed {
        Ok(())
    } else {
        Err(ExitCode::FAILURE)
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    if let Some(child @ ("__js" | "__jspage")) = args.first().map(String::as_str) {
        if let Err(code) = check_allocator(child) {
            return code;
        }
        return if child == "__js" {
            webview::run_js_child(&args[1..])
        } else {
            webview::run_jspage_child(&args[1..])
        };
    }
    if args.first().map(String::as_str) == Some("jitspeed") {
        return jitspeed::run(&args[1..]);
    }
    let opts = match parse_opts(args) {
        Ok(o)
            if [
                "startup", "pageload", "js", "jsspeed", "memory", "render", "cache", "loadtime",
                "all",
            ]
            .contains(&o.command.as_str()) =>
        {
            o
        }
        Ok(o) => {
            eprintln!("xtask bench: unknown command {}\n\n{HELP}", o.command);
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("xtask bench: {e}\n\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    if !opts.no_build
        && let Some(code) = build_and_reexec(args)
    {
        return code;
    }
    if ["js", "jsspeed", "all"].contains(&opts.command.as_str())
        && let Err(code) = check_allocator(&opts.command)
    {
        return code;
    }
    match Bench::new(opts) {
        Ok(mut b) => b.run(),
        Err(e) => {
            eprintln!("xtask bench: {e}");
            ExitCode::FAILURE
        }
    }
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Builds the release binaries. From a debug build of xtask, re-runs the
/// release xtask with the same arguments (returns its exit code).
fn build_and_reexec(args: &[String]) -> Option<ExitCode> {
    build_release("bench", args)
}

struct Bench {
    opts: Opts,
    dir: PathBuf,
    rustomium: PathBuf,
    /// The oxjs shell (frozen copy), if built.
    oxjs: Option<PathBuf>,
    chrome: Option<ChromeInfo>,
    chrome_error: Option<String>,
    server: server::Server,
    results: Map<String, Value>,
}

fn unix_us(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e6)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The `{"bench":1,...}` line printed by `rustomium --bench-json`.
fn parse_bench_line(stdout: &str, key: &str) -> Option<Value> {
    stdout
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v.get(key).is_some())
}

/// The quiet window rustOmium's headless mode waits after the last frame
/// to decide that a page is stable (`--bench-json` reports it): not part of
/// the time to a stable frame. Zero if the page never went quiet.
fn settle_quiet_ms(v: &Value) -> f64 {
    if v["settled"].as_bool() == Some(true) {
        v["settle_quiet_ms"].as_f64().unwrap_or(0.0)
    } else {
        0.0
    }
}

/// The last `n` lines of `text`.
fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

impl Bench {
    fn new(opts: Opts) -> Result<Bench, String> {
        let dir = workspace_root().join("target").join("bench");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let rustomium = release_exe("rustomium");
        if !rustomium.is_file() {
            return Err(format!(
                "{} is missing; run without --no-build",
                rustomium.display()
            ));
        }
        // Run a frozen copy: a concurrent `cargo build --release` must not
        // swap the binary in the middle of a run. The DLLs shipped next to
        // it go along: without `dxcompiler.dll` the browser compiles its
        // D3D12 shaders with FXC, which adds ~1.7 s to every windowed
        // start (the package ships the DLL).
        let frozen = dir.join("bin").join(exe("rustomium"));
        let rustomium = match std::fs::create_dir_all(dir.join("bin"))
            .and_then(|()| std::fs::copy(&rustomium, &frozen))
            .and_then(|_| copy_shipped_dlls(&rustomium, &dir.join("bin")))
        {
            Ok(()) => frozen,
            Err(_) => rustomium,
        };
        let oxjs = release_exe("oxjs");
        let oxjs = oxjs.is_file().then(|| {
            let frozen = dir.join("bin").join(exe("oxjs"));
            match std::fs::copy(&oxjs, &frozen) {
                Ok(_) => frozen,
                Err(_) => oxjs,
            }
        });
        let (chrome, chrome_error) = if opts.no_chrome {
            (None, Some("skipped (--no-chrome)".to_owned()))
        } else {
            match chrome::find(opts.chrome.as_deref()) {
                Ok(c) => {
                    eprintln!(
                        "xtask bench: {} {} at {}",
                        c.name,
                        c.version,
                        c.path.display()
                    );
                    (Some(c), None)
                }
                Err(e) => {
                    eprintln!("xtask bench: {e}; Chrome measurements are skipped");
                    (None, Some(e))
                }
            }
        };
        corpus::write_synthetic(&dir.join("synthetic"))?;
        let server = server::Server::start(dir.clone())?;
        let results = std::fs::read_to_string(dir.join("results.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        Ok(Bench {
            opts,
            dir,
            rustomium,
            oxjs,
            chrome,
            chrome_error,
            server,
            results,
        })
    }

    fn run(&mut self) -> ExitCode {
        let all = self.opts.command == "all";
        let cmd = self.opts.command.clone();
        self.results
            .insert("environment".into(), self.environment());
        if all || cmd == "startup" {
            let v = self.startup();
            self.save("startup", v);
        }
        if all || cmd == "pageload" {
            let v = self.pageload();
            if !self.opts.pages.is_empty() {
                // Part of the corpus: its own file, not results.json.
                let path = self.dir.join("pageload-pages.json");
                let text = serde_json::to_string_pretty(&v).expect("serializes");
                if let Err(e) = std::fs::write(&path, text) {
                    eprintln!("xtask bench: cannot write {}: {e}", path.display());
                    return ExitCode::FAILURE;
                }
                eprintln!("xtask bench: wrote {}", path.display());
                return ExitCode::SUCCESS;
            }
            self.save("pageload", v);
        }
        if all || cmd == "memory" {
            let v = self.memory();
            self.save("memory", v);
        }
        if all || cmd == "render" {
            let v = self.render();
            self.save("render", v);
        }
        if all || cmd == "js" {
            let v = self.js();
            self.save("js", v);
        }
        if cmd == "jsspeed" {
            let v = self.jsspeed();
            self.save("jsspeed", v);
        }
        if cmd == "cache" {
            let v = self.cache();
            self.save("cache", v);
        }
        if cmd == "loadtime" {
            // Own files (loadtime.json / .md), not results.json.
            self.loadtime();
            return ExitCode::SUCCESS;
        }
        eprintln!(
            "xtask bench: wrote {} and {}",
            self.dir.join("results.json").display(),
            self.dir.join("report.md").display()
        );
        ExitCode::SUCCESS
    }

    /// Stores a section and rewrites results.json and report.md.
    fn save(&mut self, key: &str, mut value: Value) {
        if let Some(load) = cpu_load_percent() {
            value["cpu_load_percent_after"] = json!(load);
        }
        self.results.insert(key.into(), value);
        self.results
            .insert("environment".into(), self.environment_cached());
        let v = Value::Object(self.results.clone());
        let _ = std::fs::write(
            self.dir.join("results.json"),
            serde_json::to_string_pretty(&v).expect("serializes"),
        );
        let _ = std::fs::write(self.dir.join("report.md"), report_markdown(&v));
    }

    fn environment_cached(&self) -> Value {
        self.results
            .get("environment")
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn environment(&self) -> Value {
        let mut env = system_info();
        let version = browser_command(&self.rustomium)
            .arg("--version")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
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
        env["date"] = json!(today());
        // The bench children opt out of EcoQoS (see `webview.rs`); each JS
        // result records whether that worked (`power_throttling`).
        env["power_throttling"] = json!(if cfg!(windows) { "off" } else { "n/a" });
        env["rustomium"] = json!({
            "version": version,
            "git_revision": rev,
            "build": "release (lto = \"thin\", codegen-units = 1)",
            "rustc": rustc,
            "binary": self.rustomium.display().to_string(),
            // The web view of the JS benches runs in this xtask's children.
            "web_view_allocator": if OWN_ALLOCATOR { "rustomium-alloc" } else { "system" },
        });
        env["chrome"] = match &self.chrome {
            Some(c) => {
                json!({ "name": c.name, "version": c.version, "path": c.path.display().to_string() })
            }
            None => json!({ "missing": self.chrome_error }),
        };
        env["runs"] = json!(self.opts.runs);
        env["cpu_load_percent_at_start"] = json!(cpu_load_percent());
        env
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.server.origin())
    }

    /// `rustomium --screenshot ... --bench-json <url>`.
    fn rustomium_shot(
        &self,
        url: &str,
        out: &Path,
        extra: &[&str],
    ) -> Result<(proc::RunOutput, Value), String> {
        let mut cmd = browser_command(&self.rustomium);
        cmd.arg("--screenshot")
            .arg(out)
            .args([
                "--content-only",
                "--width",
                "1280",
                "--height",
                "800",
                "--timeout",
                "30000",
                "--bench-json",
            ])
            .args(extra)
            .arg(url);
        let r = proc::run(&mut cmd, Duration::from_secs(90))?;
        if r.timed_out {
            return Err("timed out (90 s)".into());
        }
        match parse_bench_line(&r.stdout, "bench") {
            Some(v) => Ok((r, v)),
            None => Err(format!(
                "no timings (exit {:?}): {}",
                r.code,
                tail(&r.stderr, 3).replace('\n', " | ")
            )),
        }
    }

    fn launch_chrome(
        &self,
        headless: bool,
        profile: &str,
        fresh: bool,
        url: Option<String>,
    ) -> Result<Browser, String> {
        let info = self.chrome.as_ref().ok_or("no Chrome")?;
        let profile = self.dir.join("profiles").join(profile);
        if fresh {
            let _ = std::fs::remove_dir_all(&profile);
        }
        Browser::launch(
            info,
            &Launch {
                headless,
                profile,
                url,
                width: 1280,
                height: 800,
            },
        )
    }

    // ------------------------------------------------------------ startup

    fn startup(&mut self) -> Value {
        eprintln!("xtask bench: startup");
        let url = self.url("synthetic/startup.html");
        let runs = self.opts.runs;
        let shot = self.dir.join("shots").join("startup.png");
        let _ = std::fs::create_dir_all(shot.parent().expect("has parent"));
        let mut out = json!({
            "page": "synthetic/startup.html (an h1 and a paragraph)",
            "method": "1 cold run (first launch in this session; Chrome with a new profile) + N warm runs (Chrome reusing the profile). Times are from process spawn (harness clock) to the browser-reported event, compared on the system wall clock.",
        });

        // rustOmium headless.
        let mut samples: Vec<[f64; 3]> = Vec::new();
        let mut errors = Vec::new();
        for _ in 0..=runs {
            match self.rustomium_shot(&url, &shot, &[]) {
                Ok((r, v)) => {
                    let spawn = unix_us(r.spawned_at);
                    let at = |k: &str| v[k].as_f64().map_or(f64::NAN, |t| (t - spawn) / 1e3);
                    samples.push([
                        at("first_frame_unix_us"),
                        at("pixels_unix_us") - settle_quiet_ms(&v),
                        ms(r.wall),
                    ]);
                }
                Err(e) => errors.push(e),
            }
        }
        out["rustomium_headless"] = cold_warm(
            &samples,
            &["first_frame_ms", "pixels_ms", "process_wall_ms"],
            "rustomium --screenshot --content-only --bench-json: spawn → first frame (display list) / pixels rasterized (minus the 1.5 s post-load quiet window used to detect a stable page); wall = spawn → exit (includes that window, PNG encoding and shutdown)",
            &errors,
        );

        // rustOmium windowed.
        if !self.opts.no_window {
            let mut samples = Vec::new();
            let mut errors = Vec::new();
            for _ in 0..=runs {
                match self.rustomium_windowed(&url) {
                    Ok(s) => samples.push(s),
                    Err(e) => errors.push(e),
                }
            }
            out["rustomium_windowed"] = cold_warm(
                &samples,
                &["first_window_frame_ms", "first_page_frame_ms"],
                "rustomium --exit-after 1500 <url> with RUSTOMIUM_TRACE_STARTUP=1: spawn → arrival of the 'first frame presented' / 'first page frame' trace lines on stderr",
                &errors,
            );
        }

        if self.chrome.is_some() {
            for (headless, key) in [(true, "chrome_headless"), (false, "chrome_windowed")] {
                if !headless && self.opts.no_window {
                    continue;
                }
                let mut samples = Vec::new();
                let mut errors = Vec::new();
                for i in 0..=runs {
                    match self.chrome_startup(headless, i == 0, &url) {
                        Ok(s) => samples.push(s),
                        Err(e) => errors.push(e),
                    }
                }
                out[key] = cold_warm(
                    &samples,
                    &["first_contentful_paint_ms", "screenshot_ms"],
                    "chrome [--headless=new] --remote-debugging-port=0 <url>: spawn → performance.timeOrigin + first-contentful-paint (page clock, compared with the spawn time on the wall clock); screenshot = spawn → Page.captureScreenshot returned over CDP",
                    &errors,
                );
            }
            // Plain command-line screenshot, the closest analogue of `rustomium --screenshot`.
            let info = self.chrome.clone().expect("checked");
            let mut walls = Vec::new();
            let mut errors = Vec::new();
            for i in 0..=runs {
                let profile = self.dir.join("profiles").join("cli");
                if i == 0 {
                    let _ = std::fs::remove_dir_all(&profile);
                }
                let mut cmd = Command::new(&info.path);
                cmd.args(chrome::common_flags(1280, 800))
                    .arg("--headless=new")
                    .arg(format!(
                        "--screenshot={}",
                        self.dir.join("shots").join("chrome-cli.png").display()
                    ))
                    .arg(format!("--user-data-dir={}", profile.display()))
                    .arg(&url);
                match proc::run(&mut cmd, Duration::from_secs(60)) {
                    Ok(r) if !r.timed_out => walls.push([ms(r.wall)]),
                    Ok(_) => errors.push("timed out".to_owned()),
                    Err(e) => errors.push(e),
                }
            }
            out["chrome_cli_screenshot"] = cold_warm(
                &walls,
                &["process_wall_ms"],
                "chrome --headless=new --screenshot=<file> <url>: spawn → exit",
                &errors,
            );
        } else {
            out["chrome"] = json!({ "skipped": self.chrome_error });
        }
        out
    }

    fn rustomium_windowed(&self, url: &str) -> Result<Vec<f64>, String> {
        let spawned = Instant::now();
        let mut child = browser_command(&self.rustomium)
            .args(["--exit-after", "1500", url])
            .env("RUSTOMIUM_TRACE_STARTUP", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let lines = proc::lines_with_time(child.stderr.take().expect("piped"));
        let (mut window, mut page) = (None, None);
        let deadline = spawned + Duration::from_secs(30);
        while let Ok((t, line)) =
            lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if line.contains("first frame presented") && window.is_none() {
                window = Some(ms(t - spawned));
            }
            if line.contains("first page frame") && page.is_none() {
                page = Some(ms(t - spawned));
            }
        }
        proc::wait_or_kill(&mut child, Duration::from_secs(10));
        match (window, page) {
            (Some(w), Some(p)) => Ok(vec![w, p]),
            (Some(w), None) => Ok(vec![w, f64::NAN]),
            _ => Err("no 'first frame presented' trace line".into()),
        }
    }

    fn chrome_startup(&self, headless: bool, fresh: bool, url: &str) -> Result<Vec<f64>, String> {
        let name = if headless {
            "startup-headless"
        } else {
            "startup-windowed"
        };
        let mut b = self.launch_chrome(headless, name, fresh, Some(url.to_owned()))?;
        let result = (|| {
            let session = b.attach_first_page()?;
            let deadline = Instant::now() + Duration::from_secs(30);
            let fcp = loop {
                let v = b.eval(
                    &session,
                    "(() => { const p = performance.getEntriesByName('first-contentful-paint')[0]; \
                     return location.href.startsWith('http') && document.readyState === 'complete' && p ? performance.timeOrigin + p.startTime : 0; })()",
                    Duration::from_secs(10),
                )?;
                if let Some(t) = v.as_f64().filter(|t| *t > 0.0) {
                    break t;
                }
                if Instant::now() > deadline {
                    return Err("no first-contentful-paint entry".to_owned());
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            b.screenshot(&session)?;
            let shot = ms(b.spawned.elapsed());
            Ok(vec![fcp - unix_us(b.spawned_at) / 1e3, shot])
        })();
        b.close();
        result
    }

    // ------------------------------------------------------------ corpus

    /// Records the corpus if needed; returns the pages available offline as
    /// (id, name, path under the server root, original URL).
    fn corpus(&mut self, include_stress: bool) -> (Vec<(String, String, String, String)>, Value) {
        let dir = self.dir.join("corpus");
        // `--page` picks pages by id, the heavy ones included.
        let picked = &self.opts.pages;
        let real: Vec<corpus::RealPage> = corpus::REAL_PAGES
            .iter()
            .chain(corpus::HEAVY_PAGES.iter().filter(|_| !picked.is_empty()))
            .filter(|p| picked.is_empty() || picked.iter().any(|f| f == p.id))
            .copied()
            .collect();
        let include_stress = include_stress && picked.is_empty();
        let recorded = corpus::record_all(&dir, &real, self.opts.rerecord);
        let mut pages = Vec::new();
        let mut log = Vec::new();
        for (page, rec) in real.iter().zip(&recorded) {
            log.push(json!({ "id": rec.id, "ok": rec.ok, "message": rec.message }));
            if rec.ok {
                pages.push((
                    page.id.to_owned(),
                    page.name.to_owned(),
                    format!("corpus/{}/index.html", page.id),
                    page.url.to_owned(),
                ));
            }
        }
        if include_stress {
            for s in corpus::STRESS {
                pages.push((
                    s.id.to_owned(),
                    s.name.to_owned(),
                    format!("synthetic/{}.html", s.id),
                    "synthetic".into(),
                ));
            }
        }
        (pages, json!(log))
    }

    // ------------------------------------------------------------ pageload

    fn pageload(&mut self) -> Value {
        eprintln!("xtask bench: pageload");
        let (pages, recording) = self.corpus(!self.opts.quick);
        let runs = self.opts.runs;
        let shots = self.dir.join("shots");
        for b in ["rustomium", "chrome"] {
            let _ = std::fs::create_dir_all(shots.join(b));
        }
        let mut rows = Vec::new();
        for (id, name, path, original) in &pages {
            eprintln!("xtask bench:   {id}");
            let url = self.url(path);
            // A fresh browser per page: state accumulated over many browser
            // contexts must not leak into later pages.
            let mut chrome = match self.chrome.is_some() {
                true => match self.launch_chrome(true, "pageload", true, None) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        eprintln!("xtask bench: cannot start Chrome: {e}");
                        None
                    }
                },
                false => None,
            };
            // Runs alternate between the browsers so both see the same
            // background load.
            let (mut fp, mut load, mut total) = (Vec::new(), Vec::new(), Vec::new());
            let (mut cfp, mut cload, mut ctotal) = (Vec::new(), Vec::new(), Vec::new());
            let (mut errors, mut cerrors) = (Vec::new(), Vec::new());
            let mut incomplete = 0;
            for run in 0..runs {
                let out = if run == 0 {
                    shots.join("rustomium").join(format!("{id}.png"))
                } else {
                    shots.join("tmp.png")
                };
                match self.rustomium_shot(&url, &out, &[]) {
                    Ok((_, v)) => {
                        fp.push(v["first_frame_ms"].as_f64().unwrap_or(f64::NAN));
                        if v["complete"].as_bool() == Some(true) {
                            load.push(v["load_ms"].as_f64().unwrap_or(f64::NAN));
                        } else {
                            incomplete += 1;
                        }
                        let nav = v["nav_start_unix_us"].as_f64().unwrap_or(f64::NAN);
                        total.push(
                            (v["pixels_unix_us"].as_f64().unwrap_or(f64::NAN) - nav) / 1e3
                                - settle_quiet_ms(&v),
                        );
                    }
                    Err(e) => errors.push(e),
                }
                if let Some(b) = chrome.as_mut() {
                    match chrome_pageload(b, &url) {
                        Ok((p, l, t, img)) => {
                            cfp.push(p);
                            cload.push(l);
                            ctotal.push(t);
                            if run == 0 {
                                let _ =
                                    img.save_png(shots.join("chrome").join(format!("{id}.png")));
                            }
                        }
                        Err(e) => cerrors.push(e),
                    }
                }
            }
            let rusto = json!({
                "first_paint_ms": summary_json(&fp),
                "load_ms": summary_json(&load),
                "screenshot_ms": summary_json(&total),
                "incomplete_runs": incomplete,
                "errors": errors,
            });
            let chrome_row = match chrome {
                None => {
                    json!({ "skipped": self.chrome_error.clone().unwrap_or_else(|| "Chrome failed to start".into()) })
                }
                Some(_) => json!({
                    "first_paint_ms": summary_json(&cfp),
                    "load_ms": summary_json(&cload),
                    "screenshot_ms": summary_json(&ctotal),
                    "errors": cerrors,
                }),
            };
            rows.push(json!({ "id": id, "name": name, "url": original, "local": path, "rustomium": rusto, "chrome": chrome_row }));
            if let Some(b) = chrome {
                b.close();
            }
        }
        let real: Vec<&Value> = rows.iter().filter(|r| r["url"] != "synthetic").collect();
        let agg = |who: &str, metric: &str| {
            let v: Vec<f64> = real
                .iter()
                .filter_map(|r| r[who][metric]["median"].as_f64())
                .collect();
            json!({ "pages": v.len(), "median_of_medians": stats::median(&v).map(round) })
        };
        json!({
            "method": "Each run is a fresh rustomium process (`--screenshot --content-only --bench-json`, 1280×800, DPR 1; times from the navigation request) and a fresh Chrome tab in a new browser context with the cache disabled (times from navigation start: paint timing first-contentful-paint, navigation timing loadEventStart; screenshot = Page.navigate → Page.captureScreenshot returned). rustOmium's 'first paint' is its first display list (rasterized later); 'screenshot' ends when its pixels are rasterized (no PNG encoding), minus the 1.5 s quiet window its headless mode waits after the last frame to decide the page is stable, Chrome's when the PNG arrived over CDP.",
            "runs": runs,
            "recording": recording,
            "pages": rows,
            "aggregate_real_pages": {
                "rustomium": { "load_ms": agg("rustomium", "load_ms"), "first_paint_ms": agg("rustomium", "first_paint_ms") },
                "chrome": { "load_ms": agg("chrome", "load_ms"), "first_paint_ms": agg("chrome", "first_paint_ms") },
            },
        })
    }

    // ------------------------------------------------------------ cache

    /// Cold (empty disk cache) vs warm (primed disk cache) page loads, each
    /// run a fresh rustomium process with `--disk-cache-dir`.
    fn cache(&mut self) -> Value {
        eprintln!("xtask bench: cache");
        let (pages, recording) = self.corpus(false);
        let runs = self.opts.runs;
        let work = self.dir.join("cache-runs");
        let shot = self.dir.join("shots").join("cache.png");
        let _ = std::fs::create_dir_all(self.dir.join("shots"));
        let mut modes = Vec::new();
        for (mode, caching) in [
            ("fresh", server::Caching::Fresh),
            ("revalidate", server::Caching::Revalidate),
        ] {
            let server = match server::Server::start_with(self.dir.clone(), caching) {
                Ok(s) => s,
                Err(e) => {
                    modes.push(json!({ "mode": mode, "error": e }));
                    continue;
                }
            };
            let mut rows = Vec::new();
            for (id, name, path, _) in &pages {
                eprintln!("xtask bench:   {mode} {id}");
                let url = format!("{}/{path}", server.origin());
                let measure = |dir: &Path| -> Result<(f64, f64), String> {
                    let d = dir.to_string_lossy().into_owned();
                    let (_, v) = self.rustomium_shot(&url, &shot, &["--disk-cache-dir", &d])?;
                    if v["complete"].as_bool() != Some(true) {
                        return Err("incomplete".into());
                    }
                    Ok((
                        v["first_frame_ms"].as_f64().unwrap_or(f64::NAN),
                        v["load_ms"].as_f64().unwrap_or(f64::NAN),
                    ))
                };
                let (mut cold_fp, mut cold_load, mut warm_fp, mut warm_load) =
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                let mut errors = Vec::new();
                for run in 0..runs {
                    let dir = work.join(format!("{mode}-{id}-cold-{run}"));
                    let _ = std::fs::remove_dir_all(&dir);
                    match measure(&dir) {
                        Ok((fp, load)) => {
                            cold_fp.push(fp);
                            cold_load.push(load);
                        }
                        Err(e) => errors.push(format!("cold: {e}")),
                    }
                    let _ = std::fs::remove_dir_all(&dir);
                }
                let warm = work.join(format!("{mode}-{id}-warm"));
                let _ = std::fs::remove_dir_all(&warm);
                if let Err(e) = measure(&warm) {
                    errors.push(format!("priming: {e}"));
                }
                for _ in 0..runs {
                    match measure(&warm) {
                        Ok((fp, load)) => {
                            warm_fp.push(fp);
                            warm_load.push(load);
                        }
                        Err(e) => errors.push(format!("warm: {e}")),
                    }
                }
                let _ = std::fs::remove_dir_all(&warm);
                let speedup = match (stats::median(&cold_load), stats::median(&warm_load)) {
                    (Some(c), Some(w)) if w > 0.0 => json!(round(c / w)),
                    _ => Value::Null,
                };
                rows.push(json!({
                    "id": id,
                    "name": name,
                    "cold": { "first_paint_ms": summary_json(&cold_fp), "load_ms": summary_json(&cold_load) },
                    "warm": { "first_paint_ms": summary_json(&warm_fp), "load_ms": summary_json(&warm_load) },
                    "load_speedup": speedup,
                    "errors": errors,
                }));
            }
            modes.push(json!({ "mode": mode, "pages": rows }));
        }
        let _ = std::fs::remove_dir_all(&work);
        for m in &modes {
            for r in m["pages"].as_array().into_iter().flatten() {
                eprintln!(
                    "xtask bench: cache {:<10} {:<12} load cold {:>7} ms, warm {:>7} ms (×{}); first paint cold {:>7} ms, warm {:>7} ms",
                    m["mode"].as_str().unwrap_or(""),
                    r["id"].as_str().unwrap_or(""),
                    f(&r["cold"]["load_ms"]["median"]),
                    f(&r["warm"]["load_ms"]["median"]),
                    f(&r["load_speedup"]),
                    f(&r["cold"]["first_paint_ms"]["median"]),
                    f(&r["warm"]["first_paint_ms"]["median"]),
                );
            }
        }
        json!({
            "method": "rustomium --screenshot --content-only --bench-json --disk-cache-dir <dir>, a fresh process per run. Cold: an empty cache directory per run. Warm: one priming run fills the directory, then the runs reuse it. The local server sends either max-age=3600 (fresh: no requests on warm loads) or max-age=0 (revalidate: every resource answered 304), both with ETag/Last-Modified.",
            "runs": runs,
            "recording": recording,
            "modes": modes,
        })
    }

    // ------------------------------------------------------------ memory

    fn memory(&mut self) -> Value {
        eprintln!("xtask bench: memory");
        let (ids, urls) = if self.opts.pages.is_empty() {
            let (pages, _) = self.corpus(true);
            let urls: Vec<String> = pages.iter().take(10).map(|p| self.url(&p.2)).collect();
            let ids: Vec<String> = pages.iter().take(10).map(|p| p.0.clone()).collect();
            (ids, urls)
        } else {
            // Named pages, the heavy ones included (recorded on first use).
            let dir = self.dir.join("corpus");
            let all: Vec<corpus::RealPage> = corpus::REAL_PAGES
                .iter()
                .chain(corpus::HEAVY_PAGES)
                .filter(|p| self.opts.pages.iter().any(|f| f == p.id))
                .copied()
                .collect();
            let recorded = corpus::record_all(&dir, &all, self.opts.rerecord);
            let ok: Vec<&corpus::RealPage> = all
                .iter()
                .zip(&recorded)
                .filter(|(_, r)| r.ok)
                .map(|(p, _)| p)
                .collect();
            (
                ok.iter().map(|p| p.id.to_owned()).collect(),
                ok.iter()
                    .map(|p| self.url(&format!("corpus/{}/index.html", p.id)))
                    .collect(),
            )
        };
        if urls.is_empty() {
            return json!({ "error": "no page recorded" });
        }
        let mut out = json!({
            "method": format!("Sum over the browser process and all its descendants (Windows: Win32_Process WorkingSetSize, PeakWorkingSetSize and PrivatePageCount via CIM; Linux: VmRSS/VmHWM/RssAnon), taken {MEMORY_SETTLE_S} s after loading (after the renderers' post-load memory trim). 'peak' sums each process's own high-water mark. rustOmium: headless `--screenshot` of about:blank (empty) or of the first page plus `--bench-tab` for the others (one renderer process per page plus the network process), held alive with `--bench-hold`; each renderer prints its estimated breakdown (RUSTOMIUM_MEM_STATS: script heap by kind, syntax trees, code, shapes, strings, DOM, decoded images) when its page completes and when it shuts down after the hold. Chrome: headless, a new profile, one tab per page."),
            "pages": ids,
        });
        out["rustomium_empty"] = self.rustomium_memory(&["about:blank".to_owned()]);
        out["rustomium_pages"] = self.rustomium_memory(&urls);
        if self.chrome.is_some() {
            out["chrome_empty"] = self.chrome_memory(&[]);
            out["chrome_pages"] = self.chrome_memory(&urls);
        } else {
            out["chrome"] = json!({ "skipped": self.chrome_error });
        }
        out
    }

    fn rustomium_memory(&self, urls: &[String]) -> Value {
        let mut cmd = browser_command(&self.rustomium);
        cmd.arg("--screenshot")
            .arg(self.dir.join("shots").join("mem.png"))
            .args(["--content-only", "--timeout", "30000", "--bench-hold"])
            .arg((MEMORY_SETTLE_S * 1000 + 4000).to_string())
            .env("RUSTOMIUM_MEM_STATS", "1");
        for u in &urls[1..] {
            cmd.args(["--bench-tab", u]);
        }
        let log = self.dir.join("shots").join("mem-stderr.txt");
        let stderr = std::fs::File::create(&log)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.arg(&urls[0])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return json!({ "error": e.to_string() }),
        };
        let lines = proc::lines_with_time(child.stdout.take().expect("piped"));
        let deadline = Instant::now() + Duration::from_secs(30 * urls.len() as u64 + 30);
        let mut held = None;
        while let Ok((_, line)) =
            lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if line.contains("bench_hold") {
                held = serde_json::from_str::<Value>(&line).ok();
                break;
            }
        }
        let mut result = match held {
            None => json!({ "error": "did not reach the hold point" }),
            Some(h) => {
                std::thread::sleep(Duration::from_secs(MEMORY_SETTLE_S));
                mem_json(proc::snapshot_tree(child.id()), Some(h))
            }
        };
        proc::wait_or_kill(&mut child, Duration::from_secs(30));
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let breakdown = parse_mem_stats(&text);
        if !breakdown.is_empty() {
            result["renderers"] = Value::Array(breakdown);
        }
        result
    }

    fn chrome_memory(&self, urls: &[String]) -> Value {
        let mut b = match self.launch_chrome(true, "memory", true, None) {
            Ok(b) => b,
            Err(e) => return json!({ "error": e }),
        };
        let mut loaded = 0;
        for u in urls {
            if let Ok(page) = b.new_page(false, 1280, 800)
                && b.navigate(&page.session, u, Duration::from_secs(30))
                    .is_ok()
            {
                loaded += 1;
            }
        }
        std::thread::sleep(Duration::from_secs(4));
        let v = mem_json(
            proc::snapshot_tree(b.child.id()),
            Some(json!({ "tabs": urls.len(), "tabs_complete": loaded })),
        );
        b.close();
        v
    }

    // ------------------------------------------------------------ render

    fn render(&mut self) -> Value {
        eprintln!("xtask bench: render");
        let (mut pages, _) = self.corpus(!self.opts.quick);
        for p in corpus::CSS_PAGES {
            pages.push((
                p.id.to_owned(),
                p.name.to_owned(),
                format!("synthetic/{}.html", p.id),
                "synthetic".into(),
            ));
        }
        let out_dir = self.dir.join("render");
        let _ = std::fs::create_dir_all(&out_dir);
        let mut chrome = self
            .chrome
            .as_ref()
            .and_then(|_| self.launch_chrome(true, "render", true, None).ok());
        let mut rows = Vec::new();
        for (id, name, path, original) in &pages {
            eprintln!("xtask bench:   {id}");
            let url = self.url(path);
            let page_dir = out_dir.join(id);
            let _ = std::fs::create_dir_all(&page_dir);
            let rpath = page_dir.join("rustomium.png");
            let ours = self
                .rustomium_shot(&url, &rpath, &[])
                .and_then(|_| RgbaImage::load_png(&rpath).map_err(|e| e.to_string()));
            let theirs = match chrome.as_mut() {
                None => Err("Chrome not available".to_owned()),
                Some(b) => chrome_render_shot(b, &url, 1280, 800).inspect(|img| {
                    let _ = img.save_png(page_dir.join("chrome.png"));
                }),
            };
            let mut row = json!({ "id": id, "name": name, "url": original, "local": path });
            match (&ours, &theirs) {
                (Ok(a), Ok(b)) => {
                    let f = imgdiff::compare(a, b, imgdiff::TOLERANCE);
                    let _ = imgdiff::diff_image(a, b, imgdiff::TOLERANCE)
                        .save_png(page_dir.join("diff.png"));
                    row["differing_pct"] = json!((f.differing_pct * 100.0).round() / 100.0);
                    row["ssim"] = json!((f.ssim * 10000.0).round() / 10000.0);
                    row["size_mismatch"] = json!(f.size_mismatch);
                }
                _ => {
                    row["error"] = json!(format!(
                        "rustOmium: {} / Chrome: {}",
                        ours.as_ref().err().map_or("ok", String::as_str),
                        theirs.as_ref().err().map_or("ok", String::as_str)
                    ));
                }
            }
            rows.push(row);
        }
        if let Some(b) = chrome {
            b.close();
        }
        let gallery = out_dir.join("index.html");
        let _ = std::fs::write(&gallery, gallery_html(&rows, &self.environment_cached()));
        let summarize = |filter: &dyn Fn(&Value) -> bool| {
            let sel: Vec<&Value> = rows
                .iter()
                .filter(|r| filter(r) && r["differing_pct"].is_number())
                .collect();
            let d: Vec<f64> = sel
                .iter()
                .filter_map(|r| r["differing_pct"].as_f64())
                .collect();
            let s: Vec<f64> = sel.iter().filter_map(|r| r["ssim"].as_f64()).collect();
            json!({ "pages": sel.len(), "median_differing_pct": stats::median(&d).map(|x| (x * 100.0).round() / 100.0),
                    "mean_ssim": (!s.is_empty()).then(|| (s.iter().sum::<f64>() / s.len() as f64 * 1e4).round() / 1e4) })
        };
        let mut out = json!({
            "method": format!("1280×800 viewport, DPR 1, top of the page, after the load event (Chrome: also document.fonts.ready). Differing pixels: largest channel difference > {} after compositing on white. SSIM: mean over 8×8 luma windows (stride 4). Both browsers use the system fonts of this machine plus the pages' web fonts; rustOmium's default sans-serif/serif may map to different system faces than Chrome's.", imgdiff::TOLERANCE),
            "gallery": gallery.display().to_string(),
            "pages": rows,
            "summary_real_pages": summarize(&|r| r["url"] != "synthetic"),
            "summary_synthetic_css": summarize(&|r| r["id"].as_str().is_some_and(|i| i.starts_with("css-"))),
        });
        out["reftest"] = if self.opts.skip_reftest {
            json!({ "skipped": true })
        } else {
            self.reftests()
        };
        out
    }

    fn reftests(&mut self) -> Value {
        eprintln!("xtask bench: WPT reftests (cargo xtask reftest)");
        let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xtask"));
        let ours = match proc::run(Command::new(&me).arg("reftest"), Duration::from_secs(3600)) {
            Ok(r) => {
                let line = r
                    .stdout
                    .lines()
                    .find(|l| l.starts_with("reftest:") && l.contains("passed"))
                    .unwrap_or_default()
                    .to_owned();
                json!({ "summary": line, "summary_json": std::fs::read_to_string(workspace_root().join("target/conformance/reftest.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) })
            }
            Err(e) => json!({ "error": e }),
        };
        let wpt = workspace_root()
            .join("tests")
            .join("third_party")
            .join("wpt");
        let subset = match &self.chrome {
            None => json!({ "skipped": self.chrome_error }),
            Some(_) if !wpt.join("fonts").join("Ahem.ttf").is_file() => {
                json!({ "skipped": "WPT checkout missing (cargo xtask fetch wpt)" })
            }
            Some(_) => self.chrome_reftests(&wpt),
        };
        json!({ "rustomium_full_run": ours, "same_subset": subset })
    }

    fn chrome_reftests(&mut self, wpt: &Path) -> Value {
        let tests = reftest_sample(wpt, self.opts.reftest_sample);
        let failing = expected_failing_reftests();
        let srv = match server::Server::start(wpt.to_path_buf()) {
            Ok(s) => s,
            Err(e) => return json!({ "error": e }),
        };
        let mut b = match self.launch_chrome(true, "reftest", true, None) {
            Ok(b) => b,
            Err(e) => return json!({ "error": e }),
        };
        let (mut chrome_pass, mut ours_pass, mut both, mut n) = (0, 0, 0, 0);
        let mut chrome_failures = Vec::new();
        for (test, reference, fuzzy) in &tests {
            let shot = |b: &mut Browser, path: &str| {
                chrome_render_shot(b, &format!("{}/{path}", srv.origin()), 800, 600)
            };
            let (Ok(t), Ok(r)) = (shot(&mut b, test), shot(&mut b, reference)) else {
                chrome_failures.push(format!("{test}: screenshot failed"));
                n += 1;
                continue;
            };
            n += 1;
            let pass = t
                .compare(&r, fuzzy.0)
                .is_some_and(|d| d.differing_pixels <= fuzzy.1);
            let ours = !failing.contains(test);
            chrome_pass += usize::from(pass);
            ours_pass += usize::from(ours);
            both += usize::from(pass && ours);
            if !pass {
                chrome_failures.push(test.clone());
            }
        }
        b.close();
        json!({
            "method": "A deterministic sample of single-`match` reftests (no scripts, no mismatch/chains) from directories of the default `cargo xtask reftest` run. Chrome: CDP screenshots of test and reference at 800×600 with Ahem loaded via @font-face, compared with the test's fuzzy tolerance (exact otherwise). rustOmium: pass/fail from tests/expectations/reftest.txt, i.e. the committed result of the same runner (which uses bundled fonts + Ahem, not the full browser pipeline).",
            "tests": n,
            "chrome_passed": chrome_pass,
            "rustomium_passed": ours_pass,
            "both_passed": both,
            "chrome_failures": chrome_failures,
        })
    }

    // ------------------------------------------------------------ js

    fn js(&mut self) -> Value {
        eprintln!("xtask bench: js (suites from their official GitHub repositories)");
        let suites_dir = self.dir.join("suites");
        let fetched = js::fetch_suites(&suites_dir);
        let timeout = Duration::from_secs(self.opts.js_timeout);
        let mut out = json!({
            "method": format!("Each suite is served from the local server. Chrome: headless, new profile, Runtime.evaluate. rustOmium: rustomium-webview (renderer and network on threads of one process, release build, {alloc}) via evaluate_js, in a child process. The same start/poll scripts are used for both. rustOmium's JavaScript engine (oxide-js) runs an interpreter, a Cranelift baseline JIT and an optimizing tier for hot code; large gaps are still expected. `--js-query` (recorded per suite as `query`) appends the same URL query in both browsers, e.g. fewer Speedometer iterations. rustOmium's per-task script time budget (15 s by default for embedders) is raised to 10 min with RUSTOMIUM_SCRIPT_TIMEOUT_MS.", alloc = if OWN_ALLOCATOR { "rustOmium's own allocator" } else { "system allocator" }),
            "timeout_s": self.opts.js_timeout,
        });
        // With --suite, keep the earlier results of the other suites (the
        // suites take long enough to be run one at a time).
        let mut suites = match self.opts.suites.is_empty() {
            true => Map::new(),
            false => self
                .results
                .get("js")
                .and_then(|j| j["suites"].as_object())
                .cloned()
                .unwrap_or_default(),
        };
        for suite in js::SUITES {
            if !self.opts.suites.is_empty() && !self.opts.suites.iter().any(|s| s == suite.id) {
                continue;
            }
            let fetch = fetched
                .iter()
                .find(|(id, _)| id == suite.id)
                .map(|(_, r)| r.clone());
            let mut row = json!({ "name": suite.name, "source": format!("{} (branch {})", suite.repo, suite.branch), "license": suite.license, "unit": suite.unit, "subtest_unit": suite.subtest_unit, "subtests_higher_better": suite.subtests_higher_better, "query": self.opts.js_query.join("&") });
            if let Some(Err(e)) = fetch {
                row["error"] = json!(format!("download failed: {e}"));
                suites.insert(suite.id.into(), row);
                continue;
            }
            let mut url = self.url(&format!("suites/{}/{}", suite.id, suite.path));
            for q in &self.opts.js_query {
                url.push(if url.contains('?') { '&' } else { '?' });
                url.push_str(q);
            }
            eprintln!("xtask bench:   {} in rustOmium", suite.name);
            row["rustomium"] = self.rustomium_js(suite, &url, timeout);
            eprintln!("xtask bench:   {} in Chrome", suite.name);
            row["chrome"] = match self.chrome.is_some() {
                false => json!({ "skipped": self.chrome_error }),
                true => match self.launch_chrome(true, "js", true, None) {
                    Err(e) => js::SuiteResult::failed(e, 0.0).to_json(),
                    Ok(mut b) => {
                        let r = b.attach_first_page().and_then(|s| {
                            b.prepare(&s, 1280, 800)?;
                            b.navigate(&s, &url, Duration::from_secs(120))?;
                            Ok(js::drive(
                                suite,
                                timeout,
                                Duration::from_secs(2),
                                &mut |script, t| b.eval(&s, script, t),
                            ))
                        });
                        b.close();
                        match r {
                            Ok(r) => r.to_json(),
                            Err(e) => js::SuiteResult::failed(e, 0.0).to_json(),
                        }
                    }
                },
            };
            suites.insert(suite.id.into(), row);
            // Keep partial results if a later suite hangs the machine.
            out["suites"] = Value::Object(suites.clone());
            self.save("js", out.clone());
        }
        out["suites"] = Value::Object(suites);
        out
    }

    // ------------------------------------------------------------ jsspeed

    /// Suites that complete on an interpreter, test by test, in oxjs,
    /// rustOmium (web view) and Chrome (see [`jsbench`]).
    fn jsspeed(&mut self) -> Value {
        eprintln!("xtask bench: jsspeed");
        let suites_dir = self.dir.join("suites");
        let mut errors = Vec::new();
        let sunspider = jsbench::fetch_sunspider(&suites_dir)
            .map_err(|e| errors.push(format!("SunSpider: {e}")))
            .ok();
        let jetstream = jsbench::fetch_jetstream(&suites_dir)
            .map_err(|e| errors.push(format!("JetStream: {e}")))
            .ok();
        let sources: Vec<Value> = jsbench::SOURCES
            .iter()
            .map(|src| {
                let available = match src.id {
                    "sunspider" => sunspider.is_some(),
                    "jetstream" => jetstream.is_some(),
                    _ => true,
                };
                json!({ "id": src.id, "name": src.name, "url": src.url, "commit": src.commit, "license": src.license, "available": available })
            })
            .collect();
        let served = jetstream.as_ref().map(|d| format!("suites/{d}"));
        let jet_dir = jetstream.as_ref().map(|d| suites_dir.join(d));
        let mut tests = jsbench::tests(
            sunspider.as_deref(),
            jet_dir.as_deref().zip(served.as_deref()),
            self.opts.quick,
        );
        if !self.opts.js_filter.is_empty() {
            tests.retain(|t| {
                self.opts
                    .js_filter
                    .iter()
                    .any(|f| t.id().contains(f.as_str()))
            });
        }
        let pages = match jsbench::write_pages(&self.dir, &tests) {
            Ok(p) => p,
            Err(e) => return json!({ "error": e }),
        };
        let quick = self.opts.quick;
        let (slow, fast) = (
            jsbench::Iters::interpreter(quick),
            jsbench::Iters::jit(quick),
        );
        let timeout = Duration::from_secs(if quick { 60 } else { 150 });
        let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xtask"));
        let scripts = self.dir.join("jsbench").join("oxjs");
        let _ = std::fs::create_dir_all(&scripts);
        let mut chrome: Option<Browser> = None;
        let mut rows = Vec::new();
        for (t, page) in tests.iter().zip(&pages) {
            eprintln!("xtask bench:   {}", t.id());
            // oxjs: the engine alone.
            let oxjs = match &self.oxjs {
                None => json!({ "ok": false, "error": "oxjs not built" }),
                Some(bin) => {
                    let script = scripts.join(format!("{}-{}.js", t.suite, t.name));
                    match jsbench::shell_script(&self.dir, t, slow)
                        .and_then(|s| std::fs::write(&script, s).map_err(|e| e.to_string()))
                    {
                        Ok(()) => jsbench::run_oxjs(bin, &script, timeout),
                        Err(e) => json!({ "ok": false, "error": e }),
                    }
                }
            };
            // rustOmium: the browser engine (web view).
            let url = format!("{}?{}", self.url(page), slow.query());
            let ours = jsbench::run_webview(&me, &url, timeout);
            // Chrome.
            let theirs = if self.chrome.is_none() {
                json!({ "ok": false, "skipped": self.chrome_error })
            } else {
                if chrome.is_none() {
                    chrome = self.launch_chrome(true, "jsspeed", true, None).ok();
                }
                match chrome.as_mut() {
                    None => json!({ "ok": false, "error": "Chrome failed to start" }),
                    Some(b) => {
                        let url = format!("{}?{}", self.url(page), fast.query());
                        match jsbench::run_chrome(b, &url, Duration::from_secs(120)) {
                            Ok(v) => v,
                            Err(e) => {
                                // A fresh browser for the next test.
                                if let Some(b) = chrome.take() {
                                    b.close();
                                }
                                json!({ "ok": false, "error": e })
                            }
                        }
                    }
                }
            };
            let short = |v: &Value| {
                if v["ok"] == true {
                    format!("{} ms", f(&v["median_ms"]))
                } else {
                    format!(
                        "failed ({})",
                        v["error"]
                            .as_str()
                            .unwrap_or("?")
                            .chars()
                            .take(80)
                            .collect::<String>()
                    )
                }
            };
            eprintln!(
                "xtask bench:     oxjs {}, rustOmium {}, Chrome {}",
                short(&oxjs),
                short(&ours),
                short(&theirs)
            );
            rows.push(json!({
                "suite": t.suite, "name": t.name, "group": t.group, "heavy": t.heavy,
                "oxjs": oxjs, "rustomium": ours, "chrome": theirs,
            }));
        }
        if let Some(b) = chrome {
            b.close();
        }
        let _ = std::fs::remove_dir_all(self.dir.join("profiles").join("jsspeed"));
        let summary = jsbench::suite_summary(&rows);
        let oxjs_version = self
            .oxjs
            .as_ref()
            .and_then(|b| Command::new(b).arg("--version").output().ok())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        json!({
            "method": format!("Every test runs through the same harness (xtask/src/bench/jsharness.js): timed iterations of one run() function; the median time per iteration is reported (lower is better). oxjs: target/release/oxjs, one process per test, the test's files concatenated into one script. rustOmium: rustomium-webview (release build) in a child process, loading the test page from the loopback server, one iteration per task. Both use the interpreter policy {slow:?}. Chrome: headless, the same page over CDP, policy {fast:?}. Per-test timeout {} s. Suites at pinned commits under target/bench/suites. Geometric means are over completed tests; ratios are geometric means of per-test time ratios over the tests both engines completed.", timeout.as_secs()),
            "quick": quick,
            "sources": sources,
            "errors": errors,
            "oxjs_version": oxjs_version,
            "tests": rows,
            "summary": summary,
        })
    }

    fn rustomium_js(&self, suite: &js::Suite, url: &str, timeout: Duration) -> Value {
        let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xtask"));
        let mut cmd = Command::new(me);
        cmd.args([
            "bench",
            "__js",
            suite.id,
            url,
            &timeout.as_secs().to_string(),
        ]);
        // rustOmium stops script tasks that run longer than 5 s (a browser
        // policy; Chrome has none): lift it so long benchmark tasks can finish.
        cmd.env("RUSTOMIUM_SCRIPT_TIMEOUT_MS", "600000");
        if self.opts.verify_style {
            cmd.env("RUSTOMIUM_VERIFY_STYLE", "1");
        }
        let run = proc::run(&mut cmd, timeout + Duration::from_secs(300));
        // `RUSTOMIUM_BENCH_JS_STDERR=<file>`: the child's standard error
        // (e.g. with `RUSTOMIUM_NET_LOG=1`) is appended there.
        if let (Ok(r), Some(path)) = (&run, std::env::var_os("RUSTOMIUM_BENCH_JS_STDERR"))
            && !path.is_empty()
        {
            use std::io::Write as _;
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(r.stderr.as_bytes()));
        }
        match run {
            Err(e) => js::SuiteResult::failed(e, 0.0).to_json(),
            Ok(r) => match r
                .stdout
                .lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Value>(l).ok())
            {
                Some(mut v) => {
                    if self.opts.verify_style {
                        v["verify_style"] = verify_style_lines(&r.stderr);
                    }
                    v
                }
                None => {
                    let mut v = js::SuiteResult::failed(
                        if r.timed_out {
                            "the engine process hung (killed)".to_owned()
                        } else {
                            format!("the engine process exited ({:?}) without a result", r.code)
                        },
                        ms(r.wall) / 1e3,
                    )
                    .to_json();
                    v["stderr_tail"] = json!(tail(&r.stderr, 15));
                    v
                }
            },
        }
    }
}

/// The `rustomium-verify:` lines of a `--verify-style` child's stderr,
/// printed and returned (with the last totals line) for the results.
fn verify_style_lines(stderr: &str) -> Value {
    let lines: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.split_once("rustomium-verify: ").map(|(_, r)| r))
        .collect();
    let totals = lines
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("totals: "))
        .unwrap_or("no totals line (the child did not shut down cleanly)");
    let reports: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.starts_with("totals: "))
        .collect();
    for l in reports.iter().take(50) {
        eprintln!("xtask bench:     verify-style: {l}");
    }
    eprintln!("xtask bench:     verify-style totals: {totals}");
    json!({ "totals": totals, "reports": reports })
}

/// Runs bench sections for `cargo xtask testbench` (in this process, which
/// must be a release build with up-to-date binaries) and returns the
/// updated results.json content.
pub(crate) fn run_sections(args: &[String], sections: &[&str]) -> Result<Value, String> {
    let mut a = vec!["testbench".to_owned()];
    a.extend_from_slice(args);
    let opts = parse_opts(&a)?;
    let mut b = Bench::new(opts)?;
    let env = b.environment();
    b.results.insert("environment".into(), env);
    for s in sections {
        let v = match *s {
            "pageload" => b.pageload(),
            "render" => b.render(),
            "jsspeed" => b.jsspeed(),
            other => return Err(format!("unknown section {other}")),
        };
        b.save(s, v);
    }
    Ok(Value::Object(b.results.clone()))
}

/// Machine information (CPU, cores, RAM, OS, GPU) for reports.
pub(crate) fn machine_info() -> Value {
    system_info()
}

/// Current total CPU load in percent (Windows only).
pub(crate) fn cpu_load() -> Option<f64> {
    cpu_load_percent()
}

/// Today's date (UTC), `YYYY-MM-DD`.
pub(crate) fn date_today() -> String {
    today()
}

/// DLLs the package ships next to `rustomium.exe` (see
/// `packaging/windows`): copied from the directory of `exe` to `to` when
/// present there (a build that did not fetch them runs without).
pub(crate) fn copy_shipped_dlls(exe: &Path, to: &Path) -> std::io::Result<()> {
    const SHIPPED: &[&str] = &["dxcompiler.dll"];
    let Some(from) = exe.parent() else {
        return Ok(());
    };
    for dll in SHIPPED {
        let src = from.join(dll);
        let dst = to.join(dll);
        if !src.is_file() {
            continue;
        }
        // (Unchanged DLLs are left alone: a running copy is locked.)
        let same = |a: &Path, b: &Path| {
            let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
                return false;
            };
            a.len() == b.len() && a.modified().ok() <= b.modified().ok()
        };
        if !same(&src, &dst) {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// The release build of `name` (with the platform's executable suffix).
pub(crate) fn release_exe(name: &str) -> PathBuf {
    target_dir().join("release").join(exe(name))
}

/// The target directory: `CARGO_TARGET_DIR` (relative to the workspace) if
/// set, else `target`.
fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map_or_else(
            || workspace_root().join("target"),
            |t| workspace_root().join(t),
        )
}

/// A rustOmium started by a harness (benches, browse, sitecompat,
/// testbench) keeps its per-user files (default profile, logs, the GPU crash
/// guard's `gpu-status.txt`) in `target/harness-data` instead of
/// `%LOCALAPPDATA%\rustOmium`: a driver crash in a harness must not move the
/// user's browser to D3D12 or the CPU. An inherited `RUSTOMIUM_DATA_DIR`
/// wins.
pub(crate) fn browser_command(exe: impl AsRef<std::ffi::OsStr>) -> Command {
    const ENV: &str = "RUSTOMIUM_DATA_DIR";
    let mut cmd = Command::new(exe);
    if std::env::var_os(ENV).is_none_or(|v| v.is_empty()) {
        cmd.env(ENV, target_dir().join("harness-data"));
    }
    cmd
}

/// Builds the release binaries (rustomium, oxjs; also xtask when running a
/// debug build) and, from a debug build, re-runs the release xtask as
/// `xtask <command> <args> --no-build`. `None`: continue in this process.
pub(crate) fn build_release(command: &str, args: &[String]) -> Option<ExitCode> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let debug = cfg!(debug_assertions);
    let mut cmd = Command::new(&cargo);
    cmd.args(["build", "--release", "-p", "rustomium", "-p", "oxjs"]);
    if debug {
        // The release xtask hosts the bench web view: build it with the
        // allocator the browser ships (rustomium and oxjs enable it by
        // default), not the system heap.
        cmd.args(["-p", "xtask", "--features", "xtask/custom-alloc"]);
    }
    eprintln!("xtask {command}: building release binaries");
    if !cmd.status().is_ok_and(|s| s.success()) {
        eprintln!("xtask {command}: release build failed");
        return Some(ExitCode::FAILURE);
    }
    if !debug {
        return None;
    }
    let status = Command::new(release_exe("xtask"))
        .arg(command)
        .args(args)
        .arg("--no-build")
        .status();
    Some(match status {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}

/// Seconds between the last page load and the memory snapshot: renderers
/// trim memory 10 s after their load completes.
const MEMORY_SETTLE_S: u64 = 12;

/// The breakdowns renderers printed (`rustomium-mem-stats {json}` lines of
/// `RUSTOMIUM_MEM_STATS`): per page, the last one before the final garbage
/// collection (printed at shutdown, after the hold; else at load).
fn parse_mem_stats(stderr: &str) -> Vec<Value> {
    let mut by_url: Vec<(String, Value)> = Vec::new();
    for line in stderr.lines() {
        let Some(j) = line.strip_prefix("rustomium-mem-stats ") else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(j) else {
            continue;
        };
        if v["reason"] == "shutdown-after-gc" {
            continue;
        }
        let url = v["url"].as_str().unwrap_or_default().to_owned();
        match by_url.iter_mut().find(|(u, _)| *u == url) {
            Some(e) => e.1 = v,
            None => by_url.push((url, v)),
        }
    }
    by_url.into_iter().map(|(_, v)| v).collect()
}

fn mem_json(snap: Result<proc::MemSnapshot, String>, extra: Option<Value>) -> Value {
    match snap {
        Ok(s) => {
            let mb = |b: u64| round(b as f64 / (1024.0 * 1024.0));
            let mut v = json!({ "processes": s.processes, "working_set_mb": mb(s.working_set), "peak_working_set_mb": mb(s.peak_working_set), "private_mb": mb(s.private) });
            if let Some(Value::Object(e)) = extra {
                for (k, x) in e {
                    v[k] = x;
                }
            }
            v
        }
        Err(e) => json!({ "error": e }),
    }
}

/// `{"cold": {...}, "warm": {...}}` from rows of samples (first row = cold).
fn cold_warm(
    samples: &[impl AsRef<[f64]>],
    names: &[&str],
    method: &str,
    errors: &[String],
) -> Value {
    let mut cold = Map::new();
    let mut warm = Map::new();
    for (i, name) in names.iter().enumerate() {
        let col: Vec<f64> = samples
            .iter()
            .map(|s| s.as_ref().get(i).copied().unwrap_or(f64::NAN))
            .collect();
        cold.insert(
            (*name).into(),
            col.first()
                .copied()
                .filter(|x| x.is_finite())
                .map(round)
                .into(),
        );
        warm.insert(
            (*name).into(),
            summary_json(col.get(1..).unwrap_or_default()),
        );
    }
    json!({ "method": method, "cold": cold, "warm": warm, "errors": errors })
}

/// One Chrome page load: (first contentful paint, load event start,
/// navigate → screenshot, screenshot), all in ms.
fn chrome_pageload(b: &mut Browser, url: &str) -> Result<(f64, f64, f64, RgbaImage), String> {
    let page = b.new_page(true, 1280, 800)?;
    let r = (|| {
        let start = Instant::now();
        b.navigate(&page.session, url, Duration::from_secs(30))?;
        let img = b.screenshot(&page.session)?;
        let total = ms(start.elapsed());
        // Paint timing entries are queued asynchronously: wait for them
        // (the screenshot has already forced a frame).
        let perf = b.eval(
            &page.session,
            "new Promise(resolve => { const done = () => { const n = performance.getEntriesByType('navigation')[0];              const p = performance.getEntriesByName('first-contentful-paint')[0];              resolve({ fcp: p ? p.startTime : null, load: n ? n.loadEventStart : null }); };              if (performance.getEntriesByName('first-contentful-paint').length) return done();              new PerformanceObserver(() => { if (performance.getEntriesByName('first-contentful-paint').length) done(); })                .observe({ type: 'paint', buffered: true }); setTimeout(done, 3000); })",
            Duration::from_secs(10),
        )?;
        Ok((
            perf["fcp"].as_f64().unwrap_or(f64::NAN),
            perf["load"].as_f64().unwrap_or(f64::NAN),
            total,
            img,
        ))
    })();
    b.close_page(page);
    r
}

/// Navigates a fresh tab, waits for web fonts (and loads Ahem for WPT), and
/// screenshots the viewport.
fn chrome_render_shot(b: &mut Browser, url: &str, w: u32, h: u32) -> Result<RgbaImage, String> {
    let page = b.new_page(true, w, h)?;
    let r = (|| {
        b.navigate(&page.session, url, Duration::from_secs(30))?;
        b.eval(
            &page.session,
            "(async () => { try { if (location.pathname.match(/^\\/(css|svg)\\//)) { \
               const s = document.createElementNS('http://www.w3.org/1999/xhtml', 'style'); \
               s.textContent = '@font-face { font-family: Ahem; src: url(/fonts/Ahem.ttf); }'; \
               (document.head || document.documentElement).appendChild(s); \
               await document.fonts.load('16px Ahem'); } \
               if (document.fonts) await document.fonts.ready; } catch (e) {} \
               await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))); return 1; })()",
            Duration::from_secs(15),
        )?;
        b.screenshot(&page.session)
    })();
    b.close_page(page);
    r
}

/// Directories sampled for the Chrome reftest subset (all in the default
/// `cargo xtask reftest` run).
const REFTEST_DIRS: &[&str] = &[
    "css/CSS2/normal-flow",
    "css/CSS2/floats",
    "css/CSS2/box-display",
    "css/CSS2/positioning",
    "css/CSS2/borders",
    "css/CSS2/backgrounds",
    "css/CSS2/tables",
    "css/css-flexbox",
    "css/css-grid",
    "css/css-backgrounds",
    "css/css-transforms",
];

/// A deterministic sample of simple reftests: (test, reference, (max
/// per-channel difference, max differing pixels)).
fn reftest_sample(wpt: &Path, n: usize) -> Vec<(String, String, (u8, u64))> {
    let mut all = Vec::new();
    for dir in REFTEST_DIRS {
        walk(&wpt.join(dir), &mut |p| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default();
            if !matches!(ext, "html" | "htm" | "xht" | "xhtml") {
                return;
            }
            let Ok(rel) = p.strip_prefix(wpt) else { return };
            let id = rel.to_string_lossy().replace('\\', "/");
            if id.contains("-print") || id.contains("/grid-lanes/") {
                return;
            }
            let Ok(text) = std::fs::read_to_string(p) else {
                return;
            };
            let lower = text.to_ascii_lowercase();
            if lower.contains("<script")
                || lower.contains("mismatch")
                || lower.contains("reftest-wait")
            {
                return;
            }
            let refs: Vec<&str> = link_hrefs(&text, "match");
            if refs.len() != 1 {
                return;
            }
            let base = rel
                .parent()
                .map(|d| d.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let reference = normalize_path(&base, refs[0]);
            all.push((id, reference, parse_fuzzy(&text)));
        });
    }
    all.sort();
    let step = (all.len() / n.max(1)).max(1);
    all.into_iter().step_by(step).take(n).collect()
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if p.is_dir() {
            if !matches!(
                name,
                "support"
                    | "reference"
                    | "references"
                    | "resources"
                    | "tools"
                    | "print"
                    | "crashtests"
            ) {
                walk(&p, f);
            }
        } else {
            f(&p);
        }
    }
}

/// `href`s of `<link rel=REL>` elements (attribute order agnostic).
fn link_hrefs<'a>(html: &'a str, rel: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("<link") {
        let start = from + i;
        let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
        let tag = &lower[start..end];
        let rel_ok = attr_value(tag, "rel").is_some_and(|v| v.0 == rel);
        if rel_ok && let Some((_, (s, e))) = attr_value(tag, "href") {
            out.push(&html[start + s..start + e]);
        }
        from = end;
    }
    out
}

/// The value of attribute `name` in a lowercase tag, with its byte range.
fn attr_value<'a>(tag: &'a str, name: &str) -> Option<(&'a str, (usize, usize))> {
    let mut from = 0;
    while let Some(i) = tag[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        let before_ok = tag[..at].ends_with(|c: char| c.is_ascii_whitespace());
        let rest = tag[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let rest_start = tag.len() - rest.len() + 1;
        let v = tag[rest_start..].trim_start();
        let vs = tag.len() - v.len();
        let (s, e) = match v.chars().next() {
            Some(q @ ('"' | '\'')) => {
                let close = v[1..].find(q).map_or(v.len(), |c| c + 1);
                (vs + 1, vs + close)
            }
            _ => (
                vs,
                vs + v
                    .find(|c: char| c.is_ascii_whitespace() || c == '/')
                    .unwrap_or(v.len()),
            ),
        };
        return Some((&tag[s..e], (s, e)));
    }
    None
}

fn normalize_path(base: &str, href: &str) -> String {
    let href = href.split(['?', '#']).next().unwrap_or(href);
    let mut parts: Vec<&str> = if href.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in href.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// `<meta name=fuzzy content="maxDifference=A-B;totalPixels=C-D">` → upper bounds.
fn parse_fuzzy(html: &str) -> (u8, u64) {
    let lower = html.to_ascii_lowercase();
    let Some(i) = lower
        .find("name=\"fuzzy\"")
        .or_else(|| lower.find("name=fuzzy"))
    else {
        return (0, 0);
    };
    let start = lower[..i].rfind('<').unwrap_or(0);
    let end = lower[i..].find('>').map_or(lower.len(), |e| i + e);
    let Some((content, _)) = attr_value(&lower[start..end], "content") else {
        return (0, 0);
    };
    let content = content.rsplit(':').next().unwrap_or(content);
    let mut out = (0u8, 0u64);
    for (k, part) in content.split(';').enumerate() {
        let (key, val) = part
            .split_once('=')
            .map_or(("", part), |(a, b)| (a.trim(), b.trim()));
        let hi = val
            .rsplit('-')
            .next()
            .unwrap_or(val)
            .trim()
            .parse::<u64>()
            .unwrap_or(0);
        match (key, k) {
            ("maxdifference", _) | ("", 0) => out.0 = hi.min(255) as u8,
            ("totalpixels", _) | ("", 1) => out.1 = hi,
            _ => {}
        }
    }
    out
}

/// Reftests listed as expected failures (tests/expectations/reftest.txt in
/// `failing` mode; empty set if the file lists passes instead).
fn expected_failing_reftests() -> std::collections::HashSet<String> {
    let text = std::fs::read_to_string(workspace_root().join("tests/expectations/reftest.txt"))
        .unwrap_or_default();
    if !text.contains("# mode: failing") {
        return Default::default();
    }
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn today() -> String {
    // Days since the epoch → civil date (Howard Hinnant's algorithm).
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400) as i64;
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

/// Current total CPU utilization (Windows), to flag runs disturbed by other work.
fn cpu_load_percent() -> Option<f64> {
    if !cfg!(windows) {
        return None;
    }
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-CimInstance Win32_Processor | Measure-Object LoadPercentage -Average).Average",
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// CPU, RAM, OS and GPU of this machine.
fn system_info() -> Value {
    let mut v = json!({ "os": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH) });
    if cfg!(windows) {
        let script = "$c=Get-CimInstance Win32_Processor|Select-Object -First 1;$o=Get-CimInstance Win32_OperatingSystem;\
                      $m=Get-CimInstance Win32_ComputerSystem;\"cpu=$($c.Name.Trim())\";\"cores=$($c.NumberOfCores)\";\
                      \"threads=$($c.NumberOfLogicalProcessors)\";\"ram=$($m.TotalPhysicalMemory)\";\
                      \"os=$($o.Caption) $($o.Version)\";foreach($g in Get-CimInstance Win32_VideoController){\"gpu=$($g.Name)\"}";
        if let Ok(out) = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::null())
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut gpus = Vec::new();
            for line in text.lines() {
                let Some((k, val)) = line.split_once('=') else {
                    continue;
                };
                let val = val.trim();
                match k {
                    "cpu" => v["cpu"] = json!(val),
                    "cores" => v["cores"] = json!(val.parse::<u64>().ok()),
                    "threads" => v["threads"] = json!(val.parse::<u64>().ok()),
                    "ram" => {
                        v["ram_gb"] =
                            json!(val.parse::<f64>().ok().map(|b| round(b / 1024f64.powi(3))))
                    }
                    "os" => v["os"] = json!(val),
                    "gpu" => gpus.push(val.to_owned()),
                    _ => {}
                }
            }
            v["gpu"] = json!(gpus);
        }
    } else if let Ok(cpu) = std::fs::read_to_string("/proc/cpuinfo") {
        v["cpu"] = json!(
            cpu.lines()
                .find_map(|l| l.strip_prefix("model name"))
                .map(|s| s.trim_start_matches([' ', '\t', ':']).to_owned())
        );
        v["threads"] = json!(std::thread::available_parallelism().map_or(0, |n| n.get()));
    }
    v
}

// ------------------------------------------------------------------ report

fn f(v: &Value) -> String {
    if let Some(n) = v.as_u64() {
        return n.to_string();
    }
    match v.as_f64() {
        Some(x) if x >= 100.0 => format!("{x:.0}"),
        Some(x) => format!("{x:.1}"),
        None => "—".into(),
    }
}

fn ratio(a: &Value, b: &Value) -> String {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) if b > 0.0 => format!("{:.2}×", a / b),
        _ => "—".into(),
    }
}

/// `target/bench/report.md` from results.json.
fn report_markdown(r: &Value) -> String {
    let mut s = String::from("# rustOmium vs Chrome benchmark report\n\n");
    let env = &r["environment"];
    let _ = writeln!(
        s,
        "- Date: {}\n- Machine: {} ({} cores / {} threads), {} GB RAM, GPU: {}\n- OS: {}\n- rustOmium: {} @ {} ({}; {})\n- Chrome: {} {}\n- Runs per measurement: {}\n- Reproduce: `cargo xtask bench all`\n",
        env["date"].as_str().unwrap_or("?"),
        env["cpu"].as_str().unwrap_or("?"),
        f(&env["cores"]),
        f(&env["threads"]),
        f(&env["ram_gb"]),
        env["gpu"]
            .as_array()
            .map(|g| g
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default(),
        env["os"].as_str().unwrap_or("?"),
        env["rustomium"]["version"].as_str().unwrap_or("?"),
        env["rustomium"]["git_revision"].as_str().unwrap_or("?"),
        env["rustomium"]["build"].as_str().unwrap_or("?"),
        env["rustomium"]["rustc"].as_str().unwrap_or("?"),
        env["chrome"]["name"].as_str().unwrap_or("not found"),
        env["chrome"]["version"].as_str().unwrap_or(""),
        f(&env["runs"]),
    );
    if let Some(st) = r.get("startup") {
        s.push_str("## Startup (ms, lower is better)\n\n| Measure | cold | warm median | warm p90 |\n|---|---|---|---|\n");
        for (key, label) in [
            ("rustomium_headless", "rustOmium headless"),
            ("rustomium_windowed", "rustOmium windowed"),
            ("chrome_headless", "Chrome headless"),
            ("chrome_windowed", "Chrome windowed"),
            ("chrome_cli_screenshot", "Chrome `--screenshot`"),
        ] {
            let Some(sec) = st.get(key) else { continue };
            for (metric, val) in sec["cold"].as_object().into_iter().flatten() {
                let _ = writeln!(
                    s,
                    "| {label}: {metric} | {} | {} | {} |",
                    f(val),
                    f(&sec["warm"][metric]["median"]),
                    f(&sec["warm"][metric]["p90"])
                );
            }
            for e in sec["errors"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    s,
                    "| {label}: error | {} | | |",
                    e.as_str().unwrap_or_default().replace('|', "/")
                );
            }
        }
        s.push('\n');
    }
    if let Some(pl) = r.get("pageload") {
        s.push_str("## Page load (median ms over runs; p90 in parentheses)\n\n| Page | rustOmium first paint | Chrome FCP | rustOmium load | Chrome load | rustOmium screenshot | Chrome screenshot |\n|---|---|---|---|---|---|---|\n");
        for p in pl["pages"].as_array().into_iter().flatten() {
            let c = |who: &str, m: &str| {
                let v = &p[who][m];
                if v.is_null() {
                    "—".to_owned()
                } else {
                    format!("{} ({})", f(&v["median"]), f(&v["p90"]))
                }
            };
            let mut note = String::new();
            if p["rustomium"]["incomplete_runs"].as_u64().unwrap_or(0) > 0 {
                let _ = write!(
                    note,
                    " ⚠ rustOmium load timed out in {} runs",
                    p["rustomium"]["incomplete_runs"]
                );
            }
            let _ = writeln!(
                s,
                "| {}{note} | {} | {} | {} | {} | {} | {} |",
                p["name"].as_str().unwrap_or_default(),
                c("rustomium", "first_paint_ms"),
                c("chrome", "first_paint_ms"),
                c("rustomium", "load_ms"),
                c("chrome", "load_ms"),
                c("rustomium", "screenshot_ms"),
                c("chrome", "screenshot_ms"),
            );
        }
        let a = &pl["aggregate_real_pages"];
        let _ = writeln!(
            s,
            "\nReal pages, median of per-page median load: rustOmium {} ms, Chrome {} ms (ratio {}).\n\n{}\n",
            f(&a["rustomium"]["load_ms"]["median_of_medians"]),
            f(&a["chrome"]["load_ms"]["median_of_medians"]),
            ratio(
                &a["rustomium"]["load_ms"]["median_of_medians"],
                &a["chrome"]["load_ms"]["median_of_medians"]
            ),
            pl["method"].as_str().unwrap_or_default()
        );
        for rec in pl["recording"].as_array().into_iter().flatten() {
            let _ = writeln!(
                s,
                "- corpus `{}`: {}",
                rec["id"].as_str().unwrap_or_default(),
                rec["message"].as_str().unwrap_or_default()
            );
        }
        s.push('\n');
    }
    if let Some(js) = r.get("js") {
        s.push_str("## JavaScript suites (higher is better)\n\n| Suite | rustOmium | Chrome | Chrome ÷ rustOmium | Notes |\n|---|---|---|---|---|\n");
        for (_, v) in js["suites"].as_object().into_iter().flatten() {
            let cell = |x: &Value| match x["score"].as_f64() {
                Some(sc) if x["completed"] == true => format!("{sc:.2}"),
                _ if x.get("skipped").is_some() => "skipped".into(),
                _ => "did not complete".into(),
            };
            let note = |x: &Value| {
                let mut n = x["message"].as_str().unwrap_or_default().to_owned();
                if let Some(p) = x["last_progress"].as_str().filter(|p| !p.is_empty()) {
                    let _ = write!(n, " (progress {p})");
                }
                n.replace('|', "/").replace('\n', " ")
            };
            let score = |x: &Value| x["score"].as_f64().filter(|_| x["completed"] == true);
            let ratio = match (score(&v["rustomium"]), score(&v["chrome"])) {
                (Some(a), Some(b)) if a > 0.0 => format!("{:.1}×", b / a),
                _ => "—".into(),
            };
            let _ = writeln!(
                s,
                "| {} | {} | {} | {ratio} | rustOmium: {} — Chrome: {} |",
                v["name"].as_str().unwrap_or_default(),
                cell(&v["rustomium"]),
                cell(&v["chrome"]),
                note(&v["rustomium"]),
                note(&v["chrome"])
            );
        }
        let _ = writeln!(s, "\n{}\n", js["method"].as_str().unwrap_or_default());
        for (_, v) in js["suites"].as_object().into_iter().flatten() {
            js_subtests(&mut s, v);
        }
    }
    if let Some(m) = r.get("memory") {
        s.push_str("## Memory (MB, process tree)\n\n| Case | rustOmium working set | rustOmium sum of peaks | Chrome working set | Chrome sum of peaks |\n|---|---|---|---|---|\n");
        for (case, a, b) in [
            ("Empty", "rustomium_empty", "chrome_empty"),
            ("10 pages", "rustomium_pages", "chrome_pages"),
        ] {
            let _ = writeln!(
                s,
                "| {case} | {} ({} processes) | {} | {} ({} processes) | {} |",
                f(&m[a]["working_set_mb"]),
                f(&m[a]["processes"]),
                f(&m[a]["peak_working_set_mb"]),
                f(&m[b]["working_set_mb"]),
                f(&m[b]["processes"]),
                f(&m[b]["peak_working_set_mb"]),
            );
        }
        let _ = writeln!(
            s,
            "\nrustOmium private memory: empty {} MB, pages {} MB.\n",
            f(&m["rustomium_empty"]["private_mb"]),
            f(&m["rustomium_pages"]["private_mb"])
        );
        let renderers = m["rustomium_pages"]["renderers"].as_array();
        if renderers.is_some_and(|r| !r.is_empty()) {
            s.push_str("### Renderer breakdown (estimates, MB)\n\n| Page | JS total | cell table | objects | code | syntax trees | shapes | strings | DOM nodes | images |\n|---|---|---|---|---|---|---|---|---|---|\n");
            let mb = |v: &Value| {
                v.as_f64()
                    .map_or("-".to_owned(), |b| format!("{:.1}", b / 1048576.0))
            };
            for r in renderers.into_iter().flatten() {
                let js = &r["js"];
                let objects: f64 = js["kinds"].as_object().map_or(0.0, |k| {
                    k.values().filter_map(|v| v["bytes"].as_f64()).sum()
                });
                let _ = writeln!(
                    s,
                    "| {} | {} | {} | {:.1} | {} | {} | {} | {} | {} | {} |",
                    r["url"].as_str().unwrap_or_default(),
                    mb(&js["total"]),
                    mb(&js["table_bytes"]),
                    objects / 1048576.0,
                    mb(&js["code"]["bytes"]),
                    mb(&js["syntax_trees"]["bytes"]),
                    mb(&js["shapes"]["bytes"]),
                    mb(&js["strings"]["bytes"]),
                    f(&r["dom_nodes"]),
                    mb(&r["images"]["bytes"]),
                );
            }
        }
        let _ = writeln!(s, "\n{}\n", m["method"].as_str().unwrap_or_default());
    }
    if let Some(rd) = r.get("render") {
        s.push_str("## Rendering fidelity vs Chrome\n\n| Page | differing pixels | SSIM (luma) |\n|---|---|---|\n");
        for p in rd["pages"].as_array().into_iter().flatten() {
            match p.get("error") {
                Some(e) => {
                    let _ = writeln!(
                        s,
                        "| {} | error: {} | |",
                        p["name"].as_str().unwrap_or_default(),
                        e.as_str().unwrap_or_default().replace('|', "/")
                    );
                }
                None => {
                    let _ = writeln!(
                        s,
                        "| {} | {:.2}% | {:.3} |",
                        p["name"].as_str().unwrap_or_default(),
                        p["differing_pct"].as_f64().unwrap_or(f64::NAN),
                        p["ssim"].as_f64().unwrap_or(f64::NAN)
                    );
                }
            }
        }
        let _ = writeln!(
            s,
            "\nReal pages: median {}% differing, mean SSIM {}. Synthetic CSS pages: median {}% differing, mean SSIM {}. Gallery: `{}`.\n\n{}\n",
            f(&rd["summary_real_pages"]["median_differing_pct"]),
            rd["summary_real_pages"]["mean_ssim"],
            f(&rd["summary_synthetic_css"]["median_differing_pct"]),
            rd["summary_synthetic_css"]["mean_ssim"],
            rd["gallery"].as_str().unwrap_or_default(),
            rd["method"].as_str().unwrap_or_default()
        );
        let rt = &rd["reftest"];
        if let Some(line) = rt["rustomium_full_run"]["summary"].as_str() {
            let _ = writeln!(s, "WPT reftests, rustOmium full default run: `{line}`\n");
        }
        let sub = &rt["same_subset"];
        if sub["tests"].is_number() {
            let _ = writeln!(
                s,
                "Same subset ({} tests): Chrome {} passed, rustOmium {} passed, both {}.\n\n{}\n",
                sub["tests"],
                sub["chrome_passed"],
                sub["rustomium_passed"],
                sub["both_passed"],
                sub["method"].as_str().unwrap_or_default()
            );
        }
    }
    s
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The side-by-side gallery page.
fn gallery_html(rows: &[Value], env: &Value) -> String {
    let mut s = String::from(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <title>Rendering gallery</title><style>\
         :root{--bg:#fff;--fg:#111;--muted:#666;--line:#ddd}\
         @media (prefers-color-scheme:dark){:root{--bg:#16181c;--fg:#eee;--muted:#999;--line:#333}}\
         body{background:var(--bg);color:var(--fg);font:15px/1.4 system-ui,sans-serif;margin:16px}\
         section{border-top:1px solid var(--line);padding:12px 0}h2{font-size:17px;margin:0 0 4px}\
         .meta{color:var(--muted);font-size:13px;margin-bottom:8px}.row{display:grid;grid-template-columns:repeat(3,1fr);gap:8px}\
         figure{margin:0}figcaption{font-size:12px;color:var(--muted)}img{width:100%;border:1px solid var(--line);display:block}\
         @media (max-width:700px){.row{grid-template-columns:1fr}}</style></head><body>\
         <h1>rustOmium vs Chrome: rendering gallery</h1>",
    );
    let _ = write!(
        s,
        "<p class=meta>{} — {} {} — 1280×800, DPR 1. Red in the diff: pixels whose largest channel difference exceeds {}.</p>",
        html_escape(env["date"].as_str().unwrap_or_default()),
        html_escape(env["chrome"]["name"].as_str().unwrap_or("Chrome")),
        html_escape(env["chrome"]["version"].as_str().unwrap_or_default()),
        imgdiff::TOLERANCE
    );
    for r in rows {
        let id = r["id"].as_str().unwrap_or_default();
        let metric = match r.get("error") {
            Some(e) => format!("error: {}", html_escape(e.as_str().unwrap_or_default())),
            None => format!(
                "{:.2}% pixels differ · SSIM {:.3}",
                r["differing_pct"].as_f64().unwrap_or(f64::NAN),
                r["ssim"].as_f64().unwrap_or(f64::NAN)
            ),
        };
        let _ = write!(
            s,
            "<section id='{id}'><h2>{}</h2><div class=meta>{metric} · <code>{}</code></div><div class=row>\
             <figure><a href='{id}/rustomium.png'><img loading=lazy src='{id}/rustomium.png' alt='rustOmium'></a><figcaption>rustOmium</figcaption></figure>\
             <figure><a href='{id}/chrome.png'><img loading=lazy src='{id}/chrome.png' alt='Chrome'></a><figcaption>Chrome</figcaption></figure>\
             <figure><a href='{id}/diff.png'><img loading=lazy src='{id}/diff.png' alt='diff'></a><figcaption>Difference</figcaption></figure>\
             </div></section>",
            html_escape(r["name"].as_str().unwrap_or_default()),
            html_escape(r["url"].as_str().unwrap_or_default()),
        );
    }
    s.push_str("</body></html>\n");
    s
}

/// The per-subtest table of one JS suite (subtests either browser
/// completed), with the Chrome ÷ rustOmium speed ratio.
fn js_subtests(s: &mut String, v: &Value) {
    let ours = v["rustomium"]["subtests"].as_object();
    let theirs = v["chrome"]["subtests"].as_object();
    if ours.is_none_or(|m| m.is_empty()) && theirs.is_none_or(|m| m.is_empty()) {
        return;
    }
    let higher = v["subtests_higher_better"].as_bool().unwrap_or(true);
    let unit = v["subtest_unit"].as_str().unwrap_or("score");
    let mut names: Vec<&String> = ours
        .into_iter()
        .chain(theirs)
        .flat_map(|m| m.keys())
        .collect();
    names.sort();
    names.dedup();
    let _ = writeln!(
        s,
        "### {} subtests ({unit}, {} is better)\n\n| Subtest | rustOmium | Chrome | Chrome ÷ rustOmium (speed) |\n|---|---|---|---|",
        v["name"].as_str().unwrap_or_default(),
        if higher { "higher" } else { "lower" }
    );
    let get =
        |m: Option<&Map<String, Value>>, k: &str| m.and_then(|m| m.get(k)).and_then(Value::as_f64);
    let mut logs = Vec::new();
    for k in names {
        let (a, b) = (get(ours, k), get(theirs, k));
        let ratio = match (a, b) {
            (Some(a), Some(b)) if a > 0.0 && b > 0.0 => {
                let r = if higher { b / a } else { a / b };
                logs.push(r.ln());
                format!("{r:.1}×")
            }
            _ => "—".into(),
        };
        let f = |x: Option<f64>| x.map_or("—".into(), |x| format!("{x:.2}"));
        let _ = writeln!(s, "| {k} | {} | {} | {ratio} |", f(a), f(b));
    }
    if !logs.is_empty() {
        let g = (logs.iter().sum::<f64>() / logs.len() as f64).exp();
        let _ = writeln!(
            s,
            "\nGeometric mean of the speed ratios over the {} subtests both browsers completed: {g:.1}×.",
            logs.len()
        );
    }
    s.push('\n');
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_renderer_memory_breakdowns() {
        let log = "noise\n\
            rustomium-mem-stats {\"reason\":\"complete\",\"url\":\"a\",\"dom_nodes\":1}\n\
            rustomium-mem-stats {\"reason\":\"complete\",\"url\":\"b\",\"dom_nodes\":2}\n\
            rustomium-mem-stats {\"reason\":\"shutdown\",\"url\":\"a\",\"dom_nodes\":3}\n\
            rustomium-mem-stats {\"reason\":\"shutdown-after-gc\",\"url\":\"a\",\"dom_nodes\":4}\n";
        let v = super::parse_mem_stats(log);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0]["dom_nodes"], 3);
        assert_eq!(v[1]["dom_nodes"], 2);
    }

    use super::*;

    #[test]
    fn parses_options() {
        let a: Vec<String> = [
            "pageload",
            "--runs",
            "3",
            "--no-chrome",
            "--suite",
            "motionmark",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let o = parse_opts(&a).unwrap();
        assert_eq!(
            (o.command.as_str(), o.runs, o.no_chrome),
            ("pageload", 3, true)
        );
        assert_eq!(o.suites, ["motionmark"]);
        assert!(parse_opts(&["js".into(), "--bogus".into()]).is_err());
        assert!(parse_opts(&["js".into(), "--runs".into()]).is_err());
        assert!(parse_opts(&[]).is_err());
    }

    #[test]
    fn parses_bench_lines() {
        let out = "rustomium: wrote\n{\"bench_hold\":true}\n{\"bench\":1,\"load_ms\":12.5}\n";
        assert_eq!(parse_bench_line(out, "bench").unwrap()["load_ms"], 12.5);
        assert!(parse_bench_line(out, "bench_hold").is_some());
        assert!(parse_bench_line("nothing", "bench").is_none());
    }

    #[test]
    fn cold_warm_split() {
        let v = cold_warm(&[[100.0], [10.0], [20.0], [30.0]], &["x"], "m", &[]);
        assert_eq!(v["cold"]["x"], 100.0);
        assert_eq!(v["warm"]["x"]["median"], 20.0);
        let empty: [[f64; 1]; 0] = [];
        assert!(cold_warm(&empty, &["x"], "m", &[])["cold"]["x"].is_null());
    }

    #[test]
    fn reftest_helpers() {
        let html = r#"<link rel="help" href="h.html"><link href="ref/a-ref.xht" rel="match"><meta name="fuzzy" content="maxDifference=0-3;totalPixels=0-120">"#;
        assert_eq!(link_hrefs(html, "match"), ["ref/a-ref.xht"]);
        assert_eq!(parse_fuzzy(html), (3, 120));
        assert_eq!(
            parse_fuzzy("<meta name=fuzzy content=\"a-ref.html:5;300\">"),
            (5, 300)
        );
        assert_eq!(parse_fuzzy("<p>"), (0, 0));
        assert_eq!(
            normalize_path("css/CSS2/floats", "../reference/x.xht"),
            "css/CSS2/reference/x.xht"
        );
        assert_eq!(normalize_path("css/a", "/css/b/r.html?x"), "css/b/r.html");
    }

    #[test]
    fn report_handles_partial_results() {
        let r = json!({
            "environment": { "date": "2026-01-01", "chrome": { "missing": "no Chrome" } },
            "js": { "suites": { "x": { "name": "X", "rustomium": { "completed": false, "message": "no WebAssembly" }, "chrome": { "skipped": "no Chrome" } } } },
        });
        let md = report_markdown(&r);
        assert!(md.contains("did not complete"));
        assert!(md.contains("skipped"));
        assert!(md.contains("not found"));
        assert_eq!(ratio(&json!(10.0), &json!(4.0)), "2.50×");
        assert_eq!(ratio(&json!(1.0), &Value::Null), "—");
        assert_eq!(today().len(), 10);
    }

    #[test]
    fn gallery_escapes() {
        let html = gallery_html(
            &[json!({ "id": "a", "name": "<b>", "url": "u", "error": "x&y" })],
            &json!({}),
        );
        assert!(html.contains("&lt;b&gt;") && html.contains("x&amp;y"));
    }
}
