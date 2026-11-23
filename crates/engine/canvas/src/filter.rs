//! The `filter` attribute: CSS filter function lists (Filter Effects 1
//! §6, `<filter-value-list>`) parsed into filter primitives.
//!
//! `url()` references are accepted and ignored (no SVG filters).

use rustomium_gfx::canvas_filter::{
    FilterOp, TransferFn, grayscale_matrix, hue_rotate_matrix, saturate_matrix, sepia_matrix,
};

use crate::color::{Rgba8, parse_color, to_f32};

/// Splits `name(args) name(args) …` into (name, args) pairs, or `None` if
/// the text is not a list of functions.
fn functions(s: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let name = rest[..open].trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        let mut depth = 0usize;
        let mut close = None;
        for (i, ch) in rest[open..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(open + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        out.push((
            name.to_ascii_lowercase(),
            rest[open + 1..close].trim().to_owned(),
        ));
        rest = rest[close + 1..].trim_start();
    }
    (!out.is_empty()).then_some(out)
}

/// A `<number>` or `<percentage>` (as a fraction).
fn amount(s: &str) -> Option<f64> {
    let s = s.trim();
    let v = if let Some(p) = s.strip_suffix('%') {
        p.trim().parse::<f64>().ok()? / 100.0
    } else {
        s.parse::<f64>().ok()?
    };
    v.is_finite().then_some(v)
}

/// A `<length>` in px (unitless only for 0).
fn length(s: &str, font_px: f64) -> Option<f64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let k = match unit {
        "" if n == 0.0 => 1.0,
        "px" => 1.0,
        "em" => font_px,
        "rem" => 16.0,
        "ex" | "ch" => font_px / 2.0,
        "pt" => 4.0 / 3.0,
        "pc" => 16.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        _ => return None,
    };
    let v = n * k;
    v.is_finite().then_some(v)
}

fn angle_deg(s: &str) -> Option<f64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let v = match unit {
        "" if n == 0.0 => 0.0,
        "deg" => n,
        "rad" => n.to_degrees(),
        "grad" => n * 0.9,
        "turn" => n * 360.0,
        _ => return None,
    };
    v.is_finite().then_some(v)
}

/// Splits on whitespace outside parentheses.
fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                cur.push(ch);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn linear(slope: f32, intercept: f32) -> FilterOp {
    let f = TransferFn::Linear(slope, intercept);
    FilterOp::Transfer(Box::new([f.clone(), f.clone(), f, TransferFn::Identity]))
}

/// Parses a `filter` value: `Some(empty)` for `none`, `None` if invalid.
/// `font_px` resolves `em` lengths; `current` is `currentcolor`.
pub fn parse_filter(s: &str, font_px: f64, current: Rgba8) -> Option<Vec<FilterOp>> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut ops = Vec::new();
    for (name, args) in functions(t)? {
        let one = |dflt: f64| -> Option<f64> {
            if args.is_empty() {
                Some(dflt)
            } else {
                amount(&args).filter(|v| *v >= 0.0)
            }
        };
        match name.as_str() {
            "url" => {}
            "blur" => {
                let r = if args.is_empty() {
                    0.0
                } else {
                    length(&args, font_px).filter(|v| *v >= 0.0)?
                };
                if r > 0.0 {
                    ops.push(FilterOp::Blur(r, r));
                }
            }
            "brightness" => ops.push(linear(one(1.0)? as f32, 0.0)),
            "contrast" => {
                let a = one(1.0)? as f32;
                ops.push(linear(a, 0.5 - 0.5 * a));
            }
            "grayscale" => ops.push(FilterOp::ColorMatrix(grayscale_matrix(one(1.0)? as f32))),
            "sepia" => ops.push(FilterOp::ColorMatrix(sepia_matrix(one(1.0)? as f32))),
            "saturate" => ops.push(FilterOp::ColorMatrix(saturate_matrix(one(1.0)? as f32))),
            "invert" => {
                let a = one(1.0)?.min(1.0) as f32;
                let f = TransferFn::Table(vec![a, 1.0 - a]);
                ops.push(FilterOp::Transfer(Box::new([
                    f.clone(),
                    f.clone(),
                    f,
                    TransferFn::Identity,
                ])));
            }
            "opacity" => {
                let a = one(1.0)?.min(1.0) as f32;
                ops.push(FilterOp::Transfer(Box::new([
                    TransferFn::Identity,
                    TransferFn::Identity,
                    TransferFn::Identity,
                    TransferFn::Table(vec![0.0, a]),
                ])));
            }
            "hue-rotate" => {
                let d = if args.is_empty() {
                    0.0
                } else {
                    angle_deg(&args)?
                };
                ops.push(FilterOp::ColorMatrix(hue_rotate_matrix(d as f32)));
            }
            "drop-shadow" => {
                let mut lengths = Vec::new();
                let mut color = None;
                // How many lengths preceded the colour.
                let mut color_at = 0usize;
                for tok in tokens(&args) {
                    if let Some(l) = length(&tok, font_px) {
                        if color.is_some() && color_at > 0 {
                            // `<color>` must come before or after all lengths.
                            return None;
                        }
                        lengths.push(l);
                    } else if color.is_none() {
                        color = Some(parse_color(&tok, current)?);
                        color_at = lengths.len();
                    } else {
                        return None;
                    }
                }
                if !(2..=3).contains(&lengths.len()) {
                    return None;
                }
                let blur = lengths.get(2).copied().unwrap_or(0.0);
                if blur < 0.0 {
                    return None;
                }
                let c = to_f32(color.unwrap_or(current));
                let un = if c[3] > 0.0 {
                    [c[0] / c[3], c[1] / c[3], c[2] / c[3], c[3]]
                } else {
                    [0.0; 4]
                };
                ops.push(FilterOp::DropShadow {
                    dx: lengths[0],
                    dy: lengths[1],
                    sigma: (blur, blur),
                    color: un,
                });
            }
            _ => return None,
        }
    }
    Some(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_rejects() {
        let black = [0, 0, 0, 255];
        assert_eq!(parse_filter("none", 10.0, black), Some(Vec::new()));
        assert_eq!(
            parse_filter("blur(  5px)", 10.0, black),
            Some(vec![FilterOp::Blur(5.0, 5.0)])
        );
        assert!(parse_filter("blur(10)", 10.0, black).is_none());
        assert!(parse_filter("blur 10px", 10.0, black).is_none());
        assert!(parse_filter("inherit", 10.0, black).is_none());
        assert!(parse_filter("", 10.0, black).is_none());
        assert!(parse_filter("brightness(-1)", 10.0, black).is_none());
        let ops = parse_filter("drop-shadow(red 2px 3px 4px) grayscale(50%)", 10.0, black).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(parse_filter("drop-shadow(2px)", 10.0, black).is_none());
        assert!(parse_filter("url(#f)", 10.0, black).is_some());
    }
}
