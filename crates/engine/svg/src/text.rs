//! Basic SVG text: `text`, `tspan` and `a` content shaped with
//! `rustomium-text` (SVG 2 §11).
//!
//! Characters are collected with SVG 1.1 white-space handling
//! (`xml:space`), positioned with the `x`/`y`/`dx`/`dy` lists of the
//! innermost element that gives a value for each character, laid out
//! left to right in runs, adjusted to `textLength` (`lengthAdjust`
//! `spacing` or `spacingAndGlyphs`), aligned per text chunk with
//! `text-anchor`, and placed along a path inside `textPath` (`href` or
//! `path`, `startOffset`, `side`; each glyph rotated to the path's
//! direction at its middle). `dominant-baseline` shifts by font metrics.
//! Only fills are drawn.

use std::rc::Rc;

use rustomium_dom::{Namespace, NodeData, NodeId};
use rustomium_gfx::{Affine, Brush, Color, FillRule, Glyph, GlyphRun, Path, PathEl, Point, Rect};
use rustomium_style::computed::Display;
use rustomium_style::svg::{DominantBaseline, TextAnchor};
use rustomium_text::ShapedText;

use crate::geometry::{CharGeometry, TextGeometry};
use crate::paint::Painter;
use crate::parse::{self, Length};
use crate::render::{Renderer, State, Style};

/// Most characters laid out per text element.
const MAX_CHARS: usize = 20_000;

/// One character with its positioning.
struct Char {
    ch: char,
    style: usize,
    x: Option<f32>,
    y: Option<f32>,
    dx: f32,
    dy: f32,
    /// The `textPath` the character is on.
    path: Option<usize>,
    /// Inside an element with `textLength` (laid out on its own).
    adjusted: bool,
}

/// A laid-out run of characters with one style.
pub(crate) struct Run {
    style: usize,
    shaped: ShapedText,
    /// The run's start: for a run on a path, the distance along the path
    /// (x) and the offset from it (y).
    origin: Point,
    /// Advance (letter spacing included).
    advance: f32,
    /// Horizontal glyph scale (`lengthAdjust="spacingAndGlyphs"`).
    scale_x: f32,
    /// Index of the `textPath` the run is on.
    path: Option<usize>,
    /// First character of the run.
    first: usize,
}

/// A `textPath`: its path in the text's user space and start offset.
struct TextPath {
    measure: PathMeasure,
    start: f32,
}

/// A `textLength` adjustment over a range of characters.
struct LengthAdjust {
    /// The element with the attribute.
    of: NodeId,
    chars: std::ops::Range<usize>,
    length: f32,
    glyphs: bool,
}

/// Laid-out text: styles and runs.
pub(crate) struct Layout {
    styles: Vec<Style>,
    runs: Vec<Run>,
    paths: Vec<TextPath>,
    /// How far `dominant-baseline` moves the glyphs down.
    base_shift: f32,
    /// The characters laid out.
    chars: Vec<char>,
    /// The characters of each element of the text, in tree order.
    elements: Vec<(NodeId, std::ops::Range<usize>)>,
    /// The `textLength` adjustments.
    lengths: Vec<LengthAdjust>,
}

struct Collector<'r, 'a> {
    r: &'r mut Renderer<'a>,
    st: &'r State,
    chars: Vec<Char>,
    styles: Vec<Style>,
    preserve: bool,
    /// The last collected character was a (collapsible) space.
    last_space: bool,
    paths: Vec<TextPath>,
    path: Option<usize>,
    lengths: Vec<LengthAdjust>,
    elements: Vec<(NodeId, std::ops::Range<usize>)>,
}

/// Position lists of an element, resolved to user units.
struct Positions {
    x: Vec<f32>,
    y: Vec<f32>,
    dx: Vec<f32>,
    dy: Vec<f32>,
}

impl Collector<'_, '_> {
    fn positions(&self, node: NodeId, style: &Style) -> Positions {
        let e = self.r.dom.element(node);
        let fs = style.font_size();
        let list = |name: &str, horizontal: bool| -> Vec<f32> {
            e.and_then(|e| e.attribute_ns(None, name))
                .map(|v| {
                    parse::length_list(v, MAX_CHARS)
                        .into_iter()
                        .map(|l: Length| {
                            if horizontal {
                                self.st.len_x(l, fs)
                            } else {
                                self.st.len_y(l, fs)
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        Positions {
            x: list("x", true),
            y: list("y", false),
            dx: list("dx", true),
            dy: list("dy", false),
        }
    }

    /// The path of a `textPath` element in the text's user space.
    fn text_path(&mut self, node: NodeId, style: &Style) -> Option<TextPath> {
        let dom = self.r.dom;
        let e = dom.element(node)?;
        // `path` wins over `href` unless it gives no path.
        let inline = e
            .attribute_ns(None, "path")
            .map(crate::path::parse_path)
            .filter(|p| !p.is_empty());
        let (path, ratio) = if let Some(p) = inline {
            (p, 1.0)
        } else {
            let target = crate::render::href(e).and_then(|h| {
                self.r.lookup(
                    h,
                    &[
                        "path", "rect", "circle", "ellipse", "line", "polyline", "polygon",
                    ],
                )
            })?;
            if !self.r.enter(target) {
                return None;
            }
            let te = dom.element(target)?;
            let ts = self.r.style_for(target, None, false);
            let geom = self.r.geometry(te, &ts, self.st).map(|(g, _)| g);
            let local = self.r.local_transform(target, te, &ts, self.st);
            self.r.leave();
            let geom = geom?;
            let geom = if local == Affine::IDENTITY {
                geom
            } else {
                crate::path::transform_path(&geom, local)
            };
            let measure = PathMeasure::new(&geom);
            // `pathLength` scales distances along the path.
            // A `pathLength` of zero scales by infinity.
            let ratio = te
                .attribute_ns(None, "pathLength")
                .and_then(parse::number)
                .filter(|v| *v >= 0.0)
                .map_or(1.0, |pl| {
                    if pl == 0.0 {
                        f32::INFINITY
                    } else {
                        measure.length / pl
                    }
                });
            (geom, ratio)
        };
        let mut measure = PathMeasure::new(&path);
        if measure.length <= 0.0 {
            return None;
        }
        if e.attribute_ns(None, "side").map(str::trim) == Some("right") {
            measure.reverse();
        }
        let start = e
            .attribute_ns(None, "startOffset")
            .and_then(parse::length)
            .map_or(0.0, |l| match l.unit {
                parse::Unit::Percent => l.value / 100.0 * measure.length,
                _ => {
                    let v = l.resolve(0.0, style.font_size());
                    if v == 0.0 { 0.0 } else { v * ratio }
                }
            });
        Some(TextPath { measure, start })
    }

    fn element(&mut self, node: NodeId, style: Style, depth: usize) {
        if depth > 32 {
            return;
        }
        let is_path = self
            .r
            .dom
            .element(node)
            .is_some_and(|e| &*e.local_name == "textPath");
        let saved_path = self.path;
        if is_path {
            // `textPath` does not nest; an invalid path hides its content.
            if self.path.is_some() {
                return;
            }
            let Some(tp) = self.text_path(node, &style) else {
                return;
            };
            self.paths.push(tp);
            self.path = Some(self.paths.len() - 1);
        }
        let pos = self.positions(node, &style);
        let preserve_saved = self.preserve;
        if let Some(sp) = self
            .r
            .dom
            .element(node)
            .and_then(|e| e.attribute_ns(Some(&Namespace::Xml), "space"))
        {
            self.preserve = sp == "preserve";
        }
        let first = self.chars.len();
        let entry = self.elements.len();
        self.elements.push((node, first..first));
        let idx = self.styles.len();
        self.styles.push(style.clone());
        let dom = self.r.dom;
        for c in dom.children(node) {
            match dom.data(c) {
                NodeData::Text(t) => self.text(t, idx),
                NodeData::Element(e) => {
                    if e.namespace != Some(Namespace::Svg)
                        || !matches!(&*e.local_name, "tspan" | "a" | "textPath")
                    {
                        continue;
                    }
                    if !self.r.spend() {
                        continue;
                    }
                    let cs = self.r.style_for(c, Some(&style), self.st.instance);
                    if cs.cv.display == Display::None {
                        continue;
                    }
                    self.element(c, cs, depth + 1);
                }
                _ => {}
            }
        }
        self.elements[entry].1.end = self.chars.len();
        // `textLength` over this element's characters.
        let length = self.r.dom.element(node).and_then(|e| {
            let l = e.attribute_ns(None, "textLength").and_then(parse::length)?;
            let v = self.st.len_x(l, style.font_size());
            let glyphs =
                e.attribute_ns(None, "lengthAdjust").map(str::trim) == Some("spacingAndGlyphs");
            (v >= 0.0 && v.is_finite()).then_some((v, glyphs))
        });
        if let Some((length, glyphs)) = length
            && self.chars.len() > first
        {
            for c in &mut self.chars[first..] {
                c.adjusted = true;
            }
            self.lengths.push(LengthAdjust {
                of: node,
                chars: first..self.chars.len(),
                length,
                glyphs,
            });
        }
        self.path = saved_path;
        // Apply this element's position lists to its characters, unless an
        // inner element already gave a value.
        let mine = &mut self.chars[first..];
        for (i, ch) in mine.iter_mut().enumerate() {
            if ch.x.is_none() {
                ch.x = pos.x.get(i).copied();
            }
            if ch.y.is_none() {
                ch.y = pos.y.get(i).copied();
            }
            if let Some(d) = pos.dx.get(i) {
                ch.dx += d;
            }
            if let Some(d) = pos.dy.get(i) {
                ch.dy += d;
            }
        }
        self.preserve = preserve_saved;
    }

    fn text(&mut self, t: &str, style: usize) {
        for ch in t.chars() {
            if self.chars.len() >= MAX_CHARS {
                return;
            }
            let ch = match ch {
                '\n' | '\r' if !self.preserve => continue,
                '\n' | '\r' | '\t' => ' ',
                c => c,
            };
            if ch == ' ' && !self.preserve {
                if self.last_space || self.chars.is_empty() {
                    continue;
                }
                self.last_space = true;
            } else {
                self.last_space = false;
            }
            self.chars.push(Char {
                ch,
                style,
                x: None,
                y: None,
                dx: 0.0,
                dy: 0.0,
                path: self.path,
                adjusted: false,
            });
        }
    }
}

/// Lays out the text element `node`.
fn layout(r: &mut Renderer<'_>, node: NodeId, style: &Style, st: &State) -> Option<Layout> {
    let fonts = r.opts.fonts?;
    // How much the text element's user space is scaled in the SVG's
    // viewport (the geometric mean of the axes' scales).
    let scale = {
        let [a, b, c, d, ..] = st.ctm.0;
        let s = (a * d - b * c).abs().sqrt();
        if s.is_finite() && s > 0.0 {
            s as f32
        } else {
            1.0
        }
    };
    let mut c = Collector {
        r,
        st,
        chars: Vec::new(),
        styles: Vec::new(),
        preserve: false,
        last_space: false,
        paths: Vec::new(),
        path: None,
        lengths: Vec::new(),
        elements: Vec::new(),
    };
    c.element(node, style.clone(), 0);
    let Collector {
        mut chars,
        styles,
        preserve,
        paths,
        lengths,
        elements,
        ..
    } = c;
    if !preserve {
        // Trailing spaces are removed.
        while chars.last().is_some_and(|c| c.ch == ' ') {
            chars.pop();
        }
    }
    if chars.is_empty() {
        return None;
    }
    let mut fonts = fonts.try_borrow_mut().ok()?;
    // Split into runs at style changes and positioned characters.
    let mut runs: Vec<Run> = Vec::new();
    let mut chunks: Vec<(usize, TextAnchor)> = Vec::new();
    let (mut px, mut py) = (0.0f32, 0.0f32);
    let mut cur_path: Option<usize> = None;
    let mut i = 0;
    while i < chars.len() {
        let c0 = &chars[i];
        let mut j = i + 1;
        while j < chars.len() && !c0.adjusted {
            let c = &chars[j];
            if c.style != c0.style
                || c.x.is_some()
                || c.y.is_some()
                || c.dx != 0.0
                || c.dy != 0.0
                || c.path != c0.path
                || c.adjusted
            {
                break;
            }
            j += 1;
        }
        let mut new_chunk = false;
        if c0.path != cur_path {
            if c0.path.is_some() {
                // A text path starts a chunk at its start offset.
                px = 0.0;
                py = 0.0;
                new_chunk = true;
            } else if let Some(k) = cur_path {
                // After a text path, text continues where it ended.
                let tp = &paths[k];
                if let Some((p, _)) = tp.measure.at(tp.start + px) {
                    px = p.x;
                    py = p.y;
                }
            }
            cur_path = c0.path;
        }
        let absolute = c0.path.is_none() && (c0.x.is_some() || c0.y.is_some());
        if c0.path.is_none() {
            if let Some(x) = c0.x {
                px = x;
            }
            if let Some(y) = c0.y {
                py = y;
            }
        }
        px += c0.dx;
        py += c0.dy;
        if absolute || new_chunk || runs.is_empty() {
            chunks.push((runs.len(), styles[c0.style].svg.text_anchor));
        }
        let text: String = chars[i..j].iter().map(|c| c.ch).collect();
        let s = &styles[c0.style];
        let mut ts = rustomium_layout::text_style(&s.cv.font);
        ts.size = ts.size.clamp(0.0, 10_000.0);
        // (Automatic optical sizing follows the size the text is drawn
        // at in the SVG's viewport, as in Blink and Gecko, which lay out
        // SVG text with a font scaled by the transforms.)
        if ts.optical_sizing && scale != 1.0 {
            ts.optical_size = Some(ts.size * scale);
        }
        let shaped = fonts.shape(&text, &ts);
        let advance = shaped.width + s.cv.letter_spacing * text.chars().count() as f32;
        runs.push(Run {
            style: c0.style,
            shaped,
            origin: Point::new(px, py),
            advance,
            scale_x: 1.0,
            path: c0.path,
            first: i,
        });
        px += advance;
        i = j;
    }
    // `textLength` (SVG 2 §11.8.2, "resolve text length adjustments"):
    // inner elements first.
    for adj in lengths.iter() {
        let idx: Vec<usize> = (0..runs.len())
            .filter(|&k| adj.chars.contains(&runs[k].first))
            .collect();
        let Some(&last) = idx.last() else {
            continue;
        };
        let a = idx
            .iter()
            .map(|&k| runs[k].origin.x)
            .fold(f32::INFINITY, f32::min);
        let b = idx
            .iter()
            .map(|&k| runs[k].origin.x + runs[k].advance * runs[k].scale_x)
            .fold(f32::NEG_INFINITY, f32::max);
        if b.partial_cmp(&a) != Some(std::cmp::Ordering::Greater) {
            continue;
        }
        let delta = adj.length - (b - a);
        // Characters with an absolute `x` stay where it puts them.
        let pins: Vec<bool> = (0..runs.len())
            .map(|k| chars[runs[k].first].x.is_some() && runs[k].path.is_none())
            .collect();
        let pinned = |k: usize| pins[k];
        if adj.glyphs {
            let f = adj.length / (b - a);
            for &k in &idx {
                if !pinned(k) {
                    runs[k].origin.x = a + (runs[k].origin.x - a) * f;
                }
                runs[k].scale_x *= f;
            }
        } else {
            let n = idx.len();
            if n > 1 {
                let step = delta / (n - 1) as f32;
                for (m, &k) in idx.iter().enumerate() {
                    if !pinned(k) {
                        runs[k].origin.x += step * m as f32;
                    }
                }
            } else {
                continue;
            }
        }
        // Later characters of the chunk move along.
        let chunk_end = chunks
            .iter()
            .map(|c| c.0)
            .find(|&s| s > last)
            .unwrap_or(runs.len());
        for run in &mut runs[last + 1..chunk_end] {
            run.origin.x += delta;
        }
    }
    // Baseline alignment of the text element.
    let base_shift = {
        let ts = rustomium_layout::text_style(&style.cv.font);
        let m = fonts.metrics(&ts);
        match style.svg.dominant_baseline {
            DominantBaseline::Auto | DominantBaseline::Alphabetic => 0.0,
            DominantBaseline::Middle => m.x_height / 2.0,
            DominantBaseline::Central => (m.ascent - m.descent) / 2.0,
            DominantBaseline::Hanging => m.ascent * 0.8,
            DominantBaseline::Mathematical => m.ascent * 0.5,
            DominantBaseline::TextTop => m.ascent,
            DominantBaseline::TextBottom => -m.descent,
        }
    };
    // Anchor each chunk.
    for (k, &(start, anchor)) in chunks.iter().enumerate() {
        let end = chunks.get(k + 1).map_or(runs.len(), |c| c.0);
        if start >= end {
            continue;
        }
        let x0 = runs[start].origin.x;
        let x1 = runs[start..end]
            .iter()
            .map(|r| r.origin.x + r.advance * r.scale_x)
            .fold(x0, f32::max);
        let shift = match anchor {
            TextAnchor::Start => 0.0,
            TextAnchor::Middle => -(x1 - x0) / 2.0,
            TextAnchor::End => -(x1 - x0),
        };
        for run in &mut runs[start..end] {
            run.origin.x += shift;
        }
    }
    for run in &mut runs {
        run.origin.y += base_shift;
    }
    Some(Layout {
        styles,
        runs,
        paths,
        base_shift,
        chars: chars.iter().map(|c| c.ch).collect(),
        elements,
        lengths,
    })
}

/// The glyph runs of `run`, each with the transform to draw it with.
fn glyph_runs(layout: &Layout, run: &Run, brush: &Brush) -> Vec<(Affine, GlyphRun)> {
    let origin = Point::new(parse::sane(run.origin.x), parse::sane(run.origin.y));
    if let Some(k) = run.path {
        return path_glyphs(&layout.paths[k], run, origin, brush);
    }
    let t = if run.scale_x == 1.0 {
        Affine::IDENTITY
    } else {
        Affine::translate(origin.x, origin.y)
            * Affine::scale_non_uniform(run.scale_x, 1.0)
            * Affine::translate(-origin.x, -origin.y)
    };
    run.shaped
        .runs
        .iter()
        .filter(|r| !r.glyphs.is_empty())
        .map(|r| {
            (
                t,
                GlyphRun {
                    font: r.font.clone(),
                    size: r.size,
                    origin,
                    glyphs: r
                        .positioned_glyphs()
                        .map(|(id, x, y)| Glyph { id, x, y })
                        .collect(),
                    brush: brush.clone(),
                },
            )
        })
        .collect()
}

/// The glyphs of a run on a text path: each placed at the point of the
/// path at its middle, rotated to the path's direction there; glyphs
/// whose middle is off the path are not drawn (SVG 2 §11.8.3).
fn path_glyphs(tp: &TextPath, run: &Run, origin: Point, brush: &Brush) -> Vec<(Affine, GlyphRun)> {
    let mut out = Vec::new();
    // Advances: the distance to the next glyph (the run's end for the last).
    let mut all: Vec<(usize, u32, f32, f32)> = Vec::new();
    for (ri, r) in run.shaped.runs.iter().enumerate() {
        for (id, x, y) in r.positioned_glyphs() {
            all.push((ri, id, x, y));
        }
    }
    for (g, &(ri, id, x, y)) in all.iter().enumerate() {
        let next = all.get(g + 1).map_or(run.advance, |n| n.2);
        let adv = ((next - x) * run.scale_x).max(0.0);
        let at = tp.start + origin.x + x * run.scale_x;
        let Some((p, angle)) = tp.measure.at(at + adv / 2.0) else {
            continue;
        };
        let t = Affine::translate(p.x, p.y)
            * Affine::rotate(angle)
            * Affine::translate(-adv / 2.0, origin.y + y)
            * Affine::scale_non_uniform(run.scale_x, 1.0);
        let r = &run.shaped.runs[ri];
        out.push((
            t,
            GlyphRun {
                font: r.font.clone(),
                size: r.size,
                origin: Point::new(0.0, 0.0),
                glyphs: vec![Glyph { id, x: 0.0, y: 0.0 }],
                brush: brush.clone(),
            },
        ));
    }
    out
}

/// Draws glyph runs with their transforms.
fn emit(r: &mut Renderer<'_>, glyphs: Vec<(Affine, GlyphRun)>) {
    for (t, g) in glyphs {
        let pushed = t != Affine::IDENTITY;
        if pushed {
            r.list.push_transform(t);
        }
        r.list.glyph_run(g);
        if pushed {
            r.list.pop();
        }
    }
}

fn run_rect(layout: &Layout, run: &Run) -> Rect {
    if let Some(k) = run.path {
        let tp = &layout.paths[k];
        let mut b: Option<Rect> = None;
        let size = run.shaped.ascent.max(run.shaped.descent).max(1.0);
        for d in [0.0, run.advance * 0.5, run.advance] {
            if let Some((p, _)) = tp.measure.at(tp.start + run.origin.x + d) {
                b = crate::path::union(
                    b,
                    Some(Rect::new(p.x - size, p.y - size, p.x + size, p.y + size)),
                );
            }
        }
        return b.unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
    }
    Rect::new(
        run.origin.x,
        run.origin.y - run.shaped.ascent,
        run.origin.x + run.advance * run.scale_x,
        run.origin.y + run.shaped.descent,
    )
}

/// Distances along a flattened path.
pub(crate) struct PathMeasure {
    /// Line segments: start, end and the distance at the start.
    segs: Vec<(Point, Point, f32)>,
    pub(crate) length: f32,
}

impl PathMeasure {
    pub(crate) fn new(path: &Path) -> PathMeasure {
        let mut segs = Vec::new();
        let mut len = 0.0f32;
        let mut cur = Point::new(0.0, 0.0);
        let mut start = cur;
        let mut add = |a: Point, b: Point, segs: &mut Vec<(Point, Point, f32)>| {
            let d = ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt();
            if d > 0.0 && d.is_finite() {
                segs.push((a, b, len));
                len += d;
            }
        };
        for el in path.elements() {
            match *el {
                PathEl::MoveTo(p) => {
                    cur = p;
                    start = p;
                }
                PathEl::LineTo(p) => {
                    add(cur, p, &mut segs);
                    cur = p;
                }
                PathEl::QuadTo(c, p) => {
                    let n = 24;
                    let mut prev = cur;
                    for i in 1..=n {
                        let t = i as f32 / n as f32;
                        let u = 1.0 - t;
                        let q = Point::new(
                            u * u * cur.x + 2.0 * u * t * c.x + t * t * p.x,
                            u * u * cur.y + 2.0 * u * t * c.y + t * t * p.y,
                        );
                        add(prev, q, &mut segs);
                        prev = q;
                    }
                    cur = p;
                }
                PathEl::CurveTo(c1, c2, p) => {
                    let n = 32;
                    let mut prev = cur;
                    for i in 1..=n {
                        let t = i as f32 / n as f32;
                        let u = 1.0 - t;
                        let q = Point::new(
                            u * u * u * cur.x
                                + 3.0 * u * u * t * c1.x
                                + 3.0 * u * t * t * c2.x
                                + t * t * t * p.x,
                            u * u * u * cur.y
                                + 3.0 * u * u * t * c1.y
                                + 3.0 * u * t * t * c2.y
                                + t * t * t * p.y,
                        );
                        add(prev, q, &mut segs);
                        prev = q;
                    }
                    cur = p;
                }
                PathEl::Close => {
                    add(cur, start, &mut segs);
                    cur = start;
                }
            }
        }
        PathMeasure { segs, length: len }
    }

    /// The same path in the opposite direction.
    fn reverse(&mut self) {
        let total = self.length;
        self.segs = self
            .segs
            .iter()
            .rev()
            .map(|&(a, b, d)| {
                let l = ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt();
                (b, a, total - d - l)
            })
            .collect();
    }

    /// The point at distance `d` and the direction there (radians);
    /// `None` off the path.
    pub(crate) fn at(&self, d: f32) -> Option<(Point, f32)> {
        if !(d >= 0.0 && d <= self.length) || self.segs.is_empty() {
            return None;
        }
        let i = self.segs.partition_point(|s| s.2 <= d).saturating_sub(1);
        let (a, b, s0) = self.segs[i];
        let l = ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt();
        let t = if l > 0.0 {
            ((d - s0) / l).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some((
            Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t),
            (b.y - a.y).atan2(b.x - a.x),
        ))
    }
}

/// Renders a text element (fills only).
pub(crate) fn render_text(
    r: &mut Renderer<'_>,
    node: NodeId,
    style: &Style,
    st: &State,
    fold: f32,
) {
    let Some(layout) = layout(r, node, style, st) else {
        return;
    };
    let bbox = layout
        .runs
        .iter()
        .map(|run| run_rect(&layout, run))
        .reduce(|a, b| a.union(&b));
    if r.collect_boxes
        && let Some(b) = bbox
    {
        r.boxes
            .push((st.hit.unwrap_or(node), crate::path::map_rect(st.ctm, b)));
    }
    for run in &layout.runs {
        let s: &Style = &layout.styles[run.style];
        if !s.visible {
            continue;
        }
        let Some(p) = r.resolve_paint(&s.svg.fill, s.svg.fill_opacity * fold, s.color, st, bbox)
        else {
            continue;
        };
        match p {
            Painter::Brush(b) => {
                let b = r.convert(b, st);
                let glyphs = glyph_runs(&layout, run, &b);
                emit(r, glyphs);
            }
            other => {
                let area = run_rect(&layout, run);
                let glyphs = glyph_runs(&layout, run, &Brush::Solid(Color::BLACK));
                r.paint_through_mask(area, &other, st, |r| emit(r, glyphs));
            }
        }
    }
}

/// Renders a text element as opaque black glyphs (clip paths).
pub(crate) fn render_text_solid(
    r: &mut Renderer<'_>,
    node: NodeId,
    style: &Style,
    st: &State,
    _rule: FillRule,
) {
    let Some(layout) = layout(r, node, style, st) else {
        return;
    };
    let black = Brush::Solid(Color::BLACK);
    for run in &layout.runs {
        if !layout.styles[run.style].visible {
            continue;
        }
        let glyphs = glyph_runs(&layout, run, &black);
        emit(r, glyphs);
    }
}

/// The bounding box of a text element (line boxes of its runs).
pub(crate) fn text_bbox(
    r: &mut Renderer<'_>,
    node: NodeId,
    style: &Style,
    st: &State,
) -> Option<Rect> {
    let layout = layout(r, node, style, st)?;
    layout
        .runs
        .iter()
        .map(|run| run_rect(&layout, run))
        .reduce(|a, b| a.union(&b))
}

/// A character of a laid-out text element.
#[derive(Debug, Clone, Copy)]
struct Cell {
    /// Its place in the text.
    at: usize,
    /// Whether it is two UTF-16 code units.
    pair: bool,
    advance: f32,
    /// Where it is and its box, rotation applied; `None` past the end of
    /// its `<textPath>`.
    placed: Option<(CharGeometry, Rect)>,
}

/// The characters of an element of the text, once asked for.
#[derive(Debug)]
struct Part {
    node: NodeId,
    geometry: Rc<TextGeometry>,
    bbox: Option<Rect>,
}

/// Where the characters of a text element are, in its user space.
#[derive(Debug)]
struct Cells {
    text: NodeId,
    cells: Vec<Cell>,
    elements: Vec<(NodeId, std::ops::Range<usize>)>,
    /// The `textLength`s: the element, the length.
    lengths: Vec<(NodeId, f32)>,
    last: Option<Part>,
}

/// The characters of the text element asked about last: scripts ask for
/// one character, or one `<tspan>`, after the other. It is good for one
/// document as it is styled and laid out: empty it when that changes.
#[derive(Debug, Default)]
pub struct TextCache(Option<Cells>);

/// The characters of `part` (the text element `node` or an element in it)
/// and their bounding box, in the user space of `node`.
pub(crate) fn text_geometry(
    r: &mut Renderer<'_>,
    node: NodeId,
    style: &Style,
    st: &State,
    part: NodeId,
    cache: &mut TextCache,
) -> Option<(Rc<TextGeometry>, Option<Rect>)> {
    if cache.0.as_ref().is_none_or(|c| c.text != node) {
        cache.0 = layout(r, node, style, st).map(|l| cells(node, l));
    }
    match &mut cache.0 {
        Some(c) => c.part(part),
        None => Some((Rc::default(), None)),
    }
}

impl Cells {
    fn part(&mut self, node: NodeId) -> Option<(Rc<TextGeometry>, Option<Rect>)> {
        if let Some(p) = &self.last
            && p.node == node
        {
            return Some((p.geometry.clone(), p.bbox));
        }
        let range = self.elements.iter().find(|(n, _)| *n == node)?.1.clone();
        let from = self.cells.partition_point(|c| c.at < range.start);
        let to = self.cells.partition_point(|c| c.at < range.end).max(from);
        let mut out = TextGeometry::default();
        let mut bbox: Option<Rect> = None;
        for cell in &self.cells[from..to] {
            let c = if let Some((c, rect)) = cell.placed {
                bbox = crate::path::union(bbox, Some(rect));
                c
            } else {
                // Past the end of the path: it counts, but is nowhere.
                let at = out.chars.last().map_or(Point::ZERO, |c| c.end);
                CharGeometry {
                    start: at,
                    end: at,
                    extent: Rect::new(at.x, at.y, at.x, at.y),
                    rotation: 0.0,
                    advance: cell.advance,
                }
            };
            out.length += cell.advance;
            out.chars.push(c);
            if cell.pair {
                out.chars.push(CharGeometry { advance: 0.0, ..c });
            }
        }
        if let Some((_, length)) = self
            .lengths
            .iter()
            .find(|(n, _)| *n == node && !range.is_empty())
        {
            out.length = *length;
        }
        let geometry = Rc::new(out);
        self.last = Some(Part {
            node,
            geometry: geometry.clone(),
            bbox,
        });
        Some((geometry, bbox))
    }
}

fn cells(text: NodeId, layout: Layout) -> Cells {
    let mut out = Vec::with_capacity(layout.chars.len());
    for (k, run) in layout.runs.iter().enumerate() {
        let end = layout
            .runs
            .get(k + 1)
            .map_or(layout.chars.len(), |next| next.first);
        let spacing = layout.styles[run.style].cv.letter_spacing;
        let mut offset = 0;
        let ends = layout.chars[run.first..end].iter().map(|c| {
            offset += c.len_utf8();
            offset
        });
        let carets = run.shaped.carets(std::iter::once(0).chain(ends));
        for (i, at) in (run.first..end).enumerate() {
            let ch = layout.chars[at];
            let x0 = carets[i] + spacing * i as f32;
            let x1 = carets[i + 1] + spacing * (i + 1) as f32;
            let (left, right) = (x0.min(x1) * run.scale_x, x0.max(x1) * run.scale_x);
            let advance = right - left;
            // (Positions do not follow `dominant-baseline`, the glyphs do.)
            let y = run.origin.y - layout.base_shift;
            let extent = |x: f32, y: f32| {
                let y = y + layout.base_shift;
                Rect::new(
                    x,
                    y - run.shaped.ascent,
                    x + advance,
                    y + run.shaped.descent,
                )
            };
            let c = if let Some(tp) = run.path.map(|k| &layout.paths[k]) {
                let along = tp.start + run.origin.x + left;
                tp.measure.at(along + advance / 2.0).map(|(p, angle)| {
                    let (sin, cos) = angle.sin_cos();
                    let on_line = |d: f32, up: f32| {
                        Point::new(p.x + d * cos - up * sin, p.y + d * sin + up * cos)
                    };
                    let start = on_line(-advance / 2.0, y);
                    CharGeometry {
                        start,
                        end: on_line(advance / 2.0, y),
                        extent: extent(start.x, start.y),
                        rotation: angle.to_degrees(),
                        advance,
                    }
                })
            } else {
                let x = run.origin.x;
                Some(CharGeometry {
                    start: Point::new(x + x0 * run.scale_x, y),
                    end: Point::new(x + x1 * run.scale_x, y),
                    extent: extent(x + left, y),
                    rotation: 0.0,
                    advance,
                })
            };
            out.push(Cell {
                at,
                pair: ch.len_utf16() == 2,
                advance,
                placed: c.map(|c| {
                    let turned = if c.rotation == 0.0 {
                        c.extent
                    } else {
                        crate::path::map_rect(
                            Affine::translate(c.start.x, c.start.y)
                                * Affine::rotate(c.rotation.to_radians())
                                * Affine::translate(-c.start.x, -c.start.y),
                            c.extent,
                        )
                    };
                    (c, turned)
                }),
            });
        }
    }
    Cells {
        text,
        cells: out,
        elements: layout.elements,
        lengths: layout.lengths.iter().map(|l| (l.of, l.length)).collect(),
        last: None,
    }
}
