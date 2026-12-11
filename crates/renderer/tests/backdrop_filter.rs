//! `backdrop-filter` on a small box over a large page: the filter runs on
//! the backdrop behind the box (and as far around it as the filter reaches),
//! not on everything painted before it. Filtering the whole visible page
//! for each small blurred button made GitHub's pages take seconds per frame
//! and the renderer's filter cache hold over a gigabyte of results.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustomium_gfx::{DisplayItem, DisplayList};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking, spawn_renderer,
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

/// The sizes of the images `list` draws, nested lists included.
fn image_sizes(list: &DisplayList, out: &mut Vec<(u32, u32)>) {
    for item in list.items() {
        match item {
            DisplayItem::Image { image, .. } => out.push((image.width(), image.height())),
            DisplayItem::List(l) => image_sizes(l, out),
            _ => {}
        }
    }
}

#[test]
fn backdrop_filter_of_a_small_box_filters_only_around_it() {
    let r = renderer();
    let url = page_url("backdrop-small.html");
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    let list = Arc::clone(&out.frame.as_ref().expect("frame").list);
    let mut sizes = Vec::new();
    image_sizes(&list, &mut sizes);
    // The 40×20 box, blurred with 4px (reaching 12px): one filtered image
    // of about 64×44 pixels, not one of the page or the viewport.
    assert_eq!(sizes.len(), 1, "one filtered backdrop: {sizes:?}");
    let (w, h) = sizes[0];
    assert!(
        (40..=72).contains(&w) && (20..=52).contains(&h),
        "backdrop filtered over {w}×{h} pixels"
    );
    let _ = r.shutdown();
}
