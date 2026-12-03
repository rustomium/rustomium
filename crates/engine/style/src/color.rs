//! `<color>` parsing, conversion to sRGB and serialization.
//!
//! <https://www.w3.org/TR/css-color-4/> and parts of
//! <https://www.w3.org/TR/css-color-5/> (`color-mix()`, `light-dark()`,
//! `device-cmyk()`).
//!
//! Specified colours keep their colour space (so they can be serialized as
//! CSS Color 4 requires); [`SpecifiedColor::to_rgba`] converts to the sRGB
//! [`Rgba`] used by computed values, clipping out-of-gamut colours.
//! Relative colour syntax (`rgb(from …)`) is not supported.

use rustomium_css_parser::{ComponentValue, Function, Token, parse_component_values};

use crate::computed::{ColorScheme, Rgba};
use crate::input::{Input, split_commas};
use crate::values::{self, CalcKind, Context, angle_to_deg, is_math_function};

/// A colour space of an absolute colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSpace {
    /// sRGB from a legacy syntax (`#hex`, names, `rgb()`, `hsl()`, `hwb()`),
    /// components in `0..=1`.
    LegacySrgb,
    /// `color(srgb …)`
    Srgb,
    /// `color(srgb-linear …)`
    SrgbLinear,
    /// `color(display-p3 …)`
    DisplayP3,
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
}

impl ColorSpace {
    fn from_color_fn_name(name: &str) -> Option<ColorSpace> {
        Some(match name.to_ascii_lowercase().as_str() {
            "srgb" => ColorSpace::Srgb,
            "srgb-linear" => ColorSpace::SrgbLinear,
            "display-p3" => ColorSpace::DisplayP3,
            "a98-rgb" => ColorSpace::A98Rgb,
            "prophoto-rgb" => ColorSpace::ProphotoRgb,
            "rec2020" => ColorSpace::Rec2020,
            "xyz-d50" => ColorSpace::XyzD50,
            "xyz-d65" | "xyz" => ColorSpace::XyzD65,
            _ => return None,
        })
    }

    fn color_fn_name(self) -> &'static str {
        match self {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => "srgb",
            ColorSpace::SrgbLinear => "srgb-linear",
            ColorSpace::DisplayP3 => "display-p3",
            ColorSpace::A98Rgb => "a98-rgb",
            ColorSpace::ProphotoRgb => "prophoto-rgb",
            ColorSpace::Rec2020 => "rec2020",
            ColorSpace::XyzD50 => "xyz-d50",
            ColorSpace::XyzD65 => "xyz-d65",
            ColorSpace::Lab => "lab",
            ColorSpace::Lch => "lch",
            ColorSpace::Oklab => "oklab",
            ColorSpace::Oklch => "oklch",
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
        self.components.map(|c| f64::from(c.unwrap_or(0.0)))
    }

    /// Converts to (unclipped) gamma-encoded sRGB.
    pub fn to_srgb_unclipped(&self) -> [f64; 3] {
        let c = self.comps();
        match self.space {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => c,
            _ => {
                let xyz = self.to_xyz_d65();
                let lin = mat(&XYZ_TO_LIN_SRGB, xyz);
                lin.map(srgb_gamma)
            }
        }
    }

    /// Converts to CIE XYZ (D65).
    pub fn to_xyz_d65(&self) -> [f64; 3] {
        let c = self.comps();
        match self.space {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => mat(&LIN_SRGB_TO_XYZ, c.map(srgb_linear)),
            ColorSpace::SrgbLinear => mat(&LIN_SRGB_TO_XYZ, c),
            ColorSpace::DisplayP3 => mat(&LIN_P3_TO_XYZ, c.map(srgb_linear)),
            ColorSpace::A98Rgb => mat(
                &LIN_A98_TO_XYZ,
                c.map(|v| v.signum() * v.abs().powf(563.0 / 256.0)),
            ),
            ColorSpace::ProphotoRgb => {
                let lin = c.map(|v| {
                    let a = v.abs();
                    if a <= 16.0 / 512.0 {
                        v / 16.0
                    } else {
                        v.signum() * a.powf(1.8)
                    }
                });
                mat(&D50_TO_D65, mat(&LIN_PROPHOTO_TO_XYZ_D50, lin))
            }
            ColorSpace::Rec2020 => {
                const A: f64 = 1.099_296_826_809_44;
                const B: f64 = 0.018_053_968_510_807;
                let lin = c.map(|v| {
                    let a = v.abs();
                    if a < B * 4.5 {
                        v / 4.5
                    } else {
                        v.signum() * ((a + A - 1.0) / A).powf(1.0 / 0.45)
                    }
                });
                mat(&LIN_2020_TO_XYZ, lin)
            }
            ColorSpace::XyzD50 => mat(&D50_TO_D65, c),
            ColorSpace::XyzD65 => c,
            ColorSpace::Lab => mat(&D50_TO_D65, lab_to_xyz_d50(c)),
            ColorSpace::Lch => mat(&D50_TO_D65, lab_to_xyz_d50(lch_to_lab(c))),
            ColorSpace::Oklab => oklab_to_xyz(c),
            ColorSpace::Oklch => oklab_to_xyz(lch_to_lab(c)),
        }
    }

    /// Converts this colour into `space` (components never `none`).
    pub fn convert(&self, space: ColorSpace) -> AbsoluteColor {
        if space == self.space {
            return *self;
        }
        let xyz = self.to_xyz_d65();
        let c: [f64; 3] = match space {
            ColorSpace::LegacySrgb | ColorSpace::Srgb => mat(&XYZ_TO_LIN_SRGB, xyz).map(srgb_gamma),
            ColorSpace::SrgbLinear => mat(&XYZ_TO_LIN_SRGB, xyz),
            ColorSpace::XyzD65 => xyz,
            ColorSpace::XyzD50 => mat(&D65_TO_D50, xyz),
            ColorSpace::Lab => xyz_d50_to_lab(mat(&D65_TO_D50, xyz)),
            ColorSpace::Lch => lab_to_lch(xyz_d50_to_lab(mat(&D65_TO_D50, xyz))),
            ColorSpace::Oklab => xyz_to_oklab(xyz),
            ColorSpace::Oklch => lab_to_lch(xyz_to_oklab(xyz)),
            // Other RGB spaces are only used as mixing spaces rarely: mix in sRGB.
            _ => mat(&XYZ_TO_LIN_SRGB, xyz).map(srgb_gamma),
        };
        let space = match space {
            ColorSpace::DisplayP3
            | ColorSpace::A98Rgb
            | ColorSpace::ProphotoRgb
            | ColorSpace::Rec2020 => ColorSpace::Srgb,
            s => s,
        };
        AbsoluteColor {
            space,
            components: c.map(|v| Some(v as f32)),
            alpha: self.alpha,
        }
    }
}

fn mat(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn srgb_linear(v: f64) -> f64 {
    let a = v.abs();
    if a <= 0.04045 {
        v / 12.92
    } else {
        v.signum() * ((a + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_gamma(v: f64) -> f64 {
    let a = v.abs();
    if a > 0.003_130_8 {
        v.signum() * (1.055 * a.powf(1.0 / 2.4) - 0.055)
    } else {
        12.92 * v
    }
}

// Matrices from CSS Color 4, §18 (sample code for colour conversions).
const LIN_SRGB_TO_XYZ: [[f64; 3]; 3] = [
    [
        0.412_390_799_265_959_34,
        0.357_584_339_383_878,
        0.180_480_788_401_834_3,
    ],
    [
        0.212_639_005_871_510_27,
        0.715_168_678_767_756,
        0.072_192_315_360_733_71,
    ],
    [
        0.019_330_818_715_591_82,
        0.119_194_779_794_625_98,
        0.950_532_152_249_660_7,
    ],
];
const XYZ_TO_LIN_SRGB: [[f64; 3]; 3] = [
    [
        3.240_969_941_904_522_6,
        -1.537_383_177_570_094,
        -0.498_610_760_293_003_4,
    ],
    [
        -0.969_243_636_280_879_6,
        1.875_967_501_507_720_2,
        0.041_555_057_407_175_59,
    ],
    [
        0.055_630_079_696_993_66,
        -0.203_976_958_888_976_52,
        1.056_971_514_242_878_6,
    ],
];
const LIN_P3_TO_XYZ: [[f64; 3]; 3] = [
    [
        0.486_570_948_648_216_2,
        0.265_667_693_169_093_06,
        0.198_217_285_234_362_5,
    ],
    [
        0.228_974_564_069_748_8,
        0.691_738_521_836_506_4,
        0.079_286_914_093_745,
    ],
    [0.0, 0.045_113_381_858_902_64, 1.043_944_368_900_976],
];
const LIN_A98_TO_XYZ: [[f64; 3]; 3] = [
    [
        0.576_669_042_910_130_5,
        0.185_558_237_906_546_3,
        0.188_228_646_234_994_7,
    ],
    [
        0.297_344_975_250_536_05,
        0.627_363_566_255_466_1,
        0.075_291_458_493_997_8,
    ],
    [
        0.027_031_361_386_412_34,
        0.070_688_852_535_827_23,
        0.991_337_536_837_638_8,
    ],
];
const LIN_PROPHOTO_TO_XYZ_D50: [[f64; 3]; 3] = [
    [
        0.797_766_644_900_642_3,
        0.135_181_297_400_533_08,
        0.031_347_734_128_392_2,
    ],
    [
        0.288_074_828_819_401_3,
        0.711_835_234_241_873,
        0.000_089_936_938_725_64,
    ],
    [0.0, 0.0, 0.825_104_602_510_460_2],
];
const LIN_2020_TO_XYZ: [[f64; 3]; 3] = [
    [
        0.636_958_048_301_291_4,
        0.144_616_903_586_208_32,
        0.168_880_975_164_172_1,
    ],
    [
        0.262_700_212_011_267_1,
        0.677_998_071_518_870_8,
        0.059_301_716_469_861_96,
    ],
    [0.0, 0.028_072_693_049_087_428, 1.060_985_057_710_791],
];
const D50_TO_D65: [[f64; 3]; 3] = [
    [
        0.955_473_421_488_075,
        -0.023_098_454_948_764_71,
        0.063_259_243_200_570_72,
    ],
    [
        -0.028_369_709_333_863_7,
        1.009_995_398_081_304_1,
        0.021_041_441_191_917_323,
    ],
    [
        0.012_314_014_864_481_998,
        -0.020_507_649_298_898_964,
        1.330_365_926_242_124,
    ],
];
const D65_TO_D50: [[f64; 3]; 3] = [
    [
        1.047_929_792_544_996_9,
        0.022_946_870_601_609_652,
        -0.050_192_266_289_205_24,
    ],
    [
        0.029_627_808_770_055_99,
        0.990_434_426_753_879_9,
        -0.017_073_799_063_418_826,
    ],
    [
        -0.009_243_040_646_204_504,
        0.015_055_191_490_298_152,
        0.751_874_281_428_137_1,
    ],
];
const D50_WHITE: [f64; 3] = [0.3457 / 0.3585, 1.0, (1.0 - 0.3457 - 0.3585) / 0.3585];
const XYZ_TO_LMS: [[f64; 3]; 3] = [
    [
        0.819_022_437_996_703,
        0.361_906_260_052_890_4,
        -0.128_873_781_520_987_9,
    ],
    [
        0.032_983_653_932_388_5,
        0.929_286_861_586_343_4,
        0.036_144_666_350_642_4,
    ],
    [
        0.048_177_189_359_624_2,
        0.264_239_531_752_730_8,
        0.633_547_828_469_430_9,
    ],
];
const LMS_TO_OKLAB: [[f64; 3]; 3] = [
    [
        0.210_454_268_309_314,
        0.793_617_774_702_305_4,
        -0.004_072_043_011_619_3,
    ],
    [
        1.977_998_532_431_168_4,
        -2.428_592_242_048_58,
        0.450_593_709_617_411,
    ],
    [
        0.025_904_042_465_547_8,
        0.782_771_712_457_529_6,
        -0.808_675_754_923_077_4,
    ],
];
const OKLAB_TO_LMS: [[f64; 3]; 3] = [
    [1.0, 0.396_337_777_376_174_9, 0.215_803_757_309_913_6],
    [1.0, -0.105_561_345_815_658_6, -0.063_854_172_825_813_3],
    [1.0, -0.089_484_177_529_811_9, -1.291_485_548_019_409_2],
];
const LMS_TO_XYZ: [[f64; 3]; 3] = [
    [
        1.226_879_875_845_924_3,
        -0.557_814_994_460_217_1,
        0.281_391_045_665_964_7,
    ],
    [
        -0.040_575_745_214_800_8,
        1.112_286_803_280_317,
        -0.071_711_058_065_516_4,
    ],
    [
        -0.076_372_936_674_660_1,
        -0.421_493_332_402_243_2,
        1.586_924_019_836_781_6,
    ],
];

const KAPPA: f64 = 24389.0 / 27.0;
const EPSILON: f64 = 216.0 / 24389.0;

fn lab_to_xyz_d50([l, a, b]: [f64; 3]) -> [f64; 3] {
    let f1 = (l + 16.0) / 116.0;
    let f0 = a / 500.0 + f1;
    let f2 = f1 - b / 200.0;
    let x = if f0.powi(3) > EPSILON {
        f0.powi(3)
    } else {
        (116.0 * f0 - 16.0) / KAPPA
    };
    let y = if l > KAPPA * EPSILON {
        ((l + 16.0) / 116.0).powi(3)
    } else {
        l / KAPPA
    };
    let z = if f2.powi(3) > EPSILON {
        f2.powi(3)
    } else {
        (116.0 * f2 - 16.0) / KAPPA
    };
    [x * D50_WHITE[0], y * D50_WHITE[1], z * D50_WHITE[2]]
}

fn xyz_d50_to_lab(xyz: [f64; 3]) -> [f64; 3] {
    let f = |i: usize| {
        let v = xyz[i] / D50_WHITE[i];
        if v > EPSILON {
            v.cbrt()
        } else {
            (KAPPA * v + 16.0) / 116.0
        }
    };
    let (f0, f1, f2) = (f(0), f(1), f(2));
    [116.0 * f1 - 16.0, 500.0 * (f0 - f1), 200.0 * (f1 - f2)]
}

fn lch_to_lab([l, c, h]: [f64; 3]) -> [f64; 3] {
    let h = h.to_radians();
    [l, c * h.cos(), c * h.sin()]
}

fn lab_to_lch([l, a, b]: [f64; 3]) -> [f64; 3] {
    let c = (a * a + b * b).sqrt();
    let mut h = b.atan2(a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    [l, c, h]
}

fn oklab_to_xyz(lab: [f64; 3]) -> [f64; 3] {
    let lms = mat(&OKLAB_TO_LMS, lab).map(|v| v * v * v);
    mat(&LMS_TO_XYZ, lms)
}

fn xyz_to_oklab(xyz: [f64; 3]) -> [f64; 3] {
    let lms = mat(&XYZ_TO_LMS, xyz).map(f64::cbrt);
    mat(&LMS_TO_OKLAB, lms)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [f64; 3] {
    let h = h.rem_euclid(360.0);
    let f = |n: f64| {
        let k = (n + h / 30.0) % 12.0;
        let a = s * l.min(1.0 - l);
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    };
    [f(0.0), f(8.0), f(4.0)]
}

fn hwb_to_rgb(h: f64, w: f64, b: f64) -> [f64; 3] {
    if w + b >= 1.0 {
        let gray = w / (w + b);
        return [gray; 3];
    }
    hsl_to_rgb(h, 1.0, 0.5).map(|c| c * (1.0 - w - b) + w)
}

/// A system colour keyword (CSS Color 4 §6.2), resolved for light schemes
/// unless noted.
fn system_color(name: &str) -> Option<(u8, u8, u8)> {
    Some(match name.to_ascii_lowercase().as_str() {
        "canvas" | "field" | "window" | "background" => (255, 255, 255),
        "canvastext" | "fieldtext" | "buttontext" | "windowtext" | "captiontext" | "infotext"
        | "menutext" | "marktext" => (0, 0, 0),
        "linktext" => (0, 0, 238),
        "visitedtext" => (85, 26, 139),
        "activetext" => (255, 0, 0),
        "buttonface" | "threedface" | "buttonhighlight" | "threedlightshadow" | "menu"
        | "scrollbar" | "appworkspace" | "activecaption" | "inactivecaption" | "infobackground" => {
            (239, 239, 239)
        }
        "buttonborder" | "activeborder" | "inactiveborder" | "threeddarkshadow"
        | "threedhighlight" | "threedshadow" | "buttonshadow" | "windowframe" => (118, 118, 118),
        "graytext" | "inactivecaptiontext" => (109, 109, 109),
        "highlight" | "selecteditem" | "accentcolor" => (0, 117, 255),
        "highlighttext" | "selecteditemtext" | "accentcolortext" => (255, 255, 255),
        "mark" => (255, 255, 0),
        _ => return None,
    })
}

/// A specified `<color>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedColor {
    /// An absolute colour.
    Absolute(AbsoluteColor),
    /// `currentcolor`.
    CurrentColor,
    /// `light-dark(light, dark)`.
    LightDark(Box<SpecifiedColor>, Box<SpecifiedColor>),
    /// `color-mix()` whose operands need computed-time resolution.
    Mix(Box<ColorMix>),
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

/// A `color-mix()` with unresolved operands.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorMix {
    /// The interpolation space.
    pub space: ColorSpace,
    /// First colour and percentage.
    pub first: (SpecifiedColor, Option<f32>),
    /// Second colour and percentage.
    pub second: (SpecifiedColor, Option<f32>),
}

impl SpecifiedColor {
    /// Whether the colour depends on `currentcolor`.
    pub fn uses_current_color(&self) -> bool {
        match self {
            SpecifiedColor::CurrentColor => true,
            SpecifiedColor::LightDark(a, b) => a.uses_current_color() || b.uses_current_color(),
            SpecifiedColor::Mix(m) => {
                m.first.0.uses_current_color() || m.second.0.uses_current_color()
            }
            SpecifiedColor::Contrast(c) => c.uses_current_color(),
            SpecifiedColor::Absolute(_) | SpecifiedColor::Other { .. } => false,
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

    /// Resolves to sRGB given the current colour and colour scheme.
    pub fn to_rgba(&self, current: Rgba, scheme: ColorScheme) -> Rgba {
        match self {
            SpecifiedColor::Absolute(c) => c.to_rgba(),
            SpecifiedColor::CurrentColor => current,
            SpecifiedColor::LightDark(l, d) => match scheme {
                ColorScheme::Light => l.to_rgba(current, scheme),
                ColorScheme::Dark => d.to_rgba(current, scheme),
            },
            SpecifiedColor::Mix(m) => {
                let resolve = |c: &SpecifiedColor| {
                    let rgba = c.to_rgba(current, scheme);
                    AbsoluteColor::srgb(rgba.r, rgba.g, rgba.b, rgba.a)
                };
                mix(
                    m.space,
                    (resolve(&m.first.0), m.first.1),
                    (resolve(&m.second.0), m.second.1),
                )
                .map_or(Rgba::TRANSPARENT, |c| c.to_rgba())
            }
            SpecifiedColor::Contrast(c) => {
                // WCAG 2.1 contrast against white and black.
                let c = c.to_rgba(current, scheme);
                let lin = |v: f32| {
                    if v <= 0.04045 {
                        v / 12.92
                    } else {
                        ((v + 0.055) / 1.055).powf(2.4)
                    }
                };
                let l = 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
                if 1.05 / (l + 0.05) >= (l + 0.05) / 0.05 {
                    Rgba::WHITE
                } else {
                    Rgba::BLACK
                }
            }
            SpecifiedColor::Other {
                space,
                components,
                alpha,
            } => {
                if &**space == "device-cmyk" && components.len() == 4 {
                    let k = components[3];
                    let ch = |c: f32| 1.0 - (c * (1.0 - k) + k).min(1.0);
                    Rgba {
                        r: ch(components[0]),
                        g: ch(components[1]),
                        b: ch(components[2]),
                        a: *alpha,
                    }
                } else {
                    Rgba {
                        a: *alpha,
                        ..Rgba::BLACK
                    }
                }
            }
        }
    }

    /// Serializes as CSS Color 4 requires for specified values.
    ///
    /// <https://www.w3.org/TR/css-color-4/#serializing-color-values>
    pub fn to_css_string(&self) -> String {
        self.serialize(false)
    }

    /// Like [`to_css_string`](Self::to_css_string), but legacy sRGB colours
    /// are written as `color(srgb …)` (as inside `light-dark()`).
    pub fn to_css_string_modern(&self) -> String {
        self.serialize(true)
    }

    fn serialize(&self, modern: bool) -> String {
        match self {
            SpecifiedColor::Absolute(c) => serialize_absolute(c, modern),
            SpecifiedColor::CurrentColor => "currentcolor".into(),
            SpecifiedColor::LightDark(l, d) => {
                format!(
                    "light-dark({}, {})",
                    l.serialize(modern),
                    d.serialize(modern)
                )
            }
            SpecifiedColor::Mix(m) => {
                let pct = |p: Option<f32>| p.map(|p| format!(" {}%", num(p))).unwrap_or_default();
                format!(
                    "color-mix(in {}, {}{}, {}{})",
                    m.space.color_fn_name(),
                    m.first.0.serialize(modern),
                    pct(m.first.1),
                    m.second.0.serialize(modern),
                    pct(m.second.1)
                )
            }
            SpecifiedColor::Contrast(c) => format!("contrast-color({})", c.serialize(modern)),
            SpecifiedColor::Other {
                space,
                components,
                alpha,
            } => {
                let mut s = format!("color({space}");
                for c in components {
                    s.push(' ');
                    s.push_str(&num(*c));
                }
                if *alpha < 1.0 {
                    s.push_str(" / ");
                    s.push_str(&num(*alpha));
                }
                s.push(')');
                s
            }
        }
    }
}

/// Formats a number for serialization (shortest form, no exponent).
fn num(v: f32) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    let r = (f64::from(v) * 1e6).round() / 1e6;
    let mut s = format!("{r}");
    if s.contains('e') {
        s = format!("{r:.6}");
        while s.contains('.') && (s.ends_with('0') || s.ends_with('.')) {
            s.pop();
        }
    }
    s
}

fn opt_num(v: Option<f32>) -> String {
    v.map_or_else(|| "none".to_owned(), num)
}

fn serialize_absolute(c: &AbsoluteColor, modern: bool) -> String {
    let alpha = c.alpha;
    match c.space {
        ColorSpace::LegacySrgb if !modern => {
            let ch = |v: Option<f32>| num(v.unwrap_or(0.0) * 255.0);
            let [r, g, b] = c.components;
            match alpha {
                Some(a) if a >= 1.0 => format!("rgb({}, {}, {})", ch(r), ch(g), ch(b)),
                a => format!(
                    "rgba({}, {}, {}, {})",
                    ch(r),
                    ch(g),
                    ch(b),
                    num(a.unwrap_or(0.0))
                ),
            }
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
            s
        }
    }
}

fn push_alpha(s: &mut String, alpha: Option<f32>) {
    match alpha {
        Some(a) if a >= 1.0 => {}
        a => {
            s.push_str(" / ");
            s.push_str(&opt_num(a));
        }
    }
    s.push(')');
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

fn parse_named(name: &str) -> Option<SpecifiedColor> {
    let lower = name.to_ascii_lowercase();
    if lower == "currentcolor" {
        return Some(SpecifiedColor::CurrentColor);
    }
    if lower == "transparent" {
        return Some(SpecifiedColor::TRANSPARENT);
    }
    let rgb = named_color(&lower).or_else(|| system_color(&lower))?;
    Some(SpecifiedColor::Absolute(AbsoluteColor::srgb(
        f32::from(rgb.0) / 255.0,
        f32::from(rgb.1) / 255.0,
        f32::from(rgb.2) / 255.0,
        1.0,
    )))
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
            ComponentValue::Function(f) if is_math_function(&f.name) => {
                let c = values::parse_math_function(f)?;
                if !c.is_context_free() {
                    return None;
                }
                let v = c.eval(&Context::default(), 0.0);
                match c.kind()? {
                    CalcKind::Number => Channel::Number(v.number as f32),
                    CalcKind::Percentage => Channel::Percentage((v.fraction * 100.0) as f32),
                    CalcKind::Angle => Channel::Angle(v.number as f32),
                    _ => return None,
                }
            }
            _ => return None,
        })
    })
}

/// Parses the arguments of a modern (space-separated) colour function:
/// exactly `n` channels and an optional `/ alpha`.
fn parse_modern_args(args: &[ComponentValue], n: usize) -> Option<(Vec<Channel>, Option<Channel>)> {
    let mut input = Input::new(args);
    let mut channels = Vec::with_capacity(n);
    for _ in 0..n {
        channels.push(parse_channel(&mut input)?);
    }
    let alpha = if input.delim('/') {
        Some(parse_channel(&mut input)?)
    } else {
        None
    };
    input.is_exhausted().then_some((channels, alpha))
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

fn hue(c: Channel) -> Option<Option<f32>> {
    Some(match c {
        Channel::None => None,
        Channel::Number(n) | Channel::Angle(n) => Some(n),
        Channel::Percentage(_) => return None,
    })
}

/// A number-or-percentage channel; `pct_scale` maps 100% to a value.
fn num_pct(c: Channel, pct_scale: f32) -> Option<Option<f32>> {
    Some(match c {
        Channel::None => None,
        Channel::Number(n) => Some(n),
        Channel::Percentage(p) => Some(p / 100.0 * pct_scale),
        Channel::Angle(_) => return None,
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
    if matches!(name, "rgb" | "rgba") {
        // Legacy syntax: all numbers or all percentages.
        if legacy {
            let all_num = channels.iter().all(|c| matches!(c, Channel::Number(_)));
            let all_pct = channels.iter().all(|c| matches!(c, Channel::Percentage(_)));
            if !all_num && !all_pct {
                return None;
            }
        }
        let mut rgb = [0.0f32; 3];
        for (out, c) in rgb.iter_mut().zip(channels) {
            *out = match *c {
                Channel::None => 0.0,
                Channel::Number(n) => n / 255.0,
                Channel::Percentage(p) => p / 100.0,
                Channel::Angle(_) => return None,
            }
            .clamp(0.0, 1.0);
        }
        let a = alpha_value(alpha)?.unwrap_or(0.0);
        return Some(SpecifiedColor::Absolute(AbsoluteColor::srgb(
            rgb[0], rgb[1], rgb[2], a,
        )));
    }
    let is_hwb = name == "hwb";
    if legacy
        && (matches!(channels[0], Channel::Percentage(_))
            || !matches!(channels[1], Channel::Percentage(_))
            || !matches!(channels[2], Channel::Percentage(_)))
    {
        return None;
    }
    let h = f64::from(hue(channels[0])?.unwrap_or(0.0));
    let pct =
        |c: Channel| -> Option<f64> { Some(f64::from(num_pct(c, 100.0)?.unwrap_or(0.0)) / 100.0) };
    let (x, y) = (pct(channels[1])?, pct(channels[2])?);
    let rgb = if is_hwb {
        hwb_to_rgb(h, x.max(0.0), y.max(0.0))
    } else {
        hsl_to_rgb(h, x.max(0.0), y)
    };
    let a = alpha_value(alpha)?.unwrap_or(0.0);
    Some(SpecifiedColor::Absolute(AbsoluteColor::srgb(
        rgb[0] as f32,
        rgb[1] as f32,
        rgb[2] as f32,
        a,
    )))
}

fn parse_color_function(f: &Function, depth: u32) -> Option<SpecifiedColor> {
    let name = f.name.to_ascii_lowercase();
    let args = &f.arguments;
    let is_legacy = args.iter().any(|v| matches!(v.token(), Some(Token::Comma)));
    match name.as_str() {
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" => {
            let legacy = is_legacy && name != "hwb";
            let (channels, alpha) = if legacy {
                let mut v = parse_legacy_args(args, 3)?;
                let alpha = (v.len() == 4).then(|| v.pop()).flatten();
                (v, alpha)
            } else {
                parse_modern_args(args, 3)?
            };
            rgb_or_hsl(&name, legacy, &channels, alpha)
        }
        "lab" | "oklab" | "lch" | "oklch" => {
            let (channels, alpha) = parse_modern_args(args, 3)?;
            let ok = name.starts_with("ok");
            let l = num_pct(channels[0], if ok { 1.0 } else { 100.0 })?;
            let (space, c1, c2) = if name.ends_with("lab") {
                let scale = if ok { 0.4 } else { 125.0 };
                (
                    if ok {
                        ColorSpace::Oklab
                    } else {
                        ColorSpace::Lab
                    },
                    num_pct(channels[1], scale)?,
                    num_pct(channels[2], scale)?,
                )
            } else {
                let scale = if ok { 0.4 } else { 150.0 };
                let h = hue(channels[2])?.map(|h| h.rem_euclid(360.0));
                (
                    if ok {
                        ColorSpace::Oklch
                    } else {
                        ColorSpace::Lch
                    },
                    num_pct(channels[1], scale)?,
                    h,
                )
            };
            Some(SpecifiedColor::Absolute(AbsoluteColor {
                space,
                components: [l, c1, c2],
                alpha: alpha_value(alpha)?,
            }))
        }
        "color" => {
            let mut input = Input::new(args);
            let space_name = input.ident()?;
            let rest = input.rest();
            if let Some(space) = ColorSpace::from_color_fn_name(space_name) {
                let (channels, alpha) = parse_modern_args(rest, 3)?;
                let mut comps = [None; 3];
                for (out, c) in comps.iter_mut().zip(&channels) {
                    *out = num_pct(*c, 1.0)?;
                }
                Some(SpecifiedColor::Absolute(AbsoluteColor {
                    space,
                    components: comps,
                    alpha: alpha_value(alpha)?,
                }))
            } else if space_name.starts_with("--") {
                let mut input = Input::new(rest);
                let mut comps = Vec::new();
                while let Some(c) = input.try_parse(parse_channel) {
                    comps.push(num_pct(c, 1.0)?.unwrap_or(0.0));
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
            let (channels, alpha) = if is_legacy {
                let v = parse_legacy_args(args, 4)?;
                if v.len() != 4 || !v.iter().all(|c| matches!(c, Channel::Number(_))) {
                    return None;
                }
                (v, None)
            } else {
                parse_modern_args(args, 4)?
            };
            let mut comps = Vec::new();
            for c in channels {
                comps.push(num_pct(c, 1.0)?.unwrap_or(0.0).clamp(0.0, 1.0));
            }
            Some(SpecifiedColor::Other {
                space: "device-cmyk".into(),
                components: comps,
                alpha: alpha_value(alpha)?.unwrap_or(0.0),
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
        "color-mix" => parse_color_mix(args, depth),
        "contrast-color" => {
            let mut a = Input::new(args);
            let c = parse_color_inner(&mut a, depth + 1)?;
            a.is_exhausted()
                .then(|| SpecifiedColor::Contrast(Box::new(c)))
        }
        _ => None,
    }
}

fn parse_color_mix(args: &[ComponentValue], depth: u32) -> Option<SpecifiedColor> {
    let parts = split_commas(args);
    if parts.len() != 3 {
        return None;
    }
    let mut head = Input::new(parts[0]);
    if !head.expect_ident("in") {
        return None;
    }
    let space_name = head.ident()?;
    let space = match space_name.to_ascii_lowercase().as_str() {
        "lab" => ColorSpace::Lab,
        "lch" => ColorSpace::Lch,
        "oklab" => ColorSpace::Oklab,
        "oklch" => ColorSpace::Oklch,
        "hsl" | "hwb" | "srgb" => ColorSpace::Srgb,
        other => ColorSpace::from_color_fn_name(other)?,
    };
    // An optional hue interpolation method (`shorter hue` etc.) is accepted
    // and treated as `shorter`.
    if head.ident().is_some() && !head.expect_ident("hue") {
        return None;
    }
    if !head.is_exhausted() {
        return None;
    }
    let mut operands = Vec::new();
    for part in &parts[1..] {
        let mut input = Input::new(part);
        let mut pct = values::parse_percentage(&mut input);
        let color = parse_color_inner(&mut input, depth + 1)?;
        if pct.is_none() {
            pct = values::parse_percentage(&mut input);
        }
        if !input.is_exhausted() || pct.is_some_and(|p| !(0.0..=100.0).contains(&p)) {
            return None;
        }
        operands.push((color, pct));
    }
    let second = operands.pop()?;
    let first = operands.pop()?;
    if let (SpecifiedColor::Absolute(a), SpecifiedColor::Absolute(b)) = (&first.0, &second.0) {
        return mix(space, (*a, first.1), (*b, second.1)).map(SpecifiedColor::Absolute);
    }
    Some(SpecifiedColor::Mix(Box::new(ColorMix {
        space,
        first,
        second,
    })))
}

/// `color-mix()` of two absolute colours (premultiplied interpolation).
///
/// <https://www.w3.org/TR/css-color-5/#color-mix>
fn mix(
    space: ColorSpace,
    (a, pa): (AbsoluteColor, Option<f32>),
    (b, pb): (AbsoluteColor, Option<f32>),
) -> Option<AbsoluteColor> {
    let (p1, p2) = match (pa, pb) {
        (None, None) => (50.0, 50.0),
        (Some(p), None) => (p, 100.0 - p),
        (None, Some(p)) => (100.0 - p, p),
        (Some(x), Some(y)) => (x, y),
    };
    let sum = p1 + p2;
    if sum <= 0.0 {
        return None;
    }
    let (w1, w2) = (p1 / sum, p2 / sum);
    let alpha_mult = if sum < 100.0 { sum / 100.0 } else { 1.0 };
    let ca = a.convert(space);
    let cb = b.convert(space);
    let aa = ca.alpha.unwrap_or(1.0);
    let ab = cb.alpha.unwrap_or(1.0);
    let alpha = aa * w1 + ab * w2;
    let hue_index = match space {
        ColorSpace::Lch | ColorSpace::Oklch => Some(2),
        _ => None,
    };
    let mut comps = [Some(0.0); 3];
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let x = ca.components[i].unwrap_or(0.0);
        let y = cb.components[i].unwrap_or(0.0);
        comps[i] = Some(if Some(i) == hue_index {
            let mut d = y - x;
            if d > 180.0 {
                d -= 360.0;
            } else if d < -180.0 {
                d += 360.0;
            }
            (x + d * w2).rem_euclid(360.0)
        } else if alpha > 0.0 {
            (x * aa * w1 + y * ab * w2) / alpha
        } else {
            x * w1 + y * w2
        });
    }
    let space = if space == ColorSpace::Srgb && a.space == ColorSpace::LegacySrgb {
        ColorSpace::Srgb
    } else {
        space
    };
    Some(AbsoluteColor {
        space,
        components: comps,
        alpha: Some(alpha * alpha_mult),
    })
}

/// The CSS named colours (CSS Color 4 §6.1).
fn named_color(name: &str) -> Option<(u8, u8, u8)> {
    let idx = NAMED_COLORS
        .binary_search_by(|(n, _)| (*n).cmp(name))
        .ok()?;
    let v = NAMED_COLORS[idx].1;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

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
