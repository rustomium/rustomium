//! Unit tests: the allocator called directly (the test harness itself runs
//! on the system allocator; `tests/global.rs` runs everything on ours).

#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout};
use std::sync::mpsc;

use super::RustomiumAlloc;
use crate::class;

const A: RustomiumAlloc = RustomiumAlloc;

/// A small deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// A size biased to small blocks, sometimes huge.
    fn size(&mut self) -> usize {
        match self.below(100) {
            0..=69 => 1 + self.below(256) as usize,
            70..=94 => 1 + self.below(8192) as usize,
            95..=98 => 1 + self.below(40_000) as usize,
            _ => 1 + self.below(300_000) as usize,
        }
    }
    fn align(&mut self) -> usize {
        match self.below(20) {
            0 => 1 << self.below(13),
            1 => 1 << (13 + self.below(9)),
            _ => 8,
        }
    }
}

/// A live block: pointer, layout and the byte it is filled with.
struct Block(*mut u8, Layout, u8);
// SAFETY: blocks are plain memory handed between test threads.
unsafe impl Send for Block {}

fn alloc(size: usize, align: usize, fill: u8) -> Block {
    let layout = Layout::from_size_align(size, align).unwrap();
    let p = unsafe { A.alloc(layout) };
    assert!(!p.is_null(), "out of memory for {layout:?}");
    assert_eq!(p as usize % align, 0, "misaligned {layout:?}");
    unsafe { p.write_bytes(fill, size) };
    Block(p, layout, fill)
}

fn check(b: &Block) {
    let s = unsafe { std::slice::from_raw_parts(b.0, b.1.size()) };
    if let Some(i) = s.iter().position(|&x| x != b.2) {
        panic!("block {:?} {:?} corrupted at {i}", b.0, b.1);
    }
}

fn free(b: Block) {
    check(&b);
    unsafe { A.dealloc(b.0, b.1) };
}

fn realloc(b: &mut Block, new_size: usize, fill: u8) {
    let keep = b.1.size().min(new_size);
    let p = unsafe { A.realloc(b.0, b.1, new_size) };
    assert!(!p.is_null());
    let s = unsafe { std::slice::from_raw_parts(p, keep) };
    assert!(s.iter().all(|&x| x == b.2), "realloc lost data");
    assert_eq!(p as usize % b.1.align(), 0);
    unsafe { p.write_bytes(fill, new_size) };
    b.0 = p;
    b.1 = Layout::from_size_align(new_size, b.1.align()).unwrap();
    b.2 = fill;
}

#[test]
fn every_size_and_alignment() {
    for shift in 0..=23 {
        let align = 1usize << shift;
        let sizes: Vec<usize> = (0..=600)
            .chain((600..=70_000).step_by(997))
            .chain([
                class::MAX_SIZE - 1,
                class::MAX_SIZE,
                class::MAX_SIZE + 1,
                1 << 20,
                5 << 20,
            ])
            .collect();
        let blocks: Vec<Block> = sizes
            .iter()
            .filter(|&&s| shift < 20 || s % 7 == 0)
            .map(|&s| alloc(s, align, (s % 251) as u8))
            .collect();
        for b in blocks {
            free(b);
        }
    }
}

#[test]
fn zero_size_and_zeroed() {
    let b = alloc(0, 1, 0);
    free(b);
    for &size in &[1, 16, 100, 3000, 32 << 10, 100 << 10, 3 << 20] {
        // Dirty a block, free it, and check alloc_zeroed clears its reuse.
        let b = alloc(size, 16, 0xFF);
        free(b);
        let layout = Layout::from_size_align(size, 16).unwrap();
        let p = unsafe { A.alloc_zeroed(layout) };
        let s = unsafe { std::slice::from_raw_parts(p, size) };
        assert!(s.iter().all(|&x| x == 0), "alloc_zeroed({size}) not zeroed");
        unsafe { A.dealloc(p, layout) };
    }
}

#[test]
fn realloc_keeps_contents() {
    let mut rng = Rng(7);
    for align in [1, 8, 16, 64, 4096, 8192, 1 << 21] {
        let mut b = alloc(1, align, 1);
        // Grow geometrically past the huge threshold, then shrink.
        let mut size = 1;
        let mut fill = 1u8;
        while size < 3 << 20 {
            size = size * 3 / 2 + 1;
            fill = fill.wrapping_add(1);
            realloc(&mut b, size, fill);
        }
        while size > 1 {
            size /= 3;
            fill = fill.wrapping_add(1);
            realloc(&mut b, size, fill);
        }
        for _ in 0..2000 {
            let s = rng.size();
            fill = fill.wrapping_add(1);
            realloc(&mut b, s, fill);
        }
        free(b);
    }
}

#[test]
fn in_place_realloc() {
    // Within a class the block must not move.
    let mut b = alloc(100, 8, 1);
    let p = b.0;
    realloc(&mut b, 112, 2);
    assert_eq!(b.0, p);
    realloc(&mut b, 60, 3);
    assert_eq!(b.0, p);
    realloc(&mut b, 1000, 4);
    assert_ne!(b.0, p);
    free(b);
    // A huge block shrinks and grows in place within its mapping.
    let mut b = alloc(1 << 20, 8, 5);
    let p = b.0;
    realloc(&mut b, (1 << 20) - 4096, 6);
    assert_eq!(b.0, p);
    realloc(&mut b, 1 << 20, 7);
    assert_eq!(b.0, p);
    free(b);
}

#[test]
fn growing_huge_block_stays_in_place() {
    // Grown by a quarter each time, as a large table is, from the first huge
    // size to 64 times that: it moves when it becomes huge and each time it
    // has grown eightfold.
    for align in [8, 64, 8192] {
        let mut b = alloc(600 << 10, align, 1);
        let mut size = 600 << 10;
        let (mut moves, mut steps) = (0, 0);
        while size < 38 << 20 {
            size += size / 4;
            let p = b.0;
            realloc(&mut b, size, steps);
            moves += u32::from(b.0 != p);
            steps += 1;
        }
        assert!(moves <= 3, "moved {moves} times in {steps} steps");
        // Shrinking gives the memory back without moving the block, and it
        // can grow into the same range again.
        let p = b.0;
        realloc(&mut b, 5 << 20, 90);
        assert_eq!(b.0, p);
        realloc(&mut b, 30 << 20, 91);
        assert_eq!(b.0, p);
        // A size with a class leaves the huge block (none has one with the
        // largest alignment).
        realloc(&mut b, 1000, 92);
        assert_eq!(b.0 == p, align == 8192);
        free(b);
    }
}

#[test]
fn random_churn_no_overlap() {
    let mut rng = Rng(0x1234_5678);
    let mut live: Vec<Block> = Vec::new();
    for round in 0..200_000u32 {
        if live.len() < 2000 && rng.below(3) != 0 {
            let fill = (round % 251) as u8;
            live.push(alloc(rng.size(), rng.align(), fill));
        } else if !live.is_empty() {
            let i = rng.below(live.len() as u64) as usize;
            let b = live.swap_remove(i);
            if rng.below(4) == 0 {
                let mut b = b;
                check(&b);
                realloc(&mut b, rng.size(), (round % 199) as u8);
                live.push(b);
            } else {
                free(b);
            }
        }
    }
    live.iter().for_each(check);
    live.into_iter().for_each(free);
}

#[test]
fn cross_thread_frees() {
    // Producers allocate and fill, consumers verify and free; each
    // consumer also allocates and returns blocks to its producer.
    const THREADS: usize = 4;
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (to_consumer, from_producer) = mpsc::sync_channel::<Block>(256);
            let (to_producer, from_consumer) = mpsc::sync_channel::<Block>(256);
            s.spawn(move || {
                let mut rng = Rng(t as u64 + 1);
                for i in 0..60_000u32 {
                    let b = alloc(rng.size(), rng.align(), (i % 253) as u8);
                    to_consumer.send(b).unwrap();
                    while let Ok(b) = from_consumer.try_recv() {
                        free(b);
                    }
                }
                drop(to_consumer);
                for b in from_consumer {
                    free(b);
                }
            });
            s.spawn(move || {
                let mut rng = Rng(t as u64 + 100);
                for mut b in from_producer {
                    check(&b);
                    match rng.below(3) {
                        0 => free(b),
                        1 => {
                            realloc(&mut b, rng.size(), 9);
                            to_producer.send(b).unwrap();
                        }
                        _ => {
                            free(b);
                            let b = alloc(rng.size(), 8, 3);
                            to_producer.send(b).unwrap();
                        }
                    }
                }
            });
        }
    });
}

#[test]
fn thread_churn_abandons_and_reclaims() {
    // Short-lived threads leave live blocks behind (abandoned segments);
    // the main thread frees them later, other threads take the segments
    // over.
    let mut survivors: Vec<Block> = Vec::new();
    for wave in 0..20u32 {
        let handles: Vec<_> = (0..8u32)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut rng = Rng(u64::from(wave * 8 + t + 1));
                    let mut keep = Vec::new();
                    let mut tmp = Vec::new();
                    for i in 0..3000u32 {
                        let b = alloc(rng.size(), rng.align(), (i % 241) as u8);
                        if i % 10 == 0 {
                            keep.push(b);
                        } else {
                            tmp.push(b);
                        }
                        if tmp.len() > 100 {
                            tmp.drain(..).for_each(free);
                        }
                    }
                    tmp.into_iter().for_each(free);
                    keep
                })
            })
            .collect();
        for h in handles {
            survivors.extend(h.join().unwrap());
        }
        // Free half of what the exited threads left.
        let half = survivors.len() / 2;
        survivors.drain(..half).for_each(free);
    }
    survivors.iter().for_each(check);
    survivors.into_iter().for_each(free);
}

#[test]
fn emptied_segments_are_reused() {
    // Enough blocks for several segments of each kind, all freed (the
    // segments go to the cache, most decommitted), then allocated again
    // from the cached segments (pages committed again as they are taken).
    for round in 0..3u8 {
        let blocks: Vec<Block> = (0..40_000)
            .map(|i| alloc(if i % 4 == 0 { 6000 } else { 200 }, 8, round))
            .collect();
        blocks.into_iter().for_each(free);
    }
}

#[test]
fn freed_blocks_come_back_in_address_order() {
    // A page that is not the current one keeps its free blocks in a bitmap;
    // they are handed out again by rising address, each exactly once. On a
    // thread of its own, whose heap starts with no page of the class.
    std::thread::spawn(|| {
        let mut rng = Rng(11);
        for size in [16usize, 48, 80, 200, 1000, 4000] {
            let bs = class::block_size(class::class_of(size));
            // More than four pages of 64 KiB, so the first ones are full.
            let n = (5 << 16) / bs;
            let mut blocks: Vec<Block> = (0..n).map(|_| alloc(size, 8, 1)).collect();
            for i in (1..n).rev() {
                blocks.swap(i, rng.below(i as u64 + 1) as usize);
            }
            let keep = blocks.split_off(n * 7 / 8);
            let mut freed: Vec<usize> = blocks.iter().map(|b| b.0 as usize).collect();
            blocks.into_iter().for_each(free);
            let again: Vec<Block> = (0..freed.len()).map(|_| alloc(size, 8, 2)).collect();
            let mut got: Vec<usize> = again.iter().map(|b| b.0 as usize).collect();
            // Most steps go up by less than a page: not those between pages,
            // nor in the page that was the current one.
            let up = got
                .windows(2)
                .filter(|w| w[1] > w[0] && w[1] - w[0] < 1 << 16)
                .count();
            assert!(up * 2 > got.len(), "{size}: {up} of {}", got.len());
            got.sort_unstable();
            freed.sort_unstable();
            assert!(got.windows(2).all(|w| w[1] - w[0] >= bs), "{size}: overlap");
            let reused = got.iter().filter(|p| freed.binary_search(p).is_ok());
            assert!(reused.count() * 2 > freed.len(), "{size}: not reused");
            keep.iter().chain(&again).for_each(check);
            keep.into_iter().chain(again).for_each(free);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn bitmap_frees_mix_with_remote_frees() {
    // Blocks of the same pages freed by their owner (into the bitmap or the
    // linked list) and by another thread (into the remote list) while the
    // owner keeps allocating: no block is handed out twice or lost.
    let (tx, rx) = mpsc::sync_channel::<Vec<Block>>(4);
    let other = std::thread::spawn(move || rx.into_iter().flatten().for_each(free));
    let mut rng = Rng(5);
    let mut live: Vec<Block> = Vec::new();
    for round in 0..400u32 {
        for _ in 0..1500 {
            let size = [16, 40, 80, 300, 2000][rng.below(5) as usize];
            live.push(alloc(size, 8, round as u8));
        }
        for i in (1..live.len()).rev() {
            live.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut gone = live.split_off(live.len().min(2000));
        tx.send(gone.split_off(gone.len() / 2)).unwrap();
        gone.into_iter().for_each(free);
        if round % 64 == 63 {
            live.drain(..).for_each(free);
        }
    }
    drop(tx);
    other.join().unwrap();
    live.into_iter().for_each(free);
}

#[test]
fn purged_pages_are_reused() {
    // Free pages are decommitted by `trim` (at once) and by the delayed
    // purge; blocks carved from them later must be usable.
    for round in 0..4u8 {
        let blocks: Vec<Block> = (0..6000)
            .map(|i| {
                alloc(
                    [24, 3000, 20_000, 300_000][i % 4] / if i % 16 == 3 { 1 } else { 4 },
                    8,
                    round,
                )
            })
            .collect();
        blocks.into_iter().for_each(free);
        if round % 2 == 0 {
            crate::trim();
        } else {
            std::thread::sleep(std::time::Duration::from_millis(300));
            // Emptying another page runs the delayed purge.
            let b = alloc(5000, 8, 1);
            free(b);
        }
    }
}

#[test]
fn purged_free_blocks_keep_neighbours() {
    // Free blocks of a large class lose their insides on `trim`; the live
    // blocks next to them must keep their contents, and the purged blocks
    // must be usable again.
    for size in [40_000, 100_000, 300_000, 512 << 10] {
        let mut blocks: Vec<Option<Block>> =
            (0..12).map(|i| Some(alloc(size, 8, i as u8))).collect();
        for b in blocks.iter_mut().step_by(2) {
            free(b.take().unwrap());
        }
        crate::trim();
        blocks.iter().flatten().for_each(check);
        let again: Vec<Block> = (0..6).map(|i| alloc(size, 8, 100 + i as u8)).collect();
        blocks.iter().flatten().for_each(check);
        again.into_iter().for_each(free);
        blocks.into_iter().flatten().for_each(free);
    }
}

/// The exit child's role (see [`process_exit_does_not_wait_for_locks_of_ended_threads`]).
const EXIT_CHILD: &str = "RUSTOMIUM_ALLOC_EXIT_CHILD";

/// The child side: a thread holds the heap pool's lock when this thread,
/// which has a heap, exits the process. On Windows `ExitProcess` ends the
/// other thread first, then runs this thread's exit hook.
#[test]
fn exit_child() {
    if std::env::var_os(EXIT_CHILD).is_none() {
        return;
    }
    let layout = Layout::from_size_align(64, 8).unwrap();
    let p = unsafe { A.alloc(layout) };
    assert!(!p.is_null());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        tx.send(()).unwrap();
        crate::heap::hold_pool_lock_forever()
    });
    rx.recv().unwrap();
    // The other thread has the lock (it takes it before anything else).
    std::thread::sleep(std::time::Duration::from_millis(100));
    std::process::exit(0);
}

/// Exiting the process while another thread holds an allocator lock ends
/// it (it used to hang forever in the exit hook of the exiting thread's
/// heap: seen as test runs and `rustomium --screenshot` never exiting).
#[test]
fn process_exit_does_not_wait_for_locks_of_ended_threads() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::exit_child", "--test-threads=1"])
        .env(EXIT_CHILD, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the process did not exit (an exit hook waits for a lock)");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
}
