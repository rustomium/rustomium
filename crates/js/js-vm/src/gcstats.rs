//! Allocation and collection counters (`OXJS_GC_STATS=2`), stage 0 of
//! `docs/design-nursery.md`: what is allocated (by kind and by site), what
//! plain objects look like when they die, what survives its first
//! collection, and what triggered each collection.
//!
//! The counters exist only while they are switched on
//! ([`Vm::set_gc_counters`]); off, the VM pays one test of a pointer per
//! allocated cell and per collection. On, every allocation looks up its
//! site in a hash table, and every collection reads the cells it decides
//! about once more ([`oxide_js_gc::Collection::census`]) before sweeping:
//! a cell's *final state* is read when it dies, or when the report is
//! written if it is still alive then. The time of that extra pass is left
//! out of the pause times.
//!
//! The report is one line of JSON ([`Vm::gc_counters_json`]), printed as
//! `oxjs-gc-counters {json}` when the VM is dropped. A VM that is never
//! dropped (the agents of a browser whose process exits) writes it after
//! every `OXJS_GC_STATS_EVERY`-th collection instead: each line holds
//! everything so far, so the last line of a VM (`vm`, `pid`) counts.
//!
//! Limits: survival is only counted on a generational heap (every cell is
//! decided exactly once at its first collection there); a cell's kind is
//! read when it is allocated and again when it is decided, so the two
//! counts differ for the few cells whose kind is set after allocation;
//! "ever" (an accessor, elements) is the final state, so a property that
//! was added and removed again is seen only through the dictionary mode it
//! leaves behind.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use oxide_js_bytecode::CodeBlock;
use oxide_js_gc::{CollectionKind, Handle, Heap};

use crate::heap::{Cell, EnvKind};
use crate::interp::ActiveFrame;
use crate::object::{JsObject, ObjectKind};
use crate::pool::{Bufs, PoolStats};
use crate::prims::Prims;
use crate::shape::{PropSummary, Shapes};
use crate::value::ObjRef;
use crate::vm::{GcPauseStats, Vm};

/// Number of cell kinds counted.
const KINDS: usize = 17;
/// Names of the kinds (see [`kind_of`]).
const KIND_NAMES: [&str; KINDS] = [
    "plain",
    "array",
    "closure",
    "native_function",
    "environment",
    "environment_other",
    "arguments",
    "map_set",
    "host",
    "promise",
    "coroutine",
    "internal_slots",
    "regexp",
    "error",
    "wrapper",
    "buffer",
    "other",
];
const PLAIN: usize = 0;

/// The kind a cell is counted as.
fn kind_of(cell: &Cell) -> usize {
    match cell {
        Cell::Env(e) => match &e.kind {
            EnvKind::Decl(_) => 4,
            EnvKind::Object(_) | EnvKind::Global(_) => 5,
        },
        Cell::Object(o) => match &o.kind {
            ObjectKind::Ordinary => PLAIN,
            ObjectKind::Array { .. } => 1,
            ObjectKind::Function(_) => 2,
            ObjectKind::Native(_) | ObjectKind::Bound(_) => 3,
            ObjectKind::Arguments(_) => 6,
            ObjectKind::Map(_)
            | ObjectKind::Set(_)
            | ObjectKind::WeakMap(_)
            | ObjectKind::WeakSet(_) => 7,
            ObjectKind::Host(_) => 8,
            ObjectKind::Promise(_) => 9,
            ObjectKind::Coroutine(_) => 10,
            ObjectKind::Slots(..) | ObjectKind::ForIn(_) => 11,
            ObjectKind::RegExp(_) => 12,
            ObjectKind::Error(_) => 13,
            ObjectKind::Boolean(_)
            | ObjectKind::Number(_)
            | ObjectKind::String(_)
            | ObjectKind::Symbol(_)
            | ObjectKind::BigInt(_) => 14,
            ObjectKind::ArrayBuffer(_) | ObjectKind::TypedArray(_) | ObjectKind::DataView(_) => 15,
            ObjectKind::Date(_)
            | ObjectKind::WeakRef(_)
            | ObjectKind::FinalizationRegistry(_)
            | ObjectKind::Proxy(_)
            | ObjectKind::Namespace(_) => 16,
        },
    }
}

/// Kinds as allocation sites tell them apart.
const GROUPS: usize = 6;
const GROUP_NAMES: [&str; GROUPS] = [
    "plain",
    "array",
    "closure",
    "environment",
    "arguments",
    "other",
];

fn group_of(kind: usize) -> usize {
    match kind {
        PLAIN => 0,
        1 => 1,
        2 => 2,
        4 | 5 => 3,
        6 => 4,
        _ => 5,
    }
}

/// Bytes a cell owns in property, element and binding buffers (the boxed
/// payloads of the other kinds are not counted).
fn buffer_bytes(cell: &Cell) -> u64 {
    (match cell {
        Cell::Env(e) => match &e.kind {
            EnvKind::Decl(d) => d.slots.capacity() * std::mem::size_of::<crate::value::RawValue>(),
            _ => 0,
        },
        Cell::Object(o) => o.props.heap_bytes(),
    }) as u64
}

/// Histograms of slot counts: exact up to [`MAX_COMPACT_SLOTS`], then one
/// bucket for more.
const HIST: usize = 32;
/// The largest capacity of a compact object (`docs/design-nursery.md`
/// §3.3: size classes of 4 to 32 words, two of them the header).
const MAX_COMPACT_SLOTS: u32 = 30;
/// Capacities of the compact size classes.
const COMPACT_CAPS: [u32; 9] = [2, 4, 6, 8, 10, 14, 18, 22, 30];
/// The capacity an allocation site gives its objects until it is sized
/// (§4.3), and the number of objects after which it is.
const UNSIZED_CAP: u32 = 14;
const SIZED_AFTER: u64 = 8;

fn bucket(n: usize) -> usize {
    n.min(HIST - 1)
}

/// The capacity of the smallest size class holding `n` slots.
fn class_cap(n: u32) -> u32 {
    COMPACT_CAPS
        .iter()
        .copied()
        .find(|&c| c >= n)
        .unwrap_or(MAX_COMPACT_SLOTS)
}

/// Whether an ordinary object in this state could be a compact object: it
/// is extensible and shaped, has no accessor, element or private element
/// of its own, no `[[IsHTMLDDA]]`, and no more slots than the largest size
/// class holds.
fn is_compact(o: &JsObject, s: &PropSummary) -> bool {
    o.extensible
        && !o.html_dda
        && o.privates.is_empty()
        && s.shape.is_some()
        && s.accessors == 0
        && s.elements == 0
        && s.named <= MAX_COMPACT_SLOTS
}

/// Allocation sites kept; allocations of further sites count in site 0.
const MAX_SITES: usize = 1 << 16;
/// Sites written to the report (those with the most allocations).
const REPORT_SITES: usize = 32;
const SITE_OTHER: u32 = 0;
const SITE_NO_FRAME: u32 = 1;
/// The `pc` of a site that stands for the receivers of a constructor.
const CTOR_PC: u32 = u32::MAX;

/// What the counters remember about a live cell, by slot index.
#[derive(Clone, Copy, Default)]
struct CellInfo {
    /// Its allocation site.
    site: u32,
    /// Plain objects that survived their first collection: the shape they
    /// had then ([`DICT_SHAPE`]: dictionary mode).
    promo_shape: u32,
    /// ... and their number of named properties.
    promo_slots: u16,
    flags: u8,
}

/// `promo_shape` and `promo_slots` are set.
const TRACKED: u8 = 1;
/// The object qualified as compact when it was promoted.
const COMPACT_AT_PROMOTION: u8 = 2;
const DICT_SHAPE: u32 = u32::MAX;

/// Counts of one kind of cell.
#[derive(Clone, Copy, Default)]
struct KindStats {
    allocated: u64,
    /// Freed by their first collection, a minor / a full one.
    died_minor: u64,
    died_full: u64,
    /// Survived their first collection (and were promoted by it).
    promoted_minor: u64,
    promoted_full: u64,
    /// Promoted earlier and freed by a full collection.
    old_died: u64,
    /// Alive in the report without having been through a collection.
    never_collected: u64,
    /// [`buffer_bytes`] at the first collection (or in the report).
    buffer_bytes: u64,
}

/// When a cell's final state was read.
#[derive(Clone, Copy)]
enum Fate {
    YoungDead = 0,
    OldDead = 1,
    LiveOld = 2,
    LiveYoung = 3,
}
const FATE_NAMES: [&str; 4] = ["died_young", "died_old", "live_old", "live_young"];

/// Final states of ordinary objects.
#[derive(Clone, Default)]
struct PlainStats {
    /// Objects by fate, and those of them that qualify as compact.
    total: [u64; 4],
    compact: [u64; 4],
    /// Named properties: all objects, the compact ones, and the ones that
    /// survived their first collection.
    slots: [u64; HIST],
    compact_slots: [u64; HIST],
    old_slots: [u64; HIST],
    /// Why objects do not qualify (an object may count in several).
    dict: u64,
    accessor: u64,
    elements: u64,
    non_extensible: u64,
    privates: u64,
    html_dda: u64,
    too_large: u64,
    /// Objects with a slot buffer, the bytes of those buffers and of the
    /// element buffers.
    slot_buffers: u64,
    slot_buffer_bytes: u64,
    element_bytes: u64,
    /// Objects that survived their first collection and whose final state
    /// is known; of those, the ones whose shape changed afterwards, that
    /// gained named properties afterwards, and that qualified as compact
    /// when promoted but no longer at the end.
    promoted: u64,
    shape_changed: u64,
    slots_grew: u64,
    left_compact: u64,
    /// The capacity a compact object would have been given by its site
    /// (see [`Acc::size`]): objects sized, those allocated before their
    /// site was sized, those that outgrew their capacity, the unused slots
    /// of the others and the bytes of their compact bodies.
    sized: u64,
    sized_early: u64,
    overflowed: u64,
    slack_slots: u64,
    compact_bytes: u64,
}

/// Final states of arrays.
#[derive(Clone, Default)]
struct ArrayStats {
    total: u64,
    /// Elements: 0, 1–2, 3–4, 5–8, 9–16, 17–64, more.
    elements: [u64; 7],
    sparse: u64,
    /// Arrays with named properties of their own.
    named: u64,
    element_bytes: u64,
}

/// Final states of declarative environments.
#[derive(Clone, Default)]
struct EnvStats {
    total: u64,
    /// Bindings.
    slots: [u64; HIST],
    /// Environments with bindings added by direct eval.
    dynamic: u64,
}

/// An allocation site: an instruction of a code block, or the receivers
/// of a constructor ([`CTOR_PC`]).
#[derive(Clone)]
struct Site {
    code: Option<Rc<CodeBlock>>,
    pc: u32,
    /// Allocations by [`group_of`].
    by: [u64; GROUPS],
    /// Compact-qualified plain objects sized so far and their largest
    /// number of named properties.
    seen: u64,
    max_slots: u32,
    overflowed: u64,
    plain_died_young: u64,
    plain_promoted: u64,
}

impl Site {
    fn new(code: Option<Rc<CodeBlock>>, pc: u32) -> Site {
        Site {
            code,
            pc,
            by: [0; GROUPS],
            seen: 0,
            max_slots: 0,
            overflowed: 0,
            plain_died_young: 0,
            plain_promoted: 0,
        }
    }
}

/// Why a collection ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// The nursery (or, on a non-generational heap, the allocation
    /// threshold) was full.
    Cells = 0,
    /// The nursery was full and the old generation over its limit.
    OldCells = 1,
    /// The nursery was full and the last collection promoted most young
    /// cells.
    Pacing = 2,
    /// String bytes escaped into heap storage (the primitive table asked
    /// for a minor collection).
    PrimEscaped = 3,
    /// Bytes of primitive-table entries that became old (the table asked
    /// for a full collection).
    PrimOld = 4,
    /// [`Vm::collect_garbage`] / [`Vm::collect_garbage_of`] called by the
    /// embedder or the heap limit.
    Explicit = 5,
    /// Stress mode.
    Stress = 6,
}
const TRIGGERS: usize = 7;
const TRIGGER_NAMES: [&str; TRIGGERS] = [
    "cells",
    "old_cells",
    "pacing",
    "prim_escaped_bytes",
    "prim_old_bytes",
    "explicit",
    "stress",
];

#[derive(Clone, Copy, Default)]
struct Pause {
    count: u64,
    total_ns: u64,
    max_ns: u64,
}

impl Pause {
    fn add(&mut self, ns: u64) {
        self.count += 1;
        self.total_ns += ns;
        self.max_ns = self.max_ns.max(ns);
    }
}

/// Everything the report is made of (copied when a report is written, so
/// that the live cells can be added without changing the counters).
#[derive(Clone)]
struct Acc {
    kinds: [KindStats; KINDS],
    plain: PlainStats,
    arrays: ArrayStats,
    envs: EnvStats,
    sites: Vec<Site>,
    /// By trigger, then minor / full.
    pauses: [[Pause; 2]; TRIGGERS],
    /// Marking and sweeping time of minor / full collections.
    mark_ns: [u64; 2],
    sweep_ns: [u64; 2],
    /// Sweeps of the primitive table alone, and how many of them were due
    /// by string bytes (the others: by the number of entries).
    table_sweeps: Pause,
    table_sweeps_by_bytes: u64,
    /// Live objects with accessor properties and the number of those
    /// properties, by kind (only filled for a report).
    live_accessors: [(u64, u64); KINDS],
}

impl Acc {
    /// Reads the final state of `cell`.
    fn final_state(&mut self, shapes: &Shapes, cell: &Cell, info: CellInfo, fate: Fate) {
        match cell {
            Cell::Env(e) => {
                if let EnvKind::Decl(d) = &e.kind {
                    self.envs.total += 1;
                    self.envs.slots[bucket(d.slots.len())] += 1;
                    self.envs.dynamic += u64::from(!d.dynamic.is_empty());
                }
            }
            Cell::Object(o) => match &o.kind {
                ObjectKind::Ordinary => self.final_plain(shapes, o, info, fate),
                ObjectKind::Array { .. } => {
                    let s = o.props.summary(shapes);
                    let a = &mut self.arrays;
                    a.total += 1;
                    a.elements[match s.elements {
                        0 => 0,
                        1..=2 => 1,
                        3..=4 => 2,
                        5..=8 => 3,
                        9..=16 => 4,
                        17..=64 => 5,
                        _ => 6,
                    }] += 1;
                    a.sparse += u64::from(s.sparse);
                    a.named += u64::from(s.named > 0);
                    a.element_bytes += s.element_bytes as u64;
                }
                _ => {}
            },
        }
    }

    fn final_plain(&mut self, shapes: &Shapes, o: &JsObject, info: CellInfo, fate: Fate) {
        let s = o.props.summary(shapes);
        let compact = is_compact(o, &s);
        let old = matches!(fate, Fate::OldDead | Fate::LiveOld);
        let f = fate as usize;
        let b = bucket(s.named as usize);
        let p = &mut self.plain;
        p.total[f] += 1;
        p.slots[b] += 1;
        if old {
            p.old_slots[b] += 1;
        }
        p.dict += u64::from(s.shape.is_none());
        p.accessor += u64::from(s.accessors > 0);
        p.elements += u64::from(s.elements > 0);
        p.non_extensible += u64::from(!o.extensible);
        p.privates += u64::from(!o.privates.is_empty());
        p.html_dda += u64::from(o.html_dda);
        p.too_large += u64::from(s.shape.is_some() && s.named > MAX_COMPACT_SLOTS);
        p.slot_buffers += u64::from(s.named_bytes > 0);
        p.slot_buffer_bytes += s.named_bytes as u64;
        p.element_bytes += s.element_bytes as u64;
        if old && info.flags & TRACKED != 0 {
            p.promoted += 1;
            p.shape_changed += u64::from(info.promo_shape != s.shape.unwrap_or(DICT_SHAPE));
            p.slots_grew += u64::from(s.named > u32::from(info.promo_slots));
            p.left_compact += u64::from(info.flags & COMPACT_AT_PROMOTION != 0 && !compact);
        }
        if compact {
            p.compact[f] += 1;
            p.compact_slots[b] += 1;
            self.size(info.site, s.named);
        }
    }

    /// Gives a compact-qualified object with `named` properties the
    /// capacity its allocation site would have chosen
    /// (`docs/design-nursery.md` §4.3): [`UNSIZED_CAP`] for the first
    /// [`SIZED_AFTER`] objects of a site, then the size class of the
    /// largest object the site has produced. Sites learn from final states
    /// in the order objects die, which approximates the order they are
    /// allocated in.
    fn size(&mut self, site: u32, named: u32) {
        let Some(site) = self.sites.get_mut(site as usize) else {
            return;
        };
        let p = &mut self.plain;
        p.sized += 1;
        let cap = if site.seen >= SIZED_AFTER {
            class_cap(site.max_slots)
        } else {
            p.sized_early += 1;
            UNSIZED_CAP
        };
        if named > cap {
            p.overflowed += 1;
            site.overflowed += 1;
        } else {
            p.slack_slots += u64::from(cap - named);
            p.compact_bytes += u64::from(cap + 2) * 8;
        }
        site.seen += 1;
        site.max_slots = site.max_slots.max(named);
    }
}

/// The counters of a VM (see the module docs).
pub(crate) struct GcCounters {
    /// By slot index.
    cells: Vec<CellInfo>,
    /// Site by code block address and pc (the site keeps the block alive).
    site_index: HashMap<(usize, u32), u32>,
    acc: Acc,
    /// The constructor whose receiver the next allocation is.
    pub(crate) next_ctor: Option<Rc<CodeBlock>>,
    /// What triggers the next collection (set at the safepoint that starts
    /// it; a collection nobody announced is explicit).
    pub(crate) next_trigger: Trigger,
    /// Time the running collection spent in [`GcCounters::decide`].
    pub(crate) census_ns: u64,
    /// Which of the process's VMs with counters this is (for reports).
    id: u32,
    /// Collections between reports (`OXJS_GC_STATS_EVERY`; 0: only when
    /// the VM is dropped).
    pub(crate) every: usize,
}

impl GcCounters {
    pub(crate) fn boxed() -> Box<GcCounters> {
        static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        Box::new(GcCounters {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            every: std::env::var("OXJS_GC_STATS_EVERY")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
            cells: Vec::new(),
            site_index: HashMap::new(),
            acc: Acc {
                kinds: [KindStats::default(); KINDS],
                plain: PlainStats::default(),
                arrays: ArrayStats::default(),
                envs: EnvStats::default(),
                // `SITE_OTHER` and `SITE_NO_FRAME`.
                sites: vec![Site::new(None, 0), Site::new(None, 0)],
                pauses: [[Pause::default(); 2]; TRIGGERS],
                mark_ns: [0; 2],
                sweep_ns: [0; 2],
                table_sweeps: Pause::default(),
                table_sweeps_by_bytes: 0,
                live_accessors: [(0, 0); KINDS],
            },
            next_ctor: None,
            next_trigger: Trigger::Explicit,
            census_ns: 0,
        })
    }

    fn site(&mut self, code: &Rc<CodeBlock>, pc: u32) -> u32 {
        let key = (Rc::as_ptr(code) as usize, pc);
        if let Some(&i) = self.site_index.get(&key) {
            return i;
        }
        if self.acc.sites.len() >= MAX_SITES {
            return SITE_OTHER;
        }
        let i = self.acc.sites.len() as u32;
        self.acc.sites.push(Site::new(Some(code.clone()), pc));
        self.site_index.insert(key, i);
        i
    }

    /// Counts the allocation of `cell` in slot `index`; `frame` is the
    /// running frame (its pc is past the allocating instruction, or past
    /// the call that reached a built-in that allocates).
    pub(crate) fn allocated(&mut self, index: u32, cell: &Cell, frame: Option<&ActiveFrame>) {
        let kind = kind_of(cell);
        self.acc.kinds[kind].allocated += 1;
        let site = match (self.next_ctor.take(), frame) {
            (Some(code), _) => self.site(&code, CTOR_PC),
            (None, Some(f)) => self.site(&f.code, f.pc.saturating_sub(1) as u32),
            (None, None) => SITE_NO_FRAME,
        };
        self.acc.sites[site as usize].by[group_of(kind)] += 1;
        let i = index as usize;
        if self.cells.len() <= i {
            self.cells.resize(i + 1, CellInfo::default());
        }
        self.cells[i] = CellInfo {
            site,
            ..CellInfo::default()
        };
    }

    /// A collection (`minor` or full) decides about `cell`: see
    /// [`oxide_js_gc::Collection::census`].
    pub(crate) fn decide(
        &mut self,
        shapes: &Shapes,
        h: Handle,
        cell: &Cell,
        old: bool,
        marked: bool,
        minor: bool,
    ) {
        if old && marked {
            return;
        }
        let i = h.index() as usize;
        if self.cells.len() <= i {
            self.cells.resize(i + 1, CellInfo::default());
        }
        let info = self.cells[i];
        let kind = kind_of(cell);
        if old {
            self.acc.kinds[kind].old_died += 1;
            self.acc.final_state(shapes, cell, info, Fate::OldDead);
            return;
        }
        let k = &mut self.acc.kinds[kind];
        k.buffer_bytes += buffer_bytes(cell);
        if marked {
            if minor {
                k.promoted_minor += 1;
            } else {
                k.promoted_full += 1;
            }
            if let Cell::Object(o) = cell
                && matches!(o.kind, ObjectKind::Ordinary)
            {
                let s = o.props.summary(shapes);
                let c = &mut self.cells[i];
                c.promo_shape = s.shape.unwrap_or(DICT_SHAPE);
                c.promo_slots = u16::try_from(s.named).unwrap_or(u16::MAX);
                c.flags = TRACKED
                    | if is_compact(o, &s) {
                        COMPACT_AT_PROMOTION
                    } else {
                        0
                    };
                if let Some(site) = self.acc.sites.get_mut(info.site as usize) {
                    site.plain_promoted += 1;
                }
            }
        } else {
            if minor {
                k.died_minor += 1;
            } else {
                k.died_full += 1;
            }
            if kind == PLAIN
                && let Some(site) = self.acc.sites.get_mut(info.site as usize)
            {
                site.plain_died_young += 1;
            }
            self.acc.final_state(shapes, cell, info, Fate::YoungDead);
        }
    }

    /// Records the pause of a collection.
    pub(crate) fn pause(&mut self, trigger: Trigger, kind: CollectionKind, ns: u64) {
        self.acc.pauses[trigger as usize][phase(kind)].add(ns);
    }

    /// Records the marking and sweeping time of a collection.
    pub(crate) fn phases(&mut self, kind: CollectionKind, mark_ns: u64, sweep_ns: u64) {
        self.acc.mark_ns[phase(kind)] += mark_ns;
        self.acc.sweep_ns[phase(kind)] += sweep_ns;
    }

    /// Records a sweep of the primitive table alone.
    pub(crate) fn table_sweep(&mut self, ns: u64, by_bytes: bool) {
        self.acc.table_sweeps.add(ns);
        self.acc.table_sweeps_by_bytes += u64::from(by_bytes);
    }

    /// The report (see the module docs): the counters plus the final
    /// states of the cells that are alive now.
    fn report(
        &self,
        heap: &Heap<Cell>,
        shapes: &Shapes,
        bufs: &Bufs,
        prims: &Prims,
        pauses: GcPauseStats,
    ) -> String {
        let mut a = self.acc.clone();
        for (h, cell) in heap.cells() {
            let info = self
                .cells
                .get(h.index() as usize)
                .copied()
                .unwrap_or_default();
            let old = heap.is_old(h);
            let kind = kind_of(cell);
            if !old {
                a.kinds[kind].never_collected += 1;
                a.kinds[kind].buffer_bytes += buffer_bytes(cell);
            }
            if let Cell::Object(o) = cell {
                let n = o.props.summary(shapes).accessors;
                if n > 0 {
                    a.live_accessors[kind].0 += 1;
                    a.live_accessors[kind].1 += u64::from(n);
                }
            }
            a.final_state(
                shapes,
                cell,
                info,
                if old { Fate::LiveOld } else { Fate::LiveYoung },
            );
        }

        let ms = |ns: u64| ns as f64 / 1e6;
        let stats = heap.stats();
        let mut out = String::with_capacity(8192);
        let _ = write!(
            out,
            "{{\"vm\":{},\"pid\":{},\"cell_bytes\":{},\"generational\":{},\"live_cells\":{},\"table_slots\":{},\"table_end\":{},\"table_peak\":{},\"table_trims\":{},\"slots_released\":{},\"table_free_page_bytes\":{}",
            self.id,
            std::process::id(),
            heap.raw_layout().map_or(0, |l| l.stride),
            heap.generational(),
            stats.live,
            heap.slot_count(),
            heap.occupied_end(),
            stats.slots_peak,
            stats.table_trims,
            stats.slots_released,
            heap.free_page_bytes(4096)
        );

        // Collections.
        out.push_str(",\"collections\":{");
        for (i, (name, p)) in [("minor", pauses.minor), ("full", pauses.full)]
            .into_iter()
            .enumerate()
        {
            let _ = write!(
                out,
                "\"{name}\":{{\"count\":{},\"ms\":{:.3},\"max_ms\":{:.3},\"mark_ms\":{:.3},\"sweep_ms\":{:.3}}},",
                p.count,
                ms(p.total_ns),
                ms(p.max_ns),
                ms(a.mark_ns[i]),
                ms(a.sweep_ns[i])
            );
        }
        out.push_str("\"triggers\":{");
        for (t, name) in TRIGGER_NAMES.iter().enumerate() {
            if t > 0 {
                out.push(',');
            }
            let [minor, full] = a.pauses[t];
            let _ = write!(
                out,
                "\"{name}\":{{\"minor\":{},\"minor_ms\":{:.3},\"minor_max_ms\":{:.3},\"full\":{},\"full_ms\":{:.3},\"full_max_ms\":{:.3}}}",
                minor.count,
                ms(minor.total_ns),
                ms(minor.max_ns),
                full.count,
                ms(full.total_ns),
                ms(full.max_ns)
            );
        }
        let _ = write!(
            out,
            "}},\"table_sweeps\":{{\"count\":{},\"by_string_bytes\":{},\"ms\":{:.3},\"max_ms\":{:.3}}}}}",
            a.table_sweeps.count,
            a.table_sweeps_by_bytes,
            ms(a.table_sweeps.total_ns),
            ms(a.table_sweeps.max_ns)
        );

        // Cells by kind.
        out.push_str(",\"kinds\":{");
        for (i, name) in KIND_NAMES.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let k = a.kinds[i];
            let _ = write!(
                out,
                "\"{name}\":{{\"allocated\":{},\"died_minor\":{},\"died_full\":{},\"promoted_minor\":{},\"promoted_full\":{},\"old_died\":{},\"never_collected\":{},\"buffer_bytes\":{},\"live_with_accessors\":{},\"live_accessors\":{}}}",
                k.allocated,
                k.died_minor,
                k.died_full,
                k.promoted_minor,
                k.promoted_full,
                k.old_died,
                k.never_collected,
                k.buffer_bytes,
                a.live_accessors[i].0,
                a.live_accessors[i].1
            );
        }
        out.push('}');

        // Ordinary objects.
        let p = &a.plain;
        out.push_str(",\"plain\":{");
        for (i, name) in FATE_NAMES.iter().enumerate() {
            let _ = write!(
                out,
                "\"{name}\":{},\"{name}_compact\":{},",
                p.total[i], p.compact[i]
            );
        }
        out.push_str("\"slots\":");
        array(&mut out, &p.slots);
        out.push_str(",\"compact_slots\":");
        array(&mut out, &p.compact_slots);
        out.push_str(",\"old_slots\":");
        array(&mut out, &p.old_slots);
        let _ = write!(
            out,
            ",\"dict\":{},\"accessor\":{},\"elements\":{},\"non_extensible\":{},\"privates\":{},\"html_dda\":{},\"too_large\":{}",
            p.dict, p.accessor, p.elements, p.non_extensible, p.privates, p.html_dda, p.too_large
        );
        let _ = write!(
            out,
            ",\"slot_buffers\":{},\"slot_buffer_bytes\":{},\"element_bytes\":{}",
            p.slot_buffers, p.slot_buffer_bytes, p.element_bytes
        );
        let _ = write!(
            out,
            ",\"promoted_known\":{},\"shape_changed_after_promotion\":{},\"slots_grew_after_promotion\":{},\"left_compact_after_promotion\":{}",
            p.promoted, p.shape_changed, p.slots_grew, p.left_compact
        );
        let _ = write!(
            out,
            ",\"sized\":{},\"sized_before_site_was\":{},\"overflowed\":{},\"slack_slots\":{},\"compact_bytes\":{}}}",
            p.sized, p.sized_early, p.overflowed, p.slack_slots, p.compact_bytes
        );

        // Arrays and environments.
        out.push_str(",\"arrays\":{\"elements\":");
        array(&mut out, &a.arrays.elements);
        let _ = write!(
            out,
            ",\"total\":{},\"sparse\":{},\"with_named\":{},\"element_bytes\":{}}}",
            a.arrays.total, a.arrays.sparse, a.arrays.named, a.arrays.element_bytes
        );
        out.push_str(",\"environments\":{\"slots\":");
        array(&mut out, &a.envs.slots);
        let _ = write!(
            out,
            ",\"total\":{},\"dynamic\":{}}}",
            a.envs.total, a.envs.dynamic
        );

        // The primitive table.
        if let Some(s) = prims.stats() {
            let _ = write!(
                out,
                ",\"prims\":{{\"strings\":{},\"string_bytes\":{},\"symbols\":{},\"bigints\":{}",
                s.entered[0], s.entered_bytes, s.entered[1], s.entered[2]
            );
            for (name, f) in ["table_sweeps", "minor", "full"].iter().zip(s.freed) {
                let _ = write!(
                    out,
                    ",\"freed_by_{name}\":{},\"freed_bytes_by_{name}\":{}",
                    f.0, f.1
                );
            }
            out.push('}');
        }

        // The buffer pools.
        out.push_str(",\"pools\":{");
        let pools: [(&str, PoolStats); 3] = [
            ("slots", bufs.slots.stats()),
            ("values", bufs.values.stats()),
            ("raws", bufs.raws.stats()),
        ];
        for (i, (name, s)) in pools.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "\"{name}\":{{\"demand_bytes\":{},\"fresh\":{},\"fresh_bytes\":{},\"oversize\":{},\"oversize_bytes\":{},\"dropped\":{},\"dropped_bytes\":{}}}",
                s.demand_bytes,
                s.fresh.0,
                s.fresh.1,
                s.oversize.0,
                s.oversize.1,
                s.dropped.0,
                s.dropped.1
            );
        }
        out.push('}');

        // Allocation sites.
        let mut order: Vec<usize> = (0..a.sites.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(a.sites[i].by.iter().sum::<u64>()));
        let _ = write!(out, ",\"site_count\":{},\"sites\":[", a.sites.len());
        let mut first = true;
        for &i in order.iter().take(REPORT_SITES) {
            let site = &a.sites[i];
            let total: u64 = site.by.iter().sum();
            if total == 0 {
                break;
            }
            if !first {
                out.push(',');
            }
            first = false;
            let (name, line, column, insn) = match &site.code {
                None if i == SITE_OTHER as usize => {
                    ("(other sites)".to_string(), 0, 0, String::new())
                }
                None => ("(no frame)".to_string(), 0, 0, String::new()),
                Some(code) if site.pc == CTOR_PC => {
                    let (l, c) = code.line_col(code.span.0);
                    (code.name.to_rust_string(), l, c, "(receiver)".to_string())
                }
                Some(code) => {
                    let (l, c) = code.line_col(code.position_at(site.pc as usize));
                    let insn = code
                        .insns
                        .get(site.pc as usize)
                        .map_or(String::new(), |i| format!("{i:?}"));
                    (code.name.to_rust_string(), l, c, insn)
                }
            };
            let _ = write!(
                out,
                "{{\"function\":\"{}\",\"line\":{line},\"column\":{column},\"insn\":\"{}\",\"allocated\":{total}",
                escape(&name),
                escape(&insn)
            );
            for (g, name) in GROUP_NAMES.iter().enumerate() {
                let _ = write!(out, ",\"{name}\":{}", site.by[g]);
            }
            let _ = write!(
                out,
                ",\"plain_sized\":{},\"plain_max_slots\":{},\"plain_overflowed\":{},\"plain_died_young\":{},\"plain_promoted\":{}}}",
                site.seen,
                site.max_slots,
                site.overflowed,
                site.plain_died_young,
                site.plain_promoted
            );
        }
        out.push_str("]}");
        out
    }
}

fn phase(kind: CollectionKind) -> usize {
    match kind {
        CollectionKind::Minor => 0,
        CollectionKind::Full => 1,
    }
}

fn array(out: &mut String, values: &[u64]) {
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v}");
    }
    out.push(']');
}

/// `s` as the contents of a JSON string.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

impl Vm {
    /// Switches the allocation and collection counters on or off (on if
    /// the environment variable `OXJS_GC_STATS` is `2`): allocations by
    /// kind and by site, the final states of ordinary objects, arrays and
    /// environments, what survives its first collection, what triggered
    /// each collection, and the traffic of the primitive table and of the
    /// buffer pools. Switching them on (again) starts from zero. They slow
    /// allocation down; see [`Vm::gc_counters_json`].
    pub fn set_gc_counters(&mut self, on: bool) {
        self.gc_counters = on.then(GcCounters::boxed);
        self.shapes.prims.set_stats(on);
    }

    /// The counters of [`Vm::set_gc_counters`] as a JSON object, with the
    /// cells that are alive now counted in their present state (`None`
    /// while the counters are off). With `OXJS_GC_STATS=2` a VM prints it
    /// to stderr when dropped, as one line `oxjs-gc-counters {json}`.
    pub fn gc_counters_json(&self) -> Option<String> {
        let c = self.gc_counters.as_deref()?;
        Some(c.report(
            &self.heap,
            &self.shapes,
            &self.shapes.bufs,
            &self.shapes.prims,
            self.gc_pauses,
        ))
    }

    /// Counts the allocation of the cell `h` (the counters are on).
    #[cold]
    #[inline(never)]
    pub(crate) fn count_alloc(&mut self, h: Handle) {
        let Vm {
            heap,
            frames,
            gc_counters,
            ..
        } = self;
        if let (Some(c), Some(cell)) = (gc_counters.as_deref_mut(), heap.try_get(h)) {
            c.allocated(h.index(), cell, frames.last());
        }
    }

    /// The next allocation is the receiver of constructor `ctor` (the
    /// counters are on): it is counted at the constructor, not at the
    /// `new` expression.
    #[cold]
    #[inline(never)]
    pub(crate) fn count_receiver_of(&mut self, ctor: ObjRef) {
        let code = match self.try_obj(ctor).as_deref().map(|o| &o.kind) {
            Some(ObjectKind::Function(f)) => Some(f.code.clone()),
            _ => None,
        };
        if let Some(c) = &mut self.gc_counters {
            c.next_ctor = code;
        }
    }

    /// What triggers the collection the safepoint is about to run, given
    /// what the heap asked for (`None`: the primitive table asked).
    pub(crate) fn gc_trigger(&self, heap_due: Option<CollectionKind>) -> Trigger {
        if self.heap.stress() {
            Trigger::Stress
        } else if self.shapes.prims.full_due() {
            Trigger::PrimOld
        } else {
            match heap_due {
                None => Trigger::PrimEscaped,
                Some(CollectionKind::Full) if !self.heap.generational() => Trigger::Cells,
                Some(CollectionKind::Full) if self.heap.full_pacing() => Trigger::Pacing,
                Some(CollectionKind::Full) => Trigger::OldCells,
                Some(CollectionKind::Minor) => Trigger::Cells,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;

    #[test]
    fn counts_allocations_and_fates() {
        let mut vm = Vm::default();
        vm.set_gc_counters(true);
        let mark = vm.root_stack_mark();
        let mut kept = Vec::new();
        for i in 0..10 {
            let o = vm.alloc(JsObject::new(None, ObjectKind::Ordinary));
            if i < 3 {
                kept.push(vm.persistent.add(Value::Object(o)));
            }
        }
        vm.truncate_roots(mark);
        vm.collect_garbage_of(CollectionKind::Minor);
        {
            let c = vm.gc_counters.as_deref().expect("counters");
            let k = c.acc.kinds[PLAIN];
            assert_eq!((k.allocated, k.died_minor, k.promoted_minor), (10, 7, 3));
            assert_eq!(c.acc.plain.total[Fate::YoungDead as usize], 7);
            assert_eq!(c.acc.plain.compact[Fate::YoungDead as usize], 7);
            assert_eq!(c.acc.plain.slots[0], 7);
            assert_eq!(c.acc.pauses[Trigger::Explicit as usize][0].count, 1);
            assert_eq!(c.acc.sites[SITE_NO_FRAME as usize].by[0], 10);
        }
        // A young object that the report finds alive.
        let young = vm.alloc(JsObject::new(None, ObjectKind::Ordinary));
        let json = vm.gc_counters_json().expect("report");
        assert!(json.starts_with('{') && json.ends_with('}'), "{json}");
        assert!(
            json.contains("\"plain\":{\"allocated\":11,\"died_minor\":7,"),
            "{json}"
        );
        assert!(
            json.contains("\"live_old\":3,\"live_old_compact\":3,"),
            "{json}"
        );
        assert!(
            json.contains("\"live_young\":1,\"live_young_compact\":1,"),
            "{json}"
        );
        assert!(vm.is_live_object(young));
        vm.truncate_roots(mark);
        for id in kept {
            vm.persistent.remove(id);
        }
        vm.collect_garbage();
        let c = vm.gc_counters.as_deref().expect("counters");
        let k = c.acc.kinds[PLAIN];
        assert_eq!((k.old_died, k.died_full, k.promoted_full), (3, 1, 0));
        assert_eq!(c.acc.plain.promoted, 3);
        assert_eq!(c.acc.plain.shape_changed, 0);
        assert_eq!(c.acc.plain.sized, 11);
        assert_eq!(c.acc.plain.overflowed, 0);
        // Off: nothing is kept.
        vm.set_gc_counters(false);
        assert!(vm.gc_counters_json().is_none());
    }

    #[test]
    fn sites_are_sized_from_what_they_produce() {
        let mut c = GcCounters::boxed();
        // Eight objects with three properties size the site at the class
        // of four slots; a ninth with five overflows it and raises it.
        for _ in 0..SIZED_AFTER {
            c.acc.size(SITE_NO_FRAME, 3);
        }
        assert_eq!(c.acc.plain.sized_early, SIZED_AFTER);
        c.acc.size(SITE_NO_FRAME, 4);
        assert_eq!(c.acc.plain.overflowed, 0);
        c.acc.size(SITE_NO_FRAME, 5);
        assert_eq!(c.acc.plain.overflowed, 1);
        c.acc.size(SITE_NO_FRAME, 6);
        assert_eq!(c.acc.plain.overflowed, 1);
        assert_eq!(class_cap(0), 2);
        assert_eq!(class_cap(11), 14);
        assert_eq!(class_cap(30), 30);
    }
}
