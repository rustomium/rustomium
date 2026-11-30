//! Regression tests for the engine fixes made for Acid3 (`cargo xtask
//! acid3`): each page under `tests/pages/acid3/` reduces one Acid3 subtest
//! and reports its results through `document.title`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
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
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

/// Loads `tests/pages/acid3/<name>.html` and returns its title.
fn title(name: &str) -> String {
    title_after(name, Duration::ZERO)
}

/// [`title`], also following title changes for `wait` after the load.
fn title_after(name: &str, wait: Duration) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/pages/acid3")
        .join(format!("{name}.html"));
    let r = renderer();
    let out = load_blocking(
        &r,
        NavigationId(1),
        &file_url(&path),
        VIEWPORT,
        Duration::from_secs(60),
    );
    assert!(out.complete, "{name} did not finish loading");
    let mut title = out.title;
    let deadline = std::time::Instant::now() + wait;
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let _ = r.shutdown();
    title
}

/// Acid3 test 0: `getComputedStyle().whiteSpace` (and `:last-child` after
/// a removal).
#[test]
fn computed_white_space() {
    assert_eq!(title("white-space"), "pre-wrap pre nowrap pre-line normal");
}

/// Acid3 test 1: tree walkers and node iterators over another frame's
/// nodes.
#[test]
fn traversal_of_another_frames_nodes() {
    assert_eq!(title("traversal-frames"), "walker current iterator");
}

/// Acid3 test 2: node iterators follow removals, also of the node being
/// filtered.
#[test]
fn node_iterator_follows_removals() {
    assert_eq!(
        title("node-iterator-removal"),
        "root t1 t2 t3 t4 t3 t2 t1 root:false | root t1 t2 t3 t4 t4 t3 t2 t1"
    );
}

/// Acid3 tests 4 and 53: `form.elements[i]` (the indexed getter inherited
/// from `HTMLCollection`).
#[test]
fn form_elements_indexed() {
    assert_eq!(title("form-elements"), "2 h x undefined 0,1 x h");
}

/// Acid3 test 30: `initUIEvent()` and `initMouseEvent()`.
#[test]
fn init_ui_and_mouse_events() {
    assert_eq!(
        title("init-ui-event"),
        "test:6:true test:2:false 3,4,true,1,true"
    );
}

/// Acid3 test 41: computed styles of elements inside `display: none`.
#[test]
fn computed_style_inside_display_none() {
    assert_eq!(
        title("hidden-computed-style"),
        "1/absolute 1/absolute rgb(0, 128, 0) 1/absolute 7"
    );
}

/// Acid3 tests 70 and 80: frames served with an XML MIME type are parsed as
/// XML, and a well-formedness or decoding error stops their scripts.
#[test]
fn xml_frames_by_content_type() {
    assert_eq!(title_after("xml-frames", Duration::from_secs(2)), "xml-ran");
}

/// Acid3's `empty.css` (served as `text/html`) must not apply.
#[test]
fn stylesheets_need_text_css() {
    assert_eq!(
        title("stylesheet-type"),
        "rgb(0, 0, 0) rgb(0, 128, 0) error"
    );
}

/// Acid3 tests 69, 74 and 79: `<object>` with a document is a nested
/// browsing context (`load`, `contentDocument`, `getSVGDocument()`); a
/// failed one fires `error` and shows its fallback content.
#[test]
fn object_documents() {
    assert_eq!(
        title_after("object", Duration::from_secs(3)),
        "html:load:html:false:true missing:error:null:null svg:load:svg:true:true"
    );
}

/// Acid3 test 72: `img.height` is the rendered height.
#[test]
fn img_rendered_size() {
    assert_eq!(title("img-size"), "10 10 20 10 7 1");
}

/// Acid3 test 72: `cssRules` is live.
#[test]
fn css_rules_are_live() {
    assert_eq!(title("css-rules-live"), "1 2 true b 1 b");
}

/// Acid3 test 48: `:visited` matches links to URLs this page's frames
/// navigated to; `:link` the others.
#[test]
fn visited_links_of_the_page() {
    assert_eq!(
        title_after("visited", Duration::from_secs(2)),
        "rgb(255, 0, 0) rgb(0, 0, 255) rgb(255, 0, 0)"
    );
}
