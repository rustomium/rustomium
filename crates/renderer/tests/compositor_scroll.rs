//! Compositor scrolling of `overflow` scrollers: the renderer's frames
//! carry a scroll tree and scroller groups; the browser-side compositor
//! (`rustomium_gfx::CompositorScrollers`, driven here as the browser's
//! shell drives it) scrolls a scroller under synthetic wheel input and
//! draws the new offset without a new frame; the renderer then takes the
//! offset (`scrollTop`, a `scroll` event) and paints it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{
    Affine, Color, CompositorScrollers, CpuRenderer, DisplayList, MainThreadReasons, Point,
    RgbaImage, ScrollerOffsets, Vec2, WheelOutcome, scroller_chain_at,
};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, Frame, FromRenderer, LoadOutcome, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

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

/// The next frame the renderer sends that satisfies `ok`.
fn frame_where(r: &RendererHandle, ok: impl Fn(&Frame) -> bool) -> Arc<Frame> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(f) = r.frames().take()
            && ok(&f)
        {
            return f;
        }
        assert!(Instant::now() < deadline, "no such frame");
        let _ = r.recv_timeout(Duration::from_millis(50));
    }
}

/// Draws a page's list as the browser's compositor does (document not
/// scrolled), with the scrollers at `offsets`.
fn composite(page: &Arc<DisplayList>, offsets: ScrollerOffsets) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_transform(Affine::IDENTITY);
    ui.push_scroll_offset(Vec2::ZERO);
    ui.push_scroller_offsets(Arc::new(offsets));
    ui.push_list(Arc::clone(page));
    ui.pop();
    ui.pop();
    ui.pop();
    CpuRenderer::deterministic().render(&ui, 800, 600, 1.0, Color::WHITE)
}

#[test]
fn wheel_over_an_overflow_scroller_is_composited_then_synced_back() {
    let r = renderer();
    let out = load(&r, &page_url("compositor_scroll.html"));
    assert!(out.title.starts_with("ready"), "{}", out.title);
    let frame = match out.frame {
        Some(f) if f.scrollers.len() == 3 => f,
        _ => frame_where(&r, |f| f.scrollers.len() == 3),
    };
    // The scroll tree: three scrollers side by side, 500 px of content in
    // 200 px ports (the sticky one 20 px more).
    let s = frame.scrollers[0];
    assert_eq!(s.max, Vec2::new(0.0, 300.0));
    assert_eq!(s.offset, Vec2::ZERO);
    assert_eq!(s.main_thread, MainThreadReasons::NONE, "{s:?}");
    // A cancelable wheel listener, a sticky box: left to the main thread.
    assert!(
        frame.scrollers[1]
            .main_thread
            .contains(MainThreadReasons::BLOCKING_WHEEL_LISTENER),
        "{:?}",
        frame.scrollers[1]
    );
    assert!(
        frame.scrollers[2]
            .main_thread
            .contains(MainThreadReasons::STICKY_DESCENDANTS),
        "{:?}",
        frame.scrollers[2]
    );

    // The compositor: hit test, scroll, draw — no renderer involved.
    let mut compositor = CompositorScrollers::new();
    compositor.update_tree(&frame.scrollers, frame.scroll_seq, 0.0);
    let at = Point::new(100.0, 100.0);
    let chain = scroller_chain_at(&frame.list, at, Vec2::ZERO, &compositor.offsets(0.0));
    assert_eq!(chain, vec![s.id]);
    assert_eq!(
        compositor.wheel(&chain, 0.0, 250.0, 0.0, false),
        WheelOutcome::Scrolled(s.id)
    );
    let img = composite(&frame.list, compositor.offsets(0.0));
    // Content y 270 (the positioned green box) and 400 (blue), clipped
    // to the port; the page below it untouched.
    assert_eq!(img.pixel(100, 20), GREEN);
    assert_eq!(img.pixel(100, 150), BLUE);
    assert_eq!(img.pixel(100, 250), [255, 255, 255, 255]);
    // The scrollers left to the main thread are not moved by the wheel.
    let blocking = Point::new(300.0, 100.0);
    let chain = scroller_chain_at(&frame.list, blocking, Vec2::ZERO, &compositor.offsets(0.0));
    assert_eq!(
        compositor.wheel(&chain, 0.0, 100.0, 0.0, false),
        WheelOutcome::MainThread
    );

    // Synced back: the page hears of the wheel, then of the scroll.
    r.send(ToRenderer::Wheel {
        x: at.x,
        y: at.y,
        dx: 0.0,
        dy: 250.0,
        modifiers: ClickModifiers::default(),
        browser_scrolled: true,
    });
    let (seq, offsets) = compositor.take_updates(0.0).expect("an update");
    r.send(ToRenderer::ScrollElements {
        seq,
        offsets: offsets.iter().map(|(id, v)| (*id, v.x, v.y)).collect(),
    });
    assert_eq!(wait_title(&r, "scrolled"), "scrolled 250 wheels 1");
    // The next frame is painted at the new offset and says so.
    let frame = frame_where(&r, |f| f.scroll_seq == seq);
    assert_eq!(frame.scrollers[0].offset, Vec2::new(0.0, 250.0));
    compositor.update_tree(&frame.scrollers, frame.scroll_seq, 0.0);
    assert_eq!(compositor.offset(s.id, 0.0), Some(Vec2::new(0.0, 250.0)));
    for img in [
        composite(&frame.list, compositor.offsets(0.0)),
        composite(&frame.list, ScrollerOffsets::default()),
    ] {
        assert_eq!(img.pixel(100, 20), GREEN);
        assert_eq!(img.pixel(100, 150), BLUE);
    }
    // A script scrolls it back (a click, hit where the content now is):
    // the renderer's offset wins.
    r.send(ToRenderer::Click {
        x: 100.0,
        y: 100.0,
        button: rustomium_renderer::MouseButton::Primary,
        modifiers: ClickModifiers::default(),
    });
    let frame = frame_where(&r, |f| f.scrollers[0].offset == Vec2::ZERO);
    compositor.update_tree(&frame.scrollers, frame.scroll_seq, 0.0);
    assert_eq!(compositor.offset(s.id, 0.0), Some(Vec2::ZERO));
    let img = composite(&frame.list, compositor.offsets(0.0));
    assert_eq!(img.pixel(100, 20), RED);
    let _ = r.shutdown();
}
