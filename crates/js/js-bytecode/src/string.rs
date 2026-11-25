//! The engine-wide string type.
//!
//! ECMAScript strings are sequences of UTF-16 code units and may contain
//! lone surrogates ([§6.1.4](https://tc39.es/ecma262/#sec-ecmascript-language-types-string-type)).
//! [`JsStr`] is an immutable, reference-counted UTF-16 string. Strings
//! cannot form reference cycles, so they live outside the traced heap.
//!
//! # Representation
//!
//! A `JsStr` is one pointer (so an engine `Value` stays two words) to a
//! shared header holding the length and either
//!
//! * the code units inline, for strings of up to [`INLINE_LEN`] units (one
//!   allocation);
//! * a separate buffer of code units (*flat*); or
//! * for long concatenations, the two halves (*rope*). [`JsStr::concat`]
//!   builds ropes in O(1) — and merges short appends into leaves of up to
//!   `MAX_LEAF_LEN` units — so loops that append to a string are linear
//!   instead of quadratic. The first call to [`JsStr::units`] flattens a
//!   rope once (iteratively, so deep ropes cannot overflow the native
//!   stack) and caches the result.
//!
//! Strings of one code unit below 256 are shared.

use std::cell::{OnceCell, RefCell};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Strings up to this many code units are stored in their header.
pub const INLINE_LEN: usize = 20;

/// Concatenations shorter than this are copied instead of building a rope.
const MIN_ROPE_LEN: usize = 64;

/// Rope leaves grow by merging short appends up to this length.
const MAX_LEAF_LEN: usize = 256;

enum Data {
    Inline([u16; INLINE_LEN]),
    Heap {
        flat: OnceCell<Box<[u16]>>,
        /// The halves of an unflattened rope (dropped once flattened).
        rope: RefCell<Option<(JsStr, JsStr)>>,
    },
}

struct Inner {
    len: usize,
    data: Data,
}

impl Inner {
    /// The halves, if this is an unflattened rope.
    fn take_halves(&mut self) -> Option<(JsStr, JsStr)> {
        match &mut self.data {
            Data::Heap { rope, .. } => rope.get_mut().take(),
            Data::Inline(_) => None,
        }
    }

    fn is_rope(&self) -> bool {
        match &self.data {
            Data::Heap { flat, .. } => flat.get().is_none(),
            Data::Inline(_) => false,
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Unlink rope children iteratively: a long chain of appends would
        // otherwise recurse once per level. Children that are shared or
        // not ropes are dropped directly (no recursion), so the common case
        // allocates nothing.
        let Some((a, b)) = self.take_halves() else {
            return;
        };
        let mut stack: Vec<JsStr> = Vec::new();
        for s in [a, b] {
            if Rc::strong_count(&s.0) == 1 && s.0.is_rope() {
                stack.push(s);
            }
        }
        while let Some(s) = stack.pop() {
            if let Ok(mut inner) = Rc::try_unwrap(s.0)
                && let Some((a, b)) = inner.take_halves()
            {
                for s in [a, b] {
                    if Rc::strong_count(&s.0) == 1 && s.0.is_rope() {
                        stack.push(s);
                    }
                }
            }
        }
    }
}

/// An immutable ECMAScript string value.
#[derive(Clone)]
pub struct JsStr(Rc<Inner>);

thread_local! {
    static EMPTY: JsStr = JsStr::new_units(&[]);
    static SMALL: Vec<JsStr> = (0..256u16).map(|u| JsStr::new_units(&[u])).collect();
}

impl JsStr {
    fn new_units(units: &[u16]) -> JsStr {
        if units.len() <= INLINE_LEN {
            let mut a = [0u16; INLINE_LEN];
            a[..units.len()].copy_from_slice(units);
            return JsStr(Rc::new(Inner {
                len: units.len(),
                data: Data::Inline(a),
            }));
        }
        JsStr::heap(units.into())
    }

    fn heap(units: Box<[u16]>) -> JsStr {
        if units.len() <= INLINE_LEN {
            return JsStr::new_units(&units);
        }
        let len = units.len();
        let flat = OnceCell::new();
        let _ = flat.set(units);
        JsStr(Rc::new(Inner {
            len,
            data: Data::Heap {
                flat,
                rope: RefCell::new(None),
            },
        }))
    }

    /// An identity of the shared string (equal for clones), for memory
    /// reports that count each string once.
    pub fn identity(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    /// Approximate bytes of this string's own allocations: its header and,
    /// if flat, its code units (an unflattened rope's halves are strings
    /// of their own).
    pub fn heap_bytes(&self) -> usize {
        let header = std::mem::size_of::<Inner>() + 16;
        match &self.0.data {
            Data::Inline(_) => header,
            Data::Heap { flat, .. } => header + flat.get().map_or(0, |f| f.len() * 2),
        }
    }

    /// The empty string.
    pub fn empty() -> JsStr {
        EMPTY.with(Clone::clone)
    }

    /// The one-unit string `u` (shared for `u < 256`).
    pub fn from_unit(u: u16) -> JsStr {
        if u < 256 {
            return SMALL.with(|s| s[u as usize].clone());
        }
        JsStr::new_units(&[u])
    }

    /// Creates a string from UTF-16 code units.
    pub fn from_units(units: &[u16]) -> JsStr {
        match units {
            [] => JsStr::empty(),
            [u] => JsStr::from_unit(*u),
            _ => JsStr::new_units(units),
        }
    }

    /// Creates a string from an owned vector of code units.
    pub fn from_vec(units: Vec<u16>) -> JsStr {
        match units.as_slice() {
            [] => JsStr::empty(),
            [u] => JsStr::from_unit(*u),
            _ => JsStr::heap(units.into_boxed_slice()),
        }
    }

    /// The code units (flattens a rope on first use).
    #[inline]
    pub fn units(&self) -> &[u16] {
        match &self.0.data {
            Data::Inline(a) => &a[..self.0.len],
            Data::Heap { flat, .. } => match flat.get() {
                Some(u) => u,
                None => self.flatten(),
            },
        }
    }

    /// The code units if the string is not an unflattened rope.
    #[inline]
    fn flat_units(&self) -> Option<&[u16]> {
        match &self.0.data {
            Data::Inline(a) => Some(&a[..self.0.len]),
            Data::Heap { flat, .. } => flat.get().map(|u| &u[..]),
        }
    }

    #[cold]
    #[inline(never)]
    fn flatten(&self) -> &[u16] {
        let Data::Heap { flat, rope } = &self.0.data else {
            return &[];
        };
        let mut out = Vec::with_capacity(self.0.len);
        let mut stack = vec![self.clone()];
        while let Some(s) = stack.pop() {
            if let Some(u) = s.flat_units() {
                out.extend_from_slice(u);
                continue;
            }
            if let Data::Heap { rope, .. } = &s.0.data
                && let Some((a, b)) = &*rope.borrow()
            {
                stack.push(b.clone());
                stack.push(a.clone());
            }
        }
        let _ = flat.set(out.into_boxed_slice());
        let halves = rope.borrow_mut().take();
        drop(halves);
        flat.get().map_or(&[], |u| u)
    }

    /// Number of code units (the `length` property).
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len
    }

    /// Whether the string is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.len == 0
    }

    /// Converts to a Rust string, replacing lone surrogates with U+FFFD.
    pub fn to_rust_string(&self) -> String {
        String::from_utf16_lossy(self.units())
    }

    /// Concatenates two strings (in O(1) for long results: see the module
    /// docs).
    pub fn concat(&self, other: &JsStr) -> JsStr {
        if other.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let len = self.len() + other.len();
        if len < MIN_ROPE_LEN {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(self.units());
            v.extend_from_slice(other.units());
            return JsStr::heap(v.into_boxed_slice());
        }
        // Appending a short piece to a rope whose right half is a short flat
        // string: merge the two pieces into one leaf, so a loop of small
        // appends builds leaves of up to `MAX_LEAF_LEN` units instead of one
        // rope node per append.
        if other.len() < MAX_LEAF_LEN
            && let Data::Heap { flat, rope } = &self.0.data
            && flat.get().is_none()
        {
            // Flatten `other` before borrowing `self`'s halves: `other` may
            // be `self` (`s + s`) or share its rope nodes, and flattening
            // takes the rope cell mutably.
            let ou = other.units();
            let halves = rope.borrow();
            if let Some((a, b)) = &*halves
                && let Some(bu) = b.flat_units()
                && bu.len() + ou.len() <= MAX_LEAF_LEN
            {
                let mut v = Vec::with_capacity(bu.len() + ou.len());
                v.extend_from_slice(bu);
                v.extend_from_slice(ou);
                return JsStr::rope(len, a.clone(), JsStr::heap(v.into_boxed_slice()));
            }
        }
        JsStr::rope(len, self.clone(), other.clone())
    }

    fn rope(len: usize, a: JsStr, b: JsStr) -> JsStr {
        JsStr(Rc::new(Inner {
            len,
            data: Data::Heap {
                flat: OnceCell::new(),
                rope: RefCell::new(Some((a, b))),
            },
        }))
    }

    /// An address identifying this string's buffer while it is alive
    /// (for identity-keyed caches that keep the string alive).
    #[inline]
    pub fn addr(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    /// Whether both handles share the same buffer.
    pub fn ptr_eq(&self, other: &JsStr) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Whether the string equals the ASCII/Unicode text `s`.
    pub fn eq_str(&self, s: &str) -> bool {
        if s.len() < self.len() {
            // Each code unit takes at least one UTF-8 byte.
            return false;
        }
        let mut it = self.units().iter();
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
        if self.is_empty() || self.len() > 10 {
            return None;
        }
        let u = self.units();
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
        JsStr::from_units(&self.units()[start..end])
    }
}

impl From<&str> for JsStr {
    fn from(s: &str) -> JsStr {
        if s.len() == 1 {
            return JsStr::from_unit(u16::from(s.as_bytes()[0]));
        }
        if s.len() <= INLINE_LEN && s.is_ascii() {
            let mut a = [0u16; INLINE_LEN];
            for (d, b) in a.iter_mut().zip(s.bytes()) {
                *d = u16::from(b);
            }
            return JsStr::from_units(&a[..s.len()]);
        }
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
        Rc::ptr_eq(&self.0, &other.0)
            || (self.len() == other.len() && self.units() == other.units())
    }
}

impl Eq for JsStr {}

impl Hash for JsStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.units().hash(state);
    }
}

impl PartialOrd for JsStr {
    fn partial_cmp(&self, other: &JsStr) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsStr {
    fn cmp(&self, other: &JsStr) -> std::cmp::Ordering {
        self.units().cmp(other.units())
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
        assert!(JsStr::from("x").ptr_eq(&JsStr::from_unit(u16::from(b'x'))));
        let long = "a long string that does not fit inline: é";
        assert_eq!(JsStr::from(long).to_rust_string(), long);
        assert_eq!(JsStr::from("é"), JsStr::from_units(&[0xe9]));
    }

    #[test]
    fn concat_rope_with_itself() {
        // A short rope (64..256 units, unflattened) appended to itself used
        // to flatten it while its halves were borrowed: "already borrowed".
        let half = JsStr::from("x".repeat(40).as_str());
        let rope = half.concat(&half);
        assert!(rope.flat_units().is_none());
        let twice = rope.concat(&rope);
        assert_eq!(twice.to_rust_string(), "x".repeat(160));
        // Its right half is a piece of `other`.
        let r2 = half.concat(&JsStr::from("y".repeat(30).as_str()));
        let piece = r2.concat(&r2);
        assert_eq!(piece.len(), 140);
        assert_eq!(
            piece.to_rust_string(),
            format!("{0}{1}{0}{1}", "x".repeat(40), "y".repeat(30))
        );
    }

    #[test]
    fn ropes() {
        let mut s = JsStr::empty();
        let mut expect = String::new();
        for i in 0..2000 {
            let piece = format!("<{i}>");
            s = s.concat(&JsStr::from(piece.as_str()));
            expect.push_str(&piece);
        }
        assert_eq!(s.len(), expect.encode_utf16().count());
        assert_eq!(s.to_rust_string(), expect);
        // Right-leaning and shared sub-ropes.
        let long = JsStr::from("x".repeat(300).as_str());
        let r = long.concat(&long.concat(&long));
        let shared = r.concat(&r);
        assert_eq!(shared.len(), 1800);
        assert_eq!(shared.units().len(), 1800);
        assert_eq!(r.units().len(), 900);
        assert_eq!(r, JsStr::from("x".repeat(900).as_str()));
    }

    #[test]
    fn deep_rope_drop_does_not_overflow() {
        let piece = JsStr::from("y".repeat(MAX_LEAF_LEN).as_str());
        let mut s = piece.clone();
        for _ in 0..200_000 {
            s = s.concat(&piece);
        }
        assert_eq!(s.len(), MAX_LEAF_LEN * 200_001);
        drop(s);
        let mut t = piece.clone();
        for _ in 0..20_000 {
            t = piece.concat(&t);
        }
        assert_eq!(t.units().len(), MAX_LEAF_LEN * 20_001);
    }
}
