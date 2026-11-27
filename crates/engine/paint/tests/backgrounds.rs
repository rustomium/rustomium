//! Backgrounds gallery: gradients of each kind, image sizes/repeats/
//! positions, multiple layers, clips and origins with `border-radius`,
//! `background-clip: text`, box shadows and masks, styled by the real
//! cascade and rendered with the CPU renderer.
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-paint --test backgrounds
//! ```
//!
//! On mismatch the actual image is written to
//! `target/golden-failures/paint-<name>.png`.

use std::collections::HashMap;
use std::path::PathBuf;

use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::{Color, CpuRenderer, DisplayItem, DisplayList, Image, RgbaImage};
use rustomium_layout::{Size, layout};
use rustomium_paint::{ImageProvider, PaintOptions};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.002;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn failure_dir() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target"));
    target.join("golden-failures")
}

/// A 16×16 image: red/green/blue/yellow quadrants, opaque.
fn quadrants() -> Image {
    let mut img = RgbaImage::new(16, 16);
    for y in 0..16 {
        for x in 0..16 {
            let c = match (x < 8, y < 8) {
                (true, true) => [220, 40, 40, 255],
                (false, true) => [40, 160, 60, 255],
                (true, false) => [40, 80, 220, 255],
                (false, false) => [240, 200, 40, 255],
            };
            let i = ((y * 16 + x) * 4) as usize;
            img.data[i..i + 4].copy_from_slice(&c);
        }
    }
    Image::from_rgba(img)
}

/// A 16×16 mask: an opaque white disc on transparent.
fn disc() -> Image {
    let mut img = RgbaImage::new(16, 16);
    for y in 0..16 {
        for x in 0..16 {
            let (dx, dy) = (x as f32 - 7.5, y as f32 - 7.5);
            if dx * dx + dy * dy <= 49.0 {
                let i = ((y * 16 + x) * 4) as usize;
                img.data[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
    Image::from_rgba(img)
}

struct Images(HashMap<String, Image>);

impl ImageProvider for Images {
    fn image(&self, _node: NodeId) -> Option<Image> {
        None
    }

    fn css_image(&self, url: &str) -> Option<Image> {
        self.0.get(url).cloned()
    }
}

fn images() -> Images {
    let mut m = HashMap::new();
    m.insert("https://test/q.png".to_owned(), quadrants());
    m.insert("https://test/disc.png".to_owned(), disc());
    Images(m)
}

fn paint(html: &str, width: u32, height: u32) -> DisplayList {
    paint_at(html, width, height, 0.0)
}

/// [`paint`] for the document scrolled to `scroll_y`.
fn paint_at(html: &str, width: u32, height: u32, scroll_y: f32) -> DisplayList {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let device = Device {
        viewport_width: width as f32,
        viewport_height: height as f32,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let mut stylist = Stylist::new();
    // `<style>` sheets resolve URLs against this base.
    for n in dom.descendants(doc) {
        if dom.element(n).is_some_and(|e| &*e.local_name == "link") {
            let css: String = dom
                .element(n)
                .and_then(|e| e.attribute("data-css"))
                .unwrap_or("")
                .to_owned();
            stylist.set_external_stylesheet(n, &css, Some("https://test/style.css"));
        }
    }
    let styles = stylist.resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let mut tree = layout(
        &dom,
        doc,
        &styles,
        &mut fonts,
        Size::new(width as f32, height as f32),
    );
    rustomium_layout::apply_fixed_offsets(&mut tree, rustomium_layout::Point::new(0.0, scroll_y));
    let provider = images();
    let list = rustomium_paint::paint_with_options(
        &tree,
        PaintOptions {
            images: Some(&provider),
            ..PaintOptions::default()
        },
    );
    assert_eq!(list.depth(), 0, "display list must be balanced");
    list
}

fn render(html: &str, width: u32, height: u32) -> RgbaImage {
    let list = paint(html, width, height);
    CpuRenderer::deterministic().render(&list, width, height, 1.0, Color::WHITE)
}

fn check(name: &str, actual: &RgbaImage) {
    let path = golden_dir().join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(golden_dir()).expect("create golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    let ok = diff.is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION);
    if !ok {
        let dir = failure_dir();
        std::fs::create_dir_all(&dir).expect("create failure dir");
        let out = dir.join(format!("paint-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: render differs from {} ({diff:?}); actual written to {}",
            path.display(),
            out.display()
        );
    }
}

/// A page whose stylesheet is `css` (base URL `https://test/style.css`).
fn page(css: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><link rel=stylesheet data-css=\"{}\"></head><body>{body}</body></html>",
        css.replace('"', "&quot;")
    )
}

const GALLERY_CSS: &str = r#"
body { margin: 8px; font-family: sans-serif; font-size: 11px; background: #f6f6f6 }
.row { display: flex; gap: 8px; margin-bottom: 8px }
.row div { width: 88px; height: 64px; flex: none; border: 1px solid #888 }
.lin1 { background: linear-gradient(45deg, red, blue) }
.lin2 { background: linear-gradient(to right, #fff 0 20%, #333 20% 40%, gold 40%) }
.lin3 { background: linear-gradient(to bottom right, transparent 49%, black 50%, transparent 51%), lime }
.lin4 { background: repeating-linear-gradient(-45deg, #222 0 6px, #ee5 6px 12px) }
.lin5 { background: linear-gradient(to right, red, 25%, blue) }
.lin6 { background: linear-gradient(in oklch to right, red, blue) }
.rad1 { background: radial-gradient(circle closest-side, yellow, red 60%, transparent 61%) }
.rad2 { background: radial-gradient(ellipse at 30% 30%, white, navy) }
.rad3 { background: radial-gradient(40px 20px at right bottom, orange, purple) }
.rad4 { background: repeating-radial-gradient(circle, #c33 0 5px, #fff 5px 10px) }
.con1 { background: conic-gradient(red, yellow, lime, aqua, blue, magenta, red) }
.con2 { background: repeating-conic-gradient(#333 0 25%, #ddd 0 50%) 0 0 / 16px 16px }
.img1 { background: url(q.png) }
.img2 { background: url(q.png) no-repeat center }
.img3 { background: url(q.png) space }
.img4 { background: url(q.png) round; background-size: 20px 20px }
.img5 { background: #ccc url(q.png) no-repeat; background-size: cover }
.img6 { background: #ccc url(q.png) no-repeat right 6px bottom 4px / contain }
.multi { background: url(q.png) no-repeat 4px 4px, linear-gradient(to right, transparent 50%, rgba(0,0,0,.3) 50%), radial-gradient(circle at 70% 60%, gold 0 12px, transparent 13px), teal }
.clip1 { border: 8px dashed #345 !important; padding: 6px; border-radius: 16px; background: url(q.png) content-box; background-clip: padding-box }
.clip2 { border: 8px solid rgba(0,0,0,.25) !important; padding: 6px; border-radius: 20px 4px; background: linear-gradient(gold, crimson); background-origin: border-box }
.clip3 { border: 6px double #333 !important; padding: 8px; border-radius: 50%; background: repeating-linear-gradient(90deg, #39f 0 4px, #fff 4px 8px) content-box, #fc6 }
.text { font-size: 30px; font-weight: bold; line-height: 64px; text-align: center; color: transparent; background: linear-gradient(to right, red, blue); background-clip: text; -webkit-background-clip: text }
.pix { background: url(q.png) 0 0 / 88px 64px no-repeat; image-rendering: pixelated }
.sh1 { box-shadow: 4px 4px 0 #333, -3px -3px 6px 2px rgba(255,0,0,.6); background: white; border-radius: 8px }
.sh2 { box-shadow: inset 0 0 10px 4px rgba(0,0,128,.6), inset 6px 6px 0 #fc0; background: #eef }
.sh3 { box-shadow: 0 0 0 6px #4a4, 0 6px 12px rgba(0,0,0,.5); background: #dfd; border-radius: 50% }
.mask1 { background: linear-gradient(red, blue); mask-image: linear-gradient(to right, black, transparent) }
.mask2 { background: crimson; -webkit-mask: url(disc.png) center / 32px 32px repeat }
.mask3 { background: navy; mask-image: url(disc.png), linear-gradient(white, white); mask-size: 40px 40px, 100% 100%; mask-repeat: no-repeat; mask-position: center; mask-composite: intersect, add }
.mask4 { background: darkgreen; mask: linear-gradient(to right, black, white) luminance }
.fixed { background: linear-gradient(red, blue) fixed }
.local { background: radial-gradient(gold, transparent) local }
.ts { font-size: 26px; font-weight: bold; line-height: 64px; text-align: center; color: #234; text-shadow: 3px 3px 0 orange, -2px -2px 4px rgba(0,0,255,.6) }
.ba { border: 12px dashed transparent !important; background: repeating-linear-gradient(45deg, red 0 6px, gold 6px 12px) border-area, #eef; border-radius: 12px }
"#;

const GALLERY_BODY: &str = r#"
<div class=row><div class=lin1></div><div class=lin2></div><div class=lin3></div><div class=lin4></div><div class=lin5></div><div class=lin6></div></div>
<div class=row><div class=rad1></div><div class=rad2></div><div class=rad3></div><div class=rad4></div><div class=con1></div><div class=con2></div></div>
<div class=row><div class=img1></div><div class=img2></div><div class=img3></div><div class=img4></div><div class=img5></div><div class=img6></div></div>
<div class=row><div class=multi></div><div class=clip1></div><div class=clip2></div><div class=clip3></div><div class=text>Clip</div><div class=pix></div></div>
<div class=row><div class=sh1></div><div class=sh2></div><div class=sh3></div><div class=mask1></div><div class=mask2></div><div class=mask3></div></div>
<div class=row><div class=mask4></div><div class=fixed></div><div class=local></div><div class=ts>Aa</div><div class=ba></div></div>
"#;

#[test]
fn backgrounds_gallery() {
    let img = render(&page(GALLERY_CSS, GALLERY_BODY), 640, 460);
    check("backgrounds-gallery", &img);
}

#[test]
fn canvas_background_image_propagates_from_body() {
    let html = page(
        "body { background: url(q.png) repeat-x; margin: 0 }",
        "<p style=\"margin: 40px\">text</p>",
    );
    let img = render(&html, 64, 64);
    // Tiled across the canvas top (beyond the body box), not below 16px.
    assert_eq!(img.pixel(2, 2), [220, 40, 40, 255]);
    assert_eq!(img.pixel(18, 2), [220, 40, 40, 255]);
    assert_eq!(img.pixel(2, 40), [255, 255, 255, 255]);
}

#[test]
fn mask_layers_use_destination_in_groups() {
    let list = paint(
        &page(
            ".m { width: 20px; height: 20px; background: red; mask-image: url(disc.png) }",
            "<div class=m></div>",
        ),
        40,
        40,
    );
    let masks = list
        .items()
        .iter()
        .filter(|i| matches!(i, DisplayItem::PushMask(_)))
        .count();
    assert_eq!(masks, 1);
}

#[test]
fn unloaded_images_paint_only_the_colour() {
    let img = render(
        &page(
            ".a { width: 20px; height: 20px; background: url(missing.png) lime }",
            "<div class=a></div>",
        ),
        40,
        40,
    );
    assert_eq!(img.pixel(18, 18), [0, 255, 0, 255]);
}

/// Draws a page's list as the browser's compositor does at document scroll
/// offset `y`.
fn composite(page: DisplayList, width: u32, height: u32, y: f32) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_transform(rustomium_gfx::Affine::translate(0.0, -y));
    ui.push_scroll_offset(rustomium_gfx::Vec2::new(0.0, y));
    ui.push_list(std::sync::Arc::new(page));
    ui.pop();
    ui.pop();
    CpuRenderer::deterministic().render(&ui, width, height, 1.0, Color::WHITE)
}

#[test]
fn fixed_backgrounds_stay_in_the_viewport() {
    // A viewport-sized gradient (red at the top, blue at the bottom) fixed
    // on a tall box and on the canvas, painted unscrolled: scrolled by the
    // compositor, each viewport row keeps its colour, as when painted
    // after scrolling.
    for css in [
        "body { margin: 0 } #b { height: 2000px; margin-top: 50px; background: linear-gradient(red, blue) fixed }",
        "html { background: linear-gradient(red, blue) fixed } body { margin: 0; height: 2000px }",
    ] {
        let html = page(css, "<div id=b></div>");
        let painted = paint(&html, 100, 100);
        for y in [0.0, 30.0, 700.0] {
            let img = composite(painted.clone(), 100, 100, y);
            let repainted = composite(paint_at(&html, 100, 100, y), 100, 100, y);
            let diff = img.compare(&repainted, 0).expect("same size");
            assert_eq!(diff.differing_pixels, 0, "{css} at {y}");
            if y >= 50.0 {
                let top = img.pixel(50, 2);
                let bottom = img.pixel(50, 97);
                assert!(top[0] > 200 && top[2] < 50, "{css} at {y}: {top:?}");
                assert!(
                    bottom[2] > 200 && bottom[0] < 50,
                    "{css} at {y}: {bottom:?}"
                );
            }
        }
    }
}
