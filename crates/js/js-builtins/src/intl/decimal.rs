//! Number formatting core shared by `NumberFormat`, `PluralRules` and
//! `DurationFormat`: Intl mathematical values, digit options
//! (SetNumberFormatDigitOptions) and rounding (FormatNumericToString),
//! implemented on `fixed_decimal::Decimal`.

use fixed_decimal::{
    Decimal, RoundingIncrement, Sign, SignedRoundingMode, UnsignedDecimal, UnsignedRoundingMode,
};
use oxide_js_vm::conv::number_to_jsstr;
use oxide_js_vm::{JsResult, ObjRef, Value, Vm};

use super::{default_number_option, get_number_option, get_raw, get_string_option, put};

/// An Intl mathematical value (ToIntlMathematicalValue).
#[derive(Debug, Clone)]
pub(crate) enum MathValue {
    /// NaN.
    NaN,
    /// ±∞ (`true` = negative).
    Inf(bool),
    /// A finite value (the sign of zero is kept in the decimal's sign).
    Finite(Decimal),
}

impl MathValue {
    /// Whether the value is negative (including -0 and -∞).
    pub(crate) fn is_negative(&self) -> bool {
        match self {
            MathValue::NaN => false,
            MathValue::Inf(n) => *n,
            MathValue::Finite(d) => d.sign == Sign::Negative,
        }
    }

    /// An approximation as f64 (comparisons, plural selection fallbacks).
    pub(crate) fn to_f64(&self) -> f64 {
        match self {
            MathValue::NaN => f64::NAN,
            MathValue::Inf(true) => f64::NEG_INFINITY,
            MathValue::Inf(false) => f64::INFINITY,
            MathValue::Finite(d) => d.to_string().parse().unwrap_or(0.0),
        }
    }
}

/// Parses the canonical digits/exponent form produced by
/// [`normalize_decimal_string`].
fn decimal_from_parts(neg: bool, int: &str, frac: &str, exp: i64) -> MathValue {
    let int = int.trim_start_matches('0');
    let frac_t = frac.trim_end_matches('0');
    if int.is_empty() && frac_t.is_empty() {
        let mut d = Decimal::from(0);
        if neg {
            d.sign = Sign::Negative;
        }
        return MathValue::Finite(d);
    }
    // Magnitudes beyond fixed_decimal's i16 range: clamp to ±∞ / 0.
    let digits_exp = exp + int.len() as i64;
    if digits_exp > 30_000 {
        return MathValue::Inf(neg);
    }
    if digits_exp < -30_000 {
        let mut d = Decimal::from(0);
        if neg {
            d.sign = Sign::Negative;
        }
        return MathValue::Finite(d);
    }
    let mut s = String::with_capacity(int.len() + frac.len() + 8);
    if neg {
        s.push('-');
    }
    if int.is_empty() {
        s.push('0');
    } else {
        s.push_str(int);
    }
    if !frac_t.is_empty() {
        s.push('.');
        s.push_str(frac_t);
    }
    if exp != 0 {
        s.push('e');
        s.push_str(&exp.to_string());
    }
    match Decimal::try_from_str(&s) {
        Ok(d) => MathValue::Finite(d),
        Err(_) => MathValue::NaN,
    }
}

/// Parses a StrDecimalLiteral-ish string (`[+-]digits[.digits][e[+-]digits]`).
fn parse_decimal_literal(s: &str) -> Option<MathValue> {
    let (neg, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if body == "Infinity" {
        return Some(MathValue::Inf(neg));
    }
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (int, frac) = match mant.find('.') {
        Some(i) => (&mant[..i], &mant[i + 1..]),
        None => (mant, ""),
    };
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    if !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let exp = match exp {
        None => 0i64,
        Some(e) => {
            let (en, ed) = match e.as_bytes().first()? {
                b'-' => (true, &e[1..]),
                b'+' => (false, &e[1..]),
                _ => (false, e),
            };
            if ed.is_empty() || !ed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let v: i64 = ed.parse().unwrap_or(i64::MAX / 4).min(1_000_000_000);
            if en { -v } else { v }
        }
    };
    let exp = exp - frac.len() as i64;
    let digits = format!("{int}{frac}");
    Some(decimal_from_parts(neg, &digits, "", exp))
}

/// The value of a finite Number.
pub(crate) fn from_f64(x: f64) -> MathValue {
    if x.is_nan() {
        return MathValue::NaN;
    }
    if x.is_infinite() {
        return MathValue::Inf(x < 0.0);
    }
    if x == 0.0 {
        let mut d = Decimal::from(0);
        if x.is_sign_negative() {
            d.sign = Sign::Negative;
        }
        return MathValue::Finite(d);
    }
    let s = number_to_jsstr(x).to_rust_string();
    parse_decimal_literal(&s).unwrap_or(MathValue::NaN)
}

/// StringToNumber with arbitrary precision (ToIntlMathematicalValue).
pub(crate) fn from_string(s: &str) -> MathValue {
    let t = s.trim_matches(|c: char| {
        c.is_whitespace() || c == '\u{feff}' || c == '\u{2028}' || c == '\u{2029}'
    });
    if t.is_empty() {
        return MathValue::Finite(Decimal::from(0));
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty() {
                return MathValue::NaN;
            }
            let mut acc = oxide_js_vm::bigint::BigInt::zero();
            let Some(b) = oxide_js_vm::bigint::BigInt::parse_digits(rest, radix) else {
                return MathValue::NaN;
            };
            acc = b.add(&acc);
            return from_decimal_string(&acc.to_string_radix(10));
        }
    }
    parse_decimal_literal(t).unwrap_or(MathValue::NaN)
}

fn from_decimal_string(s: &str) -> MathValue {
    parse_decimal_literal(s).unwrap_or(MathValue::NaN)
}

/// ToIntlMathematicalValue (§15.5.16).
pub(crate) fn to_intl_mv(vm: &mut Vm, v: &Value) -> JsResult<MathValue> {
    let prim = match v {
        Value::Object(_) => vm.to_primitive(v, oxide_js_vm::conv::Hint::Number)?,
        _ => v.clone(),
    };
    match &prim {
        Value::BigInt(b) => Ok(from_decimal_string(&b.to_string_radix(10))),
        Value::String(s) => Ok(from_string(&s.to_rust_string())),
        _ => {
            let n = vm.to_number(&prim)?;
            Ok(from_f64(n))
        }
    }
}

/// The rounding type of a digit-option record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoundingType {
    FractionDigits,
    SignificantDigits,
    MorePrecision,
    LessPrecision,
}

/// The digit options of an Intl number formatter (SetNumberFormatDigitOptions).
#[derive(Debug, Clone)]
pub(crate) struct DigitOptions {
    pub(crate) min_integer: u8,
    pub(crate) min_fraction: Option<u8>,
    pub(crate) max_fraction: Option<u8>,
    pub(crate) min_significant: Option<u8>,
    pub(crate) max_significant: Option<u8>,
    pub(crate) rounding_type: RoundingType,
    pub(crate) computed_priority: &'static str,
    pub(crate) rounding_increment: u32,
    pub(crate) rounding_mode: String,
    pub(crate) trailing_zero_display: String,
}

impl Default for DigitOptions {
    fn default() -> Self {
        DigitOptions {
            min_integer: 1,
            min_fraction: Some(0),
            max_fraction: Some(3),
            min_significant: None,
            max_significant: None,
            rounding_type: RoundingType::FractionDigits,
            computed_priority: "auto",
            rounding_increment: 1,
            rounding_mode: "halfExpand".into(),
            trailing_zero_display: "auto".into(),
        }
    }
}

const ROUNDING_MODES: &[&str] = &[
    "ceil",
    "floor",
    "expand",
    "trunc",
    "halfCeil",
    "halfFloor",
    "halfExpand",
    "halfTrunc",
    "halfEven",
];

/// SetNumberFormatDigitOptions (§15.1.3).
pub(crate) fn set_digit_options(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    mnfd_default: u8,
    mxfd_default: u8,
    compact: bool,
) -> JsResult<DigitOptions> {
    let mnid = get_number_option(vm, opts, "minimumIntegerDigits", 1.0, 21.0, Some(1.0))?
        .unwrap_or(1.0) as u8;
    let mnfd = get_raw(vm, opts, "minimumFractionDigits")?;
    let mxfd = get_raw(vm, opts, "maximumFractionDigits")?;
    let mnsd = get_raw(vm, opts, "minimumSignificantDigits")?;
    let mxsd = get_raw(vm, opts, "maximumSignificantDigits")?;
    let inc = get_number_option(vm, opts, "roundingIncrement", 1.0, 5000.0, Some(1.0))?
        .unwrap_or(1.0) as u32;
    if ![
        1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000,
    ]
    .contains(&inc)
    {
        return Err(vm.range_error("roundingIncrement value is out of range."));
    }
    let mode = get_string_option(vm, opts, "roundingMode", ROUNDING_MODES, Some("halfExpand"))?
        .unwrap_or_default();
    let priority = get_string_option(
        vm,
        opts,
        "roundingPriority",
        &["auto", "morePrecision", "lessPrecision"],
        Some("auto"),
    )?
    .unwrap_or_default();
    let tzd = get_string_option(
        vm,
        opts,
        "trailingZeroDisplay",
        &["auto", "stripIfInteger"],
        Some("auto"),
    )?
    .unwrap_or_default();
    let mut mxfd_default = mxfd_default;
    if inc != 1 {
        mxfd_default = mnfd_default;
    }
    let mut d = DigitOptions {
        min_integer: mnid,
        min_fraction: None,
        max_fraction: None,
        min_significant: None,
        max_significant: None,
        rounding_type: RoundingType::FractionDigits,
        computed_priority: "auto",
        rounding_increment: inc,
        rounding_mode: mode,
        trailing_zero_display: tzd,
    };
    let has_sd = !mnsd.is_undefined() || !mxsd.is_undefined();
    let has_fd = !mnfd.is_undefined() || !mxfd.is_undefined();
    let mut need_sd = true;
    let mut need_fd = true;
    if priority == "auto" {
        need_sd = has_sd;
        if need_sd || (!has_fd && compact) {
            need_fd = false;
        }
    }
    if need_sd {
        if has_sd {
            let a =
                default_number_option(vm, &mnsd, 1.0, 21.0, Some(1.0), "minimumSignificantDigits")?
                    .unwrap_or(1.0);
            let b =
                default_number_option(vm, &mxsd, a, 21.0, Some(21.0), "maximumSignificantDigits")?
                    .unwrap_or(21.0);
            d.min_significant = Some(a as u8);
            d.max_significant = Some(b as u8);
        } else {
            d.min_significant = Some(1);
            d.max_significant = Some(21);
        }
    }
    if need_fd {
        if has_fd {
            let a = default_number_option(vm, &mnfd, 0.0, 100.0, None, "minimumFractionDigits")?;
            let b = default_number_option(vm, &mxfd, 0.0, 100.0, None, "maximumFractionDigits")?;
            let (a, b) = match (a, b) {
                (None, Some(b)) => (f64::from(mnfd_default).min(b), b),
                (Some(a), None) => (a, f64::from(mxfd_default).max(a)),
                (Some(a), Some(b)) => {
                    if a > b {
                        return Err(vm.range_error("maximumFractionDigits value is out of range."));
                    }
                    (a, b)
                }
                (None, None) => (f64::from(mnfd_default), f64::from(mxfd_default)),
            };
            d.min_fraction = Some(a as u8);
            d.max_fraction = Some(b as u8);
        } else {
            d.min_fraction = Some(mnfd_default);
            d.max_fraction = Some(mxfd_default);
        }
    }
    if !need_sd && !need_fd {
        d.min_fraction = Some(0);
        d.max_fraction = Some(0);
        d.min_significant = Some(1);
        d.max_significant = Some(2);
        d.rounding_type = RoundingType::MorePrecision;
        d.computed_priority = "morePrecision";
    } else if priority == "auto" {
        d.rounding_type = if need_sd {
            RoundingType::SignificantDigits
        } else {
            RoundingType::FractionDigits
        };
        d.computed_priority = "auto";
    } else if priority == "morePrecision" {
        d.rounding_type = RoundingType::MorePrecision;
        d.computed_priority = "morePrecision";
    } else {
        d.rounding_type = RoundingType::LessPrecision;
        d.computed_priority = "lessPrecision";
    }
    if inc != 1 {
        if d.rounding_type != RoundingType::FractionDigits {
            return Err(vm.type_error("roundingIncrement requires fraction-digit rounding"));
        }
        if d.max_fraction != d.min_fraction {
            return Err(vm.range_error(
                "maximumFractionDigits must equal minimumFractionDigits with roundingIncrement",
            ));
        }
    }
    Ok(d)
}

/// Defines the digit-option properties of resolvedOptions (in spec order),
/// from `minimumIntegerDigits` through `maximumSignificantDigits`.
pub(crate) fn put_digit_props(vm: &mut Vm, o: ObjRef, d: &DigitOptions) {
    put(
        vm,
        o,
        "minimumIntegerDigits",
        Value::Number(f64::from(d.min_integer)),
    );
    for (name, v) in [
        ("minimumFractionDigits", d.min_fraction),
        ("maximumFractionDigits", d.max_fraction),
        ("minimumSignificantDigits", d.min_significant),
        ("maximumSignificantDigits", d.max_significant),
    ] {
        if let Some(v) = v {
            put(vm, o, name, Value::Number(f64::from(v)));
        }
    }
}

/// Defines roundingIncrement … trailingZeroDisplay of resolvedOptions.
pub(crate) fn put_rounding_props(vm: &mut Vm, o: ObjRef, d: &DigitOptions) {
    put(
        vm,
        o,
        "roundingIncrement",
        Value::Number(f64::from(d.rounding_increment)),
    );
    put(vm, o, "roundingMode", Value::str(&d.rounding_mode));
    put(vm, o, "roundingPriority", Value::str(d.computed_priority));
    put(
        vm,
        o,
        "trailingZeroDisplay",
        Value::str(&d.trailing_zero_display),
    );
}

fn signed_mode(mode: &str) -> SignedRoundingMode {
    match mode {
        "ceil" => SignedRoundingMode::Ceil,
        "floor" => SignedRoundingMode::Floor,
        "expand" => SignedRoundingMode::Unsigned(UnsignedRoundingMode::Expand),
        "trunc" => SignedRoundingMode::Unsigned(UnsignedRoundingMode::Trunc),
        "halfCeil" => SignedRoundingMode::HalfCeil,
        "halfFloor" => SignedRoundingMode::HalfFloor,
        "halfTrunc" => SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfTrunc),
        "halfEven" => SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfEven),
        _ => SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfExpand),
    }
}

/// `(rounded, rounding magnitude)` of ToRawPrecision.
fn raw_precision(x: &Decimal, min_p: u8, max_p: u8, mode: SignedRoundingMode) -> (Decimal, i16) {
    let mut d = x.clone();
    if d.absolute.is_zero() {
        d.absolute = UnsignedDecimal::from(0u32);
        d.absolute.pad_end(-(i16::from(min_p) - 1));
        return (d, 1 - i16::from(max_p));
    }
    let e = d.absolute.nonzero_magnitude_start();
    let pos = e - i16::from(max_p) + 1;
    d.round_with_mode_and_increment(pos, mode, RoundingIncrement::MultiplesOf1);
    let e2 = d.absolute.nonzero_magnitude_start();
    let mag = e2 - i16::from(max_p) + 1;
    // Keep at least min_p significant digits, drop extra trailing zeros.
    d.absolute.trim_end();
    let min_pos = e2 - i16::from(min_p) + 1;
    if min_pos < 0 {
        d.absolute.pad_end(min_pos);
    }
    (d, mag)
}

/// `(rounded, rounding magnitude)` of ToRawFixed.
fn raw_fixed(
    x: &Decimal,
    min_f: u8,
    max_f: u8,
    increment: u32,
    mode: SignedRoundingMode,
) -> (Decimal, i16) {
    let mut d = x.clone();
    let mut inc = increment;
    let mut shift = 0i16;
    while inc >= 10 && inc.is_multiple_of(10) {
        inc /= 10;
        shift += 1;
    }
    let ri = match inc {
        2 => RoundingIncrement::MultiplesOf2,
        5 => RoundingIncrement::MultiplesOf5,
        25 => RoundingIncrement::MultiplesOf25,
        _ => RoundingIncrement::MultiplesOf1,
    };
    let pos = -i16::from(max_f) + shift;
    d.round_with_mode_and_increment(pos, mode, ri);
    d.absolute.trim_end();
    d.absolute.pad_end(-i16::from(min_f));
    (d, -i16::from(max_f))
}

/// FormatNumericToString's rounding (§15.5.3) on a finite value; the result
/// keeps the sign of `x` and carries the minimum integer digits padding.
pub(crate) fn round_decimal(d: &DigitOptions, x: &Decimal) -> Decimal {
    let mode = signed_mode(&d.rounding_mode);
    let min_f = d.min_fraction.unwrap_or(0);
    let max_f = d.max_fraction.unwrap_or(0);
    let min_s = d.min_significant.unwrap_or(1);
    let max_s = d.max_significant.unwrap_or(21);
    let mut r = match d.rounding_type {
        RoundingType::SignificantDigits => raw_precision(x, min_s, max_s, mode).0,
        RoundingType::FractionDigits => raw_fixed(x, min_f, max_f, d.rounding_increment, mode).0,
        RoundingType::MorePrecision | RoundingType::LessPrecision => {
            let (s, sm) = raw_precision(x, min_s, max_s, mode);
            let (f, fm) = raw_fixed(x, min_f, max_f, d.rounding_increment, mode);
            let fixed_more_precise = fm < sm;
            let use_fixed = if d.rounding_type == RoundingType::MorePrecision {
                fixed_more_precise
            } else {
                !fixed_more_precise
            };
            if d.rounding_type == RoundingType::LessPrecision && fm == sm {
                // Equal precision: both results agree; prefer the
                // significant-digits rendering (keeps its minimum digits).
                s
            } else if use_fixed {
                f
            } else {
                s
            }
        }
    };
    if d.trailing_zero_display == "stripIfInteger" {
        let mut t = r.absolute.clone();
        t.trim_end();
        if t.nonzero_magnitude_end() >= 0 || t.is_zero() {
            r.absolute.trim_end();
        }
    }
    r.absolute.pad_start(i16::from(d.min_integer));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(d: &DigitOptions, s: &str) -> String {
        match from_string(s) {
            MathValue::Finite(x) => round_decimal(d, &x).to_string(),
            v => format!("{v:?}"),
        }
    }

    #[test]
    fn parsing() {
        assert!(matches!(from_string("abc"), MathValue::NaN));
        assert!(matches!(from_string("-Infinity"), MathValue::Inf(true)));
        assert_eq!(r(&DigitOptions::default(), "0x10"), "16");
        assert_eq!(r(&DigitOptions::default(), " 1e3 "), "1000");
        assert_eq!(
            r(&DigitOptions::default(), "123456789012345678901234567890"),
            "123456789012345678901234567890"
        );
    }

    #[test]
    fn rounding() {
        let d = DigitOptions::default();
        assert_eq!(r(&d, "1.23456"), "1.235");
        assert_eq!(r(&d, "-1.5"), "-1.5");
        let s = DigitOptions {
            rounding_type: RoundingType::SignificantDigits,
            min_significant: Some(1),
            max_significant: Some(2),
            ..DigitOptions::default()
        };
        assert_eq!(r(&s, "1234"), "1200");
        assert_eq!(r(&s, "0.0456"), "0.046");
        assert_eq!(r(&s, "99.9"), "100");
        let f = DigitOptions {
            min_fraction: Some(2),
            max_fraction: Some(2),
            rounding_increment: 25,
            ..DigitOptions::default()
        };
        assert_eq!(r(&f, "1.13"), "1.25");
        assert_eq!(from_f64(0.1).to_f64(), 0.1);
    }
}
