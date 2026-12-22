//! `position: fixed` boxes and the document scroll offset
//! (`apply_fixed_offsets`).

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::testing::SimpleStyler;
use rustomium_layout::{
    FragmentTree, Point, Rect, Size, apply_fixed_offsets, apply_sticky_offsets, layout,
};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run(html: &str) -> Doc {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let css = "body { margin: 0 } div { display: block }";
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

    fn hit(&self, x: f32, y: f32) -> Option<String> {
        let h = self.tree.hit_test(Point::new(x, y))?;
        let n = if self.dom.element(h.node).is_some() {
            h.node
        } else {
            self.dom.parent_element(h.node)?
        };
        Some(self.dom.get_attribute(n, "id").unwrap_or("").to_owned())
    }

    /// Scrolls the document to `y`; returns whether fixed boxes moved.
    fn scroll(&mut self, y: f32) -> bool {
        let p = Point::new(0.0, y);
        let moved = apply_fixed_offsets(&mut self.tree, p);
        apply_sticky_offsets(&mut self.tree, p);
        moved
    }
}

const PAGE: &str = r#"<div id=hdr style="position: fixed; top: 0; left: 0; right: 0; height: 40px; z-index: 2">
      <div id=inner style="position: sticky; top: 0; height: 10px"></div></div>
    <div id=btn style="position: fixed; right: 20px; bottom: 20px; width: 60px; height: 30px"></div>
    <div id=content style="height: 3000px"></div>"#;

#[test]
fn fixed_boxes_follow_the_document_scroll_offset() {
    let mut d = run(PAGE);
    // Fixed boxes do not count towards the scrollable overflow.
    assert_eq!(d.tree.document_size.height, 3000.0);
    assert_eq!(d.rect("hdr"), Rect::new(0.0, 0.0, 800.0, 40.0));
    assert_eq!(d.rect("btn"), Rect::new(720.0, 550.0, 60.0, 30.0));
    assert_eq!(d.hit(100.0, 20.0).as_deref(), Some("hdr"));
    assert_eq!(d.hit(750.0, 565.0).as_deref(), Some("btn"));
    assert!(!d.scroll(0.0));
    assert!(d.scroll(700.0));
    assert_eq!(d.tree.fixed_scroll, Point::new(0.0, 700.0));
    assert_eq!(d.rect("hdr"), Rect::new(0.0, 700.0, 800.0, 40.0));
    assert_eq!(d.rect("inner"), Rect::new(0.0, 700.0, 800.0, 10.0));
    assert_eq!(d.rect("btn"), Rect::new(720.0, 1250.0, 60.0, 30.0));
    assert_eq!(d.hit(100.0, 720.0).as_deref(), Some("hdr"));
    assert_eq!(d.hit(100.0, 20.0).as_deref(), Some("content"));
    assert_eq!(d.hit(750.0, 1265.0).as_deref(), Some("btn"));
    // Idempotent, and back.
    assert!(!d.scroll(700.0));
    assert_eq!(d.rect("btn"), Rect::new(720.0, 1250.0, 60.0, 30.0));
    assert!(d.scroll(0.0));
    assert_eq!(d.rect("hdr"), Rect::new(0.0, 0.0, 800.0, 40.0));
    rustomium_layout::refresh_document_size(&mut d.tree);
    assert_eq!(d.tree.document_size.height, 3000.0);
}

#[test]
fn fixed_boxes_in_positioned_ancestors_stay_in_the_viewport() {
    // An abspos ancestor does not contain fixed descendants: they are
    // placed in the viewport and move with the scroll offset, it does not.
    let mut d = run(
        r#"<div id=abs style="position: absolute; top: 100px; height: 50px">
          <div id=f style="position: fixed; top: 5px; height: 5px; width: 5px"></div></div>
        <div style="height: 3000px"></div>"#,
    );
    assert_eq!(d.rect("f").y, 5.0);
    d.scroll(300.0);
    assert_eq!(d.rect("f").y, 305.0);
    assert_eq!(d.rect("abs").y, 100.0);
}

/// The passes that go down the paths to an element find its boxes
/// wherever layout puts them (checked against the whole tree by
/// `FragmentTree::bounding_box`).
#[test]
fn paths_lead_to_every_box() {
    let doc = run(r#"<div id=rel style="position: relative; overflow: hidden">
          <div><div><p id=abs style="position: absolute; top: 5px">out of <b id=b>flow</b></p></div></div>
          text <span id=span>inline <div id=split>block</div> after</span>
        </div>
        <div style="transform: translateX(3px)"><div id=fixed style="position: fixed; top: 0">x</div></div>
        <div style="display: flex"><div><div id=item style="position: fixed; top: 9px">y</div></div></div>
        <div style="column-count: 2"><p id=c1>one</p><p id=c2>two</p></div>
        <table><tr><td id=cell><i id=i>cell</i></td></tr></table>
        <fieldset><legend id=legend>l</legend><span id=fs>f</span></fieldset>"#);
    let mut found = 0;
    for n in doc.dom.all_nodes() {
        if doc.dom.element(n).is_none() {
            continue;
        }
        let boxes = doc
            .tree
            .observed_boxes(&doc.dom, &[n].into_iter().collect());
        assert_eq!(boxes.contains_key(&n), doc.tree.bounding_box(n).is_some());
        found += boxes.len();
    }
    for id in [
        "abs", "b", "span", "split", "fixed", "item", "c2", "i", "legend", "fs",
    ] {
        let n = doc.node(id);
        let boxes = doc
            .tree
            .observed_boxes(&doc.dom, &[n].into_iter().collect());
        assert!(boxes.contains_key(&n), "#{id}");
    }
    assert!(found > 15, "{found}");
}
