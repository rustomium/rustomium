//! `<color>` parsing, conversion and serialization.
//!
//! <https://www.w3.org/TR/css-color-4/> and
//! <https://drafts.csswg.org/css-color-5/> (`color-mix()`, relative colour
//! syntax, `light-dark()`, `contrast-color()`, `device-cmyk()`).
//!
//! A [`SpecifiedColor`] keeps what serializing the specified value needs
//! (keywords, `calc()` in channels, relative colours and `color-mix()`
//! as written); [`SpecifiedColor::resolve`] gives the computed
//! [`AbsoluteColor`] (colour space kept, `none` components kept where CSS
//! Color 4 keeps them), and [`SpecifiedColor::to_rgba`] the clipped sRGB
//! [`Rgba`] used for rendering.

pub mod calc;
mod convert;
mod mix;

use rustomium_css_parser::{ComponentValue, Function, Token, parse_component_values};

use crate::computed::{ColorScheme, HueInterpolation, Rgba};
use crate::input::{Input, split_commas};
use crate::values::{Context, angle_to_deg};

use convert::{convert_missing, from_xyz, hsl_to_rgb, to_xyz};
pub use mix::interpolate_oklab;

/// A colour space of an absolute colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSpace {
    /// sRGB from a legacy syntax (`#hex`, names, `rgb()`), components in
    /// `0..=1`; serializes as `rgb()`.
    LegacySrgb,
    /// `hsl()` without `none`: `[h, s, l]`, saturation and lightness in
    /// `0..=100`; serializes as `rgb()`.
    LegacyHsl,
    /// `hwb()` without `none`: `[h, w, b]`, whiteness and blackness in
    /// `0..=100`; serializes as `rgb()`.
    LegacyHwb,
    /// `color(srgb …)`
    Srgb,
    /// `color(srgb-linear …)`
    SrgbLinear,
    /// `color(display-p3 …)`
    DisplayP3,
    /// `color(display-p3-linear …)`
    DisplayP3Linear,
    /// `color(a98-rgb …)`
    A98Rgb,
    /// `color(prophoto-rgb …)`
    ProphotoRgb,
    /// `color(rec2020 …)`
    Rec2020,
    /// `color(xyz-d50 …)`
    XyzD50,
    /// `color(xyz-d65 …)` / `color(xyz …)`
    XyzD65,
    /// `lab()`
    Lab,
    /// `lch()`
    Lch,
    /// `oklab()`
    Oklab,
    /// `oklch()`
    Oklch,
    /// HSL as a modern colour (with `none`, or the result of a mix or a
    /// relative colour): like [`ColorSpace::LegacyHsl`].
    Hsl,
    /// HWB as a modern colour: like [`ColorSpace::LegacyHwb`].
    Hwb,
}

impl ColorSpace {
    fn from_color_fn_name(name: &str) -> Option<ColorSpace> {
        Some(match name.to_ascii_lowercase().as_str() {
            "srgb" => ColorSpace::Srgb,
            "srgb-linear" => ColorSpace::SrgbLinear,
            "display-p3" => ColorSpace::DisplayP3,
            "display-p3-linear" => ColorSpace::DisplayP3Linear,
            "a98-rgb" => ColorSpace::A98Rgb,
            "prophoto-rgb" => ColorSpace::ProphotoRgb,
            "rec2020" => ColorSpace::Rec2020,
            "xyz-d50" => ColorSpace::XyzD50,
            "xyz-d65" | "xyz" => ColorSpace::XyzD65,
            _ => return None,
        })
    }

    /// The space of `color-mix(in <name>, …)`.
    fn from_mix_name(name: &str) -> Option<ColorSpace> {
        Some(match name.to_ascii_lowercase().as_str() {
            "lab" => ColorSpace::Lab,
            "lch" => ColorSpace::Lch,
            "oklab" => ColorSpace::Oklab,
            "oklch" => ColorSpace::Oklch,
            "hsl" => ColorSpace::Hsl,
            "hwb" => ColorSpace::Hwb,
            other => return ColorSpace::from_color_fn_name(other),
        })
    }

    fn color_fn_name(self) -> &'static str {
        match self {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => "srgb",
            ColorSpace::SrgbLinear => "srgb-linear",
            ColorSpace::DisplayP3 => "display-p3",
            ColorSpace::DisplayP3Linear => "display-p3-linear",
            ColorSpace::A98Rgb => "a98-rgb",
            ColorSpace::ProphotoRgb => "prophoto-rgb",
            ColorSpace::Rec2020 => "rec2020",
            ColorSpace::XyzD50 => "xyz-d50",
            ColorSpace::XyzD65 => "xyz-d65",
            ColorSpace::Lab => "lab",
            ColorSpace::Lch => "lch",
            ColorSpace::Oklab => "oklab",
            ColorSpace::Oklch => "oklch",
            ColorSpace::LegacyHsl | ColorSpace::Hsl => "hsl",
            ColorSpace::LegacyHwb | ColorSpace::Hwb => "hwb",
        }
    }

    /// Whether colours of this space serialize with the legacy `rgb()`
    /// syntax.
    pub fn is_legacy(self) -> bool {
        matches!(
            self,
            ColorSpace::LegacySrgb | ColorSpace::LegacyHsl | ColorSpace::LegacyHwb
        )
    }

    /// The index of the hue component of a polar space.
    fn hue_index(self) -> Option<usize> {
        match self {
            ColorSpace::Lch | ColorSpace::Oklch => Some(2),
            ColorSpace::Hsl | ColorSpace::Hwb | ColorSpace::LegacyHsl | ColorSpace::LegacyHwb => {
                Some(0)
            }
            _ => None,
        }
    }
}

/// An absolute colour: a space, three components (`None` = `none`) and alpha.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbsoluteColor {
    /// The colour space.
    pub space: ColorSpace,
    /// Components in the space's natural ranges.
    pub components: [Option<f32>; 3],
    /// Alpha in `0..=1` (`None` = `none`).
    pub alpha: Option<f32>,
}

impl AbsoluteColor {
    /// An opaque or translucent legacy sRGB colour from 0–1 components.
    pub fn srgb(r: f32, g: f32, b: f32, a: f32) -> Self {
        AbsoluteColor {
            space: ColorSpace::LegacySrgb,
            components: [Some(r), Some(g), Some(b)],
            alpha: Some(a),
        }
    }

    /// The legacy sRGB colour of a computed [`Rgba`].
    pub fn from_rgba(c: Rgba) -> Self {
        AbsoluteColor::srgb(c.r, c.g, c.b, c.a)
    }

    /// Converts to sRGB, clipped to gamut.
    pub fn to_rgba(&self) -> Rgba {
        let [r, g, b] = self.to_srgb_unclipped();
        let clip = |v: f64| {
            if v.is_nan() {
                0.0
            } else {
                v.clamp(0.0, 1.0) as f32
            }
        };
        Rgba {
            r: clip(r),
            g: clip(g),
            b: clip(b),
            a: clip(f64::from(self.alpha.unwrap_or(0.0))),
        }
    }

    fn comps(&self) -> [f64; 3] {
        self.components
            .map(|c| f64::from(c.unwrap_or(0.0)))
            .map(|v| if v.is_nan() { 0.0 } else { v })
    }

    fn comps_opt(&self) -> [Option<f64>; 3] {
        self.components.map(|c| c.map(f64::from))
    }

    /// Converts to (unclipped) gamma-encoded sRGB.
    pub fn to_srgb_unclipped(&self) -> [f64; 3] {
        let c = self.comps();
        match self.space {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => c,
            ColorSpace::LegacyHsl | ColorSpace::Hsl => convert::hsl_pct_to_rgb(c),
            ColorSpace::LegacyHwb | ColorSpace::Hwb => convert::hwb_pct_to_rgb(c),
            _ => from_xyz(ColorSpace::Srgb, self.to_xyz_d65()),
        }
    }

    /// Converts to CIE XYZ (D65).
    pub fn to_xyz_d65(&self) -> [f64; 3] {
        to_xyz(self.space, self.comps())
    }

    /// Converts this colour into `space` (components never `none`).
    pub fn convert(&self, space: ColorSpace) -> AbsoluteColor {
        if space == self.space {
            return *self;
        }
        let c = from_xyz(space, self.to_xyz_d65());
        AbsoluteColor {
            space,
            components: c.map(|v| Some(if v.is_nan() { 0.0 } else { v as f32 })),
            alpha: self.alpha,
        }
    }

    /// Converts this colour into `space` as interpolation and relative
    /// colours do: missing components carry forward to analogous ones and
    /// powerless hues become missing (CSS Color 4 §12.2, §4.4).
    pub fn convert_missing(&self, space: ColorSpace) -> AbsoluteColor {
        let c = convert_missing(self.space, self.comps_opt(), space);
        AbsoluteColor {
            space,
            components: c.map(|v| v.map(|v| v as f32)),
            alpha: self.alpha,
        }
    }
}

/// A system colour keyword (CSS Color 4 §6.2), resolved for light schemes.
const SYSTEM_COLORS: &[(&str, u32)] = &[
    ("accentcolor", 0x0075ff),
    ("accentcolortext", 0xffffff),
    ("activeborder", 0x767676),
    ("activecaption", 0xefefef),
    ("activetext", 0xff0000),
    ("appworkspace", 0xefefef),
    ("background", 0xffffff),
    ("buttonborder", 0x767676),
    ("buttonface", 0xefefef),
    ("buttonhighlight", 0xefefef),
    ("buttonshadow", 0x767676),
    ("buttontext", 0x000000),
    ("canvas", 0xffffff),
    ("canvastext", 0x000000),
    ("captiontext", 0x000000),
    ("field", 0xffffff),
    ("fieldtext", 0x000000),
    ("graytext", 0x6d6d6d),
    ("highlight", 0x0075ff),
    ("highlighttext", 0xffffff),
    ("inactiveborder", 0x767676),
    ("inactivecaption", 0xefefef),
    ("inactivecaptiontext", 0x6d6d6d),
    ("infobackground", 0xefefef),
    ("infotext", 0x000000),
    ("linktext", 0x0000ee),
    ("mark", 0xffff00),
    ("marktext", 0x000000),
    ("menu", 0xefefef),
    ("menutext", 0x000000),
    ("scrollbar", 0xefefef),
    ("selecteditem", 0x0075ff),
    ("selecteditemtext", 0xffffff),
    ("threeddarkshadow", 0x767676),
    ("threedface", 0xefefef),
    ("threedhighlight", 0x767676),
    ("threedlightshadow", 0xefefef),
    ("threedshadow", 0x767676),
    ("visitedtext", 0x551a8b),
    ("window", 0xffffff),
    ("windowframe", 0x767676),
    ("windowtext", 0x000000),
];

/// A specified `<color>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedColor {
    /// An absolute colour.
    Absolute(AbsoluteColor),
    /// A named or system colour keyword (or `transparent`), lowercase.
    Named {
        /// The keyword.
        name: &'static str,
        /// Its colour.
        color: AbsoluteColor,
    },
    /// `currentcolor`.
    CurrentColor,
    /// `light-dark(light, dark)`.
    LightDark(Box<SpecifiedColor>, Box<SpecifiedColor>),
    /// `color-mix()`.
    Mix(Box<ColorMix>),
    /// A colour function kept as written: a relative colour, or channels
    /// with math functions.
    Function(Box<ColorFunction>),
    /// `contrast-color(color)`: white or black, whichever contrasts more.
    Contrast(Box<SpecifiedColor>),
    /// `device-cmyk()` or `color(--custom …)`: kept for serialization,
    /// converted naively (custom spaces render as black).
    Other {
        /// `device-cmyk` or the custom space name.
        space: Box<str>,
        /// Components.
        components: Vec<f32>,
        /// Alpha.
        alpha: f32,
    },
}

/// A percentage of a `color-mix()` item.
#[derive(Debug, Clone, PartialEq)]
pub enum MixPercentage {
    /// A percentage (`50%` is `50.0`).
    Value(f32),
    /// A math function resolving to a percentage.
    Calc(Box<calc::Node>),
}

/// A `color-mix()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorMix {
    /// The interpolation space (`oklab` when not given).
    pub space: ColorSpace,
    /// The hue interpolation method.
    pub hue: HueInterpolation,
    /// The colours and their percentages.
    pub items: Vec<(SpecifiedColor, Option<MixPercentage>)>,
}

/// A channel of a colour function as written.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelValue {
    /// `none`
    None,
    /// A number.
    Number(f32),
    /// A percentage.
    Percentage(f32),
    /// An angle in degrees.
    Angle(f32),
    /// A channel keyword of a relative colour (`r`, `l`, `alpha`, …): its
    /// index (3 is `alpha`).
    Keyword(u8),
    /// A math function.
    Calc(Box<calc::Node>),
}

/// The function of a [`ColorFunction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    /// `rgb()` / `rgba()`
    Rgb,
    /// `hsl()` / `hsla()`
    Hsl,
    /// `hwb()`
    Hwb,
    /// `lab()`
    Lab,
    /// `lch()`
    Lch,
    /// `oklab()`
    Oklab,
    /// `oklch()`
    Oklch,
    /// `color()` with a predefined space.
    Color(ColorSpace),
    /// `alpha(from <color> / <alpha>)`: the origin with another alpha.
    Alpha,
}

impl FunctionKind {
    fn from_name(name: &str) -> Option<FunctionKind> {
        Some(match name {
            "rgb" | "rgba" => FunctionKind::Rgb,
            "hsl" | "hsla" => FunctionKind::Hsl,
            "hwb" => FunctionKind::Hwb,
            "lab" => FunctionKind::Lab,
            "lch" => FunctionKind::Lch,
            "oklab" => FunctionKind::Oklab,
            "oklch" => FunctionKind::Oklch,
            _ => return None,
        })
    }

    /// The space the channels are in.
    fn space(self) -> ColorSpace {
        match self {
            FunctionKind::Rgb => ColorSpace::Srgb,
            FunctionKind::Hsl => ColorSpace::Hsl,
            FunctionKind::Hwb => ColorSpace::Hwb,
            FunctionKind::Lab => ColorSpace::Lab,
            FunctionKind::Lch => ColorSpace::Lch,
            FunctionKind::Oklab => ColorSpace::Oklab,
            FunctionKind::Oklch => ColorSpace::Oklch,
            FunctionKind::Color(s) => s,
            FunctionKind::Alpha => ColorSpace::Srgb,
        }
    }

    fn name(self) -> &'static str {
        match self {
            FunctionKind::Rgb => "rgb",
            FunctionKind::Color(_) => "color",
            FunctionKind::Alpha => "alpha",
            k => k.space().color_fn_name(),
        }
    }

    /// The channel keywords (and `alpha`).
    fn keywords(self) -> [&'static str; 4] {
        match self {
            FunctionKind::Rgb => ["r", "g", "b", "alpha"],
            FunctionKind::Hsl => ["h", "s", "l", "alpha"],
            FunctionKind::Hwb => ["h", "w", "b", "alpha"],
            FunctionKind::Lab | FunctionKind::Oklab => ["l", "a", "b", "alpha"],
            FunctionKind::Lch | FunctionKind::Oklch => ["l", "c", "h", "alpha"],
            FunctionKind::Color(ColorSpace::XyzD50 | ColorSpace::XyzD65) => {
                ["x", "y", "z", "alpha"]
            }
            FunctionKind::Color(_) => ["r", "g", "b", "alpha"],
            FunctionKind::Alpha => ["", "", "", "alpha"],
        }
    }

    /// Whether channel `i` is a hue (takes angles).
    fn is_hue(self, i: usize) -> bool {
        match self {
            FunctionKind::Hsl | FunctionKind::Hwb => i == 0,
            FunctionKind::Lch | FunctionKind::Oklch => i == 2,
            _ => false,
        }
    }

    /// What 100% of channel `i` is (in the channel's units).
    fn percent_scale(self, i: usize) -> f64 {
        match (self, i) {
            (_, 3) => 1.0,
            (FunctionKind::Rgb, _) => 255.0,
            (FunctionKind::Hsl | FunctionKind::Hwb, _) => 100.0,
            (FunctionKind::Lab, 0) | (FunctionKind::Lch, 0) => 100.0,
            (FunctionKind::Lab, _) => 125.0,
            (FunctionKind::Lch, _) => 150.0,
            (FunctionKind::Oklab, 0) | (FunctionKind::Oklch, 0) => 1.0,
            (FunctionKind::Oklab | FunctionKind::Oklch, _) => 0.4,
            (FunctionKind::Color(_) | FunctionKind::Alpha, _) => 1.0,
        }
    }
}

/// A colour function kept as written (see [`SpecifiedColor::Function`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ColorFunction {
    /// The function.
    pub kind: FunctionKind,
    /// The origin colour of a relative colour.
    pub origin: Option<SpecifiedColor>,
    /// The three channels.
    pub channels: [ChannelValue; 3],
    /// The alpha channel (`None` when omitted).
    pub alpha: Option<ChannelValue>,
}

impl ColorFunction {
    /// The colour, given the origin's (resolved) colour.
    fn compute(&self, origin: Option<&AbsoluteColor>, lengths: &Context) -> AbsoluteColor {
        if self.kind == FunctionKind::Alpha {
            let o = origin
                .copied()
                .unwrap_or(AbsoluteColor::srgb(0.0, 0.0, 0.0, 0.0));
            let mut c = if o.space.is_legacy() {
                o.convert(ColorSpace::Srgb)
            } else {
                o
            };
            let kws = [None, None, None, o.alpha.map(f64::from)];
            c.alpha = match &self.alpha {
                None => kws[3],
                Some(ChannelValue::None) => None,
                Some(ChannelValue::Number(n)) => Some(f64::from(*n)),
                Some(ChannelValue::Percentage(p)) => Some(f64::from(*p) / 100.0),
                Some(ChannelValue::Keyword(_)) => kws[3],
                Some(ChannelValue::Calc(n)) => {
                    Some(if n.ty() == Some(calc::CalcType::Percentage) {
                        n.eval_in(&kws, lengths) / 100.0
                    } else {
                        n.eval_in(&kws, lengths)
                    })
                }
                Some(ChannelValue::Angle(_)) => Some(0.0),
            }
            .map(|a| if a.is_nan() { 0.0 } else { a.clamp(0.0, 1.0) } as f32);
            return c;
        }
        let space = self.kind.space();
        // The channel keywords' values, in the channels' units.
        let mut kws = [None; 4];
        if let Some(o) = origin {
            let c = o.convert_missing(space);
            for (kw, comp) in kws.iter_mut().zip(c.components) {
                *kw = comp.map(|v| {
                    let v = f64::from(v);
                    if self.kind == FunctionKind::Rgb {
                        v * 255.0
                    } else {
                        v
                    }
                });
            }
            kws[3] = o.alpha.map(f64::from);
        }
        let channel = |v: &ChannelValue, i: usize| -> Option<f64> {
            let scale = self.kind.percent_scale(i);
            let v = match v {
                ChannelValue::None => return None,
                ChannelValue::Number(n) | ChannelValue::Angle(n) => f64::from(*n),
                ChannelValue::Percentage(p) => f64::from(*p) / 100.0 * scale,
                ChannelValue::Keyword(k) => kws[usize::from(*k)]?,
                ChannelValue::Calc(node) => {
                    let v = node.eval_in(&kws, lengths);
                    if node.ty() == Some(calc::CalcType::Percentage) {
                        v / 100.0 * scale
                    } else {
                        v
                    }
                }
            };
            Some(if v.is_nan() { 0.0 } else { v })
        };
        let mut c = [None; 3];
        for (i, out) in c.iter_mut().enumerate() {
            *out = channel(&self.channels[i], i);
        }
        let alpha = match &self.alpha {
            None if origin.is_some() => kws[3],
            None => Some(1.0),
            Some(a) => channel(a, 3),
        }
        .map(|a| a.clamp(0.0, 1.0));
        let relative = origin.is_some();
        let hue = |v: Option<f64>| {
            v.map(|h| {
                if h.is_finite() {
                    h.rem_euclid(360.0)
                } else {
                    0.0
                }
            })
        };
        let (space, comps) = match self.kind {
            FunctionKind::Rgb => {
                let mut v = c.map(|v| v.map(|v| v / 255.0));
                if !relative {
                    v = v.map(|v| v.map(|v| v.clamp(0.0, 1.0)));
                }
                let legacy = !relative && v.iter().all(Option::is_some) && alpha.is_some();
                let space = if legacy {
                    ColorSpace::LegacySrgb
                } else {
                    ColorSpace::Srgb
                };
                (space, v)
            }
            FunctionKind::Hsl | FunctionKind::Hwb => {
                let mut v = [hue(c[0]), c[1], c[2]];
                // (Whiteness and blackness are not clamped: computed values
                // out of gamut round-trip.)
                if !relative && self.kind == FunctionKind::Hsl {
                    v[1] = v[1].map(|s| s.max(0.0));
                }
                let legacy = !relative && v.iter().all(Option::is_some) && alpha.is_some();
                let space = match (self.kind, legacy) {
                    (FunctionKind::Hsl, true) => ColorSpace::LegacyHsl,
                    (FunctionKind::Hsl, false) => ColorSpace::Hsl,
                    (_, true) => ColorSpace::LegacyHwb,
                    (_, false) => ColorSpace::Hwb,
                };
                (space, v)
            }
            FunctionKind::Lab | FunctionKind::Oklab => {
                let max = if self.kind == FunctionKind::Lab {
                    100.0
                } else {
                    1.0
                };
                (space, [c[0].map(|l| l.clamp(0.0, max)), c[1], c[2]])
            }
            FunctionKind::Lch | FunctionKind::Oklch => {
                let max = if self.kind == FunctionKind::Lch {
                    100.0
                } else {
                    1.0
                };
                (
                    space,
                    [
                        c[0].map(|l| l.clamp(0.0, max)),
                        c[1].map(|c| c.max(0.0)),
                        hue(c[2]),
                    ],
                )
            }
            FunctionKind::Color(_) | FunctionKind::Alpha => (space, c),
        };
        AbsoluteColor {
            space,
            components: comps.map(|v| v.map(|v| v as f32)),
            alpha: alpha.map(|a| a as f32),
        }
    }

    fn serialize(&self, out: &mut String) {
        let kws = self.kind.keywords();
        out.push_str(self.kind.name());
        out.push('(');
        if let Some(origin) = &self.origin {
            out.push_str("from ");
            origin.write_specified(out);
            if self.kind == FunctionKind::Alpha {
                if let Some(a) = &self.alpha {
                    out.push_str(" / ");
                    match a {
                        ChannelValue::None => out.push_str("none"),
                        ChannelValue::Number(n) => out.push_str(&num(*n)),
                        ChannelValue::Percentage(p) => {
                            out.push_str(&num(*p));
                            out.push('%');
                        }
                        ChannelValue::Keyword(_) => out.push_str("alpha"),
                        ChannelValue::Calc(n) => out.push_str(&n.to_css(&kws)),
                        ChannelValue::Angle(a) => out.push_str(&num(*a)),
                    }
                }
                out.push(')');
                return;
            }
            out.push(' ');
            if let FunctionKind::Color(s) = self.kind {
                out.push_str(s.color_fn_name());
                out.push(' ');
            }
            let write = |v: &ChannelValue, out: &mut String| match v {
                ChannelValue::None => out.push_str("none"),
                ChannelValue::Number(n) => out.push_str(&num(*n)),
                ChannelValue::Percentage(p) => {
                    out.push_str(&num(*p));
                    out.push('%');
                }
                ChannelValue::Angle(a) => {
                    out.push_str(&num(*a));
                    out.push_str("deg");
                }
                ChannelValue::Keyword(k) => out.push_str(kws[usize::from(*k)]),
                ChannelValue::Calc(n) => out.push_str(&n.to_css(&kws)),
            };
            for (i, c) in self.channels.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write(c, out);
            }
            if let Some(a) = &self.alpha {
                out.push_str(" / ");
                write(a, out);
            }
            out.push(')');
            return;
        }
        // Channels with math functions as simplified, others resolved.
        let c = self.compute(None, &Context::default());
        if let FunctionKind::Color(s) = self.kind {
            out.push_str(s.color_fn_name());
            out.push(' ');
        }
        for (i, ch) in self.channels.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            match ch {
                ChannelValue::Calc(n) => out.push_str(&n.to_css(&kws)),
                _ if self.kind == FunctionKind::Rgb => {
                    out.push_str(&opt_num(c.components[i].map(|v| v * 255.0)));
                }
                _ => out.push_str(&opt_num(c.components[i])),
            }
        }
        match &self.alpha {
            Some(ChannelValue::Calc(n)) => {
                out.push_str(" / ");
                out.push_str(&n.to_css(&kws));
            }
            _ => push_alpha(out, c.alpha),
        }
        out.push(')');
    }
}

/// What resolving a colour needs: the current colour and colour scheme.
#[derive(Debug, Clone, Copy)]
pub struct ResolveContext {
    /// The value of `currentcolor`.
    pub current: AbsoluteColor,
    /// The used colour scheme (for `light-dark()` and system colours).
    pub scheme: ColorScheme,
    /// What lengths in math functions resolve against.
    pub lengths: Context,
}

impl SpecifiedColor {
    /// Whether the colour depends on `currentcolor`.
    pub fn uses_current_color(&self) -> bool {
        match self {
            SpecifiedColor::CurrentColor => true,
            SpecifiedColor::LightDark(a, b) => a.uses_current_color() || b.uses_current_color(),
            SpecifiedColor::Mix(m) => m.items.iter().any(|(c, _)| c.uses_current_color()),
            SpecifiedColor::Function(f) => f.origin.as_ref().is_some_and(Self::uses_current_color),
            SpecifiedColor::Contrast(c) => c.uses_current_color(),
            SpecifiedColor::Absolute(_)
            | SpecifiedColor::Named { .. }
            | SpecifiedColor::Other { .. } => false,
        }
    }

    /// Opaque black.
    pub const BLACK: SpecifiedColor = SpecifiedColor::Absolute(AbsoluteColor {
        space: ColorSpace::LegacySrgb,
        components: [Some(0.0), Some(0.0), Some(0.0)],
        alpha: Some(1.0),
    });

    /// Transparent.
    pub const TRANSPARENT: SpecifiedColor = SpecifiedColor::Absolute(AbsoluteColor {
        space: ColorSpace::LegacySrgb,
        components: [Some(0.0), Some(0.0), Some(0.0)],
        alpha: Some(0.0),
    });

    /// Whether the colour is a legacy sRGB colour (or `currentcolor`), as
    /// gradients' default interpolation asks.
    pub fn is_legacy(&self) -> bool {
        match self {
            SpecifiedColor::Absolute(a) | SpecifiedColor::Named { color: a, .. } => {
                a.space.is_legacy()
            }
            SpecifiedColor::CurrentColor => true,
            SpecifiedColor::LightDark(a, b) => a.is_legacy() && b.is_legacy(),
            _ => false,
        }
    }

    /// The computed colour.
    pub fn resolve(&self, cx: &ResolveContext) -> AbsoluteColor {
        match self {
            SpecifiedColor::Absolute(c) | SpecifiedColor::Named { color: c, .. } => *c,
            SpecifiedColor::CurrentColor => cx.current,
            SpecifiedColor::LightDark(l, d) => match cx.scheme {
                ColorScheme::Light => l.resolve(cx),
                ColorScheme::Dark => d.resolve(cx),
            },
            SpecifiedColor::Mix(m) => mix::resolve(m, cx),
            SpecifiedColor::Function(f) => {
                let origin = f.origin.as_ref().map(|o| o.resolve(cx));
                f.compute(origin.as_ref(), &cx.lengths)
            }
            SpecifiedColor::Contrast(c) => {
                // WCAG 2.1 contrast against white and black.
                let c = c.resolve(cx).to_rgba();
                let lin = |v: f32| {
                    if v <= 0.04045 {
                        v / 12.92
                    } else {
                        ((v + 0.055) / 1.055).powf(2.4)
                    }
                };
                let l = 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
                AbsoluteColor::from_rgba(if 1.05 / (l + 0.05) >= (l + 0.05) / 0.05 {
                    Rgba::WHITE
                } else {
                    Rgba::BLACK
                })
            }
            SpecifiedColor::Other {
                space,
                components,
                alpha,
            } => {
                if &**space == "device-cmyk" && components.len() == 4 {
                    let k = components[3];
                    let ch = |c: f32| 1.0 - (c * (1.0 - k) + k).min(1.0);
                    AbsoluteColor::srgb(
                        ch(components[0]),
                        ch(components[1]),
                        ch(components[2]),
                        *alpha,
                    )
                } else {
                    AbsoluteColor::srgb(0.0, 0.0, 0.0, *alpha)
                }
            }
        }
    }

    /// Resolves to sRGB given the current colour and colour scheme.
    pub fn to_rgba(&self, current: Rgba, scheme: ColorScheme) -> Rgba {
        match self {
            SpecifiedColor::Absolute(c) | SpecifiedColor::Named { color: c, .. } => c.to_rgba(),
            SpecifiedColor::CurrentColor => current,
            _ => self
                .resolve(&ResolveContext {
                    current: AbsoluteColor::from_rgba(current),
                    scheme,
                    lengths: Context::default(),
                })
                .to_rgba(),
        }
    }

    /// Serializes the computed value when it does not depend on
    /// `currentcolor` (and the specified value otherwise), as registered
    /// custom properties of syntax `<color>` do.
    pub fn to_css_string(&self) -> String {
        // device-cmyk() and custom colour spaces compute to themselves (CSS
        // Color 5 §10.3, §11.4).
        if self.uses_current_color() || matches!(self, SpecifiedColor::Other { .. }) {
            return self.to_specified_css();
        }
        let c = self.resolve(&ResolveContext {
            current: AbsoluteColor::srgb(0.0, 0.0, 0.0, 1.0),
            scheme: ColorScheme::Light,
            lengths: Context::default(),
        });
        serialize_computed(&c)
    }

    /// Like [`to_css_string`](Self::to_css_string), but legacy sRGB colours
    /// are written as `color(srgb …)`.
    pub fn to_css_string_modern(&self) -> String {
        if self.uses_current_color() || matches!(self, SpecifiedColor::Other { .. }) {
            return self.to_specified_css();
        }
        let c = self.resolve(&ResolveContext {
            current: AbsoluteColor::srgb(0.0, 0.0, 0.0, 1.0),
            scheme: ColorScheme::Light,
            lengths: Context::default(),
        });
        if c.space.is_legacy() {
            serialize_computed(&c.convert(ColorSpace::Srgb))
        } else {
            serialize_computed(&c)
        }
    }

    /// Serializes the specified value (CSS Color 4 §15, CSS Color 5 §11).
    pub fn to_specified_css(&self) -> String {
        let mut s = String::new();
        self.write_specified(&mut s);
        s
    }

    fn write_specified(&self, out: &mut String) {
        match self {
            SpecifiedColor::Absolute(c) => out.push_str(&serialize_computed(c)),
            SpecifiedColor::Named { name, .. } => out.push_str(name),
            SpecifiedColor::CurrentColor => out.push_str("currentcolor"),
            SpecifiedColor::LightDark(l, d) => {
                out.push_str("light-dark(");
                l.write_specified(out);
                out.push_str(", ");
                d.write_specified(out);
                out.push(')');
            }
            SpecifiedColor::Mix(m) => mix::serialize(m, out),
            SpecifiedColor::Function(f) => f.serialize(out),
            SpecifiedColor::Contrast(c) => {
                out.push_str("contrast-color(");
                c.write_specified(out);
                out.push(')');
            }
            SpecifiedColor::Other {
                space,
                components,
                alpha,
            } => {
                if &**space == "device-cmyk" {
                    out.push_str("device-cmyk(");
                } else {
                    out.push_str("color(");
                    out.push_str(space);
                    out.push(' ');
                }
                for (i, c) in components.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push_str(&num(*c));
                }
                push_alpha(out, Some(*alpha));
                out.push(')');
            }
        }
    }
}

/// Formats a number for serialization (at most six decimals).
///
/// Components are kept as `f32`; widening one to `f64` directly would write
/// its binary residue (`33.33` would become `33.330002`), so it goes through
/// the shortest decimal that round-trips the `f32` first.
fn num(v: f32) -> String {
    let wide = v.to_string().parse::<f64>().unwrap_or(f64::from(v));
    if v.is_finite() {
        calc::number(wide)
    } else {
        format!("calc({})", calc::number(wide))
    }
}

fn opt_num(v: Option<f32>) -> String {
    v.map_or_else(|| "none".to_owned(), num)
}

fn pct(v: Option<f32>) -> String {
    v.map_or_else(|| "none".to_owned(), |v| format!("{}%", num(v)))
}

/// Writes ` / alpha` unless alpha is 1 (without the closing parenthesis).
fn push_alpha(s: &mut String, alpha: Option<f32>) {
    match alpha {
        Some(a) if a >= 1.0 => {}
        a => {
            s.push_str(" / ");
            s.push_str(&opt_num(a));
        }
    }
}

/// The alpha of a legacy `rgba()`: two decimals when they give the same
/// 8-bit value, else three (CSS Color 4 §15.2).
fn legacy_alpha(a: f32) -> String {
    let a = f64::from(a.clamp(0.0, 1.0));
    let a8 = (a * 255.0).round();
    let two = (a * 100.0).round() / 100.0;
    if (two * 255.0).round() == a8 {
        calc::number(two)
    } else {
        calc::number((a * 1000.0).round() / 1000.0)
    }
}

/// Serializes a computed colour (CSS Color 4 §15.2): legacy colours as
/// `rgb()`/`rgba()`, HSL and HWB results as `color(srgb …)` unless they
/// have missing components, others in their own function.
pub fn serialize_computed(c: &AbsoluteColor) -> String {
    let alpha = c.alpha;
    match c.space {
        ColorSpace::LegacySrgb | ColorSpace::LegacyHsl | ColorSpace::LegacyHwb => {
            let [r, g, b] = c.to_srgb_unclipped();
            // (Rounded as `f32`, as the components are kept: `hwb(120 30%
            // 50%)` has a green of 127.5.)
            let ch = |v: f64| ((v.clamp(0.0, 1.0) as f32) * 255.0).round() as u8;
            match alpha {
                Some(a) if a >= 1.0 => format!("rgb({}, {}, {})", ch(r), ch(g), ch(b)),
                a => format!(
                    "rgba({}, {}, {}, {})",
                    ch(r),
                    ch(g),
                    ch(b),
                    legacy_alpha(a.unwrap_or(0.0))
                ),
            }
        }
        ColorSpace::Hsl | ColorSpace::Hwb => {
            if c.components.iter().all(Option::is_some) && alpha.is_some() {
                return serialize_computed(&c.convert(ColorSpace::Srgb));
            }
            let [h, x, y] = c.components;
            let mut s = format!(
                "{}({} {} {}",
                c.space.color_fn_name(),
                opt_num(h),
                pct(x),
                pct(y)
            );
            push_alpha(&mut s, alpha);
            s.push(')');
            s
        }
        ColorSpace::Lab | ColorSpace::Lch | ColorSpace::Oklab | ColorSpace::Oklch => {
            let [a, b, d] = c.components;
            let mut s = format!(
                "{}({} {} {}",
                c.space.color_fn_name(),
                opt_num(a),
                opt_num(b),
                opt_num(d)
            );
            push_alpha(&mut s, alpha);
            s.push(')');
            s
        }
        _ => {
            let [a, b, d] = c.components;
            let mut s = format!(
                "color({} {} {} {}",
                c.space.color_fn_name(),
                opt_num(a),
                opt_num(b),
                opt_num(d)
            );
            push_alpha(&mut s, alpha);
            s.push(')');
            s
        }
    }
}

/// The canonical specified value of a declaration of `property` whose
/// value is a single `<color>` (for `element.style`), or `None` when the
/// property is not a colour property or the value does not parse (has
/// `var()`, for example).
pub fn specified_color_value(property: &str, value: &str) -> Option<String> {
    const COLOR_PROPERTIES: &[&str] = &[
        "color",
        "background-color",
        "border-top-color",
        "border-right-color",
        "border-bottom-color",
        "border-left-color",
        "border-block-start-color",
        "border-block-end-color",
        "border-inline-start-color",
        "border-inline-end-color",
        "outline-color",
        "text-decoration-color",
        "text-emphasis-color",
        "caret-color",
        "-webkit-text-stroke-color",
        "column-rule-color",
        "flood-color",
        "lighting-color",
        "stop-color",
    ];
    if !COLOR_PROPERTIES.contains(&property) {
        return None;
    }
    Some(parse_color_str(value)?.to_specified_css())
}

/// Parses a colour from text (for tests and tools).
pub fn parse_color_str(text: &str) -> Option<SpecifiedColor> {
    let values = parse_component_values(text).output;
    let mut input = Input::new(&values);
    let c = parse_color(&mut input)?;
    input.is_exhausted().then_some(c)
}

/// Parses `<color>`.
pub fn parse_color(input: &mut Input<'_>) -> Option<SpecifiedColor> {
    input.try_parse(|i| parse_color_inner(i, 0))
}

fn parse_color_inner(input: &mut Input<'_>, depth: u32) -> Option<SpecifiedColor> {
    if depth > 16 {
        return None;
    }
    match input.next()? {
        ComponentValue::Token(Token::Hash { value, .. }, _) => parse_hex(value),
        ComponentValue::Token(Token::Ident(name), _) => parse_named(name),
        ComponentValue::Function(f) => parse_color_function(f, depth),
        _ => None,
    }
}

/// Parses the digits of a hex colour (`#` already removed).
pub fn parse_hex(value: &str) -> Option<SpecifiedColor> {
    if !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digits: Vec<u8> = value
        .bytes()
        .map(|b| (b as char).to_digit(16).unwrap_or(0) as u8)
        .collect();
    let (r, g, b, a) = match digits.len() {
        3 => (digits[0] * 17, digits[1] * 17, digits[2] * 17, 255),
        4 => (
            digits[0] * 17,
            digits[1] * 17,
            digits[2] * 17,
            digits[3] * 17,
        ),
        6 => (
            digits[0] * 16 + digits[1],
            digits[2] * 16 + digits[3],
            digits[4] * 16 + digits[5],
            255,
        ),
        8 => (
            digits[0] * 16 + digits[1],
            digits[2] * 16 + digits[3],
            digits[4] * 16 + digits[5],
            digits[6] * 16 + digits[7],
        ),
        _ => return None,
    };
    Some(SpecifiedColor::Absolute(AbsoluteColor::srgb(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        f32::from(a) / 255.0,
    )))
}

fn rgb_u32(v: u32, a: f32) -> AbsoluteColor {
    AbsoluteColor::srgb(
        f32::from((v >> 16) as u8) / 255.0,
        f32::from((v >> 8) as u8) / 255.0,
        f32::from(v as u8) / 255.0,
        a,
    )
}

fn parse_named(name: &str) -> Option<SpecifiedColor> {
    let lower = name.to_ascii_lowercase();
    if lower == "currentcolor" {
        return Some(SpecifiedColor::CurrentColor);
    }
    if lower == "transparent" {
        return Some(SpecifiedColor::Named {
            name: "transparent",
            color: AbsoluteColor::srgb(0.0, 0.0, 0.0, 0.0),
        });
    }
    let table = |t: &'static [(&'static str, u32)]| {
        t.binary_search_by(|(n, _)| (*n).cmp(lower.as_str()))
            .ok()
            .map(|i| t[i])
    };
    let (name, v) = table(NAMED_COLORS).or_else(|| table(SYSTEM_COLORS))?;
    Some(SpecifiedColor::Named {
        name,
        color: rgb_u32(v, 1.0),
    })
}

/// One parsed channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Channel {
    None,
    Number(f32),
    Percentage(f32),
    Angle(f32),
}

fn parse_channel(input: &mut Input<'_>) -> Option<Channel> {
    input.try_parse(|i| {
        Some(match i.next()? {
            ComponentValue::Token(Token::Ident(s), _) if s.eq_ignore_ascii_case("none") => {
                Channel::None
            }
            ComponentValue::Token(Token::Number(n), _) => Channel::Number(n.f32()),
            ComponentValue::Token(Token::Percentage(n), _) => Channel::Percentage(n.f32()),
            ComponentValue::Token(Token::Dimension(n, unit), _) => {
                Channel::Angle(angle_to_deg(n.f32(), unit)?)
            }
            ComponentValue::Function(f) if calc::is_math_function(&f.name) => {
                let (node, ty) = calc::parse(f, &[])?;
                // (Lengths resolve at computed-value time: see
                // `legacy_function`.)
                if node.has_keywords() || node.has_lengths() {
                    return None;
                }
                let v = node.eval(&[]);
                let v = if v.is_nan() {
                    0.0
                } else {
                    v.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
                };
                match ty {
                    calc::CalcType::Number => Channel::Number(v),
                    calc::CalcType::Percentage => Channel::Percentage(v),
                    calc::CalcType::Angle => Channel::Angle(v),
                    calc::CalcType::Length => return None,
                }
            }
            _ => return None,
        })
    })
}

/// A legacy (comma-separated) `rgb()`/`hsl()` whose math functions have
/// lengths, which resolve at computed-value time.
fn legacy_function(kind: FunctionKind, args: &[ComponentValue]) -> Option<SpecifiedColor> {
    let parts = split_commas(args);
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let mut values = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let mut input = Input::new(part);
        let v = parse_channel_value(&mut input, &[], i < 3 && kind.is_hue(i))?;
        if !input.is_exhausted() || v == ChannelValue::None {
            return None;
        }
        values.push(v);
    }
    let has_lengths = values
        .iter()
        .any(|v| matches!(v, ChannelValue::Calc(n) if n.has_lengths()));
    if !has_lengths {
        return None;
    }
    let alpha = (values.len() == 4).then(|| values.pop()).flatten();
    let mut it = values.into_iter();
    let channels = [it.next()?, it.next()?, it.next()?];
    Some(SpecifiedColor::Function(Box::new(ColorFunction {
        kind,
        origin: None,
        channels,
        alpha,
    })))
}

/// Parses legacy comma-separated arguments: `n` channels (+ optional alpha).
fn parse_legacy_args(args: &[ComponentValue], n: usize) -> Option<Vec<Channel>> {
    let parts = split_commas(args);
    if parts.len() != n && parts.len() != n + 1 {
        return None;
    }
    let mut out = Vec::new();
    for part in parts {
        let mut input = Input::new(part);
        let c = parse_channel(&mut input)?;
        if !input.is_exhausted() || c == Channel::None {
            return None;
        }
        out.push(c);
    }
    Some(out)
}

fn alpha_value(c: Option<Channel>) -> Option<Option<f32>> {
    Some(match c {
        None => Some(1.0),
        Some(Channel::None) => None,
        Some(Channel::Number(n)) => Some(n.clamp(0.0, 1.0)),
        Some(Channel::Percentage(p)) => Some((p / 100.0).clamp(0.0, 1.0)),
        Some(Channel::Angle(_)) => return None,
    })
}

/// The colour of `rgb()`/`rgba()`/`hsl()`/`hsla()`/`hwb()` (`name`, in
/// lowercase) with three `channels` (and `alpha`) as parsed, the
/// comma-separated syntax when `legacy` (which `hwb()` has not).
pub(crate) fn rgb_or_hsl(
    name: &str,
    legacy: bool,
    channels: &[Channel],
    alpha: Option<Channel>,
) -> Option<SpecifiedColor> {
    if channels.len() != 3 {
        return None;
    }
    let kind = FunctionKind::from_name(name)?;
    if legacy {
        if kind == FunctionKind::Rgb {
            // Legacy syntax: all numbers or all percentages.
            let all_num = channels.iter().all(|c| matches!(c, Channel::Number(_)));
            let all_pct = channels.iter().all(|c| matches!(c, Channel::Percentage(_)));
            if !all_num && !all_pct {
                return None;
            }
        } else if matches!(channels[0], Channel::Percentage(_))
            || !matches!(channels[1], Channel::Percentage(_))
            || !matches!(channels[2], Channel::Percentage(_))
        {
            return None;
        }
    }
    let value = |c: Channel, i: usize| -> Option<ChannelValue> {
        Some(match c {
            Channel::None => ChannelValue::None,
            Channel::Number(n) => ChannelValue::Number(n),
            Channel::Percentage(_) if kind.is_hue(i) => return None,
            Channel::Percentage(p) => ChannelValue::Percentage(p),
            Channel::Angle(a) if kind.is_hue(i) => ChannelValue::Angle(a),
            Channel::Angle(_) => return None,
        })
    };
    let f = ColorFunction {
        kind,
        origin: None,
        channels: [
            value(channels[0], 0)?,
            value(channels[1], 1)?,
            value(channels[2], 2)?,
        ],
        alpha: match alpha {
            Some(a) => Some(value(a, 3)?),
            None => None,
        },
    };
    Some(SpecifiedColor::Absolute(
        f.compute(None, &Context::default()),
    ))
}

/// Parses one channel of a colour function: `none`, a number, a
/// percentage, an angle (hues), a channel keyword of `kws` or a math
/// function over them.
fn parse_channel_value(input: &mut Input<'_>, kws: &[&str], hue: bool) -> Option<ChannelValue> {
    input.try_parse(|i| {
        Some(match i.next()? {
            ComponentValue::Token(Token::Ident(s), _) => {
                if let Some(k) = kws.iter().position(|k| k.eq_ignore_ascii_case(s)) {
                    ChannelValue::Keyword(k as u8)
                } else if s.eq_ignore_ascii_case("none") {
                    ChannelValue::None
                } else {
                    return None;
                }
            }
            ComponentValue::Token(Token::Number(n), _) => ChannelValue::Number(n.f32()),
            ComponentValue::Token(Token::Percentage(n), _) if !hue => {
                ChannelValue::Percentage(n.f32())
            }
            ComponentValue::Token(Token::Dimension(n, unit), _) if hue => {
                ChannelValue::Angle(angle_to_deg(n.f32(), unit)?)
            }
            ComponentValue::Function(f) if calc::is_math_function(&f.name) => {
                let (node, ty) = calc::parse(f, kws)?;
                match ty {
                    calc::CalcType::Angle if !hue => return None,
                    calc::CalcType::Percentage if hue => return None,
                    _ => {}
                }
                ChannelValue::Calc(Box::new(node))
            }
            _ => return None,
        })
    })
}

/// Parses the channels (and optional `/ alpha`) of a modern colour
/// function until the input ends.
fn parse_function_channels(
    input: &mut Input<'_>,
    kind: FunctionKind,
    kws: &[&str],
) -> Option<([ChannelValue; 3], Option<ChannelValue>)> {
    let c0 = parse_channel_value(input, kws, kind.is_hue(0))?;
    let c1 = parse_channel_value(input, kws, kind.is_hue(1))?;
    let c2 = parse_channel_value(input, kws, kind.is_hue(2))?;
    let alpha = if input.delim('/') {
        Some(parse_channel_value(input, kws, false)?)
    } else {
        None
    };
    input.is_exhausted().then_some(([c0, c1, c2], alpha))
}

fn parse_color_function(f: &Function, depth: u32) -> Option<SpecifiedColor> {
    let name = f.name.to_ascii_lowercase();
    let args = &f.arguments;
    let mut input = Input::new(args);
    // Relative colours: `rgb(from <color> …)`, `color(from <color> <space> …)`.
    if input.expect_ident("from") {
        if name == "alpha" {
            let origin = parse_color_inner(&mut input, depth + 1)?;
            let kws = FunctionKind::Alpha.keywords();
            // (The alpha is required.)
            if !input.delim('/') {
                return None;
            }
            let alpha = Some(parse_channel_value(&mut input, &kws, false)?);
            if !input.is_exhausted() {
                return None;
            }
            return Some(SpecifiedColor::Function(Box::new(ColorFunction {
                kind: FunctionKind::Alpha,
                origin: Some(origin),
                channels: [ChannelValue::None, ChannelValue::None, ChannelValue::None],
                alpha,
            })));
        }
        let kind = if name == "color" {
            None
        } else {
            Some(FunctionKind::from_name(&name)?)
        };
        let origin = parse_color_inner(&mut input, depth + 1)?;
        let kind = match kind {
            Some(k) => k,
            None => FunctionKind::Color(ColorSpace::from_color_fn_name(input.ident()?)?),
        };
        let (channels, alpha) = parse_function_channels(&mut input, kind, &kind.keywords())?;
        return Some(SpecifiedColor::Function(Box::new(ColorFunction {
            kind,
            origin: Some(origin),
            channels,
            alpha,
        })));
    }
    let is_legacy = args.iter().any(|v| matches!(v.token(), Some(Token::Comma)));
    match name.as_str() {
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" => {
            let kind = FunctionKind::from_name(&name)?;
            if is_legacy && kind != FunctionKind::Hwb {
                let Some(mut v) = parse_legacy_args(args, 3) else {
                    return legacy_function(kind, args);
                };
                let alpha = (v.len() == 4).then(|| v.pop()).flatten();
                return rgb_or_hsl(&name, true, &v, alpha);
            }
            let (channels, alpha) = parse_function_channels(&mut input, kind, &[])?;
            let f = ColorFunction {
                kind,
                origin: None,
                channels,
                alpha,
            };
            let has_lengths = f
                .channels
                .iter()
                .chain(&f.alpha)
                .any(|v| matches!(v, ChannelValue::Calc(n) if n.has_lengths()));
            if has_lengths {
                return Some(SpecifiedColor::Function(Box::new(f)));
            }
            Some(SpecifiedColor::Absolute(
                f.compute(None, &Context::default()),
            ))
        }
        "lab" | "oklab" | "lch" | "oklch" => {
            let kind = FunctionKind::from_name(&name)?;
            let (channels, alpha) = parse_function_channels(&mut input, kind, &[])?;
            Some(function_color(kind, channels, alpha))
        }
        "color" => {
            let space_name = input.ident()?;
            if let Some(space) = ColorSpace::from_color_fn_name(space_name) {
                let kind = FunctionKind::Color(space);
                let (channels, alpha) = parse_function_channels(&mut input, kind, &[])?;
                Some(function_color(kind, channels, alpha))
            } else if space_name.starts_with("--") {
                let mut comps = Vec::new();
                while let Some(c) = input.try_parse(parse_channel) {
                    comps.push(match c {
                        Channel::None => 0.0,
                        Channel::Number(n) => n,
                        Channel::Percentage(p) => p / 100.0,
                        Channel::Angle(_) => return None,
                    });
                }
                let alpha = if input.delim('/') {
                    Some(parse_channel(&mut input)?)
                } else {
                    None
                };
                if !input.is_exhausted() || comps.is_empty() {
                    return None;
                }
                Some(SpecifiedColor::Other {
                    space: space_name.into(),
                    components: comps,
                    alpha: alpha_value(alpha)?.unwrap_or(0.0),
                })
            } else {
                None
            }
        }
        "device-cmyk" => {
            let channels = if is_legacy {
                let v = parse_legacy_args(args, 4)?;
                if v.len() != 4 || !v.iter().all(|c| matches!(c, Channel::Number(_))) {
                    return None;
                }
                v
            } else {
                let mut v = Vec::new();
                for _ in 0..4 {
                    v.push(parse_channel(&mut input)?);
                }
                let alpha = if input.delim('/') {
                    Some(parse_channel(&mut input)?)
                } else {
                    None
                };
                if !input.is_exhausted() {
                    return None;
                }
                v.extend(alpha);
                v
            };
            let mut comps = Vec::new();
            for c in &channels[..4] {
                comps.push(
                    match *c {
                        Channel::None => 0.0,
                        Channel::Number(n) => n,
                        Channel::Percentage(p) => p / 100.0,
                        Channel::Angle(_) => return None,
                    }
                    .clamp(0.0, 1.0),
                );
            }
            Some(SpecifiedColor::Other {
                space: "device-cmyk".into(),
                components: comps,
                alpha: alpha_value(channels.get(4).copied())?.unwrap_or(0.0),
            })
        }
        "light-dark" => {
            let parts = split_commas(args);
            if parts.len() != 2 {
                return None;
            }
            let mut a = Input::new(parts[0]);
            let light = parse_color_inner(&mut a, depth + 1)?;
            let mut b = Input::new(parts[1]);
            let dark = parse_color_inner(&mut b, depth + 1)?;
            (a.is_exhausted() && b.is_exhausted())
                .then(|| SpecifiedColor::LightDark(Box::new(light), Box::new(dark)))
        }
        "color-mix" => mix::parse(args, depth),
        "contrast-color" => {
            let mut a = Input::new(args);
            let c = parse_color_inner(&mut a, depth + 1)?;
            a.is_exhausted()
                .then(|| SpecifiedColor::Contrast(Box::new(c)))
        }
        _ => None,
    }
}

/// A modern colour function without origin: absolute unless a channel
/// has a math function (kept for the specified value).
fn function_color(
    kind: FunctionKind,
    channels: [ChannelValue; 3],
    alpha: Option<ChannelValue>,
) -> SpecifiedColor {
    let f = ColorFunction {
        kind,
        origin: None,
        channels,
        alpha,
    };
    let has_calc = f
        .channels
        .iter()
        .chain(&f.alpha)
        .any(|c| matches!(c, ChannelValue::Calc(_)));
    if has_calc {
        SpecifiedColor::Function(Box::new(f))
    } else {
        SpecifiedColor::Absolute(f.compute(None, &Context::default()))
    }
}

/// The CSS named colours (CSS Color 4 §6.1).
const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff),
    ("antiquewhite", 0xfaebd7),
    ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4),
    ("azure", 0xf0ffff),
    ("beige", 0xf5f5dc),
    ("bisque", 0xffe4c4),
    ("black", 0x000000),
    ("blanchedalmond", 0xffebcd),
    ("blue", 0x0000ff),
    ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a),
    ("burlywood", 0xdeb887),
    ("cadetblue", 0x5f9ea0),
    ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc),
    ("crimson", 0xdc143c),
    ("cyan", 0x00ffff),
    ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b),
    ("darkgoldenrod", 0xb8860b),
    ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xa9a9a9),
    ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc),
    ("darkred", 0x8b0000),
    ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f),
    ("darkslateblue", 0x483d8b),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("darkturquoise", 0x00ced1),
    ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493),
    ("deepskyblue", 0x00bfff),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff),
    ("firebrick", 0xb22222),
    ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22),
    ("fuchsia", 0xff00ff),
    ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff),
    ("gold", 0xffd700),
    ("goldenrod", 0xdaa520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xadff2f),
    ("grey", 0x808080),
    ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4),
    ("indianred", 0xcd5c5c),
    ("indigo", 0x4b0082),
    ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c),
    ("lavender", 0xe6e6fa),
    ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00),
    ("lemonchiffon", 0xfffacd),
    ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080),
    ("lightcyan", 0xe0ffff),
    ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3),
    ("lightgreen", 0x90ee90),
    ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1),
    ("lightsalmon", 0xffa07a),
    ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de),
    ("lightyellow", 0xffffe0),
    ("lime", 0x00ff00),
    ("limegreen", 0x32cd32),
    ("linen", 0xfaf0e6),
    ("magenta", 0xff00ff),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa),
    ("mediumblue", 0x0000cd),
    ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db),
    ("mediumseagreen", 0x3cb371),
    ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a),
    ("mediumturquoise", 0x48d1cc),
    ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xf5fffa),
    ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5),
    ("navajowhite", 0xffdead),
    ("navy", 0x000080),
    ("oldlace", 0xfdf5e6),
    ("olive", 0x808000),
    ("olivedrab", 0x6b8e23),
    ("orange", 0xffa500),
    ("orangered", 0xff4500),
    ("orchid", 0xda70d6),
    ("palegoldenrod", 0xeee8aa),
    ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee),
    ("palevioletred", 0xdb7093),
    ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9),
    ("peru", 0xcd853f),
    ("pink", 0xffc0cb),
    ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f),
    ("royalblue", 0x4169e1),
    ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072),
    ("sandybrown", 0xf4a460),
    ("seagreen", 0x2e8b57),
    ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d),
    ("silver", 0xc0c0c0),
    ("skyblue", 0x87ceeb),
    ("slateblue", 0x6a5acd),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xfffafa),
    ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4),
    ("tan", 0xd2b48c),
    ("teal", 0x008080),
    ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347),
    ("turquoise", 0x40e0d0),
    ("violet", 0xee82ee),
    ("wheat", 0xf5deb3),
    ("white", 0xffffff),
    ("whitesmoke", 0xf5f5f5),
    ("yellow", 0xffff00),
    ("yellowgreen", 0x9acd32),
];

/// Interpolates between two sRGB colours at `t` (0–1) with a gradient's
/// `<color-interpolation-method>` (CSS Color 4 §12): premultiplied alpha,
/// hue fix-up for polar spaces. Used to expand gradient stops for spaces
/// other than sRGB.
pub fn interpolate_rgba(
    a: Rgba,
    b: Rgba,
    t: f32,
    method: crate::computed::ColorInterpolation,
) -> Rgba {
    use crate::computed::{HueInterpolation, InterpolationSpace as S};
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    // Polar spaces: (hue index, components).
    let to_space = |c: Rgba| -> [f32; 3] {
        let abs = AbsoluteColor::srgb(c.r, c.g, c.b, 1.0);
        let conv = |s: ColorSpace| abs.convert(s).components.map(|v| v.unwrap_or(0.0));
        match method.space {
            S::Srgb | S::OtherRgb => [c.r, c.g, c.b],
            S::SrgbLinear => conv(ColorSpace::SrgbLinear),
            S::Lab => conv(ColorSpace::Lab),
            S::Oklab => conv(ColorSpace::Oklab),
            S::Xyz => conv(ColorSpace::XyzD65),
            S::XyzD50 => conv(ColorSpace::XyzD50),
            S::Lch => conv(ColorSpace::Lch),
            S::Oklch => conv(ColorSpace::Oklch),
            S::Hsl | S::Hwb => rgb_to_hsl(c.r, c.g, c.b),
        }
    };
    let from_space = |v: [f32; 3], alpha: f32| -> Rgba {
        let space = match method.space {
            S::Srgb | S::OtherRgb => {
                return Rgba {
                    r: v[0].clamp(0.0, 1.0),
                    g: v[1].clamp(0.0, 1.0),
                    b: v[2].clamp(0.0, 1.0),
                    a: alpha,
                };
            }
            S::Hsl | S::Hwb => {
                let [r, g, b] = hsl_to_rgb(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]))
                    .map(|c| c.clamp(0.0, 1.0) as f32);
                return Rgba { r, g, b, a: alpha };
            }
            S::SrgbLinear => ColorSpace::SrgbLinear,
            S::Lab => ColorSpace::Lab,
            S::Oklab => ColorSpace::Oklab,
            S::Xyz => ColorSpace::XyzD65,
            S::XyzD50 => ColorSpace::XyzD50,
            S::Lch => ColorSpace::Lch,
            S::Oklch => ColorSpace::Oklch,
        };
        let mut c = AbsoluteColor {
            space,
            components: v.map(Some),
            alpha: Some(alpha),
        }
        .to_rgba();
        c.a = alpha;
        c
    };
    let hue_index = match method.space {
        S::Lch | S::Oklch => Some(2),
        S::Hsl | S::Hwb => Some(0),
        _ => None,
    };
    let ca = to_space(a);
    let cb = to_space(b);
    let alpha = lerp(a.a, b.a);
    let mut out = [0.0f32; 3];
    for i in 0..3 {
        let (x, y) = (ca[i], cb[i]);
        out[i] = if Some(i) == hue_index {
            let mut d = y - x;
            match method.hue {
                HueInterpolation::Shorter => {
                    if d > 180.0 {
                        d -= 360.0;
                    } else if d < -180.0 {
                        d += 360.0;
                    }
                }
                HueInterpolation::Longer => {
                    if d > 0.0 && d < 180.0 {
                        d -= 360.0;
                    } else if d > -180.0 && d <= 0.0 {
                        d += 360.0;
                    }
                }
                HueInterpolation::Increasing => {
                    if d < 0.0 {
                        d += 360.0;
                    }
                }
                HueInterpolation::Decreasing => {
                    if d > 0.0 {
                        d -= 360.0;
                    }
                }
            }
            (x + d * t).rem_euclid(360.0)
        } else if alpha > 0.0 {
            // Premultiplied interpolation.
            (x * a.a * (1.0 - t) + y * b.a * t) / alpha
        } else {
            lerp(x, y)
        };
    }
    from_space(out, alpha)
}

/// sRGB (0–1) to HSL (hue in degrees, saturation and lightness 0–1).
fn rgb_to_hsl(r: f32, g: f32, b: f32) -> [f32; 3] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d <= 0.0 {
        return [0.0, 0.0, l];
    }
    let s = if l <= 0.5 {
        d / (max + min)
    } else {
        d / (2.0 - max - min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    [h * 60.0, s, l]
}

#[cfg(test)]
mod tests;
