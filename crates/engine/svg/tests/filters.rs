//! SVG filters: each primitive rendered through a standalone SVG image at
//! 1x, checked by sampling pixels.

use rustomium_gfx::RgbaImage;
use rustomium_svg::{RenderOptions, SvgImage};

fn render(body: &str) -> RgbaImage {
    render_at(body, 1.0)
}

fn render_at(body: &str, scale: f32) -> RgbaImage {
    let src = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="100" height="100">{body}</svg>"#
    );
    let img = SvgImage::parse(src.as_bytes()).expect("parses");
    let options = RenderOptions {
        raster_scale: scale,
        ..RenderOptions::default()
    };
    img.rasterize(100.0, 100.0, scale, &options)
        .expect("rasterized")
}

fn near(actual: [u8; 4], expected: [u8; 4], tolerance: u8) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(a, e)| a.abs_diff(e) <= tolerance)
}

#[track_caller]
fn assert_px(img: &RgbaImage, x: u32, y: u32, expected: [u8; 4], tolerance: u8) {
    let p = img.pixel(x, y);
    assert!(
        near(p, expected, tolerance),
        "pixel ({x}, {y}) is {p:?}, expected {expected:?}"
    );
}

const CLEAR: [u8; 4] = [0, 0, 0, 0];
const GREEN: [u8; 4] = [0, 128, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

#[test]
fn flood_fills_the_filter_region() {
    let img = render(
        r#"<filter id="f" x="0" y="0" width="1" height="1"><feFlood flood-color="green"/></filter>
        <rect x="20" y="20" width="40" height="40" fill="red" filter="url(#f)"/>"#,
    );
    assert_px(&img, 20, 20, GREEN, 0);
    assert_px(&img, 59, 59, GREEN, 0);
    assert_px(&img, 60, 60, CLEAR, 0);
    assert_px(&img, 19, 30, CLEAR, 0);
}

#[test]
fn default_region_and_user_space_units() {
    let img = render(
        r#"<filter id="f"><feFlood flood-color="green"/></filter>
        <filter id="u" filterUnits="userSpaceOnUse" x="0" y="80" width="10" height="10"><feFlood flood-color="blue"/></filter>
        <rect x="20" y="20" width="50" height="50" filter="url(#f)"/>
        <rect x="0" y="0" width="1" height="1" filter="url(#u)"/>"#,
    );
    // -10% / 120% of the bounding box.
    assert_px(&img, 15, 15, GREEN, 0);
    assert_px(&img, 74, 74, GREEN, 0);
    assert_px(&img, 76, 76, CLEAR, 0);
    assert_px(&img, 5, 85, BLUE, 0);
}

#[test]
fn offset_and_merge() {
    let img = render(
        r#"<filter id="f" x="0" y="0" width="2" height="2">
            <feOffset dx="30" dy="10" result="o"/>
            <feMerge><feMergeNode in="o"/><feMergeNode in="SourceGraphic"/></feMerge>
        </filter>
        <rect x="10" y="10" width="20" height="20" fill="blue" filter="url(#f)"/>"#,
    );
    assert_px(&img, 15, 15, BLUE, 0);
    assert_px(&img, 45, 25, BLUE, 0);
    assert_px(&img, 35, 15, CLEAR, 0);
}

#[test]
fn source_alpha_and_composite() {
    let img = render(
        r#"<filter id="f" x="0" y="0" width="1" height="1">
            <feFlood flood-color="green" result="g"/>
            <feComposite in="g" in2="SourceAlpha" operator="in"/>
        </filter>
        <circle cx="50" cy="50" r="30" fill="red" filter="url(#f)"/>"#,
    );
    assert_px(&img, 50, 50, GREEN, 0);
    assert_px(&img, 22, 22, CLEAR, 0);
}

#[test]
fn gaussian_blur_spreads_and_box_blurs() {
    let img = render(
        r#"<filter id="f"><feGaussianBlur stdDeviation="5"/></filter>
        <rect x="30" y="30" width="40" height="40" fill="blue" filter="url(#f)"/>"#,
    );
    assert_px(&img, 50, 50, BLUE, 2);
    let edge = img.pixel(30, 50);
    assert!(edge[3] > 90 && edge[3] < 170, "{edge:?}");
    let outside = img.pixel(27, 50);
    assert!(outside[3] > 50 && outside[3] < 90, "{outside:?}");
    // Negative deviations count as zero.
    let img = render(
        r#"<filter id="f"><feGaussianBlur stdDeviation="-1"/></filter>
        <rect x="30" y="30" width="40" height="40" fill="blue" filter="url(#f)"/>"#,
    );
    assert_px(&img, 30, 50, BLUE, 0);
    assert_px(&img, 29, 50, CLEAR, 0);
}

#[test]
fn color_matrix_and_component_transfer() {
    let img = render(
        r#"<filter id="m" color-interpolation-filters="sRGB">
            <feColorMatrix type="matrix" values="0 0 0 0 0  1 0 0 0 0  0 0 0 0 0  0 0 0 1 0"/>
        </filter>
        <filter id="t" color-interpolation-filters="sRGB">
            <feComponentTransfer>
                <feFuncR type="table" tableValues="1 0"/>
                <feFuncG type="linear" slope="0" intercept="0.5"/>
                <feFuncB type="discrete" tableValues="0 1"/>
            </feComponentTransfer>
        </filter>
        <rect x="0" y="0" width="40" height="40" fill="red" filter="url(#m)"/>
        <rect x="50" y="50" width="40" height="40" fill="red" filter="url(#t)"/>"#,
    );
    assert_px(&img, 20, 20, [0, 255, 0, 255], 1);
    assert_px(&img, 70, 70, [0, 128, 0, 255], 1);
}

#[test]
fn linear_rgb_is_the_default_working_space() {
    // A 50% grey through an identity transfer comes back unchanged;
    // a linear slope of 0.5 halves the linear value (sRGB 128 -> ~ 90).
    let img = render(
        r#"<filter id="t"><feComponentTransfer>
            <feFuncR type="linear" slope="0.5"/><feFuncG type="linear" slope="0.5"/><feFuncB type="linear" slope="0.5"/>
        </feComponentTransfer></filter>
        <filter id="s" color-interpolation-filters="sRGB"><feComponentTransfer>
            <feFuncR type="linear" slope="0.5"/><feFuncG type="linear" slope="0.5"/><feFuncB type="linear" slope="0.5"/>
        </feComponentTransfer></filter>
        <rect x="0" y="0" width="40" height="40" fill="rgb(255,255,255)" filter="url(#t)"/>
        <rect x="50" y="0" width="40" height="40" fill="rgb(255,255,255)" filter="url(#s)"/>"#,
    );
    assert_px(&img, 20, 20, [188, 188, 188, 255], 2);
    assert_px(&img, 70, 20, [128, 128, 128, 255], 1);
}

#[test]
fn blend_modes() {
    let img = render(
        r#"<filter id="f" x="0" y="0" width="1" height="1" color-interpolation-filters="sRGB">
            <feFlood flood-color="rgb(255,128,0)" result="a"/>
            <feFlood flood-color="rgb(0,255,255)" result="b"/>
            <feBlend in="a" in2="b" mode="multiply"/>
        </filter>
        <rect x="0" y="0" width="50" height="50" filter="url(#f)"/>"#,
    );
    assert_px(&img, 10, 10, [0, 128, 0, 255], 1);
}

#[test]
fn composite_arithmetic() {
    let img = render(
        r#"<filter id="f" x="0" y="0" width="1" height="1" color-interpolation-filters="sRGB">
            <feFlood flood-color="rgb(100,0,0)" result="a"/>
            <feFlood flood-color="rgb(0,0,100)" result="b"/>
            <feComposite in="a" in2="b" operator="arithmetic" k2="1" k3="1"/>
        </filter>
        <rect x="0" y="0" width="50" height="50" filter="url(#f)"/>"#,
    );
    assert_px(&img, 10, 10, [100, 0, 100, 255], 1);
}

#[test]
fn drop_shadow_and_morphology() {
    let img = render(
        r#"<filter id="d" x="0" y="0" width="2" height="2">
            <feDropShadow dx="20" dy="0" stdDeviation="0" flood-color="blue"/>
        </filter>
        <filter id="m" x="-1" y="-1" width="3" height="3"><feMorphology operator="dilate" radius="5"/></filter>
        <rect x="0" y="0" width="20" height="20" fill="green" filter="url(#d)"/>
        <rect x="60" y="60" width="10" height="10" fill="green" filter="url(#m)"/>"#,
    );
    assert_px(&img, 10, 10, GREEN, 0);
    assert_px(&img, 30, 10, BLUE, 0);
    assert_px(&img, 56, 56, GREEN, 0);
    assert_px(&img, 54, 56, CLEAR, 0);
}

#[test]
fn tile_repeats_the_input_subregion() {
    let img = render(
        r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="100" height="100">
            <feFlood x="0" y="0" width="10" height="10" flood-color="green" result="a"/>
            <feOffset dx="5" in="a" result="b"/>
            <feTile in="b" x="0" y="0" width="100" height="100"/>
        </filter>
        <rect width="100" height="100" filter="url(#f)"/>"#,
    );
    assert_px(&img, 5, 5, GREEN, 0);
    assert_px(&img, 2, 2, CLEAR, 0);
    assert_px(&img, 25, 45, GREEN, 0);
}

#[test]
fn convolve_displacement_and_lighting_run() {
    let img = render(
        r#"<filter id="c"><feConvolveMatrix order="3" kernelMatrix="0 0 0 0 1 0 0 0 0"/></filter>
        <filter id="l" color-interpolation-filters="sRGB"><feDiffuseLighting lighting-color="white" surfaceScale="0">
            <feDistantLight azimuth="0" elevation="90"/></feDiffuseLighting></filter>
        <filter id="s" color-interpolation-filters="sRGB"><feSpecularLighting lighting-color="rgb(0,255,0)" surfaceScale="0" specularExponent="1">
            <feDistantLight azimuth="0" elevation="90"/></feSpecularLighting></filter>
        <rect x="0" y="0" width="30" height="30" fill="blue" filter="url(#c)"/>
        <rect x="40" y="0" width="30" height="30" fill="blue" filter="url(#l)"/>
        <rect x="0" y="40" width="30" height="30" fill="blue" filter="url(#s)"/>"#,
    );
    assert_px(&img, 15, 15, BLUE, 0);
    assert_px(&img, 55, 15, [255, 255, 255, 255], 1);
    assert_px(&img, 15, 55, [0, 255, 0, 255], 1);
}

#[test]
fn turbulence_and_image_render_something() {
    let img = render(
        r##"<filter id="t" x="0" y="0" width="1" height="1"><feTurbulence baseFrequency="0.05" numOctaves="2"/></filter>
        <filter id="i" x="0" y="0" width="1" height="1"><feImage href="#src"/></filter>
        <rect id="src" x="60" y="60" width="10" height="10" fill="green"/>
        <rect x="0" y="0" width="40" height="40" filter="url(#t)"/>
        <rect x="50" y="50" width="40" height="40" filter="url(#i)"/>"##,
    );
    let mut alpha = 0u32;
    for y in 0..40 {
        for x in 0..40 {
            alpha += u32::from(img.pixel(x, y)[3]);
        }
    }
    assert!(alpha > 0);
    assert_px(&img, 65, 65, GREEN, 0);
    assert_px(&img, 55, 55, CLEAR, 0);
}

#[test]
fn css_filter_functions_on_svg_elements() {
    let img = render(
        r#"<rect x="0" y="0" width="40" height="40" fill="rgb(255,0,0)" style="filter: hue-rotate(120deg)"/>
        <rect x="50" y="0" width="40" height="40" fill="white" style="filter: brightness(0.5)"/>
        <rect x="0" y="50" width="20" height="20" fill="green" style="filter: drop-shadow(30px 0 0 blue)"/>"#,
    );
    let p = img.pixel(20, 20);
    assert!(p[1] > p[0] && p[1] > p[2], "{p:?}");
    assert_px(&img, 70, 20, [128, 128, 128, 255], 1);
    assert_px(&img, 10, 60, GREEN, 0);
    assert_px(&img, 40, 60, BLUE, 0);
}

#[test]
fn missing_and_empty_filters() {
    let img = render(
        r#"<filter id="empty"/>
        <rect x="0" y="0" width="40" height="40" fill="green" filter="url(#missing)"/>
        <rect x="50" y="0" width="40" height="40" fill="red" filter="url(#empty)"/>"#,
    );
    // A missing reference is ignored; an empty filter hides the element.
    assert_px(&img, 20, 20, GREEN, 0);
    assert_px(&img, 70, 20, CLEAR, 0);
}

#[test]
fn filters_are_resolution_independent() {
    let img = render_at(
        r#"<filter id="f" x="0" y="0" width="1" height="1"><feFlood flood-color="green"/></filter>
        <rect x="20" y="20" width="40" height="40" fill="red" filter="url(#f)"/>"#,
        2.0,
    );
    assert_px(&img, 40, 40, GREEN, 0);
    assert_px(&img, 119, 119, GREEN, 0);
    assert_px(&img, 121, 121, CLEAR, 0);
}

#[test]
fn filter_then_clip_and_opacity() {
    let img = render(
        r#"<clipPath id="c"><rect x="0" y="0" width="30" height="100"/></clipPath>
        <filter id="f" x="0" y="0" width="1" height="1"><feFlood flood-color="blue"/></filter>
        <rect x="0" y="0" width="60" height="60" fill="red" filter="url(#f)" clip-path="url(#c)" opacity="0.5"/>"#,
    );
    assert_px(&img, 10, 10, [0, 0, 255, 128], 2);
    assert_px(&img, 40, 10, CLEAR, 0);
}
