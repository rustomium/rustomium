//! `<button>` boxes centre their contents vertically (HTML Rendering
//! §15.5.2, "button layout"), whatever gives them their height.

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{FragmentTree, Rect, Size, layout};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

/// Lays out `body`; every `<i>` is a block 20px high.
fn run(body: &str) -> Doc {
    let html = format!(
        "<!DOCTYPE html><style>body {{ margin: 0; font: 16px/20px sans-serif }} \
         button {{ border: 0; padding: 0; width: 100px; font: inherit; vertical-align: top }} \
         i {{ display: block; height: 20px }}</style><body>{body}"
    );
    let (dom, doc) = Dom::parse_html(&html, Default::default());
    let device = Device {
        viewport_width: 800.0,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(&dom, doc, &styles, &mut fonts, Size::new(800.0, 600.0));
    Doc { dom, tree }
}

impl Doc {
    fn node(&self, id: &str) -> NodeId {
        self.dom
            .all_nodes()
            .find(|&n| self.dom.get_attribute(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("no element #{id}"))
    }

    fn rect(&self, id: &str) -> Rect {
        self.tree
            .bounding_box(self.node(id))
            .unwrap_or_else(|| panic!("#{id} has no box"))
    }
}

/// How far below the top of the button in `html` its `<i id=i>` is, and the
/// button's height.
fn offset(html: &str) -> (f32, f32) {
    let d = run(html);
    let (b, i) = (d.rect("b"), d.rect("i"));
    (i.y - b.y, b.height)
}

#[track_caller]
fn check(html: &str, expected: (f32, f32)) {
    let got = offset(html);
    assert!(
        (got.0 - expected.0).abs() < 0.05 && (got.1 - expected.1).abs() < 0.05,
        "{html}: {got:?}, expected {expected:?}"
    );
}

#[test]
fn contents_are_centred_whatever_gives_the_height() {
    check(
        "<button id=b style='height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='min-height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='display: block; height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
    check(
        "<div style='height: 120px'><button id=b style='height: 50%'><i id=i></i></button></div>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='height: 60px; box-sizing: border-box; padding: 10px 0 20px'><i id=i></i></button>",
        (15.0, 60.0),
    );
    check(
        "<button id=b style='height: 60px; box-sizing: content-box; padding: 10px 0'><i id=i></i></button>",
        (30.0, 80.0),
    );
    check(
        "<div style='position: relative; height: 60px'><button id=b style='position: absolute; top: 0; bottom: 0; height: auto; align-self: stretch'><i id=i></i></button></div>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='position: absolute; height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='float: left; height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
    check(
        "<button id=b style='overflow: hidden; height: 60px'><i id=i></i></button>",
        (20.0, 60.0),
    );
}

#[test]
fn stretched_items_centre_their_contents() {
    check(
        "<div style='display: flex; height: 60px'><button id=b><i id=i></i></button></div>",
        (20.0, 60.0),
    );
    check(
        "<div style='display: flex; flex-direction: column; height: 60px'><button id=b style='flex: 1'><i id=i></i></button></div>",
        (20.0, 60.0),
    );
    check(
        "<div style='display: grid; height: 60px'><button id=b><i id=i></i></button></div>",
        (20.0, 60.0),
    );
    // Not stretched: nothing to centre in.
    check(
        "<div style='display: flex; height: 60px; align-items: start'><button id=b><i id=i></i></button></div>",
        (0.0, 20.0),
    );
}

#[test]
fn contents_that_fill_or_overflow_start_at_the_top() {
    check("<button id=b><i id=i></i></button>", (0.0, 20.0));
    check(
        "<button id=b style='height: 10px'><i id=i></i></button>",
        (0.0, 10.0),
    );
    // Two lines are centred together.
    check(
        "<button id=b style='height: 60px'><i id=i></i><i></i></button>",
        (10.0, 60.0),
    );
}

#[test]
fn flex_and_grid_buttons_align_their_own_contents() {
    check(
        "<button id=b style='display: flex; align-items: start; height: 60px'><i id=i></i></button>",
        (0.0, 60.0),
    );
    check(
        "<button id=b style='display: flex; align-items: end; height: 60px'><i id=i></i></button>",
        (40.0, 60.0),
    );
    check(
        "<button id=b style='display: grid; align-content: end; height: 60px'><i id=i></i></button>",
        (40.0, 60.0),
    );
}

#[test]
fn align_content_says_otherwise() {
    check(
        "<button id=b style='align-content: start; height: 60px'><i id=i></i></button>",
        (0.0, 60.0),
    );
    check(
        "<button id=b style='align-content: end; height: 60px'><i id=i></i></button>",
        (40.0, 60.0),
    );
}

/// What is positioned in the button without insets moves with its contents;
/// with insets it does not.
#[test]
fn positioned_descendants() {
    let abs = "position: absolute; width: 5px; height: 5px";
    let d = run(&format!(
        "<button id=b style='position: relative; height: 60px'><i></i><i id=s style='{abs}'></i>\
         <i id=t style='{abs}; top: 3px'></i></button>"
    ));
    assert!((d.rect("s").y - 40.0).abs() < 0.05, "{:?}", d.rect("s"));
    assert!((d.rect("t").y - 3.0).abs() < 0.05, "{:?}", d.rect("t"));
}

/// Buttons on a line are aligned by the centred text.
#[test]
fn the_baseline_is_that_of_the_centred_text() {
    let d = run(
        "<button id=b style='height: 60px; vertical-align: baseline'>x</button>\
         <button id=c style='vertical-align: baseline'>x</button>",
    );
    let (b, c) = (d.rect("b"), d.rect("c"));
    assert!((c.y - b.y - 20.0).abs() < 0.05, "{b:?} {c:?}");
}
