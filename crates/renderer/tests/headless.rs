//! `load_blocking` without a browser behind it: requests for browser
//! services are refused at once (a test binary of its own: the GL link
//! broker is per process).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{NavigationId, RendererOptions, Viewport, load_blocking, spawn_renderer};

const PAGE: &str = "<!doctype html><title>?</title><script>
const t0 = performance.now();
const gl = document.createElement('canvas').getContext('webgl');
document.title = 'webgl ' + gl + ' ' + (performance.now() - t0 < 1000 ? 'quick' : 'slow');
</script>";

fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{PAGE}",
                PAGE.len()
            );
        }
    });
    format!("http://127.0.0.1:{}/", addr.port())
}

/// No GL service: `getContext('webgl')` is `null` without the renderer
/// waiting for an answer.
#[test]
fn webgl_is_refused_at_once() {
    let url = serve();
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer");
    let out = load_blocking(
        &r,
        NavigationId(1),
        &url,
        Viewport::default(),
        Duration::from_secs(30),
    );
    assert!(out.complete);
    assert_eq!(out.title, "webgl null quick");
    r.shutdown();
}
