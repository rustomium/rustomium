//! Thread-local heaps: per size class a queue of pages with free blocks,
//! the full pages, and the segments the pages come from.
//!
//! Each thread gets a [`Heap`] on its first allocation (from a pool, so
//! heaps are reused and never freed). When the thread exits, its heap
//! collects what other threads freed, gives empty pages and segments back
//! and *abandons* the segments that still hold live blocks; any thread that
//! needs a fresh page later takes such a segment over first
//! ([`meta::reclaim`]).
//!
//! Allocations made while a thread has no heap (while its heap is set up,
//! or in thread-local destructors after its heap was abandoned) come from
//! a global heap under a lock; such a thread frees everything as a
//! "remote" thread.
//!
//! # Full pages
//!
//! A page with no free block leaves its class queue for the heap's full
//! list, so allocation never scans it. To bring it back when another thread
//! frees one of its blocks, the owner sets the page's `in_full` flag and
//! then re-checks its remote list; a remote free pushes and then reads the
//! flag (all SeqCst). So either the owner sees the block, or the freeing
//! thread sees the flag and sets the heap's `remote_full`, which makes the
//! next slow allocation scan the full list.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};

use crate::class::{self, CLASSES};
use crate::lock::{ExitHook, Lock};
use crate::meta::{self, KIND_LARGE, KIND_MEDIUM, KIND_SMALL, Page, Segment};

/// A doubly linked list of pages (through `Page::next` / `prev`).
struct PageList {
    head: Cell<Option<&'static Page>>,
    tail: Cell<Option<&'static Page>>,
}

impl PageList {
    const fn new() -> Self {
        PageList {
            head: Cell::new(None),
            tail: Cell::new(None),
        }
    }

    fn is_head(&self, page: &Page) -> bool {
        self.head.get().is_some_and(|h| std::ptr::eq(h, page))
    }

    fn push_front(&self, page: &'static Page) {
        page.prev.set(None);
        page.next.set(self.head.get());
        match self.head.get() {
            Some(h) => h.prev.set(Some(page)),
            None => self.tail.set(Some(page)),
        }
        self.head.set(Some(page));
    }

    fn push_back(&self, page: &'static Page) {
        page.next.set(None);
        page.prev.set(self.tail.get());
        match self.tail.get() {
            Some(t) => t.next.set(Some(page)),
            None => self.head.set(Some(page)),
        }
        self.tail.set(Some(page));
    }

    fn remove(&self, page: &'static Page) {
        let (prev, next) = (page.prev.get(), page.next.get());
        match prev {
            Some(p) => p.next.set(next),
            None => self.head.set(next),
        }
        match next {
            Some(n) => n.prev.set(prev),
            None => self.tail.set(prev),
        }
        page.prev.set(None);
        page.next.set(None);
    }
}

/// A doubly linked list of segments (through `Segment::next` / `prev`).
struct SegList {
    head: Cell<Option<&'static Segment>>,
}

impl SegList {
    const fn new() -> Self {
        SegList {
            head: Cell::new(None),
        }
    }

    fn push(&self, seg: &'static Segment) {
        seg.prev.set(None);
        seg.next.set(self.head.get());
        if let Some(h) = self.head.get() {
            h.prev.set(Some(seg));
        }
        self.head.set(Some(seg));
    }

    fn remove(&self, seg: &'static Segment) {
        let (prev, next) = (seg.prev.get(), seg.next.get());
        match prev {
            Some(p) => p.next.set(next),
            None => self.head.set(next),
        }
        if let Some(n) = next {
            n.prev.set(prev);
        }
        seg.prev.set(None);
        seg.next.set(None);
    }
}

/// A heap: the pages and segments one thread allocates from.
///
/// Its `Cell`s are used only by the owning thread (see `meta.rs`).
pub(crate) struct Heap {
    /// Pages with free blocks, per class; the head is the current page.
    bins: [PageList; CLASSES],
    /// Pages without free blocks (any class).
    full: PageList,
    /// Set by other threads that freed into a page of the full list.
    pub(crate) remote_full: AtomicBool,
    /// Set by other threads whose frees emptied a page of this heap, and by
    /// `trim()`: purge at the next opportunity.
    pub(crate) purge_wanted: AtomicBool,
    /// Link of the list of all heaps (`ALL`): written once, under that
    /// list's lock, before the heap is published, then only read (by any
    /// thread).
    all_next: Cell<Option<&'static Heap>>,
    /// Owned segments with free pages: `[0]` small, `[1]` medium, `[2]`
    /// large.
    avail: [SegList; 3],
    /// Owned segments without free pages.
    seg_full: SegList,
    /// Link of the heap pool.
    pool_next: Cell<Option<&'static Heap>>,
    /// When free pages were last purged (`meta::ticks()`).
    last_purge: Cell<u32>,
    /// The last purge stopped at [`PURGE_STEP_BYTES`]: the next one comes
    /// [`PURGE_STEP_DELAY`] later.
    purge_more: Cell<bool>,
}

/// A heap purges its free memory (see `Heap::purge`) when pages are freed,
/// at most once in this many milliseconds, which bounds the cost of pages
/// that are freed and reused over and over.
const PURGE_DELAY: u32 = 250;

/// Bytes a purge decommits at most before it stops (unless asked by
/// [`trim`] or another thread): decommitting costs about 0.1 ms per MiB
/// on Windows, and a heap that freed hundreds of megabytes since its last
/// purge (a dead script's syntax trees) otherwise stops at a single free
/// or allocation for 10–15 ms.
const PURGE_STEP_BYTES: usize = 8 << 20;

/// Milliseconds between the steps of a purge stopped at
/// [`PURGE_STEP_BYTES`].
const PURGE_STEP_DELAY: u32 = 4;

impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heap").finish_non_exhaustive()
    }
}

fn kind_index(kind: u8) -> usize {
    match kind {
        KIND_SMALL => 0,
        KIND_MEDIUM => 1,
        _ => 2,
    }
}

impl Heap {
    pub(crate) const fn new() -> Heap {
        Heap {
            bins: [const { PageList::new() }; CLASSES],
            full: PageList::new(),
            remote_full: AtomicBool::new(false),
            purge_wanted: AtomicBool::new(false),
            all_next: Cell::new(None),
            avail: [const { SegList::new() }; 3],
            seg_full: SegList::new(),
            pool_next: Cell::new(None),
            last_purge: Cell::new(0),
            purge_more: Cell::new(false),
        }
    }

    /// Allocates a block of class `class` (owner only).
    #[inline]
    pub(crate) fn alloc(&'static self, class: usize) -> Option<NonNull<u8>> {
        if let Some(page) = self.bins[class].head.get()
            && let Some(b) = page.pop().or_else(|| page.refill())
        {
            return Some(b);
        }
        self.alloc_slow(class)
    }

    #[inline(never)]
    fn alloc_slow(&'static self, class: usize) -> Option<NonNull<u8>> {
        self.maybe_purge();
        let bin = &self.bins[class];
        loop {
            let mut cur = bin.head.get();
            while let Some(page) = cur {
                cur = page.next.get();
                page.collect_remote();
                if !page.has_free() {
                    // Full: park it in the full list unless a remote free
                    // raced with us (see the module documentation).
                    page.in_full.store(true, SeqCst);
                    if !page.has_remote() {
                        bin.remove(page);
                        page.retire();
                        self.full.push_back(page);
                        continue;
                    }
                    page.in_full.store(false, Relaxed);
                    page.collect_remote();
                }
                if !bin.is_head(page) {
                    bin.remove(page);
                    bin.push_front(page);
                }
                if let Some(b) = page.pop().or_else(|| page.refill()) {
                    return Some(b);
                }
                return if page.extend() { page.pop() } else { None };
            }
            if self.remote_full.swap(false, Acquire) && self.rescue_full() {
                continue;
            }
            let page = self.fresh_page(class)?;
            bin.push_front(page);
        }
    }

    /// Moves full pages that other threads freed into back to their class
    /// queues; whether any moved.
    fn rescue_full(&'static self) -> bool {
        let mut moved = false;
        let mut cur = self.full.head.get();
        while let Some(page) = cur {
            cur = page.next.get();
            if page.has_remote() {
                self.full.remove(page);
                page.in_full.store(false, Relaxed);
                page.collect_remote();
                if page.used() == 0 {
                    self.free_page(page);
                } else {
                    self.bins[page.class()].push_back(page);
                    moved = true;
                }
            }
        }
        moved
    }

    /// A page set up for `class` (not in any list), or `None` when out of
    /// memory. May first adopt an abandoned segment.
    fn fresh_page(&'static self, class: usize) -> Option<&'static Page> {
        let bs = class::block_size(class);
        let kind = if bs <= class::MAX_SMALL_PAGE_BLOCK {
            KIND_SMALL
        } else if bs <= class::MAX_MEDIUM_PAGE_BLOCK {
            KIND_MEDIUM
        } else {
            KIND_LARGE
        };
        let avail = &self.avail[kind_index(kind)];
        let seg = match avail.head.get() {
            Some(seg) => seg,
            None => {
                if let Some(seg) = meta::reclaim() {
                    self.adopt(seg);
                    // The adopted pages may serve `class` now; the caller
                    // retries its queue first.
                    if let Some(page) = self.bins[class].head.get() {
                        self.bins[class].remove(page);
                        return Some(page);
                    }
                    if let Some(seg) = avail.head.get() {
                        return self.page_from(seg, class);
                    }
                }
                let seg = meta::new_segment(kind)?;
                seg.in_avail.set(true);
                avail.push(seg);
                seg
            }
        };
        self.page_from(seg, class)
    }

    fn page_from(&'static self, seg: &'static Segment, class: usize) -> Option<&'static Page> {
        let page = seg.take_page()?;
        if !seg.has_free_page() {
            self.avail[kind_index(seg.kind())].remove(seg);
            seg.in_avail.set(false);
            self.seg_full.push(seg);
        }
        page.init(class, self);
        Some(page)
    }

    /// Bookkeeping after the owner freed a block of `page` (which the
    /// caller already pushed to the page's local free list).
    #[inline]
    pub(crate) fn after_local_free(&'static self, page: &'static Page) {
        if page.in_full.load(Relaxed) {
            page.in_full.store(false, Relaxed);
            self.full.remove(page);
            self.bins[page.class()].push_back(page);
        }
        if page.used() == 0 && !self.bins[page.class()].is_head(page) {
            self.bins[page.class()].remove(page);
            self.free_page(page);
            self.maybe_purge();
        } else if page.block_size() > class::MAX_MEDIUM_PAGE_BLOCK
            || self.purge_wanted.load(Relaxed)
        {
            self.maybe_purge();
        }
    }

    /// Gives an empty page (in no list) back to its segment, and the
    /// segment to the cache when it is empty.
    fn free_page(&'static self, page: &'static Page) {
        let seg = page.segment();
        let was_full = !seg.has_free_page();
        seg.put_page(page);
        let list = if seg.in_avail.get() {
            &self.avail[kind_index(seg.kind())]
        } else {
            &self.seg_full
        };
        if seg.is_empty() {
            list.remove(seg);
            seg.in_avail.set(false);
            meta::release_segment(seg);
        } else if was_full {
            self.seg_full.remove(seg);
            seg.in_avail.set(true);
            self.avail[kind_index(seg.kind())].push(seg);
        }
    }

    /// Purges, at most every [`PURGE_DELAY`]. Called at the start of a slow
    /// allocation and at the end of a local free, never while a list of the
    /// heap is being walked (purging frees pages).
    fn maybe_purge(&'static self) {
        let now = meta::ticks();
        let wanted = self.purge_wanted.load(Relaxed);
        let delay = if self.purge_more.get() {
            PURGE_STEP_DELAY
        } else {
            PURGE_DELAY
        };
        if !wanted && now.wrapping_sub(self.last_purge.get()) < delay {
            return;
        }
        if wanted {
            self.purge_wanted.store(false, Relaxed);
        }
        self.purge(now, !wanted);
    }

    /// Returns free memory to the OS: empty current pages are retired, the
    /// insides of free large blocks and the free pages are decommitted.
    /// With `step`, only memory that was free and left alone since the last
    /// purge goes (what a program frees and allocates again all the time
    /// stays), and the purge stops after decommitting [`PURGE_STEP_BYTES`] (the
    /// pages and segments already purged cost little in the next step).
    fn purge(&'static self, now: u32, step: bool) {
        self.last_purge.set(now);
        let start = meta::decommitted();
        let done = || step && meta::decommitted().wrapping_sub(start) >= PURGE_STEP_BYTES;
        // The later steps of a purge belong to the period of the first.
        let mark = !self.purge_more.replace(true);
        // Blocks other threads freed come back, so pages they emptied can
        // go (otherwise they wait until this heap allocates in their class
        // again).
        self.rescue_full();
        for (c, bin) in self.bins.iter().enumerate() {
            let big = class::block_size(c) > class::MAX_SMALL_PAGE_BLOCK;
            let mut cur = bin.head.get();
            while let Some(page) = cur {
                cur = page.next.get();
                page.collect_remote();
                // Empty pages go, the current one too (it is kept when it
                // empties, so a class used in bursts does not take a fresh
                // page every time).
                if page.used() == 0 {
                    bin.remove(page);
                    self.free_page(page);
                } else {
                    // Memory committed ahead of the carved blocks goes, and
                    // free blocks over 4 KiB give back their insides.
                    if page.idle(mark) || !step {
                        page.purge_tail();
                        if big {
                            page.purge_free_blocks();
                        }
                    }
                }
                if done() {
                    return;
                }
            }
        }
        for list in &self.avail {
            let mut cur = list.head.get();
            while let Some(seg) = cur {
                cur = seg.next.get();
                seg.purge(!step, mark);
                if done() {
                    return;
                }
            }
        }
        self.purge_more.set(false);
    }

    /// Takes over an abandoned segment: its pages join this heap's lists.
    fn adopt(&'static self, seg: &'static Segment) {
        // Link the segment in first: `free_page` expects owned segments to
        // be in one of the lists.
        if seg.has_free_page() {
            seg.in_avail.set(true);
            self.avail[kind_index(seg.kind())].push(seg);
        } else {
            seg.in_avail.set(false);
            self.seg_full.push(seg);
        }
        // `used_pages` iterates a snapshot; the segment can only become
        // empty (and be released) at the last page.
        for page in seg.used_pages() {
            page.set_heap(Some(self));
            page.retire();
            page.collect_remote();
            if page.used() == 0 {
                self.free_page(page);
                continue;
            }
            if !page.has_free() {
                page.in_full.store(true, SeqCst);
                if !page.has_remote() {
                    self.full.push_back(page);
                    continue;
                }
                page.in_full.store(false, Relaxed);
                page.collect_remote();
            }
            self.bins[page.class()].push_back(page);
        }
    }

    /// Called when the owning thread exits: frees what can be freed and
    /// abandons the segments that still have live blocks.
    fn abandon(&'static self) {
        for list in self.bins.iter().chain(std::iter::once(&self.full)) {
            let mut cur = list.head.get();
            while let Some(page) = cur {
                cur = page.next.get();
                page.collect_remote();
                if page.used() == 0 {
                    list.remove(page);
                    page.in_full.store(false, Relaxed);
                    self.free_page(page);
                }
            }
        }
        for list in self.avail.iter().chain(std::iter::once(&self.seg_full)) {
            while let Some(seg) = list.head.get() {
                list.remove(seg);
                seg.in_avail.set(false);
                for page in seg.used_pages() {
                    page.set_heap(None);
                    page.in_full.store(false, Relaxed);
                    page.next.set(None);
                    page.prev.set(None);
                }
                seg.purge(true, true);
                meta::abandon(seg);
            }
        }
        for list in self.bins.iter().chain(std::iter::once(&self.full)) {
            list.head.set(None);
            list.tail.set(None);
        }
        self.remote_full.store(false, Relaxed);
    }
}

// ------------------------------------------------------------ threads

/// The heap state of a thread.
#[derive(Clone, Copy)]
enum State {
    /// No allocation yet.
    Uninit,
    /// The heap is being set up (allocations go to the global heap).
    Init,
    Active(&'static Heap),
    /// The thread is exiting, or has no heap (global heap).
    Dead,
}

thread_local! {
    static STATE: Cell<State> = const { Cell::new(State::Uninit) };
    /// Dropped at thread exit: abandons the heap.
    static EXIT: ThreadExit = const { ThreadExit };
}

struct ThreadExit;

impl Drop for ThreadExit {
    fn drop(&mut self) {
        // This also runs (glibc, macOS) for the thread that calls `exit`,
        // and on Windows after `ExitProcess` ended every other thread. The
        // other threads may hold allocator locks for good: the locks this
        // hook takes give up after a while (`lock_or_skip`; at once on
        // Windows at process exit), and what could not be handed over
        // stays with the process.
        if crate::os::process_exiting() {
            return;
        }
        if let State::Active(heap) = STATE.replace(State::Dead) {
            let _hook = ExitHook::begin();
            heap.abandon();
            if let Some(mut pool) = POOL.lock_or_skip() {
                heap.pool_next.set(*pool);
                *pool = Some(heap);
            }
            // Otherwise the heap is not reused (heaps are never freed).
        }
    }
}

/// Takes the heap pool's lock and never gives it back (a thread killed
/// while holding it, for tests).
#[cfg(test)]
pub(crate) fn hold_pool_lock_forever() -> ! {
    let _pool = POOL.lock();
    loop {
        std::thread::park();
    }
}

/// Every heap ever created (linked through `all_next`; heaps are never
/// freed).
static ALL: Lock<Option<&'static Heap>> = Lock::new(None);

/// Heaps of exited threads, for reuse.
static POOL: Lock<Option<&'static Heap>> = Lock::new(None);

/// The heap of threads without one, used under [`GLOBAL_LOCK`].
static GLOBAL: Heap = Heap::new();
static GLOBAL_LOCK: Lock<()> = Lock::new(());

/// The current thread's heap, set up on first use; `None` when the thread
/// has none (use [`alloc_global`]).
#[inline]
pub(crate) fn current() -> Option<&'static Heap> {
    match STATE.get() {
        State::Active(heap) => Some(heap),
        State::Uninit => init(),
        State::Init | State::Dead => None,
    }
}

/// The current thread's heap, if it has one (never sets one up).
#[inline]
pub(crate) fn current_if_any() -> Option<&'static Heap> {
    match STATE.get() {
        State::Active(heap) => Some(heap),
        _ => None,
    }
}

#[cold]
fn init() -> Option<&'static Heap> {
    // Registering the exit hook may allocate: those allocations see `Init`
    // and use the global heap.
    STATE.set(State::Init);
    if EXIT.try_with(|_| ()).is_err() {
        // Thread-local destructors already run: no exit hook, no heap.
        STATE.set(State::Dead);
        return None;
    }
    let pooled = {
        let mut pool = POOL.lock();
        let heap = *pool;
        if let Some(h) = heap {
            *pool = h.pool_next.get();
            h.pool_next.set(None);
        }
        heap
    };
    let heap = pooled.or_else(|| {
        let heap = meta::new_heap()?;
        let mut all = ALL.lock();
        heap.all_next.set(*all);
        *all = Some(heap);
        Some(heap)
    });
    STATE.set(heap.map_or(State::Dead, State::Active));
    heap
}

/// Returns the free memory of the current thread's heap and of the global
/// heap to the OS now.
pub(crate) fn trim() {
    // Other threads' heaps are theirs alone: ask them to purge at their next
    // allocation or free.
    let mut cur = *ALL.lock();
    while let Some(heap) = cur {
        heap.purge_wanted.store(true, Relaxed);
        cur = heap.all_next.get();
    }
    trim_thread();
    let _guard = GLOBAL_LOCK.lock();
    GLOBAL.purge(meta::ticks(), false);
}

/// Returns the free memory of the current thread's heap to the OS now.
pub(crate) fn trim_thread() {
    if let Some(heap) = current_if_any() {
        heap.purge_wanted.store(false, Relaxed);
        heap.purge(meta::ticks(), false);
    }
}

/// Allocates from the global heap (threads without a heap).
#[cold]
pub(crate) fn alloc_global(class: usize) -> Option<NonNull<u8>> {
    let _guard = GLOBAL_LOCK.lock();
    GLOBAL.alloc(class)
}
