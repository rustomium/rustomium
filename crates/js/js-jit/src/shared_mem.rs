//! The memory of fixed-length `SharedArrayBuffer`s, which agents (threads,
//! each with a VM of its own) map at the same address: [`shared_memory`]
//! is installed as [`oxide_js_vm::Vm::shared_memory`].
//!
//! Agents read and write the memory concurrently, as ECMA-262's memory
//! model (§29) allows for shared memory; `Atomics` operations serialise
//! through a lock of their own in the built-ins.

#![allow(unsafe_code)]

use std::cell::UnsafeCell;
use std::sync::Arc;

use oxide_js_vm::object::ExternalBytes;

/// Zeroed, 8-byte aligned memory that is never moved or resized.
struct Block {
    words: Box<[UnsafeCell<u64>]>,
    len: usize,
}

// SAFETY: the block is plain memory that agents read and write
// concurrently by design (a SharedArrayBuffer); no Rust invariant depends
// on its contents, and it lives as long as any handle to it.
unsafe impl Send for Block {}
// SAFETY: as above.
unsafe impl Sync for Block {}

impl Block {
    fn ptr(&self) -> *mut u8 {
        UnsafeCell::raw_get(self.words.as_ptr()).cast::<u8>()
    }
}

/// [`ExternalBytes`] over a shared [`Block`].
struct Shared(Arc<Block>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SharedMemory({} bytes)", self.0.len)
    }
}

impl ExternalBytes for Shared {
    fn as_slice(&self) -> &[u8] {
        // SAFETY: the block holds `len` initialised bytes for its lifetime
        // (the words are zeroed, `len` <= 8 * words.len()).
        unsafe { std::slice::from_raw_parts(self.0.ptr(), self.0.len) }
    }
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as above; other agents may access the bytes concurrently,
        // which the JS memory model permits for shared memory.
        unsafe { std::slice::from_raw_parts_mut(self.0.ptr(), self.0.len) }
    }
    fn resize(&mut self, len: usize) -> bool {
        len == self.0.len
    }
    fn reserved(&self) -> usize {
        self.0.len
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn share(&self) -> Option<Box<dyn ExternalBytes + Send>> {
        Some(Box::new(Shared(self.0.clone())))
    }
}

/// Allocates `len` zeroed bytes of shareable memory.
pub fn shared_memory(len: usize) -> Box<dyn ExternalBytes> {
    let words = (0..len.div_ceil(8)).map(|_| UnsafeCell::new(0)).collect();
    Box::new(Shared(Arc::new(Block { words, len })))
}
