//! One GPU test at a time. Tests that create a wgpu instance, adapter or
//! device hold a [`GpuLock`] for as long as they use the GPU: a mutex
//! serialises the threads of this test binary, and an OS lock on a file in
//! the temporary directory serialises test binaries (and concurrent
//! `cargo test` runs, e.g. of other worktrees). The NVIDIA Vulkan driver
//! (nvoglv64.dll 596.51) crashes when several threads or processes create
//! Vulkan instances at once. A thread may take it again while holding it
//! (a test with two contexts).
//!
//! (A copy of the lock lives in `crates/webgl-gpu/tests/support/mod.rs`.)

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Held while a test uses the GPU (fields drop in order: the file lock
/// first, then the mutex; both are `None` when this thread already held
/// it).
pub(crate) struct GpuLock {
    _file: Option<File>,
    _thread: Option<MutexGuard<'static, ()>>,
}

thread_local! {
    /// How many [`GpuLock`]s this thread holds.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// Waits until no other GPU test runs, in this process or another.
pub(crate) fn gpu_lock() -> GpuLock {
    static LOCK: Mutex<()> = Mutex::new(());
    let held = HELD.get();
    HELD.set(held + 1);
    if held > 0 {
        return GpuLock {
            _file: None,
            _thread: None,
        };
    }
    // A test that panicked while holding it poisons it: still usable.
    let thread = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(std::env::temp_dir().join("rustomium-gpu-tests.lock"))
        .ok();
    // Without the file (unlikely), threads of this binary still wait.
    let file = file.filter(|f| f.lock().is_ok());
    GpuLock {
        _file: file,
        _thread: Some(thread),
    }
}

/// Whether tests may run Vello on `adapter`: not on WARP, the only adapter
/// of Windows machines without a GPU (CI runners). Its shader JIT crashes
/// the process on some of Vello's compute shaders, so the browser does not
/// use it either (see `rustomium_gfx::window`).
pub(crate) fn runs_vello(adapter: &rustomium_gfx::wgpu::Adapter) -> bool {
    let info = adapter.get_info();
    let warp = cfg!(windows) && info.device_type == rustomium_gfx::wgpu::DeviceType::Cpu;
    if warp {
        eprintln!("software adapter ({}): skipped", info.name);
    }
    !warp
}

impl Drop for GpuLock {
    fn drop(&mut self) {
        HELD.set(HELD.get() - 1);
    }
}
