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
    ComputedValues, GridAutoFlow, GridLine, GridTemplate, GridTemplateAreas, GridValues,
    LengthPercentage, NamedArea, RepeatCount, SubgridNames, TrackBreadth, TrackList,
    TrackListComponent, TrackRepeat, TrackSize,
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

/// An optional `<line-names>` (one bracketed list: two in a row are
/// invalid in a track list).
fn opt_line_names(input: &mut Input<'_>) -> Vec<Arc<str>> {
    line_names(input).unwrap_or_default()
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
        if let Some(r) = input.try_parse(track_repeat) {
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
        // <line-name-list> = [ <line-names> | <name-repeat> ]+
        let mut list = Vec::new();
        let mut auto = false;
        loop {
            if let Some(n) = line_names(input) {
                list.push(SubgridNames::Names(n));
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
                    if auto {
                        return None;
                    }
                    auto = true;
                    RepeatCount::AutoFill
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
                let mut ni = Input::new(&f.arguments[comma + 1..]);
                let mut group = Vec::new();
                while let Some(n) = line_names(&mut ni) {
                    group.push(n);
                }
                if group.is_empty() || !ni.is_exhausted() {
                    return None;
                }
                list.push(SubgridNames::Repeat(count, group));
                continue;
            }
            break;
        }
        return Some(GridTemplate::Subgrid(list));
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
        (_, false) => format!("{}px", num(crate::values::unzoom(l.px))),
        (false, true) => format!("{}%", num(l.fraction * 100.0)),
        (true, true) => format!(
            "calc({}% + {}px)",
            num(l.fraction * 100.0),
            num(crate::values::unzoom(l.px))
        ),
    }
}

/// Lengths of track sizes, serialized: specified ([`SpecifiedLP`]) or
/// computed ([`LengthPercentage`]).
pub trait LpCss {
    /// The serialization.
    fn css(&self) -> String;
}

impl LpCss for SpecifiedLP {
    fn css(&self) -> String {
        self.to_css()
    }
}

impl LpCss for LengthPercentage {
    fn css(&self) -> String {
        serialize_lp(*self)
    }
}

fn ident(s: &str) -> String {
    let mut out = String::new();
    rustomium_css_parser::serialize_identifier(s, &mut out);
    out
}

fn serialize_breadth<L: LpCss>(b: &TrackBreadth<L>) -> String {
    match b {
        TrackBreadth::Length(l) => l.css(),
        TrackBreadth::Flex(f) => format!("{}fr", crate::values::css_number(*f)),
        TrackBreadth::MinContent => "min-content".into(),
        TrackBreadth::MaxContent => "max-content".into(),
        TrackBreadth::Auto => "auto".into(),
    }
}

/// Serializes a track size.
pub fn serialize_track<L: LpCss>(t: &TrackSize<L>) -> String {
    match t {
        TrackSize::Breadth(b) => serialize_breadth(b),
        TrackSize::MinMax(a, b) => {
            format!("minmax({}, {})", serialize_breadth(a), serialize_breadth(b))
        }
        TrackSize::FitContent(l) => format!("fit-content({})", l.css()),
    }
}

/// `[a b]` (empty lists omitted unless `keep_empty`).
fn push_names(out: &mut Vec<String>, names: &[Arc<str>], keep_empty: bool) {
    if !names.is_empty() || keep_empty {
        let n: Vec<String> = names.iter().map(|n| ident(n)).collect();
        out.push(format!("[{}]", n.join(" ")));
    }
}

fn serialize_count(c: RepeatCount) -> String {
    match c {
        RepeatCount::Count(n) => n.to_string(),
        RepeatCount::AutoFill => "auto-fill".into(),
        RepeatCount::AutoFit => "auto-fit".into(),
    }
}

/// Serializes a subgrid's `subgrid <line-name-list>?`.
pub fn serialize_subgrid(list: &[SubgridNames]) -> String {
    let mut out = vec!["subgrid".to_owned()];
    for c in list {
        match c {
            SubgridNames::Names(n) => push_names(&mut out, n, true),
            SubgridNames::Repeat(count, g) => {
                let mut inner = Vec::new();
                for n in g {
                    push_names(&mut inner, n, true);
                }
                out.push(format!(
                    "repeat({}, {})",
                    serialize_count(*count),
                    inner.join(" ")
                ));
            }
        }
    }
    out.join(" ")
}

/// Serializes `grid-template-rows/columns` (specified or computed; the
/// resolved track sizes of `getComputedStyle` need layout).
pub fn serialize_template<L: LpCss>(t: &GridTemplate<L>) -> String {
    match t {
        GridTemplate::None => "none".into(),
        GridTemplate::Subgrid(list) => serialize_subgrid(list),
        GridTemplate::Tracks(list) => {
            let mut out = Vec::new();
            for (i, c) in list.components.iter().enumerate() {
                push_names(
                    &mut out,
                    list.line_names.get(i).map_or(&[], Vec::as_slice),
                    false,
                );
                match c {
                    TrackListComponent::Track(t) => out.push(serialize_track(t)),
                    TrackListComponent::Repeat(r) => {
                        let mut inner = Vec::new();
                        for (k, t) in r.tracks.iter().enumerate() {
                            push_names(
                                &mut inner,
                                r.line_names.get(k).map_or(&[], Vec::as_slice),
                                false,
                            );
                            inner.push(serialize_track(t));
                        }
                        if r.line_names.len() > r.tracks.len() {
                            push_names(
                                &mut inner,
                                r.line_names.last().map_or(&[], Vec::as_slice),
                                false,
                            );
                        }
                        out.push(format!(
                            "repeat({}, {})",
                            serialize_count(r.count),
                            inner.join(" ")
                        ));
                    }
                }
            }
            if list.line_names.len() > list.components.len() {
                push_names(
                    &mut out,
                    list.line_names.last().map_or(&[], Vec::as_slice),
                    false,
                );
            }
            out.join(" ")
        }
    }
}

/// Serializes a `<grid-line>`.
pub fn serialize_line(l: &GridLine) -> String {
    match l {
        GridLine::Auto => "auto".into(),
        GridLine::Ident(n) => ident(n),
        GridLine::Line { index, name } => match name {
            Some(n) => format!("{index} {}", ident(n)),
            None => index.to_string(),
        },
        GridLine::Span { count, name } => match (count, name) {
            (1, Some(n)) => format!("span {}", ident(n)),
            (c, Some(n)) => format!("span {c} {}", ident(n)),
            (c, None) => format!("span {c}"),
        },
    }
}

/// The name of each cell of `grid-template-areas` row `r` (`None`: null
/// cell).
fn area_cells(a: &GridTemplateAreas, r: u32) -> Vec<Option<&str>> {
    (0..a.columns)
        .map(|c| {
            a.areas
                .iter()
                .find(|x| {
                    (x.row_start..x.row_end).contains(&r)
                        && (x.column_start..x.column_end).contains(&c)
                })
                .map(|x| &*x.name)
        })
        .collect()
}

/// Row `r` of `grid-template-areas` as a string token.
fn area_row_string(a: &GridTemplateAreas, r: u32) -> String {
    let cells: Vec<&str> = area_cells(a, r)
        .into_iter()
        .map(|c| c.unwrap_or("."))
        .collect();
    let mut out = String::new();
    rustomium_css_parser::serialize_string(&cells.join(" "), &mut out);
    out
}

/// Serializes `grid-template-areas`.
pub fn serialize_areas(a: &GridTemplateAreas) -> String {
    if a.rows == 0 {
        return "none".into();
    }
    (0..a.rows)
        .map(|r| area_row_string(a, r))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Serializes `grid-auto-flow`.
pub fn serialize_auto_flow(f: GridAutoFlow) -> String {
    match (f.column, f.dense) {
        (false, false) => "row",
        (true, false) => "column",
        (false, true) => "dense",
        (true, true) => "column dense",
    }
    .into()
}

/// Serializes `grid-auto-rows` / `grid-auto-columns`.
pub fn serialize_auto_tracks<L: LpCss>(t: &[TrackSize<L>]) -> String {
    if t.is_empty() {
        return "auto".into();
    }
    t.iter().map(serialize_track).collect::<Vec<_>>().join(" ")
}

fn is_auto_tracks<L>(t: &[TrackSize<L>]) -> bool {
    matches!(t, [TrackSize::Breadth(TrackBreadth::Auto)]) || t.is_empty()
}

/// The values a grid shorthand is serialized from.
#[derive(Debug)]
pub struct GridView<'a, L> {
    /// `grid-template-rows`.
    pub rows: &'a GridTemplate<L>,
    /// `grid-template-columns`.
    pub columns: &'a GridTemplate<L>,
    /// `grid-template-areas`.
    pub areas: &'a GridTemplateAreas,
    /// `grid-auto-rows`.
    pub auto_rows: &'a [TrackSize<L>],
    /// `grid-auto-columns`.
    pub auto_columns: &'a [TrackSize<L>],
    /// `grid-auto-flow`.
    pub flow: GridAutoFlow,
}

/// `grid-template` from its longhands; `None` when they cannot be
/// expressed by it.
pub fn serialize_grid_template<L: LpCss>(v: &GridView<'_, L>) -> Option<String> {
    if v.areas.rows == 0 {
        if matches!(v.rows, GridTemplate::None) && matches!(v.columns, GridTemplate::None) {
            return Some("none".into());
        }
        return Some(format!(
            "{} / {}",
            serialize_template(v.rows),
            serialize_template(v.columns)
        ));
    }
    // [ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?
    let GridTemplate::Tracks(rows) = v.rows else {
        return None;
    };
    if rows.components.len() != v.areas.rows as usize {
        return None;
    }
    let mut out = Vec::new();
    for (i, c) in rows.components.iter().enumerate() {
        let TrackListComponent::Track(t) = c else {
            return None;
        };
        push_names(
            &mut out,
            rows.line_names.get(i).map_or(&[], Vec::as_slice),
            false,
        );
        out.push(area_row_string(v.areas, i as u32));
        if !matches!(t, TrackSize::Breadth(TrackBreadth::Auto)) {
            out.push(serialize_track(t));
        }
    }
    if rows.line_names.len() > rows.components.len() {
        push_names(
            &mut out,
            rows.line_names.last().map_or(&[], Vec::as_slice),
            false,
        );
    }
    let mut s = out.join(" ");
    match v.columns {
        GridTemplate::None => {}
        GridTemplate::Subgrid(_) => return None,
        GridTemplate::Tracks(list) => {
            if list
                .components
                .iter()
                .any(|c| matches!(c, TrackListComponent::Repeat(_)))
            {
                return None;
            }
            s.push_str(" / ");
            s.push_str(&serialize_template(v.columns));
        }
    }
    Some(s)
}

/// `grid` from its longhands; `None` when they cannot be expressed by it.
pub fn serialize_grid<L: LpCss>(v: &GridView<'_, L>) -> Option<String> {
    let auto_rows = is_auto_tracks(v.auto_rows);
    let auto_cols = is_auto_tracks(v.auto_columns);
    if auto_rows && auto_cols && v.flow == GridAutoFlow::default() {
        return serialize_grid_template(v);
    }
    if v.areas.rows != 0 {
        return None;
    }
    let flow_half = |dense: bool, tracks: &[TrackSize<L>], auto: bool| {
        let mut s = String::from("auto-flow");
        if dense {
            s.push_str(" dense");
        }
        if !auto {
            s.push(' ');
            s.push_str(&serialize_auto_tracks(tracks));
        }
        s
    };
    if !v.flow.column && matches!(v.rows, GridTemplate::None) && auto_cols {
        return Some(format!(
            "{} / {}",
            flow_half(v.flow.dense, v.auto_rows, auto_rows),
            serialize_template(v.columns)
        ));
    }
    if v.flow.column && matches!(v.columns, GridTemplate::None) && auto_rows {
        return Some(format!(
            "{} / {}",
            serialize_template(v.rows),
            flow_half(v.flow.dense, v.auto_columns, auto_cols)
        ));
    }
    None
}

/// Whether end line `end` may be omitted after start line `start`.
fn omissible(start: &GridLine, end: &GridLine) -> bool {
    match start {
        GridLine::Ident(_) => end == start,
        _ => *end == GridLine::Auto,
    }
}

/// `grid-row` / `grid-column` from their longhands.
pub fn serialize_row_or_column(start: &GridLine, end: &GridLine) -> String {
    if omissible(start, end) {
        serialize_line(start)
    } else {
        format!("{} / {}", serialize_line(start), serialize_line(end))
    }
}

/// `grid-area` from its longhands.
pub fn serialize_grid_area(
    row_start: &GridLine,
    column_start: &GridLine,
    row_end: &GridLine,
    column_end: &GridLine,
) -> String {
    let mut parts = vec![row_start, column_start, row_end, column_end];
    if omissible(column_start, column_end) {
        parts.pop();
        if omissible(row_start, row_end) {
            parts.pop();
            if omissible(row_start, column_start) {
                parts.pop();
            }
        }
    }
    parts
        .into_iter()
        .map(serialize_line)
        .collect::<Vec<_>>()
        .join(" / ")
}

/// The computed value of grid shorthand `name` (`getComputedStyle`).
pub fn serialize_computed_shorthand(name: &str, g: &GridValues) -> Option<String> {
    let view = GridView {
        rows: &g.template_rows,
        columns: &g.template_columns,
        areas: &g.template_areas,
        auto_rows: &g.auto_rows,
        auto_columns: &g.auto_columns,
        flow: g.auto_flow,
    };
    Some(match name {
        "grid-row" => serialize_row_or_column(&g.row_start, &g.row_end),
        "grid-column" => serialize_row_or_column(&g.column_start, &g.column_end),
        "grid-area" => {
            serialize_grid_area(&g.row_start, &g.column_start, &g.row_end, &g.column_end)
        }
        "grid-template" => serialize_grid_template(&view).unwrap_or_default(),
        "grid" => serialize_grid(&view).unwrap_or_default(),
        _ => return None,
    })
}

// ------------------------------------------------------------------ CSSOM

/// The grid longhands, in canonical order.
const GRID_LONGHANDS: [LonghandId; 10] = [
    L::GridTemplateRows,
    L::GridTemplateColumns,
    L::GridTemplateAreas,
    L::GridAutoRows,
    L::GridAutoColumns,
    L::GridAutoFlow,
    L::GridRowStart,
    L::GridColumnStart,
    L::GridRowEnd,
    L::GridColumnEnd,
];

/// The grid shorthands, those with more longhands first (CSSOM picks the
/// shorthand with the most longhands, §6.7.2).
const GRID_SHORTHANDS: [&str; 5] = [
    "grid",
    "grid-template",
    "grid-area",
    "grid-row",
    "grid-column",
];

/// The grid longhands set by property `name` (itself if a grid longhand);
/// `None` for other properties.
fn grid_longhands(name: &str) -> Option<&'static [LonghandId]> {
    Some(match name {
        "grid" => &GRID_LONGHANDS[..6],
        "grid-template" => &GRID_LONGHANDS[..3],
        "grid-area" => &GRID_LONGHANDS[6..],
        "grid-row" => &[L::GridRowStart, L::GridRowEnd],
        "grid-column" => &[L::GridColumnStart, L::GridColumnEnd],
        _ => {
            let i = GRID_LONGHANDS.iter().position(|l| l.name() == name)?;
            &GRID_LONGHANDS[i..=i]
        }
    })
}

/// Whether `name` is a grid longhand or shorthand.
pub fn is_grid_property(name: &str) -> bool {
    grid_longhands(name).is_some()
}

/// The value one grid longhand has in a declaration block.
#[derive(Debug, Clone, PartialEq)]
enum Spec {
    Value(GridValue),
    /// A CSS-wide keyword (lowercase).
    Keyword(String),
    /// A longhand written with `var()`: its text.
    Raw(String),
    /// A longhand of shorthand declaration `.0` written with `var()`
    /// (value `.1`): pending substitution.
    Pending(&'static str, String),
}

/// The grid longhands of a declaration block (`None`: not declared), with
/// their importance.
type State = [Option<(Spec, bool)>; 10];

fn index_of(id: LonghandId) -> usize {
    GRID_LONGHANDS.iter().position(|&l| l == id).unwrap_or(0)
}

fn shorthand_static(name: &str) -> &'static str {
    GRID_SHORTHANDS
        .iter()
        .find(|s| **s == name)
        .copied()
        .unwrap_or("grid")
}

/// The longhand values of declaration `name: value`; `None` when it does
/// not parse.
fn expand(name: &str, value: &str) -> Option<Vec<(LonghandId, Spec)>> {
    let lhs = grid_longhands(name)?;
    let parsed = rustomium_css_parser::parse_component_values(value).output;
    let values: &[ComponentValue] = {
        let mut v = parsed.as_slice();
        while let [first, rest @ ..] = v
            && first.is_whitespace()
        {
            v = rest;
        }
        while let [rest @ .., last] = v
            && last.is_whitespace()
        {
            v = rest;
        }
        v
    };
    if crate::input::contains_var(values) {
        let text = value.trim().to_owned();
        let single = LonghandId::from_name(name).is_some();
        return Some(
            lhs.iter()
                .map(|&l| {
                    (
                        l,
                        if single {
                            Spec::Raw(text.clone())
                        } else {
                            Spec::Pending(shorthand_static(name), text.clone())
                        },
                    )
                })
                .collect(),
        );
    }
    if let [ComponentValue::Token(Token::Ident(k), _)] = values
        && crate::properties::CssWide::from_ident(k).is_some()
    {
        let k = k.to_ascii_lowercase();
        return Some(lhs.iter().map(|&l| (l, Spec::Keyword(k.clone()))).collect());
    }
    let to_specs = |p: Parsed| -> Option<Vec<(LonghandId, Spec)>> {
        p.into_iter()
            .map(|(l, v)| match v {
                SpecifiedValue::Grid(g) => Some((l, Spec::Value(*g))),
                _ => None,
            })
            .collect()
    };
    match name {
        "grid" => to_specs(parse_grid(values)?),
        "grid-template" => to_specs(parse_grid_template(values)?),
        "grid-area" => to_specs(parse_area(values)?),
        "grid-row" => to_specs(parse_row_or_column(values, true)?),
        "grid-column" => to_specs(parse_row_or_column(values, false)?),
        _ => {
            let id = lhs[0];
            let mut i = Input::new(values);
            let v = parse_longhand(id, &mut i)?;
            Some(vec![(id, Spec::Value(v))])
        }
    }
}

/// The grid longhands set by declarations `decls` (name, value,
/// important), later ones winning.
fn state<'a>(decls: impl IntoIterator<Item = (&'a str, &'a str, bool)>) -> State {
    let mut st: State = Default::default();
    for (name, value, important) in decls {
        let Some(specs) = expand(name, value) else {
            continue;
        };
        for (l, spec) in specs {
            st[index_of(l)] = Some((spec, important));
        }
    }
    st
}

/// The specified-value serialization of grid longhand value `v`.
fn serialize_specified(v: &GridValue) -> String {
    match v {
        GridValue::Template(t) => serialize_template(t),
        GridValue::Areas(a) => serialize_areas(a),
        GridValue::AutoTracks(t) => serialize_auto_tracks(t),
        GridValue::AutoFlow(f) => serialize_auto_flow(*f),
        GridValue::Line(l) => serialize_line(l),
    }
}

fn serialize_spec(s: &Spec) -> String {
    match s {
        Spec::Value(v) => serialize_specified(v),
        Spec::Keyword(k) | Spec::Raw(k) => k.clone(),
        Spec::Pending(..) => String::new(),
    }
}

/// The value of shorthand `name` from the longhands of `st`, with their
/// importance; `None` when not all are declared or they cannot be
/// expressed by it.
fn serialize_shorthand_state(name: &str, st: &State) -> Option<(String, bool)> {
    let lhs = grid_longhands(name)?;
    let specs: Vec<&(Spec, bool)> = lhs
        .iter()
        .map(|&l| st[index_of(l)].as_ref())
        .collect::<Option<_>>()?;
    let important = specs[0].1;
    if specs.iter().any(|s| s.1 != important) {
        return None;
    }
    // CSS-wide keywords: all the same, or nothing.
    if let Spec::Keyword(k) = &specs[0].0 {
        return specs
            .iter()
            .all(|s| s.0 == specs[0].0)
            .then(|| (k.clone(), important));
    }
    if let Spec::Pending(sh, text) = &specs[0].0 {
        return (*sh == name && specs.iter().all(|s| s.0 == specs[0].0))
            .then(|| (text.clone(), important));
    }
    let vals: Vec<&GridValue> = specs
        .iter()
        .map(|s| match &s.0 {
            Spec::Value(v) => Some(v),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let line = |v: &GridValue| match v {
        GridValue::Line(l) => Some(l.clone()),
        _ => None,
    };
    let text = match name {
        "grid-row" | "grid-column" => serialize_row_or_column(&line(vals[0])?, &line(vals[1])?),
        "grid-area" => serialize_grid_area(
            &line(vals[0])?,
            &line(vals[1])?,
            &line(vals[2])?,
            &line(vals[3])?,
        ),
        _ => {
            let GridValue::Template(rows) = vals[0] else {
                return None;
            };
            let GridValue::Template(columns) = vals[1] else {
                return None;
            };
            let GridValue::Areas(areas) = vals[2] else {
                return None;
            };
            let auto = vec![TrackSize::Breadth(TrackBreadth::Auto)];
            let (auto_rows, auto_columns, flow) = if name == "grid" {
                let (GridValue::AutoTracks(r), GridValue::AutoTracks(c), GridValue::AutoFlow(f)) =
                    (vals[3], vals[4], vals[5])
                else {
                    return None;
                };
                (r.clone(), c.clone(), *f)
            } else {
                (auto.clone(), auto, GridAutoFlow::default())
            };
            let view = GridView {
                rows,
                columns,
                areas,
                auto_rows: &auto_rows,
                auto_columns: &auto_columns,
                flow,
            };
            if name == "grid" {
                serialize_grid(&view)?
            } else {
                serialize_grid_template(&view)?
            }
        }
    };
    Some((text, important))
}

/// The CSSOM value of grid property `name` (longhand or shorthand) in a
/// declaration block (`decls`: name, value, important, in order):
/// `None` when `name` is not a grid property, else the value and
/// priority (`None` inside: empty).
pub fn cssom_value<'a>(
    name: &str,
    decls: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
) -> Option<Option<(String, bool)>> {
    let lhs = grid_longhands(name)?;
    let st = state(decls.into_iter().filter(|d| is_grid_property(d.0)));
    if LonghandId::from_name(name).is_some() {
        return Some(
            st[index_of(lhs[0])]
                .as_ref()
                .map(|(s, imp)| (serialize_spec(s), *imp)),
        );
    }
    Some(serialize_shorthand_state(name, &st))
}

/// The canonical serialization of the grid declarations `decls` (in
/// order) in a declaration block: shorthands where all their longhands
/// are declared and expressible (CSSOM §6.7.2), the other longhands
/// alone. Declarations that do not parse are kept as they are.
pub fn serialize_declarations<'a>(
    decls: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
) -> Vec<(String, String, bool)> {
    let decls: Vec<_> = decls.into_iter().collect();
    // Unparsable declarations and `var()` leave the declarations alone.
    if decls.iter().any(|d| {
        expand(d.0, d.1).is_none_or(|e| {
            e.iter()
                .any(|x| matches!(x.1, Spec::Raw(_) | Spec::Pending(..)))
        })
    }) {
        return decls
            .into_iter()
            .map(|(n, v, i)| (n.to_owned(), v.to_owned(), i))
            .collect();
    }
    let st = state(decls.iter().copied());
    let mut done = [false; 10];
    let mut out = Vec::new();
    for sh in GRID_SHORTHANDS {
        let lhs = grid_longhands(sh).unwrap_or(&[]);
        if lhs.iter().any(|&l| done[index_of(l)]) {
            continue;
        }
        if let Some((v, imp)) = serialize_shorthand_state(sh, &st)
            && !v.is_empty()
        {
            out.push((sh.to_owned(), v, imp));
            for &l in lhs {
                done[index_of(l)] = true;
            }
        }
    }
    for (k, l) in GRID_LONGHANDS.iter().enumerate() {
        if done[k] {
            continue;
        }
        if let Some((s, imp)) = &st[k] {
            out.push((l.name().to_owned(), serialize_spec(s), *imp));
        }
    }
    out
}

/// What setting grid property `name` to `value` (`""`: removing it) does
/// to the grid declarations `decls` of a block.
#[derive(Debug)]
pub enum GridSet {
    /// The value is invalid: nothing changes.
    Ignore,
    /// Not handled here (`var()` involved): set as for other properties.
    Generic,
    /// The grid declarations of the block become these longhands.
    Decls(Vec<(String, String, bool)>),
}

/// Sets grid property `name` (CSSOM `setProperty` / `removeProperty`) in
/// a block whose grid declarations are `decls`: the result has longhand
/// declarations only, serialized.
pub fn cssom_set<'a>(
    decls: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
    name: &str,
    value: &str,
    important: bool,
) -> GridSet {
    let Some(lhs) = grid_longhands(name) else {
        return GridSet::Generic;
    };
    let decls: Vec<_> = decls.into_iter().collect();
    let has_var = |n: &str, v: &str| {
        expand(n, v).is_some_and(|e| {
            e.iter()
                .any(|x| matches!(x.1, Spec::Raw(_) | Spec::Pending(..)))
        })
    };
    if decls.iter().any(|d| has_var(d.0, d.1)) {
        return GridSet::Generic;
    }
    let mut st = state(decls.iter().copied());
    if value.is_empty() {
        for &l in lhs {
            st[index_of(l)] = None;
        }
    } else {
        if has_var(name, value) {
            return GridSet::Generic;
        }
        let Some(specs) = expand(name, value) else {
            return GridSet::Ignore;
        };
        for (l, s) in specs {
            st[index_of(l)] = Some((s, important));
        }
    }
    GridSet::Decls(
        GRID_LONGHANDS
            .iter()
            .zip(st.iter())
            .filter_map(|(l, s)| {
                let (s, imp) = s.as_ref()?;
                Some((l.name().to_owned(), serialize_spec(s), *imp))
            })
            .collect(),
    )
}
