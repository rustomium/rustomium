//! Memory from the operating system: aligned, committed, zeroed mappings
//! (`VirtualAlloc` on Windows, `mmap` elsewhere), their release, and
//! decommitting/recommitting ranges of a mapping.
//!
//! Every size passed here is a multiple of [`GRANULARITY`] and every
//! alignment a power of two.

#![allow(unsafe_code)]

use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Sizes of mappings are multiples of this (the Windows allocation
/// granularity; a multiple of the page size everywhere).
pub(crate) const GRANULARITY: usize = 64 << 10;

/// Maps `size` bytes of zeroed, readable and writable memory at an address
/// aligned to `align`. `None` when the system is out of memory or address
/// space.
pub(crate) fn map(size: usize, align: usize) -> Option<NonNull<u8>> {
    debug_assert!(size.is_multiple_of(GRANULARITY) && align.is_power_of_two());
    let p = imp::map(size, align)?;
    MAPPED.fetch_add(size, Relaxed);
    Some(p)
}

/// Bytes currently mapped by [`map`].
static MAPPED: AtomicUsize = AtomicUsize::new(0);

/// Bytes currently mapped from the OS (segments and huge blocks, including
/// cached and decommitted ones).
pub(crate) fn mapped() -> usize {
    MAPPED.load(Relaxed)
}

/// Unmaps a mapping made by [`map`].
///
/// # Safety
///
/// `ptr` and `size` must be exactly those of a live mapping returned by
/// [`map`], and nothing may access it afterwards.
pub(crate) unsafe fn unmap(ptr: NonNull<u8>, size: usize) {
    MAPPED.fetch_sub(size, Relaxed);
    // SAFETY: forwarded from the caller.
    unsafe { imp::unmap(ptr, size) }
}

/// Releases the physical memory of `[ptr, ptr + size)`, keeping the address
/// range reserved; [`recommit`] makes it usable again (zeroed).
///
/// # Safety
///
/// The range must lie inside a live mapping from [`map`], be page-aligned,
/// and nothing may access it until it is recommitted.
pub(crate) unsafe fn decommit(ptr: NonNull<u8>, size: usize) {
    // SAFETY: forwarded from the caller.
    unsafe { imp::decommit(ptr, size) }
}

/// Makes a range released by [`decommit`] usable again; `false` when the
/// system is out of memory (the range stays decommitted).
///
/// # Safety
///
/// The range must be one passed to [`decommit`] (inside a live mapping).
pub(crate) unsafe fn recommit(ptr: NonNull<u8>, size: usize) -> bool {
    // SAFETY: forwarded from the caller.
    unsafe { imp::recommit(ptr, size) }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{NonNull, null};

    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE,
        VirtualAlloc, VirtualFree,
    };

    fn commit_at(addr: *const c_void, size: usize) -> *mut c_void {
        // SAFETY: VirtualAlloc either maps new memory (at `addr`, which must
        // be free address space, or anywhere when null) or fails; it never
        // touches existing mappings, so it has no memory-safety preconditions.
        unsafe { VirtualAlloc(addr, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) }
    }

    fn release(p: *mut c_void) {
        // SAFETY: only called on reservations this module just made and
        // never handed out.
        unsafe { VirtualFree(p, 0, MEM_RELEASE) };
    }

    pub(super) fn map(size: usize, align: usize) -> Option<NonNull<u8>> {
        let p = commit_at(null(), size);
        if p.is_null() {
            return None;
        }
        if (p as usize).is_multiple_of(align) {
            return NonNull::new(p.cast());
        }
        release(p);
        // Reserve a larger range to find an aligned address, release it and
        // map exactly there. Another thread may take the range in between,
        // so retry a few times.
        let over = size.checked_add(align)?;
        for _ in 0..16 {
            // SAFETY: as in `commit_at` (a reservation of new address space).
            let r = unsafe { VirtualAlloc(null(), over, MEM_RESERVE, PAGE_NOACCESS) };
            if r.is_null() {
                return None;
            }
            let aligned = (r as usize).next_multiple_of(align);
            release(r);
            let p = commit_at(aligned as *const c_void, size);
            if p as usize == aligned {
                return NonNull::new(p.cast());
            }
            if !p.is_null() {
                release(p);
            }
        }
        None
    }

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, _size: usize) {
        // SAFETY: the caller passes the base of a live mapping from `map`
        // that nothing uses any more.
        unsafe { VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE) };
    }

    pub(super) unsafe fn decommit(ptr: NonNull<u8>, size: usize) {
        // SAFETY: the caller passes a page-aligned range inside a live
        // mapping that nothing accesses until it is recommitted.
        unsafe { VirtualFree(ptr.as_ptr().cast(), size, MEM_DECOMMIT) };
    }

    pub(super) unsafe fn recommit(ptr: NonNull<u8>, size: usize) -> bool {
        // SAFETY: committing an already reserved range of our own mapping
        // makes it readable and writable (zeroed); it does not move memory.
        let p = unsafe { VirtualAlloc(ptr.as_ptr().cast(), size, MEM_COMMIT, PAGE_READWRITE) };
        p == ptr.as_ptr().cast()
    }
}

#[cfg(unix)]
mod imp {
    use std::ptr::{NonNull, null_mut};

    use libc::{
        MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, PROT_READ, PROT_WRITE, c_void, mmap,
        munmap,
    };

    pub(super) fn map(size: usize, align: usize) -> Option<NonNull<u8>> {
        let over = size.checked_add(align)?;
        // SAFETY: an anonymous private mapping at a kernel-chosen address
        // does not affect any existing memory.
        let r = unsafe {
            mmap(
                null_mut(),
                over,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if r == MAP_FAILED {
            return None;
        }
        let start = r as usize;
        let aligned = start.next_multiple_of(align);
        let end = start + over;
        // Trim the unaligned head and the tail (page multiples: `align` and
        // `size` are multiples of the page size).
        if aligned > start {
            // SAFETY: the head of the mapping just made, never handed out.
            unsafe { munmap(r, aligned - start) };
        }
        if end > aligned + size {
            // SAFETY: the tail of the mapping just made, never handed out.
            unsafe { munmap((aligned + size) as *mut c_void, end - aligned - size) };
        }
        NonNull::new(aligned as *mut u8)
    }

    pub(super) unsafe fn unmap(ptr: NonNull<u8>, size: usize) {
        // SAFETY: the caller passes a live mapping from `map` that nothing
        // uses any more.
        unsafe { munmap(ptr.as_ptr().cast(), size) };
    }

    pub(super) unsafe fn decommit(ptr: NonNull<u8>, size: usize) {
        // Replacing the range with a fresh anonymous mapping frees its
        // pages and keeps the addresses ours (fresh pages read as zero).
        // SAFETY: the caller passes a page-aligned range of our own mapping
        // that nothing accesses until it is recommitted.
        unsafe {
            mmap(
                ptr.as_ptr().cast(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1,
                0,
            )
        };
    }

    pub(super) unsafe fn recommit(_ptr: NonNull<u8>, _size: usize) -> bool {
        true
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use std::ptr::NonNull;

    pub(super) fn map(_size: usize, _align: usize) -> Option<NonNull<u8>> {
        None
    }
    pub(super) unsafe fn unmap(_ptr: NonNull<u8>, _size: usize) {}
    pub(super) unsafe fn decommit(_ptr: NonNull<u8>, _size: usize) {}
    pub(super) unsafe fn recommit(_ptr: NonNull<u8>, _size: usize) -> bool {
        false
    }
}
