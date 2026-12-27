//! `trim_thread`: a thread about to sleep returns what it freed (alone in
//! its process: it reads the allocator's totals).

#[global_allocator]
static GLOBAL: rustomium_alloc::RustomiumAlloc = rustomium_alloc::RustomiumAlloc;

fn committed() -> usize {
    rustomium_alloc::stats().committed.iter().sum()
}

#[test]
fn a_thread_that_goes_to_sleep_returns_what_it_freed() {
    std::thread::spawn(|| {
        let before = committed();
        let blocks: Vec<Vec<u8>> = (0..400).map(|i| vec![i as u8; 100_000]).collect();
        assert!(committed() >= before + 40_000_000);
        drop(blocks);
        rustomium_alloc::trim_thread();
        let left = committed().saturating_sub(before);
        assert!(left < 4_000_000, "{left} bytes stay committed");
        // The heap goes on working.
        let v = vec![7u8; 100_000];
        assert!(v.iter().all(|b| *b == 7));
    })
    .join()
    .unwrap();
}
