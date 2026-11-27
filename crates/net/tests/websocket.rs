//! WebSockets in the network service against a small hand-written RFC 6455
//! server: text and binary messages both ways, the closing handshake with
//! a code and reason, subprotocol negotiation, server-initiated close,
//! failures (refused connection, bad handshake, protocol errors), the site
//! lock's `Origin`, cookies, mixed content and receive backpressure.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use rustomium_net::websocket::{FrameDecoder, Opcode, accept_key, encode_frame, parse_close};
use rustomium_net::{
    NetClient, NetConfig, SiteLock, WebSocketEvent, WebSocketMessage, WebSocketRequest,
};

const WAIT: Duration = Duration::from_secs(10);

struct Peer {
    stream: TcpStream,
    decoder: FrameDecoder,
}

impl Peer {
    fn send(&mut self, opcode: Opcode, payload: &[u8]) {
        let mut out = Vec::new();
        encode_frame(&mut out, true, opcode, payload, None);
        let _ = self.stream.write_all(&out);
    }

    /// The next frame from the client (`None` at EOF).
    fn frame(&mut self) -> Option<rustomium_net::websocket::Frame> {
        let mut buf = [0u8; 65536];
        loop {
            match self.decoder.next_frame() {
                Ok(Some(f)) => return Some(f),
                Ok(None) => {}
                Err(e) => panic!("bad client frame: {e}"),
            }
            match self.stream.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.decoder.push(&buf[..n]),
            }
        }
    }
}

/// Reads the request head; returns the path and the headers (lower-case
/// names).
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

fn accept(stream: &mut TcpStream, headers: &HashMap<String, String>, extra: &str) {
    let key = headers
        .get("sec-websocket-key")
        .cloned()
        .unwrap_or_default();
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{extra}\r\n",
        accept_key(&key)
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn serve(mut stream: TcpStream) {
    let (path, headers) = read_head(&mut stream);
    let h = |n: &str| headers.get(n).cloned().unwrap_or_else(|| "-".into());
    match path.as_str() {
        "/404" => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        "/bad-accept" => {
            let _ = stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: nope\r\n\r\n",
            );
            return;
        }
        "/proto" => {
            let offered = h("sec-websocket-protocol");
            let pick = offered
                .split(',')
                .map(str::trim)
                .find(|p| *p == "chat")
                .map(|p| format!("Sec-WebSocket-Protocol: {p}\r\n"))
                .unwrap_or_default();
            accept(&mut stream, &headers, &pick);
        }
        "/cookie" => accept(&mut stream, &headers, "Set-Cookie: ws=1; Path=/\r\n"),
        _ => accept(&mut stream, &headers, ""),
    }
    let mut peer = Peer {
        stream,
        decoder: FrameDecoder::for_server(),
    };
    match path.as_str() {
        "/headers" => {
            let info = format!(
                "origin={} cookie={} version={} upgrade={}",
                h("origin"),
                h("cookie"),
                h("sec-websocket-version"),
                h("upgrade")
            );
            peer.send(Opcode::Text, info.as_bytes());
        }
        "/server-close" => {
            let mut p = 4001u16.to_be_bytes().to_vec();
            p.extend_from_slice(b"bye");
            peer.send(Opcode::Close, &p);
            // The client answers with a close frame.
            if let Some(f) = peer.frame() {
                assert_eq!(f.opcode, Opcode::Close);
            }
            return;
        }
        "/drop" => return,
        "/masked" => {
            // A masked frame from a server is a protocol error.
            let mut out = Vec::new();
            encode_frame(&mut out, true, Opcode::Text, b"x", Some([1, 2, 3, 4]));
            let _ = peer.stream.write_all(&out);
        }
        "/ping" => peer.send(Opcode::Ping, b"are you there"),
        "/flood" => {
            // 64 MiB in 1 MiB messages, as fast as the socket allows.
            let chunk = vec![7u8; 1 << 20];
            for _ in 0..64 {
                let mut out = Vec::new();
                encode_frame(&mut out, true, Opcode::Binary, &chunk, None);
                if peer.stream.write_all(&out).is_err() {
                    return;
                }
            }
        }
        _ => {}
    }
    // Echo until the client closes.
    while let Some(f) = peer.frame() {
        match f.opcode {
            Opcode::Text | Opcode::Binary => {
                let payload = f.payload;
                if path == "/fragments" {
                    // Echo in three fragments with a ping between them.
                    let mut out = Vec::new();
                    let (a, rest) = payload.split_at(payload.len() / 3);
                    let (b, c) = rest.split_at(rest.len() / 2);
                    encode_frame(&mut out, false, f.opcode, a, None);
                    encode_frame(&mut out, true, Opcode::Ping, b"", None);
                    encode_frame(&mut out, false, Opcode::Continuation, b, None);
                    encode_frame(&mut out, true, Opcode::Continuation, c, None);
                    let _ = peer.stream.write_all(&out);
                } else {
                    peer.send(f.opcode, &payload);
                }
            }
            Opcode::Pong => peer.send(Opcode::Text, &[b"pong:", &f.payload[..]].concat()),
            Opcode::Close => {
                let (code, reason) = parse_close(&f.payload).unwrap();
                let mut p = Vec::new();
                if code != 1005 {
                    p = code.to_be_bytes().to_vec();
                    p.extend_from_slice(format!("echo {reason}").as_bytes());
                }
                peer.send(Opcode::Close, &p);
                return;
            }
            _ => {}
        }
    }
}

fn server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    addr
}

struct Socket {
    handle: rustomium_net::WebSocketHandle,
    events: mpsc::Receiver<WebSocketEvent>,
}

impl Socket {
    fn next(&self) -> WebSocketEvent {
        self.events.recv_timeout(WAIT).expect("a WebSocket event")
    }

    fn opened(&self) -> String {
        match self.next() {
            WebSocketEvent::Opened { protocol, .. } => protocol,
            other => panic!("expected Opened, got {other:?}"),
        }
    }

    /// The next message (skipping `Sent`).
    fn message(&self) -> WebSocketMessage {
        loop {
            match self.next() {
                WebSocketEvent::Sent(_) => {}
                WebSocketEvent::Message(m) => {
                    self.handle.grant_credit(m.len() as u64);
                    return m;
                }
                other => panic!("expected a message, got {other:?}"),
            }
        }
    }

    /// The close event (skipping `Sent`).
    fn closed(&self) -> (u16, String, bool, Option<String>) {
        loop {
            match self.next() {
                WebSocketEvent::Sent(_)
                | WebSocketEvent::Message(_)
                | WebSocketEvent::Opened { .. } => {}
                WebSocketEvent::Closed {
                    code,
                    reason,
                    clean,
                    error,
                } => return (code, reason, clean, error),
            }
        }
    }
}

fn open(client: &NetClient, url: &str, protocols: &[&str], origin: Option<&str>) -> Socket {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let handle = client.open_websocket(
        WebSocketRequest {
            url: url.to_owned(),
            protocols: protocols.iter().map(|p| (*p).to_owned()).collect(),
            origin: origin.map(str::to_owned),
        },
        std::sync::Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }),
    );
    Socket { handle, events: rx }
}

fn text(s: &str) -> WebSocketMessage {
    WebSocketMessage::Text(s.to_owned())
}

#[test]
fn messages_both_ways_and_the_closing_handshake() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let s = open(&client, &format!("ws://{addr}/echo"), &[], None);
    assert_eq!(s.opened(), "");
    s.handle.send(text("hello"));
    assert_eq!(s.message(), text("hello"));
    let binary = WebSocketMessage::Binary((0..=255u8).cycle().take(70_000).collect());
    s.handle.send(binary.clone());
    assert_eq!(s.message(), binary);
    s.handle.send(text(""));
    assert_eq!(s.message(), text(""));
    s.handle.close(Some(4000), "done");
    assert_eq!(s.closed(), (4000, "echo done".into(), true, None));

    // Without a code the server's answer has none either: 1005.
    let s = open(&client, &format!("ws://{addr}/echo"), &[], None);
    s.opened();
    s.handle.close(None, "");
    assert_eq!(s.closed(), (1005, String::new(), true, None));
    client.shutdown();
}

#[test]
fn fragments_pings_and_sent_reports() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let s = open(&client, &format!("ws://{addr}/fragments"), &[], None);
    s.opened();
    let long = "héllo wörld ".repeat(100);
    s.handle.send(text(&long));
    // The send is reported before the echo arrives.
    match s.next() {
        WebSocketEvent::Sent(n) => assert_eq!(n, long.len() as u64),
        other => panic!("expected Sent, got {other:?}"),
    }
    assert_eq!(s.message(), text(&long));
    s.handle.close(Some(1000), "");

    // The service answers pings itself.
    let s = open(&client, &format!("ws://{addr}/ping"), &[], None);
    s.opened();
    assert_eq!(s.message(), text("pong:are you there"));
    client.shutdown();
}

#[test]
fn subprotocol_negotiation() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let s = open(
        &client,
        &format!("ws://{addr}/proto"),
        &["superchat", "chat"],
        None,
    );
    assert_eq!(s.opened(), "chat");
    // Offering protocols the server does not pick fails the connection.
    let s = open(&client, &format!("ws://{addr}/proto"), &["other"], None);
    let (code, _, clean, error) = s.closed();
    assert_eq!((code, clean), (1006, false));
    assert!(error.unwrap().contains("Sec-WebSocket-Protocol"));
    client.shutdown();
}

#[test]
fn server_initiated_close() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let s = open(&client, &format!("ws://{addr}/server-close"), &[], None);
    s.opened();
    assert_eq!(s.closed(), (4001, "bye".into(), true, None));
    // A server that drops the connection without a close frame: 1006 with
    // an error.
    let s = open(&client, &format!("ws://{addr}/drop"), &[], None);
    s.opened();
    let (code, _, clean, error) = s.closed();
    assert_eq!((code, clean), (1006, false));
    assert!(error.is_some());
    client.shutdown();
}

#[test]
fn failures() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    // Connection refused.
    let refused = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    for url in [
        format!("ws://{refused}/"),
        format!("ws://{addr}/404"),
        format!("ws://{addr}/bad-accept"),
        format!("ws://{addr}/masked"),
        // A bad port is refused before connecting.
        "ws://127.0.0.1:6667/".to_owned(),
    ] {
        let s = open(&client, &url, &[], None);
        let (code, _, clean, error) = s.closed();
        assert_eq!((code, clean), (1006, false), "{url}");
        assert!(error.is_some(), "{url}");
    }
    let s = open(&client, &format!("ws://{addr}/404"), &[], None);
    assert!(s.closed().3.unwrap().contains("404"));
    // Invalid requests fail without reaching the service.
    let s = open(&client, "http://example.com/", &[], None);
    assert!(s.closed().3.is_some());
    let s = open(&client, &format!("ws://{addr}/"), &["a", "a"], None);
    assert!(s.closed().3.is_some());
    // Closing while connecting fails the connection.
    let s = open(&client, &format!("ws://{refused}/"), &[], None);
    s.handle.close(Some(1000), "");
    assert_eq!(s.closed().0, 1006);
    client.shutdown();
}

#[test]
fn origin_and_cookies_follow_the_site_lock() {
    let addr = server();
    let control = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let site = format!("http://127.0.0.1:{}", addr.port());
    // Sockets hold their client: end them all before the shutdown.
    {
        let (_, renderer) = control.connect(SiteLock::for_url_str(&site)).unwrap();
        // A cookie for the site (set over HTTP by a WebSocket handshake).
        let s = open(&renderer, &format!("ws://{addr}/cookie"), &[], Some(&site));
        s.opened();
        s.handle.close(Some(1000), "");
        s.closed();
        let s = open(&renderer, &format!("ws://{addr}/headers"), &[], Some(&site));
        s.opened();
        assert_eq!(
            s.message(),
            text(&format!(
                "origin={site} cookie=ws=1 version=13 upgrade=websocket"
            ))
        );
        // Without an origin: null.
        let s = open(&renderer, &format!("ws://{addr}/headers"), &[], None);
        s.opened();
        assert_eq!(
            s.message(),
            text("origin=null cookie=ws=1 version=13 upgrade=websocket")
        );
        // Another site's renderer gets no cookies for this server
        // (third-party), and its client replaces a foreign origin with null.
        let other_lock = SiteLock::for_url_str("http://other.test/");
        let (_, other) = control.connect(other_lock.clone()).unwrap();
        other.set_site_lock(other_lock.clone());
        let s = open(&other, &format!("ws://{addr}/headers"), &[], Some(&site));
        s.opened();
        assert_eq!(
            s.message(),
            text("origin=null cookie=- version=13 upgrade=websocket")
        );
        // A renderer that claims a foreign origin anyway broke its lock: the
        // socket fails and the service closes the connection with a violation.
        let (evil_id, evil) = control.connect(other_lock).unwrap();
        let (vtx, vrx) = mpsc::channel();
        control.watch_connection(
            evil_id,
            Box::new(move |v| {
                let _ = vtx.send(v);
            }),
        );
        let s = open(&evil, &format!("ws://{addr}/headers"), &[], Some(&site));
        assert!(s.closed().3.unwrap().contains("site lock"));
        assert!(
            vrx.recv_timeout(WAIT)
                .unwrap()
                .unwrap()
                .contains("site lock")
        );
        // ws: from a renderer locked to an https: site is mixed content.
        let (_, secure) = control
            .connect(SiteLock::for_url_str("https://secure.test/"))
            .unwrap();
        let s = open(&secure, &format!("ws://{addr}/echo"), &[], None);
        assert!(s.closed().3.unwrap().contains("insecure"));
    }
    control.shutdown();
}

#[test]
fn receiving_waits_for_credit() {
    let addr = server();
    let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let s = open(&client, &format!("ws://{addr}/flood"), &[], None);
    s.opened();
    // Without credit the service stops after its receive window (8 MiB,
    // plus at most one message).
    let mut received = match s.next() {
        WebSocketEvent::Message(m) => m.len(),
        other => panic!("{other:?}"),
    };
    while let Ok(WebSocketEvent::Message(m)) = s.events.recv_timeout(Duration::from_millis(1000)) {
        received += m.len();
    }
    assert!(received <= (8 << 20) + (1 << 20), "{received}");
    // Granting credit lets the rest come.
    s.handle.grant_credit(received as u64);
    let mut more = 0usize;
    while more < (64 << 20) - received {
        match s.events.recv_timeout(WAIT).expect("more messages") {
            WebSocketEvent::Message(m) => {
                more += m.len();
                s.handle.grant_credit(m.len() as u64);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(received + more, 64 << 20);
    client.shutdown();
}
