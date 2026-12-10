//! Colour space conversions (CSS Color 4 §18 sample code), the missing
//! component carry-forward of §12.2 and powerless hues (§4.4).

use super::ColorSpace;

pub(super) fn mat(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

pub(super) fn srgb_linear(v: f64) -> f64 {
    let a = v.abs();
    if a <= 0.04045 {
        v / 12.92
    } else {
        v.signum() * ((a + 0.055) / 1.055).powf(2.4)
    }
}

pub(super) fn srgb_gamma(v: f64) -> f64 {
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

pub(super) fn lab_to_xyz_d50([l, a, b]: [f64; 3]) -> [f64; 3] {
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

pub(super) fn xyz_d50_to_lab(xyz: [f64; 3]) -> [f64; 3] {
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

pub(super) fn lch_to_lab([l, c, h]: [f64; 3]) -> [f64; 3] {
    let h = h.to_radians();
    [l, c * h.cos(), c * h.sin()]
}

pub(super) fn lab_to_lch([l, a, b]: [f64; 3]) -> [f64; 3] {
    let c = (a * a + b * b).sqrt();
    let mut h = b.atan2(a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    [l, c, h]
}

pub(super) fn oklab_to_xyz(lab: [f64; 3]) -> [f64; 3] {
    let lms = mat(&OKLAB_TO_LMS, lab).map(|v| v * v * v);
    mat(&LMS_TO_XYZ, lms)
}

pub(super) fn xyz_to_oklab(xyz: [f64; 3]) -> [f64; 3] {
    let lms = mat(&XYZ_TO_LMS, xyz).map(f64::cbrt);
    mat(&LMS_TO_OKLAB, lms)
}

pub(super) fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [f64; 3] {
    let h = h.rem_euclid(360.0);
    let f = |n: f64| {
        let k = (n + h / 30.0) % 12.0;
        let a = s * l.min(1.0 - l);
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    };
    [f(0.0), f(8.0), f(4.0)]
}

pub(super) fn hwb_to_rgb(h: f64, w: f64, b: f64) -> [f64; 3] {
    if w + b >= 1.0 {
        let gray = w / (w + b);
        return [gray; 3];
    }
    hsl_to_rgb(h, 1.0, 0.5).map(|c| c * (1.0 - w - b) + w)
}

/// The inverse of a 3×3 matrix.
fn inverse(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let [[a, b, c], [d, e, f], [g, h, i]] = *m;
    let co = [
        e * i - f * h,
        -(d * i - f * g),
        d * h - e * g,
        -(b * i - c * h),
        a * i - c * g,
        -(a * h - b * g),
        b * f - c * e,
        -(a * f - c * d),
        a * e - b * d,
    ];
    let det = a * co[0] + b * co[1] + c * co[2];
    [
        [co[0] / det, co[3] / det, co[6] / det],
        [co[1] / det, co[4] / det, co[7] / det],
        [co[2] / det, co[5] / det, co[8] / det],
    ]
}

fn a98_gamma(v: f64) -> f64 {
    v.signum() * v.abs().powf(256.0 / 563.0)
}

fn a98_linear(v: f64) -> f64 {
    v.signum() * v.abs().powf(563.0 / 256.0)
}

fn prophoto_linear(v: f64) -> f64 {
    let a = v.abs();
    if a <= 16.0 / 512.0 {
        v / 16.0
    } else {
        v.signum() * a.powf(1.8)
    }
}

fn prophoto_gamma(v: f64) -> f64 {
    let a = v.abs();
    if a >= 1.0 / 512.0 {
        v.signum() * a.powf(1.0 / 1.8)
    } else {
        16.0 * v
    }
}

/// `rec2020` uses the BT.1886 transfer function, a pure 2.4 gamma (CSS
/// Color 4 §10.7).
fn rec2020_linear(v: f64) -> f64 {
    v.signum() * v.abs().powf(2.4)
}

fn rec2020_gamma(v: f64) -> f64 {
    v.signum() * v.abs().powf(1.0 / 2.4)
}

/// `[h, s, l]` (saturation and lightness in `0..=100`) to sRGB.
pub(super) fn hsl_pct_to_rgb([h, s, l]: [f64; 3]) -> [f64; 3] {
    hsl_to_rgb(h, s / 100.0, l / 100.0)
}

/// `[h, w, b]` (whiteness and blackness in `0..=100`) to sRGB.
pub(super) fn hwb_pct_to_rgb([h, w, b]: [f64; 3]) -> [f64; 3] {
    hwb_to_rgb(h, w / 100.0, b / 100.0)
}

/// The saturation (as a fraction) under which an HSL hue is powerless.
const HSL_POWERLESS: f64 = 1.05e-5;

/// sRGB to `[h, s, l]` (CSS Color 4 §7.1 sample code): the hue is NaN
/// when powerless; saturation and lightness in `0..=100`.
pub(super) fn rgb_to_hsl_pct([r, g, b]: [f64; 3]) -> [f64; 3] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let light = (min + max) / 2.0;
    let d = max - min;
    let (mut hue, mut sat) = (f64::NAN, 0.0);
    if d != 0.0 {
        sat = if light == 0.0 || light == 1.0 {
            0.0
        } else {
            (max - light) / light.min(1.0 - light)
        };
        hue = if max == r {
            (g - b) / d + if g < b { 6.0 } else { 0.0 }
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } * 60.0;
    }
    if sat < 0.0 {
        hue += 180.0;
        sat = sat.abs();
    }
    if hue >= 360.0 {
        hue -= 360.0;
    }
    if sat.abs() <= HSL_POWERLESS {
        hue = f64::NAN;
        sat = 0.0;
    }
    [hue, sat * 100.0, light * 100.0]
}

/// sRGB to `[h, w, b]` (whiteness and blackness in `0..=100`), the hue
/// NaN when powerless.
pub(super) fn rgb_to_hwb_pct(rgb: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = rgb;
    // The hue as `rgb_to_hsl_pct` finds it, but without the half turn for
    // negative saturations (out of gamut colours).
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let mut hue = if d == 0.0 {
        f64::NAN
    } else {
        (if max == r {
            (g - b) / d + if g < b { 6.0 } else { 0.0 }
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } * 60.0)
            .rem_euclid(360.0)
    };
    let white = r.min(g).min(b);
    let black = 1.0 - r.max(g).max(b);
    if white + black >= 1.0 - 1e-6 {
        hue = f64::NAN;
    }
    [hue, white * 100.0, black * 100.0]
}

/// The chroma under which an LCH hue is powerless.
const LCH_POWERLESS: f64 = 0.0015;
/// The chroma under which an OKLCh hue is powerless.
const OKLCH_POWERLESS: f64 = 0.000_004;

/// Whether `v` is at most `epsilon`, give or take the precision of the
/// `f32` components are kept in.
fn at_most(v: f64, epsilon: f64) -> bool {
    v <= epsilon * (1.0 + 1e-6)
}

/// Lab to LCH (hue NaN when powerless).
fn lab_to_lch_powerless(lab: [f64; 3], epsilon: f64) -> [f64; 3] {
    let mut lch = lab_to_lch(lab);
    if at_most(lch[1], epsilon) {
        lch[2] = f64::NAN;
    }
    lch
}

/// LCH to Lab, an achromatic colour when the hue is powerless.
fn lch_to_lab_powerless([l, c, h]: [f64; 3], epsilon: f64) -> [f64; 3] {
    if at_most(c, epsilon) {
        [l, 0.0, 0.0]
    } else {
        lch_to_lab([l, c, h])
    }
}

/// Components of `space` (missing ones as 0) to CIE XYZ D65.
pub(super) fn to_xyz(space: ColorSpace, c: [f64; 3]) -> [f64; 3] {
    use ColorSpace as S;
    match space {
        S::LegacySrgb | S::Srgb => mat(&LIN_SRGB_TO_XYZ, c.map(srgb_linear)),
        S::LegacyHsl | S::Hsl => to_xyz(S::Srgb, hsl_pct_to_rgb(c)),
        S::LegacyHwb | S::Hwb => to_xyz(S::Srgb, hwb_pct_to_rgb(c)),
        S::SrgbLinear => mat(&LIN_SRGB_TO_XYZ, c),
        S::DisplayP3 => mat(&LIN_P3_TO_XYZ, c.map(srgb_linear)),
        S::DisplayP3Linear => mat(&LIN_P3_TO_XYZ, c),
        S::A98Rgb => mat(&LIN_A98_TO_XYZ, c.map(a98_linear)),
        S::ProphotoRgb => mat(
            &D50_TO_D65,
            mat(&LIN_PROPHOTO_TO_XYZ_D50, c.map(prophoto_linear)),
        ),
        S::Rec2020 => mat(&LIN_2020_TO_XYZ, c.map(rec2020_linear)),
        S::XyzD50 => mat(&D50_TO_D65, c),
        S::XyzD65 => c,
        S::Lab => mat(&D50_TO_D65, lab_to_xyz_d50(c)),
        S::Lch => mat(
            &D50_TO_D65,
            lab_to_xyz_d50(lch_to_lab_powerless(c, LCH_POWERLESS)),
        ),
        S::Oklab => oklab_to_xyz(c),
        S::Oklch => oklab_to_xyz(lch_to_lab_powerless(c, OKLCH_POWERLESS)),
    }
}

/// CIE XYZ D65 to components of `space` (polar hues NaN when powerless).
pub(super) fn from_xyz(space: ColorSpace, xyz: [f64; 3]) -> [f64; 3] {
    use ColorSpace as S;
    match space {
        S::LegacySrgb | S::Srgb => mat(&XYZ_TO_LIN_SRGB, xyz).map(srgb_gamma),
        S::LegacyHsl | S::Hsl => rgb_to_hsl_pct(from_xyz(S::Srgb, xyz)),
        S::LegacyHwb | S::Hwb => rgb_to_hwb_pct(from_xyz(S::Srgb, xyz)),
        S::SrgbLinear => mat(&XYZ_TO_LIN_SRGB, xyz),
        S::DisplayP3 => mat(&inverse(&LIN_P3_TO_XYZ), xyz).map(srgb_gamma),
        S::DisplayP3Linear => mat(&inverse(&LIN_P3_TO_XYZ), xyz),
        S::A98Rgb => mat(&inverse(&LIN_A98_TO_XYZ), xyz).map(a98_gamma),
        S::ProphotoRgb => {
            mat(&inverse(&LIN_PROPHOTO_TO_XYZ_D50), mat(&D65_TO_D50, xyz)).map(prophoto_gamma)
        }
        S::Rec2020 => mat(&inverse(&LIN_2020_TO_XYZ), xyz).map(rec2020_gamma),
        S::XyzD50 => mat(&D65_TO_D50, xyz),
        S::XyzD65 => xyz,
        S::Lab => xyz_d50_to_lab(mat(&D65_TO_D50, xyz)),
        S::Lch => lab_to_lch_powerless(xyz_d50_to_lab(mat(&D65_TO_D50, xyz)), LCH_POWERLESS),
        S::Oklab => xyz_to_oklab(xyz),
        S::Oklch => lab_to_lch_powerless(xyz_to_oklab(xyz), OKLCH_POWERLESS),
    }
}

/// The analogous-component category of each component (§12.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cat {
    Red,
    Green,
    Blue,
    Light,
    Chroma,
    Hue,
    OppA,
    OppB,
    White,
    Black,
}

fn categories(space: ColorSpace) -> [Cat; 3] {
    use ColorSpace as S;
    match space {
        S::Lab | S::Oklab => [Cat::Light, Cat::OppA, Cat::OppB],
        S::Lch | S::Oklch => [Cat::Light, Cat::Chroma, Cat::Hue],
        S::LegacyHsl | S::Hsl => [Cat::Hue, Cat::Chroma, Cat::Light],
        S::LegacyHwb | S::Hwb => [Cat::Hue, Cat::White, Cat::Black],
        _ => [Cat::Red, Cat::Green, Cat::Blue],
    }
}

/// Whether two spaces share a colour model (converting between them is
/// not a conversion: no carried-forward or powerless components).
pub(super) fn same_model(a: ColorSpace, b: ColorSpace) -> bool {
    use ColorSpace as S;
    let model = |s: ColorSpace| match s {
        S::LegacySrgb | S::Srgb => S::Srgb,
        S::LegacyHsl | S::Hsl => S::Hsl,
        S::LegacyHwb | S::Hwb => S::Hwb,
        s => s,
    };
    model(a) == model(b)
}

/// Converts components (`None` = missing) from one space to another,
/// carrying missing components forward to analogous ones and making
/// powerless hues missing.
pub(super) fn convert_missing(
    from: ColorSpace,
    comps: [Option<f64>; 3],
    to: ColorSpace,
) -> [Option<f64>; 3] {
    use ColorSpace as S;
    if same_model(from, to) {
        return comps;
    }
    let mut raw = comps.map(|c| c.unwrap_or(0.0));
    // A colour whose hue is powerless converts as the grey it is (its
    // chroma or saturation 0), and its hue stays missing in polar spaces.
    let achromatic = match from {
        S::Lch => at_most(raw[1], LCH_POWERLESS),
        S::Oklch => at_most(raw[1], OKLCH_POWERLESS),
        S::Hsl | S::LegacyHsl => at_most(raw[1].abs(), HSL_POWERLESS * 100.0),
        S::Hwb | S::LegacyHwb => raw[1] + raw[2] >= 100.0 * (1.0 - 1e-6),
        _ => false,
    };
    if achromatic && matches!(from, S::Lch | S::Oklch | S::Hsl | S::LegacyHsl) {
        raw[1] = 0.0;
    }
    let mut out = from_xyz(to, to_xyz(from, raw));
    // A powerless hue has no chroma (or saturation) either.
    if let Some(h) = to.hue_index()
        && (achromatic || out[h].is_nan())
    {
        out[h] = f64::NAN;
        if matches!(to, S::Lch | S::Oklch | S::Hsl) {
            out[1] = 0.0;
        }
    }
    let src = categories(from);
    let dst = categories(to);
    let missing = |cat: Cat| {
        src.iter()
            .zip(&comps)
            .any(|(c, v)| *c == cat && v.is_none())
    };
    let all = comps.iter().all(Option::is_none);
    let opp_set = missing(Cat::OppA) && missing(Cat::OppB);
    let polar_set = missing(Cat::Chroma) && missing(Cat::Hue);
    let wb_set = missing(Cat::White) && missing(Cat::Black);
    let lc_set = missing(Cat::Light) && missing(Cat::Chroma);
    let mut result = [None; 3];
    for i in 0..3 {
        let cat = dst[i];
        let carried = all
            || missing(cat)
            || (opp_set && matches!(cat, Cat::Chroma | Cat::Hue))
            || (polar_set && matches!(cat, Cat::OppA | Cat::OppB))
            || (wb_set && matches!(cat, Cat::Light | Cat::Chroma))
            || (lc_set && matches!(cat, Cat::White | Cat::Black));
        if !carried && !out[i].is_nan() {
            result[i] = Some(out[i]);
        }
    }
    result
}
