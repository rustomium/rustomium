//! The rustOmium web browser.

#![forbid(unsafe_code)]

mod clipboard;
mod fixup;
mod headless;
mod history;
mod process;
mod tab;
mod window;

use std::process::ExitCode;
use std::time::{Duration, Instant};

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
  --search-url <tmpl>    search provider URL with %s for the query
                         (default https://duckduckgo.com/?q=%s; env RUSTOMIUM_SEARCH_URL)
  --disable-javascript   do not run page scripts (<noscript> content shows)
  --enable-logging       print page console messages and script errors to stderr
  --single-process       run renderers and the network service on threads of the
                         browser process (debugging; no sandbox, no process isolation)
  --no-sandbox           separate processes without the OS sandbox (debugging)
  --native-frame         use the platform title bar instead of tabs in the title bar
  --custom-frame         draw tabs in the title bar (default on Windows and Linux)
  --exit-after <ms>      close the window after <ms> milliseconds (for testing)";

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
    single_process: bool,
    no_sandbox: bool,
    enable_logging: bool,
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
            "--disable-javascript" => out.disable_javascript = true,
            "--enable-logging" => out.enable_logging = true,
            "--single-process" => out.single_process = true,
            "--no-sandbox" => out.no_sandbox = true,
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

fn parse_num<T: std::str::FromStr>(s: &str, name: &str) -> Result<T, String> {
    s.parse()
        .map_err(|_| format!("invalid value {s:?} for {name}"))
}

fn main() -> ExitCode {
    let start = Instant::now();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    // Renderer and network processes re-execute this binary: dispatch them
    // before anything else (the sandbox is entered before threads start).
    if let Some(code) = process::child_main(&raw) {
        return code;
    }
    let args = match parse_args(&raw) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rustomium: {e}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    if args.version {
        println!("{}", rustomium_base::product_token());
        return ExitCode::SUCCESS;
    }
    if args.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    process::init(args.single_process, !args.no_sandbox);
    let theme = if args.dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    let search_template = args
        .search_url
        .clone()
        .or_else(|| std::env::var("RUSTOMIUM_SEARCH_URL").ok())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| fixup::DEFAULT_SEARCH_TEMPLATE.to_owned());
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
    let custom_frame = args
        .custom_frame
        .unwrap_or(cfg!(any(target_os = "windows", target_os = "linux")));
    window::run(window::WindowOptions {
        start,
        theme,
        custom_frame,
        exit_after_ms: args.exit_after_ms,
        url,
        search_template,
        renderer,
    })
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
    fn url_argument() {
        let a = args(&["https://example.com"]).expect("valid");
        assert_eq!(a.url.as_deref(), Some("https://example.com"));
    }
}
