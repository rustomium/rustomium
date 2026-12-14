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
//!   builds ropes in O(1), so loops that append to a string are linear
//!   instead of quadratic. The first call to [`JsStr::units`] flattens a
//!   rope once (iteratively, so deep ropes cannot overflow the native
//!   stack) and caches the result;
//! * for short pieces appended to a long string, the string before them
//!   and a growable buffer holding them (*tail*): the next append to the
//!   newest string of a buffer pushes into the buffer and allocates only
//!   the new string's header, until the buffer holds `MAX_TAIL_LEN`
//!   units. Strings made from one buffer share it; each sees its own
//!   prefix of it, which later appends never change.
//!
//! * a *slice* of another string: the parent (a flat heap string) and an
//!   offset. [`JsStr::slice`] makes one for results longer than
//!   [`INLINE_LEN`] units that are at least a quarter of the parent
//!   ([`MAX_SLICE_RETAIN`]), so `s = s.slice(n)` loops (tokenizers) are
//!   linear while a short piece never keeps a much larger buffer alive.
//!   The slice's units are read from the parent's buffer in place; slices
//!   of slices point at the root buffer. Smaller results are copied;
//! * text produced on first use (*lazy*, see [`JsStr::lazy`]), used for
//!   error stack traces: the length is not known until then either.
//!
//! Strings of one code unit below 256 are shared.

use std::cell::{Cell, OnceCell, RefCell};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Strings up to this many code units are stored in their header.
pub const INLINE_LEN: usize = 20;

/// Concatenations shorter than this are copied instead of building a rope.
const MIN_ROPE_LEN: usize = 64;

/// Pieces shorter than this appended to a rope go into a tail buffer.
const MAX_LEAF_LEN: usize = 256;

/// Tail buffers grow up to this many units.
const MAX_TAIL_LEN: usize = 1024;

/// The buffer of a tail string's last pieces (see the module docs). Only
/// the newest string made from it may push to it; units below a string's
/// own end never change.
type TailBuf = RefCell<Vec<u16>>;

/// A slice shares its parent's buffer only if the parent is at most this
/// many times longer (otherwise the units are copied).
pub const MAX_SLICE_RETAIN: usize = 4;

/// `Inner::len` of a lazy string whose text was not produced yet.
const LAZY_LEN: u32 = u32::MAX;

/// A length as stored in a string header (strings are far shorter than
/// 4G code units: the VM's limit is 2^30).
#[inline]
fn len32(n: usize) -> u32 {
    assert!(n < LAZY_LEN as usize, "string too long");
    n as u32
}

/// The producer of a lazy string's text (see [`JsStr::lazy`]).
pub trait LazyText {
    /// The code units of the string. Called at most once.
    fn produce(&self) -> Vec<u16>;
}

enum Data {
    Inline([u16; INLINE_LEN]),
    Heap {
        flat: OnceCell<Box<[u16]>>,
        /// The halves of an unflattened rope (dropped once flattened).
        rope: RefCell<Option<(JsStr, JsStr)>>,
    },
    /// `Inner::len` units of `parent`, which is a flat `Heap` string,
    /// from `start`.
    Slice {
        parent: JsStr,
        start: usize,
    },
    /// Text produced on first use.
    Lazy {
        flat: OnceCell<Box<[u16]>>,
        thunk: RefCell<Option<Box<dyn LazyText>>>,
    },
    /// A tail string (see the module docs): the units of the first string
    /// followed by the first `Inner::len - first.len()` units of the
    /// buffer (both dropped once flattened).
    Tail {
        flat: OnceCell<Box<[u16]>>,
        rest: RefCell<Option<(JsStr, Rc<TailBuf>)>>,
    },
}

struct Inner {
    /// Code units; `LAZY_LEN` for a lazy string not produced yet.
    len: Cell<u32>,
    /// See [`JsStr::gc_index`].
    gc: Cell<u32>,
    data: Data,
}

impl Inner {
    /// The strings this unflattened rope or tail string holds.
    fn take_halves(&mut self) -> Option<(JsStr, Option<JsStr>)> {
        match &mut self.data {
            Data::Heap { rope, .. } => rope.get_mut().take().map(|(a, b)| (a, Some(b))),
            Data::Tail { rest, .. } => rest.get_mut().take().map(|(a, _)| (a, None)),
            _ => None,
        }
    }

    fn is_rope(&self) -> bool {
        match &self.data {
            Data::Heap { flat, .. } | Data::Tail { flat, .. } => flat.get().is_none(),
            _ => false,
        }
    }
}

// A string header stays at 56 bytes (72 with the reference counts).
const _: () = assert!(std::mem::size_of::<Inner>() == 56);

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
        for s in [Some(a), b].into_iter().flatten() {
            if Rc::strong_count(&s.0) == 1 && s.0.is_rope() {
                stack.push(s);
            }
        }
        while let Some(s) = stack.pop() {
            if let Ok(mut inner) = Rc::try_unwrap(s.0)
                && let Some((a, b)) = inner.take_halves()
            {
                for s in [Some(a), b].into_iter().flatten() {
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
            return JsStr::inline(&a, units.len());
        }
        JsStr::heap(units.into())
    }

    /// A string of the first `len` (at most [`INLINE_LEN`]) units of `a`,
    /// stored in its header.
    #[inline]
    fn inline(a: &[u16; INLINE_LEN], len: usize) -> JsStr {
        JsStr(Rc::new(Inner {
            len: Cell::new(len32(len)),
            gc: Cell::new(0),
            data: Data::Inline(*a),
        }))
    }

    fn heap(units: Box<[u16]>) -> JsStr {
        if units.len() <= INLINE_LEN {
            return JsStr::new_units(&units);
        }
        let len = units.len();
        let flat = OnceCell::new();
        let _ = flat.set(units);
        JsStr(Rc::new(Inner {
            len: Cell::new(len32(len)),
            gc: Cell::new(0),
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
    /// of their own). An unflattened tail string counts its share of the
    /// tail buffer: the buffer's size divided among the strings holding
    /// it, so that the strings of one buffer add up to it once. (Each of
    /// them counting the whole buffer made every short append look like
    /// 2–4 KB of new string data to the VM's primitive table, which then
    /// swept itself every hundred or so appends.)
    pub fn heap_bytes(&self) -> usize {
        let header = std::mem::size_of::<Inner>() + 16;
        match &self.0.data {
            Data::Inline(_) | Data::Slice { .. } => header,
            Data::Heap { flat, .. } | Data::Lazy { flat, .. } => {
                header + flat.get().map_or(0, |f| f.len() * 2)
            }
            Data::Tail { flat, rest } => {
                header
                    + flat.get().map_or(0, |f| f.len() * 2)
                    + rest
                        .borrow()
                        .as_ref()
                        .map_or(0, |(_, b)| b.borrow().capacity() * 2 / Rc::strong_count(b))
            }
        }
    }

    /// A string whose text `thunk` produces the first time anything needs
    /// its units or its length (error stack traces, which are rarely read).
    pub fn lazy(thunk: Box<dyn LazyText>) -> JsStr {
        JsStr(Rc::new(Inner {
            len: Cell::new(LAZY_LEN),
            gc: Cell::new(0),
            data: Data::Lazy {
                flat: OnceCell::new(),
                thunk: RefCell::new(Some(thunk)),
            },
        }))
    }

    /// Whether this is a lazy string whose text was not produced yet.
    pub fn is_pending_lazy(&self) -> bool {
        self.0.len.get() == LAZY_LEN
    }

    /// Whether this string shares the buffer of a larger string (see the
    /// module docs; diagnostics and tests).
    pub fn is_slice(&self) -> bool {
        matches!(self.0.data, Data::Slice { .. })
    }

    /// The string whose buffer a slice shares.
    pub fn slice_parent(&self) -> Option<&JsStr> {
        match &self.0.data {
            Data::Slice { parent, .. } => Some(parent),
            _ => None,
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
            Data::Inline(a) => &a[..self.0.len.get() as usize],
            Data::Heap { flat, .. } => match flat.get() {
                Some(u) => u,
                None => self.flatten(),
            },
            Data::Slice { parent, start } => {
                &parent.units()[*start..*start + self.0.len.get() as usize]
            }
            Data::Lazy { flat, .. } => match flat.get() {
                Some(u) => u,
                None => self.produce_lazy(),
            },
            Data::Tail { flat, .. } => match flat.get() {
                Some(u) => u,
                None => self.flatten(),
            },
        }
    }

    /// The code units if the string is not an unflattened rope.
    #[inline]
    fn flat_units(&self) -> Option<&[u16]> {
        match &self.0.data {
            Data::Inline(a) => Some(&a[..self.0.len.get() as usize]),
            Data::Heap { flat, .. } | Data::Tail { flat, .. } => flat.get().map(|u| &u[..]),
            Data::Slice { .. } | Data::Lazy { .. } => Some(self.units()),
        }
    }

    #[cold]
    #[inline(never)]
    fn produce_lazy(&self) -> &[u16] {
        let Data::Lazy { flat, thunk } = &self.0.data else {
            return &[];
        };
        let t = thunk.borrow_mut().take();
        if let Some(t) = t {
            let units = t.produce();
            self.0.len.set(len32(units.len()));
            let _ = flat.set(units.into_boxed_slice());
        }
        flat.get().map_or(&[], |u| u)
    }

    #[cold]
    #[inline(never)]
    fn flatten(&self) -> &[u16] {
        let mut out = Vec::with_capacity(self.0.len.get() as usize);
        let flat = match &self.0.data {
            Data::Heap { flat, rope } => {
                let halves = rope.borrow_mut().take();
                if let Some((a, b)) = &halves {
                    match (a.flat_units(), b.flat_units()) {
                        // Two flat halves (the usual case): no stack.
                        (Some(x), Some(y)) => {
                            out.extend_from_slice(x);
                            out.extend_from_slice(y);
                        }
                        _ => {
                            flatten_into(&mut out, a);
                            flatten_into(&mut out, b);
                        }
                    }
                }
                flat
            }
            Data::Tail { flat, rest } => {
                let rest = rest.borrow_mut().take();
                if let Some((first, buf)) = &rest {
                    match first.flat_units() {
                        Some(x) => out.extend_from_slice(x),
                        None => flatten_into(&mut out, first),
                    }
                    let n = self.0.len.get() as usize - first.len();
                    out.extend_from_slice(&buf.borrow()[..n]);
                }
                flat
            }
            _ => return &[],
        };
        let _ = flat.set(out.into_boxed_slice());
        flat.get().map_or(&[], |u| u)
    }

    /// Number of code units (the `length` property).
    #[inline]
    pub fn len(&self) -> usize {
        let n = self.0.len.get();
        if n != LAZY_LEN {
            n as usize
        } else {
            self.produce_lazy().len()
        }
    }

    /// Whether the string is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Converts to a Rust string, replacing lone surrogates with U+FFFD.
    pub fn to_rust_string(&self) -> String {
        utf16_to_string_lossy(self.units())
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
        if len <= INLINE_LEN {
            // Short results go straight into the header: no buffer to
            // allocate and free again.
            let (a, b) = (self.units(), other.units());
            let mut u = [0u16; INLINE_LEN];
            u[..a.len()].copy_from_slice(a);
            u[a.len()..len].copy_from_slice(b);
            return JsStr::inline(&u, len);
        }
        if len < MIN_ROPE_LEN {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(self.units());
            v.extend_from_slice(other.units());
            return JsStr::heap(v.into_boxed_slice());
        }
        // A short piece appended to a rope or tail string: into a tail
        // buffer (see the module docs), so a loop of small appends
        // allocates one header per append and a buffer per
        // `MAX_TAIL_LEN` units, not a node and a leaf each time.
        if other.len() < MAX_LEAF_LEN && self.0.is_rope() {
            // Flatten `other` before borrowing `self`'s parts: `other` may
            // be `self` (`s + s`) or share its parts, and flattening takes
            // their cells mutably. (`self` is then flat if it was `other`.)
            let ou = other.units();
            if let Some(s) = self.append_to_tail(len, ou) {
                return s;
            }
        }
        JsStr::rope(len, self.clone(), other.clone())
    }

    /// `self + ou` (of length `len`) as a tail string, if `self` is an
    /// unflattened rope or tail string.
    fn append_to_tail(&self, len: usize, ou: &[u16]) -> Option<JsStr> {
        match &self.0.data {
            Data::Heap { flat, rope } if flat.get().is_none() => {
                // A rope whose right half is short: that half and `ou`
                // start a tail buffer.
                let halves = rope.borrow();
                let (a, b) = halves.as_ref()?;
                let bu = b.flat_units()?;
                (bu.len() + ou.len() <= MAX_TAIL_LEN)
                    .then(|| JsStr::tail(len, a.clone(), JsStr::tail_buf(bu, ou)))
            }
            Data::Tail { flat, rest } if flat.get().is_none() => {
                let rest = rest.borrow();
                let (first, buf) = rest.as_ref()?;
                let n = self.0.len.get() as usize - first.len();
                if n + ou.len() > MAX_TAIL_LEN {
                    // The buffer is full: a new one after the whole string.
                    return Some(JsStr::tail(len, self.clone(), JsStr::tail_buf(&[], ou)));
                }
                if let Ok(mut b) = buf.try_borrow_mut()
                    && b.len() == n
                {
                    // The newest string of its buffer: append in place.
                    b.extend_from_slice(ou);
                    drop(b);
                    return Some(JsStr::tail(len, first.clone(), buf.clone()));
                }
                // An older string of its buffer: copy its part.
                let b = buf.try_borrow().ok()?;
                let copy = JsStr::tail_buf(&b[..n], ou);
                Some(JsStr::tail(len, first.clone(), copy))
            }
            _ => None,
        }
    }

    /// A tail string: `first` and the first `len - first.len()` units of
    /// `buf`.
    fn tail(len: usize, first: JsStr, buf: Rc<TailBuf>) -> JsStr {
        JsStr(Rc::new(Inner {
            len: Cell::new(len32(len)),
            gc: Cell::new(0),
            data: Data::Tail {
                flat: OnceCell::new(),
                rest: RefCell::new(Some((first, buf))),
            },
        }))
    }

    /// A new tail buffer holding `a` then `b`, with room for more.
    fn tail_buf(a: &[u16], b: &[u16]) -> Rc<TailBuf> {
        let n = a.len() + b.len();
        let mut v = Vec::with_capacity((2 * n).clamp(32, MAX_TAIL_LEN));
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        Rc::new(RefCell::new(v))
    }

    fn rope(len: usize, a: JsStr, b: JsStr) -> JsStr {
        JsStr(Rc::new(Inner {
            len: Cell::new(len32(len)),
            gc: Cell::new(0),
            data: Data::Heap {
                flat: OnceCell::new(),
                rope: RefCell::new(Some((a, b))),
            },
        }))
    }

    /// The number of handles to this string (reading it brings the
    /// string's header into the cache, for code about to drop many).
    #[inline]
    pub fn ref_count(&self) -> usize {
        Rc::strong_count(&self.0)
    }

    /// Where compiled code reads a string's length in place: the offset of
    /// the length (`u32`, in code units, or [`JsStr::JIT_LAZY_LEN`] for a
    /// lazy string not produced yet) from [`JsStr::addr`], and the
    /// alignment of what `addr` points to.
    pub fn jit_len_layout() -> (usize, usize) {
        (
            std::mem::offset_of!(Inner, len),
            std::mem::align_of::<Inner>(),
        )
    }

    /// The length word of a lazy string not produced yet (see
    /// [`JsStr::jit_len_layout`]).
    pub const JIT_LAZY_LEN: u32 = LAZY_LEN;

    /// An address identifying this string's buffer while it is alive
    /// (for identity-keyed caches that keep the string alive).
    #[inline]
    pub fn addr(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    /// The index cell of the string's header: a VM's primitive table
    /// keeps the string's slot there (plus one; 0: none) so that entering
    /// the same string again finds it. A VM checks that the slot holds this
    /// very string before trusting it (several VMs may share a string).
    #[inline]
    pub fn gc_index(&self) -> u32 {
        self.0.gc.get()
    }

    /// Sets [`JsStr::gc_index`].
    #[inline]
    pub fn set_gc_index(&self, i: u32) {
        self.0.gc.set(i);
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

    /// A substring by code unit range (clamped). Long results share the
    /// buffer of `self` (see the module docs).
    pub fn slice(&self, start: usize, end: usize) -> JsStr {
        let end = end.min(self.len());
        let start = start.min(end);
        if start == 0 && end == self.len() {
            return self.clone();
        }
        let n = end - start;
        if n > INLINE_LEN {
            let (root, base) = match &self.0.data {
                Data::Slice { parent, start } => (parent, *start),
                _ => (self, 0),
            };
            if matches!(root.0.data, Data::Heap { .. } | Data::Tail { .. })
                && n * MAX_SLICE_RETAIN >= root.len()
            {
                // Flatten a rope parent once; the slice reads its buffer.
                root.units();
                return JsStr(Rc::new(Inner {
                    len: Cell::new(len32(n)),
                    gc: Cell::new(0),
                    data: Data::Slice {
                        parent: root.clone(),
                        start: base + start,
                    },
                }));
            }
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

// Consistent with `Hash` and `Eq` (both are the code units'), so sets of
// strings can be searched by units.
impl std::borrow::Borrow<[u16]> for JsStr {
    fn borrow(&self) -> &[u16] {
        self.units()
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

/// Appends the units of `s` to `out`, walking ropes and tail strings
/// without flattening them (iteratively: ropes can be deep).
fn flatten_into(out: &mut Vec<u16>, s: &JsStr) {
    enum Piece {
        Str(JsStr),
        Tail(Rc<TailBuf>, usize),
    }
    let mut stack = vec![Piece::Str(s.clone())];
    while let Some(p) = stack.pop() {
        let s = match p {
            Piece::Tail(buf, n) => {
                out.extend_from_slice(&buf.borrow()[..n]);
                continue;
            }
            Piece::Str(s) => s,
        };
        if let Some(u) = s.flat_units() {
            out.extend_from_slice(u);
            continue;
        }
        match &s.0.data {
            Data::Heap { rope, .. } => {
                if let Some((a, b)) = &*rope.borrow() {
                    stack.push(Piece::Str(b.clone()));
                    stack.push(Piece::Str(a.clone()));
                }
            }
            Data::Tail { rest, .. } => {
                if let Some((first, buf)) = &*rest.borrow() {
                    let n = s.0.len.get() as usize - first.len();
                    stack.push(Piece::Tail(buf.clone(), n));
                    stack.push(Piece::Str(first.clone()));
                }
            }
            _ => {}
        }
    }
}

/// `String::from_utf16_lossy` with a fast path for runs of ASCII (most
/// source text and most strings), which are narrowed 16 units at a time
/// instead of being decoded character by character.
pub fn utf16_to_string_lossy(units: &[u16]) -> String {
    const BLOCK: usize = 16;
    let n = units.len();
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        while let Some(block) = units.get(i..i + BLOCK) {
            if block.iter().fold(0, |a, &u| a | u) >= 0x80 {
                break;
            }
            out.extend(block.iter().map(|&u| u as u8));
            i += BLOCK;
        }
        let Some(&u) = units.get(i) else { break };
        if u < 0x80 {
            out.push(u as u8);
            i += 1;
            continue;
        }
        let (c, len) = match char::decode_utf16(units[i..].iter().copied()).next() {
            Some(Ok(c)) => (c, c.len_utf16()),
            _ => (char::REPLACEMENT_CHARACTER, 1),
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        i += len;
    }
    // Only whole characters were appended, so this never fails.
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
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
    fn tails_share_a_buffer_and_keep_their_prefix() {
        let base = JsStr::from("b".repeat(70).as_str());
        let mut s = base.concat(&JsStr::from("<0>"));
        let mut expect = format!("{}<0>", "b".repeat(70));
        let mut versions = Vec::new();
        for i in 1..400 {
            let piece = JsStr::from(format!("<{i}>").as_str());
            s = s.concat(&piece);
            expect.push_str(&format!("<{i}>"));
            if i % 37 == 0 {
                versions.push((s.clone(), expect.clone()));
            }
        }
        assert!(matches!(s.0.data, Data::Tail { .. }));
        // Appending to an older version copies its part; the newer
        // strings of the buffer are unchanged.
        let (old, old_text) = versions[1].clone();
        let branch = old.concat(&JsStr::from("!branch!"));
        assert_eq!(branch.to_rust_string(), format!("{old_text}!branch!"));
        for (v, text) in &versions {
            assert_eq!(&v.to_rust_string(), text);
        }
        assert_eq!(s.len(), expect.encode_utf16().count());
        assert_eq!(s.to_rust_string(), expect);
        // Flattened strings append as ropes again.
        let t = s.concat(&JsStr::from("end"));
        assert_eq!(t.to_rust_string(), format!("{expect}end"));
    }

    #[test]
    fn tails_of_one_buffer_count_it_once() {
        let base = JsStr::from("b".repeat(100).as_str());
        let mut s = base.concat(&JsStr::from("c"));
        let mut versions = vec![s.clone()];
        for _ in 0..200 {
            s = s.concat(&JsStr::from("c"));
            versions.push(s.clone());
        }
        let Data::Tail { rest, .. } = &s.0.data else {
            panic!("a tail string");
        };
        let cap = rest
            .borrow()
            .as_ref()
            .map(|(_, b)| b.borrow().capacity())
            .unwrap();
        let header = std::mem::size_of::<Inner>() + 16;
        // Together the strings of the buffer count it (about) once, not
        // once each.
        let total: usize = versions.iter().map(|v| v.heap_bytes() - header).sum();
        assert!(
            total <= cap * 2,
            "{total} bytes for a buffer of {cap} units"
        );
        assert!(total + versions.len() * 2 >= cap * 2);
        // The last holder counts the whole buffer.
        drop(versions);
        assert_eq!(s.heap_bytes(), header + cap * 2);
    }

    #[test]
    fn tails_with_themselves_slices_and_drops() {
        let long = JsStr::from("x".repeat(100).as_str());
        let a = long.concat(&JsStr::from("12345"));
        let b = a.concat(&JsStr::from("678"));
        assert!(matches!(b.0.data, Data::Tail { .. }));
        // `b + b`: `other` is the tail string itself.
        let bb = b.concat(&b);
        let text = format!("{}12345678", "x".repeat(100));
        assert_eq!(bb.to_rust_string(), format!("{text}{text}"));
        // A tail appended to another string of its own buffer.
        let c = b.concat(&JsStr::from("9"));
        let d = c.concat(&b);
        assert_eq!(d.to_rust_string(), format!("{text}9{text}"));
        // Slices of a tail string share its flat buffer.
        let e = c.concat(&JsStr::from("abc"));
        let sl = e.slice(50, e.len());
        assert!(sl.is_slice());
        assert_eq!(
            sl.to_rust_string(),
            format!("{}12345678", "x".repeat(50)) + "9abc"
        );
        // Equality and hashing see the units only.
        assert_eq!(e, JsStr::from(format!("{text}9abc").as_str()));
        // A long chain of full buffers drops iteratively.
        let piece = JsStr::from("y".repeat(MAX_LEAF_LEN - 1).as_str());
        let mut s = long.concat(&piece);
        for _ in 0..100_000 {
            s = s.concat(&piece);
        }
        assert_eq!(s.len(), 100 + (MAX_LEAF_LEN - 1) * 100_001);
        drop(s);
        let mut s = long.clone();
        for i in 0..50_000 {
            s = s.concat(&JsStr::from_unit(u16::from(b'a') + (i % 26) as u16));
        }
        assert_eq!(s.units().len(), 50_100);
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

#[cfg(test)]
mod slice_tests {
    use super::*;

    fn units_of(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn long_slices_share_the_parent_buffer() {
        let text: String = (0..200)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let s = JsStr::from(text.as_str());
        let t = s.slice(10, 190);
        assert!(t.is_slice());
        assert!(t.slice_parent().unwrap().ptr_eq(&s));
        assert_eq!(t.to_rust_string(), &text[10..190]);
        assert_eq!(t.heap_bytes(), JsStr::from("").heap_bytes());
        // A slice of a slice points at the root buffer.
        let u = t.slice(5, 100);
        assert!(u.is_slice() && u.slice_parent().unwrap().ptr_eq(&s));
        assert_eq!(u.to_rust_string(), &text[15..110]);
        // Equality, hashing and ordering see the units only.
        let copy = JsStr::from(&text[15..110]);
        assert!(!copy.is_slice());
        assert_eq!(u, copy);
        let hash = |x: &JsStr| {
            use std::collections::hash_map::DefaultHasher;
            let mut h = DefaultHasher::new();
            x.hash(&mut h);
            h.finish()
        };
        assert_eq!(hash(&u), hash(&copy));
        assert_eq!(u.cmp(&copy), std::cmp::Ordering::Equal);
    }

    #[test]
    fn short_slices_and_small_fractions_are_copied() {
        let s = JsStr::from("x".repeat(400).as_str());
        // Inline-sized results are always copies.
        let a = s.slice(3, 3 + INLINE_LEN);
        assert!(!a.is_slice());
        // Less than 1/MAX_SLICE_RETAIN of the parent: copied, so a short
        // piece never retains a large buffer.
        let b = s.slice(0, 400 / MAX_SLICE_RETAIN - 1);
        assert!(!b.is_slice());
        let c = s.slice(0, 400 / MAX_SLICE_RETAIN);
        assert!(c.is_slice());
        // The ratio is checked against the root: a small slice of a
        // slice is copied.
        let d = c.slice(0, 50);
        assert!(!d.is_slice());
        assert_eq!(d.to_rust_string(), "x".repeat(50));
        // Dropping the parent handle keeps the slice valid.
        drop(s);
        assert_eq!(c.to_rust_string(), "x".repeat(100));
    }

    #[test]
    fn slices_keep_surrogates_and_split_pairs() {
        // "😀" is the pair D83D DE00.
        let text = format!("{}😀{}", "a".repeat(30), "b".repeat(30));
        let s = JsStr::from(text.as_str());
        let full = units_of(&text);
        // Cut through the middle of the pair on both ends.
        let left = s.slice(0, 31);
        let right = s.slice(31, full.len());
        assert!(left.is_slice() && right.is_slice());
        assert_eq!(left.units(), &full[..31]);
        assert_eq!(*left.units().last().unwrap(), 0xD83D);
        assert_eq!(right.units()[0], 0xDE00);
        assert_eq!(right.units(), &full[31..]);
        // Joining the halves restores the pair.
        assert_eq!(left.concat(&right).to_rust_string(), text);
    }

    #[test]
    fn ropes_of_slices_and_slices_of_ropes() {
        let base = JsStr::from("0123456789".repeat(20).as_str());
        let mut rope = JsStr::empty();
        let mut expect = String::new();
        for i in 0..50 {
            let piece = base.slice(i, 100 + i);
            assert!(piece.is_slice());
            expect.push_str(&piece.to_rust_string());
            rope = rope.concat(&piece);
        }
        assert!(rope.flat_units().is_none());
        // Slicing a rope flattens it once and shares the flat buffer.
        let s = rope.slice(7, 4000);
        assert!(s.is_slice());
        assert!(rope.flat_units().is_some());
        assert_eq!(s.to_rust_string(), &expect[7..4000]);
        assert_eq!(rope.to_rust_string(), expect);
        // A tokenizer loop: each step is a slice of the same root.
        let mut rest = rope.clone();
        let mut out = String::new();
        while rest.len() > 3 {
            out.push_str(&rest.slice(0, 3).to_rust_string());
            rest = rest.slice(3, rest.len());
        }
        out.push_str(&rest.to_rust_string());
        assert_eq!(out, expect);
    }

    #[test]
    fn utf16_to_string_matches_std() {
        let mut cases: Vec<Vec<u16>> = vec![
            Vec::new(),
            "a".encode_utf16().collect(),
            "x".repeat(40).encode_utf16().collect(),
            format!("{}é{}😀{}", "a".repeat(17), "b".repeat(31), "c".repeat(5))
                .encode_utf16()
                .collect(),
            "日本語のテキスト and some ASCII text after it"
                .encode_utf16()
                .collect(),
        ];
        // Lone surrogates, at block boundaries and at the end.
        let mut lone: Vec<u16> = "y".repeat(15).encode_utf16().collect();
        lone.extend([0xD83D, 0x41, 0xDE00, 0xD83D]);
        cases.push(lone);
        let mut split: Vec<u16> = "z".repeat(16).encode_utf16().collect();
        split.extend([0xD83D, 0xDE00, 0xDE00, 0xD800]);
        cases.push(split);
        for c in &cases {
            assert_eq!(super::utf16_to_string_lossy(c), String::from_utf16_lossy(c));
        }
    }

    #[test]
    fn lazy_strings_produce_their_text_once() {
        use std::rc::Rc;
        struct T(Rc<Cell<u32>>);
        impl LazyText for T {
            fn produce(&self) -> Vec<u16> {
                self.0.set(self.0.get() + 1);
                "produced text, longer than inline".encode_utf16().collect()
            }
        }
        let calls = Rc::new(Cell::new(0));
        let s = JsStr::lazy(Box::new(T(calls.clone())));
        let t = s.clone();
        assert!(s.is_pending_lazy());
        assert_eq!(calls.get(), 0);
        assert_eq!(t.len(), 33);
        assert!(!s.is_pending_lazy());
        assert_eq!(s.to_rust_string(), "produced text, longer than inline");
        assert_eq!(s, JsStr::from("produced text, longer than inline"));
        assert_eq!(s.slice(9, 13).to_rust_string(), "text");
        assert_eq!(calls.get(), 1);
        let other = JsStr::lazy(Box::new(T(calls.clone())));
        assert!(!other.is_empty());
        assert_eq!(calls.get(), 2);
    }
}
