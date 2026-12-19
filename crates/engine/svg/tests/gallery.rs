//! Golden images of an SVG gallery (shapes, strokes, gradients, clipping
//! and masking, `use`/`symbol`, text, markers and patterns), rendered as
//! SVG images at 2x device scale with the deterministic CPU renderer and
//! the bundled font, plus inline SVG styled by author CSS.
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-svg --test gallery
//! ```

use std::cell::RefCell;
use std::path::PathBuf;

use rustomium_dom::{Dom, ParseOptions};
use rustomium_gfx::{Color, CpuRenderer, DisplayList, RgbaImage};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_svg::{IdMap, RenderOptions, SvgImage, render_inline};
use rustomium_text::{FontContext, FontSource};

const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.002;
const SCALE: f32 = 2.0;

fn dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
}

fn check(name: &str, actual: &RgbaImage) {
    let path = dir("golden").join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(dir("golden")).expect("golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e:?}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    let ok = diff
        .as_ref()
        .is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION);
    if !ok {
        let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/golden-failures");
        let _ = std::fs::create_dir_all(&out);
        let _ = actual.save_png(out.join(format!("svg-{name}.png")));
        panic!(
            "{name}: rendering differs from {} ({diff:?})",
            path.display()
        );
    }
}

fn render_file(name: &str) -> RgbaImage {
    let bytes = std::fs::read(dir("gallery").join(format!("{name}.svg"))).expect("gallery file");
    let img = SvgImage::parse(&bytes).expect("parses");
    let (w, h) = img.default_size();
    let fonts = RefCell::new(FontContext::new(FontSource::BundledOnly));
    let options = RenderOptions {
        fonts: Some(&fonts),
        ..RenderOptions::default()
    };
    let list = img.render(w, h, &options);
    let mut framed = DisplayList::new();
    framed.push_list(std::sync::Arc::new(list));
    CpuRenderer::deterministic().render(
        &framed,
        (w * SCALE) as u32,
        (h * SCALE) as u32,
        SCALE,
        Color::WHITE,
    )
}

#[test]
fn shapes() {
    check("shapes", &render_file("shapes"));
}

#[test]
fn strokes() {
    check("strokes", &render_file("strokes"));
}

#[test]
fn gradients() {
    check("gradients", &render_file("gradients"));
}

#[test]
fn clip_and_mask() {
    check("clipmask", &render_file("clipmask"));
}

#[test]
fn use_and_symbol() {
    check("use", &render_file("use"));
}

#[test]
fn text() {
    check("text", &render_file("text"));
}

#[test]
fn markers_and_patterns() {
    check("markers", &render_file("markers"));
}

/// Inline SVG in HTML, styled by author CSS: `currentColor` from the
/// page, class rules overriding presentation attributes, `:hover`-free
/// descendant selectors, an icon sprite hidden with `display: none` and
/// referenced by `<use>`.
#[test]
fn inline_svg_styled_by_css() {
    let html = r##"<!DOCTYPE html>
<style>
  .octicon { fill: currentColor; vertical-align: text-bottom; }
  .red { color: #c00; }
  .blue { color: #06c; }
  svg.big path { stroke: black; stroke-width: 0.5px; }
  #s3 circle { fill: green !important; }
</style>
<svg style="display:none"><symbol id="dot" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6"/></symbol></svg>
<div class="red"><svg class="octicon" fill="#999" width="32" height="32" viewBox="0 0 16 16"><path d="M1 1h14v14H1z"/></svg></div>
<div class="blue"><svg class="octicon big" width="32" height="32" viewBox="0 0 16 16"><path d="M8 1l7 14H1z"/></svg></div>
<div class="red"><svg id="s3" width="32" height="32"><circle cx="16" cy="16" r="12" fill="red"/></svg></div>
<div class="blue"><svg class="octicon" width="32" height="32"><use href="#dot"/></svg></div>
"##;
    let (dom, doc) = Dom::parse_html(html, ParseOptions::default());
    let device = Device {
        viewport_width: 200.0,
        viewport_height: 200.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let ids = IdMap::build(&dom, doc);
    let svgs: Vec<_> = dom
        .descendants(doc)
        .filter(|&n| {
            dom.element(n)
                .is_some_and(|e| &*e.local_name == "svg" && e.attribute("width").is_some())
        })
        .collect();
    assert_eq!(svgs.len(), 4);
    let mut list = DisplayList::new();
    for (i, &svg) in svgs.iter().enumerate() {
        let one = render_inline(
            &dom,
            svg,
            &styles,
            &ids,
            32.0,
            32.0,
            &RenderOptions::default(),
        );
        list.push_transform(rustomium_gfx::Affine::translate(4.0 + 40.0 * i as f32, 4.0));
        list.push_list(std::sync::Arc::new(one));
        list.pop();
    }
    let img = CpuRenderer::deterministic().render(&list, 320, 80, 2.0, Color::WHITE);
    // The first icon: `fill: currentColor` from `.octicon` beats the
    // `fill` presentation attribute of the same element, so it is red.
    assert_eq!(img.pixel(40, 40), [204, 0, 0, 255]);
    // The third: an `!important` id rule makes the circle green.
    let p = img.pixel(2 * (84 + 16), 40);
    assert!(p[1] > 100 && p[0] < 50, "{p:?}");
    // The fourth: a `<use>` of a hidden sprite symbol, blue.
    let p = img.pixel(2 * (124 + 16), 40);
    assert_eq!(p, [0, 102, 204, 255]);
    check("inline-css", &img);
}

/// Hostile documents finish quickly and do not panic.
#[test]
fn hostile_documents_are_bounded() {
    // Billion laughs through `<use>`: 10 levels of 10 references.
    let mut svg = String::from(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><defs><rect id="l0" width="1" height="1"/>"#,
    );
    for i in 1..10 {
        svg.push_str(&format!(r#"<g id="l{i}">"#));
        for _ in 0..10 {
            svg.push_str(&format!(r##"<use href="#l{}"/>"##, i - 1));
        }
        svg.push_str("</g>");
    }
    svg.push_str(r##"</defs><use href="#l9"/></svg>"##);
    let start = std::time::Instant::now();
    let img = SvgImage::parse(svg.as_bytes()).expect("parses");
    let _ = img.rasterize(10.0, 10.0, 1.0, &RenderOptions::default());
    assert!(start.elapsed().as_secs() < 20, "took {:?}", start.elapsed());
    // Mutual recursion, self references, NaN and huge numbers.
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
        <g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g>
        <clipPath id="c" clip-path="url(#c)"><rect width="5" height="5"/></clipPath>
        <pattern id="p" width="1" height="1"><rect width="9" height="9" fill="url(#p)"/></pattern>
        <rect width="10" height="10" clip-path="url(#c)" fill="url(#p)"/>
        <path d="M0 0 L1e38 1e38 L NaN 5 Z" stroke="red" stroke-width="1e30"/>
        <circle r="1e300" cx="-1e300"/>
        <rect width="10" height="10" transform="scale(0)"/>
        <use href="#a"/>
    </svg>"##;
    let img = SvgImage::parse(svg.as_bytes()).expect("parses");
    let _ = img.rasterize(10.0, 10.0, 1.0, &RenderOptions::default());
    assert!(SvgImage::parse(b"<svg").is_none());
    assert!(SvgImage::parse(b"<html/>").is_none());
}

/// Shape bounding boxes (for hit testing individual shapes) are reported
/// in the root's coordinate space, with `<use>` instances reported as the
/// `<use>` element.
#[test]
fn shape_boxes_for_hit_testing() {
    let html = r##"<svg id=root width=100 height=100 viewBox="0 0 50 50">
        <rect id=a x=5 y=5 width=10 height="10"/>
        <g transform="translate(20 20)"><circle id=c r="5"/></g>
        <defs><rect id=t width=4 height="4"/></defs>
        <use id=u href="#t" x=40 y="40"/>
    </svg>"##;
    let (dom, doc) = Dom::parse_html(html, ParseOptions::default());
    let device = Device {
        viewport_width: 200.0,
        viewport_height: 200.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let ids = IdMap::build(&dom, doc);
    let id = |s: &str| ids.get(&dom, s).expect("element");
    let boxes = rustomium_svg::shape_boxes(&dom, id("root"), &styles, &ids, 100.0, 100.0);
    let find = |n| boxes.iter().find(|(b, _)| *b == n).map(|(_, r)| *r);
    let a = find(id("a")).expect("rect box");
    assert!(
        (a.x0 - 10.0).abs() < 1.5 && (a.x1 - 30.0).abs() < 1.5,
        "{a:?}"
    );
    let c = find(id("c")).expect("circle box");
    assert!(
        (c.x0 - 30.0).abs() < 1.5 && (c.x1 - 50.0).abs() < 1.5,
        "{c:?}"
    );
    let u = find(id("u")).expect("use box");
    assert!((u.x0 - 80.0).abs() < 1.5, "{u:?}");
}
