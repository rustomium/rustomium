//! `color-mix()`: parsing, mixing and serialization.
//!
//! <https://drafts.csswg.org/css-color-5/#color-mix>

use rustomium_css_parser::{ComponentValue, Token};

use super::calc::{self, CalcType};
use super::{
    AbsoluteColor, ColorMix, ColorSpace, MixPercentage, ResolveContext, SpecifiedColor, num,
    parse_color_inner,
};
use crate::computed::HueInterpolation;
use crate::input::{Input, split_commas};

/// Parses the arguments of `color-mix()`: an optional
/// `in <space> [<hue-method> hue]?`, then one or more colours with
/// optional percentages.
pub(super) fn parse(args: &[ComponentValue], depth: u32) -> Option<SpecifiedColor> {
    let parts = split_commas(args);
    let mut items_from = 0;
    let mut space = ColorSpace::Oklab;
    let mut hue = HueInterpolation::Shorter;
    let mut head = Input::new(parts[0]);
    if head.expect_ident("in") {
        space = ColorSpace::from_mix_name(head.ident()?)?;
        if let Some(method) = head.ident() {
            hue = match method.to_ascii_lowercase().as_str() {
                "shorter" => HueInterpolation::Shorter,
                "longer" => HueInterpolation::Longer,
                "increasing" => HueInterpolation::Increasing,
                "decreasing" => HueInterpolation::Decreasing,
                _ => return None,
            };
            if space.hue_index().is_none() || !head.expect_ident("hue") {
                return None;
            }
        }
        if !head.is_exhausted() {
            return None;
        }
        items_from = 1;
    }
    let mut items = Vec::new();
    for part in &parts[items_from..] {
        let mut input = Input::new(part);
        let mut pct = percentage(&mut input);
        let color = parse_color_inner(&mut input, depth + 1)?;
        if pct.is_none() {
            pct = percentage(&mut input);
        }
        if !input.is_exhausted() {
            return None;
        }
        items.push((color, pct));
    }
    if items.is_empty() {
        return None;
    }
    Some(SpecifiedColor::Mix(Box::new(ColorMix {
        space,
        hue,
        items,
    })))
}

/// A mix percentage in `0%..=100%`.
fn percentage(input: &mut Input<'_>) -> Option<MixPercentage> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Percentage(n), _) => (0.0..=100.0)
            .contains(&n.value)
            .then(|| MixPercentage::Value(n.f32())),
        ComponentValue::Function(f) if calc::is_math_function(&f.name) => {
            let (node, ty) = calc::parse(f, &[])?;
            if ty != CalcType::Percentage || node.has_keywords() {
                return None;
            }
            if let calc::Node::Percentage(v) = node
                && !(0.0..=100.0).contains(&v)
            {
                return None;
            }
            Some(MixPercentage::Calc(Box::new(node)))
        }
        _ => None,
    })
}

fn percentage_value(p: &MixPercentage) -> f64 {
    match p {
        MixPercentage::Value(v) => f64::from(*v),
        MixPercentage::Calc(n) => {
            let v = n.eval(&[]);
            if v.is_nan() { 0.0 } else { v.clamp(0.0, 100.0) }
        }
    }
}

/// Normalizes mix percentages (CSS Values 5, "normalize mix
/// percentages"): omitted ones share what the given ones leave of 100%;
/// the weights sum to 1 (or are all 0), with the alpha multiplier for
/// percentages summing to less than 100%.
fn normalize(pcts: &[Option<f64>]) -> (Vec<f64>, f64) {
    let given: f64 = pcts.iter().flatten().sum();
    let omitted = pcts.iter().filter(|p| p.is_none()).count();
    let fill = if omitted > 0 {
        ((100.0 - given) / omitted as f64).max(0.0)
    } else {
        0.0
    };
    let ps: Vec<f64> = pcts.iter().map(|p| p.unwrap_or(fill)).collect();
    let total: f64 = ps.iter().sum();
    if total <= 0.0 {
        return (vec![0.0; ps.len()], 0.0);
    }
    let mult = if total < 100.0 { total / 100.0 } else { 1.0 };
    (ps.iter().map(|p| p / total).collect(), mult)
}

/// The mixed colour.
pub(super) fn resolve(m: &ColorMix, cx: &ResolveContext) -> AbsoluteColor {
    let pcts: Vec<Option<f64>> = m
        .items
        .iter()
        .map(|(_, p)| p.as_ref().map(percentage_value))
        .collect();
    let (weights, mult) = normalize(&pcts);
    let mut acc: Option<(AbsoluteColor, f64)> = None;
    for ((color, _), w) in m.items.iter().zip(weights) {
        let c = color.resolve(cx).convert_missing(m.space);
        acc = Some(match acc {
            None => (c, w),
            Some((a, aw)) => {
                let total = aw + w;
                let t = if total <= 0.0 { 0.5 } else { w / total };
                (interpolate(&a, &c, t, m.space, m.hue), total)
            }
        });
    }
    let Some((mut c, _)) = acc else {
        return AbsoluteColor::srgb(0.0, 0.0, 0.0, 0.0);
    };
    if mult < 1.0 {
        c.alpha = Some(c.alpha.unwrap_or(1.0) * mult as f32);
    }
    c
}

/// Interpolates two colours of `space` at `t` (CSS Color 4 §12):
/// missing components take the other colour's, premultiplied alpha, hue
/// fix-up for polar spaces.
fn interpolate(
    a: &AbsoluteColor,
    b: &AbsoluteColor,
    t: f64,
    space: ColorSpace,
    hue: HueInterpolation,
) -> AbsoluteColor {
    let fill = |x: Option<f32>, y: Option<f32>| -> (Option<f64>, Option<f64>) {
        (x.or(y).map(f64::from), y.or(x).map(f64::from))
    };
    let (aa, ab) = fill(a.alpha, b.alpha);
    let alpha = match (aa, ab) {
        (Some(x), Some(y)) => Some(x + (y - x) * t),
        _ => None,
    };
    let (pa, pb) = (aa.unwrap_or(1.0), ab.unwrap_or(1.0));
    let av = alpha.unwrap_or(1.0);
    let hue_index = space.hue_index();
    let mut comps = [None; 3];
    for (i, out) in comps.iter_mut().enumerate() {
        let (Some(mut x), Some(mut y)) = fill(a.components[i], b.components[i]) else {
            continue;
        };
        *out = Some(if Some(i) == hue_index {
            x = x.rem_euclid(360.0);
            y = y.rem_euclid(360.0);
            match hue {
                HueInterpolation::Shorter => {
                    if y - x > 180.0 {
                        x += 360.0;
                    } else if y - x < -180.0 {
                        y += 360.0;
                    }
                }
                HueInterpolation::Longer => {
                    if 0.0 < y - x && y - x < 180.0 {
                        x += 360.0;
                    } else if -180.0 < y - x && y - x <= 0.0 {
                        y += 360.0;
                    }
                }
                HueInterpolation::Increasing => {
                    if y < x {
                        y += 360.0;
                    }
                }
                HueInterpolation::Decreasing => {
                    if x < y {
                        x += 360.0;
                    }
                }
            }
            (x + (y - x) * t).rem_euclid(360.0) as f32
        } else {
            let (px, py) = (x * pa, y * pb);
            let v = px + (py - px) * t;
            (if av != 0.0 { v / av } else { v }) as f32
        });
    }
    AbsoluteColor {
        space,
        components: comps,
        alpha: alpha.map(|a| a as f32),
    }
}

/// Interpolates two computed colours in Oklab at progress `p` (which
/// may be outside `0..=1`), as transitions of colours that are not all
/// legacy sRGB do (CSS Color 4 §12.1).
pub fn interpolate_oklab(a: &AbsoluteColor, b: &AbsoluteColor, p: f64) -> AbsoluteColor {
    let ca = a.convert_missing(ColorSpace::Oklab);
    let cb = b.convert_missing(ColorSpace::Oklab);
    let mut c = interpolate(&ca, &cb, p, ColorSpace::Oklab, HueInterpolation::Shorter);
    c.components[0] = c.components[0].map(|l| l.clamp(0.0, 1.0));
    c.alpha = c.alpha.map(|a| a.clamp(0.0, 1.0));
    c
}

/// Serializes a specified `color-mix()` (CSS Color 5 §11.1).
pub(super) fn serialize(m: &ColorMix, out: &mut String) {
    out.push_str("color-mix(");
    if m.space != ColorSpace::Oklab || m.hue != HueInterpolation::Shorter {
        out.push_str("in ");
        out.push_str(m.space.color_fn_name());
        let method = match m.hue {
            HueInterpolation::Shorter => "",
            HueInterpolation::Longer => " longer hue",
            HueInterpolation::Increasing => " increasing hue",
            HueInterpolation::Decreasing => " decreasing hue",
        };
        out.push_str(method);
        out.push_str(", ");
    }
    let has_calc = m
        .items
        .iter()
        .any(|(_, p)| matches!(p, Some(MixPercentage::Calc(_))));
    // Without math functions, omitted percentages are filled in, and all
    // left out when every colour gets an equal share.
    let filled: Option<Vec<f64>> = (!has_calc).then(|| {
        let pcts: Vec<Option<f64>> = m
            .items
            .iter()
            .map(|(_, p)| p.as_ref().map(percentage_value))
            .collect();
        let given: f64 = pcts.iter().flatten().sum();
        let omitted = pcts.iter().filter(|p| p.is_none()).count();
        let fill = if omitted > 0 {
            ((100.0 - given) / omitted as f64).max(0.0)
        } else {
            0.0
        };
        pcts.iter().map(|p| p.unwrap_or(fill)).collect()
    });
    let equal = filled.as_ref().is_some_and(|f| {
        let share = 100.0 / f.len() as f64;
        f.iter().all(|p| (p - share).abs() < 0.000_000_5)
    });
    for (i, (color, p)) in m.items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        color.write_specified(out);
        match (&filled, p) {
            (Some(_), _) if equal => {}
            (Some(f), _) => {
                out.push(' ');
                out.push_str(&calc::number(f[i]));
                out.push('%');
            }
            (None, Some(MixPercentage::Value(v))) => {
                out.push(' ');
                out.push_str(&num(*v));
                out.push('%');
            }
            (None, Some(MixPercentage::Calc(n))) => {
                out.push(' ');
                out.push_str(&n.to_css(&[]));
            }
            (None, None) => {}
        }
    }
    out.push(')');
}
