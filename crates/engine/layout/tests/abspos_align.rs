//! Alignment of absolutely positioned boxes (CSS Align 3 §5.1 / §6.1, CSS
//! Position 3 §4), using the real cascade and the bundled font.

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
    fn rect(&self, id: &str) -> Rect {
        let n: NodeId = self
            .dom
            .all_nodes()
            .find(|&n| self.dom.get_attribute(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("no element #{id}"));
        self.tree
            .bounding_box(n)
            .unwrap_or_else(|| panic!("#{id} has no box"))
    }
}

macro_rules! assert_approx {
    ($a:expr, $b:expr) => {{
        let (a, b): (f32, f32) = ($a, $b);
        assert!(
            (a - b).abs() < 0.05,
            "{} = {a}, expected {b}",
            stringify!($a)
        );
    }};
}

/// An abspos box with a 20x20 child in a 100x100 positioned container at
/// the origin.
fn item(container: &str, style: &str) -> Rect {
    let doc = run(
        &format!(
            r#"<div style="position: relative; width: 100px; height: 100px; {container}"><div id=a style="position: absolute; {style}"><div style="width: 20px; height: 20px"></div></div></div>"#
        ),
        "",
    );
    doc.rect("a")
}

#[test]
fn self_alignment_in_the_inset_modified_containing_block() {
    // `normal` stretches; other values shrink to fit and align.
    let r = item("", "inset: 10px");
    assert_eq!((r.width, r.height), (80.0, 80.0));
    let r = item("", "inset: 10px; justify-self: center; align-self: end");
    assert_eq!((r.x, r.y, r.width, r.height), (40.0, 70.0, 20.0, 20.0));
    let r = item("", "inset: 10px; justify-self: start; align-self: stretch");
    assert_eq!((r.x, r.width, r.height), (10.0, 20.0, 80.0));
    // `start` follows the containing block, `self-start` the box.
    assert_approx!(
        item("direction: rtl", "inset: 10px; justify-self: start").x,
        70.0
    );
    assert_approx!(
        item("", "inset: 10px; justify-self: self-start; direction: rtl").x,
        70.0
    );
    assert_approx!(
        item("direction: rtl", "inset: 10px; justify-self: left").x,
        10.0
    );
    // Margins are part of the aligned box.
    let r = item(
        "",
        "inset: 10px; margin: 5px; justify-self: end; align-self: center",
    );
    assert_eq!((r.x, r.y), (65.0, 40.0));
}

#[test]
fn overflowing_aligned_boxes_stay_in_the_containing_block() {
    // A 70px wide box in a 50px IMCB (left 40, right 10): centered it would
    // end at 100 + 0; at 80px wide it would overflow the containing block
    // and is shifted back in.
    let r = item(
        "",
        "left: 40px; right: 10px; top: 0; justify-self: center; width: 70px",
    );
    assert_approx!(r.x, 30.0);
    let r = item(
        "",
        "left: 40px; right: 10px; top: 0; justify-self: center; width: 80px",
    );
    assert_approx!(r.x, 20.0);
    // Larger than the containing block: at its start.
    let r = item(
        "",
        "left: 40px; right: 10px; top: 0; justify-self: end; width: 120px",
    );
    assert_approx!(r.x, 0.0);
    // `unsafe` overflows.
    let r = item(
        "",
        "left: 40px; right: 10px; top: 0; justify-self: unsafe end; width: 120px",
    );
    assert_approx!(r.x, -30.0);
    // `normal` keeps CSS 2's over-constrained position.
    let r = item("", "left: 40px; right: 10px; top: 0; width: 120px");
    assert_approx!(r.x, 40.0);
}

#[test]
fn static_position_alignment_in_block_containers() {
    // Inline axis: the parent's content box; block axis: the static
    // position line.
    let doc = run(
        r#"<div style="position: relative; width: 100px; height: 100px"><div style="height: 30px"></div><div style="padding: 0 10px; justify-items: center"><div id=a style="position: absolute; width: 20px; height: 20px"></div><div id=b style="position: absolute; width: 20px; height: 20px; justify-self: end; align-self: end"></div></div></div>"#,
        "",
    );
    let a = doc.rect("a");
    assert_eq!((a.x, a.y), (40.0, 30.0));
    let b = doc.rect("b");
    assert_eq!((b.x, b.y), (70.0, 10.0));
}

/// Grid area of an abspos box in a positioned 2x2 grid (columns 50px
/// 100px, rows 30px 60px) with 10px padding.
fn grid_area(style: &str, nested: bool) -> Rect {
    let abs = format!(
        r#"<div id=a style="position: absolute; width: 100%; height: 100%; {style}"></div>"#
    );
    let item = if nested {
        format!("<div>{abs}</div>")
    } else {
        abs
    };
    let doc = run(
        &format!(
            r#"<div style="display: grid; position: relative; grid: 30px 60px / 50px 100px; width: 150px; height: 90px; padding: 10px">{item}</div>"#
        ),
        "",
    );
    doc.rect("a")
}

#[test]
fn grid_areas_are_the_containing_block_of_abspos_descendants() {
    let r = grid_area("grid-column: 2 / 3; grid-row: 1 / 2", false);
    assert_eq!((r.x, r.y, r.width, r.height), (60.0, 10.0, 100.0, 30.0));
    // Also for descendants of grid items (§9.1); without insets they stay
    // at their static position (in the first item, in column 1).
    let r = grid_area("grid-column: 2 / 3; grid-row: 1 / 2", true);
    assert_eq!((r.x, r.y, r.width, r.height), (10.0, 10.0, 100.0, 30.0));
    let r = grid_area(
        "grid-column: 2 / 3; grid-row: 2 / 3; left: 5px; top: 0",
        true,
    );
    assert_eq!((r.x, r.y, r.width, r.height), (65.0, 40.0, 100.0, 60.0));
    // `auto` lines and lines outside the grid are the padding edges; an
    // unknown name is an implicit line after the explicit grid.
    let r = grid_area("grid-column: 4 / 2; grid-row: auto / 2", false);
    assert_eq!((r.x, r.y, r.width, r.height), (60.0, 0.0, 110.0, 40.0));
    let r = grid_area("grid-column: foo / 2", false);
    assert_eq!((r.x, r.width), (60.0, 110.0));
}

#[test]
fn an_empty_grid_has_no_implicit_tracks() {
    let doc = run(
        r#"<div style="display: grid; position: relative; width: 100px; height: 50px; padding: 5px"><div id=a style="position: absolute; width: 100%; height: 100%; grid-column: 2; grid-row: 2"></div></div>"#,
        "",
    );
    let r = doc.rect("a");
    assert_eq!((r.x, r.y, r.width, r.height), (0.0, 0.0, 110.0, 60.0));
}

#[test]
fn static_position_follows_the_parent_direction() {
    // CSS 2 §10.3.7: the static position is on the parent's start side,
    // whatever the box's own direction.
    let doc = run(
        r#"<div style="position: relative; width: 100px; height: 100px; direction: rtl; padding: 0 5px"><div></div><div id=a style="position: absolute; width: 20px; height: 20px; direction: ltr"></div></div><div style="position: relative; width: 100px; height: 100px; padding: 0 5px"><div></div><div id=b style="position: absolute; width: 20px; height: 20px; direction: rtl"></div></div>"#,
        "",
    );
    assert_approx!(doc.rect("a").x, 85.0);
    assert_approx!(doc.rect("b").x, 5.0);
}

#[test]
fn stretch_sizes_replaced_boxes_keeping_their_ratio() {
    let doc = run(
        r#"<div style="position: relative; width: 60px; height: 60px"><canvas id=a width=10 height=10 style="position: absolute; inset: 5px 10px; justify-self: stretch; align-self: start"></canvas><canvas id=b width=10 height=10 style="position: absolute; inset: 5px 10px; place-self: stretch"></canvas><canvas id=c width=10 height=10 style="position: absolute; inset: 5px 10px"></canvas></div>"#,
        "",
    );
    let a = doc.rect("a");
    assert_eq!((a.width, a.height), (40.0, 40.0));
    let b = doc.rect("b");
    assert_eq!((b.width, b.height), (40.0, 50.0));
    // `normal` does not stretch replaced boxes.
    let c = doc.rect("c");
    assert_eq!((c.width, c.height), (10.0, 10.0));
}

#[test]
fn anchor_center_without_a_default_anchor_is_center() {
    // No box has a default anchor box (anchor positioning is not
    // implemented): `anchor-center` aligns as `center` (CSS Anchor
    // Positioning 1 §5.3), in the inset-modified containing block and in
    // the static-position rectangle.
    let r = item(
        "",
        "inset: 10px; justify-self: anchor-center; align-self: anchor-center",
    );
    assert_eq!((r.x, r.y, r.width, r.height), (40.0, 40.0, 20.0, 20.0));
    let doc = run(
        r#"<div style="position: relative; width: 100px; height: 100px"><div style="height: 30px"></div><div><div id=a style="position: absolute; width: 20px; height: 20px; justify-self: anchor-center; align-self: anchor-center"></div><div id=b style="position: absolute; width: 20px; height: 20px; place-self: center"></div></div></div>"#,
        "",
    );
    let (a, b) = (doc.rect("a"), doc.rect("b"));
    assert_eq!((a.x, a.y), (40.0, 20.0));
    assert_eq!((a.x, a.y), (b.x, b.y));
}

#[test]
fn static_position_before_the_containing_block_and_tables() {
    // The static position is 100px before the containing block's left
    // edge (100px wide): a table gets at most the containing block's
    // width, other boxes the 200px from there to its right edge.
    let cells =
        r#"<span style="display: inline-block; width: 20px; height: 10px"></span> "#.repeat(9);
    let doc = run(
        &format!(
            r#"<div style="position: relative; width: 100px; height: 100px; margin-left: 100px"><div style="margin-left: -100px"><table id=a style="position: absolute; border-spacing: 0"><td style="padding: 0">{cells}</td></table><div id=b style="position: absolute; top: 50px">{cells}</div></div></div>"#
        ),
        "",
    );
    let a = doc.rect("a");
    assert_approx!(a.x, 0.0);
    assert!(a.width <= 100.05, "table width {}", a.width);
    let b = doc.rect("b");
    assert_approx!(b.x, 0.0);
    assert!(b.width > 150.0, "block width {}", b.width);
}
