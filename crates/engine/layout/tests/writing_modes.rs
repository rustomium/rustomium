//! Vertical writing modes and orthogonal flows (CSS Writing Modes 4),
//! using the real cascade and the bundled font.

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{FragmentTree, Rect, Size, layout};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run(body: &str, css: &str) -> Doc {
    let html = format!(
        "<!DOCTYPE html><style>body {{ margin: 0; font: 16px/20px sans-serif }} {css}</style><body>{body}"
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

fn assert_rect(r: Rect, x: f32, y: f32, w: f32, h: f32) {
    assert!(
        (r.x - x).abs() < 0.05
            && (r.y - y).abs() < 0.05
            && (r.width - w).abs() < 0.05
            && (r.height - h).abs() < 0.05,
        "{r:?}, expected ({x}, {y}, {w}x{h})"
    );
}

#[test]
fn vertical_rl_blocks_stack_right_to_left() {
    let d = run(
        "<div id=w><div id=a></div><div id=b></div></div>",
        "#w { width: 300px; height: 100px; writing-mode: vertical-rl } #a, #b { width: 50px }",
    );
    assert_rect(d.rect("w"), 0.0, 0.0, 300.0, 100.0);
    assert_rect(d.rect("a"), 250.0, 0.0, 50.0, 100.0);
    assert_rect(d.rect("b"), 200.0, 0.0, 50.0, 100.0);
}

#[test]
fn vertical_lr_blocks_stack_left_to_right() {
    let d = run(
        "<div id=w><div id=a></div><div id=b></div></div>",
        "#w { width: 300px; height: 100px; writing-mode: vertical-lr } #a, #b { width: 50px; margin-left: 10px }",
    );
    assert_rect(d.rect("a"), 10.0, 0.0, 50.0, 100.0);
    assert_rect(d.rect("b"), 70.0, 0.0, 50.0, 100.0);
}

#[test]
fn orthogonal_percentage_padding() {
    let d = run(
        "<div id=o><div id=w><img width=50 height=50></div></div>",
        "#o { width: 200px; border: 3px solid } #w { height: 50px; writing-mode: vertical-rl; padding: 10% 25% 2.5% 50% }",
    );
    assert_rect(d.rect("w"), 3.0, 3.0, 200.0, 75.0);
}

#[test]
fn orthogonal_auto_width_wraps_in_available_height() {
    // Two 50px squares in a 75px tall column: they wrap into two columns.
    let d = run(
        "<div id=o><div id=w><div class=s></div><div class=s></div></div></div>",
        "#o { display: flex; width: 75px; height: 75px } \
         #w { flex-basis: max-content; flex-shrink: 0; min-width: 0; width: 300px; writing-mode: vertical-rl } \
         .s { float: left; width: 50px; height: 50px }",
    );
    assert_rect(d.rect("w"), 0.0, 0.0, 100.0, 75.0);
}

#[test]
fn orthogonal_column_flex_item_min_height() {
    let d = run(
        "<div id=o><div id=w><div id=c></div></div></div>",
        "#o { display: flex; flex-direction: column; width: 100px } \
         #w { flex-basis: 100px; height: 200px; width: 100px; writing-mode: vertical-rl } \
         #c { height: 100% }",
    );
    assert_rect(d.rect("w"), 0.0, 0.0, 100.0, 100.0);
    // (No contents: its block size, the width, is 0.)
    assert_rect(d.rect("c"), 100.0, 0.0, 0.0, 100.0);
}
