//! Pointer capture (Pointer Events 3 §9) through the renderer's real input
//! path: `setPointerCapture()` in a `pointerdown` listener retargets the
//! following pointer events and their mouse events to the capturing
//! element, `gotpointercapture` / `lostpointercapture` fire, `pointerup`
//! releases the capture implicitly, and removing the capturing element
//! hands the capture over to the document.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, MouseButton, NavigationId, RendererHandle, RendererOptions,
    ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 400.0,
    scale: 1.0,
    dark: false,
};

fn page_url(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/pages")
        .join(name);
    let s = p.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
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

fn wait_title(r: &RendererHandle, prefix: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no title starting with {prefix:?}");
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left) {
            eprintln!("title: {t}");
            if t.starts_with(prefix) {
                return t;
            }
        }
    }
}

fn move_to(r: &RendererHandle, x: f32, y: f32) {
    r.send(ToRenderer::PointerMove(Some((x, y))));
}

fn button(r: &RendererHandle, down: bool, x: f32, y: f32) {
    r.send(ToRenderer::MouseButton {
        down,
        x,
        y,
        button: MouseButton::Primary,
        modifiers: ClickModifiers::default(),
    });
}

/// Moves are coalesced: give the renderer a moment to take each one.
fn pause() {
    std::thread::sleep(Duration::from_millis(150));
}

/// Asserts that `log` holds the entries of `expected` in this order.
fn assert_in_order(log: &[&str], expected: &[&str]) {
    let mut at = 0;
    for e in expected {
        match log[at..].iter().position(|l| l == e) {
            Some(i) => at += i + 1,
            None => panic!("{e:?} missing (in this order) from {log:?}"),
        }
    }
}

#[test]
fn pointer_capture_retargets_pointer_events() {
    let r = renderer();
    let out = load_blocking(
        &r,
        NavigationId(1),
        &page_url("pointer_capture.html"),
        VIEWPORT,
        Duration::from_secs(60),
    );
    assert!(out.complete);

    // Press on #a, drag over #b, release over #b.
    move_to(&r, 50.0, 50.0);
    pause();
    button(&r, true, 50.0, 50.0);
    pause();
    move_to(&r, 250.0, 50.0);
    pause();
    move_to(&r, 260.0, 60.0);
    pause();
    button(&r, false, 260.0, 60.0);
    let title = wait_title(&r, "log ");
    let log: Vec<&str> = title["log ".len()..].split(' ').collect();
    assert_in_order(
        &log,
        &[
            "idle",
            "has=false",
            "unknown=NotFoundError",
            "release",
            "unknown=NotFoundError",
            "detached=InvalidStateError",
            "has",
            "unknown=false",
            "pointerover@a:1",
            "pointermove@a:1",
            "mousemove@a",
            // The listener on #a runs before the document's.
            "has=true",
            "pointerdown@a:1",
            "mousedown@a",
            "gotpointercapture@a:1",
            "pointermove@a:1",
            "mousemove@a",
            "pointerup@a:1",
            "lostpointercapture@a:1",
            "pointerout@a:1",
            "pointerover@b:1",
            "mouseup@a",
            "after",
            "has=false",
        ],
    );
    // While captured, nothing reached #b.
    let up = log.iter().position(|l| *l == "pointerup@a:1").unwrap();
    assert!(
        !log[..up].iter().any(|l| l.contains("@b")),
        "events reached #b while #a had the capture: {log:?}"
    );
    // Moves over #b now reach it.
    move_to(&r, 270.0, 50.0);
    pause();
    button(&r, true, 270.0, 50.0);
    button(&r, false, 270.0, 50.0);
    let title = wait_title(&r, "log ");
    let log: Vec<&str> = title["log ".len()..].split(' ').collect();
    assert_in_order(
        &log,
        &["pointermove@b:1", "pointerdown@b:1", "pointerup@b:1"],
    );
    assert!(!log.iter().any(|l| l.contains("capture@")), "{log:?}");

    // Press on #c (which captures the pointer and then removes itself on
    // its first captured move): the capture goes to the document.
    move_to(&r, 50.0, 250.0);
    pause();
    button(&r, true, 50.0, 250.0);
    pause();
    move_to(&r, 60.0, 250.0);
    pause();
    move_to(&r, 70.0, 250.0);
    pause();
    button(&r, false, 70.0, 250.0);
    let title = wait_title(&r, "log ");
    let log: Vec<&str> = title["log ".len()..].split(' ').collect();
    assert_in_order(
        &log,
        &[
            "pointerdown@c:1",
            "gotpointercapture@c:1",
            "pointermove@c:1",
            "lostpointercapture@document:1",
            "pointerup@body:1",
        ],
    );
}
