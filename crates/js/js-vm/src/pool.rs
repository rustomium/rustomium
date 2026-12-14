//! Recycled buffers for the out-of-line storage of heap cells.
//!
//! Objects keep their dense elements and the named property slots beyond
//! the ones in the cell (see `crate::shape::PropertyMap`), and declarative
//! environments their bindings, in `Vec`s. Most cells die young,
//! so without recycling every short-lived object costs one or more calls to
//! the system allocator to create its buffers and as many to free them when
//! the collector sweeps it (on Windows, the process heap: a large share of
//! allocation-heavy benchmarks). Instead, the sweep hands dead cells to the
//! VM ([`oxide_js_gc::Collection::finish_with`]), which clears their buffers
//! and keeps them here by capacity, and allocation sites take buffers from
//! here first.
//!
//! The pool keeps at most about as many bytes as were taken from it (or
//! allocated because it was empty) during the previous collection cycle,
//! within fixed bounds: a program that stops allocating gives the memory
//! back to the system allocator at the next collection.

/// Capacities the pool keeps buffers of (the standard library's growth
/// from an empty `Vec` gives 4, 8, 16, 32, 64; exact small sizes come from
/// environments and literals). Sorted.
const CLASSES: [usize; 14] = [1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 24, 32, 48, 64];

/// Bounds of a pool's byte budget per collection cycle.
const MIN_BUDGET: usize = 256 * 1024;
const MAX_BUDGET: usize = 32 * 1024 * 1024;

/// The class index of the smallest class holding `n` elements.
fn class_for(n: usize) -> Option<usize> {
    CLASSES.iter().position(|&c| c >= n)
}

/// The class index of capacity `cap`, if it is exactly a class.
fn class_of(cap: usize) -> Option<usize> {
    CLASSES.binary_search(&cap).ok()
}

/// Traffic of a [`VecPool`] since the VM started (for `OXJS_GC_STATS=2`,
/// see `crate::gcstats`). Only the paths that call the system allocator
/// count here; the rest follows from `demand_bytes`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PoolStats {
    /// Bytes handed out by `take` for capacities within the classes.
    pub(crate) demand_bytes: u64,
    /// Buffers (and their bytes) `take` had to allocate because the bin
    /// was empty.
    pub(crate) fresh: (u64, u64),
    /// Buffers above every class: always allocated.
    pub(crate) oversize: (u64, u64),
    /// Buffers `give` freed instead of keeping (no class, or over budget).
    pub(crate) dropped: (u64, u64),
}

/// Empty buffers of element type `E`, by capacity class.
#[derive(Debug)]
pub(crate) struct VecPool<E> {
    bins: [Vec<Vec<E>>; CLASSES.len()],
    /// Bytes held in `bins`.
    held: usize,
    /// Bytes the bins may hold (see the module docs).
    budget: usize,
    /// Bytes handed out by [`VecPool::take`] since the last
    /// [`VecPool::start_cycle`].
    demand: usize,
    /// See [`PoolStats`] (`demand_bytes`: of the cycles that ended).
    stats: PoolStats,
}

impl<E> Default for VecPool<E> {
    fn default() -> Self {
        VecPool {
            bins: Default::default(),
            held: 0,
            budget: MIN_BUDGET,
            demand: 0,
            stats: PoolStats::default(),
        }
    }
}

impl<E> VecPool<E> {
    const ELEM: usize = std::mem::size_of::<E>();

    /// An empty buffer with room for at least `n` elements (exactly `n`
    /// when `n` is above every class).
    #[inline]
    pub(crate) fn take(&mut self, n: usize) -> Vec<E> {
        if n == 0 {
            return Vec::new();
        }
        let Some(c) = class_for(n) else {
            self.stats.oversize.0 += 1;
            self.stats.oversize.1 += (n * Self::ELEM) as u64;
            return Vec::with_capacity(n);
        };
        let bytes = CLASSES[c] * Self::ELEM;
        self.demand += bytes;
        match self.bins[c].pop() {
            Some(v) => {
                self.held -= bytes;
                v
            }
            None => {
                self.stats.fresh.0 += 1;
                self.stats.fresh.1 += bytes as u64;
                Vec::with_capacity(CLASSES[c])
            }
        }
    }

    /// Makes room in `v` for `extra` more elements, growing like
    /// `Vec::reserve` (at least doubling) through the pool.
    #[inline]
    pub(crate) fn reserve(&mut self, v: &mut Vec<E>, extra: usize) {
        let need = v.len() + extra;
        if need <= v.capacity() {
            return;
        }
        self.grow(v, need);
    }

    #[cold]
    fn grow(&mut self, v: &mut Vec<E>, need: usize) {
        let want = need.max(v.capacity() * 2).max(4);
        let mut new = self.take(want);
        new.append(v);
        self.give(std::mem::replace(v, new));
    }

    /// [`VecPool::reserve`] for a buffer expected to reach `hint` elements
    /// in the end (the named slots of an object growing along a shape
    /// chain of that many properties): room for `hint` instead of the next
    /// doubling when that is not much more than what is needed now, so an
    /// object literal of six properties gets one buffer of six slots
    /// instead of one of four and then one of eight. The hint is a guess
    /// (other objects may have made the chain longer than this object will
    /// get), so it never asks for more than twice the need or eight
    /// elements, whichever is larger.
    #[inline]
    pub(crate) fn reserve_toward(&mut self, v: &mut Vec<E>, extra: usize, hint: usize) {
        let need = v.len() + extra;
        if need <= v.capacity() {
            return;
        }
        self.grow_toward(v, need, hint);
    }

    #[cold]
    fn grow_toward(&mut self, v: &mut Vec<E>, need: usize, hint: usize) {
        let doubled = need.max(v.capacity() * 2).max(4);
        let want = if hint > 4 && hint >= need {
            hint.min((need * 2).max(8))
        } else {
            doubled
        };
        let mut new = self.take(want);
        new.append(v);
        self.give(std::mem::replace(v, new));
    }

    /// Takes back a buffer: drops its elements and keeps it if its capacity
    /// is a class and the budget allows, else frees it.
    #[inline]
    pub(crate) fn give(&mut self, mut v: Vec<E>) {
        let cap = v.capacity();
        if cap == 0 {
            return;
        }
        v.clear();
        let bytes = cap * Self::ELEM;
        if self.held + bytes <= self.budget
            && let Some(c) = class_of(cap)
        {
            self.held += bytes;
            self.bins[c].push(v);
        } else {
            self.stats.dropped.0 += 1;
            self.stats.dropped.1 += bytes as u64;
        }
    }

    /// Starts a collection cycle: the budget becomes the demand of the
    /// cycle that ends (bounded), and buffers beyond it are freed.
    pub(crate) fn start_cycle(&mut self) {
        self.budget = self.demand.clamp(MIN_BUDGET, MAX_BUDGET);
        self.stats.demand_bytes += self.demand as u64;
        self.demand = 0;
        if self.held > self.budget {
            // Free the largest buffers first.
            for c in (0..CLASSES.len()).rev() {
                while self.held > self.budget {
                    let Some(v) = self.bins[c].pop() else {
                        break;
                    };
                    self.held -= v.capacity() * Self::ELEM;
                }
            }
        }
    }

    /// The traffic so far (the running cycle included).
    pub(crate) fn stats(&self) -> PoolStats {
        PoolStats {
            demand_bytes: self.stats.demand_bytes + self.demand as u64,
            ..self.stats
        }
    }

    /// Bytes held (for memory reports).
    pub(crate) fn held_bytes(&self) -> usize {
        self.held
            + self
                .bins
                .iter()
                .map(|b| b.capacity() * std::mem::size_of::<Vec<E>>())
                .sum::<usize>()
    }
}

/// Dead cells handled together by [`Bufs::defer`].
const BATCH: usize = 32;

/// Reads `values` (raw), one per 64-byte cache line.
pub(crate) fn touch_raws(values: &[crate::value::RawValue]) -> usize {
    values
        .iter()
        .step_by(4)
        .map(|v| usize::from(v.is_string()))
        .sum()
}

/// The pools of a VM.
#[derive(Debug, Default)]
pub(crate) struct Bufs {
    /// Named property slots of shaped objects beyond the ones in the cell
    /// (overflow buffers, see `crate::shape::PropertyMap`).
    pub(crate) slots: VecPool<crate::value::RawValue>,
    /// Empty boxes of overflow buffers (the boxes themselves are what is
    /// recycled; their buffers go through `slots`).
    #[allow(clippy::vec_box)]
    overflow: Vec<Box<Vec<crate::value::RawValue>>>,
    /// Dense elements, environment bindings, argument lists.
    pub(crate) values: VecPool<crate::value::Value>,
    /// Raw values: environment bindings.
    pub(crate) raws: VecPool<crate::value::RawValue>,
    /// Dead cells waiting for [`Bufs::flush`].
    batch: Vec<crate::heap::Cell>,
    /// Boxes of mapped arguments objects (their maps reset to `empty_map`);
    /// the boxes themselves are what is recycled.
    #[allow(clippy::vec_box)]
    args: Vec<Box<crate::object::ArgumentsData>>,
    /// A shared empty map, for the boxes in `args`.
    empty_map: Option<std::rc::Rc<[u32]>>,
    /// Empty boxes of internal slot lists (`ObjectKind::Slots`; the boxes
    /// are what is recycled, their buffers go through `values`).
    #[allow(clippy::vec_box)]
    slot_lists: Vec<Box<Vec<crate::value::Value>>>,
    /// Boxes of dead closures' function data (their code replaced by
    /// `no_code`); the boxes are what is recycled.
    #[allow(clippy::vec_box)]
    functions: Vec<Box<crate::object::FunctionData>>,
    /// An empty code block, for the boxes in `functions` (so that they do
    /// not keep a dead function's code alive).
    no_code: Option<std::rc::Rc<oxide_js_bytecode::CodeBlock>>,
    /// Boxes taken from `functions` or allocated in this collection cycle,
    /// and how many `functions` may keep in this one (the previous cycle's
    /// demand, bounded).
    function_demand: usize,
    function_cap: usize,
    /// Boxes of for-in iterator states (emptied, their buffers kept).
    #[allow(clippy::vec_box)]
    for_ins: Vec<Box<crate::object::ForInData>>,
    for_in_demand: usize,
    for_in_cap: usize,
    /// Nanoseconds [`Bufs::flush`] took since the last
    /// [`Bufs::start_cycle`] (for `OXJS_EVENT_LOG`).
    pub(crate) flush_ns: u64,
    /// Code that dead functions were the last to hold, released a block
    /// at a time between safepoints ([`Bufs::release_dead_code`]) rather
    /// than in the collection's pause: dropping the code of a script whose
    /// realm died (thousands of nested code blocks) took up to 300 ms in a
    /// single full collection.
    pub(crate) dead_code: Vec<std::rc::Rc<oxide_js_bytecode::CodeBlock>>,
    /// Whether syntax trees of dead units wait to be released (see
    /// [`oxide_js_bytecode::release_dead_trees`]): the last stub of a big
    /// script takes its tree with it, a few milliseconds to drop in one go.
    pub(crate) dead_trees: bool,
}

/// Bounds of how many function data and for-in boxes [`Bufs`] keeps.
const MIN_BOXES: usize = 1024;
const MAX_BOXES: usize = 64 * 1024;

/// Boxes of internal slot lists kept by [`Bufs`].
const MAX_SLOT_LIST_BOXES: usize = 4096;

/// Boxes of mapped arguments objects kept by [`Bufs`].
const MAX_ARGS_BOXES: usize = 4096;

/// Boxes of overflow buffers kept by [`Bufs`].
const MAX_OVERFLOW_BOXES: usize = 4096;

impl Bufs {
    /// See [`VecPool::start_cycle`].
    pub(crate) fn start_cycle(&mut self) {
        self.flush_ns = 0;
        self.slots.start_cycle();
        self.values.start_cycle();
        self.raws.start_cycle();
        self.function_cap = std::mem::take(&mut self.function_demand).clamp(MIN_BOXES, MAX_BOXES);
        self.functions.truncate(self.function_cap);
        self.for_in_cap = std::mem::take(&mut self.for_in_demand).clamp(MIN_BOXES, MAX_BOXES);
        self.for_ins.truncate(self.for_in_cap);
    }

    /// An empty overflow buffer for the named slots of a shaped object (a
    /// recycled box when there is one).
    #[inline]
    #[allow(clippy::box_collection)]
    pub(crate) fn overflow_box(&mut self) -> Box<Vec<crate::value::RawValue>> {
        self.overflow.pop().unwrap_or_default()
    }

    /// Takes back an overflow buffer.
    #[allow(clippy::box_collection)]
    pub(crate) fn give_overflow(&mut self, mut b: Box<Vec<crate::value::RawValue>>) {
        self.slots.give(std::mem::take(&mut *b));
        if self.overflow.len() < MAX_OVERFLOW_BOXES {
            self.overflow.push(b);
        }
    }

    /// An internal slot list holding `values` (a recycled box and buffer
    /// when there are some).
    pub(crate) fn slot_list(
        &mut self,
        values: impl IntoIterator<Item = crate::value::Value>,
        n: usize,
    ) -> crate::object::SlotValues {
        let mut b = self.slot_lists.pop().unwrap_or_default();
        *b = self.values.take(n);
        b.extend(values);
        crate::object::SlotValues(b)
    }

    /// An internal slot list holding the vector `v` (in a recycled box when
    /// there is one).
    pub(crate) fn slot_list_from(
        &mut self,
        v: Vec<crate::value::Value>,
    ) -> crate::object::SlotValues {
        let mut b = self.slot_lists.pop().unwrap_or_default();
        *b = v;
        crate::object::SlotValues(b)
    }

    /// The function data of a closure, boxed (in a recycled box when there
    /// is one: creating a closure then calls the system allocator for
    /// nothing, and neither does freeing it).
    #[inline]
    pub(crate) fn function(
        &mut self,
        data: crate::object::FunctionData,
    ) -> Box<crate::object::FunctionData> {
        self.function_demand += 1;
        match self.functions.pop() {
            Some(mut b) => {
                *b = data;
                b
            }
            None => Box::new(data),
        }
    }

    fn give_function(&mut self, mut b: Box<crate::object::FunctionData>) {
        let none = self
            .no_code
            .get_or_insert_with(|| std::rc::Rc::new(empty_code()))
            .clone();
        let code = std::mem::replace(&mut b.code, none);
        if std::rc::Rc::strong_count(&code) == 1 {
            self.dead_code.push(code);
        }
        if self.functions.len() >= self.function_cap.max(MIN_BOXES) {
            return;
        }
        b.home = None;
        b.class = None;
        self.functions.push(b);
    }

    /// A for-in iterator state over `object` (in a recycled box, with the
    /// buffers of a dead iterator, when there is one).
    #[inline]
    pub(crate) fn for_in(
        &mut self,
        object: Option<crate::value::ObjRef>,
    ) -> Box<crate::object::ForInData> {
        self.for_in_demand += 1;
        match self.for_ins.pop() {
            Some(mut b) => {
                b.object = object;
                b
            }
            None => Box::new(crate::object::ForInData {
                object,
                keys: std::collections::VecDeque::new(),
                named: None,
                pos: 0,
                shape: 0,
                visited: Default::default(),
                fetched: false,
                last: false,
            }),
        }
    }

    fn give_for_in(&mut self, mut b: Box<crate::object::ForInData>) {
        if self.for_ins.len() >= self.for_in_cap.max(MIN_BOXES) {
            return;
        }
        b.object = None;
        b.keys.clear();
        if b.keys.capacity() > 64 {
            b.keys = std::collections::VecDeque::new();
        }
        b.named = None;
        b.pos = 0;
        b.shape = 0;
        if b.visited.capacity() > 64 {
            b.visited = Default::default();
        } else {
            b.visited.clear();
        }
        b.fetched = false;
        b.last = false;
        self.for_ins.push(b);
    }

    /// Drops up to `n` code blocks of [`Bufs::dead_code`], each without
    /// the blocks it holds (they join the queue), then releases syntax
    /// trees of dead units, stopping at `deadline` (but releasing at least
    /// a slice of a tree); without a deadline, all the trees. Returns
    /// whether any block or tree is left.
    pub(crate) fn release_dead_code(
        &mut self,
        n: usize,
        deadline: Option<std::time::Instant>,
    ) -> bool {
        for _ in 0..n {
            let Some(c) = self.dead_code.pop() else {
                break;
            };
            if let Ok(mut c) = std::rc::Rc::try_unwrap(c) {
                c.take_nested(&mut self.dead_code);
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break;
            }
        }
        self.dead_trees = oxide_js_bytecode::release_dead_trees(deadline);
        self.dead_code_pending()
    }

    /// Whether dead code blocks or syntax trees wait to be released.
    #[inline]
    pub(crate) fn dead_code_pending(&self) -> bool {
        !self.dead_code.is_empty() || self.dead_trees
    }

    /// Takes back an internal slot list.
    fn give_slot_list(&mut self, list: &mut crate::object::SlotValues) {
        let mut b = std::mem::take(&mut list.0);
        self.values.give(std::mem::take(&mut *b));
        if self.slot_lists.len() < MAX_SLOT_LIST_BOXES {
            self.slot_lists.push(b);
        }
    }

    /// Takes the buffers of a freed cell; drops the rest of it.
    pub(crate) fn reclaim(&mut self, mut cell: crate::heap::Cell) {
        self.reclaim_in_place(&mut cell);
    }

    /// Like [`Bufs::reclaim`], for a cell in its slot (the slot drops what
    /// is left of it).
    #[inline]
    pub(crate) fn reclaim_in_place(&mut self, cell: &mut crate::heap::Cell) {
        use crate::heap::{Cell, EnvKind};
        match cell {
            Cell::Object(o) => {
                o.props.recycle_buffers(self);
                match &mut o.kind {
                    crate::object::ObjectKind::Arguments(a @ Some(_)) => {
                        if let Some(b) = a.take() {
                            self.give_arguments(b);
                        }
                    }
                    // Iterator states and other internal slot lists.
                    crate::object::ObjectKind::Slots(_, v) => self.give_slot_list(v),
                    crate::object::ObjectKind::Function(_)
                    | crate::object::ObjectKind::ForIn(_) => {
                        match std::mem::replace(&mut o.kind, crate::object::ObjectKind::Ordinary) {
                            crate::object::ObjectKind::Function(b) => self.give_function(b),
                            crate::object::ObjectKind::ForIn(b) => self.give_for_in(b),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Cell::Env(e) => {
                if let EnvKind::Decl(d) = &mut e.kind {
                    self.raws.give(std::mem::take(&mut d.slots));
                }
            }
        }
    }

    /// The state of a mapped arguments object, boxed (in a recycled box
    /// when there is one).
    pub(crate) fn arguments(
        &mut self,
        data: crate::object::ArgumentsData,
    ) -> Box<crate::object::ArgumentsData> {
        match self.args.pop() {
            Some(mut b) => {
                *b = data;
                b
            }
            None => Box::new(data),
        }
    }

    fn give_arguments(&mut self, mut b: Box<crate::object::ArgumentsData>) {
        if self.args.len() < MAX_ARGS_BOXES {
            // Do not keep the dead function's map alive.
            let empty = self
                .empty_map
                .get_or_insert_with(|| std::rc::Rc::from(Vec::new()))
                .clone();
            b.map = empty;
            self.args.push(b);
        }
    }

    /// Like [`Bufs::reclaim`], for the many cold cells of a full
    /// collection: cells are reclaimed in batches, first reading every
    /// buffer of the batch, then the headers of the strings they hold, then
    /// dropping them. Freeing a dead cell reads memory that has long left
    /// the caches, in a chain (cell, buffer, string); reading the cells'
    /// buffers in a separate pass lets those misses overlap instead of
    /// following one another. Call [`Bufs::flush`] at the end.
    pub(crate) fn defer(&mut self, cell: crate::heap::Cell) {
        self.batch.push(cell);
        if self.batch.len() >= BATCH {
            self.flush();
        }
    }

    /// Reclaims the cells passed to [`Bufs::defer`].
    pub(crate) fn flush(&mut self) {
        use crate::heap::{Cell, EnvKind};
        let t = crate::evlog::enabled().then(std::time::Instant::now);
        let mut batch = std::mem::take(&mut self.batch);
        let mut sum = 0usize;
        for c in &batch {
            sum = sum.wrapping_add(match c {
                Cell::Object(o) => o.props.touch_buffers(),
                Cell::Env(e) => match &e.kind {
                    EnvKind::Decl(d) => touch_raws(&d.slots),
                    _ => 0,
                },
            });
        }
        std::hint::black_box(sum);
        for c in batch.drain(..) {
            self.reclaim(c);
        }
        self.batch = batch;
        if let Some(t) = t {
            self.flush_ns += t.elapsed().as_nanos() as u64;
        }
    }

    /// Bytes held by the pools.
    pub(crate) fn held_bytes(&self) -> usize {
        self.slots.held_bytes()
            + self.values.held_bytes()
            + self.raws.held_bytes()
            + self.args.capacity() * std::mem::size_of::<Box<crate::object::ArgumentsData>>()
            + self.args.len() * std::mem::size_of::<crate::object::ArgumentsData>()
            + self.overflow.capacity() * std::mem::size_of::<usize>()
            + self.overflow.len() * std::mem::size_of::<Vec<crate::value::RawValue>>()
            + self.functions.capacity() * std::mem::size_of::<usize>()
            + self.functions.len() * std::mem::size_of::<crate::object::FunctionData>()
            + self.for_ins.capacity() * std::mem::size_of::<usize>()
            + self.for_ins.len() * std::mem::size_of::<crate::object::ForInData>()
    }
}

/// The code block of the function data boxes [`Bufs`] keeps: runs nothing
/// (never called; the box gets a real function's code before it is used).
fn empty_code() -> oxide_js_bytecode::CodeBlock {
    oxide_js_bytecode::CodeBlock {
        name: crate::value::JsStr::empty(),
        kind: oxide_js_bytecode::code::CodeKind::Normal,
        strict: true,
        is_async: false,
        is_generator: false,
        length: 0,
        insns: Vec::new(),
        consts: Vec::new(),
        handlers: Vec::new(),
        num_regs: 0,
        ics: Box::new([]),
        keyed: Box::new([]),
        alloc: Box::new([]),
        source: std::rc::Rc::from(""),
        span: (0, 0),
        positions: Box::new([]),
        is_constructor: false,
        has_fields: false,
        jit: Default::default(),
        lazy: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_reused_by_class() {
        let mut p: VecPool<u64> = VecPool::default();
        let mut v = p.take(3);
        assert_eq!(v.capacity(), 3);
        v.extend([1, 2, 3]);
        let addr = v.as_ptr();
        p.give(v);
        let w = p.take(3);
        assert!(w.is_empty());
        assert_eq!(w.as_ptr(), addr);
        // Growth goes through the pool and returns the old buffer.
        let mut w = w;
        w.extend([1, 2, 3]);
        p.reserve(&mut w, 1);
        assert_eq!(w.capacity(), 6);
        assert_eq!(w, [1, 2, 3]);
        let again = p.take(3);
        assert_eq!(again.as_ptr(), addr);
        // Capacities that are not a class are freed.
        p.give(Vec::with_capacity(9));
        assert_eq!(p.held, 0);
        // Above every class: exact.
        assert_eq!(p.take(100).capacity(), 100);
    }

    #[test]
    fn the_budget_follows_demand() {
        let mut p: VecPool<u64> = VecPool::default();
        for _ in 0..100_000 {
            let v = p.take(8);
            p.give(v);
        }
        p.start_cycle();
        assert_eq!(p.budget, 100_000 * 64);
        let many: Vec<_> = (0..100_000).map(|_| p.take(8)).collect();
        for v in many {
            p.give(v);
        }
        assert_eq!(p.held, 100_000 * 64);
        p.start_cycle();
        p.start_cycle();
        assert_eq!(p.budget, MIN_BUDGET);
        assert!(p.held <= MIN_BUDGET);
    }
}
