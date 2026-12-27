//! End-to-end tests of script execution in the renderer: local `file:`
//! pages run inline, external and deferred scripts, timers and
//! `requestAnimationFrame`; DOM changes repaint; input reaches handlers;
//! layout APIs, `fetch()`/XHR and navigation from scripts go through the
//! renderer. Test pages report results through `document.title` (the tab
//! title), and some frames are compared with golden PNGs (CPU renderer,
//! bundled font).
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test scripts
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, Disposition, Frame, FromRenderer, LoadOutcome, MouseButton, NavigationId,
    RendererHandle, RendererOptions, ToRenderer, TouchPhase, Viewport, load_blocking,
    spawn_renderer,
};

const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.002;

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

fn page_url(name: &str) -> String {
    file_url(&pages().join(name))
}

fn renderer(javascript: bool) -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            javascript,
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

fn raster(frame: &Frame) -> RgbaImage {
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    let w = (VIEWPORT.width * VIEWPORT.scale) as u32;
    let h = (VIEWPORT.height * VIEWPORT.scale) as u32;
    CpuRenderer::deterministic().render(&list, w, h, VIEWPORT.scale, frame.background)
}

fn check(name: &str, actual: &RgbaImage) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let path = dir.join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(&dir).expect("golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    if !diff.is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION) {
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

/// Collects messages until `stop` returns true or `timeout` passes;
/// returns them and the newest frame.
fn wait_for(
    r: &RendererHandle,
    timeout: Duration,
    mut stop: impl FnMut(&FromRenderer) -> bool,
) -> (Vec<FromRenderer>, Option<Arc<Frame>>) {
    let deadline = Instant::now() + timeout;
    let mut msgs = Vec::new();
    let mut frame = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Some(m)) = r.recv_timeout(left) else {
            break;
        };
        if matches!(m, FromRenderer::FrameReady { .. })
            && let Some(f) = r.frames().take()
        {
            frame = Some(f);
        }
        let done = stop(&m);
        msgs.push(m);
        if done {
            break;
        }
    }
    (msgs, frame)
}

fn title_of(msgs: &[FromRenderer]) -> Option<String> {
    msgs.iter().rev().find_map(|m| match m {
        FromRenderer::Title(t) => Some(t.clone()),
        _ => None,
    })
}

#[test]
fn scripts_build_the_dom_in_order() {
    let r = renderer(true);
    let out = load(&r, &page_url("script.html"));
    assert_eq!(
        out.title,
        "inline-head,external,inline-body,defer,DOMContentLoaded,load,timeout,raf"
    );
    check("script-dom", &raster(out.frame.as_ref().expect("frame")));
    let _ = r.shutdown();
}

#[test]
fn noscript_shows_with_javascript_disabled() {
    let r = renderer(false);
    let out = load(&r, &page_url("basic.html"));
    // The same picture as before scripts ran: <noscript> content shows.
    check("basic-nojs", &raster(out.frame.as_ref().expect("frame")));
    let out = load(&r, &page_url("script.html"));
    assert_eq!(out.title, "loading", "scripts must not run");
    let _ = r.shutdown();
}

#[test]
fn layout_apis_see_the_renderer_layout() {
    let r = renderer(true);
    let out = load(&r, &page_url("layout.html"));
    let expected = [
        "outer=30:20:230:130",
        "inner=52:35:50:20",
        "offset=17:10:50:20:outer",
        "client=220:5",
        "cs=50px:rgb(255, 0, 0):block:7px",
        "hidden=0:",
        "hit=inner",
        "win=800:600:1",
        "mq=true:false",
        "scrollH=true",
        "after=80:80",
    ];
    for e in expected {
        assert!(out.title.contains(e), "missing {e:?} in {:?}", out.title);
    }
    let _ = r.shutdown();
}

/// Stylesheet `<link>`s fire `load` once the sheet and its imports are
/// in, `error` when the sheet cannot be fetched (module loaders such as
/// webpack's CSS chunks wait for them: twitch.tv's chat never appeared).
#[test]
fn stylesheet_links_fire_load_and_error() {
    let r = renderer(true);
    let out = load(&r, &page_url("link-events.html"));
    assert_eq!(out.title, "dynamic load, missing error, parsed load");
    let _ = r.shutdown();
}

#[test]
fn fetch_and_xhr_load_local_files() {
    let r = renderer(true);
    let out = load(&r, &page_url("fetch.html"));
    // The page sets its title once all four requests have settled, which
    // may be after the load event (they do not delay it).
    let all = |t: &str| t.matches(" | ").count() == 3;
    let mut title = out.title;
    if !all(&title) {
        wait_for(&r, Duration::from_secs(60), |m| {
            if let FromRenderer::Title(t) = m {
                title.clone_from(t);
            }
            all(&title)
        });
    }
    assert_eq!(
        title,
        "cross:TypeError | fetch:200:true:hello from data.json:42 | missing:TypeError | xhr:200:4:42"
    );
    let _ = r.shutdown();
}

#[test]
fn clicks_reach_handlers_and_repaint() {
    let r = renderer(true);
    let out = load(&r, &page_url("click.html"));
    assert_eq!(out.title, "click");
    let mods = ClickModifiers::default();
    r.send(ToRenderer::PointerMove(Some((100.0, 60.0))));
    for down in [true, false] {
        r.send(ToRenderer::MouseButton {
            down,
            x: 100.0,
            y: 60.0,
            button: MouseButton::Primary,
            modifiers: mods,
        });
    }
    r.send(ToRenderer::Click {
        x: 100.0,
        y: 60.0,
        button: MouseButton::Primary,
        modifiers: mods,
    });
    let mut title = None;
    let (_, frame) = wait_for(&r, Duration::from_secs(10), |m| {
        if let FromRenderer::Title(t) = m {
            title = Some(t.clone());
        }
        title.is_some() && matches!(m, FromRenderer::FrameReady { .. })
    });
    let title = title.expect("the click handler set the title");
    assert_eq!(
        title,
        "mouseover,mouseenter,mousemove,pointerdown,mousedown,mouseup,click Clicked at 100,60 offset 50,20 trusted"
    );
    check("script-click", &raster(&frame.expect("a new frame")));

    // A prevented link click does not navigate.
    r.send(ToRenderer::Click {
        x: 60.0,
        y: 160.0,
        button: MouseButton::Primary,
        modifiers: mods,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(3),
        |m| matches!(m, FromRenderer::Title(t) if t == "link click prevented"),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("link click prevented"));
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, FromRenderer::OpenUrl { .. })),
        "{msgs:?}"
    );

    // Keys go to the document.
    r.send(ToRenderer::Key {
        down: true,
        key: "A".into(),
        code: "KeyA".into(),
        text: Some("A".into()),
        modifiers: ClickModifiers {
            shift: true,
            ..ClickModifiers::default()
        },
        repeat: false,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(3),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("key:")),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("key:A:KeyA:65:true"));
    let _ = r.shutdown();
}

/// A touch contact at `points` (start, moves, end).
fn touch_path(r: &RendererHandle, id: u64, points: &[(f32, f32)]) {
    let last = points.len() - 1;
    for (i, &(x, y)) in points.iter().enumerate() {
        let phase = match i {
            0 => TouchPhase::Start,
            i if i == last => TouchPhase::End,
            _ => TouchPhase::Move,
        };
        r.send(ToRenderer::Touch {
            phase,
            id,
            x,
            y,
            modifiers: ClickModifiers::default(),
        });
    }
}

#[test]
fn touches_tap_with_compatibility_mouse_events_and_pan() {
    let r = renderer(true);
    let out = load(&r, &page_url("touch.html"));
    assert_eq!(out.title, "touch");
    // A tap: pointer and touch events, then the compatibility mouse
    // events and the click.
    touch_path(&r, 7, &[(50.0, 40.0), (50.0, 40.0)]);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("tap")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some(
            "tap pointerdown:touch touchstart:1@50,40 pointerup:touch touchend:1@50,40 \
             mousedown mouseup click"
        )
    );
    // A vertical drag on `touch-action: pan-y` pans the scroller by the
    // moves (20 + 30 px; the lift is not a move): the pointer is canceled
    // and no click follows.
    touch_path(
        &r,
        8,
        &[
            (100.0, 200.0),
            (100.0, 180.0),
            (100.0, 150.0),
            (100.0, 120.0),
        ],
    );
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("pan")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("pan 50 pointercancel:touch touchend:1@100,120")
    );
    let _ = r.shutdown();
}

#[test]
fn custom_highlights_paint_with_their_highlight_styles() {
    let r = renderer(true);
    let out = load(&r, &page_url("highlight.html"));
    assert_eq!(out.title, "highlight");
    let frame = out.frame.expect("a frame");
    let img = raster(&frame);
    let s = VIEWPORT.scale;
    let px = |x: f32, y: f32| img.pixel((x * s) as u32, (y * s) as u32);
    // The highlighted first characters get the `::highlight(found)`
    // background; the rest of the line does not.
    assert_eq!(px(2.0, 2.0), [255, 255, 0, 255]);
    assert_eq!(px(300.0, 2.0), [255, 255, 255, 255]);
    let _ = r.shutdown();
}

#[test]
fn field_sizing_content_sizes_text_controls_to_their_value() {
    let r = renderer(true);
    let out = load(&r, &page_url("field-sizing.html"));
    assert_eq!(out.title, "fixed-wider grows placeholder rows");
    let _ = r.shutdown();
}

/// A trusted click at `(x, y)`: move, press, release, click.
fn click_at(r: &RendererHandle, x: f32, y: f32) {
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

#[test]
fn clicks_and_keys_reach_the_box_painted_on_top() {
    // A `z-index: 1` player early in the tree under a later, absolutely
    // positioned app shell (YouTube's watch page): hit testing follows the
    // painting order, so the click reaches the player's button (not the
    // shell's placeholder) and focuses the player for its keys.
    let r = renderer(true);
    let out = load(&r, &page_url("stacked-player.html"));
    assert_eq!(out.title, "stacked");
    click_at(&r, 200.0, 150.0);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("play") || t.contains("placeholder")),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("play:true"));
    r.send(ToRenderer::Key {
        down: true,
        key: "k".into(),
        code: "KeyK".into(),
        text: Some("k".into()),
        modifiers: ClickModifiers::default(),
        repeat: false,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.contains("key")),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("play:true key:k:true"));
    let _ = r.shutdown();
}

#[test]
fn queued_press_release_and_click_run_before_page_timers() {
    // The press handler is slow and starts a timer that the release
    // cancels (long-press detection): input queued together must all be
    // handled before the page's timers run.
    let r = renderer(true);
    let out = load(&r, &page_url("press-timers.html"));
    assert_eq!(out.title, "press");
    r.send(ToRenderer::Key {
        down: true,
        key: "x".into(),
        code: "KeyX".into(),
        text: Some("x".into()),
        modifiers: ClickModifiers::default(),
        repeat: false,
    });
    click_at(&r, 100.0, 100.0);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.contains("click")),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("down,up,click"));
    let _ = r.shutdown();
}

#[test]
fn scroll_containers_scroll_by_wheel_and_script() {
    // A fixed dialog as tall as the viewport whose content box scrolls:
    // the button below the fold is reached by scrolling the content.
    let r = renderer(true);
    let out = load(&r, &page_url("scroll-dialog.html"));
    assert_eq!(out.title, "ready 50 380 940 560");
    for _ in 0..2 {
        r.send(ToRenderer::Wheel {
            x: 300.0,
            y: 300.0,
            dx: 0.0,
            dy: 250.0,
            modifiers: ClickModifiers::default(),
            browser_scrolled: false,
        });
    }
    let (_, frame) = wait_for(&r, Duration::from_secs(3), |_| false);
    let frame = frame.expect("the scroll repaints");
    // The scroller is in the scroll tree (the browser's compositor scrolls
    // it), at the offset the wheel moved it to here.
    assert!(
        frame
            .scrollers
            .iter()
            .any(|s| s.offset.y >= 250.0 && !s.main_thread.any()),
        "the scroller is in the scroll tree: {:?}",
        frame.scrollers
    );
    click_at(&r, 150.0, 580.0);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("accepted")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("accepted after scroll top=380 max=380")
    );
    let _ = r.shutdown();
}

#[test]
fn navigation_scroll_and_popups_from_script() {
    let r = renderer(true);
    let url = page_url("nav.html");
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: url.clone(),
    });
    // The whole page load: a minute, like `load` (under a loaded machine's
    // full test run, 20 s were not always enough to even start it).
    let (msgs, _) = wait_for(&r, Duration::from_secs(60), |m| {
        matches!(m, FromRenderer::Navigate { .. })
    });
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("popup:null url:?step=1"),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| matches!(m, FromRenderer::UrlChanged { url, replace: false } if url.ends_with("nav.html?step=1"))),
        "{msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::ScrollTo { y, .. } if *y == 500.0)),
        "{msgs:?}"
    );
    // No user gesture: the popup was blocked.
    assert!(
        !msgs.iter().any(|m| matches!(
            m,
            FromRenderer::OpenUrl {
                disposition: Disposition::NewForegroundTab,
                ..
            }
        )),
        "{msgs:?}"
    );
    let nav = msgs.iter().find_map(|m| match m {
        FromRenderer::Navigate { url, replace } => Some((url.clone(), *replace)),
        _ => None,
    });
    let (to, replace) = nav.expect("location.href navigates");
    assert!(to.ends_with("second.html#from-script"), "{to}");
    assert!(!replace);
    let _ = r.shutdown();
}

#[test]
fn module_scripts_with_static_and_dynamic_imports() {
    let r = renderer(true);
    let out = load(&r, &page_url("module.html"));
    assert_eq!(out.title, "hello modules + dynamic import");
    let _ = r.shutdown();
}

#[test]
fn runaway_scripts_are_stopped() {
    // The endless loop is stopped by the per-task time budget (15 s for
    // headless renderers); parsing and the following scripts continue.
    let r = renderer(true);
    let start = Instant::now();
    let out = load(&r, &page_url("runaway.html"));
    assert_eq!(out.title, "survived after");
    assert!(start.elapsed() < Duration::from_secs(30));
    let _ = r.shutdown();
}

#[test]
fn iframes_render_receive_input_and_post_messages() {
    let r = renderer(true);
    let out = load(&r, &page_url("iframe.html"));
    // The frame's script ran in a 300x150 viewport and posted a message.
    assert_eq!(out.title, "ready 300x150");
    let mods = ClickModifiers::default();
    // A click inside the iframe (frame content box starts at 44,44).
    let (x, y) = (44.0 + 30.0, 44.0 + 30.0);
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
    let (_, frame) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.contains("clicked")),
    );
    let _ = frame;
    // Wheel over the short scrolling frame scrolls it (and repaints).
    r.send(ToRenderer::Wheel {
        x: 450.0,
        y: 80.0,
        dx: 0.0,
        dy: 60.0,
        modifiers: mods,
        browser_scrolled: false,
    });
    // Let the reply message reach the child and everything repaint.
    let (msgs, frame) = wait_for(&r, Duration::from_secs(3), |_| false);
    let title = title_of(&msgs);
    let _ = title;
    let frame = frame.expect("a new frame");
    check("iframe", &raster(&frame));
    assert!(
        frame
            .scroll_regions
            .iter()
            .any(|r| r.contains(rustomium_gfx::Point::new(450.0, 80.0))),
        "{:?}",
        frame.scroll_regions
    );
    let _ = r.shutdown();
}

#[test]
fn clicks_reach_an_iframe_above_a_fixed_click_catcher() {
    // reCAPTCHA's challenge bubble: clicks on the challenge iframe went to
    // the fixed catcher (painted, and hit, outside the bubble's stacking
    // context), which closed the challenge.
    let r = renderer(true);
    let out = load(&r, &page_url("iframe-bubble.html"));
    assert_eq!(out.title, "bubble");
    // Inside the tile (frame content box at 101,101).
    click_at(&r, 101.0 + 50.0, 101.0 + 50.0);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t != "bubble"),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("tile"));
    // Outside the bubble the catcher is hit.
    click_at(&r, 600.0, 400.0);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t == "closed"),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("closed"));
    let _ = r.shutdown();
}

#[test]
fn img_load_and_error_events_and_preloading() {
    let r = renderer(true);
    let url = page_url("img-events.html");
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(60),
        |m| matches!(m, FromRenderer::Title(t) if t != "loading" && !t.is_empty()),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("a-load:true:true,b-error:true:0,decode,pre-load:true"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

#[test]
fn a_frame_measures_itself_in_its_load_handler() {
    let r = renderer(true);
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: page_url("iframe-load-style.html"),
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(60),
        |m| matches!(m, FromRenderer::Title(t) if t != "loading" && !t.is_empty()),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("3px 106 3px"), "{msgs:?}");
    let _ = r.shutdown();
}

#[test]
fn svg_transform_lists_reflect_their_attributes() {
    let r = renderer(true);
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: page_url("svg-transform.html"),
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(60),
        |m| matches!(m, FromRenderer::Title(t) if t != "loading" && !t.is_empty()),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("rotate(30)|2|2|2"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

#[test]
fn img_preloading_from_a_frame_window() {
    let r = renderer(true);
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: page_url("img-events-frame.html"),
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(60),
        |m| matches!(m, FromRenderer::Title(t) if t != "loading" && !t.is_empty()),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("frame-preload:true"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

#[test]
fn a_page_that_never_goes_idle_still_answers_and_renders() {
    // Regression test for pages freezing their tab: tasks that keep
    // queueing tasks used to keep the renderer in its event loop forever
    // (no frames, no input, no answer to the browser's liveness probes).
    let r = renderer(true);
    // The page keeps changing, so it never counts as settled: wait for
    // its load event instead.
    assert!(r.send(ToRenderer::Resize(VIEWPORT)));
    assert!(r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: page_url("task-flood.html"),
    }));
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(30),
        |m| matches!(m, FromRenderer::Title(t) if t == "flooding"),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("flooding"));
    for seq in 1..=3 {
        let sent = Instant::now();
        assert!(r.send(ToRenderer::Ping(seq)));
        let (msgs, _) = wait_for(
            &r,
            Duration::from_secs(10),
            |m| matches!(m, FromRenderer::Pong(s) if *s == seq),
        );
        assert!(
            msgs.iter()
                .any(|m| matches!(m, FromRenderer::Pong(s) if *s == seq)),
            "probe {seq} was not answered"
        );
        assert!(
            sent.elapsed() < Duration::from_secs(3),
            "probe {seq} took {:?}",
            sent.elapsed()
        );
    }
    // Frames keep coming while the page runs.
    let (_, frame) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::FrameReady { .. })
    });
    assert!(frame.is_some(), "no frame while the page keeps running");
    let _ = r.shutdown();
}

#[test]
fn computed_style_has_custom_properties() {
    let r = renderer(true);
    let out = load(&r, &page_url("computed-style.html"));
    assert_eq!(out.title, "12px,2,24px;36px");
    let _ = r.shutdown();
}

#[test]
fn computed_style_declarations_and_rectangles() {
    let r = renderer(true);
    let out = load(&r, &page_url("computed-style-live.html"));
    assert_eq!(
        out.title,
        "30px rgb(1, 2, 3) 30px undefined true true true 30px true 40px rgb(1, 2, 3) true \
         NoModificationAllowedError true true true 45 7 0 true 3 0 true"
    );
    let _ = r.shutdown();
}

/// Rules added with insertRule() are parsed one by one: a rule left open
/// does not swallow the rules inserted after it (x.com's post composer
/// lost its icon sizes, and the icons filled the toolbar).
#[test]
fn inserted_rules_stay_separate() {
    let r = renderer(true);
    let out = load(&r, &page_url("cssom-insert-rule.html"));
    let green = "rgb(0, 128, 0)";
    assert_eq!(
        out.title,
        format!("{green} {green} {green} {green} {green}|20x20 20x20")
    );
    let _ = r.shutdown();
}

#[test]
fn svg_text_content_measures_its_text() {
    let r = renderer(true);
    let out = load(&r, &page_url("svg-text.html"));
    assert_eq!(
        out.title,
        "number true 14|true|true true|IndexSizeError|0|0|true|true 10 true true|true 50 true|true"
    );
    let _ = r.shutdown();
}

/// Layout and style queries from a frame's scripts are answered by the
/// frame's engine (Speedometer's React-Stockcharts sizes its chart from
/// `getComputedStyle(parent).width` inside the benchmark iframe).
#[test]
fn frame_scripts_get_computed_styles_and_geometry() {
    let r = renderer(true);
    let url = page_url("iframe-layout.html");
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(30),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("frame:")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("frame: 160px 4px 164 164"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

/// Each frame document loads its own `<link>` stylesheets: the limit on
/// stylesheets per document used to count those of every document a
/// frame ever showed, so after 64 of them frames rendered unstyled
/// (Speedometer, which loads every suite in a frame, ran from its third
/// iteration on without the suites' CSS: Editor-CodeMirror's editor grew
/// to the height of its 30 000 lines and took 15 s per step).
#[test]
fn frame_documents_load_their_own_stylesheets() {
    let r = renderer(true);
    let url = page_url("iframe-sheets.html");
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(120),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("sheets:")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("sheets: 70/70"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

/// The window's `load` does not wait for the `load` of a frame document
/// that is gone: it used to come 30 s late, when that wait timed out.
#[test]
fn load_does_not_wait_for_frame_documents_that_are_gone() {
    let r = renderer(true);
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: page_url("iframe-gone-load.html"),
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(20),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("load:")),
    );
    assert_eq!(title_of(&msgs).as_deref(), Some("load: done"), "{msgs:?}");
    let _ = r.shutdown();
}

/// A frame's `load` events (its window's, then the frame element's) wait
/// for the frame document's stylesheets and images, as in browsers: they
/// used to fire right after its `DOMContentLoaded`, before any of them
/// was even requested.
#[test]
fn frame_load_waits_for_its_subresources() {
    let r = renderer(true);
    let url = page_url("iframe-load-waits.html");
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url,
    });
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(60),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("frame load:")),
    );
    assert_eq!(
        title_of(&msgs).as_deref(),
        Some("frame load: 5/5"),
        "{msgs:?}"
    );
    let _ = r.shutdown();
}

#[test]
fn registered_custom_properties_from_script_and_cssom() {
    let r = renderer(true);
    let out = load(&r, &page_url("register-property.html"));
    assert_eq!(
        out.title,
        "7px|7px|1|--size|<length>|false|7px|11px|InvalidModificationError|SyntaxError|SyntaxError|SyntaxError|ok|TypeError|true|manual"
    );
    let _ = r.shutdown();
}
