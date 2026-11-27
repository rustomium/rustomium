//! `WebSocket` in a real renderer, against a small local server (std only)
//! that serves the pages over HTTP and speaks RFC 6455 on upgrade
//! requests: text and binary messages both ways, `binaryType`, the
//! closing handshake with a code and reason, subprotocol negotiation, a
//! server-initiated close, a refused connection (`error` then `close`
//! 1006), the constructor's exceptions and a dedicated worker using a
//! WebSocket.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::websocket::{FrameDecoder, Opcode, accept_key, encode_frame, parse_close};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 300.0,
    scale: 1.0,
    dark: false,
};

const PAGE: &str = r#"<!doctype html><title>pending</title><script>
const base = 'ws://' + location.host;
const log = [];
const steps = [];
const finish = () => { document.title = 'done: ' + log.join(' | '); };
function next() { const s = steps.shift(); if (s) s(); else finish(); }

// Exceptions of the constructor and close().
try { new WebSocket('ftp://x/'); } catch (e) { log.push('scheme ' + e.name); }
try { new WebSocket(base + '/#frag'); } catch (e) { log.push('fragment ' + e.name); }
try { new WebSocket(base + '/', ['a', 'a']); } catch (e) { log.push('dup ' + e.name); }
try { new WebSocket(base + '/', 'bad token'); } catch (e) { log.push('token ' + e.name); }

steps.push(() => {
  const ws = new WebSocket(base + '/echo');
  log.push('url ' + ws.url + ' state ' + ws.readyState + ' ' + WebSocket.CONNECTING + ws.OPEN);
  try { ws.send('early'); } catch (e) { log.push('early ' + e.name); }
  ws.binaryType = 'arraybuffer';
  const got = [];
  ws.onopen = () => {
    log.push('open ' + ws.readyState + ' protocol [' + ws.protocol + ']');
    try { ws.close(1001); } catch (e) { log.push('code ' + e.name); }
    try { ws.close(1000, 'x'.repeat(124)); } catch (e) { log.push('reason ' + e.name); }
    ws.send('hello');
    ws.send(new Uint8Array([1, 2, 3]));
    ws.send(new Blob(['blob!']));
    ws.send('after blob');
    log.push('buffered ' + ws.bufferedAmount);
  };
  ws.addEventListener('message', (e) => {
    got.push(typeof e.data === 'string' ? e.data : '[' + new Uint8Array(e.data).join(',') + ']');
    if (got.length === 1) log.push('origin ' + (e.origin === base) + ' ' + (e instanceof MessageEvent));
    if (got.length === 4) {
      log.push('echo ' + got.join(' '));
      ws.close(4000, 'bye');
      log.push('closing ' + ws.readyState);
    }
  });
  ws.onclose = (e) => {
    log.push('close ' + e.code + ' ' + e.reason + ' ' + e.wasClean + ' ' + (e instanceof CloseEvent) + ' ' + ws.readyState + ' buffered ' + ws.bufferedAmount);
    next();
  };
});

steps.push(() => {
  const ws = new WebSocket(base + '/proto', ['superchat', 'chat']);
  ws.onopen = () => { log.push('protocol ' + ws.protocol); ws.close(); };
  ws.onclose = (e) => { log.push('proto close ' + e.code); next(); };
});

steps.push(() => {
  const ws = new WebSocket(base + '/server-close');
  ws.onclose = (e) => { log.push('server close ' + e.code + ' ' + e.reason + ' ' + e.wasClean); next(); };
});

steps.push(() => {
  // Blob messages by default.
  const ws = new WebSocket(base + '/echo');
  ws.onopen = () => ws.send(new Uint8Array([9, 8]));
  ws.onmessage = (e) => {
    e.data.arrayBuffer().then((b) => {
      log.push('blob ' + (e.data instanceof Blob) + ' ' + new Uint8Array(b).join(','));
      ws.close();
      next();
    });
  };
});

steps.push(() => {
  const ws = new WebSocket('ws://127.0.0.1:REFUSED/');
  const events = [];
  ws.onerror = (e) => events.push('error');
  ws.onclose = (e) => { events.push('close ' + e.code + ' ' + e.wasClean); log.push('refused ' + events.join(' ')); next(); };
});

steps.push(() => {
  const w = new Worker('/worker.js');
  w.onmessage = (e) => { log.push('worker ' + e.data); next(); };
});

next();
</script>"#;

const WORKER: &str = r#"
const ws = new WebSocket('ws://' + location.host + '/echo');
ws.onopen = () => ws.send('from worker');
ws.onmessage = (e) => { postMessage(e.data + ' ' + (typeof CloseEvent)); ws.close(); };
"#;

/// Reads the request head; returns the path and the headers.
fn read_head(stream: &mut TcpStream) -> (String, HashMap<String, String>) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut b).unwrap_or(0) == 0 {
            break;
        }
        head.push(b[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let path = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or("/")
        .to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    (path, headers)
}

fn send(stream: &mut TcpStream, opcode: Opcode, payload: &[u8]) {
    let mut out = Vec::new();
    encode_frame(&mut out, true, opcode, payload, None);
    let _ = stream.write_all(&out);
}

fn serve(mut stream: TcpStream, refused: u16) {
    let (path, headers) = read_head(&mut stream);
    if headers.get("upgrade").map(String::as_str) != Some("websocket") {
        let (ct, body) = match path.as_str() {
            "/page.html" => ("text/html", PAGE.replace("REFUSED", &refused.to_string())),
            "/worker.js" => ("text/javascript", WORKER.to_owned()),
            _ => ("text/plain", String::new()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    let key = headers
        .get("sec-websocket-key")
        .cloned()
        .unwrap_or_default();
    let mut extra = String::new();
    if path == "/proto"
        && let Some(offered) = headers.get("sec-websocket-protocol")
        && offered.split(',').any(|p| p.trim() == "chat")
    {
        extra = "Sec-WebSocket-Protocol: chat\r\n".into();
    }
    let _ = write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{extra}\r\n",
        accept_key(&key)
    );
    if path == "/server-close" {
        send(
            &mut stream,
            Opcode::Close,
            &[&4002u16.to_be_bytes()[..], b"server says bye"].concat(),
        );
    }
    let mut decoder = FrameDecoder::for_server();
    let mut buf = [0u8; 65536];
    loop {
        let frame = match decoder.next_frame() {
            Ok(Some(f)) => f,
            Ok(None) => match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    decoder.push(&buf[..n]);
                    continue;
                }
            },
            Err(_) => return,
        };
        match frame.opcode {
            Opcode::Text | Opcode::Binary => send(&mut stream, frame.opcode, &frame.payload),
            Opcode::Close => {
                if path != "/server-close" {
                    let (code, reason) =
                        parse_close(&frame.payload).unwrap_or((1005, String::new()));
                    let mut p = Vec::new();
                    if code != 1005 {
                        p = code.to_be_bytes().to_vec();
                        p.extend_from_slice(format!("echo {reason}").as_bytes());
                    }
                    send(&mut stream, Opcode::Close, &p);
                }
                return;
            }
            _ => {}
        }
    }
}

/// Waits for a title starting with `done: `.
fn wait_for_done(r: &RendererHandle, title: String) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut title = title;
    while !title.starts_with("done: ") {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; title: {title}");
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left) {
            title = t;
        }
    }
    title
}

#[test]
fn websockets_in_pages_and_workers() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let refused = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream, refused));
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
    let out = load_blocking(
        &r,
        NavigationId(1),
        &format!("http://127.0.0.1:{port}/page.html"),
        VIEWPORT,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    let title = wait_for_done(&r, out.title);
    let log: Vec<&str> = title["done: ".len()..].split(" | ").collect();
    let base = format!("ws://127.0.0.1:{port}");
    let expected = [
        "scheme SyntaxError".to_owned(),
        "fragment SyntaxError".into(),
        "dup SyntaxError".into(),
        "token SyntaxError".into(),
        format!("url {base}/echo state 0 01"),
        "early InvalidStateError".into(),
        "open 1 protocol []".into(),
        "code InvalidAccessError".into(),
        "reason SyntaxError".into(),
        "buffered 23".into(),
        "origin true true".into(),
        "echo hello [1,2,3] [98,108,111,98,33] after blob".into(),
        "closing 2".into(),
        "close 4000 echo bye true true 3 buffered 0".into(),
        "protocol chat".into(),
        "proto close 1005".into(),
        "server close 4002 server says bye true".into(),
        "blob true 9,8".into(),
        "refused error close 1006 false".into(),
        "worker from worker function".into(),
    ];
    assert_eq!(log, expected, "{title}");
    let _ = r.shutdown();
}
