//! Grid layout behaviour tests (CSS Grid Layout 2), using the real cascade
//! and the bundled font.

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

fn assert_rect(d: &Doc, id: &str, x: f32, y: f32, w: f32, h: f32) {
    let r = d.rect(id);
    assert!(
        (r.x - x).abs() < 0.05
            && (r.y - y).abs() < 0.05
            && (r.width - w).abs() < 0.05
            && (r.height - h).abs() < 0.05,
        "#{id} = {r:?}, expected ({x}, {y}, {w}x{h})"
    );
}

#[test]
fn fixed_and_fr_columns() {
    let d = run(
        r#"<div class=g><div id=a></div><div id=b></div><div id=c></div><div id=e></div></div>"#,
        ".g { display: grid; width: 400px; grid-template-columns: 100px 1fr 2fr; grid-auto-rows: 30px }",
    );
    assert_rect(&d, "a", 0.0, 0.0, 100.0, 30.0);
    assert_rect(&d, "b", 100.0, 0.0, 100.0, 30.0);
    assert_rect(&d, "c", 200.0, 0.0, 200.0, 30.0);
    // Auto-placed into the next row.
    assert_rect(&d, "e", 0.0, 30.0, 100.0, 30.0);
}

#[test]
fn gaps_and_repeat() {
    let d = run(
        r#"<div class=g><div id=a></div><div id=b></div><div id=c></div><div id=e></div></div>"#,
        ".g { display: grid; width: 320px; grid-template-columns: repeat(3, 1fr); gap: 10px 10px; grid-auto-rows: 20px }",
    );
    assert_rect(&d, "a", 0.0, 0.0, 100.0, 20.0);
    assert_rect(&d, "b", 110.0, 0.0, 100.0, 20.0);
    assert_rect(&d, "c", 220.0, 0.0, 100.0, 20.0);
    assert_rect(&d, "e", 0.0, 30.0, 100.0, 20.0);
}

#[test]
fn explicit_placement_and_negative_lines() {
    let d = run(
        r#"<div class=g><div id=a style="grid-column: 2 / -1; grid-row: 2"></div><div id=b style="grid-column: -2; grid-row: 1"></div><div id=c style="grid-area: 1 / 1 / 3 / 2"></div></div>"#,
        ".g { display: grid; width: 300px; grid-template-columns: 100px 100px 100px; grid-template-rows: 40px 50px }",
    );
    assert_rect(&d, "a", 100.0, 40.0, 200.0, 50.0);
    assert_rect(&d, "b", 200.0, 0.0, 100.0, 40.0);
    assert_rect(&d, "c", 0.0, 0.0, 100.0, 90.0);
}

#[test]
fn named_areas() {
    let d = run(
        r#"<div class=g><div id=m style="grid-area: main"></div><div id=h style="grid-area: head"></div><div id=s style="grid-area: side"></div></div>"#,
        r#".g { display: grid; width: 300px; grid-template-areas: "head head" "side main"; grid-template-columns: 100px 1fr; grid-template-rows: 30px 60px }"#,
    );
    assert_rect(&d, "h", 0.0, 0.0, 300.0, 30.0);
    assert_rect(&d, "s", 0.0, 30.0, 100.0, 60.0);
    assert_rect(&d, "m", 100.0, 30.0, 200.0, 60.0);
}

#[test]
fn named_lines_and_spans() {
    let d = run(
        r#"<div class=g><div id=a style="grid-column: content-start / content-end"></div><div id=b style="grid-column: span 2 / end"></div></div>"#,
        ".g { display: grid; width: 400px; grid-template-columns: [full-start] 50px [content-start] 1fr 1fr [content-end] 50px [full-end end]; grid-auto-rows: 10px }",
    );
    assert_rect(&d, "a", 50.0, 0.0, 300.0, 10.0);
    assert_rect(&d, "b", 200.0, 10.0, 200.0, 10.0);
}

#[test]
fn dense_auto_flow_backfills_holes() {
    let css = ".g { display: grid; width: 300px; grid-template-columns: repeat(3, 100px); grid-auto-rows: 10px } .w { grid-column: span 2 }";
    let body = r#"<div class=g><div id=a></div><div id=b class=w></div><div id=c class=w></div><div id=e></div></div>"#;
    let sparse = run(body, css);
    // a at (0,0); b spans 2 → cols 2-3 row 1; c spans 2 → row 2 cols 1-2; e → row 2 col 3.
    assert_rect(&sparse, "a", 0.0, 0.0, 100.0, 10.0);
    assert_rect(&sparse, "b", 100.0, 0.0, 200.0, 10.0);
    assert_rect(&sparse, "c", 0.0, 10.0, 200.0, 10.0);
    assert_rect(&sparse, "e", 200.0, 10.0, 100.0, 10.0);
    let css2 = format!("{css} .g {{ grid-auto-flow: row dense }} #a {{ grid-column: 2 }}");
    let dense = run(body, &css2);
    // a at col 2; b (span 2) does not fit before it → row 2; e fills col 1 of row 1.
    assert_rect(&dense, "a", 100.0, 0.0, 100.0, 10.0);
    assert_rect(&dense, "e", 0.0, 0.0, 100.0, 10.0);
}

#[test]
fn column_auto_flow() {
    let d = run(
        r#"<div class=g><div id=a></div><div id=b></div><div id=c></div></div>"#,
        ".g { display: grid; grid-auto-flow: column; grid-template-rows: 20px 20px; grid-auto-columns: 50px }",
    );
    assert_rect(&d, "a", 0.0, 0.0, 50.0, 20.0);
    assert_rect(&d, "b", 0.0, 20.0, 50.0, 20.0);
    assert_rect(&d, "c", 50.0, 0.0, 50.0, 20.0);
}

#[test]
fn auto_tracks_size_to_content_and_stretch() {
    let d = run(
        r#"<div class=g><div id=a><div style="width: 60px; height: 25px"></div></div><div id=b></div></div>"#,
        ".g { display: grid; width: 300px; grid-template-columns: auto auto }",
    );
    // Both auto columns grow to their max-content then share the free space.
    let a = d.rect("a");
    let b = d.rect("b");
    assert_approx!(a.width + b.width, 300.0);
    assert_approx!(a.width - b.width, 60.0);
    // Row: the item height; items stretch to the row.
    assert_approx!(a.height, 25.0);
    assert_approx!(b.height, 25.0);
}

#[test]
fn minmax_and_fit_content() {
    let d = run(
        r#"<div class=g><div id=a><span class=ib></span> <span class=ib></span></div><div id=b><div style="width: 30px"></div></div><div id=c></div></div>"#,
        ".g { display: grid; width: 500px; grid-template-columns: fit-content(100px) fit-content(100px) minmax(50px, 1fr); grid-auto-rows: 10px } .ib { display: inline-block; width: 60px }",
    );
    assert_approx!(d.rect("a").width, 100.0);
    assert_approx!(d.rect("b").width, 30.0);
    assert_approx!(d.rect("c").width, 370.0);
}

#[test]
fn spanning_item_distributes_over_auto_tracks() {
    let d = run(
        r#"<div class=g><div id=a style="grid-column: span 2"><div style="width: 200px; height: 5px"></div></div><div id=b></div><div id=c></div></div>"#,
        ".g { display: inline-grid; grid-template-columns: auto auto; grid-auto-rows: 10px }",
    );
    // The 200px spanning item is shared equally by the two auto columns.
    assert_approx!(d.rect("b").width, 100.0);
    assert_approx!(d.rect("c").width, 100.0);
    assert_approx!(d.rect("a").width, 200.0);
}

#[test]
fn fr_columns_respect_min_content() {
    let d = run(
        r#"<div class=g><div id=a><div style="width: 250px; height: 5px"></div></div><div id=b></div></div>"#,
        ".g { display: grid; width: 300px; grid-template-columns: 1fr 1fr }",
    );
    // minmax(auto, 1fr): the first column cannot shrink below 250px.
    assert_approx!(d.rect("a").width, 250.0);
    assert_approx!(d.rect("b").width, 50.0);
}

#[test]
fn auto_fill_and_auto_fit() {
    let fill = run(
        r#"<div class=g><div id=a></div><div id=b></div></div>"#,
        ".g { display: grid; width: 350px; grid-template-columns: repeat(auto-fill, 100px); grid-auto-rows: 10px }",
    );
    assert_rect(&fill, "b", 100.0, 0.0, 100.0, 10.0);
    let fit = run(
        r#"<div class=g><div id=a></div><div id=b></div></div>"#,
        ".g { display: grid; width: 400px; grid-template-columns: repeat(auto-fit, minmax(100px, 1fr)); grid-auto-rows: 10px }",
    );
    // Empty repetitions collapse, so the two items share the width.
    assert_rect(&fit, "a", 0.0, 0.0, 200.0, 10.0);
    assert_rect(&fit, "b", 200.0, 0.0, 200.0, 10.0);
}

#[test]
fn self_and_content_alignment() {
    let d = run(
        r#"<div class=g><div id=a style="justify-self: center; align-self: end; width: 20px; height: 10px"></div><div id=b style="margin: auto; width: 10px; height: 10px"></div></div>"#,
        ".g { display: grid; width: 300px; height: 100px; grid-template-columns: 100px 100px; grid-template-rows: 50px; justify-content: space-between }",
    );
    assert_rect(&d, "a", 40.0, 40.0, 20.0, 10.0);
    // Second column at 200 (space-between), auto margins center the item.
    assert_rect(&d, "b", 245.0, 20.0, 10.0, 10.0);
}

#[test]
fn place_items_center() {
    let d = run(
        r#"<div class=g><div id=a style="width: 20px; height: 20px"></div></div>"#,
        ".g { display: grid; width: 100px; height: 100px; place-items: center }",
    );
    assert_rect(&d, "a", 40.0, 40.0, 20.0, 20.0);
}

#[test]
fn abspos_child_uses_grid_area() {
    let d = run(
        r#"<div class=g><div id=x style="position: absolute; grid-column: 2; grid-row: 2; inset: 0"></div><div></div></div>"#,
        ".g { display: grid; position: relative; width: 200px; grid-template-columns: 50px 150px; grid-template-rows: 30px 40px }",
    );
    assert_rect(&d, "x", 50.0, 30.0, 150.0, 40.0);
}

#[test]
fn inline_grid_intrinsic_width() {
    let d = run(
        r#"<div class=g id=g><div style="width: 40px"></div><div style="width: 70px"></div></div>"#,
        ".g { display: inline-grid; grid-template-columns: auto auto; column-gap: 5px }",
    );
    assert_approx!(d.rect("g").width, 115.0);
}

#[test]
fn order_changes_placement() {
    let d = run(
        r#"<div class=g><div id=a style="order: 2"></div><div id=b></div></div>"#,
        ".g { display: grid; grid-template-columns: 50px 50px; grid-auto-rows: 10px }",
    );
    assert_rect(&d, "b", 0.0, 0.0, 50.0, 10.0);
    assert_rect(&d, "a", 50.0, 0.0, 50.0, 10.0);
}

#[test]
fn rtl_columns_run_right_to_left() {
    let d = run(
        r#"<div class=g dir=rtl><div id=a></div><div id=b></div></div>"#,
        ".g { display: grid; width: 300px; grid-template-columns: 100px 100px; grid-auto-rows: 10px }",
    );
    assert_rect(&d, "a", 200.0, 0.0, 100.0, 10.0);
    assert_rect(&d, "b", 100.0, 0.0, 100.0, 10.0);
}

#[test]
fn grid_shorthand_auto_flow() {
    let d = run(
        r#"<div class=g><div id=a></div><div id=b></div></div>"#,
        ".g { display: grid; grid: 25px / auto-flow 60px }",
    );
    assert_rect(&d, "a", 0.0, 0.0, 60.0, 25.0);
    assert_rect(&d, "b", 60.0, 0.0, 60.0, 25.0);
}

#[test]
fn thousand_items_lay_out_quickly() {
    let mut body = String::from("<div class=g>");
    for i in 0..1000 {
        body.push_str(&format!("<div>{i}</div>"));
    }
    body.push_str("</div>");
    let start = std::time::Instant::now();
    let d = run(
        &body,
        ".g { display: grid; width: 800px; grid-template-columns: repeat(auto-fill, minmax(60px, 1fr)); gap: 4px }",
    );
    let elapsed = start.elapsed();
    eprintln!("1000-item grid: parse + style + layout in {elapsed:?}");
    assert!(d.tree.document_size.height > 1000.0);
    // Generous bound for debug builds on CI machines.
    assert!(elapsed.as_secs_f32() < 20.0, "took {elapsed:?}");
}

#[test]
fn subgrid_uses_parent_tracks() {
    let d = run(
        r#"<div class=g><div class=s><div id=a></div><div id=b></div><div id=c></div></div></div>"#,
        ".g { display: grid; width: 300px; grid-template-columns: 50px 100px 150px; column-gap: 10px; grid-auto-rows: 10px } .s { display: grid; grid-column: 1 / -1; grid-template-columns: subgrid }",
    );
    assert_rect(&d, "a", 0.0, 0.0, 50.0, 10.0);
    assert_rect(&d, "b", 60.0, 0.0, 100.0, 10.0);
    assert_rect(&d, "c", 170.0, 0.0, 150.0, 10.0);
}
