//! oxide-js: precise tracing garbage collector with a moving-ready handle/rooting API.
//!
//! # Design (decisions D-05, D-23)
//!
//! * **Handles, not pointers.** Every heap cell is addressed by a [`Handle`]:
//!   a 32-bit slot index plus a 32-bit generation. Rust code never holds a raw
//!   pointer into the heap; it asks the [`Heap`] for `&T` / `&mut T` through
//!   a handle for the duration of a borrow. Because the slot table is an
//!   indirection, a future moving/compacting collector can relocate cell
//!   payloads (or the whole table) without invalidating any handle — the
//!   embedding and VM APIs do not change when the collector does.
//! * **Precise.** Cells implement [`Trace`] and report every handle they hold
//!   to a [`Tracer`]. Marking uses an explicit gray stack, so deeply nested
//!   object graphs never recurse on the native stack.
//! * **Roots are explicit.** The collector itself has no notion of "the
//!   stack": the owner (the VM) passes its roots to [`Heap::collect`]
//!   (interpreter registers, realm intrinsics, the job queue, …) plus the
//!   contents of a [`RootStack`] (scoped handles held by native code) and
//!   [`PersistentRoots`] (long-lived embedder handles, e.g. DOM wrappers).
//! * **Generations catch stale handles.** Freeing a slot bumps its
//!   generation; using a stale handle is detected (and reported as a bug)
//!   instead of silently aliasing a newer cell. Generations never exceed
//!   [`MAX_GENERATION`] (16 bits, so that a handle fits the payload of a
//!   NaN-boxed value): a slot freed at that generation is retired (never
//!   reused) instead of wrapping around. In [`Heap::set_stress`]
//!   mode freed slots are never reused and the owner is told to collect at
//!   every safepoint, which flushes out missing roots in tests.
//! * **Non-moving mark-sweep** over the slot table with a free list. Weak
//!   containers (ephemerons) are supported by splitting a collection into
//!   [`Heap::begin_collection`], [`Collection::is_marked`]/[`Collection::mark`]
//!   fix-point iterations by the owner, and [`Collection::finish`].
//! * **Generational, without moving** (D-23). Every cell has a flag byte.
//!   Cells allocated since the last collection are *young*; a cell that
//!   survives a collection becomes *old* (sticky mark bit). A *minor*
//!   collection ([`CollectionKind::Minor`]) marks only young cells, from the
//!   roots plus the *remembered set*, and sweeps only the young cells (a
//!   list of their indices): its cost is proportional to the roots, the
//!   remembered cells and the young cells, not to the heap. A *full*
//!   collection marks and sweeps everything. The remembered set is kept by
//!   a write barrier in [`Heap::get_mut`], the only way to change a cell:
//!   the first mutable borrow of an old cell after a collection records it
//!   (a flag test and, once per cell and cycle, a push). Code that writes
//!   cells without `get_mut` (the JIT, through [`RawLayout`]) calls
//!   [`Heap::remember`] first. Cells whose handles can change behind a
//!   shared reference ([`Trace::rescan_always`]) are rescanned by every
//!   minor collection instead. Every survivor is promoted, so after any
//!   collection no young cell exists and the remembered set starts empty.
//!   Weak containers stay correct: in a minor collection old cells count as
//!   marked, and a weak container holding young keys was either allocated
//!   or mutated since the last collection, so it is traced (and reported).
//! * **External references.** Cells can report embedder-defined ids (for
//!   example DOM nodes that live outside this heap) with
//!   [`Tracer::external`]. The owner drains them with
//!   [`Collection::take_externals`], marks the cells those external objects
//!   keep alive with [`Collection::with_tracer`], and repeats until no new
//!   externals appear. This is how JS wrappers and DOM nodes share one
//!   lifetime model without reference counting. Minor collections do not
//!   trace old cells, so they keep every young cell that answers
//!   [`Trace::minor_root`] (such as wrappers of external objects).
//! * **Sweeping never visits free slots.** The flag bytes say which slots
//!   hold a cell (`ALLOC`), so a full collection's sweep reads the flags
//!   eight at a time and only touches the slots of the cells it frees:
//!   its cost follows the dead cells and the flag bytes (one per slot),
//!   not the bytes of the table. The free list is not rebuilt by the
//!   sweep either: allocation refills it lazily, scanning the flags from
//!   the lowest slot up (so the lowest free slot is still allocated first).
//! * **The slot table shrinks after a peak.** Cells never move, so the
//!   table can only give back free slots at its end. Two rules make that
//!   tail grow: a full collection rebuilds the free list so that the
//!   lowest free slot is allocated first, and after a collection the table
//!   is cut back to the highest live (or retired) slot, but never below a
//!   decaying estimate of the slots recently needed (halved at every full
//!   collection, raised to the cells live at the start of any collection)
//!   plus a quarter, and only when that releases at least a third of the
//!   table (hysteresis: a heap oscillating around a peak keeps its table).
//!   [`Heap::shrink_table`] trims down to the live cells on demand. A
//!   released slot's generation is kept per group of slots
//!   (`FLOOR_CHUNK`), so a stale handle to it never matches a cell
//!   allocated there after the table grows again.
//! * **Scattered free slots are given back too.** Free slots between live
//!   cells cannot be cut off, but their memory can be returned to the
//!   system: after a full collection, whole chunks of `DECOMMIT_CHUNK`
//!   free slots are *decommitted* (their pages discarded, see `sys`), from
//!   the top of the table down, while the table holds more slots than the
//!   demand estimate keeps (the same estimate and hysteresis as the cut).
//!   A decommitted chunk is skipped by allocation until no other free slot
//!   is left; then it is written again (every slot free, at its chunk's
//!   generation floor) before the table grows. Discarded memory reads as
//!   zeros or as what it held, and a free slot's tag is 0, so a stale
//!   handle into such a chunk still reads a free slot. When allocation had
//!   to write chunks again since the last full collection, the next full
//!   collections do not decommit (1, 3, 7, up to `DECOMMIT_WAIT_MAX` of
//!   them while that goes on; a decommit that lasts until the next full
//!   collection halves the wait): a table whose demand swings would
//!   otherwise pay the discard calls (about 30 µs per chunk on Windows)
//!   and the page faults on every cycle.
//!
//! * **A second, non-moving space for compact cells** ([`CompactSpace`],
//!   `docs/design-nursery.md` §3.3): cells of plain words, allocated by
//!   bump pointer into free runs and named by handles with
//!   [`COMPACT_BIT`] set in the index. Marking and the write barrier cover
//!   both spaces; a dead compact cell is never visited (its live bit just
//!   stays clear). The owner says how to trace a compact cell's words
//!   ([`Trace::trace_compact`]).
//!
//! The only `unsafe` code is the call that discards the pages of
//! decommitted chunks (`sys`).

#![deny(unsafe_code)]

use std::fmt;

mod compact;

pub use compact::{
    BLOCK_WORDS, CHUNK_SHIFT, CHUNK_WORDS, CLASS_WORDS, COMPACT_BIT, CompactSpace, CompactStats,
    MAX_CAPACITY, class_capacity, class_for, header,
};

/// A reference to a cell in a [`Heap`]. Copyable and stable across
/// collections (as long as the cell is reachable).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle {
    index: u32,
    generation: u32,
}

/// The largest generation a handle can have (see the module docs).
pub const MAX_GENERATION: u32 = 0xFFFE;

impl Handle {
    /// The slot index (useful as a hash key or for debugging).
    pub fn index(self) -> u32 {
        self.index
    }

    /// The slot generation.
    pub fn generation(self) -> u32 {
        self.generation
    }

    /// Whether the handle names a compact cell ([`COMPACT_BIT`]).
    #[inline(always)]
    pub fn is_compact(self) -> bool {
        self.index & COMPACT_BIT != 0
    }

    /// The first word of a compact cell (the index without
    /// [`COMPACT_BIT`]).
    #[inline(always)]
    pub fn compact_word(self) -> usize {
        (self.index & !COMPACT_BIT) as usize
    }

    /// Rebuilds a handle from [`Handle::index`] and [`Handle::generation`]
    /// (e.g. after storing it outside the heap). The handle may be stale;
    /// [`Heap::contains`] checks it.
    pub fn from_parts(index: u32, generation: u32) -> Handle {
        Handle { index, generation }
    }
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}.{}", self.index, self.generation)
    }
}

/// Implemented by heap cell types: report every [`Handle`] held.
pub trait Trace {
    /// Calls [`Tracer::mark`] for each handle this value refers to.
    fn trace(&self, tracer: &mut Tracer);

    /// Whether the handles this value reports can change without a mutable
    /// borrow of its cell ([`Heap::get_mut`]), for example because they sit
    /// behind an `Rc<RefCell<…>>` shared with code outside the heap. The
    /// write barrier cannot see such stores, so an old cell answering true
    /// is rescanned by every minor collection. Default: false.
    fn rescan_always(&self) -> bool {
        false
    }

    /// Whether a minor collection must keep this (young) cell alive whatever
    /// refers to it: cells whose reachability depends on references that
    /// minor collections do not trace, such as the wrapper of an external
    /// object that the external object refers to (see the crate docs).
    /// Default: false.
    fn minor_root(&self) -> bool {
        false
    }

    /// Whether this value, just allocated, may later answer
    /// [`Trace::minor_root`] (checked once, at allocation; minor
    /// collections only ask candidates). Default: false.
    fn minor_root_candidate(&self) -> bool {
        false
    }

    /// Asks the processor to bring in the out-of-line memory that
    /// [`Trace::trace`] will read (see [`prefetch`]), shortly before it is
    /// called during marking. Must only read the value itself. Default:
    /// nothing.
    #[inline]
    fn prefetch(&self) {}

    /// Reports the handles held by a compact cell (see [`CompactSpace`]):
    /// `words` are its words after the header (the second word, then the
    /// slots). Default: none.
    fn trace_compact(words: &[u64], tracer: &mut Tracer)
    where
        Self: Sized,
    {
        let _ = (words, tracer);
    }
}

impl Trace for Handle {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.mark(*self);
    }
}

impl<T: Trace> Trace for Option<T> {
    fn trace(&self, tracer: &mut Tracer) {
        if let Some(v) = self {
            v.trace(tracer);
        }
    }
}

impl<T: Trace> Trace for Vec<T> {
    fn trace(&self, tracer: &mut Tracer) {
        for v in self {
            v.trace(tracer);
        }
    }
}

impl<T: Trace> Trace for [T] {
    fn trace(&self, tracer: &mut Tracer) {
        for v in self {
            v.trace(tracer);
        }
    }
}

/// Cell flag: the cell survived a collection.
const OLD: u8 = 1;
/// Cell flag: the (old) cell is in the remembered set.
const REMEMBERED: u8 = 2;
/// Cell flag: marked by the collection in progress.
const MARK: u8 = 4;
/// Cell flag: the (old) cell is rescanned by every minor collection.
const STICKY: u8 = 8;
/// Slot flag: the slot holds a cell (else it is free).
const ALLOC: u8 = 16;
/// Slot flag: the (free) slot is retired at the last generation and never
/// allocated again.
const RETIRED: u8 = 32;
/// Cell flag: while incremental marking runs, an old cell not marked yet
/// (a store of it into an old cell needs the write barrier, as a store of
/// a young cell does).
const WHITE: u8 = 64;
/// Cell flag: the cell died in the last full collection and waits for the
/// lazy sweep to free its slot (it reads as gone already).
const DEAD: u8 = 128;
/// A byte of 1 in every byte of a word (flag bytes are read eight at a time).
const BYTES: u64 = 0x0101_0101_0101_0101;

/// [`Tracer::current`] while roots are traced.
const NO_CELL: Handle = Handle {
    index: u32::MAX,
    generation: 0,
};

/// The kind of a collection (see the crate docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    /// Young cells only: roots plus the remembered set are traced, young
    /// cells are swept, survivors become old.
    Minor,
    /// The whole heap.
    Full,
}

/// Collects marked handles during a collection.
#[derive(Debug)]
pub struct Tracer {
    /// Marked cells not traced yet. The handle's generation is checked when
    /// the cell is traced (the cell is read then anyway).
    gray: Vec<Handle>,
    /// The heap's cell flags (moved here for the collection).
    flags: Vec<u8>,
    /// A cell with any of these flags counts as marked: `MARK`, plus `OLD`
    /// in a minor collection.
    done: u8,
    externals: Vec<u64>,
    /// Owner-defined ids (realms, modules) referred to by marked cells,
    /// tagged by kind (see [`Tracer::refer`]), each reported once.
    referred: Vec<(u8, u32)>,
    referred_seen: [Vec<u64>; REFER_KINDS],
    /// The cell whose [`Trace::trace`] is running (index `u32::MAX` while
    /// roots are traced).
    current: Handle,
    weak: Vec<Handle>,
    /// Verification passes: stale handles that were marked.
    stale: Option<Vec<Handle>>,
    /// Marks, external references and [`Tracer::add_work`] units so far.
    work: usize,
    /// Owner-defined marks ([`Tracer::mark_aux`]): a bit per index.
    aux: Vec<u64>,
    /// Compact space: mark bits (moved here for the collection).
    cmark: Vec<u64>,
    /// Compact space: live (old) bits, read in minor collections.
    clive: Vec<u64>,
    /// Compact cells marked.
    cmarked: usize,
}

impl Default for Tracer {
    fn default() -> Self {
        Tracer {
            gray: Vec::new(),
            flags: Vec::new(),
            done: MARK,
            externals: Vec::new(),
            referred: Vec::new(),
            referred_seen: Default::default(),
            current: NO_CELL,
            weak: Vec::new(),
            stale: None,
            work: 0,
            aux: Vec::new(),
            cmark: Vec::new(),
            clive: Vec::new(),
            cmarked: 0,
        }
    }
}

/// Number of kinds of owner-defined objects [`Tracer::refer`] tracks.
pub const REFER_KINDS: usize = 2;

impl Tracer {
    /// Reports an *external* reference: an embedder-defined id (for example
    /// a DOM node) held by a marked cell. The owner drains these with
    /// [`Collection::take_externals`] and marks whatever they keep alive,
    /// iterating to a fix-point (see the crate docs).
    pub fn external(&mut self, id: u64) {
        self.work = self.work.wrapping_add(1);
        self.externals.push(id);
    }

    /// Reports that a marked cell refers to the owner-defined object
    /// `(kind, id)` (for example the realm of a function). The owner drains
    /// these with [`Collection::take_referred`] and keeps those objects
    /// (and what they hold) alive, to a fix-point. Each pair is reported
    /// once per collection.
    /// `kind` must be below [`REFER_KINDS`].
    #[inline]
    pub fn refer(&mut self, kind: u8, id: u32) {
        let seen = &mut self.referred_seen[kind as usize];
        let (w, b) = ((id / 64) as usize, id % 64);
        if seen.len() <= w {
            seen.resize(w + 1, 0);
        }
        if seen[w] & (1 << b) == 0 {
            seen[w] |= 1 << b;
            self.referred.push((kind, id));
        }
    }

    /// Reports that the cell being traced is a *weak container* (for
    /// example an ephemeron table) whose weak edges it did not mark. The
    /// owner drains these with [`Collection::take_weak_containers`], marks
    /// what the live entries keep alive (to a fix-point) and clears the dead
    /// entries once the collection is finished. Only meaningful from a
    /// cell's [`Trace::trace`]; ignored while roots are traced.
    pub fn weak_container(&mut self) {
        if self.current.index != u32::MAX {
            self.weak.push(self.current);
        }
    }

    /// Reports `units` of tracing work done outside this tracer (for
    /// example one per embedder object visited while tracing external
    /// references). The work of minor collections that does not come from
    /// tracing young cells sizes the adaptive nursery (see
    /// [`Heap::set_nursery`]).
    pub fn add_work(&mut self, units: usize) {
        self.work = self.work.saturating_add(units);
    }

    /// Sets bit `index` of the owner-defined mark set (for example the
    /// entries of a side table that marked cells refer to). The owner reads
    /// the set with [`Collection::aux_marks`].
    #[inline]
    pub fn mark_aux(&mut self, index: u32) {
        let (w, b) = ((index / 64) as usize, index % 64);
        if self.aux.len() <= w {
            self.aux.resize(w + 1, 0);
        }
        self.aux[w] |= 1 << b;
    }

    /// How many cells are marked and not traced yet and how many external
    /// references are reported and not drained yet (positions in what an
    /// [`EdgeScanner::scan`] returns, for diagnostics).
    pub fn pending(&self) -> (usize, usize) {
        (self.gray.len(), self.externals.len())
    }

    /// Whether this is a minor collection (old cells are not traced).
    pub fn is_minor(&self) -> bool {
        self.done & OLD != 0
    }

    /// Marks `handle` as reachable. Stale handles are ignored (a stale
    /// handle whose slot holds a newer cell keeps that cell alive for this
    /// collection: a precise collector never sees one unless a cell kept a
    /// handle it should have dropped).
    #[inline]
    pub fn mark(&mut self, handle: Handle) {
        self.work = self.work.wrapping_add(1);
        if handle.index & COMPACT_BIT != 0 {
            self.mark_compact(handle);
        } else if let Some(f) = self.flags.get_mut(handle.index as usize)
            && *f & self.done == 0
        {
            *f = (*f | MARK) & !WHITE;
            self.gray.push(handle);
        }
    }

    /// [`Tracer::mark`] of a compact cell: its mark bit (in a minor
    /// collection an old cell counts as marked). A handle past the space
    /// is ignored.
    #[inline]
    fn mark_compact(&mut self, handle: Handle) {
        let w = handle.compact_word();
        let (i, b) = (w >> 6, 1u64 << (w & 63));
        if self.done & OLD != 0 && self.clive.get(i).is_some_and(|x| x & b != 0) {
            return;
        }
        if let Some(m) = self.cmark.get_mut(i)
            && *m & b == 0
        {
            *m |= b;
            self.cmarked += 1;
            self.gray.push(handle);
        }
    }

    fn is_marked(&self, index: u32) -> bool {
        if index & COMPACT_BIT != 0 {
            let w = (index & !COMPACT_BIT) as usize;
            let (i, b) = (w >> 6, 1u64 << (w & 63));
            return (self.done & OLD != 0 && self.clive.get(i).is_some_and(|x| x & b != 0))
                || self.cmark.get(i).is_some_and(|x| x & b != 0);
        }
        self.flags
            .get(index as usize)
            .is_some_and(|f| f & self.done != 0)
    }
}

/// What one [`EdgeScanner::scan`] reported.
#[derive(Debug, Default)]
pub struct Edges {
    /// The handles marked (each once).
    pub cells: Vec<Handle>,
    /// The external references reported ([`Tracer::external`]).
    pub externals: Vec<u64>,
    /// The owner-defined objects referred to ([`Tracer::refer`]).
    pub referred: Vec<(u8, u32)>,
    /// Whether the traced cell called [`Tracer::weak_container`].
    pub weak: bool,
}

/// Lists what single cells or root sets refer to, outside any collection,
/// for diagnostics (retaining paths, see the owner's tools): a [`Tracer`]
/// that marks nothing in the heap.
#[derive(Debug)]
pub struct EdgeScanner {
    tracer: Tracer,
}

impl EdgeScanner {
    /// A scanner for a heap of `slots` cell slots ([`Heap::slot_count`]).
    pub fn new(slots: usize) -> EdgeScanner {
        EdgeScanner::with_compact(slots, 0)
    }

    /// A scanner for a heap of `slots` cell slots and `words` compact
    /// words ([`CompactSpace::words_len`]).
    pub fn with_compact(slots: usize, words: usize) -> EdgeScanner {
        EdgeScanner {
            tracer: Tracer {
                flags: vec![0; slots],
                cmark: vec![0; words.div_ceil(64)],
                ..Tracer::default()
            },
        }
    }

    /// Runs `trace` (the [`Trace::trace`] of the cell `cell`, or the
    /// marking of a root set with `None`) and returns what it reported.
    pub fn scan(&mut self, cell: Option<Handle>, trace: impl FnOnce(&mut Tracer)) -> Edges {
        let t = &mut self.tracer;
        t.current = cell.unwrap_or(NO_CELL);
        trace(t);
        t.current = NO_CELL;
        let cells = std::mem::take(&mut t.gray);
        for h in &cells {
            if h.is_compact() {
                let w = h.compact_word();
                t.cmark[w >> 6] &= !(1 << (w & 63));
            } else {
                t.flags[h.index as usize] = 0;
            }
        }
        for seen in &mut t.referred_seen {
            seen.clear();
        }
        Edges {
            cells,
            externals: std::mem::take(&mut t.externals),
            referred: std::mem::take(&mut t.referred),
            weak: !std::mem::take(&mut t.weak).is_empty(),
        }
    }
}

/// A heap slot. The layout is defined (`repr(C, u32)`: a `u32` tag at
/// offset 0, then the variant's fields), so that code generated at run
/// time can read cells (see [`Heap::raw_layout`]).
///
/// A free slot's tag is 0, so that memory given back to the system (which
/// reads as zeros afterwards, see `sys`) holds free slots.
#[repr(C, u32)]
enum Slot<T> {
    Free { generation: u32 } = 0,
    Occupied { generation: u32, value: T } = 1,
}

/// Where a [`Heap`]'s cells are in memory, for code that reads them
/// directly (the oxide-js baseline JIT). Cell `i` starts at
/// `base + i * stride`, where `base` is the `usize` stored at offset
/// `base_offset` of the heap (it changes when the heap grows, so it must
/// be re-read after anything that may allocate). A cell is live with
/// generation `g` iff its `u32` at `tag_offset` is `occupied` and its
/// `u32` at `generation_offset` is `g`; its value is at `value_offset`.
///
/// Code that stores into a cell directly must honor the write barrier:
/// the flag byte of cell `i` is at `flags + i`, where `flags` is the
/// `usize` at offset `flags_offset` of the heap (re-read like `base`), and
/// if `flag & barrier_mask == barrier_value` and the stored handle is young
/// or not marked yet by an incremental marking in progress (its flag `f`
/// has `f & young_mask != old_flag`), the cell must be passed to
/// [`Heap::remember`] before (or instead of) the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawLayout {
    /// Offset of the cell array's address (a `usize`) within the heap.
    pub base_offset: usize,
    /// Size of a cell slot in bytes.
    pub stride: usize,
    /// Offset of a slot's tag (`u32`).
    pub tag_offset: usize,
    /// The tag of an occupied slot.
    pub occupied: u32,
    /// Offset of a slot's generation (`u32`).
    pub generation_offset: usize,
    /// Offset of an occupied slot's value.
    pub value_offset: usize,
    /// Offset of the flag array's address (a `usize`) within the heap.
    pub flags_offset: usize,
    /// Offset of the number of slots (a `usize`) within the heap: every
    /// live handle's index is below it (re-read like `base`: the table
    /// grows when cells are allocated and may shrink when the heap is
    /// collected).
    pub len_offset: usize,
    /// Mask of the flag bits the write barrier tests.
    pub barrier_mask: u8,
    /// The masked flag value of a cell that needs the write barrier.
    pub barrier_value: u8,
    /// The flag bit of old cells: storing a cell whose flag `f` has
    /// `f & young_mask == old_flag` (old, and marked if an incremental
    /// marking is in progress) never needs the barrier.
    pub old_flag: u8,
    /// See `old_flag`.
    pub young_mask: u8,
    /// Offset within the heap of the compact space's chunk table address
    /// (a `usize`; see [`CompactSpace::table_offsets`]).
    pub compact_table_offset: usize,
    /// Offset within the heap of the chunk table's length (a `usize`).
    pub compact_len_offset: usize,
}

/// Statistics about the heap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Times the slot table was cut back (see the crate docs).
    pub table_trims: usize,
    /// Slots released by those cuts, in all.
    pub slots_released: usize,
    /// The largest number of slots the table ever had.
    pub slots_peak: usize,
    /// Live (allocated, not yet swept) cells.
    pub live: usize,
    /// Cells allocated since the last collection.
    pub allocated_since_gc: usize,
    /// Cells allocated since the last full collection.
    pub allocated_since_full: usize,
    /// Number of completed collections (minor and full).
    pub collections: usize,
    /// Number of completed minor collections.
    pub minor_collections: usize,
    /// Number of completed full collections.
    pub full_collections: usize,
    /// Cells freed by the last collection.
    pub last_freed: usize,
    /// Cells promoted (young survivors) by the last collection.
    pub last_promoted: usize,
    /// Old cells in the remembered set now.
    pub remembered: usize,
    /// Old cells (survivors of a collection) now; with generational
    /// collection off, the cells that survived the last collection.
    pub old: usize,
    /// Live cells after the last full collection.
    pub live_after_full: usize,
    /// Free slots in decommitted chunks now (their memory is given back to
    /// the system; see the crate docs).
    pub slots_decommitted: usize,
    /// Chunks decommitted so far, in all.
    pub chunks_decommitted: usize,
    /// Decommitted chunks written again by allocation so far, in all.
    pub chunks_recommitted: usize,
    /// Nanoseconds the last collection spent cutting the table's tail
    /// (part of `last_table_ns`).
    pub last_trim_ns: u64,
    /// Nanoseconds the last collection spent cutting and decommitting the
    /// table (part of its sweep).
    pub last_table_ns: u64,
    /// What the last stop-the-world collection started from, for
    /// diagnostics: the young cells, the remembered cells, the sticky
    /// cells and the young cells checked for being roots
    /// ([`Trace::minor_root`]).
    pub last_scan: [usize; 4],
    /// The work of the last collection that did not come from tracing the
    /// cells found reachable (see `Collection::root_work`).
    pub last_root_work: usize,
}

/// A garbage-collected heap of `T` cells.
pub struct Heap<T> {
    slots: Vec<Slot<T>>,
    /// The address of `slots`' buffer (see [`RawLayout`]).
    base: usize,
    /// One flag byte per slot (`OLD`, `REMEMBERED`, `MARK`, `STICKY`).
    flags: Vec<u8>,
    /// The address of `flags`' buffer (see [`RawLayout`]).
    flags_base: usize,
    /// `slots.len()` (see [`RawLayout`]).
    len: usize,
    /// Generation floors of released slots: a slot created at index `i`
    /// starts at generation `floors[i / FLOOR_CHUNK]` (see the crate docs).
    floors: Vec<u32>,
    /// Slots recently needed: the cells live at the start of a collection,
    /// decaying by half at every full collection (see the crate docs).
    slot_demand: usize,
    /// Free slots to allocate, the lowest last. Not every free slot is
    /// here: since the last full collection only the slots below `scan`
    /// were looked at (see [`Heap::refill`]).
    free: Vec<u32>,
    /// Slots below this index were scanned for `free` since the last full
    /// collection (every cell allocated since then is below it).
    scan: usize,
    /// Decommitted chunks (see the crate docs): a bit per `DECOMMIT_CHUNK`
    /// slots.
    decommitted: Vec<u64>,
    /// Chunks allocation wrote again since the last full collection.
    recommitted: usize,
    /// Full collections that skip decommitting after allocation wrote
    /// chunks again (doubling up to `DECOMMIT_WAIT_MAX` while it goes on),
    /// and how many are left to skip.
    decommit_wait: u32,
    decommit_skip: u32,
    /// The last full collection decommitted chunks.
    decommitted_last: bool,
    /// Indices of the cells allocated since the last collection.
    young: Vec<u32>,
    /// Old cells mutably borrowed since the last collection.
    remembered: Vec<u32>,
    /// Young cells that may be minor roots ([`Trace::minor_root_candidate`]).
    young_roots: Vec<u32>,
    /// Old cells rescanned by every minor collection.
    sticky: Vec<u32>,
    stats: HeapStats,
    /// Non-generational: allocations that trigger a collection.
    threshold: usize,
    /// Generational: young cells that trigger a minor collection.
    nursery: usize,
    /// A fixed nursery size (see [`Heap::set_nursery`]).
    fixed_nursery: Option<usize>,
    /// Generational: old cells that make the next collection a full one.
    old_limit: usize,
    /// Generational: the last collection promoted most young cells, so the
    /// next one is full (see [`Collection::finish`]).
    full_pacing: bool,
    /// Generational: the root work of the last minor collection.
    minor_work: usize,
    /// Generational: cells promoted by minor collections since the last
    /// full collection.
    promoted_since_full: usize,
    /// Generational: factor of the adaptive nursery, raised while full
    /// collections find that most promoted cells died soon after their
    /// promotion (see [`Collection::finish`]).
    nursery_boost: usize,
    /// A minor collection is due once this many young cells were
    /// allocated, whatever the nursery (see [`Heap::set_young_cap`]).
    young_cap: usize,
    generational: bool,
    stress: bool,
    limit: Option<usize>,
    /// Verification mode: the cells freed by the last minor collection
    /// (or declared dead by the last full one).
    minor_freed: Option<Vec<Handle>>,
    /// The compact space.
    compact: CompactSpace,
    /// The incremental marking in progress (see [`Heap::start_marking`]).
    inc: Option<Box<IncMark>>,
    /// Whether `inc` is set (read by allocation).
    marking: bool,
    /// Cells allocated while marking runs: marked, traced by the next
    /// slice (allocated gray).
    inc_new: Vec<Handle>,
    /// The lazy sweep of the last full collection, while it runs (see
    /// [`Collection::finish_lazily`]).
    lazy: Option<LazySweep>,
    /// Whether `lazy` is set (read by [`Heap::contains`] and
    /// [`Heap::try_get`]: a cell waiting for it is dead).
    sweeping: bool,
    /// Values of the cells that allocation swept (see [`Heap::take_swept`]).
    swept: Vec<T>,
}

/// An incremental marking in progress: the tracer between slices (its
/// flags and compact bitmaps are back in the heap).
struct IncMark {
    tracer: Tracer,
    /// The young cells when marking started (they became old then): which
    /// of them survive says whether the next collection paces like a full
    /// one.
    start_young: Vec<u32>,
    /// `allocated_since_gc` when marking started.
    allocated: usize,
    /// Cells the steps traced.
    traced: usize,
    /// Cells allocated since the last step allocation ran, its steps and
    /// their time (see `Heap::marking_debt`).
    debt: usize,
    debt_steps: usize,
    debt_ns: u64,
}

/// The lazy sweep of a full collection: slots `at..end` may still hold
/// dead cells (`DEAD`).
struct LazySweep {
    at: usize,
    end: usize,
    /// Live cells at the start of the collection (for the table's demand
    /// estimate, applied once the sweep is done).
    need: usize,
}

impl<T> fmt::Debug for Heap<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heap")
            .field("slots", &self.slots.len())
            .field("stats", &self.stats)
            .field("generational", &self.generational)
            .field("stress", &self.stress)
            .finish()
    }
}

impl<T: Trace> Default for Heap<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Error returned by [`Heap::try_alloc`] when the configured cell limit is
/// reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapLimitExceeded;

impl fmt::Display for HeapLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("heap limit exceeded")
    }
}

impl std::error::Error for HeapLimitExceeded {}

/// Allocations before the first collection; minimum of every threshold.
const INITIAL_THRESHOLD: usize = 64 * 1024;
/// Bounds of the nursery (young cells that trigger a minor collection).
/// The lower bound keeps the young cells (and the buffers they own) of a
/// cycle small enough to stay in the processor's caches between their
/// allocation and their sweep: with most cells dying young, sweeping a
/// nursery that no longer fits costs a cache miss or two per dead cell,
/// which dominated allocation-heavy programs with 64 Ki-cell nurseries.
const NURSERY_MIN: usize = 8 * 1024;
const NURSERY_MAX: usize = 256 * 1024;
/// The adaptive nursery is at least this many times the work of the last
/// minor collection that does not come from tracing young cells (marks of
/// roots and from the remembered set, the embedder's external references
/// and reported work, see [`Tracer::add_work`]), so that this work stays
/// small per allocated cell.
const NURSERY_WORK_FACTOR: usize = 4;
/// Upper bound of the factor for premature promotion (see
/// `Heap::nursery_boost`): with it the smallest nursery reaches the largest.
const NURSERY_BOOST_MAX: usize = NURSERY_MAX / NURSERY_MIN;
/// Old cells below which no full collection is started by the heap (old
/// garbage up to this much is left for later, as the full collector left
/// up to twice the live heap).
const OLD_LIMIT_MIN: usize = 256 * 1024;
/// The slot table is never cut below this many slots.
const TABLE_MIN: usize = 2 * NURSERY_MIN;
/// A cut releases at least this many slots.
const TRIM_MIN: usize = 4 * 1024;
/// Slots per generation floor of released slots (see `Heap::floors`).
const FLOOR_CHUNK: usize = 64;
/// Slots per decommitted chunk (see the crate docs): a multiple of
/// `FLOOR_CHUNK`; 256 cells of the VM (144 bytes) are nine 4 KiB pages.
const DECOMMIT_CHUNK: usize = 256;
/// The end of a lazy sweep decommits free chunks only in a table of up to
/// this many slots: in a larger one, giving the pages back took up to
/// 15 ms (`Heap::shrink_table` does it, for an idle owner).
const LAZY_DECOMMIT_MAX: usize = 512 * 1024;
/// Decommitting at the end of a lazy sweep stops after about this long.
const DECOMMIT_STEP: std::time::Duration = std::time::Duration::from_millis(2);
/// While an incremental marking runs, allocation runs a step every this
/// many cells (see `Heap::marking_debt`), tracing up to `MARK_ALLOC_WORK`.
const MARK_ALLOC_STEP: usize = 8 * 1024;
const MARK_ALLOC_WORK: usize = 4 * MARK_ALLOC_STEP;
/// The end of a lazy sweep cuts the slot table only up to this many slots
/// (the cut copies it: about 3 ms for this many).
/// Slots below which the table doubles when it grows (see
/// `Heap::push_slot`).
const SMALL_TABLE: usize = 1 << 16;

const LAZY_CUT_MAX: usize = 128 * 1024;
/// An incremental marking step traces the remembered cells again when at
/// least this many are (see `Collection::preclean`); the marking ends
/// once fewer are and no cell is gray.
const PRECLEAN_MIN: usize = 1024;
/// Values of swept cells allocation keeps for the owner, at most (see
/// [`Heap::take_swept`]): past it, allocation scans and grows the table as
/// it does without a lazy sweep.
const SWEPT_MAX: usize = 8192;
/// Allocation refills the free list with at least this many slots per scan
/// (when that many are free).
const REFILL_MIN: usize = 256;
/// Most full collections in a row that skip decommitting (see
/// `Heap::after_collection`).
const DECOMMIT_WAIT_MAX: u32 = 15;

impl<T: Trace> Heap<T> {
    /// Creates an empty heap (generational; see [`Heap::set_generational`]).
    pub fn new() -> Self {
        let slots = Vec::new();
        let flags = Vec::new();
        Heap {
            base: slots.as_ptr() as usize,
            slots,
            flags_base: flags.as_ptr() as usize,
            flags,
            len: 0,
            floors: Vec::new(),
            slot_demand: 0,
            free: Vec::new(),
            scan: 0,
            decommitted: Vec::new(),
            recommitted: 0,
            decommit_wait: 0,
            decommit_skip: 0,
            decommitted_last: false,
            young: Vec::new(),
            remembered: Vec::new(),
            young_roots: Vec::new(),
            sticky: Vec::new(),
            stats: HeapStats::default(),
            threshold: INITIAL_THRESHOLD,
            nursery: NURSERY_MIN,
            fixed_nursery: None,
            old_limit: OLD_LIMIT_MIN,
            full_pacing: false,
            minor_work: 0,
            promoted_since_full: 0,
            nursery_boost: 1,
            young_cap: usize::MAX,
            generational: true,
            stress: false,
            limit: None,
            minor_freed: None,
            compact: CompactSpace::new(),
            inc: None,
            marking: false,
            inc_new: Vec::new(),
            lazy: None,
            sweeping: false,
            swept: Vec::new(),
        }
    }

    /// Enables or disables generational collection. Disabled, every
    /// collection is full and the write barrier never records anything
    /// (the classic mark-sweep collector).
    pub fn set_generational(&mut self, on: bool) {
        if on == self.generational {
            return;
        }
        self.generational = on;
        self.young.clear();
        self.remembered.clear();
        self.young_roots.clear();
        self.sticky.clear();
        for f in &mut self.flags {
            // Enabling: the existing cells count as old (a full collection
            // reclaims the dead ones). Disabling: no cell is old.
            *f = match *f & ALLOC {
                0 => *f & RETIRED,
                _ if on => ALLOC | OLD,
                _ => ALLOC,
            };
        }
        if on {
            // Old cells holding hidden handles must be found again.
            for (i, slot) in self.slots.iter().enumerate() {
                if let Slot::Occupied { value, .. } = slot
                    && value.rescan_always()
                {
                    self.flags[i] |= STICKY;
                    self.sticky.push(i as u32);
                }
            }
        }
    }

    /// Whether generational collection is enabled.
    pub fn generational(&self) -> bool {
        self.generational
    }

    /// Enables or disables stress mode: freed slots are never reused (so a
    /// stale handle is always detected) and [`Heap::should_collect`] is
    /// always true (generational heaps alternate three minor collections
    /// and a full one).
    pub fn set_stress(&mut self, stress: bool) {
        self.stress = stress;
        self.compact
            .set_poison(stress || self.minor_freed.is_some());
        self.compact.set_no_reuse(stress);
    }

    /// Whether stress mode is enabled.
    pub fn stress(&self) -> bool {
        self.stress
    }

    /// Fixes the number of young cells that triggers a minor collection
    /// (`None`: adaptive; between 8 Ki and 256 Ki cells: four times the
    /// root work of the last minor collection plus twice its survivors, but
    /// no more than the live heap, and up to 32 times that while full
    /// collections find most recently promoted cells dead; or twice the
    /// live heap while most young cells survive).
    /// Small nurseries make minor collections frequent, for tests.
    pub fn set_nursery(&mut self, cells: Option<usize>) {
        self.fixed_nursery = cells.map(|n| n.max(1));
        self.nursery = self.fixed_nursery.unwrap_or(NURSERY_MIN);
    }

    /// Bounds the young generation (`None`: no bound, the default): a
    /// minor collection is due once `cells` young cells were allocated,
    /// even while the nursery is larger (twice the live heap while most
    /// young cells survive, see `full_pacing`), so that its pause, which
    /// grows with the young cells that survive, stays short. For owners
    /// whose full collections are incremental (their pause does not grow
    /// with the heap).
    pub fn set_young_cap(&mut self, cells: Option<usize>) {
        self.young_cap = cells.map_or(usize::MAX, |n| n.max(NURSERY_MIN));
    }

    /// Enables or disables verification: minor collections record the
    /// cells they free, so that [`Heap::begin_verification`] can tell
    /// whether one of them was still reachable.
    pub fn set_verify(&mut self, on: bool) {
        self.minor_freed = on.then(Vec::new);
        self.compact.set_poison(on || self.stress);
    }

    /// The compact space.
    #[inline(always)]
    pub fn compact(&self) -> &CompactSpace {
        &self.compact
    }

    /// The compact space, mutably (stores of references into a compact
    /// cell must use [`CompactSpace::barrier`]).
    #[inline(always)]
    pub fn compact_mut(&mut self) -> &mut CompactSpace {
        &mut self.compact
    }

    /// Sets a maximum number of live cells (`None` = unlimited).
    pub fn set_limit(&mut self, limit: Option<usize>) {
        self.limit = limit;
    }

    /// Heap statistics.
    pub fn stats(&self) -> HeapStats {
        HeapStats {
            remembered: self.remembered.len(),
            old: if self.generational {
                self.stats.live - self.young.len()
            } else {
                self.stats.live - self.stats.allocated_since_gc
            },
            ..self.stats
        }
    }

    /// The live cells, in slot order (for memory reports and diagnostics).
    pub fn cells(&self) -> impl Iterator<Item = (Handle, &T)> {
        self.slots.iter().enumerate().filter_map(|(i, s)| match s {
            Slot::Occupied { .. } if self.lazily_dead(i as u32) => None,
            Slot::Occupied { generation, value } => Some((
                Handle {
                    index: i as u32,
                    generation: *generation,
                },
                value,
            )),
            Slot::Free { .. } => None,
        })
    }

    /// The groups of 64 slots that hold the cells allocated since the last
    /// collection: how spread out the young cells are (for
    /// `OXJS_GC_TRACE`; `docs/design-jsir.md` §14.34). Sorts a copy of the
    /// young list.
    pub fn young_groups(&self) -> usize {
        let mut g: Vec<u32> = self.young.iter().map(|&i| i / 64).collect();
        g.sort_unstable();
        g.dedup();
        g.len()
    }

    /// Number of slots (live and free) in the slot table.
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Makes room for `slots` slots in the table at once, so that the next
    /// allocations up to that count do not grow it step by step (the table
    /// grows by a quarter, at least 1 Ki slots, each step a reallocation
    /// and a copy of the whole table). Embedders call it before work known
    /// to allocate that many cells, such as setting up a realm. Nothing
    /// changes when the table already has the room; the capacity reserved
    /// is memory the table keeps, like the capacity of any growth step.
    pub fn reserve(&mut self, slots: usize) {
        let more = slots.saturating_sub(self.slots.len());
        if self.slots.capacity() - self.slots.len() >= more {
            return;
        }
        self.slots.reserve_exact(more);
        self.flags
            .reserve_exact(self.slots.capacity() - self.flags.len());
        self.table_moved();
    }

    /// One past the highest slot the table cannot release: the last live
    /// cell or retired slot (0 for an empty heap). The table may be cut
    /// back to it ([`Heap::shrink_table`]).
    pub fn occupied_end(&self) -> usize {
        self.flags
            .iter()
            .rposition(|f| f & (ALLOC | RETIRED) != 0)
            .map_or(0, |i| i + 1)
    }

    /// Bytes of the slot table in whole pages of `page` bytes that hold
    /// only free slots: what returning fully free pages to the system
    /// would release (for statistics: the table cannot do that today, see
    /// the crate docs). Walks the whole table.
    pub fn free_page_bytes(&self, page: usize) -> usize {
        let stride = std::mem::size_of::<Slot<T>>();
        if page == 0 || stride == 0 {
            return 0;
        }
        let whole = |a: usize, b: usize| {
            let (start, end) = (
                (self.base + a * stride).next_multiple_of(page),
                (self.base + b * stride) / page * page,
            );
            end.saturating_sub(start)
        };
        let mut total = 0;
        let mut run = None;
        for (i, s) in self.slots.iter().enumerate() {
            match (s, run) {
                (Slot::Free { .. }, None) => run = Some(i),
                (Slot::Occupied { .. }, Some(a)) => {
                    total += whole(a, i);
                    run = None;
                }
                _ => {}
            }
        }
        if let Some(a) = run {
            total += whole(a, self.slots.len());
        }
        total
    }

    /// Cuts the slot table back to the live cells now, whatever the recent
    /// demand (for an embedder that knows the heap will stay small, such
    /// as a page that went idle or hidden; see the crate docs), and
    /// decommits the chunks of free slots below. Does not collect: call it
    /// after a full collection. Returns the slots released (cut or
    /// decommitted).
    pub fn shrink_table(&mut self) -> usize {
        if self.stress {
            return 0;
        }
        self.slot_demand = self.stats.live;
        let cut = self.trim_to(TABLE_MIN, true);
        cut + self.decommit_to(self.stats.live.max(TABLE_MIN), true)
    }

    /// Updates the demand estimate after a collection that started with
    /// `need` live cells and cuts the table back if it is well above it;
    /// after a full collection, also decommits chunks of free slots down to
    /// it (see the crate docs).
    fn after_collection(&mut self, kind: CollectionKind, need: usize) {
        self.after_collection_by(kind, need, true);
    }

    /// [`Heap::after_collection`]; without `cut`, the table is not cut
    /// (cutting reallocates it: tens of milliseconds for a table of a
    /// few million slots), its free chunks are only decommitted.
    fn after_collection_by(&mut self, kind: CollectionKind, need: usize, cut: bool) {
        // At a safepoint (no cut), decommitting is bounded too.
        let until = (!cut).then(|| std::time::Instant::now() + DECOMMIT_STEP);
        let decommit = cut || self.slots.len() <= LAZY_DECOMMIT_MAX;
        if self.stress {
            return;
        }
        self.slot_demand = match kind {
            CollectionKind::Full => need.max(self.slot_demand / 2),
            CollectionKind::Minor => need.max(self.slot_demand),
        };
        let keep = self
            .slot_demand
            .saturating_add(self.slot_demand / 4)
            .max(TABLE_MIN);
        let t = std::time::Instant::now();
        if cut {
            self.trim_to(keep, false);
        }
        self.stats.last_trim_ns = t.elapsed().as_nanos() as u64;
        if kind == CollectionKind::Full {
            // Chunks written again since the last full collection: the
            // table's demand swings, and decommitting now would only make
            // allocation write them again (each round trip costs a discard
            // call and the page faults). Wait for longer each time.
            // A decommit that allocation did not undo before this
            // collection halves the wait.
            if self.recommitted > 0 {
                self.decommit_wait = (self.decommit_wait * 2 + 1).min(DECOMMIT_WAIT_MAX);
                self.decommit_skip = self.decommit_wait;
            } else if self.decommitted_last {
                self.decommit_wait /= 2;
            }
            self.recommitted = 0;
            self.decommitted_last = false;
            if self.decommit_skip > 0 {
                self.decommit_skip -= 1;
            } else {
                self.decommitted_last = decommit && self.decommit_until(keep, false, until) > 0;
            }
        }
    }

    /// Releases the free slots past `keep` and past the last live or
    /// retired slot, unless fewer than `TRIM_MIN` slots or (without
    /// `force`) less than a third of the table would go. Returns the slots
    /// released.
    fn trim_to(&mut self, keep: usize, force: bool) -> usize {
        let len = self.slots.len();
        if len <= keep || (!force && len - keep < len / 3) || len - keep < TRIM_MIN {
            return 0;
        }
        // The free tail, scanned from the end in the flags.
        let mut end = len;
        while end > keep && self.flags[end - 1] & (ALLOC | RETIRED) == 0 {
            end -= 1;
        }
        if len - end < TRIM_MIN {
            return 0;
        }
        // A decommitted chunk that the cut splits is written again (its
        // slots below the cut stay).
        let c = end / DECOMMIT_CHUNK;
        if !end.is_multiple_of(DECOMMIT_CHUNK) && self.is_decommitted(c) {
            self.recommit(c);
        }
        let chunks = len.div_ceil(FLOOR_CHUNK);
        if self.floors.len() < chunks {
            self.floors.resize(chunks, 0);
        }
        // (Slots of decommitted chunks read as generation 0 or their own;
        // their floors are already set.)
        for (i, s) in self.slots[end..].iter().enumerate() {
            if let Slot::Free { generation } = s {
                let f = &mut self.floors[(end + i) / FLOOR_CHUNK];
                *f = (*f).max(*generation);
            }
        }
        for c in end.div_ceil(DECOMMIT_CHUNK)..len.div_ceil(DECOMMIT_CHUNK) {
            if self.is_decommitted(c) {
                self.decommitted[c / 64] &= !(1 << (c % 64));
                self.stats.slots_decommitted -= DECOMMIT_CHUNK;
            }
        }
        self.decommitted
            .truncate(end.div_ceil(DECOMMIT_CHUNK).div_ceil(64));
        self.free.retain(|&i| (i as usize) < end);
        self.scan = self.scan.min(end);
        self.slots.truncate(end);
        self.slots.shrink_to(end);
        self.flags.truncate(end);
        self.flags.shrink_to(end);
        self.free.shrink_to(end);
        self.young.shrink_to(end);
        self.remembered.shrink_to(end);
        self.table_moved();
        self.len = end;
        self.stats.table_trims += 1;
        self.stats.slots_released += len - end;
        len - end
    }

    /// After the slot table's buffer may have moved: publishes the
    /// addresses (see [`RawLayout`]) and discards the decommitted chunks
    /// again (a reallocation copies their pages, which makes them resident).
    fn table_moved(&mut self) {
        let base = self.slots.as_ptr() as usize;
        let moved = base != self.base;
        self.base = base;
        self.flags_base = self.flags.as_ptr() as usize;
        if moved && self.stats.slots_decommitted > 0 {
            let chunks = self.slots.len() / DECOMMIT_CHUNK;
            let mut c = 0;
            while c < chunks {
                if !self.is_decommitted(c) {
                    c += 1;
                    continue;
                }
                let a = c;
                while c < chunks && self.is_decommitted(c) {
                    c += 1;
                }
                self.discard(a * DECOMMIT_CHUNK, c * DECOMMIT_CHUNK);
            }
        }
    }

    /// Whether chunk `c` (of `DECOMMIT_CHUNK` slots) is decommitted.
    #[inline]
    fn is_decommitted(&self, c: usize) -> bool {
        self.decommitted
            .get(c / 64)
            .is_some_and(|w| w & (1 << (c % 64)) != 0)
    }

    /// Decommits chunks of free slots, from the top of the table down,
    /// while more than `keep` slots are committed, unless (without
    /// `force`) that would release fewer than `TRIM_MIN` slots or less
    /// than a third of the committed ones. Returns the slots decommitted.
    fn decommit_to(&mut self, keep: usize, force: bool) -> usize {
        self.decommit_until(keep, force, None)
    }

    /// [`Heap::decommit_to`], stopping once `until` passed (the next
    /// collections decommit the rest).
    fn decommit_until(
        &mut self,
        keep: usize,
        force: bool,
        until: Option<std::time::Instant>,
    ) -> usize {
        let len = self.slots.len();
        let committed = len - self.stats.slots_decommitted;
        if committed <= keep
            || committed - keep < TRIM_MIN
            || (!force && committed - keep < committed / 3)
        {
            return 0;
        }
        let stride = std::mem::size_of::<Slot<T>>();
        if stride * DECOMMIT_CHUNK < 2 * sys::PAGE {
            // Chunks this small hold no whole page to give back.
            return 0;
        }
        let mut over = committed - keep;
        let chunks = len / DECOMMIT_CHUNK;
        self.decommitted
            .resize(chunks.div_ceil(64).max(self.decommitted.len()), 0);
        let floors = len.div_ceil(FLOOR_CHUNK);
        if self.floors.len() < floors {
            self.floors.resize(floors, 0);
        }
        let empty = |flags: &[u8]| {
            let (words, rest) = flags.as_chunks::<8>();
            words.iter().all(|&w| u64::from_le_bytes(w) == 0) && rest.iter().all(|&f| f == 0)
        };
        let mut done = 0;
        // Runs of chunks [a, b) to discard, from the top down.
        let mut run_end = None;
        let mut c = chunks;
        while c > 0 && over >= DECOMMIT_CHUNK {
            c -= 1;
            let range = c * DECOMMIT_CHUNK..(c + 1) * DECOMMIT_CHUNK;
            let take = !self.is_decommitted(c) && empty(&self.flags[range.clone()]);
            if take {
                // The chunk's generations go to its floors: its slots will
                // read as generation 0 (or their own) from now on.
                for i in range {
                    if let Slot::Free { generation } = &self.slots[i] {
                        let f = &mut self.floors[i / FLOOR_CHUNK];
                        *f = (*f).max(*generation);
                    }
                }
                self.decommitted[c / 64] |= 1 << (c % 64);
                over -= DECOMMIT_CHUNK;
                done += DECOMMIT_CHUNK;
                run_end.get_or_insert(c + 1);
                if (done / DECOMMIT_CHUNK).is_multiple_of(16)
                    && until.is_some_and(|u| std::time::Instant::now() >= u)
                {
                    break;
                }
            } else if let Some(b) = run_end.take() {
                self.discard((c + 1) * DECOMMIT_CHUNK, b * DECOMMIT_CHUNK);
            }
        }
        if let Some(b) = run_end {
            self.discard(c * DECOMMIT_CHUNK, b * DECOMMIT_CHUNK);
        }
        if done > 0 {
            if !self.free.is_empty() {
                let d = &self.decommitted;
                self.free.retain(|&i| {
                    let c = i as usize / DECOMMIT_CHUNK;
                    d.get(c / 64).is_none_or(|w| w & (1 << (c % 64)) == 0)
                });
            }
            self.stats.slots_decommitted += done;
            self.stats.chunks_decommitted += done / DECOMMIT_CHUNK;
        }
        done
    }

    /// Gives the whole pages of slots `a..b` (free, in decommitted chunks)
    /// back to the system.
    fn discard(&mut self, a: usize, b: usize) {
        let slots = &mut self.slots[a..b];
        sys::discard(
            slots.as_mut_ptr().cast::<u8>(),
            std::mem::size_of_val(slots),
        );
    }

    /// Writes chunk `c` back (every slot free at its generation floor) and
    /// marks it committed; its slots go to the free list if the scan has
    /// passed them (else the scan finds them).
    fn recommit(&mut self, c: usize) {
        self.decommitted[c / 64] &= !(1 << (c % 64));
        self.stats.slots_decommitted -= DECOMMIT_CHUNK;
        let range = c * DECOMMIT_CHUNK..(c + 1) * DECOMMIT_CHUNK;
        for i in range.clone() {
            let generation = self.floors.get(i / FLOOR_CHUNK).copied().unwrap_or(0);
            self.slots[i] = Slot::Free { generation };
        }
        if range.start < self.scan {
            self.free.extend(range.rev().map(|i| i as u32));
        }
    }

    /// Refills the empty free list (see the crate docs): scans the flags
    /// from `scan` up for free slots, skipping decommitted chunks; at the
    /// end of the table, writes back the lowest decommitted chunk. Returns
    /// the lowest free slot found (taken off the list), or `None` when the
    /// table must grow.
    #[cold]
    #[inline(never)]
    fn refill(&mut self) -> Option<u32> {
        // While the lazy sweep runs, free dead slots before scanning (the
        // table would grow otherwise), unless too many swept values wait
        // for the owner.
        if self.sweeping && self.swept.len() < SWEPT_MAX {
            // Freed slots below the scan go to the free list, the others
            // are found by the scan below.
            let mut swept = std::mem::take(&mut self.swept);
            self.sweep_some(REFILL_MIN, None, &mut |v| swept.push(v));
            self.swept = swept;
            if !self.free.is_empty() {
                // The lowest freed slot is popped first.
                self.free.reverse();
                return self.free.pop();
            }
        }
        let len = self.slots.len();
        let mut i = self.scan;
        let start = self.free.len();
        while i < len && self.free.len() - start < REFILL_MIN {
            let c = i / DECOMMIT_CHUNK;
            let end = ((c + 1) * DECOMMIT_CHUNK).min(len);
            if self.is_decommitted(c) {
                i = end;
                continue;
            }
            while i < end {
                // Eight flag bytes at a time while they are all in use.
                if i.is_multiple_of(8)
                    && i + 8 <= end
                    && let Ok(w) = <[u8; 8]>::try_from(&self.flags[i..i + 8])
                {
                    let w = u64::from_le_bytes(w);
                    if ((w | (w >> 1)) >> 4) & BYTES == BYTES {
                        i += 8;
                        continue;
                    }
                }
                if self.flags[i] & (ALLOC | RETIRED) == 0 {
                    self.free.push(i as u32);
                }
                i += 1;
            }
        }
        // The lowest slot is popped first.
        self.free[start..].reverse();
        self.scan = i;
        if self.free.is_empty() && i == len {
            let w = self.decommitted.iter().position(|&w| w != 0)?;
            let c = w * 64 + self.decommitted[w].trailing_zeros() as usize;
            self.recommit(c);
            self.recommitted += 1;
            self.stats.chunks_recommitted += 1;
        }
        self.free.pop()
    }

    /// Bytes reserved by the heap's own tables: the slot table (one
    /// `T`-sized slot per cell, live or free, less the decommitted chunks),
    /// the flag bytes and the index lists. Memory that cells own out of
    /// line is not included.
    pub fn table_bytes(&self) -> usize {
        (self.slots.capacity() - self.stats.slots_decommitted) * std::mem::size_of::<Slot<T>>()
            + self.flags.capacity()
            + self.floors.capacity() * std::mem::size_of::<u32>()
            + self.decommitted.capacity() * std::mem::size_of::<u64>()
            + (self.free.capacity()
                + self.young.capacity()
                + self.remembered.capacity()
                + self.young_roots.capacity()
                + self.sticky.capacity())
                * std::mem::size_of::<u32>()
    }

    /// Whether enough has been allocated since the last collection that the
    /// owner should collect at its next safepoint.
    pub fn should_collect(&self) -> bool {
        self.collection_due().is_some()
    }

    /// The collection the owner should run at its next safepoint, if any.
    pub fn collection_due(&self) -> Option<CollectionKind> {
        if self.stress {
            return Some(if !self.generational || self.stats.collections % 4 == 3 {
                CollectionKind::Full
            } else {
                CollectionKind::Minor
            });
        }
        let compact_young = self.compact.stats().allocated_since_gc;
        if !self.generational {
            return (self.stats.allocated_since_gc + compact_young >= self.threshold)
                .then_some(CollectionKind::Full);
        }
        if self.young.len() + compact_young < self.nursery {
            // Past the young cap: a minor collection, unless the old
            // generation reached its limit.
            if self.young.len() + compact_young < self.young_cap {
                return None;
            }
            let old = self.stats.live - self.young.len() + self.compact.stats().live_cells;
            return Some(if old >= self.old_limit {
                CollectionKind::Full
            } else {
                CollectionKind::Minor
            });
        }
        Some(
            if self.full_pacing
                || self.stats.live - self.young.len() + self.compact.stats().live_cells
                    >= self.old_limit
            {
                CollectionKind::Full
            } else {
                CollectionKind::Minor
            },
        )
    }

    /// Whether the next collection [`Heap::collection_due`] asks for is
    /// full because the last one promoted most young cells (rather than
    /// because the old generation reached its limit); for statistics.
    pub fn full_pacing(&self) -> bool {
        self.full_pacing
    }

    /// Young cells that trigger the next minor collection (generational).
    pub fn nursery(&self) -> usize {
        self.nursery
    }

    /// Allocates a cell. Never collects (collections only happen when the
    /// owner calls [`Heap::collect`] at a safepoint).
    pub fn alloc(&mut self, value: T) -> Handle {
        self.alloc_with(|| value)
    }

    /// Like [`Heap::alloc`], with the value made by `make` once its slot is
    /// known: inlined, the value can be built in its slot rather than built
    /// elsewhere and copied (cells are 144 bytes).
    #[inline(always)]
    pub fn alloc_with(&mut self, make: impl FnOnce() -> T) -> Handle {
        if self.marking {
            self.marking_debt();
        }
        self.stats.live += 1;
        self.stats.allocated_since_gc += 1;
        self.stats.allocated_since_full += 1;
        let free = match self.stress {
            false => match self.free.pop() {
                Some(i) => Some(i),
                // A growing table: nothing to scan or write again.
                None if self.scan >= self.slots.len() && self.stats.slots_decommitted == 0 => None,
                None => self.refill(),
            },
            true => None,
        };
        let (index, generation) = match free {
            Some(index) => match &self.slots[index as usize] {
                Slot::Free { generation } => (index, *generation),
                Slot::Occupied { .. } => unreachable!("free list holds an occupied slot"),
            },
            None => self.push_slot(),
        };
        // (A stale handle may have marked the free slot.) While marking
        // runs, a new cell is old and gray: marked, and traced by the next
        // slice (its contents were written without the write barrier).
        self.flags[index as usize] = if self.marking {
            ALLOC | OLD | MARK
        } else {
            ALLOC
        };
        let slot = &mut self.slots[index as usize];
        *slot = Slot::Occupied {
            generation,
            value: make(),
        };
        let candidate = self.generational
            && matches!(slot, Slot::Occupied { value, .. } if value.minor_root_candidate());
        if self.generational {
            if self.marking {
                self.inc_new.push(Handle { index, generation });
            } else {
                self.young.push(index);
            }
            if candidate {
                self.young_roots.push(index);
            }
        }
        Handle { index, generation }
    }

    /// Appends a free slot to the table for [`Heap::alloc_with`] to fill:
    /// its index and generation.
    fn push_slot(&mut self) -> (u32, u32) {
        let index = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
        if self.slots.len() == self.slots.capacity() {
            // Grow by a quarter rather than doubling: the table is the
            // largest allocation of a big page's heap (one slot per cell,
            // live or free) and its spare capacity is committed memory.
            // A small table (a realm being set up) doubles: growing by a
            // quarter from 1024 slots copied it about 15 times before the
            // first page ran.
            let len = self.slots.len();
            let more = if len < SMALL_TABLE {
                len.max(4096)
            } else {
                len / 4
            };
            self.slots.reserve_exact(more);
            self.flags
                .reserve_exact(self.slots.capacity() - self.flags.len());
        }
        // A slot released before starts above its old generations.
        let generation = self
            .floors
            .get(index as usize / FLOOR_CHUNK)
            .copied()
            .unwrap_or(0);
        self.slots.push(Slot::Free { generation });
        self.flags.push(0);
        self.table_moved();
        self.len = self.slots.len();
        // Every free slot below is on the free list or decommitted.
        self.scan = self.len;
        self.stats.slots_peak = self.stats.slots_peak.max(self.len);
        (index, generation)
    }

    /// Like [`Heap::alloc`], but fails when the live cell count would exceed
    /// the limit set with [`Heap::set_limit`].
    pub fn try_alloc(&mut self, value: T) -> Result<Handle, HeapLimitExceeded> {
        if self.limit.is_some_and(|l| self.stats.live >= l) {
            return Err(HeapLimitExceeded);
        }
        Ok(self.alloc(value))
    }

    /// The memory layout of the cells (see [`RawLayout`]), measured on a
    /// live cell (`None` while the heap has none).
    pub fn raw_layout(&self) -> Option<RawLayout> {
        let i = self.flags.iter().position(|f| f & ALLOC != 0)?;
        let s = &self.slots[i];
        let (slot, generation, value) = match s {
            Slot::Occupied { generation, value } => (
                std::ptr::from_ref(s) as usize,
                std::ptr::from_ref(generation) as usize,
                std::ptr::from_ref(value) as usize,
            ),
            Slot::Free { .. } => return None,
        };
        Some(RawLayout {
            base_offset: std::mem::offset_of!(Self, base),
            stride: std::mem::size_of::<Slot<T>>(),
            tag_offset: 0,
            occupied: 1,
            generation_offset: generation - slot,
            value_offset: value - slot,
            flags_offset: std::mem::offset_of!(Self, flags_base),
            len_offset: std::mem::offset_of!(Self, len),
            barrier_mask: OLD | REMEMBERED,
            barrier_value: OLD,
            old_flag: OLD,
            young_mask: OLD | WHITE,
            compact_table_offset: std::mem::offset_of!(Self, compact)
                + CompactSpace::table_offsets().0,
            compact_len_offset: std::mem::offset_of!(Self, compact)
                + CompactSpace::table_offsets().1,
        })
    }

    /// The address of the cell array (see [`RawLayout`]).
    pub fn raw_base(&self) -> usize {
        self.base
    }

    /// The address of the cell flag array (see [`RawLayout`]).
    pub fn raw_flags(&self) -> usize {
        self.flags_base
    }

    /// The number of slots as published for compiled code (see
    /// [`RawLayout::len_offset`]).
    pub fn raw_len(&self) -> usize {
        self.len
    }

    /// Whether `handle` refers to a live cell. For a compact cell: one
    /// that is allocated and not known to be dead, with the handle's epoch
    /// (see [`CompactSpace`]).
    pub fn contains(&self, handle: Handle) -> bool {
        if handle.is_compact() {
            return self.compact_contains(handle);
        }
        matches!(self.slots.get(handle.index as usize),
            Some(Slot::Occupied { generation, .. }) if *generation == handle.generation)
            && !self.lazily_dead(handle.index)
    }

    /// Whether the cell at `index` died in the last full collection and
    /// waits for the lazy sweep.
    #[inline(always)]
    fn lazily_dead(&self, index: u32) -> bool {
        self.sweeping
            && self
                .flags
                .get(index as usize)
                .is_some_and(|f| f & DEAD != 0)
    }

    /// [`Heap::contains`] of a compact handle.
    fn compact_contains(&self, handle: Handle) -> bool {
        let w = handle.compact_word();
        self.compact.is_allocated(w)
            && self.compact.try_word(w).is_some_and(|h| {
                header::epoch(h) == handle.generation & 0xFFFF && header::shape(h) != header::POISON
            })
    }

    /// Whether `handle` refers to a live old cell (one that survived a
    /// collection).
    pub fn is_old(&self, handle: Handle) -> bool {
        if handle.is_compact() {
            return self.compact_contains(handle) && self.compact.is_old(handle.compact_word());
        }
        self.contains(handle)
            && self
                .flags
                .get(handle.index as usize)
                .is_some_and(|f| f & OLD != 0)
    }

    /// Whether `handle` refers to a live cell in the remembered set.
    pub fn is_remembered(&self, handle: Handle) -> bool {
        if handle.is_compact() {
            return self.compact_contains(handle)
                && header::flags(self.compact.word(handle.compact_word())) & header::REMEMBERED
                    != 0;
        }
        self.contains(handle)
            && self
                .flags
                .get(handle.index as usize)
                .is_some_and(|f| f & REMEMBERED != 0)
    }

    /// Borrows a cell.
    ///
    /// # Panics
    /// If the handle is stale (its cell was collected). That is a rooting
    /// bug in the owner.
    #[inline]
    pub fn get(&self, handle: Handle) -> &T {
        match self.slots.get(handle.index as usize) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => value,
            _ => stale(handle),
        }
    }

    /// Mutably borrows a cell. Panics like [`Heap::get`].
    ///
    /// This is the write barrier: the first mutable borrow of an old cell
    /// after a collection adds it to the remembered set, since the caller
    /// may store handles of young cells into it.
    #[inline]
    pub fn get_mut(&mut self, handle: Handle) -> &mut T {
        let i = handle.index as usize;
        match self.slots.get_mut(i) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => {
                if let Some(f) = self.flags.get_mut(i)
                    && *f & (OLD | REMEMBERED) == OLD
                {
                    *f |= REMEMBERED;
                    self.remembered.push(handle.index);
                }
                value
            }
            _ => stale(handle),
        }
    }

    /// Mutably borrows a cell to store at most one handle, `stored`, into
    /// it (`None`: no handle at all). The precise form of the write
    /// barrier of [`Heap::get_mut`]: the cell is only recorded if it is old
    /// and `stored` is young, so old objects that only receive numbers,
    /// strings or old objects never enter the remembered set. Storing any
    /// other handle during this borrow is a bug (that `OXJS_GC_VERIFY`-style
    /// verification finds); panics like [`Heap::get`].
    #[inline]
    pub fn get_mut_storing(&mut self, handle: Handle, stored: Option<Handle>) -> &mut T {
        let i = handle.index as usize;
        let young = stored.is_some_and(|s| self.is_young_ref(s));
        match self.slots.get_mut(i) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => {
                if young
                    && self
                        .flags
                        .get(i)
                        .is_some_and(|f| f & (OLD | REMEMBERED) == OLD)
                {
                    self.flags[i] |= REMEMBERED;
                    self.remembered.push(handle.index);
                }
                value
            }
            _ => stale(handle),
        }
    }

    /// Whether storing handle `s` into an old cell needs the barrier: `s`
    /// is young (a compact cell without the header's `OLD` flag counts as
    /// young, as does anything unknown), or not marked yet by the
    /// incremental marking in progress.
    #[inline]
    pub fn is_young_ref(&self, s: Handle) -> bool {
        if s.is_compact() {
            let w = s.compact_word();
            return self
                .compact
                .try_word(w)
                .is_none_or(|h| header::flags(h) & header::OLD == 0)
                || (self.marking && !self.compact.is_marked(w));
        }
        self.flags
            .get(s.index as usize)
            .is_some_and(|f| f & (OLD | WHITE) != OLD)
    }

    /// The write barrier for stores that bypass [`Heap::get_mut`]: records
    /// that the cell of `handle` may now refer to young cells. Stale handles
    /// are ignored.
    pub fn remember(&mut self, handle: Handle) {
        if handle.is_compact() {
            if self.compact_contains(handle) {
                self.compact.barrier(handle.compact_word());
            }
            return;
        }
        if self.contains(handle)
            && let Some(f) = self.flags.get_mut(handle.index as usize)
            && *f & (OLD | REMEMBERED) == OLD
        {
            *f |= REMEMBERED;
            self.remembered.push(handle.index);
        }
    }

    /// Borrows a cell, or `None` if the handle is stale.
    #[inline]
    pub fn try_get(&self, handle: Handle) -> Option<&T> {
        match self.slots.get(handle.index as usize) {
            Some(Slot::Occupied { generation, value })
                if *generation == handle.generation && !self.lazily_dead(handle.index) =>
            {
                Some(value)
            }
            _ => None,
        }
    }

    /// Starts a full collection: `roots` must mark every root. Returns a
    /// [`Collection`] on which the owner may process weak containers before
    /// calling [`Collection::finish`].
    pub fn begin_collection(&mut self, roots: impl FnOnce(&mut Tracer)) -> Collection<'_, T> {
        self.begin(CollectionKind::Full, false, roots)
    }

    /// Starts a collection of the given kind (a minor one is full when the
    /// heap is not generational); see [`Heap::begin_collection`].
    pub fn begin_collection_of(
        &mut self,
        kind: CollectionKind,
        roots: impl FnOnce(&mut Tracer),
    ) -> Collection<'_, T> {
        self.begin(kind, false, roots)
    }

    /// Starts a verification pass (see [`Heap::set_verify`]): marks like a
    /// full collection, but [`Collection::finish_verification`] frees
    /// nothing and reports the marked handles of cells freed by the last
    /// minor collection — reachable cells it should have kept.
    pub fn begin_verification(&mut self, roots: impl FnOnce(&mut Tracer)) -> Collection<'_, T> {
        self.begin(CollectionKind::Full, true, roots)
    }

    /// Whether an incremental marking is in progress (see
    /// [`Heap::start_marking`]).
    #[inline]
    pub fn marking(&self) -> bool {
        self.marking
    }

    /// Runs `f` on the incremental marking in progress between its steps,
    /// for the owner's roots found by the marking (detached realms whose
    /// anchors it marked, say): `f` may test marks and gray cells
    /// ([`Collection::gray_with`]); the next steps trace them. Whatever
    /// `f` marks must still be marked by the last pause if it is to be
    /// kept: what it reaches is only written through the write barrier.
    pub fn marking_with(&mut self, f: impl FnOnce(&mut Collection<'_, T>)) {
        let mut c = self.resume();
        f(&mut c);
        c.park();
    }

    /// Pays for allocation while an incremental marking runs: every
    /// `MARK_ALLOC_STEP` cells allocated, a step traces up to
    /// `MARK_ALLOC_WORK` cells, so that a program allocating much between
    /// safepoints (a built-in making a large array, say) does not outrun
    /// the marking. Allocation is no safepoint, but a step only traces
    /// gray cells: handles the caller holds need not be roots, and it frees
    /// nothing.
    #[inline]
    fn marking_debt(&mut self) {
        let Some(inc) = &mut self.inc else {
            return;
        };
        inc.debt += 1;
        if inc.debt < MARK_ALLOC_STEP {
            return;
        }
        inc.debt = 0;
        self.marking_debt_step();
    }

    #[cold]
    #[inline(never)]
    fn marking_debt_step(&mut self) {
        let t = std::time::Instant::now();
        self.mark_step(None, MARK_ALLOC_WORK);
        if let Some(inc) = &mut self.inc {
            inc.debt_ns += t.elapsed().as_nanos() as u64;
            inc.debt_steps += 1;
        }
    }

    /// Steps of the incremental marking in progress that allocation ran
    /// (see `Heap::marking_debt`) and their time in ns.
    pub fn marking_alloc_steps(&self) -> (usize, u64) {
        self.inc
            .as_ref()
            .map_or((0, 0), |m| (m.debt_steps, m.debt_ns))
    }

    /// Cells the steps of the incremental marking in progress traced.
    pub fn marking_traced(&self) -> usize {
        self.inc.as_ref().map_or(0, |m| m.traced)
    }

    /// Cells allocated since the incremental marking in progress started.
    pub fn marking_allocated(&self) -> usize {
        self.inc.as_ref().map_or(0, |m| {
            self.stats.allocated_since_gc.saturating_sub(m.allocated)
        })
    }

    /// Whether the lazy sweep of the last full collection is still running
    /// (see [`Collection::finish_lazily`]).
    #[inline]
    pub fn sweeping(&self) -> bool {
        self.sweeping
    }

    /// Frees the slots of dead cells for the lazy sweep in progress, from
    /// the lowest up, handing each cell's value to `reclaim`, until all
    /// are free or `deadline` passed. Once all are, cuts and decommits
    /// the table as a full collection does. Returns whether the sweep is
    /// done.
    pub fn sweep_step(
        &mut self,
        deadline: Option<std::time::Instant>,
        mut reclaim: impl FnMut(T),
    ) -> bool {
        self.sweep_some(usize::MAX, deadline, &mut reclaim);
        if self.lazy.as_ref().is_some_and(|l| l.at >= l.end) {
            let l = self.lazy.take().expect("lazy sweep");
            self.sweeping = false;
            let t = std::time::Instant::now();
            // At a safepoint of the program: no cut of a large table (see
            // `Heap::shrink_table` for one).
            let cut = self.slots.len() <= LAZY_CUT_MAX;
            self.after_collection_by(CollectionKind::Full, l.need, cut);
            self.stats.last_table_ns = t.elapsed().as_nanos() as u64;
        }
        !self.sweeping
    }

    /// Runs the lazy sweep in progress to its end (see
    /// [`Heap::sweep_step`]); the values of the cells allocation swept
    /// before go to `reclaim` too.
    pub fn finish_sweep(&mut self, mut reclaim: impl FnMut(T)) {
        for v in std::mem::take(&mut self.swept) {
            reclaim(v);
        }
        while !self.sweep_step(None, &mut reclaim) {}
    }

    /// Takes the values of the cells that allocation swept (it frees
    /// dead slots when it finds no free one while the lazy sweep runs,
    /// and cannot hand them to the owner): the owner reclaims them at its
    /// next safepoint.
    pub fn take_swept(&mut self) -> Vec<T> {
        std::mem::take(&mut self.swept)
    }

    /// Whether values of swept cells wait for [`Heap::take_swept`].
    #[inline]
    pub fn has_swept(&self) -> bool {
        !self.swept.is_empty()
    }

    /// Frees dead slots of the lazy sweep in progress until `max_freed`
    /// were freed, `deadline` passed or the sweep reached its end.
    /// Returns the slots freed.
    fn sweep_some(
        &mut self,
        max_freed: usize,
        deadline: Option<std::time::Instant>,
        reclaim: &mut dyn FnMut(T),
    ) -> usize {
        let Some(l) = &self.lazy else {
            return 0;
        };
        let end = l.end.min(self.slots.len());
        let mut at = l.at;
        let mut freed = 0;
        // Dead cells are cold: each is prefetched and freed `AHEAD` dead
        // cells later.
        const AHEAD: usize = 8;
        let mut ahead = [0usize; AHEAD];
        let mut n = 0usize;
        while at < end && freed < max_freed {
            let stop = (at + 4096).min(end);
            while at < stop && freed < max_freed {
                let e = (at + 8).min(stop);
                let mut b = [0u8; 8];
                b[..e - at].copy_from_slice(&self.flags[at..e]);
                let w = u64::from_le_bytes(b);
                let mut dead = (w >> DEAD.trailing_zeros()) & BYTES;
                while dead != 0 {
                    let iu = at + dead.trailing_zeros() as usize / 8;
                    dead &= dead - 1;
                    prefetch(self.slots.as_ptr().wrapping_add(iu));
                    let k = n % AHEAD;
                    if n >= AHEAD {
                        self.free_dead(ahead[k], reclaim);
                    }
                    ahead[k] = iu;
                    n += 1;
                    freed += 1;
                }
                at = e;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break;
            }
        }
        for k in n.saturating_sub(AHEAD)..n {
            self.free_dead(ahead[k % AHEAD], reclaim);
        }
        if let Some(l) = &mut self.lazy {
            l.at = at;
        }
        freed
    }

    /// Frees the slot of dead cell `i` (lazy sweep).
    #[inline]
    fn free_dead(&mut self, i: usize, reclaim: &mut dyn FnMut(T)) {
        let slot = &mut self.slots[i];
        let Slot::Occupied { generation, .. } = slot else {
            self.flags[i] = 0;
            return;
        };
        let next = *generation + 1;
        if let Slot::Occupied { value, .. } =
            std::mem::replace(slot, Slot::Free { generation: next })
        {
            reclaim(value);
        }
        // A slot past the last generation is retired (see `Sweep::free`).
        if next <= MAX_GENERATION {
            self.flags[i] = 0;
            // The allocator's scan finds slots above it.
            if i < self.scan && !self.stress {
                self.free.push(i as u32);
            }
        } else {
            self.flags[i] = RETIRED;
        }
    }

    /// Starts an incremental full collection (generational heaps only;
    /// no collection or lazy sweep may be in progress): `roots` marks the
    /// roots, then [`Heap::mark_step`] traces at safepoints until it
    /// returns true and [`Heap::finish_marking`] ends the marking in a
    /// last pause.
    ///
    /// Every cell becomes old and *white* (not marked yet). Until the
    /// marking ends, no minor collection runs and new cells are allocated
    /// old and gray (marked, traced by the next step). The write barrier
    /// keeps the invariant that a traced (black) cell refers to no white
    /// cell except through the remembered set: storing a white cell, like
    /// a young one, into an old cell records the old cell (the white flag
    /// is part of the barrier's test, see [`RawLayout`]), and the last
    /// pause traces the recorded cells again, with the roots and the
    /// sticky cells.
    pub fn start_marking(&mut self, roots: impl FnOnce(&mut Tracer)) {
        assert!(
            self.generational && self.inc.is_none() && !self.sweeping,
            "oxide-js-gc: an incremental marking cannot start now"
        );
        // Every cell becomes old and white; the remembered set starts
        // empty (its cells must record new stores again).
        let (words, rest) = self.flags.as_chunks_mut::<8>();
        for w in words {
            let x = u64::from_le_bytes(*w);
            let alloc = (x >> ALLOC.trailing_zeros()) & BYTES;
            if alloc != 0 {
                let x = (x & !(BYTES * u64::from(MARK | REMEMBERED)))
                    | (alloc * u64::from(OLD | WHITE));
                *w = x.to_le_bytes();
            }
        }
        for f in rest {
            if *f & ALLOC != 0 {
                *f = (*f & !(MARK | REMEMBERED)) | OLD | WHITE;
            }
        }
        self.remembered.clear();
        self.compact.forget_remembered();
        self.adopt_sticky_young_roots();
        let start_young = std::mem::take(&mut self.young);
        self.marking = true;
        self.compact.marking = true;
        let mut tracer = self.tracer(MARK, false);
        roots(&mut tracer);
        self.inc = Some(Box::new(IncMark {
            tracer: Tracer::default(),
            start_young,
            allocated: self.stats.allocated_since_gc,
            traced: 0,
            debt: 0,
            debt_steps: 0,
            debt_ns: 0,
        }));
        Collection {
            heap: self,
            tracer,
            kind: CollectionKind::Full,
            verify: false,
            restored: false,
            root_work: 0,
        }
        .park();
    }

    /// The young cells that hide handles from the write barrier
    /// ([`Trace::rescan_always`]; all are in `young_roots`), now old,
    /// become sticky.
    fn adopt_sticky_young_roots(&mut self) {
        for &i in &self.young_roots {
            let iu = i as usize;
            if self.flags[iu] & (OLD | STICKY) == OLD
                && let Slot::Occupied { value, .. } = &self.slots[iu]
                && value.rescan_always()
            {
                self.flags[iu] |= STICKY;
                self.sticky.push(i);
            }
        }
        self.young_roots.clear();
    }

    /// A step of the incremental marking in progress: traces gray cells
    /// until none is left, `max_cells` were traced or `deadline` passed.
    /// Returns whether no gray cell is left (then the marking should end
    /// with [`Heap::finish_marking`]).
    pub fn mark_step(&mut self, deadline: Option<std::time::Instant>, max_cells: usize) -> bool {
        let mut c = self.resume();
        let mut left = max_cells;
        let mut precleaned = false;
        let mut traced = 0;
        loop {
            let n = left.min(512);
            traced += c.drain_budget(n);
            left -= n;
            if left == 0 || deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break;
            }
            if c.tracer.gray.is_empty() {
                // Once per step: the cells written since they were traced
                // are traced again now rather than in the last pause.
                if precleaned || c.remembered_len() < PRECLEAN_MIN {
                    break;
                }
                c.preclean();
                precleaned = true;
            }
        }
        let done = c.tracer.gray.is_empty() && c.remembered_len() < PRECLEAN_MIN;
        c.park();
        if let Some(inc) = &mut self.inc {
            inc.traced += traced;
        }
        done
    }

    /// Ends the incremental marking in progress: marks the roots (`roots`)
    /// again, traces the remembered and sticky cells that are marked
    /// again, and everything they reach. Returns the full collection, for
    /// the owner's weak processing and [`Collection::finish_lazily`] (or
    /// another `finish`).
    pub fn finish_marking(&mut self, roots: impl FnOnce(&mut Tracer)) -> Collection<'_, T> {
        // New cells that hide handles: traced again below like the other
        // sticky cells, and rescanned by minor collections from now on.
        self.adopt_sticky_young_roots();
        let mut c = self.resume();
        roots(&mut c.tracer);
        let heap = &*c.heap;
        // Marked cells written since they were traced (and unmarked ones:
        // those are traced when found reachable).
        for &i in heap.remembered.iter().chain(&heap.sticky) {
            let iu = i as usize;
            if c.tracer.flags[iu] & MARK != 0
                && let Slot::Occupied { value, generation } = &heap.slots[iu]
            {
                c.tracer.current = Handle {
                    index: i,
                    generation: *generation,
                };
                value.trace(&mut c.tracer);
            }
        }
        for &w in &heap.compact.remembered {
            let w = w as usize;
            if c.tracer
                .cmark
                .get(w >> 6)
                .is_some_and(|x| x >> (w & 63) & 1 != 0)
            {
                let h = heap.compact.word(w);
                c.tracer.current = Handle {
                    index: w as u32 | COMPACT_BIT,
                    generation: header::epoch(h),
                };
                T::trace_compact(
                    heap.compact.words(w + 1, 1 + header::capacity(h)),
                    &mut c.tracer,
                );
            }
        }
        c.tracer.current = NO_CELL;
        c.drain();
        let inc = c.heap.inc.take().expect("incremental marking");
        // The young cells of when the marking started count as this
        // collection's young cells (for its pacing).
        c.heap.young = inc.start_young;
        c.heap.marking = false;
        c.heap.compact.marking = false;
        c
    }

    /// The collection of the incremental marking in progress, with the
    /// flags and compact bitmaps in its tracer, and the cells allocated
    /// since the last step gray.
    fn resume(&mut self) -> Collection<'_, T> {
        let inc = self.inc.as_mut().expect("incremental marking");
        let mut tracer = std::mem::take(&mut inc.tracer);
        tracer.flags = std::mem::take(&mut self.flags);
        tracer.cmark = std::mem::take(&mut self.compact.mark);
        tracer.clive = std::mem::take(&mut self.compact.live);
        tracer.gray.append(&mut self.inc_new);
        let new_cells = std::mem::take(&mut self.compact.new_cells);
        for &w in &new_cells {
            let h = self.compact.word(w as usize);
            tracer.gray.push(Handle {
                index: w | COMPACT_BIT,
                generation: header::epoch(h),
            });
            tracer.cmarked += 1;
        }
        self.compact.new_cells = new_cells;
        self.compact.new_cells.clear();
        Collection {
            heap: self,
            tracer,
            kind: CollectionKind::Full,
            verify: false,
            restored: false,
            root_work: 0,
        }
    }

    /// A tracer for a collection (the flags and the compact bitmaps moved
    /// into it): `done` are the flags of a cell that counts as marked.
    fn tracer(&mut self, done: u8, verify: bool) -> Tracer {
        Tracer {
            gray: Vec::new(),
            flags: std::mem::take(&mut self.flags),
            done,
            externals: Vec::new(),
            referred: Vec::new(),
            referred_seen: Default::default(),
            current: NO_CELL,
            weak: Vec::new(),
            stale: verify.then(Vec::new),
            work: 0,
            aux: Vec::new(),
            cmark: std::mem::take(&mut self.compact.mark),
            clive: std::mem::take(&mut self.compact.live),
            cmarked: 0,
        }
    }

    fn begin(
        &mut self,
        kind: CollectionKind,
        verify: bool,
        roots: impl FnOnce(&mut Tracer),
    ) -> Collection<'_, T> {
        debug_assert!(!self.marking, "a collection during incremental marking");
        debug_assert!(
            !self.sweeping || kind == CollectionKind::Minor || verify,
            "a full collection during a lazy sweep"
        );
        let kind = if self.generational {
            kind
        } else {
            CollectionKind::Full
        };
        let minor = kind == CollectionKind::Minor;
        if !verify {
            self.stats.last_scan = [
                self.young.len(),
                self.remembered.len(),
                self.sticky.len(),
                self.young_roots.len(),
            ];
        }
        let mut tracer = self.tracer(if minor { MARK | OLD } else { MARK }, verify);
        roots(&mut tracer);
        if minor {
            for &i in &self.young_roots {
                if let Slot::Occupied { value, generation } = &self.slots[i as usize]
                    && value.minor_root()
                {
                    tracer.mark(Handle {
                        index: i,
                        generation: *generation,
                    });
                }
            }
            // Old compact cells that may refer to young ones.
            for &w in &self.compact.remembered {
                let w = w as usize;
                let h = self.compact.word(w);
                tracer.current = Handle {
                    index: w as u32 | COMPACT_BIT,
                    generation: header::epoch(h),
                };
                T::trace_compact(
                    self.compact.words(w + 1, 1 + header::capacity(h)),
                    &mut tracer,
                );
            }
            // Old cells that may refer to young ones.
            for &i in self.remembered.iter().chain(&self.sticky) {
                if let Slot::Occupied { value, generation } = &self.slots[i as usize] {
                    tracer.current = Handle {
                        index: i,
                        generation: *generation,
                    };
                    value.trace(&mut tracer);
                }
            }
            tracer.current = NO_CELL;
        }
        let root_work = tracer.work;
        let mut c = Collection {
            heap: self,
            tracer,
            kind,
            verify,
            restored: false,
            root_work,
        };
        c.drain();
        c
    }

    /// Runs a full collection with no weak-container processing.
    pub fn collect(&mut self, roots: impl FnOnce(&mut Tracer)) -> usize {
        self.begin_collection(roots).finish()
    }

    /// Runs a minor collection with no weak-container processing.
    pub fn collect_minor(&mut self, roots: impl FnOnce(&mut Tracer)) -> usize {
        self.begin_collection_of(CollectionKind::Minor, roots)
            .finish()
    }
}

#[cold]
#[inline(never)]
fn stale(handle: Handle) -> ! {
    panic!("oxide-js-gc: use of a collected cell {handle:?} (missing root)")
}

/// An in-progress collection (see [`Heap::begin_collection`]).
pub struct Collection<'h, T> {
    heap: &'h mut Heap<T>,
    tracer: Tracer,
    kind: CollectionKind,
    verify: bool,
    /// Whether the flags are back in the heap.
    restored: bool,
    /// Tracer work from roots, the remembered set and the owner (not from
    /// tracing cells found reachable).
    root_work: usize,
}

impl<T> fmt::Debug for Collection<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Collection")
            .field("kind", &self.kind)
            .field("gray", &self.tracer.gray.len())
            .finish()
    }
}

impl<T> Collection<'_, T> {
    /// Gives the flags back to the heap (clearing the mark
    /// bits if the collection is abandoned).
    fn restore(&mut self, clear_marks: bool) {
        if self.restored {
            return;
        }
        self.restored = true;
        let mut flags = std::mem::take(&mut self.tracer.flags);
        if clear_marks {
            for f in &mut flags {
                *f &= !MARK;
            }
        }
        self.heap.flags = flags;
        self.heap.flags_base = self.heap.flags.as_ptr() as usize;
        // (`finish_by` takes the compact bitmaps itself.)
        if !self.tracer.clive.is_empty() {
            self.heap.compact.live = std::mem::take(&mut self.tracer.clive);
        }
        if clear_marks && !self.tracer.cmark.is_empty() {
            let mut m = std::mem::take(&mut self.tracer.cmark);
            m.fill(0);
            self.heap.compact.mark = m;
        }
    }
}

impl<T> Drop for Collection<'_, T> {
    fn drop(&mut self) {
        // Only reached without `finish` (for example while unwinding).
        self.restore(true);
    }
}

impl<T: Trace> Collection<'_, T> {
    /// The remembered cells (slot table and compact space).
    fn remembered_len(&self) -> usize {
        self.heap.remembered.len() + self.heap.compact.remembered.len()
    }

    /// Traces the remembered cells that are marked again and forgets them
    /// all (their next store records them again): the incremental
    /// marking's last pause then only traces those written since.
    fn preclean(&mut self) {
        let remembered = std::mem::take(&mut self.heap.remembered);
        for &i in &remembered {
            let iu = i as usize;
            let f = &mut self.tracer.flags[iu];
            *f &= !REMEMBERED;
            if *f & MARK != 0
                && let Slot::Occupied { value, generation } = &self.heap.slots[iu]
            {
                self.tracer.current = Handle {
                    index: i,
                    generation: *generation,
                };
                value.trace(&mut self.tracer);
            }
        }
        let mut remembered = remembered;
        remembered.clear();
        self.heap.remembered = remembered;
        let heap = &*self.heap;
        for &w in &heap.compact.remembered {
            let w = w as usize;
            if self
                .tracer
                .cmark
                .get(w >> 6)
                .is_some_and(|x| x >> (w & 63) & 1 != 0)
            {
                let h = heap.compact.word(w);
                self.tracer.current = Handle {
                    index: w as u32 | COMPACT_BIT,
                    generation: header::epoch(h),
                };
                T::trace_compact(
                    heap.compact.words(w + 1, 1 + header::capacity(h)),
                    &mut self.tracer,
                );
            }
        }
        self.tracer.current = NO_CELL;
        self.heap.compact.forget_remembered();
    }

    /// Puts the tracer of an incremental marking back into the heap
    /// between steps (see [`Heap::resume`]).
    fn park(mut self) {
        self.restored = true;
        let heap = &mut *self.heap;
        heap.flags = std::mem::take(&mut self.tracer.flags);
        heap.flags_base = heap.flags.as_ptr() as usize;
        heap.compact.mark = std::mem::take(&mut self.tracer.cmark);
        heap.compact.live = std::mem::take(&mut self.tracer.clive);
        let inc = heap.inc.as_mut().expect("incremental marking");
        inc.tracer = std::mem::take(&mut self.tracer);
    }

    /// Traces the gray cells until none is left, in a pipeline that
    /// overlaps the cache misses of marking a large heap (cells spread over
    /// the table, and their out-of-line buffers): a cell taken off the gray
    /// stack has its slot prefetched; `PREFETCH` cells later its buffers
    /// ([`Trace::prefetch`]); `PREFETCH` cells after that it is traced.
    fn drain(&mut self) {
        self.drain_budget(usize::MAX);
    }

    /// [`Collection::drain`], taking at most `budget` cells off the gray
    /// stack (those it traces may make more gray). Returns how many it took.
    fn drain_budget(&mut self, budget: usize) -> usize {
        let start = budget;
        let mut budget = budget;
        const PREFETCH: usize = 8;
        let mut slots = [NO_CELL; PREFETCH];
        let mut bufs = [NO_CELL; PREFETCH];
        let (mut sh, mut sn, mut bh, mut bn) = (0, 0, 0, 0);
        loop {
            while sn < PREFETCH
                && budget > 0
                && let Some(h) = self.tracer.gray.pop()
            {
                budget -= 1;
                if !h.is_compact() {
                    prefetch(self.heap.slots.as_ptr().wrapping_add(h.index as usize));
                }
                slots[(sh + sn) % PREFETCH] = h;
                sn += 1;
            }
            if bn == PREFETCH || (sn == 0 && bn > 0) {
                let h = bufs[bh];
                bh = (bh + 1) % PREFETCH;
                bn -= 1;
                self.trace_cell(h);
                continue;
            }
            if sn == 0 {
                break;
            }
            let h = slots[sh];
            sh = (sh + 1) % PREFETCH;
            sn -= 1;
            if !h.is_compact()
                && let Some(Slot::Occupied { value, .. }) = self.heap.slots.get(h.index as usize)
            {
                value.prefetch();
            }
            bufs[(bh + bn) % PREFETCH] = h;
            bn += 1;
        }
        self.tracer.current = NO_CELL;
        start - budget
    }

    /// Traces the marked cell `h` (see [`Collection::drain`]).
    #[inline]
    fn trace_cell(&mut self, h: Handle) {
        if h.is_compact() {
            self.trace_compact_cell(h);
            return;
        }
        match &self.heap.slots[h.index as usize] {
            Slot::Occupied { value, generation } => {
                if (*generation != h.generation || self.tracer.flags[h.index as usize] & DEAD != 0)
                    && let Some(s) = &mut self.tracer.stale
                {
                    s.push(h);
                }
                // A stale handle's mark may have hidden a real one to
                // the same (newer) cell: trace it either way.
                self.tracer.current = Handle {
                    index: h.index,
                    generation: *generation,
                };
                value.trace(&mut self.tracer);
            }
            Slot::Free { .. } => {
                if let Some(s) = &mut self.tracer.stale {
                    s.push(h);
                }
                self.tracer.flags[h.index as usize] &= !MARK;
            }
        }
    }

    /// Traces the marked compact cell `h`: checks its epoch (a stale
    /// handle is reported in verification passes, like a slot's
    /// generation), promotes it (the header's `OLD` flag: every marked
    /// cell survives) and reports its words.
    fn trace_compact_cell(&mut self, h: Handle) {
        let w = h.compact_word();
        let compact = &mut self.heap.compact;
        let Some(hd) = compact.try_word(w) else {
            return;
        };
        if let Some(s) = &mut self.tracer.stale
            && (header::epoch(hd) != h.generation & 0xFFFF
                || header::shape(hd) == header::POISON
                || !compact.is_allocated(w))
        {
            s.push(h);
        }
        if !self.verify && header::flags(hd) & header::OLD == 0 {
            compact.set_word(w, hd | (u64::from(header::OLD) << header::FLAGS_SHIFT));
        }
        let n = 1 + header::capacity(hd);
        if w + 1 + n > compact.words_len() {
            return;
        }
        self.tracer.current = Handle {
            index: w as u32 | COMPACT_BIT,
            generation: header::epoch(hd),
        };
        T::trace_compact(self.heap.compact.words(w + 1, n), &mut self.tracer);
    }

    /// The kind of this collection.
    pub fn kind(&self) -> CollectionKind {
        self.kind
    }

    /// Whether `handle` has been found reachable so far (in a minor
    /// collection, old cells always are).
    pub fn is_marked(&self, handle: Handle) -> bool {
        if handle.is_compact() {
            // The live bits are in the tracer during the collection.
            let w = handle.compact_word();
            let ok = self.heap.compact.try_word(w).is_some_and(|h| {
                header::epoch(h) == handle.generation & 0xFFFF && header::shape(h) != header::POISON
            });
            return ok && self.tracer.is_marked(handle.index);
        }
        self.heap.contains(handle) && self.tracer.is_marked(handle.index)
    }

    /// Marks `handle` (and everything reachable from it). Returns whether it
    /// was newly marked.
    pub fn mark(&mut self, handle: Handle) -> bool {
        if handle.is_compact() {
            let w = handle.compact_word();
            let ok = self.heap.compact.is_allocated(w)
                && self.heap.compact.try_word(w).is_some_and(|h| {
                    header::epoch(h) == handle.generation & 0xFFFF
                        && header::shape(h) != header::POISON
                });
            if !ok || self.tracer.is_marked(handle.index) {
                return false;
            }
        } else if self.is_marked(handle) || !self.heap.contains(handle) {
            return false;
        }
        self.root_work = self.root_work.wrapping_add(1);
        self.tracer.mark(handle);
        self.drain();
        true
    }

    /// Marks everything a value traces (used for ephemeron values).
    pub fn mark_value(&mut self, value: &impl Trace) {
        self.with_tracer(|t| value.trace(t));
    }

    /// Lets `f` mark cells as gray without tracing what they reach: the
    /// steps of an incremental marking do (see [`Heap::marking_with`]).
    pub fn gray_with(&mut self, f: impl FnOnce(&mut Tracer)) {
        f(&mut self.tracer);
    }

    /// Runs `f` with the tracer (to mark more roots or values) and then
    /// marks everything reachable from what it marked.
    pub fn with_tracer(&mut self, f: impl FnOnce(&mut Tracer)) {
        let w = self.tracer.work;
        f(&mut self.tracer);
        self.root_work = self
            .root_work
            .wrapping_add(self.tracer.work.wrapping_sub(w));
        self.drain();
    }

    /// Drains the owner-defined objects referred to by marked cells so far
    /// ([`Tracer::refer`]).
    pub fn take_referred(&mut self) -> Vec<(u8, u32)> {
        std::mem::take(&mut self.tracer.referred)
    }

    /// Drains the external references reported so far by marked cells
    /// ([`Tracer::external`]).
    pub fn take_externals(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.tracer.externals)
    }

    /// Drains the weak containers found so far
    /// ([`Tracer::weak_container`]).
    pub fn take_weak_containers(&mut self) -> Vec<Handle> {
        std::mem::take(&mut self.tracer.weak)
    }

    /// The owner-defined marks set so far ([`Tracer::mark_aux`]; marks
    /// from roots included). Words past the end are zero.
    pub fn aux_marks(&self) -> &[u64] {
        &self.tracer.aux
    }

    /// Read access to the heap during weak processing.
    pub fn heap(&self) -> &Heap<T> {
        self.heap
    }

    /// Calls `f` with every cell this collection decides about, for
    /// statistics: its handle, its value, whether it is old (it survived an
    /// earlier collection) and whether it is marked so far. A minor
    /// collection visits the young cells only; a full one every cell.
    /// Call it once marking is complete and before [`Collection::finish`]:
    /// an unmarked cell is then about to be freed, and a marked young one
    /// about to be promoted. Costs nothing unless called.
    pub fn census(&self, mut f: impl FnMut(Handle, &T, bool, bool)) {
        let flags = &self.tracer.flags;
        let mut visit = |i: usize, slot: &Slot<T>| {
            if let Slot::Occupied { generation, value } = slot {
                let fl = flags.get(i).copied().unwrap_or(0);
                f(
                    Handle {
                        index: i as u32,
                        generation: *generation,
                    },
                    value,
                    fl & OLD != 0,
                    fl & MARK != 0,
                );
            }
        };
        match self.kind {
            CollectionKind::Minor => {
                for &i in &self.heap.young {
                    visit(i as usize, &self.heap.slots[i as usize]);
                }
            }
            CollectionKind::Full => {
                for (i, &f) in flags.iter().enumerate() {
                    if f & ALLOC != 0 {
                        visit(i, &self.heap.slots[i]);
                    }
                }
            }
        }
    }

    /// Ends a verification pass ([`Heap::begin_verification`]) without
    /// freeing anything: returns the reachable handles whose cells the last
    /// minor collection freed (empty unless the collector has a bug).
    pub fn finish_verification(mut self) -> Vec<Handle> {
        let stale = self.tracer.stale.take().unwrap_or_default();
        self.restore(true);
        let mut freed = self.heap.minor_freed.clone().unwrap_or_default();
        freed.sort_unstable();
        // A reachable compact cell must be allocated (the verification
        // pass runs right after the minor collection).
        let mut bad: Vec<Handle> = stale
            .into_iter()
            .filter(|h| h.is_compact() || freed.binary_search(h).is_ok())
            .collect();
        bad.sort_unstable();
        bad.dedup();
        bad
    }

    /// Frees every unmarked cell (in a minor collection: every unmarked
    /// young cell) and promotes the survivors. Returns the number of cells
    /// freed.
    pub fn finish(self) -> usize {
        self.finish_with(drop)
    }

    /// Like [`Collection::finish`], but hands each freed cell's value to
    /// `reclaim` instead of dropping it in place, so that the owner can
    /// keep its out-of-line buffers for later allocations (freeing them
    /// one allocation at a time is a large part of the cost of a sweep).
    /// `reclaim` must not panic.
    pub fn finish_with(self, mut reclaim: impl FnMut(T)) -> usize {
        self.finish_by(false, move |slot: &mut Slot<T>, next| {
            if let Slot::Occupied { value, .. } =
                std::mem::replace(slot, Slot::Free { generation: next })
            {
                reclaim(value);
            }
        })
    }

    /// Like [`Collection::finish_with`], but `reclaim` gets each freed
    /// cell's value in its slot, before the slot drops what is left of it:
    /// nothing is moved out of the table (a cell is 144 bytes, and moving
    /// it out was a large part of a minor collection's sweep). `reclaim`
    /// must not panic.
    pub fn finish_in_place(self, mut reclaim: impl FnMut(&mut T)) -> usize {
        self.finish_by(false, move |slot: &mut Slot<T>, next| {
            if let Slot::Occupied { value, .. } = slot {
                reclaim(value);
            }
            *slot = Slot::Free { generation: next };
        })
    }

    /// Like [`Collection::finish_with`] for a full collection, but the
    /// dead cells are only flagged dead (`DEAD`: [`Heap::contains`] and
    /// [`Heap::try_get`] no longer see them) and their slots are freed
    /// later, by [`Heap::sweep_step`] at the owner's safepoints and by
    /// allocation (see [`Heap::take_swept`]). The pause costs a pass over
    /// the flag bytes, not the dead cells. A minor collection is finished
    /// as by [`Collection::finish_in_place`] with `reclaim` dropping.
    pub fn finish_lazily(self) -> usize {
        let lazy = self.kind == CollectionKind::Full && self.heap.generational;
        self.finish_by(lazy, |slot: &mut Slot<T>, next| {
            *slot = Slot::Free { generation: next };
        })
    }

    /// The sweep of [`Collection::finish_with`]: `free` empties a slot,
    /// giving it the generation it gets. `lazy`: see
    /// [`Collection::finish_lazily`].
    fn finish_by(mut self, lazy: bool, free: impl FnMut(&mut Slot<T>, u32)) -> usize {
        if self.verify {
            self.restore(true);
            return 0;
        }
        let kind = self.kind;
        let need = self.heap.stats.live;
        // The compact space: live bits back, then promoted or replaced.
        let compact_young = self.heap.compact.stats().allocated_since_gc;
        let compact_promoted = {
            let mark = std::mem::take(&mut self.tracer.cmark);
            self.heap.compact.live = std::mem::take(&mut self.tracer.clive);
            let marked = self.tracer.cmarked;
            self.heap
                .compact
                .finish(kind == CollectionKind::Full, mark, marked)
        };
        let freed = {
            let heap = &mut *self.heap;
            let old = if heap.generational { OLD } else { 0 };
            let young = std::mem::take(&mut heap.young);
            let remembered = std::mem::take(&mut heap.remembered);
            let mut promoted = 0;
            // Old cells freed by a full collection.
            let mut old_freed = 0;
            let log = match (&mut heap.minor_freed, kind) {
                (Some(v), k) => {
                    v.clear();
                    (k == CollectionKind::Minor || lazy).then_some(v)
                }
                (None, _) => None,
            };
            let mut sw = Sweep {
                flags: &mut self.tracer.flags,
                free: &mut heap.free,
                // A full collection's free slots are found by the scan.
                push: !heap.stress && kind == CollectionKind::Minor,
                log,
                freed: 0,
                reclaim: free,
            };
            match kind {
                CollectionKind::Minor => {
                    // A large nursery no longer fits the caches, and its
                    // cells are spread over the table: prefetch ahead.
                    const AHEAD: usize = 8;
                    for (k, &i) in young.iter().enumerate() {
                        if let Some(&j) = young.get(k + AHEAD) {
                            prefetch(heap.slots.as_ptr().wrapping_add(j as usize));
                        }
                        let iu = i as usize;
                        let slot = &mut heap.slots[iu];
                        let Slot::Occupied { generation, value } = slot else {
                            continue;
                        };
                        if sw.flags[iu] & MARK != 0 {
                            sw.flags[iu] = ALLOC | OLD;
                            promoted += 1;
                            if value.rescan_always() {
                                sw.flags[iu] |= STICKY;
                                heap.sticky.push(i);
                            }
                        } else {
                            let g = *generation;
                            sw.free(slot, iu, g);
                        }
                    }
                    for &i in &remembered {
                        let iu = i as usize;
                        sw.flags[iu] &= !REMEMBERED;
                        if sw.flags[iu] & STICKY == 0
                            && let Slot::Occupied { value, .. } = &heap.slots[iu]
                            && value.rescan_always()
                        {
                            sw.flags[iu] |= STICKY;
                            heap.sticky.push(i);
                        }
                    }
                }
                CollectionKind::Full => {
                    // The flags are read eight at a time: words without
                    // a cell are skipped, the slots of dead cells are the
                    // only ones read. The free list is not rebuilt: the
                    // allocator scans the flags from the lowest slot up
                    // (see `Heap::refill`).
                    sw.free.clear();
                    heap.scan = 0;
                    let n = heap.slots.len();
                    // A marked cell's new flags: old (if generational),
                    // still sticky, in use.
                    let keep = BYTES * u64::from(ALLOC | old);
                    let sticky = BYTES * u64::from(STICKY);
                    const SWEEP_AHEAD: usize = 8;
                    let mut ahead = [0usize; SWEEP_AHEAD];
                    let mut ahead_n = 0usize;
                    // Lazily: dead cells only get `DEAD` (and stay
                    // allocated and old), eight flag bytes at a time.
                    let dead_flags = BYTES * u64::from(ALLOC | OLD | DEAD);
                    let mut base = if lazy { n } else { 0 };
                    if lazy {
                        let mut at = 0;
                        while at < n {
                            let end = (at + 8).min(n);
                            let mut b = [0u8; 8];
                            b[..end - at].copy_from_slice(&sw.flags[at..end]);
                            let w = u64::from_le_bytes(b);
                            let alloc = (w >> ALLOC.trailing_zeros()) & BYTES;
                            if alloc != 0 {
                                let marked = (w >> MARK.trailing_zeros()) & BYTES & alloc;
                                let dead = alloc & !marked;
                                let (m, d) = (marked * 0xFF, dead * 0xFF);
                                let x =
                                    (w & !(m | d)) | ((keep | (w & sticky)) & m) | (dead_flags & d);
                                sw.flags[at..end].copy_from_slice(&x.to_le_bytes()[..end - at]);
                                old_freed += (w & dead).count_ones() as usize;
                                sw.freed += dead.count_ones() as usize;
                                if let Some(log) = &mut sw.log {
                                    let mut d = dead;
                                    while d != 0 {
                                        let iu = at + d.trailing_zeros() as usize / 8;
                                        d &= d - 1;
                                        if let Slot::Occupied { generation, .. } = &heap.slots[iu] {
                                            log.push(Handle {
                                                index: iu as u32,
                                                generation: *generation,
                                            });
                                        }
                                    }
                                }
                            }
                            at = end;
                        }
                    }
                    let sweep_one = |sw: &mut Sweep<'_, _>, slot: &mut Slot<T>, iu: usize| {
                        if let Slot::Occupied { generation, .. } = slot {
                            let g = *generation;
                            sw.free(slot, iu, g);
                        }
                    };
                    while base < n {
                        let end = (base + 8).min(n);
                        let mut b = [0u8; 8];
                        b[..end - base].copy_from_slice(&sw.flags[base..end]);
                        let w = u64::from_le_bytes(b);
                        let alloc = (w >> ALLOC.trailing_zeros()) & BYTES;
                        if alloc == 0 {
                            base = end;
                            continue;
                        }
                        let marked = (w >> MARK.trailing_zeros()) & BYTES & alloc;
                        let mut dead = alloc & !marked;
                        while dead != 0 {
                            let iu = base + dead.trailing_zeros() as usize / 8;
                            dead &= dead - 1;
                            // Dead cells are cold: each is prefetched and
                            // freed `SWEEP_AHEAD` dead cells later.
                            prefetch(heap.slots.as_ptr().wrapping_add(iu));
                            let k = ahead_n % SWEEP_AHEAD;
                            if ahead_n >= SWEEP_AHEAD {
                                let ju = ahead[k];
                                old_freed += usize::from(sw.flags[ju] & OLD != 0);
                                sweep_one(&mut sw, &mut heap.slots[ju], ju);
                            }
                            ahead[k] = iu;
                            ahead_n += 1;
                        }
                        if marked != 0 {
                            let m = marked * 0xFF;
                            let live = (keep | (w & sticky)) & m;
                            b[..end - base].copy_from_slice(&sw.flags[base..end]);
                            let w = (u64::from_le_bytes(b) & !m) | live;
                            sw.flags[base..end].copy_from_slice(&w.to_le_bytes()[..end - base]);
                        }
                        base = end;
                    }
                    for k in ahead_n.saturating_sub(SWEEP_AHEAD)..ahead_n {
                        let ju = ahead[k % SWEEP_AHEAD];
                        old_freed += usize::from(sw.flags[ju] & OLD != 0);
                        sweep_one(&mut sw, &mut heap.slots[ju], ju);
                    }
                    for &i in &young {
                        promoted += usize::from(sw.flags[i as usize] & (OLD | DEAD) == OLD);
                    }
                    // Freed (and dead) cells lost their flags.
                    heap.sticky.retain(|&i| sw.flags[i as usize] & STICKY != 0);
                    // The young cells that hide handles are all in
                    // `young_roots` (see `Trace::rescan_always`).
                    for &i in heap.young_roots.iter().chain(&remembered) {
                        let iu = i as usize;
                        if old != 0
                            && sw.flags[iu] & (OLD | STICKY | DEAD) == OLD
                            && let Slot::Occupied { value, .. } = &heap.slots[iu]
                            && value.rescan_always()
                        {
                            sw.flags[iu] |= STICKY;
                            heap.sticky.push(i);
                        }
                    }
                }
            }
            let freed = sw.freed;
            let young_len = young.len() + compact_young;
            promoted += compact_promoted;
            heap.young_roots.clear();
            heap.young = young;
            heap.young.clear();
            heap.remembered = remembered;
            heap.remembered.clear();
            let s = &mut heap.stats;
            s.live -= freed;
            // Pacing counts compact cells like slot cells.
            let live_all = s.live + heap.compact.stats().live_cells;
            s.allocated_since_gc = 0;
            s.collections += 1;
            s.last_freed = freed;
            s.last_promoted = promoted;
            match kind {
                CollectionKind::Minor => {
                    s.minor_collections += 1;
                    heap.promoted_since_full += promoted;
                }
                CollectionKind::Full => {
                    // Premature promotion: if most cells that minor
                    // collections promoted since the last full collection
                    // are dead already, they lived longer than a nursery
                    // cycle but not much longer, and are swept from the
                    // old generation, cold, at a much higher cost. Give
                    // the next ones more time to die young (and shrink
                    // back once promoted cells live on).
                    let p = heap.promoted_since_full;
                    if p >= NURSERY_MIN {
                        if old_freed * 2 > p {
                            heap.nursery_boost = (heap.nursery_boost * 4).min(NURSERY_BOOST_MAX);
                        } else if old_freed * 4 < p {
                            heap.nursery_boost = (heap.nursery_boost / 2).max(1);
                        }
                    }
                    heap.promoted_since_full = 0;
                    s.full_collections += 1;
                    s.allocated_since_full = 0;
                    s.live_after_full = s.live;
                    heap.old_limit = OLD_LIMIT_MIN.max(live_all * 2);
                }
            }
            heap.threshold = INITIAL_THRESHOLD.max(live_all * 2);
            // Most young cells survived (a program building a large
            // structure): minor collections would only mark them once more
            // before a full collection does, so collect like the
            // single-generation collector until that changes (the next
            // collection is full, once twice the live heap is allocated).
            heap.full_pacing = heap.fixed_nursery.is_none() && promoted * 4 > young_len * 3;
            heap.stats.last_root_work = self.root_work;
            if kind == CollectionKind::Minor {
                heap.minor_work = self.root_work;
            }
            heap.nursery = match heap.fixed_nursery {
                Some(n) => n,
                // After a minor collection the live heap counts the old
                // cells that died since the last full collection: twice
                // that may be far more than the program keeps, and the
                // full collection the old generation's limit asks for
                // would wait for all of it. So not past that limit: in a
                // page that ran many scripts, a short burst of long-lived
                // cells met by one minor collection let millions of cells
                // pile up, which grew the slot table for good and made the
                // full collection that ended the burst take 300 ms.
                None if heap.full_pacing && kind == CollectionKind::Minor => (live_all * 2)
                    .min(heap.old_limit.saturating_sub(live_all))
                    .max(NURSERY_MIN),
                None if heap.full_pacing => (live_all * 2).max(NURSERY_MIN),
                // Small (see `NURSERY_MIN`) unless minor collections have
                // many roots (amortized over the nursery) or most young
                // cells survive (a larger nursery gives them time to die);
                // never more garbage between collections than the live
                // heap, as the single-generation collector allowed.
                // Then raised while cells are promoted prematurely.
                None => heap
                    .minor_work
                    .saturating_mul(NURSERY_WORK_FACTOR)
                    .saturating_add(promoted * 2)
                    .clamp(NURSERY_MIN, NURSERY_MAX)
                    .min(live_all.max(NURSERY_MIN))
                    .saturating_mul(heap.nursery_boost)
                    .min(NURSERY_MAX),
            };
            freed
        };
        self.restore(false);
        if lazy {
            // The table is cut and decommitted once the sweep is done.
            let n = self.heap.slots.len();
            self.heap.lazy = Some(LazySweep {
                at: 0,
                end: n,
                need,
            });
            self.heap.sweeping = true;
            self.heap.stats.last_table_ns = 0;
            return freed;
        }
        let t = std::time::Instant::now();
        self.heap.after_collection(kind, need);
        self.heap.stats.last_table_ns = t.elapsed().as_nanos() as u64;
        freed
    }
}

/// Sweeping state: frees slots.
struct Sweep<'a, R> {
    flags: &'a mut [u8],
    free: &'a mut Vec<u32>,
    /// Whether freed slots go to the free list (minor collections, not in
    /// stress mode).
    push: bool,
    log: Option<&'a mut Vec<Handle>>,
    freed: usize,
    /// Empties the slots of freed cells (giving them the new generation),
    /// handing their values to the owner.
    reclaim: R,
}

impl<R> Sweep<'_, R> {
    /// Frees slot `i`, which holds a cell of generation `generation`.
    fn free<T>(&mut self, slot: &mut Slot<T>, i: usize, generation: u32)
    where
        R: FnMut(&mut Slot<T>, u32),
    {
        let next = generation + 1;
        (self.reclaim)(slot, next);
        // A slot past the last generation is retired: reusing it would
        // wrap the generation around (see `MAX_GENERATION`).
        if next <= MAX_GENERATION {
            self.flags[i] = 0;
            if self.push {
                self.free.push(i as u32);
            }
        } else {
            self.flags[i] = RETIRED;
        }
        if let Some(log) = &mut self.log {
            log.push(Handle {
                index: i as u32,
                generation,
            });
        }
        self.freed += 1;
    }
}

/// Asks the processor to bring the cache line at `p` in (no effect where
/// that is not available). `p` need not be valid: a prefetch never faults.
#[inline(always)]
#[allow(unsafe_code)]
pub fn prefetch<T>(p: *const T) {
    // SAFETY: SSE is part of the x86_64 baseline, and a prefetch never
    // dereferences its address (an invalid one is ignored).
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(p.cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// Giving memory back to the system (decommitted chunks, see the crate
/// docs).
#[allow(unsafe_code)]
mod sys {
    /// The page size assumed: ranges are trimmed to whole pages of this
    /// size (a larger real page only makes some calls fail, harmlessly).
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    pub(crate) const PAGE: usize = 16384;
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    pub(crate) const PAGE: usize = 4096;

    /// Discards the whole pages within `len` bytes at `ptr`: the system
    /// may take their memory back, and they read afterwards as zeros or
    /// as what they held. `ptr..ptr + len` must be memory the caller owns
    /// exclusively in which zero bytes are valid contents (free slots).
    pub(crate) fn discard(ptr: *mut u8, len: usize) {
        let start = (ptr as usize).next_multiple_of(PAGE);
        let end = (ptr as usize + len) / PAGE * PAGE;
        if end <= start {
            return;
        }
        let p = ptr.wrapping_add(start - ptr as usize);
        discard_pages(p, end - start);
    }

    #[cfg(windows)]
    fn discard_pages(p: *mut u8, len: usize) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DiscardVirtualMemory(address: *mut core::ffi::c_void, size: usize) -> u32;
        }
        // SAFETY: `p..p + len` is whole pages of committed memory that the
        // caller owns exclusively (part of the slot table's buffer); the
        // call only lets the system drop their contents, after which they
        // read as zeros or their old contents, both valid free slots (see
        // `discard`). A failure leaves the memory as it was.
        unsafe {
            DiscardVirtualMemory(p.cast(), len);
        }
    }

    #[cfg(unix)]
    fn discard_pages(p: *mut u8, len: usize) {
        // Linux: zero pages on the next read; elsewhere the pages are
        // freed lazily and read as zeros or their old contents.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const ADVICE: core::ffi::c_int = 4; // MADV_DONTNEED
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const ADVICE: core::ffi::c_int = 5; // MADV_FREE
        unsafe extern "C" {
            fn madvise(
                addr: *mut core::ffi::c_void,
                len: usize,
                advice: core::ffi::c_int,
            ) -> core::ffi::c_int;
        }
        // SAFETY: as for Windows: whole pages of the caller's own private
        // anonymous memory, whose contents become zeros or stay as they
        // were, both valid free slots.
        unsafe {
            madvise(p.cast(), len, ADVICE);
        }
    }

    #[cfg(not(any(windows, unix)))]
    fn discard_pages(_p: *mut u8, _len: usize) {}
}

/// A stack of scoped roots for native code ("handle scopes").
///
/// Values pushed here stay alive until the stack is truncated back to an
/// earlier [`RootStack::mark`]. The VM pushes every value a native function
/// receives or creates and truncates when the native call returns, so
/// native code never has to root by hand except across long loops.
#[derive(Debug)]
pub struct RootStack<V> {
    values: Vec<V>,
}

impl<V> Default for RootStack<V> {
    fn default() -> Self {
        RootStack { values: Vec::new() }
    }
}

impl<V> RootStack<V> {
    /// Pushes a root.
    pub fn push(&mut self, v: V) {
        self.values.push(v);
    }

    /// The current height, for a later [`RootStack::truncate`].
    pub fn mark(&self) -> usize {
        self.values.len()
    }

    /// Drops every root pushed after `mark`.
    pub fn truncate(&mut self, mark: usize) {
        self.values.truncate(mark);
    }

    /// All roots.
    pub fn iter(&self) -> std::slice::Iter<'_, V> {
        self.values.iter()
    }

    /// Number of roots.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether there are no roots.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Identifies an entry of [`PersistentRoots`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PersistentId(u32);

/// Long-lived roots held by an embedder (e.g. a DOM node's JS wrapper).
/// Entries stay alive until [`PersistentRoots::remove`].
#[derive(Debug)]
pub struct PersistentRoots<V> {
    slots: Vec<Option<V>>,
    free: Vec<u32>,
}

impl<V> Default for PersistentRoots<V> {
    fn default() -> Self {
        PersistentRoots {
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<V> PersistentRoots<V> {
    /// Adds a root.
    pub fn add(&mut self, v: V) -> PersistentId {
        if let Some(i) = self.free.pop() {
            self.slots[i as usize] = Some(v);
            return PersistentId(i);
        }
        self.slots.push(Some(v));
        PersistentId(u32::try_from(self.slots.len() - 1).unwrap_or(u32::MAX))
    }

    /// Reads a root.
    pub fn get(&self, id: PersistentId) -> Option<&V> {
        self.slots.get(id.0 as usize).and_then(Option::as_ref)
    }

    /// Removes a root, returning its value.
    pub fn remove(&mut self, id: PersistentId) -> Option<V> {
        let v = self.slots.get_mut(id.0 as usize)?.take();
        if v.is_some() {
            self.free.push(id.0);
        }
        v
    }

    /// All live roots.
    pub fn iter(&self) -> impl Iterator<Item = &V> {
        self.slots.iter().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Node {
        edges: Vec<Handle>,
    }

    impl Trace for Node {
        fn trace(&self, t: &mut Tracer) {
            self.edges.trace(t);
        }
    }

    fn node(heap: &mut Heap<Node>, edges: Vec<Handle>) -> Handle {
        heap.alloc(Node { edges })
    }

    #[test]
    fn unreachable_cells_are_freed() {
        let mut heap = Heap::new();
        let a = node(&mut heap, vec![]);
        let b = node(&mut heap, vec![a]);
        let c = node(&mut heap, vec![]);
        let freed = heap.collect(|t| t.mark(b));
        assert_eq!(freed, 1);
        assert!(heap.contains(a) && heap.contains(b) && !heap.contains(c));
        assert!(heap.try_get(c).is_none());
        // The freed slot is reused with a new generation.
        let d = node(&mut heap, vec![]);
        assert_eq!(d.index(), c.index());
        assert_ne!(d.generation(), c.generation());
        assert!(!heap.contains(c));
    }

    #[test]
    fn slots_retire_at_the_last_generation() {
        let mut heap = Heap::new();
        let first = node(&mut heap, vec![]);
        let mut last = first;
        // Reuse one slot until its generation runs out.
        for _ in 0..MAX_GENERATION {
            heap.collect(|_| {});
            last = node(&mut heap, vec![]);
            assert_eq!(last.index(), first.index());
        }
        assert_eq!(last.generation(), MAX_GENERATION);
        heap.collect(|_| {});
        let next = node(&mut heap, vec![]);
        assert_ne!(
            next.index(),
            first.index(),
            "a retired slot is never reused"
        );
        assert!(next.generation() <= MAX_GENERATION);
    }

    #[test]
    fn cycles_and_deep_chains() {
        let mut heap = Heap::new();
        let a = node(&mut heap, vec![]);
        let b = node(&mut heap, vec![a]);
        heap.get_mut(a).edges.push(b);
        assert_eq!(heap.collect(|_| {}), 2);
        // A 200k-long chain is marked without native recursion.
        let mut last = node(&mut heap, vec![]);
        for _ in 0..200_000 {
            last = node(&mut heap, vec![last]);
        }
        assert_eq!(heap.collect(|t| t.mark(last)), 0);
        assert_eq!(heap.stats().live, 200_001);
        assert_eq!(heap.collect(|_| {}), 200_001);
    }

    #[test]
    fn stress_mode_never_reuses_slots() {
        let mut heap = Heap::new();
        heap.set_stress(true);
        assert!(heap.should_collect());
        let a = node(&mut heap, vec![]);
        heap.collect(|_| {});
        let b = node(&mut heap, vec![]);
        assert_ne!(a.index(), b.index());
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| heap.get(a).edges.len()));
        assert!(r.is_err(), "stale handle must be detected");
    }

    #[test]
    fn ephemeron_style_processing() {
        let mut heap = Heap::new();
        let key = node(&mut heap, vec![]);
        let value = node(&mut heap, vec![]);
        let dead_key = node(&mut heap, vec![]);
        let dead_value = node(&mut heap, vec![]);
        let table = [(key, value), (dead_key, dead_value)];
        let mut c = heap.begin_collection(|t| t.mark(key));
        loop {
            let mut changed = false;
            for &(k, v) in &table {
                if c.is_marked(k) && !c.is_marked(v) {
                    changed |= c.mark(v);
                }
            }
            if !changed {
                break;
            }
        }
        assert_eq!(c.finish(), 2);
        assert!(heap.contains(value) && !heap.contains(dead_value));
    }

    #[test]
    fn external_references_reach_a_fix_point() {
        struct Ext {
            edges: Vec<Handle>,
            external: Option<u64>,
        }
        impl Trace for Ext {
            fn trace(&self, t: &mut Tracer) {
                self.edges.trace(t);
                if let Some(e) = self.external {
                    t.external(e);
                }
            }
        }
        let mut heap = Heap::new();
        // a --external 7--> (embedder object 7 keeps b alive) ; c is garbage.
        let b = heap.alloc(Ext {
            edges: vec![],
            external: None,
        });
        let a = heap.alloc(Ext {
            edges: vec![],
            external: Some(7),
        });
        let _c = heap.alloc(Ext {
            edges: vec![],
            external: Some(8),
        });
        let mut c = heap.begin_collection(|t| t.mark(a));
        loop {
            let ext = c.take_externals();
            if ext.is_empty() {
                break;
            }
            assert_eq!(ext, [7]);
            c.with_tracer(|t| t.mark(b));
        }
        assert_eq!(c.finish(), 1);
        assert!(heap.contains(a) && heap.contains(b));
    }

    #[test]
    fn limits_and_roots() {
        let mut heap: Heap<Node> = Heap::new();
        heap.set_limit(Some(1));
        assert!(heap.try_alloc(Node { edges: vec![] }).is_ok());
        assert_eq!(
            heap.try_alloc(Node { edges: vec![] }),
            Err(HeapLimitExceeded)
        );

        let mut stack = RootStack::default();
        stack.push(1);
        let m = stack.mark();
        stack.push(2);
        stack.truncate(m);
        assert_eq!(stack.iter().copied().collect::<Vec<_>>(), [1]);

        let mut p = PersistentRoots::default();
        let id = p.add(5);
        assert_eq!(p.get(id), Some(&5));
        assert_eq!(p.remove(id), Some(5));
        assert_eq!(p.iter().count(), 0);
    }

    /// A node whose edges may also sit behind a shared cell (like the
    /// oxide-js wasm runtime objects), and which may be a minor root.
    struct Gen {
        edges: Vec<Handle>,
        shared: Option<std::rc::Rc<std::cell::RefCell<Vec<Handle>>>>,
        root: bool,
    }

    impl Trace for Gen {
        fn trace(&self, t: &mut Tracer) {
            self.edges.trace(t);
            if let Some(s) = &self.shared {
                s.borrow().trace(t);
            }
        }
        fn rescan_always(&self) -> bool {
            self.shared.is_some()
        }
        fn minor_root(&self) -> bool {
            self.root
        }
        fn minor_root_candidate(&self) -> bool {
            self.root
        }
    }

    fn gen_node(heap: &mut Heap<Gen>, edges: Vec<Handle>) -> Handle {
        heap.alloc(Gen {
            edges,
            shared: None,
            root: false,
        })
    }

    /// Runs an incremental full collection of `heap` from `roots`: one
    /// step of `first` cells, then `mutate`, then steps to the end and the
    /// last pause, finished lazily.
    fn incremental(
        heap: &mut Heap<Gen>,
        roots: &[Handle],
        first: usize,
        mutate: impl FnOnce(&mut Heap<Gen>),
    ) -> usize {
        heap.start_marking(|t| roots.iter().for_each(|&r| t.mark(r)));
        assert!(heap.marking());
        heap.mark_step(None, first);
        mutate(heap);
        while !heap.mark_step(None, 3) {}
        let c = heap.finish_marking(|t| roots.iter().for_each(|&r| t.mark(r)));
        let freed = c.finish_lazily();
        assert!(!heap.marking());
        freed
    }

    #[test]
    fn incremental_marking_keeps_cells_moved_behind_the_marking() {
        let mut heap: Heap<Gen> = Heap::new();
        let b = gen_node(&mut heap, vec![]);
        let a = gen_node(&mut heap, vec![b]);
        let r = gen_node(&mut heap, vec![a]);
        let garbage = gen_node(&mut heap, vec![b]);
        heap.collect(|t| {
            t.mark(r);
            t.mark(garbage);
        });
        let mut made = None;
        // The first step traces `r` only (`a` is gray): then `b` moves
        // from `a` to `r`, which was traced already.
        let freed = incremental(&mut heap, &[r], 1, |heap| {
            assert!(heap.is_young_ref(b), "a white cell needs the barrier");
            heap.get_mut_storing(r, Some(b)).edges.push(b);
            heap.get_mut(a).edges.clear();
            // A cell allocated during the marking, stored into a traced
            // one, refers to an old white cell.
            let n = gen_node(heap, vec![garbage]);
            heap.get_mut_storing(r, Some(n)).edges.push(n);
            made = Some(n);
        });
        let n = made.expect("allocated");
        assert_eq!(freed, 0, "everything is reachable");
        assert!(heap.sweeping());
        heap.finish_sweep(drop);
        for h in [r, a, b, n, garbage] {
            assert!(heap.contains(h) && heap.is_old(h), "{h:?}");
        }
        // Without the references, the next incremental collection frees
        // them, lazily.
        heap.get_mut(r).edges.clear();
        heap.get_mut(n).edges.clear();
        let freed = incremental(&mut heap, &[r], 0, |_| {});
        assert_eq!(freed, 4);
        for h in [a, b, n, garbage] {
            assert!(!heap.contains(h) && heap.try_get(h).is_none(), "{h:?}");
        }
        assert!(heap.contains(r));
        assert_eq!(heap.cells().count(), 1);
        let mut reclaimed = 0;
        heap.finish_sweep(|_| reclaimed += 1);
        assert_eq!(reclaimed, 4);
        assert!(!heap.sweeping());
        // The freed slots are reused.
        let x = gen_node(&mut heap, vec![]);
        assert!([a, b, n, garbage].iter().any(|h| h.index() == x.index()));
    }

    #[test]
    fn incremental_marking_retraces_sticky_cells_and_promotes_young_ones() {
        let mut heap: Heap<Gen> = Heap::new();
        let hidden = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let s = heap.alloc(Gen {
            edges: vec![],
            shared: Some(hidden.clone()),
            root: true,
        });
        let young = gen_node(&mut heap, vec![]);
        let target = gen_node(&mut heap, vec![]);
        heap.get_mut(s).edges.push(young);
        // `s` and `young` are young when the marking starts; the handle
        // stored behind the barrier's back is found by the last pause.
        let freed = incremental(&mut heap, &[s], 2, |_| {
            hidden.borrow_mut().push(target);
        });
        assert_eq!(freed, 0);
        heap.finish_sweep(drop);
        assert!(heap.contains(target) && heap.is_old(young));
        // `s` is sticky now: a minor collection still sees what it hides.
        let late = gen_node(&mut heap, vec![]);
        hidden.borrow_mut().push(late);
        heap.collect_minor(|t| t.mark(s));
        assert!(heap.contains(late));
    }

    #[test]
    fn lazy_sweep_frees_dead_cells_for_allocation() {
        let mut heap: Heap<Gen> = Heap::new();
        let keep = gen_node(&mut heap, vec![]);
        let dead: Vec<Handle> = (0..3000).map(|_| gen_node(&mut heap, vec![])).collect();
        heap.collect(|t| {
            t.mark(keep);
            dead.iter().for_each(|&d| t.mark(d));
        });
        let slots = heap.slot_count();
        let c = heap.begin_collection(|t| t.mark(keep));
        assert_eq!(c.finish_lazily(), 3000);
        assert!(heap.sweeping() && dead.iter().all(|&d| !heap.contains(d)));
        // Allocation sweeps what it needs instead of growing the table.
        let fresh: Vec<Handle> = (0..2000).map(|_| gen_node(&mut heap, vec![])).collect();
        assert_eq!(heap.slot_count(), slots);
        assert!(heap.has_swept());
        let swept = heap.take_swept().len();
        assert!(swept >= 2000, "{swept}");
        // A minor collection during the sweep.
        heap.collect_minor(|t| t.mark(keep));
        assert!(fresh.iter().all(|&f| !heap.contains(f)));
        let mut rest = 0;
        while !heap.sweep_step(Some(std::time::Instant::now()), |_| rest += 1) {}
        assert_eq!(swept + rest, 3000);
        assert_eq!(heap.stats().live, 1);
    }

    #[test]
    fn minor_collections_free_young_garbage_and_promote_survivors() {
        let mut heap: Heap<Gen> = Heap::new();
        let old = gen_node(&mut heap, vec![]);
        let old_garbage = gen_node(&mut heap, vec![]);
        // Both survive the first minor collection (old_garbage through a
        // root that is then dropped) and become old.
        let freed = heap.collect_minor(|t| {
            t.mark(old);
            t.mark(old_garbage);
        });
        assert_eq!(freed, 0);
        assert!(heap.is_old(old) && heap.is_old(old_garbage));
        assert_eq!(heap.stats().last_promoted, 2);
        let young_live = gen_node(&mut heap, vec![]);
        let young_dead = gen_node(&mut heap, vec![]);
        assert!(!heap.is_old(young_live));
        // A minor collection never frees old cells, even unreachable ones.
        assert_eq!(heap.collect_minor(|t| t.mark(young_live)), 1);
        assert!(heap.contains(old_garbage) && heap.contains(young_live));
        assert!(!heap.contains(young_dead));
        assert!(heap.is_old(young_live));
        let s = heap.stats();
        assert_eq!((s.minor_collections, s.full_collections, s.live), (2, 0, 3));
        // A full collection does.
        assert_eq!(heap.collect(|t| t.mark(old)), 2);
        assert!(heap.contains(old) && !heap.contains(old_garbage));
        assert_eq!(heap.stats().live_after_full, 1);
    }

    #[test]
    fn census_reports_the_fate_of_cells() {
        let mut heap: Heap<Gen> = Heap::new();
        let keep = gen_node(&mut heap, vec![]);
        let _dead = gen_node(&mut heap, vec![]);
        let count = |c: &Collection<'_, Gen>| {
            // (young dying, young surviving, old dying, old surviving)
            let mut n = [0usize; 4];
            c.census(|_, _, old, marked| n[usize::from(old) * 2 + usize::from(marked)] += 1);
            n
        };
        let c = heap.begin_collection_of(CollectionKind::Minor, |t| t.mark(keep));
        assert_eq!(count(&c), [1, 1, 0, 0]);
        c.finish();
        let _young = gen_node(&mut heap, vec![]);
        // A minor collection does not visit old cells.
        let c = heap.begin_collection_of(CollectionKind::Minor, |_| {});
        assert_eq!(count(&c), [1, 0, 0, 0]);
        c.finish();
        let young = gen_node(&mut heap, vec![]);
        let c = heap.begin_collection_of(CollectionKind::Full, |t| t.mark(young));
        assert_eq!(count(&c), [0, 1, 1, 0]);
        c.finish();
        assert!(heap.contains(young) && !heap.contains(keep));
    }

    #[test]
    fn write_barrier_keeps_young_cells_stored_into_old_ones() {
        let mut heap: Heap<Gen> = Heap::new();
        let old = gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| t.mark(old));
        assert!(heap.is_old(old) && !heap.is_remembered(old));
        let young = gen_node(&mut heap, vec![]);
        // The store goes through `get_mut`: `old` is remembered.
        heap.get_mut(old).edges.push(young);
        assert!(heap.is_remembered(old));
        assert_eq!(heap.stats().remembered, 1);
        // Only `old` is a root: `young` is found through the remembered set.
        assert_eq!(heap.collect_minor(|t| t.mark(old)), 0);
        assert!(heap.contains(young) && heap.is_old(young));
        assert!(!heap.is_remembered(old));
        assert_eq!(heap.stats().remembered, 0);
        // A young child of a young cell stored into an old one.
        let a = gen_node(&mut heap, vec![]);
        let b = gen_node(&mut heap, vec![a]);
        heap.get_mut(young).edges.push(b);
        assert_eq!(heap.collect_minor(|_| {}), 0);
        assert!(heap.contains(a) && heap.contains(b));
        // Stores that bypass `get_mut` call `remember` first.
        let c = gen_node(&mut heap, vec![]);
        heap.remember(b);
        assert!(heap.is_remembered(b));
        heap.get_mut(b).edges.push(c);
        assert_eq!(heap.collect_minor(|_| {}), 0);
        assert!(heap.contains(c));
        // Without a reference a young cell dies.
        let d = gen_node(&mut heap, vec![]);
        assert_eq!(heap.collect_minor(|_| {}), 1);
        assert!(!heap.contains(d));
    }

    #[test]
    fn precise_barrier_records_only_old_to_young_stores() {
        let mut heap: Heap<Gen> = Heap::new();
        let old = gen_node(&mut heap, vec![]);
        let old2 = gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| {
            t.mark(old);
            t.mark(old2);
        });
        // No handle, or an old one: not recorded.
        heap.get_mut_storing(old, None);
        heap.get_mut_storing(old, Some(old2)).edges.push(old2);
        assert!(!heap.is_remembered(old));
        // A young one: recorded, and kept by the next minor collection.
        let young = gen_node(&mut heap, vec![]);
        heap.get_mut_storing(old, Some(young)).edges.push(young);
        assert!(heap.is_remembered(old));
        assert_eq!(heap.collect_minor(|t| t.mark(old)), 0);
        assert!(heap.contains(young));
        // Young targets never need it.
        let y2 = gen_node(&mut heap, vec![]);
        let y3 = gen_node(&mut heap, vec![]);
        heap.get_mut_storing(y2, Some(y3)).edges.push(y3);
        assert!(!heap.is_remembered(y2));
    }

    #[test]
    fn interior_mutable_cells_are_rescanned_and_minor_roots_kept() {
        let mut heap: Heap<Gen> = Heap::new();
        let shared = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let holder = heap.alloc(Gen {
            edges: vec![],
            shared: Some(shared.clone()),
            root: false,
        });
        heap.collect_minor(|t| t.mark(holder));
        // A store the barrier cannot see.
        let young = gen_node(&mut heap, vec![]);
        shared.borrow_mut().push(young);
        assert!(!heap.is_remembered(holder));
        assert_eq!(heap.collect_minor(|t| t.mark(holder)), 0);
        assert!(heap.contains(young));
        // Still rescanned after a full collection.
        heap.collect(|t| t.mark(holder));
        let young2 = gen_node(&mut heap, vec![]);
        shared.borrow_mut().push(young2);
        assert_eq!(heap.collect_minor(|_| {}), 0);
        assert!(heap.contains(young2));
        // Minor roots survive minor collections, not full ones.
        let wrapper = heap.alloc(Gen {
            edges: vec![],
            shared: None,
            root: true,
        });
        assert_eq!(heap.collect_minor(|_| {}), 0);
        assert!(heap.contains(wrapper));
        heap.collect(|t| t.mark(holder));
        assert!(!heap.contains(wrapper));
    }

    #[test]
    fn ephemerons_across_minor_collections() {
        let mut heap: Heap<Gen> = Heap::new();
        let table = gen_node(&mut heap, vec![]);
        let old_key = gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| {
            t.mark(table);
            t.mark(old_key);
        });
        let young_key = gen_node(&mut heap, vec![]);
        let v1 = gen_node(&mut heap, vec![]);
        let v2 = gen_node(&mut heap, vec![]);
        let dead_key = gen_node(&mut heap, vec![]);
        let v3 = gen_node(&mut heap, vec![]);
        // The table's entries (kept outside the cells here).
        let entries = [(old_key, v1), (young_key, v2), (dead_key, v3)];
        let mut c = heap.begin_collection_of(CollectionKind::Minor, |t| {
            t.mark(table);
            t.mark(young_key);
        });
        assert_eq!(c.kind(), CollectionKind::Minor);
        // Old cells count as marked.
        assert!(c.is_marked(old_key) && c.is_marked(table));
        loop {
            let mut changed = false;
            for &(k, v) in &entries {
                if c.is_marked(k) && !c.is_marked(v) {
                    changed |= c.mark(v);
                }
            }
            if !changed {
                break;
            }
        }
        assert_eq!(c.finish(), 2);
        assert!(heap.contains(v1) && heap.contains(v2));
        assert!(!heap.contains(dead_key) && !heap.contains(v3));
    }

    #[test]
    fn verification_reports_reachable_cells_freed_by_a_minor_collection() {
        let mut heap: Heap<Gen> = Heap::new();
        heap.set_verify(true);
        let old = gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| t.mark(old));
        let young = gen_node(&mut heap, vec![]);
        heap.get_mut(old).edges.push(young);
        heap.collect_minor(|t| t.mark(old));
        let bad = heap
            .begin_verification(|t| t.mark(old))
            .finish_verification();
        assert!(bad.is_empty());
        // A missing barrier: the edge is hidden from the minor collection.
        let lost = gen_node(&mut heap, vec![]);
        let mut hidden = vec![lost];
        heap.collect_minor(|t| t.mark(old));
        assert!(!heap.contains(lost));
        // The verification pass marks from the real graph.
        std::mem::swap(&mut heap.get_mut(old).edges, &mut hidden);
        let bad = heap
            .begin_verification(|t| t.mark(old))
            .finish_verification();
        assert_eq!(bad, [lost]);
        // Verification leaves no marks behind.
        assert_eq!(heap.collect_minor(|t| t.mark(old)), 0);
    }

    #[test]
    fn non_generational_heaps_always_collect_fully() {
        let mut heap: Heap<Gen> = Heap::new();
        heap.set_generational(false);
        let a = gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| t.mark(a));
        assert!(!heap.is_old(a));
        let s = heap.stats();
        assert_eq!((s.minor_collections, s.full_collections), (0, 1));
        heap.get_mut(a);
        assert_eq!(heap.stats().remembered, 0);
        assert_eq!(heap.collect_minor(|_| {}), 1);
        // Turning it on makes the existing cells old.
        let b = gen_node(&mut heap, vec![]);
        heap.set_generational(true);
        assert!(heap.is_old(b));
        assert_eq!(heap.collect_minor(|_| {}), 0);
        assert_eq!(heap.collect(|_| {}), 1);
    }

    #[test]
    fn adaptive_nursery() {
        let mut heap: Heap<Gen> = Heap::new();
        let keep: Vec<Handle> = (0..100_000).map(|_| gen_node(&mut heap, vec![])).collect();
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        // Garbage and few roots: the smallest nursery.
        for _ in 0..1000 {
            gen_node(&mut heap, vec![]);
        }
        heap.collect_minor(|t| t.mark(keep[0]));
        assert_eq!(heap.nursery, NURSERY_MIN);
        // Many roots: amortized over a larger nursery.
        for _ in 0..1000 {
            gen_node(&mut heap, vec![]);
        }
        heap.collect_minor(|t| keep[..5000].iter().for_each(|&h| t.mark(h)));
        assert_eq!(heap.nursery, 5000 * NURSERY_WORK_FACTOR);
        // Survivors count too; tracing them does not (a young chain of
        // 8000 cells: 8000 survivors, one root mark; as much garbage).
        let mut last = gen_node(&mut heap, vec![]);
        for _ in 0..7999 {
            last = gen_node(&mut heap, vec![last]);
            gen_node(&mut heap, vec![]);
        }
        gen_node(&mut heap, vec![]);
        heap.collect_minor(|t| t.mark(last));
        assert_eq!(heap.nursery, NURSERY_WORK_FACTOR + 2 * 8000);
        // Never more than the live heap.
        heap.collect_minor(|t| t.add_work(1_000_000));
        assert_eq!(heap.nursery, heap.stats().live);
    }

    #[test]
    fn premature_promotion_grows_the_nursery() {
        let mut heap: Heap<Gen> = Heap::new();
        let keep: Vec<Handle> = (0..20_000).map(|_| gen_node(&mut heap, vec![])).collect();
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        // Cells that survive one minor collection (with as much garbage)
        // and die soon after.
        let promote = |heap: &mut Heap<Gen>| {
            let short: Vec<Handle> = (0..NURSERY_MIN)
                .map(|_| {
                    gen_node(heap, vec![]);
                    gen_node(heap, vec![])
                })
                .collect();
            heap.collect_minor(|t| short.iter().for_each(|&h| t.mark(h)));
        };
        promote(&mut heap);
        let before = heap.nursery;
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        assert_eq!(heap.nursery_boost, 4);
        promote(&mut heap);
        assert!(heap.nursery >= before * 4, "{} {before}", heap.nursery);
        // Promoted cells that live on: back to the small nursery.
        let mut all = keep.clone();
        for _ in 0..3 {
            let more: Vec<Handle> = (0..NURSERY_MIN)
                .map(|_| gen_node(&mut heap, vec![]))
                .collect();
            for _ in 0..NURSERY_MIN {
                gen_node(&mut heap, vec![]);
            }
            heap.collect_minor(|t| all.iter().chain(&more).for_each(|&h| t.mark(h)));
            all.extend(more);
            heap.collect(|t| all.iter().for_each(|&h| t.mark(h)));
        }
        assert_eq!(heap.nursery_boost, 1);
    }

    #[test]
    fn collection_policy() {
        let mut heap: Heap<Gen> = Heap::new();
        assert_eq!(heap.collection_due(), None);
        let keep: Vec<Handle> = (0..NURSERY_MIN)
            .map(|_| gen_node(&mut heap, vec![]))
            .collect();
        assert_eq!(heap.collection_due(), Some(CollectionKind::Minor));
        heap.collect_minor(|t| keep.iter().for_each(|&h| t.mark(h)));
        assert_eq!(heap.collection_due(), None);
        // Promotions past the old-generation limit make the next one full.
        let more: Vec<Handle> = (0..OLD_LIMIT_MIN)
            .map(|_| gen_node(&mut heap, vec![]))
            .collect();
        heap.collect_minor(|t| keep.iter().chain(&more).for_each(|&h| t.mark(h)));
        for _ in 0..heap.nursery {
            gen_node(&mut heap, vec![]);
        }
        assert_eq!(heap.collection_due(), Some(CollectionKind::Full));
        // (Also because everything survived: full collections until most
        // young cells die again.)
        assert!(heap.full_pacing);
        heap.collect(|t| keep.iter().chain(&more).for_each(|&h| t.mark(h)));
        assert!(!heap.full_pacing);
        assert!(heap.old_limit > heap.stats().live);
        for _ in 0..heap.nursery {
            gen_node(&mut heap, vec![]);
        }
        assert_eq!(heap.collection_due(), Some(CollectionKind::Minor));
        heap.set_stress(true);
        assert!(heap.should_collect());
    }

    #[test]
    fn minor_pacing_stops_at_the_old_limit() {
        let mut heap: Heap<Gen> = Heap::new();
        // A full collection that leaves a live heap (the old limit is
        // twice that), then those cells die.
        let keep: Vec<Handle> = (0..4 * NURSERY_MAX)
            .map(|_| gen_node(&mut heap, vec![]))
            .collect();
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        let limit = heap.old_limit;
        // Minor collections promote cells (dead by the end) until the old
        // generation is near its limit.
        let mut mid = Vec::new();
        while heap.stats.live + heap.nursery < limit {
            mid.extend((0..heap.nursery).map(|_| gen_node(&mut heap, vec![])));
            heap.collect_minor(|t| mid.iter().for_each(|&h| t.mark(h)));
        }
        // One minor collection where all young cells survive.
        mid.extend((0..heap.nursery).map(|_| gen_node(&mut heap, vec![])));
        heap.collect_minor(|t| mid.iter().for_each(|&h| t.mark(h)));
        assert!(heap.full_pacing);
        // The full collection comes at the old limit, not after twice the
        // (mostly dead) heap.
        assert!(heap.nursery <= NURSERY_MIN.max(limit.saturating_sub(heap.stats.live)));
        assert!(heap.nursery < heap.stats.live);
        for _ in 0..heap.nursery {
            gen_node(&mut heap, vec![]);
        }
        assert_eq!(heap.collection_due(), Some(CollectionKind::Full));
        drop(keep);
    }

    /// A peak of cells, dropped: the table gives its tail back after the
    /// demand estimate decays, and a stale handle into the released part
    /// never matches a cell allocated there later.
    #[test]
    fn table_shrinks_after_a_peak() {
        let mut heap = Heap::new();
        let keep: Vec<Handle> = (0..1000).map(|_| node(&mut heap, vec![])).collect();
        let peak: Vec<Handle> = (0..200_000).map(|_| node(&mut heap, vec![])).collect();
        let roots = |t: &mut Tracer| keep.iter().for_each(|&h| t.mark(h));
        // At the peak's collection the table still covers the demand.
        heap.collect(roots);
        assert_eq!(heap.slot_count(), 201_000);
        assert_eq!(heap.stats().table_trims, 0);
        // The demand halves with each full collection until a cut pays.
        let mut collections = 0;
        while heap.slot_count() > TABLE_MIN {
            heap.collect(roots);
            collections += 1;
            assert!(collections < 16, "the table never shrank");
        }
        assert!(heap.stats().table_trims >= 1);
        assert_eq!(heap.stats().slots_released, 201_000 - heap.slot_count());
        assert_eq!(heap.raw_len(), heap.slot_count());
        assert_eq!(heap.stats().slots_peak, 201_000);
        // Released slots: stale handles are past the table, then, once it
        // grows back, below a newer generation.
        let stale = peak[150_000];
        assert!(!heap.contains(stale) && heap.try_get(stale).is_none());
        let again: Vec<Handle> = (0..200_000).map(|_| node(&mut heap, vec![])).collect();
        let reused = again
            .iter()
            .find(|h| h.index() == stale.index())
            .expect("the slot is allocated again");
        assert!(reused.generation() > stale.generation());
        assert!(!heap.contains(stale) && heap.contains(*reused));
        for &h in &keep {
            assert!(heap.contains(h));
        }
    }

    /// After a full collection the lowest free slot is allocated first.
    #[test]
    fn full_collections_allocate_low_slots_first() {
        let mut heap = Heap::new();
        let all: Vec<Handle> = (0..100).map(|_| node(&mut heap, vec![])).collect();
        let live: Vec<Handle> = all.iter().copied().step_by(3).collect();
        heap.collect(|t| live.iter().for_each(|&h| t.mark(h)));
        let next: Vec<u32> = (0..5).map(|_| node(&mut heap, vec![]).index()).collect();
        assert_eq!(next, [1, 2, 4, 5, 7]);
    }

    /// A heap that keeps returning to its peak keeps its table.
    #[test]
    fn table_keeps_a_recurring_peak() {
        let mut heap = Heap::new();
        let keep = node(&mut heap, vec![]);
        for _ in 0..6 {
            for _ in 0..100_000 {
                node(&mut heap, vec![]);
            }
            heap.collect(|t| t.mark(keep));
        }
        assert_eq!(heap.stats().table_trims, 0);
        assert_eq!(heap.slot_count(), 100_001);
    }

    /// [`Heap::shrink_table`] cuts back to the last live cell at once.
    #[test]
    fn shrink_table_cuts_to_the_live_cells() {
        let mut heap = Heap::new();
        let keep: Vec<Handle> = (0..20_000).map(|_| node(&mut heap, vec![])).collect();
        for _ in 0..100_000 {
            node(&mut heap, vec![]);
        }
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        assert_eq!(heap.slot_count(), 120_000);
        assert_eq!(heap.occupied_end(), 20_000);
        assert_eq!(heap.shrink_table(), 100_000);
        assert_eq!(heap.slot_count(), 20_000);
        assert!(keep.iter().all(|&h| heap.contains(h)));
        // Nothing more to give back.
        assert_eq!(heap.shrink_table(), 0);
    }

    /// A cell about as large as the VM's (144-byte slots).
    struct Big {
        edges: Vec<Handle>,
        _pad: [u64; 14],
    }

    impl Trace for Big {
        fn trace(&self, t: &mut Tracer) {
            self.edges.trace(t);
        }
    }

    fn big(heap: &mut Heap<Big>) -> Handle {
        heap.alloc(Big {
            edges: Vec::new(),
            _pad: [7; 14],
        })
    }

    /// A peak whose free slots stay scattered below live cells (the table
    /// cannot be cut): full collections decommit the empty chunks once the
    /// demand decays, allocation uses the committed free slots first and
    /// then writes decommitted chunks back, and stale handles into them
    /// never match.
    #[test]
    fn scattered_free_slots_are_decommitted_and_reused() {
        let mut heap = Heap::new();
        let mut keep = Vec::new();
        let mut peak = Vec::new();
        for i in 0..300_000 {
            let h = big(&mut heap);
            // One cell in 4 Ki stays: every chunk of 256 slots but those
            // keeps a cell, the table's top included.
            if i % 4096 == 4095 {
                keep.push(h);
            } else {
                peak.push(h);
            }
        }
        let len = heap.slot_count();
        let roots = |t: &mut Tracer| keep.iter().for_each(|&h| t.mark(h));
        // The demand estimate halves at every full collection.
        for _ in 0..16 {
            heap.collect(roots);
        }
        assert_eq!(heap.slot_count(), len, "the top cell keeps the table");
        let d = heap.stats().slots_decommitted;
        assert!(d >= len / 2, "{d} of {len} slots decommitted");
        assert!(heap.table_bytes() < len * std::mem::size_of::<Slot<Big>>() / 2);
        // Stale handles read free slots, committed or not.
        assert!(
            peak.iter()
                .all(|&h| !heap.contains(h) && heap.try_get(h).is_none())
        );
        // Allocation takes the committed free slots first.
        let committed_free = len - d - keep.len();
        let first: Vec<Handle> = (0..committed_free).map(|_| big(&mut heap)).collect();
        assert_eq!(heap.stats().slots_decommitted, d);
        assert!(
            first
                .iter()
                .all(|h| !heap.is_decommitted(h.index() as usize / DECOMMIT_CHUNK))
        );
        // Then the decommitted chunks, before the table grows.
        let again: Vec<Handle> = (0..d).map(|_| big(&mut heap)).collect();
        assert_eq!(heap.slot_count(), len);
        assert_eq!(heap.stats().slots_decommitted, 0);
        let mut by_index = std::collections::HashMap::new();
        for h in first.iter().chain(&again) {
            assert!(
                by_index.insert(h.index(), *h).is_none(),
                "slot handed out twice"
            );
        }
        for &s in &peak {
            let now = by_index[&s.index()];
            assert!(now.generation() > s.generation(), "{s:?} vs {now:?}");
            assert!(!heap.contains(s) && heap.contains(now));
        }
        for &h in &keep {
            assert!(heap.contains(h));
            assert_eq!(heap.get(h)._pad, [7; 14]);
        }
        // Everything is in use: the next cell grows the table.
        big(&mut heap);
        assert_eq!(heap.slot_count(), len + 1);
    }

    /// After allocation wrote decommitted chunks again, the next full
    /// collections wait before decommitting (the demand swings).
    #[test]
    fn decommit_waits_after_chunks_are_written_again() {
        let mut heap = Heap::new();
        let mut keep = Vec::new();
        for i in 0..300_000 {
            let h = big(&mut heap);
            if i % 4096 == 4095 {
                keep.push(h);
            }
        }
        let roots = |keep: &[Handle], t: &mut Tracer| keep.iter().for_each(|&h| t.mark(h));
        for _ in 0..16 {
            heap.collect(|t| roots(&keep, t));
        }
        let d = heap.stats().slots_decommitted;
        assert!(d > 0);
        // Fill the table again (the decommitted chunks included), then let
        // it all die.
        let len = heap.slot_count();
        while heap.stats().slots_decommitted > 0 {
            big(&mut heap);
        }
        assert_eq!(heap.slot_count(), len);
        let recommitted = heap.stats().chunks_recommitted;
        assert_eq!(recommitted * DECOMMIT_CHUNK, d);
        let before = heap.stats().chunks_decommitted;
        heap.collect(|t| roots(&keep, t));
        assert_eq!(
            heap.stats().chunks_decommitted,
            before,
            "the first full waits"
        );
        // Without more churn, the wait runs out and decommitting resumes.
        for _ in 0..DECOMMIT_WAIT_MAX {
            heap.collect(|t| roots(&keep, t));
        }
        assert!(heap.stats().chunks_decommitted > before);
    }

    /// [`Heap::shrink_table`] also decommits the free chunks below the
    /// last live cell; the cells allocated since the last collection (on
    /// the free list) are kept.
    #[test]
    fn shrink_table_decommits_free_chunks() {
        let mut heap = Heap::new();
        let all: Vec<Handle> = (0..100_000).map(|_| big(&mut heap)).collect();
        let keep = [all[0], all[99_999]];
        heap.collect(|t| keep.iter().for_each(|&h| t.mark(h)));
        let young: Vec<Handle> = (0..1000).map(|_| big(&mut heap)).collect();
        assert!(heap.shrink_table() > 80_000);
        assert_eq!(heap.slot_count(), 100_000);
        for &h in keep.iter().chain(&young) {
            assert!(heap.contains(h));
        }
        let more: Vec<Handle> = (0..98_998).map(|_| big(&mut heap)).collect();
        assert_eq!(heap.slot_count(), 100_000);
        let mut seen: Vec<u32> = more
            .iter()
            .chain(&young)
            .chain(&keep)
            .map(|h| h.index())
            .collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 100_000);
    }

    /// Slots retired at the last generation are never allocated again,
    /// also through the lazy refill of the free list.
    #[test]
    fn retired_slots_stay_retired_after_full_collections() {
        let mut heap = Heap::new();
        let first = node(&mut heap, vec![]);
        let keep = node(&mut heap, vec![]);
        // Walk slot 0 up to the last generation.
        let mut h = first;
        while h.generation() < MAX_GENERATION {
            heap.collect(|t| t.mark(keep));
            h = node(&mut heap, vec![]);
            assert_eq!(h.index(), first.index());
        }
        heap.collect(|t| t.mark(keep));
        for _ in 0..10 {
            let n = node(&mut heap, vec![]);
            assert_ne!(n.index(), first.index());
        }
        heap.collect(|t| t.mark(keep));
        assert_eq!(heap.occupied_end(), 2);
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    /// Slot cells with edges; compact cells whose slot words are handles
    /// (`1 << 63 | generation << 32 | index`) or plain numbers.
    struct C {
        edges: Vec<Handle>,
    }

    fn word_of(h: Handle) -> u64 {
        1 << 63 | u64::from(h.generation()) << 32 | u64::from(h.index())
    }

    impl Trace for C {
        fn trace(&self, t: &mut Tracer) {
            self.edges.trace(t);
        }
        fn trace_compact(words: &[u64], t: &mut Tracer) {
            for &w in words {
                if w >> 63 != 0 {
                    t.mark(Handle::from_parts(w as u32, (w >> 32) as u32 & 0xFFFF));
                }
            }
        }
    }

    /// A compact cell with `slots` (capacity: their number) and shape 7.
    fn cell(heap: &mut Heap<C>, slots: &[u64]) -> Handle {
        let class = class_for(slots.len().max(2)).expect("small");
        let cap = class_capacity(class);
        let epoch = (heap.stats().collections % 0xFFFF) as u32;
        let w = heap.compact_mut().alloc(class);
        let words = heap.compact_mut().words_mut(w, 2 + cap);
        words[0] = header::make(7, epoch, 0, cap);
        words[1] = 0;
        for (i, x) in words[2..].iter_mut().enumerate() {
            *x = slots.get(i).copied().unwrap_or(0);
        }
        Handle::from_parts(w as u32 | COMPACT_BIT, epoch)
    }

    fn set_slot(heap: &mut Heap<C>, h: Handle, i: usize, v: u64) {
        let w = h.compact_word();
        heap.compact_mut().barrier(w);
        heap.compact_mut().set_word(w + 2 + i, v);
    }

    #[test]
    fn size_classes() {
        assert_eq!(class_for(0), Some(0));
        assert_eq!(class_for(2), Some(0));
        assert_eq!(class_for(3), Some(1));
        assert_eq!(class_for(6), Some(2));
        assert_eq!(class_for(30), Some(8));
        assert_eq!(class_for(31), None);
        assert_eq!(class_capacity(8), MAX_CAPACITY);
        let h = header::make(42, 0xFFFE, header::OLD, 14);
        assert_eq!(
            (
                header::shape(h),
                header::epoch(h),
                header::flags(h),
                header::capacity(h)
            ),
            (42, 0xFFFE, header::OLD, 14)
        );
    }

    #[test]
    fn minor_collections_keep_reachable_compact_cells_and_reuse_dead_ones() {
        let mut heap: Heap<C> = Heap::new();
        let keep = cell(&mut heap, &[1, 2]);
        let dead: Vec<Handle> = (0..100).map(|_| cell(&mut heap, &[3, 4])).collect();
        // A slot cell keeps a compact one, which keeps another.
        let inner = cell(&mut heap, &[5]);
        let outer = cell(&mut heap, &[word_of(inner)]);
        let root = heap.alloc(C { edges: vec![outer] });
        assert!(heap.contains(keep) && heap.contains(dead[0]));
        heap.collect_minor(|t| {
            t.mark(keep);
            t.mark(root);
        });
        let s = heap.compact().stats();
        assert_eq!(s.live_cells, 3);
        assert_eq!(s.last_promoted, 3);
        for h in [keep, inner, outer] {
            assert!(heap.contains(h) && heap.is_old(h), "{h:?}");
        }
        assert!(dead.iter().all(|&h| !heap.contains(h)));
        // The dead cells' words are handed out again, with a new epoch.
        let again = cell(&mut heap, &[9, 9]);
        assert!(
            dead.iter()
                .any(|d| d.compact_word() == again.compact_word())
        );
        assert!(!dead.iter().any(|&d| heap.contains(d)));
        assert!(heap.contains(again));
        // A full collection without roots frees everything, blocks too.
        heap.collect(|_| {});
        let s = heap.compact().stats();
        assert_eq!(s.live_cells, 0);
        assert_eq!(s.blocks_in_use, 0);
        assert!(s.blocks_freed >= 1);
    }

    #[test]
    fn cells_allocated_since_a_collection_are_never_handed_out_twice() {
        let mut heap: Heap<C> = Heap::new();
        // Fill several blocks with alternately live and dead cells.
        let all: Vec<Handle> = (0..3000).map(|i| cell(&mut heap, &[i])).collect();
        let live: Vec<Handle> = all.iter().copied().step_by(2).collect();
        heap.collect_minor(|t| {
            for &h in &live {
                t.mark(h);
            }
        });
        let mut seen = std::collections::HashSet::new();
        for h in &live {
            seen.insert(h.compact_word());
        }
        for _ in 0..4000 {
            let h = cell(&mut heap, &[0]);
            assert!(
                seen.insert(h.compact_word()),
                "word {} reused",
                h.compact_word()
            );
        }
        // The live cells kept their words.
        for (k, h) in live.iter().enumerate() {
            assert!(heap.contains(*h));
            assert_eq!(heap.compact().word(h.compact_word() + 2), 2 * k as u64);
        }
    }

    #[test]
    fn the_write_barrier_keeps_young_cells_stored_into_old_compact_ones() {
        let mut heap: Heap<C> = Heap::new();
        let old = cell(&mut heap, &[0, 0]);
        heap.collect_minor(|t| t.mark(old));
        assert!(heap.is_old(old));
        let young = cell(&mut heap, &[1]);
        let young_slot = heap.alloc(C { edges: Vec::new() });
        set_slot(&mut heap, old, 0, word_of(young));
        set_slot(&mut heap, old, 1, word_of(young_slot));
        assert!(heap.is_remembered(old));
        assert_eq!(heap.compact().stats().remembered, 1);
        heap.collect_minor(|t| t.mark(old));
        assert!(heap.contains(young) && heap.contains(young_slot));
        assert!(!heap.is_remembered(old));
        // Without the barrier the minor collection would not see it.
        let lost = cell(&mut heap, &[2]);
        heap.compact_mut()
            .set_word(old.compact_word() + 2, word_of(lost));
        heap.collect_minor(|t| t.mark(old));
        assert!(!heap.contains(lost));
    }

    #[test]
    fn slot_cells_and_compact_cells_refer_to_each_other_across_full_collections() {
        let mut heap: Heap<C> = Heap::new();
        let a = heap.alloc(C { edges: Vec::new() });
        let b = cell(&mut heap, &[word_of(a)]);
        let root = heap.alloc(C { edges: vec![b] });
        heap.collect(|t| t.mark(root));
        assert!(heap.contains(a) && heap.contains(b) && heap.contains(root));
        heap.collect(|_| {});
        assert!(!heap.contains(a) && !heap.contains(b));
    }

    #[test]
    fn poison_mode_poisons_dead_cells_and_never_reuses_them() {
        let mut heap: Heap<C> = Heap::new();
        heap.set_stress(true);
        let dead = cell(&mut heap, &[1]);
        let live = cell(&mut heap, &[2]);
        heap.collect_minor(|t| t.mark(live));
        assert_eq!(
            header::shape(heap.compact().word(dead.compact_word())),
            header::POISON
        );
        assert!(!heap.contains(dead));
        for _ in 0..2000 {
            let h = cell(&mut heap, &[0]);
            assert_ne!(h.compact_word(), dead.compact_word());
        }
        // Old cells too, at a full collection.
        heap.collect(|_| {});
        assert_eq!(
            header::shape(heap.compact().word(live.compact_word())),
            header::POISON
        );
    }

    #[test]
    fn verification_reports_reachable_compact_cells_that_were_freed() {
        let mut heap: Heap<C> = Heap::new();
        heap.set_verify(true);
        let lost = cell(&mut heap, &[1]);
        heap.collect_minor(|_| {});
        let bad = heap
            .begin_verification(|t| t.mark(lost))
            .finish_verification();
        assert_eq!(bad, vec![lost]);
        let fine = cell(&mut heap, &[1]);
        heap.collect_minor(|t| t.mark(fine));
        let bad = heap
            .begin_verification(|t| t.mark(fine))
            .finish_verification();
        assert!(bad.is_empty());
        assert!(heap.contains(fine));
    }

    #[test]
    fn the_precise_barrier_sees_young_compact_cells_stored_into_old_slot_cells() {
        let mut heap: Heap<C> = Heap::new();
        let old = heap.alloc(C { edges: Vec::new() });
        heap.collect_minor(|t| t.mark(old));
        let young = cell(&mut heap, &[1]);
        heap.get_mut_storing(old, Some(young)).edges.push(young);
        assert!(heap.is_remembered(old));
        heap.collect_minor(|t| t.mark(old));
        assert!(heap.contains(young) && heap.is_old(young));
        // An old compact cell needs no barrier.
        let old2 = heap.alloc(C { edges: Vec::new() });
        heap.collect_minor(|t| {
            t.mark(old);
            t.mark(old2);
        });
        heap.get_mut_storing(old2, Some(young)).edges.push(young);
        assert!(!heap.is_remembered(old2));
    }

    #[test]
    fn compact_allocations_count_toward_the_nursery() {
        let mut heap: Heap<C> = Heap::new();
        heap.set_nursery(Some(100));
        for _ in 0..99 {
            cell(&mut heap, &[0]);
        }
        assert_eq!(heap.collection_due(), None);
        cell(&mut heap, &[0]);
        assert_eq!(heap.collection_due(), Some(CollectionKind::Minor));
    }

    #[test]
    fn collections_weak_processing_sees_compact_marks() {
        let mut heap: Heap<C> = Heap::new();
        let key = cell(&mut heap, &[0]);
        let val = cell(&mut heap, &[0]);
        let mut c = heap.begin_collection(|t| t.mark(key));
        assert!(c.is_marked(key));
        assert!(!c.is_marked(val));
        assert!(c.mark(val));
        assert!(!c.mark(val));
        c.finish();
        assert!(heap.contains(key) && heap.contains(val));
    }
}
