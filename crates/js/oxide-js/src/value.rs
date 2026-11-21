//! [`Value`] and the primitive wrappers, plus Rust ↔ JavaScript conversions
//! ([`FromJs`], [`IntoJs`], `From` / `TryFrom`).

use std::fmt;
use std::rc::Rc;

use oxide_js_vm::JsStr;

use crate::context::{Context, enter, to_raw};
use crate::error::JsError;
use crate::{Array, Function, Object, Promise};

/// A JavaScript value.
///
/// Primitives are plain data; [`Value::Object`] holds a rooted [`Object`]
/// handle (the object stays alive while the handle exists). Values are tied
/// to the [`Runtime`](crate::Runtime) that created them and are `!Send`.
///
/// Conversions: `Value::from(x)` / `x.into()` for Rust primitives, strings,
/// handles and `Option`; `T::try_from(value)` for strict (non-coercing)
/// extraction; [`FromJs`] / [`IntoJs`] for conversions that need the engine
/// (e.g. `Vec<T>` ↔ arrays).
///
/// ```
/// use oxide_js::{Runtime, Value};
///
/// let mut rt = Runtime::new();
/// let v = rt.eval("'abc'.toUpperCase()").unwrap();
/// assert_eq!(String::try_from(v).unwrap(), "ABC");
/// assert!(matches!(Value::from(1.5), Value::Number(n) if n == 1.5));
/// assert!(Value::from(None::<i32>).is_undefined());
/// ```
#[derive(Clone, Debug, Default)]
pub enum Value {
    /// `undefined`.
    #[default]
    Undefined,
    /// `null`.
    Null,
    /// A Boolean.
    Bool(bool),
    /// A Number (IEEE 754 double).
    Number(f64),
    /// A String.
    String(JsString),
    /// A BigInt.
    BigInt(BigInt),
    /// A Symbol.
    Symbol(Symbol),
    /// An object (including functions, arrays and promises).
    Object(Object),
}

impl Value {
    /// Whether this is `undefined`.
    pub fn is_undefined(&self) -> bool {
        matches!(self, Value::Undefined)
    }

    /// Whether this is `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Whether this is `null` or `undefined`.
    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Undefined | Value::Null)
    }

    /// The Boolean, if this is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The Number, if this is one.
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// The String, if this is one.
    pub fn as_string(&self) -> Option<&JsString> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// The object handle, if this is an object.
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    /// ToBoolean (truthiness).
    pub fn to_boolean(&self) -> bool {
        match self {
            Value::Undefined | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => !(*n == 0.0 || n.is_nan()),
            Value::String(s) => !s.0.is_empty(),
            Value::BigInt(b) => !b.0.is_zero(),
            Value::Symbol(_) | Value::Object(_) => true,
        }
    }

    /// The `typeof` result (`"undefined"`, `"object"`, `"function"`, …).
    pub fn type_of(&self, cx: &mut impl Context) -> &'static str {
        let (vm, reg) = cx.parts();
        let raw = to_raw(reg, self);
        vm.type_of(&raw)
    }

    /// ToString: converts any value to a string as JavaScript's `String(v)`
    /// does (may run `toString` methods; fails for Symbols).
    pub fn to_js_string(&self, cx: &mut impl Context) -> Result<String, JsError> {
        enter(cx, |vm, reg| {
            let raw = to_raw(reg, self);
            Ok(vm.to_string(&raw)?.to_rust_string())
        })
    }

    /// ToNumber: converts any value to a number as `Number(v)` does.
    pub fn to_number(&self, cx: &mut impl Context) -> Result<f64, JsError> {
        enter(cx, |vm, reg| {
            let raw = to_raw(reg, self);
            Ok(vm.to_number(&raw)?)
        })
    }

    /// `===` (IsStrictlyEqual).
    pub fn strict_equals(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::BigInt(a), Value::BigInt(b)) => a == b,
            (Value::Symbol(a), Value::Symbol(b)) => a == b,
            (Value::Object(a), Value::Object(b)) => a == b,
            _ => false,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Value::Undefined => "undefined",
            Value::Null => "null",
            Value::Bool(_) => "a boolean",
            Value::Number(_) => "a number",
            Value::String(_) => "a string",
            Value::BigInt(_) => "a bigint",
            Value::Symbol(_) => "a symbol",
            Value::Object(_) => "an object",
        }
    }

    pub(crate) fn expected(&self, what: &str) -> JsError {
        JsError::type_error(format!("expected {what}, got {}", self.kind()))
    }
}

/// A JavaScript string (UTF-16; may contain unpaired surrogates).
///
/// Converts from `&str` / `String`; [`fmt::Display`] and
/// [`JsString::to_string_lossy`] give Rust text (unpaired surrogates become
/// U+FFFD).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JsString(pub(crate) JsStr);

impl JsString {
    /// A string from UTF-16 code units.
    pub fn from_utf16(units: &[u16]) -> JsString {
        JsString(JsStr::from_units(units))
    }

    /// The UTF-16 code units.
    pub fn as_utf16(&self) -> &[u16] {
        self.0.units()
    }

    /// Length in UTF-16 code units (JavaScript's `length`).
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the string is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Rust text (unpaired surrogates become U+FFFD).
    pub fn to_string_lossy(&self) -> String {
        self.0.to_rust_string()
    }
}

impl fmt::Debug for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl From<&str> for JsString {
    fn from(s: &str) -> JsString {
        JsString(JsStr::from(s))
    }
}

impl From<String> for JsString {
    fn from(s: String) -> JsString {
        JsString(JsStr::from(s))
    }
}

impl PartialEq<str> for JsString {
    fn eq(&self, other: &str) -> bool {
        self.0.eq_str(other)
    }
}

impl PartialEq<&str> for JsString {
    fn eq(&self, other: &&str) -> bool {
        self.0.eq_str(other)
    }
}

/// A JavaScript BigInt (arbitrary precision integer).
#[derive(Clone)]
pub struct BigInt(pub(crate) Rc<oxide_js_vm::bigint::BigInt>);

impl BigInt {
    /// Parses a decimal (or `radix`) integer, e.g. `"-123"`.
    pub fn parse(digits: &str, radix: u32) -> Option<BigInt> {
        let (neg, d) = match digits.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, digits),
        };
        let b = oxide_js_vm::bigint::BigInt::parse_digits(d, radix)?;
        Some(BigInt(Rc::new(if neg { b.neg() } else { b })))
    }

    /// The digits in `radix` (2–36), with a leading `-` when negative.
    pub fn to_string_radix(&self, radix: u32) -> String {
        self.0.to_string_radix(radix)
    }

    /// The value as an `i64`, if it fits.
    pub fn to_i64(&self) -> Option<i64> {
        self.to_string_radix(10).parse().ok()
    }

    /// The value as an `i128`, if it fits.
    pub fn to_i128(&self) -> Option<i128> {
        self.to_string_radix(10).parse().ok()
    }

    /// The nearest Number.
    pub fn to_f64(&self) -> f64 {
        self.0.to_f64()
    }
}

impl From<i64> for BigInt {
    fn from(v: i64) -> BigInt {
        BigInt(Rc::new(oxide_js_vm::bigint::BigInt::from_i64(v)))
    }
}

impl From<u64> for BigInt {
    fn from(v: u64) -> BigInt {
        BigInt(Rc::new(oxide_js_vm::bigint::BigInt::from_u64(v)))
    }
}

impl From<i128> for BigInt {
    fn from(v: i128) -> BigInt {
        BigInt::parse(&v.to_string(), 10).unwrap_or_else(|| BigInt::from(0i64))
    }
}

impl PartialEq for BigInt {
    fn eq(&self, other: &BigInt) -> bool {
        self.0.cmp(&other.0) == std::cmp::Ordering::Equal
    }
}

impl Eq for BigInt {}

impl fmt::Debug for BigInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}n", self.to_string_radix(10))
    }
}

impl fmt::Display for BigInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_radix(10))
    }
}

/// A JavaScript Symbol (compared by identity).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Symbol(pub(crate) oxide_js_vm::Symbol);

impl Symbol {
    /// A new unique symbol (`Symbol(description)`).
    pub fn new(description: Option<&str>) -> Symbol {
        Symbol(oxide_js_vm::Symbol::new(description.map(JsStr::from)))
    }

    /// The description.
    pub fn description(&self) -> Option<String> {
        self.0.description().map(JsStr::to_rust_string)
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

// ------------------------------------------------------------------ From

impl From<()> for Value {
    /// `undefined`.
    fn from((): ()) -> Value {
        Value::Undefined
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

macro_rules! from_number {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(n: $t) -> Value {
                Value::Number(f64::from(n))
            }
        }
    )*};
}
from_number!(f64, f32, i8, i16, i32, u8, u16, u32);

macro_rules! from_wide_number {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            /// A Number (rounded to the nearest double beyond ±2^53).
            fn from(n: $t) -> Value {
                Value::Number(n as f64)
            }
        }
    )*};
}
from_wide_number!(i64, u64, isize, usize);

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::String(JsString::from(s))
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::String(JsString::from(s))
    }
}

impl From<&String> for Value {
    fn from(s: &String) -> Value {
        Value::String(JsString::from(s.as_str()))
    }
}

impl From<JsString> for Value {
    fn from(s: JsString) -> Value {
        Value::String(s)
    }
}

impl From<BigInt> for Value {
    fn from(b: BigInt) -> Value {
        Value::BigInt(b)
    }
}

impl From<Symbol> for Value {
    fn from(s: Symbol) -> Value {
        Value::Symbol(s)
    }
}

impl From<Object> for Value {
    fn from(o: Object) -> Value {
        Value::Object(o)
    }
}

impl From<&Object> for Value {
    fn from(o: &Object) -> Value {
        Value::Object(o.clone())
    }
}

macro_rules! from_wrapper {
    ($($t:ident),*) => {$(
        impl From<$t> for Value {
            fn from(o: $t) -> Value {
                Value::Object(o.0)
            }
        }
        impl From<&$t> for Value {
            fn from(o: &$t) -> Value {
                Value::Object(o.0.clone())
            }
        }
    )*};
}
from_wrapper!(Array, Function, Promise);

impl<T: Into<Value>> From<Option<T>> for Value {
    /// `None` becomes `undefined`.
    fn from(v: Option<T>) -> Value {
        v.map_or(Value::Undefined, Into::into)
    }
}

// --------------------------------------------------------------- TryFrom

impl TryFrom<Value> for bool {
    type Error = JsError;
    fn try_from(v: Value) -> Result<bool, JsError> {
        v.as_bool().ok_or_else(|| v.expected("a boolean"))
    }
}

impl TryFrom<Value> for f64 {
    type Error = JsError;
    fn try_from(v: Value) -> Result<f64, JsError> {
        v.as_number().ok_or_else(|| v.expected("a number"))
    }
}

impl TryFrom<Value> for f32 {
    type Error = JsError;
    fn try_from(v: Value) -> Result<f32, JsError> {
        f64::try_from(v).map(|n| n as f32)
    }
}

macro_rules! try_from_int {
    ($($t:ty),*) => {$(
        impl TryFrom<Value> for $t {
            type Error = JsError;
            /// Accepts Numbers that are integers within the type's range.
            fn try_from(v: Value) -> Result<$t, JsError> {
                let n = v.as_number().ok_or_else(|| v.expected("an integer"))?;
                if n.fract() == 0.0 && n >= <$t>::MIN as f64 && n <= <$t>::MAX as f64 {
                    Ok(n as $t)
                } else {
                    Err(JsError::range_error(format!(
                        "{n} is not an integer in the range of {}",
                        stringify!($t)
                    )))
                }
            }
        }
    )*};
}
try_from_int!(i8, i16, i32, i64, u8, u16, u32, u64, isize, usize);

impl TryFrom<Value> for String {
    type Error = JsError;
    fn try_from(v: Value) -> Result<String, JsError> {
        match v {
            Value::String(s) => Ok(s.to_string_lossy()),
            v => Err(v.expected("a string")),
        }
    }
}

impl TryFrom<Value> for JsString {
    type Error = JsError;
    fn try_from(v: Value) -> Result<JsString, JsError> {
        match v {
            Value::String(s) => Ok(s),
            v => Err(v.expected("a string")),
        }
    }
}

impl TryFrom<Value> for BigInt {
    type Error = JsError;
    fn try_from(v: Value) -> Result<BigInt, JsError> {
        match v {
            Value::BigInt(b) => Ok(b),
            v => Err(v.expected("a bigint")),
        }
    }
}

impl TryFrom<Value> for Symbol {
    type Error = JsError;
    fn try_from(v: Value) -> Result<Symbol, JsError> {
        match v {
            Value::Symbol(s) => Ok(s),
            v => Err(v.expected("a symbol")),
        }
    }
}

impl TryFrom<Value> for Object {
    type Error = JsError;
    fn try_from(v: Value) -> Result<Object, JsError> {
        match v {
            Value::Object(o) => Ok(o),
            v => Err(v.expected("an object")),
        }
    }
}

// ----------------------------------------------------------- FromJs/IntoJs

/// Conversion from a JavaScript value that may need the engine (e.g. to read
/// array elements). Used by [`CallContext::arg`](crate::CallContext::arg).
///
/// Conversions are strict (no implicit coercion): a `String` parameter
/// rejects numbers. Coerce explicitly with [`Value::to_js_string`] /
/// [`Value::to_number`], or take a [`Value`].
pub trait FromJs: Sized {
    /// Converts `value`.
    fn from_js<C: Context>(cx: &mut C, value: Value) -> Result<Self, JsError>;
}

impl FromJs for Value {
    fn from_js<C: Context>(_cx: &mut C, value: Value) -> Result<Value, JsError> {
        Ok(value)
    }
}

impl FromJs for () {
    /// Accepts anything.
    fn from_js<C: Context>(_cx: &mut C, _value: Value) -> Result<(), JsError> {
        Ok(())
    }
}

macro_rules! from_js_via_try_from {
    ($($t:ty),*) => {$(
        impl FromJs for $t {
            fn from_js<C: Context>(_cx: &mut C, value: Value) -> Result<$t, JsError> {
                <$t>::try_from(value)
            }
        }
    )*};
}
from_js_via_try_from!(
    bool, f64, f32, i8, i16, i32, i64, u8, u16, u32, u64, isize, usize, String, JsString, BigInt,
    Symbol, Object, Array, Function, Promise
);

impl<T: FromJs> FromJs for Option<T> {
    /// `undefined` and `null` become `None`.
    fn from_js<C: Context>(cx: &mut C, value: Value) -> Result<Option<T>, JsError> {
        if value.is_nullish() {
            Ok(None)
        } else {
            T::from_js(cx, value).map(Some)
        }
    }
}

impl<T: FromJs> FromJs for Vec<T> {
    /// Accepts arrays (and other array-likes): reads `length` and each
    /// element.
    fn from_js<C: Context>(cx: &mut C, value: Value) -> Result<Vec<T>, JsError> {
        let obj = Object::try_from(value).map_err(|_| JsError::type_error("expected an array"))?;
        let len = obj.get(cx, "length")?.to_number(cx)?;
        let len = if len.is_finite() && len > 0.0 {
            len as u32
        } else {
            0
        };
        let mut out = Vec::with_capacity(len.min(1 << 16) as usize);
        for i in 0..len {
            let v = obj.get(cx, i)?;
            out.push(T::from_js(cx, v)?);
        }
        Ok(out)
    }
}

/// Conversion of a Rust value into a JavaScript value that may need the
/// engine (e.g. to allocate an array). Implemented for everything that is
/// `Into<Value>` and for `Vec<T>` / slices; used for native function return
/// values.
pub trait IntoJs {
    /// Converts `self`.
    fn into_js<C: Context>(self, cx: &mut C) -> Result<Value, JsError>;
}

impl<T: Into<Value>> IntoJs for T {
    fn into_js<C: Context>(self, _cx: &mut C) -> Result<Value, JsError> {
        Ok(self.into())
    }
}

impl<T: IntoJs> IntoJs for Vec<T> {
    /// A new array.
    fn into_js<C: Context>(self, cx: &mut C) -> Result<Value, JsError> {
        let mut items = Vec::with_capacity(self.len());
        for v in self {
            items.push(v.into_js(cx)?);
        }
        Ok(Array::from_values(cx, items).into())
    }
}

impl<T: IntoJs + Clone> IntoJs for &[T] {
    /// A new array.
    fn into_js<C: Context>(self, cx: &mut C) -> Result<Value, JsError> {
        self.to_vec().into_js(cx)
    }
}
