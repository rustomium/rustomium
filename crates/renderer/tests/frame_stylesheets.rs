//! A frame is not rendered before its render-blocking stylesheets arrive,
//! but it is when they fail, when they time out (with nothing else
//! happening on the page), and it is restyled when they arrive late. The
//! page's own stylesheets block its first paint as before.
//!
//! The timeout is shortened through `RUSTOMIUM_STYLESHEET_TIMEOUT_MS`.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    Frame, FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    spawn_renderer,
};

/// (Long enough that a stall of the loopback connections now and then —
/// a few hundred milliseconds, sometimes over a second, seen on the shared
/// Windows test machines with main as well — cannot reorder what a test
/// compares with it.)
const TIMEOUT_MS: u64 = 4000;
/// When the late stylesheet answers (after the timeout).
const LATE_MS: u64 = 5500;

const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 128, 0, 255];

/// Writes the whole response at once (`write!` on the socket would send
/// each formatted piece as its own small segment, which Nagle's algorithm
/// and delayed acknowledgements can hold back).
fn respond(stream: &mut TcpStream, status: &str, ty: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// A frame document with a box painted blue by its own `style`, and a
/// stylesheet (turning it green) that answers as `sheet` says.
fn frame_doc(sheet: &str) -> String {
    format!(
        "<!doctype html><html><head><link rel=stylesheet href=/{sheet}.css></head>\
         <body style=\"margin:0\"><div id=d style=\"width:100px;height:100px;background:blue\"></div></body></html>"
    )
}

fn handle(mut stream: TcpStream) {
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
    let css = "#d { background: green !important }";
    match path.as_str() {
        "/hang.css" => std::thread::sleep(Duration::from_secs(60)),
        "/missing.css" => respond(&mut stream, "404 Not Found", "text/plain", "missing"),
        "/late.css" => {
            std::thread::sleep(Duration::from_millis(LATE_MS));
            respond(&mut stream, "200 OK", "text/css", css);
        }
        // A frame document whose stylesheets resolve against its `<base>`
        // (twice the same URL: the discovery resolves it once).
        "/frame-based" => respond(
            &mut stream,
            "200 OK",
            "text/html",
            "<!doctype html><html><head><base href=/sub/><link rel=stylesheet href=ok.css>\
             <link rel=stylesheet href=ok.css></head><body style=\"margin:0\">\
             <div id=d style=\"width:100px;height:100px;background:blue\"></div></body></html>",
        ),
        "/sub/ok.css" | "/ok.css" => respond(&mut stream, "200 OK", "text/css", css),
        // A frame document that reads its stylesheet's rules once loaded:
        // green with the one rule, red without.
        "/frame-cssom" => respond(
            &mut stream,
            "200 OK",
            "text/html",
            "<!doctype html><html><head><link rel=stylesheet href=/rules.css></head>\
             <body style=\"margin:0\"><div id=d style=\"width:100px;height:100px;background:blue\"></div>\
             <script>onload = () => { const l = document.styleSheets[0].cssRules.length; \
             d.style.background = l === 1 ? 'green' : 'red'; }</script></body></html>",
        ),
        "/rules.css" => respond(&mut stream, "200 OK", "text/css", "p { color: red }"),
        // A frame document that only holds another frame (`/nested`: the
        // stylesheet is two frames deep).
        "/frame-nested" => respond(
            &mut stream,
            "200 OK",
            "text/html",
            "<!doctype html><body style=\"margin:0\">\
             <iframe src=/frame-ok style=\"border:0;width:100px;height:100px;display:block\"></iframe></body>",
        ),
        p if p.starts_with("/frame-") => {
            let sheet = &p["/frame-".len()..];
            respond(&mut stream, "200 OK", "text/html", &frame_doc(sheet));
        }
        // The page itself waits for its stylesheet (`top-hang`).
        "/top-hang" => respond(
            &mut stream,
            "200 OK",
            "text/html",
            "<!doctype html><html><head><link rel=stylesheet href=/hang.css></head>\
             <body style=\"margin:0\"><div style=\"width:100px;height:100px;background:blue\"></div></body></html>",
        ),
        p => {
            let sheet = p.trim_start_matches('/');
            respond(
                &mut stream,
                "200 OK",
                "text/html",
                &format!(
                    "<!doctype html><body style=\"margin:0\">\
                     <iframe src=/frame-{sheet} style=\"border:0;width:100px;height:100px;display:block\"></iframe></body>"
                ),
            );
        }
    }
}

fn server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            std::thread::spawn(move || handle(stream));
        }
    });
    port
}

fn renderer() -> RendererHandle {
    // (Every test of this file sets the same value.)
    // SAFETY: set before any renderer of this process reads it.
    unsafe { std::env::set_var("RUSTOMIUM_STYLESHEET_TIMEOUT_MS", TIMEOUT_MS.to_string()) };
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    spawn_renderer(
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
    .expect("renderer")
}

fn pixel(frame: &Frame) -> [u8; 4] {
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    CpuRenderer::deterministic()
        .render(&list, 200, 200, 1.0, frame.background)
        .pixel(10, 10)
}

/// Loads `path` and records when each colour first showed at (10, 10),
/// for `wait` or until `until` shows, sending nothing else to the
/// renderer.
fn colours(path: &str, wait: Duration, until: [u8; 4]) -> Vec<([u8; 4], Duration)> {
    // (One at a time: the times are compared with the timeout.)
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let port = server();
    let r = renderer();
    r.send(ToRenderer::Resize(Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    }));
    let start = Instant::now();
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("http://127.0.0.1:{port}/{path}"),
    });
    let mut seen: Vec<([u8; 4], Duration)> = Vec::new();
    while start.elapsed() < wait {
        match r.recv_timeout(Duration::from_millis(20)) {
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                if let Some(f) = r.frames().take() {
                    let p = pixel(&f);
                    if seen.last().is_none_or(|(c, _)| *c != p) {
                        seen.push((p, start.elapsed()));
                    }
                    if p == until {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => panic!("the renderer is gone: {e:?}"),
        }
    }
    r.send(ToRenderer::Shutdown);
    seen
}

fn first(seen: &[([u8; 4], Duration)], colour: [u8; 4]) -> Option<Duration> {
    seen.iter().find(|(c, _)| *c == colour).map(|(_, t)| *t)
}

#[test]
fn a_frame_whose_stylesheet_never_answers_paints_after_the_timeout() {
    let seen = colours("hang", Duration::from_millis(TIMEOUT_MS + 6000), BLUE);
    let at = first(&seen, BLUE).unwrap_or_else(|| panic!("frame never painted: {seen:?}"));
    assert!(
        at >= Duration::from_millis(TIMEOUT_MS - 200),
        "painted before the timeout: {seen:?}"
    );
}

#[test]
fn a_frame_whose_stylesheet_fails_paints_at_once() {
    let seen = colours("missing", Duration::from_millis(TIMEOUT_MS + 500), BLUE);
    let at = first(&seen, BLUE).unwrap_or_else(|| panic!("frame never painted: {seen:?}"));
    assert!(
        at < Duration::from_millis(TIMEOUT_MS - 300),
        "waited for the timeout: {seen:?}"
    );
}

#[test]
fn a_stylesheet_arriving_after_the_timeout_restyles_the_frame() {
    let seen = colours("late", Duration::from_millis(LATE_MS + 6000), GREEN);
    let blue = first(&seen, BLUE).unwrap_or_else(|| panic!("frame never painted: {seen:?}"));
    let green = first(&seen, GREEN).unwrap_or_else(|| panic!("never restyled: {seen:?}"));
    assert!(blue < green, "{seen:?}");
    assert!(green >= Duration::from_millis(LATE_MS - 200), "{seen:?}");
}

#[test]
fn the_page_waits_for_its_own_stylesheet_as_before() {
    let seen = colours("top-hang", Duration::from_millis(TIMEOUT_MS + 6000), BLUE);
    let at = first(&seen, BLUE).unwrap_or_else(|| panic!("page never painted: {seen:?}"));
    assert!(
        at >= Duration::from_millis(TIMEOUT_MS - 200),
        "painted before the timeout: {seen:?}"
    );
}

#[test]
fn a_frame_resolves_its_stylesheets_against_its_own_base() {
    let seen = colours("based", Duration::from_millis(10_000), GREEN);
    assert!(first(&seen, GREEN).is_some(), "not restyled: {seen:?}");
}

#[test]
fn a_frame_sees_the_rules_of_its_linked_stylesheet() {
    let seen = colours("cssom", Duration::from_millis(10_000), GREEN);
    assert!(first(&seen, GREEN).is_some(), "no rules: {seen:?}");
}

#[test]
fn the_stylesheets_of_a_frame_two_levels_deep_apply() {
    let seen = colours("nested", Duration::from_millis(10_000), GREEN);
    assert!(first(&seen, GREEN).is_some(), "not restyled: {seen:?}");
}
