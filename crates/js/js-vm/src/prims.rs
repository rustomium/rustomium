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

use crate::value::Raw;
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
/// Bytes of entries that became old (referenced from old cells, freed only
/// by full collections) since the last full collection that make one due,
/// at least.
const FULL_DUE_BYTES: usize = 4 << 20;
/// String bytes that escaped into heap storage since the last collection
/// that make a minor collection due: escaped entries survive the sweeps of
/// the table alone (large strings overwritten in an object or a closure
/// variable, `s += x` on a global, would pile up until the next one).
const MINOR_DUE_BYTES: usize = 1 << 20;
/// Upper bound of the adaptive minor-collection threshold.
const MINOR_DUE_BYTES_MAX: usize = 64 << 20;
/// Approximate bytes an entry costs besides a string's characters.
const ENTRY_BYTES: usize = 48;

/// The primitive table (see the module docs).
#[derive(Default)]
pub(crate) struct Prims {
    entries: Vec<Entry>,
    free: Vec<u32>,
    marks: Vec<u64>,
    /// Pinned entries (a bit per entry): never freed (the JIT's constant
    /// pools refer to them from compiled code).
    pins: Vec<u64>,
    /// Entries stored into heap storage (environment slots, ...) since the
    /// last collection, plus the old ones: sweeps of the table alone, which
    /// trace no cells, keep them.
    escaped: Vec<u64>,
    /// String bytes of the entries escaped since the last collection.
    escaped_bytes: usize,
    /// Escaped string bytes that make a minor collection due: between
    /// [`MINOR_DUE_BYTES`] and [`MINOR_DUE_BYTES_MAX`], multiplied by 8 while
    /// collections find most escaped bytes alive (strings stored into
    /// objects that live: the collection was premature), halved while they
    /// find most dead (0: not set yet).
    minor_due_bytes: usize,
    /// String bytes per entry (read by the collector's accounting without
    /// touching the strings).
    sizes: Vec<u32>,
    /// Occupied entries (a bit per entry): sweeps visit only the
    /// unmarked ones.
    occupied: Vec<u64>,
    /// Entries referenced from old cells, as far as minor collections
    /// know: set for the entries that cells surviving a minor collection
    /// (or remembered old cells) refer to, recomputed by full collections.
    /// Only full collections free them.
    old: Vec<u64>,
    /// Approximate bytes of the entries that became old since the last full
    /// collection.
    old_added_bytes: usize,
    /// Approximate bytes of the old entries after the last full collection.
    old_live_bytes: usize,
    live: usize,
    /// Entries added since the last sweep.
    added: usize,
    /// Approximate string bytes added since the last sweep.
    added_bytes: usize,
    /// Stress mode: freed slots are never reused, so a stale reference
    /// always fails instead of reading another value.
    stress: bool,
    /// Counters for `OXJS_GC_STATS=2` (`None`: off).
    stats: Option<Box<PrimStats>>,
    /// Values of freed entries not dropped yet: a sweep that frees many
    /// moves them here, and [`Prims::release_dying`] drops them between
    /// safepoints (dropping a million dead strings took 20 to 40 ms of a
    /// full collection's pause).
    dying: Vec<Entry>,
    /// Times a sweep cut the table and rebuilt the free list (read by the
    /// tests).
    #[cfg_attr(not(test), allow(dead_code))]
    rebuilds: u64,
}

/// What entered and left the primitive table since its counters were
/// switched on (see `crate::gcstats`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PrimStats {
    /// Entries entered: strings, symbols, BigInts.
    pub(crate) entered: [u64; 3],
    /// Bytes of the strings entered.
    pub(crate) entered_bytes: u64,
    /// Entries and string bytes freed by sweeps of the table alone, by
    /// minor collections and by full collections.
    pub(crate) freed: [(u64, u64); 3],
    /// Which of `freed` the running sweep counts in.
    sweeping: u8,
}

impl std::fmt::Debug for Prims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Prims({} live)", self.live)
    }
}

/// The entry of the empty string: every empty string is entered there
/// (pinned), so compiled code tests a string's truthiness by its index
/// (`raw_layout::EMPTY_STRING`).
pub(crate) const EMPTY_STRING: u32 = 0;

impl Prims {
    /// Enters the empty string at [`EMPTY_STRING`] (the first entry).
    #[cold]
    fn bootstrap(&mut self) {
        debug_assert!(self.entries.is_empty());
        let e = JsStr::from("");
        e.set_gc_index(EMPTY_STRING + 1);
        self.entries.push(Entry::Str(e));
        self.sizes.push(0);
        self.occupied.push(1);
        self.pins.push(1);
        self.live += 1;
    }

    /// The entry of the empty string.
    #[inline]
    fn empty_string(&mut self) -> PrimRef {
        if self.entries.is_empty() {
            self.bootstrap();
        }
        PrimRef(EMPTY_STRING)
    }

    fn insert(&mut self, e: Entry) -> u32 {
        if self.entries.is_empty() {
            self.bootstrap();
        }
        self.live += 1;
        self.added += 1;
        let size = match &e {
            Entry::Str(s) => u32::try_from(s.heap_bytes()).unwrap_or(u32::MAX),
            _ => 0,
        };
        if let Some(st) = &mut self.stats {
            let kind = match &e {
                Entry::Sym(_) => 1,
                Entry::Big(_) => 2,
                _ => 0,
            };
            st.entered[kind] += 1;
            st.entered_bytes += u64::from(size);
        }
        let i = if let Some(i) = self.free.pop() {
            self.entries[i as usize] = e;
            self.sizes[i as usize] = size;
            i
        } else {
            let i = u32::try_from(self.entries.len()).expect("primitive table overflow");
            self.entries.push(e);
            self.sizes.push(size);
            i
        };
        let w = (i / 64) as usize;
        if self.occupied.len() <= w {
            self.occupied.resize(w + 1, 0);
        }
        self.occupied[w] |= 1 << (i % 64);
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
        if s.is_empty() {
            return self.empty_string();
        }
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
        if s.is_empty() {
            return self.empty_string();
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

    /// The raw form of `v` for heap storage: a string, symbol or BigInt is
    /// also marked escaped (see [`Prims::escape`]).
    #[inline(always)]
    pub(crate) fn raw_heap(&mut self, v: &Value) -> RawValue {
        match RawValue::plain(v) {
            Some(r) => r,
            None => {
                let r = self.raw_prim(v);
                if let Some(p) = r.prim() {
                    self.escape(p);
                }
                r
            }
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

    /// Whether `r` (a string, symbol or BigInt reference) refers to an
    /// occupied entry of its kind (`Vm::jit_check_root`).
    pub(crate) fn is_live(&self, r: &RawValue) -> bool {
        let entry = |p: PrimRef| self.entries.get(p.0 as usize);
        match r.unpack() {
            Raw::String(p) => matches!(entry(p), Some(Entry::Str(_))),
            Raw::Symbol(p) => matches!(entry(p), Some(Entry::Sym(_))),
            Raw::BigInt(p) => matches!(entry(p), Some(Entry::Big(_))),
            _ => true,
        }
    }

    /// The value `r` stands for.
    #[inline(always)]
    pub(crate) fn val(&self, r: &RawValue) -> Value {
        match r.unpack() {
            Raw::Undefined => Value::Undefined,
            Raw::Null => Value::Null,
            Raw::Bool(b) => Value::Bool(b),
            Raw::Number(n) => Value::Number(n),
            Raw::Object(o) => Value::Object(o),
            Raw::Empty => Value::Empty,
            _ => self.val_prim(r),
        }
    }

    #[inline(never)]
    fn val_prim(&self, r: &RawValue) -> Value {
        match r.unpack() {
            Raw::String(p) => Value::String(self.str(p).clone()),
            Raw::Symbol(p) => Value::Symbol(self.sym(p).clone()),
            Raw::BigInt(p) => Value::BigInt(self.big(p).clone()),
            _ => unreachable!("plain value"),
        }
    }

    /// Live entries and how many of them are pinned (diagnostics).
    pub(crate) fn counts(&self) -> (usize, usize) {
        (
            self.live,
            self.pins.iter().map(|w| w.count_ones() as usize).sum(),
        )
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

    /// Whether enough string bytes were entered since the last sweep that
    /// the caller should reach a safepoint soon instead of at the end of
    /// its quantum (a few instructions calling built-ins that return large
    /// strings, `s = s.replace(...)`, would otherwise pile them up).
    #[inline]
    pub(crate) fn sweep_wanted(&self) -> bool {
        self.added_bytes > DUE_BYTES
    }

    /// Where compiled code reads a string entry's `JsStr` (for the JIT
    /// layout): the offset of the entries' `Vec` in the table, the size
    /// of an entry and the offset of a string entry's `JsStr` in it.
    pub(crate) fn string_entry_layout() -> (usize, usize, usize) {
        let e = Entry::Str(JsStr::from("x"));
        let at = match &e {
            Entry::Str(s) => std::ptr::from_ref(s) as usize - std::ptr::from_ref(&e) as usize,
            _ => unreachable!("a string entry"),
        };
        (
            std::mem::offset_of!(Prims, entries),
            std::mem::size_of::<Entry>(),
            at,
        )
    }

    /// The string of entry `i`, if it is one (the JIT layout check).
    pub(crate) fn entry_str(&self, i: u32) -> Option<&JsStr> {
        match self.entries.get(i as usize)? {
            Entry::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Offset of the escaped bitset (for the JIT layout).
    pub(crate) fn escaped_offset() -> usize {
        std::mem::offset_of!(Prims, escaped)
    }

    /// Records that the value of entry `p` was stored into heap storage
    /// (it is no longer referenced only from frames). The cell must have
    /// gone through the write barrier for a prim store: old cells are
    /// remembered, so the next minor collection traces them.
    #[inline]
    pub(crate) fn escape(&mut self, p: PrimRef) {
        let (w, b) = ((p.0 / 64) as usize, p.0 % 64);
        if self.escaped.len() <= w {
            self.escaped.resize(w + 1, 0);
        }
        if self.escaped[w] & (1 << b) == 0 {
            self.escaped[w] |= 1 << b;
            self.escaped_bytes += self.sizes.get(p.0 as usize).copied().unwrap_or(0) as usize;
        }
    }

    /// [`Prims::escape`] for the entry `r` refers to, if any.
    #[inline]
    pub(crate) fn escape_raw(&mut self, r: &RawValue) {
        if let Some(p) = r.prim() {
            self.escape(p);
        }
    }

    /// Whether enough string bytes escaped into heap storage since the
    /// last collection to make a minor one due (see [`MINOR_DUE_BYTES`]).
    #[inline]
    pub(crate) fn minor_due(&self) -> bool {
        self.escaped_bytes > self.minor_due_threshold()
    }

    /// Starts marking for a sweep of the table alone (no cells traced):
    /// pinned and escaped entries are kept.
    pub(crate) fn begin_mark(&mut self) {
        if let Some(st) = &mut self.stats {
            st.sweeping = 0;
        }
        self.marks.clear();
        self.marks.extend_from_slice(&self.pins);
        let n = self.entries.len().div_ceil(64);
        self.marks.resize(n.max(self.marks.len()), 0);
        for (m, e) in self.marks.iter_mut().zip(&self.escaped) {
            *m |= e;
        }
    }

    /// Starts marking for a garbage collection: pinned entries are kept,
    /// and in a minor collection the old ones. The cells' references come
    /// in [`Prims::finish_collection`].
    pub(crate) fn begin_collection(&mut self, minor: bool) {
        if let Some(st) = &mut self.stats {
            st.sweeping = if minor { 1 } else { 2 };
        }
        self.marks.clear();
        self.marks.extend_from_slice(&self.pins);
        let n = self.entries.len().div_ceil(64);
        self.marks.resize(n.max(self.marks.len()), 0);
        if minor {
            for (m, o) in self.marks.iter_mut().zip(&self.old) {
                *m |= o;
            }
        }
    }

    /// Ends the marking of a collection: `cells` holds the entries the
    /// traced cells refer to (all live cells in a full collection; the
    /// surviving young cells and the remembered old cells in a minor one,
    /// which all are old now). Frees the unmarked entries.
    pub(crate) fn finish_collection(&mut self, minor: bool, cells: &[u64]) {
        let n = self.marks.len();
        if minor {
            self.old.resize(n.max(self.old.len()), 0);
            let mut added = 0usize;
            for (w, &c) in cells.iter().enumerate().take(n) {
                let new = c & !self.old[w];
                if new != 0 {
                    added += self.bits_bytes(w, new);
                    self.old[w] |= new;
                }
            }
            self.old_added_bytes += added;
        } else {
            self.old.clear();
            self.old.extend(cells.iter().take(n).copied());
            self.old_live_bytes = 0;
            self.old_added_bytes = 0;
            let mut bytes = 0usize;
            for (w, &o) in self.old.iter().enumerate() {
                if o != 0 {
                    bytes += self.bits_bytes(w, o);
                }
            }
            self.old_live_bytes = bytes;
        }
        for (m, &c) in self.marks.iter_mut().zip(cells) {
            *m |= c;
        }
        // Pacing (see `minor_due_bytes`): escaped bytes freed now versus
        // escaped since the last collection.
        if self.escaped_bytes > MINOR_DUE_BYTES {
            let mut freed = 0usize;
            for (w, &e) in self.escaped.iter().enumerate() {
                let dead = e & !self.marks.get(w).copied().unwrap_or(0);
                if dead != 0 {
                    freed += self.bits_bytes(w, dead);
                }
            }
            let due = self.minor_due_threshold();
            self.minor_due_bytes = if freed * 2 < self.escaped_bytes {
                (due * 8).min(MINOR_DUE_BYTES_MAX)
            } else {
                (due / 2).max(MINOR_DUE_BYTES)
            };
        }
        self.escaped.clear();
        self.escaped.extend_from_slice(&self.old);
        self.escaped_bytes = 0;
        // A full collection may free millions: their values are dropped
        // between safepoints (see `dying`).
        self.sweep_deferring(!minor);
    }

    /// The current minor-collection threshold (see `minor_due_bytes`;
    /// starts at 1 MiB).
    fn minor_due_threshold(&self) -> usize {
        match self.minor_due_bytes {
            0 => MINOR_DUE_BYTES,
            n => n,
        }
    }

    /// Approximate bytes of the entries of word `w` whose bits are set in
    /// `bits`.
    fn bits_bytes(&self, w: usize, mut bits: u64) -> usize {
        let mut sum = 0;
        while bits != 0 {
            let i = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            sum += ENTRY_BYTES + self.sizes.get(i).copied().unwrap_or(0) as usize;
        }
        sum
    }

    /// Whether enough entries became old since the last full collection to
    /// make one due (only full collections free old entries).
    #[inline]
    pub(crate) fn full_due(&self) -> bool {
        self.old_added_bytes > FULL_DUE_BYTES.max(self.old_live_bytes)
    }

    /// Debug check after a verification pass (`cells`: the entries the
    /// reachable cells refer to): every one is live.
    pub(crate) fn verify(&self, cells: &[u64]) -> Vec<u32> {
        let mut bad = Vec::new();
        for (w, &c) in cells.iter().enumerate() {
            let mut bits = c;
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !matches!(
                    self.entries.get(i),
                    Some(Entry::Str(_) | Entry::Sym(_) | Entry::Big(_))
                ) {
                    bad.push(i as u32);
                }
            }
        }
        bad
    }

    /// Marks the entry `r` refers to, if any.
    #[inline]
    pub(crate) fn mark(&mut self, r: &RawValue) {
        if let Some(p) = r.prim() {
            let i = p.0 as usize;
            self.marks[i / 64] |= 1 << (i % 64);
        }
    }

    /// Frees every entry not marked since [`Prims::begin_mark`] (or
    /// [`Prims::begin_collection`]). Marked entries include every escaped
    /// one, so freed entries have no escaped / old bits.
    pub(crate) fn sweep(&mut self) {
        self.sweep_deferring(false);
    }

    /// [`Prims::sweep`]; with `defer`, the freed values go to `dying`.
    fn sweep_deferring(&mut self, defer: bool) {
        for (w, occ) in self.occupied.iter_mut().enumerate() {
            let mut dead = *occ & !self.marks.get(w).copied().unwrap_or(0);
            if dead == 0 {
                continue;
            }
            *occ &= !dead;
            if let Some(st) = &mut self.stats {
                let ctx = usize::from(st.sweeping);
                let f = &mut st.freed[ctx];
                f.0 += u64::from(dead.count_ones());
                let mut bits = dead;
                while bits != 0 {
                    let i = w * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    f.1 += u64::from(self.sizes.get(i).copied().unwrap_or(0));
                }
            }
            while dead != 0 {
                let i = w * 64 + dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let e = std::mem::replace(&mut self.entries[i], Entry::Free);
                if defer {
                    self.dying.push(e);
                }
                if !self.stress {
                    self.free.push(i as u32);
                }
                self.live -= 1;
            }
        }
        // After a peak, shrink the table (dense again: the free slots
        // are rebuilt in order; the common case reuses the free list as a
        // stack, recently freed slots first). Only when there is something
        // to cut: with a live entry at the end (a string kept from the
        // peak) every sweep would otherwise rebuild the free list from the
        // whole table, which made each sweep cost the peak's size.
        let mut last = self.entries.len();
        if self.live < last / 4 && last > MIN_DUE_ENTRIES {
            while last > 0 && matches!(self.entries[last - 1], Entry::Free) {
                last -= 1;
            }
        }
        if last < self.entries.len() {
            self.rebuilds += 1;
            self.entries.truncate(last);
            self.sizes.truncate(last);
            self.entries.shrink_to(last.max(MIN_DUE_ENTRIES));
            self.occupied.truncate(last.div_ceil(64));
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

    /// Whether values of freed entries wait for [`Prims::release_dying`].
    #[inline]
    pub(crate) fn dying(&self) -> bool {
        !self.dying.is_empty()
    }

    /// Drops values of freed entries (see `dying`) until none is left or
    /// `deadline` passed (checked every 32); `None`: all of them.
    pub(crate) fn release_dying(&mut self, deadline: Option<std::time::Instant>) {
        // A few at a time: a sweep of the table alone frees few.
        if self.dying.len() <= 32 || deadline.is_none() {
            self.dying.clear();
            self.dying.shrink_to(4096);
            return;
        }
        while !self.dying.is_empty() {
            // Strings can be large: the deadline is checked often.
            let n = self.dying.len().saturating_sub(32);
            self.dying.truncate(n);
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break;
            }
        }
        if self.dying.is_empty() {
            self.dying.shrink_to(4096);
        }
    }

    /// Enables stress mode (see the field).
    pub(crate) fn set_stress(&mut self, on: bool) {
        self.stress = on;
    }

    /// Switches the counters of `OXJS_GC_STATS=2` on or off.
    pub(crate) fn set_stats(&mut self, on: bool) {
        self.stats = on.then(Box::default);
    }

    /// The counters, if they are on.
    pub(crate) fn stats(&self) -> Option<PrimStats> {
        self.stats.as_deref().copied()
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
            + (self.escaped.capacity() + self.old.capacity() + self.occupied.capacity()) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_rebuild_the_free_list_only_when_they_cut_the_table() {
        let mut p = Prims::default();
        // A peak of strings, of which only the newest stays referenced.
        let refs: Vec<PrimRef> = (0..20_000)
            .map(|i| p.string_owned(JsStr::from(format!("peak-{i}").as_str())))
            .collect();
        let last = RawValue::String(*refs.last().unwrap());
        let sweep = |p: &mut Prims| {
            p.begin_mark();
            p.mark(&last);
            p.sweep();
        };
        sweep(&mut p);
        assert_eq!(p.counts().0, 2, "the empty string and the newest");
        // Nothing past the live entry can be cut: the table stays long, and
        // later sweeps (short-lived strings come and go) leave the free
        // list alone instead of rebuilding it from the whole table.
        let before = p.rebuilds;
        for round in 0..100 {
            for i in 0..50 {
                p.string_owned(JsStr::from(format!("tmp-{round}-{i}").as_str()));
            }
            sweep(&mut p);
        }
        assert_eq!(p.rebuilds, before);
        assert_eq!(p.counts().0, 2);
        assert_eq!(p.str(refs[refs.len() - 1]).to_rust_string(), "peak-19999");
        // Once the newest dies the table is cut back (one rebuild).
        p.begin_mark();
        p.sweep();
        assert_eq!(p.rebuilds, before + 1);
        assert!(p.entries.len() <= 1);
    }
}
