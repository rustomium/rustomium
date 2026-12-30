//! The immutable fragment tree produced by layout, with queries.
//!
//! Every fragment's `rect` is relative to the origin of its parent fragment
//! (the parent's border-box top-left corner; for children of a line, the
//! line's top-left corner). Absolutely positioned fragments are children of
//! their containing block's fragment; fixed-position ones and those whose
//! containing block is the initial containing block are children of the
//! root ([`BoxFragmentKind::Viewport`]) fragment. So tree ancestry always
//! follows the containing-block chain, which is what clipping needs.
//! Painting order follows the element tree instead (an absolutely
//! positioned box belongs to the stacking context of its nearest ancestor
//! that makes one, in tree order): [`BoxFragment::abspos_slots`] records
//! where such a box sits among its parent's children.

use std::fmt::Write as _;
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_style::computed::{BorderStyle, ComputedValues, Overflow, Rgba};
use rustomium_text::{Font, FontMetrics};

use crate::box_tree::{PseudoElement, TextDecoration, describe_node};
use crate::geom::{Edges, Point, Rect, Size};
use crate::transform;

/// What kind of box a [`BoxFragment`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxFragmentKind {
    /// The initial containing block (root of the fragment tree).
    Viewport,
    /// A block container (block-level, float, inline-block or abspos).
    Block,
    /// One fragment of a non-atomic inline box on a line.
    Inline,
    /// A replaced element.
    Replaced,
}

/// A box fragment.
#[derive(Debug, Clone)]
pub struct BoxFragment {
    /// The generating node (`None` for anonymous boxes and the viewport).
    pub node: Option<NodeId>,
    /// Generated pseudo-element, if any.
    pub pseudo: Option<PseudoElement>,
    /// Computed values.
    pub style: Arc<ComputedValues>,
    /// Kind.
    pub kind: BoxFragmentKind,
    /// Border box, relative to the parent fragment's origin.
    pub rect: Rect,
    /// Used border widths (for inline fragments, the inline-start/end sides
    /// are zero on fragments that do not hold that edge).
    pub border: Edges,
    /// Used padding.
    pub padding: Edges,
    /// Used margins.
    pub margin: Edges,
    /// Child fragments in tree order.
    pub children: FragmentList,
    /// Last baseline relative to the border-box top (inline-block alignment).
    pub baseline: Option<f32>,
    /// Floated.
    pub is_float: bool,
    /// Absolutely or fixed positioned.
    pub is_abspos: bool,
    /// Atomic inline (inline-block or inline replaced element).
    pub is_atomic_inline: bool,
    /// The background was propagated to the canvas (root or `<body>`), so
    /// the box itself must not paint it.
    pub background_propagated: bool,
    /// A flex item: painted atomically like an inline-block, and `z-index`
    /// applies without positioning (CSS Flexbox 1 §5.4).
    pub is_flex_item: bool,
    /// A grid item: painted atomically like an inline-block, and `z-index`
    /// applies without positioning (CSS Grid 2 §9.5 / §6.4).
    pub is_grid_item: bool,
    /// The used transformation matrix `[a, b, c, d, e, f]` (CSS Transforms
    /// 1 §6, origin and individual transform properties folded in), in the
    /// fragment's local coordinates: a point `(x, y)` relative to the
    /// border-box top-left corner maps to `(a·x + c·y + e, b·x + d·y + f)`.
    /// `None` when the box is not transformed (3D functions are flattened
    /// orthographically, without perspective).
    pub transform: Option<Box<[f32; 6]>>,
    /// The box's own borders are not painted: in the collapsing border
    /// model the table paints the resolved borders ([`Self::collapsed_borders`]).
    pub borders_collapsed: bool,
    /// On a table fragment in the collapsing border model: the resolved
    /// border segments, painted above the cell backgrounds.
    /// (A thin pointer keeps fragments small; see
    /// [`Self::collapsed_border_segments`].)
    pub collapsed_borders: Option<Arc<Vec<CollapsedBorderSegment>>>,
    /// The scroll offset applied to a scroll container's contents: its
    /// child fragments are shifted by minus this (see
    /// [`crate::apply_scroll_offsets`]); zero for other boxes.
    pub scroll_offset: Point,
    /// The offset of a `position: sticky` box, included in `rect` (see
    /// [`crate::apply_sticky_offsets`]); `None` for other boxes and sticky
    /// boxes that are not offset.
    pub sticky: Option<Box<crate::StickyState>>,
    /// Absolutely positioned children of this box whose fragments are
    /// elsewhere (children of their containing block): where each sits in
    /// tree order among [`Self::children`], for painting and hit testing.
    /// Only boxes with [`Self::in_slot`] set are painted at their slot.
    pub abspos_slots: Option<Box<Vec<AbsposSlot>>>,
    /// An absolutely positioned box painted at its slot in its parent's
    /// [`Self::abspos_slots`] (in its parent's stacking context, in tree
    /// order) instead of where its fragment is. Not set when a box between
    /// the containing block and the parent clips overflow (painting the box
    /// inside such a box's stacking context would clip it), unless it has a
    /// `clip-path` too ([`Self::confines_escaping`]) or is around one.
    pub in_slot: bool,
    /// An anchor-positioned box that moves with the scroll containers of
    /// its default anchor (CSS Anchor Positioning 1 §3.3, see
    /// [`crate::apply_scroll_offsets`]).
    pub anchor_scroll: Option<Box<AnchorScroll>>,
    /// The containing block of an absolutely positioned box, relative to
    /// the parent's origin, when it is not the parent's padding box (a
    /// grid area, CSS Grid 2 §9.1); `None` otherwise. Read by the resolved
    /// values of the insets.
    pub containing_block: Option<Box<Rect>>,
    /// On a grid container's fragment: its tracks, for the resolved values
    /// of `grid-template-rows/columns` (CSS Grid 2 §7.2.6).
    pub grid_tracks: Option<Arc<GridTracks>>,
}

/// The used tracks of one axis of a grid container.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GridAxisTracks {
    /// The used size of every track, implicit ones included.
    pub sizes: Vec<f32>,
    /// The line names of each line (`sizes.len() + 1` entries; those of
    /// implicit lines are empty), as declared.
    pub names: Vec<Vec<Arc<str>>>,
    /// A subgridded axis: the subgrid's own line names of each line.
    pub subgrid: Option<Vec<Vec<Arc<str>>>>,
}

/// The used tracks of a grid container ([`BoxFragment::grid_tracks`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GridTracks {
    /// Rows.
    pub rows: GridAxisTracks,
    /// Columns.
    pub columns: GridAxisTracks,
}

/// Where an absolutely positioned child sits among its parent's child
/// fragments (see [`BoxFragment::abspos_slots`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsposSlot {
    /// The child sits before the child fragment at this index (or last).
    pub index: u32,
    /// The absolutely positioned box's node.
    pub node: NodeId,
    /// And pseudo-element.
    pub pseudo: Option<PseudoElement>,
}

impl BoxFragment {
    /// Padding box relative to the parent's origin.
    pub fn padding_rect(&self) -> Rect {
        self.rect.deflate(self.border)
    }

    /// Content box relative to the parent's origin.
    pub fn content_rect(&self) -> Rect {
        self.rect.deflate(self.border).deflate(self.padding)
    }

    /// Margin box relative to the parent's origin.
    pub fn margin_rect(&self) -> Rect {
        self.rect.inflate(self.margin)
    }

    /// Whether this box clips its descendants to its padding box (`overflow`
    /// other than `visible`). Inline boxes never clip.
    pub fn clips_overflow(&self) -> bool {
        self.kind != BoxFragmentKind::Inline
            && self.kind != BoxFragmentKind::Viewport
            && (self.style.overflow_x != Overflow::Visible
                || self.style.overflow_y != Overflow::Visible)
    }

    /// Whether this box clips overflow but also has a `clip-path` shape. The
    /// boxes whose containing block is outside it escape the former, not
    /// the latter: they are painted and hit in its stacking context, outside
    /// its overflow clip.
    pub fn confines_escaping(&self) -> bool {
        self.clips_overflow() && self.style.svg.clip_shape.is_some()
    }

    /// The `clip-path` basic shape (or reference box) of this box when its
    /// border box is at `abs` (CSS Masking 1 §5.1), in the coordinates of
    /// `abs`; `None` without one (or for inline boxes and the viewport).
    pub fn clip_path_shape(&self, abs: Rect) -> Option<rustomium_style::shape::ResolvedShape> {
        use rustomium_style::shape::ShapeBox;
        if matches!(
            self.kind,
            BoxFragmentKind::Inline | BoxFragmentKind::Viewport
        ) {
            return None;
        }
        let c = self.style.svg.clip_shape.as_deref()?;
        let r = match c.reference {
            ShapeBox::Border | ShapeBox::Fill | ShapeBox::Stroke | ShapeBox::View => abs,
            ShapeBox::Padding => abs.deflate(self.border),
            ShapeBox::Content => abs.deflate(self.border).deflate(self.padding),
            ShapeBox::Margin => abs.inflate(self.margin),
        };
        Some(c.resolve((r.x, r.y, r.width, r.height)))
    }

    /// The resolved collapsed-border segments of a table (empty otherwise).
    pub fn collapsed_border_segments(&self) -> &[CollapsedBorderSegment] {
        self.collapsed_borders.as_deref().map_or(&[], Vec::as_slice)
    }

    /// Whether the box is positioned (`position` other than `static`).
    pub fn is_positioned(&self) -> bool {
        self.style.position != rustomium_style::computed::Position::Static
    }

    pub(crate) fn translate(&mut self, dx: f32, dy: f32) {
        self.rect = self.rect.translate(dx, dy);
    }

    /// Whether the box is a flex or grid item (paints atomically and takes
    /// `z-index` without positioning).
    pub fn is_flex_or_grid_item(&self) -> bool {
        self.is_flex_item || self.is_grid_item
    }
}

/// One painted segment of a collapsed table border (CSS 2 §17.6.2,
/// <https://www.w3.org/TR/CSS2/tables.html#collapsing-borders>).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CollapsedBorderSegment {
    /// The segment, relative to the table fragment's border-box origin.
    pub rect: Rect,
    /// The winning border style.
    pub style: BorderStyle,
    /// The winning border colour.
    pub color: Rgba,
    /// Whether the segment runs horizontally (along a row edge).
    pub horizontal: bool,
}

/// A line box.
#[derive(Debug, Clone)]
pub struct LineFragment {
    /// The line box, relative to the parent block's origin.
    pub rect: Rect,
    /// Baseline position relative to the line's top.
    pub baseline: f32,
    /// Inline-level fragments on this line (in visual order).
    pub children: FragmentList,
}

/// A glyph positioned relative to its [`TextFragment`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionedGlyph {
    /// Glyph id in the run's font.
    pub id: u32,
    /// X relative to the fragment's left edge.
    pub x: f32,
    /// Y relative to the fragment's baseline (positive is down).
    pub y: f32,
}

/// Glyphs of one font in a text fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct TextRun {
    /// Font face.
    pub font: Font,
    /// Font size in px.
    pub size: f32,
    /// Glyphs.
    pub glyphs: Vec<PositionedGlyph>,
}

/// A piece of shaped text on one line.
#[derive(Debug, Clone)]
pub struct TextFragment {
    /// The text node (or the originating element for generated content).
    pub node: Option<NodeId>,
    /// Generated pseudo-element, if any.
    pub pseudo: Option<PseudoElement>,
    /// Computed values of the containing inline box / block.
    pub style: Arc<ComputedValues>,
    /// Content area of the text (from ascent to descent), relative to the parent.
    pub rect: Rect,
    /// Baseline relative to `rect.y`.
    pub baseline: f32,
    /// The rendered characters (after white-space processing and transforms).
    pub text: String,
    /// Glyph runs in visual order.
    pub runs: Vec<TextRun>,
    /// Text decorations to draw (propagated from decorating boxes).
    pub decorations: Arc<[TextDecoration]>,
    /// Metrics of the primary font at the used size (decoration placement).
    pub metrics: FontMetrics,
    /// Mapping back to the text node's data and caret stops (selection,
    /// carets, find in page). Empty for generated content.
    pub offsets: TextOffsets,
}

/// Maps a [`TextFragment`]'s `text` back to its DOM text node.
///
/// Offsets into `text` and into the node's data are UTF-8 byte offsets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextOffsets {
    /// `(byte in text, byte in data)` breakpoints, sorted; between two
    /// breakpoints the mapping is linear (white-space collapsing and
    /// transforms break it).
    pub map: Vec<(u32, u32)>,
    /// Caret stops `(byte in text, x)` at cluster starts, sorted by byte,
    /// ending with `(text.len(), width)`; `x` is relative to the
    /// fragment's left edge.
    pub stops: Vec<(u32, f32)>,
}

impl TextOffsets {
    /// The data offset of byte `t` of the fragment text.
    pub fn data_offset(&self, t: usize) -> usize {
        let t = t as u32;
        match self.map.iter().rev().find(|&&(tb, _)| tb <= t) {
            Some(&(tb, db)) => (db + (t - tb)) as usize,
            None => t as usize,
        }
    }

    /// The fragment text offset for data offset `d` (clamped into the
    /// fragment), or `None` if `d` is before the fragment's start.
    pub fn text_offset(&self, d: usize) -> Option<usize> {
        let d = d as u32;
        let end = self.stops.last().map_or(0, |s| s.0);
        let first = self.map.first().map_or(0, |m| m.1);
        if d < first {
            return None;
        }
        let i = self.map.iter().rposition(|&(_, db)| db <= d)?;
        let (tb, db) = self.map[i];
        let seg_end = self.map.get(i + 1).map_or(end, |m| m.0);
        Some((tb + (d - db)).min(seg_end) as usize)
    }

    /// The data range `[start, end)` covered by the fragment.
    pub fn data_range(&self) -> (usize, usize) {
        let end = self.stops.last().map_or(0, |s| s.0 as usize);
        let start = self.data_offset(0);
        let last = if end == 0 {
            start
        } else {
            self.data_offset(end - 1) + 1
        };
        (start, last.max(start))
    }

    /// The x position of a caret before byte `t` of the fragment text.
    pub fn caret_x(&self, t: usize) -> f32 {
        let t = t as u32;
        self.stops
            .iter()
            .find(|s| s.0 >= t)
            .or(self.stops.last())
            .map_or(0.0, |s| s.1)
    }

    /// The fragment text offset of the caret stop closest to `x`.
    pub fn offset_at_x(&self, x: f32) -> usize {
        let mut best = (f32::INFINITY, 0u32);
        for &(t, sx) in &self.stops {
            let d = (sx - x).abs();
            if d < best.0 {
                best = (d, t);
            }
        }
        best.1 as usize
    }
}

/// The children of a box or line fragment: a shared, copy-on-write list.
///
/// Layouts kept for incremental relayout share the child lists of
/// unchanged subtrees with the fragment trees built from them, so cloning a
/// fragment is cheap; mutable access (`DerefMut`) copies the list first if
/// it is shared (one level: the children's own lists stay shared).
///
/// A list also remembers which kinds of fragments its subtrees hold
/// ([`FragmentList::kinds`]), so that the passes over a new layout that
/// look for a few boxes (transformed, sticky, scroll containers, size
/// containers, boxes with images) skip the rest: a relayout shares most
/// lists with the previous one, and what they remember with them. It
/// remembers the scrollable overflow its subtrees reach as well
/// (`FragmentList::extent`), which every pass needs for the document's
/// size and for sticky boxes.
#[derive(Clone, Default)]
pub struct FragmentList(Arc<ListInner>);

#[derive(Default)]
struct ListInner {
    items: Vec<Fragment>,
    /// [`FragmentKinds`] of the subtrees with [`KINDS_KNOWN`] set, or 0:
    /// not computed since the list last changed.
    kinds: std::sync::atomic::AtomicU16,
    /// See [`FragmentList::mark`] (0: none).
    mark: std::sync::atomic::AtomicU32,
    /// The extent of [`FragmentList::extent`] (two `f32`s' bits), valid
    /// while `extent_known` is set: not computed since the list last
    /// changed otherwise.
    extent: std::sync::atomic::AtomicU64,
    extent_known: std::sync::atomic::AtomicBool,
}

impl Clone for ListInner {
    fn clone(&self) -> Self {
        // (Cloned to be changed: see `deref_mut`.)
        ListInner {
            items: self.items.clone(),
            kinds: std::sync::atomic::AtomicU16::new(0),
            mark: std::sync::atomic::AtomicU32::new(0),
            extent: std::sync::atomic::AtomicU64::new(0),
            extent_known: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// Set in [`ListInner::kinds`] when the other bits are valid.
const KINDS_KNOWN: u16 = 0x8000;

/// How many lists below the one asked [`FragmentList::kinds`] looks into
/// (deeper than layout nests fragments).
const KINDS_DEPTH: usize = crate::box_tree::MAX_DEPTH * 8;

/// Which kinds of fragments a subtree holds (a set; see
/// [`FragmentList::kinds`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FragmentKinds(u16);

impl FragmentKinds {
    /// Nothing of note.
    pub const NONE: FragmentKinds = FragmentKinds(0);
    /// Boxes with a transform in their style or a matrix assigned.
    pub const TRANSFORMED: FragmentKinds = FragmentKinds(1);
    /// `position: sticky` boxes (or boxes holding a sticky offset).
    pub const STICKY: FragmentKinds = FragmentKinds(2);
    /// Scroll containers (or boxes holding a scroll offset).
    pub const SCROLLS: FragmentKinds = FragmentKinds(4);
    /// Size containers (`container-type`).
    pub const CONTAINER: FragmentKinds = FragmentKinds(8);
    /// Boxes with background or mask images.
    pub const IMAGES: FragmentKinds = FragmentKinds(16);
    /// Snap areas (`scroll-snap-align` other than `none`).
    pub const SNAP_AREAS: FragmentKinds = FragmentKinds(32);
    /// Anchor-positioned boxes that follow scrolling ([`AnchorScroll`]).
    pub const ANCHORED: FragmentKinds = FragmentKinds(64);
    /// Boxes of replaced elements (images, frames, form controls, ...).
    pub const REPLACED: FragmentKinds = FragmentKinds(128);
    /// Boxes with shadows.
    pub const SHADOWS: FragmentKinds = FragmentKinds(256);
    /// Boxes that may paint apart from the flow around them (in a layer
    /// or stacking context of their own), and boxes with slots of such
    /// boxes ([`BoxFragment::abspos_slots`]).
    pub const LAYERS: FragmentKinds = FragmentKinds(512);
    /// Everything (what is assumed of subtrees too deep to look into).
    pub const ALL: FragmentKinds = FragmentKinds(1023);

    /// Whether the sets have a kind in common.
    pub fn intersects(self, other: FragmentKinds) -> bool {
        self.0 & other.0 != 0
    }

    /// Both sets.
    #[must_use]
    pub fn union(self, other: FragmentKinds) -> FragmentKinds {
        FragmentKinds(self.0 | other.0)
    }
}

impl BoxFragment {
    /// The kinds of this box alone (not of its descendants).
    fn own_kinds(&self) -> FragmentKinds {
        let mut k = FragmentKinds::NONE;
        if self.transform.is_some() || self.style.transforms.is_transformed() {
            k = k.union(FragmentKinds::TRANSFORMED);
        }
        if self.sticky.is_some()
            || self.style.position == rustomium_style::computed::Position::Sticky
        {
            k = k.union(FragmentKinds::STICKY);
        }
        if self.scroll_offset != Point::ZERO || crate::scroll::is_scroll_container(self) {
            k = k.union(FragmentKinds::SCROLLS);
        }
        if self.style.container.ty.is_container() {
            k = k.union(FragmentKinds::CONTAINER);
        }
        let bg = &self.style.backgrounds;
        if !bg.background.is_none() || !bg.mask.layers.is_none() {
            k = k.union(FragmentKinds::IMAGES);
        }
        if !self.style.scroll.snap_align.is_none() {
            k = k.union(FragmentKinds::SNAP_AREAS);
        }
        if self.anchor_scroll.is_some() {
            k = k.union(FragmentKinds::ANCHORED);
        }
        if self.kind == BoxFragmentKind::Replaced {
            k = k.union(FragmentKinds::REPLACED);
        }
        if !bg.box_shadow.is_empty() {
            k = k.union(FragmentKinds::SHADOWS);
        }
        if self.transform.is_some() || self.abspos_slots.is_some() || may_layer(&self.style) {
            k = k.union(FragmentKinds::LAYERS);
        }
        k
    }
}

/// Whether a box with `style` may paint in a layer of its own (more boxes
/// than do: `z-index` only counts for some).
pub(crate) fn may_layer(style: &ComputedValues) -> bool {
    style.position != rustomium_style::computed::Position::Static
        || style.opacity < 1.0
        || style.z_index.is_some()
        || style.transforms.is_transformed()
        || style.svg.filter.is_some()
        || style.svg.clip_shape.is_some()
        || style.compositing.creates_stacking_context()
        || style.compositing.will_change("z-index")
        || !style.backgrounds.mask.layers.is_none()
}

impl Fragment {
    /// The kinds of the fragment and of its descendants, and whether
    /// every descendant was looked at (see [`FragmentList::kinds_at`]).
    fn kinds_at(&self, depth: usize) -> (FragmentKinds, bool) {
        match self {
            Fragment::Box(b) => {
                let (k, exact) = b.children.kinds_at(depth + 1);
                (b.own_kinds().union(k), exact)
            }
            Fragment::Line(l) => l.children.kinds_at(depth + 1),
            Fragment::Text(_) => (FragmentKinds::NONE, true),
        }
    }

    /// The child list of a box or line fragment.
    pub fn child_list(&self) -> Option<&FragmentList> {
        match self {
            Fragment::Box(b) => Some(&b.children),
            Fragment::Line(l) => Some(&l.children),
            Fragment::Text(_) => None,
        }
    }

    /// Whether a pass looking for `kinds` has anything to find below this
    /// fragment (see [`FragmentList::kinds`]).
    pub fn subtree_has(&self, kinds: FragmentKinds) -> bool {
        self.child_list().is_some_and(|l| l.has(kinds))
    }
}

impl FragmentList {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// The address of the allocation: a key for what is known of the list
    /// while a clone of it is held (which keeps it from being changed in
    /// place, or its address from being used again).
    pub fn address(&self) -> usize {
        Arc::as_ptr(&self.0).addr()
    }

    /// Whether both lists are the same allocation.
    pub fn ptr_eq(a: &FragmentList, b: &FragmentList) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    /// The kinds of fragments in the list and below it. Computed on the
    /// first call after the list changed (any mutable access forgets it:
    /// reaching a fragment mutably goes through the lists above it, so
    /// those forget too), from what the lists below remember.
    pub fn kinds(&self) -> FragmentKinds {
        self.kinds_at(0).0
    }

    /// Whether the list or the lists below hold a fragment of one of
    /// `kinds`.
    pub fn has(&self, kinds: FragmentKinds) -> bool {
        self.kinds().intersects(kinds)
    }

    /// [`FragmentList::kinds`] for a list `depth` lists below the one
    /// asked, and whether the answer is exact: lists deeper than layout
    /// builds are not looked into (they count as holding every kind), and
    /// the lists above them remember nothing.
    fn kinds_at(&self, depth: usize) -> (FragmentKinds, bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let known = self.0.kinds.load(Relaxed);
        if known & KINDS_KNOWN != 0 {
            return (FragmentKinds(known & !KINDS_KNOWN), true);
        }
        if self.0.items.is_empty() {
            return (FragmentKinds::NONE, true);
        }
        if depth > KINDS_DEPTH {
            return (FragmentKinds::ALL, false);
        }
        let mut k = FragmentKinds::NONE;
        let mut exact = true;
        for f in &self.0.items {
            let (fk, fe) = f.kinds_at(depth);
            k = k.union(fk);
            exact &= fe;
        }
        if exact {
            self.0.kinds.store(k.0 | KINDS_KNOWN, Relaxed);
        }
        (k, exact)
    }

    /// The far corner (right, bottom) of the scrollable overflow the
    /// list's fragments reach, as the children of an untransformed box at
    /// the origin: what [`crate::scroll_extent`] finds below such a box,
    /// `-inf` where nothing counts. Computed with `compute` on the first
    /// call after the list changed (any mutable access forgets it, as
    /// [`FragmentList::kinds`]); `compute` returns the extent and whether
    /// it may be kept (it looked at every fragment), and so does this.
    pub(crate) fn extent(
        &self,
        compute: impl FnOnce(&[Fragment]) -> ((f32, f32), bool),
    ) -> ((f32, f32), bool) {
        use std::sync::atomic::Ordering::{Relaxed, Release};
        if let Some(e) = self.remembered_extent() {
            return (e, true);
        }
        let (e, keep) = compute(&self.0.items);
        if keep && !e.0.is_nan() && !e.1.is_nan() {
            let bits = (u64::from(e.0.to_bits()) << 32) | u64::from(e.1.to_bits());
            self.0.extent.store(bits, Relaxed);
            self.0.extent_known.store(true, Release);
        }
        (e, keep)
    }

    /// The extent the list remembers (see [`FragmentList::extent`]), if
    /// any.
    fn remembered_extent(&self) -> Option<(f32, f32)> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        self.0.extent_known.load(Acquire).then(|| {
            let bits = self.0.extent.load(Relaxed);
            (
                f32::from_bits((bits >> 32) as u32),
                f32::from_bits(bits as u32),
            )
        })
    }

    /// Marks the list with `mark` until it or anything below it changes,
    /// and returns whether it had that mark. For work done once per
    /// fragment over a series of layouts: a pass that looks at everything
    /// below the lists it marks finds the lists it has not seen since in
    /// the next layout (one mark at a time; the marks of different passes
    /// must differ, 0 is none).
    pub fn mark(&self, mark: u32) -> bool {
        self.0.mark.swap(mark, std::sync::atomic::Ordering::Relaxed) == mark
    }

    /// The kinds the list remembers (`None`: not computed since it last
    /// changed), to put back with [`FragmentList::restore_kinds`] after a
    /// change that cannot alter them.
    pub(crate) fn remembered_kinds(&self) -> Option<u16> {
        let known = self.0.kinds.load(std::sync::atomic::Ordering::Relaxed);
        (known & KINDS_KNOWN != 0).then_some(known)
    }

    /// Puts back what [`FragmentList::remembered_kinds`] returned.
    pub(crate) fn restore_kinds(&mut self, known: u16) {
        self.0
            .kinds
            .store(known, std::sync::atomic::Ordering::Relaxed);
    }

    /// The kinds a box's own values give it ([`BoxFragment::own_kinds`]
    /// minus what does not come from its values): a change of values that
    /// gives every changed box the same leaves every list's kinds as
    /// they were.
    pub(crate) fn kinds_of_values(style: &ComputedValues) -> FragmentKinds {
        let mut k = FragmentKinds::NONE;
        if style.transforms.is_transformed() {
            k = k.union(FragmentKinds::TRANSFORMED);
        }
        if style.position == rustomium_style::computed::Position::Sticky {
            k = k.union(FragmentKinds::STICKY);
        }
        if style.container.ty.is_container() {
            k = k.union(FragmentKinds::CONTAINER);
        }
        let bg = &style.backgrounds;
        if !bg.background.is_none() || !bg.mask.layers.is_none() {
            k = k.union(FragmentKinds::IMAGES);
        }
        if !style.scroll.snap_align.is_none() {
            k = k.union(FragmentKinds::SNAP_AREAS);
        }
        if !bg.box_shadow.is_empty() {
            k = k.union(FragmentKinds::SHADOWS);
        }
        if may_layer(style) {
            k = k.union(FragmentKinds::LAYERS);
        }
        k
    }

    /// What [`FragmentList::kinds`] computes, without what the lists
    /// remember: for checking that they remember the right thing.
    fn kinds_uncached(&self, depth: usize) -> FragmentKinds {
        let mut k = FragmentKinds::NONE;
        // (A list that remembers was computed no deeper than this.)
        if depth > KINDS_DEPTH + 1 {
            return k;
        }
        for f in &self.0.items {
            k = k.union(match f {
                Fragment::Box(b) => b.own_kinds().union(b.children.kinds_uncached(depth + 1)),
                Fragment::Line(l) => l.children.kinds_uncached(depth + 1),
                Fragment::Text(_) => FragmentKinds::NONE,
            });
        }
        k
    }

    /// The first list at or below this one that remembers kinds other
    /// than what its fragments are now (a description), if any.
    fn stale_kinds(&self, depth: usize) -> Option<String> {
        use std::sync::atomic::Ordering::Relaxed;
        if depth > KINDS_DEPTH * 2 {
            return None;
        }
        let known = self.0.kinds.load(Relaxed);
        if known & KINDS_KNOWN != 0 {
            let now = self.kinds_uncached(0);
            if FragmentKinds(known & !KINDS_KNOWN) != now {
                return Some(format!(
                    "a list of {} fragments at depth {depth} remembers kinds {:#x}, its fragments have {:#x}",
                    self.0.items.len(),
                    known & !KINDS_KNOWN,
                    now.0
                ));
            }
        }
        if let Some(e) = self.remembered_extent() {
            let now = crate::list_extent_uncached(&self.0.items);
            if e != now {
                return Some(format!(
                    "a list of {} fragments at depth {depth} remembers the extent {e:?}, its fragments reach {now:?}",
                    self.0.items.len(),
                ));
            }
        }
        self.0
            .items
            .iter()
            .filter_map(Fragment::child_list)
            .find_map(|l| l.stale_kinds(depth + 1))
    }
}

impl FragmentTree {
    /// Checks what the child lists remember about their subtrees
    /// ([`FragmentList::kinds`], `FragmentList::extent`) against the
    /// fragments: a description of
    /// the first list that is wrong (a fragment was changed without its
    /// list knowing), or `None`. For tests and layout verification.
    pub fn stale_fragment_kinds(&self) -> Option<String> {
        self.root.children.stale_kinds(0)
    }
}

impl std::fmt::Debug for FragmentList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.items.fmt(f)
    }
}

impl std::ops::Deref for FragmentList {
    type Target = Vec<Fragment>;
    fn deref(&self) -> &Vec<Fragment> {
        &self.0.items
    }
}

impl std::ops::DerefMut for FragmentList {
    fn deref_mut(&mut self) -> &mut Vec<Fragment> {
        let inner = Arc::make_mut(&mut self.0);
        *inner.kinds.get_mut() = 0;
        *inner.extent_known.get_mut() = false;
        *inner.mark.get_mut() = 0;
        &mut inner.items
    }
}

impl From<Vec<Fragment>> for FragmentList {
    fn from(v: Vec<Fragment>) -> Self {
        FragmentList(Arc::new(ListInner {
            items: v,
            ..ListInner::default()
        }))
    }
}

impl FromIterator<Fragment> for FragmentList {
    fn from_iter<I: IntoIterator<Item = Fragment>>(iter: I) -> Self {
        FragmentList::from(iter.into_iter().collect::<Vec<Fragment>>())
    }
}

impl<'a> IntoIterator for &'a FragmentList {
    type Item = &'a Fragment;
    type IntoIter = std::slice::Iter<'a, Fragment>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.items.iter()
    }
}

impl<'a> IntoIterator for &'a mut FragmentList {
    type Item = &'a mut Fragment;
    type IntoIter = std::slice::IterMut<'a, Fragment>;
    fn into_iter(self) -> Self::IntoIter {
        use std::ops::DerefMut;
        self.deref_mut().iter_mut()
    }
}

/// A fragment.
#[derive(Debug, Clone)]
pub enum Fragment {
    /// A box.
    Box(BoxFragment),
    /// A line box.
    Line(LineFragment),
    /// Text.
    Text(TextFragment),
}

impl Fragment {
    /// The fragment's rectangle relative to its parent.
    pub fn rect(&self) -> Rect {
        match self {
            Fragment::Box(b) => b.rect,
            Fragment::Line(l) => l.rect,
            Fragment::Text(t) => t.rect,
        }
    }

    /// Children of the fragment.
    pub fn children(&self) -> &[Fragment] {
        match self {
            Fragment::Box(b) => &b.children,
            Fragment::Line(l) => &l.children,
            Fragment::Text(_) => &[],
        }
    }

    pub(crate) fn translate(&mut self, dx: f32, dy: f32) {
        match self {
            Fragment::Box(b) => b.rect = b.rect.translate(dx, dy),
            Fragment::Line(l) => l.rect = l.rect.translate(dx, dy),
            Fragment::Text(t) => t.rect = t.rect.translate(dx, dy),
        }
    }
}

/// The scroll containers whose scrolling moves an anchor-positioned box
/// (those between its containing block and its default anchor).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AnchorScroll {
    /// The scroll containers.
    pub scrollers: Vec<NodeId>,
    /// The axes (x, y) that follow them.
    pub axes: [bool; 2],
    /// The offset applied for their scroll offsets.
    pub applied: Point,
}

/// Result of [`FragmentTree::hit_test`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitTestResult {
    /// The hit node: a text node when text was hit, otherwise the element.
    pub node: NodeId,
    /// Whether a generated pseudo-element of `node` was hit.
    pub pseudo: Option<PseudoElement>,
}

/// The result of layout.
#[derive(Debug, Clone)]
pub struct FragmentTree {
    /// The viewport (initial containing block) fragment at `(0, 0)`.
    pub root: BoxFragment,
    /// Size of the viewport.
    pub viewport: Size,
    /// Scrollable size of the document (at least the viewport size).
    pub document_size: Size,
    /// Colour of the canvas (root background, or `<body>`'s when the root's
    /// is transparent). CSS Backgrounds 3 §2.11.2.
    pub canvas_background: Rgba,
    /// Fieldsets whose rendered legend sits in the top border: where the
    /// border is drawn and the gap left for the legend.
    pub legend_gaps: std::collections::HashMap<NodeId, LegendGap>,
    /// Elements in the top layer, bottom-most first: their boxes (and
    /// `::backdrop` boxes) are children of the root box and paint above
    /// everything else, in this order.
    pub top_layer: Vec<NodeId>,
    /// The document scroll offset the fixed boxes placed in the viewport
    /// were moved to (see [`crate::apply_fixed_offsets`]); zero after
    /// layout.
    pub fixed_scroll: Point,
}

/// The top border of a `fieldset` with a rendered legend (offsets relative
/// to the fieldset's border box).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegendGap {
    /// Distance from the border-box top to the top border.
    pub border_offset: f32,
    /// Left edge of the gap.
    pub x0: f32,
    /// Right edge of the gap.
    pub x1: f32,
}

impl FragmentTree {
    /// The total scrollable document size.
    pub fn document_size(&self) -> Size {
        self.document_size
    }

    /// The topmost node under `point` (document coordinates): the box or
    /// text painted last there, in CSS painting order (stacking contexts and
    /// `z-index`, the top layer; see the `hit` module). Overflow clips and
    /// transforms are respected; `visibility: hidden` and
    /// `pointer-events: none` boxes are not hit.
    pub fn hit_test(&self, point: Point) -> Option<HitTestResult> {
        crate::hit::HitTester {
            point,
            top_layer: &self.top_layer,
            stash: std::collections::HashMap::new(),
        }
        .stacking_context(&self.root, Point::ZERO, None, None, 0)
    }

    /// Border boxes (document coordinates) of all box fragments generated by
    /// `node` (several for inline boxes broken across lines). For text nodes,
    /// the text fragments' rectangles. Pseudo-element boxes are excluded.
    pub fn border_boxes(&self, node: NodeId) -> Vec<Rect> {
        let mut out = Vec::new();
        // Transformed boxes report their transformed bounding boxes (CSS
        // Transforms 1 §6, as `getBoundingClientRect` does): `acc` maps
        // untransformed document coordinates to transformed ones.
        let mut stack: Vec<(&Fragment, Point, Option<transform::Affine>)> = Vec::new();
        for c in &self.root.children {
            stack.push((c, Point::ZERO, None));
        }
        while let Some((f, origin, acc)) = stack.pop() {
            let r = f.rect();
            let abs = r.translate(origin.x, origin.y);
            let acc = match f {
                Fragment::Box(b) => match &b.transform {
                    Some(m) => {
                        let own = transform::around(m, abs.origin());
                        Some(match acc {
                            Some(a) => transform::mul(&a, &own),
                            None => own,
                        })
                    }
                    None => acc,
                },
                _ => acc,
            };
            let mapped = match &acc {
                Some(m) => transform::map_rect(m, abs),
                None => abs,
            };
            match f {
                Fragment::Box(b) if b.node == Some(node) && b.pseudo.is_none() => out.push(mapped),
                Fragment::Text(t) if t.node == Some(node) && t.pseudo.is_none() => {
                    out.push(mapped);
                }
                _ => {}
            }
            for c in f.children() {
                stack.push((c, abs.origin(), acc));
            }
        }
        out.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        out
    }

    /// Union of [`FragmentTree::border_boxes`] (`getBoundingClientRect` basis).
    pub fn bounding_box(&self, node: NodeId) -> Option<Rect> {
        let boxes = self.border_boxes(node);
        let mut iter = boxes.into_iter();
        let first = iter.next()?;
        Some(iter.fold(first, |acc, r| acc.union(&r)))
    }

    /// A readable, deterministic dump of the fragment tree for golden tests.
    ///
    /// Numbers are rounded to two decimals; rectangles are relative to the parent.
    pub fn dump(&self, dom: &Dom) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "viewport {} document {}x{}",
            fmt_size(self.viewport),
            num(self.document_size.width),
            num(self.document_size.height)
        );
        let mut stack: Vec<(&Fragment, usize)> = Vec::new();
        for c in self.root.children.iter().rev() {
            stack.push((c, 1));
        }
        while let Some((f, depth)) = stack.pop() {
            for _ in 0..depth {
                out.push_str("  ");
            }
            match f {
                Fragment::Box(b) => {
                    let kind = match b.kind {
                        BoxFragmentKind::Viewport => "viewport",
                        BoxFragmentKind::Block => "block",
                        BoxFragmentKind::Inline => "inline",
                        BoxFragmentKind::Replaced => "replaced",
                    };
                    let _ = write!(
                        out,
                        "{kind} {} {}",
                        describe_node(dom, b.node, b.pseudo),
                        fmt_rect(b.rect)
                    );
                    if b.is_float {
                        out.push_str(" float");
                    }
                    if b.is_abspos {
                        out.push_str(" abspos");
                    }
                    if b.is_atomic_inline {
                        out.push_str(" atomic");
                    }
                    if b.is_flex_item {
                        out.push_str(" flex-item");
                    }
                    if b.is_grid_item {
                        out.push_str(" grid-item");
                    }
                    if let Some(m) = &b.transform {
                        let v: Vec<String> = m.iter().map(|x| num(*x)).collect();
                        let _ = write!(out, " transform({})", v.join(","));
                    }
                    if b.clips_overflow() {
                        out.push_str(" clip");
                    }
                }
                Fragment::Line(l) => {
                    let _ = write!(
                        out,
                        "line {} baseline={}",
                        fmt_rect(l.rect),
                        num(l.baseline)
                    );
                }
                Fragment::Text(t) => {
                    let _ = write!(out, "text {:?} {}", t.text, fmt_rect(t.rect));
                    if t.pseudo == Some(PseudoElement::Marker) {
                        out.push_str(" marker");
                    }
                }
            }
            out.push('\n');
            for c in f.children().iter().rev() {
                stack.push((c, depth + 1));
            }
        }
        out
    }
}

pub(crate) fn num(v: f32) -> String {
    let r = (v * 100.0).round() / 100.0;
    let r = if r == 0.0 { 0.0 } else { r };
    let s = format!("{r:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_owned()
}

fn fmt_rect(r: Rect) -> String {
    format!(
        "({},{} {}x{})",
        num(r.x),
        num(r.y),
        num(r.width),
        num(r.height)
    )
}

fn fmt_size(s: Size) -> String {
    format!("{}x{}", num(s.width), num(s.height))
}

#[cfg(test)]
mod tests {
    use super::num;

    #[test]
    fn number_formatting() {
        assert_eq!(num(1.0), "1");
        assert_eq!(num(1.234), "1.23");
        assert_eq!(num(-0.001), "0");
        assert_eq!(num(10.5), "10.5");
    }
}
