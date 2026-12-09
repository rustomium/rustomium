//! End-to-end tests of the renderer: local `file:` pages go through the
//! network service, encoding sniffing, parsing, external stylesheets
//! (with `@import`), image decoding, style, layout and paint, and the
//! frames are compared with golden PNGs (CPU renderer, bundled font).
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test golden
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, LoadOutcome, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking, spawn_renderer,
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
    // Serialize every message, as across a real process boundary.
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

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

#[test]
fn basic_page_with_stylesheet_and_images() {
    let r = renderer();
    let url = file_url(&pages().join("basic.html"));
    let out = load(&r, &url, VIEWPORT);
    assert_eq!(out.title, "Golden test page");
    assert!(!out.error);
    assert_eq!(out.url, url);
    check("basic", &raster(&out, VIEWPORT));
    let _ = r.shutdown();
}

#[test]
fn basic_page_at_2x_uses_srcset() {
    let r = renderer();
    let url = file_url(&pages().join("basic.html"));
    let vp = Viewport {
        width: 400.0,
        height: 300.0,
        scale: 2.0,
        dark: false,
    };
    let out = load(&r, &url, vp);
    check("basic-2x", &raster(&out, vp));
    let _ = r.shutdown();
}

#[test]
fn meta_charset_is_honoured() {
    let r = renderer();
    let out = load(&r, &file_url(&pages().join("cp1251.html")), VIEWPORT);
    assert_eq!(out.title, "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
    let _ = r.shutdown();
}

#[test]
fn document_character_set_is_the_sniffed_encoding() {
    let r = renderer();
    let out = load(
        &r,
        &file_url(&pages().join("charset-script.html")),
        VIEWPORT,
    );
    assert_eq!(out.title, "windows-1251 windows-1251");
    let _ = r.shutdown();
}

#[test]
fn missing_file_shows_an_error_page() {
    let r = renderer();
    let url = file_url(&pages().join("does-not-exist.html"));
    let out = load(&r, &url, VIEWPORT);
    assert!(out.error);
    assert!(out.frame.is_some());
    assert!(out.title.contains("does-not-exist") || !out.title.is_empty());
    let _ = r.shutdown();
}

#[test]
fn internal_pages_and_links() {
    let r = renderer();
    let out = load(&r, "rustomium://newtab/", VIEWPORT);
    assert_eq!(out.title, "New Tab");
    check("newtab", &raster(&out, VIEWPORT));
    // Find a link by hovering: each probe is a pointer move followed by a
    // button release, which makes the renderer process the (otherwise
    // coalesced) move right away and in order; a batch of probes is then
    // checked by waiting until the renderer is quiet. Rows are probed as a
    // batch and a hit row is narrowed down by bisection, so the search does
    // not depend on per-message timing.
    let frame = out.frame.expect("frame");
    let probe = |points: &[(i32, i32)]| -> Option<String> {
        for &(x, y) in points {
            r.send(ToRenderer::PointerMove(Some((x as f32, y as f32))));
            r.send(ToRenderer::MouseButton {
                down: false,
                x: x as f32,
                y: y as f32,
                button: rustomium_renderer::MouseButton::Secondary,
                modifiers: Default::default(),
            });
        }
        r.send(ToRenderer::PointerMove(None));
        r.send(ToRenderer::MouseButton {
            down: false,
            x: -1.0,
            y: -1.0,
            button: rustomium_renderer::MouseButton::Secondary,
            modifiers: Default::default(),
        });
        let mut found = None;
        while let Ok(Some(msg)) = r.recv_timeout(Duration::from_millis(400)) {
            if let FromRenderer::Hover(Some(url)) = msg {
                found.get_or_insert(url);
            }
        }
        found
    };
    let mut link = None;
    for y in (0..frame.document_height as i32).step_by(8) {
        let mut row: Vec<(i32, i32)> = (0..800).step_by(10).map(|x| (x, y)).collect();
        if probe(&row).is_none() {
            continue;
        }
        while row.len() > 1 {
            let right = row.split_off(row.len() / 2);
            if probe(&row).is_none() {
                row = right;
            }
        }
        if let Some(url) = probe(&row) {
            link = Some((row[0].0, row[0].1, url));
            break;
        }
    }
    let (x, y, url) = link.expect("a link on the new tab page");
    assert!(url.starts_with("https://"), "{url}");
    r.send(ToRenderer::Click {
        x: x as f32,
        y: y as f32,
        button: rustomium_renderer::MouseButton::Middle,
        modifiers: Default::default(),
    });
    let mut opened = None;
    while let Ok(Some(msg)) = r.recv_timeout(Duration::from_secs(5)) {
        if let FromRenderer::OpenUrl { url, disposition } = msg {
            opened = Some((url, disposition));
            break;
        }
    }
    assert_eq!(
        opened,
        Some((url, rustomium_renderer::Disposition::NewBackgroundTab))
    );
    let _ = r.shutdown();
}

#[test]
fn hostile_data_url_documents_do_not_crash() {
    let r = renderer();
    // Malformed encodings, a fake huge PNG, unclosed markup and deep nesting.
    let html = format!(
        "<meta charset=shift_jis>\u{fffd}<p>\x7f<img src='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAJxAAACcQCAYAAAA'>{}",
        "<div>".repeat(5000)
    );
    let url = format!("data:text/html;base64,{}", base64(html.as_bytes()));
    let out = load(&r, &url, VIEWPORT);
    assert!(out.frame.is_some());
    let _ = r.shutdown();
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn web_fonts_woff_and_woff2() {
    let r = renderer();
    let url = file_url(&pages().join("webfont.html"));
    let out = load(&r, &url, VIEWPORT);
    assert_eq!(out.title, "Web fonts");
    check("webfont", &raster(&out, VIEWPORT));
    let _ = r.shutdown();
}

#[test]
fn registered_custom_properties_tailwind_style() {
    // Borders, shadows, rings, translations and gradients built from
    // variables that only `@property` rules give values (Tailwind CSS v4).
    let r = renderer();
    let url = file_url(&pages().join("registered-properties.html"));
    let out = load(&r, &url, VIEWPORT);
    assert_eq!(out.title, "Registered custom properties");
    check("registered-properties", &raster(&out, VIEWPORT));
    let _ = r.shutdown();
}

#[test]
fn text_overflow_ellipsis_and_line_clamp() {
    // Ellipsis titles in a card grid, a table cell, a right-to-left line
    // and a three-line `-webkit-line-clamp` paragraph.
    let r = renderer();
    let url = file_url(&pages().join("text-overflow.html"));
    let out = load(&r, &url, VIEWPORT);
    assert_eq!(out.title, "Text overflow and line clamp");
    check("text-overflow", &raster(&out, VIEWPORT));
    let _ = r.shutdown();
}
