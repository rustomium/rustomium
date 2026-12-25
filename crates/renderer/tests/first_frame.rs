//! A start-up script does not hold back a first frame that is about to be
//! ready: here the frame waits for a stylesheet that arrived and is being
//! parsed off the main thread when a long `async` script arrives.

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

const SCRIPT: &str = "const ran = performance.now(); while (performance.now() < ran + 700) {}
setTimeout(() => {
  const paint = performance.getEntriesByName('first-contentful-paint')[0];
  document.title = !paint ? 'no paint' : paint.startTime < ran ? 'painted first'
    : 'painted ' + Math.round(paint.startTime - ran) + ' ms after the script began';
}, 300);";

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
        "/" => ("text/html", PAGE),
        "/big.css" => ("text/css", css),
        "/start.js" => {
            // (After the sheet, before its parse is done.)
            std::thread::sleep(Duration::from_millis(30));
            ("text/javascript", SCRIPT)
        }
        _ => ("text/plain", ""),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

#[test]
fn a_first_frame_whose_stylesheet_arrived_goes_before_a_long_script() {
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
    let url = format!("http://127.0.0.1:{port}/");
    let mut out = load_blocking(&r, id, &url, viewport, Duration::from_secs(60));
    assert!(out.complete);
    settle_after_load(
        &r,
        id,
        &mut out,
        Duration::from_millis(1500),
        Duration::from_secs(20),
    );
    assert_eq!(out.title, "painted first");
    let _ = r.shutdown();
}
