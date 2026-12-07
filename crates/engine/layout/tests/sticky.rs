//! `position: sticky` offsets (`apply_sticky_offsets`).

use std::collections::HashMap;

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::testing::SimpleStyler;
use rustomium_layout::{
    FragmentTree, Point, Rect, Size, apply_scroll_offsets, apply_sticky_offsets, layout,
};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run(html: &str, css: &str) -> Doc {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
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

    /// Scrolls the document to `y`.
    fn scroll(&mut self, y: f32) -> bool {
        apply_sticky_offsets(&mut self.tree, Point::new(0.0, y)).moved
    }

    /// Scrolls element `id` to `(x, y)` (the document stays at `doc`).
    fn scroll_element(&mut self, id: &str, x: f32, y: f32, doc: f32) {
        let offsets = HashMap::from([(self.node(id), (x, y))]);
        apply_scroll_offsets(&mut self.tree, &offsets);
        apply_sticky_offsets(&mut self.tree, Point::new(0.0, doc));
    }
}

const PAGE: &str = "body { margin: 0 } div { display: block } .spacer { height: 100px }";

#[test]
fn document_header_sticks_until_the_end_of_its_parent() {
    let mut d = run(
        r#"<div id=parent style="height: 1000px"><div class=spacer></div>
           <div id=s style="position: sticky; top: 10px; height: 50px"></div></div>
           <div style="height: 2000px"></div>"#,
        PAGE,
    );
    assert_eq!(d.rect("s").y, 100.0);
    // Not yet at the sticking point.
    assert!(!d.scroll(50.0));
    assert_eq!(d.rect("s").y, 100.0);
    // Stuck 10px below the top of the viewport.
    assert!(d.scroll(300.0));
    assert_eq!(d.rect("s").y, 310.0);
    // Pushed out at the end of its parent (1000px).
    d.scroll(980.0);
    assert_eq!(d.rect("s").y, 950.0);
    // Back to the in-flow position.
    d.scroll(0.0);
    assert_eq!(d.rect("s").y, 100.0);
}

#[test]
fn root_overflow_does_not_make_the_root_the_scroll_container() {
    // edition.cnn.com: `html { overflow-x: hidden }` (overflow-y computes to
    // `auto`) applies to the viewport; the sticky header still sticks to
    // the document scroller.
    let mut d = run(
        r#"<div id=s style="position: sticky; top: 0; height: 50px"></div>
           <div style="height: 3000px"></div>"#,
        "html { overflow-x: hidden } body { margin: 0 } div { display: block }",
    );
    assert!(d.scroll(600.0));
    assert_eq!(d.rect("s").y, 600.0);
    assert!(d.tree.root.children.iter().any(|c| matches!(
        c,
        rustomium_layout::Fragment::Box(b) if b.clips_overflow()
    )));
}

#[test]
fn sticky_offset_moves_descendants_not_siblings() {
    let mut d = run(
        r#"<div style="height: 3000px"><div id=s style="position: sticky; top: 0">
           <div id=child style="height: 20px"></div></div><div id=next style="height: 20px"></div></div>"#,
        PAGE,
    );
    d.scroll(500.0);
    assert_eq!(d.rect("s").y, 500.0);
    assert_eq!(d.rect("child").y, 500.0);
    assert_eq!(d.rect("next").y, 20.0);
    let hit = d.tree.hit_test(Point::new(5.0, 505.0)).expect("hit");
    assert_eq!(hit.node, d.node("child"));
}

#[test]
fn bottom_sticky_footer_without_scrolling() {
    // Laid out below the viewport: layout itself applies the offset.
    let d = run(
        r#"<div style="height: 1500px"><div style="height: 1000px"></div>
           <div id=f style="position: sticky; bottom: 0; height: 40px"></div></div>"#,
        PAGE,
    );
    assert_eq!(d.rect("f").y, 560.0);
    // Not above the start of its parent.
    let d = run(
        r#"<div class=spacer></div><div style="height: 50px; margin-top: 600px">
           <div id=f style="position: sticky; bottom: 0; height: 40px"></div></div>"#,
        PAGE,
    );
    assert_eq!(d.rect("f").y, 700.0);
}

#[test]
fn inner_scroll_container() {
    let mut d = run(
        r#"<div class=spacer></div>
           <div id=sc style="overflow: auto; height: 200px; padding: 0 0 0 0">
             <div class=spacer></div>
             <div id=s style="position: sticky; top: 0; height: 30px"></div>
             <div style="height: 600px"></div></div>
           <div style="height: 3000px"></div>"#,
        PAGE,
    );
    assert_eq!(d.rect("s").y, 200.0);
    d.scroll_element("sc", 0.0, 150.0, 0.0);
    // Stuck at the top of the scroller's scrollport.
    assert_eq!(d.rect("s").y, 100.0);
    // The document scrolling does not move it relative to the scroller.
    d.scroll_element("sc", 0.0, 150.0, 400.0);
    assert_eq!(d.rect("s").y, 100.0);
    // Element scrolled back: in-flow again.
    d.scroll_element("sc", 0.0, 0.0, 400.0);
    assert_eq!(d.rect("s").y, 200.0);
}

#[test]
fn scroll_container_padding_insets_the_sticky_view() {
    let mut d = run(
        r#"<div id=sc style="overflow: auto; height: 200px; padding-top: 20px">
             <div class=spacer></div>
             <div id=s style="position: sticky; top: 0; height: 30px"></div>
             <div style="height: 600px"></div></div>"#,
        PAGE,
    );
    d.scroll_element("sc", 0.0, 200.0, 0.0);
    assert_eq!(d.rect("s").y, 20.0);
}

#[test]
fn horizontal_sticky_column() {
    let mut d = run(
        r#"<div id=sc style="overflow: auto; width: 300px; height: 100px; display: flex">
             <div id=s style="position: sticky; left: 0; width: 100px; min-width: 100px"></div>
             <div style="width: 1000px; min-width: 1000px"></div></div>"#,
        PAGE,
    );
    d.scroll_element("sc", 250.0, 0.0, 0.0);
    assert_eq!(d.rect("s").x, 0.0);
    let mut plain = run(
        r#"<div id=sc style="overflow: auto; width: 300px; height: 100px; display: flex">
             <div id=s style="width: 100px; min-width: 100px"></div>
             <div style="width: 1000px; min-width: 1000px"></div></div>"#,
        PAGE,
    );
    plain.scroll_element("sc", 250.0, 0.0, 0.0);
    assert_eq!(plain.rect("s").x, -250.0);
}

#[test]
fn table_header_cells_stick_for_the_whole_table() {
    let mut d = run(
        r#"<div class=spacer></div><table id=t style="border-spacing: 0">
           <thead><tr><th id=th style="position: sticky; top: 0; height: 30px; padding: 0">H</th></tr></thead>
           <tbody><tr><td style="height: 1000px; padding: 0">x</td></tr></tbody></table>
           <div style="height: 2000px"></div>"#,
        PAGE,
    );
    let table = d.rect("t");
    let th = d.rect("th");
    assert_eq!(th.y, table.y);
    d.scroll(600.0);
    assert_eq!(d.rect("th").y, 600.0);
    // At the end of the table it leaves with it.
    d.scroll(table.bottom() - 10.0);
    assert_eq!(d.rect("th").bottom(), table.bottom());
}

#[test]
fn nested_sticky_boxes() {
    let mut d = run(
        r#"<div style="height: 2000px">
             <div id=outer style="position: sticky; top: 0; height: 50px; padding-top: 50px">
               <div id=inner style="position: sticky; top: 20px; height: 20px"></div>
             </div>
           </div><div style="height: 2000px"></div>"#,
        PAGE,
    );
    d.scroll(500.0);
    assert_eq!(d.rect("outer").y, 500.0);
    // The inner box is below its sticking point inside the outer one.
    assert_eq!(d.rect("inner").y, 550.0);
    // The outer box leaves with its parent; the inner one sticks inside it.
    d.scroll(1940.0);
    assert_eq!(d.rect("outer").y, 1900.0);
    assert_eq!(d.rect("inner").y, 1960.0);
}

#[test]
fn sticky_without_insets_or_scroll_has_no_offset() {
    let mut d = run(
        r#"<div class=spacer></div><div id=s style="position: sticky; height: 10px"></div>
           <div style="height: 3000px"></div>"#,
        PAGE,
    );
    d.scroll(1000.0);
    assert_eq!(d.rect("s").y, 100.0);
}
