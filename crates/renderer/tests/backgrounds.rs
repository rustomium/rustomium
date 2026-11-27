//! End-to-end tests of CSS images and dynamic state: a local page with a
//! `background-image` (fetched and decoded by the renderer after layout),
//! a gradient mask and `:hover` / `:active` rules, driven with pointer
//! events; frames are compared before and after.
//!
//! Re-bless the golden with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test backgrounds
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    Frame, FromRenderer, MouseButton, NavigationId, PageCursor, RendererHandle, RendererOptions,
    ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 320.0,
    height: 280.0,
    scale: 1.0,
    dark: false,
};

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

fn raster(frame: &Frame) -> RgbaImage {
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    CpuRenderer::deterministic().render(
        &list,
        VIEWPORT.width as u32,
        VIEWPORT.height as u32,
        1.0,
        frame.background,
    )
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

/// Sends a pointer move (flushed by a secondary-button release, which
/// makes the renderer process the coalesced move at once) and waits for
/// the next frame, collecting the messages seen.
fn move_and_wait(r: &RendererHandle, x: f32, y: f32) -> (Arc<Frame>, Vec<FromRenderer>) {
    r.send(ToRenderer::PointerMove(Some((x, y))));
    r.send(ToRenderer::MouseButton {
        down: false,
        x,
        y,
        button: MouseButton::Secondary,
        modifiers: Default::default(),
    });
    wait_frame(r)
}

fn wait_frame(r: &RendererHandle) -> (Arc<Frame>, Vec<FromRenderer>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut msgs = Vec::new();
    while Instant::now() < deadline {
        if let Ok(Some(msg)) = r.recv_timeout(Duration::from_millis(200)) {
            let ready = matches!(msg, FromRenderer::FrameReady { .. });
            msgs.push(msg);
            if ready {
                // Let any follow-up messages (cursor) arrive.
                while let Ok(Some(m)) = r.recv_timeout(Duration::from_millis(100)) {
                    msgs.push(m);
                }
                if let Some(f) = r.frames().take() {
                    return (f, msgs);
                }
            }
        }
    }
    panic!("no frame; messages: {msgs:?}");
}

#[test]
fn background_image_loads_and_hover_restyles() {
    let r = renderer();
    let url =
        file_url(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages/backgrounds.html"));
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "page did not finish loading");
    let first = out.frame.expect("frame");
    let before = raster(&first);
    check("backgrounds", &before);
    // #tiles at (0,0) with a 4px border: the tiled logo is inside.
    assert_ne!(
        before.pixel(10, 10),
        [255, 255, 255, 255],
        "background image painted"
    );
    // #box: 20px margin below #tiles (128px tall) → y 148..208, x 20..140.
    assert_eq!(before.pixel(80, 178), [0, 0, 255, 255]);

    let (hovered, msgs) = move_and_wait(&r, 80.0, 178.0);
    let img = raster(&hovered);
    assert_eq!(img.pixel(80, 178), [0, 200, 0, 255], ":hover applies");
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::Cursor(PageCursor::Pointer))),
        "cursor: pointer reported; messages: {msgs:?}"
    );

    // Pressing the primary button activates.
    r.send(ToRenderer::MouseButton {
        down: true,
        x: 80.0,
        y: 178.0,
        button: MouseButton::Primary,
        modifiers: Default::default(),
    });
    let (active, _) = wait_frame(&r);
    assert_eq!(
        raster(&active).pixel(80, 178),
        [200, 0, 0, 255],
        ":active applies"
    );
    r.send(ToRenderer::MouseButton {
        down: false,
        x: 80.0,
        y: 178.0,
        button: MouseButton::Primary,
        modifiers: Default::default(),
    });
    let (released, _) = wait_frame(&r);
    assert_eq!(raster(&released).pixel(80, 178), [0, 200, 0, 255]);

    // Leaving the box restores the colour and the cursor.
    let (left, msgs) = move_and_wait(&r, 300.0, 270.0);
    assert_eq!(
        raster(&left).pixel(80, 178),
        [0, 0, 255, 255],
        ":hover removed"
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::Cursor(PageCursor::Default))),
        "default cursor reported; messages: {msgs:?}"
    );
    let _ = r.shutdown();
}

#[test]
fn frame_documents_load_their_css_images() {
    // CSS images used only by a frame document were never fetched (the
    // frame engines' wanted images were not collected): reCAPTCHA's
    // challenge buttons and logo were missing.
    let r = renderer();
    let url = file_url(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages/iframe-background.html"),
    );
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "page did not finish loading");
    let mut img = raster(&out.frame.expect("frame"));
    // The same image at the same offset in the frame and in the page.
    let same = |img: &RgbaImage| (0..64).all(|i| img.pixel(i, i) == img.pixel(100 + i, i));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !same(&img) && Instant::now() < deadline {
        img = raster(&wait_frame(&r).0);
    }
    assert_ne!(
        img.pixel(132, 32),
        [255, 255, 255, 255],
        "page image painted"
    );
    assert!(same(&img), "frame image painted like the page's");
    let _ = r.shutdown();
}
