//! Used values of auto margins (CSS 2 §10.3.3) of block formatting
//! context roots placed beside floats, using the real cascade and the
//! bundled font.

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{BoxFragment, Edges, Fragment, FragmentTree, Point, Rect, Size, layout};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run(body: &str) -> Doc {
    let html = format!(
        "<!DOCTYPE html><style>body {{ margin: 0 }} .c {{ display: flow-root; width: 100px; padding: 5px; box-sizing: border-box }} .f {{ float: right; width: 20px; height: 40px }} .b {{ display: flow-root; width: 40px; height: 10px }}</style><body>{body}"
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

    /// The border box (absolute) and the used margins of `#id`.
    fn box_of(&self, id: &str) -> (Rect, Edges) {
        fn walk(f: &Fragment, origin: Point, n: NodeId) -> Option<(Rect, Edges)> {
            let r = f.rect().translate(origin.x, origin.y);
            if let Fragment::Box(b) = f
                && b.node == Some(n)
            {
                let b: &BoxFragment = b;
                return Some((r, b.margin));
            }
            f.children().iter().find_map(|c| walk(c, r.origin(), n))
        }
        let n = self.node(id);
        self.tree
            .root
            .children
            .iter()
            .find_map(|c| walk(c, Point::ZERO, n))
            .unwrap_or_else(|| panic!("#{id} has no box"))
    }
}

#[test]
fn auto_margins_beside_a_float_share_the_room_left_there() {
    for dir in ["ltr", "rtl"] {
        let doc = run(&format!(
            r#"<div class=c style="direction: {dir}"><div class=f></div><div id=a class=b style="margin: auto"></div><div id=b class=b style="margin-left: auto"></div><div id=c class=b style="margin-right: auto"></div></div>"#
        ));
        // 90px content box, 70px beside the float: centered in those 70px,
        // the auto margins reach the content box edges.
        let (r, m) = doc.box_of("a");
        assert_eq!((r.x, m.left, m.right), (20.0, 15.0, 35.0), "{dir}");
        let (r, m) = doc.box_of("b");
        assert_eq!((r.x, m.left, m.right), (35.0, 30.0, 0.0), "{dir}");
        let (r, m) = doc.box_of("c");
        assert_eq!((r.x, m.left, m.right), (5.0, 0.0, 50.0), "{dir}");
    }
}

#[test]
fn auto_margins_without_floats_fill_the_containing_block() {
    let doc = run(
        r#"<div class=c style="direction: rtl"><div id=a class=b style="margin: auto"></div><div id=b class=b style="margin-left: auto"></div></div>"#,
    );
    let (r, m) = doc.box_of("a");
    assert_eq!((r.x, m.left, m.right), (30.0, 25.0, 25.0));
    let (r, m) = doc.box_of("b");
    assert_eq!((r.x, m.left, m.right), (55.0, 50.0, 0.0));
}
