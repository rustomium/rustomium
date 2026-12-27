//! What the first frame does not wait for: a start-up script when the frame
//! is about to be ready (here it waits for a stylesheet that arrived and is
//! being parsed off the main thread when a long script arrives, `async` or one
//! the parser waits for), the deferred scripts that are left once it is, and stylesheets that a script
//! inserted or that belong to a frame, and web fonts.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    NavigationId, RendererOptions, Viewport, load_blocking, settle_after_load, spawn_renderer,
};
use rustomium_style::stylesheet::{Origin, Stylesheet};

const PAGE: &str = r#"<!doctype html><title>waiting</title>
<link rel=stylesheet href=/big.css><script async src=/start.js></script><p>Text</p>"#;

const PARSER_SCRIPT: &str = "<!doctype html><title>waiting</title>
<link rel=stylesheet href=/big.css?late><p>Text</p><script src=/start.js?late></script><p>More</p>";

const SCRIPT: &str = "const ran = performance.now(); while (performance.now() < ran + 700) {}
setTimeout(() => {
  const paint = performance.getEntriesByName('first-contentful-paint')[0];
  document.title = !paint ? 'no paint' : paint.startTime < ran ? 'painted first'
    : 'painted ' + Math.round(paint.startTime - ran) + ' ms after the script began';
}, 300);";

/// Three deferred scripts of 150 ms each.
const DEFERRED: &str = "<!doctype html><title>waiting</title><p>Text</p>
<script defer src=/work.js?1></script><script defer src=/work.js?2></script>
<script defer src=/work.js?3></script>";

const WORK: &str = "(globalThis.runs ??= []).push(performance.now());
while (performance.now() < runs.at(-1) + 150) {}
if (runs.length === 3) setTimeout(() => {
  const paint = performance.getEntriesByName('first-contentful-paint')[0];
  document.title = !paint ? 'no paint' : paint.startTime < runs[2] ? 'painted between' : 'painted last';
}, 300);";

/// Stylesheets that take 1.5 s: one a script inserted, one of a frame, and
/// with `PARSED` one the parser found in the body.
const SCRIPTED: &str = "<!doctype html><title>waiting</title><script>
const l = document.createElement('link'); l.rel = 'stylesheet'; l.href = '/slow.css';
document.head.append(l);
onload = () => setTimeout(() => {
  const paint = performance.getEntriesByName('first-contentful-paint')[0];
  document.title = !paint ? 'no paint' : paint.startTime < 1400 ? 'did not wait' : 'waited';
}, 300);
</script><p>Text</p><iframe srcdoc='<link rel=stylesheet href=/slow.css?frame>Frame'></iframe>";

const PARSED: &str = "<link rel=stylesheet href=/slow.css?body><p>More</p>";

/// Text in a web font that takes 1.5 s (and fails), and with `OTHER` more.
const FONT: &str = "<!doctype html><title>waiting</title><style>
@font-face { font-family: Web; src: url(/slow.woff2) } b { font-family: Web }</style><script>
onload = () => setTimeout(() => {
  const paint = performance.getEntriesByName('first-contentful-paint')[0];
  document.title = !paint ? 'no paint' : paint.startTime < 1400 ? 'did not wait' : 'waited';
}, 300);
</script><p><b>Text</b></p>";

const OTHER: &str = "<p>More</p>";

/// A sheet that takes about 80 ms to parse here.
fn sheet() -> String {
    let rules = |n: usize| -> String {
        (0..n)
            .map(|i| format!(".a{i} > .b, .c{i} {{ color: red; margin: {i}px 2px }}\n"))
            .collect()
    };
    let sample = rules(500);
    let started = Instant::now();
    let _ = Stylesheet::parse(&sample, Origin::Author, None);
    let each = started.elapsed().as_secs_f64() / 500.0;
    rules((0.08 / each) as usize)
}

fn handle(mut stream: TcpStream, css: &str) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
    }
    let (kind, body) = match path.as_str() {
        "/" => ("text/html", PAGE.to_owned()),
        "/parser" => ("text/html", PARSER_SCRIPT.to_owned()),
        "/deferred" => ("text/html", DEFERRED.to_owned()),
        "/scripted" => ("text/html", SCRIPTED.to_owned()),
        "/parsed" => ("text/html", format!("{SCRIPTED}{PARSED}")),
        "/font" => ("text/html", FONT.to_owned()),
        "/fonts" => ("text/html", format!("{FONT}{OTHER}")),
        "/slow.woff2" => {
            std::thread::sleep(Duration::from_millis(1500));
            ("font/woff2", String::new())
        }
        // (Not as short as scripts that no frame goes between.)
        p if p.starts_with("/work.js") => (
            "text/javascript",
            format!("{WORK} //{}", "x".repeat(200_000)),
        ),
        p if p.starts_with("/slow.css") => {
            std::thread::sleep(Duration::from_millis(1500));
            ("text/css", "p { color: green }".to_owned())
        }
        "/big.css" => ("text/css", css.to_owned()),
        // (Later than a page may still be parsed in one go.)
        "/big.css?late" => {
            std::thread::sleep(Duration::from_millis(150));
            ("text/css", css.to_owned())
        }
        "/start.js" | "/start.js?late" => {
            // (After the sheet, before its parse is done.)
            let late = path.ends_with("late");
            std::thread::sleep(Duration::from_millis(if late { 180 } else { 30 }));
            (
                "text/javascript",
                format!("{SCRIPT} //{}", "x".repeat(300_000)),
            )
        }
        _ => ("text/plain", String::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The title of the page at `path` once it is done.
fn title_of(path: &str) -> String {
    // (One at a time: the pages compare times.)
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let css: &'static str = sheet().leak();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream, css));
        }
    });
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let viewport = Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    };
    let id = NavigationId(1);
    let url = format!("http://127.0.0.1:{port}{path}");
    let mut out = load_blocking(&r, id, &url, viewport, Duration::from_secs(60));
    assert!(out.complete);
    settle_after_load(
        &r,
        id,
        &mut out,
        Duration::from_millis(1500),
        Duration::from_secs(20),
    );
    let _ = r.shutdown();
    out.title
}

#[test]
fn a_first_frame_whose_stylesheet_arrived_goes_before_a_long_script() {
    assert_eq!(title_of("/"), "painted first");
    assert_eq!(title_of("/parser"), "painted first");
}

#[test]
fn a_first_frame_goes_between_deferred_scripts() {
    assert_eq!(title_of("/deferred"), "painted between");
}

#[test]
fn a_first_frame_waits_only_for_stylesheets_of_the_parser() {
    assert_eq!(title_of("/scripted"), "did not wait");
    assert_eq!(title_of("/parsed"), "waited");
}

/// Text that waits for its font is no content; the rest is shown before.
#[test]
fn a_first_frame_shows_what_does_not_wait_for_a_font() {
    assert_eq!(title_of("/fonts"), "did not wait");
    assert_eq!(title_of("/font"), "waited");
}
