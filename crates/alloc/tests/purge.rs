//! Freed memory goes back to the system: at once with `trim`, and within a
//! few purges when the thread goes on with other work. (A test binary of its
//! own: it reads the process-wide statistics.)

#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout};
use std::time::{Duration, Instant};

use rustomium_alloc::{RustomiumAlloc, stats, trim};

const A: RustomiumAlloc = RustomiumAlloc;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).unwrap()
}

/// Allocates 60 MiB in blocks of several classes, writes them, frees them
/// all but every `keep`th, and returns those.
fn burst(keep: usize) -> Vec<(*mut u8, Layout)> {
    let sizes = [40, 700, 3000, 20_000, 200_000];
    let mut blocks = Vec::new();
    for size in sizes {
        for _ in 0..(12 << 20) / size {
            let p = unsafe { A.alloc(layout(size)) };
            assert!(!p.is_null());
            unsafe { p.write_bytes(1, size) };
            blocks.push((p, layout(size)));
        }
    }
    let mut kept = Vec::new();
    for (i, (p, l)) in blocks.into_iter().enumerate() {
        if i % keep == keep - 1 {
            kept.push((p, l));
        } else {
            unsafe { A.dealloc(p, l) };
        }
    }
    kept
}

fn committed() -> usize {
    stats().committed.iter().sum()
}

#[test]
fn free_memory_goes_back() {
    let start = committed();
    burst(usize::MAX);
    trim();
    let after = committed().saturating_sub(start);
    assert!(after < 1 << 20, "{after} bytes left after trim");

    // Blocks that stay spread over the pages: whole pages of the larger
    // classes and the insides of free blocks still go.
    let kept = burst(997);
    trim();
    let spread = committed().saturating_sub(start);
    assert!(spread < 40 << 20, "{spread} bytes left after trim");
    for (p, l) in kept {
        unsafe { A.dealloc(p, l) };
    }
    trim();

    // Without `trim` as much goes, by the purges that run while the thread
    // allocates and frees a little now and then.
    let kept = burst(997);
    let held = committed().saturating_sub(start);
    assert!(held > spread + (4 << 20), "{held} bytes held at first");
    let t = Instant::now();
    loop {
        for size in [5000, 40_000, 300_000] {
            unsafe { A.dealloc(A.alloc(layout(size)), layout(size)) };
        }
        let left = committed().saturating_sub(start);
        if left < spread + (1 << 20) {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{left} bytes still committed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("purged {} KiB in {:?}", (held - spread) >> 10, t.elapsed());
    for (p, l) in kept {
        unsafe { A.dealloc(p, l) };
    }
}
