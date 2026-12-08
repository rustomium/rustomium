//! Minor and full collection cost per "iteration" of a page-like workload
//! on one slot table: the first iteration starts with a fresh table, the
//! later ones reuse a table whose free slots are spread between old cells
//! (`docs/design-jsir.md` §14.34). Marking and sweeping are timed apart.
//!
//! `cargo run --release -p oxide-js-gc --example fragmented_sweep`
//! (`OWN=1`: cells own a heap-allocated edge list, so that the sweep also
//! frees allocator blocks). Cells are about as large as the VM's.

use oxide_js_gc::{CollectionKind, Handle, Heap, Trace, Tracer};
use std::time::Instant;

/// No out-of-line memory (with `OWN=1`: a heap-allocated edge list, so
/// that the sweep also frees allocator blocks).
struct Cell {
    edge: Option<Handle>,
    own: Option<Vec<Handle>>,
    _pad: [u64; 12],
}

impl Trace for Cell {
    fn trace(&self, t: &mut Tracer) {
        self.edge.trace(t);
        self.own.trace(t);
    }
}

fn cell(heap: &mut Heap<Cell>, edge: Option<Handle>, own: bool) -> Handle {
    heap.alloc(Cell {
        edge,
        own: own.then(|| edge.into_iter().collect()),
        _pad: [0; 12],
    })
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Default)]
struct Times {
    /// Marking and sweeping time of minor and full collections.
    mark_ms: [f64; 2],
    sweep_ms: [f64; 2],
    minors: usize,
    fulls: usize,
}

/// One "iteration" of a page-like workload: ten subtests, each building
/// a set that lives for six subtests (as the realms of the last few
/// iframes stay alive in Speedometer), with young garbage of which
/// about one cell in seven survives its first collection and most of
/// those die two cycles later. Returns its collection times.
fn iteration(
    heap: &mut Heap<Cell>,
    rng: &mut Rng,
    keep: &mut Vec<Handle>,
    realms: &mut Vec<Vec<Handle>>,
    cycle: &mut usize,
    own: bool,
) -> Times {
    let mut t = Times::default();
    let mut medium: Vec<Vec<Handle>> = vec![Vec::new(), Vec::new()];
    for _subtest in 0..10 {
        if realms.len() == 6 {
            realms.remove(0);
        }
        realms.push(Vec::new());
        for _ in 0..6 {
            let mut prev = None;
            let mut fresh = Vec::new();
            for _ in 0..75_000 {
                let edge = prev.filter(|_| rng.next().is_multiple_of(4));
                let h = cell(heap, edge, own);
                prev = Some(h);
                match rng.next() % 100 {
                    0..=3 => realms.last_mut().unwrap().push(h),
                    4..=13 => fresh.push(h),
                    _ => {}
                }
            }
            // Medium-lived cells die two cycles later.
            medium.remove(0);
            medium.push(fresh);
            let roots = |tr: &mut Tracer| {
                for &h in keep
                    .iter()
                    .chain(realms.iter().flatten())
                    .chain(medium.iter().flatten())
                {
                    tr.mark(h);
                }
            };
            *cycle += 1;
            let full = cycle.is_multiple_of(5);
            let kind = if full {
                CollectionKind::Full
            } else {
                CollectionKind::Minor
            };
            let start = Instant::now();
            let c = heap.begin_collection_of(kind, roots);
            let marked = Instant::now();
            c.finish();
            let k = usize::from(full);
            t.mark_ms[k] += (marked - start).as_secs_f64() * 1e3;
            t.sweep_ms[k] += marked.elapsed().as_secs_f64() * 1e3;
            if full {
                t.fulls += 1;
            } else {
                t.minors += 1;
            }
        }
        // A few cells of each subtest stay for good, scattered.
        keep.extend(realms.last().unwrap().iter().copied().step_by(64));
    }
    t
}

fn main() {
    let own = std::env::var("OWN").is_ok_and(|v| v == "1");
    let mut heap: Heap<Cell> = Heap::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut keep = Vec::new();
    let mut cycle = 0;
    let mut realms = Vec::new();
    for it in 1..=5 {
        let t = iteration(&mut heap, &mut rng, &mut keep, &mut realms, &mut cycle, own);
        let s = heap.stats();
        println!(
            "iteration {it}: minor ({}) mark {:5.1} sweep {:5.1} ms, full ({}) mark {:5.1} sweep {:5.1} ms; table {} slots, live {}",
            t.minors,
            t.mark_ms[0],
            t.sweep_ms[0],
            t.fulls,
            t.mark_ms[1],
            t.sweep_ms[1],
            heap.slot_count(),
            s.live
        );
    }
}
