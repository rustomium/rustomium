//! Number objects ([§21.1](https://tc39.es/ecma262/#sec-number-objects)).
//!
//! `Number.parseFloat` / `Number.parseInt` must be the same function objects
//! as the global `parseFloat` / `parseInt`, which are created later by
//! `global.rs`; the `Number` constructor is registered as the extra
//! intrinsic `"Number"` so that `global.rs` can install them.

use std::cmp::Ordering;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::conv::{Numeric, number_to_jsstr};
use oxide_js_vm::object::{NativeSpecial, PureNative};
use oxide_js_vm::{CallCtx, JsResult, JsStr, ObjectKind, Value, Vm};

use crate::util::make_ctor;

/// thisNumberValue ([§21.1.3](https://tc39.es/ecma262/#sec-thisnumbervalue)).
pub(crate) fn this_number(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    match v {
        Value::Number(n) => Ok(*n),
        Value::Object(o) => match vm.obj_for_kind(*o).kind {
            ObjectKind::Number(n) => Ok(n),
            _ => Err(vm.type_error("Number.prototype method called on incompatible receiver")),
        },
        _ => Err(vm.type_error("Number.prototype method called on incompatible receiver")),
    }
}

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(Some(op), ObjectKind::Number(0.0));
    vm.intrinsics_mut().number_prototype = proto;
    let ctor = make_ctor(vm, "Number", 1, number_ctor, proto);
    vm.intrinsics_mut().extra.insert("Number", ctor);
    vm.set_native_special(ctor, NativeSpecial::Pure(PureNative::NumberCall));
    // Fallbacks forwarding to the global functions; `global.rs` should
    // replace these with the global function objects themselves
    // (`vm.intrinsic("Number")`), as §21.1.2.12/13 require identity.
    vm.define_method(ctor, "parseFloat", 1, |vm, c| {
        let f = vm
            .intrinsic("parseFloat")
            .map_or(Value::Undefined, Value::Object);
        vm.call(&f, Value::Undefined, c.args)
    });
    vm.define_method(ctor, "parseInt", 2, |vm, c| {
        let f = vm
            .intrinsic("parseInt")
            .map_or(Value::Undefined, Value::Object);
        vm.call(&f, Value::Undefined, c.args)
    });

    // §21.1.2 value properties: non-writable, non-enumerable, non-configurable.
    for (name, v) in [
        ("EPSILON", f64::EPSILON),
        ("MAX_SAFE_INTEGER", 9007199254740991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_SAFE_INTEGER", -9007199254740991.0),
        ("MIN_VALUE", 5e-324),
        ("NaN", f64::NAN),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("POSITIVE_INFINITY", f64::INFINITY),
    ] {
        vm.define_value(ctor, name, Value::Number(v), 0);
    }
    let h = vm.define_method(ctor, "isFinite", 1, |_, c| {
        Ok(Value::Bool(
            matches!(c.arg(0), Value::Number(n) if n.is_finite()),
        ))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::NumberIsFinite));
    let h = vm.define_method(ctor, "isInteger", 1, |_, c| {
        Ok(Value::Bool(
            matches!(c.arg(0), Value::Number(n) if is_integral(n)),
        ))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::NumberIsInteger));
    let h = vm.define_method(ctor, "isNaN", 1, |_, c| {
        Ok(Value::Bool(
            matches!(c.arg(0), Value::Number(n) if n.is_nan()),
        ))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::NumberIsNaN));
    let h = vm.define_method(ctor, "isSafeInteger", 1, |_, c| {
        Ok(Value::Bool(
            matches!(c.arg(0), Value::Number(n) if is_integral(n) && n.abs() <= 9007199254740991.0),
        ))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::NumberIsSafeInteger));

    vm.define_method(proto, "toExponential", 1, to_exponential);
    vm.define_method(proto, "toFixed", 1, to_fixed);
    #[cfg(feature = "intl")]
    vm.define_method(proto, "toLocaleString", 0, |vm, c| {
        let x = this_number(vm, &c.this)?;
        crate::intl::numberformat::to_locale_string(
            vm,
            crate::intl::decimal::from_f64(x),
            &c.arg(0),
            &c.arg(1),
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, proto, "toLocaleString", "toString");
    vm.define_method(proto, "toPrecision", 1, to_precision);
    let ts = vm.define_method(proto, "toString", 1, to_string);
    vm.set_native_special(ts, NativeSpecial::Pure(PureNative::NumberToString));
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::Number(this_number(vm, &c.this)?))
    });
}

fn is_integral(n: f64) -> bool {
    n.is_finite() && n.trunc() == n
}

/// Number ( value ) ([§21.1.1.1](https://tc39.es/ecma262/#sec-number-constructor-number-value)).
fn number_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = if c.args.is_empty() {
        0.0
    } else {
        match vm.to_numeric(&c.arg(0))? {
            Numeric::Number(n) => n,
            Numeric::BigInt(b) => b.to_f64(),
        }
    };
    match c.new_target {
        None => Ok(Value::Number(n)),
        Some(nt) => {
            let p = vm.get_prototype_from_constructor(nt, |i| i.number_prototype)?;
            Ok(Value::Object(
                vm.new_object_with(Some(p), ObjectKind::Number(n)),
            ))
        }
    }
}

fn s(v: String) -> Value {
    Value::String(JsStr::from(v))
}

/// Splits a positive finite non-zero double into `m * 2^e` with integer `m`.
fn decompose(x: f64) -> (u64, i32) {
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), exp - 1075)
    }
}

fn big_pow10(k: u32) -> BigInt {
    BigInt::from_u64(10)
        .pow(&BigInt::from_u64(u64::from(k)))
        .unwrap_or_default()
}

fn shl(b: &BigInt, n: u32) -> BigInt {
    b.shl(&BigInt::from_u64(u64::from(n))).unwrap_or_default()
}

/// floor(m × 2^e2 × 10^k + 1/2): the integer nearest to the exact value,
/// ties rounded up (as the spec's "if there are two such n, pick the
/// larger n").
fn round_scaled(m: u64, e2: i32, k: i32) -> BigInt {
    let mut num = BigInt::from_u64(m);
    let mut den = BigInt::from_u64(1);
    if e2 >= 0 {
        num = shl(&num, e2 as u32);
    } else {
        den = shl(&den, (-e2) as u32);
    }
    if k >= 0 {
        num = num.mul(&big_pow10(k as u32));
    } else {
        den = den.mul(&big_pow10((-k) as u32));
    }
    let two = BigInt::from_u64(2);
    let n2 = num.mul(&two).add(&den);
    n2.div(&den.mul(&two)).unwrap_or_default()
}

/// Finds `(n, e)` with `10^(p-1) <= n < 10^p` and `n × 10^(e-p+1)` nearest
/// to `x` (positive finite), ties choosing the larger `n`.
fn digits_with_precision(x: f64, p: u32) -> (String, i32) {
    let (m, e2) = decompose(x);
    // Exact floor(log10(x)): 10^e <= x < 10^(e+1).
    let mut e = x.log10().floor() as i32;
    for _ in 0..4 {
        if cmp_pow10(m, e2, e) == Ordering::Less {
            e -= 1;
        } else if cmp_pow10(m, e2, e + 1) != Ordering::Less {
            e += 1;
        } else {
            break;
        }
    }
    let n = round_scaled(m, e2, p as i32 - 1 - e);
    if n.cmp(&big_pow10(p)) != Ordering::Less {
        // Rounded up to 10^p: renormalize.
        return (format!("1{}", "0".repeat(p as usize - 1)), e + 1);
    }
    (n.to_string_radix(10), e)
}

/// Compares `m × 2^e2` with `10^e` exactly.
fn cmp_pow10(m: u64, e2: i32, e: i32) -> Ordering {
    let mut lhs = BigInt::from_u64(m);
    let mut rhs = BigInt::from_u64(1);
    if e2 >= 0 {
        lhs = shl(&lhs, e2 as u32);
    } else {
        rhs = shl(&rhs, (-e2) as u32);
    }
    if e >= 0 {
        rhs = rhs.mul(&big_pow10(e as u32));
    } else {
        lhs = lhs.mul(&big_pow10((-e) as u32));
    }
    lhs.cmp(&rhs)
}

/// Shortest round-tripping digits and exponent of a positive finite `x`.
fn shortest_digits(x: f64) -> (String, i32) {
    let f = format!("{x:e}");
    let (mant, exp) = f.split_once('e').unwrap_or((&f, "0"));
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    (digits, exp.parse().unwrap_or(0))
}

fn exp_suffix(e: i32) -> String {
    if e >= 0 {
        format!("e+{e}")
    } else {
        format!("e-{}", -e)
    }
}

fn with_point(digits: &str, int_len: usize) -> String {
    if digits.len() <= int_len {
        digits.to_owned()
    } else {
        format!("{}.{}", &digits[..int_len], &digits[int_len..])
    }
}

/// Number.prototype.toExponential ([§21.1.3.2](https://tc39.es/ecma262/#sec-number.prototype.toexponential)).
fn to_exponential(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = this_number(vm, &c.this)?;
    let fd = c.arg(0);
    let f = vm.to_integer_or_infinity(&fd)?;
    if !x.is_finite() {
        return Ok(Value::String(number_to_jsstr(x)));
    }
    if !(0.0..=100.0).contains(&f) {
        return Err(vm.range_error("toExponential() argument must be between 0 and 100"));
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let x = x.abs();
    let (digits, e) = if x == 0.0 {
        let f = if fd.is_undefined() { 0 } else { f as usize };
        ("0".repeat(f + 1), 0)
    } else if fd.is_undefined() {
        shortest_digits(x)
    } else {
        digits_with_precision(x, f as u32 + 1)
    };
    Ok(s(format!(
        "{sign}{}{}",
        with_point(&digits, 1),
        exp_suffix(e)
    )))
}

/// Number.prototype.toFixed ([§21.1.3.3](https://tc39.es/ecma262/#sec-number.prototype.tofixed)).
fn to_fixed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = this_number(vm, &c.this)?;
    let f = vm.to_integer_or_infinity(&c.arg(0))?;
    if !f.is_finite() || !(0.0..=100.0).contains(&f) {
        return Err(vm.range_error("toFixed() digits argument must be between 0 and 100"));
    }
    if !x.is_finite() {
        return Ok(Value::String(number_to_jsstr(x)));
    }
    let f = f as usize;
    let sign = if x < 0.0 { "-" } else { "" };
    let x = x.abs();
    if x >= 1e21 {
        return Ok(s(format!("{sign}{}", number_to_jsstr(x).to_rust_string())));
    }
    let mut m = if x == 0.0 {
        "0".to_owned()
    } else {
        let (mm, e2) = decompose(x);
        round_scaled(mm, e2, f as i32).to_string_radix(10)
    };
    if f != 0 {
        let mut k = m.len();
        if k <= f {
            m = format!("{}{m}", "0".repeat(f + 1 - k));
            k = f + 1;
        }
        m = format!("{}.{}", &m[..k - f], &m[k - f..]);
    }
    Ok(s(format!("{sign}{m}")))
}

/// Number.prototype.toPrecision ([§21.1.3.5](https://tc39.es/ecma262/#sec-number.prototype.toprecision)).
fn to_precision(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = this_number(vm, &c.this)?;
    if c.arg(0).is_undefined() {
        return Ok(Value::String(number_to_jsstr(x)));
    }
    let p = vm.to_integer_or_infinity(&c.arg(0))?;
    if !x.is_finite() {
        return Ok(Value::String(number_to_jsstr(x)));
    }
    if !(1.0..=100.0).contains(&p) {
        return Err(vm.range_error("toPrecision() argument must be between 1 and 100"));
    }
    let p = p as u32;
    let sign = if x < 0.0 { "-" } else { "" };
    let x = x.abs();
    let (m, e) = if x == 0.0 {
        ("0".repeat(p as usize), 0)
    } else {
        digits_with_precision(x, p)
    };
    if e < -6 || e >= p as i32 {
        return Ok(s(format!("{sign}{}{}", with_point(&m, 1), exp_suffix(e))));
    }
    if e == p as i32 - 1 {
        return Ok(s(format!("{sign}{m}")));
    }
    if e >= 0 {
        return Ok(s(format!("{sign}{}", with_point(&m, e as usize + 1))));
    }
    Ok(s(format!("{sign}0.{}{m}", "0".repeat((-(e + 1)) as usize))))
}

/// Number.prototype.toString ([§21.1.3.6](https://tc39.es/ecma262/#sec-number.prototype.tostring)).
fn to_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = this_number(vm, &c.this)?;
    let r = if c.arg(0).is_undefined() {
        10.0
    } else {
        vm.to_integer_or_infinity(&c.arg(0))?
    };
    if !(2.0..=36.0).contains(&r) {
        return Err(vm.range_error("toString() radix must be between 2 and 36"));
    }
    let r = r as u32;
    if r == 10 || !x.is_finite() {
        return Ok(Value::String(number_to_jsstr(x)));
    }
    Ok(s(number_to_radix(x, r)))
}

fn digit_char(d: u32) -> char {
    std::char::from_digit(d, 36).unwrap_or('0')
}

/// Number::toString(x, radix) for radix ≠ 10: the integer part exactly,
/// the fraction with the shortest digit sequence that identifies `x`
/// within half an ulp (exact big-integer arithmetic).
fn number_to_radix(x: f64, radix: u32) -> String {
    if let Some(s) = number_to_radix_small(x, radix) {
        return s;
    }
    number_to_radix_big(x, radix)
}

/// [`number_to_radix`] in 128-bit fixed point: the same digits as
/// [`number_to_radix_big`] (every quantity of that algorithm is divided by
/// the same power of two, so the arithmetic stays exact) for integer parts
/// below 2^64 and fractions that are not tiny, without big integers
/// (`Math.random().toString(36)` is a common way to make ids).
fn number_to_radix_small(x: f64, radix: u32) -> Option<String> {
    if x == 0.0 {
        return Some("0".into());
    }
    let neg = x < 0.0;
    let x = x.abs();
    let ip = x.trunc();
    if ip >= 18_446_744_073_709_551_616.0 {
        return None;
    }
    let mut int = ip as u128;
    let frac = x - ip;
    let mut fdigits: Vec<u32> = Vec::new();
    if frac > 0.0 {
        const K: i32 = 1076;
        let (m, e2) = decompose(frac);
        let be = ((x.to_bits() >> 52) & 0x7ff) as i32;
        // f = m Â· 2^fe, delta = 2^de, one = 2^K; all divided by 2^s.
        let fe = e2 + K;
        let de = be.max(2);
        let s = fe.min(de);
        let ke = K - s;
        if ke > 120 || de - s > 120 {
            return None;
        }
        let r = u128::from(radix);
        let one: u128 = 1 << ke;
        let mask = one - 1;
        let mut f: u128 = u128::from(m) << (fe - s);
        let mut delta: u128 = 1 << (de - s);
        loop {
            f *= r;
            delta *= r;
            let d = (f >> ke) as u32;
            f &= mask;
            fdigits.push(d);
            let twice = f << 1;
            if (twice > one || (twice == one && d & 1 == 1)) && f + delta > one {
                loop {
                    match fdigits.pop() {
                        None => {
                            int += 1;
                            break;
                        }
                        Some(d) if d + 1 < radix => {
                            fdigits.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if f < delta || fdigits.len() > 1100 {
                break;
            }
        }
    }
    let mut digits = Vec::new();
    loop {
        digits.push(digit_char((int % u128::from(radix)) as u32));
        int /= u128::from(radix);
        if int == 0 {
            break;
        }
    }
    let mut out = String::with_capacity(digits.len() + fdigits.len() + 2);
    if neg {
        out.push('-');
    }
    out.extend(digits.iter().rev());
    if !fdigits.is_empty() {
        out.push('.');
        out.extend(fdigits.iter().map(|&d| digit_char(d)));
    }
    Some(out)
}

/// [`number_to_radix`] with exact big-integer arithmetic.
fn number_to_radix_big(x: f64, radix: u32) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let neg = x < 0.0;
    let x = x.abs();
    let ip = x.trunc();
    let frac = x - ip;
    let mut int = BigInt::from_f64(ip).unwrap_or_default();
    let mut fdigits: Vec<u32> = Vec::new();
    if frac > 0.0 {
        const K: u32 = 1076;
        let (m, e2) = decompose(frac);
        let mut f = shl(&BigInt::from_u64(m), (e2 + K as i32) as u32);
        let one = shl(&BigInt::from_u64(1), K);
        let mask = one.sub(&BigInt::from_u64(1));
        let be = ((x.to_bits() >> 52) & 0x7ff) as u32;
        let mut delta = shl(&BigInt::from_u64(1), be.max(2));
        let rb = BigInt::from_u64(u64::from(radix));
        let kb = BigInt::from_u64(u64::from(K));
        loop {
            f = f.mul(&rb);
            delta = delta.mul(&rb);
            let d = f.shr(&kb).unwrap_or_default().to_f64() as u32;
            f = f.bitand(&mask);
            fdigits.push(d);
            let twice = shl(&f, 1);
            let cmp_half = twice.cmp(&one);
            if (cmp_half == Ordering::Greater || (cmp_half == Ordering::Equal && d & 1 == 1))
                && f.add(&delta).cmp(&one) == Ordering::Greater
            {
                // Round up, propagating the carry.
                loop {
                    match fdigits.pop() {
                        None => {
                            int = int.add(&BigInt::from_u64(1));
                            break;
                        }
                        Some(d) if d + 1 < radix => {
                            fdigits.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if f.cmp(&delta) == Ordering::Less || fdigits.len() > 1100 {
                break;
            }
        }
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&int.to_string_radix(radix));
    if !fdigits.is_empty() {
        out.push('.');
        out.extend(fdigits.iter().map(|&d| digit_char(d)));
    }
    out
}

#[cfg(test)]
mod tests {
    /// The fixed-point radix conversion gives the big-integer one's digits.
    #[test]
    fn radix_fast_path_matches_exact_algorithm() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut values = vec![
            0.5,
            0.1,
            1.0 / 3.0,
            255.0,
            255.5,
            1e-10,
            1e-20,
            123_456.789,
            2f64.powi(53) - 1.0,
            2f64.powi(60) + 2048.0,
            0.999_999_999_999_999_9,
            5e-324,
            1e300,
            4.35,
            -17.25,
        ];
        for _ in 0..3000 {
            let v = f64::from_bits(next());
            if v.is_finite() {
                values.push(v);
            }
            // Math.random()-like values and mixed magnitudes.
            values.push((next() >> 11) as f64 / (1u64 << 53) as f64);
            values.push((next() >> 30) as f64 + (next() >> 11) as f64 / (1u64 << 53) as f64);
        }
        for v in values {
            for radix in [2, 3, 7, 8, 16, 32, 36] {
                if let Some(fast) = super::number_to_radix_small(v, radix) {
                    assert_eq!(
                        fast,
                        super::number_to_radix_big(v, radix),
                        "{v} radix {radix}"
                    );
                }
            }
        }
        assert!(super::number_to_radix_small(0.123, 36).is_some());
        assert!(super::number_to_radix_small(1e30, 16).is_none());
    }
    use super::*;

    #[test]
    fn exact_formatting() {
        assert_eq!(
            round_scaled(decompose(1.005).0, decompose(1.005).1, 2).to_string_radix(10),
            "100"
        );
        assert_eq!(digits_with_precision(123.456, 4), ("1235".to_owned(), 2));
        assert_eq!(number_to_radix(255.5, 16), "ff.8");
        assert_eq!(number_to_radix(-0.5, 2), "-0.1");
        assert_eq!(shortest_digits(1.25e-7), ("125".to_owned(), -7));
    }
}
