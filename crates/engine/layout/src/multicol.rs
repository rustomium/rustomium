//! Multi-column layout (CSS Multicol 1) and the fragmentation of block
//! and inline content into columns (CSS Fragmentation 3).
//!
//! - <https://drafts.csswg.org/css-multicol-1/>
//! - <https://drafts.csswg.org/css-break-3/>
//!
//! A multi-column container's content is split at its spanners
//! (`column-span: all` children, laid out across the whole container) into
//! column sets. Each column set is laid out as one column of the used
//! column width and unlimited height, then cut into columns:
//!
//! 1. The break opportunities of the laid-out content are collected
//!    ([`Breaks`]): between sibling boxes (class A), between lines (class
//!    C, with `orphans` and `widows`), inside the top/bottom padding of a
//!    box, and anywhere inside an empty box. Lines, replaced elements,
//!    scroll containers, flex/grid/table boxes, floats and boxes with
//!    `break-inside: avoid` are not broken (monolithic). `break-before` /
//!    `break-after` force (`column`, `page`, …) or avoid breaks.
//! 2. The column height is the balanced one (the least height that puts
//!    the content into the column count, found by stretching the columns
//!    from `content / count` to the next break opportunity; `column-fill:
//!    balance`, or any multicol without a height limit), or the available
//!    height (`column-fill: auto` with a definite height). A height limit
//!    (`height`, `max-height`) caps the balanced height; content that does
//!    not fit goes into overflow columns in the inline direction.
//! 3. The fragments are distributed into the columns: a line or monolithic
//!    box goes to the column its top is in, a box that spans columns is
//!    sliced into one fragment per column (`box-decoration-break: slice`:
//!    the top border and padding on the first, the bottom ones on the last;
//!    a box that continues fills its column). Margins adjoining a break are
//!    truncated: a column starts at the top of its first box or line.
//!
//! Column rules are painted between columns that both have content, as
//! vertical border segments ([`BoxFragment::collapsed_borders`]).
//!
//! Spanners nested in blocks are found in the one-column layout: the flow
//! is cut into column sets at them, they are laid out again across the
//! container, and the blocks around them are sliced at the set boundaries.
//!
//! Not supported: nested fragmentation (a multicol inside a column is monolithic),
//! breaking inside tables, flex and grid containers and floats, vertical
//! writing modes.

use std::collections::HashSet;

use rustomium_dom::NodeId;
use rustomium_style::computed::{ComputedValues, DisplayInside, Overflow, Position};
use rustomium_style::multicol::{ColumnFill, ColumnSpan};
use rustomium_style::ui::Contain;

use crate::block::{self, Bfc, Cb, Flow, PendingAbs, Strut};
use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::fragment::{BoxFragment, BoxFragmentKind, CollapsedBorderSegment, Fragment};
use crate::geom::{Point, Rect};

/// Comparison tolerance.
const EPS: f32 = 0.01;

/// Most columns made for one column set (degenerate heights).
/// A column height that no content reaches.
const UNBOUNDED: f32 = 1e9;
const MAX_COLUMNS: usize = 2000;

/// Whether `id` is laid out as a multi-column container: a block container
/// with `column-count` or `column-width` not `auto`.
pub(crate) fn is_multicol_container(ctx: &LayoutContext<'_>, id: BoxId) -> bool {
    let b = ctx.tree.get(id);
    b.style.multicol.is_multicol() && matches!(b.kind, BoxKind::BlockFlow | BoxKind::InlineFlow)
}

/// The used `column-gap` (`normal` is `1em`).
pub(crate) fn column_gap(style: &ComputedValues, content_width: f32) -> f32 {
    match style.column_gap {
        None => style.font.size,
        Some(lp) => crate::sizing::lp(lp, content_width).max(0.0),
    }
}

/// The used column count and width for the available width `avail`
/// (CSS Multicol 1 §3.4, the pseudo-algorithm).
pub(crate) fn resolve_columns(
    count: Option<u32>,
    width: Option<f32>,
    avail: f32,
    gap: f32,
) -> (u32, f32) {
    let avail = avail.max(0.0);
    let n = match (count, width) {
        (Some(n), None) => n.max(1),
        (None, Some(w)) => fit(avail, w, gap),
        (Some(n), Some(w)) => n.max(1).min(fit(avail, w, gap)),
        (None, None) => 1,
    };
    let w = ((avail + gap) / n as f32 - gap).max(0.0);
    (n, w)
}

/// How many columns at least `w` wide fit in `avail` (at least one).
fn fit(avail: f32, w: f32, gap: f32) -> u32 {
    let per = w + gap;
    if per <= 0.0 {
        return 1;
    }
    let n = ((avail + gap) / per).floor();
    if n.is_finite() && n >= 1.0 {
        n.min(100_000.0) as u32
    } else {
        1
    }
}

/// Min/max-content sizes of a multicol container from those of its
/// contents (one column).
pub(crate) fn intrinsic(style: &ComputedValues, min: f32, max: f32) -> (f32, f32) {
    let m = &style.multicol;
    let gap = column_gap(style, 0.0);
    let (mut min, mut max) = (min, max);
    if let Some(w) = m.width {
        min = min.min(w);
        max = max.max(w);
    }
    let n = m.count.unwrap_or(1).max(1) as f32;
    let extra = gap * (n - 1.0);
    if m.width.is_none() {
        min = min * n + extra;
    }
    max = max * n + extra;
    (min, max.max(min))
}

/// Min/max-content sizes of the contents of multicol container `id`
/// (`one`: those of its contents as one column): the columns' and the
/// spanners' (which are not repeated per column).
pub(crate) fn content_sizes(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    one: impl FnOnce(&mut LayoutContext<'_>) -> IntrinsicSizes,
) -> IntrinsicSizes {
    let style = ctx.tree.get(id).style.clone();
    let spanners = Spanners::find(ctx, id, 0);
    let mut span = IntrinsicSizes::default();
    let col = if spanners.boxes.is_empty() {
        one(ctx)
    } else {
        column_content_sizes(ctx, id, &spanners, &mut span, 0)
    };
    let (min, max) = intrinsic(&style, col.min, col.max);
    IntrinsicSizes {
        min: min.max(span.min),
        max: max.max(span.max).max(min.max(span.min)),
    }
}

/// The block container branch of `intrinsic::content_sizes` without the
/// spanners, whose sizes go to `span`.
fn column_content_sizes(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    sp: &Spanners,
    span: &mut IntrinsicSizes,
    depth: usize,
) -> IntrinsicSizes {
    use crate::intrinsic::{bp_horizontal, intrinsic_sizes, margin_horizontal};
    let (mut min, mut max, mut float_run) = (0.0f32, 0.0f32, 0.0f32);
    let children = ctx.tree.get(id).children.clone();
    for c in children {
        let cb = ctx.tree.get(c);
        if cb.is_absolutely_positioned() {
            continue;
        }
        let is_float = cb.is_float();
        let style = cb.style.clone();
        let mh = margin_horizontal(&style);
        if sp.boxes.iter().any(|&(b, _)| b == c) {
            let s = intrinsic_sizes(ctx, c);
            span.min = span.min.max(s.min + mh);
            span.max = span.max.max(s.max + mh);
            continue;
        }
        let s = if cb.node.is_some_and(|n| sp.ancestors.contains(&n))
            && depth < crate::box_tree::MAX_DEPTH
        {
            let inner = column_content_sizes(ctx, c, sp, span, depth + 1);
            let bp = bp_horizontal(&style);
            IntrinsicSizes {
                min: inner.min + bp,
                max: inner.max + bp,
            }
        } else {
            intrinsic_sizes(ctx, c)
        };
        min = min.max(s.min + mh);
        if is_float {
            float_run += s.max + mh;
            max = max.max(float_run);
        } else {
            float_run = 0.0;
            max = max.max(s.max + mh);
        }
    }
    IntrinsicSizes { min, max }
}

/// A break opportunity: the content of the column ends at `end`, the next
/// column starts at `resume` (later when margins between are truncated).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Cand {
    pub(crate) end: f32,
    pub(crate) resume: f32,
    /// A forced break (`break-before: column`, …).
    pub(crate) forced: bool,
    /// Breaking here is avoided (`break-*: avoid`, `orphans`, …).
    pub(crate) avoid: bool,
}

/// The break opportunities of a column set's content, in its coordinates.
#[derive(Debug, Default, Clone)]
pub(crate) struct Breaks {
    pub(crate) cands: Vec<Cand>,
    /// Open ranges in which any position is a break opportunity (inside
    /// boxes without in-flow content).
    pub(crate) free: Vec<(f32, f32)>,
    /// Open ranges in which no break may be (floats, monolithic boxes).
    pub(crate) forbid: Vec<(f32, f32)>,
    /// The bottom of the content.
    pub(crate) bottom: f32,
    /// Monolithic absolutely positioned boxes (top, bottom): no break at
    /// a free position inside them.
    pub(crate) abs: Vec<(f32, f32)>,
    /// Repeated table headers (paged media): a fragmentainer starting
    /// inside `(from, to)` has `height` less room (the header repeats at
    /// its top).
    pub(crate) repeat: Vec<(f32, f32, f32)>,
}

/// The kind of fragmentation context (css-break-3 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FragKind {
    /// Columns of a multi-column container.
    Column,
    /// Pages (printing); tables break between rows.
    Page,
}

impl FragKind {
    fn forces(self, v: rustomium_style::multicol::BreakBetween) -> bool {
        match self {
            FragKind::Column => v.forces_column_break(),
            FragKind::Page => v.forces_page_break(),
        }
    }

    fn avoids(self, v: rustomium_style::multicol::BreakBetween) -> bool {
        match self {
            FragKind::Column => v.avoids_column_break(),
            FragKind::Page => v.avoids_page_break(),
        }
    }

    fn avoids_inside(self, v: rustomium_style::multicol::BreakInside) -> bool {
        match self {
            FragKind::Column => v.avoids_column_break(),
            FragKind::Page => v.avoids_page_break(),
        }
    }
}

impl Breaks {
    fn forbidden(&self, y: f32) -> bool {
        self.forbid.iter().any(|&(a, b)| y > a + EPS && y < b - EPS)
    }

    /// Whether free position `y` may be a break.
    fn free_at(&self, y: f32) -> bool {
        !self.forbidden(y) && !self.abs.iter().any(|&(a, b)| y > a + EPS && y < b - EPS)
    }

    /// The next break of a column starting at `s` of height `h`: `None`
    /// when the rest of the content fits.
    pub(crate) fn next_break(&self, s: f32, h: f32) -> Option<Cand> {
        let t = s + h;
        let valid = |c: &&Cand| c.end > s + EPS && !self.forbidden(c.end);
        // A forced break in the column.
        if let Some(f) = self
            .cands
            .iter()
            .filter(|c| c.forced)
            .filter(valid)
            .min_by(|a, b| a.end.total_cmp(&b.end))
            && f.end <= t + EPS
        {
            return Some(*f);
        }
        if self.bottom <= t + EPS {
            return None;
        }
        let best = |avoid: bool| {
            let mut best: Option<Cand> = self
                .cands
                .iter()
                .filter(valid)
                .filter(|c| c.end <= t + EPS && (avoid || !c.avoid))
                .max_by(|a, b| a.end.total_cmp(&b.end))
                .copied();
            if t > s + EPS
                && self.free_at(t)
                && self.free.iter().any(|&(a, b)| t > a + EPS && t < b - EPS)
                && best.is_none_or(|b| b.end < t)
            {
                best = Some(Cand {
                    end: t,
                    resume: t,
                    forced: false,
                    avoid: false,
                });
            }
            best
        };
        if let Some(b) = best(false).or_else(|| best(true)) {
            return Some(b);
        }
        // Nothing fits: the column overflows to the first break after it.
        let after = self
            .cands
            .iter()
            .filter(valid)
            .min_by(|a, b| {
                (a.avoid, a.end)
                    .partial_cmp(&(b.avoid, b.end))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .copied();
        let free_after = self
            .free
            .iter()
            .filter(|&&(a, b)| b > s + EPS && a.max(s) + EPS < b)
            .map(|&(a, b)| (a.max(s) + h.max(1.0)).min(b))
            .filter(|&y| self.free_at(y))
            .min_by(f32::total_cmp);
        match (after, free_after) {
            (Some(c), Some(y)) if y < c.end => Some(Cand {
                end: y,
                resume: y,
                forced: false,
                avoid: false,
            }),
            (Some(c), _) => Some(c),
            (None, Some(y)) => Some(Cand {
                end: y,
                resume: y,
                forced: false,
                avoid: false,
            }),
            (None, None) => None,
        }
    }

    /// The columns (start, end of content) for column height `h`.
    pub(crate) fn fill(&self, h: f32) -> Vec<(f32, f32)> {
        let mut cols = Vec::new();
        let mut s = 0.0;
        loop {
            match self.next_break(s, h - self.repeated_at(s)) {
                None => {
                    cols.push((s, self.bottom.max(s)));
                    break;
                }
                Some(c) => {
                    cols.push((s, c.end));
                    if c.resume >= self.bottom - EPS && !self.has_content_after(c.resume) {
                        break;
                    }
                    s = c.resume.max(c.end);
                }
            }
            if cols.len() >= MAX_COLUMNS {
                break;
            }
        }
        cols
    }

    /// The height of the repeated headers of a fragmentainer starting at
    /// `s`.
    pub(crate) fn repeated_at(&self, s: f32) -> f32 {
        self.repeat
            .iter()
            .filter(|&&(a, b, _)| s > a - EPS && s < b - EPS)
            .map(|&(_, _, h)| h)
            .fold(0.0, f32::max)
    }

    fn has_content_after(&self, y: f32) -> bool {
        self.bottom > y + EPS
    }

    /// The balanced columns (height, and start and end of each): avoided
    /// breaks are not taken unless the content does not fit in `n`
    /// columns of at most `cap` without them.
    pub(crate) fn balanced(&self, n: u32, cap: Option<f32>) -> (f32, Vec<(f32, f32)>) {
        if self.cands.iter().any(|c| c.avoid) {
            let mut strict = self.clone();
            strict.cands.retain(|c| !c.avoid);
            let h = strict.balance(n, cap);
            let cols = strict.fill(h);
            if cols.len() <= n.max(1) as usize && cap.is_none_or(|c| h < c) {
                return (h, cols);
            }
        }
        let h = self.balance(n, cap);
        (h, self.fill(h))
    }

    /// The least column height that puts the content into `n` columns
    /// (or `cap`, when given and smaller).
    pub(crate) fn balance(&self, n: u32, cap: Option<f32>) -> f32 {
        let n = n.max(1) as usize;
        let mut h = (self.bottom / n as f32).max(0.0);
        if let Some(c) = cap
            && h >= c
        {
            return c;
        }
        for _ in 0..200 {
            let cols = self.fill(h);
            if cols.len() <= n {
                return h;
            }
            // The least stretch that moves a break: to the next break
            // opportunity after one of the first `n` columns, or a share of
            // what is left after them.
            let mut next_h = f32::INFINITY;
            for &(s, _) in cols.iter().take(n) {
                let t = s + h;
                if let Some(next) = self
                    .cands
                    .iter()
                    .filter(|c| c.end > t + EPS && !c.forced && !self.forbidden(c.end))
                    .map(|c| c.end)
                    .min_by(f32::total_cmp)
                {
                    next_h = next_h.min(next - s);
                }
            }
            let left = self.bottom - cols[n.min(cols.len()) - 1].1;
            if left > EPS && (!self.free.is_empty() || !next_h.is_finite()) {
                next_h = next_h.min(h + (left / n as f32).max(EPS));
            }
            if !next_h.is_finite() || next_h <= h {
                return h;
            }
            h = next_h;
            if let Some(c) = cap
                && h >= c
            {
                return c;
            }
        }
        h
    }
}

fn is_float(f: &Fragment) -> bool {
    matches!(f, Fragment::Box(b) if b.is_float)
}

/// Whether in-flow box fragment `b` may be broken across columns.
fn breakable(b: &BoxFragment, kind: FragKind) -> bool {
    !b.is_float && !b.is_abspos && breakable_box(b, kind)
}

/// Whether box fragment `b` is a table, table wrapper or row group that
/// breaks between rows in paged media.
fn is_breakable_table_part(b: &BoxFragment) -> bool {
    use rustomium_style::computed::{Display, DisplayInternal};
    match b.style.display {
        Display::Normal { inside, .. } => inside == DisplayInside::Table,
        Display::Internal(i) => matches!(
            i,
            DisplayInternal::TableRowGroup
                | DisplayInternal::TableHeaderGroup
                | DisplayInternal::TableFooterGroup
        ),
        _ => false,
    }
}

/// Whether `f` is a table column or column group fragment (backgrounds
/// only: no content to break around).
fn is_table_column(f: &Fragment) -> bool {
    use rustomium_style::computed::{Display, DisplayInternal};
    matches!(f, Fragment::Box(b) if matches!(
        b.style.display,
        Display::Internal(DisplayInternal::TableColumn | DisplayInternal::TableColumnGroup)
    ))
}

/// The header row group of table fragment `b` (paged media repeats it).
fn table_header(b: &BoxFragment) -> Option<&BoxFragment> {
    use rustomium_style::computed::{Display, DisplayInternal};
    if !matches!(
        b.style.display,
        Display::Normal {
            inside: DisplayInside::Table,
            ..
        }
    ) {
        return None;
    }
    b.children.iter().find_map(|c| match c {
        Fragment::Box(h)
            if matches!(
                h.style.display,
                Display::Internal(DisplayInternal::TableHeaderGroup)
            ) && h.rect.height > EPS =>
        {
            Some(h)
        }
        _ => None,
    })
}

/// Whether box fragment `b` is a block container that may be sliced into
/// columns.
fn breakable_box(b: &BoxFragment, kind: FragKind) -> bool {
    if kind == FragKind::Page
        && b.kind == BoxFragmentKind::Block
        && !b.is_atomic_inline
        && !b.is_flex_or_grid_item()
        && b.transform.is_none()
        && is_breakable_table_part(b)
    {
        return true;
    }
    b.kind == BoxFragmentKind::Block
        && !b.is_atomic_inline
        && !b.is_flex_or_grid_item()
        && b.style.overflow_x == Overflow::Visible
        && b.style.overflow_y == Overflow::Visible
        && !b.style.multicol.is_multicol()
        // (Size containment makes boxes monolithic, as does paint
        // containment's clip, like `overflow: clip`; layout containment
        // does not: CSS Containment 2 §3.2.)
        && !b.style.contain.has(Contain::SIZE)
        && !b.style.contain.has(Contain::PAINT)
        && match b.style.display {
            rustomium_style::computed::Display::Normal { inside, .. } => {
                matches!(inside, DisplayInside::Flow | DisplayInside::FlowRoot)
            }
            _ => false,
        }
}

/// Whether the break before (`before`) or after a piece is forced and
/// whether it is avoided: its own `break-before` / `break-after` and those
/// of its first / last in-flow child, which propagate (CSS Fragmentation 3
/// §3.1).
fn break_value(f: &Fragment, before: bool, kind: FragKind) -> (bool, bool) {
    let Fragment::Box(b) = f else {
        return (false, false);
    };
    let v = if before {
        b.style.multicol.break_before
    } else {
        b.style.multicol.break_after
    };
    let (mut forced, mut avoid) = (kind.forces(v), kind.avoids(v));
    // (Breaks inside a box with layout containment do not propagate to
    // its parent: CSS Containment 2 §3.2.)
    if breakable(b, kind) && !b.style.contain.has(Contain::LAYOUT) {
        let child = if before {
            b.children.iter().find(|c| in_flow(c))
        } else {
            b.children.iter().rev().find(|c| in_flow(c))
        };
        if let Some(c) = child {
            let (f, a) = break_value(c, before, kind);
            forced |= f;
            avoid |= a;
        }
    }
    (forced, avoid)
}

/// An in-flow piece of content: a line or a box.
fn in_flow(f: &Fragment) -> bool {
    match f {
        Fragment::Box(b) => !b.is_float && !b.is_abspos,
        Fragment::Line(_) => true,
        Fragment::Text(_) => false,
    }
}

/// Collects the break opportunities of `children` (relative to an origin
/// at `oy`) of a box with `style` whose content box spans `content` (top,
/// bottom); `avoid` when breaks inside are avoided.
#[allow(clippy::too_many_arguments)]
fn collect(
    children: &[Fragment],
    oy: f32,
    style: &ComputedValues,
    content: (f32, f32),
    avoid: bool,
    spanners: &Spanners,
    kind: FragKind,
    out: &mut Breaks,
) {
    let mut prev: Option<&Fragment> = None;
    let n_lines = children
        .iter()
        .filter(|c| matches!(c, Fragment::Line(_)))
        .count();
    let mut line_index = 0usize;
    let mut first = true;
    // The top of the first float since the previous piece (a break before
    // the next piece resumes there, not below it).
    let mut float_top: Option<f32> = None;
    for c in children {
        let r = c.rect();
        let (top, bottom) = (oy + r.y, oy + r.y + r.height);
        if let Fragment::Box(b) = c
            && b.is_float
        {
            let t = top - b.margin.top.max(0.0);
            float_top = Some(float_top.map_or(t, |f| f.min(t)));
            if breakable_box(b, kind)
                && !avoid
                && !kind.avoids_inside(b.style.multicol.break_inside)
                && !b.children.iter().any(in_flow)
            {
                // (An empty float breaks anywhere in its content box.)
                let ct = top + b.border.top + b.padding.top;
                let cbot = bottom - b.border.bottom - b.padding.bottom;
                if cbot - ct > EPS {
                    out.free.push((ct, cbot));
                }
            } else {
                out.forbid
                    .push((top - b.margin.top, bottom + b.margin.bottom));
            }
            out.bottom = out.bottom.max(bottom + b.margin.bottom.max(0.0));
            continue;
        }
        if let Fragment::Box(b) = c
            && b.style.position == Position::Absolute
        {
            if r.height <= EPS {
                continue;
            }
            // (Absolutely positioned boxes take room in the columns: the
            // balanced height leaves it to them.)
            out.bottom = out.bottom.max(bottom);
            if !breakable_box(b, kind) {
                out.abs.push((top, bottom));
            }
            continue;
        }
        if !in_flow(c)
            || matches!(c, Fragment::Box(b) if spanners.is_spanner(b))
            || is_table_column(c)
        {
            continue;
        }
        // (An empty anonymous block, as the one before a block in an
        // inline, is no content to break after.)
        if let Fragment::Box(b) = c
            && b.node.is_none()
            && r.height <= EPS
            && !b.children.iter().any(in_flow)
        {
            continue;
        }
        out.bottom = out.bottom.max(bottom);
        // The break before this piece.
        if let Some(p) = prev {
            let pr = p.rect();
            let end = oy + pr.y + pr.height;
            let (f1, a1) = break_value(p, false, kind);
            let (f2, a2) = break_value(c, true, kind);
            let forced = f1 || f2;
            let mut avoided = avoid || a1 || a2;
            if matches!(c, Fragment::Line(_)) {
                let m = &style.multicol;
                if (line_index as u32) < m.orphans || ((n_lines - line_index) as u32) < m.widows {
                    avoided = true;
                }
            }
            out.cands.push(Cand {
                end,
                resume: float_top.map_or(top, |f| f.min(top)).max(end),
                forced,
                avoid: avoided && !forced,
            });
            // (And after the floats, before this piece.)
            if float_top.is_some_and(|f| top > f.max(end) + EPS) {
                out.cands.push(Cand {
                    end: top,
                    resume: top,
                    forced: false,
                    avoid: avoided,
                });
            }
        } else if first && top > content.0 + EPS {
            // Before the first piece, inside the parent's top padding.
            out.cands.push(Cand {
                end: content.0,
                resume: top,
                forced: false,
                avoid: true,
            });
        }
        first = false;
        float_top = None;
        if matches!(c, Fragment::Line(_)) {
            line_index += 1;
            out.forbid.push((top, bottom));
        } else if let Fragment::Box(b) = c {
            if breakable(b, kind) {
                let inner_avoid = avoid || kind.avoids_inside(b.style.multicol.break_inside);
                if kind == FragKind::Page
                    && let Some(h) = table_header(b)
                {
                    // Pages that start inside the table after its header
                    // repeat the header.
                    let head_bottom = top + h.rect.y + h.rect.height;
                    out.repeat.push((head_bottom, bottom, h.rect.height));
                }
                let ct = top + b.border.top + b.padding.top;
                let cbot = bottom - b.border.bottom - b.padding.bottom;
                if b.children.iter().any(|c| in_flow(c) || is_float(c)) {
                    collect(
                        &b.children,
                        top,
                        &b.style,
                        (ct, cbot),
                        inner_avoid,
                        spanners,
                        kind,
                        out,
                    );
                } else {
                    for a in b.children.iter() {
                        if let Fragment::Box(ab) = a
                            && ab.style.position == Position::Absolute
                            && ab.rect.height > EPS
                        {
                            let (t, bt) = (top + ab.rect.y, top + ab.rect.y + ab.rect.height);
                            out.bottom = out.bottom.max(bt);
                            if !breakable_box(ab, kind) {
                                out.abs.push((t, bt));
                            }
                        }
                    }
                }
                if !b.children.iter().any(in_flow) && !inner_avoid && cbot - ct > EPS {
                    // (Breaks go inside the content box: not into the
                    // padding or the borders.)
                    out.free.push((ct, cbot));
                }
            } else {
                out.forbid.push((top, bottom));
            }
        }
        prev = Some(c);
    }
    // After the last piece: the rest of the parent's content box.
    if let Some(p) = prev {
        let pr = p.rect();
        let end = oy + pr.y + pr.height;
        let mb = match p {
            Fragment::Box(b) => b.margin.bottom.max(0.0),
            _ => 0.0,
        };
        if content.1 > end + mb + EPS && !avoid {
            out.free.push((end + mb, content.1));
        }
    }
}

/// The spanners of a multicol container (CSS Multicol 1 §6.1): in-flow
/// `column-span: all` boxes whose ancestors up to the container are block
/// containers that do not establish formatting contexts.
#[derive(Default)]
struct Spanners {
    /// The spanner boxes and their nodes, in tree order.
    boxes: Vec<(BoxId, NodeId)>,
    nodes: HashSet<NodeId>,
    /// The nodes of the boxes between the container and the spanners.
    ancestors: HashSet<NodeId>,
    /// The boxes inside the spanners.
    inside: HashSet<BoxId>,
}

impl Spanners {
    fn find(ctx: &LayoutContext<'_>, id: BoxId, skip: usize) -> Spanners {
        let mut s = Spanners::default();
        if ctx.tree.get(id).kind == BoxKind::BlockFlow {
            let children: Vec<BoxId> = ctx
                .tree
                .get(id)
                .children
                .iter()
                .skip(skip)
                .copied()
                .collect();
            s.walk(ctx, &children, 0);
        }
        s
    }

    /// Whether `children` hold spanners (collected).
    fn walk(&mut self, ctx: &LayoutContext<'_>, children: &[BoxId], depth: usize) -> bool {
        let mut found = false;
        for &c in children {
            let b = ctx.tree.get(c);
            if b.is_out_of_flow() {
                continue;
            }
            let Some(node) = b.node.filter(|_| b.pseudo.is_none()) else {
                continue;
            };
            if b.style.multicol.span == ColumnSpan::All {
                self.boxes.push((c, node));
                self.nodes.insert(node);
                self.mark_inside(ctx, c, 0);
                found = true;
            } else if b.kind == BoxKind::BlockFlow
                && !block::establishes_bfc(&b.style)
                && !b.is_button
                // (Nor containing blocks of fixed descendants.)
                && !crate::transform::is_transformed(&b.style)
                && !b.style.contain.has(Contain::PAINT)
                && !b.style.contain.has(Contain::LAYOUT)
                && depth < crate::box_tree::MAX_DEPTH
                && self.walk(ctx, &b.children, depth + 1)
            {
                self.ancestors.insert(node);
                found = true;
            }
        }
        found
    }

    fn mark_inside(&mut self, ctx: &LayoutContext<'_>, id: BoxId, depth: usize) {
        self.inside.insert(id);
        if depth < crate::box_tree::MAX_DEPTH {
            for &c in &ctx.tree.get(id).children {
                self.mark_inside(ctx, c, depth + 1);
            }
        }
    }

    fn is_spanner(&self, b: &BoxFragment) -> bool {
        !self.nodes.is_empty()
            && b.pseudo.is_none()
            && b.node.is_some_and(|n| self.nodes.contains(&n))
    }

    fn is_ancestor(&self, b: &BoxFragment) -> bool {
        !self.ancestors.is_empty()
            && b.pseudo.is_none()
            && b.node.is_some_and(|n| self.ancestors.contains(&n))
    }

    /// The flow extents (margin box top and bottom) of the spanner
    /// fragments in `children` (relative to an origin at `oy`), in order.
    fn extents(&self, children: &[Fragment], oy: f32, out: &mut Vec<(f32, f32)>) {
        for c in children {
            let Fragment::Box(b) = c else {
                continue;
            };
            let top = oy + b.rect.y;
            if self.is_spanner(b) {
                out.push((
                    top - b.margin.top.max(0.0),
                    top + b.rect.height + b.margin.bottom.max(0.0),
                ));
            } else if self.is_ancestor(b) {
                self.extents(&b.children, top, out);
            }
        }
    }
}

/// One column: where its content starts, where a box that continues
/// after it ends (the column's bottom), where its column set ends, and
/// the offset from column coordinates to the container's.
#[derive(Debug, Clone, Copy)]
struct Col {
    start: f32,
    fill_end: f32,
    /// Where the column's content ends (its break).
    break_end: f32,
    set_end: f32,
    dx: f32,
    dy: f32,
}

/// The column of position `y` (a top edge).
fn col_of(cols: &[Col], y: f32) -> usize {
    cols.iter().rposition(|c| c.start <= y + EPS).unwrap_or(0)
}

/// The column of position `y` (a bottom edge).
fn col_of_end(cols: &[Col], y: f32) -> usize {
    cols.iter().rposition(|c| c.start < y - EPS).unwrap_or(0)
}

/// Where a child's first fragment went: column and index, or the index of
/// a spanner.
#[derive(Debug, Clone, Copy)]
enum Placed {
    Col(usize, usize),
    Spanner(usize),
}

/// The spanners laid out across the container (in its coordinates), to be
/// put into the fragments of their parents when these are not the
/// container: in the slice in the last column of the set before each.
struct Inject<'a> {
    spanners: &'a mut [Option<Fragment>],
    set_last_col: &'a [usize],
}

/// Distributes `children` (relative to an origin at `ox`, `oy`; `ox` is
/// relative to the column's left edge) into the columns: each output
/// fragment's `y` is relative to its column's start, `x` stays relative to
/// the origin. Spanners are left out (laid out separately). Returns where
/// each child's first fragment went.
#[allow(clippy::too_many_arguments)]
fn distribute(
    children: &[Fragment],
    ox: f32,
    oy: f32,
    cols: &[Col],
    spanners: &Spanners,
    inject: &mut Inject<'_>,
    kind: FragKind,
    out: &mut [Vec<Fragment>],
) -> Vec<Placed> {
    let mut placed = Vec::with_capacity(children.len());
    for c in children {
        let r = c.rect();
        let top = oy + r.y;
        let k0 = col_of(cols, top);
        let whole = |out: &mut [Vec<Fragment>]| {
            let mut f = c.clone();
            set_y(&mut f, top - cols[k0].start);
            out[k0].push(f);
            Placed::Col(k0, out[k0].len() - 1)
        };
        let Fragment::Box(b) = c else {
            placed.push(whole(out));
            continue;
        };
        if spanners.is_spanner(b) {
            let i = spanners
                .boxes
                .iter()
                .position(|&(_, n)| Some(n) == b.node)
                .unwrap_or(0);
            placed.push(Placed::Spanner(i));
            continue;
        }
        let ancestor = spanners.is_ancestor(b);
        let bottom = top + r.height;
        // (Content overflowing the box continues in the next columns.)
        let k1 = col_of_end(cols, overflow_bottom(b, top, kind)).max(k0);
        let sliceable = ancestor
            || (breakable(b, kind) || ((b.is_abspos || b.is_float) && breakable_box(b, kind)));
        if (k0 == k1 && !ancestor) || !sliceable {
            placed.push(whole(out));
            continue;
        }
        let mut sub: Vec<Vec<Fragment>> = vec![Vec::new(); cols.len()];
        let inner = distribute(
            &b.children,
            ox + r.x,
            top,
            cols,
            spanners,
            inject,
            kind,
            &mut sub,
        );
        let header = (kind == FragKind::Page).then(|| table_header(b)).flatten();
        let mut first = None;
        let mut slices = Vec::new();
        // The column the box itself ends in (later ones only hold its
        // overflow, in empty fragments).
        let own_last = col_of_end(cols, bottom).clamp(k0, k1);
        for (k, kids) in sub.iter_mut().enumerate().take(k1 + 1).skip(k0) {
            let col = cols[k];
            let start = col.start;
            let slice_top = top.max(start).min(bottom.max(start));
            let mut slice_bottom = if k < own_last {
                // (Tables end at the break, not at the page's bottom.)
                if kind == FragKind::Page && is_breakable_table_part(b) {
                    col.break_end.max(slice_top)
                } else {
                    col.fill_end.max(slice_top)
                }
            } else {
                bottom.max(slice_top)
            };
            if ancestor {
                slice_bottom = slice_bottom.min(col.set_end).max(slice_top);
            }
            let mut f = b.clone();
            f.rect = Rect::new(r.x, slice_top - start, r.width, slice_bottom - slice_top);
            if k > k0 {
                f.border.top = 0.0;
                f.padding.top = 0.0;
                f.margin.top = 0.0;
            }
            if k != own_last {
                f.border.bottom = 0.0;
                f.padding.bottom = 0.0;
                f.margin.bottom = 0.0;
                f.baseline = None;
            }
            let shift = slice_top - start;
            let mut list = std::mem::take(kids);
            for g in &mut list {
                let y = g.rect().y - shift;
                set_y(g, y);
            }
            // (Collapsed borders are positioned in the box: they move
            // with its content.)
            let mut segments: Option<Vec<CollapsedBorderSegment>> =
                f.collapsed_borders.as_ref().map(|s| {
                    s.iter()
                        .map(|seg| CollapsedBorderSegment {
                            rect: seg.rect.translate(0.0, top - slice_top),
                            ..*seg
                        })
                        .collect()
                });
            if k > k0
                && let Some(h) = header
            {
                // The table header repeats at the top of the slice (the
                // page left room for it, see `Breaks::repeat`).
                let at = list
                    .iter()
                    .filter(|g| !is_table_column(g))
                    .map(|g| g.rect().y)
                    .fold(f32::INFINITY, f32::min);
                let at = if at.is_finite() { at.max(0.0) } else { 0.0 };
                let dh = h.rect.height;
                for g in &mut list {
                    if !is_table_column(g) && g.rect().y >= at - EPS {
                        let y = g.rect().y + dh;
                        set_y(g, y);
                    }
                }
                if let Some(segs) = &mut segments {
                    for seg in segs.iter_mut() {
                        if seg.rect.y >= at - EPS {
                            seg.rect = seg.rect.translate(0.0, dh);
                        }
                    }
                }
                let mut head = Fragment::Box(h.clone());
                set_y(&mut head, at);
                list.insert(0, head);
                f.rect.height += dh;
            }
            if let Some(segs) = segments {
                f.collapsed_borders = Some(std::sync::Arc::new(segs));
            }
            f.children = list.into();
            f.abspos_slots = None;
            out[k].push(Fragment::Box(f));
            first.get_or_insert((k, out[k].len() - 1));
            slices.push((k, out[k].len() - 1, slice_top - start));
        }
        // Spanner children: into the slice before them.
        for p in &inner {
            let &Placed::Spanner(i) = p else {
                continue;
            };
            let Some(mut sp) = inject.spanners.get_mut(i).and_then(Option::take) else {
                continue;
            };
            let want = inject.set_last_col.get(i).copied().unwrap_or(k0);
            let Some(&(k, j, y_in_col)) =
                slices.iter().rev().find(|s| s.0 <= want).or(slices.first())
            else {
                continue;
            };
            let c = cols[k];
            translate(&mut sp, -(c.dx + ox + r.x), -(c.dy + y_in_col));
            if let Some(Fragment::Box(f)) = out[k].get_mut(j) {
                f.children.push(sp);
            }
        }
        // Absolutely positioned children's slots follow the children.
        if let Some(slots) = &b.abspos_slots {
            for s in slots.iter() {
                let (k, j) = match inner.get(s.index as usize) {
                    Some(&Placed::Col(k, j)) if (k0..=k1).contains(&k) => (k, j),
                    _ => {
                        let last = out[k1].last().map_or(0, |f| f.children().len());
                        (k1, last)
                    }
                };
                // The slice of this box in column `k` is its last fragment
                // there.
                if let Some(Fragment::Box(f)) = out[k].last_mut() {
                    let list = f.abspos_slots.get_or_insert_with(|| Box::new(Vec::new()));
                    list.push(crate::fragment::AbsposSlot {
                        index: u32::try_from(j).unwrap_or(u32::MAX),
                        ..*s
                    });
                }
            }
        }
        let (k, j) = first.unwrap_or((k0, 0));
        placed.push(Placed::Col(k, j));
    }
    placed
}

/// The bottom of box `b` (at `top`) and its in-flow descendants in
/// breakable boxes.
fn overflow_bottom(b: &BoxFragment, top: f32, kind: FragKind) -> f32 {
    let mut bottom = top + b.rect.height;
    if breakable_box(b, kind) {
        // (Absolutely positioned descendants go to the columns they are
        // in as well.)
        let abspos = |c: &Fragment| matches!(c, Fragment::Box(cb) if cb.style.position == Position::Absolute);
        for c in b
            .children
            .iter()
            .filter(|c| in_flow(c) || abspos(c) || is_float(c))
        {
            let r = c.rect();
            bottom = bottom.max(match c {
                Fragment::Box(cb) => overflow_bottom(cb, top + r.y, kind),
                _ => top + r.y + r.height,
            });
        }
    }
    bottom
}

fn set_y(f: &mut Fragment, y: f32) {
    match f {
        Fragment::Box(b) => b.rect.y = y,
        Fragment::Line(l) => l.rect.y = y,
        Fragment::Text(t) => t.rect.y = y,
    }
}

fn translate(f: &mut Fragment, dx: f32, dy: f32) {
    match f {
        Fragment::Box(b) => b.translate(dx, dy),
        Fragment::Line(l) => l.rect = l.rect.translate(dx, dy),
        Fragment::Text(t) => t.rect = t.rect.translate(dx, dy),
    }
}

/// The break opportunities of the content `children` of the page area
/// (the root fragment, whose style is `style`) in paged media.
pub(crate) fn collect_page_breaks(children: &[Fragment], style: &ComputedValues, out: &mut Breaks) {
    collect(
        children,
        0.0,
        style,
        (0.0, 0.0),
        false,
        &Spanners::default(),
        FragKind::Page,
        out,
    );
    // (After the flow, absolutely positioned boxes break anywhere.)
    let flow_end = children
        .iter()
        .filter(|c| in_flow(c))
        .map(|c| {
            let r = c.rect();
            r.y + r.height
        })
        .fold(0.0f32, f32::max);
    if out.bottom > flow_end + EPS {
        out.free.push((flow_end, out.bottom));
    }
}

/// Distributes the page area's content `children` into pages starting
/// and ending at `spans` (from [`Breaks::fill`] with page height
/// `height`): each page's fragments relative to the page's top.
pub(crate) fn distribute_pages(
    children: &[Fragment],
    spans: &[(f32, f32)],
    height: f32,
) -> Vec<Vec<Fragment>> {
    let cols: Vec<Col> = spans
        .iter()
        .map(|&(s, e)| Col {
            start: s,
            fill_end: (s + height).max(e),
            break_end: e,
            set_end: f32::MAX,
            dx: 0.0,
            dy: 0.0,
        })
        .collect();
    let mut out: Vec<Vec<Fragment>> = vec![Vec::new(); cols.len()];
    let mut inject = Inject {
        spanners: &mut [],
        set_last_col: &[],
    };
    distribute(
        children,
        0.0,
        0.0,
        &cols,
        &Spanners::default(),
        &mut inject,
        FragKind::Page,
        &mut out,
    );
    out
}

/// The break opportunities of `all` in the flow range `[a, b]`, relative
/// to `a`, with the content bottom `bottom`.
fn sub_breaks(all: &Breaks, a: f32, b: f32, bottom: f32) -> Breaks {
    let within = |y: f32| y > a + EPS && y <= b + EPS;
    Breaks {
        cands: all
            .cands
            .iter()
            .filter(|c| within(c.end))
            .map(|c| Cand {
                end: c.end - a,
                resume: c.resume.min(b) - a,
                ..*c
            })
            .collect(),
        free: all
            .free
            .iter()
            .filter(|&&(x, y)| y > a && x < b)
            .map(|&(x, y)| (x.max(a) - a, y.min(b) - a))
            .collect(),
        forbid: all.forbid.iter().map(|&(x, y)| (x - a, y - a)).collect(),
        bottom: (bottom - a).max(0.0),
        abs: all.abs.iter().map(|&(x, y)| (x - a, y - a)).collect(),
        repeat: Vec::new(),
    }
}

/// A full-width block of a multicol container: a spanner or a fieldset's
/// rendered legend. Lays out `child` at `y` after the margins `strut`;
/// returns its fragment, the position of its bottom and its bottom margin
/// (which collapses with the top margin of a spanner right after it).
#[allow(clippy::too_many_arguments)]
fn layout_full_width(
    ctx: &mut LayoutContext<'_>,
    child: BoxId,
    y: f32,
    strut: Strut,
    content_x: f32,
    cb: Cb,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) -> (Fragment, f32, Strut) {
    let mut bfc = Bfc::default();
    let mut flow = Flow {
        cursor_y: y,
        strut,
        resolved_at: Some(y),
        leading: Strut::default(),
        unresolved_reads: false,
    };
    let full = Cb {
        width: cb.width,
        height: None,
        rtl: cb.rtl,
    };
    let (frag, mut pend) =
        block::layout_in_flow_block(ctx, child, &mut bfc, &mut flow, content_x, full);
    if let Some(b) = frag.baseline {
        *baseline = Some(frag.rect.y + b);
    }
    pending.append(&mut pend);
    (Fragment::Box(frag), flow.cursor_y.max(y), flow.strut)
}

/// Lays out the contents of multicol container `id` (content box at
/// `content_x`, `content_top` in its border box; `cb` is its content box)
/// into columns, with the column height limited to `limit` when given.
/// Returns the content height and the column rules.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_columns(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    content_x: f32,
    content_top: f32,
    cb: Cb,
    limit: Option<f32>,
    out: &mut Vec<Fragment>,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) -> (f32, Vec<CollapsedBorderSegment>) {
    let style = ctx.tree.get(id).style.clone();
    let gap = column_gap(&style, cb.width);
    let (n, _) = resolve_columns(style.multicol.count, style.multicol.width, cb.width, gap);
    // Column widths and positions in 1/64 px, as layout units elsewhere:
    // fractional gaps do not add up rounding errors across many columns.
    let snap = |v: f64| ((v * 64.0).round() / 64.0) as f32;
    let pitch = (f64::from(cb.width.max(0.0)) + f64::from(gap)) / f64::from(n);
    let w = snap((pitch - f64::from(gap)).max(0.0));
    // (Percentage heights resolve against the column height: the
    // container's, when definite.)
    let col_cb = Cb {
        width: w,
        height: cb.height,
        rtl: cb.rtl,
    };
    let col_x = |k: usize| {
        let off = snap(k as f64 * pitch);
        if cb.rtl {
            content_x + cb.width - w - off
        } else {
            content_x + off
        }
    };
    let mut y = content_top;
    // A fieldset's rendered legend is outside the columns.
    let mut skip = 0;
    let legend = {
        let b = ctx.tree.get(id);
        b.rendered_legend.and_then(|l| {
            let &first = b.children.first()?;
            (b.kind == BoxKind::BlockFlow && ctx.tree.get(first).node == Some(l)).then_some(first)
        })
    };
    if let Some(l) = legend {
        let (f, after, strut) = layout_full_width(
            ctx,
            l,
            y,
            Strut::default(),
            content_x,
            cb,
            pending,
            baseline,
        );
        out.push(f);
        y = after + strut.resolve();
        skip = 1;
    }
    let spanners = Spanners::find(ctx, id, skip);

    // 1. The content in one column.
    let mut bfc = Bfc::default();
    let mut flow = Flow {
        cursor_y: 0.0,
        strut: Strut::default(),
        resolved_at: Some(0.0),
        leading: Strut::default(),
        unresolved_reads: false,
    };
    let mut seg = Vec::new();
    let mut seg_pending = Vec::new();
    let mut seg_baseline = None;
    if ctx.tree.get(id).kind == BoxKind::BlockFlow {
        let len = ctx.tree.get(id).children.len();
        block::layout_block_children_in(
            ctx,
            id,
            skip..len,
            &mut bfc,
            &mut flow,
            0.0,
            col_cb,
            &mut seg,
            &mut seg_pending,
            &mut seg_baseline,
        );
    } else {
        block::layout_contents(
            ctx,
            id,
            &mut bfc,
            &mut flow,
            0.0,
            col_cb,
            &mut seg,
            &mut seg_pending,
            &mut seg_baseline,
        );
    }
    let mut flow_end = flow.hypothetical_y();
    if let Some(fb) = bfc.floats.max_bottom() {
        flow_end = flow_end.max(fb);
    }

    // 2. Break opportunities and the column sets between the spanners.
    let mut all = Breaks::default();
    collect(
        &seg,
        0.0,
        &style,
        (0.0, 0.0),
        false,
        &spanners,
        FragKind::Column,
        &mut all,
    );
    // (After the flow, absolutely positioned boxes break anywhere.)
    if all.bottom > flow_end + EPS {
        all.free.push((flow_end, all.bottom));
    }
    let mut extents = Vec::new();
    spanners.extents(&seg, 0.0, &mut extents);
    // (start, end) of each column set in the flow.
    let mut sets = Vec::with_capacity(extents.len() + 1);
    let mut a = 0.0f32;
    for &(top, bottom) in &extents {
        let b = top.max(a);
        sets.push((a, b));
        a = bottom.max(b);
    }
    // (The last set holds content overflowing the flow as well.)
    sets.push((a, flow_end.max(all.bottom).max(a)));

    let mut cols: Vec<Col> = Vec::new();
    let mut rules = Vec::new();
    // Per column set: its first column and column count.
    let mut set_cols = Vec::with_capacity(sets.len());
    let last_set = sets.len() - 1;
    let mut full_out: Vec<Option<Fragment>> = Vec::with_capacity(extents.len());
    // (The index of the last column of each set before a spanner.)
    let mut set_last_col = Vec::with_capacity(extents.len());
    // Margins of spanners collapse through an empty column set.
    let mut strut = Strut::default();
    for (i, &(a, b)) in sets.iter().enumerate() {
        let last = i == last_set;
        let empty = b - a <= EPS;
        if !empty || last {
            y += strut.resolve();
            strut = Strut::default();
        }
        let bottom = if last { all.bottom.max(a) } else { b };
        let breaks = sub_breaks(&all, a, b, bottom);
        let remaining = limit.map(|l| (l - (y - content_top)).max(0.0));
        let (h, spans) = match (style.multicol.fill, remaining) {
            // (Column sets before a spanner are balanced.)
            (ColumnFill::Auto, Some(r)) if last => (r, breaks.fill(r)),
            // (With no height to fill, the first column takes everything
            // up to a forced break.)
            (ColumnFill::Auto, None) if last => {
                let spans = breaks.fill(UNBOUNDED);
                let h = spans.iter().map(|&(s, e)| e - s).fold(0.0f32, f32::max);
                (h, spans)
            }
            (_, cap) => breaks.balanced(n, cap),
        };
        // The column height: the tallest column's content.
        let mut used = spans.iter().map(|&(s, e)| e - s).fold(0.0f32, f32::max);
        if let Some(&(s, _)) = spans.last() {
            used = used.max(b - a - s);
        }
        if let Some(r) = remaining {
            used = if last { r } else { used.min(r.max(h)) };
        }
        let first = cols.len();
        for (k, &(s, e)) in spans.iter().enumerate() {
            cols.push(Col {
                start: s + a,
                fill_end: (s + h).max(e) + a,
                break_end: e + a,
                set_end: b,
                dx: col_x(k),
                dy: y,
            });
        }
        if empty && !last {
            used = 0.0;
        }
        set_cols.push((first, spans.len(), y, used));
        y += used;
        if i < last_set {
            set_last_col.push(cols.len() - 1);
            let child = spanners.boxes[i].0;
            let (f, after, st) =
                layout_full_width(ctx, child, y, strut, content_x, cb, pending, baseline);
            full_out.push(Some(f));
            y = after;
            strut = st;
        }
    }
    y += strut.resolve();

    // 3. The fragments into the columns.
    let mut per: Vec<Vec<Fragment>> = vec![Vec::new(); cols.len()];
    let mut inject = Inject {
        spanners: &mut full_out,
        set_last_col: &set_last_col,
    };
    let placed = distribute(
        &seg,
        0.0,
        0.0,
        &cols,
        &spanners,
        &mut inject,
        FragKind::Column,
        &mut per,
    );

    // Column rules between columns that both have content.
    // (Snapped as border widths: thin rules are at least 1px.)
    let rule_w = match style.multicol.used_rule_width() {
        w if w <= 0.0 => 0.0,
        w if w < 1.0 => 1.0,
        w => w.floor(),
    };
    if rule_w > 0.0 && n > 1 {
        let color = style.multicol.rule_color.unwrap_or(style.color);
        for &(first, count, top, used) in &set_cols {
            if used <= 0.0 {
                continue;
            }
            for k in first + 1..first + count {
                if per[k - 1].is_empty() || per[k].is_empty() {
                    continue;
                }
                let x = if cb.rtl {
                    cols[k].dx + w + gap / 2.0
                } else {
                    cols[k].dx - gap / 2.0
                };
                rules.push(CollapsedBorderSegment {
                    rect: Rect::new(x - rule_w / 2.0, top, rule_w, used),
                    style: style.multicol.rule_style,
                    color,
                    horizontal: false,
                });
            }
        }
    }

    // The output order: each column set's columns, then its spanner.
    let base = out.len();
    let mut col_index = vec![0usize; cols.len()];
    let mut spanner_index = vec![0usize; full_out.len()];
    let mut at = base;
    for (i, &(first, count, _, _)) in set_cols.iter().enumerate() {
        for k in first..first + count {
            col_index[k] = at;
            at += per[k].len();
        }
        if let Some(Some(_)) = full_out.get(i) {
            spanner_index[i] = at;
            at += 1;
        }
    }
    let mut full_out = full_out.into_iter();
    let mut per_iter = per.into_iter().enumerate();
    for &(_, count, _, _) in &set_cols {
        for (k, list) in per_iter.by_ref().take(count) {
            let c = cols[k];
            for mut f in list {
                translate(&mut f, c.dx, c.dy);
                out.push(f);
            }
        }
        if let Some(Some(f)) = full_out.next() {
            out.push(f);
        }
    }

    // Absolutely positioned boxes: static positions and slots in the
    // columns (those inside spanners came with their full-width layout).
    for mut p in seg_pending {
        if spanners.inside.contains(&p.box_id) {
            continue;
        }
        let k = col_of(&cols, p.static_pos.y);
        let c = cols[k];
        p.static_pos = Point::new(p.static_pos.x + c.dx, p.static_pos.y - c.start + c.dy);
        if let Some((parent, index)) = p.slot
            && parent == id
        {
            let new = match placed.get(index as usize) {
                Some(&Placed::Col(k, j)) => col_index[k] + j,
                Some(&Placed::Spanner(i)) => spanner_index.get(i).copied().unwrap_or(at),
                None => at,
            };
            p.slot = Some((id, u32::try_from(new).unwrap_or(u32::MAX)));
        }
        pending.push(p);
    }
    if let Some(b) = seg_baseline {
        let c = cols[col_of(&cols, b)];
        *baseline = Some(b - c.start + c.dy);
    }
    (y - content_top, rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(end: f32, resume: f32) -> Cand {
        Cand {
            end,
            resume,
            forced: false,
            avoid: false,
        }
    }

    /// Ten lines of 10px.
    fn lines(n: usize) -> Breaks {
        let mut b = Breaks::default();
        for i in 1..n {
            let y = i as f32 * 10.0;
            b.cands.push(cand(y, y));
        }
        for i in 0..n {
            let y = i as f32 * 10.0;
            b.forbid.push((y, y + 10.0));
        }
        b.bottom = n as f32 * 10.0;
        b
    }

    #[test]
    fn count_and_width_resolution() {
        // column-count alone.
        assert_eq!(resolve_columns(Some(3), None, 320.0, 10.0), (3, 100.0));
        // column-width alone: as many as fit, widened to fill.
        assert_eq!(resolve_columns(None, Some(100.0), 320.0, 10.0), (3, 100.0));
        assert_eq!(resolve_columns(None, Some(120.0), 320.0, 10.0), (2, 155.0));
        // Both: the count is a maximum.
        assert_eq!(resolve_columns(Some(5), Some(50.0), 320.0, 10.0), (5, 56.0));
        assert_eq!(
            resolve_columns(Some(2), Some(50.0), 320.0, 10.0),
            (2, 155.0)
        );
        // Narrower than one column: one column of the available width.
        assert_eq!(resolve_columns(None, Some(500.0), 320.0, 10.0), (1, 320.0));
        // Gaps wider than the container: zero-width columns.
        assert_eq!(resolve_columns(Some(3), None, 10.0, 20.0).1, 0.0);
    }

    #[test]
    fn balancing_lines() {
        let b = lines(10);
        assert_eq!(b.balance(3, None), 40.0);
        let cols = b.fill(40.0);
        assert_eq!(cols, vec![(0.0, 40.0), (40.0, 80.0), (80.0, 100.0)]);
        assert_eq!(b.balance(2, None), 50.0);
        assert_eq!(b.balance(1, None), 100.0);
        // A limit caps the height: overflow columns.
        assert_eq!(b.balance(2, Some(30.0)), 30.0);
        assert_eq!(b.fill(30.0).len(), 4);
    }

    #[test]
    fn monolithic_pieces_overflow() {
        // A 50px piece then a 10px one in a 20px column.
        let mut b = Breaks::default();
        b.cands.push(cand(50.0, 50.0));
        b.forbid.push((0.0, 50.0));
        b.bottom = 60.0;
        assert_eq!(b.fill(20.0), vec![(0.0, 50.0), (50.0, 60.0)]);
        // Two columns at any height: the first overflows.
        assert_eq!(b.balance(2, None), 30.0);
        assert_eq!(b.balance(1, None), 60.0);
    }

    #[test]
    fn forced_breaks_and_margins() {
        let mut b = lines(4);
        b.cands[0].forced = true;
        // A break after the first line however tall the column.
        assert_eq!(b.fill(100.0), vec![(0.0, 10.0), (10.0, 40.0)]);
        // Margins at a break are truncated: the next column starts at the
        // next box.
        let mut m = Breaks::default();
        m.cands.push(cand(20.0, 30.0));
        m.forbid.push((0.0, 20.0));
        m.forbid.push((30.0, 50.0));
        m.bottom = 50.0;
        assert_eq!(m.fill(25.0), vec![(0.0, 20.0), (30.0, 50.0)]);
    }

    #[test]
    fn empty_boxes_break_anywhere() {
        let mut b = Breaks::default();
        b.free.push((0.0, 300.0));
        b.bottom = 300.0;
        let h = b.balance(3, None);
        assert!((h - 100.0).abs() < 0.1, "{h}");
        assert_eq!(b.fill(h).len(), 3);
    }

    #[test]
    fn avoided_breaks_are_a_last_resort() {
        let mut b = lines(4);
        b.cands[1].avoid = true;
        // The break at 20 is avoided: 10 is taken instead.
        assert_eq!(b.next_break(0.0, 25.0).map(|c| c.end), Some(10.0));
        b.cands[0].avoid = true;
        assert_eq!(b.next_break(0.0, 25.0).map(|c| c.end), Some(20.0));
    }
}
