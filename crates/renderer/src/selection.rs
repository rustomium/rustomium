//! Engine-side text selection, carets, highlights and find in page.
//!
//! Maps between layout and DOM positions through the text fragments'
//! offset maps ([`rustomium_layout::TextOffsets`]): a document point
//! becomes a DOM boundary point (mouse selection, carets,
//! `caretPositionFromPoint`), and a DOM range becomes rectangles
//! (highlights, `Range.getClientRects`) or rendered text (copy). Find in
//! page searches the rendered text (so `display: none` content is skipped
//! and matches may span elements) case-insensitively.
//!
//! Highlights are painted by the paint crate's text hook
//! ([`rustomium_paint::WidgetPainter::text_highlights`]) through
//! [`HighlightPainter`], which wraps the form-control / frame painter.

use std::cmp::Ordering;
use std::collections::HashMap;

use rustomium_dom::{BoundaryPoint, Dom, NodeData, NodeId, RangeBounds};
use rustomium_gfx::{Color, DisplayList, Rect as GRect};
use rustomium_layout::{Fragment, FragmentTree, Point, Rect, TextFragment};
use rustomium_paint::{TextHighlight, WidgetPainter};
use rustomium_style::computed::ComputedValues;

/// Default selection colours (no `::selection` rule).
pub(crate) const SELECTION_BG: Color = Color::rgba(0xB4, 0xD5, 0xFE, 0xFF);
/// Find-in-page match.
pub(crate) const FIND_BG: Color = Color::rgba(0xFF, 0xEB, 0x3B, 0xFF);
/// The current find-in-page match.
pub(crate) const FIND_CURRENT_BG: Color = Color::rgba(0xFF, 0x96, 0x32, 0xFF);

/// A text fragment with its absolute rectangle.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextBox<'a> {
    pub(crate) node: NodeId,
    pub(crate) abs: Rect,
    pub(crate) frag: &'a TextFragment,
}

/// Text fragments of DOM text nodes, in fragment-tree (tree) order.
pub(crate) fn text_boxes(tree: &FragmentTree) -> Vec<TextBox<'_>> {
    let mut out = Vec::new();
    let mut stack: Vec<(&Fragment, Point)> = tree
        .root
        .children
        .iter()
        .rev()
        .map(|c| (c, Point::ZERO))
        .collect();
    while let Some((f, origin)) = stack.pop() {
        let abs = f.rect().translate(origin.x, origin.y);
        if let Fragment::Text(t) = f {
            if let Some(node) = t.node
                && t.pseudo.is_none()
                && !t.offsets.stops.is_empty()
            {
                out.push(TextBox { node, abs, frag: t });
            }
            continue;
        }
        for c in f.children().iter().rev() {
            stack.push((c, abs.origin()));
        }
    }
    out
}

fn data(dom: &Dom, n: NodeId) -> &str {
    match dom.try_data(n) {
        Some(NodeData::Text(t)) => t,
        _ => "",
    }
}

/// The DOM point of byte `t` of a text box.
fn point_of(dom: &Dom, b: &TextBox<'_>, t: usize) -> BoundaryPoint {
    let s = data(dom, b.node);
    let byte = b.frag.offsets.data_offset(t).min(s.len());
    BoundaryPoint::new(b.node, rustomium_dom::byte_to_utf16(s, byte))
}

/// The DOM boundary point nearest to a document point: inside the text
/// under the point, else the nearest text of the hit element (or of the
/// whole document).
pub(crate) fn caret_position(
    tree: &FragmentTree,
    dom: &Dom,
    hit: Option<NodeId>,
    x: f32,
    y: f32,
) -> Option<BoundaryPoint> {
    let boxes = text_boxes(tree);
    let in_scope = |b: &&TextBox<'_>| match hit {
        Some(h) if dom.contains(h) && dom.contains(b.node) => {
            b.node == h || dom.is_inclusive_ancestor(h, b.node)
        }
        _ => true,
    };
    let mut candidates: Vec<&TextBox<'_>> = boxes.iter().filter(in_scope).collect();
    if candidates.is_empty() {
        if let Some(h) = hit.filter(|&h| dom.contains(h) && dom.element(h).is_some()) {
            // An element without text: before or after it.
            if let Some(p) = dom.parent(h) {
                let r = tree.bounding_box(h);
                let after = r.is_some_and(|r| x > r.x + r.width / 2.0);
                let i = dom.index(h) as u32 + u32::from(after);
                return Some(BoundaryPoint::new(p, i));
            }
        }
        candidates = boxes.iter().collect();
    }
    let dist = |b: &TextBox<'_>| {
        let r = b.abs;
        let dy = if y < r.y {
            r.y - y
        } else if y > r.y + r.height {
            y - (r.y + r.height)
        } else {
            0.0
        };
        let dx = if x < r.x {
            r.x - x
        } else if x > r.x + r.width {
            x - (r.x + r.width)
        } else {
            0.0
        };
        (dy, dx)
    };
    let best = candidates.into_iter().min_by(|a, b| {
        let (ay, ax) = dist(a);
        let (by, bx) = dist(b);
        ay.total_cmp(&by).then(ax.total_cmp(&bx))
    })?;
    let t = best.frag.offsets.offset_at_x(x - best.abs.x);
    Some(point_of(dom, best, t))
}

/// The selected byte range `[s, e)` of text node `n`'s data, if any.
fn selected_bytes(dom: &Dom, b: &RangeBounds, n: NodeId) -> Option<(usize, usize)> {
    if !dom.contains(b.start.node) || !dom.contains(b.end.node) || b.is_collapsed() {
        return None;
    }
    if dom.root(n) != dom.root(b.start.node) {
        return None;
    }
    let s = data(dom, n);
    let len16 = rustomium_dom::utf16_len(s);
    if dom.compare_points(BoundaryPoint::new(n, 0), b.end) != Ordering::Less
        || dom.compare_points(BoundaryPoint::new(n, len16), b.start) != Ordering::Greater
    {
        return None;
    }
    let start = if n == b.start.node {
        rustomium_dom::utf16_to_byte(s, b.start.offset)
    } else {
        0
    };
    let end = if n == b.end.node {
        rustomium_dom::utf16_to_byte(s, b.end.offset)
    } else {
        s.len()
    };
    (end > start).then_some((start, end))
}

/// The next node after `n` in tree order, skipping `n`'s descendants.
fn next_skipping_children(dom: &Dom, mut n: NodeId) -> Option<NodeId> {
    loop {
        if let Some(s) = dom.next_sibling(n) {
            return Some(s);
        }
        n = dom.parent(n)?;
    }
}

/// The selected byte ranges of the text nodes in range `b` (by text
/// node). Visits only the nodes inside the range, so the cost is linear in
/// the size of the range, not of the document.
pub(crate) fn selected_texts(dom: &Dom, b: &RangeBounds) -> HashMap<NodeId, (usize, usize)> {
    let mut out = HashMap::new();
    if !dom.contains(b.start.node) || !dom.contains(b.end.node) || b.is_collapsed() {
        return out;
    }
    // The first node in tree order at or after the start point.
    let first = if matches!(dom.data(b.start.node), NodeData::Text(_)) {
        Some(b.start.node)
    } else {
        match dom.children(b.start.node).nth(b.start.offset as usize) {
            Some(c) => Some(c),
            None => next_skipping_children(dom, b.start.node),
        }
    };
    let mut cur = first;
    while let Some(n) = cur {
        if dom.compare_points(BoundaryPoint::new(n, 0), b.end) != Ordering::Less {
            break;
        }
        if matches!(dom.data(n), NodeData::Text(_))
            && let Some(r) = selected_bytes(dom, b, n)
        {
            out.insert(n, r);
        }
        cur = dom
            .first_child(n)
            .or_else(|| next_skipping_children(dom, n));
    }
    out
}

/// The part `[x0, x1)` (fragment-relative) of a text box covering data
/// bytes `[s, e)`.
fn span_x(b: &TextBox<'_>, s: usize, e: usize) -> Option<(f32, f32)> {
    let (d0, d1) = b.frag.offsets.data_range();
    if e <= d0 || s >= d1 {
        return None;
    }
    let ts = b.frag.offsets.text_offset(s.max(d0)).unwrap_or(0);
    let te = b
        .frag
        .offsets
        .text_offset(e.min(d1))
        .unwrap_or(b.frag.text.len());
    let (x0, x1) = (b.frag.offsets.caret_x(ts), b.frag.offsets.caret_x(te));
    let (x0, x1) = (x0.min(x1), x0.max(x1));
    (x1 > x0).then_some((x0, x1))
}

/// Rectangles (document coordinates) of the rendered text in a range;
/// elements fully inside contribute their border boxes when they have no
/// text (images).
pub(crate) fn range_rects(tree: &FragmentTree, dom: &Dom, b: &RangeBounds) -> Vec<Rect> {
    let mut out = Vec::new();
    if b.is_collapsed() {
        if let Some(r) = caret_rect(tree, dom, b.start) {
            out.push(Rect::new(r.x, r.y, 0.0, r.height));
        }
        return out;
    }
    let selected = selected_texts(dom, b);
    if selected.is_empty() {
        return out;
    }
    for tb in text_boxes(tree) {
        if let Some(&(s, e)) = selected.get(&tb.node)
            && let Some((x0, x1)) = span_x(&tb, s, e)
        {
            out.push(Rect::new(tb.abs.x + x0, tb.abs.y, x1 - x0, tb.abs.height));
        }
    }
    out
}

/// The caret rectangle (1px wide) at a DOM point.
pub(crate) fn caret_rect(tree: &FragmentTree, dom: &Dom, p: BoundaryPoint) -> Option<Rect> {
    if !dom.contains(p.node) {
        return None;
    }
    let boxes = text_boxes(tree);
    if matches!(dom.data(p.node), NodeData::Text(_)) {
        let s = data(dom, p.node);
        let byte = rustomium_dom::utf16_to_byte(s, p.offset);
        let mut last = None;
        for b in boxes.iter().filter(|b| b.node == p.node) {
            let (d0, d1) = b.frag.offsets.data_range();
            if byte >= d0 && byte <= d1 {
                let t = b.frag.offsets.text_offset(byte).unwrap_or(0);
                let x = b.abs.x + b.frag.offsets.caret_x(t);
                return Some(Rect::new(x, b.abs.y, 1.0, b.abs.height));
            }
            if byte > d1 {
                last = Some(Rect::new(b.abs.x + b.abs.width, b.abs.y, 1.0, b.abs.height));
            }
        }
        if last.is_some() {
            return last;
        }
    }
    // A point in an element: next to the nearest text, or the element box.
    let child_before = p
        .offset
        .checked_sub(1)
        .and_then(|i| dom.children(p.node).nth(i as usize));
    let child_after = dom.children(p.node).nth(p.offset as usize);
    let text_end = |n: NodeId| {
        boxes
            .iter()
            .rfind(|b| dom.is_inclusive_ancestor(n, b.node))
            .map(|b| Rect::new(b.abs.x + b.abs.width, b.abs.y, 1.0, b.abs.height))
    };
    let text_start = |n: NodeId| {
        boxes
            .iter()
            .find(|b| dom.is_inclusive_ancestor(n, b.node))
            .map(|b| Rect::new(b.abs.x, b.abs.y, 1.0, b.abs.height))
    };
    if let Some(c) = child_after
        && !dom.is_html_element(c, "br")
        && let Some(r) = text_start(c)
    {
        return Some(r);
    }
    if let Some(c) = child_before {
        if dom.is_html_element(c, "br") {
            // After a line break: the start of the next line.
            if let Some(next) = child_after
                && let Some(r) = text_start(next)
            {
                return Some(r);
            }
        } else if let Some(r) = text_end(c) {
            return Some(r);
        }
    }
    let target = child_after
        .filter(|&c| dom.element(c).is_some())
        .unwrap_or(p.node);
    let r = tree
        .border_boxes(target)
        .into_iter()
        .next()
        .or_else(|| tree.bounding_box(p.node))?;
    let line = 18.0f32.min(r.height.max(1.0));
    let (x, y) = if target != p.node {
        (r.x, r.y)
    } else {
        content_origin(tree, p.node).unwrap_or((r.x, r.y))
    };
    Some(Rect::new(x, y, 1.0, line))
}

/// The content-box origin of an element's first box.
fn content_origin(tree: &FragmentTree, el: NodeId) -> Option<(f32, f32)> {
    let mut stack: Vec<(&Fragment, Point)> = tree
        .root
        .children
        .iter()
        .map(|c| (c, Point::ZERO))
        .collect();
    while let Some((f, origin)) = stack.pop() {
        let abs = f.rect().translate(origin.x, origin.y);
        if let Fragment::Box(b) = f
            && b.node == Some(el)
            && b.pseudo.is_none()
        {
            return Some((
                abs.x + b.border.left + b.padding.left,
                abs.y + b.border.top + b.padding.top,
            ));
        }
        for c in f.children() {
            stack.push((c, abs.origin()));
        }
    }
    None
}

/// The rendered text of a range (what copying puts on the clipboard):
/// the text fragments' white-space-processed text, with line breaks
/// between lines.
pub(crate) fn rendered_text(tree: &FragmentTree, dom: &Dom, b: &RangeBounds) -> String {
    let mut out = String::new();
    let mut last: Option<Rect> = None;
    let selected = selected_texts(dom, b);
    for tb in text_boxes(tree) {
        let Some(&(s, e)) = selected.get(&tb.node) else {
            continue;
        };
        let (d0, d1) = tb.frag.offsets.data_range();
        if e <= d0 || s >= d1 {
            continue;
        }
        let ts = tb.frag.offsets.text_offset(s.max(d0)).unwrap_or(0);
        let te = tb
            .frag
            .offsets
            .text_offset(e.min(d1))
            .unwrap_or(tb.frag.text.len());
        let text = &tb.frag.text;
        let (ts, te) = (clamp_char(text, ts), clamp_char(text, te));
        if te <= ts {
            continue;
        }
        if let Some(l) = last {
            let new_line = tb.abs.y >= l.y + l.height * 0.5 || tb.abs.x + 0.5 < l.x;
            if new_line {
                if out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
            }
        }
        let piece = &text[ts..te];
        if out.is_empty() || out.ends_with('\n') {
            out.push_str(piece.trim_start_matches(' '));
        } else {
            out.push_str(piece);
        }
        last = Some(tb.abs);
    }
    out.trim_end_matches(' ').replace('\u{a0}', " ")
}

fn clamp_char(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// A find-in-page match: data byte ranges of one or more text nodes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FindMatch {
    /// `(node, start, end)` pieces (data bytes).
    pub(crate) pieces: Vec<(NodeId, usize, usize)>,
    /// The first piece's rectangle (for scrolling into view).
    pub(crate) rect: Rect,
}

/// Case-insensitive matches of `query` in the rendered text.
pub(crate) fn find_matches(tree: &FragmentTree, query: &str, limit: usize) -> Vec<FindMatch> {
    let q: Vec<char> = fold(query).chars().collect();
    if q.is_empty() {
        return Vec::new();
    }
    // The rendered text with, per char, (box index, byte in fragment text).
    let boxes = text_boxes(tree);
    let mut chars: Vec<(char, usize, usize)> = Vec::new();
    let mut last: Option<Rect> = None;
    for (bi, tb) in boxes.iter().enumerate() {
        if let Some(l) = last {
            let new_line = tb.abs.y >= l.y + l.height * 0.5 || tb.abs.x + 0.5 < l.x;
            if new_line && chars.last().is_some_and(|c| c.0 != ' ') {
                chars.push((' ', usize::MAX, 0));
            }
        }
        for (i, c) in tb.frag.text.char_indices() {
            let c = if c == '\u{a0}' { ' ' } else { c };
            for f in c.to_lowercase() {
                chars.push((f, bi, i));
            }
        }
        last = Some(tb.abs);
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + q.len() <= chars.len() && out.len() < limit {
        if (0..q.len()).all(|k| chars[i + k].0 == q[k]) {
            let mut pieces: Vec<(NodeId, usize, usize)> = Vec::new();
            let mut rect = None;
            let mut k = i;
            while k < i + q.len() {
                let (_, bi, t0) = chars[k];
                if bi == usize::MAX {
                    k += 1;
                    continue;
                }
                let mut t1 = t0;
                let mut j = k;
                while j < i + q.len() && chars[j].1 == bi {
                    t1 = chars[j].2;
                    j += 1;
                }
                let tb = &boxes[bi];
                let text = &tb.frag.text;
                let end_t = t1 + text[t1..].chars().next().map_or(0, char::len_utf8);
                let d0 = tb.frag.offsets.data_offset(t0);
                let last_len = text[t1..].chars().next().map_or(1, char::len_utf8);
                let d1 = tb.frag.offsets.data_offset(t1) + last_len;
                if rect.is_none() {
                    let x0 = tb.frag.offsets.caret_x(t0);
                    let x1 = tb.frag.offsets.caret_x(end_t);
                    rect = Some(Rect::new(
                        tb.abs.x + x0,
                        tb.abs.y,
                        (x1 - x0).max(1.0),
                        tb.abs.height,
                    ));
                }
                match pieces.last_mut() {
                    Some(p) if p.0 == tb.node && p.2 >= d0 => p.2 = p.2.max(d1),
                    _ => pieces.push((tb.node, d0, d1)),
                }
                k = j;
            }
            if let Some(rect) = rect {
                out.push(FindMatch { pieces, rect });
            }
            i += q.len();
        } else {
            i += 1;
        }
    }
    out
}

fn fold(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\u{a0}' { ' ' } else { c })
        .flat_map(char::to_lowercase)
        .collect()
}

/// Per-text-node highlights for one paint.
#[derive(Debug, Default, Clone)]
pub(crate) struct Highlights {
    pub(crate) map: HashMap<NodeId, Vec<TextHighlight>>,
}

impl Highlights {
    /// Adds the selection highlight of range `b` (with `::selection`
    /// colours from `styles`).
    pub(crate) fn add_selection(
        &mut self,
        tree: &FragmentTree,
        dom: &Dom,
        b: &RangeBounds,
        selection_style: impl Fn(NodeId) -> Option<std::sync::Arc<ComputedValues>>,
    ) {
        if b.is_collapsed() {
            return;
        }
        let selected = selected_texts(dom, b);
        let mut seen: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        for tb in text_boxes(tree) {
            let Some(&(s, e)) = selected.get(&tb.node) else {
                continue;
            };
            if !seen.insert(tb.node) {
                continue;
            }
            let parent = dom.parent_element(tb.node);
            let (bg, fg) = match parent.and_then(&selection_style) {
                Some(cv) => {
                    let c = |r: rustomium_style::computed::Rgba| {
                        let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                        Color::rgba(ch(r.r), ch(r.g), ch(r.b), ch(r.a))
                    };
                    let bg = if cv.background_color.is_transparent() {
                        SELECTION_BG
                    } else {
                        c(cv.background_color)
                    };
                    (bg, Some(c(cv.color)))
                }
                None => (SELECTION_BG, None),
            };
            self.map.entry(tb.node).or_default().push(TextHighlight {
                start: s,
                end: e,
                background: bg,
                color: fg,
            });
        }
    }

    /// Adds the custom highlights `ranges` (name and range, in painting
    /// order) with their `::highlight()` colours, which `style` gives for
    /// an element and a highlight name id (with the element's own colour).
    /// A highlight without such a style (on the text's element or an
    /// ancestor) is not painted.
    pub(crate) fn add_custom(
        &mut self,
        tree: &FragmentTree,
        dom: &Dom,
        ranges: &[(Box<str>, RangeBounds)],
        style: impl Fn(
            NodeId,
            u16,
        ) -> Option<(
            std::sync::Arc<ComputedValues>,
            rustomium_style::computed::Rgba,
        )>,
    ) {
        let boxes = text_boxes(tree);
        for (name, b) in ranges {
            let Some(id) = rustomium_style::selectors::known_highlight_name(name) else {
                continue;
            };
            let texts = selected_texts(dom, b);
            if texts.is_empty() {
                continue;
            }
            let mut seen: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
            for tb in &boxes {
                let Some(&(s, e)) = texts.get(&tb.node) else {
                    continue;
                };
                if !seen.insert(tb.node) {
                    continue;
                }
                // The nearest element (from the text's) with the style.
                let mut el = dom.parent_element(tb.node);
                let mut found = None;
                while let Some(x) = el {
                    if let Some(v) = style(x, id) {
                        found = Some(v);
                        break;
                    }
                    el = dom.parent_element(x);
                }
                let Some((cv, own)) = found else { continue };
                let c = |r: rustomium_style::computed::Rgba| {
                    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                    Color::rgba(ch(r.r), ch(r.g), ch(r.b), ch(r.a))
                };
                self.map.entry(tb.node).or_default().push(TextHighlight {
                    start: s,
                    end: e,
                    background: c(cv.background_color),
                    color: (cv.color != own).then(|| c(cv.color)),
                });
            }
        }
    }

    /// Adds find-in-page matches.
    pub(crate) fn add_matches(&mut self, matches: &[FindMatch], current: Option<usize>) {
        for (i, m) in matches.iter().enumerate() {
            let bg = if Some(i) == current {
                FIND_CURRENT_BG
            } else {
                FIND_BG
            };
            for &(n, s, e) in &m.pieces {
                self.map.entry(n).or_default().push(TextHighlight {
                    start: s,
                    end: e,
                    background: bg,
                    color: Some(Color::BLACK),
                });
            }
        }
    }
}

/// Wraps the widget painter, adding text highlights.
pub(crate) struct HighlightPainter<'a> {
    pub(crate) inner: &'a dyn WidgetPainter,
    pub(crate) highlights: &'a Highlights,
}

impl WidgetPainter for HighlightPainter<'_> {
    fn paint_widget(
        &self,
        node: NodeId,
        style: &ComputedValues,
        border_box: GRect,
        content_box: GRect,
        list: &mut DisplayList,
    ) -> bool {
        self.inner
            .paint_widget(node, style, border_box, content_box, list)
    }

    fn text_highlights(&self, node: NodeId) -> Vec<TextHighlight> {
        let mut v = self.inner.text_highlights(node);
        if let Some(h) = self.highlights.map.get(&node) {
            v.extend_from_slice(h);
        }
        v
    }

    fn has_highlights(&self) -> bool {
        !self.highlights.map.is_empty()
    }
}

/// Word boundaries around a DOM point in a text node (double-click).
pub(crate) fn word_at(dom: &Dom, p: BoundaryPoint) -> Option<RangeBounds> {
    let s = match dom.try_data(p.node) {
        Some(NodeData::Text(t)) => t.as_str(),
        _ => return None,
    };
    let byte = rustomium_dom::utf16_to_byte(s, p.offset);
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'';
    let at = s[byte..]
        .chars()
        .next()
        .or_else(|| s[..byte].chars().next_back())?;
    let class = |c: char| {
        if is_word(c) {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let k = class(at);
    let mut start = byte;
    for (i, c) in s[..byte].char_indices().rev() {
        if class(c) != k {
            break;
        }
        start = i;
    }
    let mut end = byte;
    for (i, c) in s[byte..].char_indices() {
        if class(c) != k {
            break;
        }
        end = byte + i + c.len_utf8();
    }
    if end == byte && start == byte {
        return None;
    }
    Some(RangeBounds {
        start: BoundaryPoint::new(p.node, rustomium_dom::byte_to_utf16(s, start)),
        end: BoundaryPoint::new(p.node, rustomium_dom::byte_to_utf16(s, end)),
    })
}

/// The paragraph (nearest block ancestor's contents) around a point
/// (triple-click).
pub(crate) fn paragraph_at(
    dom: &Dom,
    p: BoundaryPoint,
    is_block: impl Fn(NodeId) -> bool,
) -> Option<RangeBounds> {
    let mut n = if dom.element(p.node).is_some() {
        p.node
    } else {
        dom.parent(p.node)?
    };
    while !is_block(n) {
        match dom.parent_element(n) {
            Some(x) => n = x,
            None => break,
        }
    }
    Some(RangeBounds {
        start: BoundaryPoint::new(n, 0),
        end: BoundaryPoint::new(n, dom.node_length(n)),
    })
}

/// Caret blink half-period.
const CARET_BLINK: std::time::Duration = std::time::Duration::from_millis(530);

/// Find-in-page state of a document.
#[derive(Debug, Clone, Default)]
pub(crate) struct FindState {
    /// The query.
    pub(crate) query: String,
    /// The matches (as of `dom_version`).
    pub(crate) matches: Vec<FindMatch>,
    /// The current match.
    pub(crate) current: Option<usize>,
    /// The DOM version the matches were computed at.
    pub(crate) dom_version: u64,
}

/// Selection-related state kept with a document's engine.
#[derive(Debug)]
pub(crate) struct EngineSelection {
    /// The selection as last painted (change detection).
    pub(crate) painted: Option<RangeBounds>,
    /// The custom highlights as last painted (change detection).
    pub(crate) painted_highlights: Vec<(Box<str>, RangeBounds)>,
    /// The caret blink phase as last painted (`None`: no caret).
    pub(crate) painted_caret: Option<bool>,
    /// When the caret last became visible.
    pub(crate) caret_epoch: std::time::Instant,
    /// Find in page.
    pub(crate) find: Option<FindState>,
}

impl Default for EngineSelection {
    fn default() -> Self {
        EngineSelection {
            painted: None,
            painted_highlights: Vec::new(),
            painted_caret: None,
            caret_epoch: std::time::Instant::now(),
            find: None,
        }
    }
}

impl EngineSelection {
    /// Whether the caret is in its visible blink phase.
    pub(crate) fn caret_on(&self, now: std::time::Instant) -> bool {
        let n =
            now.saturating_duration_since(self.caret_epoch).as_millis() / CARET_BLINK.as_millis();
        n.is_multiple_of(2)
    }

    /// When the caret blink phase changes next.
    pub(crate) fn next_blink(&self, now: std::time::Instant) -> std::time::Instant {
        let elapsed = now.saturating_duration_since(self.caret_epoch);
        let periods = elapsed.as_millis() / CARET_BLINK.as_millis() + 1;
        self.caret_epoch + CARET_BLINK * periods as u32
    }

    /// Restarts the blink (the caret moved).
    pub(crate) fn reset_caret(&mut self) {
        self.caret_epoch = std::time::Instant::now();
    }
}

/// The current selection bounds of `document` (valid nodes only).
pub(crate) fn current_selection(dom: &Dom, document: NodeId) -> Option<RangeBounds> {
    dom.selection(document)
        .and_then(|s| s.range.as_ref())
        .map(|r| r.get())
        .filter(|b| dom.contains(b.start.node) && dom.contains(b.end.node))
}

/// The ranges of `document`'s custom highlights in painting order, with
/// their names (lowest priority first).
pub(crate) fn custom_highlights(dom: &Dom, document: NodeId) -> Vec<(Box<str>, RangeBounds)> {
    let mut out = Vec::new();
    for h in dom.highlights(document) {
        for r in &h.ranges {
            let b = r.bounds();
            if dom.contains(b.start.node) && dom.contains(b.end.node) && !b.is_collapsed() {
                out.push((h.name.clone(), b));
            }
        }
    }
    out
}

/// Whether `node` is editable (`contenteditable` / `designMode`).
pub(crate) fn is_editable(dom: &Dom, node: NodeId) -> bool {
    if !dom.contains(node) {
        return false;
    }
    let doc = dom.node_document(node);
    if dom.document_data(doc).is_some_and(|d| d.design_mode) {
        return true;
    }
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(e) = dom.element(n)
            && e.namespace == Some(rustomium_dom::Namespace::Html)
            && let Some(v) = e.attribute_ns(None, "contenteditable")
        {
            let v = v.to_ascii_lowercase();
            match v.as_str() {
                "" | "true" | "plaintext-only" => return true,
                "false" => return false,
                _ => {}
            }
        }
        cur = dom.parent(n);
    }
    false
}

/// The caret position when the selection is collapsed in editable
/// content.
pub(crate) fn editable_caret(dom: &Dom, document: NodeId) -> Option<BoundaryPoint> {
    let b = current_selection(dom, document)?;
    (b.is_collapsed() && is_editable(dom, b.start.node)).then_some(b.start)
}

/// Builds the highlights of one paint (and records the painted
/// selection).
pub(crate) fn highlights(
    state: &mut EngineSelection,
    tree: &FragmentTree,
    dom: &Dom,
    document: NodeId,
    styles: &Option<rustomium_style::ComputedStyles>,
) -> Highlights {
    use rustomium_style::computed::StyleLookup;
    let mut h = Highlights::default();
    // Custom highlights (CSS Custom Highlight API) under the selection.
    state.painted_highlights = custom_highlights(dom, document);
    if !state.painted_highlights.is_empty() {
        h.add_custom(tree, dom, &state.painted_highlights, |el, id| {
            let s = styles.as_ref()?.element_styles(el)?;
            s.highlights
                .iter()
                .find(|(n, _)| *n == id)
                .map(|(_, cv)| (cv.clone(), s.primary.color))
        });
    }
    let sel = current_selection(dom, document);
    state.painted = sel;
    if let Some(b) = sel {
        h.add_selection(tree, dom, &b, |el| {
            styles
                .as_ref()
                .and_then(|s| s.element_styles(el))
                .and_then(|s| s.selection.clone())
        });
    }
    if let Some(f) = state.find.as_mut() {
        if f.dom_version != dom.version() {
            f.matches = find_matches(tree, &f.query, MAX_FIND_MATCHES);
            f.dom_version = dom.version();
            if let Some(c) = f.current
                && c >= f.matches.len()
            {
                f.current = (!f.matches.is_empty()).then_some(0);
            }
        }
        h.add_matches(&f.matches, f.current);
    }
    h
}

/// Most matches highlighted / counted.
pub(crate) const MAX_FIND_MATCHES: usize = 10_000;

/// Paints the caret of a collapsed selection in editable content (in its
/// visible blink phase).
pub(crate) fn paint_caret(
    state: &mut EngineSelection,
    tree: &FragmentTree,
    dom: &Dom,
    document: NodeId,
    styles: &Option<rustomium_style::ComputedStyles>,
    list: &mut DisplayList,
) {
    use rustomium_style::computed::StyleLookup;
    let Some(p) = editable_caret(dom, document) else {
        state.painted_caret = None;
        return;
    };
    let on = state.caret_on(std::time::Instant::now());
    state.painted_caret = Some(on);
    if !on {
        return;
    }
    let Some(r) = caret_rect(tree, dom, p) else {
        return;
    };
    let el = if dom.element(p.node).is_some() {
        Some(p.node)
    } else {
        dom.parent_element(p.node)
    };
    let color = el
        .and_then(|e| styles.as_ref()?.element_styles(e))
        .map(|s| {
            let c = s.primary.caret_color.unwrap_or(s.primary.color);
            let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            Color::rgba(ch(c.r), ch(c.g), ch(c.b), 255)
        })
        .unwrap_or(Color::BLACK);
    list.fill_rect(
        GRect::new(r.x.round(), r.y, r.x.round() + 1.0, r.y + r.height),
        color,
    );
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use rustomium_text::FontContext;

    use super::*;
    use crate::engine::Engine;
    use crate::protocol::Viewport;

    /// A document of `n` lines (`<div>line i</div>`), laid out.
    fn lines(n: usize) -> (Engine, Dom, NodeId, Vec<NodeId>) {
        let mut html = String::from("<!doctype html><body style='margin:0'>");
        for i in 0..n {
            html.push_str(&format!("<div>line {i}</div>"));
        }
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, &html, rustomium_dom::ParseOptions::default());
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let mut engine = Engine::new(
            fonts,
            Viewport {
                width: 800.0,
                height: 600.0,
                scale: 1.0,
                dark: false,
            },
        );
        engine.ensure_layout(&dom, document);
        let texts = dom
            .descendants(document)
            .filter(|&n| matches!(dom.data(n), NodeData::Text(_)))
            .collect();
        (engine, dom, document, texts)
    }

    #[test]
    fn range_rects_cover_exactly_the_range() {
        let (mut engine, dom, document, texts) = lines(50);
        let tree = engine.ensure_layout(&dom, document);
        // Part of one text node: one rect, narrower than the line.
        let one = RangeBounds {
            start: BoundaryPoint::new(texts[3], 1),
            end: BoundaryPoint::new(texts[3], 4),
        };
        let r = range_rects(tree, &dom, &one);
        assert_eq!(r.len(), 1);
        let whole = range_rects(
            tree,
            &dom,
            &RangeBounds {
                start: BoundaryPoint::new(texts[3], 0),
                end: BoundaryPoint::new(texts[3], 6),
            },
        );
        assert!(r[0].width > 0.0 && r[0].width < whole[0].width);
        assert_eq!(r[0].y, whole[0].y);
        // From the middle of line 10 to the start of line 20 (an element
        // boundary point): lines 10..=19.
        let body = dom.parent(dom.parent(texts[0]).unwrap()).unwrap();
        let b = RangeBounds {
            start: BoundaryPoint::new(texts[10], 2),
            end: BoundaryPoint::new(body, 20),
        };
        let r = range_rects(tree, &dom, &b);
        assert_eq!(r.len(), 10);
        assert!(r.windows(2).all(|w| w[0].y < w[1].y));
        // A range starting after the last child of an element.
        let b = RangeBounds {
            start: BoundaryPoint::new(dom.parent(texts[47]).unwrap(), 1),
            end: BoundaryPoint::new(texts[49], 3),
        };
        assert_eq!(range_rects(tree, &dom, &b).len(), 2);
        assert_eq!(rendered_text(tree, &dom, &b), "line 48\nlin");
    }

    #[test]
    fn range_rects_leave_out_the_hyphen_of_a_soft_hyphen() {
        let html = "<!doctype html><body style='margin:0'>\
            <div style='font: 10px sans-serif; width: 40px'>123456\u{ad}789012</div>";
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, html, rustomium_dom::ParseOptions::default());
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let mut engine = Engine::new(
            fonts,
            Viewport {
                width: 800.0,
                height: 600.0,
                scale: 1.0,
                dark: false,
            },
        );
        let text = dom
            .descendants(document)
            .find(|&n| matches!(dom.data(n), NodeData::Text(_)))
            .unwrap();
        let tree = engine.ensure_layout(&dom, document);
        let width = |s: u32, e: u32| {
            let b = RangeBounds {
                start: BoundaryPoint::new(text, s),
                end: BoundaryPoint::new(text, e),
            };
            range_rects(tree, &dom, &b)
                .iter()
                .map(|r| r.width)
                .sum::<f32>()
        };
        // The line breaks at the soft hyphen (shown as a hyphen): ranges
        // ending before it leave the hyphen out, those across it have it.
        let (w5, w6, w7) = (width(0, 5), width(0, 6), width(0, 7));
        assert!((w6 - w5 - width(5, 6)).abs() < 0.01, "{w5} {w6}");
        assert!(w7 > w6 + 1.0, "{w6} {w7}");
        assert!((width(1, 6) - (w6 - width(0, 1))).abs() < 0.01);
    }
    #[test]
    fn range_rects_of_long_documents_are_linear() {
        // Every text box used to be compared with both ends of the range
        // by walking sibling lists: quadratic in the number of lines.
        const N: usize = 4000;
        let (mut engine, dom, document, texts) = lines(N);
        let tree = engine.ensure_layout(&dom, document);
        let all = RangeBounds {
            start: BoundaryPoint::new(texts[0], 0),
            end: BoundaryPoint::new(texts[N - 1], 2),
        };
        let work = dom.index_work();
        assert_eq!(range_rects(tree, &dom, &all).len(), N);
        assert_eq!(selected_texts(&dom, &all).len(), N);
        for &t in texts.iter().step_by(97) {
            let one = RangeBounds {
                start: BoundaryPoint::new(t, 0),
                end: BoundaryPoint::new(t, 4),
            };
            assert_eq!(range_rects(tree, &dom, &one).len(), 1);
        }
        assert!(
            dom.index_work() - work <= 2 * N as u64,
            "sibling index work {}",
            dom.index_work() - work
        );
    }
}
