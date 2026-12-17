//! Painting order and robustness tests.

use rustomium_dom::Dom;
use rustomium_gfx::{Brush, Color, CpuRenderer, DisplayItem, DisplayList, RgbaImage, Shape};
use rustomium_layout::{FragmentTree, Size, layout, testing::SimpleStyler};
use rustomium_text::FontContext;

fn tree(html: &str, css: &str, w: f32, h: f32) -> FragmentTree {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
    let mut fonts = FontContext::bundled_only();
    layout(&dom, doc, &styles, &mut fonts, Size::new(w, h))
}

fn list(html: &str, css: &str) -> DisplayList {
    let l = rustomium_paint::paint(&tree(html, css, 400.0, 300.0));
    assert_eq!(l.depth(), 0);
    l
}

fn render(html: &str, css: &str) -> RgbaImage {
    let l = list(html, css);
    CpuRenderer::deterministic().render(&l, 400, 300, 1.0, Color::WHITE)
}

/// Index of the first rect fill with colour `c`.
fn fill_index(l: &DisplayList, c: Color) -> Option<usize> {
    l.items().iter().position(|i| match i {
        DisplayItem::Fill {
            brush: Brush::Solid(b),
            shape: Shape::Rect(_) | Shape::RoundedRect(..),
            ..
        } => *b == c,
        _ => false,
    })
}

const RED: Color = Color::rgb(255, 0, 0);
const BLUE: Color = Color::rgb(0, 0, 255);
const LIME: Color = Color::rgb(0, 255, 0);

#[test]
fn canvas_background_comes_from_body_when_root_is_transparent() {
    let t = tree("<p>x</p>", "body { background: red }", 100.0, 100.0);
    assert_eq!(
        t.canvas_background,
        rustomium_style::computed::Rgba::rgb8(255, 0, 0)
    );
    let l = rustomium_paint::paint(&t);
    // Painted once, on the canvas (not again for <body>).
    let fills = l
        .items()
        .iter()
        .filter(|i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == RED))
        .count();
    assert_eq!(fills, 1);
}

#[test]
fn stacking_order_follows_appendix_e() {
    let l = list(
        r#"<div style="position: relative; z-index: 0; background: lime; height: 50px">
             <div style="position: absolute; z-index: -1; background: red; width: 10px; height: 10px"></div>
             <div style="position: absolute; z-index: 5; background: blue; width: 10px; height: 10px"></div>
             <div style="background: rgb(1,2,3); height: 10px"></div>
           </div>"#,
        "",
    );
    let lime = fill_index(&l, LIME).expect("lime");
    let red = fill_index(&l, RED).expect("red");
    let blue = fill_index(&l, BLUE).expect("blue");
    let block = fill_index(&l, Color::rgb(1, 2, 3)).expect("in-flow block");
    // Stacking context background, negative z, in-flow blocks, positive z.
    assert!(
        lime < red && red < block && block < blue,
        "{lime} {red} {block} {blue}"
    );
}

#[test]
fn absolutely_positioned_boxes_paint_in_their_parents_stacking_context() {
    // reCAPTCHA's challenge bubble: a fixed click catcher (red) and, later
    // with the same z-index, the challenge (blue), both inside a `z-index`
    // container. The catcher paints inside the container, below the
    // challenge, though its fragment is a child of the viewport.
    let l = list(
        r#"<div style="position: absolute; left: 20px; top: 20px; width: 100px; z-index: 9">
             <div style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; z-index: 9; background: red"></div>
             <div style="position: relative; z-index: 9; background: blue; height: 50px"></div>
           </div>"#,
        "body { margin: 0 }",
    );
    let red = fill_index(&l, RED).expect("catcher");
    let blue = fill_index(&l, BLUE).expect("challenge");
    assert!(red < blue, "{red} {blue}");
    let img = CpuRenderer::deterministic().render(&l, 400, 300, 1.0, Color::WHITE);
    assert_eq!(img.pixel(30, 30), [0, 0, 255, 255]);
    assert_eq!(img.pixel(5, 5), [255, 0, 0, 255]);
    // In tree order too without stacking contexts: the later relative box
    // paints above the absolutely positioned box hoisted to the containing
    // block.
    let l = list(
        r#"<div style="position: relative; height: 100px">
             <div><div style="position: absolute; left: 0; top: 0; width: 50px; height: 50px; background: red"></div></div>
             <div style="position: relative; height: 20px; background: blue"></div>
           </div>"#,
        "body { margin: 0 }",
    );
    let red = fill_index(&l, RED).expect("absolute");
    let blue = fill_index(&l, BLUE).expect("relative");
    assert!(red < blue, "{red} {blue}");
}

#[test]
fn floats_paint_after_blocks_and_positioned_last() {
    let l = list(
        r#"<div style="position: relative; background: blue; width: 10px; height: 10px"></div>
           <div style="float: left; background: lime; width: 10px; height: 10px"></div>
           <div style="background: red; height: 10px"></div>"#,
        "",
    );
    let red = fill_index(&l, RED).expect("block");
    let lime = fill_index(&l, LIME).expect("float");
    let blue = fill_index(&l, BLUE).expect("positioned");
    assert!(red < lime && lime < blue);
}

#[test]
fn overflow_hidden_clips_and_opacity_groups() {
    let l = list(
        r#"<div style="overflow: hidden; width: 20px; height: 20px"><div style="background: red; width: 100px; height: 100px"></div></div>
           <div style="opacity: 0.5; background: blue; height: 10px"></div>"#,
        "body { margin: 0 }",
    );
    assert!(
        l.items()
            .iter()
            .any(|i| matches!(i, DisplayItem::PushClip(..)))
    );
    assert!(
        l.items()
            .iter()
            .any(|i| matches!(i, DisplayItem::PushOpacity(o) if (*o - 0.5).abs() < 1e-6))
    );
    let img = CpuRenderer::deterministic().render(&l, 400, 300, 1.0, Color::WHITE);
    assert_eq!(img.pixel(10, 10), [255, 0, 0, 255]);
    // Outside the 20×20 clip the red child is not visible.
    assert_eq!(img.pixel(50, 10), [255, 255, 255, 255]);
}

#[test]
fn visibility_hidden_is_not_painted() {
    let img = render(
        r#"<div style="visibility: hidden; background: red; height: 50px"><div style="visibility: visible; background: blue; height: 10px"></div></div>"#,
        "body { margin: 0 }",
    );
    assert_eq!(img.pixel(5, 5), [0, 0, 255, 255]);
    assert_eq!(img.pixel(5, 30), [255, 255, 255, 255]);
}

#[test]
fn text_and_decorations_are_emitted() {
    let l = list(
        r#"<p style="text-decoration: underline line-through">hello <b>world</b></p>"#,
        "",
    );
    let glyph_runs = l
        .items()
        .iter()
        .filter(|i| matches!(i, DisplayItem::Glyphs(_)))
        .count();
    assert!(glyph_runs >= 2);
    let first_glyphs = l
        .items()
        .iter()
        .position(|i| matches!(i, DisplayItem::Glyphs(_)))
        .expect("glyphs");
    let black_fills: Vec<usize> = l
        .items()
        .iter()
        .enumerate()
        .filter(|(_, i)| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == Color::BLACK))
        .map(|(n, _)| n)
        .collect();
    // Underline before the text, line-through after it.
    assert!(black_fills.first().is_some_and(|&n| n < first_glyphs));
    assert!(black_fills.last().is_some_and(|&n| n > first_glyphs));
}

#[test]
fn deep_documents_paint_without_stack_overflow() {
    let depth = 4000;
    let html = format!(
        "{}deep{}",
        "<div style=\"position: relative; opacity: 0.99; overflow: hidden\">".repeat(depth),
        "</div>".repeat(depth)
    );
    // (Unoptimized layout frames take over 7 KiB per level, for up to
    // `MAX_DEPTH` levels: slightly more than 1 MiB in all.)
    let stack = if cfg!(debug_assertions) {
        4 << 20
    } else {
        1 << 20
    };
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            let l = list(&html, "");
            assert_eq!(l.depth(), 0);
        })
        .expect("spawn")
        .join()
        .expect("must not crash");
}

#[test]
fn malformed_documents_render() {
    let img = render(
        r#"<div style="width: 1e30px; border: 1e9px solid red; border-radius: 1e20px; opacity: -1">x</div>
           <span style="font-size: 0; letter-spacing: -1000px; word-spacing: 1e9px">a b c</span>
           <div style="position: fixed; left: -1e9px; top: 1e9px; z-index: -2147483648">y</div>"#,
        "",
    );
    assert_eq!(img.width, 400);
}

#[test]
fn outlines_are_stroked_outside_the_border_box() {
    // A 4px solid lime outline around a 100x50 box at (20, 20), offset 2px.
    let css = "body { margin: 0 } div { margin: 20px; width: 100px; height: 50px; outline: 4px solid lime; outline-offset: 2px }";
    let l = list("<div></div>", css);
    let stroke = l.items().iter().find_map(|i| match i {
        DisplayItem::Stroke {
            brush: Brush::Solid(c),
            shape: Shape::Rect(r),
            ..
        } if *c == LIME => Some(*r),
        _ => None,
    });
    let r = stroke.expect("outline stroke");
    // Centre line: border box inflated by offset + width / 2 = 4px.
    assert!(
        (r.x0 - 16.0).abs() < 0.01 && (r.y0 - 16.0).abs() < 0.01,
        "{r:?}"
    );
    assert!(
        (r.x1 - 124.0).abs() < 0.01 && (r.y1 - 74.0).abs() < 0.01,
        "{r:?}"
    );
    let img = render("<div></div>", css);
    assert_eq!(img.pixel(15, 40), [0, 255, 0, 255]);
    assert_eq!(
        img.pixel(19, 40),
        [255, 255, 255, 255],
        "offset gap stays unpainted"
    );
    // `outline: none` and `auto` (the focus ring, drawn by the embedder) paint nothing.
    for o in ["none", "auto"] {
        let l = list(
            "<div></div>",
            &css.replace("4px solid lime", &format!("4px {o} lime")),
        );
        assert!(!l.items().iter().any(
            |i| matches!(i, DisplayItem::Stroke { brush: Brush::Solid(c), .. } if *c == LIME)
        ));
    }
}

/// Draws a page's list as the browser's compositor does at document scroll
/// offset `y` (translated, with the scroll offset for sticky groups).
fn composite(page: DisplayList, y: f32) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_transform(rustomium_gfx::Affine::translate(0.0, -y));
    ui.push_scroll_offset(rustomium_gfx::Vec2::new(0.0, y));
    ui.push_list(std::sync::Arc::new(page));
    ui.pop();
    ui.pop();
    CpuRenderer::deterministic().render(&ui, 400, 300, 1.0, Color::WHITE)
}

const STICKY_PAGE: &str = r#"<div id=p style="height: 1000px; background: blue">
    <div style="height: 100px"></div>
    <div style="position: sticky; top: 10px; height: 40px; background: lime"></div></div>
    <div style="height: 2000px"></div>"#;

#[test]
fn compositor_moves_sticky_boxes_with_the_document_scroll() {
    let css = "body { margin: 0 } div { display: block }";
    // Painted unscrolled, drawn scrolled by 300px: stuck at 10px.
    let page = rustomium_paint::paint(&tree(STICKY_PAGE, css, 400.0, 300.0));
    let img = composite(page.clone(), 300.0);
    assert_eq!(img.pixel(5, 30), [0, 255, 0, 255]);
    assert_eq!(img.pixel(5, 5), [0, 0, 255, 255]);
    assert_eq!(img.pixel(5, 60), [0, 0, 255, 255]);
    // The same as painting after the renderer applied the scroll offset.
    let mut t = tree(STICKY_PAGE, css, 400.0, 300.0);
    rustomium_layout::apply_sticky_offsets(&mut t, rustomium_layout::Point::new(0.0, 300.0));
    let repainted = composite(rustomium_paint::paint(&t), 300.0);
    assert_eq!(
        img.compare(&repainted, 0)
            .expect("same size")
            .differing_pixels,
        0
    );
    // A list painted at 300 drawn at 0: back in flow (100px).
    let at_top = composite(rustomium_paint::paint(&t), 0.0);
    assert_eq!(at_top.pixel(5, 120), [0, 255, 0, 255]);
    assert_eq!(at_top.pixel(5, 30), [0, 0, 255, 255]);
    // Un-sticks at the end of its parent (1000px): 960..1000 at 980.
    let end = composite(page, 980.0);
    assert_eq!(end.pixel(5, 0), [0, 255, 0, 255]);
    assert_eq!(end.pixel(5, 15), [0, 255, 0, 255]);
    assert_eq!(end.pixel(5, 25), [255, 255, 255, 255]);
    // Without a scroll offset (headless screenshots) it draws as painted.
    let plain = CpuRenderer::deterministic().render(
        &rustomium_paint::paint(&t),
        400,
        300,
        1.0,
        Color::WHITE,
    );
    assert_eq!(plain.pixel(5, 120), [0, 0, 255, 255]);
}

#[test]
fn sticky_boxes_are_stacking_contexts() {
    // A sticky box with z-index 1 paints above a later positioned sibling,
    // and its z-index: -1 child stays above its own background.
    let l = list(
        r#"<div style="position: sticky; top: 0; z-index: 1; height: 50px; background: lime">
             <div style="position: relative; z-index: -1; height: 20px; background: blue"></div></div>
           <div style="position: relative; margin-top: -50px; height: 50px; background: red"></div>"#,
        "body { margin: 0 } div { display: block }",
    );
    let (lime, blue, red) = (
        fill_index(&l, LIME).expect("lime"),
        fill_index(&l, BLUE).expect("blue"),
        fill_index(&l, RED).expect("red"),
    );
    assert!(red < lime && lime < blue, "{red} {lime} {blue}");
}

const FIXED_PAGE: &str = r#"<div style="height: 100px"></div>
    <div style="position: sticky; top: 40px; height: 20px; background: blue">
      <div style="position: fixed; top: 200px; left: 300px; width: 20px; height: 20px; background: yellow"></div></div>
    <div style="height: 3000px"></div>
    <div style="position: fixed; top: 0; left: 0; width: 400px; height: 30px; background: lime">
      <div style="position: sticky; top: 0; height: 10px; background: red"></div></div>
    <div style="position: fixed; bottom: 10px; left: 20px; width: 50px; height: 20px; background: orange"></div>"#;

#[test]
fn compositor_keeps_fixed_boxes_in_the_viewport() {
    let css = "body { margin: 0 } div { display: block }";
    let at = |y: f32| {
        let mut t = tree(FIXED_PAGE, css, 400.0, 300.0);
        let p = rustomium_layout::Point::new(0.0, y);
        rustomium_layout::apply_fixed_offsets(&mut t, p);
        rustomium_layout::apply_sticky_offsets(&mut t, p);
        t
    };
    // Fixed boxes do not count towards the scrollable overflow.
    assert_eq!(at(0.0).document_size.height, 3120.0);
    let painted = rustomium_paint::paint(&at(0.0));
    for y in [0.0, 37.0, 300.0, 2500.0] {
        let img = composite(painted.clone(), y);
        // The header with its sticky child and the bottom button stay;
        // the page's sticky box sticks at 40px once scrolled past 60px.
        assert_eq!(img.pixel(200, 5), [255, 0, 0, 255], "at {y}");
        assert_eq!(img.pixel(200, 20), [0, 255, 0, 255], "at {y}");
        assert_eq!(img.pixel(30, 280), [255, 165, 0, 255], "at {y}");
        assert_eq!(img.pixel(30, 295), WHITE, "at {y}");
        // Fixed inside the sticky box: in place too.
        assert_eq!(img.pixel(310, 210), [255, 255, 0, 255], "at {y}");
        if y >= 60.0 {
            assert_eq!(img.pixel(200, 50), [0, 0, 255, 255], "at {y}");
        }
        // The same as painting after the renderer applied the offset.
        let repainted = composite(rustomium_paint::paint(&at(y)), y);
        let diff = img.compare(&repainted, 0).expect("same size");
        assert_eq!(diff.differing_pixels, 0, "at {y}");
    }
    // A list painted scrolled, drawn back at the top: still in place.
    let img = composite(rustomium_paint::paint(&at(900.0)), 0.0);
    assert_eq!(img.pixel(200, 5), [255, 0, 0, 255]);
    assert_eq!(img.pixel(200, 20), [0, 255, 0, 255]);
    assert_eq!(img.pixel(30, 280), [255, 165, 0, 255]);
    assert_eq!(img.pixel(200, 110), [0, 0, 255, 255]);
    // Without a scroll offset (headless screenshots) it draws as painted.
    let plain = CpuRenderer::deterministic().render(
        &rustomium_paint::paint(&at(900.0)),
        400,
        300,
        1.0,
        Color::WHITE,
    );
    assert_eq!(plain.pixel(200, 20), WHITE);
}

const WHITE: [u8; 4] = [255, 255, 255, 255];

/// Draws `l` with scroller offsets (as the browser's compositor does).
fn composite_scrolled(l: DisplayList, offsets: Vec<(u64, rustomium_gfx::Vec2)>) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_scroller_offsets(std::sync::Arc::new(rustomium_gfx::ScrollerOffsets::new(
        offsets,
    )));
    ui.push_list(std::sync::Arc::new(l));
    ui.pop();
    CpuRenderer::deterministic().render(&ui, 400, 300, 1.0, Color::WHITE)
}

#[test]
fn user_scrollers_paint_their_content_in_scroller_groups() {
    // An in-flow red block, a positioned (hoisted) blue box and a lime
    // block below the scrollport, in an `overflow: auto` box; an
    // `overflow: hidden` box gets no group.
    let l = list(
        r#"<div id=s style="overflow: auto; width: 100px; height: 100px"><div style="background: red; height: 100px"></div><div style="position: relative; background: blue; height: 50px; width: 50px"></div><div style="background: lime; height: 100px"></div></div>
           <div style="overflow: hidden; width: 20px; height: 20px"><div style="height: 50px"></div></div>"#,
        "body { margin: 0 }",
    );
    let groups: Vec<_> = l
        .items()
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushScroller(g) => Some(*g),
            _ => None,
        })
        .collect();
    assert!(!groups.is_empty());
    let id = groups[0].id;
    // One scroller: its in-flow and hoisted parts carry the same id.
    assert!(groups.len() >= 2, "{groups:?}");
    assert!(groups.iter().all(|g| g.id == id && g.painted.y == 0.0));
    // As painted: red, the positioned box below the port.
    let img = composite_scrolled(l.clone(), Vec::new());
    assert_eq!(img.pixel(10, 50), [255, 0, 0, 255]);
    // The compositor scrolls by 100: the blue box and the lime block
    // move into the port together, still clipped to it.
    let img = composite_scrolled(l, vec![(id, rustomium_gfx::Vec2::new(0.0, 100.0))]);
    assert_eq!(img.pixel(10, 20), [0, 0, 255, 255]);
    assert_eq!(img.pixel(80, 20), [255, 255, 255, 255]);
    assert_eq!(img.pixel(10, 70), [0, 255, 0, 255]);
    assert_eq!(img.pixel(10, 105), [255, 255, 255, 255]);
}

/// A scroller (padding 10px) holding a sticky header and, further down,
/// a sticky section with a sticky box of its own inside.
const STICKY_SCROLLER: &str = r#"<div id=s style="overflow: auto; width: 200px; height: 100px; padding: 10px; background: white">
    <div style="height: 30px"></div>
    <div style="position: sticky; top: 0; height: 20px; background: lime"></div>
    <div style="height: 300px; background: blue"></div>
    <div style="position: sticky; top: 5px; height: 40px; background: yellow">
      <div style="height: 10px"></div>
      <div style="position: sticky; top: 30px; height: 10px; background: red"></div></div></div>"#;

#[test]
fn compositor_moves_sticky_boxes_with_their_scroller() {
    let css = "body { margin: 0 } div { display: block }";
    let painted = rustomium_paint::paint(&tree(STICKY_SCROLLER, css, 400.0, 300.0));
    let id = painted
        .items()
        .iter()
        .find_map(|i| match i {
            DisplayItem::PushScroller(g) => Some(g.id),
            _ => None,
        })
        .expect("scroller group");
    // The sticky boxes carry the scroller in their constraints.
    let stuck: Vec<_> = painted
        .items()
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushSticky(c) => Some(c.scroller),
            _ => None,
        })
        .collect();
    assert_eq!(stuck, vec![Some(id), Some(id), Some(id)]);
    let at = |y: f32| {
        let mut t = tree(STICKY_SCROLLER, css, 400.0, 300.0);
        let mut offsets = std::collections::HashMap::new();
        offsets.insert(rustomium_dom::NodeId::from_bits(id), (0.0, y));
        rustomium_layout::apply_scroll_offsets(&mut t, &offsets);
        rustomium_layout::apply_sticky_offsets(&mut t, rustomium_layout::Point::ZERO);
        t
    };
    for y in [0.0, 20.0, 100.0, 250.0, 290.0, 400.0] {
        // (Past 300 the section covers the header.)
        let img = composite_scrolled(
            painted.clone(),
            vec![(id, rustomium_gfx::Vec2::new(0.0, y))],
        );
        // The same as painting after the renderer applied the offset.
        let repainted = composite_scrolled(
            rustomium_paint::paint(&at(y)),
            vec![(id, rustomium_gfx::Vec2::new(0.0, y))],
        );
        let diff = img.compare(&repainted, 0).expect("same size");
        assert_eq!(diff.differing_pixels, 0, "at {y}");
        if (30.0..=250.0).contains(&y) {
            // Stuck at the top of the scrollport (inside the padding).
            assert_eq!(img.pixel(50, 15), [0, 255, 0, 255], "at {y}");
            assert_eq!(img.pixel(50, 35), [0, 0, 255, 255], "at {y}");
        }
    }
    // Painted scrolled, drawn back at the top: the header back in flow.
    let img = composite_scrolled(
        rustomium_paint::paint(&at(250.0)),
        vec![(id, rustomium_gfx::Vec2::ZERO)],
    );
    assert_eq!(img.pixel(50, 45), [0, 255, 0, 255]);
    assert_eq!(img.pixel(50, 15), [255, 255, 255, 255]);
}

/// A list painted with the real style system (`transform`).
fn styled_list(html: &str) -> DisplayList {
    use rustomium_style::Stylist;
    use rustomium_style::computed::{ColorScheme, Device};
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let device = Device {
        viewport_width: 400.0,
        viewport_height: 300.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let l = rustomium_paint::paint(&layout(
        &dom,
        doc,
        &styles,
        &mut fonts,
        Size::new(400.0, 300.0),
    ));
    assert_eq!(l.depth(), 0);
    l
}

#[test]
fn groups_that_draw_nothing_are_left_out() {
    // Hidden boxes and boxes scaled to nothing whose opacity or transform
    // changes (an animation frame) paint the same list: no new frame.
    let page = |opacity: f32, angle: u32| {
        styled_list(&format!(
            "<style>body {{ margin: 0 }} div {{ width: 50px; height: 50px; background: red }}</style>
             <p>shown</p>
             <div style=\"visibility: hidden; opacity: {opacity}; transform: rotate({angle}deg)\"></div>
             <section style=\"visibility: hidden\"><div style=\"opacity: {opacity}\"></div></section>
             <div style=\"opacity: {opacity}; transform: scale(0) rotate({angle}deg)\"><p>text</p></div>
             <div style=\"opacity: 0; transform: rotate({angle}deg)\"></div>"
        ))
    };
    let a = page(0.3, 10);
    let b = page(0.7, 20);
    assert_eq!(a, b);
    assert!(
        !a.items().iter().any(|i| matches!(
            i,
            DisplayItem::PushOpacity(_) | DisplayItem::PushTransform(_)
        )),
        "{:?}",
        a.items()
    );
    assert_eq!(fill_index(&a, RED), None);
    // A visible one still paints in its groups.
    let shown = styled_list(
        "<div style=\"width: 50px; height: 50px; background: red; opacity: 0.5; transform: scale(0.5)\"></div>",
    );
    assert!(fill_index(&shown, RED).is_some());
    assert!(
        shown
            .items()
            .iter()
            .any(|i| matches!(i, DisplayItem::PushOpacity(_)))
    );
}
