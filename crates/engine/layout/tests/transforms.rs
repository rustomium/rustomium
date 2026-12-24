//! CSS Transforms and `aspect-ratio` behaviour tests (geometry queries,
//! hit testing, containing blocks), using the real cascade.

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

    fn hit(&self, x: f32, y: f32) -> Option<String> {
        let h = self.tree.hit_test(Point::new(x, y))?;
        self.dom.get_attribute(h.node, "id").map(str::to_owned)
    }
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

const BOX: &str = "#a { position: absolute; left: 100px; top: 100px; width: 100px; height: 50px }";

#[test]
fn translate_moves_the_bounding_box() {
    let d = run(
        "<div id=a style='transform: translate(10px, 50%)'></div>",
        BOX,
    );
    assert_rect(&d, "a", 110.0, 125.0, 100.0, 50.0);
}

#[test]
fn rotation_about_the_center() {
    let d = run("<div id=a style='transform: rotate(90deg)'></div>", BOX);
    // 100x50 rotated a quarter turn around (150, 125): 50x100.
    assert_rect(&d, "a", 125.0, 75.0, 50.0, 100.0);
}

#[test]
fn scale_with_origin() {
    let d = run(
        "<div id=a style='transform: scale(2); transform-origin: 0 0'></div>",
        BOX,
    );
    assert_rect(&d, "a", 100.0, 100.0, 200.0, 100.0);
}

#[test]
fn individual_transform_properties_compose() {
    let d = run(
        "<div id=a style='translate: 20px 0; scale: 0.5; transform-origin: top left'></div>",
        BOX,
    );
    assert_rect(&d, "a", 120.0, 100.0, 50.0, 25.0);
}

#[test]
fn matrix_and_skew() {
    let d = run(
        "<div id=a style='transform: matrix(1, 0, 0, 1, 5, 6)'></div>",
        BOX,
    );
    assert_rect(&d, "a", 105.0, 106.0, 100.0, 50.0);
    let d = run(
        "<div id=a style='transform: skewX(45deg); transform-origin: 0 0'></div>",
        BOX,
    );
    assert_rect(&d, "a", 100.0, 100.0, 150.0, 50.0);
}

#[test]
fn three_d_functions_are_flattened() {
    let d = run(
        "<div id=a style='transform: translate3d(10px, 20px, 30px) rotateX(0deg)'></div>",
        BOX,
    );
    assert_rect(&d, "a", 110.0, 120.0, 100.0, 50.0);
    // rotateY(180deg) mirrors horizontally around the centre.
    let d = run("<div id=a style='transform: rotateY(180deg)'></div>", BOX);
    assert_rect(&d, "a", 100.0, 100.0, 100.0, 50.0);
}

#[test]
fn descendants_follow_the_transform() {
    let d = run(
        "<div id=a style='transform: translateX(200px)'><div id=c style='height: 10px'></div></div>",
        BOX,
    );
    assert_rect(&d, "c", 300.0, 100.0, 100.0, 10.0);
}

#[test]
fn hit_testing_honours_transforms() {
    let d = run(
        "<div id=a style='transform: translate(300px, 0)'></div>",
        BOX,
    );
    assert_eq!(d.hit(150.0, 120.0), None);
    assert_eq!(d.hit(450.0, 120.0).as_deref(), Some("a"));
    let d = run("<div id=a style='transform: rotate(90deg)'></div>", BOX);
    // Outside the rotated box (but inside the untransformed one).
    assert_eq!(d.hit(110.0, 120.0), None);
    assert_eq!(d.hit(150.0, 80.0).as_deref(), Some("a"));
}

#[test]
fn transformed_box_contains_fixed_and_absolute_descendants() {
    let d = run(
        "<div id=t style='margin-left: 50px; margin-top: 40px; width: 200px; height: 100px; transform: translate(0)'><div id=f style='position: fixed; left: 10px; top: 5px; width: 10px; height: 10px'></div><div id=b style='position: absolute; right: 0; bottom: 0; width: 10px; height: 10px'></div></div>",
        "",
    );
    assert_rect(&d, "f", 60.0, 45.0, 10.0, 10.0);
    assert_rect(&d, "b", 240.0, 130.0, 10.0, 10.0);
}

#[test]
fn scrollable_extent_includes_transformed_boxes() {
    let d = run(
        "<div style='width: 10px; height: 10px; transform: translate(1000px, 900px)'></div>",
        "",
    );
    assert!(d.tree.document_size.width >= 1010.0);
    assert!(d.tree.document_size.height >= 910.0);
}

#[test]
fn aspect_ratio_on_blocks() {
    let d = run(
        "<div id=a style='width: 200px; aspect-ratio: 2 / 1'></div><div id=b style='height: 30px; aspect-ratio: 3; float: left'></div><div id=c style='width: 100px; aspect-ratio: 1; box-sizing: border-box; padding: 10px'></div>",
        "",
    );
    assert_rect(&d, "a", 0.0, 0.0, 200.0, 100.0);
    assert_rect(&d, "b", 0.0, 100.0, 90.0, 30.0);
    let c = d.rect("c");
    assert!(
        (c.width - 100.0).abs() < 0.05 && (c.height - 100.0).abs() < 0.05,
        "{c:?}"
    );
}

/// A percentage height without a definite height to refer to behaves as
/// `auto`, so the ratio gives the height (Webflow's background videos).
#[test]
fn aspect_ratio_with_an_indefinite_percentage_height() {
    let d = run(
        "<div style='width: 200px'><div id=a style='height: 100%; aspect-ratio: 2; overflow: hidden'></div></div>\
         <div style='width: 200px; height: 30px'><div id=b style='height: 100%; aspect-ratio: 2; overflow: hidden'></div></div>\
         <div style='display: flex; width: 200px'><div style='width: 100%'><div id=c style='height: 100%; aspect-ratio: 4; overflow: hidden'></div></div></div>",
        "",
    );
    assert_rect(&d, "a", 0.0, 0.0, 200.0, 100.0);
    assert_rect(&d, "b", 0.0, 100.0, 200.0, 30.0);
    assert_rect(&d, "c", 0.0, 130.0, 200.0, 50.0);
}

/// The `auto` width of a block-level `<button>` fits its contents, also
/// without the browser's styles; stretched as an item, it fills.
#[test]
fn block_level_buttons_fit_their_contents() {
    let d = run(
        "<div style='width: 400px'>\
         <button id=a style='all: unset; display: block'><div style='width: 50px; height: 10px'></div></button>\
         <button id=b style='all: unset; display: flex; margin: 0 auto'><div style='width: 50px; height: 10px'></div></button>\
         <button id=c style='all: unset; display: block; width: 100%'><div style='width: 50px; height: 10px'></div></button>\
         <button id=d style='all: unset; display: block; height: 100%; aspect-ratio: 1'><div style='width: 50px; height: 10px'></div></button></div>\
         <div style='display: flex; flex-direction: column; width: 400px'><button id=e style='all: unset'><div style='width: 50px; height: 10px'></div></button></div>",
        "",
    );
    assert_rect(&d, "a", 0.0, 0.0, 50.0, 10.0);
    assert_rect(&d, "b", 175.0, 10.0, 50.0, 10.0);
    assert_rect(&d, "c", 0.0, 20.0, 400.0, 10.0);
    assert_rect(&d, "d", 0.0, 30.0, 50.0, 50.0);
    assert_rect(&d, "e", 0.0, 80.0, 400.0, 10.0);
}

#[test]
fn aspect_ratio_never_shrinks_below_content() {
    let d = run(
        "<div id=a style='width: 100px; aspect-ratio: 10'><div style='height: 40px'></div></div>",
        "",
    );
    assert_rect(&d, "a", 0.0, 0.0, 100.0, 40.0);
}

#[test]
fn aspect_ratio_on_grid_and_flex_containers() {
    let d = run(
        "<div id=g style='display: grid; width: 300px; aspect-ratio: 3 / 1; grid-template-rows: 1fr 1fr'><div id=r1></div><div id=r2></div></div>",
        "",
    );
    assert_rect(&d, "g", 0.0, 0.0, 300.0, 100.0);
    assert_rect(&d, "r2", 0.0, 50.0, 300.0, 50.0);
}
