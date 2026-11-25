//! The rustOmium web browser.

#![deny(unsafe_code)]
// allowed only in `console` (Win32 calls)
// No console window on Windows; command-line modes attach to the terminal
// that started them (see `console`).
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod broadcast;
mod clipboard;
mod console;
mod crash;
mod downloads;
mod fixup;
mod headless;
mod history;
mod media;
mod page_requests;
mod passwords;
mod process;
mod profile;
mod tab;
mod taskmgr;
mod tracing;
mod video;
mod window;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustomium_gfx::RenderPath;
use rustomium_ui::{ScreenshotOptions, Theme, render_screenshot};

const USAGE: &str = "\
usage: rustomium [options] [url]

Opens a browser window showing <url> (a URL, a host like example.com, a
file path, or search terms), or the new tab page.

options:
  --version, -V          print the version and exit
  --help, -h             print this help and exit
  --screenshot <file>    render headlessly (CPU) to a PNG and exit: the page at <url>
                         once it has loaded, or the browser UI without a URL
  --content-only         screenshot only the page, without the browser UI
  --full-page            with --content-only: capture the whole document height
  --timeout <ms>         screenshot load timeout (default 30000)
  --width <px>           screenshot width in logical pixels (default 1280)
  --height <px>          screenshot height in logical pixels (default 800)
  --scale <factor>       screenshot device scale factor (default 1)
  --dark                 use the dark theme (and prefers-color-scheme: dark)
  --search-url <tmpl>    search provider URL with %s for the query, for this run
                         (env RUSTOMIUM_SEARCH_URL; overrides the profile's choice)
  --search-engine <name> choose and save the search engine: google, duckduckgo, bing,
                         brave, startpage, ecosia, or an https:// template with %s
  --profile <dir>        use (and lock) this profile directory instead of the default
                         (portable mode: a `portable` file next to the executable
                         keeps the profile in <exe dir>/Data)
  --incognito            private session: nothing is written to disk
  --disk-cache-dir <dir> with --screenshot <url>: use (and fill) an HTTP disk cache in <dir>
                         (windows use the profile's cache)
  --disable-javascript   do not run page scripts (<noscript> content shows)
  --no-jit, --jit        turn the JavaScript baseline JIT off or on for this run (default:
                         the profile's `javascript_jit` preference, else on; env OXJS_JIT=0
                         also turns it off)
  --enable-logging       print page console messages and script errors to stderr
  --script-timeout <ms>  stop a page script task after <ms> (default 30000 in windows,
                         where a page-is-slow notice shows after 5 s; 15000 headless;
                         env RUSTOMIUM_SCRIPT_TIMEOUT_MS / RUSTOMIUM_SCRIPT_SLOW_MS override)
  --single-process       run renderers and the network service on threads of the
                         browser process (debugging; no sandbox, no process isolation)
  --no-sandbox           separate processes without the OS sandbox (debugging)
  --native-frame         use the platform title bar instead of tabs in the title bar
  --custom-frame         draw tabs in the title bar (default on Windows and Linux)
  --exit-after <ms>      close the window after <ms> milliseconds (for testing)
  --disable-gpu          render the window on the CPU (also RUSTOMIUM_GPU=cpu; RUSTOMIUM_GPU=
                         gpu|warp|auto restricts the GPU adapters tried before the CPU)
  --bench-json           with --screenshot <url>: print load timings as one JSON line
                         on stdout (used by `cargo xtask bench`)
  --bench-tab <url>      with --screenshot <url>: also load <url> in another renderer
                         (repeatable; memory benchmarks)
  --bench-hold <ms>      with --screenshot <url>: keep all processes alive for <ms>
                         after loading, before shutting down (memory benchmarks)
  --task-snapshot <ms>   open the window, print the task manager's table (CPU,
                         memory, network per process) after <ms> and exit";

/// Parsed command line.
#[derive(Debug, Default)]
struct Args {
    version: bool,
    help: bool,
    screenshot: Option<String>,
    width: u32,
    height: u32,
    scale: f32,
    dark: bool,
    custom_frame: Option<bool>,
    exit_after_ms: Option<u64>,
    content_only: bool,
    full_page: bool,
    timeout_ms: u64,
    search_url: Option<String>,
    disable_javascript: bool,
    jit: Option<bool>,
    single_process: bool,
    no_sandbox: bool,
    enable_logging: bool,
    disable_gpu: bool,
    bench_json: bool,
    bench_tabs: Vec<String>,
    bench_hold_ms: Option<u64>,
    profile: Option<String>,
    incognito: bool,
    search_engine: Option<String>,
    script_timeout_ms: Option<u64>,
    disk_cache_dir: Option<String>,
    task_snapshot_ms: Option<u64>,
    url: Option<String>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        width: 1280,
        height: 800,
        scale: 1.0,
        timeout_ms: 30_000,
        ..Args::default()
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| -> Result<String, String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match arg.as_str() {
            "--version" | "-V" => out.version = true,
            "--help" | "-h" => out.help = true,
            "--screenshot" => out.screenshot = Some(value(arg)?),
            "--width" => out.width = parse_num(&value(arg)?, arg)?,
            "--height" => out.height = parse_num(&value(arg)?, arg)?,
            "--scale" => out.scale = parse_num(&value(arg)?, arg)?,
            "--dark" => out.dark = true,
            "--native-frame" => out.custom_frame = Some(false),
            "--custom-frame" => out.custom_frame = Some(true),
            "--exit-after" => out.exit_after_ms = Some(parse_num(&value(arg)?, arg)?),
            "--content-only" => out.content_only = true,
            "--full-page" => out.full_page = true,
            "--timeout" => out.timeout_ms = parse_num(&value(arg)?, arg)?,
            "--search-url" => out.search_url = Some(value(arg)?),
            "--search-engine" => out.search_engine = Some(value(arg)?),
            "--profile" => out.profile = Some(value(arg)?),
            "--incognito" | "--private" => out.incognito = true,
            "--disk-cache-dir" => out.disk_cache_dir = Some(value(arg)?),
            "--disable-javascript" => out.disable_javascript = true,
            "--no-jit" => out.jit = Some(false),
            "--jit" => out.jit = Some(true),
            "--enable-logging" => out.enable_logging = true,
            "--script-timeout" => {
                out.script_timeout_ms = Some(parse_num::<u64>(&value(arg)?, arg)?.max(1));
            }
            "--disable-gpu" => out.disable_gpu = true,
            "--single-process" => out.single_process = true,
            "--no-sandbox" => out.no_sandbox = true,
            "--bench-json" => out.bench_json = true,
            "--bench-tab" => out.bench_tabs.push(value(arg)?),
            "--bench-hold" => out.bench_hold_ms = Some(parse_num(&value(arg)?, arg)?),
            "--task-snapshot" => out.task_snapshot_ms = Some(parse_num(&value(arg)?, arg)?),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s => out.url = Some(s.to_owned()),
        }
    }
    if out.width == 0 || out.height == 0 || out.width > 8192 || out.height > 8192 {
        return Err("width and height must be between 1 and 8192".into());
    }
    if !(0.25..=8.0).contains(&out.scale) {
        return Err("scale must be between 0.25 and 8".into());
    }
    Ok(out)
}

impl Args {
    /// A command-line mode, whose output belongs in the terminal.
    fn is_cli(&self) -> bool {
        self.version
            || self.help
            || self.screenshot.is_some()
            || self.enable_logging
            || self.task_snapshot_ms.is_some()
    }
}

fn parse_num<T: std::str::FromStr>(s: &str, name: &str) -> Result<T, String> {
    s.parse()
        .map_err(|_| format!("invalid value {s:?} for {name}"))
}

fn main() -> ExitCode {
    let start = Instant::now();
    // Traces name threads by their OS ids.
    rustomium_base::trace::set_thread_id_source(rustomium_ipc::os::current_thread_id);
    let raw: Vec<String> = std::env::args().skip(1).collect();
    // Renderer and network processes re-execute this binary: dispatch them
    // before anything else (the sandbox is entered before threads start).
    if let Some(code) = process::child_main(&raw) {
        return code;
    }
    let parsed = parse_args(&raw);
    tracing::init();
    crash::init(parsed.as_ref().map_or(true, Args::is_cli));
    crash::run(|| browser_main(start, parsed))
}

fn browser_main(start: Instant, parsed: Result<Args, String>) -> ExitCode {
    let args = match parsed {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rustomium: {e}\n\n{USAGE}");
            crash::notify(&format!("rustomium: {e}\n\n{USAGE}"), true);
            return ExitCode::FAILURE;
        }
    };
    if args.version {
        let version = format!(
            "{}/{}",
            rustomium_base::PRODUCT_NAME,
            env!("CARGO_PKG_VERSION")
        );
        println!("{version}");
        crash::notify(&version, false);
        return ExitCode::SUCCESS;
    }
    if args.help {
        println!("{USAGE}");
        crash::notify(USAGE, false);
        return ExitCode::SUCCESS;
    }
    let mut limits = if args.screenshot.is_some() {
        rustomium_renderer::ScriptLimits::HEADLESS
    } else {
        rustomium_renderer::ScriptLimits::INTERACTIVE
    };
    if let Some(ms) = args.script_timeout_ms {
        limits.hard = Duration::from_millis(ms);
    }
    rustomium_renderer::set_script_limits(limits);
    if let Some(on) = args.jit {
        process::set_jit(on);
    }
    process::init(
        args.single_process,
        !args.no_sandbox,
        args.enable_logging,
        limits,
    );
    let theme = if args.dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    let search_override = args
        .search_url
        .clone()
        .or_else(|| std::env::var("RUSTOMIUM_SEARCH_URL").ok())
        .filter(|t| !t.trim().is_empty());
    if args.screenshot.is_none() {
        // The windowed browser runs on a profile (locked for this process).
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        let chosen = rustomium_features::profile::resolve(
            args.profile.as_ref().map(std::path::PathBuf::from),
            args.incognito,
            exe_dir.as_deref(),
        );
        if let Err(e) = profile::init(
            chosen,
            args.search_engine.as_deref(),
            search_override.clone(),
        ) {
            eprintln!("rustomium: {e}");
            crash::notify(&format!("rustomium: {e}"), true);
            return ExitCode::FAILURE;
        }
        // The command line wins over the profile's preference.
        if args.jit.is_none()
            && let Some(on) = profile::javascript_jit_pref()
        {
            process::set_jit(on);
        }
    }
    let search_template = profile::search_template(
        search_override
            .as_deref()
            .unwrap_or(fixup::DEFAULT_SEARCH_TEMPLATE),
    );
    let renderer = rustomium_renderer::RendererOptions {
        system_fonts: true,
        javascript: !args.disable_javascript,
        logging: args.enable_logging,
    };
    let cwd = std::env::current_dir().ok();
    let url = args
        .url
        .as_deref()
        .and_then(|u| fixup::fixup(u, &search_template, cwd.as_deref()));
    if let (Some(path), Some(url)) = (&args.screenshot, &url) {
        return headless::screenshot_url(&headless::UrlScreenshot {
            url: url.clone(),
            output: path.clone(),
            width: args.width,
            height: args.height,
            scale: args.scale,
            dark: args.dark,
            content_only: args.content_only,
            full_page: args.full_page,
            custom_frame: args.custom_frame.unwrap_or(true),
            timeout: Duration::from_millis(args.timeout_ms.max(1)),
            renderer,
            bench: headless::BenchHooks {
                json: args.bench_json,
                tabs: args.bench_tabs.clone(),
                hold: args.bench_hold_ms.map(Duration::from_millis),
            },
            disk_cache: args.disk_cache_dir.as_ref().map(std::path::PathBuf::from),
        });
    }
    if let Some(path) = &args.screenshot {
        let image = render_screenshot(&ScreenshotOptions {
            width: args.width,
            height: args.height,
            scale: args.scale,
            theme,
            custom_frame: args.custom_frame.unwrap_or(true),
        });
        return match image.save_png(path) {
            Ok(()) => {
                println!(
                    "rustomium: wrote {}x{} screenshot to {path}",
                    image.width, image.height
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("rustomium: cannot write {path}: {e}");
                ExitCode::FAILURE
            }
        };
    }
    // First run of a profile: the search engine choice screen.
    let url = url.or_else(|| profile::wants_welcome().then(|| "rustomium://welcome/".to_owned()));
    let custom_frame = args
        .custom_frame
        .unwrap_or(cfg!(any(target_os = "windows", target_os = "linux")));
    let render_path = if args.disable_gpu {
        RenderPath::Cpu
    } else {
        let env = std::env::var("RUSTOMIUM_GPU").unwrap_or_default();
        RenderPath::parse(&env).unwrap_or_else(|| {
            eprintln!("rustomium: ignoring RUSTOMIUM_GPU={env:?} (use auto, gpu, warp or cpu)");
            RenderPath::Auto
        })
    };
    if let Some(ms) = args.task_snapshot_ms {
        taskmgr::set_snapshot(ms);
    }
    let code = window::run(window::WindowOptions {
        start,
        theme,
        custom_frame,
        exit_after_ms: args.exit_after_ms,
        url,
        search_template,
        renderer,
        render_path,
    });
    profile::shutdown();
    crash::window_exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse_args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_screenshot_options() {
        let a = args(&[
            "--screenshot",
            "out.png",
            "--width",
            "800",
            "--scale",
            "2",
            "--dark",
        ])
        .expect("valid");
        assert_eq!(a.screenshot.as_deref(), Some("out.png"));
        assert_eq!((a.width, a.height, a.scale, a.dark), (800, 800, 2.0, true));
    }

    #[test]
    fn rejects_bad_options() {
        assert!(args(&["--width"]).is_err());
        assert!(args(&["--width", "x"]).is_err());
        assert!(args(&["--scale", "100"]).is_err());
        assert!(args(&["--bogus"]).is_err());
    }

    #[test]
    fn page_screenshot_options() {
        let a = args(&[
            "--screenshot",
            "o.png",
            "--content-only",
            "--full-page",
            "--timeout",
            "5000",
            "--search-url",
            "https://s.example/?q=%s",
            "example.com",
        ])
        .expect("valid");
        assert!(a.content_only && a.full_page);
        assert_eq!(a.timeout_ms, 5000);
        assert_eq!(a.search_url.as_deref(), Some("https://s.example/?q=%s"));
        assert_eq!(a.url.as_deref(), Some("example.com"));
    }

    #[test]
    fn script_options() {
        let a = args(&["--disable-javascript", "--enable-logging", "x.html"]).expect("valid");
        assert!(a.disable_javascript && a.enable_logging);
        let a = args(&["x.html"]).expect("valid");
        assert!(!a.disable_javascript && !a.enable_logging);
    }

    #[test]
    fn process_options() {
        let a = args(&["--single-process", "--no-sandbox"]).expect("valid");
        assert!(a.single_process && a.no_sandbox);
        let a = args(&[]).expect("valid");
        assert!(!a.single_process && !a.no_sandbox);
    }

    #[test]
    fn bench_options() {
        let a = args(&[
            "--bench-json",
            "--bench-tab",
            "a.html",
            "--bench-tab",
            "b.html",
            "--bench-hold",
            "500",
            "x.html",
        ])
        .expect("valid");
        assert!(a.bench_json);
        assert_eq!(a.bench_tabs, ["a.html", "b.html"]);
        assert_eq!(a.bench_hold_ms, Some(500));
        assert!(args(&["--bench-hold", "soon"]).is_err());
        let a = args(&["--task-snapshot", "4000", "x.html"]).expect("valid");
        assert_eq!(a.task_snapshot_ms, Some(4000));
        assert!(a.is_cli());
    }

    #[test]
    fn url_argument() {
        let a = args(&["https://example.com"]).expect("valid");
        assert_eq!(a.url.as_deref(), Some("https://example.com"));
    }
}
