//! An element whose load is still pending stays alive through garbage
//! collections while its events can still fire: a `new Image()` that
//! nothing refers to but its own `onload` gets its `load` event even when
//! full collections run while the image downloads, and so does one that
//! loaded an image before and was given a new source (the state of the
//! earlier image stays while the new one downloads).
//!
//! The collections are forced: every task that leaves a node behind is
//! followed by a verified DOM collection (a minor and a full one).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="red"/></svg>"#;

/// Makes an image only its `onload` refers to, and one that loads a first
/// image and then a second one, then leaves nodes behind in later tasks
/// (each followed by collections) while they download.
const PAGE: &str = "<!doctype html><title>start</title><body><script>
const done = [];
function report(s) { done.push(s); document.title = done.sort().join(' '); }
(function () {
  const img = new Image();
  img.onload = () => { report('loaded ' + img.naturalWidth); };
  img.onerror = () => { report('error'); };
  img.src = '/slow.svg';
})();
(function () {
  const img = new Image();
  img.onload = () => {
    img.onload = () => { report('reloaded ' + img.naturalWidth); };
    img.src = '/slow2.svg';
  };
  img.onerror = () => { report('error'); };
  img.src = '/fast.svg';
})();
let n = 0;
const t = setInterval(() => {
  document.body.appendChild(document.createElement('p'));
  if (++n === 40) clearInterval(t);
}, 20);
</script>";

fn respond(stream: &mut TcpStream, ty: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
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
    if path == "/slow.svg" || path == "/slow2.svg" {
        // Long enough for several collections to run meanwhile.
        std::thread::sleep(Duration::from_millis(400));
        respond(&mut stream, "image/svg+xml", SVG);
    } else if path == "/fast.svg" {
        respond(&mut stream, "image/svg+xml", SVG);
    } else {
        respond(&mut stream, "text/html", PAGE);
    }
}

#[test]
fn an_unreferenced_loading_image_gets_its_load_event() {
    // SAFETY: set before the renderer (and its page) read them; the only
    // test of this binary.
    unsafe {
        std::env::set_var("RUSTOMIUM_DOM_GC_NODES", "1");
        std::env::set_var("RUSTOMIUM_DOM_GC_VERIFY", "1");
    }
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
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut title = String::new();
    while title != "loaded 4 reloaded 4" && !title.contains("error") && Instant::now() < deadline {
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
        title, "loaded 4 reloaded 4",
        "an image's load event was lost"
    );
    r.send(ToRenderer::Shutdown);
}
