//! Consistency checks of the `checks` feature (a debug mode; without the
//! feature every function here is empty).
//!
//! - Freed and fresh blocks are filled with `FREED` (except the link
//!   word); allocation verifies the fill, catching writes after free.
//! - The bytes between the requested size and the block's end are filled
//!   with `GUARD` and verified on free and in-place resize, catching
//!   overflows (huge blocks: up to `HUGE_GUARD` bytes).
//! - A bitmap per page marks live blocks: a double free, a free of a
//!   pointer that is not a block start, or a block handed out twice aborts.
//!
//! Every failure aborts the process with a message on stderr.

#![allow(unsafe_code)]

use std::ptr::NonNull;

use crate::meta::Page;

/// Fill of free blocks.
#[cfg(feature = "checks")]
const FREED: u8 = 0xDF;
/// Fill after the requested bytes of a live block.
#[cfg(feature = "checks")]
const GUARD: u8 = 0xAB;
/// Guard bytes checked after a huge block.
#[cfg(feature = "checks")]
const HUGE_GUARD: usize = 4096;
/// The link word at the start of free blocks.
#[cfg(feature = "checks")]
const LINK: usize = std::mem::size_of::<*mut u8>();

#[cfg(feature = "checks")]
fn slot(page: &Page, b: NonNull<u8>) -> (usize, u64) {
    let off = (b.as_ptr() as usize).wrapping_sub(page.start());
    let bs = page.block_size();
    if bs == 0 || !off.is_multiple_of(bs) || off / bs >= page.reserved() as usize {
        crate::fatal("free of a pointer that is not the start of a block");
    }
    let i = off / bs;
    (i / 64, 1 << (i % 64))
}

#[cfg(feature = "checks")]
fn verify(p: *const u8, len: usize, byte: u8, what: &str) {
    // SAFETY: callers pass ranges inside blocks they own.
    let bytes = unsafe { std::slice::from_raw_parts(p, len) };
    if bytes.iter().any(|&x| x != byte) {
        crate::fatal(what);
    }
}

/// Aborts unless `p` is the start of a live block of `page`.
#[inline]
pub(crate) fn validate(page: &Page, p: *mut u8) {
    #[cfg(feature = "checks")]
    if let Some(b) = NonNull::new(p) {
        let (w, bit) = slot(page, b);
        if page.live[w].load(std::sync::atomic::Ordering::Acquire) & bit == 0 {
            crate::fatal("double free (or free of a block never allocated)");
        }
    }
    let _ = (page, p);
}

/// A block was taken from a free list.
#[inline]
pub(crate) fn on_alloc(page: &Page, b: NonNull<u8>) {
    #[cfg(feature = "checks")]
    {
        use std::sync::atomic::Ordering::AcqRel;
        let (w, bit) = slot(page, b);
        if page.live[w].fetch_or(bit, AcqRel) & bit != 0 {
            crate::fatal("a live block is on a free list (corrupted free list)");
        }
        let bs = page.block_size();
        // SAFETY: the block was free and is now ours.
        verify(
            unsafe { b.as_ptr().add(LINK) },
            bs - LINK,
            FREED,
            "write after free (a free block was modified)",
        );
    }
    let _ = (page, b);
}

/// A block is about to be freed.
///
/// # Safety
///
/// `b` must point into a block of `page` that the caller may write.
#[inline]
pub(crate) unsafe fn on_free(page: &Page, b: NonNull<u8>) {
    #[cfg(feature = "checks")]
    {
        use std::sync::atomic::Ordering::AcqRel;
        let (w, bit) = slot(page, b);
        if page.live[w].fetch_and(!bit, AcqRel) & bit == 0 {
            crate::fatal("double free (or free of a block never allocated)");
        }
        // SAFETY: the caller may write the block.
        unsafe { b.as_ptr().write_bytes(FREED, page.block_size()) };
    }
    let _ = (page, b);
}

/// A never used block is carved from a page's area.
#[inline]
pub(crate) fn on_carve(b: *mut u8, bs: usize) {
    // SAFETY: `extend` passes blocks of its page's unused area.
    #[cfg(feature = "checks")]
    unsafe {
        b.write_bytes(FREED, bs)
    };
    let _ = (b, bs);
}

/// A page is set up for a size class.
#[inline]
pub(crate) fn on_page_init(page: &Page) {
    #[cfg(feature = "checks")]
    for w in &page.live {
        if w.swap(0, std::sync::atomic::Ordering::AcqRel) != 0 {
            crate::fatal("a free page has live blocks");
        }
    }
    let _ = page;
}

/// Fills the bytes of a block after its `size` requested bytes.
///
/// # Safety
///
/// `p` must be a block of `bs` bytes the caller owns.
#[inline]
pub(crate) unsafe fn set_guard(p: *mut u8, size: usize, bs: usize) {
    // SAFETY: forwarded from the caller (`size <= bs`).
    #[cfg(feature = "checks")]
    unsafe {
        p.add(size).write_bytes(GUARD, bs - size)
    };
    let _ = (p, size, bs);
}

/// Verifies the bytes of a block after its `size` requested bytes.
///
/// # Safety
///
/// As for [`set_guard`].
#[inline]
pub(crate) unsafe fn check_guard(p: *mut u8, size: usize, bs: usize) {
    #[cfg(feature = "checks")]
    {
        if size > bs {
            crate::fatal("free with a size larger than the block");
        }
        // SAFETY: forwarded from the caller.
        verify(
            unsafe { p.add(size) },
            bs - size,
            GUARD,
            "heap buffer overflow (guard bytes after a block were modified)",
        );
    }
    let _ = (p, size, bs);
}

/// [`set_guard`] for a huge block of capacity `cap`.
///
/// # Safety
///
/// As for [`set_guard`] with `bs = cap`.
#[inline]
pub(crate) unsafe fn set_huge_guard(p: *mut u8, size: usize, cap: usize) {
    // SAFETY: forwarded from the caller.
    #[cfg(feature = "checks")]
    unsafe {
        set_guard(p, size, cap.min(size + HUGE_GUARD))
    };
    let _ = (p, size, cap);
}

/// [`check_guard`] for a huge block of capacity `cap`.
///
/// # Safety
///
/// As for [`set_guard`] with `bs = cap`.
#[inline]
pub(crate) unsafe fn check_huge_guard(p: *mut u8, size: usize, cap: usize) {
    // SAFETY: forwarded from the caller.
    #[cfg(feature = "checks")]
    unsafe {
        check_guard(p, size, cap.min(size.saturating_add(HUGE_GUARD)))
    };
    let _ = (p, size, cap);
}
