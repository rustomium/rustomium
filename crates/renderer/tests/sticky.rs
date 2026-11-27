//! `position: sticky` in the renderer: the offsets follow the document
//! scroll offset the browser sends (without relayout) and inner scroll
//! containers, scripts and hit testing see the stuck positions, and the
//! display list lets the browser's compositor move stuck boxes while it
//! scrolls the page.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList, RgbaImage, Vec2};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, LoadOutcome, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn page_url(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/pages")
        .join(name);
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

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
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

fn load(r: &RendererHandle, url: &str) -> LoadOutcome {
    let out = load_blocking(r, NavigationId(1), url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    out
}

/// The newest title once one starts with `prefix`.
fn wait_title(r: &RendererHandle, prefix: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no title starting with {prefix:?}");
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left)
            && t.starts_with(prefix)
        {
            return t;
        }
    }
}

/// Draws a page's list as the browser's compositor does at document scroll
/// offset `y`.
fn composite(page: &Arc<DisplayList>, y: f32) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_transform(Affine::translate(0.0, -y));
    ui.push_scroll_offset(Vec2::new(0.0, y));
    ui.push_list(Arc::clone(page));
    ui.pop();
    ui.pop();
    CpuRenderer::deterministic().render(&ui, 800, 600, 1.0, Color::WHITE)
}

const GREEN: [u8; 4] = [0, 200, 0, 255];
const ORANGE: [u8; 4] = [255, 128, 0, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

#[test]
fn sticky_boxes_follow_the_document_and_element_scroll() {
    let r = renderer();
    let out = load(&r, &page_url("sticky.html"));
    // Unscrolled: the footer sticks to the bottom of the viewport, the
    // inner header to the top of its scrolled container.
    assert_eq!(
        out.title,
        "ready y=0 hdr=0 th=440 foot=570 ish=0 offsetTop=0 hit=hdr"
    );
    let painted = Arc::clone(&out.frame.as_ref().expect("frame").list);

    r.send(ToRenderer::Scroll { x: 0.0, y: 700.0 });
    assert_eq!(
        wait_title(&r, "scroll"),
        "scroll y=700 hdr=0 th=40 foot=570 ish=0 offsetTop=700 hit=hdr"
    );
    // The list painted at scroll 0, drawn at 700 by the compositor.
    let img = composite(&painted, 700.0);
    assert_eq!(img.pixel(400, 20), GREEN);
    assert_eq!(img.pixel(50, 55), ORANGE);
    assert_eq!(img.pixel(400, 585), BLACK);

    // Near the end of their containing blocks they leave with them.
    r.send(ToRenderer::Scroll { x: 0.0, y: 1480.0 });
    assert_eq!(
        wait_title(&r, "scroll"),
        "scroll y=1480 hdr=-20 th=-140 foot=20 ish=0 offsetTop=1460 hit=hdr"
    );
    let img = composite(&painted, 1480.0);
    assert_eq!(img.pixel(400, 10), GREEN);
    // The footer is back in flow (1500).
    assert_eq!(img.pixel(400, 25), BLACK);
    assert_eq!(img.pixel(400, 585), [255, 255, 255, 255]);

    // Hit testing sees the stuck header.
    r.send(ToRenderer::Scroll { x: 0.0, y: 700.0 });
    wait_title(&r, "scroll y=700");
    let (x, y) = (400.0, 710.0);
    let mods = ClickModifiers::default();
    r.send(ToRenderer::PointerMove(Some((x, y))));
    for down in [true, false] {
        r.send(ToRenderer::MouseButton {
            down,
            x,
            y,
            button: MouseButton::Primary,
            modifiers: mods,
        });
    }
    r.send(ToRenderer::Click {
        x,
        y,
        button: MouseButton::Primary,
        modifiers: mods,
    });
    assert!(wait_title(&r, "clicked").starts_with("clicked y=700 hdr=0"));
    let _ = r.shutdown();
}
