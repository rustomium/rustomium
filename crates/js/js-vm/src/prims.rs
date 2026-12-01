//! The primitive table: the strings, symbols and BigInts the VM's raw
//! storage refers to (`docs/design-optjit.md` §16).
//!
//! A [`RawValue`] in the value stack, the accumulator or a frame refers to
//! a string, symbol or BigInt by a [`PrimRef`], an index into this table.
//! Each entry owns one reference count of its value, so raw values are
//! plain data: copying one copies bits and overwriting one releases
//! nothing. The table is managed by the garbage collector: during a
//! collection every raw value in VM storage marks its entry
//! ([`Prims::mark`]) and [`Prims::sweep`] frees the others.
//!
//! Entering a value that is already in the table finds its entry through
//! the index cell in the value's header ([`JsStr::gc_index`],
//! [`GcIndex`](crate::value::GcIndex)); the entry is checked to hold that
//! very value, so a value shared by several VMs of one thread (each with
//! its own table) is simply entered in each.

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::value::{JsStr, PrimRef, RawValue, Symbol, Value};

enum Entry {
    Free,
    Str(JsStr),
    Sym(Symbol),
    Big(Rc<BigInt>),
}

/// Entries added since the last sweep that make one due, at least (a
/// sweep of the table alone marks only the VM's frames: it is cheap, and
/// frequent sweeps free short-lived strings while they are still in the
/// cache).
const MIN_DUE_ENTRIES: usize = 1 << 10;
/// String bytes added since the last sweep that make one due (large
/// temporaries, `s.replace(...)` of a long text, die soon instead of
/// growing the heap).
const DUE_BYTES: usize = 256 << 10;

/// The primitive table (see the module docs).
#[derive(Default)]
pub(crate) struct Prims {
    entries: Vec<Entry>,
    free: Vec<u32>,
    marks: Vec<u64>,
    /// Pinned entries (a bit per entry): never freed (the JIT's constant
    /// pools refer to them from compiled code).
    pins: Vec<u64>,
    live: usize,
    /// Entries added since the last sweep.
    added: usize,
    /// Approximate string bytes added since the last sweep.
    added_bytes: usize,
    /// Stress mode: freed slots are never reused, so a stale reference
    /// always fails instead of reading another value.
    stress: bool,
}

impl std::fmt::Debug for Prims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Prims({} live)", self.live)
    }
}

impl Prims {
    fn insert(&mut self, e: Entry) -> u32 {
        self.live += 1;
        self.added += 1;
        if let Some(i) = self.free.pop() {
            self.entries[i as usize] = e;
            return i;
        }
        let i = u32::try_from(self.entries.len()).expect("primitive table overflow");
        self.entries.push(e);
        i
    }

    /// The entry of string `s` (entered if it is not yet).
    #[inline]
    pub(crate) fn string(&mut self, s: &JsStr) -> PrimRef {
        let i = s.gc_index();
        if i != 0
            && let Some(Entry::Str(t)) = self.entries.get((i - 1) as usize)
            && t.ptr_eq(s)
        {
            return PrimRef(i - 1);
        }
        self.enter_string(s)
    }

    #[cold]
    fn enter_string(&mut self, s: &JsStr) -> PrimRef {
        self.added_bytes += s.heap_bytes();
        let i = self.insert(Entry::Str(s.clone()));
        s.set_gc_index(i + 1);
        PrimRef(i)
    }

    /// The entry of string `s`, taking its count (for new strings).
    #[inline]
    pub(crate) fn string_owned(&mut self, s: JsStr) -> PrimRef {
        let i = s.gc_index();
        if i != 0
            && let Some(Entry::Str(t)) = self.entries.get((i - 1) as usize)
            && t.ptr_eq(&s)
        {
            return PrimRef(i - 1);
        }
        self.added_bytes += s.heap_bytes();
        let i = self.insert_str(s);
        PrimRef(i)
    }

    #[cold]
    fn insert_str(&mut self, s: JsStr) -> u32 {
        let i = self.insert(Entry::Str(s));
        if let Entry::Str(s) = &self.entries[i as usize] {
            s.set_gc_index(i + 1);
        }
        i
    }

    /// The entry of symbol `s`.
    pub(crate) fn symbol(&mut self, s: &Symbol) -> PrimRef {
        let i = s.0.gc.get();
        if i != 0
            && let Some(Entry::Sym(t)) = self.entries.get((i - 1) as usize)
            && t == s
        {
            return PrimRef(i - 1);
        }
        let i = self.insert(Entry::Sym(s.clone()));
        s.0.gc.set(i + 1);
        PrimRef(i)
    }

    /// The entry of BigInt `b`.
    pub(crate) fn bigint(&mut self, b: &Rc<BigInt>) -> PrimRef {
        let i = b.gc.get();
        if i != 0
            && let Some(Entry::Big(t)) = self.entries.get((i - 1) as usize)
            && Rc::ptr_eq(t, b)
        {
            return PrimRef(i - 1);
        }
        let i = self.insert(Entry::Big(b.clone()));
        b.gc.set(i + 1);
        PrimRef(i)
    }

    /// The raw form of `v`.
    #[inline(always)]
    pub(crate) fn raw(&mut self, v: &Value) -> RawValue {
        match RawValue::plain(v) {
            Some(r) => r,
            None => self.raw_prim(v),
        }
    }

    #[inline(never)]
    fn raw_prim(&mut self, v: &Value) -> RawValue {
        match v {
            Value::String(s) => RawValue::String(self.string(s)),
            Value::Symbol(s) => RawValue::Symbol(self.symbol(s)),
            Value::BigInt(b) => RawValue::BigInt(self.bigint(b)),
            _ => unreachable!("plain value"),
        }
    }

    #[cold]
    #[inline(never)]
    fn stale(p: PrimRef) -> ! {
        panic!("oxide-js: stale primitive reference #{}", p.0)
    }

    /// The string of entry `p`.
    #[inline]
    pub(crate) fn str(&self, p: PrimRef) -> &JsStr {
        match self.entries.get(p.0 as usize) {
            Some(Entry::Str(s)) => s,
            _ => Prims::stale(p),
        }
    }

    /// The symbol of entry `p`.
    pub(crate) fn sym(&self, p: PrimRef) -> &Symbol {
        match self.entries.get(p.0 as usize) {
            Some(Entry::Sym(s)) => s,
            _ => Prims::stale(p),
        }
    }

    /// The BigInt of entry `p`.
    pub(crate) fn big(&self, p: PrimRef) -> &Rc<BigInt> {
        match self.entries.get(p.0 as usize) {
            Some(Entry::Big(b)) => b,
            _ => Prims::stale(p),
        }
    }

    /// The value `r` stands for.
    #[inline(always)]
    pub(crate) fn val(&self, r: &RawValue) -> Value {
        match r {
            RawValue::Undefined => Value::Undefined,
            RawValue::Null => Value::Null,
            RawValue::Bool(b) => Value::Bool(*b),
            RawValue::Number(n) => Value::Number(*n),
            RawValue::Object(o) => Value::Object(*o),
            RawValue::Empty => Value::Empty,
            _ => self.val_prim(r),
        }
    }

    #[inline(never)]
    fn val_prim(&self, r: &RawValue) -> Value {
        match r {
            RawValue::String(p) => Value::String(self.str(*p).clone()),
            RawValue::Symbol(p) => Value::Symbol(self.sym(*p).clone()),
            RawValue::BigInt(p) => Value::BigInt(self.big(*p).clone()),
            _ => unreachable!("plain value"),
        }
    }

    /// The raw form of `v`, pinned: its entry (if any) is never freed.
    pub(crate) fn pin(&mut self, v: &Value) -> RawValue {
        let r = self.raw(v);
        if let Some(p) = r.prim() {
            let i = p.0 as usize;
            if self.pins.len() <= i / 64 {
                self.pins.resize(i / 64 + 1, 0);
            }
            self.pins[i / 64] |= 1 << (i % 64);
        }
        r
    }

    /// Whether enough was entered since the last collection to make one
    /// due.
    /// `roots` is the number of raw values a sweep marks (the value stack
    /// and frames): sweeps stay linear in what is entered.
    pub(crate) fn due(&self, roots: usize) -> bool {
        self.added > MIN_DUE_ENTRIES.max(self.live / 2).max(roots / 2)
            || self.added_bytes > DUE_BYTES
    }

    /// Starts marking (a collection).
    pub(crate) fn begin_mark(&mut self) {
        self.marks.clear();
        self.marks.extend_from_slice(&self.pins);
        self.marks.resize(self.entries.len().div_ceil(64), 0);
    }

    /// Marks the entry `r` refers to, if any.
    #[inline]
    pub(crate) fn mark(&mut self, r: &RawValue) {
        if let Some(p) = r.prim() {
            let i = p.0 as usize;
            self.marks[i / 64] |= 1 << (i % 64);
        }
    }

    /// Frees every entry not marked since [`Prims::begin_mark`].
    pub(crate) fn sweep(&mut self) {
        for (i, e) in self.entries.iter_mut().enumerate() {
            if matches!(e, Entry::Free) || self.marks[i / 64] & (1 << (i % 64)) != 0 {
                continue;
            }
            *e = Entry::Free;
            if !self.stress {
                self.free.push(i as u32);
            }
            self.live -= 1;
        }
        // After a peak, shrink the table (dense again: the free slots
        // are rebuilt in order; the common case reuses the free list as a
        // stack, recently freed slots first).
        if self.live < self.entries.len() / 4 && self.entries.len() > MIN_DUE_ENTRIES {
            let mut last = self.entries.len();
            while last > 0 && matches!(self.entries[last - 1], Entry::Free) {
                last -= 1;
            }
            self.entries.truncate(last);
            self.entries.shrink_to(last.max(MIN_DUE_ENTRIES));
            self.free.clear();
            for (i, e) in self.entries.iter().enumerate().rev() {
                if matches!(e, Entry::Free) && !self.stress {
                    self.free.push(i as u32);
                }
            }
        }
        self.added = 0;
        self.added_bytes = 0;
    }

    /// Enables stress mode (see the field).
    pub(crate) fn set_stress(&mut self, on: bool) {
        self.stress = on;
    }

    /// Calls `f` with every string in the table (memory reports).
    pub(crate) fn for_each_string(&self, mut f: impl FnMut(&JsStr)) {
        for e in &self.entries {
            if let Entry::Str(s) = e {
                f(s);
            }
        }
    }

    /// Approximate bytes of the table itself (not of the values).
    pub(crate) fn table_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.free.capacity() * 4
            + self.marks.capacity() * 8
            + self.pins.capacity() * 8
    }
}
