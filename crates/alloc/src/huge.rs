//! Huge allocations: blocks larger than the biggest size class (or more
//! aligned than the classes allow) get a mapping of their own.
//!
//! The mapping is [`SEG_SIZE`]-aligned and starts with a [`Header`] whose
//! first byte is [`KIND_HUGE`], like a segment's kind, so `dealloc` finds
//! it at `p & !(SEG_SIZE - 1)`. The block starts `offset` bytes in (the
//! alignment, at least the header size). Alignments above [`MAX_ALIGN`]
//! use a mapping aligned to the alignment with the block at offset `align`
//! (so the header is `align` bytes before the block, and `dealloc` relies
//! on the layout's alignment to find it).
//!
//! Freed mappings of up to [`CACHE_MAX_ENTRY`] bytes are kept in a small
//! cache (at most [`CACHE_MAX_TOTAL`] bytes), as growing vectors and
//! strings allocate them over and over.

#![allow(unsafe_code)]

use std::ptr::NonNull;
use std::sync::Mutex;

use crate::meta::{KIND_FREED, KIND_HUGE, SEG_SIZE};
use crate::{checks, fatal, os};

/// The largest alignment served with the header at the mapping's start.
pub(crate) const MAX_ALIGN: usize = 1 << 20;

/// Largest mapping the cache keeps.
const CACHE_MAX_ENTRY: usize = 1 << 20;
/// Bytes the cache keeps at most.
const CACHE_MAX_TOTAL: usize = 2 << 20;
/// Entries of the cache.
const CACHE_ENTRIES: usize = 8;

#[repr(C)]
struct Header {
    /// [`KIND_HUGE`] (first byte, like a segment's kind).
    kind: u8,
    /// Bytes from the mapping's start to the block.
    offset: usize,
    /// Bytes of the mapping.
    len: usize,
}

const HEADER_SIZE: usize = std::mem::size_of::<Header>().next_multiple_of(16);

/// Freed mappings: `(base, len)`.
struct Cache {
    entries: [(usize, usize); CACHE_ENTRIES],
    count: usize,
    total: usize,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    entries: [(0, 0); CACHE_ENTRIES],
    count: 0,
    total: 0,
});

/// Bytes mapped for live huge blocks.
pub(crate) static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bytes in the cache.
pub(crate) fn cached() -> usize {
    lock().total
}

/// Unmaps every cached mapping (see [`crate::trim`]).
pub(crate) fn trim_cache() {
    let mut c = lock();
    while c.count > 0 {
        c.count -= 1;
        let (b, l) = c.entries[c.count];
        c.total -= l;
        // SAFETY: cached mappings are unused huge mappings of ours.
        unsafe { os::unmap(NonNull::new_unchecked(b as *mut u8), l) };
    }
}

fn lock() -> std::sync::MutexGuard<'static, Cache> {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A mapping of at least `len` bytes aligned to [`SEG_SIZE`]: from the
/// cache (`(base, len, false)`) or the OS (`(base, len, true)`, zeroed).
fn get(len: usize, align: usize) -> Option<(usize, usize, bool)> {
    // (Not at process exit: an ended thread may hold the cache's lock.)
    if align <= SEG_SIZE && len <= CACHE_MAX_ENTRY && !os::process_exiting() {
        let mut c = lock();
        // Best fit, but not more than twice the request.
        let mut best: Option<usize> = None;
        for i in 0..c.count {
            let l = c.entries[i].1;
            if l >= len && l / 2 <= len && best.is_none_or(|b| l < c.entries[b].1) {
                best = Some(i);
            }
        }
        if let Some(i) = best {
            let e = c.entries[i];
            c.count -= 1;
            c.entries[i] = c.entries[c.count];
            c.total -= e.1;
            return Some((e.0, e.1, false));
        }
    }
    let p = os::map(len, align.max(SEG_SIZE))?;
    Some((p.as_ptr() as usize, len, true))
}

/// Frees a mapping (into the cache if it fits).
///
/// # Safety
///
/// `(base, len)` must be a live huge mapping that nothing uses any more.
unsafe fn put(base: usize, len: usize) {
    if len <= CACHE_MAX_ENTRY && base.is_multiple_of(SEG_SIZE) && !os::process_exiting() {
        let mut c = lock();
        // Make room: drop the oldest entries while over budget.
        while c.count > 0 && (c.count == CACHE_ENTRIES || c.total + len > CACHE_MAX_TOTAL) {
            let (b, l) = c.entries[0];
            c.count -= 1;
            c.entries[0] = c.entries[c.count];
            c.total -= l;
            // SAFETY: cached mappings are unused huge mappings of ours.
            unsafe { os::unmap(NonNull::new_unchecked(b as *mut u8), l) };
        }
        let n = c.count;
        c.entries[n] = (base, len);
        c.count += 1;
        c.total += len;
        return;
    }
    // SAFETY: forwarded from the caller (a mapping of `len` bytes at `base`).
    unsafe { os::unmap(NonNull::new_unchecked(base as *mut u8), len) };
}

/// Allocates a huge block: the pointer and whether its memory is known to
/// be zeroed.
pub(crate) fn alloc(size: usize, align: usize) -> Option<(NonNull<u8>, bool)> {
    let offset = if align <= MAX_ALIGN {
        align.max(HEADER_SIZE)
    } else {
        align
    };
    let len = offset
        .checked_add(size)?
        .checked_next_multiple_of(os::GRANULARITY)?;
    let (base, len, zeroed) = get(len, align)?;
    LIVE.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
    let header = base as *mut Header;
    // SAFETY: `base` starts a mapping of `len >= offset + size` bytes that
    // we now own exclusively; the header fits before the block.
    unsafe {
        header.write(Header {
            kind: KIND_HUGE,
            offset,
            len,
        })
    };
    let p = (base + offset) as *mut u8;
    // SAFETY: the bytes after the block's `size` are inside the mapping.
    unsafe { checks::set_huge_guard(p, size, len - offset) };
    NonNull::new(p).map(|p| (p, zeroed))
}

/// The header of a live huge block.
///
/// # Safety
///
/// `p` must be a live huge block allocated with alignment `align`.
unsafe fn header(p: *mut u8, align: usize) -> *mut Header {
    let base = if align <= MAX_ALIGN {
        p as usize & !(SEG_SIZE - 1)
    } else {
        p as usize - align
    };
    let h = base as *mut Header;
    // SAFETY: forwarded from the caller: the header of a live block is
    // mapped and only this thread uses it (it frees or resizes the block).
    let kind = unsafe { (*h).kind };
    if kind != KIND_HUGE {
        fatal(if kind == KIND_FREED {
            "double free of a huge block"
        } else {
            "free of a pointer this allocator did not allocate"
        });
    }
    h
}

/// Frees a huge block of `size` requested bytes.
///
/// # Safety
///
/// `p` must be a live huge block allocated with alignment `align` that
/// nothing uses any more.
pub(crate) unsafe fn free(p: *mut u8, size: usize, align: usize) {
    // SAFETY: forwarded from the caller.
    unsafe {
        let h = header(p, align);
        checks::check_huge_guard(p, size, (*h).len - (*h).offset);
        (*h).kind = KIND_FREED;
        LIVE.fetch_sub((*h).len, std::sync::atomic::Ordering::Relaxed);
        put(h as usize, (*h).len);
    }
}

/// Bytes usable from a huge block.
///
/// # Safety
///
/// `p` must be a live huge block allocated with alignment `align`.
pub(crate) unsafe fn capacity(p: *mut u8, align: usize) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe {
        let h = header(p, align);
        (*h).len - (*h).offset
    }
}

/// Updates the checks' guard bytes of a block resized in place
/// (`new <= capacity`).
///
/// # Safety
///
/// `p` must be a live huge block of `old` requested bytes allocated with
/// alignment `align`, used only by the current thread.
pub(crate) unsafe fn resize(p: *mut u8, old: usize, new: usize, align: usize) {
    // SAFETY: forwarded from the caller.
    unsafe {
        let h = header(p, align);
        let cap = (*h).len - (*h).offset;
        checks::check_huge_guard(p, old, cap);
        checks::set_huge_guard(p, new, cap);
    }
}
