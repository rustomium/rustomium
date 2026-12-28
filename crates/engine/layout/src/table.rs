//! Table layout.
//!
//! - CSS 2 §17 (tables): <https://www.w3.org/TR/CSS2/tables.html>
//!   - §17.4 table box / wrapper and captions (`caption-side`)
//!   - §17.5.2 width algorithms: automatic (§17.5.2.2) and fixed (§17.5.2.1)
//!   - §17.5.3 table height and row heights, §17.5.4 cell `vertical-align`
//!   - §17.6.1 separated borders (`border-spacing`, `empty-cells`)
//!   - §17.6.2 collapsing borders and conflict resolution (§17.6.2.1)
//! - HTML table processing model (slots, `colspan`/`rowspan`, row groups):
//!   <https://html.spec.whatwg.org/multipage/tables.html#table-processing-model>
//! - CSS Tables 3, where clearer (column width distribution "guesses",
//!   §3.9.3 <https://www.w3.org/TR/css-tables-3/#width-distribution>).
//!
//! Structure of the fragments: the table box fragment (node = the table
//! element) contains column/column-group fragments (backgrounds only),
//! row-group fragments, row fragments and cell fragments; a cell spanning
//! rows is a child of its first row and extends below it. With captions,
//! an anonymous wrapper fragment holds the captions and the table box
//! (§17.4); it carries the table's positioning and margins.
//!
//! Complexity is linear in the number of grid slots; all per-table data is
//! computed once per layout pass and cached.
//!
//! Gaps: `visibility: collapse` rows/columns are shown; percentage heights
//! of cell contents are not resolved against the row height; only
//! horizontal writing modes.

use std::rc::Rc;
use std::sync::Arc;

use rustomium_style::computed::{
    BorderCollapse, BorderSide, BorderStyle, BoxSizing, CaptionSide, ComputedValues, Direction,
    Display, DisplayInternal, EmptyCells, Position, Rgba, Size, TableLayout, VerticalAlign,
    Visibility,
};

use crate::block::{self, Cb, PendingAbs, layout_bfc_root, new_box_fragment, offset_pending};
use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::flex::first_baseline;
use crate::fragment::{BoxFragment, BoxFragmentKind, CollapsedBorderSegment, Fragment};
use crate::geom::{Edges, Point, Rect};
use crate::intrinsic::intrinsic_sizes;
use crate::positioned;
use crate::sizing::{self, AutoWidth, Horizontal};

/// Upper bound on columns (HTML caps `colspan` at 1000; keep grids sane).
const MAX_COLUMNS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct CellInfo {
    id: BoxId,
    row: usize,
    col: usize,
    rowspan: usize,
    colspan: usize,
}

#[derive(Debug, Clone)]
struct RowInfo {
    id: BoxId,
    /// Range into `TableData::cells` of the cells starting in this row.
    cells: std::ops::Range<usize>,
}

#[derive(Debug, Clone)]
struct GroupInfo {
    /// `None` for the implicit group of rows that are direct table children.
    id: Option<BoxId>,
    rows: std::ops::Range<usize>,
}

/// A column or column-group box and the columns it covers.
#[derive(Debug, Clone, Copy)]
struct ColBox {
    id: BoxId,
    start: usize,
    span: usize,
    group: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ColMeasure {
    min: f32,
    max: f32,
    /// Percentage as a fraction (0 when none).
    pct: f32,
    /// Has a fixed (absolute) width from a cell or column.
    fixed: bool,
}

/// A resolved collapsed border edge (CSS 2 §17.6.2.1).
#[derive(Debug, Clone, Copy)]
struct Edge {
    side: BorderSide,
    /// Origin precedence: cell 5, row 4, row group 3, column 2, column group 1, table 0.
    origin: u8,
}

impl Edge {
    const NONE: Edge = Edge {
        side: BorderSide::NONE,
        origin: 0,
    };
}

fn style_rank(s: BorderStyle) -> u8 {
    match s {
        BorderStyle::Hidden => 10,
        BorderStyle::Double => 8,
        BorderStyle::Solid => 7,
        BorderStyle::Dashed => 6,
        BorderStyle::Dotted => 5,
        BorderStyle::Ridge => 4,
        BorderStyle::Outset => 3,
        BorderStyle::Groove => 2,
        BorderStyle::Inset => 1,
        BorderStyle::None => 0,
    }
}

/// Whether `cand` beats `cur` in border conflict resolution (CSS 2
/// §17.6.2.1): `hidden` wins, then wider, then style, then origin; ties
/// keep the earlier (left/top) border.
fn beats(cand: &Edge, cur: &Edge) -> bool {
    let ch = cand.side.style == BorderStyle::Hidden;
    let uh = cur.side.style == BorderStyle::Hidden;
    if uh {
        return false;
    }
    if ch {
        return true;
    }
    let cw = if cand.side.style == BorderStyle::None {
        0.0
    } else {
        cand.side.width
    };
    let uw = if cur.side.style == BorderStyle::None {
        0.0
    } else {
        cur.side.width
    };
    if cw != uw {
        return cw > uw;
    }
    let (cr, ur) = (style_rank(cand.side.style), style_rank(cur.side.style));
    if cr != ur {
        return cr > ur;
    }
    cand.origin > cur.origin
}

/// Resolved collapsed borders of the whole grid.
#[derive(Debug, Clone, Default)]
struct Collapsed {
    /// `(nrows + 1) × ncols` horizontal edges.
    h: Vec<Edge>,
    /// `nrows × (ncols + 1)` vertical edges.
    v: Vec<Edge>,
    /// Edges strictly inside a spanning cell (not painted).
    h_interior: Vec<bool>,
    v_interior: Vec<bool>,
    /// Per cell: used (half) border widths.
    cell_border: Vec<Edges>,
    /// The table's used border widths (half of the outer edges).
    table_border: Edges,
}

impl Collapsed {
    fn edge_width(e: &Edge) -> f32 {
        match e.side.style {
            BorderStyle::None | BorderStyle::Hidden => 0.0,
            _ => e.side.width.max(0.0),
        }
    }
}

/// Everything about one table that does not depend on the available width.
#[derive(Debug)]
pub(crate) struct TableData {
    rows: Vec<RowInfo>,
    groups: Vec<GroupInfo>,
    cells: Vec<CellInfo>,
    captions: Vec<BoxId>,
    /// Absolutely positioned children of the table box (out of flow).
    abspos: Vec<BoxId>,
    col_boxes: Vec<ColBox>,
    ncols: usize,
    /// Per column: the `col` box defining it and its column group.
    col_of: Vec<(Option<BoxId>, Option<BoxId>)>,
    collapse: bool,
    collapsed: Collapsed,
    /// Column measures for the automatic algorithm (border-box widths of
    /// the cells, excluding spacing).
    measures: Vec<ColMeasure>,
}

fn is_caption(ctx: &LayoutContext<'_>, id: BoxId) -> bool {
    let b = ctx.tree.get(id);
    b.is_block_container()
        && matches!(
            b.style.display,
            Display::Internal(DisplayInternal::TableCaption)
        )
}

/// Builds (or fetches) the grid of table `id`.
pub(crate) fn table_data(ctx: &mut LayoutContext<'_>, id: BoxId) -> Rc<TableData> {
    if let Some(d) = ctx.table_cache.get(&id) {
        return d.clone();
    }
    let d = Rc::new(build(ctx, id));
    ctx.table_cache.insert(id, d.clone());
    d
}

fn build(ctx: &mut LayoutContext<'_>, id: BoxId) -> TableData {
    let tree = ctx.tree;
    let table = tree.get(id);
    let style = table.style.clone();
    let mut captions = Vec::new();
    let mut col_boxes = Vec::new();
    let mut col_of: Vec<(Option<BoxId>, Option<BoxId>)> = Vec::new();
    let mut header: Option<BoxId> = None;
    let mut footer: Option<BoxId> = None;
    // Groups in source order: Some(group box) or a run of bare rows.
    enum Src {
        Group(BoxId),
        Bare(Vec<BoxId>),
    }
    let mut srcs: Vec<Src> = Vec::new();
    let mut abspos: Vec<BoxId> = Vec::new();
    for &c in &table.children {
        let b = tree.get(c);
        match b.kind {
            BoxKind::TableColumnGroup => {
                let start = col_of.len();
                if b.children.is_empty() {
                    let span = (b.span.max(1) as usize).min(MAX_COLUMNS);
                    for _ in 0..span {
                        col_of.push((None, Some(c)));
                    }
                } else {
                    for &col in &b.children {
                        let span = (tree.get(col).span.max(1) as usize).min(MAX_COLUMNS);
                        col_boxes.push(ColBox {
                            id: col,
                            start: col_of.len(),
                            span,
                            group: false,
                        });
                        for _ in 0..span {
                            col_of.push((Some(col), Some(c)));
                        }
                    }
                }
                col_boxes.push(ColBox {
                    id: c,
                    start,
                    span: col_of.len() - start,
                    group: true,
                });
            }
            BoxKind::TableColumn => {
                let span = (b.span.max(1) as usize).min(MAX_COLUMNS);
                col_boxes.push(ColBox {
                    id: c,
                    start: col_of.len(),
                    span,
                    group: false,
                });
                for _ in 0..span {
                    col_of.push((Some(c), None));
                }
            }
            BoxKind::TableRowGroup => {
                let d = b.style.display;
                if header.is_none() && d == Display::Internal(DisplayInternal::TableHeaderGroup) {
                    header = Some(c);
                } else if footer.is_none()
                    && d == Display::Internal(DisplayInternal::TableFooterGroup)
                {
                    footer = Some(c);
                } else {
                    srcs.push(Src::Group(c));
                }
            }
            BoxKind::TableRow => match srcs.last_mut() {
                Some(Src::Bare(v)) => v.push(c),
                _ => srcs.push(Src::Bare(vec![c])),
            },
            _ => {
                if b.is_absolutely_positioned() {
                    abspos.push(c);
                } else if is_caption(ctx, c) {
                    captions.push(c);
                }
            }
        }
        if col_of.len() > MAX_COLUMNS {
            col_of.truncate(MAX_COLUMNS);
        }
    }
    // Display order: header, bodies, footer (CSS 2 §17.2).
    let mut ordered: Vec<(Option<BoxId>, Vec<BoxId>)> = Vec::new();
    // Rows of a group; absolutely positioned children are out of flow.
    let mut group_rows = |g: BoxId| -> Vec<BoxId> {
        let mut rows = Vec::new();
        for &c in &tree.get(g).children {
            if tree.get(c).is_absolutely_positioned() {
                abspos.push(c);
            } else {
                rows.push(c);
            }
        }
        rows
    };
    if let Some(hd) = header {
        ordered.push((Some(hd), group_rows(hd)));
    }
    for s in srcs {
        match s {
            Src::Group(g) => ordered.push((Some(g), group_rows(g))),
            Src::Bare(rows) => ordered.push((None, rows)),
        }
    }
    if let Some(ft) = footer {
        ordered.push((Some(ft), group_rows(ft)));
    }

    // Slot assignment (HTML table processing model, simplified).
    let mut rows = Vec::new();
    let mut groups = Vec::new();
    let mut cells: Vec<CellInfo> = Vec::new();
    let mut cover: Vec<u32> = Vec::new();
    for (gid, grows) in ordered {
        let first_row = rows.len();
        cover.iter_mut().for_each(|c| *c = 0);
        let n_in_group = grows.len();
        for (ri, rid) in grows.into_iter().enumerate() {
            let r = rows.len();
            let cell_start = cells.len();
            let mut col = 0usize;
            for &cid in &tree.get(rid).children {
                let cb = tree.get(cid);
                if cb.is_absolutely_positioned() {
                    abspos.push(cid);
                    continue;
                }
                while col < cover.len() && cover[col] > 0 {
                    col += 1;
                }
                if col >= MAX_COLUMNS {
                    break;
                }
                let colspan = (cb.span.max(1) as usize).min(MAX_COLUMNS - col);
                let remaining = n_in_group - ri;
                let rowspan = match cb.row_span {
                    0 => remaining,
                    n => (n as usize).min(remaining),
                }
                .max(1);
                if cover.len() < col + colspan {
                    cover.resize(col + colspan, 0);
                }
                for c in &mut cover[col..col + colspan] {
                    *c = (*c).max(rowspan as u32);
                }
                cells.push(CellInfo {
                    id: cid,
                    row: r,
                    col,
                    rowspan,
                    colspan,
                });
                col += colspan;
            }
            rows.push(RowInfo {
                id: rid,
                cells: cell_start..cells.len(),
            });
            for c in &mut cover {
                *c = c.saturating_sub(1);
            }
        }
        groups.push(GroupInfo {
            id: gid,
            rows: first_row..rows.len(),
        });
    }
    let ncols = cover.len().max(col_of.len()).min(MAX_COLUMNS);
    col_of.resize(ncols, (None, None));

    let collapse = style.border_collapse == BorderCollapse::Collapse;
    let mut data = TableData {
        rows,
        groups,
        cells,
        captions,
        abspos,
        col_boxes,
        ncols,
        col_of,
        collapse,
        collapsed: Collapsed::default(),
        measures: Vec::new(),
    };
    if collapse {
        data.collapsed = resolve_collapsed(ctx, id, &data);
    }
    data.measures = measure_columns(ctx, &style, &data);
    data
}

/// Resolves every collapsed border edge of the grid (CSS 2 §17.6.2.1).
fn resolve_collapsed(ctx: &LayoutContext<'_>, table: BoxId, d: &TableData) -> Collapsed {
    let tree = ctx.tree;
    let nr = d.rows.len();
    let nc = d.ncols;
    let mut c = Collapsed {
        h: vec![Edge::NONE; (nr + 1) * nc],
        v: vec![Edge::NONE; nr * (nc + 1)],
        h_interior: vec![false; (nr + 1) * nc],
        v_interior: vec![false; nr * (nc + 1)],
        cell_border: vec![Edges::ZERO; d.cells.len()],
        table_border: Edges::ZERO,
    };
    let hi = |r: usize, col: usize| r * nc + col;
    let vi = |r: usize, col: usize| r * (nc + 1) + col;
    let put = |slot: &mut Edge, side: BorderSide, origin: u8| {
        let cand = Edge { side, origin };
        if beats(&cand, slot) {
            *slot = cand;
        }
    };
    let ts = &tree.get(table).style.border;
    // Table (origin 0): outer edges.
    for col in 0..nc {
        put(&mut c.h[hi(0, col)], ts.top, 0);
        put(&mut c.h[hi(nr, col)], ts.bottom, 0);
    }
    for r in 0..nr {
        put(&mut c.v[vi(r, 0)], ts.left, 0);
        put(&mut c.v[vi(r, nc)], ts.right, 0);
    }
    // Column groups (1) and columns (2).
    for cbx in &d.col_boxes {
        let s = &tree.get(cbx.id).style.border;
        let origin = if cbx.group { 1 } else { 2 };
        let end = (cbx.start + cbx.span).min(nc);
        if cbx.start >= end {
            continue;
        }
        for r in 0..nr {
            put(&mut c.v[vi(r, cbx.start)], s.left, origin);
            put(&mut c.v[vi(r, end)], s.right, origin);
        }
        for col in cbx.start..end {
            put(&mut c.h[hi(0, col)], s.top, origin);
            put(&mut c.h[hi(nr, col)], s.bottom, origin);
        }
    }
    // Row groups (3).
    for g in &d.groups {
        let Some(gid) = g.id else { continue };
        if g.rows.is_empty() {
            continue;
        }
        let s = &tree.get(gid).style.border;
        for col in 0..nc {
            put(&mut c.h[hi(g.rows.start, col)], s.top, 3);
            put(&mut c.h[hi(g.rows.end, col)], s.bottom, 3);
        }
        for r in g.rows.clone() {
            put(&mut c.v[vi(r, 0)], s.left, 3);
            put(&mut c.v[vi(r, nc)], s.right, 3);
        }
    }
    // Rows (4).
    for (r, row) in d.rows.iter().enumerate() {
        let s = &tree.get(row.id).style.border;
        for col in 0..nc {
            put(&mut c.h[hi(r, col)], s.top, 4);
            put(&mut c.h[hi(r + 1, col)], s.bottom, 4);
        }
        put(&mut c.v[vi(r, 0)], s.left, 4);
        put(&mut c.v[vi(r, nc)], s.right, 4);
    }
    // Cells (5), in row-major order so ties go to the left/top cell.
    for cell in &d.cells {
        let s = &tree.get(cell.id).style.border;
        let (r0, r1) = (cell.row, (cell.row + cell.rowspan).min(nr));
        let (c0, c1) = (cell.col, (cell.col + cell.colspan).min(nc));
        for col in c0..c1 {
            put(&mut c.h[hi(r0, col)], s.top, 5);
            put(&mut c.h[hi(r1, col)], s.bottom, 5);
            for r in r0 + 1..r1 {
                c.h_interior[hi(r, col)] = true;
            }
        }
        for r in r0..r1 {
            put(&mut c.v[vi(r, c0)], s.left, 5);
            put(&mut c.v[vi(r, c1)], s.right, 5);
            for col in c0 + 1..c1 {
                c.v_interior[vi(r, col)] = true;
            }
        }
    }
    // Used widths: half of the resolved edges (max along spans).
    for (i, cell) in d.cells.iter().enumerate() {
        let (r0, r1) = (cell.row, (cell.row + cell.rowspan).min(nr));
        let (c0, c1) = (cell.col, (cell.col + cell.colspan).min(nc));
        let mut e = Edges::ZERO;
        for col in c0..c1 {
            e.top = e.top.max(Collapsed::edge_width(&c.h[hi(r0, col)]));
            e.bottom = e.bottom.max(Collapsed::edge_width(&c.h[hi(r1, col)]));
        }
        for r in r0..r1 {
            e.left = e.left.max(Collapsed::edge_width(&c.v[vi(r, c0)]));
            e.right = e.right.max(Collapsed::edge_width(&c.v[vi(r, c1)]));
        }
        c.cell_border[i] = Edges::new(e.top / 2.0, e.right / 2.0, e.bottom / 2.0, e.left / 2.0);
    }
    let mut tb = Edges::ZERO;
    for col in 0..nc {
        tb.top = tb.top.max(Collapsed::edge_width(&c.h[hi(0, col)]));
        tb.bottom = tb.bottom.max(Collapsed::edge_width(&c.h[hi(nr, col)]));
    }
    for r in 0..nr {
        tb.left = tb.left.max(Collapsed::edge_width(&c.v[vi(r, 0)]));
        tb.right = tb.right.max(Collapsed::edge_width(&c.v[vi(r, nc)]));
    }
    c.table_border = Edges::new(tb.top / 2.0, tb.right / 2.0, tb.bottom / 2.0, tb.left / 2.0);
    c
}

/// Used border widths of a cell box.
fn cell_border(ctx: &LayoutContext<'_>, d: &TableData, i: usize) -> Edges {
    if d.collapse {
        d.collapsed
            .cell_border
            .get(i)
            .copied()
            .unwrap_or(Edges::ZERO)
    } else {
        sizing::border(&ctx.tree.get(d.cells[i].id).style)
    }
}

/// A fixed `width` as a border-box px value, if any.
fn fixed_border_width(style: &ComputedValues, bp: f32) -> Option<f32> {
    match style.width {
        Size::LengthPercentage(l) if !l.has_percentage() && l.px.is_finite() && l.px > 0.0 => {
            Some(match style.box_sizing {
                BoxSizing::ContentBox => l.px + bp,
                BoxSizing::BorderBox => l.px.max(bp),
            })
        }
        _ => None,
    }
}

fn percent_width(style: &ComputedValues) -> Option<f32> {
    match style.width {
        Size::LengthPercentage(l) if l.has_percentage() && l.fraction > 0.0 => {
            Some(l.fraction.min(1.0))
        }
        _ => None,
    }
}

/// Column min/max/percentage measures for the automatic algorithm
/// (CSS 2 §17.5.2.2 steps 1–2, CSS Tables 3 §3.9.2).
fn measure_columns(
    ctx: &mut LayoutContext<'_>,
    table_style: &ComputedValues,
    d: &TableData,
) -> Vec<ColMeasure> {
    let nc = d.ncols;
    let mut m = vec![ColMeasure::default(); nc];
    let h_spacing = if d.collapse {
        0.0
    } else {
        table_style.border_spacing.0
    };
    // Column elements.
    for (col, &(cbox, group)) in d.col_of.iter().enumerate() {
        for b in [cbox, group].into_iter().flatten() {
            let s = &ctx.tree.get(b).style;
            if let Some(w) = fixed_border_width(s, 0.0) {
                m[col].min = m[col].min.max(w);
                m[col].max = m[col].max.max(w);
                m[col].fixed = true;
                break;
            }
            if let Some(p) = percent_width(s) {
                m[col].pct = m[col].pct.max(p);
                break;
            }
        }
    }
    // Cell measures (border-box), single-column cells first.
    let mut spanning: Vec<(usize, f32, f32, Option<f32>)> = Vec::new();
    for i in 0..d.cells.len() {
        let cell = d.cells[i];
        if cell.col >= nc {
            continue;
        }
        let style = ctx.tree.get(cell.id).style.clone();
        let mut intr = intrinsic_sizes(ctx, cell.id);
        // Replace the cell's own borders with the used (collapsed) ones.
        let own_b = sizing::border(&style).horizontal();
        let used_b = cell_border(ctx, d, i).horizontal();
        intr.min = (intr.min - own_b + used_b).max(0.0);
        intr.max = (intr.max - own_b + used_b).max(intr.min);
        let pad = crate::intrinsic::bp_horizontal(&style) - own_b;
        let mut fixed = false;
        if let Some(w) = fixed_border_width(&style, pad + used_b) {
            intr.min = intr.min.max(w);
            intr.max = intr.min.max(w);
            fixed = true;
        }
        let pct = percent_width(&style);
        if cell.colspan == 1 {
            let c = &mut m[cell.col];
            c.min = c.min.max(intr.min);
            c.max = c.max.max(intr.max);
            c.fixed |= fixed;
            if let Some(p) = pct {
                c.pct = c.pct.max(p);
            }
        } else {
            spanning.push((i, intr.min, intr.max, pct));
        }
    }
    // Spanning cells, narrowest spans first: distribute the excess over
    // the spanned columns in proportion to their max widths.
    spanning.sort_by_key(|&(i, ..)| d.cells[i].colspan);
    for (i, min, max, pct) in spanning {
        let cell = d.cells[i];
        let end = (cell.col + cell.colspan).min(nc);
        let cols = cell.col..end;
        let span = cols.len();
        if span == 0 {
            continue;
        }
        let spacing = h_spacing * (span as f32 - 1.0);
        let distribute = |m: &mut [ColMeasure],
                          need: f32,
                          get: fn(&ColMeasure) -> f32,
                          set: fn(&mut ColMeasure, f32)| {
            let cur: f32 = m.iter().map(get).sum::<f32>() + spacing;
            if need <= cur {
                return;
            }
            let extra = need - cur;
            let weight: f32 = m.iter().map(|c| c.max).sum();
            let n = m.len() as f32;
            for c in m.iter_mut() {
                let share = if weight > 0.0 {
                    extra * c.max / weight
                } else {
                    extra / n
                };
                let v = get(c) + share;
                set(c, v);
            }
        };
        distribute(&mut m[cols.clone()], min, |c| c.min, |c, v| c.min = v);
        distribute(&mut m[cols.clone()], max, |c| c.max, |c, v| c.max = v);
        if let Some(p) = pct {
            let have: f32 = m[cols.clone()].iter().map(|c| c.pct).sum();
            if p > have {
                let free: Vec<usize> = cols.clone().filter(|&c| m[c].pct == 0.0).collect();
                if !free.is_empty() {
                    let weight: f32 = free.iter().map(|&c| m[c].max).sum();
                    let n = free.len() as f32;
                    for c in free {
                        let share = if weight > 0.0 {
                            m[c].max / weight
                        } else {
                            1.0 / n
                        };
                        m[c].pct = (p - have) * share;
                    }
                }
            }
        }
    }
    for c in &mut m {
        c.max = c.max.max(c.min);
    }
    m
}

/// Border + padding of the table box (collapsed model: half outer borders, no padding).
fn table_edges(style: &ComputedValues, d: &TableData, cb_width: f32) -> (Edges, Edges) {
    if d.collapse {
        (d.collapsed.table_border, Edges::ZERO)
    } else {
        (sizing::border(style), sizing::padding(style, cb_width))
    }
}

fn spacing(style: &ComputedValues, d: &TableData) -> (f32, f32) {
    if d.collapse {
        (0.0, 0.0)
    } else {
        style.border_spacing
    }
}

/// Border-box min/max-content widths of table `id` (captions included).
pub(crate) fn intrinsic_table_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    let style = ctx.tree.get(id).style.clone();
    let d = table_data(ctx, id);
    let (border, padding) = table_edges(&style, &d, 0.0);
    let bp = border.horizontal() + padding.horizontal();
    let (hs, _) = spacing(&style, &d);
    let nc = d.ncols;
    let total_spacing = if nc > 0 { hs * (nc as f32 + 1.0) } else { 0.0 };
    let fixed_layout = style.table_layout == TableLayout::Fixed && !sizing::width_is_auto(&style);
    let (min, mut max);
    if fixed_layout {
        // Fixed layout ignores cell contents (CSS 2 §17.5.2.1).
        let w: f32 = fixed_column_widths(ctx, &style, &d, 0.0).iter().sum();
        min = w;
        max = w;
    } else {
        min = d.measures.iter().map(|c| c.min).sum::<f32>();
        let sum_max: f32 = d.measures.iter().map(|c| c.max).sum();
        max = sum_max;
        // Percentage columns need room proportional to their share.
        let sum_pct: f32 = d.measures.iter().map(|c| c.pct).sum::<f32>().min(1.0);
        if sum_pct > 0.0 {
            for c in d.measures.iter().filter(|c| c.pct > 0.0) {
                max = max.max(c.max / c.pct);
            }
            let rest: f32 = d
                .measures
                .iter()
                .filter(|c| c.pct == 0.0)
                .map(|c| c.max)
                .sum();
            if sum_pct < 1.0 {
                max = max.max(rest / (1.0 - sum_pct));
            }
            max = max.min(1.0e6);
        }
    }
    let mut min = min + total_spacing + bp;
    let mut max = max.max(min - total_spacing - bp) + total_spacing + bp;
    for &cap in &d.captions {
        let s = intrinsic_sizes(ctx, cap);
        let mh = crate::intrinsic::margin_horizontal(&ctx.tree.get(cap).style);
        min = min.max(s.min + mh);
        max = max.max(s.min + mh);
    }
    max = max.max(min);
    IntrinsicSizes { min, max }
}

/// Column widths for `table-layout: fixed` (CSS 2 §17.5.2.1), given the
/// assignable width (0 for intrinsic sizing: only specified widths count).
fn fixed_column_widths(
    ctx: &LayoutContext<'_>,
    table_style: &ComputedValues,
    d: &TableData,
    assignable: f32,
) -> Vec<f32> {
    let nc = d.ncols;
    let (hs, _) = spacing(table_style, d);
    let mut w: Vec<Option<f32>> = vec![None; nc];
    let width_of = |s: &ComputedValues, bp: f32| -> Option<f32> {
        fixed_border_width(s, bp).or_else(|| {
            percent_width(s).map(|p| match s.box_sizing {
                BoxSizing::ContentBox => p * assignable + bp,
                BoxSizing::BorderBox => (p * assignable).max(bp),
            })
        })
    };
    for (col, &(cbox, group)) in d.col_of.iter().enumerate() {
        for b in [cbox, group].into_iter().flatten() {
            if let Some(v) = width_of(&ctx.tree.get(b).style, 0.0) {
                w[col] = Some(v);
                break;
            }
        }
    }
    if let Some(first) = d.rows.first() {
        for i in first.cells.clone() {
            let cell = d.cells[i];
            let s = &ctx.tree.get(cell.id).style;
            let bp = cell_border(ctx, d, i).horizontal() + crate::intrinsic::bp_horizontal(s)
                - sizing::border(s).horizontal();
            if let Some(v) = width_of(s, bp) {
                let end = (cell.col + cell.colspan).min(nc);
                let unset: Vec<usize> = (cell.col..end).filter(|&c| w[c].is_none()).collect();
                if unset.is_empty() {
                    continue;
                }
                let each = ((v - hs * (cell.colspan as f32 - 1.0)) / unset.len() as f32).max(0.0);
                for c in unset {
                    w[c] = Some(each);
                }
            }
        }
    }
    let set: f32 = w.iter().flatten().sum();
    let unset = w.iter().filter(|v| v.is_none()).count();
    let rest = (assignable - set).max(0.0);
    let mut out: Vec<f32> = w
        .iter()
        .map(|v| v.unwrap_or(if unset > 0 { rest / unset as f32 } else { 0.0 }))
        .collect();
    // All columns specified but narrower than the table: grow proportionally.
    let total: f32 = out.iter().sum();
    if unset == 0 && total < assignable && nc > 0 {
        let extra = assignable - total;
        for v in &mut out {
            *v += if total > 0.0 {
                extra * *v / total
            } else {
                extra / nc as f32
            };
        }
    }
    out
}

/// Distributes `assignable` width over the columns (automatic layout;
/// CSS Tables 3 §3.9.3 "guesses" with linear interpolation).
fn auto_column_widths(m: &[ColMeasure], assignable: f32) -> Vec<f32> {
    let nc = m.len();
    if nc == 0 {
        return Vec::new();
    }
    let pct_w = |c: &ColMeasure| c.min.max(c.pct * assignable);
    let g0: Vec<f32> = m.iter().map(|c| c.min).collect();
    let g1: Vec<f32> = m
        .iter()
        .map(|c| if c.pct > 0.0 { pct_w(c) } else { c.min })
        .collect();
    let g2: Vec<f32> = m
        .iter()
        .map(|c| {
            if c.pct > 0.0 {
                pct_w(c)
            } else if c.fixed {
                c.max
            } else {
                c.min
            }
        })
        .collect();
    let g3: Vec<f32> = m
        .iter()
        .map(|c| if c.pct > 0.0 { pct_w(c) } else { c.max })
        .collect();
    let guesses = [g0, g1, g2, g3];
    let sums: Vec<f32> = guesses.iter().map(|g| g.iter().sum()).collect();
    if assignable <= sums[0] {
        return guesses[0].clone();
    }
    for k in 0..3 {
        if assignable <= sums[k + 1] {
            let span = sums[k + 1] - sums[k];
            let t = if span > 0.0 {
                (assignable - sums[k]) / span
            } else {
                1.0
            };
            return guesses[k]
                .iter()
                .zip(&guesses[k + 1])
                .map(|(a, b)| a + (b - a) * t)
                .collect();
        }
    }
    // Wider than every max: distribute the excess.
    let mut w = guesses[3].clone();
    let excess = assignable - sums[3];
    let auto: Vec<usize> = (0..nc)
        .filter(|&c| m[c].pct == 0.0 && !m[c].fixed)
        .collect();
    let auto_weight: f32 = auto.iter().map(|&c| m[c].max).sum();
    let fixed: Vec<usize> = (0..nc).filter(|&c| m[c].pct == 0.0 && m[c].fixed).collect();
    let fixed_weight: f32 = fixed.iter().map(|&c| m[c].max).sum();
    let pct_weight: f32 = m.iter().map(|c| c.pct).sum();
    if !auto.is_empty() && auto_weight > 0.0 {
        for c in auto {
            w[c] += excess * m[c].max / auto_weight;
        }
    } else if !auto.is_empty() {
        let n = auto.len() as f32;
        for c in auto {
            w[c] += excess / n;
        }
    } else if !fixed.is_empty() && fixed_weight > 0.0 {
        for c in fixed {
            w[c] += excess * m[c].max / fixed_weight;
        }
    } else if pct_weight > 0.0 {
        for c in 0..nc {
            w[c] += excess * m[c].pct / pct_weight;
        }
    } else {
        for v in &mut w {
            *v += excess / nc as f32;
        }
    }
    w
}

/// A laid-out cell before vertical alignment.
struct CellLayout {
    frag: BoxFragment,
    pending: Vec<PendingAbs>,
    /// Natural border-box height (content-based, at least the box height).
    height: f32,
    /// Border-box height of the content alone (what `vertical-align` moves).
    extent: f32,
    /// First baseline from the border-box top.
    baseline: f32,
    valign: VerticalAlign,
}

fn resolve_row_height(style: &ComputedValues, table_height: Option<f32>) -> f32 {
    match style.height {
        Size::LengthPercentage(l) if !l.has_percentage() => sizing::lp(l, 0.0).max(0.0),
        Size::LengthPercentage(l) => match table_height {
            Some(h) => sizing::lp(l, h).max(0.0),
            None => l.px.max(0.0),
        },
        _ => 0.0,
    }
}

/// Lays out table `id`. The fragment's border box (the wrapper's, with
/// captions) is at `(0, 0)`; pending abspos descendants are relative to it.
pub(crate) fn layout_table(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    let style = ctx.tree.get(id).style.clone();
    let d = table_data(ctx, id);
    let rtl = style.direction == Direction::Rtl;
    let (border, padding) = table_edges(&style, &d, cb.width);
    let (hs, vs) = spacing(&style, &d);
    let nc = d.ncols;
    let nr = d.rows.len();

    // ----- widths -----
    let outer_w = h.content_width + h.border.horizontal() + h.padding.horizontal();
    let total_hs = if nc > 0 { hs * (nc as f32 + 1.0) } else { 0.0 };
    let bp_h = border.horizontal() + padding.horizontal();
    let fixed_layout = style.table_layout == TableLayout::Fixed && !sizing::width_is_auto(&style);
    let min_assignable = if fixed_layout {
        0.0
    } else {
        d.measures.iter().map(|c| c.min).sum::<f32>()
    };
    let assignable = (outer_w - bp_h - total_hs).max(min_assignable).max(0.0);
    let widths = if fixed_layout {
        fixed_column_widths(ctx, &style, &d, assignable)
    } else {
        auto_column_widths(&d.measures, assignable)
    };
    let grid_w: f32 = widths.iter().sum::<f32>() + total_hs;
    let table_w = (grid_w + bp_h).max(outer_w);
    let content_x = border.left + padding.left;
    let content_y = border.top + padding.top;
    // Column x positions (border-box left edges), relative to the table box.
    let mut col_x = Vec::with_capacity(nc + 1);
    {
        let mut x = content_x + hs;
        for w in &widths {
            col_x.push(x);
            x += w + hs;
        }
        col_x.push(x - hs);
    }
    let span_width = |c0: usize, n: usize| -> f32 {
        let end = (c0 + n).min(nc);
        if c0 >= end {
            return 0.0;
        }
        widths[c0..end].iter().sum::<f32>() + hs * (end - c0 - 1) as f32
    };
    let mirror = |x: f32, w: f32| if rtl { table_w - x - w } else { x };

    // ----- cells -----
    let bp_v = border.vertical() + padding.vertical();
    let table_definite_h = sizing::definite_height(&style, cb.height, bp_v);
    let cell_cb = Cb {
        width: grid_w,
        height: None,
        rtl,
    };
    let mut laid: Vec<CellLayout> = Vec::with_capacity(d.cells.len());
    for i in 0..d.cells.len() {
        let cell = d.cells[i];
        let cstyle = ctx.tree.get(cell.id).style.clone();
        let cb_border = cell_border(ctx, &d, i);
        let cpad = sizing::padding(&cstyle, grid_w);
        let w = span_width(cell.col, cell.colspan);
        let ch = Horizontal {
            content_width: (w - cb_border.horizontal() - cpad.horizontal()).max(0.0),
            margin_left: 0.0,
            margin_right: 0.0,
            border: cb_border,
            padding: cpad,
        };
        let (mut frag, pending) = layout_bfc_root(ctx, cell.id, &ch, cell_cb, None, true);
        frag.margin = Edges::ZERO;
        frag.borders_collapsed = d.collapse;
        // Content-based height: a cell's `height` is a minimum.
        let mut content_bottom: f32 = 0.0;
        for c in &frag.children {
            match c {
                Fragment::Box(b) if b.is_abspos => {}
                Fragment::Box(b) => {
                    content_bottom = content_bottom.max(b.rect.bottom() + b.margin.bottom);
                }
                other => content_bottom = content_bottom.max(other.rect().bottom()),
            }
        }
        let extent = content_bottom.max(cb_border.top + cpad.top) + cpad.bottom + cb_border.bottom;
        let height = frag
            .rect
            .height
            .max(content_bottom + cpad.bottom + cb_border.bottom);
        let baseline = first_baseline(&frag)
            .unwrap_or(height - cpad.bottom - cb_border.bottom)
            .min(height);
        if !d.collapse && cstyle.empty_cells == EmptyCells::Hide && frag.children.is_empty() {
            let mut s = (*cstyle).clone();
            s.background_color = Rgba::TRANSPARENT;
            for side in [
                &mut s.border.top,
                &mut s.border.right,
                &mut s.border.bottom,
                &mut s.border.left,
            ] {
                side.color = Rgba::TRANSPARENT;
            }
            frag.style = Arc::new(s);
        }
        let valign = match cstyle.vertical_align {
            VerticalAlign::Top => VerticalAlign::Top,
            VerticalAlign::Middle => VerticalAlign::Middle,
            VerticalAlign::Bottom => VerticalAlign::Bottom,
            _ => VerticalAlign::Baseline,
        };
        laid.push(CellLayout {
            frag,
            pending,
            height,
            extent,
            baseline,
            valign,
        });
    }

    // ----- row heights (CSS 2 §17.5.3) -----
    let mut row_h = vec![0.0f32; nr];
    let mut row_baseline: Vec<Option<f32>> = vec![None; nr];
    for (r, row) in d.rows.iter().enumerate() {
        let rs = &ctx.tree.get(row.id).style;
        // Row percentages resolve against a definite table height.
        let pct_basis_h = match forced_height {
            _ if !forced_definite => None,
            Some(f) => Some(f),
            None => table_definite_h,
        };
        let mut hgt = resolve_row_height(rs, pct_basis_h);
        let mut above: f32 = 0.0;
        let mut below: f32 = 0.0;
        let mut any_baseline = false;
        for i in row.cells.clone() {
            let c = &laid[i];
            if d.cells[i].rowspan == 1 {
                hgt = hgt.max(c.height);
            }
            if c.valign == VerticalAlign::Baseline {
                any_baseline = true;
                above = above.max(c.baseline);
                if d.cells[i].rowspan == 1 {
                    below = below.max(c.height - c.baseline);
                }
            }
        }
        if any_baseline {
            hgt = hgt.max(above + below);
            row_baseline[r] = Some(above);
        }
        row_h[r] = hgt;
    }
    // Row-spanning cells: grow the last spanned row when needed.
    let mut spanning: Vec<usize> = (0..d.cells.len())
        .filter(|&i| d.cells[i].rowspan > 1)
        .collect();
    spanning.sort_by_key(|&i| d.cells[i].rowspan);
    for i in spanning {
        let cell = d.cells[i];
        let end = (cell.row + cell.rowspan).min(nr);
        if cell.row >= end {
            continue;
        }
        let have: f32 = row_h[cell.row..end].iter().sum::<f32>() + vs * (end - cell.row - 1) as f32;
        if laid[i].height > have {
            row_h[end - 1] += laid[i].height - have;
        }
    }

    // ----- table height -----
    // `visibility: collapse` rows take no space (CSS 2 §17.5.5).
    let collapsed: Vec<bool> = d
        .rows
        .iter()
        .map(|row| ctx.tree.get(row.id).style.visibility == Visibility::Collapse)
        .collect();
    for (r, c) in collapsed.iter().enumerate() {
        if *c {
            row_h[r] = 0.0;
        }
    }
    let visible_rows = collapsed.iter().filter(|c| !**c).count();
    let total_vs = if visible_rows > 0 {
        vs * (visible_rows as f32 + 1.0)
    } else {
        0.0
    };
    let rows_h: f32 = row_h.iter().sum();
    let auto_content_h = rows_h + total_vs;
    // `height` and `min-height` are minimums for tables; `max-height` does
    // not shrink a table below its content (CSS Tables 3 §3.10).
    let min_h = sizing::specified_size(
        style.min_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let target_h = match forced_height.or(table_definite_h) {
        Some(t) => Some(t.max(min_h)),
        None if min_h > 0.0 => Some(min_h),
        None => None,
    };
    let content_h = match target_h {
        Some(t) if t > auto_content_h => {
            // Distribute the extra height over the rows (CSS 2 §17.5.3).
            let extra = t - auto_content_h;
            if nr > 0 {
                if rows_h > 0.0 {
                    for v in &mut row_h {
                        *v += extra * *v / rows_h;
                    }
                } else {
                    for v in &mut row_h {
                        *v += extra / nr as f32;
                    }
                }
            }
            t
        }
        _ => auto_content_h,
    };
    let mut row_y = Vec::with_capacity(nr + 1);
    {
        let mut y = content_y + vs;
        for (r, v) in row_h.iter().enumerate() {
            row_y.push(y);
            if !collapsed[r] {
                y += v + vs;
            }
        }
        row_y.push(y - vs);
    }
    let table_h = content_h + bp_v;

    // ----- fragments -----
    let grid_left = col_x.first().copied().unwrap_or(content_x);
    let grid_right = col_x.last().copied().unwrap_or(content_x);
    let grid_top = row_y.first().copied().unwrap_or(content_y);
    let grid_bottom = row_y.last().copied().unwrap_or(content_y);
    let mut table_children: Vec<Fragment> = Vec::new();
    let mut pending: Vec<PendingAbs> = Vec::new();
    // Out-of-flow children: static position at the table's content edge.
    for &a in &d.abspos {
        pending.push(PendingAbs {
            box_id: a,
            static_pos: Point::new(content_x, content_y),
            fixed: ctx.tree.get(a).style.position == Position::Fixed,
            static_rtl: false,
            static_align: None,
            slot: None,
            in_slot: false,
            crossed_clip: false,
            nested: false,
            confined: false,
        });
    }
    // Columns and column groups (backgrounds only; CSS 2 §17.5.1 layers).
    for cbx in &d.col_boxes {
        if cbx.start >= nc || ctx.tree.get(cbx.id).node.is_none() {
            continue;
        }
        let x = col_x[cbx.start];
        let w = span_width(cbx.start, cbx.span);
        let rect = Rect::new(mirror(x, w), grid_top, w, (grid_bottom - grid_top).max(0.0));
        table_children.push(Fragment::Box(part_fragment(ctx, cbx.id, rect)));
    }
    let mut baseline: Option<f32> = None;
    let mut cell_frags: Vec<Option<CellLayout>> = laid.into_iter().map(Some).collect();
    for g in &d.groups {
        if g.rows.is_empty() && g.id.is_none() {
            continue;
        }
        let gy = if g.rows.is_empty() {
            grid_top
        } else {
            row_y[g.rows.start]
        };
        let gbottom = if g.rows.is_empty() {
            gy
        } else {
            row_y[g.rows.end - 1] + row_h[g.rows.end - 1]
        };
        let gw = (grid_right - grid_left).max(0.0);
        let grect = Rect::new(mirror(grid_left, gw), gy, gw, (gbottom - gy).max(0.0));
        let mut gfrag = match g.id {
            Some(gid) => part_fragment(ctx, gid, grect),
            None => anon_fragment(&style, grect),
        };
        for r in g.rows.clone() {
            let row = &d.rows[r];
            let ry = row_y[r];
            let rrect = Rect::new(0.0, ry - gy, gw, row_h[r]);
            let mut rfrag = part_fragment(ctx, row.id, rrect);
            for i in row.cells.clone() {
                let Some(cl) = cell_frags[i].take() else {
                    continue;
                };
                if collapsed[r] {
                    continue;
                }
                let cell = d.cells[i];
                let end = (cell.row + cell.rowspan).min(nr);
                let cell_h = row_y[end - 1] + row_h[end - 1] - ry;
                let w = span_width(cell.col, cell.colspan);
                let cx = mirror(col_x[cell.col.min(nc.saturating_sub(1))], w);
                let shift = match cl.valign {
                    VerticalAlign::Top => 0.0,
                    VerticalAlign::Middle => ((cell_h - cl.extent) / 2.0).max(0.0),
                    VerticalAlign::Bottom => (cell_h - cl.extent).max(0.0),
                    _ => row_baseline[r].map_or(0.0, |rb| (rb - cl.baseline).max(0.0)),
                };
                if r == 0 && baseline.is_none() {
                    baseline = Some(match row_baseline[0] {
                        Some(rb) => ry + rb,
                        None => ry + shift + cl.baseline,
                    });
                }
                let mut frag = cl.frag;
                frag.rect = Rect::new(0.0, 0.0, w, cell_h);
                if shift != 0.0 {
                    for c in &mut frag.children {
                        if !matches!(c, Fragment::Box(b) if b.is_abspos) {
                            c.translate(0.0, shift);
                        }
                    }
                }
                let mut pend = cl.pending;
                if shift != 0.0 {
                    offset_pending(&mut pend, 0.0, shift);
                }
                let (dx, dy) = block::relative_offset(&frag.style, cell_cb);
                // Cell border box relative to the row (the row starts at grid_left).
                let rel_x = cx - mirror(grid_left, gw);
                frag.translate(rel_x + dx, dy);
                // Pending boxes are relative to the cell; make them table-relative.
                offset_pending(&mut pend, cx + dx, ry + dy);
                pending.append(&mut pend);
                rfrag.children.push(Fragment::Box(frag));
            }
            gfrag.children.push(Fragment::Box(rfrag));
        }
        table_children.push(Fragment::Box(gfrag));
    }

    let mut table_frag = new_box_fragment(
        ctx,
        id,
        BoxFragmentKind::Block,
        Rect::new(0.0, 0.0, table_w, table_h),
        &Horizontal {
            content_width: grid_w,
            margin_left: h.margin_left,
            margin_right: h.margin_right,
            border,
            padding,
        },
        (0.0, 0.0),
    );
    table_frag.children = table_children.into();
    table_frag.baseline = baseline;
    if d.collapse {
        table_frag.borders_collapsed = true;
        let segs = collapsed_segments(&d, &col_x, &row_y, &row_h, nc, mirror);
        table_frag.collapsed_borders = (!segs.is_empty()).then(|| Arc::new(segs));
    }

    let margins = sizing::margins_auto_zero(&style, cb.width);
    if d.captions.is_empty() {
        table_frag.margin = Edges::new(margins.top, h.margin_right, margins.bottom, h.margin_left);
        let pending = positioned::resolve_pending(ctx, &mut table_frag, pending);
        return (table_frag, pending);
    }

    // ----- captions in the table wrapper box (CSS 2 §17.4) -----
    let mut wrapper_style = ComputedValues::inherited_from(&style);
    wrapper_style.display = style.display;
    wrapper_style.position = style.position;
    wrapper_style.z_index = style.z_index;
    wrapper_style.inset = style.inset;
    wrapper_style.float = style.float;
    wrapper_style.margin = style.margin;
    // Transforms apply to the table wrapper box (CSS Transforms 1 §3).
    wrapper_style.transforms = style.transforms.clone();
    // The table box keeps the element's shared values when moving these to
    // the wrapper changes nothing (paint-only patches and animations find
    // fragments by the values they hold).
    let initial_transforms = rustomium_style::computed::TransformValues::initial();
    if style.position != Position::Static
        || style.z_index.is_some()
        || *style.transforms != initial_transforms
    {
        let mut inner_style = (*style).clone();
        inner_style.position = Position::Static;
        inner_style.z_index = None;
        inner_style.transforms = Arc::new(initial_transforms);
        table_frag.style = Arc::new(inner_style);
    }
    table_frag.margin = Edges::ZERO;
    let cap_cb = Cb {
        width: table_w,
        height: None,
        rtl,
    };
    let mut top_caps = Vec::new();
    let mut bottom_caps = Vec::new();
    for &cap in &d.captions {
        let ch = block::widths(ctx, cap, table_w, rtl, AutoWidth::Fill);
        let (mut f, p) = layout_bfc_root(ctx, cap, &ch, cap_cb, None, true);
        f.margin.left = ch.margin_left;
        f.margin.right = ch.margin_right;
        if ctx.tree.get(cap).style.caption_side == CaptionSide::Bottom {
            bottom_caps.push((f, p));
        } else {
            top_caps.push((f, p));
        }
    }
    let mut children = Vec::new();
    let mut y = 0.0;
    let place = |list: Vec<(BoxFragment, Vec<PendingAbs>)>,
                 y: &mut f32,
                 children: &mut Vec<Fragment>,
                 pending: &mut Vec<PendingAbs>| {
        for (mut f, mut p) in list {
            *y += f.margin.top;
            let x = f.margin.left;
            f.translate(x, *y);
            offset_pending(&mut p, x, *y);
            pending.append(&mut p);
            *y += f.rect.height + f.margin.bottom;
            children.push(Fragment::Box(f));
        }
    };
    let mut cap_pending = Vec::new();
    place(top_caps, &mut y, &mut children, &mut cap_pending);
    let table_y = y;
    table_frag.translate(0.0, table_y);
    offset_pending(&mut pending, 0.0, table_y);
    if let Some(b) = table_frag.baseline {
        table_frag.baseline = Some(b);
    }
    let table_baseline = table_frag.baseline.map(|b| b + table_y);
    y += table_frag.rect.height;
    children.push(Fragment::Box(table_frag));
    place(bottom_caps, &mut y, &mut children, &mut cap_pending);
    pending.append(&mut cap_pending);
    let mut wrapper = BoxFragment {
        node: None,
        pseudo: None,
        style: Arc::new(wrapper_style),
        kind: BoxFragmentKind::Block,
        rect: Rect::new(0.0, 0.0, table_w, y),
        border: Edges::ZERO,
        padding: Edges::ZERO,
        margin: Edges::new(margins.top, h.margin_right, margins.bottom, h.margin_left),
        children: children.into(),
        baseline: table_baseline,
        is_float: ctx.tree.get(id).is_float(),
        is_abspos: ctx.tree.get(id).is_absolutely_positioned(),
        is_atomic_inline: ctx.tree.get(id).is_atomic_inline(),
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
    };
    let pending = positioned::resolve_pending(ctx, &mut wrapper, pending);
    (wrapper, pending)
}

/// [`layout_table`] with a boxed result (keeps the dispatcher's stack frame
/// small on deeply nested documents).
#[inline(never)]
pub(crate) fn layout_table_boxed(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> Box<(BoxFragment, Vec<PendingAbs>)> {
    Box::new(layout_table(ctx, id, h, cb, forced_height, forced_definite))
}

/// A fragment for a row, row group or column box (its own borders are
/// never painted: separated borders apply to cells and the table only,
/// collapsed ones are painted by the table).
fn part_fragment(ctx: &LayoutContext<'_>, id: BoxId, rect: Rect) -> BoxFragment {
    let mut f = new_box_fragment(
        ctx,
        id,
        BoxFragmentKind::Block,
        rect,
        &Horizontal::default(),
        (0.0, 0.0),
    );
    f.borders_collapsed = true;
    f
}

fn anon_fragment(parent: &ComputedValues, rect: Rect) -> BoxFragment {
    let mut s = ComputedValues::inherited_from(parent);
    s.display = Display::Internal(DisplayInternal::TableRowGroup);
    BoxFragment {
        node: None,
        pseudo: None,
        style: Arc::new(s),
        kind: BoxFragmentKind::Block,
        rect,
        border: Edges::ZERO,
        padding: Edges::ZERO,
        margin: Edges::ZERO,
        children: crate::fragment::FragmentList::new(),
        baseline: None,
        is_float: false,
        is_abspos: false,
        is_atomic_inline: false,
        background_propagated: false,
        is_flex_item: false,
        is_grid_item: false,
        transform: None,
        borders_collapsed: true,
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

/// Paintable segments of the resolved collapsed borders, relative to the
/// table box.
fn collapsed_segments(
    d: &TableData,
    col_x: &[f32],
    row_y: &[f32],
    row_h: &[f32],
    nc: usize,
    mirror: impl Fn(f32, f32) -> f32,
) -> Vec<CollapsedBorderSegment> {
    let c = &d.collapsed;
    let nr = d.rows.len();
    let mut out = Vec::new();
    if nc == 0 || nr == 0 {
        return out;
    }
    let line_x = |col: usize| col_x[col.min(nc)];
    let line_y = |r: usize| {
        if r < nr {
            row_y[r]
        } else {
            row_y[nr - 1] + row_h[nr - 1]
        }
    };
    let vw = |r: usize, col: usize| -> f32 {
        if r >= nr {
            return 0.0;
        }
        Collapsed::edge_width(&c.v[r * (nc + 1) + col])
    };
    for r in 0..=nr {
        for col in 0..nc {
            let i = r * nc + col;
            if c.h_interior[i] {
                continue;
            }
            let e = &c.h[i];
            let w = Collapsed::edge_width(e);
            if w <= 0.0 {
                continue;
            }
            // Extend over the corners by half the widest adjoining vertical edge.
            let corner = |cc: usize| {
                let a = if r > 0 { vw(r - 1, cc) } else { 0.0 };
                a.max(vw(r, cc)) / 2.0
            };
            let x0 = line_x(col) - corner(col);
            let x1 = line_x(col + 1) + corner(col + 1);
            let y = line_y(r);
            out.push(CollapsedBorderSegment {
                rect: Rect::new(mirror(x0, x1 - x0), y - w / 2.0, x1 - x0, w),
                style: e.side.style,
                color: e.side.color,
                horizontal: true,
            });
        }
    }
    for r in 0..nr {
        for col in 0..=nc {
            let i = r * (nc + 1) + col;
            if c.v_interior[i] {
                continue;
            }
            let e = &c.v[i];
            let w = Collapsed::edge_width(e);
            if w <= 0.0 {
                continue;
            }
            let x = line_x(col);
            let (y0, y1) = (row_y[r], row_y[r] + row_h[r]);
            out.push(CollapsedBorderSegment {
                rect: Rect::new(mirror(x - w / 2.0, w), y0, w, y1 - y0),
                style: e.side.style,
                color: e.side.color,
                horizontal: false,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(width: f32, style: BorderStyle) -> Edge {
        Edge {
            side: BorderSide {
                width,
                style,
                color: Rgba::BLACK,
            },
            origin: 5,
        }
    }

    #[test]
    fn conflict_resolution_order() {
        // Hidden beats everything.
        assert!(beats(
            &side(0.0, BorderStyle::Hidden),
            &side(10.0, BorderStyle::Solid)
        ));
        assert!(!beats(
            &side(10.0, BorderStyle::Solid),
            &side(0.0, BorderStyle::Hidden)
        ));
        // Wider wins.
        assert!(beats(
            &side(3.0, BorderStyle::Dotted),
            &side(2.0, BorderStyle::Double)
        ));
        // Same width: style rank.
        assert!(beats(
            &side(2.0, BorderStyle::Double),
            &side(2.0, BorderStyle::Solid)
        ));
        assert!(beats(
            &side(2.0, BorderStyle::Solid),
            &side(2.0, BorderStyle::Dashed)
        ));
        assert!(beats(
            &side(2.0, BorderStyle::Ridge),
            &side(2.0, BorderStyle::Inset)
        ));
        // Same everything: the earlier one stays.
        assert!(!beats(
            &side(2.0, BorderStyle::Solid),
            &side(2.0, BorderStyle::Solid)
        ));
        // Origin: cell beats row.
        let mut row = side(2.0, BorderStyle::Solid);
        row.origin = 4;
        assert!(beats(&side(2.0, BorderStyle::Solid), &row));
    }

    fn col(min: f32, max: f32) -> ColMeasure {
        ColMeasure {
            min,
            max,
            pct: 0.0,
            fixed: false,
        }
    }

    #[test]
    fn auto_widths_interpolate_between_min_and_max() {
        let m = [col(10.0, 50.0), col(20.0, 20.0)];
        assert_eq!(auto_column_widths(&m, 30.0), vec![10.0, 20.0]);
        assert_eq!(auto_column_widths(&m, 70.0), vec![50.0, 20.0]);
        let w = auto_column_widths(&m, 50.0);
        assert!((w[0] - 30.0).abs() < 0.01 && (w[1] - 20.0).abs() < 0.01);
        // Beyond max: excess goes to auto columns by max width.
        let w = auto_column_widths(&m, 140.0);
        assert!((w[0] - 100.0).abs() < 0.01, "{w:?}");
        assert!((w[1] - 40.0).abs() < 0.01, "{w:?}");
    }

    #[test]
    fn percentage_and_fixed_columns() {
        let mut p = col(10.0, 10.0);
        p.pct = 0.5;
        let mut f = col(40.0, 40.0);
        f.fixed = true;
        let w = auto_column_widths(&[p, f, col(0.0, 100.0)], 200.0);
        assert!((w[0] - 100.0).abs() < 0.01, "{w:?}");
        assert!((w[1] - 40.0).abs() < 0.01, "{w:?}");
        assert!((w[2] - 60.0).abs() < 0.01, "{w:?}");
    }

    #[test]
    fn lengths_never_negative() {
        assert!(auto_column_widths(&[], 100.0).is_empty());
        assert_eq!(auto_column_widths(&[col(5.0, 5.0)], -10.0), vec![5.0]);
    }
}
