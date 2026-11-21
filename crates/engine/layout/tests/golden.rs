//! Textual golden tests of the fragment tree dump ([`FragmentTree::dump`]).
//!
//! Re-bless after an intentional layout change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-layout --test golden
//! ```

use std::path::PathBuf;

use rustomium_dom::Dom;
use rustomium_layout::testing::SimpleStyler;
use rustomium_layout::{FragmentTree, Size, layout};
use rustomium_text::FontContext;

fn dump(html: &str, css: &str, width: f32) -> String {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
    let mut fonts = FontContext::bundled_only();
    let tree: FragmentTree = layout(&dom, doc, &styles, &mut fonts, Size::new(width, 300.0));
    tree.dump(&dom)
}

fn check(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/{name}.txt"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::write(&path, actual).expect("write golden");
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| {
            panic!(
                "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
                path.display()
            )
        })
        .replace("\r\n", "\n");
    if expected != actual {
        panic!(
            "{name}: fragment tree differs from {}\n--- expected\n{expected}\n--- actual\n{actual}",
            path.display()
        );
    }
}

#[test]
fn blocks_and_margins() {
    check(
        "blocks-and-margins",
        &dump(
            r#"<div id=outer style="margin: 10px; padding: 5px; border: 1px solid">
                 <p id=a style="margin: 20px 0">First</p>
                 <p id=b style="margin: 30px 0 0 0">Second</p>
                 <div id=empty style="margin: 7px 0"></div>
               </div>"#,
            "body { margin: 8px; font-size: 14px }",
            300.0,
        ),
    );
}

#[test]
fn inline_formatting() {
    check(
        "inline-formatting",
        &dump(
            r#"<p>Some <b>bold</b> and <span style="padding: 0 4px; border: 1px solid">bordered inline text that wraps</span> plus <span style="display:inline-block; width: 30px; height: 10px"></span>.</p>
               <p style="text-align: center">centered</p>"#,
            "body { margin: 0; width: 180px; font-size: 13px } p { margin: 0 0 4px 0 }",
            300.0,
        ),
    );
}

#[test]
fn floats_and_positioning() {
    check(
        "floats-and-positioning",
        &dump(
            r#"<div id=c style="position: relative; width: 200px">
                 <div id=f style="float: left; width: 50px; height: 40px"></div>
                 <p style="margin: 0">Text next to a float that wraps below it.</p>
                 <div id=abs style="position: absolute; right: 5px; top: 5px; width: 20px; height: 20px"></div>
               </div>
               <ul><li>item</li></ul>"#,
            "body { margin: 0; font-size: 12px }",
            300.0,
        ),
    );
}

/// Dump of a document styled by the real cascade (UA sheet + `<style>`).
fn dump_cascade(html: &str, width: f32) -> String {
    use rustomium_style::Stylist;
    use rustomium_style::computed::{ColorScheme, Device};
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let device = Device {
        viewport_width: width,
        viewport_height: 300.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let tree: FragmentTree = layout(&dom, doc, &styles, &mut fonts, Size::new(width, 300.0));
    tree.dump(&dom)
}

#[test]
fn flex_layout() {
    check(
        "flex-layout",
        &dump_cascade(
            r#"<!DOCTYPE html><style>body { margin: 0; font: 13px sans-serif }
               .f { display: flex; width: 240px; gap: 4px; align-items: center; padding: 2px; border: 1px solid }
               .f > div { padding: 2px }</style>
               <div class=f id=row><div id=a style="flex: 1">grow</div><div id=b style="height: 30px">tall</div><div id=c style="order: -1; margin-left: auto">first</div></div>
               <div class=f id=col style="flex-direction: column; height: 80px; justify-content: space-between"><div id=d>top</div><div id=e>bottom</div></div>
               <div class=f id=wrap style="flex-wrap: wrap"><div style="width: 100px">one</div><div style="width: 100px">two</div><div style="width: 100px">three</div></div>"#,
            300.0,
        ),
    );
}

#[test]
fn table_layout() {
    check(
        "table-layout",
        &dump_cascade(
            r#"<!DOCTYPE html><style>body { margin: 0; font: 13px sans-serif }
               table { border: 1px solid } td { border: 1px solid }</style>
               <table id=t cellspacing=2><caption>cap</caption>
               <tr><td id=a rowspan=2>A</td><td id=b>B</td></tr><tr><td id=c>C wide</td></tr>
               <tr><td colspan=2 id=d>D spans</td></tr></table>
               <table id=k style="border-collapse: collapse; width: 200px"><tr><td>x</td><td style="border-width: 3px">y</td></tr></table>"#,
            300.0,
        ),
    );
}

#[test]
fn grid_layout() {
    check(
        "grid-layout",
        &dump_cascade(
            r#"<!doctype html><style>
              body { margin: 0; font: 12px sans-serif }
              .g { display: grid; grid-template-columns: [a] 60px [b] 1fr [c] auto; grid-template-rows: 30px auto;
                   grid-template-areas: "h h h" "s m m"; gap: 4px; width: 280px; padding: 2px }
              #h { grid-area: h } #s { grid-area: s } #m { grid-area: m; justify-self: center }
              .t { margin: 6px; width: 40px; height: 20px; transform: rotate(90deg) translate(5px, 0) }
            </style>
            <div class=g><div id=m>main</div><div id=s>side</div><div id=h>head</div><div>auto</div></div>
            <div class=t></div>"#,
            320.0,
        ),
    );
}
