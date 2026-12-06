//! `fetch()` response bodies as streams fed by the network as it delivers
//! them, against a local HTTP server (std only): the first chunk is
//! readable before the server sends the rest (in windows and workers);
//! `text()` / `json()` still read whole bodies; `bodyUsed` / `locked`;
//! aborting with an `AbortSignal` and `reader.cancel()` mid-stream close the
//! connection; a page that stops reading stops the transfer (flow
//! control) instead of buffering the body.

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
    /// Gates opened by the page (`/open?name`).
    gates: (Mutex<Vec<String>>, Condvar),
    /// Streams whose client went away (by path).
    closed: Mutex<Vec<String>>,
    /// Bytes `/big` managed to write.
    big_written: AtomicUsize,
    big_done: AtomicBool,
}

impl State {
    fn wait_gate(&self, name: &str) {
        let (lock, cv) = &self.gates;
        let mut open = lock.lock().expect("gates");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !open.iter().any(|g| g == name) && Instant::now() < deadline {
            open = cv
                .wait_timeout(open, Duration::from_millis(50))
                .expect("wait")
                .0;
        }
    }

    fn closed(&self, path: &str) -> bool {
        self.closed
            .lock()
            .expect("closed")
            .iter()
            .any(|p| p == path)
    }
}

const PAGE: &str = r#"<!doctype html><title>pending</title><script>
const out = {};
const dec = new TextDecoder();
const tasks = [];

// The first chunk before the rest exists; bodyUsed and locked.
tasks.push((async () => {
  const r = await fetch('/chunks?a');
  const reader = r.body.getReader();
  const states = [r.bodyUsed, r.body.locked];
  let text = '';
  const first = await reader.read();
  text += dec.decode(first.value);
  states.push(r.bodyUsed);
  let consumed = 'no';
  try { await r.text(); } catch (e) { consumed = e.name; }
  fetch('/open?a');
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    text += dec.decode(value);
  }
  out.chunks = text + ' ' + states.join(',') + ' ' + consumed;
})());

// Whole bodies.
tasks.push((async () => {
  const r = await fetch('/json');
  const j = await r.json();
  let again = 'no';
  try { await r.text(); } catch (e) { again = e.name; }
  out.json = j.a + ' ' + r.bodyUsed + ' ' + again + ' ' + (r.body !== null);
  const t = await (await fetch('/chunks?b-auto')).text();
  out.text = t;
  const c = (await fetch('/json')).clone();
  out.clone = (await c.text()).length;
})());

// AbortSignal mid-stream.
tasks.push((async () => {
  const ac = new AbortController();
  const r = await fetch('/endless?abort', { signal: ac.signal });
  const reader = r.body.getReader();
  await reader.read();
  ac.abort();
  try { await reader.read(); out.abort = 'read after abort'; } catch (e) { out.abort = e.name; }
})());

// reader.cancel() mid-stream.
tasks.push((async () => {
  const r = await fetch('/endless?cancel');
  const reader = r.body.getReader();
  await reader.read();
  await reader.cancel();
  out.cancel = 'cancelled';
})());

// Backpressure: read one chunk of a large body, then stop reading.
tasks.push((async () => {
  const r = await fetch('/big');
  window.bigReader = r.body.getReader();
  const { value } = await bigReader.read();
  out.big = value.length > 0;
})());

// A worker.
tasks.push(new Promise((resolve) => {
  const w = new Worker('/w.js');
  w.onmessage = (e) => { out.worker = e.data; resolve(); };
  w.onerror = (e) => { out.worker = 'error ' + e.message; resolve(); };
}));

Promise.allSettled(tasks).then((rs) => {
  rs.forEach((r, i) => { if (r.status === 'rejected') out['task' + i] = String(r.reason); });
  document.title = 'done ' + JSON.stringify(out);
});
</script>"#;

const WORKER: &str = r"
(async () => {
  const r = await fetch('/chunks?w');
  const reader = r.body.getReader();
  const dec = new TextDecoder();
  let text = dec.decode((await reader.read()).value);
  fetch('/open?w');
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    text += dec.decode(value);
  }
  postMessage(text);
})();
";

fn respond(stream: &mut TcpStream, ct: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A chunked response head.
fn chunked_head(stream: &mut TcpStream) -> bool {
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\n\r\n",
        )
        .is_ok()
}

fn chunk(stream: &mut TcpStream, data: &[u8]) -> bool {
    let ok = stream
        .write_all(format!("{:x}\r\n", data.len()).as_bytes())
        .and_then(|()| stream.write_all(data))
        .and_then(|()| stream.write_all(b"\r\n"))
        .and_then(|()| stream.flush());
    ok.is_ok()
}

fn handle(mut stream: TcpStream, state: &State) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    match path {
        "/page.html" => respond(&mut stream, "text/html", PAGE),
        "/w.js" => respond(&mut stream, "text/javascript", WORKER),
        "/json" => respond(&mut stream, "application/json", r#"{"a":"ok"}"#),
        "/open" => {
            let (lock, cv) = &state.gates;
            lock.lock().expect("gates").push(query.to_owned());
            cv.notify_all();
            respond(&mut stream, "text/plain", "ok");
        }
        "/chunks" => {
            if !chunked_head(&mut stream) || !chunk(&mut stream, b"first|") {
                return;
            }
            // `-auto` streams do not wait for the page.
            if !query.ends_with("-auto") {
                state.wait_gate(query);
            }
            std::thread::sleep(Duration::from_millis(20));
            let _ = chunk(&mut stream, b"rest") && chunk(&mut stream, b"");
        }
        "/endless" => {
            if !chunked_head(&mut stream) {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                if !chunk(&mut stream, b"tick\n") {
                    state
                        .closed
                        .lock()
                        .expect("closed")
                        .push(format!("/endless?{query}"));
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        "/big" => {
            if !chunked_head(&mut stream) {
                return;
            }
            let block = vec![b'x'; 64 * 1024];
            // 64 MiB unless the client stops reading.
            for _ in 0..1024 {
                if !chunk(&mut stream, &block) {
                    break;
                }
                state.big_written.fetch_add(block.len(), Ordering::SeqCst);
            }
            state.big_done.store(true, Ordering::SeqCst);
        }
        _ => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    }
}

fn server() -> (u16, Arc<State>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let state = Arc::new(State::default());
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

#[test]
fn response_bodies_stream_with_flow_control_abort_and_cancel() {
    let (port, state) = server();
    let r = renderer();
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
    let json = title.strip_prefix("done ").unwrap_or(&title);
    let mut got: HashMap<String, String> = HashMap::new();
    for part in json
        .trim_matches(|c| c == '{' || c == '}')
        .split(",\"")
        .map(|p| p.trim_start_matches('"'))
    {
        if let Some((k, v)) = part.split_once("\":") {
            got.insert(k.to_owned(), v.trim_matches('"').to_owned());
        }
    }
    let want = [
        ("chunks", "first|rest false,true,true TypeError"),
        ("json", "ok true TypeError true"),
        ("text", "first|rest"),
        ("clone", "10"),
        ("abort", "AbortError"),
        ("cancel", "cancelled"),
        ("big", "true"),
        ("worker", "first|rest"),
    ];
    for (k, v) in want {
        assert_eq!(got.get(k).map(String::as_str), Some(v), "{k} in {title}");
    }
    // Aborting and cancelling closed the connections.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(state.closed("/endless?abort") && state.closed("/endless?cancel"))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(state.closed("/endless?abort"), "abort left the stream open");
    assert!(
        state.closed("/endless?cancel"),
        "cancel left the stream open"
    );
    // The page read one chunk of `/big` and stopped: the transfer stops
    // after the flow control window (and the socket buffers), far from the
    // 64 MiB the server would send.
    std::thread::sleep(Duration::from_secs(2));
    let written = state.big_written.load(Ordering::SeqCst);
    eprintln!("/big: {written} bytes sent while the page did not read");
    assert!(
        !state.big_done.load(Ordering::SeqCst) && written < 32 * 1024 * 1024,
        "{written} bytes of /big were sent"
    );
    let _ = r.shutdown();
}
