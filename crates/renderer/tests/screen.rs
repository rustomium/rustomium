//! `window.screen`, `outerWidth`/`outerHeight` and `screenX`/`screenY`
//! report the screen and the browser window the embedder sends
//! (`ToRenderer::Screen`), not the viewport; so do the `device-*` media
//! features, in stylesheets and in `matchMedia()`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    NavigationId, RendererOptions, ScreenInfo, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const PAGE: &str = "<!doctype html><title>?</title>
<style>#m { width: 1px } @media (min-device-width: 1200px) and (device-aspect-ratio: 16/9) { #m { width: 7px } }</style>
<div id=m></div><script>
document.title = [screen.width, screen.height, screen.availLeft, screen.availTop, screen.availWidth,
  screen.availHeight, screen.colorDepth, screen.pixelDepth, outerWidth, outerHeight, screenX, screenY,
  screenLeft, screenTop, innerWidth, innerHeight, devicePixelRatio, screen.orientation.type,
  matchMedia('(device-width: 1920px)').matches, matchMedia('(device-height: 400px)').matches,
  getComputedStyle(document.getElementById('m')).width].join(',');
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

fn title(screen: Option<ScreenInfo>) -> String {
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
    if let Some(s) = screen {
        r.send(ToRenderer::Screen(s));
    }
    let viewport = Viewport {
        width: 600.0,
        height: 400.0,
        scale: 1.5,
        dark: false,
    };
    let out = load_blocking(&r, NavigationId(1), &url, viewport, Duration::from_secs(30));
    assert!(out.complete);
    r.shutdown();
    out.title
}

#[test]
fn screen_and_window_come_from_the_embedder() {
    let screen = ScreenInfo {
        x: 1280.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
        avail_x: 1280.0,
        avail_y: 0.0,
        avail_width: 1920.0,
        avail_height: 1032.4,
        color_depth: 24,
        window_x: 1300.5,
        window_y: 20.0,
        window_width: 800.0,
        window_height: 600.0,
        max_touch_points: 0,
    };
    assert_eq!(
        title(Some(screen)),
        "1920,1080,1280,0,1920,1032,24,24,800,600,1301,20,1301,20,600,400,1.5,landscape-primary,true,false,7px"
    );
}

/// Without screen information the viewport stands in for the screen and
/// the window.
#[test]
fn the_viewport_stands_in_without_screen_info() {
    assert_eq!(
        title(None),
        "600,400,0,0,600,400,24,24,600,400,0,0,0,0,600,400,1.5,landscape-primary,false,true,1px"
    );
}
