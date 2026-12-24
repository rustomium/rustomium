//! The Math object ([§21.3](https://tc39.es/ecma262/#sec-math-object)).

use std::cell::Cell;

use oxide_js_vm::conv::{f64_to_int32, f64_to_uint32, js_pow};
use oxide_js_vm::object::{MathFn, NativeSpecial, PureNative};
use oxide_js_vm::{CallCtx, JsResult, Value, Vm};

use crate::util::{define_global, to_string_tag};

pub(crate) fn init(vm: &mut Vm) {
    let m = vm.new_object();
    define_global(vm, "Math", Value::Object(m));
    // §21.3.1 value properties.
    for (name, v) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        vm.define_value(m, name, Value::Number(v), 0);
    }
    to_string_tag(vm, m, "Math");

    macro_rules! unary {
        ($name:literal, $f:expr) => {
            let h = vm.define_method(m, $name, 1, |vm, c| {
                let x = vm.to_number(&c.arg(0))?;
                let f: fn(f64) -> f64 = $f;
                Ok(Value::Number(f(x)))
            });
            vm.set_native_special(h, NativeSpecial::Pure(PureNative::MathUnary(MathFn($f))));
        };
    }
    unary!("abs", f64::abs);
    unary!("acos", f64::acos);
    unary!("acosh", |x| if x < 1.0 { f64::NAN } else { x.acosh() });
    unary!("asin", |x| if x == 0.0 { x } else { x.asin() });
    unary!("asinh", |x| if x == 0.0 || !x.is_finite() {
        x
    } else {
        x.asinh()
    });
    unary!("atan", |x| if x == 0.0 { x } else { x.atan() });
    unary!("atanh", |x| if x == 0.0 { x } else { x.atanh() });
    unary!("cbrt", f64::cbrt);
    unary!("ceil", f64::ceil);
    unary!("cos", f64::cos);
    unary!("cosh", f64::cosh);
    unary!("exp", f64::exp);
    unary!("expm1", |x| if x == 0.0 { x } else { x.exp_m1() });
    unary!("floor", f64::floor);
    unary!("fround", |x| x as f32 as f64);
    unary!("f16round", f16round);
    unary!("log", f64::ln);
    unary!("log1p", |x| if x == 0.0 { x } else { x.ln_1p() });
    unary!("log10", f64::log10);
    unary!("log2", f64::log2);
    let r = vm.define_method(m, "round", 1, |vm, c| {
        Ok(Value::Number(round(vm.to_number(&c.arg(0))?)))
    });
    vm.set_native_special(r, NativeSpecial::Pure(PureNative::MathRound));
    unary!("sign", |x| if x.is_nan() || x == 0.0 {
        x
    } else {
        x.signum()
    });
    unary!("sin", |x| if x == 0.0 { x } else { x.sin() });
    unary!("sinh", |x| if x == 0.0 { x } else { x.sinh() });
    unary!("sqrt", f64::sqrt);
    unary!("tan", |x| if x == 0.0 { x } else { x.tan() });
    unary!("tanh", |x| if x == 0.0 { x } else { x.tanh() });
    unary!("trunc", f64::trunc);

    vm.define_method(m, "atan2", 2, |vm, c| {
        let y = vm.to_number(&c.arg(0))?;
        let x = vm.to_number(&c.arg(1))?;
        Ok(Value::Number(y.atan2(x)))
    });
    vm.define_method(m, "pow", 2, |vm, c| {
        let b = vm.to_number(&c.arg(0))?;
        let e = vm.to_number(&c.arg(1))?;
        Ok(Value::Number(js_pow(b, e)))
    });
    vm.define_method(m, "clz32", 1, |vm, c| {
        let n = vm.to_number(&c.arg(0))?;
        Ok(Value::Number(f64::from(f64_to_uint32(n).leading_zeros())))
    });
    let h = vm.define_method(m, "imul", 2, |vm, c| {
        let a = vm.to_number(&c.arg(0))?;
        let b = vm.to_number(&c.arg(1))?;
        Ok(Value::Number(f64::from(
            f64_to_int32(a).wrapping_mul(f64_to_int32(b)),
        )))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::MathImul));
    let h = vm.define_method(m, "max", 2, |vm, c| {
        let ns = coerce_all(vm, c)?;
        let mut r = f64::NEG_INFINITY;
        for n in ns {
            if n.is_nan() {
                r = f64::NAN;
            } else if !r.is_nan() && (n > r || (n == 0.0 && r == 0.0 && r.is_sign_negative())) {
                r = n;
            }
        }
        Ok(Value::Number(r))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::MathMax));
    let h = vm.define_method(m, "min", 2, |vm, c| {
        let ns = coerce_all(vm, c)?;
        let mut r = f64::INFINITY;
        for n in ns {
            if n.is_nan() {
                r = f64::NAN;
            } else if !r.is_nan() && (n < r || (n == 0.0 && r == 0.0 && n.is_sign_negative())) {
                r = n;
            }
        }
        Ok(Value::Number(r))
    });
    vm.set_native_special(h, NativeSpecial::Pure(PureNative::MathMin));
    vm.define_method(m, "hypot", 2, |vm, c| {
        let ns = coerce_all(vm, c)?;
        Ok(Value::Number(hypot(&ns)))
    });
    vm.define_method(m, "random", 0, |_, _| Ok(Value::Number(random())));
    vm.define_method(m, "sumPrecise", 1, sum_precise);
}

fn coerce_all(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Vec<f64>> {
    let mut out = Vec::with_capacity(c.args.len());
    for a in c.args {
        out.push(vm.to_number(a)?);
    }
    Ok(out)
}

/// Math.round ([§21.3.2.28](https://tc39.es/ecma262/#sec-math.round)).
fn round(x: f64) -> f64 {
    if !x.is_finite() || x == x.trunc() {
        return x;
    }
    if (-0.5..0.0).contains(&x) {
        return -0.0;
    }
    if x > 0.0 && x < 0.5 {
        return 0.0;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// Math.f16round ([§21.3.2.17](https://tc39.es/ecma262/#sec-math.f16round)):
/// rounds to the nearest binary16 value (ties to even).
fn f16round(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 || x.is_infinite() {
        return x;
    }
    let a = x.abs();
    let r = if a >= 65520.0 {
        f64::INFINITY
    } else if a < 2f64.powi(-14) {
        // Subnormal grid: multiples of 2^-24.
        (a * 2f64.powi(24)).round_ties_even() * 2f64.powi(-24)
    } else {
        let e = ((a.to_bits() >> 52) & 0x7ff) as i32 - 1023;
        let q = (a * 2f64.powi(10 - e)).round_ties_even();
        q * 2f64.powi(e - 10)
    };
    r.copysign(x)
}

/// Math.hypot ([§21.3.2.18](https://tc39.es/ecma262/#sec-math.hypot)).
fn hypot(ns: &[f64]) -> f64 {
    if ns.iter().any(|n| n.is_infinite()) {
        return f64::INFINITY;
    }
    if ns.iter().any(|n| n.is_nan()) {
        return f64::NAN;
    }
    let max = ns.iter().fold(0.0f64, |m, n| m.max(n.abs()));
    if max == 0.0 {
        return 0.0;
    }
    if ns.len() == 2 {
        return ns[0].hypot(ns[1]);
    }
    // Scaled Kahan-compensated sum of squares.
    let mut sum = 0.0;
    let mut comp = 0.0;
    for n in ns {
        let r = n / max;
        let y = r * r - comp;
        let t = sum + y;
        comp = (t - sum) - y;
        sum = t;
    }
    sum.sqrt() * max
}

thread_local! {
    static RNG: Cell<u64> = const { Cell::new(0) };
}

/// Math.random: xorshift64* seeded from the clock.
fn random() -> f64 {
    RNG.with(|s| {
        let mut x = s.get();
        if x == 0 {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
            x = t ^ 0x9E37_79B9_7F4A_7C15 | 1;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (r >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// Exact fixed-point accumulator: value = acc × 2^-1074, two's complement.
struct Exact {
    limbs: [u64; 36],
}

impl Exact {
    fn add(&mut self, x: f64) {
        let bits = x.to_bits();
        let exp = ((bits >> 52) & 0x7ff) as u32;
        let frac = bits & ((1u64 << 52) - 1);
        let (m, shift) = if exp == 0 {
            (frac, 0)
        } else {
            (frac | (1u64 << 52), exp - 1)
        };
        if m == 0 {
            return;
        }
        // Magnitude m << shift as a 128-bit window at limb shift/64.
        let li = (shift / 64) as usize;
        let bo = shift % 64;
        let wide = u128::from(m) << bo;
        let parts = [wide as u64, (wide >> 64) as u64];
        if x.is_sign_negative() {
            // Subtract.
            let mut borrow = 0u64;
            for i in li..self.limbs.len() {
                let sub = if i - li < 2 { parts[i - li] } else { 0 };
                let (d1, b1) = self.limbs[i].overflowing_sub(sub);
                let (d2, b2) = d1.overflowing_sub(borrow);
                self.limbs[i] = d2;
                borrow = u64::from(b1 || b2);
                if borrow == 0 && i - li >= 1 {
                    break;
                }
            }
        } else {
            let mut carry = 0u64;
            for i in li..self.limbs.len() {
                let add = if i - li < 2 { parts[i - li] } else { 0 };
                let (s1, c1) = self.limbs[i].overflowing_add(add);
                let (s2, c2) = s1.overflowing_add(carry);
                self.limbs[i] = s2;
                carry = u64::from(c1 || c2);
                if carry == 0 && i - li >= 1 {
                    break;
                }
            }
        }
    }

    /// Rounds the exact value to the nearest double (ties to even).
    fn to_f64(&self) -> f64 {
        let mut mag = self.limbs;
        let neg = mag[mag.len() - 1] >> 63 == 1;
        if neg {
            for l in mag.iter_mut() {
                *l = !*l;
            }
            for l in mag.iter_mut() {
                let (s, c) = l.overflowing_add(1);
                *l = s;
                if !c {
                    break;
                }
            }
        }
        let Some(top) = mag.iter().rposition(|&l| l != 0) else {
            return 0.0;
        };
        let bitlen = top as u32 * 64 + (64 - mag[top].leading_zeros());
        let bit = |i: u32| -> bool { (mag[(i / 64) as usize] >> (i % 64)) & 1 == 1 };
        let v = if bitlen <= 53 {
            // Exact: m * 2^-1074 with m < 2^53. (`2f64.powi(-1074)` is
            // 0 on targets whose powi computes 1 / 2^1074.)
            (mag[0] as f64) * f64::from_bits(1)
        } else {
            let s = bitlen - 53;
            let mut mant = 0u64;
            for i in 0..53 {
                if bit(s + i) {
                    mant |= 1 << i;
                }
            }
            let half = bit(s - 1);
            let sticky = (0..s - 1).any(bit);
            if half && (sticky || mant & 1 == 1) {
                mant += 1;
            }
            ldexp(mant as f64, s as i32 - 1074)
        };
        if neg { -v } else { v }
    }
}

fn ldexp(mut x: f64, mut e: i32) -> f64 {
    while e > 1000 {
        x *= 2f64.powi(1000);
        e -= 1000;
    }
    while e < -1000 {
        x *= 2f64.powi(-1000);
        e += 1000;
    }
    x * 2f64.powi(e)
}

/// Math.sumPrecise ( items ) ([proposal-math-sum](https://tc39.es/proposal-math-sum/)).
fn sum_precise(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let items = c.arg(0);
    if !items.is_object() {
        return Err(vm.type_error("Math.sumPrecise requires an iterable object"));
    }
    let (it, next) = vm.get_iterator(&items)?;
    let mut acc = Exact { limbs: [0; 36] };
    // state: 0 = minus zero, 1 = finite, 2 = +inf, 3 = -inf, 4 = NaN
    let mut state = 0u8;
    let mut count: u64 = 0;
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        count += 1;
        if count >= 1u64 << 53 {
            let e = vm.range_error("Too many values in Math.sumPrecise");
            vm.iterator_close_quiet(&it).ok();
            return Err(e);
        }
        let Value::Number(n) = v else {
            let e = vm.type_error("Math.sumPrecise: value is not a Number");
            vm.iterator_close_quiet(&it).ok();
            return Err(e);
        };
        if state == 4 {
            continue;
        }
        if n.is_nan() {
            state = 4;
        } else if n == f64::INFINITY {
            state = if state == 3 { 4 } else { 2 };
        } else if n == f64::NEG_INFINITY {
            state = if state == 2 { 4 } else { 3 };
        } else if !(n == 0.0 && n.is_sign_negative()) && state < 2 {
            state = 1;
            acc.add(n);
        }
    }
    Ok(Value::Number(match state {
        0 => -0.0,
        2 => f64::INFINITY,
        3 => f64::NEG_INFINITY,
        4 => f64::NAN,
        _ => acc.to_f64(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(xs: &[f64]) -> f64 {
        let mut a = Exact { limbs: [0; 36] };
        for &x in xs {
            a.add(x);
        }
        a.to_f64()
    }

    #[test]
    fn precise_sum() {
        assert_eq!(sum(&[1e20, 0.1, -1e20]), 0.1);
        assert_eq!(sum(&[0.1, 0.2]), 0.30000000000000004);
        assert_eq!(sum(&[f64::MAX, f64::MAX, -f64::MAX]), f64::MAX);
        assert_eq!(sum(&[5e-324, -5e-324]), 0.0);
        assert_eq!(sum(&[-5e-324]), -5e-324);
        assert_eq!(sum(&[1.0, -3.0]), -2.0);
    }

    #[test]
    fn rounding() {
        assert_eq!(round(0.49999999999999994), 0.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(f16round(1.337), 1.3369140625);
        assert_eq!(f16round(65519.99), 65504.0);
        assert_eq!(f16round(5.960464477539063e-8), 5.960464477539063e-8);
    }
}
