//! `EventSource` against a local server-sent events server (std only):
//! the stream is delivered as it arrives (the server holds back the rest
//! of the stream until the page has seen the first event), named events,
//! `id` and `Last-Event-ID` on reconnection, `retry`, `close()` closing
//! the connection, failing the connection on a wrong status or MIME type,
//! CORS (with and without credentials) and an event source in a worker.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

#[derive(Default)]
struct State {
    /// Requests per path.
    hits: Mutex<HashMap<String, usize>>,
    /// Request headers of each request, in order: (path, headers).
    seen: Mutex<Vec<(String, HashMap<String, String>)>>,
    /// The page saw the first event (`/gate` was requested).
    gate: (Mutex<bool>, Condvar),
    /// The connection of the reconnected stream was closed by the client.
    closed: AtomicBool,
    port: AtomicUsize,
}

const STREAM_PAGE: &str = r#"<!doctype html><title>pending</title><script>
const log = [];
const es = new EventSource('/stream');
log.push('rs' + es.readyState);
es.onopen = () => log.push('open' + es.readyState);
es.onmessage = (e) => {
  log.push('m:' + e.data + ':' + e.lastEventId + ':' + (e.origin === location.origin));
  if (e.data === 'a') fetch('/gate');
  if (e.data === 'after') {
    es.close();
    log.push('closed' + es.readyState);
    document.title = 'done ' + log.join(' ');
  }
};
es.addEventListener('named', (e) => log.push('n:' + e.data + ':' + e.lastEventId));
es.onerror = () => log.push('err' + es.readyState);
</script>"#;

const FAIL_PAGE: &str = r#"<!doctype html><title>pending</title><script>
const results = [];
let pending = 3;
for (const u of ['/wrongtype', '/notfound', '/nocontent']) {
  const es = new EventSource(u);
  es.onopen = () => results.push(u + ' open');
  es.onmessage = () => results.push(u + ' message');
  es.onerror = () => {
    results.push(u + ' err' + es.readyState);
    if (--pending === 0) setTimeout(() => { document.title = 'done ' + results.sort().join(' '); }, 700);
  };
}
</script>"#;

const CORS_PAGE: &str = r#"<!doctype html><title>pending</title><script>
const api = 'http://localhost:PORT';
const r = [];
let n = 4;
const fin = () => { if (--n === 0) document.title = 'done ' + r.sort().join(' '); };
const a = new EventSource(api + '/cors-sse');
a.onmessage = (e) => { r.push('cors:' + e.data + ':' + e.origin + ':' + a.withCredentials); a.close(); fin(); };
const b = new EventSource(api + '/plain-sse');
b.onmessage = () => r.push('leak');
b.onerror = () => { r.push('nocors err' + b.readyState); b.close(); fin(); };
const c = new EventSource(api + '/cors-sse', { withCredentials: true });
c.onmessage = () => r.push('leak2');
c.onerror = () => { r.push('nocreds err' + c.readyState); c.close(); fin(); };
const d = new EventSource(api + '/cred-sse', { withCredentials: true });
d.onmessage = (e) => { r.push('cred:' + e.data + ':' + d.withCredentials); d.close(); fin(); };
</script>"#;

const WORKER_PAGE: &str = r#"<!doctype html><title>pending</title><script>
const w = new Worker('/w.js');
w.onmessage = (e) => { document.title = 'done ' + e.data; };
w.onerror = (e) => { document.title = 'done worker error ' + e.message; };
</script>"#;

const WORKER_SCRIPT: &str = r#"
const es = new EventSource('wstream');
es.onmessage = (e) => {
  postMessage([e.data, es instanceof EventTarget, String(es), es.url.endsWith('/wstream'),
    EventSource.CLOSED, typeof EventSource.prototype.close].join(':'));
  es.close();
};
"#;

fn head(stream: &mut TcpStream, status: &str, headers: &[(&str, String)]) -> bool {
    let mut out = format!("HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    stream.write_all(out.as_bytes()).is_ok()
}

fn respond(stream: &mut TcpStream, status: &str, ct: &str, body: &str) {
    if head(
        stream,
        status,
        &[
            ("Content-Type", ct.to_owned()),
            ("Content-Length", body.len().to_string()),
        ],
    ) {
        let _ = stream.write_all(body.as_bytes());
    }
}

fn sse(extra: &[(&str, String)]) -> Vec<(&'static str, String)> {
    let mut h = vec![("Content-Type", "text/event-stream".to_owned())];
    for (k, v) in extra {
        h.push((leak(k), v.clone()));
    }
    h
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

fn handle(mut stream: TcpStream, state: &State) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let n = {
        let mut hits = state.hits.lock().expect("hits");
        let n = hits.entry(path.clone()).or_default();
        *n += 1;
        *n
    };
    state
        .seen
        .lock()
        .expect("seen")
        .push((path.clone(), headers.clone()));
    let port = state.port.load(Ordering::SeqCst);
    let page_origin = format!("http://127.0.0.1:{port}");
    let origin = headers.get("origin").cloned().unwrap_or_default();
    match (method.as_str(), path.as_str()) {
        ("GET", "/stream.html") => respond(&mut stream, "200 OK", "text/html", STREAM_PAGE),
        ("GET", "/fail.html") => respond(&mut stream, "200 OK", "text/html", FAIL_PAGE),
        ("GET", "/cors.html") => respond(
            &mut stream,
            "200 OK",
            "text/html",
            &CORS_PAGE.replace("PORT", &port.to_string()),
        ),
        ("GET", "/worker.html") => respond(&mut stream, "200 OK", "text/html", WORKER_PAGE),
        ("GET", "/w.js") => respond(&mut stream, "200 OK", "text/javascript", WORKER_SCRIPT),
        ("GET", "/gate") => {
            let (lock, cv) = &state.gate;
            *lock.lock().expect("gate") = true;
            cv.notify_all();
            respond(&mut stream, "200 OK", "text/plain", "ok");
        }
        ("GET", "/stream") if n == 1 => {
            if !head(&mut stream, "200 OK", &sse(&[])) {
                return;
            }
            let _ = stream.write_all(b": hello\nretry: 100\ndata: a\n\n");
            // Hold the rest back until the page has seen `a`: a response
            // delivered only when complete would never get there.
            let (lock, cv) = &state.gate;
            let mut open = lock.lock().expect("gate");
            let deadline = Instant::now() + Duration::from_secs(20);
            while !*open && Instant::now() < deadline {
                open = cv
                    .wait_timeout(open, Duration::from_millis(100))
                    .expect("wait")
                    .0;
            }
            drop(open);
            // Mixed line endings, the CR LF split across writes.
            let _ = stream.write_all(b"event: named\r");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(30));
            let _ = stream.write_all(b"\ndata: b\rid: 7\n\n");
            // The end of the stream: the page reconnects.
        }
        ("GET", "/stream") => {
            if !head(&mut stream, "200 OK", &sse(&[])) {
                return;
            }
            let _ = stream.write_all(b"data: after\n\n");
            // Until the client goes away.
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                if stream.write_all(b": ping\n").is_err() || stream.flush().is_err() {
                    state.closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
        ("GET", "/wrongtype") => {
            if head(
                &mut stream,
                "200 OK",
                &[("Content-Type", "text/plain".into())],
            ) {
                let _ = stream.write_all(b"data: x\n\n");
            }
        }
        ("GET", "/notfound") => {
            if head(&mut stream, "404 Not Found", &sse(&[])) {
                let _ = stream.write_all(b"data: x\n\n");
            }
        }
        ("GET", "/nocontent") => {
            let _ = head(&mut stream, "204 No Content", &sse(&[]));
        }
        ("GET", "/cors-sse") => {
            if head(
                &mut stream,
                "200 OK",
                &sse(&[("Access-Control-Allow-Origin", origin)]),
            ) {
                let _ = stream.write_all(b"data: x\n\n");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        ("GET", "/cred-sse") => {
            if head(
                &mut stream,
                "200 OK",
                &sse(&[
                    ("Access-Control-Allow-Origin", page_origin),
                    ("Access-Control-Allow-Credentials", "true".into()),
                ]),
            ) {
                let _ = stream.write_all(b"data: y\n\n");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        ("GET", "/plain-sse") => {
            if head(&mut stream, "200 OK", &sse(&[])) {
                let _ = stream.write_all(b"data: secret\n\n");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        ("GET", "/wstream") => {
            if head(&mut stream, "200 OK", &sse(&[])) {
                let _ = stream.write_all(b"data: hi\n\n");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", ""),
    }
}

fn server() -> (u16, Arc<State>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let state = Arc::new(State::default());
    state.port.store(usize::from(port), Ordering::SeqCst);
    let s = state.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let s = s.clone();
            std::thread::spawn(move || handle(stream, &s));
        }
    });
    (port, state)
}

fn renderer() -> RendererHandle {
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

/// Loads `url` and waits (a minute at most) for a title starting with
/// `done`.
fn run(url: &str) -> (RendererHandle, String) {
    let r = renderer();
    let viewport = Viewport {
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    };
    let out = load_blocking(&r, NavigationId(1), url, viewport, Duration::from_secs(60));
    let mut title = out.title;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !title.starts_with("done") {
        let left = deadline.saturating_duration_since(Instant::now());
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) if !left.is_zero() => {}
            _ => break,
        }
    }
    (r, title)
}

#[test]
fn events_stream_in_and_reconnect_with_the_last_event_id() {
    let (port, state) = server();
    let (r, title) = run(&format!("http://127.0.0.1:{port}/stream.html"));
    assert_eq!(
        title,
        "done rs0 open1 m:a::true n:b:7 err0 open1 m:after:7:true closed2"
    );
    let seen = state.seen.lock().expect("seen").clone();
    let streams: Vec<&HashMap<String, String>> = seen
        .iter()
        .filter(|(p, _)| p == "/stream")
        .map(|(_, h)| h)
        .collect();
    assert_eq!(streams.len(), 2, "{seen:?}");
    assert_eq!(
        streams[0].get("accept").map(String::as_str),
        Some("text/event-stream")
    );
    assert_eq!(
        streams[0].get("cache-control").map(String::as_str),
        Some("no-cache")
    );
    assert_eq!(streams[0].get("last-event-id"), None);
    assert_eq!(
        streams[1].get("last-event-id").map(String::as_str),
        Some("7")
    );
    // close() closed the connection: the server's next write failed.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !state.closed.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        state.closed.load(Ordering::SeqCst),
        "the stream stayed open"
    );
    let _ = r.shutdown();
}

#[test]
fn a_wrong_status_or_mime_type_fails_the_connection_for_good() {
    let (port, state) = server();
    let (r, title) = run(&format!("http://127.0.0.1:{port}/fail.html"));
    assert_eq!(title, "done /nocontent err2 /notfound err2 /wrongtype err2");
    let hits = state.hits.lock().expect("hits").clone();
    for p in ["/wrongtype", "/notfound", "/nocontent"] {
        assert_eq!(hits.get(p), Some(&1), "{p} was requested again: {hits:?}");
    }
    let _ = r.shutdown();
}

#[test]
fn cross_origin_streams_need_cors() {
    let (port, _state) = server();
    let (r, title) = run(&format!("http://127.0.0.1:{port}/cors.html"));
    assert_eq!(
        title,
        format!("done cors:x:http://localhost:{port}:false cred:y:true nocors err2 nocreds err2")
    );
    let _ = r.shutdown();
}

#[test]
fn workers_have_event_sources() {
    let (port, _state) = server();
    let (r, title) = run(&format!("http://127.0.0.1:{port}/worker.html"));
    assert_eq!(title, "done hi:true:[object EventSource]:true:2:function");
    let _ = r.shutdown();
}
