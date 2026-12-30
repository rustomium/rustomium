//! Grid layout.
//!
//! CSS Grid Layout Module Level 2: <https://www.w3.org/TR/css-grid-2/>
//!
//! - §7 the explicit grid: track lists with `repeat()` (including
//!   `auto-fill` / `auto-fit`, §7.2.3), line names and
//!   `grid-template-areas` (implicitly named `*-start` / `*-end` lines);
//!   <https://www.w3.org/TR/css-grid-2/#explicit-grids>
//! - §7.5 the implicit grid with `grid-auto-rows/columns` patterns;
//! - §8 placement: line resolution (§8.3, numbered and named lines,
//!   negative indices, spans, conflict handling §8.3.1) and the
//!   auto-placement algorithm (§8.5) in sparse and `dense` modes, row and
//!   column flow; <https://www.w3.org/TR/css-grid-2/#auto-placement-algo>
//! - §11–12 the grid sizing algorithm: columns then rows, each with the
//!   track sizing algorithm (initialize, resolve intrinsic track sizes for
//!   span-1 and spanning items, maximize, expand flexible tracks, stretch
//!   `auto` tracks); <https://www.w3.org/TR/css-grid-2/#algo-track-sizing>
//! - §6.6 automatic minimum size of grid items (content-based minimum,
//!   clamped by fixed maximum track sizes);
//! - §10 alignment: `justify-self`/`align-self` (incl. `stretch`, auto
//!   margins, basic first-baseline alignment within a row), and
//!   `justify-content`/`align-content` content distribution with `gap`;
//! - §9 absolutely positioned children: when the grid container is their
//!   containing block, the grid area given by their placement properties
//!   (`auto` lines are the padding edges, §9.1) is the containing block;
//! - §5.2 intrinsic sizes of grid containers (track sizing under min- and
//!   max-content constraints).
//!
//! Item fragments are emitted in `order`-modified document order, which is
//! also their painting order (§9.5 / CSS Flexbox 1 §5.4); they paint like
//! inline-blocks and `z-index` applies to them without positioning.
//!
//! Gaps: `subgrid` is laid out as `none` (no subgrid support yet);
//! `visibility: collapse`, fragmentation and `masonry` are not supported;
//! the row sizes do not feed back into a second column pass (§11.1 steps
//! 3–4); `last baseline` aligns like `end`; percentage track sizes against
//! an indefinite container size behave as `auto`.

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_style::computed::{
    AlignKeyword, Alignment, BoxSizing, ComputedValues, Direction, GridLine, GridTemplate,
    LengthPercentage, LengthPercentageAuto, Overflow, OverflowPosition, Position, RepeatCount,
    Size, TrackBreadth, TrackListComponent, TrackSize,
};

use crate::block::{
    self, Cb, PendingAbs, StaticAlign, layout_bfc_root, new_box_fragment, offset_pending,
};
use crate::box_tree::{BoxId, BoxKind, Replaced};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::flex::{depends_on_definite_height, first_baseline};
use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment};
use crate::geom::{Edges, Point, Rect};
use crate::intrinsic::intrinsic_sizes;
use crate::positioned;
use crate::replaced;
use crate::sizing::{self, AutoWidth, Horizontal};

/// Most tracks per axis (explicit plus implicit); placement clamps lines.
const MAX_TRACKS: i32 = 10_000;
const EPS: f32 = 0.01;

const ROW: usize = 0;
const COL: usize = 1;

// ------------------------------------------------------------------ track definitions

/// A resolved track sizing function.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Func {
    Fixed(f32),
    MinContent,
    MaxContent,
    Auto,
    Flex(f32),
}

impl Func {
    fn is_intrinsic(self) -> bool {
        matches!(self, Func::MinContent | Func::MaxContent | Func::Auto)
    }
}

#[derive(Debug, Clone)]
struct Track {
    min: Func,
    max: Func,
    /// `fit-content()` argument (then `max` is `MaxContent`).
    fit: Option<f32>,
    base: f32,
    limit: f32,
    /// An empty `auto-fit` track (§7.2.3.2): size 0, gutters collapse.
    collapsed: bool,
    /// The growth limit is still "infinitely growable" (no single-span
    /// item has fixed it, §12.5.1).
    growable: bool,
}

impl Track {
    fn flex(&self) -> Option<f32> {
        match self.max {
            Func::Flex(f) => Some(f),
            _ => None,
        }
    }
}

fn resolve_breadth(b: TrackBreadth, basis: Option<f32>) -> Func {
    match b {
        TrackBreadth::Length(l) => {
            if l.has_percentage() && basis.is_none() {
                Func::Auto
            } else {
                Func::Fixed(sizing::lp(l, basis.unwrap_or(0.0)).max(0.0))
            }
        }
        TrackBreadth::Flex(f) => Func::Flex(f.max(0.0)),
        TrackBreadth::MinContent => Func::MinContent,
        TrackBreadth::MaxContent => Func::MaxContent,
        TrackBreadth::Auto => Func::Auto,
    }
}

fn make_track(t: &TrackSize, basis: Option<f32>) -> Track {
    let min = match resolve_breadth(t.min(), basis) {
        Func::Flex(_) => Func::Auto,
        f => f,
    };
    let (max, fit) = match t {
        TrackSize::FitContent(l) => {
            if l.has_percentage() && basis.is_none() {
                (Func::MaxContent, None)
            } else {
                (
                    Func::MaxContent,
                    Some(sizing::lp(*l, basis.unwrap_or(0.0)).max(0.0)),
                )
            }
        }
        _ => (resolve_breadth(t.max(), basis), None),
    };
    Track {
        min,
        max,
        fit,
        base: 0.0,
        limit: 0.0,
        collapsed: false,
        growable: true,
    }
}

/// The parent grid's tracks spanned by a subgridded axis (CSS Grid 2
/// §9): their used sizes (the first and last already reduced by the
/// subgrid's own margin, border and padding), the parent's gap and line
/// names.
#[derive(Debug, Clone)]
pub(crate) struct SubgridAxis {
    sizes: Vec<f32>,
    gap: f32,
    names: Vec<Vec<Arc<str>>>,
    /// A measuring layout of a row subgrid: the subgrid leaves its items'
    /// row contributions (in its own track indices, with its edges and gap
    /// difference applied) in `LayoutContext::subgrid_rows`.
    measure: bool,
}

/// The explicit tracks of one axis.
struct Explicit {
    tracks: Vec<TrackSize>,
    /// Names of the explicit lines (`tracks.len() + 1` entries).
    names: Vec<Vec<Arc<str>>>,
    /// Range of tracks from an `auto-fit` repetition.
    auto_fit: Option<(usize, usize)>,
    /// The declared line names when `names` has more (the implicit
    /// `*-start` / `*-end` names of areas; for resolved values).
    declared: Option<Vec<Vec<Arc<str>>>>,
}

/// A fixed size for auto-repeat counting (§7.2.3.2): the max function if
/// definite, else the min function if definite.
fn fixed_size_for_repeat(t: &TrackSize, basis: Option<f32>) -> f32 {
    let fixed = |b: TrackBreadth| match resolve_breadth(b, basis) {
        Func::Fixed(v) => Some(v),
        _ => None,
    };
    match t {
        TrackSize::FitContent(_) => 0.0,
        _ => fixed(t.max()).or_else(|| fixed(t.min())).unwrap_or(0.0),
    }
}

/// Expands a track list (§7.2.3). `avail` is the content-box size of the
/// axis if definite (for `auto-fill`/`auto-fit`), `max_avail` the max size.
fn expand_template(
    template: &GridTemplate,
    avail: Option<f32>,
    max_avail: Option<f32>,
    min_avail: Option<f32>,
    gap: f32,
) -> Explicit {
    let GridTemplate::Tracks(list) = template else {
        return Explicit {
            tracks: Vec::new(),
            names: vec![Vec::new()],
            auto_fit: None,
            declared: None,
        };
    };
    let basis = avail;
    // Count for the automatic repetition.
    let mut repeat_count = 1usize;
    if let Some(TrackListComponent::Repeat(r)) = list.components.iter().find(
        |c| matches!(c, TrackListComponent::Repeat(r) if !matches!(r.count, RepeatCount::Count(_))),
    ) {
        let fixed_sum: f32 = list
            .components
            .iter()
            .map(|c| match c {
                TrackListComponent::Track(t) => fixed_size_for_repeat(t, basis),
                TrackListComponent::Repeat(rr) if matches!(rr.count, RepeatCount::Count(_)) => {
                    let n = match rr.count {
                        RepeatCount::Count(n) => n as f32,
                        _ => 0.0,
                    };
                    rr.tracks
                        .iter()
                        .map(|t| fixed_size_for_repeat(t, basis))
                        .sum::<f32>()
                        * n
                }
                TrackListComponent::Repeat(_) => 0.0,
            })
            .sum();
        let other_tracks: usize = list
            .components
            .iter()
            .map(|c| match c {
                TrackListComponent::Track(_) => 1,
                TrackListComponent::Repeat(rr) => match rr.count {
                    RepeatCount::Count(n) => rr.tracks.len() * n as usize,
                    _ => 0,
                },
            })
            .sum();
        let one: f32 = r
            .tracks
            .iter()
            .map(|t| fixed_size_for_repeat(t, basis))
            .sum::<f32>();
        let per = r.tracks.len();
        let space = avail.or(max_avail);
        let total = |k: usize| {
            let n = other_tracks + per * k;
            fixed_sum + one * k as f32 + gap * (n.max(1) - 1) as f32
        };
        if one > 0.0 || gap > 0.0 {
            let limit = (MAX_TRACKS as usize / per.max(1)).max(1);
            if let Some(space) = space {
                let mut k = 1;
                while k < limit && total(k + 1) <= space + EPS {
                    k += 1;
                }
                repeat_count = k;
            } else if let Some(min) = min_avail {
                let mut k = 1;
                while k < limit && total(k) < min - EPS {
                    k += 1;
                }
                repeat_count = k;
            }
        }
    }
    let mut tracks = Vec::new();
    let mut names: Vec<Vec<Arc<str>>> = vec![Vec::new()];
    let mut auto_fit = None;
    let push_names = |names: &mut Vec<Vec<Arc<str>>>, n: &[Arc<str>]| {
        if let Some(last) = names.last_mut() {
            last.extend(n.iter().cloned());
        }
    };
    for (i, c) in list.components.iter().enumerate() {
        push_names(
            &mut names,
            list.line_names.get(i).map_or(&[], Vec::as_slice),
        );
        match c {
            TrackListComponent::Track(t) => {
                if tracks.len() < MAX_TRACKS as usize {
                    tracks.push(*t);
                    names.push(Vec::new());
                }
            }
            TrackListComponent::Repeat(r) => {
                let count = match r.count {
                    RepeatCount::Count(n) => n as usize,
                    _ => repeat_count,
                };
                let start = tracks.len();
                for _ in 0..count {
                    for (k, t) in r.tracks.iter().enumerate() {
                        if tracks.len() >= MAX_TRACKS as usize {
                            break;
                        }
                        push_names(&mut names, r.line_names.get(k).map_or(&[], Vec::as_slice));
                        tracks.push(*t);
                        names.push(Vec::new());
                    }
                    push_names(&mut names, r.line_names.last().map_or(&[], Vec::as_slice));
                }
                if r.count == RepeatCount::AutoFit {
                    auto_fit = Some((start, tracks.len()));
                }
            }
        }
    }
    push_names(
        &mut names,
        list.line_names.last().map_or(&[], Vec::as_slice),
    );
    Explicit {
        tracks,
        names,
        auto_fit,
        declared: None,
    }
}

// ------------------------------------------------------------------ line resolution

/// Named lines of one axis of the explicit grid.
struct Lines<'a> {
    names: &'a [Vec<Arc<str>>],
    /// Number of explicit tracks.
    n: i32,
}

impl Lines<'_> {
    fn has(&self, name: &str) -> bool {
        self.names.iter().any(|l| l.iter().any(|n| &**n == name))
    }

    fn named(&self, line: usize, name: &str) -> bool {
        self.names
            .get(line)
            .is_some_and(|l| l.iter().any(|n| &**n == name))
    }

    /// The `nth` line named `name` (negative: from the end); implicit lines
    /// beyond the explicit grid all count as named (§8.3).
    fn nth(&self, name: &str, nth: i32) -> i32 {
        let mut count = 0;
        if nth > 0 {
            for l in 0..=self.n {
                if self.named(l as usize, name) {
                    count += 1;
                    if count == nth {
                        return l;
                    }
                }
            }
            self.n + (nth - count)
        } else {
            let want = -nth;
            for l in (0..=self.n).rev() {
                if self.named(l as usize, name) {
                    count += 1;
                    if count == want {
                        return l;
                    }
                }
            }
            -(want - count)
        }
    }

    /// The `count`-th line named `name` strictly after (`forward`) or
    /// before `from`.
    fn from(&self, from: i32, name: &str, count: u32, forward: bool) -> i32 {
        let mut c = 0u32;
        if forward {
            let mut l = from + 1;
            while l <= self.n {
                if l >= 0 && self.named(l as usize, name) {
                    c += 1;
                    if c == count {
                        return l;
                    }
                }
                l += 1;
            }
            from.max(self.n) + (count - c) as i32
        } else {
            let mut l = from - 1;
            while l >= 0 {
                if l <= self.n && self.named(l as usize, name) {
                    c += 1;
                    if c == count {
                        return l;
                    }
                }
                l -= 1;
            }
            from.min(0) - (count - c) as i32
        }
    }

    /// A definite line, or `None` for `auto`/spans.
    fn line(&self, l: &GridLine, start: bool) -> Option<i32> {
        match l {
            GridLine::Auto | GridLine::Span { .. } => None,
            GridLine::Line { index, name: None } => Some(if *index > 0 {
                index - 1
            } else {
                self.n + 1 + index
            }),
            GridLine::Line {
                index,
                name: Some(name),
            } => Some(self.nth(name, *index)),
            GridLine::Ident(name) => {
                let side = format!("{name}-{}", if start { "start" } else { "end" });
                if self.has(&side) {
                    Some(self.nth(&side, 1))
                } else {
                    Some(self.nth(name, 1))
                }
            }
        }
    }
}

/// A placement on one axis: definite lines (relative to the explicit
/// grid's first line) or an auto position with a span.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pos {
    Definite(i32, i32),
    Auto(i32),
}

fn clamp_line(l: i32) -> i32 {
    l.clamp(-MAX_TRACKS, MAX_TRACKS)
}

/// §8.3 line resolution with §8.3.1 conflict handling.
fn resolve_pos(lines: &Lines<'_>, start: &GridLine, end: &GridLine) -> Pos {
    let s = lines.line(start, true).map(clamp_line);
    let e = lines.line(end, false).map(clamp_line);
    let span_of = |l: &GridLine| match l {
        GridLine::Span { count, name } => Some((*count as i32, name.clone())),
        _ => None,
    };
    match (s, e) {
        (Some(s), Some(e)) => {
            if s == e {
                Pos::Definite(s, s + 1)
            } else {
                Pos::Definite(s.min(e), s.max(e))
            }
        }
        (Some(s), None) => match span_of(end) {
            Some((count, None)) => Pos::Definite(s, clamp_line(s + count.max(1))),
            Some((count, Some(name))) => Pos::Definite(
                s,
                clamp_line(lines.from(s, &name, count.max(1) as u32, true)),
            ),
            None => Pos::Definite(s, s + 1),
        },
        (None, Some(e)) => match span_of(start) {
            Some((count, None)) => Pos::Definite(clamp_line(e - count.max(1)), e),
            Some((count, Some(name))) => Pos::Definite(
                clamp_line(lines.from(e, &name, count.max(1) as u32, false)),
                e,
            ),
            None => Pos::Definite(e - 1, e),
        },
        (None, None) => {
            // Two spans: the end one is ignored; named spans become 1.
            match span_of(start).or_else(|| span_of(end)) {
                Some((count, None)) => Pos::Auto(count.clamp(1, MAX_TRACKS)),
                _ => Pos::Auto(1),
            }
        }
    }
}

// ------------------------------------------------------------------ occupancy

/// Occupied cells, indexed `[major][minor]` (bitsets per major track).
struct Occupancy {
    rows: Vec<Vec<u64>>,
}

impl Occupancy {
    fn get(&self, major: usize, minor: usize) -> bool {
        self.rows
            .get(major)
            .and_then(|r| r.get(minor / 64))
            .is_some_and(|w| w & (1 << (minor % 64)) != 0)
    }

    fn free(&self, major: (usize, usize), minor: (usize, usize)) -> bool {
        for ma in major.0..major.1.min(self.rows.len()) {
            for mi in minor.0..minor.1 {
                if self.get(ma, mi) {
                    return false;
                }
            }
        }
        true
    }

    fn mark(&mut self, major: (usize, usize), minor: (usize, usize)) {
        if self.rows.len() < major.1 {
            self.rows.resize(major.1, Vec::new());
        }
        for ma in major.0..major.1 {
            let r = &mut self.rows[ma];
            let words = minor.1.div_ceil(64);
            if r.len() < words {
                r.resize(words, 0);
            }
            for mi in minor.0..minor.1 {
                r[mi / 64] |= 1 << (mi % 64);
            }
        }
    }
}

// ------------------------------------------------------------------ items

struct Laid {
    frag: BoxFragment,
    pending: Vec<PendingAbs>,
    width: f32,
    forced: Option<f32>,
    /// The containing block height it was laid out with.
    cb_height: Option<f32>,
}

struct Item {
    id: BoxId,
    style: Arc<ComputedValues>,
    replaced: Option<Replaced>,
    pos: [Pos; 2],
    /// Final track ranges `[start, end)` per axis.
    span: [(usize, usize); 2],
    laid: Option<Laid>,
    /// Content width used for the row contributions.
    measure_width: f32,
}

/// Axis-independent inputs of the placement algorithm.
struct GridSetup {
    items: Vec<Item>,
    abspos: Vec<BoxId>,
    explicit: [Explicit; 2],
    /// Index of the explicit grid's first track in the final grid.
    offset: [i32; 2],
    count: [usize; 2],
}

fn explicit_axis(
    style: &ComputedValues,
    axis: usize,
    avail: Option<f32>,
    max_avail: Option<f32>,
    min_avail: Option<f32>,
    gap: f32,
    sub: Option<&SubgridAxis>,
) -> Explicit {
    let g = &style.grid;
    let template = if axis == ROW {
        &g.template_rows
    } else {
        &g.template_columns
    };
    if let (GridTemplate::Subgrid(own), Some(sub)) = (template, sub) {
        // A subgridded axis: the parent's tracks, as fixed sizes, with the
        // parent's line names plus the subgrid's own (§9.4–9.5).
        // A different gap of the subgrid: half the difference goes to the
        // tracks at each inner line, so the lines stay centered in the
        // parent's gutters (§9.3).
        let d = (sub.gap - gap) / 2.0;
        let n = sub.sizes.len();
        let tracks = sub
            .sizes
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let inner = (i > 0) as u8 + (i + 1 < n) as u8;
                let v = (v + d * inner as f32).max(0.0);
                TrackSize::Breadth(TrackBreadth::Length(LengthPercentage::px(v)))
            })
            .collect::<Vec<_>>();
        let mut names = sub.names.clone();
        names.resize(tracks.len() + 1, Vec::new());
        let own = rustomium_style::computed::expand_subgrid_names(own, tracks.len() + 1);
        for (i, l) in own.iter().enumerate() {
            names[i].extend(l.iter().cloned());
        }
        return Explicit {
            tracks,
            names,
            auto_fit: None,
            declared: None,
        };
    }
    let mut e = expand_template(template, avail, max_avail, min_avail, gap);
    // `grid-template-areas` sizes the explicit grid too (§7.3; the extra
    // tracks are sized by `grid-auto-*`) and names lines `<area>-start` /
    // `<area>-end`.
    let areas = &g.template_areas;
    let area_tracks = if axis == ROW {
        areas.rows
    } else {
        areas.columns
    } as usize;
    let autos = if axis == ROW {
        &g.auto_rows
    } else {
        &g.auto_columns
    };
    let template_len = e.tracks.len();
    if !areas.areas.is_empty() || area_tracks > template_len {
        e.declared = Some(e.names.clone());
    }
    while e.tracks.len() < area_tracks {
        let k = e.tracks.len() - template_len;
        e.tracks.push(if autos.is_empty() {
            TrackSize::Breadth(TrackBreadth::Auto)
        } else {
            autos[k % autos.len()]
        });
        e.names.push(Vec::new());
    }
    for a in &areas.areas {
        let (s, en) = if axis == ROW {
            (a.row_start, a.row_end)
        } else {
            (a.column_start, a.column_end)
        };
        if let Some(l) = e.names.get_mut(s as usize) {
            l.push(Arc::from(format!("{}-start", a.name)));
        }
        if let Some(l) = e.names.get_mut(en as usize) {
            l.push(Arc::from(format!("{}-end", a.name)));
        }
    }
    e
}

/// Builds the explicit grid and places all items (§7, §8).
fn setup(
    ctx: &LayoutContext<'_>,
    id: BoxId,
    avail: [Option<f32>; 2],
    max_avail: [Option<f32>; 2],
    min_avail: [Option<f32>; 2],
    gaps: [f32; 2],
) -> GridSetup {
    let style = ctx.tree.get(id).style.clone();
    let sub = ctx.subgrid.get(&id).cloned().unwrap_or_default();
    let explicit = [
        explicit_axis(
            &style,
            ROW,
            avail[ROW],
            max_avail[ROW],
            min_avail[ROW],
            gaps[ROW],
            sub[ROW].as_deref(),
        ),
        explicit_axis(
            &style,
            COL,
            avail[COL],
            max_avail[COL],
            min_avail[COL],
            gaps[COL],
            sub[COL].as_deref(),
        ),
    ];
    let n = [
        explicit[ROW].tracks.len() as i32,
        explicit[COL].tracks.len() as i32,
    ];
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
    ids.sort_by_key(|&c| ctx.tree.get(c).style.order);
    let lines = [
        Lines {
            names: &explicit[ROW].names,
            n: n[ROW],
        },
        Lines {
            names: &explicit[COL].names,
            n: n[COL],
        },
    ];
    let mut items: Vec<Item> = ids
        .into_iter()
        .map(|c| {
            let b = ctx.tree.get(c);
            let g = &b.style.grid;
            let pos = [
                resolve_pos(&lines[ROW], &g.row_start, &g.row_end),
                resolve_pos(&lines[COL], &g.column_start, &g.column_end),
            ];
            Item {
                id: c,
                style: b.style.clone(),
                replaced: match b.kind {
                    BoxKind::Replaced(r) => Some(r),
                    _ => None,
                },
                pos,
                span: [(0, 0); 2],
                laid: None,
                measure_width: 0.0,
            }
        })
        .collect();

    // The implicit grid's extent from definite positions (§8.5 step 0).
    let mut lo = [0i32; 2];
    let mut hi = n;
    for it in &items {
        for axis in [ROW, COL] {
            if let Pos::Definite(s, e) = it.pos[axis] {
                lo[axis] = lo[axis].min(s);
                hi[axis] = hi[axis].max(e);
            }
        }
    }
    let flow = style.grid.auto_flow;
    let major = if flow.column { COL } else { ROW };
    let minor = 1 - major;
    let dense = flow.dense;
    // Minor-axis track count: explicit + definite, plus the largest auto span.
    let mut minor_count = (hi[minor] - lo[minor]) as usize;
    for it in &items {
        if let Pos::Auto(span) = it.pos[minor] {
            minor_count = minor_count.max(span as usize);
        }
    }
    let minor_count = minor_count.min(MAX_TRACKS as usize * 2);
    let off = [-lo[0], -lo[1]];
    let to_idx = |axis: usize, l: i32| (l + off[axis]).max(0) as usize;

    let mut occ = Occupancy { rows: Vec::new() };
    let mut placed = vec![false; items.len()];
    // Step 1: fully definite items.
    for (k, it) in items.iter_mut().enumerate() {
        if let (Pos::Definite(rs, re), Pos::Definite(cs, ce)) = (it.pos[ROW], it.pos[COL]) {
            it.span[ROW] = (to_idx(ROW, rs), to_idx(ROW, re));
            it.span[COL] = (to_idx(COL, cs), to_idx(COL, ce));
            let (ma, mi) = (it.span[major], it.span[minor]);
            occ.mark(ma, mi);
            placed[k] = true;
        }
    }
    let mut minor_extent = minor_count;
    // Step 2: items locked to a major track.
    let mut cursors: HashMap<usize, usize> = HashMap::new();
    for (k, it) in items.iter_mut().enumerate() {
        if placed[k] {
            continue;
        }
        let (Pos::Definite(s, e), Pos::Auto(span)) = (it.pos[major], it.pos[minor]) else {
            continue;
        };
        let ma = (to_idx(major, s), to_idx(major, e));
        let span = span as usize;
        let mut c = if dense {
            0
        } else {
            cursors.get(&ma.0).copied().unwrap_or(0)
        };
        let limit = MAX_TRACKS as usize * 2;
        while c < limit && !occ.free(ma, (c, c + span)) {
            c += 1;
        }
        occ.mark(ma, (c, c + span));
        cursors.insert(ma.0, c + span);
        minor_extent = minor_extent.max(c + span);
        it.span[major] = ma;
        it.span[minor] = (c, c + span);
        placed[k] = true;
    }
    // Step 4: everything else, with the auto-placement cursor.
    let minor_count = minor_extent.max(1);
    let (mut cur_major, mut cur_minor) = (0usize, 0usize);
    let major_limit = MAX_TRACKS as usize * 2;
    for (k, it) in items.iter_mut().enumerate() {
        if placed[k] {
            continue;
        }
        let major_span = match it.pos[major] {
            Pos::Auto(s) => s as usize,
            Pos::Definite(s, e) => (e - s) as usize,
        };
        match it.pos[minor] {
            Pos::Definite(s, e) => {
                let mi = (to_idx(minor, s), to_idx(minor, e));
                if dense {
                    cur_major = 0;
                } else if mi.0 < cur_minor {
                    cur_major += 1;
                }
                cur_minor = mi.0;
                while cur_major < major_limit && !occ.free((cur_major, cur_major + major_span), mi)
                {
                    cur_major += 1;
                }
                occ.mark((cur_major, cur_major + major_span), mi);
                it.span[major] = (cur_major, cur_major + major_span);
                it.span[minor] = mi;
            }
            Pos::Auto(span) => {
                let span = (span as usize).min(minor_count);
                if dense {
                    cur_major = 0;
                    cur_minor = 0;
                }
                loop {
                    if cur_minor + span > minor_count {
                        cur_major += 1;
                        cur_minor = 0;
                    }
                    if cur_major >= major_limit
                        || occ.free(
                            (cur_major, cur_major + major_span),
                            (cur_minor, cur_minor + span),
                        )
                    {
                        break;
                    }
                    cur_minor += 1;
                }
                occ.mark(
                    (cur_major, cur_major + major_span),
                    (cur_minor, cur_minor + span),
                );
                it.span[major] = (cur_major, cur_major + major_span);
                it.span[minor] = (cur_minor, cur_minor + span);
            }
        }
    }
    let mut count = [(hi[ROW] - lo[ROW]) as usize, (hi[COL] - lo[COL]) as usize];
    // A grid without items has no implicit tracks (only explicit ones).
    if !items.is_empty() {
        count[minor] = count[minor].max(minor_count);
    }
    for it in &items {
        for axis in [ROW, COL] {
            count[axis] = count[axis].max(it.span[axis].1);
        }
    }
    GridSetup {
        items,
        abspos,
        explicit,
        offset: off,
        count,
    }
}

/// Whether a track size has a percentage.
fn track_has_percent(t: &TrackSize) -> bool {
    let b = |b: &TrackBreadth| matches!(b, TrackBreadth::Length(l) if l.has_percentage());
    match t {
        TrackSize::Breadth(x) => b(x),
        TrackSize::MinMax(x, y) => b(x) || b(y),
        TrackSize::FitContent(l) => l.has_percentage(),
    }
}

/// Whether a track list has a percentage track size.
fn template_has_percent(t: &GridTemplate) -> bool {
    match t {
        GridTemplate::Tracks(list) => list.components.iter().any(|c| match c {
            TrackListComponent::Track(t) => track_has_percent(t),
            TrackListComponent::Repeat(r) => r.tracks.iter().any(track_has_percent),
        }),
        _ => false,
    }
}

/// The track sizing functions of every track of `axis` in the final grid.
fn build_tracks(
    s: &GridSetup,
    style: &ComputedValues,
    axis: usize,
    basis: Option<f32>,
) -> Vec<Track> {
    let autos = if axis == ROW {
        &style.grid.auto_rows
    } else {
        &style.grid.auto_columns
    };
    let default = TrackSize::Breadth(TrackBreadth::Auto);
    let e = &s.explicit[axis];
    let off = s.offset[axis];
    let n = e.tracks.len() as i32;
    let mut out = Vec::with_capacity(s.count[axis]);
    for t in 0..s.count[axis] as i32 {
        let rel = t - off;
        let size = if (0..n).contains(&rel) {
            e.tracks[rel as usize]
        } else if autos.is_empty() {
            default
        } else if rel >= n {
            autos[((rel - n) as usize) % autos.len()]
        } else {
            let back = (-rel) as usize; // 1 for the track just before
            let len = autos.len();
            autos[(len - (back % len)) % len]
        };
        out.push(make_track(&size, basis));
    }
    // Collapse empty `auto-fit` tracks.
    if let Some((a, b)) = e.auto_fit {
        for k in a..b {
            let t = k + off as usize;
            if t < out.len()
                && !s
                    .items
                    .iter()
                    .any(|it| it.span[axis].0 <= t && t < it.span[axis].1)
            {
                out[t].collapsed = true;
                out[t].min = Func::Fixed(0.0);
                out[t].max = Func::Fixed(0.0);
                out[t].fit = None;
            }
        }
    }
    out
}

// ------------------------------------------------------------------ track sizing

/// The sizing constraint of an axis.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Avail {
    Definite(f32),
    MinContent,
    MaxContent,
}

/// An item's outer size contributions along one axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Contrib {
    start: usize,
    end: usize,
    min_content: f32,
    max_content: f32,
    /// The minimum contribution (automatic minimum size, §6.6).
    minimum: f32,
}

fn gaps_between(tracks: &[Track], start: usize, end: usize, gap: f32) -> f32 {
    let n = tracks[start..end].iter().filter(|t| !t.collapsed).count();
    gap * n.saturating_sub(1) as f32
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    IntrinsicMin,
    ContentMin,
    MaxContentMin,
    IntrinsicMax,
    MaxContentMax,
}

impl Phase {
    fn affects(self, t: &Track, max_content_constraint: bool) -> bool {
        match self {
            Phase::IntrinsicMin => t.min.is_intrinsic(),
            Phase::ContentMin => matches!(t.min, Func::MinContent | Func::MaxContent),
            Phase::MaxContentMin => {
                matches!(t.min, Func::MaxContent) || (max_content_constraint && t.min == Func::Auto)
            }
            Phase::IntrinsicMax => t.max.is_intrinsic(),
            Phase::MaxContentMax => matches!(t.max, Func::MaxContent | Func::Auto),
        }
    }

    fn is_base(self) -> bool {
        matches!(
            self,
            Phase::IntrinsicMin | Phase::ContentMin | Phase::MaxContentMin
        )
    }

    fn size(self, c: &Contrib) -> f32 {
        match self {
            Phase::IntrinsicMin => c.minimum,
            Phase::ContentMin | Phase::IntrinsicMax => c.min_content,
            Phase::MaxContentMin | Phase::MaxContentMax => c.max_content,
        }
    }
}

/// §12.5.1 distributing extra space across spanned tracks: returns the
/// planned increase for each affected track.
fn distribute(
    tracks: &[Track],
    c: &Contrib,
    phase: Phase,
    gap: f32,
    max_content_constraint: bool,
    flex_only: bool,
    out: &mut Vec<(usize, f32)>,
) {
    out.clear();
    let current = |t: &Track| {
        if phase.is_base() || !t.limit.is_finite() {
            t.base
        } else {
            t.limit
        }
    };
    let used: f32 = tracks[c.start..c.end].iter().map(current).sum::<f32>()
        + gaps_between(tracks, c.start, c.end, gap);
    let mut space = phase.size(c) - used;
    if space <= EPS {
        return;
    }
    let affected: Vec<usize> = (c.start..c.end)
        .filter(|&i| {
            let t = &tracks[i];
            !t.collapsed
                && phase.affects(t, max_content_constraint)
                && (!flex_only || t.flex().is_some())
        })
        .collect();
    if affected.is_empty() {
        return;
    }
    let mut inc = vec![0.0f32; affected.len()];
    // Caps: base phases freeze at the growth limit; limit phases at the
    // `fit-content()` argument (others grow freely).
    let cap = |k: usize| -> f32 {
        let t = &tracks[affected[k]];
        if phase.is_base() {
            if t.limit.is_finite() {
                (t.limit - t.base).max(0.0)
            } else {
                f32::INFINITY
            }
        } else if !t.growable {
            // A finite growth limit not marked infinitely growable (§12.5.1).
            0.0
        } else {
            match t.fit {
                Some(f) => (f.max(t.base) - current(t)).max(0.0),
                None => f32::INFINITY,
            }
        }
    };
    if flex_only {
        // Proportional to the flex factors (CSS Grid 2 §12.5 step 4).
        let total: f32 = affected
            .iter()
            .map(|&i| tracks[i].flex().unwrap_or(0.0))
            .sum();
        for (k, &i) in affected.iter().enumerate() {
            let f = tracks[i].flex().unwrap_or(0.0);
            inc[k] = if total > 0.0 {
                space * f / total
            } else {
                space / affected.len() as f32
            };
        }
    } else {
        // Equal shares with freezing.
        for _ in 0..=affected.len() {
            let open: Vec<usize> = (0..affected.len())
                .filter(|&k| inc[k] < cap(k) - EPS * 0.01)
                .collect();
            if open.is_empty() || space <= EPS * 0.01 {
                break;
            }
            let share = space / open.len() as f32;
            let mut given = 0.0;
            for &k in &open {
                let add = share.min(cap(k) - inc[k]);
                inc[k] += add;
                given += add;
            }
            space -= given;
            if given <= 0.0 {
                break;
            }
        }
        // Beyond the limits: to tracks whose max function suits the phase,
        // else to all affected tracks.
        if space > EPS && phase.is_base() {
            let pick: Vec<usize> = (0..affected.len())
                .filter(|&k| {
                    let t = &tracks[affected[k]];
                    match phase {
                        Phase::MaxContentMin => matches!(t.max, Func::MaxContent | Func::Auto),
                        _ => t.max.is_intrinsic(),
                    }
                })
                .collect();
            let pick = if pick.is_empty() {
                (0..affected.len()).collect()
            } else {
                pick
            };
            let share = space / pick.len() as f32;
            for k in pick {
                inc[k] += share;
            }
        } else if space > EPS {
            // Limit phases: the remaining space goes to non-fit-content tracks.
            let pick: Vec<usize> = (0..affected.len())
                .filter(|&k| tracks[affected[k]].fit.is_none())
                .collect();
            if !pick.is_empty() {
                let share = space / pick.len() as f32;
                for k in pick {
                    inc[k] += share;
                }
            }
        }
    }
    for (k, &i) in affected.iter().enumerate() {
        out.push((i, inc[k]));
    }
}

/// The track sizing algorithm (§12.3–§12.8) for one axis.
fn size_tracks(
    tracks: &mut [Track],
    contribs: &[Contrib],
    gap: f32,
    avail: Avail,
    stretch_auto: bool,
) {
    let max_c = avail == Avail::MaxContent;
    // §12.4 initialize.
    for t in tracks.iter_mut() {
        t.growable = true;
        t.base = match t.min {
            Func::Fixed(v) => v,
            _ => 0.0,
        };
        t.limit = match t.max {
            Func::Fixed(v) => v,
            _ => f32::INFINITY,
        };
        if t.limit < t.base {
            t.limit = t.base;
        }
    }
    if tracks.is_empty() {
        return;
    }
    let spans_flex =
        |c: &Contrib, tracks: &[Track]| tracks[c.start..c.end].iter().any(|t| t.flex().is_some());
    // §12.5 step 2: items spanning one non-flexible track.
    for c in contribs {
        if c.end != c.start + 1 || c.start >= tracks.len() {
            continue;
        }
        let t = &mut tracks[c.start];
        if t.flex().is_some() || t.collapsed {
            continue;
        }
        match t.min {
            Func::MinContent => t.base = t.base.max(c.min_content),
            Func::MaxContent => t.base = t.base.max(c.max_content),
            Func::Auto => {
                let v = if max_c { c.max_content } else { c.minimum };
                t.base = t.base.max(v);
            }
            _ => {}
        }
        let grow = |limit: f32, v: f32| if limit.is_finite() { limit.max(v) } else { v };
        if t.max.is_intrinsic() {
            t.growable = false;
        }
        match t.max {
            Func::MinContent => t.limit = grow(t.limit, c.min_content),
            Func::MaxContent | Func::Auto => {
                let mut v = c.max_content;
                if let Some(f) = t.fit {
                    v = v.min(f.max(t.base));
                }
                t.limit = grow(t.limit, v);
            }
            _ => {}
        }
        if t.limit < t.base {
            t.limit = t.base;
        }
    }
    // §12.5 step 3: spanning items without flexible tracks, by span size.
    let mut multi: Vec<&Contrib> = contribs
        .iter()
        .filter(|c| c.end > c.start + 1 && c.end <= tracks.len() && !spans_flex(c, tracks))
        .collect();
    multi.sort_by_key(|c| c.end - c.start);
    let mut planned: Vec<(usize, f32)> = Vec::new();
    let mut scratch = Vec::new();
    let mut i = 0;
    while i < multi.len() {
        let span = multi[i].end - multi[i].start;
        let mut j = i;
        while j < multi.len() && multi[j].end - multi[j].start == span {
            j += 1;
        }
        for phase in [
            Phase::IntrinsicMin,
            Phase::ContentMin,
            Phase::MaxContentMin,
            Phase::IntrinsicMax,
            Phase::MaxContentMax,
        ] {
            planned.clear();
            for c in &multi[i..j] {
                distribute(tracks, c, phase, gap, max_c, false, &mut scratch);
                for &(k, v) in &scratch {
                    match planned.iter_mut().find(|(t, _)| *t == k) {
                        Some(p) => p.1 = p.1.max(v),
                        None => planned.push((k, v)),
                    }
                }
            }
            for &(k, v) in &planned {
                let t = &mut tracks[k];
                if phase.is_base() {
                    t.base += v;
                    if t.limit < t.base {
                        t.limit = t.base;
                    }
                } else if t.limit.is_finite() {
                    t.limit += v;
                } else {
                    t.limit = t.base + v;
                }
            }
            if !phase.is_base() {
                for t in tracks.iter_mut() {
                    if t.limit.is_finite() && t.limit < t.base {
                        t.limit = t.base;
                    }
                }
            }
        }
        i = j;
    }
    // §12.5 step 4: items spanning flexible tracks (base sizes only).
    let mut flexy: Vec<&Contrib> = contribs
        .iter()
        .filter(|c| c.end <= tracks.len() && c.end > c.start && spans_flex(c, tracks))
        .collect();
    flexy.sort_by_key(|c| c.end - c.start);
    for phase in [Phase::IntrinsicMin, Phase::ContentMin, Phase::MaxContentMin] {
        planned.clear();
        for c in &flexy {
            distribute(tracks, c, phase, gap, max_c, true, &mut scratch);
            for &(k, v) in &scratch {
                match planned.iter_mut().find(|(t, _)| *t == k) {
                    Some(p) => p.1 = p.1.max(v),
                    None => planned.push((k, v)),
                }
            }
        }
        for &(k, v) in &planned {
            let t = &mut tracks[k];
            t.base += v;
            if t.limit < t.base {
                t.limit = t.base;
            }
        }
    }
    // §12.5 step 5.
    for t in tracks.iter_mut() {
        if !t.limit.is_finite() {
            t.limit = t.base;
        }
        if let Some(f) = t.fit {
            t.limit = t.limit.min(f.max(t.base));
        }
    }
    let total_gaps = gaps_between(tracks, 0, tracks.len(), gap);
    // §12.6 maximize tracks.
    match avail {
        Avail::Definite(space) => {
            let mut free = space - total_gaps - tracks.iter().map(|t| t.base).sum::<f32>();
            for _ in 0..=tracks.len() {
                if free <= EPS {
                    break;
                }
                let open: Vec<usize> = (0..tracks.len())
                    .filter(|&k| tracks[k].limit > tracks[k].base + EPS * 0.01)
                    .collect();
                if open.is_empty() {
                    break;
                }
                let share = free / open.len() as f32;
                for k in open {
                    let add = share.min(tracks[k].limit - tracks[k].base);
                    tracks[k].base += add;
                    free -= add;
                }
            }
        }
        Avail::MaxContent => {
            for t in tracks.iter_mut() {
                t.base = t.base.max(t.limit);
            }
        }
        Avail::MinContent => {}
    }
    // §12.7 expand flexible tracks.
    if tracks.iter().any(|t| t.flex().is_some()) && avail != Avail::MinContent {
        let fr = match avail {
            Avail::Definite(space) => find_fr(tracks, 0, tracks.len(), space - total_gaps),
            _ => {
                let mut fr: f32 = 0.0;
                for t in tracks.iter() {
                    if let Some(f) = t.flex() {
                        fr = fr.max(if f > 1.0 { t.base / f } else { t.base });
                    }
                }
                for c in contribs {
                    if c.end <= tracks.len() && spans_flex(c, tracks) {
                        let g = gaps_between(tracks, c.start, c.end, gap);
                        fr = fr.max(find_fr(tracks, c.start, c.end, c.max_content - g));
                    }
                }
                fr
            }
        };
        for t in tracks.iter_mut() {
            if let Some(f) = t.flex() {
                let v = fr * f;
                if v > t.base {
                    t.base = v;
                }
            }
        }
    }
    // §12.8 stretch `auto` tracks.
    if stretch_auto && let Avail::Definite(space) = avail {
        stretch_auto_tracks(tracks, space - total_gaps);
    }
}

fn stretch_auto_tracks(tracks: &mut [Track], space: f32) {
    let free = space - tracks.iter().map(|t| t.base).sum::<f32>();
    let autos: Vec<usize> = (0..tracks.len())
        .filter(|&k| tracks[k].max == Func::Auto && !tracks[k].collapsed)
        .collect();
    if free > EPS && !autos.is_empty() {
        let share = free / autos.len() as f32;
        for k in autos {
            tracks[k].base += share;
        }
    }
}

/// §12.7.1 find the size of an `fr`.
fn find_fr(tracks: &[Track], start: usize, end: usize, space: f32) -> f32 {
    let mut inflexible = vec![false; end - start];
    for _ in 0..=(end - start) {
        let mut leftover = space;
        let mut flex_sum = 0.0;
        for (k, t) in tracks[start..end].iter().enumerate() {
            match t.flex() {
                Some(f) if !inflexible[k] => flex_sum += f,
                _ => leftover -= t.base,
            }
        }
        let fr = leftover.max(0.0) / flex_sum.max(1.0);
        let mut changed = false;
        for (k, t) in tracks[start..end].iter().enumerate() {
            if let Some(f) = t.flex()
                && !inflexible[k]
                && fr * f < t.base
            {
                inflexible[k] = true;
                changed = true;
            }
        }
        if !changed {
            return fr;
        }
    }
    0.0
}

// ------------------------------------------------------------------ contributions

fn margin_px(v: LengthPercentageAuto, basis: f32) -> (f32, bool) {
    match v {
        LengthPercentageAuto::Auto => (0.0, true),
        LengthPercentageAuto::LengthPercentage(l) => (sizing::lp(l, basis), false),
    }
}

fn is_scroll_container(style: &ComputedValues) -> bool {
    !matches!(style.overflow_x, Overflow::Visible | Overflow::Clip)
        || !matches!(style.overflow_y, Overflow::Visible | Overflow::Clip)
}

/// Fixed margin + border + padding at the inline start and end of a box
/// (percentages count as 0).
fn mbp_inline(style: &ComputedValues) -> (f32, f32) {
    let m = |v: LengthPercentageAuto| match v {
        LengthPercentageAuto::LengthPercentage(l) if !l.has_percentage() => l.px,
        _ => 0.0,
    };
    let p = |l: LengthPercentage| {
        if l.has_percentage() {
            0.0
        } else {
            l.px.max(0.0)
        }
    };
    let b = sizing::border(style);
    (
        m(style.margin.left) + b.left + p(style.padding.left),
        m(style.margin.right) + b.right + p(style.padding.right),
    )
}

/// Whether `it` is a grid whose columns are a subgrid of its parent's.
fn is_column_subgrid(ctx: &LayoutContext<'_>, it: &Item) -> bool {
    ctx.tree.get(it.id).kind == BoxKind::Grid
        && matches!(it.style.grid.template_columns, GridTemplate::Subgrid(_))
}

/// Column contributions of the items of a grid. The items of a subgrid
/// take part in the parent's track sizing instead of the subgrid (CSS Grid
/// 2 §9.2 / §12.1): their contributions get the subgrid's margin, border
/// and padding at its edges and half the gap difference at inner lines.
fn column_contribs(
    ctx: &mut LayoutContext<'_>,
    items: &[Item],
    explicit: &[Explicit; 2],
    offset: [i32; 2],
    tracks: &[Track],
    rows: &dyn Fn((usize, usize)) -> Option<f32>,
    gaps: [f32; 2],
) -> Vec<Contrib> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if is_column_subgrid(ctx, it) && it.span[COL].1 <= tracks.len() {
            subgrid_column_contribs(ctx, it, explicit, offset, tracks, gaps, 0, &mut out);
        } else {
            out.push(column_contrib(
                ctx,
                it,
                tracks,
                gaps[COL],
                rows(it.span[ROW]),
            ));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn subgrid_column_contribs(
    ctx: &mut LayoutContext<'_>,
    it: &Item,
    explicit: &[Explicit; 2],
    offset: [i32; 2],
    tracks: &[Track],
    gaps: [f32; 2],
    depth: u32,
    out: &mut Vec<Contrib>,
) {
    let (a, b) = it.span[COL];
    if depth > 16 || b <= a {
        out.push(column_contrib(ctx, it, tracks, gaps[COL], None));
        return;
    }
    let lines = |axis: usize, (a, b): (usize, usize)| -> Vec<Vec<Arc<str>>> {
        (a..=b)
            .map(|t| {
                let rel = t as i32 - offset[axis];
                if rel >= 0 {
                    explicit[axis]
                        .names
                        .get(rel as usize)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            })
            .collect()
    };
    let axis_of = |axis: usize| {
        let (a, b) = it.span[axis];
        std::rc::Rc::new(SubgridAxis {
            sizes: vec![0.0; b - a],
            gap: gaps[axis],
            names: lines(axis, (a, b)),
            measure: false,
        })
    };
    let rows_sub = ctx.tree.get(it.id).kind == BoxKind::Grid
        && matches!(it.style.grid.template_rows, GridTemplate::Subgrid(_));
    let sg = [rows_sub.then(|| axis_of(ROW)), Some(axis_of(COL))];
    let fixed_gap = |g: Option<LengthPercentage>, parent: f32| match g {
        None => parent,
        Some(l) if l.has_percentage() => 0.0,
        Some(l) => l.px.max(0.0),
    };
    let sub_gaps = [
        fixed_gap(it.style.row_gap, if rows_sub { gaps[ROW] } else { 0.0 }),
        fixed_gap(it.style.column_gap, gaps[COL]),
    ];
    let had = set_subgrid(ctx, it.id, sg);
    let g = setup(
        ctx,
        it.id,
        [None, None],
        [None, None],
        [None, None],
        sub_gaps,
    );
    let sub_tracks: Vec<Track> = tracks[a..b].to_vec();
    let n = b - a;
    let (edge_l, edge_r) = mbp_inline(&it.style);
    let inner = (sub_gaps[COL] - gaps[COL]) / 2.0;
    let (mut at_start, mut at_end) = (false, false);
    let mut own = Vec::new();
    for c in &g.items {
        if is_column_subgrid(ctx, c) && c.span[COL].1 <= n {
            subgrid_column_contribs(
                ctx,
                c,
                &g.explicit,
                g.offset,
                &sub_tracks,
                sub_gaps,
                depth + 1,
                &mut own,
            );
        } else {
            own.push(column_contrib(ctx, c, &sub_tracks, sub_gaps[COL], None));
        }
    }
    restore_subgrid(ctx, it.id, had);
    for mut c in own {
        if c.end > n || c.end <= c.start {
            continue;
        }
        let mut extra = 0.0;
        if c.start == 0 {
            extra += edge_l;
            at_start = true;
        } else {
            extra += inner;
        }
        if c.end == n {
            extra += edge_r;
            at_end = true;
        } else {
            extra += inner;
        }
        c.min_content = (c.min_content + extra).max(0.0);
        c.max_content = (c.max_content + extra).max(0.0);
        c.minimum = (c.minimum + extra).max(0.0);
        c.start += a;
        c.end += a;
        out.push(c);
    }
    // An edge without items: an empty item holds the margin, border and
    // padding there.
    let empty = |start: usize, v: f32| Contrib {
        start,
        end: start + 1,
        min_content: v,
        max_content: v,
        minimum: v,
    };
    if !at_start && edge_l > 0.0 {
        out.push(empty(a, edge_l));
    }
    if !at_end && edge_r > 0.0 {
        out.push(empty(b - 1, edge_r));
    }
}

/// Whether an item with values `s` is a subgrid in either axis.
fn is_subgrid(s: &ComputedValues) -> bool {
    matches!(s.grid.template_rows, GridTemplate::Subgrid(_))
        || matches!(s.grid.template_columns, GridTemplate::Subgrid(_))
}

/// The size of the tracks `span` of `tracks` when they all have a fixed
/// size (minimum and maximum), with the gaps between them.
fn fixed_span(tracks: &[Track], span: (usize, usize), gap: f32) -> Option<f32> {
    let (start, end) = span;
    if end > tracks.len() || start >= end {
        return None;
    }
    let mut sum = 0.0;
    for t in &tracks[start..end] {
        match (t.min, t.max) {
            (Func::Fixed(a), Func::Fixed(b)) if a == b => sum += a,
            _ => return None,
        }
    }
    Some(sum + gaps_between(tracks, start, end, gap))
}

/// Column contributions of an item (outer border-box sizes plus margins).
/// `rows`: the size of its rows when fixed, the available inline size of
/// orthogonal contents (CSS Grid 2 §11.1 / CSS Writing Modes 4 §7.3).
fn column_contrib(
    ctx: &mut LayoutContext<'_>,
    it: &Item,
    tracks: &[Track],
    gap: f32,
    rows: Option<f32>,
) -> Contrib {
    let orthogonal = rows.is_some()
        && sizing::width_is_auto(&it.style)
        && !it.style.width_stretch
        && matches!(it.style.min_width, Size::Auto)
        && matches!(it.style.max_width, rustomium_style::computed::MaxSize::None)
        && ctx
            .wm
            .as_ref()
            .and_then(|w| w.boundaries.get(&it.id))
            .is_some_and(|b| b.orthogonal());
    let mut s = if orthogonal {
        let saved = std::mem::replace(&mut ctx.orthogonal_avail, rows);
        let c = crate::intrinsic::content_sizes(ctx, it.id);
        ctx.orthogonal_avail = saved;
        let bp = crate::intrinsic::bp_horizontal(&it.style);
        crate::context::IntrinsicSizes {
            min: c.min + bp,
            max: c.max + bp,
        }
    } else {
        intrinsic_sizes(ctx, it.id)
    };
    let mh = crate::intrinsic::margin_horizontal(&it.style);
    let bp = crate::intrinsic::bp_horizontal(&it.style);
    let (start, end) = it.span[COL];
    // Compressible replaced elements: a percentage width or max-width makes
    // the min-content contribution zero (CSS Sizing 3 §5.2.2).
    let pct = |v: Size| matches!(v, Size::LengthPercentage(l) if l.has_percentage());
    if it.replaced.is_some()
        && (pct(it.style.width)
            || matches!(it.style.max_width, rustomium_style::computed::MaxSize::LengthPercentage(l) if l.has_percentage()))
    {
        s.min = bp;
    }
    let mut minimum = match it.style.min_width {
        Size::Auto => {
            if is_scroll_container(&it.style) {
                bp
            } else {
                s.min
            }
        }
        Size::LengthPercentage(l) if !l.has_percentage() => match it.style.box_sizing {
            BoxSizing::ContentBox => l.px.max(0.0) + bp,
            BoxSizing::BorderBox => l.px.max(bp),
        },
        Size::MinContent => s.min,
        Size::MaxContent => s.max,
        _ => bp,
    } + mh;
    if matches!(it.style.min_width, Size::Auto) {
        minimum = clamp_auto_minimum(minimum, tracks, (start, end), gap, 0.0);
    }
    Contrib {
        start,
        end,
        min_content: s.min + mh,
        max_content: s.max + mh,
        minimum,
    }
}

/// §6.6: a content-based minimum `minimum` of an item spanning `span` is
/// clamped by fixed maximum track sizes (of spanned tracks with an `auto`
/// minimum, all with a fixed maximum), not below `floor`.
fn clamp_auto_minimum(
    minimum: f32,
    tracks: &[Track],
    span: (usize, usize),
    gap: f32,
    floor: f32,
) -> f32 {
    let (start, end) = span;
    if end > tracks.len()
        || start >= end
        || !tracks[start..end].iter().any(|t| t.min == Func::Auto)
        || !tracks[start..end]
            .iter()
            .all(|t| matches!(t.max, Func::Fixed(_)))
    {
        return minimum;
    }
    let limit: f32 = tracks[start..end]
        .iter()
        .map(|t| match t.max {
            Func::Fixed(v) => v,
            _ => 0.0,
        })
        .sum::<f32>()
        + gaps_between(tracks, start, end, gap);
    minimum.min(limit.max(floor).max(0.0))
}

/// The resolved `justify-self` / `align-self` of an item.
fn self_alignment(own: Alignment, parent: Alignment) -> Alignment {
    let own = own.used();
    if own.keyword == AlignKeyword::Auto {
        if parent.keyword == AlignKeyword::Auto {
            Alignment::NORMAL
        } else {
            parent
        }
    } else {
        own
    }
}

/// `self-start` / `self-end` as `start` / `end` of the container's block
/// axis, or as `left` / `right` (the sides of its line-left and
/// line-right, where `left` puts the item) of its inline axis (`inline`):
/// the item's own start side in that axis is its inline-start side when
/// its inline axis is parallel to it, else its block-start side (CSS
/// Align 3 §4.1).
fn resolve_self(
    a: Alignment,
    container: &ComputedValues,
    item: &ComputedValues,
    inline: bool,
) -> Alignment {
    use AlignKeyword as K;
    if !matches!(a.keyword, K::SelfStart | K::SelfEnd) {
        return a;
    }
    let cwm = container.writing_mode;
    // The start side of the axis (`left`: line-left).
    let start = if inline {
        cwm.physical_side(Direction::Ltr, 2)
    } else {
        cwm.physical_side(container.direction, 0)
    };
    let iwm = item.writing_mode;
    let item_inline = iwm.physical_side(item.direction, 2);
    let item_start = if item_inline % 2 == start % 2 {
        item_inline
    } else {
        iwm.physical_side(item.direction, 0)
    };
    let at_start = (item_start == start) == (a.keyword == K::SelfStart);
    let keyword = match (inline, at_start) {
        (true, true) => K::Left,
        (true, false) => K::Right,
        (false, true) => K::Start,
        (false, false) => K::End,
    };
    Alignment { keyword, ..a }
}

fn stretches(a: Alignment, replaced: bool) -> bool {
    match a.keyword {
        AlignKeyword::Stretch => true,
        AlignKeyword::Normal => !replaced,
        _ => false,
    }
}

/// The item's content width in a grid area of width `area_w`, and its
/// horizontal metrics.
fn item_horizontal(
    ctx: &mut LayoutContext<'_>,
    it: &Item,
    container: &ComputedValues,
    area_w: f32,
    area_h: Option<f32>,
) -> Horizontal {
    let s = &it.style;
    let (ml, al) = margin_px(s.margin.left, area_w);
    let (mr, ar) = margin_px(s.margin.right, area_w);
    let border = sizing::border(s);
    let padding = sizing::padding(s, area_w);
    let bp = border.horizontal() + padding.horizontal();
    let justify = self_alignment(s.justify_self, container.justify_items);
    let rtl = container.direction == Direction::Rtl;
    let content_width = if let Some(r) = it.replaced {
        let cb = Cb {
            width: area_w,
            height: area_h,
            rtl,
        };
        if justify.keyword == AlignKeyword::Stretch && sizing::width_is_auto(s) && !al && !ar {
            (area_w - ml - mr - bp).max(0.0)
        } else {
            replaced::used_size(s, &r, cb).0
        }
    } else {
        let stretch = stretches(justify, false) && sizing::width_is_auto(s) && !al && !ar;
        let mode = if stretch {
            AutoWidth::Fill
        } else {
            AutoWidth::ShrinkToFit
        };
        // (An orthogonal item's `auto` width is its contents' block size
        // unless stretched.)
        let orthogonal = ctx
            .wm
            .as_ref()
            .and_then(|w| w.boundaries.get(&it.id))
            .is_some_and(|b| b.orthogonal());
        // (`normal` does not stretch a box with an aspect ratio.)
        let ratio_normal =
            sizing::box_ratio(s).is_some() && justify.keyword != AlignKeyword::Stretch;
        if stretch && orthogonal && !is_subgrid(s) && !ratio_normal {
            let cell = std::cell::RefCell::new(&mut *ctx);
            let f = || intrinsic_sizes(&mut cell.borrow_mut(), it.id);
            sizing::block_widths(s, area_w, rtl, mode, &f).content_width
        } else {
            block::widths(ctx, it.id, area_w, rtl, mode).content_width
        }
    };
    Horizontal {
        content_width,
        margin_left: ml,
        margin_right: mr,
        border,
        padding,
    }
}

/// Lays out (or reuses) an item at a content width and optional forced
/// content height, with the grid area as containing block.
fn lay_out_item(
    ctx: &mut LayoutContext<'_>,
    it: &mut Item,
    h: &Horizontal,
    cb: Cb,
    forced: Option<f32>,
) {
    let bp_v = h.border.vertical() + h.padding.vertical();
    if let Some(l) = &it.laid {
        let same_w = (l.width - h.content_width).abs() < EPS;
        let content_h = l.frag.rect.height - bp_v;
        let same_cb = match (l.cb_height, cb.height) {
            (Some(a), Some(b)) => (a - b).abs() < EPS,
            (None, None) => true,
            // A definite grid area height matters only to percentages.
            _ => !own_height_depends_on_cb(&it.style) && !depends_on_definite_height(ctx, it.id),
        };
        let same_h = match (l.forced, forced) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < EPS,
            (None, Some(b)) => {
                (content_h - b).abs() < EPS && !depends_on_definite_height(ctx, it.id)
            }
            (Some(_), None) => false,
        };
        if same_w && same_h && same_cb {
            return;
        }
    }
    let (mt, _) = margin_px(it.style.margin.top, cb.width);
    let (mb, _) = margin_px(it.style.margin.bottom, cb.width);
    let (frag, pending) = if let Some(r) = it.replaced {
        let hgt = match forced {
            Some(f) => f,
            None => {
                let mut s = (*it.style).clone();
                s.width = Size::LengthPercentage(LengthPercentage::px(h.content_width));
                s.box_sizing = BoxSizing::ContentBox;
                s.min_width = Size::Auto;
                s.max_width = rustomium_style::computed::MaxSize::None;
                replaced::used_size(&s, &r, cb).1
            }
        };
        let rect = Rect::new(
            0.0,
            0.0,
            h.content_width + h.border.horizontal() + h.padding.horizontal(),
            hgt + bp_v,
        );
        (
            new_box_fragment(ctx, it.id, BoxFragmentKind::Replaced, rect, h, (mt, mb)),
            Vec::new(),
        )
    } else {
        layout_bfc_root(ctx, it.id, h, cb, forced, true)
    };
    it.laid = Some(Laid {
        frag,
        pending,
        width: h.content_width,
        forced,
        cb_height: cb.height,
    });
}

/// Whether the box's own block-size properties resolve against the
/// containing block height (percentages) or it is replaced with a ratio.
fn own_height_depends_on_cb(s: &ComputedValues) -> bool {
    let pct = |v: Size| matches!(v, Size::LengthPercentage(l) if l.has_percentage());
    pct(s.height)
        || pct(s.min_height)
        || matches!(s.max_height, rustomium_style::computed::MaxSize::LengthPercentage(l) if l.has_percentage())
        || s.position == Position::Relative
}

// ------------------------------------------------------------------ alignment helpers

/// Track start offsets after content distribution (§10.5); returns
/// `(starts, sizes)`.
fn track_positions(
    tracks: &[Track],
    gap: f32,
    size: f32,
    align: Alignment,
) -> (Vec<f32>, Vec<f32>) {
    let n_open = tracks.iter().filter(|t| !t.collapsed).count();
    let used: f32 =
        tracks.iter().map(|t| t.base).sum::<f32>() + gap * n_open.saturating_sub(1) as f32;
    let free = size - used;
    use AlignKeyword as K;
    let mut k = match align.keyword {
        K::SpaceBetween if free > 0.0 && n_open > 1 => K::SpaceBetween,
        K::SpaceBetween => K::Start,
        K::SpaceAround | K::SpaceEvenly if free > 0.0 && n_open > 0 => align.keyword,
        // Fallback `safe center` (CSS Align 3 §5.1).
        K::SpaceAround | K::SpaceEvenly if free < 0.0 => K::Start,
        K::SpaceAround | K::SpaceEvenly => K::Center,
        K::End | K::FlexEnd | K::Right | K::SelfEnd => K::End,
        K::Center => K::Center,
        _ => K::Start,
    };
    if align.overflow == OverflowPosition::Safe && free < 0.0 {
        k = K::Start;
    }
    let nf = n_open as f32;
    let (start, between) = match k {
        K::End => (free, 0.0),
        K::Center => (free / 2.0, 0.0),
        K::SpaceBetween => (0.0, free / (nf - 1.0)),
        K::SpaceAround => (free / nf / 2.0, free / nf),
        K::SpaceEvenly => (free / (nf + 1.0), free / (nf + 1.0)),
        _ => (0.0, 0.0),
    };
    let mut starts = Vec::with_capacity(tracks.len());
    let mut sizes = Vec::with_capacity(tracks.len());
    let mut pos = start;
    let mut seen = 0usize;
    for t in tracks {
        if t.collapsed {
            starts.push(pos);
            sizes.push(0.0);
            continue;
        }
        if seen > 0 {
            pos += gap + between;
        }
        seen += 1;
        starts.push(pos);
        sizes.push(t.base);
        pos += t.base;
    }
    (starts, sizes)
}

fn area(starts: &[f32], sizes: &[f32], span: (usize, usize)) -> (f32, f32) {
    let s = starts.get(span.0).copied().unwrap_or(0.0);
    let e = span
        .1
        .checked_sub(1)
        .and_then(|k| Some(starts.get(k)? + sizes.get(k)?))
        .unwrap_or(s);
    (s, (e - s).max(0.0))
}

/// Offset of an aligned box of outer size `outer` inside a free space of
/// `avail` (§10.3/§10.4 self-alignment; `start_is_end` flips start/end).
fn align_offset(a: Alignment, avail: f32, outer: f32, start_is_end: bool, justify: bool) -> f32 {
    use AlignKeyword as K;
    let free = avail - outer;
    if a.overflow == OverflowPosition::Safe && free < 0.0 {
        return 0.0;
    }
    let end = match a.keyword {
        K::Center => return free / 2.0,
        K::End | K::FlexEnd | K::SelfEnd | K::LastBaseline => true,
        K::Left if justify => start_is_end,
        K::Right if justify => !start_is_end,
        _ => false,
    };
    // `left`/`right` are physical; start/end are logical (flipped in RTL).
    let end = match a.keyword {
        K::Left | K::Right if justify => end,
        _ => end != start_is_end,
    };
    if end { free } else { 0.0 }
}

// ------------------------------------------------------------------ layout

/// Lays out the grid container `id` with the given horizontal metrics.
/// The fragment's border box is at `(0, 0)`; pending absolutely positioned
/// descendants are relative to it.
pub(crate) fn layout_grid(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    let style = ctx.tree.get(id).style.clone();
    let rtl = style.direction == Direction::Rtl;
    let margins = sizing::margins_auto_zero(&style, cb.width);
    let bp_h = h.border.horizontal() + h.padding.horizontal();
    let bp_v = h.border.vertical() + h.padding.vertical();
    let content_w = h.content_width;
    let definite_h = match forced_height {
        _ if !forced_definite => None,
        Some(f) => Some(f),
        // A height from `aspect-ratio` is definite unless the automatic
        // content-based minimum may grow it (then `used_height_or_ratio`
        // applies it below; CSS Sizing 4 §5.2).
        None => sizing::definite_height(&style, cb.height, bp_v).or_else(|| {
            if sizing::content_min_applies(&style) {
                None
            } else {
                sizing::ratio_height(&style, content_w, bp_h, bp_v, cb.height)
            }
        }),
    };
    let rows_avail = forced_height.or(definite_h);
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
    let gap_of = |g: Option<LengthPercentage>, basis: Option<f32>| match g {
        Some(l) if l.has_percentage() && basis.is_none() => l.px.max(0.0),
        Some(l) => sizing::lp(l, basis.unwrap_or(0.0)).max(0.0),
        None => 0.0,
    };
    // A subgrid with `normal` gaps uses its parent's (§9.3).
    let sub = ctx.subgrid.get(&id).cloned().unwrap_or_default();
    let col_gap = match (style.column_gap, &sub[COL]) {
        (None, Some(s)) => s.gap,
        (g, _) => gap_of(g, Some(content_w)),
    };
    let row_gap = match (style.row_gap, &sub[ROW]) {
        (None, Some(s)) => s.gap,
        (g, _) => gap_of(g, rows_avail),
    };
    let content_x = h.border.left + h.padding.left;
    let content_y = h.border.top + h.padding.top;

    let mut g = setup(
        ctx,
        id,
        [rows_avail, Some(content_w)],
        [max_h, None],
        [Some(min_h).filter(|v| *v > 0.0), None],
        [row_gap, col_gap],
    );

    // ----- columns (§11.1 step 1) -----
    let mut cols = build_tracks(&g, &style, COL, Some(content_w));
    let fixed_rows = build_tracks(&g, &style, ROW, rows_avail);
    let col_contribs = column_contribs(
        ctx,
        &g.items,
        &g.explicit,
        g.offset,
        &cols,
        &|span| fixed_span(&fixed_rows, span, row_gap),
        [row_gap, col_gap],
    );
    let stretch_cols = matches!(
        style.justify_content.keyword,
        AlignKeyword::Normal | AlignKeyword::Stretch
    );
    size_tracks(
        &mut cols,
        &col_contribs,
        col_gap,
        Avail::Definite(content_w),
        stretch_cols,
    );
    let (col_starts, col_sizes) = track_positions(&cols, col_gap, content_w, style.justify_content);

    // ----- rows (§11.1 step 2): contributions at the column widths -----
    let mut rows = build_tracks(&g, &style, ROW, rows_avail);
    let mut row_contribs = Vec::with_capacity(g.items.len());
    for it in &mut g.items {
        let (_, area_w) = area(&col_starts, &col_sizes, it.span[COL]);
        let hz = item_horizontal(ctx, it, &style, area_w, None);
        it.measure_width = hz.content_width;
        let icb = Cb {
            width: area_w,
            height: None,
            rtl,
        };
        // A row subgrid is measured with empty rows: its items' row
        // contributions go to the parent's rows (§9.2).
        let measure_rows = ctx.tree.get(it.id).kind == BoxKind::Grid
            && matches!(it.style.grid.template_rows, GridTemplate::Subgrid(_))
            && it.span[ROW].1 > it.span[ROW].0;
        let row_measure = measure_rows.then(|| {
            let (a, b) = it.span[ROW];
            let mut axis = SubgridAxis {
                sizes: vec![0.0; b - a],
                gap: row_gap,
                names: Vec::new(),
                measure: true,
            };
            axis.names = (a..=b)
                .map(|t| {
                    let rel = t as i32 - g.offset[ROW];
                    if rel >= 0 {
                        g.explicit[ROW]
                            .names
                            .get(rel as usize)
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            std::rc::Rc::new(axis)
        });
        let sg = [
            row_measure,
            subgrid_axis(
                ctx,
                it,
                COL,
                &col_starts,
                &col_sizes,
                col_gap,
                &g.explicit,
                g.offset,
                aw_edges(&hz),
            ),
        ];
        let had = set_subgrid(ctx, it.id, sg);
        lay_out_item(ctx, it, &hz, icb, None);
        restore_subgrid(ctx, it.id, had);
        if measure_rows {
            // (The measuring layout is not the item's final one.)
            if let Some(list) = ctx.subgrid_rows.remove(&it.id) {
                let a = it.span[ROW].0;
                row_contribs.extend(list.into_iter().map(|mut c| {
                    c.start += a;
                    c.end += a;
                    c
                }));
                it.laid = None;
                continue;
            }
        }
        let (mt, _) = margin_px(it.style.margin.top, area_w);
        let (mb, _) = margin_px(it.style.margin.bottom, area_w);
        let outer = it.laid.as_ref().map_or(0.0, |l| l.frag.rect.height) + mt + mb;
        let bp_iv = hz.border.vertical() + hz.padding.vertical();
        // Orthogonal contents: the min/max-content contributions are their
        // inline sizes (CSS Writing Modes 4 §7.3).
        let ortho = if matches!(it.style.height, Size::Auto)
            && !it.style.height_stretch
            && !is_subgrid(&it.style)
        {
            crate::writing_mode::orthogonal_inline_sizes(ctx, it.id)
        } else {
            None
        };
        let (outer_min, outer) = match ortho {
            Some(i) => (
                (i.min + bp_iv + mt + mb).min(outer),
                (i.max + bp_iv + mt + mb).max(outer),
            ),
            None => (outer, outer),
        };
        // The minimum contribution: the automatic minimum size (content-
        // based unless a scroll container) or the specified min-height.
        let minimum = match it.style.min_height {
            Size::Auto if is_scroll_container(&it.style) => bp_iv + mt + mb,
            Size::Auto | Size::MinContent => outer_min,
            Size::MaxContent => outer,
            Size::LengthPercentage(l) if !l.has_percentage() => {
                match it.style.box_sizing {
                    BoxSizing::ContentBox => l.px.max(0.0) + bp_iv,
                    BoxSizing::BorderBox => l.px.max(bp_iv),
                }
                .min(outer - mt - mb)
                    + mt
                    + mb
            }
            _ => bp_iv + mt + mb,
        };
        // (With a preferred height the minimum contribution is the
        // min-content one; the clamp keeps the margin, border and padding.)
        let minimum = match (it.style.min_height, it.style.height) {
            (Size::Auto, Size::Auto) => {
                clamp_auto_minimum(minimum, &rows, it.span[ROW], row_gap, bp_iv + mt + mb)
            }
            _ => minimum,
        };
        row_contribs.push(Contrib {
            start: it.span[ROW].0,
            end: it.span[ROW].1,
            min_content: outer_min,
            max_content: outer,
            minimum,
        });
    }
    if let Some(s) = sub[ROW].as_ref().filter(|s| s.measure) {
        // A measuring layout of a row subgrid: hand the row contributions
        // to the parent, with the margin, border and padding at the edges
        // and half the gap difference at inner lines.
        let n = s.sizes.len();
        let (mt, _) = margin_px(style.margin.top, cb.width);
        let (mb, _) = margin_px(style.margin.bottom, cb.width);
        let edge_t = mt + h.border.top + h.padding.top;
        let edge_b = mb + h.border.bottom + h.padding.bottom;
        let inner = (row_gap - s.gap) / 2.0;
        let (mut at_start, mut at_end) = (false, false);
        let mut list = Vec::with_capacity(row_contribs.len() + 2);
        for mut c in row_contribs.iter().copied() {
            if c.end > n || c.end <= c.start {
                continue;
            }
            let mut extra = 0.0;
            if c.start == 0 {
                extra += edge_t;
                at_start = true;
            } else {
                extra += inner;
            }
            if c.end == n {
                extra += edge_b;
                at_end = true;
            } else {
                extra += inner;
            }
            c.min_content = (c.min_content + extra).max(0.0);
            c.max_content = (c.max_content + extra).max(0.0);
            c.minimum = (c.minimum + extra).max(0.0);
            list.push(c);
        }
        let empty = |start: usize, v: f32| Contrib {
            start,
            end: start + 1,
            min_content: v,
            max_content: v,
            minimum: v,
        };
        if n > 0 && !at_start && edge_t > 0.0 {
            list.push(empty(0, edge_t));
        }
        if n > 0 && !at_end && edge_b > 0.0 {
            list.push(empty(n - 1, edge_b));
        }
        ctx.subgrid_rows.insert(id, list);
    }
    let stretch_rows = matches!(
        style.align_content.keyword,
        AlignKeyword::Normal | AlignKeyword::Stretch
    );
    let row_avail = match rows_avail {
        Some(v) => Avail::Definite(v),
        None => Avail::MaxContent,
    };
    size_tracks(&mut rows, &row_contribs, row_gap, row_avail, stretch_rows);

    // ----- container height -----
    let open_rows = rows.iter().filter(|t| !t.collapsed).count();
    let rows_sum: f32 =
        rows.iter().map(|t| t.base).sum::<f32>() + row_gap * open_rows.saturating_sub(1) as f32;
    let content_h = match forced_height {
        Some(f) => f,
        None => match definite_h {
            Some(d) => d,
            None => {
                sizing::used_height_or_ratio(&style, cb.height, bp_v, rows_sum, content_w, bp_h)
            }
        },
    };
    let content_h = if forced_height.is_none() && definite_h.is_none() {
        sizing::clamp(content_h, min_h, max_h)
    } else {
        content_h
    };
    // An indefinite height that ended up larger (min-height, aspect-ratio):
    // size the rows again against it, so `fr` and stretched `auto` rows
    // fill it (CSS Grid 2 §12.7, §12.8).
    // Percentage rows (and row gaps) of an indefinite height act as
    // `auto` for the intrinsic height, then resolve against it (§7.2.1).
    let pct_rows = rows_avail.is_none()
        && sub[ROW].is_none()
        && (template_has_percent(&style.grid.template_rows)
            || style.grid.auto_rows.iter().any(track_has_percent));
    let row_gap = match style.row_gap {
        Some(l) if rows_avail.is_none() && sub[ROW].is_none() && l.has_percentage() => {
            sizing::lp(l, content_h).max(0.0)
        }
        _ => row_gap,
    };
    if pct_rows {
        rows = build_tracks(&g, &style, ROW, Some(content_h));
        size_tracks(
            &mut rows,
            &row_contribs,
            row_gap,
            Avail::Definite(content_h),
            stretch_rows,
        );
    } else if rows_avail.is_none() && content_h > rows_sum + EPS {
        size_tracks(
            &mut rows,
            &row_contribs,
            row_gap,
            Avail::Definite(content_h),
            stretch_rows,
        );
    }
    let (row_starts, row_sizes) = track_positions(&rows, row_gap, content_h, style.align_content);

    // §11.1 step 3: column contributions of orthogonal items at the rows
    // just sized; the columns are sized again once if they changed.
    let orthogonal_items = sub[COL].is_none()
        && g.items.iter().any(|it| {
            ctx.wm
                .as_ref()
                .and_then(|w| w.boundaries.get(&it.id))
                .is_some_and(|b| b.orthogonal())
        });
    let (col_starts, col_sizes) = if orthogonal_items {
        let again = column_contribs(
            ctx,
            &g.items,
            &g.explicit,
            g.offset,
            &cols,
            &|span| Some(area(&row_starts, &row_sizes, span).1),
            [row_gap, col_gap],
        );
        if again != col_contribs {
            let mut cols = build_tracks(&g, &style, COL, Some(content_w));
            size_tracks(
                &mut cols,
                &again,
                col_gap,
                Avail::Definite(content_w),
                stretch_cols,
            );
            for it in &mut g.items {
                it.laid = None;
            }
            track_positions(&cols, col_gap, content_w, style.justify_content)
        } else {
            (col_starts, col_sizes)
        }
    } else {
        (col_starts, col_sizes)
    };

    // ----- item layout and self-alignment (§10) -----
    let mut row_baselines: HashMap<usize, f32> = HashMap::new();
    let mut frag_children = Vec::with_capacity(g.items.len() + g.abspos.len());
    let mut pending = Vec::new();
    struct Placed {
        frag: BoxFragment,
        x: f32,
        y: f32,
        row: usize,
        baseline_aligned: bool,
        ascent: f32,
    }
    let mut placed: Vec<Placed> = Vec::with_capacity(g.items.len());
    for it in &mut g.items {
        let (ax, aw) = area(&col_starts, &col_sizes, it.span[COL]);
        let (ay, ah) = area(&row_starts, &row_sizes, it.span[ROW]);
        let hz = item_horizontal(ctx, it, &style, aw, Some(ah));
        let s = it.style.clone();
        let (mt, at) = margin_px(s.margin.top, aw);
        let (mb, ab) = margin_px(s.margin.bottom, aw);
        let align = resolve_self(
            self_alignment(s.align_self, style.align_items),
            &style,
            &s,
            false,
        );
        let justify = resolve_self(
            self_alignment(s.justify_self, style.justify_items),
            &style,
            &s,
            true,
        );
        let bp_iv = hz.border.vertical() + hz.padding.vertical();
        let replaced = it.replaced.is_some();
        let stretch_v = stretches(align, replaced)
            && matches!(s.height, Size::Auto)
            && !at
            && !ab
            && (!replaced || align.keyword == AlignKeyword::Stretch);
        let forced = if stretch_v {
            let min =
                sizing::specified_size(s.min_height, Some(ah), s.box_sizing, bp_iv, None, 0.0)
                    .unwrap_or(0.0);
            let max = sizing::specified_max(s.max_height, Some(ah), s.box_sizing, bp_iv, None, 0.0);
            Some(sizing::clamp(ah - mt - mb - bp_iv, min, max))
        } else {
            None
        };
        let icb = Cb {
            width: aw,
            height: Some(ah),
            rtl,
        };
        let sg = [
            subgrid_axis(
                ctx,
                it,
                ROW,
                &row_starts,
                &row_sizes,
                row_gap,
                &g.explicit,
                g.offset,
                (
                    mt + hz.border.top + hz.padding.top,
                    mb + hz.border.bottom + hz.padding.bottom,
                ),
            ),
            subgrid_axis(
                ctx,
                it,
                COL,
                &col_starts,
                &col_sizes,
                col_gap,
                &g.explicit,
                g.offset,
                aw_edges(&hz),
            ),
        ];
        let had = set_subgrid(ctx, it.id, sg);
        if had.is_some() || sg_any(ctx, it.id) {
            // Tracks changed since the measuring layout.
            it.laid = None;
        }
        lay_out_item(ctx, it, &hz, icb, forced);
        restore_subgrid(ctx, it.id, had);
        let Some(laid) = it.laid.take() else {
            continue;
        };
        let mut frag = laid.frag;
        let mut pend = laid.pending;
        let border_w = frag.rect.width;
        let border_h = frag.rect.height;
        // Horizontal: auto margins absorb free space, else justify-self.
        let (ml, al) = margin_px(s.margin.left, aw);
        let (mr, ar) = margin_px(s.margin.right, aw);
        let free_h = aw - border_w - ml - mr;
        let (ml_used, mr_used, x_off) = if al || ar {
            let f = free_h.max(0.0);
            match (al, ar) {
                (true, true) => (ml + f / 2.0, mr + f / 2.0, f / 2.0),
                (true, false) => (ml + f, mr, f),
                _ => (ml, mr + f, 0.0),
            }
        } else {
            let o = align_offset(justify, aw - ml - mr, border_w, rtl, true);
            (ml, mr, o)
        };
        let free_v = ah - border_h - mt - mb;
        let (mt_used, mb_used, y_off) = if at || ab {
            let f = free_v.max(0.0);
            match (at, ab) {
                (true, true) => (mt + f / 2.0, mb + f / 2.0, f / 2.0),
                (true, false) => (mt + f, mb, f),
                _ => (mt, mb + f, 0.0),
            }
        } else {
            (
                mt,
                mb,
                align_offset(align, ah - mt - mb, border_h, false, false),
            )
        };
        frag.margin = Edges::new(mt_used, mr_used, mb_used, ml_used);
        frag.is_grid_item = true;
        let lx = ax + ml + x_off;
        let x = if rtl { content_w - lx - border_w } else { lx };
        let y = ay + mt + y_off;
        let baseline_aligned = matches!(align.keyword, AlignKeyword::Baseline)
            && !at
            && !ab
            && it.span[ROW].1 == it.span[ROW].0 + 1;
        let ascent = first_baseline(&frag).unwrap_or(border_h) + mt;
        if baseline_aligned {
            let e = row_baselines.entry(it.span[ROW].0).or_insert(0.0);
            *e = e.max(ascent);
        }
        pending.push(std::mem::take(&mut pend));
        placed.push(Placed {
            frag,
            x: content_x + x,
            y: content_y + y,
            row: it.span[ROW].0,
            baseline_aligned,
            ascent,
        });
    }
    // Baseline alignment within rows (§10.6, first baselines).
    let mut container_baseline = None;
    let mut out_pending = Vec::new();
    let mut pend_iter = pending.into_iter();
    let first_row = g.items.iter().map(|it| it.span[ROW].0).min();
    for (k, mut p) in placed.into_iter().enumerate() {
        let mut y = p.y;
        if p.baseline_aligned
            && let Some(max) = row_baselines.get(&p.row)
        {
            y += max - p.ascent;
        }
        let (dx, dy) = block::relative_offset(
            &g.items[k].style,
            Cb {
                width: content_w,
                height: Some(content_h),
                rtl,
            },
        );
        p.frag.translate(p.x + dx, y + dy);
        if container_baseline.is_none() && Some(p.row) == first_row {
            container_baseline = first_baseline(&p.frag).map(|b| b + p.frag.rect.y);
        }
        if let Some(mut pend) = pend_iter.next() {
            offset_pending(&mut pend, p.frag.rect.x, p.frag.rect.y);
            out_pending.append(&mut pend);
        }
        frag_children.push(Fragment::Box(p.frag));
    }
    let mut pending = out_pending;

    let rect = Rect::new(0.0, 0.0, content_w + bp_h, content_h + bp_v);
    let mut frag = new_box_fragment(
        ctx,
        id,
        BoxFragmentKind::Block,
        rect,
        h,
        (margins.top, margins.bottom),
    );
    frag.children = frag_children.into();
    frag.baseline = container_baseline;
    frag.grid_tracks = Some(Arc::new(crate::fragment::GridTracks {
        rows: resolved_axis(&g, &style, ROW, &row_sizes, sub[ROW].is_some()),
        columns: resolved_axis(&g, &style, COL, &col_sizes, sub[COL].is_some()),
    }));

    // ----- absolutely positioned children (§9) -----
    // Whether the grid container is the containing block of an abspos
    // (`fixed`: fixed) box: positioned, or transformed (CSS Transforms 1 §2).
    // (The inner box of a writing-mode boundary: the boundary's.)
    let cb_style = match ctx.wm.as_ref().and_then(|w| w.outer_of.get(&id)) {
        Some(&outer) => ctx.tree.get(outer).style.clone(),
        None => style.clone(),
    };
    let transformed = crate::transform::is_transformed(&cb_style);
    let positioned_container = cb_style.position != Position::Static || transformed;
    let is_cb = |fixed: bool| {
        if fixed {
            transformed
        } else {
            positioned_container
        }
    };
    let n_rows = rows.len();
    let n_cols = cols.len();
    let padding_box = frag.padding_rect();
    let border_box = frag.rect;
    let abspos = std::mem::take(&mut g.abspos);
    let item_ids: Vec<BoxId> = g.items.iter().map(|it| it.id).collect();
    // The grid area given by an abspos box's placement properties, the
    // containing block when the grid container is (§9.1; `auto` lines are
    // the padding edges). Also for abspos descendants of grid items.
    let area_of = |ast: &ComputedValues| -> Rect {
        let gg = &ast.grid;
        let lines = [
            Lines {
                names: &g.explicit[ROW].names,
                n: g.explicit[ROW].tracks.len() as i32,
            },
            Lines {
                names: &g.explicit[COL].names,
                n: g.explicit[COL].tracks.len() as i32,
            },
        ];
        // Edges per axis: Some(track line index) or None (padding edge).
        // Lines outside the grid are `auto` (§9.1).
        let resolve = |axis: usize, s: &GridLine, e: &GridLine| -> (Option<usize>, Option<usize>) {
            let raw =
                |l: &GridLine, start: bool| Some(lines[axis].line(l, start)? + g.offset[axis]);
            let mut a0 = raw(s, true);
            let mut a1 = raw(e, false);
            if let (Some(x), None, GridLine::Span { count, .. }) = (a0, a1, e) {
                a1 = Some(x + *count as i32);
            }
            if let (None, Some(y), GridLine::Span { count, .. }) = (a0, a1, s) {
                a0 = Some(y - *count as i32);
            }
            match (a0, a1) {
                (Some(x), Some(y)) if x > y => (a0, a1) = (a1, a0),
                // The same line twice: the end line is dropped (§8.3.1).
                (Some(x), Some(y)) if x == y => a1 = None,
                _ => {}
            }
            let count = if axis == ROW { n_rows } else { n_cols } as i32;
            let inside = |v: Option<i32>| v.filter(|v| (0..=count).contains(v)).map(|v| v as usize);
            (inside(a0), inside(a1))
        };
        let (r0, r1) = resolve(ROW, &gg.row_start, &gg.row_end);
        let (c0, c1) = resolve(COL, &gg.column_start, &gg.column_end);
        let line_pos = |starts: &[f32], sizes: &[f32], l: usize, start: bool| -> f32 {
            if start {
                starts.get(l).copied().unwrap_or_else(|| {
                    l.checked_sub(1)
                        .and_then(|k| Some(starts.get(k)? + sizes.get(k)?))
                        .unwrap_or(0.0)
                })
            } else {
                l.checked_sub(1)
                    .and_then(|k| Some(starts.get(k)? + sizes.get(k)?))
                    .unwrap_or(0.0)
            }
        };
        let pl = padding_box.x - border_box.x;
        let pt = padding_box.y - border_box.y;
        let pr = pl + padding_box.width;
        let pb = pt + padding_box.height;
        let to_x = |v: f32| {
            if rtl {
                content_x + content_w - v
            } else {
                content_x + v
            }
        };
        let (mut x0, mut x1) = (
            c0.map_or(if rtl { pr } else { pl }, |l| {
                to_x(line_pos(&col_starts, &col_sizes, l, true))
            }),
            c1.map_or(if rtl { pl } else { pr }, |l| {
                to_x(line_pos(&col_starts, &col_sizes, l, false))
            }),
        );
        if x1 < x0 {
            std::mem::swap(&mut x0, &mut x1);
        }
        let y0 = r0.map_or(pt, |l| {
            content_y + line_pos(&row_starts, &row_sizes, l, true)
        });
        let y1 = r1.map_or(pb, |l| {
            content_y + line_pos(&row_starts, &row_sizes, l, false)
        });
        Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    };
    let slots = block::container_abspos_slots(ctx, id, &item_ids, &abspos);
    for (a, slot) in abspos.into_iter().zip(slots) {
        let fixed = ctx.tree.get(a).style.position == Position::Fixed;
        if is_cb(fixed) {
            let ast = ctx.tree.get(a).style.clone();
            let area_rect = area_of(&ast);
            let static_pos = Point::new(area_rect.x, area_rect.y);
            let align = static_align(&style, &ast, area_rect.width, area_rect.height);
            let env = crate::anchor::env(ctx, a, &frag);
            let (mut child, mut more) = positioned::layout_abspos_in(
                ctx,
                a,
                static_pos,
                false,
                Some(align),
                area_rect,
                rtl,
                env.as_ref(),
            );
            child.containing_block = Some(Box::new(area_rect));
            frag.children.push(Fragment::Box(child));
            pending.append(&mut more);
        } else {
            // The static-position rectangle is the content box (§9.2 /
            // CSS Align 3 §4.3).
            let ast = ctx.tree.get(a).style.clone();
            pending.push(PendingAbs {
                box_id: a,
                static_pos: Point::new(content_x, content_y),
                fixed,
                static_rtl: false,
                static_align: Some(static_align(&style, &ast, content_w, content_h)),
                slot,
                in_slot: false,
                crossed_clip: false,
                nested: false,
                confined: false,
            });
        }
    }
    // Abspos descendants of the items whose containing block is the grid
    // container: their grid area is the containing block too (§9.1).
    if positioned_container {
        let mut rest = Vec::with_capacity(pending.len());
        for p in std::mem::take(&mut pending) {
            if !is_cb(p.fixed) {
                rest.push(p);
                continue;
            }
            let ast = ctx.tree.get(p.box_id).style.clone();
            let area_rect = area_of(&ast);
            let env = crate::anchor::env(ctx, p.box_id, &frag);
            let (mut child, mut more) = positioned::layout_abspos_in(
                ctx,
                p.box_id,
                p.static_pos,
                p.static_rtl,
                p.static_align,
                area_rect,
                rtl,
                env.as_ref(),
            );
            child.in_slot = p.in_slot && !p.crossed_clip;
            child.containing_block = Some(Box::new(area_rect));
            frag.children.push(Fragment::Box(child));
            rest.append(&mut more);
        }
        pending = rest;
    }
    block::claim_abspos_slots(ctx, &mut frag, id, &mut pending);
    let pending = positioned::resolve_pending(ctx, &mut frag, pending);
    (frag, pending)
}

/// The used tracks of `axis` for the resolved values (CSS Grid 2 §7.2.6).
fn resolved_axis(
    g: &GridSetup,
    style: &ComputedValues,
    axis: usize,
    sizes: &[f32],
    subgridded: bool,
) -> crate::fragment::GridAxisTracks {
    let e = &g.explicit[axis];
    let declared = e.declared.as_ref().unwrap_or(&e.names);
    let off = g.offset[axis];
    let names = (0..=sizes.len())
        .map(|t| {
            let rel = t as i32 - off;
            if rel >= 0 && rel as usize <= e.tracks.len() {
                declared.get(rel as usize).cloned().unwrap_or_default()
            } else {
                Vec::new()
            }
        })
        .collect();
    let template = if axis == ROW {
        &style.grid.template_rows
    } else {
        &style.grid.template_columns
    };
    let subgrid = match template {
        GridTemplate::Subgrid(own) if subgridded => {
            let mut v = rustomium_style::computed::expand_subgrid_names(own, sizes.len() + 1);
            v.resize(sizes.len() + 1, Vec::new());
            Some(v)
        }
        _ => None,
    };
    crate::fragment::GridAxisTracks {
        sizes: sizes.to_vec(),
        names,
        subgrid,
    }
}

/// Inline-start and inline-end edges (margin + border + padding) of an item.
fn aw_edges(h: &Horizontal) -> (f32, f32) {
    (
        h.margin_left + h.border.left + h.padding.left,
        h.margin_right + h.border.right + h.padding.right,
    )
}

/// The parent tracks a subgridded item spans on `axis` (`None` when the
/// item is not a subgrid on that axis).
#[allow(clippy::too_many_arguments)]
fn subgrid_axis(
    ctx: &LayoutContext<'_>,
    it: &Item,
    axis: usize,
    starts: &[f32],
    sizes: &[f32],
    gap: f32,
    explicit: &[Explicit; 2],
    offset: [i32; 2],
    edges: (f32, f32),
) -> Option<std::rc::Rc<SubgridAxis>> {
    if ctx.tree.get(it.id).kind != BoxKind::Grid {
        return None;
    }
    let tpl = if axis == ROW {
        &it.style.grid.template_rows
    } else {
        &it.style.grid.template_columns
    };
    if !matches!(tpl, GridTemplate::Subgrid(_)) {
        return None;
    }
    let (a, b) = it.span[axis];
    let mut out: Vec<f32> = (a..b)
        .map(|t| sizes.get(t).copied().unwrap_or(0.0))
        .collect();
    let _ = starts;
    if let Some(f) = out.first_mut() {
        *f = (*f - edges.0).max(0.0);
    }
    if let Some(l) = out.last_mut() {
        *l = (*l - edges.1).max(0.0);
    }
    let off = offset[axis];
    let names = (a..=b)
        .map(|t| {
            let rel = t as i32 - off;
            if rel >= 0 {
                explicit[axis]
                    .names
                    .get(rel as usize)
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        })
        .collect();
    Some(std::rc::Rc::new(SubgridAxis {
        sizes: out,
        gap,
        names,
        measure: false,
    }))
}

type SubgridEntry = [Option<std::rc::Rc<SubgridAxis>>; 2];

fn set_subgrid(ctx: &mut LayoutContext<'_>, id: BoxId, sg: SubgridEntry) -> Option<SubgridEntry> {
    if sg.iter().all(Option::is_none) {
        return ctx.subgrid.remove(&id);
    }
    ctx.subgrid.insert(id, sg)
}

fn sg_any(ctx: &LayoutContext<'_>, id: BoxId) -> bool {
    ctx.subgrid.contains_key(&id)
}

fn restore_subgrid(ctx: &mut LayoutContext<'_>, id: BoxId, had: Option<SubgridEntry>) {
    match had {
        Some(h) => {
            ctx.subgrid.insert(id, h);
        }
        None => {
            ctx.subgrid.remove(&id);
        }
    }
}

/// Where an absolutely positioned child aligns in its static-position
/// rectangle: `justify-self` / `align-self` (`auto` takes the container's
/// `justify-items` / `align-items`; `normal`, `stretch` and `baseline` act
/// as `start`, `last baseline` as `end`, `self-*` follow the child),
/// CSS Align 3 §4.3; `safe` falls back to `start`.
fn static_align(container: &ComputedValues, s: &ComputedValues, w: f32, h: f32) -> StaticAlign {
    let rtl = container.direction == Direction::Rtl;
    let child_rtl = s.direction == Direction::Rtl;
    let justify = self_alignment(s.justify_self, container.justify_items);
    let align = self_alignment(s.align_self, container.align_items);
    let safe = |a: Alignment, start: f32| (a.overflow == OverflowPosition::Safe).then_some(start);
    StaticAlign {
        width: w,
        height: h,
        x: positioned::self_factor(justify, true, rtl, child_rtl),
        y: positioned::self_factor(align, false, false, false),
        safe_x: safe(justify, if rtl { 1.0 } else { 0.0 }),
        safe_y: safe(align, 0.0),
    }
}

/// [`layout_grid`] with a boxed result (keeps the dispatcher's frame small).
#[inline(never)]
pub(crate) fn layout_grid_boxed(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
    forced_definite: bool,
) -> Box<(BoxFragment, Vec<PendingAbs>)> {
    Box::new(layout_grid(ctx, id, h, cb, forced_height, forced_definite))
}

/// Content-box min/max-content inline sizes of the grid container `id`
/// (CSS Grid 2 §5.2): the sum of the column sizes after track sizing under
/// a min-content and a max-content constraint.
pub(crate) fn intrinsic_grid_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    let style = ctx.tree.get(id).style.clone();
    let gap = style
        .column_gap
        .map_or(0.0, |g| if g.px.is_finite() { g.px.max(0.0) } else { 0.0 });
    let max_w = match style.max_width {
        rustomium_style::computed::MaxSize::LengthPercentage(l) if !l.has_percentage() => {
            Some(l.px.max(0.0))
        }
        _ => None,
    };
    // Without a definite max size, a definite min size sets the number of
    // automatic repetitions (CSS Grid 2 §7.2.3.2).
    let min_w = match style.min_width {
        Size::LengthPercentage(l) if !l.has_percentage() => {
            let bp = if style.box_sizing == BoxSizing::BorderBox {
                // (Percentage padding resolves against an unknown width: 0.)
                let p = sizing::padding(&style, 0.0);
                sizing::border(&style).horizontal() + p.horizontal()
            } else {
                0.0
            };
            Some((l.px - bp).max(0.0)).filter(|v| *v > 0.0)
        }
        _ => None,
    };
    let g = setup(
        ctx,
        id,
        [None, None],
        [None, max_w],
        [None, min_w],
        [0.0, gap],
    );
    let mut result = [0.0f32; 2];
    for (k, avail) in [Avail::MinContent, Avail::MaxContent]
        .into_iter()
        .enumerate()
    {
        let mut cols = build_tracks(&g, &style, COL, None);
        let row_gap = style.row_gap.map_or(0.0, |g| {
            if g.has_percentage() {
                0.0
            } else {
                g.px.max(0.0)
            }
        });
        let rows = build_tracks(&g, &style, ROW, None);
        let contribs = column_contribs(
            ctx,
            &g.items,
            &g.explicit,
            g.offset,
            &cols,
            &|span| fixed_span(&rows, span, row_gap),
            [row_gap, gap],
        );
        size_tracks(&mut cols, &contribs, gap, avail, false);
        let open = cols.iter().filter(|t| !t.collapsed).count();
        result[k] = cols.iter().map(|t| t.base).sum::<f32>() + gap * open.saturating_sub(1) as f32;
    }
    IntrinsicSizes {
        min: result[0],
        max: result[1].max(result[0]),
    }
}
