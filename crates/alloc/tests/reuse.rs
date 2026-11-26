//! Blocks freed by another thread are reused by their owner (pages that
//! were full come back), so memory stays bounded.

#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout};
use std::sync::mpsc;

use rustomium_alloc::{RustomiumAlloc, mapped_bytes};

struct Block(*mut u8);
// SAFETY: plain memory handed to the freeing thread.
unsafe impl Send for Block {}

#[test]
fn remote_frees_are_reused() {
    let layout = Layout::from_size_align(24, 8).unwrap();
    let (tx, rx) = mpsc::sync_channel::<Vec<Block>>(2);
    let freer = std::thread::spawn(move || {
        for batch in rx {
            for b in batch {
                unsafe { RustomiumAlloc.dealloc(b.0, layout) };
            }
        }
    });
    let before = mapped_bytes();
    for round in 0..200u32 {
        let batch: Vec<Block> = (0..4096)
            .map(|_| {
                let p = unsafe { RustomiumAlloc.alloc(layout) };
                assert!(!p.is_null());
                unsafe { p.write_bytes(round as u8, 24) };
                Block(p)
            })
            .collect();
        tx.send(batch).unwrap();
    }
    drop(tx);
    freer.join().unwrap();
    // 200 batches of 4096 32-byte blocks are 25 MiB; with reuse a segment
    // or two suffice.
    let grown = mapped_bytes().saturating_sub(before);
    assert!(
        grown <= 12 << 20,
        "{grown} bytes mapped: remote frees not reused"
    );
}
