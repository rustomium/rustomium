//! The engine-wide string type.
//!
//! ECMAScript strings are sequences of UTF-16 code units and may contain
//! lone surrogates ([§6.1.4](https://tc39.es/ecma262/#sec-ecmascript-language-types-string-type)).
//! [`JsStr`] is an immutable, reference-counted UTF-16 buffer. Strings cannot
//! form reference cycles, so they live outside the traced heap.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// An immutable ECMAScript string value.
#[derive(Clone)]
pub struct JsStr(Rc<[u16]>);

impl JsStr {
    /// The empty string.
    pub fn empty() -> JsStr {
        thread_local! {
            static EMPTY: JsStr = JsStr(Rc::from(&[][..]));
        }
        EMPTY.with(Clone::clone)
    }

    /// Creates a string from UTF-16 code units.
    pub fn from_units(units: &[u16]) -> JsStr {
        JsStr(Rc::from(units))
    }

    /// Creates a string from an owned vector of code units.
    pub fn from_vec(units: Vec<u16>) -> JsStr {
        JsStr(Rc::from(units))
    }

    /// The code units.
    pub fn units(&self) -> &[u16] {
        &self.0
    }

    /// Number of code units (the `length` property).
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the string is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Converts to a Rust string, replacing lone surrogates with U+FFFD.
    pub fn to_rust_string(&self) -> String {
        String::from_utf16_lossy(&self.0)
    }

    /// Concatenates two strings.
    pub fn concat(&self, other: &JsStr) -> JsStr {
        if other.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let mut v = Vec::with_capacity(self.len() + other.len());
        v.extend_from_slice(&self.0);
        v.extend_from_slice(&other.0);
        JsStr::from_vec(v)
    }

    /// Whether both handles share the same buffer.
    pub fn ptr_eq(&self, other: &JsStr) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Whether the string equals the ASCII/Unicode text `s`.
    pub fn eq_str(&self, s: &str) -> bool {
        let mut it = self.0.iter();
        for u in s.encode_utf16() {
            if it.next() != Some(&u) {
                return false;
            }
        }
        it.next().is_none()
    }

    /// Parses the string as a canonical array index
    /// ([§6.1.7](https://tc39.es/ecma262/#array-index)): `"0"`..`"4294967294"`
    /// without leading zeros.
    pub fn as_array_index(&self) -> Option<u32> {
        let u = &self.0;
        if u.is_empty() || u.len() > 10 {
            return None;
        }
        if u[0] == u16::from(b'0') {
            return (u.len() == 1).then_some(0);
        }
        let mut n: u64 = 0;
        for &c in u.iter() {
            if !(u16::from(b'0')..=u16::from(b'9')).contains(&c) {
                return None;
            }
            n = n * 10 + u64::from(c - u16::from(b'0'));
        }
        (n < u64::from(u32::MAX)).then_some(n as u32)
    }

    /// A substring by code unit range (clamped).
    pub fn slice(&self, start: usize, end: usize) -> JsStr {
        let end = end.min(self.len());
        let start = start.min(end);
        if start == 0 && end == self.len() {
            return self.clone();
        }
        JsStr::from_units(&self.0[start..end])
    }
}

impl From<&str> for JsStr {
    fn from(s: &str) -> JsStr {
        JsStr::from_vec(s.encode_utf16().collect())
    }
}

impl From<String> for JsStr {
    fn from(s: String) -> JsStr {
        JsStr::from(s.as_str())
    }
}

impl PartialEq for JsStr {
    fn eq(&self, other: &JsStr) -> bool {
        Rc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Eq for JsStr {}

impl Hash for JsStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialOrd for JsStr {
    fn partial_cmp(&self, other: &JsStr) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsStr {
    fn cmp(&self, other: &JsStr) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl fmt::Debug for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_rust_string())
    }
}

impl fmt::Display for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rust_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        let a = JsStr::from("ab");
        let b = JsStr::from("cd");
        assert_eq!(a.concat(&b), JsStr::from("abcd"));
        assert!(a.eq_str("ab") && !a.eq_str("abc") && !a.eq_str("a"));
        assert_eq!(JsStr::from("0").as_array_index(), Some(0));
        assert_eq!(JsStr::from("01").as_array_index(), None);
        assert_eq!(
            JsStr::from("4294967294").as_array_index(),
            Some(4_294_967_294)
        );
        assert_eq!(JsStr::from("4294967295").as_array_index(), None);
        assert_eq!(JsStr::from("abcd").slice(1, 3), JsStr::from("bc"));
        assert!(JsStr::empty().is_empty());
    }
}
