//! `fetch()` across origins from a page served over HTTP: the network
//! service sends the CORS preflight and enforces the CORS check. A small
//! local HTTP/1.1 server (std only) serves the page from `127.0.0.1` and
//! the API from `localhost` (another origin of the same server).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const PAGE: &str = r#"<!doctype html><title>pending</title><script>
  const api = 'http://localhost:PORT';
  const results = [];
  const done = (r) => { results.push(r); if (results.length === 4) document.title = results.join(' | '); };
  fetch(api + '/api', { method: 'PUT', headers: { 'X-Token': 't' }, body: 'x' })
    .then((r) => r.text().then((t) => done('put ' + r.status + ' ' + r.type + ' ' + t + ' ' + r.headers.get('x-hidden'))))
    .catch((e) => done('put failed ' + e.name));
  fetch(api + '/plain').then(() => done('plain allowed?!'), (e) => done('plain blocked ' + e.name));
  fetch(api + '/plain', { mode: 'no-cors' }).then((r) => r.text().then((t) => done('no-cors ' + r.type + ' ' + r.status + ' [' + t + ']')));
  const x = new XMLHttpRequest();
  x.open('PUT', api + '/deny');
  x.setRequestHeader('X-Token', 't');
  x.onload = () => done('xhr allowed?!');
  x.onerror = () => done('xhr blocked');
  x.send('x');
</script>"#;

fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &str) {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    let _ = stream.write_all(out.as_bytes());
}

fn handle(mut stream: TcpStream, port: u16, preflights: &AtomicUsize) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut origin = String::new();
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap_or((&h, ""));
        match k.trim().to_ascii_lowercase().as_str() {
            "origin" => origin = v.trim().to_owned(),
            "content-length" => length = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    let mut body = vec![0; length.min(4096)];
    let _ = reader.read_exact(&mut body);
    let page_origin = format!("http://127.0.0.1:{port}");
    let ct = ("Content-Type", "text/html".to_owned());
    match (method.as_str(), path.as_str()) {
        ("GET", "/page.html") => respond(
            &mut stream,
            "200 OK",
            &[ct],
            &PAGE.replace("PORT", &port.to_string()),
        ),
        ("OPTIONS", "/api") => {
            preflights.fetch_add(1, Ordering::SeqCst);
            respond(
                &mut stream,
                "204 No Content",
                &[
                    ("Access-Control-Allow-Origin", page_origin),
                    ("Access-Control-Allow-Methods", "PUT".into()),
                    ("Access-Control-Allow-Headers", "x-token".into()),
                ],
                "",
            );
        }
        ("PUT", "/api") => respond(
            &mut stream,
            "200 OK",
            &[
                ("Access-Control-Allow-Origin", origin),
                ("X-Hidden", "secret".into()),
                ("Content-Type", "text/plain".into()),
            ],
            "done",
        ),
        ("OPTIONS", "/deny") => {
            preflights.fetch_add(1, Ordering::SeqCst);
            respond(
                &mut stream,
                "204 No Content",
                &[("Access-Control-Allow-Origin", "*".into())],
                "",
            );
        }
        (_, "/plain" | "/deny") => respond(
            &mut stream,
            "200 OK",
            &[("Content-Type", "text/plain".into())],
            "secret",
        ),
        _ => respond(&mut stream, "404 Not Found", &[], ""),
    }
}

/// `title`, or the first title after it for which `done` holds (a minute
/// at most).
fn title_once(r: &RendererHandle, mut title: String, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done(&title) {
        let left = deadline.saturating_duration_since(Instant::now());
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) if !left.is_zero() => {}
            _ => break,
        }
    }
    title
}

#[test]
fn fetch_and_xhr_use_cors_preflights_enforced_by_the_network_service() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let preflights = Arc::new(AtomicUsize::new(0));
    let counter = preflights.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let c = counter.clone();
            std::thread::spawn(move || handle(stream, port, &c));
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
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    };
    let out = load_blocking(
        &r,
        NavigationId(1),
        &format!("http://127.0.0.1:{port}/page.html"),
        viewport,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    // The results may come after the load is reported complete (a second
    // after the load event, see `Document::is_complete`).
    let title = title_once(&r, out.title, |t| t != "pending");
    let mut results: Vec<&str> = title.split(" | ").collect();
    results.sort_unstable();
    assert_eq!(
        results,
        [
            "no-cors opaque 0 []",
            "plain blocked TypeError",
            "put 200 cors done null",
            "xhr blocked",
        ],
        "{title}"
    );
    assert_eq!(preflights.load(Ordering::SeqCst), 2);
    let _ = r.shutdown();
}
