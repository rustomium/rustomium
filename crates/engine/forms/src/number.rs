//! Numbers as HTML uses them: the rules for parsing floating-point number
//! values, their serialization, and the `step` machinery of `number` and
//! `range` inputs (HTML §2.3.4.3, §4.10.5.3.7).

/// Parses a valid floating-point number (strict: what `type=number`
/// accepts as a value): `-?digits(.digits)?([eE][+-]?digits)?` or
/// `-?.digits…`.
///
/// <https://html.spec.whatwg.org/multipage/common-microsyntaxes.html#valid-floating-point-number>
pub fn parse_valid_float(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let f = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - f;
        if frac_digits == 0 {
            return None;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let e = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == e {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    let v: f64 = s.parse().ok()?;
    v.is_finite().then_some(v)
}

/// The rules for parsing floating-point number values (lenient: leading
/// whitespace skipped, trailing garbage ignored), used for `min`, `max`
/// and `step` attributes.
///
/// <https://html.spec.whatwg.org/multipage/common-microsyntaxes.html#rules-for-parsing-floating-point-number-values>
pub fn parse_float_lenient(s: &str) -> Option<f64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    let start_digits = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut end = i;
    if i < b.len() && b[i] == b'.' {
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 {
            end = j;
        } else if end == start_digits {
            return None;
        }
        i = j;
    }
    if end == start_digits {
        return None;
    }
    if i == end && i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let d = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > d {
            end = j;
        }
    }
    let v: f64 = s[..end].trim_start_matches('+').parse().ok()?;
    v.is_finite().then_some(v)
}

/// The best representation of a number as a floating-point number
/// (like JavaScript's `Number.prototype.toString`).
pub fn serialize_float(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if v.fract() == 0.0 && v.abs() < 1e21 {
        return format!("{v:.0}");
    }
    if v.abs() >= 1e21 || v.abs() < 1e-6 {
        let e = format!("{v:e}");
        return match e.split_once('e') {
            Some((m, x)) if !x.starts_with('-') => format!("{m}e+{x}"),
            _ => e,
        };
    }
    format!("{v}")
}

/// The step parameters of a numeric input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StepInfo {
    /// The allowed value step (`None`: `step="any"`).
    pub step: Option<f64>,
    /// The step base.
    pub base: f64,
    /// The minimum (`None`: no minimum).
    pub min: Option<f64>,
    /// The maximum (`None`: no maximum).
    pub max: Option<f64>,
}

impl StepInfo {
    /// Step parameters from the `step`, `min`, `max` and `value`
    /// attributes, with the type's default step (`1`) and range defaults
    /// (`0`..`100` for `range`).
    pub fn new(
        step_attr: Option<&str>,
        min_attr: Option<&str>,
        max_attr: Option<&str>,
        value_attr: Option<&str>,
        is_range: bool,
    ) -> StepInfo {
        let mut min = min_attr.and_then(parse_float_lenient);
        let mut max = max_attr.and_then(parse_float_lenient);
        if is_range {
            let lo = min.unwrap_or(0.0);
            let mut hi = max.unwrap_or(100.0);
            if hi < lo {
                hi = lo;
            }
            min = Some(lo);
            max = Some(hi);
        }
        let step = match step_attr {
            Some(s) if s.trim().eq_ignore_ascii_case("any") => None,
            Some(s) => match parse_float_lenient(s) {
                Some(v) if v > 0.0 => Some(v),
                _ => Some(1.0),
            },
            None => Some(1.0),
        };
        let base = min
            .or_else(|| value_attr.and_then(parse_float_lenient))
            .unwrap_or(0.0);
        StepInfo {
            step,
            base,
            min,
            max,
        }
    }

    /// Whether `v` is on a step (with a tolerance for floating-point error).
    pub fn matches_step(&self, v: f64) -> bool {
        let Some(step) = self.step else {
            return true;
        };
        let n = (v - self.base) / step;
        (n - n.round()).abs() < 1e-7
    }

    /// The nearest allowed value to `v` (ties round up), clamped to the
    /// range; used by `range` inputs whose value must always be valid.
    pub fn clamp_to_step(&self, v: f64) -> f64 {
        let mut v = v;
        if let Some(step) = self.step {
            let n = ((v - self.base) / step + 0.5).floor();
            v = self.base + n * step;
            if let Some(max) = self.max
                && v > max
            {
                v -= step * ((v - max) / step).ceil();
            }
        }
        if let Some(min) = self.min {
            v = v.max(min);
        }
        if let Some(max) = self.max
            && v > max
            && self.min.is_none_or(|m| max >= m)
        {
            v = max;
        }
        round_float(v)
    }

    /// `stepUp(n)` / `stepDown(-n)` from `value` (HTML §4.10.5.4 "step up
    /// or down" algorithm). `None` if stepping is not possible.
    pub fn step_by(&self, value: Option<f64>, n: f64) -> Option<f64> {
        let step = self.step?;
        if let (Some(min), Some(max)) = (self.min, self.max)
            && min > max
        {
            return None;
        }
        let mut v = value.unwrap_or(0.0);
        if !self.matches_step(v) {
            // Snap to the step in the direction of travel.
            let k = (v - self.base) / step;
            v = self.base + if n > 0.0 { k.floor() } else { k.ceil() } * step;
        } else {
            v += step * n;
        }
        if let Some(min) = self.min
            && v < min
        {
            v = self.base + ((min - self.base) / step).ceil() * step;
        }
        if let Some(max) = self.max
            && v > max
        {
            v = self.base + ((max - self.base) / step).floor() * step;
        }
        Some(round_float(v))
    }
}

/// Rounds away tiny binary floating-point errors (`0.1 + 0.2`).
fn round_float(v: f64) -> f64 {
    let r = (v * 1e10).round() / 1e10;
    if (r - v).abs() < 1e-9 { r } else { v }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_floats() {
        assert_eq!(parse_valid_float("1"), Some(1.0));
        assert_eq!(parse_valid_float("-1.5e3"), Some(-1500.0));
        assert_eq!(parse_valid_float(".5"), Some(0.5));
        assert_eq!(parse_valid_float("1."), None);
        assert_eq!(parse_valid_float("+1"), None);
        assert_eq!(parse_valid_float(" 1"), None);
        assert_eq!(parse_valid_float("1e"), None);
        assert_eq!(parse_valid_float("abc"), None);
        assert_eq!(parse_valid_float(""), None);
    }

    #[test]
    fn lenient_floats() {
        assert_eq!(parse_float_lenient("  12px"), Some(12.0));
        assert_eq!(parse_float_lenient("1.5e2x"), Some(150.0));
        assert_eq!(parse_float_lenient("x"), None);
        assert_eq!(parse_float_lenient("-.5"), Some(-0.5));
    }

    #[test]
    fn serialization() {
        assert_eq!(serialize_float(1.0), "1");
        assert_eq!(serialize_float(0.1), "0.1");
        assert_eq!(serialize_float(-2.5), "-2.5");
        assert_eq!(serialize_float(1e21), "1e+21");
    }

    #[test]
    fn stepping() {
        let s = StepInfo::new(Some("0.1"), Some("0"), Some("1"), None, false);
        assert_eq!(s.step_by(Some(0.2), 1.0), Some(0.3));
        assert_eq!(s.step_by(Some(1.0), 1.0), Some(1.0));
        assert_eq!(s.step_by(Some(0.0), -1.0), Some(0.0));
        assert!(s.matches_step(0.3));
        assert!(!s.matches_step(0.35));
        let r = StepInfo::new(None, None, None, None, true);
        assert_eq!(r.clamp_to_step(150.0), 100.0);
        assert_eq!(r.clamp_to_step(49.6), 50.0);
        let any = StepInfo::new(Some("any"), None, None, None, false);
        assert_eq!(any.step_by(Some(1.0), 1.0), None);
    }
}
