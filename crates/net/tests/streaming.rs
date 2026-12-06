//! Streamed fetches (`NetClient::start_streaming`): body chunks reach the
//! sink as the server sends them, a long-lived stream outlives the body
//! idle timeout, and dropping the stream closes the connection.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{FetchEvent, FetchRequest, NetClient, NetConfig, NetError};

/// A server whose response body is `first`, then (after `gate` is
/// signalled or `pause` passed) `rest` chunks, one per `pause`, until the
/// client goes away (`closed` is set then).
struct Server {
    addr: SocketAddr,
    gate: mpsc::Sender<()>,
    closed: Arc<AtomicBool>,
}

fn server(pause: Duration, wait_for_gate: bool) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (gate, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let closed = Arc::new(AtomicBool::new(false));
    let c = closed.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let gate_rx = gate_rx.clone();
            let closed = c.clone();
            std::thread::spawn(move || serve(stream, pause, wait_for_gate, &gate_rx, &closed));
        }
    });
    Server { addr, gate, closed }
}

fn serve(
    mut stream: TcpStream,
    pause: Duration,
    wait_for_gate: bool,
    gate: &Mutex<mpsc::Receiver<()>>,
    closed: &AtomicBool,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
    }
    let head =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
    let chunk = |s: &mut TcpStream, data: &str| {
        s.write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())
            .and_then(|()| s.flush())
    };
    if stream.write_all(head.as_bytes()).is_err() || chunk(&mut stream, "first\n").is_err() {
        return;
    }
    if wait_for_gate {
        let _ = gate
            .lock()
            .expect("gate")
            .recv_timeout(Duration::from_secs(20));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        std::thread::sleep(pause);
        if chunk(&mut stream, "more\n").is_err() {
            closed.store(true, Ordering::SeqCst);
            return;
        }
    }
}

fn client(config: NetConfig) -> NetClient {
    NetClient::launch_in_process(config).expect("net")
}

/// Collects a stream's events.
fn collector() -> (rustomium_net::FetchSink, mpsc::Receiver<FetchEvent>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    (
        Arc::new(move |e| {
            let _ = tx.lock().expect("sink").send(e);
        }),
        rx,
    )
}

#[test]
fn chunks_arrive_before_the_body_ends_and_dropping_closes_the_connection() {
    let s = server(Duration::from_millis(30), true);
    let net = client(NetConfig::default());
    let (sink, events) = collector();
    let stream = net.start_streaming(
        FetchRequest::get(format!("http://{}/", s.addr)).with_credit(1 << 20),
        sink,
    );
    let wait = Duration::from_secs(20);
    assert!(matches!(events.recv_timeout(wait), Ok(FetchEvent::Head(h)) if h.status == 200));
    // The server sends the rest only once the first chunk was seen.
    assert_eq!(
        events.recv_timeout(wait).ok(),
        Some(FetchEvent::Body(b"first\n".to_vec()))
    );
    s.gate.send(()).expect("gate");
    assert_eq!(
        events.recv_timeout(wait).ok(),
        Some(FetchEvent::Body(b"more\n".to_vec()))
    );
    assert!(stream.is_running());
    drop(stream);
    let deadline = Instant::now() + wait;
    while !s.closed.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        s.closed.load(Ordering::SeqCst),
        "the connection stayed open"
    );
    // No events after the cancellation (other than chunks already routed).
    while let Ok(e) = events.recv_timeout(Duration::from_millis(200)) {
        assert!(matches!(e, FetchEvent::Body(_)), "{e:?}");
    }
}

#[test]
fn long_lived_streams_have_no_body_idle_timeout() {
    let config = NetConfig {
        body_idle_timeout_ms: 300,
        ..NetConfig::default()
    };
    let s = server(Duration::from_millis(900), false);
    let net = client(config);
    let wait = Duration::from_secs(20);

    // An ordinary fetch times out while the server is silent.
    let (sink, events) = collector();
    let _plain = net.start_streaming(FetchRequest::get(format!("http://{}/", s.addr)), sink);
    let mut timed_out = false;
    while let Ok(e) = events.recv_timeout(wait) {
        if let FetchEvent::Failed(e) = e {
            timed_out = e == NetError::Timeout;
            break;
        }
    }
    assert!(timed_out);

    // A long-lived one keeps going.
    let (sink, events) = collector();
    let _stream = net.start_streaming(
        FetchRequest::get(format!("http://{}/", s.addr))
            .with_credit(1 << 20)
            .with_long_lived(),
        sink,
    );
    let mut more = 0;
    while more < 2 {
        match events.recv_timeout(wait) {
            Ok(FetchEvent::Body(b)) if b == b"more\n" => more += 1,
            Ok(FetchEvent::Head(_) | FetchEvent::Body(_)) => {}
            other => panic!("{other:?}"),
        }
    }
}
