//! Easing functions (CSS Easing Functions 2).
//!
//! <https://drafts.csswg.org/css-easing-2/>

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};

use crate::input::{Input, split_commas};

/// `<step-position>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum StepPosition {
    JumpStart,
    JumpEnd,
    JumpNone,
    JumpBoth,
}

/// A computed `<easing-function>`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum EasingFunction {
    /// `linear` (the identity).
    #[default]
    Linear,
    /// `cubic-bezier(x1, y1, x2, y2)` (also the `ease*` keywords).
    CubicBezier(f32, f32, f32, f32),
    /// `steps(n, position)` (also `step-start` / `step-end`).
    Steps(u32, StepPosition),
    /// `linear(…)`: control points (input, output), inputs non-decreasing.
    LinearPoints(Arc<[(f32, f32)]>),
}

impl EasingFunction {
    /// The computed value as CSS text.
    pub fn to_css(&self) -> String {
        // (Every digit: scripts hand these texts back to the engine.)
        let n = |v: f32| {
            if v == 0.0 {
                "0".to_owned()
            } else {
                format!("{v}")
            }
        };
        match self {
            EasingFunction::Linear => "linear".into(),
            EasingFunction::CubicBezier(a, b, c, d) => {
                match (*a, *b, *c, *d) {
                    (0.25, 0.1, 0.25, 1.0) => return "ease".into(),
                    (0.42, 0.0, 1.0, 1.0) => return "ease-in".into(),
                    (0.0, 0.0, 0.58, 1.0) => return "ease-out".into(),
                    (0.42, 0.0, 0.58, 1.0) => return "ease-in-out".into(),
                    _ => {}
                }
                format!("cubic-bezier({}, {}, {}, {})", n(*a), n(*b), n(*c), n(*d))
            }
            EasingFunction::Steps(count, at) => match at {
                StepPosition::JumpStart => format!("steps({count}, start)"),
                StepPosition::JumpEnd => format!("steps({count})"),
                StepPosition::JumpNone => format!("steps({count}, jump-none)"),
                StepPosition::JumpBoth => format!("steps({count}, jump-both)"),
            },
            EasingFunction::LinearPoints(points) => {
                let points: Vec<String> = points
                    .iter()
                    .map(|(x, y)| format!("{} {}%", n(*y), n(x * 100.0)))
                    .collect();
                format!("linear({})", points.join(", "))
            }
        }
    }

    /// `ease`, the initial value of the timing-function properties.
    pub const EASE: EasingFunction = EasingFunction::CubicBezier(0.25, 0.1, 0.25, 1.0);

    /// The output progress for input progress `t`; `before_flag` is set
    /// when the animation is in its before phase (step functions with a
    /// jump at the start).
    ///
    /// <https://drafts.csswg.org/css-easing-2/#step-easing-algo>
    pub fn evaluate(&self, t: f64, before_flag: bool) -> f64 {
        match *self {
            EasingFunction::Linear => t,
            EasingFunction::CubicBezier(x1, y1, x2, y2) => {
                cubic_bezier(x1 as f64, y1 as f64, x2 as f64, y2 as f64, t)
            }
            EasingFunction::Steps(n, pos) => {
                let n = n.max(1) as f64;
                let mut step = (t * n).floor();
                if matches!(pos, StepPosition::JumpStart | StepPosition::JumpBoth) {
                    step += 1.0;
                }
                if before_flag && (t * n).fract() == 0.0 {
                    step -= 1.0;
                }
                if t >= 0.0 && step < 0.0 {
                    step = 0.0;
                }
                let jumps = match pos {
                    StepPosition::JumpStart | StepPosition::JumpEnd => n,
                    StepPosition::JumpNone => (n - 1.0).max(1.0),
                    StepPosition::JumpBoth => n + 1.0,
                };
                if t <= 1.0 && step > jumps {
                    step = jumps;
                }
                step / jumps
            }
            EasingFunction::LinearPoints(ref pts) => linear_points(pts, t),
        }
    }
}

/// Evaluates a cubic Bézier timing function (endpoints (0,0) and (1,1)).
fn cubic_bezier(x1: f64, y1: f64, x2: f64, y2: f64, x: f64) -> f64 {
    // Outside [0, 1], extrapolate along the tangent at the end points.
    if x <= 0.0 {
        let slope = if x1 > 0.0 {
            y1 / x1
        } else if y1 == 0.0 && x2 > 0.0 {
            y2 / x2
        } else if y1 == 0.0 && y2 == 0.0 {
            // (Both control points at the end: a line.)
            1.0
        } else {
            0.0
        };
        return slope * x;
    }
    if x >= 1.0 {
        let slope = if x2 < 1.0 {
            (y2 - 1.0) / (x2 - 1.0)
        } else if y2 == 1.0 && x1 < 1.0 {
            (y1 - 1.0) / (x1 - 1.0)
        } else if y2 == 1.0 && y1 == 1.0 {
            1.0
        } else {
            0.0
        };
        return 1.0 + slope * (x - 1.0);
    }
    let cx = 3.0 * x1;
    let bx = 3.0 * (x2 - x1) - cx;
    let ax = 1.0 - cx - bx;
    let cy = 3.0 * y1;
    let by = 3.0 * (y2 - y1) - cy;
    let ay = 1.0 - cy - by;
    let sample_x = |t: f64| ((ax * t + bx) * t + cx) * t;
    let sample_dx = |t: f64| (3.0 * ax * t + 2.0 * bx) * t + cx;
    // Newton-Raphson, then bisection.
    let mut t = x;
    for _ in 0..8 {
        let err = sample_x(t) - x;
        if err.abs() < 1e-7 {
            return ((ay * t + by) * t + cy) * t;
        }
        let d = sample_dx(t);
        if d.abs() < 1e-6 {
            break;
        }
        t -= err / d;
    }
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    t = x;
    for _ in 0..64 {
        let v = sample_x(t);
        if (v - x).abs() < 1e-7 {
            break;
        }
        if v < x {
            lo = t;
        } else {
            hi = t;
        }
        t = (lo + hi) / 2.0;
    }
    ((ay * t + by) * t + cy) * t
}

/// <https://drafts.csswg.org/css-easing-2/#linear-easing-function-output>
fn linear_points(pts: &[(f32, f32)], t: f64) -> f64 {
    let Some(&first) = pts.first() else {
        return t;
    };
    if pts.len() == 1 {
        return first.1 as f64;
    }
    // Pick the segment: the last point whose input is <= t (extrapolating
    // past either end with the outermost segment).
    let mut i = 0;
    while i + 2 < pts.len() && (pts[i + 1].0 as f64) <= t {
        i += 1;
    }
    // Several points at the same input as t: the last one wins.
    if (t - pts[i + 1].0 as f64).abs() < 1e-12 {
        let mut j = i + 1;
        while j + 1 < pts.len() && (pts[j + 1].0 as f64 - t).abs() < 1e-12 {
            j += 1;
        }
        return pts[j].1 as f64;
    }
    let (a, b) = (pts[i], pts[i + 1]);
    let (x0, y0, x1, y1) = (a.0 as f64, a.1 as f64, b.0 as f64, b.1 as f64);
    if (x1 - x0).abs() < 1e-12 {
        return y1;
    }
    y0 + (t - x0) / (x1 - x0) * (y1 - y0)
}

/// Parses an `<easing-function>`.
pub fn parse_easing(input: &mut Input<'_>) -> Option<EasingFunction> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Ident(id), _) => {
            Some(match id.to_ascii_lowercase().as_str() {
                "linear" => EasingFunction::Linear,
                "ease" => EasingFunction::EASE,
                "ease-in" => EasingFunction::CubicBezier(0.42, 0.0, 1.0, 1.0),
                "ease-out" => EasingFunction::CubicBezier(0.0, 0.0, 0.58, 1.0),
                "ease-in-out" => EasingFunction::CubicBezier(0.42, 0.0, 0.58, 1.0),
                "step-start" => EasingFunction::Steps(1, StepPosition::JumpStart),
                "step-end" => EasingFunction::Steps(1, StepPosition::JumpEnd),
                _ => return None,
            })
        }
        ComponentValue::Function(f) => {
            let args = Input::new(&f.arguments);
            let parts = split_commas(args.rest());
            match f.name.to_ascii_lowercase().as_str() {
                "cubic-bezier" => {
                    if parts.len() != 4 {
                        return None;
                    }
                    let mut v = [0f32; 4];
                    for (k, p) in parts.iter().enumerate() {
                        let mut pi = Input::new(p);
                        v[k] = number(&mut pi)?;
                        if !pi.is_exhausted() {
                            return None;
                        }
                    }
                    if !(0.0..=1.0).contains(&v[0]) || !(0.0..=1.0).contains(&v[2]) {
                        return None;
                    }
                    Some(EasingFunction::CubicBezier(v[0], v[1], v[2], v[3]))
                }
                "steps" => {
                    if parts.is_empty() || parts.len() > 2 {
                        return None;
                    }
                    let mut pi = Input::new(parts[0]);
                    let n = match pi.next()? {
                        ComponentValue::Token(Token::Number(n), _)
                            if n.value.fract() == 0.0 && n.value >= 1.0 =>
                        {
                            n.value.min(u32::MAX as f64) as u32
                        }
                        _ => return None,
                    };
                    if !pi.is_exhausted() {
                        return None;
                    }
                    let pos = if let Some(p) = parts.get(1) {
                        let mut pi = Input::new(p);
                        let id = pi.ident()?.to_ascii_lowercase();
                        if !pi.is_exhausted() {
                            return None;
                        }
                        match id.as_str() {
                            "jump-start" | "start" => StepPosition::JumpStart,
                            "jump-end" | "end" => StepPosition::JumpEnd,
                            "jump-none" => StepPosition::JumpNone,
                            "jump-both" => StepPosition::JumpBoth,
                            _ => return None,
                        }
                    } else {
                        StepPosition::JumpEnd
                    };
                    if pos == StepPosition::JumpNone && n < 2 {
                        return None;
                    }
                    Some(EasingFunction::Steps(n, pos))
                }
                "linear" => parse_linear(&parts),
                _ => None,
            }
        }
        _ => None,
    })
}

fn number(i: &mut Input<'_>) -> Option<f32> {
    match i.next()? {
        ComponentValue::Token(Token::Number(n), _) => Some(n.f32()),
        _ => None,
    }
}

/// `linear(<linear-stop-list>)`.
///
/// <https://drafts.csswg.org/css-easing-2/#linear-easing-function-parsing>
fn parse_linear(parts: &[&[ComponentValue]]) -> Option<EasingFunction> {
    if parts.is_empty() {
        return None;
    }
    // (output, inputs given)
    let mut stops: Vec<(f32, Option<f32>)> = Vec::new();
    for p in parts {
        let mut i = Input::new(p);
        let mut out = None;
        let mut ins = Vec::new();
        while !i.is_exhausted() {
            match i.next()? {
                ComponentValue::Token(Token::Number(n), _) if out.is_none() => out = Some(n.f32()),
                ComponentValue::Token(Token::Percentage(n), _) if ins.len() < 2 => {
                    ins.push(n.f32() / 100.0);
                }
                _ => return None,
            }
        }
        let out = out?;
        if ins.is_empty() {
            stops.push((out, None));
        } else {
            for x in ins {
                stops.push((out, Some(x)));
            }
        }
    }
    let n = stops.len();
    if n == 0 {
        return None;
    }
    // Missing first/last inputs are 0/1; inputs never decrease.
    if stops[0].1.is_none() {
        stops[0].1 = Some(0.0);
    }
    if n > 1 && stops[n - 1].1.is_none() {
        stops[n - 1].1 = Some(1.0);
    }
    let mut largest = f32::MIN;
    for s in &mut stops {
        if let Some(x) = s.1 {
            let x = x.max(largest);
            s.1 = Some(x);
            largest = x;
        }
    }
    // Runs of missing inputs are spaced evenly.
    let mut k = 0;
    while k < n {
        if stops[k].1.is_none() {
            let start = k - 1;
            let mut end = k;
            while stops[end].1.is_none() {
                end += 1;
            }
            let (a, b) = (stops[start].1.unwrap_or(0.0), stops[end].1.unwrap_or(1.0));
            let span = (end - start) as f32;
            for (m, s) in stops.iter_mut().enumerate().take(end).skip(start + 1) {
                s.1 = Some(a + (b - a) * (m - start) as f32 / span);
            }
            k = end;
        }
        k += 1;
    }
    let pts: Vec<(f32, f32)> = stops.iter().map(|s| (s.1.unwrap_or(0.0), s.0)).collect();
    Some(EasingFunction::LinearPoints(pts.into()))
}

/// Serializes an easing function.
pub fn serialize_easing(e: &EasingFunction) -> String {
    match *e {
        EasingFunction::Linear => "linear".into(),
        EasingFunction::CubicBezier(a, b, c, d) => match (a, b, c, d) {
            (0.25, 0.1, 0.25, 1.0) => "ease".into(),
            (0.42, 0.0, 1.0, 1.0) => "ease-in".into(),
            (0.0, 0.0, 0.58, 1.0) => "ease-out".into(),
            (0.42, 0.0, 0.58, 1.0) => "ease-in-out".into(),
            _ => format!("cubic-bezier({a}, {b}, {c}, {d})"),
        },
        EasingFunction::Steps(n, p) => match p {
            StepPosition::JumpEnd => format!("steps({n})"),
            StepPosition::JumpStart => format!("steps({n}, start)"),
            StepPosition::JumpNone => format!("steps({n}, jump-none)"),
            StepPosition::JumpBoth => format!("steps({n}, jump-both)"),
        },
        EasingFunction::LinearPoints(ref pts) => {
            let items: Vec<String> = pts
                .iter()
                .map(|(x, y)| format!("{y} {}%", x * 100.0))
                .collect();
            format!("linear({})", items.join(", "))
        }
    }
}

/// Parses an easing function from text (for `element.animate()`).
pub fn parse_easing_str(text: &str) -> Option<EasingFunction> {
    let values = rustomium_css_parser::parse_component_values(text).output;
    let mut input = Input::new(&values);
    let e = parse_easing(&mut input)?;
    input.is_exhausted().then_some(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_and_functions() {
        let e = parse_easing_str("ease").unwrap();
        assert!((e.evaluate(0.5, false) - 0.8024).abs() < 1e-3);
        let l = parse_easing_str("linear").unwrap();
        assert_eq!(l.evaluate(0.3, false), 0.3);
        let s = parse_easing_str("steps(4)").unwrap();
        assert_eq!(s.evaluate(0.3, false), 0.25);
        let s = parse_easing_str("steps(4, jump-start)").unwrap();
        assert_eq!(s.evaluate(0.3, false), 0.5);
        let s = parse_easing_str("step-end").unwrap();
        assert_eq!(s.evaluate(0.99, false), 0.0);
        assert_eq!(s.evaluate(1.0, false), 1.0);
        let lp = parse_easing_str("linear(0, 0.25 75%, 1)").unwrap();
        assert!((lp.evaluate(0.75, false) - 0.25).abs() < 1e-6);
        assert!((lp.evaluate(0.875, false) - 0.625).abs() < 1e-6);
        assert!(parse_easing_str("cubic-bezier(2, 0, 0, 1)").is_none());
        assert!(parse_easing_str("steps(1, jump-none)").is_none());
        let cb = parse_easing_str("cubic-bezier(0, 0, 1, 1)").unwrap();
        assert!((cb.evaluate(0.37, false) - 0.37).abs() < 1e-4);
    }
}
