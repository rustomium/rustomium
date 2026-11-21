//! Basic SVG text: `text`, `tspan` and `a` content shaped with
//! `rustomium-text` (SVG 2 §11).
//!
//! Characters are collected with SVG 1.1 white-space handling
//! (`xml:space`), positioned with the `x`/`y`/`dx`/`dy` lists of the
//! innermost element that gives a value for each character, laid out
//! left to right in runs, and aligned per text chunk with `text-anchor`.
//! `dominant-baseline` shifts by font metrics. Only fills are drawn.

use rustomium_dom::{Namespace, NodeData, NodeId};
use rustomium_gfx::{Brush, Color, FillRule, Glyph, GlyphRun, Point, Rect};
use rustomium_style::computed::Display;
use rustomium_style::svg::{DominantBaseline, TextAnchor};
use rustomium_text::ShapedText;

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
}

/// A laid-out run of characters with one style.
pub(crate) struct Run {
    style: usize,
    shaped: ShapedText,
    origin: Point,
}

/// Laid-out text: styles and runs.
pub(crate) struct Layout {
    styles: Vec<Style>,
    runs: Vec<Run>,
}

struct Collector<'r, 'a> {
    r: &'r mut Renderer<'a>,
    st: &'r State,
    chars: Vec<Char>,
    styles: Vec<Style>,
    preserve: bool,
    /// The last collected character was a (collapsible) space.
    last_space: bool,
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

    fn element(&mut self, node: NodeId, style: Style, depth: usize) {
        if depth > 32 {
            return;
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
            });
        }
    }
}

/// Lays out the text element `node`.
fn layout(r: &mut Renderer<'_>, node: NodeId, style: &Style, st: &State) -> Option<Layout> {
    let fonts = r.opts.fonts?;
    let mut c = Collector {
        r,
        st,
        chars: Vec::new(),
        styles: Vec::new(),
        preserve: false,
        last_space: false,
    };
    c.element(node, style.clone(), 0);
    let Collector {
        mut chars,
        styles,
        preserve,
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
    let mut i = 0;
    while i < chars.len() {
        let c0 = &chars[i];
        let mut j = i + 1;
        while j < chars.len() {
            let c = &chars[j];
            if c.style != c0.style || c.x.is_some() || c.y.is_some() || c.dx != 0.0 || c.dy != 0.0 {
                break;
            }
            j += 1;
        }
        let absolute = c0.x.is_some() || c0.y.is_some();
        if let Some(x) = c0.x {
            px = x;
        }
        if let Some(y) = c0.y {
            py = y;
        }
        px += c0.dx;
        py += c0.dy;
        if absolute || runs.is_empty() {
            chunks.push((runs.len(), styles[c0.style].svg.text_anchor));
        }
        let text: String = chars[i..j].iter().map(|c| c.ch).collect();
        let s = &styles[c0.style];
        let mut ts = rustomium_layout::text_style(&s.cv.font);
        ts.size = ts.size.clamp(0.0, 10_000.0);
        let shaped = fonts.shape(&text, &ts);
        let advance = shaped.width + s.cv.letter_spacing * text.chars().count() as f32;
        runs.push(Run {
            style: c0.style,
            shaped,
            origin: Point::new(px, py),
        });
        px += advance;
        i = j;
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
            .map(|r| r.origin.x + r.shaped.width)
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
    Some(Layout { styles, runs })
}

fn glyph_runs(run: &Run, brush: &Brush) -> Vec<GlyphRun> {
    run.shaped
        .runs
        .iter()
        .filter(|r| !r.glyphs.is_empty())
        .map(|r| GlyphRun {
            font: r.font.clone(),
            size: r.size,
            origin: Point::new(parse::sane(run.origin.x), parse::sane(run.origin.y)),
            glyphs: r
                .positioned_glyphs()
                .map(|(id, x, y)| Glyph { id, x, y })
                .collect(),
            brush: brush.clone(),
        })
        .collect()
}

fn run_rect(run: &Run) -> Rect {
    Rect::new(
        run.origin.x,
        run.origin.y - run.shaped.ascent,
        run.origin.x + run.shaped.width,
        run.origin.y + run.shaped.descent,
    )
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
    let bbox = layout.runs.iter().map(run_rect).reduce(|a, b| a.union(&b));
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
                for g in glyph_runs(run, &b) {
                    r.list.glyph_run(g);
                }
            }
            other => {
                let area = run_rect(run);
                let runs = glyph_runs(run, &Brush::Solid(Color::BLACK));
                r.paint_through_mask(area, &other, st, |r| {
                    for g in runs {
                        r.list.glyph_run(g);
                    }
                });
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
        for g in glyph_runs(run, &black) {
            r.list.glyph_run(g);
        }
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
    layout.runs.iter().map(run_rect).reduce(|a, b| a.union(&b))
}
