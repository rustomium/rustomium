//! Tests of relative colours, `color-mix()` and colour serialization.

use super::*;

fn specified(css: &str) -> String {
    parse_color_str(css)
        .unwrap_or_else(|| panic!("{css} does not parse"))
        .to_specified_css()
}

fn computed(css: &str) -> String {
    let c = parse_color_str(css).unwrap_or_else(|| panic!("{css} does not parse"));
    serialize_computed(&c.resolve(&ResolveContext {
        current: AbsoluteColor::srgb(1.0, 0.0, 0.0, 1.0),
        scheme: ColorScheme::Light,
        lengths: crate::values::Context::default(),
    }))
}

#[test]
fn specified_serialization() {
    assert_eq!(specified("RED"), "red");
    assert_eq!(specified("#FFF"), "rgb(255, 255, 255)");
    assert_eq!(
        specified("rgba(10%, 20%, 30%, 40%)"),
        "rgba(26, 51, 77, 0.4)"
    );
    assert_eq!(specified("rgb(none 0 0)"), "color(srgb none 0 0)");
    assert_eq!(specified("hsl(none 50% 50%)"), "hsl(none 50% 50%)");
    assert_eq!(specified("lab(50% 50% -20%)"), "lab(50 62.5 -25)");
    assert_eq!(specified("lab(150 0 0)"), "lab(100 0 0)");
    assert_eq!(
        specified("color(srgb 10% 0.5 0.5)"),
        "color(srgb 0.1 0.5 0.5)"
    );
    assert_eq!(specified("color(xyz 0 0 0)"), "color(xyz-d65 0 0 0)");
    assert_eq!(
        specified("lab(calc(150) calc(-0.5) 1.5 / calc(0.5))"),
        "lab(calc(150) calc(-0.5) 1.5 / calc(0.5))"
    );
}

#[test]
fn relative_colors() {
    assert_eq!(specified("rgb(from red r g b)"), "rgb(from red r g b)");
    assert_eq!(
        specified("rgba(from red r g b / alpha)"),
        "rgb(from red r g b / alpha)"
    );
    assert_eq!(
        specified("rgb(from red calc(g * 2) 10% none)"),
        "rgb(from red calc(2 * g) 10% none)"
    );
    assert_eq!(computed("rgb(from red r g b)"), "color(srgb 1 0 0)");
    assert_eq!(
        computed("rgb(from rebeccapurple b g r)"),
        "color(srgb 0.6 0.2 0.4)"
    );
    assert_eq!(
        computed("rgb(from red r g b / 0.5)"),
        "color(srgb 1 0 0 / 0.5)"
    );
    assert_eq!(
        computed("rgb(from rgb(0 0 0 / 0.5) r g b)"),
        "color(srgb 0 0 0 / 0.5)"
    );
    assert_eq!(computed("lab(from lab(25 20 50) l a b)"), "lab(25 20 50)");
    assert_eq!(
        computed("lch(from lch(70 45 30) l c calc(h + 360))"),
        "lch(70 45 30)"
    );
    assert_eq!(
        computed("oklab(from oklab(0.5 0.1 0.1) l none b)"),
        "oklab(0.5 none 0.1)"
    );
    assert_eq!(
        computed("color(from color(srgb 0.2 0.4 0.6) srgb-linear 1 g b)"),
        "color(srgb-linear 1 0.132868 0.318547)"
    );
    assert_eq!(
        computed("hsl(from hsl(120 50% 50%) h s l)"),
        "color(srgb 0.25 0.75 0.25)"
    );
    // `currentcolor` origins resolve at use time.
    let c = parse_color_str("rgb(from currentcolor b g r)").unwrap();
    assert!(c.uses_current_color());
    assert_eq!(
        computed("rgb(from currentcolor b g r)"),
        "color(srgb 0 0 1)"
    );
    // Commas and unknown keywords are invalid.
    assert!(parse_color_str("rgb(from red r, g, b)").is_none());
    assert!(parse_color_str("rgb(from red x g b)").is_none());
    assert!(parse_color_str("hsl(from red 10% s l)").is_none());
}

#[test]
fn color_mix() {
    assert_eq!(
        specified("color-mix(in oklab, red, blue)"),
        "color-mix(red, blue)"
    );
    assert_eq!(
        specified("color-mix(red 30%, blue)"),
        "color-mix(red 30%, blue 70%)"
    );
    assert_eq!(
        specified("color-mix(in xyz, red, blue)"),
        "color-mix(in xyz-d65, red, blue)"
    );
    assert_eq!(
        specified("color-mix(in lch longer hue, red, blue)"),
        "color-mix(in lch longer hue, red, blue)"
    );
    assert_eq!(
        specified("color-mix(in lch shorter hue, red, blue)"),
        "color-mix(in lch, red, blue)"
    );
    assert_eq!(
        specified("color-mix(red, blue, lime)"),
        "color-mix(red, blue, lime)"
    );
    assert!(parse_color_str("color-mix(in srgb longer hue, red, blue)").is_none());
    assert!(parse_color_str("color-mix(in srgb, red 120%, blue)").is_none());
    assert!(parse_color_str("color-mix(in srgb, red -1%, blue)").is_none());

    assert_eq!(
        computed("color-mix(in srgb, red, blue)"),
        "color(srgb 0.5 0 0.5)"
    );
    assert_eq!(computed("color-mix(in srgb, red)"), "color(srgb 1 0 0)");
    assert_eq!(
        computed("color-mix(in srgb, red 25%, blue 25%)"),
        "color(srgb 0.5 0 0.5 / 0.5)"
    );
    assert_eq!(
        computed("color-mix(in srgb, red 0%, blue 0%)"),
        "color(srgb 0.5 0 0.5 / 0)"
    );
    assert_eq!(
        computed("color-mix(in srgb, red, lime, blue)"),
        "color(srgb 0.333333 0.333333 0.333333)"
    );
    // Missing components take the other colour's.
    assert_eq!(
        computed("color-mix(in srgb, color(srgb none 0.5 0), color(srgb 1 none 0))"),
        "color(srgb 1 0.5 0)"
    );
    // Premultiplied alpha.
    assert_eq!(
        computed("color-mix(in srgb, rgb(255 0 0 / 0.5), rgb(0 0 255))"),
        "color(srgb 0.333333 0 0.666667 / 0.75)"
    );
    // Hue interpolation methods.
    assert_eq!(
        computed("color-mix(in hsl, hsl(10 50% 50%), hsl(350 50% 50%))"),
        "color(srgb 0.75 0.25 0.25)"
    );
    assert_eq!(
        computed("color-mix(in lch increasing hue, lch(50 50 350), lch(50 50 10))"),
        "lch(50 50 0)"
    );
    assert_eq!(
        computed("color-mix(in lch decreasing hue, lch(50 50 10), lch(50 50 350))"),
        "lch(50 50 0)"
    );
    assert_eq!(
        computed("color-mix(in lch longer hue, lch(50 50 10), lch(50 50 30))"),
        "lch(50 50 200)"
    );
}

#[test]
fn computed_serialization() {
    assert_eq!(computed("hwb(120 30% 50%)"), "rgb(77, 128, 77)");
    assert_eq!(computed("rgba(0, 0, 0, 0.5)"), "rgba(0, 0, 0, 0.5)");
    assert_eq!(computed("hsl(none 50% 50%)"), "hsl(none 50% 50%)");
    assert_eq!(
        computed("color(display-p3 1 0 0)"),
        "color(display-p3 1 0 0)"
    );
    assert_eq!(computed("oklch(0.5 0.1 none)"), "oklch(0.5 0.1 none)");
}

#[test]
fn conversions() {
    // `rec2020` has a pure 2.4 gamma.
    assert_eq!(
        computed("color(from color(rec2020 0.25 0.5 0.75) srgb r g b)"),
        "color(srgb -0.328686 0.491201 0.761852)"
    );
    // HWB hues of colours out of gamut are not turned by half a turn.
    assert_eq!(
        computed("hwb(from lch(none 20 180) h w b)"),
        computed("rgb(from lch(none 20 180) r g b)")
    );
    assert_eq!(
        computed("hwb(from lch(none 20 none) h w b)"),
        "hwb(none -5.952886% 86.90017%)"
    );
    // Achromatic colours convert without chroma, their hue missing.
    assert_eq!(
        computed("oklch(from lch(20 0.0015 180) l c h)"),
        "oklch(0.310345 0 none)"
    );
    assert_eq!(
        computed("hwb(from hsl(180 0.001% 50%) h w b)"),
        "hwb(none 50% 50%)"
    );
    assert_eq!(
        computed("color-mix(in hsl, lch(100% 0 0), blue)"),
        "color(srgb 0.625 0.625 0.875)"
    );
    // `alpha()`
    assert_eq!(computed("alpha(from red / 0.5)"), "color(srgb 1 0 0 / 0.5)");
    assert_eq!(
        computed("alpha(from rgba(255, 0, 0, 0.8) / calc(alpha + 0.1))"),
        "color(srgb 1 0 0 / 0.9)"
    );
    assert_eq!(
        specified("alpha(from currentcolor / calc(alpha * 0.5))"),
        "alpha(from currentcolor / calc(0.5 * alpha))"
    );
    assert!(parse_color_str("alpha(from red)").is_none());
    // Infinite channels serialize as `calc()`.
    assert_eq!(
        computed("lch(50 calc(infinity) 0)"),
        "lch(50 calc(infinity) 0)"
    );
}

#[test]
fn lengths_in_math_functions() {
    assert_eq!(
        specified("rgb(calc(50% + (sign(1em - 10px) * 10%)), 0%, 0%, 50%)"),
        "rgb(calc(50% + (10% * sign(1em - 10px))) 0 0 / 0.5)"
    );
    assert_eq!(
        specified("rgba(calc(50 + (sign(1em - 10px) * 10)) 400 -400 / 0.5)"),
        "rgb(calc(50 + (10 * sign(1em - 10px))) 255 0 / 0.5)"
    );
    assert_eq!(
        specified("hsla(calc(50deg + (sign(1em - 10px) * 10deg)) -100% 300% / 0.5)"),
        "hsl(calc(50deg + (10deg * sign(1em - 10px))) 0 300 / 0.5)"
    );
    assert_eq!(
        computed("rgb(calc(50% + (sign(1em - 10px) * 10%)), 0%, 0%, 50%)"),
        "rgba(153, 0, 0, 0.5)"
    );
    assert_eq!(
        computed("lab(60 30 50 / calc(50% + (sign(1em - 10px) * 10%)))"),
        "lab(60 30 50 / 0.6)"
    );
    assert!(parse_color_str("rgb(calc(1em) 0 0)").is_none());
    assert!(parse_color_str("hsl(calc(sign(50%) * 1deg) 82% 43%)").is_none());
}

#[test]
fn components_serialize_without_f32_residue() {
    assert_eq!(specified("hsl(none 33.33 0)"), "hsl(none 33.33% 0%)");
    assert_eq!(computed("hwb(190.7 55 none)"), "hwb(190.7 55% none)");
    assert_eq!(computed("lab(42.1 -12.3 7.7)"), "lab(42.1 -12.3 7.7)");
}

#[test]
fn device_cmyk_computes_to_itself() {
    let c = parse_color_str("device-cmyk(0 81% 81% 30%)").unwrap();
    assert_eq!(c.to_css_string(), "device-cmyk(0 0.81 0.81 0.3)");
    assert_eq!(c.to_specified_css(), "device-cmyk(0 0.81 0.81 0.3)");
}
