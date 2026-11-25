//! The renderer's side of the browser's task manager (UI-051): its
//! figures ([`ToRenderer::TaskStats`]: script heap, frame origins) and the
//! live update of the `rustomium://tasks` page
//! ([`ToRenderer::UpdateInternalPage`]), which web documents ignore.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 300.0,
    scale: 1.0,
    dark: false,
};

/// Mirrors the text of `#x` into the title (so the test sees updates).
const MIRROR: &str = "<!doctype html><title>start</title><p id=x>old</p>\
<script>setInterval(function(){document.title=document.getElementById('x').textContent},20)</script>";

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    spawn_renderer(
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
    .expect("renderer")
}

/// The next title, waiting at most `wait` (`None`: none came).
fn title_within(r: &RendererHandle, wait: Duration, want: &str) -> Option<String> {
    let deadline = Instant::now() + wait;
    let mut last = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return last;
        }
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => {
                if t == want {
                    return Some(t);
                }
                last = Some(t);
            }
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(_) => {}
            Err(e) => panic!("renderer gone: {e:?}"),
        }
    }
}

fn update(r: &RendererHandle, html: &str) {
    assert!(r.send(ToRenderer::UpdateInternalPage {
        element: "x".into(),
        html: html.into(),
    }));
}

#[test]
fn internal_pages_are_updated_in_place_web_pages_are_not() {
    let r = renderer();
    assert!(r.send(ToRenderer::NavigateHtml {
        id: NavigationId(1),
        url: "rustomium://tasks/".into(),
        html: MIRROR.into(),
    }));
    assert_eq!(
        title_within(&r, Duration::from_secs(15), "old").as_deref(),
        Some("old")
    );
    update(&r, "<b>new</b> rows");
    assert_eq!(
        title_within(&r, Duration::from_secs(15), "new rows").as_deref(),
        Some("new rows")
    );

    // Not while the page holds the element (a button is being pressed).
    assert!(r.send(ToRenderer::NavigateHtml {
        id: NavigationId(3),
        url: "rustomium://tasks/".into(),
        html: MIRROR.replace("<p id=x>", "<p id=x data-hold>"),
    }));
    assert_eq!(
        title_within(&r, Duration::from_secs(15), "old").as_deref(),
        Some("old")
    );
    update(&r, "held");
    let t = title_within(&r, Duration::from_millis(800), "held");
    assert_ne!(t.as_deref(), Some("held"));

    // A web document with the same markup is left alone.
    let url = format!("data:text/html,{}", MIRROR.replace('#', "%23"));
    let out = load_blocking(&r, NavigationId(2), &url, VIEWPORT, Duration::from_secs(30));
    assert!(out.complete);
    update(&r, "hacked");
    let t = title_within(&r, Duration::from_millis(800), "hacked");
    assert_ne!(t.as_deref(), Some("hacked"));
    r.shutdown();
}

/// Serves `/` (a page with a script and an iframe of `/child`) and
/// `/child`.
fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body: &str = if req.starts_with("GET /child") {
                "<!doctype html><p>child</p>"
            } else {
                "<!doctype html><title>top</title><script>var big=[];for(var i=0;i<20000;i++)big.push({i:i});</script>\
                 <iframe src=/child></iframe>"
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{addr}")
}

#[test]
fn task_stats_report_the_script_heap_and_frame_origins() {
    let base = server();
    let r = renderer();
    // Before any document: nothing to report.
    assert!(r.send(ToRenderer::TaskStats));
    let deadline = Instant::now() + Duration::from_secs(15);
    let first = loop {
        assert!(Instant::now() < deadline, "no answer");
        if let Ok(Some(FromRenderer::TaskStats { js_heap, frames })) =
            r.recv_timeout(Duration::from_millis(200))
        {
            break (js_heap, frames);
        }
    };
    assert_eq!(first, (None, Vec::new()));

    let out = load_blocking(
        &r,
        NavigationId(1),
        &format!("{base}/"),
        VIEWPORT,
        Duration::from_secs(30),
    );
    assert!(out.complete, "the page did not load");
    // The iframe's document arrives after the load event of the top
    // document in some orders: ask until it is reported.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(r.send(ToRenderer::TaskStats));
        let answer = loop {
            match r.recv_timeout(Duration::from_secs(5)) {
                Ok(Some(FromRenderer::TaskStats { js_heap, frames })) => break (js_heap, frames),
                Ok(Some(FromRenderer::FrameReady { .. })) => {
                    let _ = r.frames().take();
                }
                Ok(_) => {}
                Err(e) => panic!("renderer gone: {e:?}"),
            }
        };
        let (js_heap, frames) = answer;
        // 20000 objects: well over a megabyte of script heap.
        assert!(js_heap.is_some_and(|b| b > 1024 * 1024), "{js_heap:?}");
        if frames == [base.clone()] {
            break;
        }
        assert!(Instant::now() < deadline, "frames: {frames:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    r.shutdown();
}
