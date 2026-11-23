//! The immutable fragment tree produced by layout, with queries.
//!
//! Every fragment's `rect` is relative to the origin of its parent fragment
//! (the parent's border-box top-left corner; for children of a line, the
//! line's top-left corner). Absolutely positioned fragments are children of
//! their containing block's fragment; fixed-position ones and those whose
//! containing block is the initial containing block are children of the
//! root ([`BoxFragmentKind::Viewport`]) fragment. So tree ancestry always
//! follows the containing-block chain, which is what clipping needs.

use std::fmt::Write as _;
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_style::computed::{BorderStyle, ComputedValues, Overflow, Rgba, Visibility};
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
#[derive(Clone, Default)]
pub struct FragmentList(Arc<Vec<Fragment>>);

impl FragmentList {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether both lists are the same allocation.
    pub fn ptr_eq(a: &FragmentList, b: &FragmentList) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }
}

impl std::fmt::Debug for FragmentList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::ops::Deref for FragmentList {
    type Target = Vec<Fragment>;
    fn deref(&self) -> &Vec<Fragment> {
        &self.0
    }
}

impl std::ops::DerefMut for FragmentList {
    fn deref_mut(&mut self) -> &mut Vec<Fragment> {
        Arc::make_mut(&mut self.0)
    }
}

impl From<Vec<Fragment>> for FragmentList {
    fn from(v: Vec<Fragment>) -> Self {
        FragmentList(Arc::new(v))
    }
}

impl FromIterator<Fragment> for FragmentList {
    fn from_iter<I: IntoIterator<Item = Fragment>>(iter: I) -> Self {
        FragmentList(Arc::new(iter.into_iter().collect()))
    }
}

impl<'a> IntoIterator for &'a FragmentList {
    type Item = &'a Fragment;
    type IntoIter = std::slice::Iter<'a, Fragment>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a mut FragmentList {
    type Item = &'a mut Fragment;
    type IntoIter = std::slice::IterMut<'a, Fragment>;
    fn into_iter(self) -> Self::IntoIter {
        Arc::make_mut(&mut self.0).iter_mut()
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

    /// The deepest node whose fragment contains `point` (document coordinates).
    ///
    /// Children are searched in reverse tree order, so later (usually
    /// higher-painted) content wins; z-index ordering is approximated.
    /// Overflow clips are respected, `visibility: hidden` boxes are skipped.
    pub fn hit_test(&self, point: Point) -> Option<HitTestResult> {
        hit_box(&self.root, point, Point::ZERO)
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

fn hit_box(b: &BoxFragment, point: Point, origin: Point) -> Option<HitTestResult> {
    let abs = b.rect.translate(origin.x, origin.y);
    // Transformed boxes: test the point mapped back into the box's
    // untransformed space (a non-invertible transform is never hit).
    let point = match &b.transform {
        Some(m) => {
            let inv = transform::invert(&transform::around(m, abs.origin()))?;
            transform::apply(&inv, point)
        }
        None => point,
    };
    if b.clips_overflow() {
        let clip = b.padding_rect().translate(origin.x, origin.y);
        if !clip.contains(point) {
            // Children are clipped; only the border area can be hit.
            return (abs.contains(point)
                && b.style.visibility == Visibility::Visible
                && b.style.pointer_events != rustomium_style::ui::PointerEvents::None)
                .then_some(())
                .and_then(|()| {
                    b.node.map(|node| HitTestResult {
                        node,
                        pseudo: b.pseudo,
                    })
                });
        }
    }
    let child_origin = abs.origin();
    // Positioned children first (rough paint-order approximation), then the rest.
    for pass in 0..2 {
        for c in b.children.iter().rev() {
            let positioned =
                matches!(c, Fragment::Box(cb) if cb.is_positioned() || cb.transform.is_some());
            if (pass == 0) != positioned {
                continue;
            }
            if let Some(hit) = hit_fragment(c, point, child_origin) {
                return Some(match hit.node {
                    Some(node) => HitTestResult {
                        node,
                        pseudo: hit.pseudo,
                    },
                    None => match b.node {
                        Some(node) => HitTestResult {
                            node,
                            pseudo: b.pseudo,
                        },
                        None => continue,
                    },
                });
            }
        }
    }
    if b.kind != BoxFragmentKind::Viewport
        && abs.contains(point)
        && b.style.visibility == Visibility::Visible
        && b.style.pointer_events != rustomium_style::ui::PointerEvents::None
    {
        return b.node.map(|node| HitTestResult {
            node,
            pseudo: b.pseudo,
        });
    }
    None
}

struct RawHit {
    node: Option<NodeId>,
    pseudo: Option<PseudoElement>,
}

fn hit_fragment(f: &Fragment, point: Point, origin: Point) -> Option<RawHit> {
    match f {
        Fragment::Box(b) => {
            if let Some(h) = hit_box(b, point, origin) {
                return Some(RawHit {
                    node: Some(h.node),
                    pseudo: h.pseudo,
                });
            }
            // Anonymous boxes: report a hit without a node so the parent answers.
            let abs = b.rect.translate(origin.x, origin.y);
            (b.node.is_none()
                && abs.contains(point)
                && b.style.pointer_events != rustomium_style::ui::PointerEvents::None)
                .then_some(RawHit {
                    node: None,
                    pseudo: None,
                })
        }
        Fragment::Line(l) => {
            let abs = l.rect.translate(origin.x, origin.y);
            for c in l.children.iter().rev() {
                if let Some(h) = hit_fragment(c, point, abs.origin()) {
                    return Some(h);
                }
            }
            None
        }
        Fragment::Text(t) => {
            let abs = t.rect.translate(origin.x, origin.y);
            (abs.contains(point)
                && t.style.visibility == Visibility::Visible
                && t.style.pointer_events != rustomium_style::ui::PointerEvents::None)
                .then_some(RawHit {
                    node: t.node,
                    pseudo: t.pseudo,
                })
        }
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
