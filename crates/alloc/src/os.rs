//! Memory from the operating system: aligned, zeroed mappings
//! (`VirtualAlloc` on Windows, `mmap` elsewhere), their release, and
//! committing/decommitting ranges of a mapping.
//!
//! On Windows a mapping made by [`reserve`] only takes address space; its
//! ranges count against the commit limit once [`commit`]ted. Elsewhere the
//! kernel backs pages on first touch, so committing is a no-op.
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
    let p = imp::map(size, align, true)?;
    MAPPED.fetch_add(size, Relaxed);
    Some(p)
}

/// Like [`map`], but on Windows the memory must be [`commit`]ted before
/// use.
pub(crate) fn reserve(size: usize, align: usize) -> Option<NonNull<u8>> {
    debug_assert!(size.is_multiple_of(GRANULARITY) && align.is_power_of_two());
    let p = imp::map(size, align, false)?;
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
/// range reserved; [`commit`] makes it usable again. Its contents are
/// unspecified afterwards (pages the system did release read as zero; on
/// Unix a partial OS page at either end is kept as it is).
///
/// # Safety
///
/// The range must lie inside a live mapping from [`map`], be page-aligned,
/// and nothing may access it until it is committed again.
pub(crate) unsafe fn decommit(ptr: NonNull<u8>, size: usize) {
    // SAFETY: forwarded from the caller.
    unsafe { imp::decommit(ptr, size) }
}

/// Makes a range of a [`reserve`]d mapping (or one released by
/// [`decommit`]) usable; already committed parts keep their contents.
/// `false` when the system is out of memory.
///
/// # Safety
///
/// The range must be page-aligned and inside a live mapping.
pub(crate) unsafe fn commit(ptr: NonNull<u8>, size: usize) -> bool {
    // SAFETY: forwarded from the caller.
    unsafe { imp::commit(ptr, size) }
}

/// Whether the process is exiting: on Windows, `ExitProcess` has already
/// ended every other thread (wherever they were, possibly holding the
/// allocator's locks) and runs the exiting thread's thread-local
/// destructors.
#[cfg(windows)]
pub(crate) fn process_exiting() -> bool {
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn RtlDllShutdownInProgress() -> u8;
    }
    // SAFETY: no arguments and no preconditions; it reads the loader's
    // shutdown flag.
    unsafe { RtlDllShutdownInProgress() != 0 }
}

/// Whether the process is exiting. Always `false` here: other systems keep
/// the other threads running through `exit` (glibc and macOS do run the
/// exiting thread's thread-local destructors first; `Lock::lock_or_skip`
/// bounds how long they wait for locks the other threads hold), and offer
/// no way to ask.
#[cfg(not(windows))]
pub(crate) fn process_exiting() -> bool {
    false
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{NonNull, null};
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::Relaxed;

    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE,
        VirtualAlloc, VirtualFree,
    };

    fn map_at(addr: *const c_void, size: usize, commit: bool) -> *mut c_void {
        let (kind, protect) = if commit {
            (MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } else {
            (MEM_RESERVE, PAGE_NOACCESS)
        };
        // SAFETY: VirtualAlloc either maps new memory (at `addr`, which must
        // be free address space, or anywhere when null) or fails; it never
        // touches existing mappings, so it has no memory-safety preconditions.
        unsafe { VirtualAlloc(addr, size, kind, protect) }
    }

    fn release(p: *mut c_void) {
        // SAFETY: only called on reservations this module just made and
        // never handed out.
        unsafe { VirtualFree(p, 0, MEM_RELEASE) };
    }

    /// Where to try the next aligned mapping: just after the last one,
    /// which is usually free (one system call instead of five).
    static HINT: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn map(size: usize, align: usize, commit: bool) -> Option<NonNull<u8>> {
        let aligned = map_aligned(size, align, commit)?;
        if align > super::GRANULARITY {
            let next = (aligned.as_ptr() as usize).checked_add(size).unwrap_or(0);
            HINT.store(next.next_multiple_of(align), Relaxed);
        }
        Some(aligned)
    }

    fn map_aligned(size: usize, align: usize, commit: bool) -> Option<NonNull<u8>> {
        let hint = HINT.load(Relaxed);
        if align > super::GRANULARITY && hint != 0 && hint.is_multiple_of(align) {
            // Fails (null) unless the whole range is free address space.
            let p = map_at(hint as *const c_void, size, commit);
            if p as usize == hint {
                return NonNull::new(p.cast());
            }
            if !p.is_null() {
                release(p);
            }
        }
        let p = map_at(null(), size, commit);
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
            let r = map_at(null(), over, false);
            if r.is_null() {
                return None;
            }
            let aligned = (r as usize).next_multiple_of(align);
            release(r);
            let p = map_at(aligned as *const c_void, size, commit);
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

    pub(super) unsafe fn commit(ptr: NonNull<u8>, size: usize) -> bool {
        // SAFETY: committing an already reserved range of our own mapping
        // makes it readable and writable (zeroed); it does not move memory.
        let p = unsafe { VirtualAlloc(ptr.as_ptr().cast(), size, MEM_COMMIT, PAGE_READWRITE) };
        p == ptr.as_ptr().cast()
    }
}

#[cfg(unix)]
mod imp {
    use std::ptr::{NonNull, null_mut};
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::Relaxed;

    use libc::{
        MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, PROT_READ, PROT_WRITE, c_void, mmap,
        munmap,
    };

    pub(super) fn map(size: usize, align: usize, _commit: bool) -> Option<NonNull<u8>> {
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

    /// The OS page size (0 until first asked).
    static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

    fn page_size() -> usize {
        let p = PAGE_SIZE.load(Relaxed);
        if p != 0 {
            return p;
        }
        // SAFETY: sysconf has no preconditions.
        let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let p = if p > 0 { p as usize } else { 4096 };
        PAGE_SIZE.store(p, Relaxed);
        p
    }

    pub(super) unsafe fn decommit(ptr: NonNull<u8>, size: usize) {
        // Only whole OS pages: `mmap` rounds the length up to a page, and
        // fails on an address inside a page, so a range finer than the
        // system's pages (the allocator's 4 KiB units on a 16 or 64 KiB
        // page kernel) would wipe its neighbours. Partial pages simply stay
        // committed.
        let page = page_size();
        let start = (ptr.as_ptr() as usize).next_multiple_of(page);
        let end = (ptr.as_ptr() as usize + size) & !(page - 1);
        if start >= end {
            return;
        }
        // Replacing the range with a fresh anonymous mapping frees its
        // pages and keeps the addresses ours (fresh pages read as zero).
        // SAFETY: the caller passes a range of our own mapping that nothing
        // accesses until it is recommitted; `[start, end)` lies inside it
        // and is page-aligned.
        unsafe {
            mmap(
                start as *mut c_void,
                end - start,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1,
                0,
            )
        };
    }

    pub(super) unsafe fn commit(_ptr: NonNull<u8>, _size: usize) -> bool {
        true
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use std::ptr::NonNull;

    pub(super) fn map(_size: usize, _align: usize, _commit: bool) -> Option<NonNull<u8>> {
        None
    }
    pub(super) unsafe fn unmap(_ptr: NonNull<u8>, _size: usize) {}
    pub(super) unsafe fn decommit(_ptr: NonNull<u8>, _size: usize) {}
    pub(super) unsafe fn commit(_ptr: NonNull<u8>, _size: usize) -> bool {
        false
    }
}
