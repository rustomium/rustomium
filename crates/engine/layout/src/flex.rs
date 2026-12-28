//! Flex layout.
//!
//! CSS Flexible Box Layout Level 1, §9 (the layout algorithm):
//! <https://www.w3.org/TR/css-flexbox-1/#layout-algorithm>
//!
//! - §9.2 line length determination: flex base size and hypothetical main
//!   size (<https://www.w3.org/TR/css-flexbox-1/#algo-main-item>), with the
//!   automatic minimum size of §4.5
//!   (<https://www.w3.org/TR/css-flexbox-1/#min-size-auto>);
//! - §9.3 main size determination and line collection
//!   (<https://www.w3.org/TR/css-flexbox-1/#algo-line-break>);
//! - §9.7 resolving flexible lengths, the freeze loop
//!   (<https://www.w3.org/TR/css-flexbox-1/#resolve-flexible-lengths>);
//! - §9.4 cross size determination incl. `stretch` and baselines
//!   (<https://www.w3.org/TR/css-flexbox-1/#algo-cross-line>);
//! - §9.5 main-axis alignment with auto margins and `justify-content`,
//!   §9.6 cross-axis alignment with `align-self` and `align-content`
//!   (<https://www.w3.org/TR/css-flexbox-1/#algo-main-align>);
//! - §8.5 flex container baselines
//!   (<https://www.w3.org/TR/css-flexbox-1/#flex-baselines>);
//! - §9.9 intrinsic sizes (<https://www.w3.org/TR/css-flexbox-1/#intrinsic-sizes>),
//!   using the common "sum/max of contributions" approximation;
//! - CSS Box Alignment 3 for the keywords, `safe`/`unsafe` and `gap`
//!   (<https://www.w3.org/TR/css-align-3/>).
//!
//! Item fragments are emitted in `order`-modified document order, which is
//! also their painting order (§5.4). Horizontal writing modes only.
//!
//! The static position of absolutely positioned children is that of the
//! sole flex item (§4.1, <https://www.w3.org/TR/css-flexbox-1/#abspos-items>):
//! `justify-content` and `align-self` place their margin box in the content
//! box (`align-content` does not apply).
//!
//! Gaps: `visibility: collapse` items are laid out normally; `last baseline`
//! aligns like `flex-end`.

use std::sync::Arc;

use rustomium_style::computed::{
    AlignKeyword, Alignment, BoxSizing, ComputedValues, Direction, FlexBasis, FlexWrap,
    LengthPercentageAuto, Overflow, OverflowPosition, Position, Size,
};

use crate::block::{self, Cb, PendingAbs, layout_bfc_root, new_box_fragment, offset_pending};
use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment};
use crate::geom::{Edges, Point, Rect};
use crate::intrinsic::intrinsic_sizes;
use crate::positioned;
use crate::replaced;
use crate::sizing::{self, AutoWidth, Horizontal};

const EPS: f32 = 0.01;

/// A laid-out item fragment with the parameters it was laid out with.
struct Laid {
    frag: BoxFragment,
    pending: Vec<PendingAbs>,
    /// Content width it was laid out at.
    width: f32,
    /// Forced content height, if any.
    forced: Option<f32>,
    /// Whether the forced height was definite for percentages inside.
    definite: bool,
}

struct Item {
    id: BoxId,
    style: Arc<ComputedValues>,
    /// Margins with `auto` as 0; `auto_*` say which were `auto`.
    margin: Edges,
    auto_top: bool,
    auto_right: bool,
    auto_bottom: bool,
    auto_left: bool,
    border: Edges,
    padding: Edges,
    replaced: Option<crate::box_tree::Replaced>,
    /// The flex basis is a resolvable length (not `content`/`auto`).
    basis_definite: bool,
    // Main axis (content-box sizes).
    base: f32,
    hypo: f32,
    min_main: f32,
    max_main: f32,
    target: f32,
    frozen: bool,
    // Cross axis (content-box sizes).
    min_cross: f32,
    max_cross: f32,
    cross: f32,
    stretch: bool,
    align: Alignment,
    /// First baseline relative to the outer (margin box) cross-start edge.
    ascent: f32,
    laid: Option<Laid>,
    /// Final border-box position relative to the container's border box.
    pos: Point,
}

impl Item {
    fn bp_h(&self) -> f32 {
        self.border.horizontal() + self.padding.horizontal()
    }
    fn bp_v(&self) -> f32 {
        self.border.vertical() + self.padding.vertical()
    }
    fn bp_main(&self, row: bool) -> f32 {
        if row { self.bp_h() } else { self.bp_v() }
    }
    fn bp_cross(&self, row: bool) -> f32 {
        if row { self.bp_v() } else { self.bp_h() }
    }
    fn margin_main(&self, row: bool) -> f32 {
        if row {
            self.margin.horizontal()
        } else {
            self.margin.vertical()
        }
    }
    fn margin_cross(&self, row: bool) -> f32 {
        if row {
            self.margin.vertical()
        } else {
            self.margin.horizontal()
        }
    }
    fn outer_target(&self, row: bool) -> f32 {
        self.target + self.bp_main(row) + self.margin_main(row)
    }
    fn outer_hypo(&self, row: bool) -> f32 {
        self.hypo + self.bp_main(row) + self.margin_main(row)
    }
    fn outer_cross(&self, row: bool) -> f32 {
        self.cross + self.bp_cross(row) + self.margin_cross(row)
    }
    fn has_auto_cross_margin(&self, row: bool) -> bool {
        if row {
            self.auto_top || self.auto_bottom
        } else {
            self.auto_left || self.auto_right
        }
    }
    fn horizontal(&self, content_width: f32) -> Horizontal {
        Horizontal {
            content_width: content_width.max(0.0),
            margin_left: self.margin.left,
            margin_right: self.margin.right,
            border: self.border,
            padding: self.padding,
        }
    }
}

/// Line of items: index range into the sorted item list plus geometry.
struct Line {
    start: usize,
    end: usize,
    cross: f32,
    /// Cross-start offset of the line within the content box (cross-start relative).
    pos: f32,
}

/// The container's axes and directions.
#[derive(Clone, Copy)]
struct Axes {
    row: bool,
    /// Main-start is the physical right (row) / bottom (column) edge.
    main_reverse: bool,
    /// Cross-start is the physical bottom (row) / right (column) edge.
    cross_reverse: bool,
    /// `flex-direction` is a `*-reverse` value.
    dir_reverse: bool,
    wrap_reverse: bool,
    /// The container's main size is definite (flexed item sizes count as
    /// definite, CSS Flexbox 1 §9.8).
    main_definite: bool,
}

fn resolve_lpa(v: LengthPercentageAuto, basis: f32) -> (f32, bool) {
    match v {
        LengthPercentageAuto::Auto => (0.0, true),
        LengthPercentageAuto::LengthPercentage(l) => (sizing::lp(l, basis), false),
    }
}

fn is_scroll_container(style: &ComputedValues) -> bool {
    !matches!(style.overflow_x, Overflow::Visible | Overflow::Clip)
        || !matches!(style.overflow_y, Overflow::Visible | Overflow::Clip)
}

/// The first baseline of a laid-out box, relative to its border-box top:
/// the first in-flow line box or baseline-bearing child (CSS Inline 3 §4.2.1).
pub(crate) fn first_baseline(frag: &BoxFragment) -> Option<f32> {
    fn walk(children: &[Fragment], depth: usize) -> Option<f32> {
        if depth > crate::box_tree::MAX_DEPTH * 2 {
            return None;
        }
        for c in children {
            match c {
                Fragment::Line(l) => return Some(l.rect.y + l.baseline),
                Fragment::Box(b) => {
                    if b.is_float || b.is_abspos {
                        continue;
                    }
                    if b.kind == BoxFragmentKind::Replaced {
                        continue;
                    }
                    if b.is_flex_or_grid_item() || b.is_atomic_inline {
                        if let Some(bl) = b.baseline {
                            return Some(b.rect.y + bl);
                        }
                        continue;
                    }
                    if let Some(bl) = walk(&b.children, depth + 1) {
                        return Some(b.rect.y + bl);
                    }
                }
                Fragment::Text(_) => {}
            }
        }
        None
    }
    if frag.is_flex_or_grid_item() {
        return frag.baseline;
    }
    walk(&frag.children, 0)
}

/// Lays out the flex container `id` with the given horizontal metrics.
/// The fragment's border box is at `(0, 0)`; pending absolutely positioned
/// descendants are relative to it.
pub(crate) fn layout_flex(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    let style = ctx.tree.get(id).style.clone();
    let rtl = style.direction == Direction::Rtl;
    let direction = style.used_flex_direction();
    let row = direction.is_row();
    let wrap_reverse = style.flex_wrap == FlexWrap::WrapReverse;
    let mut axes = Axes {
        row,
        main_reverse: if row {
            direction.is_reverse() != rtl
        } else {
            direction.is_reverse()
        },
        cross_reverse: if row {
            wrap_reverse
        } else {
            wrap_reverse != rtl
        },
        dir_reverse: direction.is_reverse(),
        wrap_reverse,
        main_definite: false,
    };
    let margins = sizing::margins_auto_zero(&style, cb.width);
    let bp_v = h.border.vertical() + h.padding.vertical();
    let content_w = h.content_width;
    let definite_h = match forced_height {
        _ if !forced_definite => None,
        Some(f) => Some(f),
        None => sizing::definite_height(&style, cb.height, bp_v),
    };
    // A height from `aspect-ratio`: definite, unless the automatic
    // content-based minimum may grow it (CSS Sizing 4 §5.2); then it acts
    // as a minimum on the content height instead.
    let mut ratio_min = None;
    let definite_h = match definite_h {
        Some(d) => Some(d),
        None if forced_height.is_none() && forced_definite => {
            let r = sizing::ratio_height(
                &style,
                content_w,
                h.border.horizontal() + h.padding.horizontal(),
                bp_v,
                cb.height,
            );
            if r.is_some() && sizing::content_min_applies(&style) {
                ratio_min = r;
                None
            } else {
                r
            }
        }
        None => None,
    };
    let size_h = forced_height.or(definite_h);
    axes.main_definite = row || definite_h.is_some();
    let min_h = sizing::specified_size(
        style.min_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max_h = sizing::specified_max(
        style.max_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    );
    let content_x = h.border.left + h.padding.left;
    let content_y = h.border.top + h.padding.top;
    let child_cb = Cb {
        width: content_w,
        height: definite_h,
        rtl,
    };
    let gap_of =
        |g: Option<rustomium_style::computed::LengthPercentage>, basis: Option<f32>| match g {
            Some(l) if l.has_percentage() && basis.is_none() => l.px.max(0.0),
            Some(l) => sizing::lp(l, basis.unwrap_or(0.0)).max(0.0),
            None => 0.0,
        };
    let row_gap = gap_of(style.row_gap, definite_h);
    let column_gap = gap_of(style.column_gap, Some(content_w));
    let (main_gap, cross_gap) = if row {
        (column_gap, row_gap)
    } else {
        (row_gap, column_gap)
    };
    let main_def = if row { Some(content_w) } else { definite_h };
    // Sizes use a forced height even when it is not definite for percentages.
    let cross_def = if row { size_h } else { Some(content_w) };

    // ----- items (§9.1) -----
    let children = ctx.tree.get(id).children.clone();
    let mut abspos = Vec::new();
    let mut ids = Vec::with_capacity(children.len());
    for c in children {
        if ctx.tree.get(c).is_absolutely_positioned() {
            abspos.push(c);
        } else {
            ids.push(c);
        }
    }
    // `order`-modified document order (stable sort).
    ids.sort_by_key(|&c| ctx.tree.get(c).style.order);
    let mut items: Vec<Item> = ids
        .into_iter()
        .map(|c| new_item(ctx, c, &style, content_w))
        .collect();

    // ----- flex base size and hypothetical main size (§9.2) -----
    for it in &mut items {
        base_and_hypothetical(ctx, it, axes, main_def, content_w, child_cb);
    }

    // ----- line collection (§9.3) -----
    let line_limit = match if row { main_def } else { size_h } {
        Some(m) => m,
        None => max_h.unwrap_or(f32::INFINITY),
    };
    let mut lines: Vec<Line> = Vec::new();
    if style.flex_wrap == FlexWrap::Nowrap || items.is_empty() {
        lines.push(Line {
            start: 0,
            end: items.len(),
            cross: 0.0,
            pos: 0.0,
        });
    } else {
        let mut start = 0;
        let mut sum = 0.0;
        for (i, it) in items.iter().enumerate() {
            let outer = it.outer_hypo(row);
            if i > start && sum + main_gap + outer > line_limit + EPS {
                lines.push(Line {
                    start,
                    end: i,
                    cross: 0.0,
                    pos: 0.0,
                });
                start = i;
                sum = outer;
            } else {
                sum += if i > start { main_gap } else { 0.0 } + outer;
            }
        }
        lines.push(Line {
            start,
            end: items.len(),
            cross: 0.0,
            pos: 0.0,
        });
    }

    // ----- main size of the container -----
    let main_size = match if row { main_def } else { size_h } {
        Some(m) => m,
        None => {
            // Column container with an indefinite height: the largest line's
            // hypothetical outer sizes (max-content), clamped by min/max-height.
            let mut longest: f32 = 0.0;
            for l in &lines {
                let n = (l.end - l.start) as f32;
                let s: f32 = items[l.start..l.end]
                    .iter()
                    .map(|it| it.outer_hypo(row))
                    .sum::<f32>()
                    + main_gap * (n - 1.0).max(0.0);
                longest = longest.max(s);
            }
            sizing::clamp(longest, min_h, max_h)
        }
    };

    // ----- resolve flexible lengths (§9.7) -----
    for l in &lines {
        let n = (l.end - l.start) as f32;
        let gaps = main_gap * (n - 1.0).max(0.0);
        resolve_flexible_lengths(&mut items[l.start..l.end], main_size - gaps, row);
    }

    // ----- hypothetical cross sizes (§9.4 step 7) -----
    for it in &mut items {
        hypothetical_cross(ctx, it, axes, content_w, child_cb);
    }

    // ----- line cross sizes (§9.4 step 8) -----
    let single_line = style.flex_wrap == FlexWrap::Nowrap;
    for l in &mut lines {
        if single_line && let Some(c) = cross_def {
            l.cross = c;
            continue;
        }
        let mut max_outer: f32 = 0.0;
        let mut max_ascent: f32 = 0.0;
        let mut max_descent: f32 = 0.0;
        for it in &items[l.start..l.end] {
            if row && is_baseline(it.align) && !it.has_auto_cross_margin(row) {
                max_ascent = max_ascent.max(it.ascent);
                max_descent = max_descent.max(it.outer_cross(row) - it.ascent);
            } else {
                max_outer = max_outer.max(it.outer_cross(row));
            }
        }
        l.cross = max_outer.max(max_ascent + max_descent);
        if single_line {
            // Clamp to the container's min/max cross size (row: height).
            if row {
                l.cross = sizing::clamp(l.cross, min_h, max_h);
            }
        }
    }

    // ----- align-content: stretch (§9.4 step 9.6.15 / CSS Align 3) -----
    let n_lines = lines.len() as f32;
    if let Some(cdef) = cross_def
        && !single_line
        && matches!(
            style.align_content.keyword,
            AlignKeyword::Normal | AlignKeyword::Stretch
        )
    {
        let used: f32 = lines.iter().map(|l| l.cross).sum::<f32>() + cross_gap * (n_lines - 1.0);
        let extra = cdef - used;
        if extra > 0.0 && n_lines > 0.0 {
            for l in &mut lines {
                l.cross += extra / n_lines;
            }
        }
    }

    // ----- container cross size -----
    let cross_size = match cross_def {
        Some(c) => c,
        None => {
            let sum: f32 =
                lines.iter().map(|l| l.cross).sum::<f32>() + cross_gap * (n_lines - 1.0).max(0.0);
            // Only rows reach here (columns have a definite width).
            sizing::clamp(sum, min_h, max_h)
        }
    };

    // ----- stretch (§9.4 step 11) and final item layout -----
    for l in &lines {
        for it in &mut items[l.start..l.end] {
            if it.stretch {
                let stretched = (l.cross - it.margin_cross(row) - it.bp_cross(row)).max(0.0);
                it.cross = sizing::clamp(stretched, it.min_cross, Some(it.max_cross));
            }
            final_layout(ctx, it, axes, child_cb);
        }
    }

    // ----- main-axis alignment (§9.5) -----
    for l in &lines {
        align_main(
            &mut items[l.start..l.end],
            &style,
            axes,
            main_size,
            main_gap,
        );
    }

    // ----- align-content: line positions (§9.6 step 15) -----
    {
        let used: f32 =
            lines.iter().map(|l| l.cross).sum::<f32>() + cross_gap * (n_lines - 1.0).max(0.0);
        let free = cross_size - used;
        let kw = normalize_content(style.align_content, free, lines.len(), axes.wrap_reverse);
        let (mut cursor, spacing) = distribute(kw, free, lines.len());
        for l in &mut lines {
            l.pos = cursor;
            cursor += l.cross + spacing + cross_gap;
        }
    }

    // ----- cross-axis alignment (§9.6 steps 13–14) -----
    for l in &lines {
        align_cross(&mut items[l.start..l.end], l, axes, cross_size);
    }

    // ----- fragments -----
    let mut frag_children = Vec::with_capacity(items.len() + abspos.len());
    let mut child_ids = Vec::with_capacity(items.len());
    let mut pending = Vec::new();
    let mut baseline = None;
    let first_line_baseline_item = lines.first().and_then(|l| {
        let slice = &items[l.start..l.end];
        slice
            .iter()
            .position(|it| row && is_baseline(it.align) && !it.has_auto_cross_margin(row))
            .or(if slice.is_empty() { None } else { Some(0) })
            .map(|p| l.start + p)
    });
    for (i, it) in items.iter_mut().enumerate() {
        let Some(laid) = it.laid.take() else {
            continue;
        };
        let mut frag = laid.frag;
        let mut pend = laid.pending;
        frag.is_flex_item = true;
        frag.margin = it.margin;
        let x = content_x + it.pos.x;
        let y = content_y + it.pos.y;
        let (dx, dy) = block::relative_offset(&it.style, child_cb);
        frag.translate(x + dx, y + dy);
        if first_line_baseline_item == Some(i) {
            baseline = first_baseline(&frag).map(|b| b + y);
        }
        offset_pending(&mut pend, frag.rect.x, frag.rect.y);
        pending.append(&mut pend);
        frag_children.push(Fragment::Box(frag));
        child_ids.push(it.id);
    }
    let content_h = if row { cross_size } else { main_size };
    let content_h = match forced_height {
        Some(f) => f,
        None => content_h.max(ratio_min.unwrap_or(0.0)),
    };
    // The static position is that of the sole flex item of a container of
    // the used size (§4.1): the content box, aligned per `justify-content`
    // and `align-self`.
    let slots = block::container_abspos_slots(ctx, id, &child_ids, &abspos);
    for (a, slot) in abspos.into_iter().zip(slots) {
        let ast = ctx.tree.get(a).style.clone();
        let fixed = ast.position == Position::Fixed;
        pending.push(PendingAbs {
            box_id: a,
            static_pos: Point::new(content_x, content_y),
            fixed,
            static_rtl: false,
            static_align: Some(static_align(&style, &ast, axes, rtl, content_w, content_h)),
            slot,
            in_slot: false,
            crossed_clip: false,
            nested: false,
            confined: false,
        });
    }
    let rect = Rect::new(
        0.0,
        0.0,
        content_w + h.border.horizontal() + h.padding.horizontal(),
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
    frag.children = frag_children.into();
    frag.baseline = baseline;
    block::claim_abspos_slots(ctx, &mut frag, id, &mut pending);
    let pending = positioned::resolve_pending(ctx, &mut frag, pending);
    (frag, pending)
}

fn new_item(
    ctx: &mut LayoutContext<'_>,
    c: BoxId,
    container: &ComputedValues,
    content_w: f32,
) -> Item {
    let b = ctx.tree.get(c);
    let s = b.style.clone();
    let replaced = match b.kind {
        BoxKind::Replaced(r) => Some(r),
        _ => None,
    };
    // Percentage margins and padding refer to the container's inline size.
    let (mt, auto_top) = resolve_lpa(s.margin.top, content_w);
    let (mr, auto_right) = resolve_lpa(s.margin.right, content_w);
    let (mb, auto_bottom) = resolve_lpa(s.margin.bottom, content_w);
    let (ml, auto_left) = resolve_lpa(s.margin.left, content_w);
    let parent_align = container.align_items;
    let align = match (container.webkit_box_align, s.align_self.keyword) {
        (Some(legacy), _) => legacy,
        (None, AlignKeyword::Auto) => parent_align,
        (None, _) => s.align_self.used(),
    };
    Item {
        id: c,
        border: sizing::border(&s),
        padding: sizing::padding(&s, content_w),
        style: s,
        margin: Edges::new(mt, mr, mb, ml),
        auto_top,
        auto_right,
        auto_bottom,
        auto_left,
        replaced,
        basis_definite: false,
        base: 0.0,
        hypo: 0.0,
        min_main: 0.0,
        max_main: f32::INFINITY,
        target: 0.0,
        frozen: false,
        min_cross: 0.0,
        max_cross: f32::INFINITY,
        cross: 0.0,
        stretch: false,
        align,
        ascent: 0.0,
        laid: None,
        pos: Point::ZERO,
    }
}

/// Where an absolutely positioned child aligns in the content box of its
/// flex container, as if it were the sole flex item (§4.1; CSS Align 3
/// §4.3): `justify-content` in the main axis (distributions fall back to
/// `flex-start` / `center`), `align-self` in the cross axis (`normal`,
/// `stretch` act as `flex-start`, baselines as `start` / `end`). The
/// default overflow alignment is `unsafe`; `safe` falls back to `start`.
fn static_align(
    container: &ComputedValues,
    child: &ComputedValues,
    axes: Axes,
    rtl: bool,
    w: f32,
    h: f32,
) -> block::StaticAlign {
    use AlignKeyword as K;
    let row = axes.row;
    let flip = |f: f32| 1.0 - f;
    // Main axis: factors of main-start and of the writing-mode start.
    let main_start = if axes.main_reverse { 1.0 } else { 0.0 };
    let main_ws = if row && rtl { 1.0 } else { 0.0 };
    let jc = container.justify_content;
    let main = match jc.keyword {
        K::Center | K::SpaceAround | K::SpaceEvenly => 0.5,
        K::FlexEnd => flip(main_start),
        K::Start | K::SelfStart => main_ws,
        K::End | K::SelfEnd => flip(main_ws),
        K::Left if row => 0.0,
        K::Right if row => 1.0,
        K::Left | K::Right => main_ws,
        _ => main_start,
    };
    // Cross axis.
    let cross_start = if axes.cross_reverse { 1.0 } else { 0.0 };
    let cross_ws = if !row && rtl { 1.0 } else { 0.0 };
    let align = match (container.webkit_box_align, child.align_self.keyword) {
        (Some(legacy), _) => legacy,
        (None, K::Auto) => container.align_items,
        (None, _) => child.align_self.used(),
    };
    // `self-start` follows the child's own writing mode.
    let self_ws = if !row && child.direction == Direction::Rtl {
        1.0
    } else {
        0.0
    };
    let cross = match align.keyword {
        K::Center => 0.5,
        K::FlexEnd => flip(cross_start),
        K::Start | K::Baseline => cross_ws,
        K::End | K::LastBaseline => flip(cross_ws),
        K::SelfStart => self_ws,
        K::SelfEnd => flip(self_ws),
        _ => cross_start,
    };
    let main_safe = (jc.overflow == OverflowPosition::Safe).then_some(main_ws);
    let cross_safe = (align.overflow == OverflowPosition::Safe).then_some(cross_ws);
    let (x, y, safe_x, safe_y) = if row {
        (main, cross, main_safe, cross_safe)
    } else {
        (cross, main, cross_safe, main_safe)
    };
    block::StaticAlign {
        width: w,
        height: h,
        x,
        y,
        safe_x,
        safe_y,
    }
}

fn is_baseline(a: Alignment) -> bool {
    a.keyword == AlignKeyword::Baseline
}

/// Whether `align-self` (resolved) stretches: `stretch`/`normal`.
fn aligns_stretch(a: Alignment) -> bool {
    matches!(a.keyword, AlignKeyword::Stretch | AlignKeyword::Normal)
}

/// Lays out (or reuses) an item at a content width and optional forced
/// content height.
fn lay_out_item(
    ctx: &mut LayoutContext<'_>,
    it: &mut Item,
    width: f32,
    forced: Option<f32>,
    definite: bool,
    cb: Cb,
) {
    if let Some(l) = &it.laid {
        let same_w = (l.width - width).abs() < EPS;
        let content_h = l.frag.rect.height - it.bp_v();
        let same_h = match (l.forced, forced) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < EPS && l.definite == definite,
            // A box laid out at its auto height H equals the same box forced
            // to H, unless something inside resolves against that height.
            (_, Some(b)) => {
                (content_h - b).abs() < EPS
                    && (!definite || !depends_on_definite_height(ctx, it.id))
            }
            (Some(_), None) => false,
        };
        if same_w && same_h {
            return;
        }
    }
    let h = it.horizontal(width);
    let (frag, pending) = if let Some(r) = it.replaced {
        let hgt = match forced {
            Some(f) => f,
            None => {
                // The height that goes with the used width (specified height,
                // or the aspect ratio).
                let mut s = (*it.style).clone();
                s.width =
                    Size::LengthPercentage(rustomium_style::computed::LengthPercentage::px(width));
                s.box_sizing = BoxSizing::ContentBox;
                s.min_width = Size::Auto;
                s.max_width = rustomium_style::computed::MaxSize::None;
                replaced::used_size(&s, &r, cb).1
            }
        };
        let rect = Rect::new(0.0, 0.0, width + it.bp_h(), hgt + it.bp_v());
        (
            new_box_fragment(
                ctx,
                it.id,
                BoxFragmentKind::Replaced,
                rect,
                &h,
                (it.margin.top, it.margin.bottom),
            ),
            Vec::new(),
        )
    } else {
        layout_bfc_root(ctx, it.id, &h, cb, forced, definite)
    };
    it.laid = Some(Laid {
        frag,
        pending,
        width,
        forced,
        definite,
    });
}

/// The laid-out content height of an item (after [`lay_out_item`]).
fn laid_content_height(it: &Item) -> f32 {
    it.laid
        .as_ref()
        .map_or(0.0, |l| (l.frag.rect.height - it.bp_v()).max(0.0))
}

/// The height of the laid-out item's contents alone (ignoring its own
/// `height`/`min-height`/`max-height`): the bottom of its last in-flow
/// child (CSS Sizing 3 min/max-content block size).
fn laid_content_extent(it: &Item) -> f32 {
    let Some(l) = &it.laid else {
        return 0.0;
    };
    // Size containment: no content-based block size.
    if it.style.container.ty == rustomium_style::container::ContainerType::Size {
        return 0.0;
    }
    if it.replaced.is_some() {
        return laid_content_height(it);
    }
    let top = it.border.top + it.padding.top;
    let mut bottom = top;
    for c in &l.frag.children {
        match c {
            Fragment::Box(b) if b.is_abspos => {}
            Fragment::Box(b) => bottom = bottom.max(b.rect.bottom() + b.margin.bottom),
            other => bottom = bottom.max(other.rect().bottom()),
        }
    }
    (bottom - top).max(0.0)
}

/// For column containers: the item's cross (width) content size before
/// line cross sizes are known (stretch to the container, or fit-content).
fn column_cross_width(ctx: &mut LayoutContext<'_>, it: &Item, content_w: f32, rtl: bool) -> f32 {
    let stretch = aligns_stretch(it.align)
        && sizing::width_is_auto(&it.style)
        && !it.auto_left
        && !it.auto_right;
    if let Some(r) = it.replaced {
        let (w, _) = replaced::used_size(
            &it.style,
            &r,
            Cb {
                width: content_w,
                height: None,
                rtl,
            },
        );
        return w;
    }
    let mode = if stretch {
        AutoWidth::Fill
    } else {
        AutoWidth::ShrinkToFit
    };
    let mut h = block::widths(ctx, it.id, content_w, rtl, mode);
    if stretch {
        // Auto margins are not auto here (stretch requires none).
        h.content_width = (content_w - it.margin.horizontal() - it.bp_h()).max(0.0);
        let max = sizing::specified_max(
            it.style.max_width,
            Some(content_w),
            it.style.box_sizing,
            it.bp_h(),
            None,
            0.0,
        );
        let min = sizing::specified_size(
            it.style.min_width,
            Some(content_w),
            it.style.box_sizing,
            it.bp_h(),
            None,
            0.0,
        )
        .unwrap_or(0.0);
        h.content_width = sizing::clamp(h.content_width, min, max);
    }
    h.content_width
}

/// §9.2 steps 3–4 and the automatic minimum size of §4.5.
fn base_and_hypothetical(
    ctx: &mut LayoutContext<'_>,
    it: &mut Item,
    axes: Axes,
    main_def: Option<f32>,
    content_w: f32,
    cb: Cb,
) {
    let row = axes.row;
    let s = it.style.clone();
    let bp_main = it.bp_main(row);
    let main_prop = if row { s.width } else { s.height };
    let min_prop = if row { s.min_width } else { s.min_height };
    let max_prop = if row { s.max_width } else { s.max_height };
    let box_sizing = s.box_sizing;
    let id = it.id;

    // Content-box intrinsic main sizes (rows: inline sizes; columns: the
    // laid-out height at the item's cross size, which is both its
    // min-content and max-content block size).
    let mut column_width = None;
    if !row {
        let w = column_cross_width(ctx, it, content_w, cb.rtl);
        column_width = Some(w);
        it.cross = w;
    }
    let content_main = |ctx: &mut LayoutContext<'_>, it: &mut Item| -> IntrinsicSizes {
        if let Some(r) = it.replaced {
            // Natural size, ignoring the main size property (a definite
            // cross size still transfers through the aspect ratio).
            let mut s = (*it.style).clone();
            if row {
                s.width = Size::Auto;
                s.min_width = Size::Auto;
                s.max_width = rustomium_style::computed::MaxSize::None;
            } else {
                s.height = Size::Auto;
                s.min_height = Size::Auto;
                s.max_height = rustomium_style::computed::MaxSize::None;
            }
            let (w, h) = replaced::used_size(&s, &r, cb);
            let v = if row { w } else { h };
            return IntrinsicSizes { min: v, max: v };
        }
        if row {
            // (Orthogonal contents wrap in the container's definite height.)
            let saved = std::mem::replace(&mut ctx.orthogonal_avail, cb.height);
            let r = crate::intrinsic::content_sizes(ctx, id);
            ctx.orthogonal_avail = saved;
            r
        } else if let Some(i) = crate::writing_mode::orthogonal_inline_sizes(ctx, id) {
            // Orthogonal contents: the height is their inline size.
            i
        } else {
            let w = column_width.unwrap_or(0.0);
            lay_out_item(ctx, it, w, None, false, cb);
            let mut v = laid_content_extent(it);
            // A preferred aspect ratio turns the (definite) cross size into
            // the content-based height (CSS Flexbox §9.2.3 B, CSS Sizing 4
            // §5.1); the contents can still make it taller with
            // `min-height: auto` and visible overflow.
            if let Some(r) = sizing::ratio_height(&it.style, w, it.bp_h(), it.bp_v(), None) {
                v = if sizing::content_min_applies(&it.style) {
                    v.max(r)
                } else {
                    r
                };
            }
            IntrinsicSizes { min: v, max: v }
        }
    };

    let resolve = |ctx: &mut LayoutContext<'_>, it: &mut Item, size: Size| -> Option<f32> {
        match size {
            Size::Auto => None,
            Size::LengthPercentage(l) => {
                if l.has_percentage() && main_def.is_none() {
                    return None;
                }
                let v = sizing::lp(l, main_def.unwrap_or(0.0));
                Some(match box_sizing {
                    BoxSizing::ContentBox => v.max(0.0),
                    BoxSizing::BorderBox => (v - bp_main).max(0.0),
                })
            }
            Size::MinContent => Some(content_main(ctx, it).min),
            Size::MaxContent => Some(content_main(ctx, it).max),
            Size::FitContent => {
                let i = content_main(ctx, it);
                let avail = main_def.unwrap_or(f32::INFINITY) - bp_main - it.margin_main(row);
                Some(i.max.min(avail.max(i.min)))
            }
        }
    };

    // Flex base size (§9.2.3).
    let basis_size = match s.flex_basis {
        FlexBasis::Content => None,
        FlexBasis::Size(Size::Auto) => resolve(ctx, it, main_prop),
        FlexBasis::Size(other) => resolve(ctx, it, other),
    };
    let effective_basis = match s.flex_basis {
        FlexBasis::Size(Size::Auto) => FlexBasis::Size(main_prop),
        other => other,
    };
    it.basis_definite = basis_size.is_some()
        && matches!(effective_basis, FlexBasis::Size(Size::LengthPercentage(_)));
    let base = match basis_size {
        Some(b) => b,
        None => content_main(ctx, it).max,
    };

    // Max main size.
    let max_main = match max_prop {
        rustomium_style::computed::MaxSize::None => f32::INFINITY,
        rustomium_style::computed::MaxSize::LengthPercentage(l) => {
            if l.has_percentage() && main_def.is_none() {
                f32::INFINITY
            } else {
                let v = sizing::lp(l, main_def.unwrap_or(0.0));
                match box_sizing {
                    BoxSizing::ContentBox => v.max(0.0),
                    BoxSizing::BorderBox => (v - bp_main).max(0.0),
                }
            }
        }
        rustomium_style::computed::MaxSize::MinContent => content_main(ctx, it).min,
        rustomium_style::computed::MaxSize::MaxContent
        | rustomium_style::computed::MaxSize::FitContent => content_main(ctx, it).max,
    };

    // Min main size, with `auto` as the automatic minimum size (§4.5).
    let min_main = match min_prop {
        Size::Auto => {
            if is_scroll_container(&s) {
                0.0
            } else {
                let content = content_main(ctx, it).min.min(max_main);
                match resolve(ctx, it, main_prop) {
                    Some(spec) => spec.min(content),
                    None => content,
                }
            }
        }
        other => resolve(ctx, it, other).unwrap_or(0.0),
    };

    it.base = base.max(0.0);
    it.min_main = min_main.max(0.0);
    it.max_main = max_main.max(it.min_main);
    it.hypo = it.base.min(it.max_main).max(it.min_main);
    it.target = it.hypo;

    // Cross min/max (content-box).
    let (cmin, cmax, cbasis) = if row {
        (s.min_height, s.max_height, cb.height)
    } else {
        (s.min_width, s.max_width, Some(content_w))
    };
    let bp_cross = it.bp_cross(row);
    it.min_cross =
        sizing::specified_size(cmin, cbasis, box_sizing, bp_cross, None, 0.0).unwrap_or(0.0);
    it.max_cross = sizing::specified_max(cmax, cbasis, box_sizing, bp_cross, None, 0.0)
        .unwrap_or(f32::INFINITY)
        .max(it.min_cross);
    let cross_auto = if row {
        matches!(s.height, Size::Auto)
    } else {
        sizing::width_is_auto(&s)
    };
    it.stretch = aligns_stretch(it.align) && cross_auto && !it.has_auto_cross_margin(row);
}

/// §9.7: resolves the flexible lengths of one line against `avail` (the
/// container's inner main size minus gaps).
fn resolve_flexible_lengths(items: &mut [Item], avail: f32, row: bool) {
    if items.is_empty() {
        return;
    }
    // 1. Which flex factor.
    let sum_hypo: f32 = items.iter().map(|it| it.outer_hypo(row)).sum();
    let grow = sum_hypo < avail;
    // 2. Size inflexible items.
    for it in items.iter_mut() {
        it.target = it.hypo;
        let factor = if grow {
            it.style.flex_grow
        } else {
            it.style.flex_shrink
        };
        it.frozen = factor <= 0.0 || (grow && it.base > it.hypo) || (!grow && it.base < it.hypo);
    }
    // 3. Initial free space.
    let outer_of = |it: &Item| {
        let size = if it.frozen { it.target } else { it.base };
        size + it.bp_main(row) + it.margin_main(row)
    };
    let initial_free = avail - items.iter().map(outer_of).sum::<f32>();
    // 4. Loop (bounded: each round freezes at least one item).
    for _ in 0..=items.len() {
        if items.iter().all(|it| it.frozen) {
            break;
        }
        let mut free = avail - items.iter().map(outer_of).sum::<f32>();
        let factor_sum: f32 = items
            .iter()
            .filter(|it| !it.frozen)
            .map(|it| {
                if grow {
                    it.style.flex_grow
                } else {
                    it.style.flex_shrink
                }
            })
            .sum();
        if factor_sum < 1.0 {
            let scaled = initial_free * factor_sum;
            if scaled.abs() < free.abs() {
                free = scaled;
            }
        }
        // Distribute.
        if free.is_finite() && free != 0.0 {
            if grow {
                for it in items.iter_mut().filter(|it| !it.frozen) {
                    let ratio = if factor_sum > 0.0 {
                        it.style.flex_grow / factor_sum
                    } else {
                        0.0
                    };
                    it.target = it.base + free * ratio;
                }
            } else {
                let scaled_sum: f32 = items
                    .iter()
                    .filter(|it| !it.frozen)
                    .map(|it| it.style.flex_shrink * it.base)
                    .sum();
                for it in items.iter_mut().filter(|it| !it.frozen) {
                    let ratio = if scaled_sum > 0.0 {
                        it.style.flex_shrink * it.base / scaled_sum
                    } else {
                        0.0
                    };
                    it.target = it.base - free.abs() * ratio;
                }
            }
        } else {
            for it in items.iter_mut().filter(|it| !it.frozen) {
                it.target = it.base;
            }
        }
        // Fix min/max violations.
        let mut total = 0.0;
        let mut violation = vec![0i8; items.len()];
        for (i, it) in items.iter_mut().enumerate() {
            if it.frozen {
                continue;
            }
            let clamped = it.target.min(it.max_main).max(it.min_main).max(0.0);
            total += clamped - it.target;
            if clamped > it.target {
                violation[i] = 1;
            } else if clamped < it.target {
                violation[i] = -1;
            }
            it.target = clamped;
        }
        // Freeze over-flexed items.
        for (i, it) in items.iter_mut().enumerate() {
            if it.frozen {
                continue;
            }
            let freeze = if total.abs() < 1e-4 {
                true
            } else if total > 0.0 {
                violation[i] > 0
            } else {
                violation[i] < 0
            };
            if freeze {
                it.frozen = true;
            }
        }
    }
    for it in items.iter_mut() {
        if !it.target.is_finite() {
            it.target = it.hypo;
        }
    }
}

/// §9.4 step 7: the hypothetical cross size of an item (lays it out with
/// its used main size).
fn hypothetical_cross(
    ctx: &mut LayoutContext<'_>,
    it: &mut Item,
    axes: Axes,
    content_w: f32,
    cb: Cb,
) {
    if axes.row {
        lay_out_item(ctx, it, it.target, None, true, cb);
        let h = laid_content_height(it);
        it.cross = sizing::clamp(h, it.min_cross, Some(it.max_cross));
        let border_h = it.cross + it.bp_v();
        let bl = it
            .laid
            .as_ref()
            .and_then(|l| first_baseline(&l.frag))
            .unwrap_or(border_h);
        it.ascent = it.margin.top + bl;
    } else {
        let _ = content_w;
        // Width was decided in `base_and_hypothetical`.
        it.ascent = 0.0;
    }
}

/// Final layout of an item at its used main and cross sizes.
fn final_layout(ctx: &mut LayoutContext<'_>, it: &mut Item, axes: Axes, cb: Cb) {
    if axes.row {
        let forced = if it.stretch { Some(it.cross) } else { None };
        lay_out_item(ctx, it, it.target, forced, true, cb);
        if !it.stretch {
            it.cross = laid_content_height(it);
        }
        // Baseline may move when stretched; ascent is measured from the top.
        if let Some(l) = &it.laid
            && let Some(b) = first_baseline(&l.frag)
        {
            it.ascent = it.margin.top + b;
        }
    } else {
        // In an indefinite container, an item that keeps its definite flex
        // basis also has a definite main size (as in Blink; CSS Flexbox 1 §9.8).
        let definite =
            axes.main_definite || (it.basis_definite && (it.target - it.base).abs() < EPS);
        lay_out_item(ctx, it, it.cross, Some(it.target), definite, cb);
    }
}

/// Normalizes a `justify-content` / `align-content` value to one of
/// `FlexStart`, `FlexEnd`, `Center` or a `space-*` distribution, applying
/// fallbacks for negative free space and `safe`.
fn normalize_content(a: Alignment, free: f32, n: usize, reverse_vs_start: bool) -> AlignKeyword {
    use AlignKeyword as K;
    let start = if reverse_vs_start {
        K::FlexEnd
    } else {
        K::FlexStart
    };
    let end = if reverse_vs_start {
        K::FlexStart
    } else {
        K::FlexEnd
    };
    let k = match a.keyword {
        K::Normal | K::Stretch | K::Baseline | K::LastBaseline | K::Auto => K::FlexStart,
        K::Start | K::SelfStart | K::Left => start,
        K::End | K::SelfEnd | K::Right => end,
        K::SpaceBetween => {
            if free > 0.0 && n > 1 {
                K::SpaceBetween
            } else {
                K::FlexStart
            }
        }
        K::SpaceAround | K::SpaceEvenly => {
            if free > 0.0 && n > 0 {
                a.keyword
            } else {
                K::Center
            }
        }
        other => other,
    };
    if a.overflow == OverflowPosition::Safe && free < 0.0 {
        return start;
    }
    k
}

/// Start offset and extra spacing between subjects for a normalized
/// alignment keyword.
fn distribute(k: AlignKeyword, free: f32, n: usize) -> (f32, f32) {
    use AlignKeyword as K;
    let nf = n as f32;
    match k {
        K::FlexEnd => (free, 0.0),
        K::Center => (free / 2.0, 0.0),
        K::SpaceBetween if n > 1 => (0.0, free / (nf - 1.0)),
        K::SpaceAround if n > 0 => (free / nf / 2.0, free / nf),
        K::SpaceEvenly => (free / (nf + 1.0), free / (nf + 1.0)),
        _ => (0.0, 0.0),
    }
}

/// §9.5: main-axis positions of the items of one line (auto margins, then
/// `justify-content`), stored in `pos` (physical, content-box relative).
fn align_main(items: &mut [Item], style: &ComputedValues, axes: Axes, main_size: f32, gap: f32) {
    let row = axes.row;
    let n = items.len();
    if n == 0 {
        return;
    }
    let used: f32 =
        items.iter().map(|it| it.outer_target(row)).sum::<f32>() + gap * (n as f32 - 1.0);
    let mut free = main_size - used;
    // Auto margins in the main axis absorb positive free space.
    let auto_count: usize = items
        .iter()
        .map(|it| {
            if row {
                usize::from(it.auto_left) + usize::from(it.auto_right)
            } else {
                usize::from(it.auto_top) + usize::from(it.auto_bottom)
            }
        })
        .sum();
    if auto_count > 0 && free > 0.0 {
        let each = free / auto_count as f32;
        for it in items.iter_mut() {
            if row {
                if it.auto_left {
                    it.margin.left = each;
                }
                if it.auto_right {
                    it.margin.right = each;
                }
            } else {
                if it.auto_top {
                    it.margin.top = each;
                }
                if it.auto_bottom {
                    it.margin.bottom = each;
                }
            }
        }
        free = 0.0;
    }
    // `start`/`end` follow the writing mode; for rows `left`/`right` are physical.
    let jc = style.justify_content;
    let reverse_vs_start = match jc.keyword {
        AlignKeyword::Left | AlignKeyword::Right if row => {
            // `left` is main-start iff the main axis runs left to right.
            let left_is_start = !axes.main_reverse;
            if jc.keyword == AlignKeyword::Left {
                !left_is_start
            } else {
                left_is_start
            }
        }
        _ => axes.dir_reverse,
    };
    let kw = match jc.keyword {
        // `right` resolved through `reverse_vs_start` as a start alignment.
        AlignKeyword::Right if row => normalize_content(
            Alignment {
                keyword: AlignKeyword::Left,
                overflow: jc.overflow,
            },
            free,
            n,
            reverse_vs_start,
        ),
        _ => normalize_content(jc, free, n, reverse_vs_start),
    };
    let (mut cursor, spacing) = distribute(kw, free, n);
    for it in items.iter_mut() {
        // Margins at main-start / main-end of this item.
        let (m_start, m_end) = match (row, axes.main_reverse) {
            (true, false) => (it.margin.left, it.margin.right),
            (true, true) => (it.margin.right, it.margin.left),
            (false, false) => (it.margin.top, it.margin.bottom),
            (false, true) => (it.margin.bottom, it.margin.top),
        };
        let border_main = it.target + it.bp_main(row);
        let start = cursor + m_start;
        let physical = if axes.main_reverse {
            main_size - start - border_main
        } else {
            start
        };
        if row {
            it.pos.x = physical;
        } else {
            it.pos.y = physical;
        }
        cursor = start + border_main + m_end + spacing + gap;
    }
}

/// §9.6 steps 13–14: cross-axis positions of the items of one line.
fn align_cross(items: &mut [Item], line: &Line, axes: Axes, cross_size: f32) {
    let row = axes.row;
    let max_ascent = items
        .iter()
        .filter(|it| row && is_baseline(it.align) && !it.has_auto_cross_margin(row))
        .map(|it| it.ascent)
        .fold(0.0f32, f32::max);
    for it in items.iter_mut() {
        let border_cross = it.cross + it.bp_cross(row);
        let outer = it.outer_cross(row);
        let free = line.cross - outer;
        // Margins at the cross-start / cross-end side.
        let (mut m_start, mut m_end) = match (row, axes.cross_reverse) {
            (true, false) => (it.margin.top, it.margin.bottom),
            (true, true) => (it.margin.bottom, it.margin.top),
            (false, false) => (it.margin.left, it.margin.right),
            (false, true) => (it.margin.right, it.margin.left),
        };
        let (auto_start, auto_end) = match (row, axes.cross_reverse) {
            (true, false) => (it.auto_top, it.auto_bottom),
            (true, true) => (it.auto_bottom, it.auto_top),
            (false, false) => (it.auto_left, it.auto_right),
            (false, true) => (it.auto_right, it.auto_left),
        };
        let offset = if auto_start || auto_end {
            if free > 0.0 {
                match (auto_start, auto_end) {
                    (true, true) => {
                        m_start = free / 2.0;
                        m_end = free / 2.0;
                    }
                    (true, false) => m_start = free,
                    _ => m_end = free,
                }
            } else if auto_start {
                m_start = 0.0;
            }
            0.0
        } else {
            use AlignKeyword as K;
            let start = if axes.wrap_reverse {
                K::FlexEnd
            } else {
                K::FlexStart
            };
            let end = if axes.wrap_reverse {
                K::FlexStart
            } else {
                K::FlexEnd
            };
            let mut k = match it.align.keyword {
                K::Start | K::SelfStart => start,
                K::End | K::SelfEnd => end,
                K::LastBaseline => K::FlexEnd,
                K::Baseline if !row => K::FlexStart,
                K::Normal | K::Stretch | K::Auto | K::Left | K::Right => K::FlexStart,
                K::SpaceBetween | K::SpaceAround | K::SpaceEvenly => K::FlexStart,
                other => other,
            };
            if it.align.overflow == OverflowPosition::Safe && free < 0.0 {
                k = start;
            }
            match k {
                K::FlexEnd => free,
                K::Center => free / 2.0,
                K::Baseline => {
                    if axes.cross_reverse {
                        // Baselines are measured from the physical top.
                        (line.cross - outer) - (max_ascent - it.ascent)
                    } else {
                        max_ascent - it.ascent
                    }
                }
                _ => 0.0,
            }
        };
        // Write back resolved margins (physical).
        match (row, axes.cross_reverse) {
            (true, false) => {
                it.margin.top = m_start;
                it.margin.bottom = m_end;
            }
            (true, true) => {
                it.margin.bottom = m_start;
                it.margin.top = m_end;
            }
            (false, false) => {
                it.margin.left = m_start;
                it.margin.right = m_end;
            }
            (false, true) => {
                it.margin.right = m_start;
                it.margin.left = m_end;
            }
        }
        let c = line.pos + offset + m_start;
        let physical = if axes.cross_reverse {
            cross_size - c - border_cross
        } else {
            c
        };
        if row {
            it.pos.y = physical;
        } else {
            it.pos.x = physical;
        }
    }
}

/// Content-box min/max-content inline sizes of the flex container `id`
/// (CSS Flexbox 1 §9.9.1, approximated by summing / maximizing the items'
/// outer contributions).
pub(crate) fn intrinsic_flex_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    let style = ctx.tree.get(id).style.clone();
    let row = style.used_flex_direction().is_row();
    let wrap = style.flex_wrap != FlexWrap::Nowrap;
    let gap = if row {
        style
            .column_gap
            .map_or(0.0, |g| if g.px.is_finite() { g.px.max(0.0) } else { 0.0 })
    } else {
        0.0
    };
    let children = ctx.tree.get(id).children.clone();
    let mut min_sum: f32 = 0.0;
    let mut max_sum: f32 = 0.0;
    let mut min_max: f32 = 0.0;
    let mut max_max: f32 = 0.0;
    let mut n = 0usize;
    for c in children {
        let b = ctx.tree.get(c);
        if b.is_absolutely_positioned() {
            continue;
        }
        let mh = crate::intrinsic::margin_horizontal(&b.style);
        let mut s = intrinsic_sizes(ctx, c);
        // A replaced item with an aspect ratio and a percentage height
        // in a row container of definite height: its width follows from
        // the resolved height (e.g. a `height: 100%` logo in a fixed-height
        // header).
        if row && let Some(w) = ratio_width_from_container_height(&style, ctx.tree.get(c)) {
            s = IntrinsicSizes { min: w, max: w };
        }
        let mut min = s.min + mh;
        let max = s.max + mh;
        // An item that cannot shrink below its basis contributes it.
        if row
            && let FlexBasis::Size(Size::LengthPercentage(l)) = ctx.tree.get(c).style.flex_basis
            && !l.has_percentage()
            && ctx.tree.get(c).style.flex_shrink <= 0.0
        {
            min = min.max(l.px + mh);
        }
        min_sum += min;
        max_sum += max;
        min_max = min_max.max(min);
        max_max = max_max.max(max);
        n += 1;
    }
    let gaps = gap * (n.max(1) - 1) as f32;
    if row {
        IntrinsicSizes {
            min: if wrap { min_max } else { min_sum + gaps },
            max: max_sum + gaps,
        }
    } else {
        IntrinsicSizes {
            min: min_max,
            max: max_max,
        }
    }
}

/// The border-box width of a replaced flex item with a natural aspect ratio
/// and an `auto` width whose percentage height resolves against the
/// container's fixed content height.
fn ratio_width_from_container_height(
    container: &ComputedValues,
    item: &crate::box_tree::LayoutBox,
) -> Option<f32> {
    let crate::box_tree::BoxKind::Replaced(r) = &item.kind else {
        return None;
    };
    let ratio = r.natural_ratio.or_else(|| {
        r.intrinsic
            .filter(|s| s.height > 0.0)
            .map(|s| s.width / s.height)
    })?;
    if !(ratio.is_finite() && ratio > 0.0) || !matches!(item.style.width, Size::Auto) {
        return None;
    }
    let Size::LengthPercentage(ch) = container.height else {
        return None;
    };
    if ch.has_percentage() {
        return None;
    }
    let bp_v = |st: &ComputedValues| {
        st.padding.top.px + st.padding.bottom.px + st.border.top.width + st.border.bottom.width
    };
    let container_content = match container.box_sizing {
        rustomium_style::computed::BoxSizing::ContentBox => ch.px,
        rustomium_style::computed::BoxSizing::BorderBox => (ch.px - bp_v(container)).max(0.0),
    };
    let Size::LengthPercentage(h) = item.style.height else {
        return None;
    };
    if !h.has_percentage() {
        return None;
    }
    let mut height = h.resolve(container_content);
    if item.style.box_sizing == rustomium_style::computed::BoxSizing::BorderBox {
        height = (height - bp_v(&item.style)).max(0.0);
    }
    if let rustomium_style::computed::MaxSize::LengthPercentage(m) = item.style.max_height {
        height = height.min(m.resolve(container_content));
    }
    let w = height * ratio + crate::intrinsic::bp_horizontal(&item.style);
    w.is_finite().then_some(w.max(0.0))
}

/// Whether laying out `id` with a definite height instead of an auto one
/// (of the same size) can change its contents: some descendant has a
/// percentage block size or flex basis, or is absolutely positioned.
/// Memoized per box; recursion is bounded by the box tree depth.
pub(crate) fn depends_on_definite_height(ctx: &mut LayoutContext<'_>, id: BoxId) -> bool {
    fn style_dep(s: &ComputedValues) -> bool {
        let pct = |v: Size| matches!(v, Size::LengthPercentage(l) if l.has_percentage());
        pct(s.height)
            || pct(s.min_height)
            || matches!(s.max_height, rustomium_style::computed::MaxSize::LengthPercentage(l) if l.has_percentage())
            || matches!(s.flex_basis, FlexBasis::Size(Size::LengthPercentage(l)) if l.has_percentage())
    }
    fn walk(ctx: &mut LayoutContext<'_>, id: BoxId, depth: usize) -> bool {
        if let Some(&v) = ctx.height_dependency.get(&id) {
            return v;
        }
        let tree = ctx.tree;
        let mut dep = false;
        if depth < crate::box_tree::MAX_DEPTH * 2 {
            for &c in &tree.get(id).children {
                let b = tree.get(c);
                if b.is_absolutely_positioned() || style_dep(&b.style) || walk(ctx, c, depth + 1) {
                    dep = true;
                    break;
                }
            }
        }
        ctx.height_dependency.insert(id, dep);
        dep
    }
    walk(ctx, id, 0)
}

/// [`layout_flex`] with a boxed result (keeps the dispatcher's stack frame
/// small on deeply nested documents).
#[inline(never)]
pub(crate) fn layout_flex_boxed(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> Box<(BoxFragment, Vec<PendingAbs>)> {
    Box::new(layout_flex(ctx, id, h, cb, forced_height, forced_definite))
}
