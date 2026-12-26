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
//! A block that `realloc` grows takes more address space than it needs
//! ([`growth_room`]): only its first `len` bytes are committed, and growing
//! it again commits more of the range instead of copying the block into a
//! new mapping. A block that shrinks gives the memory after it back and
//! stays where it is, too.
//!
//! Freed mappings of up to [`CACHE_MAX_ENTRY`] bytes are kept in a small
//! cache (at most [`CACHE_MAX_TOTAL`] bytes), as growing vectors and
//! strings allocate them over and over.

#![allow(unsafe_code)]

use std::ptr::NonNull;

use crate::lock::{Guard, Lock};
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
    /// Usable (committed) bytes from the mapping's start.
    len: usize,
    /// Bytes of the mapping, `len` or more: address space the block can
    /// grow into.
    reserved: usize,
}

const HEADER_SIZE: usize = std::mem::size_of::<Header>().next_multiple_of(16);

/// A mapping: its base, its committed bytes from there on, and all its
/// bytes.
#[derive(Clone, Copy)]
struct Mapping {
    base: usize,
    len: usize,
    reserved: usize,
}

impl Mapping {
    const NONE: Mapping = Mapping {
        base: 0,
        len: 0,
        reserved: 0,
    };

    /// Unmaps it.
    ///
    /// # Safety
    ///
    /// A live huge mapping that nothing uses any more.
    unsafe fn unmap(self) {
        // SAFETY: forwarded from the caller; a mapping's base is not null.
        unsafe { os::unmap(NonNull::new_unchecked(self.base as *mut u8), self.reserved) };
    }
}

/// Freed mappings.
struct Cache {
    entries: [Mapping; CACHE_ENTRIES],
    count: usize,
    total: usize,
}

static CACHE: Lock<Cache> = Lock::new(Cache {
    entries: [Mapping::NONE; CACHE_ENTRIES],
    count: 0,
    total: 0,
});

/// Committed bytes of live huge blocks.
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
        let m = c.entries[c.count];
        c.total -= m.len;
        // SAFETY: cached mappings are unused huge mappings of ours.
        unsafe { m.unmap() };
    }
}

fn lock() -> Guard<'static, Cache> {
    CACHE.lock()
}

/// Address space to take for a block of `len` bytes (with its header) that
/// is growing: seven times its size more, at most 1 GiB. A block then moves
/// at most once each time it has grown eightfold. Address space alone costs
/// next to nothing (it is not committed), where there is enough of it.
fn growth_room(len: usize) -> usize {
    const MAX_ROOM: u64 = 1 << 30;
    if usize::BITS < 64 {
        return 0;
    }
    len.saturating_mul(7).min(MAX_ROOM as usize)
}

/// A mapping of at least `len` usable bytes aligned to [`SEG_SIZE`], and
/// whether they are zeroed: from the cache (not zeroed) or the OS (zeroed),
/// then with `room` more bytes of address space if the system gives them.
fn get(len: usize, align: usize, room: usize) -> Option<(Mapping, bool)> {
    // (Not at process exit: an ended thread may hold the cache's lock.)
    if align <= SEG_SIZE
        && len <= CACHE_MAX_ENTRY
        && let Some(mut c) = CACHE.lock_or_skip()
    {
        // Best fit, but not more than twice the request.
        let mut best: Option<usize> = None;
        for i in 0..c.count {
            let l = c.entries[i].len;
            if l >= len && l / 2 <= len && best.is_none_or(|b| l < c.entries[b].len) {
                best = Some(i);
            }
        }
        if let Some(i) = best {
            let e = c.entries[i];
            c.count -= 1;
            c.entries[i] = c.entries[c.count];
            c.total -= e.len;
            return Some((e, false));
        }
    }
    let align = align.max(SEG_SIZE);
    if room > 0
        && let Some(reserved) = len.checked_add(room)
        && let Some(p) = os::reserve(reserved, align)
    {
        let m = Mapping {
            base: p.as_ptr() as usize,
            len,
            reserved,
        };
        // SAFETY: the start of the mapping just made, in whole pages.
        if unsafe { os::commit(p, len) } {
            return Some((m, true));
        }
        // SAFETY: as above; nothing uses it yet.
        unsafe { m.unmap() };
    }
    let p = os::map(len, align)?;
    let m = Mapping {
        base: p.as_ptr() as usize,
        len,
        reserved: len,
    };
    Some((m, true))
}

/// Frees a mapping (into the cache if it fits).
///
/// # Safety
///
/// `m` must be a live huge mapping that nothing uses any more.
unsafe fn put(m: Mapping) {
    if m.len <= CACHE_MAX_ENTRY
        && m.base.is_multiple_of(SEG_SIZE)
        && let Some(mut c) = CACHE.lock_or_skip()
    {
        // Make room: drop the oldest entries while over budget.
        while c.count > 0 && (c.count == CACHE_ENTRIES || c.total + m.len > CACHE_MAX_TOTAL) {
            let old = c.entries[0];
            c.count -= 1;
            c.entries[0] = c.entries[c.count];
            c.total -= old.len;
            // SAFETY: cached mappings are unused huge mappings of ours.
            unsafe { old.unmap() };
        }
        let n = c.count;
        c.entries[n] = m;
        c.count += 1;
        c.total += m.len;
        return;
    }
    // SAFETY: forwarded from the caller.
    unsafe { m.unmap() };
}

/// Allocates a huge block: the pointer and whether its memory is known to
/// be zeroed. `growing`: a block that is being grown and may well grow again
/// (see [`growth_room`]).
pub(crate) fn alloc(size: usize, align: usize, growing: bool) -> Option<(NonNull<u8>, bool)> {
    let offset = if align <= MAX_ALIGN {
        align.max(HEADER_SIZE)
    } else {
        align
    };
    let len = offset
        .checked_add(size)?
        .checked_next_multiple_of(os::GRANULARITY)?;
    let room = if growing { growth_room(len) } else { 0 };
    let (
        Mapping {
            base,
            len,
            reserved,
        },
        zeroed,
    ) = get(len, align, room)?;
    LIVE.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
    let header = base as *mut Header;
    // SAFETY: `base` starts a mapping of `len >= offset + size` bytes that
    // we now own exclusively; the header fits before the block.
    unsafe {
        header.write(Header {
            kind: KIND_HUGE,
            offset,
            len,
            reserved,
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
        put(Mapping {
            base: h as usize,
            len: (*h).len,
            reserved: (*h).reserved,
        });
    }
}

/// Resizes a block of `old` requested bytes to `new` where it is: commits
/// more of its mapping, or gives back the memory after it once that is more
/// than half. `false` (nothing changed) when its mapping is too small or the
/// system is out of memory.
///
/// # Safety
///
/// `p` must be a live huge block of `old` requested bytes allocated with
/// alignment `align`, used only by the current thread.
pub(crate) unsafe fn resize(p: *mut u8, old: usize, new: usize, align: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: forwarded from the caller: the header is this thread's. The
    // ranges committed and decommitted lie in the block's mapping, after its
    // usable bytes and after the bytes it keeps, in whole pages (every
    // length is a multiple of the granularity).
    unsafe {
        let h = header(p, align);
        let (offset, len) = ((*h).offset, (*h).len);
        let Some(need) = offset
            .checked_add(new)
            .and_then(|n| n.checked_next_multiple_of(os::GRANULARITY))
        else {
            return false;
        };
        if need > (*h).reserved {
            return false;
        }
        checks::check_huge_guard(p, old, len - offset);
        let base = h.cast::<u8>();
        if need > len {
            if !os::commit(NonNull::new_unchecked(base.add(len)), need - len) {
                return false;
            }
            (*h).len = need;
            LIVE.fetch_add(need - len, Relaxed);
        } else if need < len / 2 {
            os::decommit(NonNull::new_unchecked(base.add(need)), len - need);
            (*h).len = need;
            LIVE.fetch_sub(len - need, Relaxed);
        }
        checks::set_huge_guard(p, new, (*h).len - offset);
        true
    }
}
