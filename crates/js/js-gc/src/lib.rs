//! oxide-js: precise tracing garbage collector with a moving-ready handle/rooting API.
//!
//! # Design (decision D-05)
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
//!   instead of silently aliasing a newer cell. In [`Heap::set_stress`]
//!   mode freed slots are never reused and the owner is told to collect at
//!   every safepoint, which flushes out missing roots in tests.
//! * **Mark-sweep first.** The phase-1 collector is non-moving mark-sweep
//!   over the slot table with a free list. Weak containers (ephemerons) are
//!   supported by splitting a collection into [`Heap::begin_collection`],
//!   [`Collection::is_marked`]/[`Collection::mark`] fix-point iterations by
//!   the owner, and [`Collection::finish`].
//! * **External references.** Cells can report embedder-defined ids (for
//!   example DOM nodes that live outside this heap) with
//!   [`Tracer::external`]. The owner drains them with
//!   [`Collection::take_externals`], marks the cells those external objects
//!   keep alive with [`Collection::with_tracer`], and repeats until no new
//!   externals appear. This is how JS wrappers and DOM nodes share one
//!   lifetime model without reference counting.
//!
//! The crate contains no `unsafe` code.

#![forbid(unsafe_code)]

use std::fmt;

/// A reference to a cell in a [`Heap`]. Copyable and stable across
/// collections (as long as the cell is reachable).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle {
    index: u32,
    generation: u32,
}

impl Handle {
    /// The slot index (useful as a hash key or for debugging).
    pub fn index(self) -> u32 {
        self.index
    }

    /// The slot generation.
    pub fn generation(self) -> u32 {
        self.generation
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

/// Collects marked handles during a collection.
#[derive(Debug, Default)]
pub struct Tracer {
    gray: Vec<u32>,
    marks: Vec<u64>,
    generations: Vec<u32>,
    externals: Vec<u64>,
    /// The cell whose [`Trace::trace`] is running (`u32::MAX` while roots
    /// are traced).
    current: u32,
    weak: Vec<Handle>,
}

impl Tracer {
    /// Reports an *external* reference: an embedder-defined id (for example
    /// a DOM node) held by a marked cell. The owner drains these with
    /// [`Collection::take_externals`] and marks whatever they keep alive,
    /// iterating to a fix-point (see the crate docs).
    pub fn external(&mut self, id: u64) {
        self.externals.push(id);
    }

    /// Reports that the cell being traced is a *weak container* (for
    /// example an ephemeron table) whose weak edges it did not mark. The
    /// owner drains these with [`Collection::take_weak_containers`], marks
    /// what the live entries keep alive (to a fix-point) and clears the dead
    /// entries once the collection is finished. Only meaningful from a
    /// cell's [`Trace::trace`]; ignored while roots are traced.
    pub fn weak_container(&mut self) {
        let i = self.current;
        if let Some(&generation) = self.generations.get(i as usize) {
            self.weak.push(Handle {
                index: i,
                generation,
            });
        }
    }

    /// Marks `handle` as reachable. Stale handles are ignored.
    pub fn mark(&mut self, handle: Handle) {
        let i = handle.index as usize;
        if self.generations.get(i) != Some(&handle.generation) {
            return;
        }
        let (word, bit) = (i / 64, 1u64 << (i % 64));
        if self.marks[word] & bit == 0 {
            self.marks[word] |= bit;
            self.gray.push(handle.index);
        }
    }

    fn is_marked(&self, index: u32) -> bool {
        let i = index as usize;
        self.marks
            .get(i / 64)
            .is_some_and(|w| w & (1u64 << (i % 64)) != 0)
    }
}

/// A heap slot. The layout is defined (`repr(C, u32)`: a `u32` tag at
/// offset 0, then the variant's fields), so that code generated at run
/// time can read cells (see [`Heap::raw_layout`]).
#[repr(C, u32)]
enum Slot<T> {
    Occupied { generation: u32, value: T } = 0,
    Free { generation: u32 } = 1,
}

/// Where a [`Heap`]'s cells are in memory, for code that reads them
/// directly (the oxide-js baseline JIT). Cell `i` starts at
/// `base + i * stride`, where `base` is the `usize` stored at offset
/// `base_offset` of the heap (it changes when the heap grows, so it must
/// be re-read after anything that may allocate). A cell is live with
/// generation `g` iff its `u32` at `tag_offset` is `occupied` and its
/// `u32` at `generation_offset` is `g`; its value is at `value_offset`.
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
}

/// Statistics about the heap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Live (allocated, not yet swept) cells.
    pub live: usize,
    /// Cells allocated since the last collection.
    pub allocated_since_gc: usize,
    /// Number of completed collections.
    pub collections: usize,
    /// Cells freed by the last collection.
    pub last_freed: usize,
}

/// A garbage-collected heap of `T` cells.
pub struct Heap<T> {
    slots: Vec<Slot<T>>,
    /// The address of `slots`' buffer (see [`RawLayout`]).
    base: usize,
    free: Vec<u32>,
    stats: HeapStats,
    threshold: usize,
    stress: bool,
    limit: Option<usize>,
}

impl<T> fmt::Debug for Heap<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heap")
            .field("slots", &self.slots.len())
            .field("stats", &self.stats)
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

const INITIAL_THRESHOLD: usize = 64 * 1024;

impl<T: Trace> Heap<T> {
    /// Creates an empty heap.
    pub fn new() -> Self {
        let slots = Vec::new();
        Heap {
            base: slots.as_ptr() as usize,
            slots,
            free: Vec::new(),
            stats: HeapStats::default(),
            threshold: INITIAL_THRESHOLD,
            stress: false,
            limit: None,
        }
    }

    /// Enables or disables stress mode: freed slots are never reused (so a
    /// stale handle is always detected) and [`Heap::should_collect`] is
    /// always true.
    pub fn set_stress(&mut self, stress: bool) {
        self.stress = stress;
    }

    /// Whether stress mode is enabled.
    pub fn stress(&self) -> bool {
        self.stress
    }

    /// Sets a maximum number of live cells (`None` = unlimited).
    pub fn set_limit(&mut self, limit: Option<usize>) {
        self.limit = limit;
    }

    /// Heap statistics.
    pub fn stats(&self) -> HeapStats {
        self.stats
    }

    /// Whether enough has been allocated since the last collection that the
    /// owner should collect at its next safepoint.
    pub fn should_collect(&self) -> bool {
        self.stress || self.stats.allocated_since_gc >= self.threshold
    }

    /// Allocates a cell. Never collects (collections only happen when the
    /// owner calls [`Heap::collect`] at a safepoint).
    pub fn alloc(&mut self, value: T) -> Handle {
        self.stats.live += 1;
        self.stats.allocated_since_gc += 1;
        if !self.stress
            && let Some(index) = self.free.pop()
        {
            let slot = &mut self.slots[index as usize];
            let generation = match slot {
                Slot::Free { generation } => *generation,
                Slot::Occupied { .. } => unreachable!("free list holds an occupied slot"),
            };
            *slot = Slot::Occupied { generation, value };
            return Handle { index, generation };
        }
        let index = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
        self.slots.push(Slot::Occupied {
            generation: 0,
            value,
        });
        self.base = self.slots.as_ptr() as usize;
        Handle {
            index,
            generation: 0,
        }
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
        let (slot, generation, value) = self.slots.iter().find_map(|s| match s {
            Slot::Occupied { generation, value } => Some((
                std::ptr::from_ref(s) as usize,
                std::ptr::from_ref(generation) as usize,
                std::ptr::from_ref(value) as usize,
            )),
            Slot::Free { .. } => None,
        })?;
        Some(RawLayout {
            base_offset: std::mem::offset_of!(Self, base),
            stride: std::mem::size_of::<Slot<T>>(),
            tag_offset: 0,
            occupied: 0,
            generation_offset: generation - slot,
            value_offset: value - slot,
        })
    }

    /// The address of the cell array (see [`RawLayout`]).
    pub fn raw_base(&self) -> usize {
        self.base
    }

    /// Whether `handle` refers to a live cell.
    pub fn contains(&self, handle: Handle) -> bool {
        matches!(self.slots.get(handle.index as usize),
            Some(Slot::Occupied { generation, .. }) if *generation == handle.generation)
    }

    /// Borrows a cell.
    ///
    /// # Panics
    /// If the handle is stale (its cell was collected). That is a rooting
    /// bug in the owner.
    pub fn get(&self, handle: Handle) -> &T {
        match self.slots.get(handle.index as usize) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => value,
            _ => stale(handle),
        }
    }

    /// Mutably borrows a cell. Panics like [`Heap::get`].
    pub fn get_mut(&mut self, handle: Handle) -> &mut T {
        match self.slots.get_mut(handle.index as usize) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => value,
            _ => stale(handle),
        }
    }

    /// Borrows a cell, or `None` if the handle is stale.
    pub fn try_get(&self, handle: Handle) -> Option<&T> {
        match self.slots.get(handle.index as usize) {
            Some(Slot::Occupied { generation, value }) if *generation == handle.generation => {
                Some(value)
            }
            _ => None,
        }
    }

    /// Starts a collection: `roots` must mark every root. Returns a
    /// [`Collection`] on which the owner may process weak containers before
    /// calling [`Collection::finish`].
    pub fn begin_collection(&mut self, roots: impl FnOnce(&mut Tracer)) -> Collection<'_, T> {
        let n = self.slots.len();
        let mut tracer = Tracer {
            gray: Vec::new(),
            marks: vec![0; n.div_ceil(64)],
            externals: Vec::new(),
            current: u32::MAX,
            weak: Vec::new(),
            generations: self
                .slots
                .iter()
                .map(|s| match s {
                    Slot::Occupied { generation, .. } => *generation,
                    // Free slots never match a handle generation.
                    Slot::Free { generation } => generation.wrapping_add(1) | 0x8000_0000,
                })
                .collect(),
        };
        roots(&mut tracer);
        let mut c = Collection { heap: self, tracer };
        c.drain();
        c
    }

    /// Runs a full collection with no weak-container processing.
    pub fn collect(&mut self, roots: impl FnOnce(&mut Tracer)) -> usize {
        self.begin_collection(roots).finish()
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
}

impl<T> fmt::Debug for Collection<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Collection")
            .field("gray", &self.tracer.gray.len())
            .finish()
    }
}

impl<T: Trace> Collection<'_, T> {
    fn drain(&mut self) {
        while let Some(i) = self.tracer.gray.pop() {
            if let Slot::Occupied { value, .. } = &self.heap.slots[i as usize] {
                self.tracer.current = i;
                value.trace(&mut self.tracer);
            }
        }
        self.tracer.current = u32::MAX;
    }

    /// Whether `handle` has been found reachable so far.
    pub fn is_marked(&self, handle: Handle) -> bool {
        self.heap.contains(handle) && self.tracer.is_marked(handle.index)
    }

    /// Marks `handle` (and everything reachable from it). Returns whether it
    /// was newly marked.
    pub fn mark(&mut self, handle: Handle) -> bool {
        if self.is_marked(handle) || !self.heap.contains(handle) {
            return false;
        }
        self.tracer.mark(handle);
        self.drain();
        true
    }

    /// Marks everything a value traces (used for ephemeron values).
    pub fn mark_value(&mut self, value: &impl Trace) {
        value.trace(&mut self.tracer);
        self.drain();
    }

    /// Runs `f` with the tracer (to mark more roots or values) and then
    /// marks everything reachable from what it marked.
    pub fn with_tracer(&mut self, f: impl FnOnce(&mut Tracer)) {
        f(&mut self.tracer);
        self.drain();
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

    /// Read access to the heap during weak processing.
    pub fn heap(&self) -> &Heap<T> {
        self.heap
    }

    /// Frees every unmarked cell. Returns the number of cells freed.
    pub fn finish(self) -> usize {
        let Collection { heap, tracer } = self;
        let mut freed = 0;
        for (i, slot) in heap.slots.iter_mut().enumerate() {
            if let Slot::Occupied { generation, .. } = slot
                && !tracer.is_marked(i as u32)
            {
                let generation = generation.wrapping_add(1);
                *slot = Slot::Free { generation };
                if !heap.stress {
                    heap.free.push(i as u32);
                }
                freed += 1;
            }
        }
        heap.stats.live -= freed;
        heap.stats.allocated_since_gc = 0;
        heap.stats.collections += 1;
        heap.stats.last_freed = freed;
        heap.threshold = INITIAL_THRESHOLD.max(heap.stats.live * 2);
        freed
    }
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
}
