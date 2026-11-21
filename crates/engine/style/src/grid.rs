//! CSS Grid Layout 2 properties: specified values, parsing and computation.
//!
//! - track lists, `repeat()`, `minmax()`, `fit-content()`, line names:
//!   <https://www.w3.org/TR/css-grid-2/#track-sizing>
//! - `grid-template-areas`: <https://www.w3.org/TR/css-grid-2/#grid-template-areas-property>
//! - `grid-template` / `grid` shorthands:
//!   <https://www.w3.org/TR/css-grid-2/#explicit-grid-shorthand>,
//!   <https://www.w3.org/TR/css-grid-2/#grid-shorthand>
//! - `grid-auto-*`: <https://www.w3.org/TR/css-grid-2/#auto-tracks>
//! - placement (`grid-row-start` … `grid-area`):
//!   <https://www.w3.org/TR/css-grid-2/#line-placement>
//!
//! Specified values reuse the contract types of [`crate::computed`] with
//! [`SpecifiedLP`] lengths.

use std::sync::Arc;

use rustomium_css_parser::{BlockKind, ComponentValue, Token};

use crate::computed::{
    ComputedValues, GridAutoFlow, GridLine, GridTemplate, GridTemplateAreas, LengthPercentage,
    NamedArea, RepeatCount, TrackBreadth, TrackList, TrackListComponent, TrackRepeat, TrackSize,
};
use crate::input::{Input, split_commas};
use crate::properties::{LonghandId, SpecifiedValue};
use crate::values::{Context, SpecifiedLP, parse_integer, parse_non_negative_lp};

use LonghandId as L;

/// Largest `repeat()` count kept (larger counts are clamped; layout also
/// bounds the total number of tracks).
pub const MAX_REPEAT: u32 = 10_000;

/// A specified value of a grid longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum GridValue {
    /// `grid-template-rows` / `grid-template-columns`.
    Template(GridTemplate<SpecifiedLP>),
    /// `grid-template-areas`.
    Areas(Arc<GridTemplateAreas>),
    /// `grid-auto-rows` / `grid-auto-columns`.
    AutoTracks(Vec<TrackSize<SpecifiedLP>>),
    /// `grid-auto-flow`.
    AutoFlow(GridAutoFlow),
    /// `grid-row-start` etc.
    Line(GridLine),
}

/// Grid longhands parsed by this module.
pub(crate) fn is_grid_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::GridTemplateRows
            | L::GridTemplateColumns
            | L::GridTemplateAreas
            | L::GridAutoRows
            | L::GridAutoColumns
            | L::GridAutoFlow
            | L::GridRowStart
            | L::GridRowEnd
            | L::GridColumnStart
            | L::GridColumnEnd
    )
}

fn grid(v: GridValue) -> SpecifiedValue {
    SpecifiedValue::Grid(Box::new(v))
}

// ------------------------------------------------------------------ parsing

/// A `<custom-ident>` usable as a grid line name (not `span`, `auto` or a
/// CSS-wide keyword).
fn custom_ident(input: &mut Input<'_>) -> Option<Arc<str>> {
    input.try_parse(|i| {
        let id = i.ident()?;
        let lower = id.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "span"
                | "auto"
                | "initial"
                | "inherit"
                | "unset"
                | "revert"
                | "revert-layer"
                | "default"
        ) {
            return None;
        }
        Some(Arc::from(id))
    })
}

/// `<line-names> = '[' <custom-ident>* ']'`.
fn line_names(input: &mut Input<'_>) -> Option<Vec<Arc<str>>> {
    input.try_parse(|i| {
        let b = i.block()?;
        if b.kind != BlockKind::Square {
            return None;
        }
        let mut inner = Input::new(&b.contents);
        let mut names = Vec::new();
        while !inner.is_exhausted() {
            let n = custom_ident(&mut inner)?;
            // `[ span ]` etc. are invalid; plain identifiers only.
            names.push(n);
        }
        Some(names)
    })
}

/// Consecutive `<line-names>` blocks are merged (lenient).
fn opt_line_names(input: &mut Input<'_>) -> Vec<Arc<str>> {
    let mut out = Vec::new();
    while let Some(mut n) = line_names(input) {
        out.append(&mut n);
    }
    out
}

/// `<flex>`: a non-negative dimension in `fr`.
fn flex(input: &mut Input<'_>) -> Option<f32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _)
            if unit.eq_ignore_ascii_case("fr") && n.value >= 0.0 =>
        {
            Some(n.f32())
        }
        _ => None,
    })
}

/// `<track-breadth>` (with `flex_ok`) or `<inflexible-breadth>`.
fn breadth(input: &mut Input<'_>, flex_ok: bool) -> Option<TrackBreadth<SpecifiedLP>> {
    if flex_ok && let Some(f) = flex(input) {
        return Some(TrackBreadth::Flex(f));
    }
    if let Some(k) = input.try_parse(|i| {
        Some(match i.ident()?.to_ascii_lowercase().as_str() {
            "auto" => TrackBreadth::Auto,
            "min-content" => TrackBreadth::MinContent,
            "max-content" => TrackBreadth::MaxContent,
            _ => return None,
        })
    }) {
        return Some(k);
    }
    parse_non_negative_lp(input).map(TrackBreadth::Length)
}

/// `<track-size>`.
fn track_size(input: &mut Input<'_>) -> Option<TrackSize<SpecifiedLP>> {
    if let Some(f) = input.try_parse(|i| {
        i.function()
            .filter(|f| f.name.eq_ignore_ascii_case("minmax"))
    }) {
        let parts = split_commas(&f.arguments);
        let [a, b] = parts.as_slice() else {
            return None;
        };
        let mut ia = Input::new(a);
        let min = breadth(&mut ia, false)?;
        let mut ib = Input::new(b);
        let max = breadth(&mut ib, true)?;
        if !ia.is_exhausted() || !ib.is_exhausted() {
            return None;
        }
        return Some(TrackSize::MinMax(min, max));
    }
    if let Some(f) = input.try_parse(|i| {
        i.function()
            .filter(|f| f.name.eq_ignore_ascii_case("fit-content"))
    }) {
        let mut a = Input::new(&f.arguments);
        let lp = parse_non_negative_lp(&mut a)?;
        return a.is_exhausted().then_some(TrackSize::FitContent(lp));
    }
    breadth(input, true).map(TrackSize::Breadth)
}

/// Whether a track size is a `<fixed-size>` (usable with auto repetition).
fn is_fixed(t: &TrackSize<SpecifiedLP>) -> bool {
    let fixed = |b: &TrackBreadth<SpecifiedLP>| matches!(b, TrackBreadth::Length(_));
    match t {
        TrackSize::Breadth(b) => fixed(b),
        TrackSize::MinMax(a, b) => fixed(a) || (fixed(b) && !matches!(a, TrackBreadth::Flex(_))),
        TrackSize::FitContent(_) => false,
    }
}

/// `repeat( <count> , [ <line-names>? <track-size> ]+ <line-names>? )`.
fn track_repeat(input: &mut Input<'_>) -> Option<TrackRepeat<SpecifiedLP>> {
    let f = input.try_parse(|i| {
        i.function()
            .filter(|f| f.name.eq_ignore_ascii_case("repeat"))
    })?;
    let comma = f
        .arguments
        .iter()
        .position(|v| matches!(v.token(), Some(Token::Comma)))?;
    let mut ci = Input::new(&f.arguments[..comma]);
    let count = if ci.expect_ident("auto-fill") {
        RepeatCount::AutoFill
    } else if ci.expect_ident("auto-fit") {
        RepeatCount::AutoFit
    } else {
        let n = parse_integer(&mut ci)?;
        if n < 1 {
            return None;
        }
        RepeatCount::Count((n as u32).min(MAX_REPEAT))
    };
    if !ci.is_exhausted() {
        return None;
    }
    let mut ti = Input::new(&f.arguments[comma + 1..]);
    let mut tracks = Vec::new();
    let mut names = Vec::new();
    loop {
        names.push(opt_line_names(&mut ti));
        if ti.is_exhausted() {
            break;
        }
        tracks.push(track_size(&mut ti)?);
    }
    if tracks.is_empty() {
        return None;
    }
    if !matches!(count, RepeatCount::Count(_)) && !tracks.iter().all(is_fixed) {
        return None;
    }
    Some(TrackRepeat {
        count,
        tracks,
        line_names: names,
    })
}

/// `<track-list> | <auto-track-list>` (not `none`, not `subgrid`).
pub(crate) fn parse_track_list(input: &mut Input<'_>) -> Option<TrackList<SpecifiedLP>> {
    let mut components = Vec::new();
    let mut names = Vec::new();
    loop {
        names.push(opt_line_names(input));
        if input.is_exhausted() {
            break;
        }
        if let Some(r) = track_repeat(input) {
            components.push(TrackListComponent::Repeat(r));
            continue;
        }
        match input.try_parse(track_size) {
            Some(t) => components.push(TrackListComponent::Track(t)),
            None => break,
        }
    }
    if components.is_empty() {
        return None;
    }
    // At most one automatic repetition, and then only fixed sizes elsewhere.
    let autos = components
        .iter()
        .filter(|c| {
            matches!(c, TrackListComponent::Repeat(r) if !matches!(r.count, RepeatCount::Count(_)))
        })
        .count();
    if autos > 1 {
        return None;
    }
    if autos == 1 {
        let ok = components.iter().all(|c| match c {
            TrackListComponent::Track(t) => is_fixed(t),
            TrackListComponent::Repeat(r) => r.tracks.iter().all(is_fixed),
        });
        if !ok {
            return None;
        }
    }
    // A trailing name list may be missing when the loop broke early.
    while names.len() < components.len() + 1 {
        names.push(Vec::new());
    }
    Some(TrackList {
        components,
        line_names: names,
    })
}

/// `none | <track-list> | <auto-track-list> | subgrid <line-name-list>?`.
pub(crate) fn parse_template(input: &mut Input<'_>) -> Option<GridTemplate<SpecifiedLP>> {
    if input.expect_ident("none") {
        return Some(GridTemplate::None);
    }
    if input.expect_ident("subgrid") {
        let mut lists = Vec::new();
        loop {
            if let Some(n) = line_names(input) {
                lists.push(n);
                continue;
            }
            if let Some(f) = input.try_parse(|i| {
                i.function()
                    .filter(|f| f.name.eq_ignore_ascii_case("repeat"))
            }) {
                let comma = f
                    .arguments
                    .iter()
                    .position(|v| matches!(v.token(), Some(Token::Comma)))?;
                let mut ci = Input::new(&f.arguments[..comma]);
                let count = if ci.expect_ident("auto-fill") {
                    1
                } else {
                    let n = parse_integer(&mut ci)?;
                    if n < 1 {
                        return None;
                    }
                    (n as u32).min(MAX_REPEAT)
                };
                let mut ni = Input::new(&f.arguments[comma + 1..]);
                let mut group = Vec::new();
                while let Some(n) = line_names(&mut ni) {
                    group.push(n);
                }
                if group.is_empty() || !ni.is_exhausted() {
                    return None;
                }
                for _ in 0..count {
                    lists.extend(group.iter().cloned());
                }
                continue;
            }
            break;
        }
        return Some(GridTemplate::Subgrid(lists));
    }
    parse_track_list(input).map(GridTemplate::Tracks)
}

/// Parses one row string of `grid-template-areas` into cell names
/// (`None` = null cell). `None` overall for invalid strings.
///
/// <https://www.w3.org/TR/css-grid-2/#valdef-grid-template-areas-string>
fn area_row(s: &str) -> Option<Vec<Option<String>>> {
    let mut cells = Vec::new();
    let mut chars = s.chars().peekable();
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() {
            chars.next();
        } else if c == '.' {
            while chars.peek() == Some(&'.') {
                chars.next();
            }
            cells.push(None);
        } else if is_name(c) {
            let mut name = String::new();
            while let Some(&c) = chars.peek() {
                if !is_name(c) {
                    break;
                }
                name.push(c);
                chars.next();
            }
            cells.push(Some(name));
        } else {
            // A trash token makes the declaration invalid.
            return None;
        }
    }
    Some(cells)
}

/// Builds the named areas from row strings; `None` when rows have
/// different lengths or an area is not a rectangle.
pub(crate) fn build_areas(rows: &[&str]) -> Option<GridTemplateAreas> {
    let mut grid: Vec<Vec<Option<String>>> = Vec::new();
    for r in rows {
        let cells = area_row(r)?;
        if cells.is_empty() {
            return None;
        }
        if let Some(first) = grid.first()
            && first.len() != cells.len()
        {
            return None;
        }
        grid.push(cells);
    }
    let rows_n = grid.len();
    let cols_n = grid.first().map_or(0, Vec::len);
    let mut areas: Vec<NamedArea> = Vec::new();
    for (r, row) in grid.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let Some(name) = cell else { continue };
            if let Some(a) = areas.iter_mut().find(|a| &*a.name == name.as_str()) {
                // Grow the bounding box; verified as a rectangle below.
                a.row_end = a.row_end.max(r as u32 + 1);
                a.column_start = a.column_start.min(c as u32);
                a.column_end = a.column_end.max(c as u32 + 1);
            } else {
                areas.push(NamedArea {
                    name: Arc::from(name.as_str()),
                    row_start: r as u32,
                    row_end: r as u32 + 1,
                    column_start: c as u32,
                    column_end: c as u32 + 1,
                });
            }
        }
    }
    // Every cell inside an area's box must carry its name, and the counts
    // must match (no holes, no stray cells elsewhere).
    for a in &areas {
        let mut count = 0usize;
        for r in a.row_start..a.row_end {
            for c in a.column_start..a.column_end {
                if grid[r as usize][c as usize].as_deref() != Some(&*a.name) {
                    return None;
                }
            }
        }
        for row in &grid {
            count += row
                .iter()
                .filter(|c| c.as_deref() == Some(&*a.name))
                .count();
        }
        let expect = ((a.row_end - a.row_start) * (a.column_end - a.column_start)) as usize;
        if count != expect {
            return None;
        }
    }
    Some(GridTemplateAreas {
        rows: rows_n as u32,
        columns: cols_n as u32,
        areas,
    })
}

/// `none | <string>+`.
fn parse_areas(input: &mut Input<'_>) -> Option<GridTemplateAreas> {
    if input.expect_ident("none") {
        return Some(GridTemplateAreas::default());
    }
    let mut rows = Vec::new();
    while let Some(s) = input.string() {
        rows.push(s);
    }
    if rows.is_empty() {
        return None;
    }
    build_areas(&rows)
}

/// `<track-size>+` (`grid-auto-rows` / `grid-auto-columns`).
fn parse_auto_tracks(input: &mut Input<'_>) -> Option<Vec<TrackSize<SpecifiedLP>>> {
    let mut v = Vec::new();
    while let Some(t) = input.try_parse(track_size) {
        v.push(t);
    }
    (!v.is_empty()).then_some(v)
}

/// `[ row | column ] || dense`.
fn parse_auto_flow(input: &mut Input<'_>) -> Option<GridAutoFlow> {
    let mut dir = None;
    let mut dense = false;
    for _ in 0..2 {
        let Some(id) = input.try_parse(|i| i.ident().map(str::to_ascii_lowercase)) else {
            break;
        };
        match id.as_str() {
            "row" if dir.is_none() => dir = Some(false),
            "column" if dir.is_none() => dir = Some(true),
            "dense" if !dense => dense = true,
            _ => return None,
        }
    }
    if dir.is_none() && !dense {
        return None;
    }
    Some(GridAutoFlow {
        column: dir.unwrap_or(false),
        dense,
    })
}

/// `<grid-line>`.
///
/// <https://www.w3.org/TR/css-grid-2/#typedef-grid-row-start-grid-line>
pub(crate) fn parse_grid_line(input: &mut Input<'_>) -> Option<GridLine> {
    if input.expect_ident("auto") {
        return Some(GridLine::Auto);
    }
    let mut span = false;
    let mut int: Option<i32> = None;
    let mut name: Option<Arc<str>> = None;
    for _ in 0..3 {
        if !span && input.expect_ident("span") {
            span = true;
            continue;
        }
        if int.is_none()
            && let Some(n) = input.try_parse(parse_integer)
        {
            int = Some(n);
            continue;
        }
        if name.is_none()
            && let Some(n) = custom_ident(input)
        {
            name = Some(n);
            continue;
        }
        break;
    }
    if span {
        let count = match int {
            Some(n) if n <= 0 => return None,
            Some(n) => n as u32,
            None => 1,
        };
        if int.is_none() && name.is_none() {
            return None;
        }
        return Some(GridLine::Span {
            count: count.min(MAX_REPEAT),
            name,
        });
    }
    match (int, name) {
        (Some(0), _) => None,
        (Some(n), name) => Some(GridLine::Line {
            index: n.clamp(-(MAX_REPEAT as i32), MAX_REPEAT as i32),
            name,
        }),
        (None, Some(n)) => Some(GridLine::Ident(n)),
        (None, None) => None,
    }
}

/// Parses a complete grid longhand value.
pub(crate) fn parse_longhand(id: LonghandId, input: &mut Input<'_>) -> Option<GridValue> {
    let v = match id {
        L::GridTemplateRows | L::GridTemplateColumns => GridValue::Template(parse_template(input)?),
        L::GridTemplateAreas => GridValue::Areas(Arc::new(parse_areas(input)?)),
        L::GridAutoRows | L::GridAutoColumns => GridValue::AutoTracks(parse_auto_tracks(input)?),
        L::GridAutoFlow => GridValue::AutoFlow(parse_auto_flow(input)?),
        L::GridRowStart | L::GridRowEnd | L::GridColumnStart | L::GridColumnEnd => {
            GridValue::Line(parse_grid_line(input)?)
        }
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

type Parsed = Vec<(LonghandId, SpecifiedValue)>;

fn split_slash(values: &[ComponentValue]) -> Vec<&[ComponentValue]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, v) in values.iter().enumerate() {
        if v.is_delim('/') {
            out.push(&values[start..i]);
            start = i + 1;
        }
    }
    out.push(&values[start..]);
    out
}

fn line_value(l: GridLine) -> SpecifiedValue {
    grid(GridValue::Line(l))
}

/// The default for an omitted end line: the same `<custom-ident>`, else `auto`.
fn ident_or_auto(l: &GridLine) -> GridLine {
    match l {
        GridLine::Ident(n) => GridLine::Ident(n.clone()),
        _ => GridLine::Auto,
    }
}

fn parse_line_full(values: &[ComponentValue]) -> Option<GridLine> {
    let mut i = Input::new(values);
    let l = parse_grid_line(&mut i)?;
    i.is_exhausted().then_some(l)
}

/// `grid-row` / `grid-column`: `<grid-line> [ / <grid-line> ]?`.
pub(crate) fn parse_row_or_column(value: &[ComponentValue], row: bool) -> Option<Parsed> {
    let parts = split_slash(value);
    if parts.len() > 2 {
        return None;
    }
    let start = parse_line_full(parts[0])?;
    let end = match parts.get(1) {
        Some(p) => parse_line_full(p)?,
        None => ident_or_auto(&start),
    };
    let (s, e) = if row {
        (L::GridRowStart, L::GridRowEnd)
    } else {
        (L::GridColumnStart, L::GridColumnEnd)
    };
    Some(vec![(s, line_value(start)), (e, line_value(end))])
}

/// `grid-area`: `<grid-line> [ / <grid-line> ]{0,3}`.
pub(crate) fn parse_area(value: &[ComponentValue]) -> Option<Parsed> {
    let parts = split_slash(value);
    if parts.len() > 4 {
        return None;
    }
    let mut lines = Vec::new();
    for p in &parts {
        lines.push(parse_line_full(p)?);
    }
    let row_start = lines[0].clone();
    let column_start = lines
        .get(1)
        .cloned()
        .unwrap_or_else(|| ident_or_auto(&row_start));
    let row_end = lines
        .get(2)
        .cloned()
        .unwrap_or_else(|| ident_or_auto(&row_start));
    let column_end = lines
        .get(3)
        .cloned()
        .unwrap_or_else(|| ident_or_auto(&column_start));
    Some(vec![
        (L::GridRowStart, line_value(row_start)),
        (L::GridColumnStart, line_value(column_start)),
        (L::GridRowEnd, line_value(row_end)),
        (L::GridColumnEnd, line_value(column_end)),
    ])
}

fn template_values(
    rows: GridTemplate<SpecifiedLP>,
    columns: GridTemplate<SpecifiedLP>,
    areas: GridTemplateAreas,
) -> Parsed {
    vec![
        (L::GridTemplateRows, grid(GridValue::Template(rows))),
        (L::GridTemplateColumns, grid(GridValue::Template(columns))),
        (
            L::GridTemplateAreas,
            grid(GridValue::Areas(Arc::new(areas))),
        ),
    ]
}

/// `grid-template`.
///
/// <https://www.w3.org/TR/css-grid-2/#explicit-grid-shorthand>
pub(crate) fn parse_grid_template(value: &[ComponentValue]) -> Option<Parsed> {
    let mut i = Input::new(value);
    if i.expect_ident("none") && i.is_exhausted() {
        return Some(template_values(
            GridTemplate::None,
            GridTemplate::None,
            GridTemplateAreas::default(),
        ));
    }
    let parts = split_slash(value);
    if parts.len() > 2 {
        return None;
    }
    let has_string = parts[0]
        .iter()
        .any(|v| matches!(v.token(), Some(Token::String(_))));
    if !has_string {
        // <'grid-template-rows'> / <'grid-template-columns'>
        let [rows, cols] = parts.as_slice() else {
            return None;
        };
        let mut ri = Input::new(rows);
        let r = parse_template(&mut ri)?;
        let mut ci = Input::new(cols);
        let c = parse_template(&mut ci)?;
        if !ri.is_exhausted() || !ci.is_exhausted() {
            return None;
        }
        return Some(template_values(r, c, GridTemplateAreas::default()));
    }
    // [ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?
    let mut ri = Input::new(parts[0]);
    let mut strings: Vec<&str> = Vec::new();
    let mut components = Vec::new();
    let mut names: Vec<Vec<Arc<str>>> = vec![Vec::new()];
    while !ri.is_exhausted() {
        let mut before = opt_line_names(&mut ri);
        let last = names.last_mut()?;
        last.append(&mut before);
        let s = ri.string()?;
        strings.push(s);
        let t = ri
            .try_parse(track_size)
            .unwrap_or(TrackSize::Breadth(TrackBreadth::Auto));
        components.push(TrackListComponent::Track(t));
        names.push(opt_line_names(&mut ri));
    }
    let areas = build_areas(&strings)?;
    let columns = match parts.get(1) {
        Some(p) => {
            let mut ci = Input::new(p);
            let list = parse_track_list(&mut ci)?;
            // An explicit track list: no `repeat()` with auto counts.
            if list.components.iter().any(|c| {
                matches!(c, TrackListComponent::Repeat(r) if !matches!(r.count, RepeatCount::Count(_)))
            }) || !ci.is_exhausted()
            {
                return None;
            }
            GridTemplate::Tracks(list)
        }
        None => GridTemplate::None,
    };
    let rows = GridTemplate::Tracks(TrackList {
        components,
        line_names: names,
    });
    Some(template_values(rows, columns, areas))
}

/// `[ auto-flow && dense? ] <auto-tracks>?` half of the `grid` shorthand.
fn auto_flow_half(
    values: &[ComponentValue],
) -> Option<(bool, Option<Vec<TrackSize<SpecifiedLP>>>)> {
    let mut i = Input::new(values);
    let mut flow = false;
    let mut dense = false;
    for _ in 0..2 {
        if !flow && i.expect_ident("auto-flow") {
            flow = true;
        } else if !dense && i.expect_ident("dense") {
            dense = true;
        }
    }
    if !flow {
        return None;
    }
    let tracks = if i.is_exhausted() {
        None
    } else {
        Some(parse_auto_tracks(&mut i)?)
    };
    i.is_exhausted().then_some((dense, tracks))
}

/// `grid`.
///
/// <https://www.w3.org/TR/css-grid-2/#grid-shorthand>
pub(crate) fn parse_grid(value: &[ComponentValue]) -> Option<Parsed> {
    let auto = || vec![TrackSize::Breadth(TrackBreadth::Auto)];
    let reset_auto = |flow: GridAutoFlow,
                      rows: Vec<TrackSize<SpecifiedLP>>,
                      cols: Vec<TrackSize<SpecifiedLP>>| {
        vec![
            (L::GridAutoFlow, grid(GridValue::AutoFlow(flow))),
            (L::GridAutoRows, grid(GridValue::AutoTracks(rows))),
            (L::GridAutoColumns, grid(GridValue::AutoTracks(cols))),
        ]
    };
    if let Some(mut t) = parse_grid_template(value) {
        t.extend(reset_auto(GridAutoFlow::default(), auto(), auto()));
        return Some(t);
    }
    let parts = split_slash(value);
    let [left, right] = parts.as_slice() else {
        return None;
    };
    if let Some((dense, tracks)) = auto_flow_half(right) {
        // <'grid-template-rows'> / auto-flow dense? <'grid-auto-columns'>?
        let mut ri = Input::new(left);
        let rows = parse_template(&mut ri)?;
        if !ri.is_exhausted() {
            return None;
        }
        let mut out = template_values(rows, GridTemplate::None, GridTemplateAreas::default());
        out.extend(reset_auto(
            GridAutoFlow {
                column: true,
                dense,
            },
            auto(),
            tracks.unwrap_or_else(auto),
        ));
        return Some(out);
    }
    if let Some((dense, tracks)) = auto_flow_half(left) {
        let mut ci = Input::new(right);
        let cols = parse_template(&mut ci)?;
        if !ci.is_exhausted() {
            return None;
        }
        let mut out = template_values(GridTemplate::None, cols, GridTemplateAreas::default());
        out.extend(reset_auto(
            GridAutoFlow {
                column: false,
                dense,
            },
            tracks.unwrap_or_else(auto),
            auto(),
        ));
        return Some(out);
    }
    None
}

// ------------------------------------------------------------------ computation

fn compute_lp(l: &SpecifiedLP, ctx: &Context) -> LengthPercentage {
    let v = l.compute(ctx);
    LengthPercentage {
        px: v.px.clamp(-1.0e7, 1.0e7),
        fraction: v.fraction,
    }
}

fn compute_breadth(b: &TrackBreadth<SpecifiedLP>, ctx: &Context) -> TrackBreadth {
    match b {
        TrackBreadth::Length(l) => TrackBreadth::Length(compute_lp(l, ctx)),
        TrackBreadth::Flex(f) => TrackBreadth::Flex(*f),
        TrackBreadth::MinContent => TrackBreadth::MinContent,
        TrackBreadth::MaxContent => TrackBreadth::MaxContent,
        TrackBreadth::Auto => TrackBreadth::Auto,
    }
}

pub(crate) fn compute_track(t: &TrackSize<SpecifiedLP>, ctx: &Context) -> TrackSize {
    match t {
        TrackSize::Breadth(b) => TrackSize::Breadth(compute_breadth(b, ctx)),
        TrackSize::MinMax(a, b) => {
            TrackSize::MinMax(compute_breadth(a, ctx), compute_breadth(b, ctx))
        }
        TrackSize::FitContent(l) => TrackSize::FitContent(compute_lp(l, ctx)),
    }
}

fn compute_template(t: &GridTemplate<SpecifiedLP>, ctx: &Context) -> GridTemplate {
    match t {
        GridTemplate::None => GridTemplate::None,
        GridTemplate::Subgrid(n) => GridTemplate::Subgrid(n.clone()),
        GridTemplate::Tracks(list) => GridTemplate::Tracks(TrackList {
            components: list
                .components
                .iter()
                .map(|c| match c {
                    TrackListComponent::Track(t) => {
                        TrackListComponent::Track(compute_track(t, ctx))
                    }
                    TrackListComponent::Repeat(r) => TrackListComponent::Repeat(TrackRepeat {
                        count: r.count,
                        tracks: r.tracks.iter().map(|t| compute_track(t, ctx)).collect(),
                        line_names: r.line_names.clone(),
                    }),
                })
                .collect(),
            line_names: list.line_names.clone(),
        }),
    }
}

/// Applies a specified grid value of longhand `id`.
pub(crate) fn apply(id: LonghandId, v: &GridValue, ctx: &Context, cv: &mut ComputedValues) {
    let g = Arc::make_mut(&mut cv.grid);
    match (id, v) {
        (L::GridTemplateRows, GridValue::Template(t)) => g.template_rows = compute_template(t, ctx),
        (L::GridTemplateColumns, GridValue::Template(t)) => {
            g.template_columns = compute_template(t, ctx);
        }
        (L::GridTemplateAreas, GridValue::Areas(a)) => g.template_areas = a.clone(),
        (L::GridAutoRows, GridValue::AutoTracks(t)) => {
            g.auto_rows = t.iter().map(|t| compute_track(t, ctx)).collect();
        }
        (L::GridAutoColumns, GridValue::AutoTracks(t)) => {
            g.auto_columns = t.iter().map(|t| compute_track(t, ctx)).collect();
        }
        (L::GridAutoFlow, GridValue::AutoFlow(f)) => g.auto_flow = *f,
        (L::GridRowStart, GridValue::Line(l)) => g.row_start = l.clone(),
        (L::GridRowEnd, GridValue::Line(l)) => g.row_end = l.clone(),
        (L::GridColumnStart, GridValue::Line(l)) => g.column_start = l.clone(),
        (L::GridColumnEnd, GridValue::Line(l)) => g.column_end = l.clone(),
        _ => {}
    }
}

/// Copies grid longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_grid_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.grid, &dst.grid) {
        return true;
    }
    let s = &src.grid;
    let d = Arc::make_mut(&mut dst.grid);
    match id {
        L::GridTemplateRows => d.template_rows = s.template_rows.clone(),
        L::GridTemplateColumns => d.template_columns = s.template_columns.clone(),
        L::GridTemplateAreas => d.template_areas = s.template_areas.clone(),
        L::GridAutoRows => d.auto_rows = s.auto_rows.clone(),
        L::GridAutoColumns => d.auto_columns = s.auto_columns.clone(),
        L::GridAutoFlow => d.auto_flow = s.auto_flow,
        L::GridRowStart => d.row_start = s.row_start.clone(),
        L::GridRowEnd => d.row_end = s.row_end.clone(),
        L::GridColumnStart => d.column_start = s.column_start.clone(),
        _ => d.column_end = s.column_end.clone(),
    }
    true
}

// ------------------------------------------------------------------ serialization

fn num(v: f32) -> String {
    let r = (v * 1000.0).round() / 1000.0;
    let s = format!("{r}");
    if s == "-0" { "0".to_owned() } else { s }
}

fn serialize_lp(l: LengthPercentage) -> String {
    match (l.px != 0.0, l.fraction != 0.0) {
        (_, false) => format!("{}px", num(l.px)),
        (false, true) => format!("{}%", num(l.fraction * 100.0)),
        (true, true) => format!("calc({}% + {}px)", num(l.fraction * 100.0), num(l.px)),
    }
}

fn serialize_breadth(b: &TrackBreadth) -> String {
    match b {
        TrackBreadth::Length(l) => serialize_lp(*l),
        TrackBreadth::Flex(f) => format!("{}fr", num(*f)),
        TrackBreadth::MinContent => "min-content".into(),
        TrackBreadth::MaxContent => "max-content".into(),
        TrackBreadth::Auto => "auto".into(),
    }
}

/// Serializes a computed track size.
pub fn serialize_track(t: &TrackSize) -> String {
    match t {
        TrackSize::Breadth(b) => serialize_breadth(b),
        TrackSize::MinMax(a, b) => {
            format!("minmax({}, {})", serialize_breadth(a), serialize_breadth(b))
        }
        TrackSize::FitContent(l) => format!("fit-content({})", serialize_lp(*l)),
    }
}

fn push_names(out: &mut Vec<String>, names: &[Arc<str>]) {
    if !names.is_empty() {
        let n: Vec<&str> = names.iter().map(|n| &**n).collect();
        out.push(format!("[{}]", n.join(" ")));
    }
}

/// Serializes a computed `grid-template-rows/columns` value (as specified;
/// the resolved track sizes of `getComputedStyle` need layout).
pub fn serialize_template(t: &GridTemplate) -> String {
    match t {
        GridTemplate::None => "none".into(),
        GridTemplate::Subgrid(lists) => {
            let mut out = vec!["subgrid".to_owned()];
            for l in lists {
                let n: Vec<&str> = l.iter().map(|n| &**n).collect();
                out.push(format!("[{}]", n.join(" ")));
            }
            out.join(" ")
        }
        GridTemplate::Tracks(list) => {
            let mut out = Vec::new();
            for (i, c) in list.components.iter().enumerate() {
                push_names(&mut out, list.line_names.get(i).map_or(&[], Vec::as_slice));
                match c {
                    TrackListComponent::Track(t) => out.push(serialize_track(t)),
                    TrackListComponent::Repeat(r) => {
                        let count = match r.count {
                            RepeatCount::Count(n) => n.to_string(),
                            RepeatCount::AutoFill => "auto-fill".into(),
                            RepeatCount::AutoFit => "auto-fit".into(),
                        };
                        let mut inner = Vec::new();
                        for (k, t) in r.tracks.iter().enumerate() {
                            push_names(&mut inner, r.line_names.get(k).map_or(&[], Vec::as_slice));
                            inner.push(serialize_track(t));
                        }
                        push_names(&mut inner, r.line_names.last().map_or(&[], Vec::as_slice));
                        out.push(format!("repeat({count}, {})", inner.join(" ")));
                    }
                }
            }
            push_names(&mut out, list.line_names.last().map_or(&[], Vec::as_slice));
            out.join(" ")
        }
    }
}

/// Serializes a computed `<grid-line>`.
pub fn serialize_line(l: &GridLine) -> String {
    match l {
        GridLine::Auto => "auto".into(),
        GridLine::Ident(n) => n.to_string(),
        GridLine::Line { index, name } => match name {
            Some(n) => format!("{index} {n}"),
            None => index.to_string(),
        },
        GridLine::Span { count, name } => match (count, name) {
            (1, Some(n)) => format!("span {n}"),
            (c, Some(n)) => format!("span {c} {n}"),
            (c, None) => format!("span {c}"),
        },
    }
}

/// Serializes `grid-template-areas`.
pub fn serialize_areas(a: &GridTemplateAreas) -> String {
    if a.rows == 0 {
        return "none".into();
    }
    let mut rows = Vec::new();
    for r in 0..a.rows {
        let mut cells = Vec::new();
        for c in 0..a.columns {
            let name = a
                .areas
                .iter()
                .find(|x| {
                    (x.row_start..x.row_end).contains(&r)
                        && (x.column_start..x.column_end).contains(&c)
                })
                .map_or(".".to_owned(), |x| x.name.to_string());
            cells.push(name);
        }
        rows.push(format!("\"{}\"", cells.join(" ")));
    }
    rows.join(" ")
}
