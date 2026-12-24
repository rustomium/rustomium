//! CSS animations, transitions and `element.animate()` through the whole
//! renderer: frames at fixed timeline points compared with a golden,
//! events, and frame scheduling (an idle timeline draws no frames).
//!
//! Re-bless with `RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test animations`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, LoadOutcome, NavigationId, RendererHandle, RendererOptions, Viewport,
    load_blocking, settle_after_load, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn pages() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages")
}

fn file_url(path: &Path) -> String {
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
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer")
}

fn raster(out: &LoadOutcome) -> RgbaImage {
    let frame = out.frame.as_ref().expect("a frame");
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    CpuRenderer::deterministic().render(&list, 800, 600, 1.0, frame.background)
}

fn check(name: &str, actual: &RgbaImage) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let path = dir.join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path)
        .unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
    let diff = actual.compare(&expected, 24);
    if !diff.is_some_and(|d| d.differing_fraction() <= 0.002) {
        let failures =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/golden-failures");
        std::fs::create_dir_all(&failures).expect("failure dir");
        let out = failures.join(format!("renderer-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: differs from golden ({diff:?}); actual at {}",
            out.display()
        );
    }
}

const WHITE: [u8; 4] = [255, 255, 255, 255];

#[test]
fn animations_at_fixed_timeline_points() {
    let r = renderer();
    let url = file_url(&pages().join("animations.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    settle_after_load(
        &r,
        NavigationId(1),
        &mut out,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let img = raster(&out);
    // #b: tint at 50% (premultiplied sRGB): about rgb(128, 0, 128).
    let [red, g, b, _] = img.pixel(60, 180);
    assert!(
        (red as i32 - 128).abs() <= 2 && g == 0 && (b as i32 - 128).abs() <= 2,
        "{red},{g},{b}"
    );
    // #c: width 80px -> 240px at 25%: 120px wide.
    assert_ne!(img.pixel(20 + 115, 300), WHITE);
    assert_eq!(img.pixel(20 + 125, 300), WHITE);
    // #e: steps(4) at 60%: two steps of 100px (left 220px).
    assert_ne!(img.pixel(225, 540), WHITE);
    assert_eq!(img.pixel(215, 540), WHITE);
    // #f: element.animate() held at 40%: scale 0.9 around the centre
    // (left 500 + 4px .. 576), opacity 0.52.
    assert_eq!(img.pixel(502, 60), WHITE);
    assert_ne!(img.pixel(506, 60), WHITE);
    check("animations", &img);
    let _ = r.shutdown();
}

#[test]
fn short_animation_fires_events_then_draws_no_frames() {
    let r = renderer();
    let url = file_url(&pages().join("animation-idle.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    let want = "animationstart:fade,transitionrun:background-color";
    let deadline = Instant::now() + Duration::from_secs(10);
    while !out.title.contains("animationend") && Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(Duration::from_millis(100)) {
            out.title = t;
        }
    }
    // Both started in the same frame; the 200 ms transition ends before
    // the 300 ms animation.
    let mut parts: Vec<&str> = out.title.split(',').collect();
    parts.sort_unstable();
    let mut expected: Vec<&str> = want
        .split(',')
        .chain(["transitionend:background-color", "animationend:fade"])
        .collect();
    expected.sort_unstable();
    assert_eq!(parts, expected, "events: {}", out.title);
    // Drain, then the page must stay quiet: no frames at all.
    while let Ok(Some(_)) = r.recv_timeout(Duration::from_millis(300)) {}
    let mut frames = 0;
    let quiet_until = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < quiet_until {
        if let Ok(Some(FromRenderer::FrameReady { .. })) = r.recv_timeout(Duration::from_millis(50))
        {
            frames += 1;
        }
    }
    assert_eq!(frames, 0, "an idle page must not draw frames");
    let _ = r.shutdown();
}

#[test]
fn endless_animations_do_not_hold_a_settling_screenshot() {
    let r = renderer();
    let url = file_url(&pages().join("animation-endless.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    // The spinner keeps drawing, in frames that say so.
    let mut endless = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    while endless < 3 && Instant::now() < deadline {
        if let Ok(Some(FromRenderer::FrameReady {
            endless_animation: true,
            ..
        })) = r.recv_timeout(Duration::from_millis(100))
        {
            endless += 1;
        }
    }
    assert_eq!(endless, 3, "the animation draws frames");
    // Waiting for the page to go quiet does not wait for it.
    let waited = settle_after_load(
        &r,
        NavigationId(1),
        &mut out,
        Duration::from_millis(500),
        Duration::from_secs(10),
    );
    assert!(waited < Duration::from_secs(5), "waited {waited:?}");
    assert!(out.frame.is_some());
    let _ = r.shutdown();
}

#[test]
fn transitions_run_in_frame_documents() {
    let r = renderer();
    let url = file_url(&pages().join("iframe-transition.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !out.title.starts_with("transitionend") && Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(Duration::from_millis(100)) {
            out.title = t;
        }
    }
    assert_eq!(out.title, "transitionend transform scale(0.8, 0.8)");
    let _ = r.shutdown();
}

#[test]
fn container_queries_resolve_after_layout() {
    let r = renderer();
    let url = file_url(&pages().join("container-queries.html"));
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    let img = raster(&out);
    // A 500px container matches (min-width: 400px).
    assert_eq!(img.pixel(10, 25), [0, 128, 0, 255]);
    // A 300px container: blue, 50cqw = 150px wide.
    assert_eq!(img.pixel(10, 85), [0, 0, 255, 255]);
    assert_eq!(img.pixel(160, 85), [238, 238, 238, 255]);
    // Nested containers: the outer query widens the inner container to
    // 480px, which then matches (min-width: 450px).
    assert_eq!(img.pixel(10, 145), [0, 128, 0, 255]);
    assert_ne!(img.pixel(470, 145), WHITE);
    let _ = r.shutdown();
}

#[test]
fn animations_follow_scrolling_and_scripts_play_those_of_style_sheets() {
    let r = renderer();
    let url = file_url(&pages().join("scroll-animation.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !out.title.ends_with("done") && Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(Duration::from_millis(100)) {
            out.title = t;
        }
    }
    let want = [
        "css:0.25",
        "timeline:ScrollTimeline",
        "script:50px",
        "time:25%",
        "seek:25px",
        "state:paused",
        "cancelled:0px",
        "beyond:150",
        "typed:15px/16px",
        "flex:row 0px",
        "done",
    ];
    assert_eq!(out.title.split(',').collect::<Vec<_>>(), want);
    let _ = r.shutdown();
}

/// Events of one frame: by when they happened, then in document order.
#[test]
fn animation_events_come_in_order() {
    let r = renderer();
    let url = file_url(&pages().join("animation-order.html"));
    let mut out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !out.title.starts_with("order:") && Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(Duration::from_millis(100)) {
            out.title = t;
        }
    }
    // (The first iterated the longest ago; the ends are now.)
    assert_eq!(
        out.title,
        "order:s0,s1,s2,s3,s4,s5,s6,s7,s8,s9,s10,s11,i0,i1,i2,i3,i4,i5,e6,e7,e8,e9,e10,e11"
    );
    let _ = r.shutdown();
}
