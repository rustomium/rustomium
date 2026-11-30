//! `cargo xtask acid3`: runs the Acid3 test (<http://acid3.acidtests.org/>)
//! from a pinned local copy (`tests/acid3/`, see `SOURCE.txt` there).
//!
//! A loopback HTTP server reproduces what the live host sends: the content
//! types Acid3 depends on (`empty.css` as `text/html`, `support-b.png` as
//! `text/html`, `xhtml.*` as `text/xml`, `svg.xml` as `image/svg+xml`, ...)
//! and a `404 Not Found` carrying a PNG for any other path (that is how
//! `support-a.png` fails to load). The page runs in a
//! [`rustomium_webview::WebView`] (the engine on threads of this process);
//! once the test loop has finished, the score and the log of failing
//! subtests are read from the page's globals (`score`, `index`, `log`).
//!
//! The final rendering is saved to `target/acid3/acid3.png` and compared
//! with our rendering of the reference page (`reference.html`: the
//! `reference.png` background plus the "Acid3" and "100/100" text), saved
//! to `target/acid3/reference.png`; differing pixels go to
//! `target/acid3/diff.png`.
//!
//! Options: `--live` loads the test from acid3.acidtests.org instead,
//! `--keep-open <ms>` waits that long after the test before the screenshot,
//! `--timeout <s>` (default 60).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustomium_gfx::RgbaImage;
use rustomium_webview::{ConsoleLevel, WebView, WebViewEvent, WebViewOptions};
use serde_json::Value;

use crate::bench::imgdiff;

/// Viewport of the test (CSS px). The page and the reference fit in it.
const VIEWPORT: (f32, f32) = (800.0, 600.0);

/// Per-channel tolerance when comparing with the reference rendering.
const TOLERANCE: u8 = 8;

/// What the server sends for `path`: status, content type and the file
/// under `tests/acid3/` whose bytes form the body. The table mirrors the
/// live host (checked 2026-11-30).
fn route(path: &str) -> (u16, &'static str, &'static str) {
    match path {
        "/" | "/index.html" => (200, "text/html; charset=utf-8", "index.html"),
        "/reference.html" => (200, "text/html; charset=utf-8", "reference.html"),
        "/reference.png" => (200, "image/png", "reference.png"),
        // Sent as text/html on purpose: a stylesheet with the wrong type
        // must not apply in a standards-mode document.
        "/empty.css" => (200, "text/html; charset=utf-8", "empty.css"),
        "/empty.html" => (200, "text/html; charset=utf-8", "empty.html"),
        "/empty.png" => (200, "image/png", "empty.png"),
        "/empty.txt" => (200, "text/plain; charset=utf-8", "empty.txt"),
        "/empty.xml" => (200, "application/xml;charset=utf-8", "empty.xml"),
        "/support-b.png" => (200, "text/html; charset=utf-8", "support-b.png"),
        "/support-c.png" => (200, "image/png", "support-c.png"),
        "/svg.xml" => (200, "image/svg+xml", "svg.xml"),
        "/font.svg" => (200, "image/svg+xml", "font.svg"),
        "/font.ttf" => (200, "application/x-truetype-font", "font.ttf"),
        "/xhtml.1" => (200, "text/xml", "xhtml.1"),
        "/xhtml.2" => (200, "text/xml", "xhtml.2"),
        "/xhtml.3" => (200, "text/xml", "xhtml.3"),
        "/favicon.ico" => (200, "image/vnd.microsoft.icon", ""),
        // Everything else, support-a.png included: the host's error
        // document is a PNG.
        _ => (404, "image/png", "404.png"),
    }
}

/// The loopback server; stops when dropped.
struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start(root: PathBuf) -> Result<Server, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("cannot bind a local port: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let root = Arc::new(root);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let root = Arc::clone(&root);
                std::thread::spawn(move || {
                    let _ = serve(conn, &root);
                });
            }
        });
        Ok(Server { port, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn serve(conn: TcpStream, root: &Path) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut writer = conn;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Ok(());
        }
        let mut content_length = 0u64;
        let mut close = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                match name.trim().to_ascii_lowercase().as_str() {
                    "content-length" => content_length = value.parse().unwrap_or(0),
                    "connection" if value.eq_ignore_ascii_case("close") => close = true,
                    _ => {}
                }
            }
        }
        std::io::copy(
            &mut (&mut reader).take(content_length),
            &mut std::io::sink(),
        )?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let path = target.split(['?', '#']).next().unwrap_or("/");
        let (status, content_type, file) = route(path);
        let body = if file.is_empty() {
            Vec::new()
        } else {
            std::fs::read(root.join(file)).unwrap_or_default()
        };
        let reason = if status == 200 { "OK" } else { "Not Found" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
             Content-Language: en-GB-x-Hixie\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\n\r\n",
            body.len()
        );
        writer.write_all(head.as_bytes())?;
        if method != "HEAD" {
            writer.write_all(&body)?;
        }
        writer.flush()?;
        if close {
            return Ok(());
        }
    }
}

/// The page's progress, read from its globals.
#[derive(Debug, Default)]
struct Progress {
    index: u64,
    total: u64,
    score: u64,
    log: String,
}

const PROGRESS_JS: &str =
    "JSON.stringify({index: index, total: tests.length, score: score, log: log})";

fn progress(view: &mut WebView) -> Option<Progress> {
    let v = view
        .evaluate_js_blocking(PROGRESS_JS, Duration::from_secs(10))
        .ok()?;
    let v: Value = serde_json::from_str(v.as_str()?).ok()?;
    Some(Progress {
        index: v["index"].as_u64()?,
        total: v["total"].as_u64()?,
        score: v["score"].as_u64()?,
        log: v["log"].as_str().unwrap_or_default().to_owned(),
    })
}

fn drain(view: &mut WebView, console: &mut Vec<String>) {
    for event in view.poll_events() {
        match event {
            WebViewEvent::Console { level, message } => {
                if matches!(level, ConsoleLevel::Error | ConsoleLevel::Warn) {
                    console.push(message.chars().take(300).collect());
                }
            }
            WebViewEvent::Crashed => console.push("renderer crashed".into()),
            WebViewEvent::LoadFailed { url } => console.push(format!("load failed: {url}")),
            _ => {}
        }
    }
}

/// Pumps the view for `d` (timers, loads and frames keep running).
fn pump_for(view: &mut WebView, d: Duration, console: &mut Vec<String>) {
    let end = Instant::now() + d;
    while Instant::now() < end {
        let _ = view.wait_events(Duration::from_millis(20));
        drain(view, console);
    }
}

/// Bounding box `(x0, y0, x1, y1)` of the differing pixels and their count.
fn diff_box(a: &RgbaImage, b: &RgbaImage) -> (u64, Option<(u32, u32, u32, u32)>) {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let mut n = 0;
    let mut bbox: Option<(u32, u32, u32, u32)> = None;
    for y in 0..h {
        for x in 0..w {
            let (p, q) = (a.pixel(x, y), b.pixel(x, y));
            if p.iter().zip(&q).any(|(c, d)| c.abs_diff(*d) > TOLERANCE) {
                n += 1;
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
    }
    (n, bbox)
}

/// `--probe <url|file|/path> <js> [wait-ms]`: loads a page (a file path is
/// read and loaded as markup, a `/path` comes from the Acid3 server), lets
/// it settle (300 ms, or `wait-ms`), prints the value of `js` and the
/// console.
fn probe(target: &str, js: &str, wait: Duration) -> ExitCode {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf();
    let server = match Server::start(workspace.join("tests").join("acid3")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xtask acid3: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut view = match WebView::new(WebViewOptions {
        size: VIEWPORT,
        forward_console: true,
        ..WebViewOptions::default()
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xtask acid3: cannot start the engine: {e}");
            return ExitCode::FAILURE;
        }
    };
    let base = format!("http://127.0.0.1:{}", server.port);
    let loaded = match std::fs::read_to_string(target) {
        Ok(html) => view.load_html(&html, Some(&format!("{base}/probe.html"))),
        Err(_) if target.starts_with('/') => view.load_url(&format!("{base}{target}")),
        Err(_) => view.load_url(target),
    };
    if let Err(e) = loaded {
        eprintln!("xtask acid3: cannot load {target}: {e}");
        return ExitCode::FAILURE;
    }
    let _ = view.wait_until_loaded(Duration::from_secs(20));
    let mut console = Vec::new();
    pump_for(&mut view, wait, &mut console);
    match view.evaluate_js_blocking(js, Duration::from_secs(20)) {
        Ok(v) => println!("{v}"),
        Err(e) => println!("error: {e}"),
    }
    drain(&mut view, &mut console);
    for m in console {
        println!("console: {m}");
    }
    let _ = view.render_to_pixels().save_png("target/acid3/probe.png");
    ExitCode::SUCCESS
}

/// `--chrome`: the same test in headless Chrome (for comparison): score,
/// log and `target/acid3/chrome.png`.
fn run_chrome(base: &str, out_dir: &Path, timeout: Duration) -> ExitCode {
    use crate::bench::chrome;
    let result = (|| -> Result<(), String> {
        let info = chrome::find(None)?;
        let profile = out_dir.join("chrome-profile");
        let _ = std::fs::remove_dir_all(&profile);
        let (w, h) = (VIEWPORT.0 as u32, VIEWPORT.1 as u32);
        let mut browser = chrome::Browser::launch(
            &info,
            &chrome::Launch {
                headless: true,
                profile,
                url: None,
                width: w,
                height: h,
            },
        )?;
        let session = browser.attach_first_page()?;
        browser.prepare(&session, w, h)?;
        browser.navigate(&session, base, timeout)?;
        let start = Instant::now();
        let mut last = Value::Null;
        while start.elapsed() < timeout {
            if let Ok(Value::String(s)) = browser.eval(&session, PROGRESS_JS, timeout) {
                last = serde_json::from_str(&s).unwrap_or(Value::Null);
                if last["log"]
                    .as_str()
                    .is_some_and(|l| l.contains("Total elapsed"))
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(500));
        let shot = browser.screenshot(&session)?;
        let path = out_dir.join("chrome.png");
        let _ = shot.save_png(&path);
        println!(
            "{} {}: Acid3 {}/{}",
            info.name, info.version, last["score"], last["total"]
        );
        for line in last["log"].as_str().unwrap_or_default().lines() {
            println!("  {line}");
        }
        println!("screenshot: {}", path.display());
        browser.close();
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask acid3: chrome: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut live = false;
    let mut chrome = false;
    let mut keep_open = Duration::from_millis(500);
    let mut timeout = Duration::from_secs(60);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--live" => live = true,
            "--chrome" => chrome = true,
            "--probe" => {
                let (Some(url), Some(js)) = (it.next(), it.next()) else {
                    eprintln!("usage: xtask acid3 --probe <url|file|/path> <js> [wait-ms]");
                    return ExitCode::FAILURE;
                };
                let wait = it.next().and_then(|v| v.parse().ok()).unwrap_or(300);
                return probe(url, js, Duration::from_millis(wait));
            }
            "--keep-open" => {
                keep_open =
                    Duration::from_millis(it.next().and_then(|v| v.parse().ok()).unwrap_or(500));
            }
            "--timeout" => {
                timeout = Duration::from_secs(it.next().and_then(|v| v.parse().ok()).unwrap_or(60));
            }
            other => {
                eprintln!("xtask acid3: unknown option {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf();
    let out_dir = workspace.join("target").join("acid3");
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("xtask acid3: cannot create {}: {e}", out_dir.display());
        return ExitCode::FAILURE;
    }
    let server = match Server::start(workspace.join("tests").join("acid3")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xtask acid3: {e}");
            return ExitCode::FAILURE;
        }
    };
    let base = if live {
        "http://acid3.acidtests.org/".to_owned()
    } else {
        format!("http://127.0.0.1:{}/", server.port)
    };
    if chrome {
        return run_chrome(&base, &out_dir, timeout);
    }
    let mut view = match WebView::new(WebViewOptions {
        size: VIEWPORT,
        forward_console: true,
        ..WebViewOptions::default()
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xtask acid3: cannot start the engine: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut console = Vec::new();
    eprintln!("xtask acid3: loading {base}");
    if let Err(e) = view.load_url(&base) {
        eprintln!("xtask acid3: cannot load {base}: {e}");
        return ExitCode::FAILURE;
    }
    let start = Instant::now();
    let _ = view.wait_until_loaded(timeout);
    drain(&mut view, &mut console);
    let mut last = Progress::default();
    let finished = loop {
        if let Some(p) = progress(&mut view) {
            last = p;
            if last.total > 0 && last.index >= last.total && last.log.contains("Total elapsed") {
                break true;
            }
        }
        drain(&mut view, &mut console);
        if start.elapsed() > timeout || console.iter().any(|m| m == "renderer crashed") {
            break false;
        }
        pump_for(&mut view, Duration::from_millis(100), &mut console);
    };
    pump_for(&mut view, keep_open, &mut console);
    let shot = view.render_to_pixels();
    let shot_path = out_dir.join("acid3.png");
    let _ = shot.save_png(&shot_path);

    // The reference rendering, in the same engine and viewport.
    let reference_url = format!("{base}reference.html");
    let mut reference = None;
    if view.load_url(&reference_url).is_ok() {
        let _ = view.wait_until_loaded(Duration::from_secs(20));
        pump_for(&mut view, Duration::from_millis(500), &mut console);
        let r = view.render_to_pixels();
        let _ = r.save_png(out_dir.join("reference.png"));
        reference = Some(r);
    }
    drop(server);

    println!("Acid3: {}/{}", last.score, last.total.max(100));
    if !finished {
        println!(
            "  the test did not finish (reached test {} of {})",
            last.index, last.total
        );
    }
    for line in last.log.lines() {
        println!("  {line}");
    }
    if !console.is_empty() {
        println!("console errors/warnings ({}):", console.len());
        for m in console.iter().take(30) {
            println!("  {m}");
        }
    }
    println!("screenshot: {}", shot_path.display());
    let mut matches = false;
    if let Some(r) = reference {
        let (n, bbox) = diff_box(&shot, &r);
        let fid = imgdiff::compare(&shot, &r, TOLERANCE);
        let _ = imgdiff::diff_image(&shot, &r, TOLERANCE).save_png(out_dir.join("diff.png"));
        println!(
            "reference: {} ({n} pixels differ beyond {TOLERANCE}/255, {:.3}%, SSIM {:.4}{})",
            out_dir.join("reference.png").display(),
            fid.differing_pct,
            fid.ssim,
            bbox.map(|(x0, y0, x1, y1)| format!(", within ({x0},{y0})-({x1},{y1})"))
                .unwrap_or_default()
        );
        matches = n == 0;
    }
    if finished && last.score == last.total && matches {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
