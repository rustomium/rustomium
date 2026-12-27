//! rustOmium's global memory allocator: thread-local heaps with size
//! classes, carved from 4 MiB OS segments.
//!
//! Turn it on in a binary with
//!
//! ```ignore
//! #[global_allocator]
//! static GLOBAL: rustomium_alloc::RustomiumAlloc = rustomium_alloc::RustomiumAlloc;
//! ```
//!
//! (the `custom-alloc` feature of `rustomium`, `oxjs` and `xtask`).
//!
//! # Design
//!
//! - **Size classes** (`class.rs`): 76 classes from 16 bytes to 512 KiB,
//!   eight per power of two from 128 bytes to 4 KiB, four above.
//! - **Segments and pages** (`meta.rs`): 4 MiB-aligned segments from the OS
//!   (`os.rs`: `VirtualAlloc` / `mmap`), split into 64 KiB pages (classes up
//!   to 4 KiB), 512 KiB pages (up to 32 KiB) or one page per segment (up to
//!   512 KiB). A page holds blocks of one class with a local free list and,
//!   for small pages, a bitmap of the blocks freed while the page was not
//!   the current one, which come back in address order; the segment header
//!   holds the page descriptors, so a block's page is found by masking its
//!   address. Page memory is committed in OS pages (4 KiB;
//!   16 KiB on Apple) as blocks are carved, and pages that stay free for a
//!   moment are decommitted (purged); [`trim`] purges at once.
//! - **Thread-local heaps** (`heap.rs`): each thread allocates from its own
//!   pages without locks or atomics. Frees by the owner thread go to the
//!   page's local list; frees by other threads go to the page's lock-free
//!   remote list, which the owner collects when it runs out of blocks.
//!   Exited threads abandon their non-empty segments, which other threads
//!   take over.
//! - **Huge blocks** (`huge.rs`): over 512 KiB (or alignment over 4 KiB)
//!   get a mapping of their own; a few freed mappings are cached.
//! - `realloc` keeps the block when the new size still fits it and uses at
//!   least half of it, and a huge block whenever its mapping has the room
//!   (one that grew before has: `huge.rs`).
//!
//! The `checks` feature adds a debug mode (`checks.rs`): free-block fills,
//! guard bytes after each block, and a live-block bitmap that turns double
//! frees and invalid frees into an abort with a message.
//!
//! # Unsafe code
//!
//! This crate is one of the few allowed to use `unsafe`; every block needs
//! a `// SAFETY:` comment. It is confined to `os.rs` (system calls),
//! `meta.rs` (the segment layout and free-list links), `huge.rs` (huge
//! block headers), `checks.rs` (debug fills), `lock.rs` (the lock) and the [`GlobalAlloc`]
//! implementation here; `class.rs` and `heap.rs` forbid it.

#![deny(unsafe_code)]

mod checks;
mod class;
mod heap;
mod huge;
mod lock;
mod meta;
mod os;

use std::alloc::{GlobalAlloc, Layout};
use std::ptr::{NonNull, null_mut};

use meta::{KIND_HUGE, KIND_LARGE, KIND_MEDIUM, KIND_SMALL, SEG_SIZE};

/// The allocator. Zero-sized: all state is global or thread-local.
#[derive(Debug, Default, Clone, Copy)]
pub struct RustomiumAlloc;

/// Returns free memory to the operating system now: the free pages of the
/// calling thread's heap, including the insides of its free large blocks
/// (other threads return theirs shortly after freeing them), and the cached
/// huge blocks. Cheap when there is nothing to return; a no-op when this
/// allocator is not the global allocator.
///
/// For callers that just released a lot of memory, e.g. the renderer's
/// post-load memory trim.
pub fn trim() {
    heap::trim();
    huge::trim_cache();
}

/// [`trim`] for the calling thread's heap and the cached huge blocks only:
/// for a thread that freed much and is about to sleep (a heap returns free
/// memory only while its thread allocates or frees).
pub fn trim_thread() {
    heap::trim_thread();
    huge::trim_cache();
}

/// Memory statistics of the allocator (a diagnostic; see [`stats`]).
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct Stats {
    /// Bytes mapped from the OS (address space: segments, huge blocks,
    /// heaps).
    pub mapped: usize,
    /// Segments mapped (4 MiB each; never unmapped, only decommitted).
    pub segments: usize,
    /// Committed bytes of segment pages for small (up to 4 KiB), medium (up
    /// to 32 KiB) and large (up to 512 KiB) blocks, in use or free.
    pub committed: [usize; 3],
    /// Estimated bytes of the blocks in use in those pages (read from other
    /// threads' pages while they run; abandoned segments not included).
    pub in_use: [usize; 3],
    /// The highest total of `committed` so far.
    pub committed_peak: usize,
    /// Committed bytes of live huge blocks.
    pub huge_live: usize,
    /// Bytes of freed huge blocks kept for reuse.
    pub huge_cached: usize,
    /// Thread heaps created (heaps of exited threads are reused).
    pub heaps: usize,
}

/// Current [`Stats`] (walks every segment's page descriptors).
pub fn stats() -> Stats {
    use std::sync::atomic::Ordering::Relaxed;
    let c = &meta::COMMITTED;
    Stats {
        mapped: os::mapped(),
        segments: meta::SEGMENTS.load(Relaxed),
        committed: [c[0].load(Relaxed), c[1].load(Relaxed), c[3].load(Relaxed)],
        in_use: meta::in_use(),
        committed_peak: meta::COMMITTED_PEAK.load(Relaxed),
        huge_live: huge::LIVE.load(Relaxed),
        huge_cached: huge::cached(),
        heaps: meta::HEAPS.load(Relaxed),
    }
}

/// Bytes currently mapped from the operating system: segments (including
/// empty cached ones) and huge blocks. A diagnostic; cheap to call.
pub fn mapped_bytes() -> usize {
    os::mapped()
}

/// Writes `msg` to stderr and aborts (heap corruption or misuse).
#[cold]
pub(crate) fn fatal(msg: &str) -> ! {
    use std::io::Write;
    let mut e = std::io::stderr();
    let _ = e.write_all(b"rustomium-alloc: fatal: ");
    let _ = e.write_all(msg.as_bytes());
    let _ = e.write_all(b"\n");
    std::process::abort()
}

/// Allocates `size` bytes aligned to `align`; also says whether the memory
/// is known to be zeroed.
#[allow(unsafe_code)]
#[inline]
fn alloc_impl(size: usize, align: usize) -> (*mut u8, bool) {
    match class::class_for(size, align) {
        Some(c) => {
            let b = match heap::current() {
                Some(h) => h.alloc(c),
                None => heap::alloc_global(c),
            };
            match b {
                Some(b) => {
                    // SAFETY: a fresh block of class `c`, owned by us.
                    unsafe { checks::set_guard(b.as_ptr(), size, class::block_size(c)) };
                    (b.as_ptr(), false)
                }
                None => (null_mut(), false),
            }
        }
        None => huge_impl(size, align, false),
    }
}

/// [`alloc_impl`] for a huge block (see [`huge::alloc`]).
fn huge_impl(size: usize, align: usize, growing: bool) -> (*mut u8, bool) {
    huge::alloc(size, align, growing).map_or((null_mut(), false), |(p, z)| (p.as_ptr(), z))
}

/// Frees a block of `size` requested bytes aligned to `align`.
///
/// # Safety
///
/// `p` must be a live block from [`alloc_impl`] with this size and
/// alignment (as `GlobalAlloc::dealloc` requires).
#[allow(unsafe_code)]
#[inline]
unsafe fn dealloc_impl(p: *mut u8, size: usize, align: usize) {
    if align > huge::MAX_ALIGN {
        // SAFETY: forwarded from the caller (such blocks are always huge).
        unsafe { huge::free(p, size, align) };
        return;
    }
    let base = p as usize & !(SEG_SIZE - 1);
    // SAFETY: a live block's segment or huge mapping starts at `base`.
    match unsafe { meta::kind_at(base) } {
        KIND_SMALL | KIND_MEDIUM | KIND_LARGE => {
            // SAFETY: `p` is a live block of a segment (its kind says so).
            let page = unsafe { meta::page_of(p) };
            checks::validate(page, p);
            // SAFETY: the block holds `block_size` bytes and is ours to free.
            unsafe { checks::check_guard(p, size, page.block_size()) };
            // SAFETY: a live, non-null block of `page` that the caller gives up.
            let b = unsafe { NonNull::new_unchecked(p) };
            match heap::current_if_any() {
                Some(h) if page.owned_by(h) => {
                    // SAFETY: as above, and the page is owned by this
                    // thread's heap.
                    unsafe { page.push_local(b) };
                    h.after_local_free(page);
                }
                // SAFETY: as above.
                _ => unsafe { page.push_remote(b) },
            }
        }
        // SAFETY: forwarded from the caller (the kind says huge).
        KIND_HUGE => unsafe { huge::free(p, size, align) },
        meta::KIND_FREED => fatal("double free of a huge block"),
        _ => fatal("free of a pointer this allocator did not allocate"),
    }
}

/// Resizes a block of `size` requested bytes where it is, if it can stay
/// there for `new_size`.
///
/// # Safety
///
/// As for [`dealloc_impl`].
#[allow(unsafe_code)]
unsafe fn resize_in_place(p: *mut u8, size: usize, new_size: usize, align: usize) -> bool {
    if align > huge::MAX_ALIGN {
        return false;
    }
    let base = p as usize & !(SEG_SIZE - 1);
    // SAFETY: a live block's segment or huge mapping starts at `base`.
    match unsafe { meta::kind_at(base) } {
        KIND_SMALL | KIND_MEDIUM | KIND_LARGE => {
            // SAFETY: `p` is a live block of a segment.
            let bs = unsafe { meta::page_of(p) }.block_size();
            let fits = new_size <= bs
                && (new_size >= bs / 2
                    || class::class_for(new_size, align).map(class::block_size) == Some(bs));
            if fits {
                // SAFETY: the block holds `bs` bytes and is the caller's.
                unsafe {
                    checks::check_guard(p, size, bs);
                    checks::set_guard(p, new_size, bs);
                }
            }
            fits
        }
        // A size that has a class must not keep a huge block (dealloc does
        // not care, but the memory would be wasted).
        KIND_HUGE => {
            class::class_for(new_size, align).is_none()
                // SAFETY: `p` is a live huge block, the caller's.
                && unsafe { huge::resize(p, size, new_size, align) }
        }
        _ => false,
    }
}

// SAFETY: blocks are valid for their layout (size classes and huge
// mappings cover at least the requested size at the requested alignment),
// distinct live blocks never overlap, and `dealloc`/`realloc` accept exactly
// the blocks this allocator returned (see the module documentation).
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for RustomiumAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc_impl(layout.size(), layout.align()).0
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let (p, zeroed) = alloc_impl(layout.size(), layout.align());
        if !p.is_null() && !zeroed {
            // SAFETY: a fresh block of at least `layout.size()` bytes.
            unsafe { p.write_bytes(0, layout.size()) };
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc's contract: `ptr` is a live block of ours
        // allocated with `layout`.
        unsafe { dealloc_impl(ptr, layout.size(), layout.align()) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        // SAFETY: GlobalAlloc's contract: `ptr` is a live block of ours
        // allocated with `layout`.
        if unsafe { resize_in_place(ptr, size, new_size, align) } {
            return ptr;
        }
        let (new, _) = if new_size > size && class::class_for(new_size, align).is_none() {
            huge_impl(new_size, align, true)
        } else {
            alloc_impl(new_size, align)
        };
        if !new.is_null() {
            // SAFETY: both blocks are live, distinct and at least
            // `min(size, new_size)` bytes long; then the old one is freed
            // with its layout.
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, size.min(new_size));
                dealloc_impl(ptr, size, align);
            }
        }
        new
    }
}

#[cfg(test)]
mod tests;
