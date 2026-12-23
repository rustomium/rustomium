//! Display items of stacking contexts kept between paints (display-list
//! reuse, stage 1: see `docs/design-motionmark.md`).
//!
//! A real stacking context (a transformed, translucent, masked, fixed,
//! sticky or `z-index` box; not the root, not one with a `filter`) paints
//! its content — its own background and borders, its descendants, its
//! child stacking contexts — between the effects its parent emits around
//! it (clip from above, fixed / sticky groups, transform, `clip`, opacity,
//! mask). [`PaintCache`] keeps those content items by the context's node,
//! with what decided them:
//!
//! * the context's fragment: its child fragment list by identity (lists
//!   are copy-on-write and copied on the paths to what a relayout, a style
//!   patch or a move of fixed boxes changes; the entry holds the list, so
//!   it is shared and a change below it cannot happen in place: the same
//!   list means the same subtree, styles included), its size, edges,
//!   flags, scroll offset and slots, and its style apart from the effects
//!   painted outside the content (`transform`, `opacity`, `z-index`);
//! * its absolute position (content is painted in document coordinates)
//!   and, if something painted depends on it, the viewport (fixed
//!   backgrounds, sticky and fixed descendants);
//! * every answer of the image and widget providers the content asked
//!   for (images by pixel identity, video state, text highlights), asked
//!   again before reuse. Contexts whose painting asked for something that
//!   cannot be asked again (form widgets and frames, filters) are not kept.
//!
//! A context that painted or reused absolutely positioned boxes of other
//! contexts (slots of boxes whose fragments are elsewhere) is not kept, nor
//! is anything while the top layer is in use.
//!
//! A reused context's items are copied into the parent's list, so the
//! list is exactly what painting without the cache gives (the nested
//! `DisplayItem::List` of the design would change how the encoder bounds
//! layers and how deep it draws; that comes with keyed lists in the
//! transfer). A context whose content changes at every paint, or that
//! paints fewer than 8 items (checking that it paints the same costs
//! about what painting it does), is not kept for a while.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use rustomium_dom::NodeId;
use rustomium_gfx::{DisplayItem, DisplayList, Image};
use rustomium_layout::{BoxFragment, Fragment, FragmentList, FragmentTree, LegendGap, Point, Rect};
use rustomium_style::computed::ComputedValues;

use crate::compositing::KeptBackdrop;
use crate::flow::{self, Flow};
use crate::{ImageProvider, TextHighlight, VideoPaint, WidgetPainter};

/// A context's key: its node and pseudo-element.
pub(crate) type ContextKey = (NodeId, Option<rustomium_layout::PseudoElement>);

/// Consecutive changed paints after which a context is not kept for a
/// while.
const MAX_MISSES: u32 = 3;
/// Paints a context that keeps changing (or is small) is not kept.
const BACKOFF: u64 = 16;
/// Fewest content items worth keeping (a MotionMark tile or leaf paints
/// one or two).
const MIN_ITEMS: usize = 8;

/// Display items of stacking contexts kept between paints of one document
/// (see the module documentation).
pub struct PaintCache {
    entries: HashMap<ContextKey, Entry, std::hash::BuildHasherDefault<rustomium_dom::NodeIdHasher>>,
    /// The paint being made (entries not used in it are dropped after it).
    generation: u64,
    pub(crate) stats: PaintCacheStats,
    /// Contexts painting fewer items are not kept.
    min_items: usize,
    /// The device scale of the last paint (box edges are snapped to
    /// it, so kept items are for that scale only).
    scale: f32,
    /// Whether text was highlighted in the last paint, or backgrounds
    /// left out.
    mode: (bool, bool),
    /// In-flow content.
    pub(crate) flow: Flow,
    /// Filtered backdrops.
    backdrops: HashMap<ContextKey, KeptBackdrop>,
    /// Layers painted by the last paint: where, and in how many paints in
    /// a row each was somewhere else than before.
    moves: HashMap<ContextKey, (u64, Point, u32)>,
}

impl std::fmt::Debug for PaintCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaintCache")
            .field("entries", &self.entries.len())
            .field("stats", &self.stats)
            .finish()
    }
}

/// Counters of a [`PaintCache`] (since it was made).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PaintCacheStats {
    /// Contexts whose kept items were reused (alone, or as a layer of the
    /// context around them).
    pub hits: u64,
    /// Contexts painted (and kept).
    pub misses: u64,
    /// Contexts painted and not kept (they asked for what cannot be asked
    /// again, used other contexts' slots, or keep changing).
    pub not_kept: u64,
    /// Display items copied from kept contexts.
    pub items_reused: u64,
}

struct Entry {
    /// The context's fragment when its items were painted.
    frag: BoxFragment,
    /// Its absolute border box.
    abs: Rect,
    /// What the providers answered.
    deps: Vec<Dep>,
    /// The content items (`None`: not kept, see `retry`).
    items: Option<Arc<[DisplayItem]>>,
    /// Consecutive paints where it changed.
    misses: u32,
    /// Not kept before this paint.
    retry: u64,
    /// The last paint that used it.
    used: u64,
    /// The in-flow content kept or used inside.
    inside: Box<[flow::Key]>,
}

/// One answer of a provider that painting used.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Dep {
    Image(NodeId, Option<u64>),
    CssImage(Box<str>, Option<u64>),
    CssImageSized(Box<str>, u32, u32, Option<u64>),
    Vector(NodeId, u32, u32, Option<usize>),
    Video(NodeId, Option<VideoPaint>),
    Highlights(NodeId, Vec<TextHighlight>),
    /// The viewport was painted into (fixed backgrounds), or fixed or
    /// sticky boxes were placed in it.
    Viewport(Rect),
    /// Whether a fixed box is placed in the viewport.
    ViewportFixed(NodeId, Option<rustomium_layout::PseudoElement>, bool),
    /// The gap a fieldset's legend leaves in its border.
    Legend(NodeId, Option<LegendGap>),
    /// All of these.
    All(Arc<[Dep]>),
    /// Something that cannot be asked again (a widget painted, a filter).
    Opaque,
}

fn image_id(i: Option<&Image>) -> Option<u64> {
    i.map(Image::id)
}

/// The providers painting uses, recording what they answer.
pub(crate) struct Recorder<'a> {
    pub(crate) images: Option<&'a dyn ImageProvider>,
    pub(crate) widgets: Option<&'a dyn WidgetPainter>,
    pub(crate) log: RefCell<Vec<Dep>>,
    pub(crate) viewport: Rect,
    pub(crate) legend_gaps: &'a HashMap<NodeId, LegendGap>,
    pub(crate) tree: &'a FragmentTree,
    /// Whether any text is highlighted (else it is not asked for).
    pub(crate) highlights: bool,
}

impl Recorder<'_> {
    pub(crate) fn note(&self, d: Dep) {
        self.log.borrow_mut().push(d);
    }

    /// Whether the providers still answer `d` as recorded.
    pub(crate) fn holds(&self, d: &Dep) -> bool {
        let images = self.images;
        match d {
            Dep::Image(n, id) => images.and_then(|p| p.image(*n)).map(|i| i.id()) == *id,
            Dep::CssImage(u, id) => images.and_then(|p| p.css_image(u)).map(|i| i.id()) == *id,
            Dep::CssImageSized(u, w, h, id) => {
                images
                    .and_then(|p| p.css_image_sized(u, f32::from_bits(*w), f32::from_bits(*h)))
                    .map(|i| i.id())
                    == *id
            }
            Dep::Vector(n, w, h, ptr) => {
                images
                    .and_then(|p| p.vector_image(*n, f32::from_bits(*w), f32::from_bits(*h)))
                    .map(|l| Arc::as_ptr(&l) as usize)
                    == *ptr
            }
            Dep::Video(n, v) => images.and_then(|p| p.video(*n)) == *v,
            Dep::Highlights(n, h) => {
                self.widgets
                    .map(|w| w.text_highlights(*n))
                    .unwrap_or_default()
                    == *h
            }
            Dep::Viewport(v) => *v == self.viewport,
            Dep::ViewportFixed(n, pseudo, fixed) => {
                let boxes = self.tree.root.children.iter().filter_map(|c| match c {
                    Fragment::Box(b) => Some(b),
                    _ => None,
                });
                let now = boxes.into_iter().any(|b| {
                    b.node == Some(*n) && b.pseudo == *pseudo && self.tree.is_viewport_fixed(b)
                });
                now == *fixed
            }
            Dep::Legend(n, gap) => self.legend_gaps.get(n) == gap.as_ref(),
            Dep::All(deps) => deps.iter().all(|d| self.holds(d)),
            Dep::Opaque => false,
        }
    }
}

impl ImageProvider for Recorder<'_> {
    fn image(&self, node: NodeId) -> Option<Image> {
        let r = self.images?.image(node);
        self.note(Dep::Image(node, image_id(r.as_ref())));
        r
    }

    fn css_image(&self, url: &str) -> Option<Image> {
        let r = self.images?.css_image(url);
        self.note(Dep::CssImage(url.into(), image_id(r.as_ref())));
        r
    }

    fn vector_image(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        let r = self.images?.vector_image(node, width, height);
        self.note(Dep::Vector(
            node,
            width.to_bits(),
            height.to_bits(),
            r.as_ref().map(|l| Arc::as_ptr(l) as usize),
        ));
        r
    }

    fn css_image_sized(&self, url: &str, width: f32, height: f32) -> Option<Image> {
        let r = self.images?.css_image_sized(url, width, height);
        self.note(Dep::CssImageSized(
            url.into(),
            width.to_bits(),
            height.to_bits(),
            image_id(r.as_ref()),
        ));
        r
    }

    fn video(&self, node: NodeId) -> Option<VideoPaint> {
        let r = self.images?.video(node);
        self.note(Dep::Video(node, r));
        r
    }

    fn filter(
        &self,
        node: NodeId,
        content: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<DisplayList> {
        self.note(Dep::Opaque);
        self.images?
            .filter(node, content, border_box, transform, viewport)
    }

    fn backdrop_filter(
        &self,
        node: NodeId,
        backdrop: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<DisplayList> {
        // (What is behind the box is not the context's to keep.)
        self.note(Dep::Opaque);
        self.images?
            .backdrop_filter(node, backdrop, border_box, transform, viewport)
    }
}

impl WidgetPainter for Recorder<'_> {
    fn paint_widget(
        &self,
        node: NodeId,
        style: &ComputedValues,
        border_box: rustomium_gfx::Rect,
        content_box: rustomium_gfx::Rect,
        list: &mut DisplayList,
    ) -> bool {
        let Some(w) = self.widgets else {
            return false;
        };
        let painted = w.paint_widget(node, style, border_box, content_box, list);
        if painted {
            self.note(Dep::Opaque);
        }
        painted
    }

    fn text_highlights(&self, node: NodeId) -> Vec<TextHighlight> {
        let Some(w) = self.widgets.filter(|_| self.highlights) else {
            return Vec::new();
        };
        let r = w.text_highlights(node);
        self.note(Dep::Highlights(node, r.clone()));
        r
    }

    fn has_highlights(&self) -> bool {
        self.highlights
    }
}

/// Whether two styles of a context paint the same content: the same, or
/// different only in what is painted around the content.
fn same_content_style(old: &Arc<ComputedValues>, new: &Arc<ComputedValues>) -> bool {
    if Arc::ptr_eq(old, new) {
        return true;
    }
    if old.opacity == new.opacity
        && Arc::ptr_eq(&old.transforms, &new.transforms)
        && old.z_index == new.z_index
    {
        return **old == **new;
    }
    let mut n = (**new).clone();
    n.opacity = old.opacity;
    n.transforms = old.transforms.clone();
    n.z_index = old.z_index;
    n == **old
}

/// Whether a context's fragment paints the same content as `old` did
/// (see the module documentation).
fn same_content(old: &BoxFragment, new: &BoxFragment) -> bool {
    same_box(old, new) && same_content_style(&old.style, &new.style)
}

/// [`same_content`] apart from the styles.
pub(crate) fn same_box(old: &BoxFragment, new: &BoxFragment) -> bool {
    FragmentList::ptr_eq(&old.children, &new.children)
        && old.kind == new.kind
        && old.rect.width == new.rect.width
        && old.rect.height == new.rect.height
        && old.border == new.border
        && old.padding == new.padding
        && old.is_float == new.is_float
        && old.is_abspos == new.is_abspos
        && old.is_atomic_inline == new.is_atomic_inline
        && old.background_propagated == new.background_propagated
        && old.is_flex_item == new.is_flex_item
        && old.is_grid_item == new.is_grid_item
        && old.borders_collapsed == new.borders_collapsed
        && old.collapsed_borders == new.collapsed_borders
        && old.scroll_offset == new.scroll_offset
        && old.abspos_slots == new.abspos_slots
        && old.in_slot == new.in_slot
}

impl Default for PaintCache {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            generation: 0,
            stats: PaintCacheStats::default(),
            min_items: MIN_ITEMS,
            scale: 1.0,
            mode: (false, false),
            flow: Flow::default(),
            backdrops: HashMap::new(),
            moves: HashMap::new(),
        }
    }
}

impl PaintCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache that keeps small contexts too (checks of the cache: reuse
    /// does not depend on size, and most contexts are small).
    pub fn keeping_small_contexts() -> Self {
        Self {
            min_items: 0,
            ..Self::default()
        }
    }

    /// The counters so far.
    pub fn stats(&self) -> PaintCacheStats {
        self.stats
    }

    /// Number of contexts kept.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is kept.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Forgets everything kept.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.flow.clear();
        self.backdrops.clear();
        self.moves.clear();
    }

    /// Whether the layer `key`, painted at `at`, keeps moving (a sticky box
    /// while the page scrolls): what is in it is then not worth keeping,
    /// as everything is painted in document coordinates.
    pub(crate) fn keeps_moving(&mut self, key: ContextKey, at: Point) -> bool {
        let generation = self.generation;
        let last = self.moves.get(&key).copied();
        let moves = match last {
            Some((g, from, moves)) if g + 1 == generation && from != at => moves + 1,
            _ => 0,
        };
        self.moves.insert(key, (generation, at, moves));
        moves >= 2
    }

    /// The filtered backdrop kept for `key`, if filtering for `now` gives
    /// the same.
    pub(crate) fn backdrop(
        &mut self,
        key: ContextKey,
        now: &KeptBackdrop,
    ) -> Option<Arc<DisplayList>> {
        let generation = self.generation;
        let k = self.backdrops.get_mut(&key).filter(|k| k.holds_for(now))?;
        k.used = generation;
        Some(k.out.clone())
    }

    pub(crate) fn keep_backdrop(&mut self, key: ContextKey, kept: KeptBackdrop) {
        let used = self.generation;
        self.backdrops.insert(key, KeptBackdrop { used, ..kept });
    }

    /// Number of runs and lists of in-flow content kept.
    pub fn kept_flow(&self) -> usize {
        self.flow.len()
    }

    /// Starts a paint.
    pub(crate) fn begin(&mut self, scale: f32, mode: (bool, bool)) {
        if scale != self.scale || mode != self.mode {
            self.clear();
            self.scale = scale;
            self.mode = mode;
        }
        self.generation += 1;
        self.flow.begin();
    }

    /// Ends a paint: drops the contexts it did not paint.
    /// `used`: the in-flow content used.
    pub(crate) fn end(&mut self, used: &[flow::Key]) {
        let g = self.generation;
        self.entries.retain(|_, e| e.used == g);
        // (One in a context that was reused is not asked for: kept until
        // the context paints again, but not for long.)
        self.backdrops.retain(|_, b| b.used + BACKOFF >= g);
        self.moves.retain(|_, m| m.0 == g);
        self.flow.end(g, used);
    }

    /// The kept items of context `key` if they are what painting `frag` at
    /// `abs` gives now (the providers are asked again through `rec`).
    pub(crate) fn lookup(
        &mut self,
        key: ContextKey,
        frag: &BoxFragment,
        abs: Rect,
        rec: &Recorder<'_>,
        inside: &mut Vec<flow::Key>,
    ) -> Option<Arc<[DisplayItem]>> {
        let e = self.entries.get_mut(&key)?;
        e.used = self.generation;
        let items = e.items.clone()?;
        if e.abs != abs || !same_content(&e.frag, frag) || !e.deps.iter().all(|d| rec.holds(d)) {
            return None;
        }
        // (Reused: what it depends on counts for the enclosing contexts.)
        rec.log.borrow_mut().extend(e.deps.iter().cloned());
        inside.extend_from_slice(&e.inside);
        e.misses = 0;
        self.stats.hits += 1;
        self.stats.items_reused += items.len() as u64;
        Some(items)
    }

    /// Whether context `key` (which keeps changing, or is small) is not
    /// kept for now; it is then marked used by this paint, which paints it.
    pub(crate) fn resting(&mut self, key: &ContextKey) -> bool {
        let g = self.generation;
        match self.entries.get_mut(key) {
            Some(e) if e.retry > g => {
                e.used = g;
                self.stats.not_kept += 1;
                true
            }
            _ => false,
        }
    }

    /// Keeps the content `items` of context `key` painted from `frag` at
    /// `abs` with the provider answers `deps` (`None`: not to be kept).
    pub(crate) fn store(
        &mut self,
        key: ContextKey,
        frag: &BoxFragment,
        abs: Rect,
        deps: Option<Vec<Dep>>,
        items: &[DisplayItem],
        inside: &[flow::Key],
    ) {
        let g = self.generation;
        let misses = self
            .entries
            .get(&key)
            .map_or(0, |e| if e.used == g { e.misses + 1 } else { 0 });
        let Some(deps) = deps.filter(|d| !d.contains(&Dep::Opaque)) else {
            self.stats.not_kept += 1;
            self.entries.remove(&key);
            return;
        };
        let resting = misses >= MAX_MISSES || items.len() < self.min_items;
        if resting {
            self.stats.not_kept += 1;
        } else {
            self.stats.misses += 1;
        }
        self.entries.insert(
            key,
            Entry {
                frag: frag.clone(),
                abs,
                deps,
                items: (!resting).then(|| items.into()),
                misses: if resting { 0 } else { misses },
                retry: if resting { g + BACKOFF } else { 0 },
                used: g,
                inside: inside.into(),
            },
        );
    }
}
