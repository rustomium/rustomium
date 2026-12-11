//! Multi-column layout tests (CSS Multicol 1), using the real cascade and
//! the bundled font.

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{FragmentTree, Point, Rect, Size, layout};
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

    fn rects(&self, id: &str) -> Vec<Rect> {
        self.tree.border_boxes(self.node(id))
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
fn blocks_are_balanced_into_columns() {
    // Three columns of 100px with 10px gaps; six 20px blocks: two per column.
    let d = run(
        "<div id=m><div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div><div id=f></div></div>",
        "#m { width: 320px; columns: 3; column-gap: 10px } #m > div { height: 20px }",
    );
    assert_rect(d.rect("m"), 0.0, 0.0, 320.0, 40.0);
    assert_rect(d.rect("a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("b"), 0.0, 20.0, 100.0, 20.0);
    assert_rect(d.rect("c"), 110.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("e"), 220.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("f"), 220.0, 20.0, 100.0, 20.0);
}

#[test]
fn column_width_sets_the_count() {
    // column-width: 100px in 330px with a 1em (16px) gap: 2 columns of 157px.
    let d = run(
        "<div id=m><div id=a></div><div id=b></div></div>",
        "#m { width: 330px; column-width: 100px } #m > div { height: 20px }",
    );
    assert_rect(d.rect("a"), 0.0, 0.0, 157.0, 20.0);
    assert_rect(d.rect("b"), 173.0, 0.0, 157.0, 20.0);
}

#[test]
fn a_tall_block_is_sliced() {
    let d = run(
        "<div id=m><div id=a></div></div>",
        "#m { width: 210px; columns: 2; column-gap: 10px } #a { height: 300px; border-top: 5px solid }",
    );
    assert_rect(d.rect("m"), 0.0, 0.0, 210.0, 152.5);
    let parts = d.rects("a");
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_rect(parts[0], 0.0, 0.0, 100.0, 152.5);
    assert_rect(parts[1], 110.0, 0.0, 100.0, 152.5);
    // Hit testing follows the slices.
    let hit = d.tree.hit_test(Point::new(150.0, 50.0)).expect("hit");
    assert_eq!(hit.node, d.node("a"));
}

#[test]
fn lines_go_to_the_next_column() {
    // Four 20px lines in two columns: two per column (orphans and widows 2).
    let d = run(
        "<div id=m><p id=p>aa bb cc dd</p></div>",
        "#m { width: 90px; columns: 2; column-gap: 10px } p { margin: 0; width: 40px }",
    );
    let parts = d.rects("p");
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_rect(d.rect("m"), 0.0, 0.0, 90.0, 40.0);
    assert_rect(parts[1], 50.0, 0.0, 40.0, 40.0);
}

#[test]
fn forced_breaks_and_fill_auto() {
    let d = run(
        "<div id=m><div id=a></div><div id=b></div><div id=c></div></div>",
        "#m { width: 320px; height: 100px; columns: 3; column-gap: 10px; column-fill: auto } #m > div { height: 20px } #b { break-before: column }",
    );
    assert_rect(d.rect("a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("b"), 110.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("c"), 110.0, 20.0, 100.0, 20.0);
}

#[test]
fn overflow_columns_with_a_height() {
    let d = run(
        "<div id=m><div id=a></div><div id=b></div><div id=c></div></div>",
        "#m { width: 210px; height: 20px; columns: 2; column-gap: 10px } #m > div { height: 20px }",
    );
    assert_rect(d.rect("c"), 220.0, 0.0, 100.0, 20.0);
}

#[test]
fn spanners_split_the_columns() {
    let d = run(
        "<div id=m><div id=a></div><div id=b></div><div><h2 id=s></h2></div><div id=c></div><div id=d></div></div>",
        "#m { width: 210px; columns: 2; column-gap: 10px } #m div { height: 20px } #m > div:nth-child(3) { height: auto } #s { column-span: all; height: 30px; margin: 0 }",
    );
    assert_rect(d.rect("a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("b"), 110.0, 0.0, 100.0, 20.0);
    assert_rect(d.rect("s"), 0.0, 20.0, 210.0, 30.0);
    assert_rect(d.rect("c"), 0.0, 50.0, 100.0, 20.0);
    assert_rect(d.rect("d"), 110.0, 50.0, 100.0, 20.0);
    assert_rect(d.rect("m"), 0.0, 0.0, 210.0, 70.0);
}

#[test]
fn intrinsic_width_of_columns() {
    // Shrink-to-fit: three columns of the content's 50px plus two 10px gaps.
    let d = run(
        "<div id=m><div></div></div>",
        "#m { float: left; columns: 3; column-gap: 10px } #m > div { width: 50px; height: 10px }",
    );
    // (The empty block is broken into the three columns.)
    assert_rect(d.rect("m"), 0.0, 0.0, 170.0, 10.0 / 3.0);
}

#[test]
fn content_overflowing_a_box_continues_in_the_next_columns() {
    let d = run(
        "<div id=m><div id=c><div id=g></div></div></div>",
        "#m { width: 320px; columns: 3; column-gap: 10px } #c { height: 100px } #g { height: 300px }",
    );
    let g = d.rects("g");
    assert_eq!(g.len(), 3, "{g:?}");
    assert_rect(g[2], 220.0, 0.0, 100.0, 100.0);
    // The box itself ends in the first column.
    assert_rect(d.rects("c")[0], 0.0, 0.0, 100.0, 100.0);
    assert_rect(d.rects("c")[1], 110.0, 0.0, 100.0, 0.0);
}

#[test]
fn percentage_heights_resolve_against_the_column_height() {
    let d = run(
        "<div id=m><div id=r><div id=a></div></div></div>",
        "#m { columns: 2; height: 200px; column-fill: auto } #r { position: relative; height: 100% } #a { position: absolute; bottom: 0; width: 50px; height: 120px }",
    );
    assert_rect(d.rect("a"), 0.0, 80.0, 50.0, 120.0);
}

#[test]
fn no_break_before_a_block_in_an_inline() {
    // (Not between the empty anonymous block before #c and #c: no break
    // fits, the column overflows.)
    let d = run(
        "<div id=m><div id=o><span><div id=c><div id=a></div></div></span></div></div>",
        "#m { columns: 2; column-gap: 10px; column-fill: auto; width: 210px; height: 100px } #o { border-top: 10px solid } #c { padding-bottom: 50px } #a { contain: size; height: 90px }",
    );
    assert_rect(d.rect("a"), 0.0, 10.0, 100.0, 90.0);
}

#[test]
fn absolutely_positioned_boxes_take_room_when_balancing() {
    let d = run(
        "<div id=m><div class=b></div><div class=b></div><div style='position: relative'><div style='position: absolute; height: 100px'></div></div></div>",
        "#m { columns: 2; width: 200px; column-gap: 0 } .b { contain: size; height: 100px }",
    );
    assert_rect(d.rect("m"), 0.0, 0.0, 200.0, 200.0);
}

#[test]
fn absolutely_positioned_boxes_continue_in_later_columns() {
    let d = run(
        "<div id=m><div id=x style='height: 50px'></div><div id=r style='position: relative'><div id=y style='height: 60px'></div><div id=a></div></div></div>",
        "#m { columns: 3; column-gap: 50px; column-fill: auto; width: 400px; height: 100px } #a { position: absolute; width: 10px; height: 120px }",
    );
    let a = d.rects("a");
    assert_eq!(a.len(), 2, "{a:?}");
}

#[test]
fn monolithic_absolutely_positioned_boxes_are_not_broken() {
    let d = run(
        "<div id=m><div class=b></div><div style='position: relative; height: 100px'><div class='a b'></div></div><div style='position: relative'><div id=last class='a b'></div></div></div>",
        "#m { columns: 2; width: 200px; column-gap: 0 } .b { contain: size; height: 100px } .a { position: absolute; width: 10px }",
    );
    assert_rect(d.rect("m"), 0.0, 0.0, 200.0, 200.0);
    assert_rect(d.rect("last"), 100.0, 0.0, 10.0, 100.0);
}

#[test]
fn empty_floats_are_sliced() {
    let d = run(
        "<div id=m><div><div id=f></div></div><div id=c></div></div>",
        "#m { columns: 3; column-gap: 0; column-fill: auto; width: 300px; height: 100px } #f { float: left; width: 15px; height: 250px } #c { clear: left; height: 1px }",
    );
    assert_eq!(d.rects("f").len(), 3, "{:?}", d.rects("f"));
    assert_rect(d.rect("c"), 200.0, 50.0, 100.0, 1.0);
}

#[test]
fn layout_containment_is_not_monolithic() {
    // (CSS Containment 2 §3.2: forced breaks are allowed inside a box with
    // layout containment, which is sliced like any block container.)
    let d = run(
        "<div id=m><div id=c><div id=a></div><div id=b></div></div></div>",
        "#m { width: 210px; columns: 2; column-gap: 10px; column-fill: auto; height: 100px } \
         #c { contain: layout } #c > div { height: 30px } #b { break-before: column }",
    );
    assert_rect(d.rect("a"), 0.0, 0.0, 100.0, 30.0);
    assert_rect(d.rect("b"), 110.0, 0.0, 100.0, 30.0);
    assert_eq!(d.rects("c").len(), 2);
}

#[test]
fn breaks_inside_layout_containment_do_not_propagate() {
    // (A forced break before the first child of a box with layout
    // containment is not a break before the box.)
    let d = run(
        "<div id=m><div id=y></div><div id=c><div id=o></div></div></div>",
        "#m { width: 210px; columns: 2; column-gap: 10px; column-fill: auto; height: 100px } \
         #y, #o { height: 30px } #c { contain: layout; padding-top: 10px } \
         #o { break-before: column }",
    );
    assert_rect(d.rect("y"), 0.0, 0.0, 100.0, 30.0);
    assert_rect(d.rect("o"), 0.0, 40.0, 100.0, 30.0);
}
