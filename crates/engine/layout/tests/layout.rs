//! Layout behaviour tests (bundled font only, so text metrics are deterministic).

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::testing::SimpleStyler;
use rustomium_layout::{Fragment, FragmentTree, Point, Rect, Size, layout};
use rustomium_text::FontContext;

struct Doc {
    dom: Dom,
    tree: FragmentTree,
}

fn run_at(html: &str, css: &str, width: f32, height: f32) -> Doc {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(&dom, doc, &styles, &mut fonts, Size::new(width, height));
    Doc { dom, tree }
}

fn run(html: &str, css: &str) -> Doc {
    run_at(html, css, 800.0, 600.0)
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

    fn boxes(&self, id: &str) -> Vec<Rect> {
        self.tree.border_boxes(self.node(id))
    }

    /// All line fragments (absolute rects) in tree order.
    fn lines(&self) -> Vec<Rect> {
        fn walk(f: &Fragment, origin: Point, out: &mut Vec<Rect>) {
            let r = f.rect().translate(origin.x, origin.y);
            if let Fragment::Line(_) = f {
                out.push(r);
            }
            for c in f.children() {
                walk(c, r.origin(), out);
            }
        }
        let mut out = Vec::new();
        for c in &self.tree.root.children {
            walk(c, Point::ZERO, &mut out);
        }
        out
    }

    /// Texts of all text fragments, in tree order.
    fn texts(&self) -> Vec<(String, Rect)> {
        fn walk(f: &Fragment, origin: Point, out: &mut Vec<(String, Rect)>) {
            let r = f.rect().translate(origin.x, origin.y);
            if let Fragment::Text(t) = f {
                out.push((t.text.clone(), r));
            }
            for c in f.children() {
                walk(c, r.origin(), out);
            }
        }
        let mut out = Vec::new();
        for c in &self.tree.root.children {
            walk(c, Point::ZERO, &mut out);
        }
        out
    }
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.05
}

macro_rules! assert_approx {
    ($a:expr, $b:expr) => {{
        let (a, b) = ($a, $b);
        assert!(approx(a, b), "{} = {a}, expected {b}", stringify!($a));
    }};
}

const RESET: &str = "body { margin: 0 } ";

// ----- widths and heights (CSS 2 §10.3, §10.6) -----

#[test]
fn auto_width_fills_containing_block() {
    let d = run(
        r#"<div id=a style="margin: 0 10px; padding: 5px; border: 2px solid"></div>"#,
        RESET,
    );
    let r = d.rect("a");
    assert_approx!(r.x, 10.0);
    assert_approx!(r.width, 780.0);
    assert_approx!(r.height, 14.0);
}

#[test]
fn auto_margins_center_fixed_width() {
    let d = run(
        r#"<div id=a style="width: 200px; margin: 0 auto"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("a").x, 300.0);
}

#[test]
fn overconstrained_ignores_margin_right_and_one_auto_margin_absorbs() {
    let d = run(
        r#"<div id=a style="width: 200px; margin-left: 50px; margin-right: 50px"></div>
           <div id=b style="width: 200px; margin-left: auto; margin-right: 100px"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("a").x, 50.0);
    assert_approx!(d.rect("b").x, 500.0);
}

#[test]
fn min_max_width_and_percentages() {
    let d = run(
        r#"<div style="width: 400px">
             <div id=a style="width: 50%"></div>
             <div id=b style="width: 90%; max-width: 100px"></div>
             <div id=c style="width: 10px; min-width: 30%"></div>
             <div id=d style="padding-left: 10%"></div>
           </div>"#,
        RESET,
    );
    assert_approx!(d.rect("a").width, 200.0);
    assert_approx!(d.rect("b").width, 100.0);
    assert_approx!(d.rect("c").width, 120.0);
    // Percentage padding refers to the containing block width.
    assert_approx!(d.rect("d").width, 400.0);
}

#[test]
fn box_sizing_border_box() {
    let d = run(
        r#"<div id=a style="box-sizing: border-box; width: 100px; height: 50px; padding: 10px; border: 5px solid"></div>
           <div id=b style="width: 100px; height: 50px; padding: 10px; border: 5px solid"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("a").width, 100.0);
    assert_approx!(d.rect("a").height, 50.0);
    assert_approx!(d.rect("b").width, 130.0);
    assert_approx!(d.rect("b").height, 80.0);
}

#[test]
fn heights_auto_percent_and_min_max() {
    let d = run(
        r#"<div id=p style="height: 200px"><div id=a style="height: 50%"></div></div>
           <div id=q><div id=b style="height: 50%"><div style="height: 30px"></div></div></div>
           <div id=c style="min-height: 40px"></div>
           <div id=e style="max-height: 10px"><div style="height: 30px"></div></div>"#,
        RESET,
    );
    assert_approx!(d.rect("a").height, 100.0);
    // Percentage of an auto-height containing block behaves as auto.
    assert_approx!(d.rect("b").height, 30.0);
    assert_approx!(d.rect("c").height, 40.0);
    assert_approx!(d.rect("e").height, 10.0);
}

#[test]
fn root_percentage_height_uses_viewport() {
    let d = run(
        r#"<div id=a style="height: 100%"></div>"#,
        "html, body { height: 100% } body { margin: 0 }",
    );
    assert_approx!(d.rect("a").height, 600.0);
}

// ----- margin collapsing (CSS 2 §8.3.1) -----

#[test]
fn sibling_margins_collapse_to_the_maximum() {
    let d = run(
        r#"<div id=a style="height: 10px; margin-bottom: 20px"></div>
           <div id=b style="height: 10px; margin-top: 30px"></div>
           <div id=c style="height: 10px; margin-top: -10px"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("b").y, 40.0);
    // Positive and negative margins add.
    assert_approx!(d.rect("c").y, 50.0 - 10.0);
}

#[test]
fn parent_and_first_child_margins_collapse() {
    let d = run(
        r#"<div id=p style="margin-top: 10px"><div id=c style="margin-top: 25px; height: 5px"></div></div>"#,
        RESET,
    );
    assert_approx!(d.rect("p").y, 25.0);
    assert_approx!(d.rect("c").y, 25.0);
    assert_approx!(d.rect("p").height, 5.0);
}

#[test]
fn border_or_padding_prevents_parent_child_collapsing() {
    let d = run(
        r#"<div id=p style="margin-top: 10px; padding-top: 1px"><div id=c style="margin-top: 25px; height: 5px"></div></div>"#,
        RESET,
    );
    assert_approx!(d.rect("p").y, 10.0);
    assert_approx!(d.rect("c").y, 36.0);
    assert_approx!(d.rect("p").height, 31.0);
}

#[test]
fn last_child_bottom_margin_collapses_through_parent() {
    let d = run(
        r#"<div id=p><div style="height: 5px; margin-bottom: 20px"></div></div><div id=n style="height: 1px"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("p").height, 5.0);
    assert_approx!(d.rect("n").y, 25.0);
}

#[test]
fn empty_block_margins_collapse_through() {
    let d = run(
        r#"<div style="height: 10px"></div><div id=e style="margin: 15px 0 20px 0"></div><div id=n style="height: 10px; margin-top: 5px"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("n").y, 30.0);
    assert_approx!(d.rect("e").height, 0.0);
}

#[test]
fn bfc_root_contains_child_margins_and_floats() {
    let d = run(
        r#"<div id=p style="overflow: hidden"><div style="margin-top: 20px; height: 10px; margin-bottom: 5px"></div></div>
           <div id=q style="overflow: hidden"><div style="float: left; height: 50px; width: 10px"></div></div>"#,
        RESET,
    );
    assert_approx!(d.rect("p").y, 0.0);
    assert_approx!(d.rect("p").height, 35.0);
    assert_approx!(d.rect("q").height, 50.0);
}

// ----- floats and clearance (CSS 2 §9.5) -----

#[test]
fn floats_are_placed_left_and_right() {
    let d = run(
        r#"<div style="width: 300px">
             <div id=l style="float: left; width: 100px; height: 50px"></div>
             <div id=r style="float: right; width: 80px; height: 20px"></div>
             <div id=l2 style="float: left; width: 150px; height: 10px"></div>
           </div>"#,
        RESET,
    );
    assert_eq!((d.rect("l").x, d.rect("l").y), (0.0, 0.0));
    assert_eq!((d.rect("r").x, d.rect("r").y), (220.0, 0.0));
    // 150px does not fit between 100 and 220: goes below the right float.
    assert_eq!((d.rect("l2").x, d.rect("l2").y), (100.0, 20.0));
}

#[test]
fn floats_shorten_line_boxes() {
    let d = run(
        r#"<div style="width: 300px"><div id=f style="float: left; width: 100px; height: 30px"></div>
           <p id=p style="margin: 0">aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk lll mmm nnn ooo ppp qqq rrr sss ttt uuu</p></div>"#,
        RESET,
    );
    let lines = d.lines();
    assert!(lines.len() >= 3, "{lines:?}");
    let texts = d.texts();
    // First line text starts after the float; a line below the float starts at 0.
    assert_approx!(texts[0].1.x, 100.0);
    let below = texts
        .iter()
        .find(|(_, r)| r.y >= 30.0)
        .expect("line below float");
    assert_approx!(below.1.x, 0.0);
}

#[test]
fn clearance_moves_below_floats() {
    let d = run(
        r#"<div id=f style="float: left; width: 50px; height: 80px"></div>
           <div id=c style="clear: left; height: 10px; margin-top: 10px"></div>
           <div id=g style="float: right; width: 50px; height: 30px"></div>
           <div id=n style="clear: right"></div>"#,
        RESET,
    );
    assert_approx!(d.rect("c").y, 80.0);
    assert_approx!(d.rect("g").y, 90.0);
    assert_approx!(d.rect("n").y, 120.0);
}

#[test]
fn shrink_to_fit_floats_and_inline_blocks() {
    let d = run(
        r#"<div id=f style="float: left; padding: 2px">short</div>
           <div style="clear: both; width: 100px"><span id=ib style="display: inline-block">a long sentence that must wrap</span></div>"#,
        RESET,
    );
    let f = d.rect("f");
    assert!(f.width > 20.0 && f.width < 80.0, "{f:?}");
    let ib = d.rect("ib");
    assert!(ib.width <= 100.0 + 0.01, "{ib:?}");
    assert!(ib.height > 30.0, "inline-block wraps: {ib:?}");
}

// ----- inline layout -----

#[test]
fn line_breaking_respects_width() {
    let text = "word ".repeat(40);
    let d = run(
        &format!(r#"<p id=p style="width: 120px; margin: 0">{text}</p>"#),
        RESET,
    );
    let lines = d.lines();
    assert!(lines.len() > 5);
    for (t, r) in d.texts() {
        assert!(r.right() <= 120.0 + 0.01, "{t:?} overflows: {r:?}");
        assert!(!t.starts_with(' ') && !t.ends_with(' '), "untrimmed {t:?}");
    }
}

#[test]
fn white_space_collapses_across_elements() {
    let d = run(r#"<p style="margin:0">  a   <b>  b </b>   c  </p>"#, RESET);
    let joined: String = d.texts().into_iter().map(|t| t.0).collect();
    assert_eq!(joined, "a b c");
}

#[test]
fn white_space_modes() {
    let d = run_at(
        "<pre id=pre style=\"margin:0\">a  b\nc\n\nd</pre>\
         <p id=nw style=\"white-space: nowrap; width: 30px; margin:0\">one two three four</p>\
         <p id=pw style=\"white-space: pre-wrap; width: 60px; margin:0\">aa  bb  cc  dd</p>\
         <p id=pl style=\"white-space: pre-line; margin:0\">x   y\nz</p>",
        RESET,
        400.0,
        400.0,
    );
    let texts: Vec<String> = d.texts().into_iter().map(|t| t.0).collect();
    assert_eq!(&texts[..3], &["a  b", "c", "d"], "{texts:?}");
    assert!(texts.iter().any(|t| t == "one two three four"), "{texts:?}");
    assert!(
        texts.iter().any(|t| t == "aa  bb"),
        "pre-wrap keeps inner spaces: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "x y") && texts.iter().any(|t| t == "z"),
        "{texts:?}"
    );
    // The blank line in <pre> still takes up a line.
    assert_eq!(d.rect("pre").height, 4.0 * d.lines()[0].height);
}

#[test]
fn br_forces_line_breaks() {
    let d = run(r#"<p style="margin:0">one<br>two<br><br>three</p>"#, RESET);
    assert_eq!(d.lines().len(), 4);
}

#[test]
fn overflow_wrap_breaks_long_words() {
    let long = "x".repeat(60);
    let d = run(
        &format!(
            r#"<p id=a style="width: 50px; margin:0">{long}</p><p id=b style="width: 50px; overflow-wrap: anywhere; margin:0">{long}</p>"#
        ),
        RESET,
    );
    let texts = d.texts();
    assert_eq!(texts[0].0.len(), 60, "normal: overflows on one line");
    assert!(texts.len() > 3, "anywhere: broken into several lines");
    for (_, r) in &texts[1..] {
        assert!(r.width <= 50.01, "{r:?}");
    }
}

#[test]
fn word_break_break_all_breaks_inside_words() {
    let long = "x".repeat(49);
    let d = run(
        &format!(
            r#"<p id=a style="width: 40px; margin:0">{long}</p><p id=b style="width: 40px; word-break: break-all; margin:0">{long}</p>"#
        ),
        RESET,
    );
    let texts = d.texts();
    assert_eq!(texts[0].0.len(), 49, "normal: overflows on one line");
    assert!(texts.len() > 3, "break-all: several lines");
    for (_, r) in &texts[1..] {
        assert!(r.width <= 40.01, "{r:?}");
    }
    // The break-all opportunities count for min-content.
    let d = run(
        &format!(
            r#"<p id=c style="width: min-content; word-break: break-all; margin:0">{long}</p>"#
        ),
        RESET,
    );
    assert!(d.rect("c").width < 20.0, "{:?}", d.rect("c"));
}

#[test]
fn line_break_anywhere_and_keep_all() {
    let d = run(
        "<p id=a style='width: min-content; line-break: anywhere; margin:0'>abc def</p>\
         <p id=b style='width: min-content; word-break: keep-all; margin:0'>\u{4e00}\u{4e8c}\u{4e09}</p>\
         <p id=c style='width: min-content; margin:0'>\u{4e00}\u{4e8c}\u{4e09}</p>",
        RESET,
    );
    let one = d.rect("c").width;
    assert!(d.rect("a").width < one * 1.5, "{:?}", d.rect("a"));
    assert!(
        d.rect("b").width > one * 2.5,
        "keep-all: no break between ideographs"
    );
}

#[test]
fn overflow_wrap_anywhere_counts_for_min_content() {
    let long = "x".repeat(30);
    let d = run(
        &format!(
            r#"<div style="width: 0"><p id=a style="width: min-content; overflow-wrap: anywhere; margin:0">{long}</p><p id=b style="width: min-content; overflow-wrap: break-word; margin:0">{long}</p><p id=c style="width: min-content; word-break: break-word; margin:0">{long}</p></div>"#
        ),
        RESET,
    );
    let full = d.rect("b").width;
    assert!(d.rect("a").width < full / 10.0, "{:?}", d.rect("a"));
    assert!(d.rect("c").width < full / 10.0, "{:?}", d.rect("c"));
}

#[test]
fn wrap_inside_avoid_prefers_breaks_outside_the_box() {
    let html = |avoid: &str| {
        format!(
            "<p id=w style='width: max-content; margin:0'>XX YYY</p><p id=t style='margin:0'>XX <span style='word-break: break-all;{avoid}'>YYYY</span></p>"
        )
    };
    let word = run(&html(""), RESET).rect("w").width;
    // "XX YYY" and "YYYY" fit, "XX YYYY" does not.
    let css = format!("{RESET} #t {{ width: {}px }}", word + 0.5);
    let ys = |d: Doc| {
        d.texts()
            .into_iter()
            .filter(|(t, _)| t.starts_with('Y'))
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
    };
    assert_eq!(ys(run(&html(""), &css)), ["YYY", "Y"]);
    assert_eq!(ys(run(&html(" wrap-inside: avoid"), &css)), ["YYYY"]);
}

#[test]
fn soft_hyphens_break_and_show_a_hyphen() {
    let word = "abc\u{ad}def\u{ad}ghi";
    let d = run(
        &format!(
            r#"<p id=one style="width: max-content; margin:0">abcdefghi</p><p id=a style="width: 0; margin:0">{word}</p><p id=b style="width: 0; hyphens: none; margin:0">{word}</p><p id=c style="width: max-content; margin:0">{word}</p>"#
        ),
        RESET,
    );
    let full = d.rect("one").width;
    let line = d.rect("one").height;
    // Unbroken, the soft hyphens are invisible.
    assert_approx!(d.rect("c").width, full);
    assert_approx!(d.rect("a").height, 3.0 * line);
    assert_approx!(d.rect("b").height, line);
    // Broken lines end with a visible hyphen.
    let texts = d.texts();
    let broken: Vec<_> = texts
        .iter()
        .filter(|(t, _)| t.ends_with('\u{ad}'))
        .collect();
    assert_eq!(broken.len(), 2, "{texts:?}");
    assert!(broken[0].1.width > full / 3.0 + 0.5, "{:?}", broken[0]);
}

#[test]
fn text_transform_and_generated_content() {
    let d = run(
        r#"<p id=p style="text-transform: uppercase">hello <span id=s class=q>x</span></p>"#,
        ".q::before { content: '[' } .q::after { content: attr-ignored ']' } .q::after { content: ']' }",
    );
    let joined: String = d.texts().into_iter().map(|t| t.0).collect();
    assert_eq!(joined, "HELLO [X]");
}

#[test]
fn text_align_and_indent() {
    let d = run(
        r#"<p id=c style="text-align: center; width: 200px; margin: 0">ab</p>
           <p id=r style="text-align: right; width: 200px; margin: 0">ab</p>
           <p id=i style="text-indent: 30px; width: 200px; margin: 0">ab</p>
           <p id=j style="text-align: justify; width: 200px; margin: 0">aa bb cc dd ee ff gg hh ii jj kk ll mm nn oo pp qq rr</p>"#,
        RESET,
    );
    let t = d.texts();
    let w = t[0].1.width;
    assert_approx!(t[0].1.x, (200.0 - w) / 2.0);
    assert_approx!(t[1].1.x, 200.0 - w);
    assert_approx!(t[2].1.x, 30.0);
    // Justified: first line spans the full width, last line does not.
    let j: Vec<_> = t[3..].to_vec();
    assert!(j.len() >= 2);
    assert_approx!(j[0].1.right(), 200.0);
    assert!(j.last().expect("last").1.right() < 199.0);
}

#[test]
fn inline_box_edges_split_across_lines() {
    let d = run(
        r#"<p style="width: 100px; margin: 0">a <span id=s style="padding: 0 7px; border: 1px solid">bbb ccc ddd eee fff</span></p>"#,
        RESET,
    );
    let boxes = d.boxes("s");
    assert!(boxes.len() >= 2, "{boxes:?}");
    // The first fragment holds the left edge, the last the right one.
    let first = d.tree.root.children.len();
    assert!(first > 0);
    let texts = d.texts();
    let b_text = texts.iter().find(|t| t.0.starts_with("bbb")).expect("bbb");
    assert_approx!(b_text.1.x, boxes[0].x + 8.0);
    let second_line_text = texts
        .iter()
        .find(|t| t.1.y > b_text.1.y + 1.0)
        .expect("second line");
    assert_approx!(second_line_text.1.x, 0.0);
}

#[test]
fn line_height_and_strut() {
    let d = run(
        r#"<p id=p style="line-height: 30px; margin:0">x</p><p id=q style="line-height: 2; font-size: 10px; margin:0">x<span style="font-size: 30px; line-height: 1">Y</span></p>"#,
        RESET,
    );
    assert_approx!(d.rect("p").height, 30.0);
    // Strut 20px tall (2 × 10px); the 30px span with line-height 1 extends it.
    assert!(
        d.rect("q").height > 20.0 && d.rect("q").height < 40.0,
        "{:?}",
        d.rect("q")
    );
}

#[test]
fn empty_inline_content_gives_zero_height_lines() {
    let d = run(r#"<div id=a>   </div><div id=b><span></span></div>"#, RESET);
    assert_approx!(d.rect("a").height, 0.0);
    assert_approx!(d.rect("b").height, 0.0);
}

// ----- vertical-align (CSS 2 §10.8.1) -----

fn baseline_of(d: &Doc, needle: &str) -> f32 {
    let (_, r) = d.texts().into_iter().find(|t| t.0 == needle).expect("text");
    // Text fragment rect.y + its ascent is the baseline; compare tops instead,
    // since all texts here share a font size.
    r.y
}

#[test]
fn vertical_align_shifts() {
    let d = run(
        r#"<p style="margin:0; line-height: 40px">base<span style="vertical-align: super">sup</span><span style="vertical-align: sub">sub</span><span style="vertical-align: 5px">len</span></p>"#,
        RESET,
    );
    let base = baseline_of(&d, "base");
    assert!(baseline_of(&d, "sup") < base - 3.0);
    assert!(baseline_of(&d, "sub") > base + 2.0);
    assert_approx!(baseline_of(&d, "len"), base - 5.0);
}

#[test]
fn vertical_align_top_bottom_and_middle_with_atomics() {
    let d = run(
        r#"<p id=p style="margin:0; line-height: 20px">x<span id=t style="display:inline-block; height: 50px; width: 10px; vertical-align: top"></span><span id=b style="display:inline-block; height: 10px; width: 10px; vertical-align: bottom"></span><span id=m style="display:inline-block; height: 10px; width: 10px; vertical-align: middle"></span></p>"#,
        RESET,
    );
    let p = d.rect("p");
    assert_approx!(p.height, 50.0);
    assert_approx!(d.rect("t").y, p.y);
    assert_approx!(d.rect("b").bottom(), p.bottom());
    let m = d.rect("m");
    assert!(m.y > p.y && m.bottom() < p.bottom(), "{m:?}");
}

#[test]
fn inline_block_baseline_is_last_line() {
    let d = run(
        r#"<p style="margin:0">x<span id=ib style="display: inline-block">a<br>b</span></p>"#,
        RESET,
    );
    let texts = d.texts();
    let x = texts.iter().find(|t| t.0 == "x").expect("x").1;
    let b = texts.iter().find(|t| t.0 == "b").expect("b").1;
    assert_approx!(x.y, b.y);
}

// ----- positioning (CSS 2 §9.3, §10.3.7, §10.6.4) -----

#[test]
fn relative_offset_does_not_affect_flow() {
    let d = run(
        r#"<div id=a style="position: relative; left: 10px; top: 5px; height: 20px"></div><div id=b style="height: 5px"></div>"#,
        RESET,
    );
    assert_eq!((d.rect("a").x, d.rect("a").y), (10.0, 5.0));
    assert_approx!(d.rect("b").y, 20.0);
}

#[test]
fn absolute_positioning_against_positioned_ancestor() {
    let d = run(
        r#"<div style="height: 30px"></div>
           <div id=cb style="position: relative; margin-left: 50px; width: 300px; height: 200px; border: 5px solid">
             <div id=a style="position: absolute; left: 10px; top: 20px; width: 40px; height: 40px"></div>
             <div id=b style="position: absolute; right: 0; bottom: 0; width: 40px; height: 40px"></div>
             <div id=c style="position: absolute; left: 0; right: 0; width: 100px; margin: 0 auto; height: 10px"></div>
             <div id=d style="position: absolute; top: 10px; bottom: 10px; left: 0; width: 5px"></div>
           </div>"#,
        RESET,
    );
    // Padding box of #cb starts at (55, 35).
    assert_eq!((d.rect("a").x, d.rect("a").y), (65.0, 55.0));
    assert_eq!((d.rect("b").right(), d.rect("b").bottom()), (355.0, 235.0));
    assert_approx!(d.rect("c").x, 55.0 + 100.0);
    assert_approx!(d.rect("d").height, 180.0);
}

#[test]
fn absolute_static_position_and_shrink_to_fit() {
    let d = run(
        r#"<div style="height: 40px"></div><div id=a style="position: absolute; padding: 1px">abc</div><div id=n style="height: 5px"></div>"#,
        RESET,
    );
    let a = d.rect("a");
    assert_approx!(a.y, 40.0);
    assert!(a.width < 60.0, "shrink-to-fit: {a:?}");
    // Out of flow: the next block is not pushed down.
    assert_approx!(d.rect("n").y, 40.0);
}

#[test]
fn fixed_positioning_uses_viewport() {
    let d = run(
        r#"<div style="position: relative; margin: 100px"><div id=f style="position: fixed; right: 10px; bottom: 10px; width: 20px; height: 20px"></div></div>"#,
        RESET,
    );
    assert_eq!((d.rect("f").x, d.rect("f").y), (770.0, 570.0));
}

#[test]
fn inline_abspos_static_position_follows_text() {
    let d = run(
        r#"<p style="margin:0">abc<span id=a style="position: absolute">X</span>def</p>"#,
        RESET,
    );
    let abc = d.texts().into_iter().find(|t| t.0 == "abc").expect("abc").1;
    assert_approx!(d.rect("a").x, abc.right());
}

// ----- overflow, queries, misc -----

#[test]
fn document_size_and_overflow_clip() {
    let d = run(
        r#"<div style="height: 1500px"></div><div style="overflow: hidden; height: 10px"><div style="height: 5000px; width: 3000px"></div></div>"#,
        RESET,
    );
    assert_approx!(d.tree.document_size.height, 1510.0);
    assert_approx!(d.tree.document_size.width, 800.0);
}

#[test]
fn hit_testing_finds_deepest_node() {
    let d = run(
        r#"<div id=a style="height: 100px"><span id=s>hello</span></div><div id=b style="height: 50px"></div>"#,
        RESET,
    );
    let hit = d.tree.hit_test(Point::new(5.0, 5.0)).expect("hit");
    // The text node inside the span.
    assert_eq!(d.dom.parent(hit.node), Some(d.node("s")));
    assert_eq!(
        d.tree.hit_test(Point::new(5.0, 80.0)).map(|h| h.node),
        Some(d.node("a"))
    );
    assert_eq!(
        d.tree.hit_test(Point::new(5.0, 120.0)).map(|h| h.node),
        Some(d.node("b"))
    );
}

#[test]
fn hit_testing_follows_painting_order() {
    // A `z-index: 1` box early in the tree is painted above a later
    // `position: absolute; z-index: auto` box covering it (the shape of
    // YouTube's player skeleton over the app shell): the click goes to what
    // is painted on top, not to the later sibling.
    let d = run(
        r#"<div id=player style="position: relative; z-index: 1; height: 100px">
             <div id=button style="position: absolute; left: 10px; top: 10px; width: 50px; height: 50px"></div>
           </div>
           <div id=app style="position: absolute; left: 0; top: 0; width: 800px; height: 300px">
             <div id=shell style="height: 300px"></div>
           </div>
           <div id=low style="position: absolute; z-index: -1; left: 0; top: 400px; width: 100px; height: 100px"></div>
           <div id=flow style="margin-top: 280px; height: 200px"></div>
           <div id=top style="position: absolute; z-index: 5; left: 300px; top: 0; width: 50px; height: 50px"></div>
           <div id=mid style="position: absolute; z-index: 2; left: 300px; top: 0; width: 50px; height: 50px"></div>"#,
        RESET,
    );
    let at = |x: f32, y: f32| d.tree.hit_test(Point::new(x, y)).map(|h| h.node);
    assert_eq!(at(20.0, 20.0), Some(d.node("button")));
    assert_eq!(at(100.0, 50.0), Some(d.node("player")));
    // Outside the player, the app shell (z-index: auto, later) is on top.
    assert_eq!(at(100.0, 200.0), Some(d.node("shell")));
    // Higher z-index wins regardless of tree order.
    assert_eq!(at(310.0, 10.0), Some(d.node("top")));
    // Negative z-index is painted below in-flow blocks.
    assert_eq!(at(50.0, 450.0), Some(d.node("flow")));
    assert_eq!(at(50.0, 395.0), Some(d.node("flow")));
}

#[test]
fn hit_testing_keeps_fixed_boxes_in_their_stacking_context() {
    // The shape of reCAPTCHA's challenge bubble: a `z-index` container holds
    // a full-viewport `position: fixed` click catcher and, later in tree
    // order with the same `z-index`, the wrapper of the challenge iframe.
    // The catcher belongs to the container's stacking context, so the
    // wrapper (later, same z-index) is on top of it.
    let d = run(
        r#"<div id=page style="height: 600px"></div>
           <div id=bubble style="position: absolute; left: 100px; top: 100px; width: 400px; z-index: 2000000000; opacity: 1">
             <div id=catcher style="width: 100%; height: 100%; position: fixed; top: 0; left: 0; z-index: 2000000000; opacity: 0.05"></div>
             <div id=wrap style="position: relative; z-index: 2000000000">
               <div id=frame style="width: 400px; height: 300px"></div>
             </div>
           </div>"#,
        RESET,
    );
    let at = |x: f32, y: f32| d.tree.hit_test(Point::new(x, y)).map(|h| h.node);
    assert_eq!(at(200.0, 200.0), Some(d.node("frame")));
    assert_eq!(at(50.0, 50.0), Some(d.node("catcher")));
}

#[test]
fn hit_testing_finds_fixed_boxes_inside_a_fixed_stacking_context() {
    // The shape of Tealium's consent prompt (ti.com): a full-viewport
    // `position: fixed; z-index` modal whose backdrop and centred prompt are
    // `position: fixed` children with their own `z-index`. The prompt's
    // button is hit, not the (empty) modal box under it: absolutely
    // positioned children of flex and grid containers belong to the
    // container's stacking context like those of block containers.
    for display in ["flex", "grid", "block"] {
        let d = run(
            &format!(
                r#"<div id=modal style="position: fixed; z-index: 20100; top: 0; width: 100%; height: 100%; display: {display}">
                     <div id=item style="height: 10px"></div>
                     <div id=backdrop style="position: fixed; z-index: 20095; left: 0; right: 0; top: 0; bottom: 0; display: flex"></div>
                     <div id=middle style="position: fixed; z-index: 20099; left: 0; right: 0; top: 0; bottom: 0; display: flex; align-items: center">
                       <div id=prompt style="position: relative; z-index: 20100; margin: auto; width: 400px; padding: 20px">
                         <div id=button style="height: 40px"></div>
                       </div>
                     </div>
                   </div>"#
            ),
            RESET,
        );
        let at = |x: f32, y: f32| d.tree.hit_test(Point::new(x, y)).map(|h| h.node);
        let b = d.rect("button");
        assert_eq!(
            at(b.x + 10.0, b.y + 10.0),
            Some(d.node("button")),
            "display: {display}\n{}",
            d.tree.dump(&d.dom)
        );
        assert_eq!(
            at(10.0, 100.0),
            Some(d.node("middle")),
            "display: {display}"
        );
        // The in-flow item is below the positioned children.
        assert_eq!(at(10.0, 5.0), Some(d.node("middle")), "display: {display}");
    }
}

#[test]
fn hit_testing_orders_absolute_boxes_by_tree_position() {
    // `#a`'s fragment is a child of its containing block (after `#b`'s),
    // but `#b` comes later in tree order and is painted above it.
    let d = run(
        r#"<div style="position: relative; height: 200px">
             <div><div id=a style="position: absolute; left: 0; top: 0; width: 100px; height: 100px"></div></div>
             <div id=b style="position: relative; height: 50px"></div>
           </div>"#,
        RESET,
    );
    let at = |x: f32, y: f32| d.tree.hit_test(Point::new(x, y)).map(|h| h.node);
    assert_eq!(at(10.0, 10.0), Some(d.node("b")));
    assert_eq!(at(10.0, 80.0), Some(d.node("a")));
}

#[test]
fn hit_testing_does_not_clip_fixed_boxes_by_their_parent() {
    // A fixed box inside a clipping stacking context that is not its
    // containing block is not clipped by it.
    let d = run(
        r#"<div id=clip style="overflow: hidden; height: 50px; opacity: 0.5">
             <div id=f style="position: fixed; left: 0; top: 0; width: 200px; height: 200px"></div>
           </div>"#,
        RESET,
    );
    let at = |x: f32, y: f32| d.tree.hit_test(Point::new(x, y)).map(|h| h.node);
    assert_eq!(at(10.0, 10.0), Some(d.node("f")));
    assert_eq!(at(10.0, 100.0), Some(d.node("f")));
}

#[test]
fn display_none_contents_and_lists() {
    let d = run(
        r#"<div id=n style="display:none">x</div><div style="display: contents"><p id=p>in contents</p></div>
           <ol start=3><li id=l1>a</li><li>b</li><li value=10>c</li><li>d</li></ol>
           <ul><li id=u style="list-style-position: inside">inside</li></ul>"#,
        "",
    );
    assert!(d.tree.bounding_box(d.node("n")).is_none());
    assert!(d.tree.bounding_box(d.node("p")).is_some());
    let markers: Vec<String> = d
        .texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.ends_with(". ") || t.starts_with('\u{2022}'))
        .collect();
    assert_eq!(markers, ["3. ", "4. ", "10. ", "11. ", "\u{2022} "]);
    // Outside markers hang left of the content box; inside ones are inline.
    let texts = d.texts();
    let m3 = texts.iter().find(|t| t.0 == "3. ").expect("marker").1;
    assert!(m3.right() <= d.rect("l1").x + 0.01);
    let mi = texts
        .iter()
        .find(|t| t.0 == "\u{2022} ")
        .expect("inside marker")
        .1;
    assert_approx!(mi.x, d.rect("u").x);
}

#[test]
fn table_cells_share_a_row() {
    let d = run(
        r#"<table><tr><td id=a>1</td><td id=b>2</td></tr></table>"#,
        RESET,
    );
    assert_eq!(d.rect("b").y, d.rect("a").y);
    assert!(d.rect("b").x >= d.rect("a").right());
}

#[test]
fn replaced_elements_use_attributes_or_placeholder() {
    let d = run(
        r#"<img id=a width=40 height=30><img id=b><img id=c style="width: 80px" width=40 height=20>"#,
        RESET,
    );
    assert_eq!((d.rect("a").width, d.rect("a").height), (40.0, 30.0));
    assert_eq!(d.rect("b").width, rustomium_layout::IMAGE_PLACEHOLDER);
    // Aspect ratio from the attributes.
    assert_eq!((d.rect("c").width, d.rect("c").height), (80.0, 40.0));
}

#[test]
fn rtl_paragraph_aligns_right() {
    let d = run(
        "<p dir=rtl style=\"direction: rtl; width: 300px; margin: 0\">\u{05E9}\u{05DC}\u{05D5}\u{05DD} abc</p>",
        RESET,
    );
    let texts = d.texts();
    let right = texts.iter().map(|t| t.1.right()).fold(0.0f32, f32::max);
    assert_approx!(right, 300.0);
    // The Hebrew word is visually right of the Latin one.
    let heb = texts
        .iter()
        .find(|t| t.0.starts_with('\u{05E9}'))
        .expect("hebrew")
        .1;
    let lat = texts.iter().find(|t| t.0.contains("abc")).expect("latin").1;
    assert!(heb.x > lat.x, "{texts:?}");
}

// ----- robustness -----

#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    let depth = 5000;
    let html = format!("{}deep{}", "<div>".repeat(depth), "</div>".repeat(depth));
    let spans = format!(
        "<p>{}x{}</p>",
        "<span>".repeat(depth),
        "</span>".repeat(depth)
    );
    // Run on a thread with a small (1 MiB) stack to prove recursion is bounded.
    let handle = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let d = run(&html, "");
            assert!(d.texts().iter().any(|t| t.0 == "deep"));
            let s = run(&spans, "");
            assert!(s.texts().iter().any(|t| t.0 == "x"));
            let list = d.tree.dump(&d.dom);
            assert!(!list.is_empty());
        })
        .expect("spawn");
    handle.join().expect("deep nesting must not crash");
}

#[test]
fn large_documents_lay_out_quickly() {
    let para = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(400);
    let mut html = format!("<p>{para}</p>");
    for i in 0..3000 {
        html.push_str(&format!(
            "<div class=row>row {i} <b>bold</b> <i>it</i></div>"
        ));
    }
    let start = std::time::Instant::now();
    let d = run(&html, ".row { padding: 2px; border-bottom: 1px solid }");
    let elapsed = start.elapsed();
    assert!(d.lines().len() > 3000);
    // Generous bound for debug builds on slow CI machines; catches quadratic behaviour.
    assert!(elapsed.as_secs_f32() < 20.0, "layout took {elapsed:?}");
    eprintln!("large document: {} lines in {elapsed:?}", d.lines().len());
}

#[test]
fn malformed_values_do_not_panic() {
    let d = run(
        r#"<div style="width: -50px; height: -10px; margin: -1000px; padding: -5px; font-size: 0; line-height: -3"><span style="font-size: 100000px">x</span></div>
           <div style="width: 1e30px">y</div><div style="position: absolute; left: 50%; right: 80%"></div>"#,
        "",
    );
    let _ = d.tree.dump(&d.dom);
    let _ = run_at("<p>zero viewport</p>", "", 0.0, 0.0);
    let _ = run_at("", "", 100.0, 100.0);
}

#[test]
fn clearfix_after_floats_grows_the_container() {
    // The `.row:after { content: ""; display: table; clear: both }`
    // clearfix (OneTrust's cookie banner on www.amd.com): the cleared box
    // moves below the floats inside its container, which then contains
    // them; the container itself is not moved down.
    for inner in [
        "",
        "display: table",
        "height: 0",
        "display: flow-root; margin-top: 5px",
    ] {
        let d = run(
            &format!(
                r#"<div id=a style="padding-bottom: 10px"><div style="float: left; width: 100px; height: 50px"></div><div id=c style="clear: both; {inner}"></div></div><div id=x style="height: 20px"></div>"#
            ),
            RESET,
        );
        let (a, c, x) = (d.rect("a"), d.boxes("c")[0], d.rect("x"));
        assert_approx!(a.y, 0.0);
        assert_approx!(c.y, 50.0);
        assert_approx!(a.height, 60.0);
        assert_approx!(x.y, 60.0);
    }
}

// ----- text-overflow and line clamping (CSS Overflow 4 §5.1, §4) -----

#[test]
fn text_overflow_ellipsis_truncates_the_end_of_a_nowrap_line() {
    let d = run(
        r#"<div id=a style="width: 100px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis">Lorem ipsum dolor sit amet consectetur</div>
           <div id=b style="width: 100px; white-space: nowrap; text-overflow: ellipsis">Lorem ipsum dolor sit amet consectetur</div>
           <div id=c style="width: 400px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis">Lorem</div>"#,
        RESET,
    );
    let texts = d.texts();
    let a: Vec<_> = texts.iter().filter(|(_, r)| r.y < 20.0).collect();
    assert_eq!(a.len(), 2, "{texts:?}");
    let (text, r) = a[0];
    assert!("Lorem ipsum dolor sit amet consectetur".starts_with(text.as_str()));
    assert!(text.len() < 20, "{text}");
    let (mark, m) = a[1];
    assert_eq!(mark, "\u{2026}");
    // The ellipsis follows the kept text and fits in the line.
    assert_approx!(m.x, r.right());
    assert!(m.right() <= 100.0 + 0.01, "{m:?}");
    // The line keeps its height; the box its size.
    assert_approx!(d.rect("a").width, 100.0);
    // Without overflow clipping, nothing is truncated.
    assert!(
        texts
            .iter()
            .any(|(t, _)| t == "Lorem ipsum dolor sit amet consectetur")
    );
    // Content that fits is not truncated.
    assert!(texts.iter().any(|(t, _)| t == "Lorem"));
    assert_eq!(texts.iter().filter(|(t, _)| t == "\u{2026}").count(), 1);
}

#[test]
fn text_overflow_removes_atomic_inlines_and_honours_rtl() {
    let d = run(
        r#"<div style="width: 100px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis">ab<span id=i style="display: inline-block; width: 200px; height: 10px"></span></div>
           <div style="width: 100px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; direction: rtl">Lorem ipsum dolor sit amet consectetur</div>
           <div style='width: 100px; overflow: hidden; white-space: nowrap; text-overflow: "--"'>Lorem ipsum dolor sit amet</div>"#,
        RESET,
    );
    // The inline-block overlapping the ellipsis is hidden.
    assert!(d.tree.bounding_box(d.node("i")).is_none());
    let texts = d.texts();
    let marks: Vec<_> = texts.iter().filter(|(t, _)| t == "\u{2026}").collect();
    assert_eq!(marks.len(), 2, "{texts:?}");
    // Right-to-left: the ellipsis at the left edge, the text after it.
    let (_, m) = marks[1];
    assert!(m.x >= -0.01, "{m:?}");
    let rtl = texts
        .iter()
        .find(|(t, r)| r.y > m.y - 1.0 && r.y < m.y + 1.0 && t != "\u{2026}")
        .expect("kept rtl text");
    assert_approx!(rtl.1.x, m.right());
    assert!(rtl.1.right() <= 100.0 + 0.01);
    assert!(texts.iter().any(|(t, _)| t == "--"));
}

#[test]
fn line_clamp_keeps_n_lines_and_ends_with_an_ellipsis() {
    let d = run(
        r#"<div id=a style="width: 200px; line-clamp: 2; line-height: 20px">one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen</div>
           <div id=b style="width: 200px; line-clamp: 3; line-height: 20px">short</div>
           <div id=c style="line-clamp: 1; line-height: 20px"><div>first</div><div id=hidden>second</div></div>"#,
        RESET,
    );
    // The height ends after the second line.
    assert_approx!(d.rect("a").height, 40.0);
    assert_approx!(d.rect("b").height, 20.0);
    assert_approx!(d.rect("c").height, 20.0);
    let texts = d.texts();
    let marks: Vec<_> = texts.iter().filter(|(t, _)| t == "\u{2026}").collect();
    // Clamped boxes with content after the clamp point end with one.
    assert_eq!(marks.len(), 2, "{texts:?}");
    assert!(marks[0].1.right() <= 200.0 + 0.01);
    assert!(texts.iter().all(|(t, _)| !t.contains("fifteen")));
    assert!(d.tree.bounding_box(d.node("hidden")).is_none());
}

fn marker_texts(d: &Doc) -> Vec<String> {
    d.texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.ends_with(". "))
        .collect()
}

#[test]
fn reversed_lists_count_down() {
    let d = run(
        r#"<ol reversed start=3><li>a</li><li>b</li><li>c</li></ol>
           <ol reversed><li style="counter-increment: list-item -2">a</li><li>b</li><li>c</li></ol>
           <ol reversed><li>a</li><li value=6>b</li><li>c</li></ol>"#,
        "",
    );
    assert_eq!(
        marker_texts(&d),
        [
            "3. ", "2. ", "1. ", "3. ", "2. ", "1. ", "7. ", "6. ", "5. "
        ]
    );
}

#[test]
fn counters_nest_and_format() {
    let d = run(
        // The inner reset stays in scope for its following siblings.
        r#"<div id=a class=s><p class=h>x</p><p class=h>y</p>
             <div class=s><p class=h>z</p></div><p class=h>w</p></div>"#,
        ".s { counter-reset: c } .h { counter-increment: c }
         .h::before { content: counters(c, '.') ' ' counter(c, upper-roman) ':' }",
    );
    let befores: Vec<String> = d
        .texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.ends_with(':'))
        .collect();
    assert_eq!(befores, ["1 I:", "2 II:", "2.1 I:", "2.2 II:"]);
}

#[test]
fn counter_set_and_sibling_scope() {
    let d = run(
        r#"<p class=r>a</p><p class=i>b</p><p class=r>c</p><p class=i style="counter-set: n 10">d</p>
           <p class=i>e</p>"#,
        ".r { counter-reset: n 5 } .i { counter-increment: n 2 }
         .i::after { content: '=' counter(n) }",
    );
    let afters: Vec<String> = d
        .texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.starts_with('='))
        .collect();
    assert_eq!(afters, ["=7", "=10", "=12"]);
}

#[test]
fn containers_scope_counter_changes() {
    // Style containment (container-type): increments inside the container
    // make a new counter there; the outer one is still read inside and
    // unchanged after it.
    let d = run(
        r#"<div class=r><p class=a>a</p><section class=c>
           <p class=a>b</p><p class=i>c</p><p class=a>d</p></section><p class=a>e</p></div>"#,
        ".r { counter-reset: n 5 } .i { counter-increment: n 1000 } .c { container-type: inline-size }
         .a::after { content: '=' counter(n) }",
    );
    let afters: Vec<String> = d
        .texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.starts_with('='))
        .collect();
    assert_eq!(afters, ["=5", "=5", "=1000", "=5"]);
}

#[test]
fn style_containment_scopes_counter_changes() {
    // `contain: style` (also in `strict` and `content`) and the style
    // containment of `content-visibility: auto | hidden`.
    for c in [
        "contain: style",
        "contain: content",
        "contain: strict",
        "content-visibility: hidden",
        "content-visibility: auto",
    ] {
        let d = run(
            r#"<div class=r><p class=a>a</p><section class=c>
               <p class=i>c</p><p class=a>d</p></section><p class=a>e</p></div>"#,
            &format!(
                ".r {{ counter-reset: n 5 }} .i {{ counter-increment: n 1000 }} .c {{ {c} }}
                 .a::after {{ content: '=' counter(n) }}"
            ),
        );
        let afters: Vec<String> = d
            .texts()
            .into_iter()
            .map(|t| t.0)
            .filter(|t| t.starts_with('='))
            .collect();
        assert_eq!(afters, ["=5", "=1000", "=5"], "{c}");
    }
    // An element without a box has no style containment.
    let d = run(
        r#"<div class=r><section class=c><p class=i>c</p></section><p class=a>e</p></div>"#,
        ".r { counter-reset: n 5 } .i { counter-increment: n 1000 }
         .c { contain: style; display: contents } .a::after { content: '=' counter(n) }",
    );
    assert!(d.texts().iter().any(|t| t.0 == "=1005"));
}

#[test]
fn display_contents_does_not_scope_counters() {
    let d = run(
        r#"<div style="display: contents"><p class=c>a</p></div>
           <div style="display: contents"><p class=c>b</p></div>"#,
        ".c { counter-increment: s } .c::before { content: 'C=' counter(s) }",
    );
    let befores: Vec<String> = d
        .texts()
        .into_iter()
        .map(|t| t.0)
        .filter(|t| t.starts_with("C="))
        .collect();
    assert_eq!(befores, ["C=1", "C=2"]);
}
