//! Display items of in-flow content kept between paints.
//!
//! What a stacking context paints in the flow (the backgrounds of its
//! blocks, its floats, its lines: [`Phase`]) is painted list by list of
//! the fragment tree, and those lists are shared with the previous tree
//! where nothing changed ([`FragmentList::ptr_eq`]). So the painter
//! remembers, per phase:
//!
//! * for some lists, every item their fragments painted ([`Kept::List`]);
//! * for some *runs* of consecutive fragments of a list, one display list
//!   ([`Kept::Run`], see [`rustomium_gfx::DisplayList::fold_run`]) that
//!   stands for their items. The fragments of a run are compared one by
//!   one, so a run is found again in a list that changed beside it;
//! * likewise for runs of consecutive layers of a stacking context
//!   ([`Of::Layers`]), which may hold the runs in them.
//!
//! Runs of fragments do not nest and hold some tens of items each; a list is
//! remembered when it holds runs, or took some work to paint nothing much.
//! A page painted again after a small change then walks from the root to
//! the change, takes the runs beside that path as they are, and what
//! compares the display lists of two frames compares pointers.
//!
//! What the items depend on besides the fragments is their position
//! (compared), and what the providers answered (asked again, see
//! [`crate::cache::Dep`]). Nothing is kept of fragments that painted what
//! cannot be asked again, or while text is highlighted.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::Arc;

use rustomium_gfx::{DisplayItem, DisplayList};
use rustomium_layout::{BoxFragment, Fragment, FragmentList, Point, Rect};

use crate::cache::{Dep, Recorder, same_box};
use crate::{Clip, Layer};

/// The part of the painting order a list is painted in (CSS 2 appendix E).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Phase {
    Backgrounds,
    Floats,
    Inlines,
    /// The content of a line or an inline box.
    Line,
    /// Layers of a stacking context.
    Layers,
}

/// Items after which a run ends.
pub(crate) const RUN_ITEMS: usize = 32;
/// Fewest items worth a run (when what follows ends it).
pub(crate) const MIN_RUN_ITEMS: usize = 8;
/// Fragments painted after which a list is remembered even without runs.
pub(crate) const LIST_WORK: usize = 32;
/// Entries kept in a paint after which it is decided whether it keeps more
/// (see [`Flow::keeps`]).
const SAMPLE: usize = 32;
/// Paints between two sweeps of what is not used any more.
const SWEEP_EVERY: u64 = 32;

#[derive(Default)]
pub(crate) struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    fn write_u8(&mut self, v: u8) {
        self.write_u64(u64::from(v));
    }
    fn write_u32(&mut self, v: u32) {
        self.write_u64(u64::from(v));
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 ^= self.0 >> 32;
    }
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
    fn write_isize(&mut self, v: isize) {
        self.write_u64(v as u64);
    }
}

/// A [`Kept`]'s key (a hash: what it is for is compared as well).
pub(crate) type Key = u64;

/// (Keys are hashes already.)
#[derive(Default)]
pub(crate) struct SameHasher(u64);

impl Hasher for SameHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        debug_assert!(false, "keys are u64");
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

fn list_key(phase: Phase, list: &FragmentList) -> Key {
    let mut h = KeyHasher::default();
    (phase, 0u8, list.address()).hash(&mut h);
    h.finish()
}

fn run_key(phase: Phase, first: &Fragment) -> Key {
    let (list, style) = match first {
        Fragment::Box(b) => return box_key(phase, b),
        Fragment::Line(l) => (l.children.address(), 0),
        Fragment::Text(t) => (0, Arc::as_ptr(&t.style).addr()),
    };
    fragment_key(phase, list, style, first.rect())
}

fn box_key(phase: Phase, b: &BoxFragment) -> Key {
    let style = Arc::as_ptr(&b.style).addr();
    fragment_key(phase, b.children.address(), style, b.rect)
}

fn fragment_key(phase: Phase, list: usize, style: usize, r: Rect) -> Key {
    let mut h = KeyHasher::default();
    (phase, 1u8, list, style, r.x.to_bits(), r.y.to_bits()).hash(&mut h);
    h.finish()
}

fn same_placed_box(a: &BoxFragment, b: &BoxFragment) -> bool {
    a.node == b.node
        && a.pseudo == b.pseudo
        && a.rect == b.rect
        && a.transform == b.transform
        && a.sticky == b.sticky
        && (Arc::ptr_eq(&a.style, &b.style) || *a.style == *b.style)
        && same_box(a, b)
}

/// Whether two fragments paint the same at the same place.
fn same_fragment(a: &Fragment, b: &Fragment) -> bool {
    match (a, b) {
        (Fragment::Box(a), Fragment::Box(b)) => same_placed_box(a, b),
        (Fragment::Line(a), Fragment::Line(b)) => {
            a.rect == b.rect && FragmentList::ptr_eq(&a.children, &b.children)
        }
        (Fragment::Text(a), Fragment::Text(b)) => {
            a.node == b.node
                && a.pseudo == b.pseudo
                && a.rect == b.rect
                && a.baseline == b.baseline
                && a.metrics == b.metrics
                && a.text == b.text
                && (Arc::ptr_eq(&a.style, &b.style) || *a.style == *b.style)
                && a.decorations == b.decorations
                && a.runs == b.runs
                && a.offsets == b.offsets
        }
        _ => false,
    }
}

enum Of {
    /// Every fragment of a list. (Holding it keeps it as it is: lists are
    /// copy-on-write.)
    List(FragmentList),
    /// Consecutive fragments.
    Run(Box<[Fragment]>),
    /// Consecutive layers.
    Layers(Box<[KeptLayer]>),
}

/// A layer as it was painted.
struct KeptLayer {
    frag: BoxFragment,
    origin: Point,
    clip: Clip,
    real: bool,
}

struct Kept {
    phase: Phase,
    of: Of,
    /// The absolute origin of the list.
    origin: Point,
    /// What the fragments paint (for a run: one [`DisplayItem::List`]).
    items: Arc<[DisplayItem]>,
    /// Whether runs are among the items.
    runs: bool,
    deps: Arc<[Dep]>,
    /// What was kept or used inside.
    inside: Box<[Key]>,
    /// The entries it stands for: itself and all inside.
    entries: usize,
}

/// Items kept for reuse.
pub(crate) struct Hit {
    pub(crate) items: Arc<[DisplayItem]>,
    /// Whether runs are among them.
    pub(crate) runs: bool,
    /// The fragments of the list they stand for.
    pub(crate) fragments: usize,
    pub(crate) key: Key,
}

/// See the module documentation.
#[derive(Default)]
pub(crate) struct Flow {
    kept: HashMap<Key, Kept, BuildHasherDefault<SameHasher>>,
    /// The last paint that swept, and what it left.
    swept: (u64, usize),
    /// Entries this paint used, and those it kept.
    used: std::cell::Cell<usize>,
    made: usize,
    /// Whether this paint stopped keeping.
    stopped: bool,
    /// Whether anything was kept before this paint.
    warm: bool,
}

impl Flow {
    pub(crate) fn clear(&mut self) {
        self.kept.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.kept.len()
    }

    /// Starts a paint.
    pub(crate) fn begin(&mut self) {
        self.used.set(0);
        self.made = 0;
        self.stopped = false;
        self.warm = !self.kept.is_empty();
    }

    /// Whether this paint keeps what it paints. One that finds next to
    /// nothing of what was kept (all the page changed: its text color)
    /// stops after [`SAMPLE`] entries, as the next may well change all
    /// again. If that one finds those entries, it keeps the rest.
    pub(crate) fn keeps(&mut self) -> bool {
        if self.warm && self.made == SAMPLE && self.used.get() < SAMPLE / 2 {
            self.stopped = true;
        }
        !self.stopped
    }

    fn insert(&mut self, key: Key, mut kept: Kept) {
        let inside = kept.inside.iter().filter_map(|k| self.kept.get(k));
        kept.entries = 1 + inside.map(|k| k.entries).sum::<usize>();
        self.made += 1;
        self.kept.insert(key, kept);
    }

    fn reuse(&self, k: &Kept, key: Key, fragments: usize, rec: &Recorder<'_>) -> Option<Hit> {
        if !k.deps.iter().all(|d| rec.holds(d)) {
            return None;
        }
        if !k.deps.is_empty() {
            // (They count for what encloses it as well.)
            rec.log.borrow_mut().push(Dep::All(k.deps.clone()));
        }
        self.used.set(self.used.get() + k.entries);
        Some(Hit {
            items: k.items.clone(),
            runs: k.runs,
            fragments,
            key,
        })
    }

    /// What painting `list` at `origin` in `phase` gives, if kept.
    pub(crate) fn list(
        &self,
        phase: Phase,
        list: &FragmentList,
        origin: Point,
        rec: &Recorder<'_>,
    ) -> Option<Hit> {
        let key = list_key(phase, list);
        let k = self.kept.get(&key)?;
        let same = k.phase == phase
            && k.origin == origin
            && matches!(&k.of, Of::List(l) if FragmentList::ptr_eq(l, list));
        same.then(|| self.reuse(k, key, list.len(), rec))?
    }

    /// The run kept that starts at the first of `rest` (fragments of a
    /// list at `origin`), if the fragments are still those.
    pub(crate) fn run(
        &self,
        phase: Phase,
        rest: &[Fragment],
        origin: Point,
        rec: &Recorder<'_>,
    ) -> Option<Hit> {
        let key = run_key(phase, rest.first()?);
        let k = self.kept.get(&key)?;
        let Of::Run(of) = &k.of else { return None };
        let same = k.phase == phase
            && k.origin == origin
            && of.len() <= rest.len()
            && of.iter().zip(rest).all(|(a, b)| same_fragment(a, b));
        same.then(|| self.reuse(k, key, of.len(), rec))?
    }

    /// What is kept of painting the first of `rest`, the next layers of a
    /// context (`fragments` of the result: how many of them).
    pub(crate) fn layers(&self, rest: &[&Layer<'_>], rec: &Recorder<'_>) -> Option<Hit> {
        let key = box_key(Phase::Layers, rest.first()?.frag);
        let k = self.kept.get(&key)?;
        let Of::Layers(of) = &k.of else { return None };
        let same = of.len() <= rest.len()
            && of.iter().zip(rest).all(|(a, b)| {
                a.origin == b.origin
                    && a.clip == b.clip
                    && a.real == b.real
                    && same_placed_box(&a.frag, b.frag)
            });
        same.then(|| self.reuse(k, key, of.len(), rec))?
    }

    /// Keeps what `layers` painted; returns the key.
    pub(crate) fn keep_layers(
        &mut self,
        layers: &[&Layer<'_>],
        items: &[DisplayItem],
        runs: bool,
        deps: &[Dep],
        inside: &[Key],
    ) -> Option<Key> {
        let key = box_key(Phase::Layers, layers.first()?.frag);
        let of = layers.iter().map(|l| KeptLayer {
            frag: l.frag.clone(),
            origin: l.origin,
            clip: l.clip.clone(),
            real: l.real,
        });
        self.insert(
            key,
            Kept {
                phase: Phase::Layers,
                of: Of::Layers(of.collect()),
                origin: Point::ZERO,
                items: items.into(),
                runs,
                deps: deps.into(),
                inside: inside.into(),
                entries: 0,
            },
        );
        Some(key)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn keep_list(
        &mut self,
        phase: Phase,
        list: &FragmentList,
        origin: Point,
        items: &[DisplayItem],
        runs: bool,
        deps: &[Dep],
        inside: &[Key],
    ) -> Key {
        let key = list_key(phase, list);
        self.insert(
            key,
            Kept {
                phase,
                of: Of::List(list.clone()),
                origin,
                items: items.into(),
                runs,
                deps: deps.into(),
                inside: inside.into(),
                entries: 0,
            },
        );
        key
    }

    pub(crate) fn keep_run(
        &mut self,
        phase: Phase,
        of: &[Fragment],
        origin: Point,
        run: Arc<DisplayList>,
        deps: &[Dep],
        inside: &[Key],
    ) -> Option<Key> {
        let key = run_key(phase, of.first()?);
        self.insert(
            key,
            Kept {
                phase,
                of: Of::Run(of.into()),
                origin,
                items: Arc::new([DisplayItem::List(run)]),
                runs: true,
                deps: deps.into(),
                inside: inside.into(),
                entries: 0,
            },
        );
        Some(key)
    }

    /// After paint number `generation`, which used `used` (outermost
    /// ones only): drops, from time to time, what is not among those nor
    /// inside them.
    pub(crate) fn end(&mut self, generation: u64, used: &[Key]) {
        // (Sooner when every paint keeps much: a layout that changes all.)
        let (last, left) = self.swept;
        if generation < last + SWEEP_EVERY && self.kept.len() <= 2 * left + 64 {
            return;
        }
        let mut live: std::collections::HashSet<Key, BuildHasherDefault<SameHasher>> =
            Default::default();
        let mut todo = used.to_vec();
        while let Some(key) = todo.pop() {
            if live.insert(key)
                && let Some(k) = self.kept.get(&key)
            {
                todo.extend_from_slice(&k.inside);
            }
        }
        self.kept.retain(|key, _| live.contains(key));
        self.swept = (generation, self.kept.len());
    }
}
