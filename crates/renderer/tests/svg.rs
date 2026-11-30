//! End-to-end SVG rendering through the renderer: inline `<svg>` styled
//! by page CSS (`fill: currentColor`, a hidden `<use>` sprite, gradients,
//! text), `<img src=*.svg>` at several sizes, an SVG `mask` and an SVG
//! `background-image`; at 1x and 2x (vector content stays crisp).
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test svg
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    LoadOutcome, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.002;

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

fn load(r: &RendererHandle, url: &str, viewport: Viewport) -> LoadOutcome {
    let out = load_blocking(r, NavigationId(1), url, viewport, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    out
}

fn raster(out: &LoadOutcome, viewport: Viewport) -> RgbaImage {
    let frame = out.frame.as_ref().expect("a frame");
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    let w = (viewport.width * viewport.scale) as u32;
    let h = (viewport.height * viewport.scale) as u32;
    CpuRenderer::deterministic().render(&list, w, h, viewport.scale, frame.background)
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

#[test]
fn inline_svg_and_svg_images() {
    let r = renderer();
    let url = file_url(&pages().join("svg.html"));
    let vp = Viewport {
        width: 480.0,
        height: 180.0,
        scale: 1.0,
        dark: false,
    };
    let out = load(&r, &url, vp);
    let img = raster(&out, vp);
    // The first octicon is painted with the muted text colour (#57606a).
    let muted = (0..img.width.min(40))
        .flat_map(|x| (18..44).map(move |y| (x, y)))
        .any(|(x, y)| img.pixel(x, y) == [0x57, 0x60, 0x6a, 255]);
    assert!(muted, "currentColor octicon not painted");
    check("svg", &img);
    let vp2 = Viewport { scale: 2.0, ..vp };
    let out = load(&r, &url, vp2);
    check("svg-2x", &raster(&out, vp2));
    let _ = r.shutdown();
}

/// CSS filter functions and SVG `<filter>` references on HTML elements,
/// and filters in inline SVG.
#[test]
fn filters_on_html_and_svg() {
    let r = renderer();
    let url = file_url(&pages().join("filters.html"));
    let vp = Viewport {
        width: 240.0,
        height: 160.0,
        scale: 1.0,
        dark: false,
    };
    let out = load(&r, &url, vp);
    let img = raster(&out, vp);
    let near = |p: [u8; 4], e: [u8; 4]| p.iter().zip(e).all(|(a, b)| a.abs_diff(b) <= 2);
    // grayscale(1) of red.
    let g = img.pixel(20, 20);
    assert!(
        g[0] == g[1] && g[1] == g[2] && g[0] > 40 && g[0] < 80,
        "{g:?}"
    );
    // An SVG filter replaces the box with a flood.
    assert!(
        near(img.pixel(70, 20), [0, 128, 0, 255]),
        "{:?}",
        img.pixel(70, 20)
    );
    // feOffset moves the box (and the filter region clips the rest).
    assert!(
        near(img.pixel(105, 5), [255, 255, 255, 255]),
        "{:?}",
        img.pixel(105, 5)
    );
    assert!(
        near(img.pixel(135, 35), [0, 0, 255, 255]),
        "{:?}",
        img.pixel(135, 35)
    );
    // blur(0) changes nothing.
    assert!(
        near(img.pixel(155, 5), [0, 0, 255, 255]),
        "{:?}",
        img.pixel(155, 5)
    );
    // A blurred SVG rect: soft edges, solid middle.
    let edge = img.pixel(10, 110);
    assert!(edge[2] > edge[0] && edge[0] > 80, "{edge:?}");
    assert!(
        near(img.pixel(30, 110), [0, 0, 255, 255]),
        "{:?}",
        img.pixel(30, 110)
    );
    // Text on the path is drawn near it.
    let inked = (60..200).any(|x| (95..112).any(|y| img.pixel(x, y)[0] < 128));
    assert!(inked, "textPath not drawn");
    let _ = r.shutdown();
}

/// HTML content of `<foreignObject>`: laid out in its viewport, moved by
/// the SVG transforms and clipped to the viewport.
#[test]
fn foreign_object_content() {
    let r = renderer();
    let url = file_url(&pages().join("foreign-object.html"));
    let vp = Viewport {
        width: 200.0,
        height: 100.0,
        scale: 1.0,
        dark: false,
    };
    let out = load(&r, &url, vp);
    let img = raster(&out, vp);
    let near = |p: [u8; 4], e: [u8; 4]| p.iter().zip(e).all(|(a, b)| a.abs_diff(b) <= 2);
    // The div at (30, 20) in the page, clipped to 40 x 30.
    assert!(
        near(img.pixel(31, 21), [0, 128, 0, 255]),
        "{:?}",
        img.pixel(31, 21)
    );
    assert!(
        near(img.pixel(68, 48), [0, 128, 0, 255]),
        "{:?}",
        img.pixel(68, 48)
    );
    assert!(
        near(img.pixel(72, 25), [255, 255, 255, 255]),
        "{:?}",
        img.pixel(72, 25)
    );
    assert!(
        near(img.pixel(35, 52), [255, 255, 255, 255]),
        "{:?}",
        img.pixel(35, 52)
    );
    // Block layout inside the second one; hidden content stays hidden.
    assert!(
        near(img.pixel(110, 10), [0, 0, 255, 255]),
        "{:?}",
        img.pixel(110, 10)
    );
    assert!(
        near(img.pixel(110, 30), [255, 255, 255, 255]),
        "{:?}",
        img.pixel(110, 30)
    );
    let _ = r.shutdown();
}
