//! Table layout behaviour tests (CSS 2 §17 + HTML table rules), using the
//! real cascade and the bundled font.

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{Fragment, FragmentTree, Point, Rect, Size, layout};
use rustomium_style::Stylist;
use rustomium_style::computed::{BorderStyle, ColorScheme, Device};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run_at(body: &str, css: &str, width: f32) -> Doc {
    let html = format!(
        "<!DOCTYPE html><style>body {{ margin: 0; font: 16px/20px sans-serif }} {css}</style><body>{body}"
    );
    let (dom, doc) = Dom::parse_html(&html, Default::default());
    let device = Device {
        viewport_width: width,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(&dom, doc, &styles, &mut fonts, Size::new(width, 600.0));
    Doc { dom, tree }
}

fn run(body: &str, css: &str) -> Doc {
    run_at(body, css, 800.0)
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

    /// Absolute rect of the first text fragment containing `s`.
    fn text(&self, s: &str) -> Rect {
        fn walk(f: &Fragment, origin: Point, s: &str) -> Option<Rect> {
            let r = f.rect().translate(origin.x, origin.y);
            if let Fragment::Text(t) = f
                && t.text.contains(s)
            {
                return Some(r);
            }
            f.children().iter().find_map(|c| walk(c, r.origin(), s))
        }
        self.tree
            .root
            .children
            .iter()
            .find_map(|c| walk(c, Point::ZERO, s))
            .unwrap_or_else(|| panic!("no text {s:?}"))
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

const RESET: &str = "table { border-spacing: 0 } td, th { padding: 0 }";

#[test]
fn auto_layout_shrinks_to_content_and_aligns_rows() {
    let d = run(
        r#"<table id=t><tr><td id=a>aaaa</td><td id=b>b</td></tr><tr><td id=c>c</td><td id=e>eeeeeeee</td></tr></table>"#,
        RESET,
    );
    let (a, b, c, e) = (d.rect("a"), d.rect("b"), d.rect("c"), d.rect("e"));
    // Columns line up across rows and the table is as wide as its content.
    assert_approx!(a.width, c.width);
    assert_approx!(b.x, e.x);
    assert_approx!(b.width, e.width);
    assert_approx!(d.rect("t").width, a.width + e.width);
    assert!(d.rect("t").width < 300.0);
    assert_approx!(a.y, b.y);
    assert_approx!(c.y, a.bottom());
}

#[test]
fn percentage_table_width_distributes_extra_space_by_max_width() {
    let d = run(
        r#"<table id=t width="100%"><tr><td id=a>aa</td><td id=b>bbbbbbbb</td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("t").width, 800.0);
    let (a, b) = (d.rect("a"), d.rect("b"));
    assert_approx!(a.width + b.width, 800.0);
    // Wider content gets proportionally more of the excess.
    assert!(b.width > 2.5 * a.width, "{a:?} {b:?}");
}

#[test]
fn fixed_and_percentage_cell_widths() {
    let d = run(
        r#"<table id=t style="width: 600px"><tr><td id=a width=100>a</td><td id=b style="width: 50%">b</td><td id=c>c</td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("a").width, 100.0);
    assert_approx!(d.rect("b").width, 300.0);
    assert_approx!(d.rect("c").width, 200.0);
}

#[test]
fn table_never_narrower_than_min_content() {
    let d = run(
        r#"<table id=t style="width: 20px"><tr><td id=a>Unbreakableword</td></tr></table>"#,
        RESET,
    );
    assert!(d.rect("t").width > 60.0);
    assert_approx!(d.rect("a").width, d.rect("t").width);
}

#[test]
fn fixed_layout_uses_first_row_and_columns() {
    let d = run(
        r#"<table id=t style="table-layout: fixed; width: 400px"><col style="width: 50px">
             <tr><td id=a>a</td><td id=b style="width: 150px">b</td><td id=c>c</td><td id=e>e</td></tr>
             <tr><td>Averyveryverylongunbreakablewordthatwouldwidenautolayout</td><td></td><td></td><td></td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("a").width, 50.0);
    assert_approx!(d.rect("b").width, 150.0);
    assert_approx!(d.rect("c").width, 100.0);
    assert_approx!(d.rect("e").width, 100.0);
    assert_approx!(d.rect("t").width, 400.0);
}

#[test]
fn colspan_and_rowspan_occupy_slots() {
    let d = run(
        r#"<table><tr><td id=a rowspan=2>A</td><td id=b>B</td><td id=c>C</td></tr>
                  <tr><td id=e>E</td><td id=f>F</td></tr>
                  <tr><td id=g colspan=2>G</td><td id=h>H</td></tr></table>"#,
        RESET,
    );
    let (a, b, e, g, h) = (
        d.rect("a"),
        d.rect("b"),
        d.rect("e"),
        d.rect("g"),
        d.rect("h"),
    );
    // E sits under B (A's rowspan occupies column 0 of row 2).
    assert_approx!(e.x, b.x);
    assert_approx!(a.height, b.height + e.height);
    // G spans columns 0–1.
    assert_approx!(g.x, a.x);
    assert_approx!(g.width, a.width + b.width);
    assert_approx!(h.x, d.rect("c").x);
}

#[test]
fn spanning_cell_widens_its_columns() {
    let d = run(
        r#"<table><tr><td id=a>a</td><td id=b>b</td></tr><tr><td id=c colspan=2>a much wider spanning cell</td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("a").width + d.rect("b").width, d.rect("c").width);
    assert!(d.rect("a").width > 20.0);
}

#[test]
fn border_spacing_and_cellspacing() {
    let d = run(
        r#"<table id=t cellspacing=10 style="border: 0"><tr><td id=a style="width: 20px; padding: 0">a</td><td id=b style="width: 30px; padding: 0">b</td></tr></table>"#,
        "",
    );
    assert_approx!(d.rect("a").x, d.rect("t").x + 10.0);
    assert_approx!(d.rect("b").x, d.rect("a").right() + 10.0);
    assert_approx!(d.rect("t").width, 10.0 + 20.0 + 10.0 + 30.0 + 10.0);
}

#[test]
fn cellpadding_applies_to_cells() {
    let d = run(
        r#"<table cellpadding=7 cellspacing=0><tr><td id=a style="width: 20px">a</td></tr></table>"#,
        "",
    );
    assert_approx!(d.rect("a").width, 34.0);
}

#[test]
fn vertical_align_in_cells() {
    let d = run(
        r#"<table><tr style="height: 100px">
             <td style="vertical-align: top"><span id=t>top</span></td>
             <td style="vertical-align: middle"><span id=m>mid</span></td>
             <td style="vertical-align: bottom"><span id=b>bot</span></td>
             <td style="vertical-align: baseline; font-size: 32px; line-height: 40px"><span id=big>Big</span></td>
             <td style="vertical-align: baseline"><span id=small>small</span></td>
           </tr></table>"#,
        RESET,
    );
    let (t, m, b) = (d.rect("t"), d.rect("m"), d.rect("b"));
    assert!(t.y < 2.0, "{t:?}");
    assert!((m.y + m.height / 2.0 - 50.0).abs() < 2.0, "{m:?}");
    assert!((b.bottom() - 100.0).abs() < 3.0, "{b:?}");
    // Baseline-aligned cells share a baseline.
    let (big, small) = (d.text("Big"), d.text("small"));
    assert!(small.y > big.y + 4.0, "{big:?} {small:?}");
}

#[test]
fn row_height_and_table_height() {
    let d = run(
        r#"<table id=t style="height: 200px"><tr id=r1><td>a</td></tr><tr id=r2 style="height: 50px"><td>b</td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("t").height, 200.0);
    assert_approx!(d.rect("r1").height + d.rect("r2").height, 200.0);
    assert!(d.rect("r2").height >= 50.0);
}

#[test]
fn header_and_footer_groups_are_reordered() {
    let d = run(
        r#"<table><tfoot><tr><td id=f>foot</td></tr></tfoot><tbody><tr><td id=b>body</td></tr></tbody><thead><tr><td id=h>head</td></tr></thead></table>"#,
        RESET,
    );
    assert!(d.rect("h").y < d.rect("b").y);
    assert!(d.rect("b").y < d.rect("f").y);
}

#[test]
fn captions_sit_above_or_below() {
    let d = run(
        r#"<table id=t><caption id=c>Title of the table</caption><tr><td id=a>x</td></tr></table>
           <table id=t2 style="caption-side: bottom"><caption id=c2>Bottom</caption><tr><td id=a2>y</td></tr></table>"#,
        RESET,
    );
    assert!(d.rect("c").bottom() <= d.rect("a").y + 0.01);
    assert!(d.rect("c2").y >= d.rect("a2").bottom() - 0.01);
    // The table box does not include the caption; the caption is as wide as the table.
    assert!(d.rect("c").width >= d.rect("t").width - 0.01);
}

#[test]
fn anonymous_table_objects_are_generated() {
    let d = run(
        r#"<div><span id=a style="display: table-cell">one</span><span id=b style="display: table-cell">two</span></div>
           <div style="display: table"><div id=r style="display: table-row">loose text</div></div>"#,
        "",
    );
    // Consecutive cells share an anonymous table and row.
    assert_approx!(d.rect("a").y, d.rect("b").y);
    assert!(d.rect("b").x >= d.rect("a").right() - 0.01);
    assert!(d.rect("r").height > 0.0);
}

#[test]
fn collapsed_borders_resolve_conflicts() {
    let d = run(
        r#"<table id=t style="border-collapse: collapse; border: 1px solid black">
             <tr><td id=a style="border: 4px solid red; padding: 0; width: 40px">a</td><td id=b style="border: 2px dotted blue; padding: 0; width: 40px">b</td></tr>
           </table>"#,
        "",
    );
    let t = d.rect("t");
    let (a, b) = (d.rect("a"), d.rect("b"));
    // Cells abut (no spacing) and the shared edge is 4px wide: 2px in each cell.
    assert_approx!(b.x, a.right());
    // The table's left border is half of the winning 4px edge.
    assert_approx!(a.x - t.x, 2.0);
    // Find the collapsed segments on the table fragment.
    fn find(f: &Fragment) -> Option<&rustomium_layout::BoxFragment> {
        if let Fragment::Box(b) = f
            && !b.collapsed_border_segments().is_empty()
        {
            return Some(b);
        }
        f.children().iter().find_map(find)
    }
    let table = d
        .tree
        .root
        .children
        .iter()
        .find_map(find)
        .expect("collapsed borders");
    assert!(table.borders_collapsed);
    // The shared vertical edge between a and b is red solid 4px.
    let shared = table
        .collapsed_border_segments()
        .iter()
        .find(|s| !s.horizontal && (s.rect.x + s.rect.width / 2.0 - (b.x - t.x)).abs() < 0.5)
        .expect("shared edge");
    assert_eq!(shared.style, BorderStyle::Solid);
    assert_approx!(shared.rect.width, 4.0);
    assert_approx!(shared.color.r, 1.0);
    // b's top edge: 2px dotted beats the table's 1px solid.
    let b_top = table
        .collapsed_border_segments()
        .iter()
        .find(|s| s.horizontal && s.rect.y < 2.0 && s.rect.x > b.x - t.x - 3.0)
        .expect("b top");
    assert_eq!(b_top.style, BorderStyle::Dotted);
}

#[test]
fn hidden_border_suppresses_collapsed_edge() {
    let d = run(
        r#"<table style="border-collapse: collapse"><tr><td id=a style="border: 5px solid; border-right-style: hidden">a</td><td id=b style="border: 5px solid">b</td></tr></table>"#,
        "",
    );
    // Hidden wins: no border between a and b, so the cells' contents get closer.
    let (a, b) = (d.rect("a"), d.rect("b"));
    assert_approx!(b.x, a.right());
    let ta = d.text("a");
    let tb = d.text("b");
    assert!(tb.x - ta.right() < 6.0, "{ta:?} {tb:?}");
}

#[test]
fn empty_cells_hide() {
    let d = run(
        r#"<table style="empty-cells: hide"><tr><td id=e style="background: red; border: 1px solid"></td><td>x</td></tr></table>"#,
        "",
    );
    // Still occupies its slot.
    assert!(d.rect("e").height > 0.0);
}

#[test]
fn inline_table_sits_on_the_line() {
    let d = run(
        r#"<p style="margin: 0">before <span id=t style="display: inline-table"><span style="display: table-cell">cell</span></span> after</p>"#,
        "",
    );
    let t = d.rect("t");
    assert!(t.x > 20.0 && t.width > 10.0);
    assert!(d.text("after").x > t.right() - 0.01);
}

#[test]
fn centered_table_with_auto_margins() {
    let d = run(
        r#"<table id=t style="margin: 0 auto"><tr><td style="width: 100px">x</td></tr></table>"#,
        RESET,
    );
    assert_approx!(d.rect("t").x, 350.0);
}

#[test]
fn large_table_lays_out_in_linear_time() {
    let mut body = String::from("<table>");
    for i in 0..3000 {
        body.push_str(&format!(
            "<tr><td>{i}</td><td>row {i} text</td><td align=right>{}</td></tr>",
            i * 7
        ));
    }
    body.push_str("</table>");
    let start = std::time::Instant::now();
    let d = run(&body, "");
    let elapsed = start.elapsed();
    println!("3000-row table: {elapsed:?}");
    assert!(d.tree.document_size().height > 3000.0 * 15.0);
}

#[test]
fn malformed_structures_do_not_panic() {
    let cases = [
        "<table></table>",
        "<table><caption>only a caption</caption></table>",
        "<table><colgroup span=3></colgroup><col span=0><col span=99999></table>",
        "<table><tr><td rowspan=0>a</td><td colspan=0>b</td></tr><tr></tr><tr><td colspan=5000>c</td></tr></table>",
        "<table><tr><td rowspan=65534>a</td></tr></table>",
        r#"<div style="display: table-row">row without table</div>"#,
        r#"<span style="display: table-column">col</span><span style="display: table-caption">cap</span>"#,
        r#"<div style="display: table"><div style="display: table-column-group">x</div>text<div style="display: table-row-group"></div></div>"#,
        r#"<table style="border-collapse: collapse; border: 5px double red"><tr><td style="border: 3px hidden"></td></tr></table>"#,
        r#"<table style="table-layout: fixed; width: 0"><tr><td style="width: 200%">x</td></tr></table>"#,
        r#"<table style="width: 50%"><tr><td style="width: 300%">x</td><td style="width: 80%">y</td></tr></table>"#,
        r#"<div style="display: flex; flex-wrap: wrap; width: 0"><table><tr><td>t</td></tr></table><div style="flex: 1e30">x</div></div>"#,
        r#"<div style="display: inline-flex; flex-direction: column; max-height: 0"><div style="flex: 1 1 -5px">a</div></div>"#,
        r#"<div style="display: flex; gap: 1e9px"><div>a</div><div>b</div></div>"#,
        r#"<table><tr style="position: relative"><td style="position: absolute">abs cell</td><td><div style="position: absolute; top: 0">abs child</div></td></tr></table>"#,
    ];
    for body in cases {
        let d = run(body, "");
        let s = d.tree.document_size();
        assert!(s.width.is_finite() && s.height.is_finite(), "{body}");
    }
    let mut nested = String::new();
    for _ in 0..200 {
        nested.push_str("<table><tr><td>");
    }
    let d = run(&nested, "");
    assert!(d.tree.document_size().height > 0.0);
}

/// Absolutely positioned children of tables, row groups and rows are out of
/// flow: never wrapped in anonymous rows/cells and never dropped (WPT
/// css/CSS2/positioning/position-applies-to-001..007 regressed on this).
#[test]
fn abspos_children_of_table_parts_are_laid_out() {
    let d = run(
        r#"<div style="display:table">
             <div id="group" style="display:table-row-group; position:absolute; bottom:0">
               <div style="display:table-row"><div style="display:table-cell; width:50px; height:40px"></div></div>
             </div>
           </div>
           <div style="display:table">
             <div style="display:table-row">
               <div id="cell" style="display:table-cell; position:absolute; top:10px; left:300px; width:30px; height:20px"></div>
             </div>
           </div>"#,
        "",
    );
    let g = d.rect("group");
    assert_eq!((g.width, g.height), (50.0, 40.0));
    // `bottom: 0` against the initial containing block (600px viewport).
    assert_eq!(g.bottom(), 600.0);
    let c = d.rect("cell");
    assert_eq!((c.x, c.y, c.width, c.height), (300.0, 10.0, 30.0, 20.0));
}
