//! When a document that arrives slowly is painted: soon after its body
//! began and the stylesheets so far are there, and again as soon as it is
//! complete; not before the body, whose head may name more stylesheets.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, LoadState, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

/// Answers one request with `parts`, each after its pause, and tells when
/// it sent them.
fn serve(mut stream: TcpStream, parts: &[(u64, &str)], sent: &mpsc::Sender<Instant>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
    }
    if !line.starts_with("GET / ") {
        let _ = write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n"
    );
    // (The first kilobyte is looked through for the encoding.)
    let _ = write!(stream, "<!doctype html><!--{}-->", "x".repeat(1024));
    for (pause, part) in parts {
        std::thread::sleep(Duration::from_millis(*pause));
        let _ = stream.write_all(part.as_bytes());
        let _ = stream.flush();
        let _ = sent.send(Instant::now());
    }
}

/// Loads a page of `parts`: when each was sent, and when frames came
/// until a second after the load.
fn load(parts: &'static [(u64, &'static str)]) -> (Vec<Instant>, Vec<Instant>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (sent, sent_at) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sent = sent.clone();
            std::thread::spawn(move || serve(stream, parts, &sent));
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
    r.send(ToRenderer::Resize(Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    }));
    let id = NavigationId(1);
    r.send(ToRenderer::Navigate {
        id,
        url: format!("http://127.0.0.1:{port}/"),
    });
    let mut frames = Vec::new();
    let mut until = Instant::now() + Duration::from_secs(30);
    let mut loaded = false;
    while Instant::now() < until {
        match r.recv_timeout(Duration::from_millis(5)) {
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                frames.push(Instant::now());
                let _ = r.frames().take();
            }
            Ok(Some(FromRenderer::LoadState { id: i, state }))
                if i == id && state == LoadState::Complete && !loaded =>
            {
                loaded = true;
                until = Instant::now() + Duration::from_secs(1);
            }
            Ok(_) => {}
            Err(e) => panic!("the renderer is gone: {e:?}"),
        }
    }
    assert!(loaded, "the page did not load");
    r.send(ToRenderer::Shutdown);
    (sent_at.try_iter().collect(), frames)
}

#[test]
fn an_unfinished_document_is_painted_and_again_when_it_is_complete() {
    let (sent, frames) = load(&[
        (0, "<title>t</title><body><p>First</p>"),
        (1200, "<p>Last</p></body>"),
    ]);
    let first = frames.first().expect("a frame");
    assert!(*first < sent[1], "nothing was painted until the last part");
    let second = frames.iter().find(|f| **f > sent[1]).expect("a frame");
    let late = *second - sent[1];
    assert!(
        late < Duration::from_millis(250),
        "complete, shown {late:?} later"
    );
}

/// The rest arrives after the first frame (some 190 ms in a debug build)
/// and well before the next one of an unfinished document would be due
/// (300 ms after it).
#[test]
fn the_end_of_the_document_does_not_wait_for_the_next_rare_frame() {
    let (sent, frames) = load(&[
        (0, "<title>t</title><body><p>First</p>"),
        (260, "<p>Last</p></body>"),
    ]);
    let last = frames.iter().find(|f| **f > sent[1]).expect("a frame");
    let late = *last - sent[1];
    assert!(
        late < Duration::from_millis(150),
        "complete, shown {late:?} later"
    );
}

#[test]
fn nothing_is_painted_before_the_body() {
    let (sent, frames) = load(&[
        (0, "<title>t</title>"),
        (
            900,
            "<style>body { background: green }</style><body><p>Text</p>",
        ),
    ]);
    let first = frames.first().expect("a frame");
    assert!(
        *first > sent[1],
        "painted {:?} before the body arrived",
        sent[1] - *first
    );
}
