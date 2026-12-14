//! Pagination tests (paged media, CSS Fragmentation 3), using the real
//! cascade and the bundled font.

use rustomium_dom::Dom;
use rustomium_layout::{Fragment, FragmentTree, Size, layout, paginate};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

fn layout_html(html: &str, width: f32, height: f32) -> FragmentTree {
    let html = format!("<!DOCTYPE html>{html}");
    let (dom, doc) = Dom::parse_html(&html, Default::default());
    let device = Device {
        viewport_width: width,
        viewport_height: height,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    layout(&dom, doc, &styles, &mut fonts, Size::new(width, height))
}

fn pages(html: &str, width: f32, page: f32) -> Vec<FragmentTree> {
    let tree = layout_html(html, width, page);
    paginate(&tree, page, 100)
}

/// The text of the lines on a page, in order.
fn walk_texts(f: &Fragment, out: &mut Vec<String>) {
    match f {
        Fragment::Text(t) => out.push(t.text.to_string()),
        Fragment::Box(b) => b.children.iter().for_each(|c| walk_texts(c, out)),
        Fragment::Line(l) => l.children.iter().for_each(|c| walk_texts(c, out)),
    }
}

fn texts(tree: &FragmentTree) -> Vec<String> {
    let mut out = Vec::new();
    for c in tree.root.children.iter() {
        walk_texts(c, &mut out);
    }
    out
}

fn texts_of(f: &Fragment) -> Vec<String> {
    let mut out = Vec::new();
    walk_texts(f, &mut out);
    out
}

const BASE: &str =
    "<style>body{margin:0;font:10px/10px sans-serif} p{margin:0;height:30px}</style>";

#[test]
fn blocks_fill_pages() {
    let html = format!("{BASE}{}", "<p>x</p>".repeat(10));
    // 300px of content in pages of 100px: 3 blocks per page (the break
    // goes between the blocks).
    let p = pages(&html, 200.0, 100.0);
    assert_eq!(p.len(), 4, "{}", p.len());
    assert_eq!(texts(&p[0]).len(), 3);
    assert_eq!(texts(&p[3]).len(), 1);
    let one = pages(&format!("{BASE}<p>x</p>"), 200.0, 100.0);
    assert_eq!(one.len(), 1);
    assert_eq!(pages("", 200.0, 100.0).len(), 1);
}

#[test]
fn forced_page_breaks() {
    let html = format!(
        "{BASE}<p>a</p><p style=break-before:page>b</p><p style=break-after:page>c</p><p>d</p>\
         <p style=break-before:column>e</p>"
    );
    let p = pages(&html, 200.0, 1000.0);
    assert_eq!(p.len(), 3);
    assert_eq!(texts(&p[0]), ["a"]);
    assert_eq!(texts(&p[1]), ["b", "c"]);
    // (`column` does not break pages.)
    assert_eq!(texts(&p[2]), ["d", "e"]);
    // `page-break-before: always` is the legacy alias.
    let legacy = pages(
        &format!("{BASE}<p>a</p><p style=page-break-before:always>b</p>"),
        200.0,
        1000.0,
    );
    assert_eq!(legacy.len(), 2);
}

#[test]
fn avoid_inside_moves_the_box() {
    let html =
        format!("{BASE}<p>a</p><p>b</p><div style=break-inside:avoid><p>c</p><p>d</p></div>");
    // 100px pages: a, b at 0..60, the div 60..120 would be cut at 100.
    let p = pages(&html, 200.0, 100.0);
    assert_eq!(p.len(), 2);
    assert_eq!(texts(&p[0]), ["a", "b"]);
    assert_eq!(texts(&p[1]), ["c", "d"]);
}

#[test]
fn lines_break_with_orphans_and_widows() {
    let html = "<style>body{margin:0;font:10px/10px sans-serif;width:20px}</style>\
                <div style=\"orphans:2;widows:2\">a<br>b<br>c<br>d<br>e<br>f<br>g</div>";
    // 7 lines in pages of 55px: 5 lines fit, but 2 must stay for the
    // next page: 5 and 2.
    let p = pages(html, 20.0, 55.0);
    assert_eq!(p.len(), 2);
    assert_eq!(texts(&p[0]).len(), 5, "{:?}", texts(&p[0]));
    assert_eq!(texts(&p[1]).len(), 2);
    let p = pages(&html.replace("widows:2", "widows:3"), 20.0, 55.0);
    assert_eq!(texts(&p[0]).len(), 4, "{:?}", texts(&p[0]));
}

#[test]
fn tables_break_between_rows_and_repeat_headers() {
    let rows = "<tr><td>r</td></tr>".repeat(8);
    let html = format!(
        "<style>body{{margin:0;font:10px/10px sans-serif}} table{{border-spacing:0}} \
         td,th{{padding:0;height:20px}}</style>\
         <table><thead><tr><th>h</th></tr></thead><tbody>{rows}</tbody></table>"
    );
    // Header 20px + 8 rows of 20px = 180px in pages of 100px: the first
    // page holds the header and 4 rows, the next ones the header again
    // and 4 rows.
    let p = pages(&html, 200.0, 100.0);
    assert_eq!(p.len(), 2, "{}", p.len());
    let t0 = texts(&p[0]);
    let t1 = texts(&p[1]);
    assert_eq!(t0, ["h", "r", "r", "r", "r"]);
    assert_eq!(t1, ["h", "r", "r", "r", "r"]);
    // Nothing reaches below the page.
    fn bottom(f: &Fragment, oy: f32) -> f32 {
        let r = f.rect();
        let mut b = oy + r.y + r.height;
        if let Fragment::Box(bx) = f {
            for c in bx.children.iter() {
                b = b.max(bottom(c, oy + r.y));
            }
        }
        b
    }
    for page in &p {
        let b = page
            .root
            .children
            .iter()
            .map(|c| bottom(c, 0.0))
            .fold(0.0, f32::max);
        assert!(b <= 100.5, "page content ends at {b}");
    }
}

#[test]
fn split_tables_end_at_the_break() {
    let rows = "<tr><td>r</td></tr>".repeat(4);
    let html = format!(
        "<style>body{{margin:0;font:10px/10px sans-serif}} table{{border-spacing:0}} \
         td,th{{padding:0;height:30px}}</style>\
         <table><thead><tr><th>h</th></tr></thead><tbody>{rows}</tbody></table>"
    );
    // The header and two rows (90px) fit a page of 100px: the table's
    // first fragment ends there, not at the bottom of the page.
    let p = pages(&html, 200.0, 100.0);
    assert_eq!(p.len(), 2);
    fn table_height(f: &Fragment) -> Option<f32> {
        let Fragment::Box(b) = f else { return None };
        if texts_of(f).first().map(String::as_str) == Some("h") && b.children.len() >= 2 {
            return Some(b.rect.height);
        }
        b.children.iter().find_map(table_height)
    }
    let h = p[0]
        .root
        .children
        .iter()
        .find_map(table_height)
        .expect("a table");
    assert!(
        (h - 90.0).abs() < 0.5,
        "the table's first fragment is {h}px tall"
    );
}

#[test]
fn fixed_boxes_repeat() {
    let html = format!(
        "{BASE}<div style=\"position:fixed;top:0\">f</div>{}",
        "<p>x</p>".repeat(6)
    );
    let p = pages(&html, 200.0, 100.0);
    assert_eq!(p.len(), 2);
    for page in &p {
        assert!(texts(page).contains(&"f".to_owned()));
    }
}
