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
    // A cancelable wheel listener: left to the main thread.
    assert!(
        frame.scrollers[1]
            .main_thread
            .contains(MainThreadReasons::BLOCKING_WHEEL_LISTENER),
        "{:?}",
        frame.scrollers[1]
    );
    // The sticky box moves with its scroller on the compositor.
    assert_eq!(
        frame.scrollers[2].main_thread,
        MainThreadReasons::NONE,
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
    // (A new wheel gesture: the last one stays latched to #s.)
    compositor.end_wheel_gesture();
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

/// Applies the compositor's pending updates in the renderer; returns
/// their number.
fn sync(r: &RendererHandle, compositor: &mut CompositorScrollers) -> u64 {
    let (seq, offsets) = compositor.take_updates(0.0).expect("an update");
    r.send(ToRenderer::ScrollElements {
        seq,
        offsets: offsets.iter().map(|(id, v)| (*id, v.x, v.y)).collect(),
    });
    seq
}

#[test]
fn sticky_headers_scrollbars_and_keys_in_overflow_scrollers() {
    use rustomium_gfx::KeyScroll;
    use rustomium_gfx::scrollbar::{Axis, scrollbars};
    let r = renderer();
    let out = load(&r, &page_url("compositor_sticky.html"));
    assert!(out.title.starts_with("ready"), "{}", out.title);
    let frame = match out.frame {
        Some(f) if f.scrollers.len() == 3 => f,
        _ => frame_where(&r, |f| f.scrollers.len() == 3),
    };
    let (table, list, transformed) = (frame.scrollers[0], frame.scrollers[1], frame.scrollers[2]);
    // Sticky boxes stuck to the scrollers move on the compositor; one
    // with a transformed box in between stays on the main thread.
    assert_eq!(table.main_thread, MainThreadReasons::NONE, "{table:?}");
    assert_eq!(list.main_thread, MainThreadReasons::NONE, "{list:?}");
    assert!(
        transformed
            .main_thread
            .contains(MainThreadReasons::STICKY_DESCENDANTS),
        "{transformed:?}"
    );
    assert_eq!(table.max, Vec2::new(0.0, 630.0));

    // The wheel scrolls the table by 300 and the list by 200 on the
    // compositor: the header cells and the list's heading stay at the
    // top of their scrollports.
    let mut compositor = CompositorScrollers::new();
    compositor.update_tree(&frame.scrollers, frame.scroll_seq, 0.0);
    for (at, dy, id) in [(100.0, 300.0, table.id), (500.0, 200.0, list.id)] {
        let p = Point::new(at, 100.0);
        let chain = scroller_chain_at(&frame.list, p, Vec2::ZERO, &compositor.offsets(0.0));
        compositor.end_wheel_gesture();
        assert_eq!(
            compositor.wheel(&chain, 0.0, dy, 0.0, false),
            WheelOutcome::Scrolled(id)
        );
    }
    let img = composite(&frame.list, compositor.offsets(0.0));
    assert_eq!(img.pixel(100, 10), GREEN);
    assert_eq!(img.pixel(100, 60), BLUE);
    assert_eq!(img.pixel(500, 10), RED);
    assert_eq!(img.pixel(500, 40), BLUE);

    // Synced back: the renderer paints the same.
    let seq = sync(&r, &mut compositor);
    let frame = frame_where(&r, |f| f.scroll_seq == seq);
    assert_eq!(frame.scrollers[0].offset, Vec2::new(0.0, 300.0));
    let img = composite(&frame.list, ScrollerOffsets::default());
    assert_eq!(img.pixel(100, 10), GREEN);
    assert_eq!(img.pixel(500, 10), RED);
    compositor.update_tree(&frame.scrollers, frame.scroll_seq, 0.0);

    // Dragging the list's thumb to the end of its track (as the shell
    // does with the scrollbar it draws there).
    let ports = rustomium_gfx::scroller_ports(&frame.list, Vec2::ZERO, &compositor.offsets(0.0));
    let port = ports.iter().find(|p| p.id == list.id).expect("list port");
    assert_eq!(
        port.rect,
        rustomium_gfx::Rect::new(400.0, 0.0, 600.0, 200.0)
    );
    let node = *compositor.node(list.id).expect("node");
    let from = compositor.offset(list.id, 0.0).expect("offset");
    let bar = scrollbars(&node, port.rect, from, (true, false))
        .into_iter()
        .find(|b| b.axis == Axis::Vertical)
        .expect("vertical scrollbar");
    assert!(bar.thumb.x1 <= 600.0 && bar.thumb.x0 >= 580.0, "{bar:?}");
    compositor.scroll_to(list.id, bar.dragged(from, 1000.0), 0.0, false);
    sync(&r, &mut compositor);
    assert_eq!(wait_title(&r, "l "), "l 320");

    // Page Up in the table (the key scroller): 7/8 of its 200 px port.
    let chain = compositor.chain_of(table.id);
    assert_eq!(
        compositor.key(&chain, KeyScroll::Page(-1.0), 0.0, false),
        WheelOutcome::Scrolled(table.id)
    );
    sync(&r, &mut compositor);
    assert_eq!(wait_title(&r, "t "), "t 125");

    // Focusing a cell in the table (a press) makes the table the
    // scroller keys scroll.
    for down in [true, false] {
        r.send(ToRenderer::MouseButton {
            down,
            x: 30.0,
            y: 100.0,
            button: rustomium_renderer::MouseButton::Primary,
            modifiers: ClickModifiers::default(),
        });
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no FocusScroller");
        if let Ok(Some(FromRenderer::FocusScroller(id))) = r.recv_timeout(left) {
            assert_eq!(id, Some(table.id));
            break;
        }
    }
    let _ = r.shutdown();
}

#[test]
fn sticky_header_meets_the_scrollport_edge_at_fractional_scales() {
    // At 1.5x a scroller's border box top falls between device pixels
    // and its 1px border is one device pixel (2/3 px). Its clip (the
    // border box, snapped, less the border) and the sticky header at the
    // padding box's top must share a device pixel edge: no row of the
    // scrolled (red) content between the border (blue) and the header
    // (green), as painted and while the compositor scrolls.
    const SCALE: f32 = 1.5;
    let r = renderer();
    let viewport = Viewport {
        scale: SCALE,
        ..VIEWPORT
    };
    let url = page_url("compositor_sticky_seam.html");
    let out = load_blocking(&r, NavigationId(1), &url, viewport, Duration::from_secs(60));
    assert!(
        out.complete && out.title.starts_with("ready"),
        "{}",
        out.title
    );
    let frame = match out.frame {
        Some(f) if f.scrollers.first().is_some_and(|s| s.offset.y == 100.0) => f,
        _ => frame_where(&r, |f| {
            f.scrollers.first().is_some_and(|s| s.offset.y == 100.0)
        }),
    };
    let table = frame.scrollers[0];
    assert_eq!(table.main_thread, MainThreadReasons::NONE, "{table:?}");
    let draw = |offsets: ScrollerOffsets| {
        let mut ui = DisplayList::new();
        ui.push_scroll_offset(Vec2::ZERO);
        ui.push_scroller_offsets(Arc::new(offsets));
        ui.push_list(Arc::clone(&frame.list));
        ui.pop();
        ui.pop();
        CpuRenderer::deterministic().render(&ui, 1200, 900, SCALE, Color::WHITE)
    };
    // Border box top 10.3 px: device 15.45, snapped to 15; the border is
    // device row 15, the header rows 16 to 60 (30 px).
    let check = |img: &RgbaImage, what: &str| {
        let x = 75;
        assert_eq!(img.pixel(x, 14), [255, 255, 255, 255], "{what}: above");
        assert_eq!(img.pixel(x, 15), BLUE, "{what}: border");
        for y in 16..61 {
            assert_eq!(img.pixel(x, y), GREEN, "{what}: header row {y}");
        }
        assert_eq!(img.pixel(x, 61), RED, "{what}: content below");
    };
    check(&draw(ScrollerOffsets::default()), "as painted");
    // The compositor scrolls the table on by 50 px (75 device px) and back
    // up by 37 px (a fractional device offset).
    for y in [150.0, 63.0] {
        let offsets = ScrollerOffsets::new(vec![(table.id, Vec2::new(0.0, y))]);
        check(&draw(offsets), &format!("scrolled to {y}"));
    }
    let _ = r.shutdown();
}
