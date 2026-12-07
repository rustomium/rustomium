//! Stress tests with the allocator installed as the global allocator: the
//! test harness, threads, channels and collections all run on it.

#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};

use rustomium_alloc::RustomiumAlloc;

#[global_allocator]
static GLOBAL: RustomiumAlloc = RustomiumAlloc;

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
}

fn filled(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
}

fn verify(v: &[u8], seed: u8) {
    for (i, &x) in v.iter().enumerate() {
        assert_eq!(
            x,
            seed.wrapping_add(i as u8),
            "corrupted at {i} of {}",
            v.len()
        );
    }
}

#[test]
fn collections_churn_on_many_threads() {
    let handles: Vec<_> = (0..8u64)
        .map(|t| {
            std::thread::spawn(move || {
                let mut rng = Rng(t + 11);
                let mut map: HashMap<u64, String> = HashMap::new();
                let mut tree: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
                let mut queue: VecDeque<Box<[u64]>> = VecDeque::new();
                for i in 0..40_000u64 {
                    let k = rng.below(5000);
                    match rng.below(6) {
                        0 => {
                            map.insert(k, format!("{k}-{i}-{}", "x".repeat((k % 300) as usize)));
                        }
                        1 => {
                            map.remove(&k);
                        }
                        2 => {
                            tree.insert(k, filled((k % 2000) as usize, k as u8));
                        }
                        3 => {
                            if let Some(v) = tree.remove(&k) {
                                verify(&v, k as u8);
                            }
                        }
                        4 => queue.push_back(vec![i; (k % 700) as usize].into_boxed_slice()),
                        _ => {
                            if let Some(b) = queue.pop_front() {
                                assert!(b.iter().all(|&x| x == b.first().copied().unwrap_or(0)));
                            }
                        }
                    }
                }
                for (k, v) in &tree {
                    verify(v, *k as u8);
                }
                for (k, v) in &map {
                    assert!(v.starts_with(&format!("{k}-")));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn ping_pong_buffers_between_threads() {
    // Buffers allocated on one thread, grown on another, freed on a third.
    let (tx1, rx1) = mpsc::channel::<(Vec<u8>, u8)>();
    let (tx2, rx2) = mpsc::channel::<(Vec<u8>, u8)>();
    let producer = std::thread::spawn(move || {
        let mut rng = Rng(5);
        for i in 0..30_000u32 {
            let len = match rng.below(10) {
                0 => rng.below(200_000) as usize,
                1..=3 => rng.below(10_000) as usize,
                _ => rng.below(300) as usize,
            };
            tx1.send((filled(len, i as u8), i as u8)).unwrap();
        }
    });
    let grower = std::thread::spawn(move || {
        for (mut v, seed) in rx1 {
            verify(&v, seed);
            let extra = v.len() / 3 + 1;
            let start = v.len();
            v.extend((start..start + extra).map(|i| seed.wrapping_add(i as u8)));
            tx2.send((v, seed)).unwrap();
        }
    });
    let consumer = std::thread::spawn(move || {
        let mut n = 0;
        for (mut v, seed) in rx2 {
            verify(&v, seed);
            v.truncate(v.len() / 2);
            v.shrink_to_fit();
            verify(&v, seed);
            n += 1;
        }
        n
    });
    producer.join().unwrap();
    grower.join().unwrap();
    assert_eq!(consumer.join().unwrap(), 30_000);
}

#[test]
fn thread_churn_with_shared_state() {
    // Hundreds of short threads that allocate, share through an Arc'd
    // structure and exit; blocks outlive their threads.
    type Shared = Mutex<Vec<(Vec<u8>, u8)>>;
    let shared: Arc<Shared> = Arc::new(Mutex::new(Vec::new()));
    let total = Arc::new(AtomicUsize::new(0));
    for wave in 0..25u32 {
        let barrier = Arc::new(Barrier::new(16));
        let handles: Vec<_> = (0..16u32)
            .map(|t| {
                let shared = Arc::clone(&shared);
                let total = Arc::clone(&total);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let mut rng = Rng(u64::from(wave * 100 + t + 1));
                    barrier.wait();
                    let mut local = Vec::new();
                    for i in 0..500u32 {
                        let len = rng.below(if i % 50 == 0 { 70_000 } else { 400 }) as usize;
                        local.push((filled(len, (i + t) as u8), (i + t) as u8));
                    }
                    let mut s = shared.lock().unwrap();
                    // Free some blocks of other (possibly exited) threads.
                    let n = s.len() / 3;
                    for (v, seed) in s.drain(..n) {
                        verify(&v, seed);
                    }
                    s.extend(local.drain(..250));
                    total.fetch_add(1, Ordering::Relaxed);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
    assert_eq!(total.load(Ordering::Relaxed), 400);
    for (v, seed) in shared.lock().unwrap().drain(..) {
        verify(&v, seed);
    }
}

#[test]
fn over_aligned_types() {
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    let pages: Vec<Box<Page>> = (0..100).map(|i| Box::new(Page([i as u8; 4096]))).collect();
    for (i, p) in pages.iter().enumerate() {
        assert_eq!(&**p as *const Page as usize % 4096, 0);
        assert!(p.0.iter().all(|&x| x == i as u8));
    }
    // (Types aligned to 64 KiB cannot be built on the stack on Windows,
    // so larger alignments use layouts directly.) 64 KiB: huge block with
    // the header at the mapping's start; 2 MiB and more: header before the
    // block.
    for shift in [16, 20, 21, 22, 23] {
        let layout = Layout::from_size_align(1000, 1 << shift).unwrap();
        let p = unsafe { GLOBAL.alloc(layout) };
        assert!(!p.is_null());
        assert_eq!(p as usize % (1 << shift), 0);
        unsafe { p.write_bytes(7, 1000) };
        let q = unsafe { GLOBAL.realloc(p, layout, 5000) };
        assert_eq!(q as usize % (1 << shift), 0);
        assert!(
            unsafe { std::slice::from_raw_parts(q, 1000) }
                .iter()
                .all(|&x| x == 7)
        );
        unsafe { GLOBAL.dealloc(q, Layout::from_size_align(5000, 1 << shift).unwrap()) };
    }
}

#[test]
fn zeroed_aligned_and_resized_blocks_freed_across_threads() {
    // Blocks are dirtied and freed by other threads (remote frees) while
    // threads come and go; `alloc_zeroed` must still clear reused blocks,
    // aligned blocks keep their alignment, and `realloc` keeps contents.
    struct Raw(*mut u8, Layout);
    // SAFETY: plain memory handed to the freeing thread.
    unsafe impl Send for Raw {}
    let (tx, rx) = mpsc::sync_channel::<Raw>(4096);
    let rx = Arc::new(Mutex::new(rx));
    let freers: Vec<_> = (0..3)
        .map(|_| {
            let rx = Arc::clone(&rx);
            std::thread::spawn(move || {
                loop {
                    let Ok(r) = rx.lock().unwrap().recv() else {
                        break;
                    };
                    unsafe {
                        r.0.write_bytes(0xA5, r.1.size());
                        GLOBAL.dealloc(r.0, r.1);
                    }
                }
            })
        })
        .collect();
    for wave in 0..12u64 {
        let handles: Vec<_> = (0..6u64)
            .map(|t| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut rng = Rng(wave * 17 + t + 3);
                    for _ in 0..3000 {
                        let size = match rng.below(10) {
                            0..=6 => 1 + rng.below(600) as usize,
                            7 | 8 => 1 + rng.below(40_000) as usize,
                            _ => 1 + rng.below(700_000) as usize,
                        };
                        let align = 1usize << rng.below(14);
                        let layout = Layout::from_size_align(size, align).unwrap();
                        let p = unsafe { GLOBAL.alloc_zeroed(layout) };
                        assert!(!p.is_null());
                        assert_eq!(p as usize % align, 0, "{layout:?}");
                        let s = unsafe { std::slice::from_raw_parts_mut(p, size) };
                        assert!(s.iter().all(|&x| x == 0), "not zeroed: {layout:?}");
                        s.fill(t as u8);
                        let (p, layout) = if rng.below(4) == 0 {
                            let n = 1 + rng.below(2 * size as u64 + 64) as usize;
                            let q = unsafe { GLOBAL.realloc(p, layout, n) };
                            assert!(!q.is_null());
                            assert_eq!(q as usize % align, 0);
                            let keep = unsafe { std::slice::from_raw_parts(q, size.min(n)) };
                            assert!(keep.iter().all(|&x| x == t as u8), "realloc lost data");
                            (q, Layout::from_size_align(n, align).unwrap())
                        } else {
                            (p, layout)
                        };
                        if rng.below(3) == 0 {
                            unsafe { GLOBAL.dealloc(p, layout) };
                        } else {
                            tx.send(Raw(p, layout)).unwrap();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
    drop(tx);
    for f in freers {
        f.join().unwrap();
    }
}

#[test]
fn strings_and_formatting() {
    let mut s = String::new();
    for i in 0..100_000 {
        s.push_str(&i.to_string());
        if s.len() > 50_000 {
            let tail = s.split_off(s.len() / 2);
            s = tail;
        }
    }
    let words: Vec<String> = (0..20_000).map(|i| format!("word{i}")).collect();
    let joined = words.join(" ");
    assert_eq!(joined.split(' ').count(), 20_000);
}

#[test]
fn trim_races_thread_churn() {
    // `trim()` in a loop while short-lived threads allocate, free blocks of
    // each other (and of exited threads) and exit; every block keeps its
    // contents.
    use std::sync::atomic::AtomicBool;
    let stop = Arc::new(AtomicBool::new(false));
    let trimmer = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                rustomium_alloc::trim();
                n += 1;
                let v = filled(20_000 + (n as usize % 50_000), n as u8);
                verify(&v, n as u8);
            }
            n
        })
    };
    type Shared = Mutex<Vec<(Vec<u8>, u8)>>;
    let shared: Arc<Shared> = Arc::new(Mutex::new(Vec::new()));
    for wave in 0..30u32 {
        let handles: Vec<_> = (0..8u32)
            .map(|t| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    let mut rng = Rng(u64::from(wave * 31 + t + 7));
                    let mut mine = Vec::new();
                    for i in 0..400u32 {
                        let len = rng.below(if i % 7 == 0 { 300_000 } else { 3000 }) as usize;
                        let seed = (i ^ t) as u8;
                        mine.push((filled(len, seed), seed));
                        if i % 3 == 0 {
                            let (v, s) = mine.swap_remove(rng.below(mine.len() as u64) as usize);
                            verify(&v, s);
                        }
                        if i % 50 == 0 {
                            rustomium_alloc::trim();
                        }
                    }
                    let mut s = shared.lock().unwrap();
                    let n = s.len() / 2;
                    for (v, seed) in s.drain(..n) {
                        verify(&v, seed);
                    }
                    s.extend(mine.drain(..mine.len() / 2));
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
    stop.store(true, Ordering::Relaxed);
    assert!(trimmer.join().unwrap() > 0);
    for (v, seed) in shared.lock().unwrap().drain(..) {
        verify(&v, seed);
    }
}
