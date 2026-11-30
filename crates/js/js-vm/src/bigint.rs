//! Arbitrary-precision integers for the BigInt type
//! ([§6.1.6.2](https://tc39.es/ecma262/#sec-ecmascript-language-types-bigint-type)).
//!
//! Sign-magnitude representation with little-endian 32-bit limbs and no
//! trailing zero limbs (zero has an empty magnitude and is never negative).

use std::cmp::Ordering;

/// A BigInt value.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BigInt {
    neg: bool,
    /// The value's slot in a VM's primitive table.
    pub(crate) gc: crate::value::GcIndex,
    mag: Vec<u32>,
}

fn trim(v: &mut Vec<u32>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    Ordering::Equal
}

fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0u64;
    for i in 0..a.len().max(b.len()) {
        let s = u64::from(*a.get(i).unwrap_or(&0)) + u64::from(*b.get(i).unwrap_or(&0)) + carry;
        out.push(s as u32);
        carry = s >> 32;
    }
    if carry > 0 {
        out.push(carry as u32);
    }
    out
}

/// a - b where |a| >= |b|.
fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for (i, &ai) in a.iter().enumerate() {
        let mut d = i64::from(ai) - i64::from(*b.get(i).unwrap_or(&0)) - borrow;
        if d < 0 {
            d += 1 << 32;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(d as u32);
    }
    trim(&mut out);
    out
}

fn mul_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u64;
        for (j, &y) in b.iter().enumerate() {
            let t = u64::from(x) * u64::from(y) + u64::from(out[i + j]) + carry;
            out[i + j] = t as u32;
            carry = t >> 32;
        }
        let mut k = i + b.len();
        while carry > 0 {
            let t = u64::from(out[k]) + carry;
            out[k] = t as u32;
            carry = t >> 32;
            k += 1;
        }
    }
    trim(&mut out);
    out
}

fn divmod_small(a: &[u32], d: u32) -> (Vec<u32>, u32) {
    let mut q = vec![0u32; a.len()];
    let mut r = 0u64;
    for i in (0..a.len()).rev() {
        let cur = (r << 32) | u64::from(a[i]);
        q[i] = (cur / u64::from(d)) as u32;
        r = cur % u64::from(d);
    }
    trim(&mut q);
    (q, r as u32)
}

fn shl_mag(a: &[u32], n: usize) -> Vec<u32> {
    if a.is_empty() {
        return Vec::new();
    }
    let (words, bits) = (n / 32, n % 32);
    let mut out = vec![0u32; words];
    if bits == 0 {
        out.extend_from_slice(a);
    } else {
        let mut carry = 0u32;
        for &x in a {
            out.push((x << bits) | carry);
            carry = x >> (32 - bits);
        }
        if carry > 0 {
            out.push(carry);
        }
    }
    trim(&mut out);
    out
}

/// Logical right shift of a magnitude; returns (result, whether any 1 bit was shifted out).
fn shr_mag(a: &[u32], n: usize) -> (Vec<u32>, bool) {
    let (words, bits) = (n / 32, n % 32);
    if words >= a.len() {
        return (Vec::new(), a.iter().any(|&x| x != 0));
    }
    let mut lost = a[..words].iter().any(|&x| x != 0);
    if bits > 0 && a[words] & ((1u32 << bits) - 1) != 0 {
        lost = true;
    }
    let mut out = Vec::with_capacity(a.len() - words);
    for i in words..a.len() {
        let lo = a[i] >> bits;
        let hi = if bits > 0 {
            a.get(i + 1).map_or(0, |&x| x << (32 - bits))
        } else {
            0
        };
        out.push(lo | hi);
    }
    trim(&mut out);
    (out, lost)
}

/// Long division of magnitudes (bitwise, simple and adequate for test sizes).
fn divmod_mag(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if cmp_mag(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if b.len() == 1 {
        let (q, r) = divmod_small(a, b[0]);
        let mut rv = vec![r];
        trim(&mut rv);
        return (q, rv);
    }
    let bits = a.len() * 32;
    let mut q = vec![0u32; a.len()];
    let mut r: Vec<u32> = Vec::new();
    for i in (0..bits).rev() {
        r = shl_mag(&r, 1);
        if (a[i / 32] >> (i % 32)) & 1 == 1 {
            if r.is_empty() {
                r.push(1);
            } else {
                r[0] |= 1;
            }
        }
        if cmp_mag(&r, b) != Ordering::Less {
            r = sub_mag(&r, b);
            q[i / 32] |= 1 << (i % 32);
        }
    }
    trim(&mut q);
    (q, r)
}

impl BigInt {
    /// Zero.
    pub fn zero() -> BigInt {
        BigInt::default()
    }

    fn from_parts(neg: bool, mut mag: Vec<u32>) -> BigInt {
        trim(&mut mag);
        let neg = neg && !mag.is_empty();
        BigInt {
            neg,
            gc: crate::value::GcIndex::default(),
            mag,
        }
    }

    /// From a signed 64-bit integer.
    pub fn from_i64(v: i64) -> BigInt {
        let neg = v < 0;
        let m = v.unsigned_abs();
        BigInt::from_parts(neg, vec![m as u32, (m >> 32) as u32])
    }

    /// From an unsigned 64-bit integer.
    pub fn from_u64(m: u64) -> BigInt {
        BigInt::from_parts(false, vec![m as u32, (m >> 32) as u32])
    }

    /// From an integral finite f64 (`NumberToBigInt`). Returns `None` for
    /// non-integers.
    pub fn from_f64(v: f64) -> Option<BigInt> {
        if !v.is_finite() || v.fract() != 0.0 {
            return None;
        }
        let neg = v < 0.0;
        let bits = v.abs().to_bits();
        let exp = ((bits >> 52) & 0x7ff) as i32;
        if exp == 0 {
            return Some(BigInt::zero());
        }
        let mant = (bits & ((1 << 52) - 1)) | (1 << 52);
        let shift = exp - 1075;
        let m = BigInt::from_u64(mant);
        let mag = if shift >= 0 {
            shl_mag(&m.mag, shift as usize)
        } else {
            shr_mag(&m.mag, (-shift) as usize).0
        };
        Some(BigInt::from_parts(neg, mag))
    }

    /// Whether the value is zero.
    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    /// Whether the value is negative.
    pub fn is_negative(&self) -> bool {
        self.neg
    }

    /// Parses digits in `radix` (no sign, no prefix). Returns `None` on an
    /// invalid digit or empty input.
    pub fn parse_digits(digits: &str, radix: u32) -> Option<BigInt> {
        if digits.is_empty() {
            return None;
        }
        let mut mag: Vec<u32> = Vec::new();
        for c in digits.chars() {
            let d = c.to_digit(radix)?;
            let mut carry = u64::from(d);
            for l in mag.iter_mut() {
                let v = u64::from(*l) * u64::from(radix) + carry;
                *l = v as u32;
                carry = v >> 32;
            }
            if carry > 0 {
                mag.push(carry as u32);
            }
        }
        Some(BigInt::from_parts(false, mag))
    }

    /// Converts to a string in `radix` (2..=36).
    pub fn to_string_radix(&self, radix: u32) -> String {
        if self.mag.is_empty() {
            return "0".into();
        }
        let mut digits = Vec::new();
        let mut cur = self.mag.clone();
        while !cur.is_empty() {
            let (q, r) = divmod_small(&cur, radix);
            digits.push(std::char::from_digit(r, radix).unwrap_or('0'));
            cur = q;
        }
        if self.neg {
            digits.push('-');
        }
        digits.iter().rev().collect()
    }

    /// Converts to the nearest f64 (round half to even).
    pub fn to_f64(&self) -> f64 {
        let bits = self.bit_length();
        if bits == 0 {
            return 0.0;
        }
        let v = if bits <= 64 {
            let mut m = 0u64;
            for (i, &l) in self.mag.iter().enumerate() {
                m |= u64::from(l) << (32 * i);
            }
            m as f64
        } else {
            // Keep the top 64 bits plus a sticky bit.
            let shift = bits - 64;
            let (top, lost) = shr_mag(&self.mag, shift as usize);
            let mut m = 0u64;
            for (i, &l) in top.iter().enumerate().take(2) {
                m |= u64::from(l) << (32 * i);
            }
            // Round to 53 bits manually.
            let extra = 64 - 53;
            let mut mant = m >> extra;
            let rem = m & ((1u64 << extra) - 1);
            let half = 1u64 << (extra - 1);
            if rem > half || (rem == half && (lost || mant & 1 == 1)) {
                mant += 1;
            }
            if shift + extra > 2000 {
                f64::INFINITY
            } else {
                (mant as f64) * 2f64.powi((shift + extra) as i32)
            }
        };
        if self.neg { -v } else { v }
    }

    fn bit_length(&self) -> u64 {
        match self.mag.last() {
            None => 0,
            Some(&top) => (self.mag.len() as u64 - 1) * 32 + u64::from(32 - top.leading_zeros()),
        }
    }

    /// Negation.
    pub fn neg(&self) -> BigInt {
        BigInt::from_parts(!self.neg, self.mag.clone())
    }

    /// Addition.
    pub fn add(&self, o: &BigInt) -> BigInt {
        if self.neg == o.neg {
            return BigInt::from_parts(self.neg, add_mag(&self.mag, &o.mag));
        }
        match cmp_mag(&self.mag, &o.mag) {
            Ordering::Equal => BigInt::zero(),
            Ordering::Greater => BigInt::from_parts(self.neg, sub_mag(&self.mag, &o.mag)),
            Ordering::Less => BigInt::from_parts(o.neg, sub_mag(&o.mag, &self.mag)),
        }
    }

    /// Subtraction.
    pub fn sub(&self, o: &BigInt) -> BigInt {
        self.add(&o.neg())
    }

    /// Multiplication.
    pub fn mul(&self, o: &BigInt) -> BigInt {
        BigInt::from_parts(self.neg != o.neg, mul_mag(&self.mag, &o.mag))
    }

    /// Truncating division (`None` for division by zero).
    pub fn div(&self, o: &BigInt) -> Option<BigInt> {
        if o.is_zero() {
            return None;
        }
        let (q, _) = divmod_mag(&self.mag, &o.mag);
        Some(BigInt::from_parts(self.neg != o.neg, q))
    }

    /// Remainder with the sign of the dividend (`None` for zero divisor).
    pub fn rem(&self, o: &BigInt) -> Option<BigInt> {
        if o.is_zero() {
            return None;
        }
        let (_, r) = divmod_mag(&self.mag, &o.mag);
        Some(BigInt::from_parts(self.neg, r))
    }

    /// Exponentiation with a non-negative exponent; `None` if the exponent
    /// is negative or too large.
    pub fn pow(&self, e: &BigInt) -> Option<BigInt> {
        if e.neg {
            return None;
        }
        if self.is_zero() {
            return Some(if e.is_zero() {
                BigInt::from_i64(1)
            } else {
                BigInt::zero()
            });
        }
        if self.mag == [1] {
            let odd = e.mag.first().is_some_and(|x| x & 1 == 1);
            return Some(BigInt::from_parts(self.neg && odd, vec![1]));
        }
        if e.mag.len() > 1 || e.mag.first().copied().unwrap_or(0) > 1_000_000 {
            return None;
        }
        let mut exp = e.mag.first().copied().unwrap_or(0);
        let mut base = self.clone();
        let mut acc = BigInt::from_i64(1);
        while exp > 0 {
            if exp & 1 == 1 {
                acc = acc.mul(&base);
            }
            exp >>= 1;
            if exp > 0 {
                base = base.mul(&base);
            }
        }
        Some(acc)
    }

    /// Comparison.
    #[allow(clippy::should_implement_trait)]
    pub fn cmp(&self, o: &BigInt) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => cmp_mag(&self.mag, &o.mag),
            (true, true) => cmp_mag(&o.mag, &self.mag),
        }
    }

    /// Compares with a Number (NaN gives `None`).
    pub fn cmp_f64(&self, n: f64) -> Option<Ordering> {
        if n.is_nan() {
            return None;
        }
        if n == f64::INFINITY {
            return Some(Ordering::Less);
        }
        if n == f64::NEG_INFINITY {
            return Some(Ordering::Greater);
        }
        let fl = n.floor();
        let i = BigInt::from_f64(fl).unwrap_or_default();
        match self.cmp(&i) {
            Ordering::Equal => {
                if fl < n {
                    Some(Ordering::Less)
                } else {
                    Some(Ordering::Equal)
                }
            }
            o => Some(o),
        }
    }

    /// Two's-complement limbs of length `n` (sign-extended).
    fn to_twos(&self, n: usize) -> Vec<u32> {
        let mut v = self.mag.clone();
        v.resize(n, 0);
        if self.neg {
            for x in v.iter_mut() {
                *x = !*x;
            }
            for x in v.iter_mut() {
                let (s, c) = x.overflowing_add(1);
                *x = s;
                if !c {
                    break;
                }
            }
        }
        v
    }

    fn from_twos(mut v: Vec<u32>) -> BigInt {
        let neg = v.last().is_some_and(|x| x >> 31 == 1);
        if neg {
            for x in v.iter_mut() {
                *x = !*x;
            }
            for x in v.iter_mut() {
                let (s, c) = x.overflowing_add(1);
                *x = s;
                if !c {
                    break;
                }
            }
        }
        BigInt::from_parts(neg, v)
    }

    fn bitop(&self, o: &BigInt, f: impl Fn(u32, u32) -> u32) -> BigInt {
        let n = self.mag.len().max(o.mag.len()) + 1;
        let a = self.to_twos(n);
        let b = o.to_twos(n);
        BigInt::from_twos(a.iter().zip(&b).map(|(x, y)| f(*x, *y)).collect())
    }

    /// Bitwise AND.
    pub fn bitand(&self, o: &BigInt) -> BigInt {
        self.bitop(o, |a, b| a & b)
    }

    /// Bitwise OR.
    pub fn bitor(&self, o: &BigInt) -> BigInt {
        self.bitop(o, |a, b| a | b)
    }

    /// Bitwise XOR.
    pub fn bitxor(&self, o: &BigInt) -> BigInt {
        self.bitop(o, |a, b| a ^ b)
    }

    /// Bitwise NOT (`-x - 1`).
    pub fn bitnot(&self) -> BigInt {
        self.neg().sub(&BigInt::from_i64(1))
    }

    /// Left shift by a (possibly negative) amount; `None` if too large.
    pub fn shl(&self, n: &BigInt) -> Option<BigInt> {
        if n.neg {
            return self.shr(&n.neg());
        }
        if n.mag.len() > 1 || n.mag.first().copied().unwrap_or(0) > 1 << 30 {
            return if self.is_zero() {
                Some(BigInt::zero())
            } else {
                None
            };
        }
        let s = n.mag.first().copied().unwrap_or(0) as usize;
        Some(BigInt::from_parts(self.neg, shl_mag(&self.mag, s)))
    }

    /// Arithmetic right shift (floor) by a (possibly negative) amount.
    pub fn shr(&self, n: &BigInt) -> Option<BigInt> {
        if n.neg {
            return self.shl(&n.neg());
        }
        if n.mag.len() > 1 || n.mag.first().copied().unwrap_or(0) > 1 << 30 {
            return Some(if self.neg {
                BigInt::from_i64(-1)
            } else {
                BigInt::zero()
            });
        }
        let s = n.mag.first().copied().unwrap_or(0) as usize;
        let (m, lost) = shr_mag(&self.mag, s);
        let r = BigInt::from_parts(self.neg, m);
        Some(if self.neg && lost {
            r.sub(&BigInt::from_i64(1))
        } else {
            r
        })
    }

    /// `BigInt.asUintN(bits, self)`.
    pub fn as_uint_n(&self, bits: u64) -> BigInt {
        if bits == 0 {
            return BigInt::zero();
        }
        let words = bits.div_ceil(32) as usize;
        let n = words.max(self.mag.len()) + 1;
        let mut v = self.to_twos(n);
        v.truncate(words);
        let rem = (bits % 32) as u32;
        if rem != 0
            && let Some(last) = v.last_mut()
        {
            *last &= (1u32 << rem) - 1;
        }
        BigInt::from_parts(false, v)
    }

    /// `BigInt.asIntN(bits, self)`.
    pub fn as_int_n(&self, bits: u64) -> BigInt {
        if bits == 0 {
            return BigInt::zero();
        }
        let u = self.as_uint_n(bits);
        // If bit (bits-1) is set, subtract 2^bits.
        let top = bits - 1;
        let word = (top / 32) as usize;
        let set = u.mag.get(word).is_some_and(|w| (w >> (top % 32)) & 1 == 1);
        if set {
            let two = BigInt::from_parts(false, shl_mag(&[1], bits as usize));
            u.sub(&two)
        } else {
            u
        }
    }

    /// Truncates to i64 (wrapping, two's complement).
    pub fn to_i64_wrapping(&self) -> i64 {
        let v = self.as_uint_n(64);
        let mut m = 0u64;
        for (i, &l) in v.mag.iter().enumerate().take(2) {
            m |= u64::from(l) << (32 * i);
        }
        m as i64
    }

    /// Truncates to u64 (wrapping).
    pub fn to_u64_wrapping(&self) -> u64 {
        self.to_i64_wrapping() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> BigInt {
        if let Some(r) = s.strip_prefix('-') {
            BigInt::parse_digits(r, 10).unwrap().neg()
        } else {
            BigInt::parse_digits(s, 10).unwrap()
        }
    }

    #[test]
    fn arithmetic() {
        let x = b("123456789012345678901234567890");
        let y = b("987654321");
        assert_eq!(
            x.mul(&y).to_string_radix(10),
            "121932631124828532112482853211126352690"
        );
        assert_eq!(
            x.div(&y).unwrap().to_string_radix(10),
            "124999998873437499901"
        );
        assert_eq!(x.rem(&y).unwrap().to_string_radix(10), "574845669");
        assert_eq!(b("-7").div(&b("2")).unwrap(), b("-3"));
        assert_eq!(b("-7").rem(&b("2")).unwrap(), b("-1"));
        assert_eq!(
            b("2").pow(&b("100")).unwrap().to_string_radix(16),
            format!("1{}", "0".repeat(25))
        );
        assert_eq!(b("5").sub(&b("8")), b("-3"));
        assert_eq!(b("255").to_string_radix(16), "ff");
    }

    #[test]
    fn bits_and_conversions() {
        assert_eq!(b("-1").bitand(&b("255")), b("255"));
        assert_eq!(b("-8").shr(&b("1")).unwrap(), b("-4"));
        assert_eq!(b("-7").shr(&b("1")).unwrap(), b("-4"));
        assert_eq!(
            b("1").shl(&b("64")).unwrap().to_string_radix(10),
            "18446744073709551616"
        );
        assert_eq!(b("-1").as_uint_n(8), b("255"));
        assert_eq!(b("255").as_int_n(8), b("-1"));
        assert_eq!(b("5").bitnot(), b("-6"));
        assert_eq!(
            BigInt::from_f64(1e20).unwrap().to_string_radix(10),
            "100000000000000000000"
        );
        assert_eq!(b("9007199254740993").to_f64(), 9007199254740992.0);
        assert_eq!(b("-12345").to_f64(), -12345.0);
        assert_eq!(b("3").cmp_f64(3.5), Some(Ordering::Less));
    }
}
