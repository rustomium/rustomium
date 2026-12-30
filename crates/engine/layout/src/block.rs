//! Block formatting context layout: block-level boxes, margin collapsing,
//! clearance, floats and BFC roots.
//!
//! - CSS 2 §9.4.1 (block formatting contexts): <https://www.w3.org/TR/CSS2/visuren.html#block-formatting>
//! - CSS 2 §8.3.1 (collapsing margins): <https://www.w3.org/TR/CSS2/box.html#collapsing-margins>
//! - CSS 2 §9.5 (floats): <https://www.w3.org/TR/CSS2/visuren.html#floats>
//! - CSS 2 §10.6.3 / §10.6.7 (auto heights): <https://www.w3.org/TR/CSS2/visudet.html#normal-block>
//!
//! # Coordinates
//!
//! Boxes in one block formatting context are laid out top-down in the
//! coordinate space of the BFC root's border box ("BFC coordinates"), so
//! floats, clearance and margin collapsing can be resolved in one pass. When
//! a box finishes, its children are converted to be relative to its own
//! border box; the box's own rect stays in BFC coordinates until its parent
//! finishes. Collapsed margins that are not yet resolved travel in a
//! [`Strut`].

use std::sync::Arc;

use rustomium_style::computed::{
    AlignKeyword, Alignment, ComputedValues, Direction, Display, DisplayInside, DisplayInternal,
    LengthPercentageAuto, Overflow, OverflowPosition, Position,
};

use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::float::FloatContext;
use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment, FragmentList};
use crate::geom::{Edges, Point, Rect};
use crate::inline;
use crate::intrinsic::intrinsic_sizes;
use crate::positioned;
use crate::replaced;
use crate::sizing::{self, AutoWidth, Horizontal};
use crate::{flex, table};

/// Adjoining margins not yet resolved (CSS 2 §8.3.1): the collapsed margin
/// is the largest positive plus the most negative one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Strut {
    pos: f32,
    neg: f32,
}

impl Strut {
    pub(crate) fn push(&mut self, m: f32) {
        if !m.is_finite() {
            return;
        }
        if m > 0.0 {
            self.pos = self.pos.max(m);
        } else {
            self.neg = self.neg.min(m);
        }
    }

    pub(crate) fn resolve(self) -> f32 {
        self.pos + self.neg
    }

    /// Collapses `other`'s margins into these.
    pub(crate) fn merge(&mut self, other: Strut) {
        self.pos = self.pos.max(other.pos);
        self.neg = self.neg.min(other.neg);
    }
}

/// The in-flow position inside a block container.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Flow {
    /// Bottom of the last in-flow content (BFC coordinates).
    pub(crate) cursor_y: f32,
    /// Pending collapsed margins below `cursor_y`.
    pub(crate) strut: Strut,
    /// Where pending margins were first resolved inside this container
    /// (`Some` from the start for containers with top border/padding).
    pub(crate) resolved_at: Option<f32>,
    /// The margins pushed inside this container before `resolved_at`
    /// (they collapse with the container's top margin): with the incoming
    /// margins they place the container's top border edge, which lets a
    /// kept layout of the container be placed again (see `incremental`).
    pub(crate) leading: Strut,
    /// A position was taken from the pending margins before
    /// `resolved_at` (a box whose margins collapse through it, the static
    /// position of an abspos box, a float): it depends on the margins
    /// that came in from outside the container, so a kept layout of the
    /// container is only placed again after the same ones (see
    /// [`crate::incremental::BlockEntry::incoming`]).
    pub(crate) unresolved_reads: bool,
}

impl Strut {
    /// Same margins (a kept layout read them, see [`Flow::unresolved_reads`]).
    pub(crate) fn same(self, other: Strut) -> bool {
        self.pos.to_bits() == other.pos.to_bits() && self.neg.to_bits() == other.neg.to_bits()
    }
}

impl Flow {
    /// Notes a read of the pending margins (see [`Flow::unresolved_reads`]).
    pub(crate) fn note_unresolved_read(&mut self) {
        if self.resolved_at.is_none() {
            self.unresolved_reads = true;
        }
    }

    /// Adds a margin to the pending ones.
    pub(crate) fn push_margin(&mut self, m: f32) {
        self.strut.push(m);
        if self.resolved_at.is_none() {
            self.leading.push(m);
        }
    }

    /// Resolves the pending margins at the current position.
    pub(crate) fn resolve(&mut self) -> f32 {
        self.cursor_y += self.strut.resolve();
        self.strut = Strut::default();
        if self.resolved_at.is_none() {
            self.resolved_at = Some(self.cursor_y);
        }
        self.cursor_y
    }

    /// The position content would start at, without resolving.
    pub(crate) fn hypothetical_y(&self) -> f32 {
        self.cursor_y + self.strut.resolve()
    }
}

/// Containing block dimensions (content box of the containing block).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Cb {
    pub(crate) width: f32,
    pub(crate) height: Option<f32>,
    /// The containing block is right-to-left (over-constrained margins, CSS 2 §10.3.3).
    pub(crate) rtl: bool,
}

/// An absolutely positioned box waiting for its containing block.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingAbs {
    pub(crate) box_id: BoxId,
    /// Static position (hypothetical margin-box top-left), in the
    /// coordinates of whatever holds the list (see module docs).
    pub(crate) static_pos: Point,
    pub(crate) fixed: bool,
    /// The static position is the right edge of the hypothetical box
    /// (an `rtl` parent, CSS 2 §10.3.7), when there is no `static_align`.
    pub(crate) static_rtl: bool,
    /// Alignment within the static-position rectangle (CSS Align 3 §4.3,
    /// grid and flex containers), for axes whose insets are both `auto`.
    pub(crate) static_align: Option<StaticAlign>,
    /// The box's parent (when a block container) and the index among the
    /// parent's child fragments where the box sits in tree order: claimed
    /// by [`claim_abspos_slots`] when the parent's fragment is made.
    pub(crate) slot: Option<(BoxId, u32)>,
    /// The parent's fragment has a slot for the box
    /// ([`crate::fragment::BoxFragment::abspos_slots`]).
    pub(crate) in_slot: bool,
    /// The box was passed up through a box clipping overflow (or with a
    /// `clip`) that is not its containing block: not painted at its slot.
    pub(crate) crossed_clip: bool,
    /// The box was passed up through one that may be a stacking context.
    pub(crate) nested: bool,
    /// The box is painted at its slot inside a `clip-path` it was passed up
    /// through: the clips around that do not make it leave the slot, where
    /// nothing would confine it.
    pub(crate) confined: bool,
}

/// The static-position rectangle of an absolutely positioned child of a
/// grid or flex container (its top-left is the static position) and where
/// the box's margin box aligns in it, per physical axis: 0 = left / top,
/// 0.5 = center, 1 = right / bottom.
/// <https://www.w3.org/TR/css-align-3/#align-abspos-static>
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StaticAlign {
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) x: f32,
    pub(crate) y: f32,
    /// `safe` alignment: the factor used instead of `x` / `y` when the
    /// margin box would overflow the containing block (the `start` side;
    /// csswg-drafts#11934).
    pub(crate) safe_x: Option<f32>,
    pub(crate) safe_y: Option<f32>,
}

impl StaticAlign {
    /// Position along one axis of a margin box of size `size` aligned in a
    /// rectangle at `start` of size `room`, in a containing block of size
    /// `cb` (all relative to the containing block's start edge).
    pub(crate) fn place(
        start: f32,
        room: f32,
        size: f32,
        factor: f32,
        safe: Option<f32>,
        cb: f32,
    ) -> f32 {
        let free = room - size;
        let pos = start + free * factor;
        match safe {
            Some(s) if pos < 0.0 || pos + size > cb => start + free * s,
            _ => pos,
        }
    }
}

/// `justify-self` of an in-flow block-level box (CSS Align 3 §6.1): a
/// value other than `normal`/`stretch` sizes an `auto` width as
/// fit-content and places the box in its containing block's inline axis
/// with the margins. Auto margins take precedence. `cb_rtl`: the
/// containing block's direction.
pub(crate) fn justify_block(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    style: &ComputedValues,
    h: Horizontal,
    cb_width: f32,
    cb_rtl: bool,
) -> Horizontal {
    use AlignKeyword as K;
    let j = style.justify_self.used();
    // The box's own start side in the inline axis of its containing block:
    // for an orthogonal box its block-start side (CSS Align 3 §4.1).
    let orthogonal = ctx
        .wm
        .as_ref()
        .and_then(|w| w.boundaries.get(&id))
        .is_some_and(|b| b.orthogonal());
    let self_rtl = if orthogonal {
        matches!(
            style.writing_mode,
            rustomium_style::computed::WritingMode::VerticalRl
                | rustomium_style::computed::WritingMode::SidewaysRl
        )
    } else {
        style.direction == Direction::Rtl
    };
    let x = match j.keyword {
        K::Center => 0.5,
        K::End | K::FlexEnd => {
            if cb_rtl {
                0.0
            } else {
                1.0
            }
        }
        K::Start | K::FlexStart => {
            if cb_rtl {
                1.0
            } else {
                0.0
            }
        }
        K::SelfStart => {
            if self_rtl {
                1.0
            } else {
                0.0
            }
        }
        K::SelfEnd => {
            if self_rtl {
                0.0
            } else {
                1.0
            }
        }
        K::Left => 0.0,
        K::Right => 1.0,
        // An orthogonal box's `auto` width is its contents' block size
        // unless stretched explicitly.
        K::Stretch if orthogonal && sizing::width_is_auto(style) => {
            let cell = std::cell::RefCell::new(ctx);
            let f = intrinsic_fn(&cell, id);
            return sizing::block_widths(style, cb_width, cb_rtl, AutoWidth::Fill, &f);
        }
        _ => return h,
    };
    let mut h = h;
    if sizing::width_is_auto(style) && ctx.tree.get(id).kind != BoxKind::Table {
        h = widths(ctx, id, cb_width, cb_rtl, AutoWidth::ShrinkToFit);
    }
    let bp = h.border.horizontal() + h.padding.horizontal();
    if style.margin.left == LengthPercentageAuto::Auto
        || style.margin.right == LengthPercentageAuto::Auto
    {
        let (l, r) = sizing::solve_margins(style, cb_width, cb_rtl, h.content_width, bp);
        h.margin_left = l;
        h.margin_right = r;
        return h;
    }
    let ml = sizing::lpa(style.margin.left, cb_width).unwrap_or(0.0);
    let mr = sizing::lpa(style.margin.right, cb_width).unwrap_or(0.0);
    let free = cb_width - h.content_width - bp - ml - mr;
    let x = if free < 0.0 && j.overflow == OverflowPosition::Safe {
        if cb_rtl { 1.0 } else { 0.0 }
    } else {
        x
    };
    h.margin_left = ml + free * x;
    h.margin_right = mr + free * (1.0 - x);
    h
}

/// Alignment of an abspos box in a `width` x `height` static-position
/// rectangle given by its parent (CSS Align 3 §5.1 / §6.1, CSS Position 3
/// §4.3): for a block container parent its content box inline and the
/// static position (zero height) in the block axis. `justify-self: auto`
/// takes the `justify-items` of a block container parent (`block`), else
/// is `normal`; `align-self: auto` is `normal` (`align-items` does not
/// apply in block and inline layout). `None` when both are `normal` (the
/// CSS 2 static position). `rtl`: the parent's direction.
pub(crate) fn self_static_align(
    block: Option<&ComputedValues>,
    child: &ComputedValues,
    rtl: bool,
    width: f32,
    height: f32,
) -> Option<StaticAlign> {
    use AlignKeyword as K;
    let (justify_self, align_self) = (child.justify_self.used(), child.align_self.used());
    let justify = match (justify_self.keyword, block) {
        (K::Auto, Some(parent)) => parent.justify_items,
        _ => justify_self,
    };
    let plain = |k: AlignKeyword| matches!(k, K::Normal | K::Stretch | K::Auto);
    if plain(justify.keyword) && plain(align_self.keyword) {
        return None;
    }
    let start = if rtl { 1.0 } else { 0.0 };
    let self_start = if child.direction == Direction::Rtl {
        1.0
    } else {
        0.0
    };
    let x = match justify.keyword {
        K::Center => 0.5,
        K::End | K::FlexEnd | K::LastBaseline => 1.0 - start,
        K::SelfStart => self_start,
        K::SelfEnd => 1.0 - self_start,
        K::Left => 0.0,
        K::Right => 1.0,
        _ => start,
    };
    let y = match align_self.keyword {
        K::Center => 0.5,
        K::End | K::FlexEnd | K::SelfEnd | K::LastBaseline => 1.0,
        _ => 0.0,
    };
    let safe = |a: Alignment, s: f32| (a.overflow == OverflowPosition::Safe).then_some(s);
    Some(StaticAlign {
        width,
        height,
        x,
        y,
        safe_x: safe(justify, start),
        safe_y: safe(align_self, 0.0),
    })
}

pub(crate) fn offset_pending(pending: &mut [PendingAbs], dx: f32, dy: f32) {
    for p in pending {
        p.static_pos = p.static_pos.offset(dx, dy);
    }
}

/// Whether a block-level box establishes an independent formatting context.
///
/// CSS 2 §9.4.1 and CSS Display 3 §3 (`flow-root`). Degraded table/flex/grid
/// containers also do.
pub(crate) fn establishes_bfc(style: &ComputedValues) -> bool {
    // `overflow: clip` does not make a scroll container, so it does not
    // establish a BFC either (CSS Overflow 3 §3.1).
    let no_bfc = |o: Overflow| matches!(o, Overflow::Visible | Overflow::Clip);
    if !no_bfc(style.overflow_x) || !no_bfc(style.overflow_y) {
        return true;
    }
    if style.float != rustomium_style::computed::Float::None
        || matches!(style.position, Position::Absolute | Position::Fixed)
        // A line-clamp container (CSS Overflow 4 §4.1).
        || style.clamp_lines > 0
    {
        return true;
    }
    // A multi-column container (CSS Multicol 1 §2).
    if style.multicol.is_multicol() {
        return true;
    }
    match style.display {
        Display::Normal { inside, .. } => !matches!(inside, DisplayInside::Flow),
        Display::Internal(DisplayInternal::TableCell | DisplayInternal::TableCaption) => true,
        _ => false,
    }
}

/// The `position: relative` offset (CSS 2 §9.4.3), also used for `sticky`
/// (without scrolling it has no offset).
pub(crate) fn relative_offset(style: &ComputedValues, cb: Cb) -> (f32, f32) {
    if style.position != Position::Relative {
        return (0.0, 0.0);
    }
    let left = sizing::lpa(style.inset.left, cb.width);
    let right = sizing::lpa(style.inset.right, cb.width);
    let dx = match (left, right) {
        (Some(l), _) => l,
        (None, Some(r)) => -r,
        (None, None) => 0.0,
    };
    let resolve_v = |v| match v {
        rustomium_style::computed::LengthPercentageAuto::LengthPercentage(l)
            if !l.has_percentage() || cb.height.is_some() =>
        {
            Some(sizing::lp(l, cb.height.unwrap_or(0.0)))
        }
        _ => None,
    };
    let dy = match (resolve_v(style.inset.top), resolve_v(style.inset.bottom)) {
        (Some(t), _) => t,
        (None, Some(b)) => -b,
        (None, None) => 0.0,
    };
    (dx, dy)
}

/// Mutable state of one block formatting context.
#[derive(Debug, Default)]
pub(crate) struct Bfc {
    pub(crate) floats: FloatContext,
    /// Line clamping, when the BFC root is a line-clamp container.
    pub(crate) clamp: Option<Box<Clamp>>,
}

/// The line clamp of a BFC (CSS Overflow 4 §4): the lines of the root's
/// inline formatting contexts (not of nested independent formatting
/// contexts) are counted; after the last kept line, which ends with the
/// block ellipsis when content follows, nothing more is laid out, so the
/// boxes containing it end there.
#[derive(Debug)]
pub(crate) struct Clamp {
    /// Lines that may still be laid out.
    pub(crate) remaining: u32,
    /// The block ellipsis (`None`: `no-ellipsis`).
    pub(crate) ellipsis: Option<Arc<str>>,
    /// The clamp point was reached: what follows is discarded.
    pub(crate) done: bool,
    /// The block containers being laid out (outermost first), with the
    /// index of the child being laid out: where to look for content after
    /// the clamp point.
    pub(crate) path: Vec<(BoxId, usize)>,
}

impl Clamp {
    /// Whether in-flow content follows the child being laid out, at any
    /// level of [`Clamp::path`].
    pub(crate) fn content_follows(&self, ctx: &mut LayoutContext<'_>) -> bool {
        let tree = ctx.tree;
        self.path.iter().rev().any(|&(parent, index)| {
            tree.get(parent)
                .children
                .get(index + 1..)
                .unwrap_or_default()
                .iter()
                .any(|&c| has_line_content(ctx, c, 0))
        })
    }
}

/// Whether in-flow box `id` holds content (a line box or a box other than
/// an empty block container).
fn has_line_content(ctx: &mut LayoutContext<'_>, id: BoxId, depth: usize) -> bool {
    let tree = ctx.tree;
    let b = tree.get(id);
    if b.is_out_of_flow() {
        return false;
    }
    match b.kind {
        BoxKind::InlineFlow => inline::prepared(ctx, id).has_content(),
        BoxKind::BlockFlow if depth < crate::box_tree::MAX_DEPTH => b
            .children
            .iter()
            .any(|&c| has_line_content(ctx, c, depth + 1)),
        BoxKind::BlockFlow => false,
        _ => true,
    }
}

pub(crate) fn new_box_fragment(
    ctx: &LayoutContext<'_>,
    id: BoxId,
    kind: BoxFragmentKind,
    rect: Rect,
    h: &Horizontal,
    margin_v: (f32, f32),
) -> BoxFragment {
    let b = ctx.tree.get(id);
    BoxFragment {
        node: b.node,
        pseudo: b.pseudo,
        style: b.style.clone(),
        kind,
        rect,
        border: h.border,
        padding: h.padding,
        margin: Edges::new(margin_v.0, h.margin_right, margin_v.1, h.margin_left),
        children: FragmentList::new(),
        baseline: None,
        is_float: b.is_float(),
        is_abspos: b.is_absolutely_positioned(),
        is_atomic_inline: b.is_atomic_inline(),
        background_propagated: false,
        is_flex_item: false,
        is_grid_item: false,
        transform: None,
        borders_collapsed: false,
        collapsed_borders: None,
        scroll_offset: Point::ZERO,
        sticky: None,
        abspos_slots: None,
        containing_block: None,
        grid_tracks: None,
        anchor_scroll: None,
        in_slot: false,
    }
}

fn intrinsic_fn<'c, 'a>(
    ctx: &'c std::cell::RefCell<&'c mut LayoutContext<'a>>,
    id: BoxId,
) -> impl Fn() -> IntrinsicSizes + 'c {
    move || {
        let mut c = ctx.borrow_mut();
        intrinsic_sizes(&mut c, id)
    }
}

/// [`sizing::block_widths`] with the box's intrinsic sizes computed on demand.
pub(crate) fn widths(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    cb_width: f32,
    cb_rtl: bool,
    mode: AutoWidth,
) -> Horizontal {
    let mut style = ctx.tree.get(id).style.clone();
    let is_table = ctx.tree.get(id).kind == BoxKind::Table;
    // An `auto` width with a fixed height and a preferred aspect ratio
    // (CSS Sizing 4 §5.1) is the transferred size.
    if sizing::box_ratio(&style).is_some() {
        let bp_h =
            sizing::border(&style).horizontal() + sizing::padding(&style, cb_width).horizontal();
        let bp_v = sizing::border(&style).vertical() + sizing::padding(&style, cb_width).vertical();
        if let Some(w) = sizing::ratio_width_from_height(&style, bp_h, bp_v) {
            let mut s = (*style).clone();
            let w = match s.box_sizing {
                rustomium_style::computed::BoxSizing::ContentBox => w,
                rustomium_style::computed::BoxSizing::BorderBox => w + bp_h,
            };
            s.width = rustomium_style::computed::Size::LengthPercentage(
                rustomium_style::computed::LengthPercentage::px(w),
            );
            style = Arc::new(s);
        }
    }
    // A box with orthogonal contents is sized like a table: its auto
    // width is its contents' block size (CSS Writing Modes 4 §7.3).
    let orthogonal = ctx.tree.root() != Some(id)
        && ctx
            .wm
            .as_ref()
            .and_then(|w| w.boundaries.get(&id))
            .is_some_and(|b| b.orthogonal());
    let cell = std::cell::RefCell::new(ctx);
    let f = intrinsic_fn(&cell, id);
    if orthogonal && sizing::width_is_auto(&style) && !style.width_stretch {
        let mut h = sizing::block_widths(&style, cb_width, cb_rtl, AutoWidth::ShrinkToFit, &f);
        let bp = h.border.horizontal() + h.padding.horizontal();
        let content = {
            let mut c = cell.borrow_mut();
            crate::intrinsic::content_sizes(&mut c, id).max
        };
        let min = sizing::specified_size(
            style.min_width,
            Some(cb_width),
            style.box_sizing,
            bp,
            None,
            0.0,
        )
        .unwrap_or(0.0);
        let max = sizing::specified_max(
            style.max_width,
            Some(cb_width),
            style.box_sizing,
            bp,
            None,
            0.0,
        );
        h.content_width = sizing::clamp(content, min, max);
        if mode != AutoWidth::Fill {
            return h;
        }
        let (l, r) = sizing::solve_margins(&style, cb_width, cb_rtl, h.content_width, bp);
        h.margin_left = l;
        h.margin_right = r;
        return h;
    }
    if !is_table {
        return sizing::block_widths(&style, cb_width, cb_rtl, mode, &f);
    }
    // Tables: an `auto` width is shrink-to-fit even for block-level tables,
    // and the used width is never below the minimum content width
    // (CSS 2 §17.5.2, CSS Tables 3 §3.9.3). Auto margins still center.
    let auto = sizing::width_is_auto(&style);
    let m = if mode == AutoWidth::Fill && auto {
        AutoWidth::ShrinkToFit
    } else {
        mode
    };
    let mut h = sizing::block_widths(&style, cb_width, cb_rtl, m, &f);
    let bp = h.border.horizontal() + h.padding.horizontal();
    let min = f().min;
    if h.content_width + bp < min {
        h.content_width = (min - bp).max(0.0);
    }
    if mode == AutoWidth::Fill {
        let (l, r) = sizing::solve_margins(&style, cb_width, cb_rtl, h.content_width, bp);
        h.margin_left = l;
        h.margin_right = r;
    }
    h
}

/// [`widths`] of a block-level box in normal flow: it fills its containing
/// block, but an `auto` width of a `<button>` is `fit-content` (HTML
/// Rendering §15.5.2, button layout), whatever its `display`.
fn in_flow_widths(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    cb_width: f32,
    cb_rtl: bool,
) -> Horizontal {
    let b = ctx.tree.get(id);
    if !b.is_button || !sizing::width_is_auto(&b.style) || b.style.width_stretch {
        return widths(ctx, id, cb_width, cb_rtl, AutoWidth::Fill);
    }
    let style = b.style.clone();
    let mut h = widths(ctx, id, cb_width, cb_rtl, AutoWidth::ShrinkToFit);
    let bp = h.border.horizontal() + h.padding.horizontal();
    let (l, r) = sizing::solve_margins(&style, cb_width, cb_rtl, h.content_width, bp);
    h.margin_left = l;
    h.margin_right = r;
    h
}

/// Lays out `id` as the root of an independent formatting context with the
/// given horizontal metrics. The fragment's border box is at `(0, 0)`;
/// pending absolutely positioned descendants are relative to it.
///
/// `forced_height` overrides the content height (absolute positioning with
/// both `top` and `bottom`).
/// `forced_definite` says whether a forced height counts as definite for
/// percentages inside (a flexed main size of a column item in an indefinite
/// container does not, CSS Flexbox 1 §9.8); with no forced height, `false`
/// measures contents with the box's own height treated as indefinite.
pub(crate) fn layout_bfc_root(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    // An independent formatting context's layout depends only on its
    // subtree and these inputs: keep it if neither changed.
    if let Some(bd) = ctx.wm.as_ref().and_then(|w| w.boundaries.get(&id).copied()) {
        return crate::writing_mode::layout_boundary(ctx, id, bd, h, cb, forced_height);
    }
    let inputs = crate::incremental::FcInputs {
        h: *h,
        cb,
        forced_height,
        forced_definite,
    };
    let cacheable = ctx.cacheable(id);
    if cacheable && let Some(kept) = ctx.kept_fc(id, &inputs) {
        return kept;
    }
    let r = layout_bfc_root_uncached(ctx, id, h, cb, forced_height, forced_definite);
    if cacheable {
        ctx.record_fc(id, inputs, &r);
    }
    r
}

fn layout_bfc_root_uncached(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    // Boxed results (one temporary for all kinds) keep this frame small:
    // it is on the recursion path of every nested formatting context.
    if let Some(r) = layout_container_boxed(ctx, id, h, cb, forced_height, forced_definite) {
        return *r;
    }
    let style = ctx.tree.get(id).style.clone();
    let margins = sizing::margins_auto_zero(&style, cb.width);
    let bp_v = h.border.vertical() + h.padding.vertical();
    // A forced height that is not definite (a flexed column item in an
    // indefinite container, or a content-size measurement) hides the box's
    // own `height` as well.
    let child_cb_height = match forced_height {
        _ if !forced_definite => None,
        Some(f) => Some(f),
        None => sizing::definite_height_or_ratio(
            &style,
            cb.height,
            bp_v,
            h.content_width,
            h.border.horizontal() + h.padding.horizontal(),
        ),
    };
    let content_top = h.border.top + h.padding.top;
    let content_x = h.border.left + h.padding.left;
    let mut bfc = Bfc::default();
    if let Some(c) = style.line_clamp() {
        bfc.clamp = Some(Box::new(Clamp {
            remaining: c.lines,
            ellipsis: c.ellipsis,
            done: false,
            path: Vec::new(),
        }));
    }
    let mut flow = Flow {
        cursor_y: content_top,
        strut: Strut::default(),
        resolved_at: Some(content_top),
        leading: Strut::default(),
        unresolved_reads: false,
    };
    let mut children = Vec::new();
    let mut pending = Vec::new();
    let mut baseline = None;
    let child_cb = Cb {
        width: h.content_width,
        height: child_cb_height,
        rtl: style.direction == rustomium_style::computed::Direction::Rtl,
    };
    let mut column_rules = Vec::new();
    if crate::multicol::is_multicol_container(ctx, id) {
        // Columns are limited by a definite height, else by `max-height`.
        let limit = child_cb_height.or_else(|| {
            sizing::specified_max(
                style.max_height,
                cb.height,
                style.box_sizing,
                bp_v,
                None,
                0.0,
            )
        });
        let (h, rules) = crate::multicol::layout_columns(
            ctx,
            id,
            content_x,
            content_top,
            child_cb,
            limit,
            &mut children,
            &mut pending,
            &mut baseline,
        );
        flow.cursor_y = content_top + h;
        column_rules = rules;
    } else {
        layout_contents(
            ctx,
            id,
            &mut bfc,
            &mut flow,
            content_x,
            child_cb,
            &mut children,
            &mut pending,
            &mut baseline,
        );
    }
    let mut auto_h = flow.hypothetical_y() - content_top;
    // (A line-clamp container's height ends after its last line.)
    if let Some(fb) = bfc.floats.max_bottom()
        && bfc.clamp.is_none()
    {
        auto_h = auto_h.max(fb - content_top);
    }
    let content_h = match forced_height {
        Some(f) => f,
        None => sizing::used_height_or_ratio(
            &style,
            cb.height,
            bp_v,
            auto_h.max(0.0),
            h.content_width,
            h.border.horizontal() + h.padding.horizontal(),
        ),
    };
    if ctx.tree.get(id).is_button {
        let dy = button_content_offset(&style, content_h - auto_h.max(0.0));
        if dy > 0.0 {
            for c in &mut children {
                c.translate(0.0, dy);
            }
            for r in &mut column_rules {
                r.rect = r.rect.translate(0.0, dy);
            }
            offset_pending(&mut pending, 0.0, dy);
            baseline = baseline.map(|b| b + dy);
        }
    }
    let rect = Rect::new(
        0.0,
        0.0,
        h.content_width + h.border.horizontal() + h.padding.horizontal(),
        content_h + bp_v,
    );
    let mut frag = new_box_fragment(
        ctx,
        id,
        BoxFragmentKind::Block,
        rect,
        h,
        (margins.top, margins.bottom),
    );
    frag.children = children.into();
    frag.baseline = baseline;
    if !column_rules.is_empty() {
        // Column rules are painted as border segments (see `multicol`).
        frag.collapsed_borders = Some(Arc::new(column_rules));
    }
    claim_abspos_slots(ctx, &mut frag, id, &mut pending);
    if let Some(legend) = ctx.tree.get(id).rendered_legend
        && forced_height.is_none()
    {
        place_rendered_legend(ctx, &mut frag, legend);
    }
    let pending = positioned::resolve_pending(ctx, &mut frag, pending);
    (frag, pending)
}

/// How far down the contents of a `<button>` that is a block container go,
/// with `free` space left in its content box: they are centred, also
/// without the browser's `align-content: center`, unless `align-content`
/// says otherwise (HTML Rendering §15.5.2, "button layout"). Contents
/// taller than the button start at its top.
fn button_content_offset(style: &ComputedValues, free: f32) -> f32 {
    use rustomium_style::computed::AlignKeyword as K;
    let factor = match style.align_content.keyword {
        K::Start
        | K::FlexStart
        | K::SelfStart
        | K::Baseline
        | K::Stretch
        | K::SpaceBetween
        | K::Left
        | K::Right => 0.0,
        K::End | K::FlexEnd | K::SelfEnd | K::LastBaseline => 1.0,
        _ => 0.5,
    };
    free.max(0.0) * factor
}

/// Flex, grid and table containers: their layout, boxed.
#[inline(never)]
fn layout_container_boxed(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> Option<Box<(BoxFragment, Vec<PendingAbs>)>> {
    Some(match ctx.tree.get(id).kind {
        BoxKind::Flex => flex::layout_flex_boxed(ctx, id, h, cb, forced_height, forced_definite),
        BoxKind::Table => table::layout_table_boxed(ctx, id, h, cb, forced_height, forced_definite),
        BoxKind::Grid => {
            crate::grid::layout_grid_boxed(ctx, id, h, cb, forced_height, forced_definite)
        }
        _ => return None,
    })
}

/// Moves a fieldset's rendered legend (laid out as its first in-flow
/// child) into the top border and pulls the rest of the contents up: the
/// border box starts at the legend's top, the top border runs through the
/// legend's middle with a gap for it (HTML Rendering §15.3.12).
fn place_rendered_legend(
    ctx: &mut LayoutContext<'_>,
    frag: &mut BoxFragment,
    legend: rustomium_dom::NodeId,
) {
    let Some(i) = frag.children.iter().position(
        |c| matches!(c, Fragment::Box(b) if b.node == Some(legend) && b.pseudo.is_none()),
    ) else {
        return;
    };
    let (outer_top, outer_h, x0, x1) = match &frag.children[i] {
        Fragment::Box(b) => (
            b.rect.y - b.margin.top,
            b.rect.height + b.margin.vertical(),
            b.rect.x,
            b.rect.x + b.rect.width,
        ),
        _ => return,
    };
    let bt = frag.border.top;
    let new_top = if outer_h >= bt {
        0.0
    } else {
        (bt - outer_h) / 2.0
    };
    let legend_dy = new_top - outer_top;
    let content_dy = outer_h.max(bt) - bt - outer_h;
    for (k, c) in frag.children.iter_mut().enumerate() {
        let dy = if k == i { legend_dy } else { content_dy };
        c.translate(0.0, dy);
    }
    // (And the column rules of a multicol fieldset.)
    if let Some(rules) = &mut frag.collapsed_borders
        && !frag.borders_collapsed
    {
        for r in Arc::make_mut(rules) {
            r.rect = r.rect.translate(0.0, content_dy);
        }
    }
    frag.rect.height = (frag.rect.height + content_dy).max(outer_h.max(bt));
    if let Some(node) = frag.node {
        ctx.legend_gaps.insert(
            node,
            crate::fragment::LegendGap {
                border_offset: ((outer_h - bt) / 2.0).max(0.0),
                x0,
                x1,
            },
        );
    }
}

/// The slots of the absolutely positioned children `abspos` of flex or grid
/// container `id` among its item fragments (`items`, the items' boxes in
/// fragment order): each sits before the first item fragment that follows
/// it in tree order, or last. Set as [`PendingAbs::slot`] so that
/// [`claim_abspos_slots`] records them and the boxes are painted and hit in
/// the container's stacking context (in tree order), as children of a
/// block container are.
pub(crate) fn container_abspos_slots(
    ctx: &LayoutContext<'_>,
    id: BoxId,
    items: &[BoxId],
    abspos: &[BoxId],
) -> Vec<Option<(BoxId, u32)>> {
    if abspos.is_empty() {
        return Vec::new();
    }
    let tree_index: std::collections::HashMap<BoxId, usize> = ctx
        .tree
        .get(id)
        .children
        .iter()
        .enumerate()
        .map(|(i, &c)| (c, i))
        .collect();
    let item_pos: Vec<usize> = items
        .iter()
        .map(|c| tree_index.get(c).copied().unwrap_or(usize::MAX))
        .collect();
    abspos
        .iter()
        .map(|a| {
            let at = tree_index.get(a).copied()?;
            let index = item_pos.iter().position(|&p| p > at).unwrap_or(items.len());
            Some((id, u32::try_from(index).unwrap_or(u32::MAX)))
        })
        .collect()
}

/// Records in `frag` (the fragment of block container `id`) where its
/// absolutely positioned children in `pending` sit among its child
/// fragments (see [`BoxFragment::abspos_slots`]).
pub(crate) fn claim_abspos_slots(
    ctx: &LayoutContext<'_>,
    frag: &mut BoxFragment,
    id: BoxId,
    pending: &mut [PendingAbs],
) {
    let clips = frag.clips_overflow() && !frag.confines_escaping();
    let mut slots = Vec::new();
    for p in pending.iter_mut() {
        let Some((parent, index)) = p.slot else {
            continue;
        };
        if parent != id {
            continue;
        }
        p.slot = None;
        let b = ctx.tree.get(p.box_id);
        // Painted at a slot inside a clipping box, the box would be clipped.
        if let Some(node) = b.node
            && !clips
        {
            slots.push(crate::fragment::AbsposSlot {
                index,
                node,
                pseudo: b.pseudo,
            });
            p.in_slot = true;
        }
    }
    if !slots.is_empty() {
        frag.abspos_slots = Some(Box::new(slots));
    }
}

/// Lays out the children of block container `id` in the current BFC.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_contents(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    flow: &mut Flow,
    content_x: f32,
    cb: Cb,
    out: &mut Vec<Fragment>,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) {
    match ctx.tree.get(id).kind {
        BoxKind::BlockFlow => {
            layout_block_children(ctx, id, bfc, flow, content_x, cb, out, pending, baseline)
        }
        BoxKind::InlineFlow => {
            inline::layout_inline_content(ctx, id, bfc, flow, content_x, cb, out, pending, baseline)
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_block_children(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    flow: &mut Flow,
    content_x: f32,
    cb: Cb,
    out: &mut Vec<Fragment>,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) {
    let all = 0..ctx.tree.get(id).children.len();
    layout_block_children_in(
        ctx, id, all, bfc, flow, content_x, cb, out, pending, baseline,
    );
}

/// [`layout_block_children`] for the children of `id` in `range` (the
/// column sets of a multi-column container, between its spanners).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_block_children_in(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    range: std::ops::Range<usize>,
    bfc: &mut Bfc,
    flow: &mut Flow,
    content_x: f32,
    cb: Cb,
    out: &mut Vec<Fragment>,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) {
    let tree = ctx.tree;
    let children = tree.get(id).children.get(range.clone()).unwrap_or_default();
    for (index, &child) in children
        .iter()
        .enumerate()
        .map(|(i, c)| (i + range.start, c))
    {
        let cbox = tree.get(child);
        if bfc.clamp.as_ref().is_some_and(|c| c.done) && !cbox.is_absolutely_positioned() {
            // After the clamp point: discarded (absolutely positioned
            // boxes stay, at the end of the content).
            continue;
        }
        if cbox.is_absolutely_positioned() {
            flow.note_unresolved_read();
            let static_align = self_static_align(
                Some(&tree.get(id).style),
                &cbox.style,
                cb.rtl,
                cb.width,
                0.0,
            );
            // In an `rtl` parent the static position is its content box's
            // right edge (unless aligned in the content box).
            let static_rtl = cb.rtl && static_align.is_none();
            let x = if static_rtl {
                content_x + cb.width
            } else {
                content_x
            };
            pending.push(PendingAbs {
                box_id: child,
                static_pos: Point::new(x, flow.hypothetical_y()),
                fixed: cbox.style.position == Position::Fixed,
                static_rtl,
                static_align,
                slot: Some((id, u32::try_from(out.len()).unwrap_or(u32::MAX))),
                in_slot: false,
                crossed_clip: false,
                nested: false,
                confined: false,
            });
            continue;
        }
        if cbox.is_float() {
            flow.note_unresolved_read();
            let min_y = flow.hypothetical_y();
            let (frag, mut pend) = layout_float(ctx, child, bfc, min_y, content_x, cb);
            pending.append(&mut pend);
            out.push(Fragment::Box(frag));
            continue;
        }
        if let Some(c) = &mut bfc.clamp {
            c.path.push((id, index));
        }
        // Independent formatting contexts skip `layout_in_flow_block`'s
        // (large) frame: this is the recursion path of nested BFC roots.
        let (frag, mut pend) = if is_in_flow_bfc_root(ctx, child) {
            layout_in_flow_bfc_root(ctx, child, bfc, flow, content_x, cb)
        } else {
            layout_in_flow_block(ctx, child, bfc, flow, content_x, cb)
        };
        if let Some(c) = &mut bfc.clamp {
            c.path.pop();
        }
        if let Some(b) = frag.baseline {
            *baseline = Some(frag.rect.y + b);
        }
        pending.append(&mut pend);
        out.push(Fragment::Box(frag));
    }
}

/// Lays out and places a float. Returns its fragment in BFC coordinates and
/// pending abspos descendants in BFC coordinates.
pub(crate) fn layout_float(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    min_y: f32,
    content_x: f32,
    cb: Cb,
) -> (BoxFragment, Vec<PendingAbs>) {
    let (mut frag, mut pending) = layout_atomic(ctx, id, cb);
    let side = ctx.tree.get(id).style.float;
    let m = frag.margin;
    let rect = bfc.floats.place(
        side,
        (frag.rect.width + m.horizontal()).max(0.0),
        (frag.rect.height + m.vertical()).max(0.0),
        min_y,
        content_x,
        content_x + cb.width,
    );
    let (dx, dy) = relative_offset(&ctx.tree.get(id).style, cb);
    let x = rect.x + m.left + dx;
    let y = rect.y + m.top + dy;
    frag.translate(x, y);
    offset_pending(&mut pending, x, y);
    (frag, pending)
}

/// Lays out a box that is sized like an atomic inline: floats, inline-blocks
/// and inline replaced elements (shrink-to-fit width). The border box is at
/// `(0, 0)`; margins are in `frag.margin`.
pub(crate) fn layout_atomic(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    cb: Cb,
) -> (BoxFragment, Vec<PendingAbs>) {
    if let BoxKind::Replaced(r) = ctx.tree.get(id).kind {
        let style = ctx.tree.get(id).style.clone();
        let (w, hgt) = replaced::used_size(&style, &r, cb);
        let border = sizing::border(&style);
        let padding = sizing::padding(&style, cb.width);
        let m = sizing::margins_auto_zero(&style, cb.width);
        let h = Horizontal {
            content_width: w,
            margin_left: m.left,
            margin_right: m.right,
            border,
            padding,
        };
        let rect = Rect::new(
            0.0,
            0.0,
            w + border.horizontal() + padding.horizontal(),
            hgt + border.vertical() + padding.vertical(),
        );
        let mut frag = new_box_fragment(
            ctx,
            id,
            BoxFragmentKind::Replaced,
            rect,
            &h,
            (m.top, m.bottom),
        );
        if let Some(bl) = r.baseline {
            // Widget text stays vertically centred when the box is taller
            // or shorter than its natural height.
            let natural = r.intrinsic.map_or(hgt, |s| s.height);
            frag.baseline = Some(border.top + padding.top + (hgt - natural) / 2.0 + bl);
        }
        return (frag, Vec::new());
    }
    let h = widths(ctx, id, cb.width, cb.rtl, AutoWidth::ShrinkToFit);
    layout_bfc_root(ctx, id, &h, cb, None, true)
}

/// Applies clearance (CSS 2 §9.5.2): moves the flow below relevant floats.
/// Returns whether clearance was introduced.
///
/// `before` is the flow as it was before the box's top margin was pushed.
/// When the container's top is still unresolved (its top margin collapses
/// with its first children's), it is resolved there: margins of a box with
/// clearance do not collapse with its parent's (CSS 2 §8.3.1), so the
/// clearance moves the box inside its container, not the container (a
/// clearfix after floats makes the container contain them).
fn apply_clearance(style: &ComputedValues, bfc: &Bfc, flow: &mut Flow, before: &Flow) -> bool {
    bfc.floats.note_query(flow.hypothetical_y());
    if let Some(clear_y) = bfc.floats.clearance_y(style.clear)
        && flow.hypothetical_y() < clear_y
    {
        if flow.resolved_at.is_none() {
            flow.resolved_at = Some(before.hypothetical_y());
            flow.leading = before.leading;
        }
        flow.cursor_y = clear_y;
        flow.strut = Strut::default();
        return true;
    }
    false
}

/// Lays out an in-flow block-level box in the current BFC. The returned
/// fragment's rect and the pending list are in BFC coordinates.
pub(crate) fn layout_in_flow_block(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    flow: &mut Flow,
    cb_x: f32,
    cb: Cb,
) -> (BoxFragment, Vec<PendingAbs>) {
    let b = ctx.tree.get(id);
    let style = b.style.clone();
    if is_in_flow_bfc_root(ctx, id) {
        return layout_in_flow_bfc_root(ctx, id, bfc, flow, cb_x, cb);
    }
    // Unaffected by floats, a block's layout relative to its border box
    // depends only on its subtree and containing block: keep it if neither
    // changed (and it is still below every float).
    // (Not in a clamped BFC: its lines are counted.)
    if bfc.clamp.is_none()
        && let Some((e, pending)) = ctx.kept_block(id, cb)
        && let Some(r) = place_kept_block(&e, &style, pending, bfc, flow, cb_x)
    {
        return r;
    }
    let floats_before = bfc.floats.len();

    let h = in_flow_widths(ctx, id, cb.width, cb.rtl);
    let h = justify_block(ctx, id, &style, h, cb.width, cb.rtl);
    let mt = sizing::lpa(style.margin.top, cb.width).unwrap_or(0.0);
    let mb = sizing::lpa(style.margin.bottom, cb.width).unwrap_or(0.0);
    let (border, padding) = (h.border, h.padding);
    let bp_v = border.vertical() + padding.vertical();
    let bp_h = border.horizontal() + padding.horizontal();
    let definite = sizing::definite_height_or_ratio(&style, cb.height, bp_v, h.content_width, bp_h);

    let before = *flow;
    flow.push_margin(mt);
    let cleared = style.clear != rustomium_style::computed::Clear::None
        && apply_clearance(&style, bfc, flow, &before);
    let top_separated = border.top + padding.top > 0.0 || cleared;
    // Float queries of the contents (relative to the border box below).
    let outer_queries = bfc.floats.take_queries();

    let mut inner = if top_separated {
        let y = flow.resolve();
        Flow {
            cursor_y: y + border.top + padding.top,
            strut: Strut::default(),
            resolved_at: Some(y + border.top + padding.top),
            leading: Strut::default(),
            unresolved_reads: false,
        }
    } else {
        Flow {
            cursor_y: flow.cursor_y,
            strut: std::mem::take(&mut flow.strut),
            resolved_at: None,
            leading: Strut::default(),
            unresolved_reads: false,
        }
    };
    let border_x = cb_x + h.margin_left;
    let content_x = border_x + border.left + padding.left;
    let child_cb = Cb {
        width: h.content_width,
        height: definite,
        rtl: style.direction == rustomium_style::computed::Direction::Rtl,
    };
    let mut children = Vec::new();
    let mut pending = Vec::new();
    let mut baseline = None;
    layout_contents(
        ctx,
        id,
        bfc,
        &mut inner,
        content_x,
        child_cb,
        &mut children,
        &mut pending,
        &mut baseline,
    );

    let min_h = sizing::specified_size(
        style.min_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let bottom_separated = border.bottom + padding.bottom > 0.0;
    let collapse_through = !top_separated
        && inner.resolved_at.is_none()
        && !bottom_separated
        && definite.unwrap_or(0.0) <= 0.0
        && min_h <= 0.0;

    let (border_top_y, content_h);
    let mut trailing = Strut::default();
    // The contents read the incoming margins: so did this container while
    // its own flow is unresolved.
    if !top_separated && (inner.unresolved_reads || collapse_through) {
        flow.note_unresolved_read();
    }
    if collapse_through {
        // Top and bottom margins adjoin (CSS 2 §8.3.1): the box sits where
        // its top border edge would be; all margins carry on.
        border_top_y = inner.hypothetical_y();
        content_h = 0.0;
        flow.strut = inner.strut;
        if flow.resolved_at.is_none() {
            flow.leading.merge(inner.leading);
        }
        flow.push_margin(mb);
    } else {
        border_top_y = if top_separated {
            inner.resolved_at.unwrap_or(inner.cursor_y) - border.top - padding.top
        } else if let Some(y) = inner.resolved_at {
            y
        } else {
            // Empty but not collapsing through: resolve margins at its top.
            let y = inner.hypothetical_y();
            inner.cursor_y = y;
            inner.strut = Strut::default();
            inner.resolved_at = Some(y);
            y
        };
        if flow.resolved_at.is_none() {
            if !top_separated {
                flow.leading.merge(inner.leading);
            }
            flow.resolved_at = Some(border_top_y);
        }
        let content_top = border_top_y + border.top + padding.top;
        let auto_h = if definite.is_some() || bottom_separated {
            inner.hypothetical_y() - content_top
        } else {
            inner.cursor_y - content_top
        };
        content_h = sizing::used_height_or_ratio(
            &style,
            cb.height,
            bp_v,
            auto_h.max(0.0),
            h.content_width,
            bp_h,
        );
        let carries =
            definite.is_none() && !bottom_separated && content_h <= auto_h.max(0.0) + 0.001;
        flow.cursor_y = content_top + content_h + border.bottom + padding.bottom;
        trailing = if carries {
            inner.strut
        } else {
            Strut::default()
        };
        flow.strut = trailing;
        flow.push_margin(mb);
    }

    let rect = Rect::new(
        border_x,
        border_top_y,
        h.content_width + border.horizontal() + padding.horizontal(),
        content_h + bp_v,
    );
    let mut frag = new_box_fragment(ctx, id, BoxFragmentKind::Block, rect, &h, (mt, mb));
    for c in &mut children {
        c.translate(-rect.x, -rect.y);
    }
    frag.children = children.into();
    frag.baseline = baseline.map(|b| b - rect.y);
    claim_abspos_slots(ctx, &mut frag, id, &mut pending);
    offset_pending(&mut pending, -rect.x, -rect.y);
    let mut pending = positioned::resolve_pending(ctx, &mut frag, pending);
    let (dx, dy) = relative_offset(&style, cb);
    frag.translate(dx, dy);
    let queries = bfc.floats.take_queries();
    if let Some(q) = outer_queries.into_iter().chain(queries).reduce(f32::min) {
        bfc.floats.note_query(q);
    }
    let unaffected = match (bfc.floats.max_bottom(), queries) {
        (Some(fb), Some(q)) => fb <= q,
        _ => true,
    };
    if bfc.floats.len() == floats_before
        && unaffected
        && !collapse_through
        && !cleared
        && bfc.clamp.is_none()
    {
        ctx.record_block(
            id,
            crate::incremental::BlockEntry {
                cb,
                frag: frag.clone(),
                offset: (frag.rect.x - border_x, frag.rect.y - border_top_y),
                margin_left: h.margin_left,
                mt,
                mb,
                top_separated,
                incoming: (!top_separated && inner.unresolved_reads).then_some(before.strut),
                leading: inner.leading,
                trailing,
                queries: queries.map(|q| q - border_top_y),
                pending: pending.clone(),
            },
        );
    }
    offset_pending(&mut pending, frag.rect.x, frag.rect.y);
    (frag, pending)
}

/// Places a kept layout of in-flow block `e` (laid out with the same
/// containing block, in a block formatting context without floats, as
/// now) at the current position of `flow`: the margin collapsing and flow
/// updates of [`layout_in_flow_block`], without laying out the contents.
/// `pending` is relative to the block's border box.
fn place_kept_block(
    e: &crate::incremental::BlockEntry,
    style: &ComputedValues,
    mut pending: Vec<PendingAbs>,
    bfc: &Bfc,
    flow: &mut Flow,
    cb_x: f32,
) -> Option<(BoxFragment, Vec<PendingAbs>)> {
    // Laid out after other incoming margins, which its contents read.
    if let Some(s) = e.incoming {
        if !s.same(flow.strut) {
            return None;
        }
        flow.note_unresolved_read();
    }
    let clears = style.clear != rustomium_style::computed::Clear::None;
    if clears || e.queries.is_some() {
        let mut s = flow.strut;
        s.push(e.mt);
        let hypothetical = flow.cursor_y + s.resolve();
        if !e.top_separated {
            s.merge(e.leading);
        }
        let top = flow.cursor_y + s.resolve();
        // Still below every float: the block's own clearance and the
        // contents' float queries (as when it was laid out) see none.
        if let Some(fb) = bfc.floats.max_bottom()
            && ((clears && hypothetical < fb) || e.queries.is_some_and(|q| top + q < fb))
        {
            return None;
        }
        // The queries are noted with or without floats: a block laid out
        // around this one keeps them in its entry, which a later pass,
        // with a float above, checks.
        if clears {
            bfc.floats.note_query(hypothetical);
        }
        if let Some(q) = e.queries {
            bfc.floats.note_query(top + q);
        }
    }
    flow.push_margin(e.mt);
    let border_top_y = if e.top_separated {
        flow.resolve()
    } else {
        let mut s = std::mem::take(&mut flow.strut);
        s.merge(e.leading);
        if flow.resolved_at.is_none() {
            flow.leading.merge(e.leading);
        }
        flow.cursor_y + s.resolve()
    };
    if flow.resolved_at.is_none() {
        flow.resolved_at = Some(border_top_y);
    }
    flow.cursor_y = border_top_y + e.frag.rect.height;
    flow.strut = e.trailing;
    flow.push_margin(e.mb);
    let mut frag = e.frag.clone();
    frag.rect.x = cb_x + e.margin_left + e.offset.0;
    frag.rect.y = border_top_y + e.offset.1;
    offset_pending(&mut pending, frag.rect.x, frag.rect.y);
    Some((frag, pending))
}

/// Whether in-flow block-level `id` is laid out as an independent
/// formatting context root (or a replaced box). A fieldset with a rendered
/// legend is one, so its legend can be placed in its border.
fn is_in_flow_bfc_root(ctx: &LayoutContext<'_>, id: BoxId) -> bool {
    let b = ctx.tree.get(id);
    matches!(b.kind, BoxKind::Replaced(_))
        || establishes_bfc(&b.style)
        || !b.is_block_container()
        || b.rendered_legend.is_some()
        // (HTML Rendering §15.5.2.)
        || b.is_button
}

/// An in-flow block-level box that establishes a new BFC (or is replaced):
/// its border box avoids floats (CSS 2 §9.5).
fn layout_in_flow_bfc_root(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    flow: &mut Flow,
    cb_x: f32,
    cb: Cb,
) -> (BoxFragment, Vec<PendingAbs>) {
    let style: Arc<ComputedValues> = ctx.tree.get(id).style.clone();
    let replaced = match ctx.tree.get(id).kind {
        BoxKind::Replaced(r) => Some(r),
        _ => None,
    };
    let mt = sizing::lpa(style.margin.top, cb.width).unwrap_or(0.0);
    let mb = sizing::lpa(style.margin.bottom, cb.width).unwrap_or(0.0);
    let before = *flow;
    flow.push_margin(mt);
    if style.clear != rustomium_style::computed::Clear::None {
        apply_clearance(&style, bfc, flow, &before);
    }
    let mut y = flow.resolve();
    // (Placed beside floats; see `incremental` for why queries are noted.)
    bfc.floats.note_query(y);

    let compute_h = |ctx: &mut LayoutContext<'_>, width: f32| -> Horizontal {
        match &replaced {
            Some(r) => {
                let (w, _) = replaced::used_size(
                    &style,
                    r,
                    Cb {
                        width,
                        height: cb.height,
                        rtl: cb.rtl,
                    },
                );
                replaced::block_level_horizontal(&style, width, w)
            }
            None => {
                let h = in_flow_widths(ctx, id, width, cb.rtl);
                justify_block(ctx, id, &style, h, width, cb.rtl)
            }
        }
    };
    let mut h = compute_h(ctx, cb.width);
    let mut x = cb_x;
    // Whether the box was moved or narrowed to fit beside floats.
    let mut beside_floats = false;
    let auto_left = style.margin.left == LengthPercentageAuto::Auto;
    let auto_right = style.margin.right == LengthPercentageAuto::Auto;
    if !bfc.floats.is_empty() {
        let auto_width = sizing::width_is_auto(&style) && replaced.is_none();
        for _ in 0..64 {
            let (l, r) = bfc.floats.available(y, y + 1.0, cb_x, cb_x + cb.width);
            if l <= cb_x + 0.01 && r >= cb_x + cb.width - 0.01 {
                break;
            }
            let avail = (r - l).max(0.0);
            beside_floats = true;
            if auto_width {
                h = compute_h(ctx, avail);
                x = l;
                break;
            }
            let needed = h.content_width + h.border.horizontal() + h.padding.horizontal();
            if needed <= avail + 0.01 {
                x = l;
                // Auto margins share the space left beside the floats
                // (as in other engines; CSS 2 §9.5 leaves it open).
                let free = (avail - needed).max(0.0);
                h.margin_left = match (auto_left, auto_right) {
                    (true, true) => free / 2.0,
                    (true, false) => {
                        let mr = sizing::lpa(style.margin.right, cb.width).unwrap_or(0.0);
                        (free - mr).max(0.0)
                    }
                    _ => h.margin_left.min(free).max(0.0),
                };
                break;
            }
            match bfc.floats.next_bottom_after(y) {
                Some(nb) => y = nb,
                None => break,
            }
        }
        flow.cursor_y = y;
    }

    let (mut frag, mut pending) = match &replaced {
        Some(r) => {
            let (w, hgt) = replaced::used_size(&style, r, cb);
            let rect = Rect::new(
                0.0,
                0.0,
                w + h.border.horizontal() + h.padding.horizontal(),
                hgt + h.border.vertical() + h.padding.vertical(),
            );
            let mut hh = h;
            hh.content_width = w;
            (
                new_box_fragment(ctx, id, BoxFragmentKind::Replaced, rect, &hh, (mt, mb)),
                Vec::new(),
            )
        }
        None => layout_bfc_root(ctx, id, &h, cb, None, true),
    };
    frag.margin.top = mt;
    frag.margin.bottom = mb;
    let bx = x + h.margin_left;
    if beside_floats {
        // The used values of auto margins still satisfy CSS 2 §10.3.3 in
        // the containing block: they reach its content edges.
        if auto_left {
            frag.margin.left = bx - cb_x;
        }
        if auto_right {
            frag.margin.right = cb_x + cb.width - (bx + frag.rect.width);
        }
    }
    frag.translate(bx, y);
    flow.cursor_y = y + frag.rect.height;
    flow.strut = Strut::default();
    flow.push_margin(mb);
    if style.overflow_x != Overflow::Visible || style.overflow_y != Overflow::Visible {
        frag.baseline = None;
    }
    let (dx, dy) = relative_offset(&style, cb);
    frag.translate(dx, dy);
    offset_pending(&mut pending, frag.rect.x, frag.rect.y);
    (frag, pending)
}
