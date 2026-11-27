//! Image downloads that never finish (a stalled ad server) do not hold up
//! the page's other images: an image download gives up its turn after a
//! while, and the images waiting behind it start.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="red"/></svg>"#;

fn page() -> String {
    let mut html = String::from("<!doctype html><title>start</title>\n");
    // More stalled images than downloads run at once.
    for i in 0..20 {
        html.push_str(&format!("<img src=\"/hang/{i}.png\">\n"));
    }
    html.push_str("<img src=\"/ok.svg\" onload=\"document.title = 'ok ' + this.naturalWidth\">\n");
    html
}

fn respond(stream: &mut TcpStream, ty: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    if path == "/ok.svg" {
        respond(&mut stream, "image/svg+xml", SVG);
    } else {
        respond(&mut stream, "text/html", &page());
    }
}

#[test]
fn stalled_images_do_not_hold_up_the_others() {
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
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("http://127.0.0.1:{port}/"),
    });
    // The stalled downloads time out only after a minute.
    let started = Instant::now();
    let deadline = started + Duration::from_secs(20);
    let mut title = String::new();
    while title != "ok 4" && Instant::now() < deadline {
        match r.recv_timeout(Duration::from_millis(20)) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(_) => {}
            Err(e) => panic!("the renderer is gone: {e:?}"),
        }
    }
    assert_eq!(
        title, "ok 4",
        "the image behind the stalled ones did not load"
    );
    eprintln!("loaded after {:?}", started.elapsed());
    r.send(ToRenderer::Shutdown);
}
