//! Flex layout behaviour tests (CSS Flexbox 1 §9), using the real cascade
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

const BOX: &str = ".c { display: flex; width: 300px } .c > div { height: 10px }";

#[test]
fn grow_distributes_free_space_by_factor() {
    let d = run(
        r#"<div class=c><div id=a style="flex: 1"></div><div id=b style="flex: 2"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").width, 100.0);
    assert_approx!(d.rect("b").width, 200.0);
    assert_approx!(d.rect("b").x, 100.0);
}

#[test]
fn grow_adds_to_the_base_size() {
    let d = run(
        r#"<div class=c><div id=a style="flex: 1 1 100px"></div><div id=b style="flex: 1 1 50px"></div></div>"#,
        BOX,
    );
    // Free space 150 shared equally.
    assert_approx!(d.rect("a").width, 175.0);
    assert_approx!(d.rect("b").width, 125.0);
}

#[test]
fn shrink_is_weighted_by_base_size() {
    let d = run(
        r#"<div class=c><div id=a style="width: 200px"></div><div id=b style="width: 400px"></div></div>"#,
        BOX,
    );
    // Overflow 300, scaled shrink factors 200:400.
    assert_approx!(d.rect("a").width, 100.0);
    assert_approx!(d.rect("b").width, 200.0);
}

#[test]
fn max_violation_freezes_and_redistributes() {
    let d = run(
        r#"<div class=c><div id=a style="flex: 1; max-width: 50px"></div><div id=b style="flex: 1"></div><div id=e style="flex: 1"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").width, 50.0);
    assert_approx!(d.rect("b").width, 125.0);
    assert_approx!(d.rect("e").width, 125.0);
}

#[test]
fn min_violation_freezes_while_shrinking() {
    let d = run(
        r#"<div class=c><div id=a style="width: 300px; min-width: 250px"></div><div id=b style="width: 300px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").width, 250.0);
    assert_approx!(d.rect("b").width, 50.0);
}

#[test]
fn automatic_minimum_size_prevents_shrinking_below_content() {
    let d = run(
        r#"<div class=c style="width: 50px"><div id=a style="height: auto">Unbreakablewordhere</div></div>
           <div class=c style="width: 50px"><div id=b style="height: auto; min-width: 0">Unbreakablewordhere</div></div>
           <div class=c style="width: 50px"><div id=e style="height: auto; overflow: hidden">Unbreakablewordhere</div></div>"#,
        BOX,
    );
    assert!(d.rect("a").width > 100.0, "{:?}", d.rect("a"));
    assert_approx!(d.rect("b").width, 50.0);
    // Scroll containers have a zero automatic minimum.
    assert_approx!(d.rect("e").width, 50.0);
}

#[test]
fn wrapping_collects_lines() {
    let d = run(
        r#"<div class=c style="flex-wrap: wrap"><div id=a style="width: 120px"></div><div id=b style="width: 120px; height: 30px"></div><div id=e style="width: 120px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").y, 0.0);
    assert_approx!(d.rect("b").x, 120.0);
    // Second line starts below the tallest item of the first line.
    assert_approx!(d.rect("e").y, 30.0);
    assert_approx!(d.rect("e").x, 0.0);
}

#[test]
fn wrap_reverse_stacks_lines_upwards() {
    let d = run(
        r#"<div class=c style="flex-wrap: wrap-reverse"><div id=a style="width: 200px"></div><div id=b style="width: 200px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").y, 10.0);
    assert_approx!(d.rect("b").y, 0.0);
}

#[test]
fn justify_content_values() {
    let item = r#"<div style="width: 50px"></div>"#;
    let row = |jc: &str, id: &str| {
        format!(
            r#"<div class=c style="justify-content: {jc}"><div id={id}a style="width: 50px"></div>{item}<div id={id}z style="width: 50px"></div></div>"#
        )
    };
    let d = run(
        &[
            row("flex-end", "e"),
            row("center", "c"),
            row("space-between", "b"),
            row("space-around", "a"),
            row("space-evenly", "v"),
        ]
        .concat(),
        BOX,
    );
    assert_approx!(d.rect("ea").x, 150.0);
    assert_approx!(d.rect("ca").x, 75.0);
    assert_approx!(d.rect("ba").x, 0.0);
    assert_approx!(d.rect("bz").x, 250.0);
    assert_approx!(d.rect("aa").x, 25.0);
    assert_approx!(d.rect("az").x, 225.0);
    assert_approx!(d.rect("va").x, 37.5);
}

#[test]
fn space_between_with_overflow_falls_back_to_start() {
    let d = run(
        r#"<div class=c style="justify-content: space-around"><div id=a style="width: 400px; flex-shrink: 0"></div></div>
           <div class=c style="justify-content: safe center"><div id=b style="width: 400px; flex-shrink: 0"></div></div>
           <div class=c style="justify-content: center"><div id=e style="width: 400px; flex-shrink: 0"></div></div>"#,
        BOX,
    );
    // space-around with negative free space behaves as center.
    assert_approx!(d.rect("a").x, -50.0);
    assert_approx!(d.rect("b").x, 0.0);
    assert_approx!(d.rect("e").x, -50.0);
}

#[test]
fn auto_margins_absorb_free_space_before_justify() {
    let d = run(
        r#"<div class=c style="justify-content: center"><div id=a style="width: 50px"></div><div id=b style="width: 50px; margin-left: auto"></div></div>
           <div class=c style="height: 100px"><div id=e style="width: 50px; margin: auto"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").x, 0.0);
    assert_approx!(d.rect("b").x, 250.0);
    // Auto margins on both axes center the item.
    assert_approx!(d.rect("e").x, 125.0);
    assert_approx!(d.rect("e").y, 10.0 + 45.0);
}

#[test]
fn align_items_and_align_self() {
    let d = run(
        r#"<div class=c style="height: 100px; align-items: center">
             <div id=a style="width: 10px; height: 20px"></div>
             <div id=b style="width: 10px; height: 20px; align-self: flex-end"></div>
             <div id=e style="width: 10px; height: auto; align-self: stretch"></div>
             <div id=f style="width: 10px; height: 20px; align-self: start"></div>
           </div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").y, 40.0);
    assert_approx!(d.rect("b").y, 80.0);
    assert_approx!(d.rect("e").height, 100.0);
    assert_approx!(d.rect("f").y, 0.0);
}

#[test]
fn stretch_uses_the_line_cross_size() {
    let d = run(
        r#"<div class=c><div id=a style="width: 10px; height: auto"></div><div id=b style="width: 10px; height: 40px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").height, 40.0);
}

#[test]
fn baseline_alignment() {
    let d = run(
        r#"<div class=c style="align-items: baseline">
             <div id=a style="height: auto; font-size: 32px; line-height: 40px">Big</div>
             <div id=b style="height: auto; padding-top: 2px">small</div>
           </div>"#,
        BOX,
    );
    let a = d.rect("a");
    let b = d.rect("b");
    // The small item is pushed down so the baselines line up.
    assert!(b.y > a.y + 5.0, "{a:?} {b:?}");
}

#[test]
fn column_direction_grows_into_definite_height() {
    let d = run(
        r#"<div class=c style="flex-direction: column; height: 200px">
             <div id=a></div><div id=b style="flex: 1"></div><div id=e></div>
           </div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").y, 0.0);
    assert_approx!(d.rect("b").y, 10.0);
    assert_approx!(d.rect("b").height, 180.0);
    assert_approx!(d.rect("e").y, 190.0);
    // Column items stretch to the container width.
    assert_approx!(d.rect("a").width, 300.0);
}

#[test]
fn column_with_auto_height_sizes_to_content_and_min_height() {
    let d = run(
        r#"<div id=c class=c style="flex-direction: column"><div id=a></div><div id=b style="height: 30px"></div></div>
           <div id=m class=c style="flex-direction: column; min-height: 100px"><div id=x style="flex: 1"></div><div style="height: 20px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("c").height, 40.0);
    assert_approx!(d.rect("m").height, 100.0);
    assert_approx!(d.rect("x").height, 80.0);
}

#[test]
fn reverse_directions() {
    let d = run(
        r#"<div class=c style="flex-direction: row-reverse"><div id=a style="width: 50px"></div><div id=b style="width: 50px"></div></div>
           <div class=c style="flex-direction: column-reverse; height: 100px"><div id=e></div><div id=f></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").x, 250.0);
    assert_approx!(d.rect("b").x, 200.0);
    let top = d.rect("e").y - 90.0;
    assert_approx!(d.rect("f").y, top + 80.0);
}

#[test]
fn order_changes_visual_and_paint_order() {
    let d = run(
        r#"<div class=c><div id=a style="width: 50px; order: 2"></div><div id=b style="width: 50px"></div><div id=e style="width: 50px; order: -1"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("e").x, 0.0);
    assert_approx!(d.rect("b").x, 50.0);
    assert_approx!(d.rect("a").x, 100.0);
}

#[test]
fn gaps_between_items_and_lines() {
    let d = run(
        r#"<div class=c style="flex-wrap: wrap; gap: 5px 10px"><div id=a style="width: 140px"></div><div id=b style="width: 140px"></div><div id=e style="width: 140px"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("b").x, 150.0);
    assert_approx!(d.rect("e").y, 15.0);
}

#[test]
fn align_content_distributes_lines() {
    let d = run(
        r#"<div class=c style="flex-wrap: wrap; height: 100px; align-content: space-between"><div id=a style="width: 200px"></div><div id=b style="width: 200px"></div></div>
           <div class=c style="flex-wrap: wrap; height: 100px"><div id=e style="width: 200px; height: auto"></div><div id=f style="width: 200px; height: auto"></div></div>"#,
        BOX,
    );
    let base = d.rect("a").y;
    assert_approx!(d.rect("b").y - base, 90.0);
    // Default `normal` stretches lines, and items stretch into them.
    assert_approx!(d.rect("e").height, 50.0);
    assert_approx!(d.rect("f").height, 50.0);
}

#[test]
fn percentages_resolve_against_the_container() {
    let d = run(
        r#"<div class=c><div id=a style="flex: 0 0 25%"></div><div id=b style="width: 50%; flex-shrink: 0"></div></div>"#,
        BOX,
    );
    assert_approx!(d.rect("a").width, 75.0);
    assert_approx!(d.rect("b").width, 150.0);
}

#[test]
fn inline_flex_shrinks_to_fit_and_sits_on_a_line() {
    let d = run(
        r#"<p style="margin: 0">x <span id=f style="display: inline-flex"><span id=a style="width: 30px; height: 10px"></span><span id=b style="width: 20px; height: 10px"></span></span> y</p>"#,
        "",
    );
    assert_approx!(d.rect("f").width, 50.0);
    assert_approx!(d.rect("b").x - d.rect("a").x, 30.0);
}

#[test]
fn text_runs_become_anonymous_items_and_abspos_children_do_not_flex() {
    let d = run(
        r#"<div id=c class=c style="position: relative">text <div id=a style="width: 50px"></div><div id=p style="position: absolute; right: 0; top: 0; width: 5px"></div></div>"#,
        BOX,
    );
    assert!(d.rect("a").x > 20.0, "{:?}", d.rect("a"));
    assert_approx!(d.rect("p").x, 295.0);
}

#[test]
fn deep_nesting_is_bounded() {
    let mut html = String::new();
    for _ in 0..300 {
        html.push_str(r#"<div style="display: flex">"#);
    }
    html.push('x');
    let d = run(&html, "");
    assert!(d.tree.document_size().height > 0.0);
}

#[test]
fn column_items_take_their_height_from_aspect_ratio() {
    // CNN's lead images: a `<picture>` with `aspect-ratio: 16 / 9` and
    // only an absolutely positioned image inside, in a column flexbox.
    let d = run(
        r#"<div style="display: flex; flex-direction: column; width: 400px">
             <div id=a style="width: 100%; aspect-ratio: 16 / 9; overflow: hidden"><img style="position: absolute"></div>
             <div id=b style="aspect-ratio: 2"></div>
             <div id=c style="width: 200px; aspect-ratio: 1; padding: 10px"></div>
             <div id=d style="aspect-ratio: 4"><div style="height: 300px"></div></div>
             <div id=e style="aspect-ratio: 4; overflow: hidden"><div style="height: 300px"></div></div>
           </div>"#,
        "",
    );
    assert_approx!(d.rect("a").height, 225.0);
    assert_approx!(d.rect("b").height, 200.0);
    // The ratio applies to the content box (`box-sizing: content-box`).
    assert_approx!(d.rect("c").height, 220.0);
    // Taller contents grow the box (automatic minimum size)...
    assert_approx!(d.rect("d").height, 300.0);
    // ...unless it clips them.
    assert_approx!(d.rect("e").height, 100.0);
}

/// Static position of an abspos child: the sole flex item position
/// (CSS Flexbox 1 §4.1), in a 100x40 content box at (10, 5).
fn abspos_static(container: &str, child: &str) -> Rect {
    let doc = run(
        &format!(
            r#"<div style="display: flex; position: relative; width: 100px; height: 40px; padding: 5px 10px; {container}"><div id=a style="position: absolute; width: 20px; height: 10px; {child}"></div></div>"#
        ),
        "",
    );
    doc.rect("a")
}

#[test]
fn abspos_static_position_follows_justify_content_and_align_self() {
    let r = abspos_static("align-items: center", "");
    assert_approx!(r.y, 20.0);
    assert_approx!(r.x, 10.0);
    let r = abspos_static("justify-content: center", "align-self: end");
    assert_approx!(r.x, 50.0);
    assert_approx!(r.y, 35.0);
    // Distributions fall back to flex-start / center.
    assert_approx!(abspos_static("justify-content: space-between", "").x, 10.0);
    assert_approx!(abspos_static("justify-content: space-evenly", "").x, 50.0);
    // Reverse directions move flex-start; `start` follows the writing mode.
    assert_approx!(abspos_static("flex-direction: row-reverse", "").x, 90.0);
    assert_approx!(
        abspos_static("flex-direction: row-reverse; justify-content: start", "").x,
        10.0
    );
    assert_approx!(abspos_static("flex-wrap: wrap-reverse", "").y, 35.0);
    assert_approx!(
        abspos_static("flex-wrap: wrap-reverse", "align-self: start").y,
        5.0
    );
    assert_approx!(abspos_static("direction: rtl", "").x, 90.0);
    let r = abspos_static("flex-direction: column; justify-content: flex-end", "");
    assert_approx!(r.y, 35.0);
    assert_approx!(r.x, 10.0);
    // Margins: the margin box is aligned; `auto` margins are zero.
    let r = abspos_static("justify-content: flex-end", "margin: auto 4px 2px auto");
    assert_approx!(r.x, 86.0);
    let r = abspos_static("align-items: flex-end", "margin: auto 4px 2px auto");
    assert_approx!(r.y, 33.0);
    // align-content does not apply.
    assert_approx!(
        abspos_static("flex-wrap: wrap; align-content: center", "").y,
        5.0
    );
}

#[test]
fn abspos_static_position_overflow_is_unsafe_unless_safe() {
    // 120px wide child in a 100px content box: centered, overflowing.
    let r = abspos_static("justify-content: center", "width: 120px");
    assert_approx!(r.x, 0.0);
    // `safe` falls back to start when the box would overflow its
    // containing block.
    let r = abspos_static("justify-content: safe center", "width: 130px");
    assert_approx!(r.x, 10.0);
    // ... but not when it fits in the containing block (the padding box).
    let r = abspos_static("justify-content: safe center", "width: 110px");
    assert_approx!(r.x, 5.0);
}
