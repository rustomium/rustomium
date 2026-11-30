//! `textPath` and `textLength` / `lengthAdjust`, checked by where ink
//! lands (bundled font, 1x).

use std::cell::RefCell;

use rustomium_gfx::RgbaImage;
use rustomium_svg::{RenderOptions, SvgImage};
use rustomium_text::{FontContext, FontSource};

fn render(body: &str) -> RgbaImage {
    let src =
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">{body}</svg>"#);
    let img = SvgImage::parse(src.as_bytes()).expect("parses");
    let fonts = RefCell::new(FontContext::new(FontSource::BundledOnly));
    let options = RenderOptions {
        fonts: Some(&fonts),
        raster_scale: 1.0,
        ..RenderOptions::default()
    };
    img.rasterize(200.0, 200.0, 1.0, &options)
        .expect("rasterized")
}

/// The bounds of the drawn pixels (x0, y0, x1, y1), if any.
fn ink(img: &RgbaImage) -> Option<(u32, u32, u32, u32)> {
    let mut out: Option<(u32, u32, u32, u32)> = None;
    for y in 0..img.height {
        for x in 0..img.width {
            if img.pixel(x, y)[3] > 64 {
                out = Some(match out {
                    None => (x, y, x + 1, y + 1),
                    Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x + 1), d.max(y + 1)),
                });
            }
        }
    }
    out
}

#[test]
fn text_follows_a_vertical_path() {
    // Text along a path going down: the ink is a tall, narrow column.
    let img = render(
        r##"<path id="p" d="M 100 10 L 100 190"/>
        <text font-size="20"><textPath href="#p">MMMMMM</textPath></text>"##,
    );
    let (x0, y0, x1, y1) = ink(&img).expect("text drawn");
    assert!(y1 - y0 > 80, "{:?}", (x0, y0, x1, y1));
    assert!(x1 - x0 < 40, "{:?}", (x0, y0, x1, y1));
    assert!(x0 >= 70 && x1 <= 125, "{:?}", (x0, y0, x1, y1));
}

#[test]
fn start_offset_side_and_invalid_paths() {
    let start = |body: &str| ink(&render(body)).map(|b| b.0);
    let base = start(
        r##"<path id="p" d="M 10 100 L 190 100"/>
        <text font-size="20"><textPath href="#p">MM</textPath></text>"##,
    )
    .expect("drawn");
    let moved = start(
        r##"<path id="p" d="M 10 100 L 190 100"/>
        <text font-size="20"><textPath href="#p" startOffset="50%">MM</textPath></text>"##,
    )
    .expect("drawn");
    assert!(moved >= base + 80, "{base} {moved}");
    // `path` overrides `href`.
    let inline = ink(&render(
        r##"<path id="p" d="M 10 100 L 190 100"/>
        <text font-size="20"><textPath href="#p" path="M 10 40 L 190 40">MM</textPath></text>"##,
    ))
    .expect("drawn");
    assert!(inline.3 <= 50, "{inline:?}");
    // A missing path hides the content.
    assert!(
        ink(&render(
            r##"<text font-size="20"><textPath href="#missing">MM</textPath></text>"##
        ))
        .is_none()
    );
    // Glyphs past the end are not drawn.
    assert!(
        ink(&render(
            r##"<path id="p" d="M 10 100 L 30 100"/>
            <text font-size="20"><textPath href="#p" startOffset="100">MM</textPath></text>"##
        ))
        .is_none()
    );
}

#[test]
fn text_length_stretches_and_squeezes() {
    let width = |body: &str| ink(&render(body)).map(|b| b.2 - b.0).expect("drawn");
    let natural = width(r#"<text x="10" y="100" font-size="20">MMM</text>"#);
    let spaced = width(r#"<text x="10" y="100" font-size="20" textLength="150">MMM</text>"#);
    let scaled = width(
        r#"<text x="10" y="100" font-size="20" textLength="150" lengthAdjust="spacingAndGlyphs">MMM</text>"#,
    );
    let squeezed = width(
        r#"<text x="10" y="100" font-size="20" textLength="20" lengthAdjust="spacingAndGlyphs">MMM</text>"#,
    );
    assert!(natural < 100, "{natural}");
    assert!((140..=152).contains(&spaced), "{spaced}");
    assert!((140..=152).contains(&scaled), "{scaled}");
    assert!(squeezed <= 22, "{squeezed}");
}
