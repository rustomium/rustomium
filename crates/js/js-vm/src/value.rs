//! ECMAScript language values ([§6.1](https://tc39.es/ecma262/#sec-ecmascript-language-types)).
//!
//! [`Value`] is the API representation: a Rust enum (16 bytes). Heap
//! objects are referenced by [`ObjRef`] handles into the GC heap; strings,
//! symbols and BigInts are immutable and reference-counted (they cannot
//! form cycles). The VM's storage representation is [`RawValue`], a
//! NaN-boxed 64-bit word (see [`raw_layout`]).

use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

pub use oxide_js_bytecode::JsStr;
use oxide_js_gc::Handle;

use crate::bigint::BigInt;

/// A reference to a heap object.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjRef(pub(crate) Handle);

impl ObjRef {
    /// Packs the handle into 64 bits (for embedders that store object
    /// references outside the heap, e.g. a DOM node's reflector slot).
    /// The object must be kept alive by other means (tracing).
    pub fn to_bits(self) -> u64 {
        (u64::from(self.0.generation()) << 32) | u64::from(self.0.index())
    }

    /// Unpacks a handle produced by [`ObjRef::to_bits`]. The result may be
    /// stale; check it with [`Vm::is_live_object`](crate::Vm::is_live_object).
    pub fn from_bits(bits: u64) -> ObjRef {
        ObjRef(Handle::from_parts(bits as u32, (bits >> 32) as u32))
    }
}

impl fmt::Debug for ObjRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Obj{:?}", self.0)
    }
}

/// A reference to an environment record.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EnvRef(pub(crate) Handle);

impl fmt::Debug for EnvRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Env{:?}", self.0)
    }
}

/// Symbol payload.
#[derive(Debug)]
pub struct SymbolData {
    /// `[[Description]]`.
    pub description: Option<JsStr>,
    /// Unique id (identity, hashing).
    pub id: u64,
    /// A Private Name (never exposed to scripts as a value).
    pub private: bool,
    /// Registered with `Symbol.for`.
    pub registered: bool,
    /// The symbol's slot in a VM's primitive table (see [`GcIndex`]).
    pub gc: GcIndex,
}

/// The index cell of a symbol or BigInt: a VM's primitive table keeps the
/// value's slot there (plus one; 0: none) so that entering the same value
/// again finds it (see [`crate::prims`]). It is not part of the value:
/// clones start without one and comparisons ignore it.
#[derive(Default)]
pub struct GcIndex(std::cell::Cell<u32>);

impl GcIndex {
    /// The slot plus one (0: none).
    #[inline]
    pub fn get(&self) -> u32 {
        self.0.get()
    }

    /// Sets the slot plus one.
    #[inline]
    pub fn set(&self, i: u32) {
        self.0.set(i);
    }
}

impl Clone for GcIndex {
    fn clone(&self) -> GcIndex {
        GcIndex::default()
    }
}

impl PartialEq for GcIndex {
    fn eq(&self, _: &GcIndex) -> bool {
        true
    }
}

impl Eq for GcIndex {}

impl fmt::Debug for GcIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GcIndex")
    }
}

/// A Symbol value (or Private Name).
#[derive(Clone)]
pub struct Symbol(pub Rc<SymbolData>);

thread_local! {
    static NEXT_SYMBOL: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

impl Symbol {
    /// Creates a new unique symbol.
    pub fn new(description: Option<JsStr>) -> Symbol {
        Symbol::make(description, false, false)
    }

    /// Creates a new Private Name.
    pub fn new_private(description: JsStr) -> Symbol {
        Symbol::make(Some(description), true, false)
    }

    pub(crate) fn make(description: Option<JsStr>, private: bool, registered: bool) -> Symbol {
        let id = NEXT_SYMBOL.with(|c| {
            let v = c.get();
            c.set(v + 1);
            v
        });
        Symbol(Rc::new(SymbolData {
            description,
            id,
            private,
            registered,
            gc: GcIndex::default(),
        }))
    }

    /// The description.
    pub fn description(&self) -> Option<&JsStr> {
        self.0.description.as_ref()
    }

    /// `SymbolDescriptiveString`.
    pub fn descriptive_string(&self) -> JsStr {
        let mut v: Vec<u16> = "Symbol(".encode_utf16().collect();
        if let Some(d) = &self.0.description {
            v.extend_from_slice(d.units());
        }
        v.push(u16::from(b')'));
        JsStr::from_vec(v)
    }
}

impl PartialEq for Symbol {
    fn eq(&self, other: &Symbol) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Symbol {}

impl Hash for Symbol {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.descriptive_string())
    }
}

/// An ECMAScript value.
///
/// The layout is fixed (`repr(u8)`, see [`layout`]) because the baseline
/// JIT reads and writes values in the VM's register file directly.
#[derive(Clone, Default)]
#[repr(u8)]
pub enum Value {
    /// `undefined`.
    #[default]
    Undefined = layout::TAG_UNDEFINED,
    /// `null`.
    Null = layout::TAG_NULL,
    /// A Boolean.
    Bool(bool) = layout::TAG_BOOL,
    /// A Number.
    Number(f64) = layout::TAG_NUMBER,
    /// A String.
    String(JsStr) = layout::TAG_STRING,
    /// A Symbol.
    Symbol(Symbol) = layout::TAG_SYMBOL,
    /// A BigInt.
    BigInt(Rc<BigInt>) = layout::TAG_BIGINT,
    /// An Object.
    Object(ObjRef) = layout::TAG_OBJECT,
    /// Internal "empty" marker (TDZ, array holes). Never visible to scripts.
    Empty = layout::TAG_EMPTY,
}

/// A reference to an entry of the VM's primitive table (a string, symbol
/// or BigInt that VM storage refers to; see [`crate::prims`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PrimRef(pub(crate) u32);

impl PrimRef {
    /// The entry's index.
    pub fn index(self) -> u32 {
        self.0
    }

    /// A reference to entry `i` (for layout checks; it refers to nothing
    /// in particular).
    #[doc(hidden)]
    pub fn from_index(i: u32) -> PrimRef {
        PrimRef(i)
    }
}

/// A value as the VM stores it in its registers, accumulator, frames and
/// heap storage (see `docs/design-optjit.md` §16): one NaN-boxed 64-bit
/// word (layout in [`raw_layout`]), plain data without drop glue. Strings,
/// symbols and BigInts refer to an entry of the VM's primitive table
/// ([`PrimRef`]) instead of owning a reference count; objects hold their
/// handle (slot index and 16-bit generation, see
/// [`oxide_js_gc::MAX_GENERATION`]). A raw value never holds an address.
/// Copying one copies bits; overwriting one releases nothing.
///
/// [`RawValue::unpack`] gives the [`Raw`] view to match on; the functions
/// and constants named like its variants build raw values.
/// [`Vm::raw`](crate::Vm::raw) makes one from a `Value`,
/// [`Vm::val`](crate::Vm::val) turns one back into a `Value`. A raw value
/// stays valid in the VM's raw storage (which the GC traces) or, in a Rust
/// local, until the next safepoint: code that keeps a value across
/// anything that may run JavaScript or collect garbage decodes it first.
///
/// Equality (`==` on `RawValue`) compares bits: it exists so that the
/// constants can be used as patterns, and is not any JavaScript equality.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct RawValue(u64);

/// The unpacked view of a [`RawValue`].
#[derive(Clone, Copy, Debug)]
pub enum Raw {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// A Boolean.
    Bool(bool),
    /// A Number.
    Number(f64),
    /// A String.
    String(PrimRef),
    /// A Symbol.
    Symbol(PrimRef),
    /// A BigInt.
    BigInt(PrimRef),
    /// An Object.
    Object(ObjRef),
    /// The internal empty marker.
    Empty,
}

impl Default for RawValue {
    #[inline]
    fn default() -> RawValue {
        RawValue::Undefined
    }
}

#[allow(non_upper_case_globals, non_snake_case)]
impl RawValue {
    /// `undefined`.
    pub const Undefined: RawValue = RawValue(raw_layout::UNDEFINED);
    /// `null`.
    pub const Null: RawValue = RawValue(raw_layout::NULL);
    /// The internal empty marker (TDZ, array holes).
    pub const Empty: RawValue = RawValue(raw_layout::EMPTY);
    /// `false`.
    pub const FALSE: RawValue = RawValue(raw_layout::FALSE);
    /// `true`.
    pub const TRUE: RawValue = RawValue(raw_layout::TRUE);

    /// A Boolean.
    #[inline]
    pub const fn Bool(b: bool) -> RawValue {
        RawValue(raw_layout::FALSE | b as u64)
    }

    /// A Number (NaNs are canonicalized: a NaN's payload could otherwise
    /// look like a tagged value).
    #[inline]
    pub fn Number(n: f64) -> RawValue {
        if n.is_nan() {
            RawValue(raw_layout::CANONICAL_NAN)
        } else {
            RawValue(n.to_bits())
        }
    }

    /// An int32 word holding `i` (see [`raw_layout`]: the Number `i`; 0 is
    /// +0, an int32 word never holds -0). Always the int32 form; producers
    /// use [`RawValue::int`], which honors [`int32_words`].
    #[inline]
    pub const fn Int32(i: i32) -> RawValue {
        RawValue((raw_layout::TAG_INT32 << raw_layout::TAG_SHIFT) | i as u32 as u64)
    }

    /// The Number `i` as an int32 word, or as a double while int32 words
    /// are disabled ([`int32_words`]).
    #[inline]
    pub fn int(i: i32) -> RawValue {
        if int32_words() {
            RawValue::Int32(i)
        } else {
            RawValue(f64::from(i).to_bits())
        }
    }

    /// The Number `u` (a length or index): an int32 word if it fits.
    #[inline]
    pub fn uint(u: u32) -> RawValue {
        match i32::try_from(u) {
            Ok(i) => RawValue::int(i),
            Err(_) => RawValue(f64::from(u).to_bits()),
        }
    }

    /// The int32, if this is an int32 word (doubles holding integers are
    /// `None`: the form, not the value; see [`RawValue::as_number`]).
    #[inline]
    pub fn as_int32(&self) -> Option<i32> {
        (self.tag() == raw_layout::TAG_INT32).then_some(self.0 as u32 as i32)
    }

    /// A String.
    #[inline]
    pub const fn String(p: PrimRef) -> RawValue {
        RawValue((raw_layout::TAG_STRING << raw_layout::TAG_SHIFT) | p.0 as u64)
    }

    /// A Symbol.
    #[inline]
    pub const fn Symbol(p: PrimRef) -> RawValue {
        RawValue((raw_layout::TAG_SYMBOL << raw_layout::TAG_SHIFT) | p.0 as u64)
    }

    /// A BigInt.
    #[inline]
    pub const fn BigInt(p: PrimRef) -> RawValue {
        RawValue((raw_layout::TAG_BIGINT << raw_layout::TAG_SHIFT) | p.0 as u64)
    }

    /// An Object.
    #[inline]
    pub fn Object(o: ObjRef) -> RawValue {
        debug_assert!(o.0.generation() <= oxide_js_gc::MAX_GENERATION);
        RawValue(
            (raw_layout::TAG_OBJECT << raw_layout::TAG_SHIFT)
                | (u64::from(o.0.generation() & 0xFFFF) << 32)
                | u64::from(o.0.index()),
        )
    }

    /// The bits.
    #[inline]
    /// The raw value of word `bits`, for checking a word compiled code
    /// holds (`Vm::jit_check_root`); it may be stale.
    pub(crate) const fn from_word(bits: u64) -> RawValue {
        RawValue(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    /// The tag (the top 16 bits; below [`raw_layout::TAG_INT32`] for doubles).
    #[inline]
    const fn tag(self) -> u64 {
        self.0 >> raw_layout::TAG_SHIFT
    }

    /// The unpacked view.
    #[inline]
    pub fn unpack(self) -> Raw {
        if self.0 < raw_layout::FIRST_TAGGED {
            return Raw::Number(f64::from_bits(self.0));
        }
        let low = self.0 as u32;
        match self.tag() {
            raw_layout::TAG_INT32 => Raw::Number(f64::from(low as i32)),
            raw_layout::TAG_OBJECT => Raw::Object(ObjRef(Handle::from_parts(
                low,
                (self.0 >> 32) as u32 & 0xFFFF,
            ))),
            raw_layout::TAG_STRING => Raw::String(PrimRef(low)),
            raw_layout::TAG_SYMBOL => Raw::Symbol(PrimRef(low)),
            raw_layout::TAG_BIGINT => Raw::BigInt(PrimRef(low)),
            _ => match self.0 {
                raw_layout::UNDEFINED => Raw::Undefined,
                raw_layout::NULL => Raw::Null,
                raw_layout::FALSE => Raw::Bool(false),
                raw_layout::TRUE => Raw::Bool(true),
                _ => Raw::Empty,
            },
        }
    }

    /// Whether this is `undefined`.
    #[inline]
    pub fn is_undefined(&self) -> bool {
        self.0 == raw_layout::UNDEFINED
    }

    /// Whether this is `null` or `undefined`.
    #[inline]
    pub fn is_nullish(&self) -> bool {
        self.0 & !1 == raw_layout::UNDEFINED
    }

    /// Whether this is the empty marker.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0 == raw_layout::EMPTY
    }

    /// Whether this is a Number.
    #[inline]
    pub fn is_number(&self) -> bool {
        self.0 < raw_layout::END_NUMBER
    }

    /// The Number, if this is one.
    #[inline]
    pub fn as_number(&self) -> Option<f64> {
        if self.0 < raw_layout::FIRST_TAGGED {
            Some(f64::from_bits(self.0))
        } else if self.tag() == raw_layout::TAG_INT32 {
            Some(f64::from(self.0 as u32 as i32))
        } else {
            None
        }
    }

    /// The Boolean, if this is one.
    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        (self.0 & !1 == raw_layout::FALSE).then_some(self.0 & 1 != 0)
    }

    /// Whether this is an object.
    #[inline]
    pub fn is_object(&self) -> bool {
        self.tag() == raw_layout::TAG_OBJECT
    }

    /// Whether this is a string.
    #[inline]
    pub fn is_string(&self) -> bool {
        self.tag() == raw_layout::TAG_STRING
    }

    /// The object handle, if this is an object.
    #[inline]
    pub fn as_object(&self) -> Option<ObjRef> {
        if self.is_object() {
            Some(ObjRef(Handle::from_parts(
                self.0 as u32,
                (self.0 >> 32) as u32 & 0xFFFF,
            )))
        } else {
            None
        }
    }

    /// The value of a kind that needs no primitive table entry (anything
    /// but strings, symbols and BigInts).
    #[inline]
    pub fn plain(v: &Value) -> Option<RawValue> {
        Some(match v {
            Value::Undefined => RawValue::Undefined,
            Value::Null => RawValue::Null,
            Value::Bool(b) => RawValue::Bool(*b),
            Value::Number(n) => RawValue::Number(*n),
            Value::Object(o) => RawValue::Object(*o),
            Value::Empty => RawValue::Empty,
            Value::String(_) | Value::Symbol(_) | Value::BigInt(_) => return None,
        })
    }

    /// The primitive table entry this value refers to, if any.
    #[inline]
    pub fn prim(&self) -> Option<PrimRef> {
        (self.0 >= raw_layout::FIRST_PRIM).then_some(PrimRef(self.0 as u32))
    }
}

/// Whether the VM produces int32 words (see [`raw_layout`]): on unless the
/// environment variable `OXJS_INT32` is `0` (a bisection knob; both settings
/// compute the same results). Consumers accept both forms either way.
#[inline]
pub fn int32_words() -> bool {
    use std::sync::atomic::Ordering;
    match INT32_WORDS.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = std::env::var("OXJS_INT32").map_or(true, |v| v != "0");
            INT32_WORDS.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Overrides [`int32_words`] (tests, embedders). Code compiled before the
/// call keeps the setting it was compiled with, which is harmless: the
/// setting changes the form of results, never their value.
pub fn set_int32_words(on: bool) {
    INT32_WORDS.store(if on { 1 } else { 2 }, std::sync::atomic::Ordering::Relaxed);
}

/// 0: not read yet, 1: on, 2: off.
static INT32_WORDS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

impl fmt::Debug for RawValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.unpack() {
            Raw::Undefined => f.write_str("undefined"),
            Raw::Null => f.write_str("null"),
            Raw::Bool(b) => write!(f, "{b}"),
            Raw::Number(n) => write!(f, "{n}"),
            Raw::String(p) => write!(f, "string#{}", p.0),
            Raw::Symbol(p) => write!(f, "symbol#{}", p.0),
            Raw::BigInt(p) => write!(f, "bigint#{}", p.0),
            Raw::Object(o) => write!(f, "{o:?}"),
            Raw::Empty => f.write_str("<empty>"),
        }
    }
}

/// The layout of a [`RawValue`], shared with the JIT: a 64-bit word,
/// NaN-boxed.
///
/// * A double is its own bits, below [`FIRST_TAGGED`]: every NaN the VM
///   stores is [`CANONICAL_NAN`] (or, from machine arithmetic on such NaNs,
///   a NaN with a zero payload, which is below `FIRST_TAGGED` too).
/// * Every other value has a tag in its top 16 bits ([`TAG_SHIFT`]):
///   [`TAG_INT32`] (an int32 Number in the low 32 bits, never -0; integer
///   results of int32 arithmetic, bitwise operators, lengths; a Number may
///   be in either form, so Numbers are never compared by word except for
///   "equal words, equal values", NaNs aside), [`TAG_SPECIAL`]
///   (`undefined`, `null`, `false`, `true` and the empty marker, told apart
///   by the low bits: see the constants), [`TAG_OBJECT`] (the handle's slot
///   index in the low 32 bits, its generation in bits 32..48),
///   [`TAG_STRING`], [`TAG_SYMBOL`], [`TAG_BIGINT`] (a primitive table
///   index in the low 32 bits). Words from [`FIRST_PRIM`] up are exactly
///   the table references.
pub mod raw_layout {
    /// Size of a raw value in bytes.
    pub const SIZE: usize = 8;
    /// The shift of the tag.
    pub const TAG_SHIFT: u32 = 48;
    /// Tag of an int32 Number.
    pub const TAG_INT32: u64 = 0xFFF9;
    /// Tag of `undefined`, `null`, Booleans and the empty marker.
    pub const TAG_SPECIAL: u64 = 0xFFFA;
    /// Tag of an Object.
    pub const TAG_OBJECT: u64 = 0xFFFB;
    /// Tag of a String.
    pub const TAG_STRING: u64 = 0xFFFC;
    /// Tag of a Symbol.
    pub const TAG_SYMBOL: u64 = 0xFFFD;
    /// Tag of a BigInt.
    pub const TAG_BIGINT: u64 = 0xFFFE;
    /// The smallest tagged word: doubles are below.
    pub const FIRST_TAGGED: u64 = TAG_INT32 << TAG_SHIFT;
    /// Numbers (doubles and int32s) are below this.
    pub const END_NUMBER: u64 = TAG_SPECIAL << TAG_SHIFT;
    /// The smallest primitive table reference.
    pub const FIRST_PRIM: u64 = TAG_STRING << TAG_SHIFT;
    /// `undefined`.
    pub const UNDEFINED: u64 = TAG_SPECIAL << TAG_SHIFT;
    /// `null` (`undefined | 1`: nullish is `w & !1 == UNDEFINED`).
    pub const NULL: u64 = UNDEFINED | 1;
    /// `false` (a Boolean is `FALSE | b`).
    pub const FALSE: u64 = UNDEFINED | 2;
    /// `true`.
    pub const TRUE: u64 = UNDEFINED | 3;
    /// The empty marker.
    pub const EMPTY: u64 = UNDEFINED | 4;
    /// The empty string: every empty string is the primitive table's first
    /// entry (so a string is truthy iff its word is not this one).
    pub const EMPTY_STRING: u64 = FIRST_PRIM;
    /// The NaN the VM stores.
    pub const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;
    /// Offset of the low 32 bits (object slot index, primitive table
    /// index, int32) on a little-endian machine.
    pub const LOW_OFFSET: i32 = 0;
    /// Offset of an object handle's generation (a `u16`).
    pub const GENERATION_OFFSET: i32 = 4;

    const _: () = assert!(std::mem::size_of::<super::RawValue>() == SIZE);
    const _: () = assert!(cfg!(target_endian = "little"));
}

/// The memory layout of [`Value`] (compiled code works on [`RawValue`]s,
/// see [`raw_layout`]).
///
/// `Value` is `#[repr(u8)]`, so (by the primitive-representation rules for
/// enums with fields) it is laid out as a `repr(C)` union of `repr(C)`
/// structs that each start with the `u8` tag: the tag is byte 0, a
/// `Bool`'s payload is byte 1 and a `Number`'s `f64` is at byte 8. Values
/// of the kinds `String`, `Symbol` and `BigInt` own a reference count
/// (they have drop glue); all other kinds are plain bits and may be copied
/// or overwritten bytewise.
pub mod layout {
    /// Tag of `undefined`.
    pub const TAG_UNDEFINED: u8 = 0;
    /// Tag of `null`.
    pub const TAG_NULL: u8 = 1;
    /// Tag of a Boolean.
    pub const TAG_BOOL: u8 = 2;
    /// Tag of a Number.
    pub const TAG_NUMBER: u8 = 3;
    /// Tag of a String (reference-counted).
    pub const TAG_STRING: u8 = 4;
    /// Tag of a Symbol (reference-counted).
    pub const TAG_SYMBOL: u8 = 5;
    /// Tag of a BigInt (reference-counted).
    pub const TAG_BIGINT: u8 = 6;
    /// Tag of an Object.
    pub const TAG_OBJECT: u8 = 7;
    /// Tag of the internal empty marker.
    pub const TAG_EMPTY: u8 = 8;
    /// The reference-counted tags are `FIRST_RC ..= LAST_RC`.
    pub const FIRST_RC: u8 = TAG_STRING;
    /// See [`FIRST_RC`].
    pub const LAST_RC: u8 = TAG_BIGINT;
    /// Size of a value in bytes.
    pub const SIZE: usize = 16;
    /// Offset of the tag byte.
    pub const TAG_OFFSET: i32 = 0;
    /// Offset of a Boolean's payload byte (0 or 1).
    pub const BOOL_OFFSET: i32 = 1;
    /// Offset of a Number's `f64`.
    pub const NUMBER_OFFSET: i32 = 8;
    /// Offset of an Object's handle: its slot index (`u32`), followed by
    /// its generation (`u32`).
    pub const OBJECT_OFFSET: i32 = 4;

    const _: () = assert!(std::mem::size_of::<super::Value>() == SIZE);
    const _: () = assert!(std::mem::align_of::<super::Value>() == 8);
    const _: () = assert!(std::mem::size_of::<Option<super::Value>>() == SIZE);
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Undefined => f.write_str("undefined"),
            Value::Null => f.write_str("null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Number(n) => write!(f, "{n}"),
            Value::String(s) => write!(f, "{s:?}"),
            Value::Symbol(s) => write!(f, "{s:?}"),
            Value::BigInt(b) => write!(f, "{}n", b.to_string_radix(10)),
            Value::Object(o) => write!(f, "{o:?}"),
            Value::Empty => f.write_str("<empty>"),
        }
    }
}

impl Value {
    /// Whether this is `undefined`.
    pub fn is_undefined(&self) -> bool {
        matches!(self, Value::Undefined)
    }

    /// Whether this is `null` or `undefined`.
    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Undefined | Value::Null)
    }

    /// The object handle, if this is an object.
    pub fn as_object(&self) -> Option<ObjRef> {
        match self {
            Value::Object(o) => Some(*o),
            _ => None,
        }
    }

    /// Whether this is an object.
    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// The string, if this is a string.
    pub fn as_str(&self) -> Option<&JsStr> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// Creates a string value from Rust text.
    pub fn str(s: &str) -> Value {
        Value::String(JsStr::from(s))
    }

    /// ToBoolean ([§7.1.2](https://tc39.es/ecma262/#sec-toboolean)).
    pub fn to_boolean(&self) -> bool {
        match self {
            Value::Undefined | Value::Null | Value::Empty => false,
            Value::Bool(b) => *b,
            Value::Number(n) => !(*n == 0.0 || n.is_nan()),
            Value::String(s) => !s.is_empty(),
            Value::Symbol(_) | Value::Object(_) => true,
            Value::BigInt(b) => !b.is_zero(),
        }
    }

    /// `typeof` without the IsHTMLDDA special case.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Undefined | Value::Empty => "undefined",
            Value::Null => "object",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Symbol(_) => "symbol",
            Value::BigInt(_) => "bigint",
            Value::Object(_) => "object",
        }
    }
}

/// A property key ([§6.1.7](https://tc39.es/ecma262/#sec-object-type)):
/// array indices are kept as integers.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum PropertyKey {
    /// An array index (`0 ..= 2^32 - 2`).
    Index(u32),
    /// Any other string.
    String(JsStr),
    /// A symbol (or private name).
    Symbol(Symbol),
}

impl fmt::Debug for PropertyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PropertyKey::Index(i) => write!(f, "{i}"),
            PropertyKey::String(s) => write!(f, "{s:?}"),
            PropertyKey::Symbol(s) => write!(f, "{s:?}"),
        }
    }
}

impl PropertyKey {
    /// Canonicalizes a string key.
    pub fn from_str_value(s: JsStr) -> PropertyKey {
        match s.as_array_index() {
            Some(i) => PropertyKey::Index(i),
            None => PropertyKey::String(s),
        }
    }

    /// A key from Rust text. Recently built keys are reused (a small
    /// cache keyed by the text's address, verified by content), which
    /// saves an allocation for the literal keys used by built-ins and lets
    /// shape lookups compare them by identity.
    pub fn from_static(s: &str) -> PropertyKey {
        thread_local! {
            static KEYS: std::cell::RefCell<Vec<Option<(usize, PropertyKey)>>> =
                std::cell::RefCell::new(vec![None; 512]);
        }
        let addr = s.as_ptr() as usize;
        let h = ((addr >> 3) ^ s.len().wrapping_mul(0x9E37)) & 511;
        KEYS.with(|c| {
            if let Ok(c) = c.try_borrow()
                && let Some((a, k)) = &c[h]
                && *a == addr
                && k.is_str(s)
            {
                return Some(k.clone());
            }
            None
        })
        .unwrap_or_else(|| {
            let k = PropertyKey::from_str_value(JsStr::from(s));
            KEYS.with(|c| {
                if let Ok(mut c) = c.try_borrow_mut() {
                    c[h] = Some((addr, k.clone()));
                }
            });
            k
        })
    }

    /// A key from an integer (index if in range, else its string).
    pub fn from_u64(i: u64) -> PropertyKey {
        if i < u64::from(u32::MAX) {
            PropertyKey::Index(i as u32)
        } else {
            PropertyKey::String(JsStr::from(i.to_string()))
        }
    }

    /// The key as a JS value (string or symbol).
    pub fn to_value(&self) -> Value {
        match self {
            PropertyKey::Index(i) => Value::String(JsStr::from(i.to_string())),
            PropertyKey::String(s) => Value::String(s.clone()),
            PropertyKey::Symbol(s) => Value::Symbol(s.clone()),
        }
    }

    /// The key as a string (symbols use their descriptive string).
    pub fn to_js_string(&self) -> JsStr {
        match self {
            PropertyKey::Index(i) => JsStr::from(i.to_string()),
            PropertyKey::String(s) => s.clone(),
            PropertyKey::Symbol(s) => s.descriptive_string(),
        }
    }

    /// Whether this is a symbol key.
    pub fn is_symbol(&self) -> bool {
        matches!(self, PropertyKey::Symbol(_))
    }

    /// Whether the key is a string equal to `s`.
    pub fn is_str(&self, s: &str) -> bool {
        match self {
            PropertyKey::String(k) => k.eq_str(s),
            PropertyKey::Index(i) => {
                (s == "0" || (!s.is_empty() && !s.starts_with('0')))
                    && s.bytes().all(|b| b.is_ascii_digit())
                    && s.parse::<u32>().ok() == Some(*i)
            }
            PropertyKey::Symbol(_) => false,
        }
    }

    /// The canonical numeric index of the key, if any (`CanonicalNumericIndexString`).
    pub fn canonical_numeric_index(&self) -> Option<f64> {
        match self {
            PropertyKey::Index(i) => Some(f64::from(*i)),
            PropertyKey::Symbol(_) => None,
            PropertyKey::String(s) => {
                let u = s.units();
                let digit = |c: &u16| (0x30..=0x39).contains(c);
                // ToString of a Number starts with a digit, `-`, `I`
                // (Infinity) or `N` (NaN): any other key (`length`, method
                // names) is not a numeric index, without converting.
                match u.first() {
                    Some(c)
                        if digit(c)
                            || *c == u16::from(b'-')
                            || *c == u16::from(b'I')
                            || *c == u16::from(b'N') => {}
                    _ => return None,
                }
                // Canonical non-negative integers below 2^53: digits only, no
                // leading zero (other than "0" itself).
                if u.len() <= 15 && u.iter().all(digit) {
                    if u.len() > 1 && u[0] == u16::from(b'0') {
                        return None;
                    }
                    return Some(
                        u.iter()
                            .fold(0.0, |n, &d| n * 10.0 + f64::from(d - u16::from(b'0'))),
                    );
                }
                if s.eq_str("-0") {
                    return Some(-0.0);
                }
                let n = crate::conv::string_to_number(s);
                if crate::conv::number_to_jsstr(n) == *s {
                    Some(n)
                } else {
                    None
                }
            }
        }
    }
}

impl From<&str> for PropertyKey {
    fn from(s: &str) -> Self {
        PropertyKey::from_static(s)
    }
}

impl From<u32> for PropertyKey {
    fn from(i: u32) -> Self {
        PropertyKey::from_u64(u64::from(i))
    }
}

impl From<Symbol> for PropertyKey {
    fn from(s: Symbol) -> Self {
        PropertyKey::Symbol(s)
    }
}

impl From<JsStr> for PropertyKey {
    fn from(s: JsStr) -> Self {
        PropertyKey::from_str_value(s)
    }
}
