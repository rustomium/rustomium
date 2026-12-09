//! The allocator's lock: a spin-then-yield lock on an atomic flag.
//!
//! The allocator cannot use `std::sync::Mutex`: on some systems (macOS:
//! a lazily boxed pthread mutex) its first `lock` allocates, which calls
//! the allocator again, which takes the lock again, until the stack
//! overflows. This lock is a single `AtomicBool`, const-initialized, and
//! never allocates or calls anything that might (spinning, then
//! `yield_now`, then short sleeps, which are plain system calls).
//!
//! It does not poison: the allocator's critical sections do not panic
//! (a corrupt heap aborts).
//!
//! The locks are held only for a few list operations, so waiting is rare
//! and short. The exception is a thread's exit hook while the process
//! exits: another thread may hold a lock and never release it (on Windows
//! `ExitProcess` has ended it; elsewhere it may be blocked for good, or be
//! a test that holds a lock forever). [`Lock::lock_or_skip`] lets the exit
//! hook give up after [`EXIT_WAIT`] instead of hanging the exit.

#![allow(unsafe_code)]

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::time::{Duration, Instant};

/// How long a thread's exit hook waits, in all, for the locks it needs
/// before it gives up and leaves its heap and segments to the process.
pub(crate) const EXIT_WAIT: Duration = Duration::from_millis(100);

/// A lock protecting a `T` (see the module documentation).
pub(crate) struct Lock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the value is only reached through a `Guard`, and at most one
// guard exists at a time (the flag); taking the flag is an Acquire, giving
// it back a Release, so the accesses of successive holders are ordered.
unsafe impl<T: Send> Sync for Lock<T> {}

impl<T> Lock<T> {
    pub(crate) const fn new(value: T) -> Self {
        Lock {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Takes the lock if it is free.
    #[inline]
    pub(crate) fn try_lock(&self) -> Option<Guard<'_, T>> {
        // (Not `then_some(Guard ..)`: a guard built for nothing would
        // unlock when dropped.)
        match self.locked.compare_exchange(false, true, Acquire, Relaxed) {
            Ok(_) => Some(Guard { lock: self }),
            Err(_) => None,
        }
    }

    /// Takes the lock, waiting as long as it takes.
    #[inline]
    pub(crate) fn lock(&self) -> Guard<'_, T> {
        match self.try_lock() {
            Some(g) => g,
            None => self.wait(None).unwrap_or_else(|| unreachable!()),
        }
    }

    /// Takes the lock, except: `None` while the process exits on Windows
    /// (see `os::process_exiting`), and `None` in a thread's exit hook when
    /// the hook has already waited [`EXIT_WAIT`] in all (see
    /// [`ExitHook`]). Callers skip the work (leaving memory to the process)
    /// when they get `None`.
    pub(crate) fn lock_or_skip(&self) -> Option<Guard<'_, T>> {
        if crate::os::process_exiting() {
            return None;
        }
        if let Some(g) = self.try_lock() {
            return Some(g);
        }
        // (`try_with`: the deadline has no destructor, so it is readable in
        // thread-local destructors; a failure just means "not in the hook".)
        let deadline = EXIT_DEADLINE.try_with(Cell::get).ok().flatten();
        self.wait(deadline)
    }

    /// Waits for the lock: spins a little, then yields, then sleeps in
    /// short steps. `None` once `deadline` has passed.
    #[cold]
    fn wait(&self, deadline: Option<Instant>) -> Option<Guard<'_, T>> {
        let mut round = 0u32;
        loop {
            // Wait until the flag looks free (a plain load: no cache-line
            // ping-pong), then try to take it.
            if !self.locked.load(Relaxed)
                && let Some(g) = self.try_lock()
            {
                return Some(g);
            }
            if round < 64 {
                std::hint::spin_loop();
            } else if round < 128 {
                std::thread::yield_now();
            } else {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(50));
            }
            round = round.saturating_add(1);
        }
    }
}

/// Access to a locked value; gives the lock back when dropped.
pub(crate) struct Guard<'a, T> {
    lock: &'a Lock<T>,
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this guard holds the lock, so no other reference to the
        // value exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as for `deref`; `&mut self` makes the borrow unique.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Release);
    }
}

thread_local! {
    /// While the thread runs its heap's exit hook: until when its locks
    /// may wait (see [`Lock::lock_or_skip`]).
    static EXIT_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Marks the current thread as running its exit hook until dropped: its
/// [`Lock::lock_or_skip`] calls wait [`EXIT_WAIT`] in all.
///
/// Thread-local destructors run at thread exit, but also (glibc, macOS)
/// for the thread that calls `exit`, while the other threads keep running
/// and may hold allocator locks for good.
pub(crate) struct ExitHook(());

impl ExitHook {
    pub(crate) fn begin() -> ExitHook {
        let deadline = Instant::now() + EXIT_WAIT;
        let _ = EXIT_DEADLINE.try_with(|d| d.set(Some(deadline)));
        ExitHook(())
    }
}

impl Drop for ExitHook {
    fn drop(&mut self) {
        let _ = EXIT_DEADLINE.try_with(|d| d.set(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_and_orders() {
        static L: Lock<(u64, u64)> = Lock::new((0, 0));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..20_000 {
                        let mut g = L.lock();
                        // Both halves move together under the lock.
                        assert_eq!(g.0, g.1);
                        g.0 += 1;
                        g.1 += 1;
                    }
                });
            }
        });
        assert_eq!(*L.lock(), (160_000, 160_000));
    }

    #[test]
    fn exit_hook_gives_up() {
        static L: Lock<()> = Lock::new(());
        let _held = L.lock();
        assert!(L.try_lock().is_none());
        let t = std::thread::spawn(|| {
            let _hook = ExitHook::begin();
            let start = Instant::now();
            assert!(L.lock_or_skip().is_none());
            start.elapsed()
        });
        let waited = t.join().unwrap();
        assert!(waited >= EXIT_WAIT, "{waited:?}");
    }
}
