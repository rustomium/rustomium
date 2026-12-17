//! Segments and pages: the memory layout and every raw access to it.
//!
//! A *segment* is a [`SEG_SIZE`]-aligned 4 MiB mapping (on Windows only
//! its header is committed up front, each page when it is first taken). Its first
//! [`META_SIZE`] bytes hold the [`Segment`] header with the descriptors of
//! its pages; the rest is split into pages: 64 small pages of 64 KiB or 8
//! medium pages of 512 KiB (page 0 starts after the header, in small segments
//! also after the pages' free bits). A page holds
//! blocks of one size class. So for any block `p`, `p & !(SEG_SIZE - 1)` is
//! its segment and `(p - segment) >> page_shift` its page.
//!
//! Huge allocations (`huge.rs`) are separate [`SEG_SIZE`]-aligned mappings
//! that start with the same `kind` byte, which is how `dealloc` tells them
//! apart.
//!
//! # Free blocks
//!
//! A page's free blocks are in up to four places: its local free list,
//! linked through the blocks' first word, from which blocks are handed out;
//! the remote list (frees by other threads); for small pages, the free bits
//! after the segment header; and the area not carved yet. The owner's frees go
//! to the linked list while the page is the current one of its class, so a
//! block freed soon after its allocation, still in the cache, is the next
//! one handed out. Frees into other small pages only set a bit, and when
//! such a page becomes the current one its blocks are linked a few at a time
//! in address order ([`Page::refill`]). Blocks freed long ago (by a garbage
//! collection, say) are out of the cache, and following a list through them
//! would wait for memory at every block; linking them in order only writes,
//! which the processor does in the background, and neighbours share cache
//! lines.
//!
//! # Ownership
//!
//! A page and its segment belong to one [`Heap`] at a time, and only the
//! heap's thread (for the global heap: the holder of its lock) touches the
//! `Cell` fields of the page, the segment and the heap. Other threads only
//! use the atomic fields: they push freed blocks onto
//! [`Page::thread_free`] and read `heap`, `in_full`, `block_size`, `start`
//! and the segment's `kind` and `page_shift`, which do not change while
//! they hold a live block of the page. Ownership moves between threads only
//! through the locks (`lock.rs`) of this module (abandoned segments, the segment
//! cache) and of `heap.rs` (the heap pool), which order the `Cell`
//! accesses.
//!
//! # Lifetime
//!
//! Segments are never unmapped: empty ones go to a cache, and beyond a few
//! their pages are decommitted, but the header stays mapped. A thread that
//! pushed a block onto a page's remote list may therefore still read the
//! page's atomics after the owner has reused or emptied the page: it only
//! reads valid (if stale) values. Heaps are never freed either (they are
//! pooled), so a stale `heap` pointer is always safe to dereference.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicUsize};

use crate::heap::Heap;
use crate::lock::Lock;
use crate::{checks, os};

/// log2 of [`SEG_SIZE`].
pub(crate) const SEG_SHIFT: u32 = 22;
/// Size and alignment of a segment.
pub(crate) const SEG_SIZE: usize = 1 << SEG_SHIFT;
/// Most pages in a segment (small pages).
pub(crate) const MAX_PAGES: usize = SEG_SIZE >> SMALL_PAGE_SHIFT;
const SMALL_PAGE_SHIFT: u32 = 16;
const MEDIUM_PAGE_SHIFT: u32 = 19;
const LARGE_PAGE_SHIFT: u32 = SEG_SHIFT;

/// log2 of the unit in which page areas are committed and decommitted:
/// the OS page size (4 KiB; 16 KiB on Apple systems, whose arm64 pages are
/// 16 KiB), fine enough to decommit nearly all of a free large block.
///
/// It must not be smaller than the page size: decommitting replaces whole
/// pages (`mmap` rounds the length up to the page size), so a unit smaller
/// than a page would wipe the live blocks next to it. `os::decommit` also
/// leaves out partial pages, for kernels with larger pages than this
/// (Linux on arm64 can have 16 or 64 KiB pages).
#[cfg(not(target_vendor = "apple"))]
const COMMIT_SHIFT: u32 = 12;
#[cfg(target_vendor = "apple")]
const COMMIT_SHIFT: u32 = 14;
/// Carving commits ahead of the carved blocks by as much as the page has
/// carved so far, up to this: a page that holds a few blocks commits only
/// what they need, a page that fills up takes few system calls.
const COMMIT_AHEAD_MAX: usize = 64 << 10;
/// Commit units per segment.
const COMMIT_UNITS: usize = SEG_SIZE >> COMMIT_SHIFT;

/// Bytes of the segment header (a multiple of the commit unit, so page 0's
/// area keeps [`crate::class::MAX_CLASS_ALIGN`] alignment and can be
/// decommitted on its own).
pub(crate) const META_SIZE: usize =
    std::mem::size_of::<Segment>().next_multiple_of(1 << COMMIT_SHIFT);
const _: () = assert!(META_SIZE.is_multiple_of(crate::class::MAX_CLASS_ALIGN));
// Page areas (64 KiB and up) are whole commit units.
const _: () = assert!(COMMIT_SHIFT <= SMALL_PAGE_SHIFT);
/// Where the blocks of a small segment start: after the header come the free
/// bits of its pages, committed as pages are taken.
const SMALL_START: usize = META_SIZE + MAX_PAGES * std::mem::size_of::<FreeBits>();
const _: () = assert!(SMALL_START.is_multiple_of(1 << COMMIT_SHIFT));
/// The first page used in small segments: page 0, unless the header leaves it
/// no room for a block of every small class (the larger header of the
/// `checks` feature).
const FIRST_SMALL_PAGE: usize =
    (SMALL_START + crate::class::MAX_SMALL_PAGE_BLOCK).div_ceil(1 << SMALL_PAGE_SHIFT) - 1;
const _: () = assert!(cfg!(feature = "checks") || FIRST_SMALL_PAGE == 0);
// Page 0 of the other segments holds at least one block of their classes.
const _: () = assert!(META_SIZE + crate::class::MAX_MEDIUM_PAGE_BLOCK <= 1 << MEDIUM_PAGE_SHIFT);

/// `kind` of a segment of small pages.
pub(crate) const KIND_SMALL: u8 = 1;
/// `kind` of a segment of medium pages.
pub(crate) const KIND_MEDIUM: u8 = 2;
/// `kind` of a huge allocation (`huge.rs`).
pub(crate) const KIND_HUGE: u8 = 3;
/// `kind` of a segment that is a single page (large classes).
pub(crate) const KIND_LARGE: u8 = 4;
/// `kind` written into a huge allocation's header when it is freed.
pub(crate) const KIND_FREED: u8 = 0xEE;

/// Bytes of blocks a page carves from its unused area at a time (so a
/// fresh page touches its memory gradually).
const EXTEND_BYTES: usize = 4096;

/// The free bits of a small page (owner only): a bit for every 16 bytes of
/// its area, set where a free block starts that is not on the page's linked
/// list.
type FreeBits = [Cell<u64>; FREE_WORDS];
/// Words of a small page's free bits: each covers [`WORD_BYTES`].
const FREE_WORDS: usize = 64;
/// Bytes of the page area that a word of the free bits covers.
const WORD_BYTES: usize = 64 * 16;
const _: () = assert!(FREE_WORDS * WORD_BYTES == 1 << SMALL_PAGE_SHIFT);
/// Blocks [`Page::refill`] links at least, if there are as many.
const REFILL_MIN: u32 = 8;

/// The descriptor of a page.
///
/// Every field is valid when all its bytes are zero (fresh segments are
/// zeroed OS memory).
#[repr(C)]
pub(crate) struct Page {
    // --- Read and written by any thread.
    /// Blocks freed by other threads (a lock-free stack linked through
    /// the blocks' first word); the owner takes it whole.
    thread_free: AtomicPtr<u8>,
    /// The owning heap, null when the page is free or its segment
    /// abandoned.
    heap: AtomicPtr<Heap>,
    /// Whether the page is in its heap's full list (see `heap.rs`).
    pub(crate) in_full: AtomicBool,
    /// Size of the blocks (fixed while the page is in use).
    block_size: AtomicU32,
    /// Address of the page's first block (fixed while the segment is in use).
    start: AtomicUsize,
    // --- Owner only.
    /// Local free list (linked through the blocks' first word).
    free: Cell<*mut u8>,
    /// Blocks allocated and not freed (blocks on `thread_free` count as
    /// used). Written by the owner only (plain loads and stores); other
    /// threads read it to guess whether their frees emptied the page.
    used: AtomicU32,
    /// Blocks pushed onto `thread_free` and not yet collected (approximate:
    /// a hint for other threads, see `push_remote`).
    remote_pending: AtomicU32,
    /// Blocks carved from the area so far.
    capacity: Cell<u32>,
    /// Blocks that fit in the area.
    reserved: Cell<u32>,
    /// Size class of the blocks.
    class: Cell<u8>,
    /// Index in the segment.
    index: Cell<u8>,
    /// Whether blocks on the local free list may have decommitted memory
    /// (see `purge_free_blocks`).
    purged: Cell<bool>,
    /// The carved blocks, the blocks in use and the local free list when the
    /// heap's last purge period began (see [`Page::idle`]).
    seen: Cell<(u32, u32, *mut u8)>,
    /// Whether the owner's frees go to the linked list `free` (always in
    /// medium and large pages); otherwise they go to the free bits (see
    /// [`Page::refill`]).
    linked: Cell<bool>,
    /// Bit `w` set: word `w` of the page's free bits is not zero.
    free_words: Cell<u64>,
    /// Links of the heap list the page is in (a class queue or the full list).
    pub(crate) next: Cell<Option<&'static Page>>,
    pub(crate) prev: Cell<Option<&'static Page>>,
    /// Live-block bitmap of the consistency checks.
    #[cfg(feature = "checks")]
    pub(crate) live: [std::sync::atomic::AtomicU64; 64],
}

/// The header of a segment, at its start.
///
/// Every field is valid when all its bytes are zero.
#[repr(C)]
pub(crate) struct Segment {
    /// [`KIND_SMALL`] or [`KIND_MEDIUM`] (first field: shared with huge headers).
    kind: AtomicU8,
    /// log2 of the page size.
    page_shift: AtomicU8,
    // --- Owner only.
    /// Bit `i` set: page `i` is free.
    free_pages: Cell<u64>,
    /// Pages in use.
    used_pages: Cell<u32>,
    /// Whether the segment is in its heap's list of segments with free pages.
    pub(crate) in_avail: Cell<bool>,
    /// Bit `i` set: the page area in commit unit `i` is committed (the
    /// header is always committed). Kept on every OS, so purging knows what
    /// it has already released.
    committed: [Cell<u64>; COMMIT_UNITS / 64],
    /// Bit `i` set: page `i` is free and may hold committed memory.
    warm: Cell<u64>,
    /// The pages of `warm` that were already there when the heap's last purge
    /// period began.
    aged: Cell<u64>,
    /// Link of the list of all segments (`ALL_SEGMENTS`), written once
    /// before the segment is published.
    all_next: AtomicPtr<Segment>,
    /// Links of the heap list or global list the segment is in.
    pub(crate) next: Cell<Option<&'static Segment>>,
    pub(crate) prev: Cell<Option<&'static Segment>>,
    pages: [Page; MAX_PAGES],
}

// SAFETY: the `Cell` fields of pages, segments and heaps are only accessed
// by the thread that owns them (see the module documentation); ownership is
// handed over through the locks of `lock.rs`. The fields other threads use are atomics.
unsafe impl Sync for Page {}
// SAFETY: as for `Page`.
unsafe impl Sync for Segment {}
// SAFETY: as for `Page`: a heap's `Cell`s are used by its thread only (the
// global heap's under its lock); other threads only set `remote_full` and
// `purge_wanted`.
unsafe impl Sync for Heap {}

/// The `kind` byte of the segment or huge mapping at `base`.
///
/// # Safety
///
/// `base` must be the start of a live segment or huge mapping (the
/// segment of a block the caller may free).
#[inline]
pub(crate) unsafe fn kind_at(base: usize) -> u8 {
    // SAFETY: the caller guarantees a mapping of ours starts at `base`;
    // segment and huge headers both start with an atomic kind byte.
    unsafe { (*(base as *const AtomicU8)).load(Relaxed) }
}

/// The page of a block.
///
/// # Safety
///
/// `p` must point into a live block of a small or medium segment.
#[inline]
pub(crate) unsafe fn page_of(p: *mut u8) -> &'static Page {
    let base = p as usize & !(SEG_SIZE - 1);
    // SAFETY: the caller guarantees `p` is in a segment, whose header (never
    // unmapped) is at `base`.
    let seg = unsafe { &*(base as *const Segment) };
    let index = (p as usize - base) >> seg.page_shift.load(Relaxed);
    &seg.pages[index]
}

impl Page {
    /// The segment of this page.
    pub(crate) fn segment(&self) -> &'static Segment {
        let base = self as *const Page as usize & !(SEG_SIZE - 1);
        // SAFETY: page descriptors only exist inside segment headers, which
        // are never unmapped.
        unsafe { &*(base as *const Segment) }
    }

    /// Whether `heap` owns this page.
    #[inline]
    pub(crate) fn owned_by(&self, heap: &Heap) -> bool {
        // Only `heap`'s thread stores `heap` here, and the field is cleared
        // before anyone else can take the page over, so a match is exact.
        std::ptr::eq(self.heap.load(Relaxed), heap)
    }

    /// Size of the blocks.
    #[inline]
    pub(crate) fn block_size(&self) -> usize {
        self.block_size.load(Relaxed) as usize
    }

    /// Size class of the blocks.
    pub(crate) fn class(&self) -> usize {
        self.class.get() as usize
    }

    /// Blocks in use (allocated, not freed or freed remotely and not yet
    /// collected).
    pub(crate) fn used(&self) -> u32 {
        self.used.load(Relaxed)
    }

    pub(crate) fn start(&self) -> usize {
        self.start.load(Relaxed)
    }

    #[cfg(feature = "checks")]
    pub(crate) fn reserved(&self) -> u32 {
        self.reserved.get()
    }

    /// Whether the page has a block to hand out (free or not yet carved).
    #[inline]
    pub(crate) fn has_free(&self) -> bool {
        !self.free.get().is_null()
            || self.free_words.get() != 0
            || self.capacity.get() < self.reserved.get()
    }

    /// Whether other threads have freed blocks the owner has not collected.
    pub(crate) fn has_remote(&self) -> bool {
        !self.thread_free.load(SeqCst).is_null()
    }

    /// Takes a block from the local free list (owner only).
    #[inline]
    pub(crate) fn pop(&self) -> Option<NonNull<u8>> {
        let b = NonNull::new(self.free.get())?;
        // SAFETY: the local free list only holds free blocks of this page
        // (mapped, 16-byte aligned, owned by the current thread), whose
        // first word is the link written by `push_local`, `extend`,
        // `refill` or `collect_remote`.
        let next = unsafe { b.as_ptr().cast::<*mut u8>().read() };
        if self.purged.get() {
            let (s, bs) = (b.as_ptr() as usize, self.block_size());
            match self.segment().commit_range(s, s + bs) {
                None => return None,
                // The checks expect the free fill in the recommitted part.
                Some(true) => checks::on_carve(b.as_ptr(), bs),
                Some(false) => {}
            }
        }
        self.free.set(next);
        self.used.store(self.used.load(Relaxed) + 1, Relaxed);
        checks::on_alloc(self, b);
        Some(b)
    }

    /// Whether the page looks as it did when the heap's last purge period
    /// began (owner only). With `mark`, a new period begins. A page used in
    /// between can be back in the same state and count as idle; its free
    /// memory may then be decommitted and committed again, which is only
    /// slower.
    pub(crate) fn idle(&self, mark: bool) -> bool {
        let now = (self.capacity.get(), self.used(), self.free.get());
        let same = self.seen.get() == now;
        if mark {
            self.seen.set(now);
        }
        same
    }

    /// Decommits the committed memory after the carved blocks (committed
    /// ahead by `extend`; owner only).
    pub(crate) fn purge_tail(&self) {
        let seg = self.segment();
        let base = seg as *const Segment as usize;
        let (start, end) = self.area();
        let carved = start + self.capacity.get() as usize * self.block_size();
        let from = (carved - base).div_ceil(1 << COMMIT_SHIFT);
        seg.decommit_units(from, (end - base) >> COMMIT_SHIFT);
    }

    /// Decommits the inside of the free blocks on the local free list
    /// (large classes; owner only): every commit unit a block covers
    /// except the one holding its link word. `pop` commits a block again
    /// before handing it out.
    pub(crate) fn purge_free_blocks(&self) {
        let bs = self.block_size();
        let unit = 1usize << COMMIT_SHIFT;
        if bs < 2 * unit {
            return;
        }
        let seg = self.segment();
        let base = seg as *const Segment as usize;
        let mut b = self.free.get();
        while !b.is_null() {
            let s = b as usize - base;
            let from = (s + std::mem::size_of::<*mut u8>()).div_ceil(unit);
            let to = (s + bs) / unit;
            if from < to {
                seg.decommit_units(from, to);
                self.purged.set(true);
            }
            // SAFETY: a free block of this page whose link word lies in a
            // commit unit that was not decommitted.
            b = unsafe { b.cast::<*mut u8>().read() };
        }
    }

    /// Returns a block to the local free list (owner only).
    ///
    /// # Safety
    ///
    /// `b` must be a live block of this page, owned by the current thread's
    /// heap, that nothing uses any more.
    #[inline]
    pub(crate) unsafe fn push_local(&self, b: NonNull<u8>) {
        // SAFETY: forwarded from the caller.
        unsafe { checks::on_free(self, b) };
        if self.linked.get() {
            // SAFETY: the block is ours and unused, so its first word may
            // hold the link.
            unsafe { b.as_ptr().cast::<*mut u8>().write(self.free.get()) };
            self.free.set(b.as_ptr());
        } else {
            self.set_free_bit(b.as_ptr() as usize);
        }
        self.used.store(self.used.load(Relaxed) - 1, Relaxed);
    }

    /// The free bits of this page, which must be a small page in use (or
    /// being taken, with its free bits committed).
    #[inline]
    fn free_bits(&self) -> &'static FreeBits {
        let at = self.segment().free_bits_at(self.index.get() as usize);
        // SAFETY: `take_page` commits these bytes between the header and
        // the first block before it calls this; they are 8-byte aligned,
        // any bytes are valid integers, only the page's owner uses them, and
        // they stay committed until the segment is released, with no page
        // in use.
        unsafe { &*(at as *const FreeBits) }
    }

    /// Marks the block at address `b` of this small page free (owner only).
    #[inline]
    fn set_free_bit(&self, b: usize) {
        let off = b % (1 << SMALL_PAGE_SHIFT);
        let w = off / WORD_BYTES;
        let word = &self.free_bits()[w];
        word.set(word.get() | 1 << (off / 16 % 64));
        self.free_words.set(self.free_words.get() | 1 << w);
    }

    /// Forgets the free bits (of an empty page, before it is given back).
    fn clear_free_bits(&self) {
        let mut words = self.free_words.replace(0);
        while words != 0 {
            self.free_bits()[words.trailing_zeros() as usize].set(0);
            words &= words - 1;
        }
    }

    /// Whether this is a page of a small segment.
    fn is_small(&self) -> bool {
        self.segment().kind() == KIND_SMALL
    }

    /// The page stops being its class's current page: later frees go to the
    /// free bits (small pages only).
    pub(crate) fn retire(&self) {
        if self.is_small() {
            self.linked.set(false);
        }
    }

    /// Links the next blocks of the free bits, in address order, into the
    /// (empty) local free list and takes the first; `None` when there are
    /// none. The page becomes the current one: frees go to the linked list
    /// from now on.
    #[inline(never)]
    pub(crate) fn refill(&self) -> Option<NonNull<u8>> {
        let mut words = self.free_words.get();
        if words == 0 || !self.free.get().is_null() {
            return None;
        }
        let bits = self.free_bits();
        let area = self.segment() as *const Segment as usize
            + ((self.index.get() as usize) << SMALL_PAGE_SHIFT);
        let (mut head, mut tail, mut n) = (null_mut::<u8>(), null_mut::<u8>(), 0);
        while words != 0 && n < REFILL_MIN {
            let w = words.trailing_zeros() as usize;
            words &= words - 1;
            let mut v = bits[w].replace(0);
            n += v.count_ones();
            while v != 0 {
                let b = (area + w * WORD_BYTES + v.trailing_zeros() as usize * 16) as *mut u8;
                v &= v - 1;
                if tail.is_null() {
                    head = b;
                } else {
                    // SAFETY: `tail` is the block before (see below).
                    unsafe { tail.cast::<*mut u8>().write(b) };
                }
                tail = b;
            }
        }
        // SAFETY: a set bit marks the start of a free block of this page
        // (`take_page` clears them all, only `set_free_bit` sets them, with
        // blocks given up by their owners, and they were cleared above), so
        // the block is ours, mapped
        // and 16-byte aligned; `words` was not zero, so there is one.
        unsafe { tail.cast::<*mut u8>().write(null_mut()) };
        self.free_words.set(words);
        self.free.set(head);
        self.linked.set(true);
        self.pop()
    }

    /// Pushes a block freed by a thread that does not own the page.
    ///
    /// # Safety
    ///
    /// `b` must be a live block of this page that nothing uses any more.
    pub(crate) unsafe fn push_remote(&self, b: NonNull<u8>) {
        // SAFETY: forwarded from the caller.
        unsafe { checks::on_free(self, b) };
        let mut head = self.thread_free.load(Relaxed);
        loop {
            // SAFETY: the block is unused and, until the exchange below
            // publishes it, only this thread sees it.
            unsafe { b.as_ptr().cast::<*mut u8>().write(head) };
            match self
                .thread_free
                .compare_exchange_weak(head, b.as_ptr(), SeqCst, Relaxed)
            {
                Ok(_) => break,
                Err(h) => head = h,
            }
        }
        // A page in its heap's full list is not looked at until the heap is
        // told (the owner sets `in_full` before re-checking `thread_free`,
        // both SeqCst, so either it sees this block or we see the flag).
        let full = self.in_full.load(SeqCst);
        // When (as far as we can tell) other threads have now freed every
        // block of the page, ask the owner to purge, so the page goes back
        // to the OS soon even if the owner rarely allocates.
        let pending = self.remote_pending.fetch_add(1, Relaxed).wrapping_add(1);
        let emptied = pending >= self.used.load(Relaxed);
        if full || emptied {
            let heap = self.heap.load(Acquire);
            if !heap.is_null() {
                // SAFETY: heaps are never freed (they are pooled), so even a
                // stale pointer refers to a valid heap; a spurious flag only
                // costs that heap a scan or a purge.
                let heap = unsafe { &*heap };
                if full {
                    heap.remote_full.store(true, Release);
                }
                if emptied {
                    heap.purge_wanted.store(true, Relaxed);
                }
            }
        }
    }

    /// Moves the blocks freed by other threads to the local free list
    /// (owner only).
    pub(crate) fn collect_remote(&self) {
        if self.thread_free.load(Relaxed).is_null() {
            return;
        }
        let mut b = self.thread_free.swap(null_mut(), Acquire);
        let mut n = 0;
        while !b.is_null() {
            // SAFETY: the remote list holds free blocks of this page, linked
            // through their first word by `push_remote` (made visible by the
            // Acquire swap); the swap made them ours.
            unsafe {
                let next = b.cast::<*mut u8>().read();
                if self.linked.get() {
                    b.cast::<*mut u8>().write(self.free.get());
                    self.free.set(b);
                } else {
                    self.set_free_bit(b as usize);
                }
                b = next;
            }
            n += 1;
        }
        self.remote_pending.fetch_sub(n, Relaxed);
        self.used.store(self.used.load(Relaxed) - n, Relaxed);
    }

    /// Carves up to [`EXTEND_BYTES`] of not yet used area into the free list,
    /// committing it as needed (owner only; the free list must be empty).
    /// `false` when there is none or the system is out of memory.
    pub(crate) fn extend(&self) -> bool {
        debug_assert!(self.free.get().is_null());
        let bs = self.block_size();
        let cap = self.capacity.get();
        let n = (self.reserved.get() - cap).min((EXTEND_BYTES / bs).max(1) as u32);
        if n == 0 {
            return false;
        }
        let first = self.start() + cap as usize * bs;
        let ahead = (cap as usize * bs).min(COMMIT_AHEAD_MAX);
        let end = (first + n as usize * bs + ahead)
            .next_multiple_of(1 << COMMIT_SHIFT)
            .min(self.area().1);
        if self.segment().commit_range(first, end).is_none() {
            return false;
        }
        for i in 0..n as usize {
            let b = (first + i * bs) as *mut u8;
            let next = if i + 1 < n as usize {
                (first + (i + 1) * bs) as *mut u8
            } else {
                null_mut()
            };
            checks::on_carve(b, bs);
            // SAFETY: block `cap + i` lies inside this page's area (`reserved`
            // blocks fit), is 16-byte aligned and has never been handed
            // out; the owner may write it.
            unsafe { b.cast::<*mut u8>().write(next) };
        }
        self.free.set(first as *mut u8);
        self.capacity.set(cap + n);
        true
    }

    /// The page's address range `[start, end)`.
    fn area(&self) -> (usize, usize) {
        let seg = self.segment();
        let shift = seg.page_shift.load(Relaxed);
        let base = seg as *const Segment as usize + ((self.index.get() as usize) << shift);
        (self.start(), base + (1 << shift))
    }

    /// Sets up a free page for blocks of class `class`, owned by `heap`.
    pub(crate) fn init(&self, class: usize, heap: &Heap) {
        let bs = crate::class::block_size(class);
        let (start, end) = self.area();
        let area = end - start;
        checks::on_page_init(self);
        debug_assert!(self.thread_free.load(Relaxed).is_null());
        self.block_size.store(bs as u32, Relaxed);
        self.class.set(class as u8);
        self.reserved.set((area / bs) as u32);
        self.capacity.set(0);
        self.used.store(0, Relaxed);
        self.remote_pending.store(0, Relaxed);
        self.free.set(null_mut());
        self.linked.set(true);
        debug_assert_eq!(self.free_words.get(), 0);
        self.purged.set(false);
        self.next.set(None);
        self.prev.set(None);
        self.in_full.store(false, Relaxed);
        self.set_heap(Some(heap));
    }

    /// Sets the owning heap (owner only).
    pub(crate) fn set_heap(&self, heap: Option<&Heap>) {
        let p = heap.map_or(null_mut(), |h| h as *const Heap as *mut Heap);
        self.heap.store(p, Release);
    }
}

impl Segment {
    /// [`KIND_SMALL`] or [`KIND_MEDIUM`].
    pub(crate) fn kind(&self) -> u8 {
        self.kind.load(Relaxed)
    }

    /// Number of pages.
    fn page_count(&self) -> usize {
        SEG_SIZE >> self.page_shift.load(Relaxed)
    }

    /// The first page that blocks are allocated from.
    fn first_page(&self) -> usize {
        if self.kind() == KIND_SMALL {
            FIRST_SMALL_PAGE
        } else {
            0
        }
    }

    /// The pages in use (owner only).
    pub(crate) fn used_pages(&'static self) -> impl Iterator<Item = &'static Page> {
        let free = self.free_pages.get();
        let n = self.page_count();
        let first = self.first_page();
        self.pages[..n]
            .iter()
            .enumerate()
            .skip(first)
            .filter(move |&(i, _)| free & (1 << i) == 0)
            .map(|(_, p)| p)
    }

    /// Whether every page is free.
    pub(crate) fn is_empty(&self) -> bool {
        self.used_pages.get() == 0
    }

    /// Whether some page is free.
    pub(crate) fn has_free_page(&self) -> bool {
        self.free_pages.get() != 0
    }

    /// The address of the free bits of page `i` (small segments).
    #[inline]
    fn free_bits_at(&self, i: usize) -> usize {
        let base = self as *const Segment as usize;
        base + META_SIZE + i % MAX_PAGES * std::mem::size_of::<FreeBits>()
    }

    /// Takes a free page (owner only); `None` when there is none or the
    /// system is out of memory.
    pub(crate) fn take_page(&'static self) -> Option<&'static Page> {
        let free = self.free_pages.get();
        if free == 0 {
            return None;
        }
        // A page that still holds its memory first.
        let warm = self.warm.get();
        let i = if warm != 0 { warm } else { free }.trailing_zeros() as usize;
        if self.kind() == KIND_SMALL {
            let bits = self.free_bits_at(i);
            self.commit_range(bits, bits + std::mem::size_of::<FreeBits>())?;
            // They may hold old block contents: the segment may have had
            // pages of another kind, and a decommit keeps partial OS pages
            // (4 KiB units on a system with 64 KiB pages).
            for word in self.pages[i].free_bits() {
                word.set(0);
            }
        }
        self.free_pages.set(free & !(1 << i));
        self.warm.set(warm & !(1 << i));
        self.aged.set(self.aged.get() & !(1 << i));
        self.used_pages.set(self.used_pages.get() + 1);
        Some(&self.pages[i])
    }

    fn unit_committed(&self, u: usize) -> bool {
        self.committed[u / 64].get() & (1 << (u % 64)) != 0
    }

    fn set_units(&self, from: usize, to: usize, on: bool) {
        let mut changed = 0;
        for u in from..to {
            let w = &self.committed[u / 64];
            let bit = 1u64 << (u % 64);
            changed += usize::from((w.get() & bit != 0) != on);
            w.set(if on { w.get() | bit } else { w.get() & !bit });
        }
        let counter = &COMMITTED[usize::from(self.kind()).clamp(1, 4) - 1];
        if on {
            counter.fetch_add(changed << COMMIT_SHIFT, Relaxed);
            let total: usize = COMMITTED.iter().map(|c| c.load(Relaxed)).sum();
            COMMITTED_PEAK.fetch_max(total, Relaxed);
        } else {
            counter.fetch_sub(changed << COMMIT_SHIFT, Relaxed);
            let _ = DECOMMITTED.try_with(|d| d.set(d.get().wrapping_add(changed << COMMIT_SHIFT)));
        }
    }

    /// The address range of commit units `[from, to)`, without the header.
    fn unit_range(&self, from: usize, to: usize) -> (usize, usize) {
        let base = self as *const Segment as usize;
        let start = (base + (from << COMMIT_SHIFT)).max(base + META_SIZE);
        (start, base + (to << COMMIT_SHIFT))
    }

    /// Commits the units overlapping `[start, end)` (inside the page area)
    /// that are not committed yet (owner only): whether it committed any,
    /// `None` when out of memory.
    fn commit_range(&self, start: usize, end: usize) -> Option<bool> {
        let mut any = false;
        let base = self as *const Segment as usize;
        let last = (end - 1 - base) >> COMMIT_SHIFT;
        let mut u = (start - base) >> COMMIT_SHIFT;
        while u <= last {
            if self.unit_committed(u) {
                u += 1;
                continue;
            }
            let from = u;
            while u <= last && !self.unit_committed(u) {
                u += 1;
            }
            let (s, e) = self.unit_range(from, u);
            // SAFETY: a page-aligned range of this segment's page area (not
            // the header) that is not committed, so it holds no live block.
            if s < e && !unsafe { os::commit(NonNull::new_unchecked(s as *mut u8), e - s) } {
                return None;
            }
            self.set_units(from, u, true);
            any = true;
        }
        Some(any)
    }

    /// Decommits the committed units of a free page's area `[start, end)`
    /// (owner only). Page areas begin and end at unit boundaries, except
    /// page 0, whose first unit is shared only with the header (which
    /// `unit_range` leaves out).
    fn decommit_range(&self, start: usize, end: usize) {
        let base = self as *const Segment as usize;
        self.decommit_units((start - base) >> COMMIT_SHIFT, (end - base) >> COMMIT_SHIFT);
    }

    /// Decommits the committed units in `[from, last)` (owner only; they
    /// must hold no live block, and the header is left out).
    fn decommit_units(&self, from: usize, last: usize) {
        let mut u = from;
        while u < last {
            if !self.unit_committed(u) {
                u += 1;
                continue;
            }
            let from = u;
            while u < last && self.unit_committed(u) {
                u += 1;
            }
            let (s, e) = self.unit_range(from, u);
            if s < e {
                // SAFETY: a page-aligned range of free page area or of the
                // inside of free blocks (not the header): nothing in it is
                // live, and it is committed again (`commit_range`) before
                // any block in it is handed out.
                unsafe { os::decommit(NonNull::new_unchecked(s as *mut u8), e - s) };
            }
            self.set_units(from, u, false);
        }
    }

    /// Returns memory of the free pages to the OS (owner only): of all of
    /// them, or of those that were free when the last purge period began.
    /// With `mark`, a new period begins.
    pub(crate) fn purge(&'static self, all: bool, mark: bool) {
        let warm = self.warm.get();
        let mut go = if all { warm } else { warm & self.aged.get() };
        self.warm.set(warm & !go);
        self.aged
            .set(if mark { warm } else { self.aged.get() } & !go);
        while go != 0 {
            let (s, e) = self.pages[go.trailing_zeros() as usize].area();
            self.decommit_range(s, e);
            go &= go - 1;
        }
    }

    /// Decommits the whole page area of an empty segment.
    fn decommit_all(&self) {
        let (p, len) = self.data();
        // SAFETY: the page area of an empty segment: no block in it is live
        // and the header (where stale readers look) is not part of it.
        unsafe { os::decommit(p, len) };
        self.set_units(0, COMMIT_UNITS, false);
        self.warm.set(0);
        self.aged.set(0);
    }

    /// Returns an empty page (owner only).
    pub(crate) fn put_page(&self, page: &Page) {
        debug_assert!(page.used() == 0 && page.thread_free.load(Relaxed).is_null());
        page.clear_free_bits();
        page.set_heap(None);
        page.in_full.store(false, Relaxed);
        let i = page.index.get();
        self.warm.set(self.warm.get() | (1 << i));
        self.free_pages.set(self.free_pages.get() | (1 << i));
        self.used_pages.set(self.used_pages.get() - 1);
    }

    /// Sets up an empty segment for pages of `kind`. Uses only field
    /// stores, as other threads may still read stale page atomics.
    fn init(&self, kind: u8) {
        let shift = match kind {
            KIND_SMALL => SMALL_PAGE_SHIFT,
            KIND_MEDIUM => MEDIUM_PAGE_SHIFT,
            _ => LARGE_PAGE_SHIFT,
        };
        self.kind.store(kind, Relaxed);
        self.page_shift.store(shift as u8, Relaxed);
        let base = self as *const Segment as usize;
        let n = SEG_SIZE >> shift;
        let first = base
            + if kind == KIND_SMALL {
                SMALL_START
            } else {
                META_SIZE
            };
        for (i, page) in self.pages.iter().enumerate().take(n) {
            page.index.set(i as u8);
            let start = base + (i << shift);
            page.start.store(start.max(first), Relaxed);
            page.set_heap(None);
            page.in_full.store(false, Relaxed);
        }
        let all = if n == 64 { u64::MAX } else { (1 << n) - 1 };
        self.free_pages.set(all & (u64::MAX << self.first_page()));
        self.used_pages.set(0);
        self.in_avail.set(false);
        self.next.set(None);
        self.prev.set(None);
    }

    fn data(&self) -> (NonNull<u8>, usize) {
        let base = self as *const Segment as usize;
        // SAFETY: base + META_SIZE is inside the segment, never null.
        let p = unsafe { NonNull::new_unchecked((base + META_SIZE) as *mut u8) };
        (p, SEG_SIZE - META_SIZE)
    }
}

/// A singly linked list of segments (through `Segment::next`).
struct SegStack {
    head: Option<&'static Segment>,
    len: usize,
}

impl SegStack {
    const fn new() -> Self {
        SegStack { head: None, len: 0 }
    }

    fn push(&mut self, seg: &'static Segment) {
        seg.prev.set(None);
        seg.next.set(self.head);
        self.head = Some(seg);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<&'static Segment> {
        let seg = self.head?;
        self.head = seg.next.get();
        seg.next.set(None);
        self.len -= 1;
        Some(seg)
    }
}

/// Empty segments, decommitted except for their header.
static CACHE: Lock<SegStack> = Lock::new(SegStack::new());
/// Segments of exited threads that still have blocks in use.
static ABANDONED: Lock<SegStack> = Lock::new(SegStack::new());

/// An empty segment for pages of `kind`, from the cache or the OS.
pub(crate) fn new_segment(kind: u8) -> Option<&'static Segment> {
    // At process exit an ended thread may hold the cache's lock.
    let cached = CACHE.lock_or_skip().and_then(|mut c| c.pop());
    let seg = match cached {
        Some(seg) => seg,
        None => {
            // Page memory is committed as blocks are carved (`extend`).
            let p = os::reserve(SEG_SIZE, SEG_SIZE)?;
            SEGMENTS.fetch_add(1, Relaxed);
            // SAFETY: the start of the fresh reservation just made.
            if !unsafe { os::commit(p, META_SIZE) } {
                // SAFETY: the reservation just made, never handed out.
                unsafe { os::unmap(p, SEG_SIZE) };
                return None;
            }
            // SAFETY: a fresh mapping of SEG_SIZE bytes whose first
            // META_SIZE bytes are committed and zeroed, aligned for `Segment`;
            // all-zero bytes are a valid `Segment` (atomics, integer and
            // pointer cells, `None` links). It is never unmapped, so the
            // reference may be `'static`.
            let seg = unsafe { &*(p.as_ptr() as *const Segment) };
            let mut head = ALL_SEGMENTS.load(Relaxed);
            loop {
                seg.all_next.store(head, Relaxed);
                match ALL_SEGMENTS.compare_exchange_weak(
                    head,
                    seg as *const Segment as *mut Segment,
                    Release,
                    Relaxed,
                ) {
                    Ok(_) => break,
                    Err(h) => head = h,
                }
            }
            seg
        }
    };
    seg.init(kind);
    Some(seg)
}

/// Gives an empty segment back (to the cache).
pub(crate) fn release_segment(seg: &'static Segment) {
    debug_assert!(seg.is_empty());
    seg.decommit_all();
    // At process exit (see `new_segment`) the segment is simply left.
    if let Some(mut cache) = CACHE.lock_or_skip() {
        cache.push(seg);
    }
}

/// The highest sum of [`COMMITTED`] so far.
pub(crate) static COMMITTED_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Every segment ever mapped (linked through `all_next`; never unmapped).
static ALL_SEGMENTS: AtomicPtr<Segment> = AtomicPtr::new(null_mut());

/// Bytes of the blocks in use in segments, by kind (small, medium, large):
/// an estimate read from page descriptors while their owners run.
pub(crate) fn in_use() -> [usize; 3] {
    let mut out = [0; 3];
    let mut p = ALL_SEGMENTS.load(Acquire);
    while !p.is_null() {
        // SAFETY: segments in the list are never unmapped, and their
        // headers are valid (zeroed or initialized) at all times.
        let seg = unsafe { &*p };
        let k = match seg.kind() {
            KIND_SMALL => 0,
            KIND_MEDIUM => 1,
            _ => 2,
        };
        for page in &seg.pages[..seg.page_count()] {
            if !page.heap.load(Relaxed).is_null() {
                out[k] += page.used.load(Relaxed) as usize * page.block_size();
            }
        }
        p = seg.all_next.load(Relaxed);
    }
    out
}

/// Heaps created.
pub(crate) static HEAPS: AtomicUsize = AtomicUsize::new(0);
/// Segments mapped (they are never unmapped).
pub(crate) static SEGMENTS: AtomicUsize = AtomicUsize::new(0);
/// Committed bytes of segment page areas (headers not included), by kind:
/// small, medium, huge (unused), large.
pub(crate) static COMMITTED: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

thread_local! {
    /// Bytes this thread decommitted (see [`decommitted`]).
    static DECOMMITTED: Cell<usize> = const { Cell::new(0) };
}

/// Bytes the current thread has decommitted so far (wraps; only
/// differences are used): what bounds a purge's work (`Heap::purge`).
pub(crate) fn decommitted() -> usize {
    DECOMMITTED.try_with(Cell::get).unwrap_or(0)
}

/// Milliseconds since the first call (wraps after 49 days; only
/// differences are used).
pub(crate) fn ticks() -> u32 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(std::time::Instant::now);
    epoch.elapsed().as_millis() as u32
}

/// Publishes a segment whose owner thread exits. (When the exit hook gives
/// up waiting for the lock, see `Lock::lock_or_skip`, the segment is left
/// as it is: its live blocks stay valid, and frees of them go to the
/// pages' remote lists, which nobody collects.)
pub(crate) fn abandon(seg: &'static Segment) {
    if let Some(mut abandoned) = ABANDONED.lock_or_skip() {
        abandoned.push(seg);
    }
}

/// Takes an abandoned segment over, if any.
pub(crate) fn reclaim() -> Option<&'static Segment> {
    // At process exit (see `new_segment`) a new segment does.
    ABANDONED.lock_or_skip()?.pop()
}

/// Memory for a new heap (heaps are never freed; `heap.rs` pools them).
pub(crate) fn new_heap() -> Option<&'static Heap> {
    static CHUNK: Lock<(usize, usize)> = Lock::new((0, 0));
    let size = std::mem::size_of::<Heap>();
    let align = std::mem::align_of::<Heap>();
    let mut c = CHUNK.lock();
    let mut at = c.0.next_multiple_of(align);
    if at + size > c.1 {
        let len = size.next_multiple_of(os::GRANULARITY);
        let p = os::map(len, os::GRANULARITY)?.as_ptr() as usize;
        *c = (p, p + len);
        at = p;
    }
    c.0 = at + size;
    HEAPS.fetch_add(1, Relaxed);
    let p = at as *mut Heap;
    // SAFETY: `p` is aligned, inside a mapping of ours that is never
    // unmapped, and no other heap uses these bytes (the bump pointer moved
    // past them under the lock).
    unsafe {
        p.write(Heap::new());
        Some(&*p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_page_has_no_free_bits() {
        // Old contents where the free bits lie (a decommit may keep them)
        // must not be taken for free blocks.
        let seg = new_segment(KIND_SMALL).unwrap();
        let page = seg.take_page().unwrap();
        page.free_bits().iter().for_each(|w| w.set(u64::MAX));
        seg.put_page(page);
        let again = seg.take_page().unwrap();
        assert!(std::ptr::eq(page, again));
        assert!(again.free_bits().iter().all(|w| w.get() == 0));
        seg.put_page(again);
        release_segment(seg);
    }
}
