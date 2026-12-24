//! Type conversion and operators
//! ([§7.1](https://tc39.es/ecma262/#sec-type-conversion),
//! [§7.2](https://tc39.es/ecma262/#sec-testing-and-comparison-operations),
//! [§13](https://tc39.es/ecma262/#sec-ecmascript-language-expressions)).

use std::cmp::Ordering;
use std::rc::Rc;

use oxide_js_bytecode::code::BinOp;

use crate::bigint::BigInt;
use crate::object::{JsObject, ObjectKind};
use crate::value::{JsStr, ObjRef, PropertyKey, Value};
use crate::vm::{JsResult, Vm};

/// `StrWhiteSpaceChar`.
pub fn is_js_whitespace(c: u16) -> bool {
    matches!(
        c,
        0x09 | 0x0B | 0x0C | 0x20 | 0xA0 | 0xFEFF | 0x0A | 0x0D | 0x2028 | 0x2029 | 0x1680 | 0x2000
            ..=0x200A | 0x202F | 0x205F | 0x3000
    )
}

/// Trims `StrWhiteSpaceChar`s from both ends.
pub fn trim_js(units: &[u16]) -> &[u16] {
    let start = units
        .iter()
        .position(|&c| !is_js_whitespace(c))
        .unwrap_or(units.len());
    let end = units
        .iter()
        .rposition(|&c| !is_js_whitespace(c))
        .map_or(start, |e| e + 1);
    &units[start..end]
}

/// StringToNumber ([§7.1.4.1.1](https://tc39.es/ecma262/#sec-stringtonumber)).
pub fn string_to_number(s: &JsStr) -> f64 {
    let t = trim_js(s.units());
    if t.is_empty() {
        return 0.0;
    }
    if t.iter().any(|&c| c > 0x7f) {
        return f64::NAN;
    }
    let text: String = t.iter().map(|&c| c as u8 as char).collect();
    parse_numeric_literal(&text).unwrap_or(f64::NAN)
}

fn parse_numeric_literal(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    if b.len() > 2 && b[0] == b'0' {
        let radix = match b[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let mut v = 0f64;
            for &c in &b[2..] {
                let d = (c as char).to_digit(radix)?;
                v = v * f64::from(radix) + f64::from(d);
            }
            // Large hex values: recompute exactly via BigInt rounding.
            if v >= 9007199254740992.0 {
                return BigInt::parse_digits(&text[2..], radix).map(|b| b.to_f64());
            }
            return Some(v);
        }
    }
    let (sign, rest) = match b.first() {
        Some(b'+') => (1.0, &text[1..]),
        Some(b'-') => (-1.0, &text[1..]),
        _ => (1.0, text),
    };
    if rest == "Infinity" {
        return Some(sign * f64::INFINITY);
    }
    // StrUnsignedDecimalLiteral: digits [. digits] [e[+-]digits] | . digits …
    let rb = rest.as_bytes();
    let mut i = 0;
    let mut digits = 0;
    while i < rb.len() && rb[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < rb.len() && rb[i] == b'.' {
        i += 1;
        while i < rb.len() && rb[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if i < rb.len() && (rb[i] == b'e' || rb[i] == b'E') {
        i += 1;
        if i < rb.len() && (rb[i] == b'+' || rb[i] == b'-') {
            i += 1;
        }
        let s = i;
        while i < rb.len() && rb[i].is_ascii_digit() {
            i += 1;
        }
        if i == s {
            return None;
        }
    }
    if i != rb.len() {
        return None;
    }
    rest.parse::<f64>().ok().map(|v| sign * v)
}

/// StringIndexOf ([§6.1.4.1](https://tc39.es/ecma262/#sec-stringindexof)).
pub fn string_index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        i += unit_position(&hay[i..=last_start], first)?;
        if hay[i..i + needle.len()] == *needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The first position of `u`; whole blocks without it are passed over with
/// a loop the compiler vectorizes.
fn unit_position(hay: &[u16], u: u16) -> Option<usize> {
    const BLOCK: usize = 32;
    let (blocks, _) = hay.as_chunks::<BLOCK>();
    let skip = blocks
        .iter()
        .take_while(|b| !b.iter().fold(false, |found, &x| found | (x == u)))
        .count()
        * BLOCK;
    hay[skip..].iter().position(|&x| x == u).map(|i| skip + i)
}

/// Number::toString as a JS string.
pub fn number_to_jsstr(n: f64) -> JsStr {
    // A direct-mapped cache of recent conversions (as V8's number-string
    // cache): code that builds strings from numbers (SVG paths, styles,
    // keys) converts the same values over and over.
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<Option<(u64, JsStr)>>> =
            std::cell::RefCell::new(vec![None; NUMBER_STRINGS]);
    }
    let bits = n.to_bits();
    let h = (bits ^ (bits >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - NUMBER_STRINGS_LOG2);
    let h = h as usize;
    if let Some(s) = CACHE.with(|c| match &c.borrow()[h] {
        Some((b, s)) if *b == bits => Some(s.clone()),
        _ => None,
    }) {
        return s;
    }
    let s = number_to_jsstr_uncached(n);
    CACHE.with(|c| c.borrow_mut()[h] = Some((bits, s.clone())));
    s
}

/// Entries of `number_to_jsstr`'s cache.
const NUMBER_STRINGS_LOG2: u32 = 10;
const NUMBER_STRINGS: usize = 1 << NUMBER_STRINGS_LOG2;

fn number_to_jsstr_uncached(n: f64) -> JsStr {
    // Integers (array indices, counters: `"k" + i`) without formatting.
    if n.fract() == 0.0 && n.abs() < 1e15 && !(n == 0.0 && n.is_sign_negative()) {
        let mut x = n.abs() as u64;
        let mut buf = [0u16; 17];
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = u16::from(b'0') + (x % 10) as u16;
            x /= 10;
            if x == 0 {
                break;
            }
        }
        if n < 0.0 {
            i -= 1;
            buf[i] = u16::from(b'-');
        }
        return JsStr::from_units(&buf[i..]);
    }
    JsStr::from(oxide_js_bytecode::number_to_string(n))
}

/// Number::toString(radix) for radix 2..=36.
pub fn number_to_string_radix(n: f64, radix: u32) -> String {
    if radix == 10 || !n.is_finite() {
        return oxide_js_bytecode::number_to_string(n);
    }
    if n == 0.0 {
        return "0".into();
    }
    let neg = n < 0.0;
    let x = n.abs();
    let mut int = x.trunc();
    let mut frac = x - int;
    let mut s = Vec::new();
    if int == 0.0 {
        s.push(b'0');
    }
    while int > 0.0 {
        let d = (int % f64::from(radix)) as u32;
        s.push(std::char::from_digit(d, radix).unwrap_or('0') as u8);
        int = (int / f64::from(radix)).trunc();
    }
    s.reverse();
    if frac > 0.0 {
        s.push(b'.');
        // Enough digits to round-trip approximately.
        let mut delta = 0.5 * (f64::from_bits(x.to_bits() + 1) - x);
        delta = delta.max(f64::from_bits(1));
        let mut count = 0;
        loop {
            frac *= f64::from(radix);
            delta *= f64::from(radix);
            let d = frac.trunc() as u32;
            frac -= f64::from(d);
            s.push(std::char::from_digit(d, radix).unwrap_or('0') as u8);
            count += 1;
            if frac < delta || count > 1100 {
                break;
            }
            if 1.0 - frac < delta {
                // Round up.
                let mut i = s.len() - 1;
                loop {
                    if s[i] == b'.' {
                        i -= 1;
                        continue;
                    }
                    let d = (s[i] as char).to_digit(radix).unwrap_or(0) + 1;
                    if d < radix {
                        s[i] = std::char::from_digit(d, radix).unwrap_or('0') as u8;
                        break;
                    }
                    s[i] = b'0';
                    if i == 0 {
                        s.insert(0, b'1');
                        break;
                    }
                    i -= 1;
                }
                break;
            }
        }
        while s.last() == Some(&b'0') {
            s.pop();
        }
        if s.last() == Some(&b'.') {
            s.pop();
        }
    }
    let mut out = String::from_utf8(s).unwrap_or_default();
    if neg {
        out.insert(0, '-');
    }
    out
}

/// StringToBigInt ([§7.1.14](https://tc39.es/ecma262/#sec-stringtobigint)).
pub fn string_to_bigint(s: &JsStr) -> Option<BigInt> {
    let t = trim_js(s.units());
    if t.iter().any(|&c| c > 0x7f) {
        return None;
    }
    let text: String = t.iter().map(|&c| c as u8 as char).collect();
    if text.is_empty() {
        return Some(BigInt::zero());
    }
    let b = text.as_bytes();
    if b.len() > 2 && b[0] == b'0' {
        let radix = match b[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            return BigInt::parse_digits(&text[2..], radix);
        }
    }
    let (neg, rest) = match b[0] {
        b'+' => (false, &text[1..]),
        b'-' => (true, &text[1..]),
        _ => (false, &text[..]),
    };
    let v = BigInt::parse_digits(rest, 10)?;
    Some(if neg { v.neg() } else { v })
}

/// ToInt32 of a number.
pub fn f64_to_int32(n: f64) -> i32 {
    f64_to_uint32(n) as i32
}

/// ToUint32 of a number.
pub fn f64_to_uint32(n: f64) -> u32 {
    if n.abs() < 9.0e18 {
        // Truncation toward zero, then wrapping modulo 2^32.
        return n as i64 as u32;
    }
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let i = n.trunc();
    let m = i.rem_euclid(4294967296.0);
    m as u32
}

/// ToIntegerOrInfinity of a number.
pub fn f64_to_integer(n: f64) -> f64 {
    if n.is_nan() || n == 0.0 {
        0.0
    } else {
        n.trunc()
    }
}

/// SameValue.
pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_nan() && y.is_nan() {
                return true;
            }
            x == y && x.is_sign_negative() == y.is_sign_negative()
        }
        _ => strict_equals(a, b),
    }
}

/// SameValueZero.
pub fn same_value_zero(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => (x.is_nan() && y.is_nan()) || x == y,
        _ => strict_equals(a, b),
    }
}

/// IsStrictlyEqual.
pub fn strict_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Symbol(x), Value::Symbol(y)) => x == y,
        (Value::BigInt(x), Value::BigInt(y)) => x == y,
        (Value::Object(x), Value::Object(y)) => x == y,
        (Value::Empty, Value::Empty) => true,
        _ => false,
    }
}

/// Hint for ToPrimitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    /// No preference.
    Default,
    /// Number.
    Number,
    /// String.
    String,
}

/// A numeric value (Number or BigInt).
#[derive(Debug, Clone)]
pub enum Numeric {
    /// Number.
    Number(f64),
    /// BigInt.
    BigInt(Rc<BigInt>),
}

impl Vm {
    /// Gives object `o` the `[[IsHTMLDDA]]` internal slot (Annex B
    /// `document.all` semantics). Use this rather than setting
    /// [`JsObject::html_dda`](crate::object::JsObject::html_dda) directly:
    /// compiled code assumes no such object exists until this is called.
    pub fn set_html_dda(&mut self, o: crate::value::ObjRef) {
        self.html_dda_used = true;
        self.obj_mut(o).html_dda = true;
    }

    /// Whether the object has `[[IsHTMLDDA]]`.
    pub fn is_html_dda(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if self.c_unforwarded(*o).is_none() && self.obj(*o).html_dda)
    }

    /// `typeof v`.
    pub fn type_of(&self, v: &Value) -> &'static str {
        crate::vm::TYPEOF_NAMES[self.type_of_index(v)]
    }

    /// `typeof v` as an index into [`TYPEOF_NAMES`](crate::vm::TYPEOF_NAMES).
    fn type_of_index(&self, v: &Value) -> usize {
        match v {
            Value::Undefined | Value::Empty => 0,
            Value::Null => 1,
            Value::Bool(_) => 2,
            Value::Number(_) => 3,
            Value::String(_) => 4,
            Value::Symbol(_) => 5,
            Value::BigInt(_) => 6,
            Value::Object(o) => self.type_of_object(*o),
        }
    }

    #[inline]
    fn type_of_object(&self, o: crate::value::ObjRef) -> usize {
        let obj = self.obj(o);
        if obj.html_dda {
            0
        } else if obj.is_callable() {
            7
        } else {
            1
        }
    }

    /// `typeof v` as a string value: one of eight strings the VM keeps, so
    /// nothing is allocated.
    pub fn type_of_value(&self, v: &Value) -> Value {
        Value::String(self.strs.type_names[self.type_of_index(v)].clone())
    }

    /// `typeof r` for a raw value, as a raw value (a pinned entry of the
    /// primitive table: no allocation, no table traffic).
    #[inline]
    pub(crate) fn type_of_raw(&mut self, r: crate::value::RawValue) -> crate::value::RawValue {
        use crate::value::Raw;
        let i = match r.unpack() {
            Raw::Undefined | Raw::Empty => 0,
            Raw::Null => 1,
            Raw::Bool(_) => 2,
            Raw::Number(_) => 3,
            Raw::String(_) => 4,
            Raw::Symbol(_) => 5,
            Raw::BigInt(_) => 6,
            Raw::Object(o) => self.type_of_object(o),
        };
        match &self.strs.type_raws {
            Some(t) => t[i],
            None => self.typeof_raws()[i],
        }
    }

    /// ToPrimitive ([§7.1.1](https://tc39.es/ecma262/#sec-toprimitive)).
    pub fn to_primitive(&mut self, v: &Value, hint: Hint) -> JsResult<Value> {
        let Value::Object(o) = v else {
            return Ok(v.clone());
        };
        let sym = self.symbols.to_primitive.clone();
        let exotic = self.get_method(v, &PropertyKey::Symbol(sym))?;
        if !exotic.is_undefined() {
            let h = match hint {
                Hint::Default => "default",
                Hint::Number => "number",
                Hint::String => "string",
            };
            let r = self.call(&exotic, v.clone(), &[Value::str(h)])?;
            if r.is_object() {
                return Err(self.type_error("Cannot convert object to primitive value"));
            }
            return Ok(r);
        }
        self.ordinary_to_primitive(
            *o,
            if hint == Hint::String {
                Hint::String
            } else {
                Hint::Number
            },
        )
    }

    /// OrdinaryToPrimitive.
    pub fn ordinary_to_primitive(&mut self, o: ObjRef, hint: Hint) -> JsResult<Value> {
        let names = if hint == Hint::String {
            ["toString", "valueOf"]
        } else {
            ["valueOf", "toString"]
        };
        for n in names {
            let m = self.get(o, &PropertyKey::from_static(n), &Value::Object(o))?;
            if self.is_callable(&m) {
                let r = self.call(&m, Value::Object(o), &[])?;
                if !r.is_object() {
                    return Ok(r);
                }
            }
        }
        Err(self.type_error("Cannot convert object to primitive value"))
    }

    /// ToNumber.
    pub fn to_number(&mut self, v: &Value) -> JsResult<f64> {
        Ok(match v {
            Value::Undefined | Value::Empty => f64::NAN,
            Value::Null => 0.0,
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::Number(n) => *n,
            Value::String(s) => string_to_number(s),
            Value::Symbol(_) => {
                return Err(self.type_error("Cannot convert a Symbol value to a number"));
            }
            Value::BigInt(_) => {
                return Err(self.type_error("Cannot convert a BigInt value to a number"));
            }
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::Number)?;
                return self.to_number(&p);
            }
        })
    }

    /// ToNumeric.
    pub fn to_numeric(&mut self, v: &Value) -> JsResult<Numeric> {
        let p = self.to_primitive(v, Hint::Number)?;
        if let Value::BigInt(b) = p {
            return Ok(Numeric::BigInt(b));
        }
        Ok(Numeric::Number(self.to_number(&p)?))
    }

    /// ToString.
    pub fn to_string(&mut self, v: &Value) -> JsResult<JsStr> {
        Ok(match v {
            Value::Undefined | Value::Empty => self.strs.type_names[0].clone(),
            Value::Null => self.strs.null.clone(),
            Value::Bool(true) => self.strs.true_.clone(),
            Value::Bool(false) => self.strs.false_.clone(),
            Value::Number(n) => number_to_jsstr(*n),
            Value::String(s) => s.clone(),
            Value::Symbol(_) => {
                return Err(self.type_error("Cannot convert a Symbol value to a string"));
            }
            Value::BigInt(b) => JsStr::from(b.to_string_radix(10)),
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::String)?;
                return self.to_string(&p);
            }
        })
    }

    /// ToPropertyKey.
    pub fn to_property_key(&mut self, v: &Value) -> JsResult<PropertyKey> {
        match v {
            Value::String(s) => Ok(PropertyKey::from_str_value(s.clone())),
            Value::Symbol(s) => Ok(PropertyKey::Symbol(s.clone())),
            Value::Number(n) if *n >= 0.0 && *n < 4294967295.0 && n.fract() == 0.0 => {
                if *n == 0.0 && n.is_sign_negative() {
                    return Ok(PropertyKey::Index(0));
                }
                Ok(PropertyKey::Index(*n as u32))
            }
            _ => {
                let p = self.to_primitive(v, Hint::String)?;
                if let Value::Symbol(s) = p {
                    return Ok(PropertyKey::Symbol(s));
                }
                let s = self.to_string(&p)?;
                Ok(PropertyKey::from_str_value(s))
            }
        }
    }

    /// ToObject.
    pub fn to_object(&mut self, v: &Value) -> JsResult<ObjRef> {
        let i = self.intrinsics();
        let (proto, kind) = match v {
            Value::Object(o) => return Ok(*o),
            Value::Undefined | Value::Null | Value::Empty => {
                return Err(self.type_error("Cannot convert undefined or null to object"));
            }
            Value::Bool(b) => (i.boolean_prototype, ObjectKind::Boolean(*b)),
            Value::Number(n) => (i.number_prototype, ObjectKind::Number(*n)),
            Value::String(s) => (i.string_prototype, ObjectKind::String(s.clone())),
            Value::Symbol(s) => (i.symbol_prototype, ObjectKind::Symbol(s.clone())),
            Value::BigInt(b) => (i.bigint_prototype, ObjectKind::BigInt(b.clone())),
        };
        let len = if let ObjectKind::String(s) = &kind {
            Some(s.len())
        } else {
            None
        };
        let o = self.alloc(JsObject::new(Some(proto), kind));
        if let Some(len) = len {
            self.define_value(o, "length", Value::Number(len as f64), 0);
        }
        Ok(o)
    }

    /// ToIntegerOrInfinity.
    pub fn to_integer_or_infinity(&mut self, v: &Value) -> JsResult<f64> {
        let n = self.to_number(v)?;
        Ok(f64_to_integer(n))
    }

    /// ToLength.
    pub fn to_length(&mut self, v: &Value) -> JsResult<f64> {
        let n = self.to_integer_or_infinity(v)?;
        Ok(n.clamp(0.0, 9007199254740991.0))
    }

    /// ToIndex.
    pub fn to_index(&mut self, v: &Value) -> JsResult<usize> {
        let n = self.to_integer_or_infinity(v)?;
        if !(0.0..=9007199254740991.0).contains(&n) {
            return Err(self.range_error("Invalid index"));
        }
        Ok(n as usize)
    }

    /// ToInt32.
    pub fn to_int32(&mut self, v: &Value) -> JsResult<i32> {
        Ok(f64_to_int32(self.to_number(v)?))
    }

    /// ToUint32.
    pub fn to_uint32(&mut self, v: &Value) -> JsResult<u32> {
        Ok(f64_to_uint32(self.to_number(v)?))
    }

    /// ToBigInt ([§7.1.13](https://tc39.es/ecma262/#sec-tobigint)).
    pub fn to_bigint(&mut self, v: &Value) -> JsResult<Rc<BigInt>> {
        let p = self.to_primitive(v, Hint::Number)?;
        match p {
            Value::BigInt(b) => Ok(b),
            Value::Bool(b) => Ok(Rc::new(BigInt::from_i64(i64::from(b)))),
            Value::String(s) => match string_to_bigint(&s) {
                Some(b) => Ok(Rc::new(b)),
                None => Err(self.throw_error(
                    crate::vm::ErrorType::Syntax,
                    "Cannot convert string to BigInt",
                )),
            },
            Value::Undefined | Value::Null | Value::Empty => {
                Err(self.type_error("Cannot convert to BigInt"))
            }
            Value::Number(_) => Err(self.type_error("Cannot convert a Number to a BigInt")),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol to a BigInt")),
            Value::Object(_) => Err(self.type_error("Cannot convert object to BigInt")),
        }
    }

    /// IsLooselyEqual ([§7.2.14](https://tc39.es/ecma262/#sec-islooselyequal)).
    pub fn loose_equals(&mut self, a: &Value, b: &Value) -> JsResult<bool> {
        Ok(match (a, b) {
            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
            (Value::Object(_), Value::Undefined | Value::Null) => self.is_html_dda(a),
            (Value::Undefined | Value::Null, Value::Object(_)) => self.is_html_dda(b),
            (Value::Number(_), Value::String(s)) => {
                strict_equals(a, &Value::Number(string_to_number(s)))
            }
            (Value::String(s), Value::Number(_)) => {
                strict_equals(&Value::Number(string_to_number(s)), b)
            }
            (Value::BigInt(x), Value::String(s)) | (Value::String(s), Value::BigInt(x)) => {
                string_to_bigint(s).is_some_and(|y| **x == y)
            }
            (Value::Bool(x), _) => {
                let n = Value::Number(f64::from(u8::from(*x)));
                return self.loose_equals(&n, b);
            }
            (_, Value::Bool(y)) => {
                let n = Value::Number(f64::from(u8::from(*y)));
                return self.loose_equals(a, &n);
            }
            (
                Value::Number(_) | Value::String(_) | Value::BigInt(_) | Value::Symbol(_),
                Value::Object(_),
            ) => {
                let p = self.to_primitive(b, Hint::Default)?;
                return self.loose_equals(a, &p);
            }
            (
                Value::Object(_),
                Value::Number(_) | Value::String(_) | Value::BigInt(_) | Value::Symbol(_),
            ) => {
                let p = self.to_primitive(a, Hint::Default)?;
                return self.loose_equals(&p, b);
            }
            (Value::BigInt(x), Value::Number(n)) | (Value::Number(n), Value::BigInt(x)) => {
                x.cmp_f64(*n) == Some(Ordering::Equal)
            }
            _ => strict_equals(a, b),
        })
    }

    /// IsLessThan; `None` = undefined (NaN involved).
    fn less_than(&mut self, a: &Value, b: &Value, left_first: bool) -> JsResult<Option<bool>> {
        let (px, py) = if left_first {
            let px = self.to_primitive(a, Hint::Number)?;
            let py = self.to_primitive(b, Hint::Number)?;
            (px, py)
        } else {
            let py = self.to_primitive(b, Hint::Number)?;
            let px = self.to_primitive(a, Hint::Number)?;
            (px, py)
        };
        if let (Value::String(x), Value::String(y)) = (&px, &py) {
            return Ok(Some(x.units() < y.units()));
        }
        if let (Value::BigInt(x), Value::String(y)) = (&px, &py) {
            return Ok(string_to_bigint(y).map(|y| x.cmp(&y) == Ordering::Less));
        }
        if let (Value::String(x), Value::BigInt(y)) = (&px, &py) {
            return Ok(string_to_bigint(x).map(|x| x.cmp(y) == Ordering::Less));
        }
        let nx = self.to_numeric(&px)?;
        let ny = self.to_numeric(&py)?;
        Ok(match (nx, ny) {
            (Numeric::Number(x), Numeric::Number(y)) => {
                if x.is_nan() || y.is_nan() {
                    None
                } else {
                    Some(x < y)
                }
            }
            (Numeric::BigInt(x), Numeric::BigInt(y)) => Some(x.cmp(&y) == Ordering::Less),
            (Numeric::BigInt(x), Numeric::Number(y)) => x.cmp_f64(y).map(|o| o == Ordering::Less),
            (Numeric::Number(x), Numeric::BigInt(y)) => {
                y.cmp_f64(x).map(|o| o == Ordering::Greater)
            }
        })
    }

    /// Applies a binary operator.
    pub fn binary_op(&mut self, op: BinOp, l: &Value, r: &Value) -> JsResult<Value> {
        use BinOp::*;
        // Fast paths.
        if let (Value::Number(x), Value::Number(y)) = (l, r) {
            let (x, y) = (*x, *y);
            match op {
                Add => return Ok(Value::Number(x + y)),
                Sub => return Ok(Value::Number(x - y)),
                Mul => return Ok(Value::Number(x * y)),
                Div => return Ok(Value::Number(x / y)),
                Lt => return Ok(Value::Bool(x < y)),
                Gt => return Ok(Value::Bool(x > y)),
                LtEq => return Ok(Value::Bool(x <= y)),
                GtEq => return Ok(Value::Bool(x >= y)),
                StrictEq | Eq => return Ok(Value::Bool(x == y)),
                StrictNotEq | NotEq => return Ok(Value::Bool(x != y)),
                _ => {}
            }
        }
        match op {
            StrictEq => return Ok(Value::Bool(strict_equals(l, r))),
            StrictNotEq => return Ok(Value::Bool(!strict_equals(l, r))),
            Eq => return Ok(Value::Bool(self.loose_equals(l, r)?)),
            NotEq => return Ok(Value::Bool(!self.loose_equals(l, r)?)),
            Lt => return Ok(Value::Bool(self.less_than(l, r, true)? == Some(true))),
            Gt => return Ok(Value::Bool(self.less_than(r, l, false)? == Some(true))),
            LtEq => return Ok(Value::Bool(self.less_than(r, l, false)? == Some(false))),
            GtEq => return Ok(Value::Bool(self.less_than(l, r, true)? == Some(false))),
            InstanceOf => return Ok(Value::Bool(self.instance_of(l, r)?)),
            In => {
                let Value::Object(o) = r else {
                    return Err(self.type_error(
                        "Cannot use 'in' operator to search for a key in a non-object",
                    ));
                };
                let k = self.to_property_key(l)?;
                return Ok(Value::Bool(self.has_property(*o, &k)?));
            }
            Add => {
                let lp = self.to_primitive(l, Hint::Default)?;
                let rp = self.to_primitive(r, Hint::Default)?;
                if matches!(lp, Value::String(_)) || matches!(rp, Value::String(_)) {
                    let ls = self.to_string(&lp)?;
                    let rs = self.to_string(&rp)?;
                    if ls.len() + rs.len() > crate::MAX_STRING_LEN {
                        return Err(self.range_error("Invalid string length"));
                    }
                    return Ok(Value::String(ls.concat(&rs)));
                }
                return self.numeric_op(op, &lp, &rp);
            }
            _ => {}
        }
        self.numeric_op(op, l, r)
    }

    fn numeric_op(&mut self, op: BinOp, l: &Value, r: &Value) -> JsResult<Value> {
        use BinOp::*;
        let ln = self.to_numeric(l)?;
        let rn = self.to_numeric(r)?;
        match (ln, rn) {
            (Numeric::Number(x), Numeric::Number(y)) => Ok(Value::Number(match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div => x / y,
                Rem => js_rem(x, y),
                Exp => js_pow(x, y),
                BitAnd => f64::from(f64_to_int32(x) & f64_to_int32(y)),
                BitOr => f64::from(f64_to_int32(x) | f64_to_int32(y)),
                BitXor => f64::from(f64_to_int32(x) ^ f64_to_int32(y)),
                Shl => f64::from(f64_to_int32(x).wrapping_shl(f64_to_uint32(y) & 31)),
                Shr => f64::from(f64_to_int32(x) >> (f64_to_uint32(y) & 31)),
                UShr => f64::from(f64_to_uint32(x) >> (f64_to_uint32(y) & 31)),
                _ => unreachable!("not a numeric operator"),
            })),
            (Numeric::BigInt(x), Numeric::BigInt(y)) => {
                let r = match op {
                    Add => Some(x.add(&y)),
                    Sub => Some(x.sub(&y)),
                    Mul => Some(x.mul(&y)),
                    Div => match x.div(&y) {
                        Some(v) => Some(v),
                        None => return Err(self.range_error("Division by zero")),
                    },
                    Rem => match x.rem(&y) {
                        Some(v) => Some(v),
                        None => return Err(self.range_error("Division by zero")),
                    },
                    Exp => {
                        if y.is_negative() {
                            return Err(self.range_error("Exponent must be non-negative"));
                        }
                        x.pow(&y)
                    }
                    BitAnd => Some(x.bitand(&y)),
                    BitOr => Some(x.bitor(&y)),
                    BitXor => Some(x.bitxor(&y)),
                    Shl => x.shl(&y),
                    Shr => x.shr(&y),
                    UShr => {
                        return Err(
                            self.type_error("BigInts have no unsigned right shift, use >> instead")
                        );
                    }
                    _ => unreachable!("not a numeric operator"),
                };
                match r {
                    Some(v) => Ok(Value::BigInt(Rc::new(v))),
                    None => Err(self.range_error("Maximum BigInt size exceeded")),
                }
            }
            _ => {
                Err(self.type_error("Cannot mix BigInt and other types, use explicit conversions"))
            }
        }
    }
}

/// Number remainder (truncating, like C fmod).
pub fn js_rem(x: f64, y: f64) -> f64 {
    // Integers (the common case): exact integer remainder, avoiding fmod.
    let (xi, yi) = (x as i64, y as i64);
    if xi as f64 == x && yi as f64 == y && yi != 0 && x.abs() < 9.0e15 && y.abs() < 9.0e15 {
        let r = xi % yi;
        return if r == 0 { 0.0f64.copysign(x) } else { r as f64 };
    }
    if y.is_infinite() && x.is_finite() {
        return x;
    }
    let r = x % y;
    if r == 0.0 { 0.0f64.copysign(x) } else { r }
}

/// Number::exponentiate.
pub fn js_pow(x: f64, y: f64) -> f64 {
    if y.is_nan() {
        return f64::NAN;
    }
    if y == 0.0 {
        return 1.0;
    }
    if (x == 1.0 || x == -1.0) && y.is_infinite() {
        return f64::NAN;
    }
    x.powf(y)
}
