//! Geometry and font interfaces on the real layout: SVG elements'
//! `getBBox()`, `getCTM()`, `getScreenCTM()` and `getBoundingClientRect()`,
//! and `document.fonts` with `@font-face` rules and scripts' faces. Test
//! pages report through `document.title`.

use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer")
}

/// Loads `html` as a `data:` page; returns the renderer and the title.
fn load(html: &str) -> (RendererHandle, String) {
    let r = renderer();
    let url = format!(
        "data:text/html,{}",
        html.replace('%', "%25").replace('#', "%23")
    );
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    (r, out.title)
}

/// The title of the page once it has one that starts with `done`.
fn done(html: &str) -> String {
    let (r, title) = load(html);
    if title.starts_with("done") {
        return title;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = title;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; last title {last:?}");
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(title))) => {
                if title.starts_with("done") {
                    return title;
                }
                last = title;
            }
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => panic!("no title; last title {last:?}"),
        }
    }
}

#[test]
fn svg_elements_tell_where_they_are() {
    let title = done(
        r#"<!doctype html><body style="margin:0"><div style="height:50px"></div>
        <svg id=root width=200 height=100 viewBox="0 0 100 50" style="display:block;margin-left:10px">
        <g id=g transform="translate(20 10)"><rect id=a x=5 y=5 width=10 height=20 stroke=red stroke-width=4 />
        <circle id=c cx=30 cy=10 r=5 /></g>
        <path id=p d="M0 0H30V40"/><g id=none style="display:none"><rect id=n width=3 height=4 /></g>
        <text id=t x=0 y=40 font-size=10>AB</text></svg>
        <script>
        const $ = (i) => document.getElementById(i);
        const box = (r) => [r.x, r.y, r.width, r.height].map((v) => +v.toFixed(2)).join(',');
        const m = (m) => [m.a, m.b, m.c, m.d, m.e, m.f].map((v) => +v.toFixed(2)).join(',');
        const pt = $('root').createSVGPoint(); pt.x = 110; pt.y = 90;
        const at = pt.matrixTransform($('g').getScreenCTM().inverse());
        document.title = ['done', box($('a').getBBox()), box($('g').getBBox()), m($('a').getCTM()), m($('a').getScreenCTM()),
          box($('a').getBoundingClientRect()), box($('n').getBBox()), box($('n').getBoundingClientRect()),
          $('p').getTotalLength(), $('p').getPointAtLength(40).y, `${at.x},${at.y}`,
          $('t').getNumberOfChars(), $('t').getComputedTextLength() > 5].join(' | ');
        </script>"#,
    );
    assert_eq!(
        title,
        "done | 5,5,10,20 | 5,5,30,20 | 2,0,0,2,40,20 | 2,0,0,2,50,70 | 60,80,20,40 | \
         0,0,3,4 | 0,0,0,0 | 70 | 10 | 30,10 | 2 | true"
    );
}

