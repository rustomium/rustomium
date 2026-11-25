//! Stop while a page is loading: the frames, scripts and requests still in
//! flight fail at once, the load is reported complete right away (the
//! browser's loading indicator stops), and the stopped page keeps working:
//! what its scripts load afterwards arrives.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::LoadState;
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

const PAGE: &str = r#"<!doctype html><title>start</title>
<script>
  const log = [];
  const note = (s) => { log.push(s); document.title = log.join(','); };
  fetch('/hang/fetch').then(() => note('hang loaded'), () => note('hang failed'));
  // After the Stop: a new request of the stopped page.
  setTimeout(() => fetch('/data').then((r) => r.text()).then((t) => note('after ' + t), () => note('after failed')), 2000);
</script>
<iframe src="/hang/frame"></iframe>
<img src="/hang/image">
<p>stopped page</p>"#;

fn respond(stream: &mut TcpStream, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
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
    if path.starts_with("/hang") {
        // Never answers (until the test ends).
        std::thread::sleep(Duration::from_secs(120));
        return;
    }
    respond(&mut stream, if path == "/data" { "ok" } else { PAGE });
}

#[test]
fn stop_ends_the_load_and_the_page_keeps_working() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream));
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
    let mut title = String::new();
    let next = |deadline: Instant, title: &mut String| -> Option<FromRenderer> {
        while Instant::now() < deadline {
            match r.recv_timeout(Duration::from_millis(20)) {
                Ok(Some(FromRenderer::Title(t))) => *title = t,
                Ok(Some(FromRenderer::FrameReady { .. })) => {
                    let _ = r.frames().take();
                }
                Ok(Some(m)) => return Some(m),
                Ok(None) => {}
                Err(e) => panic!("the renderer is gone: {e:?}"),
            }
        }
        None
    };
    // Parsed, but the frame, the image and the fetch never arrive.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match next(deadline, &mut title) {
            Some(FromRenderer::LoadState {
                state: LoadState::Interactive,
                ..
            }) => break,
            Some(FromRenderer::LoadState {
                state: LoadState::Complete,
                ..
            }) => panic!("complete without the hanging loads"),
            Some(_) => {}
            None => panic!("the page did not get interactive"),
        }
    }
    r.send(ToRenderer::Stop);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match next(deadline, &mut title) {
            Some(FromRenderer::LoadState {
                id: got,
                state: LoadState::Complete,
            }) => {
                assert_eq!(got, id);
                break;
            }
            Some(_) => {}
            None => panic!("Stop did not complete the load (title {title:?})"),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while !title.contains("after") && Instant::now() < deadline {
        next(Instant::now() + Duration::from_millis(100), &mut title);
    }
    assert_eq!(title, "hang failed,after ok");
    let _ = r.shutdown();
}
