//! Golden test of shadow DOM rendering: custom elements with shadow roots,
//! named and default slots with fallback content, `:host`, `:host()`,
//! `::slotted()`, the shadow cascade order and declarative shadow DOM —
//! style and layout traverse the flat tree.
//!
//! Re-bless with `RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test shadow_golden`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{NavigationId, RendererOptions, Viewport, load_blocking, spawn_renderer};

const VIEWPORT: Viewport = Viewport {
    width: 600.0,
    height: 400.0,
    scale: 1.0,
    dark: false,
};

#[test]
fn shadow_dom_slots_and_host_styles() {
    let page = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages/shadow.html");
    let url = format!(
        "file:///{}",
        page.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    let r = spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete && !out.error, "{url} did not load");
    assert_eq!(out.title, "Shadow DOM golden");
    let frame = out.frame.as_ref().expect("a frame");
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    let actual = CpuRenderer::deterministic().render(
        &list,
        VIEWPORT.width as u32,
        VIEWPORT.height as u32,
        1.0,
        frame.background,
    );
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let path = dir.join("shadow-dom.png");
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        actual.save_png(&path).expect("write golden");
    } else {
        let expected = RgbaImage::load_png(&path).expect("golden; run with RUSTOMIUM_BLESS=1");
        let diff = actual.compare(&expected, 24);
        if !diff.is_some_and(|d| d.differing_fraction() <= 0.002) {
            let failures =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/golden-failures");
            std::fs::create_dir_all(&failures).expect("failure dir");
            let out = failures.join("renderer-shadow-dom.png");
            actual.save_png(&out).expect("write actual");
            panic!(
                "shadow-dom differs from golden ({diff:?}); actual at {}",
                out.display()
            );
        }
    }
    let _ = r.shutdown();
}
