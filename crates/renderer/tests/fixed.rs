//! `position: fixed` in the renderer: fixed boxes placed in the viewport
//! follow the document scroll offset the browser sends (without relayout),
//! so scripts, observers and hit testing see them where they are on screen,
//! and the display list lets the browser's compositor keep them in place
//! while it scrolls the page. Fixed boxes inside a transformed ancestor
//! scroll with it; those of a frame stay in the frame's viewport.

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

/// The next frame the renderer sends.
fn next_frame(r: &RendererHandle) -> Arc<DisplayList> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(f) = r.frames().take() {
            return Arc::clone(&f.list);
        }
        assert!(Instant::now() < deadline, "no frame");
        let _ = r.recv_timeout(Duration::from_millis(50));
    }
}

fn click(r: &RendererHandle, x: f32, y: f32) {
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
}

const GREEN: [u8; 4] = [0, 200, 0, 255];
const ORANGE: [u8; 4] = [255, 128, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const PURPLE: [u8; 4] = [128, 0, 128, 255];
const MAGENTA: [u8; 4] = [200, 0, 200, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

#[test]
fn fixed_boxes_stay_in_the_viewport() {
    let r = renderer();
    let out = load(&r, &page_url("fixed.html"));
    // Fixed boxes do not count towards the document height (3670).
    assert_eq!(
        out.title,
        "ready y=0 hdr=0 inner=10 btn=550 st=100 xfix=320 offsetTop=0/550 hit=hdr hitBtn=btn io=btn:true:550 h=3670"
    );
    let painted = Arc::clone(&out.frame.as_ref().expect("frame").list);

    r.send(ToRenderer::Scroll { x: 0.0, y: 700.0 });
    // The header, its child and the button stay; the sticky box sticks
    // under the header; the box fixed inside a transformed ancestor
    // scrolls with it.
    assert_eq!(
        wait_title(&r, "scroll"),
        "scroll y=700 hdr=0 inner=10 btn=550 st=40 xfix=-380 offsetTop=0/550 hit=hdr hitBtn=btn io=btn:true:550 h=3670"
    );
    // The list painted at scroll 0, drawn at 700 by the compositor.
    let img = composite(&painted, 700.0);
    assert_eq!(img.pixel(400, 20), GREEN);
    assert_eq!(img.pixel(15, 15), BLUE);
    assert_eq!(img.pixel(750, 565), ORANGE);
    assert_eq!(img.pixel(400, 50), BLACK);
    assert_eq!(img.pixel(320, 100), WHITE);
    // At 300 the transformed ancestor's fixed box is at 20.
    let img = composite(&painted, 300.0);
    assert_eq!(img.pixel(400, 20), GREEN);
    assert_eq!(img.pixel(320, 45), PURPLE);
    assert_eq!(img.pixel(750, 565), ORANGE);

    // Clicks hit the fixed boxes where they are on screen.
    click(&r, 400.0, 700.0 + 20.0);
    assert!(wait_title(&r, "clicked").starts_with("clicked hdr y=700 hdr=0"));
    click(&r, 750.0, 700.0 + 565.0);
    assert!(wait_title(&r, "clicked").starts_with("clicked btn y=700"));
    let _ = r.shutdown();
}

#[test]
fn fixed_boxes_of_a_frame_stay_in_its_viewport() {
    let r = renderer();
    assert!(load(&r, &page_url("fixed.html")).title.starts_with("ready"));
    // The wheel over the frame (at 520..670) scrolls it by 400.
    r.send(ToRenderer::Wheel {
        x: 150.0,
        y: 600.0,
        dx: 0.0,
        dy: 400.0,
        modifiers: ClickModifiers::default(),
        browser_scrolled: false,
    });
    // Its fixed box is painted at the frame's top (and the content below
    // it scrolled), drawn by the compositor at the page's offset 0.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let img = composite(&next_frame(&r), 0.0);
        if img.pixel(50, 530) == MAGENTA && img.pixel(50, 560) == WHITE {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the frame's fixed box is not at its top"
        );
    }
    // And hit there.
    click(&r, 50.0, 530.0);
    assert_eq!(wait_title(&r, "kid"), "kid clicked kf");
    let _ = r.shutdown();
}

#[test]
fn clip_path_clips_fixed_descendants() {
    let r = renderer();
    let out = load(&r, &page_url("fixed-clip-path.html"));
    assert_eq!(out.title, "ready");
    let painted = Arc::clone(&out.frame.as_ref().expect("frame").list);
    // At the top: the ad (black) over the wrapper, the nav, the content.
    let img = composite(&painted, 0.0);
    assert_eq!(img.pixel(400, 100), BLACK);
    assert_eq!(img.pixel(400, 220), BLUE);
    assert_eq!(img.pixel(400, 300), GREEN);

    r.send(ToRenderer::Scroll { x: 0.0, y: 100.0 });
    assert_eq!(wait_title(&r, "scroll"), "scroll y=100");
    // At 100, the wrapper is at -100..100: only that part of the fixed ad
    // shows, the nav is under it and the content right under the nav (the
    // ad's lower 60 px are clipped out). Both as the compositor draws the
    // list painted at 0 and as painted at 100.
    let shows = |img: &RgbaImage| {
        [img.pixel(400, 50), img.pixel(400, 120), img.pixel(400, 170)] == [BLACK, BLUE, GREEN]
    };
    let img = composite(&painted, 100.0);
    assert!(shows(&img), "{:?}", img.pixel(400, 170));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !shows(&composite(&next_frame(&r), 100.0)) {
        assert!(Instant::now() < deadline, "the ad covers the content");
    }
    // The clipped-out part of the ad is not hit.
    click(&r, 400.0, 100.0 + 170.0);
    assert_eq!(wait_title(&r, "clicked"), "clicked content");
    click(&r, 400.0, 100.0 + 50.0);
    assert_eq!(wait_title(&r, "clicked"), "clicked ad");

    // At 300 the header is stuck at -200: the nav at the top, the ad
    // clipped away entirely, the content right below.
    r.send(ToRenderer::Scroll { x: 0.0, y: 300.0 });
    assert_eq!(wait_title(&r, "scroll"), "scroll y=300");
    let shows = |img: &RgbaImage| [img.pixel(400, 20), img.pixel(400, 100)] == [BLUE, GREEN];
    let img = composite(&painted, 300.0);
    assert!(
        shows(&img),
        "{:?}",
        [img.pixel(400, 20), img.pixel(400, 100)]
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !shows(&composite(&next_frame(&r), 300.0)) {
        assert!(Instant::now() < deadline, "the header does not stick");
    }
    let _ = r.shutdown();
}

/// A fixed descendant escapes the overflow clip of a box, not its
/// `clip-path` (the shimmer of the avatars on x.com, which swept over the
/// whole page).
#[test]
fn clip_path_confines_what_escapes_overflow() {
    let r = renderer();
    let out = load(&r, &page_url("fixed-clip-overflow.html"));
    assert_eq!(out.title, "ready");
    let list = Arc::clone(&out.frame.as_ref().expect("frame").list);
    let img = composite(&list, 0.0);
    // Per box (40 px wide at 20): left of it, in it, right of it (the
    // shapes of the odd ones reach 20 px further), further right.
    let red = [255, 0, 0, 255];
    let row = |y: u32| [5, 30, 70, 90].map(|x| img.pixel(x, y) == red);
    let boxes = [("visible", 0), ("hidden", 2), ("clip", 4), ("auto", 6)];
    for (overflow, i) in boxes {
        assert_eq!(row(i * 50 + 25), [false, true, false, false], "{overflow}");
        let wide = i * 50 + 75;
        assert_eq!(row(wide), [false, true, true, false], "{overflow}, wide");
        // The overflow clip holds for the other content.
        if overflow != "visible" {
            assert_ne!(img.pixel(70, wide - 13), GREEN, "{overflow}");
        }
    }
    // Without a `clip-path` nothing confines it.
    assert_eq!(row(425), [true; 4]);
    // The overflow clips around the `clip-path` change nothing.
    for y in [475, 525] {
        assert_eq!(row(y), [false, true, false, false], "at {y}");
    }
    // It is hit where it shows, also beyond the overflow clip.
    for (x, hit) in [(30.0, "f3"), (70.0, "f3"), (90.0, "")] {
        click(&r, x, 175.0);
        assert_eq!(
            wait_title(&r, "clicked"),
            format!("clicked {hit}").trim_end()
        );
        click(&r, 700.0, 500.0);
        assert_eq!(wait_title(&r, "reset"), "reset");
    }
    let _ = r.shutdown();
}
