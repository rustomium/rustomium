//! Comparing two fragment trees (incremental relayout checks).

use std::sync::Arc;

use rustomium_dom::Dom;

use crate::box_tree::describe_node;
use crate::fragment::{BoxFragment, Fragment, FragmentTree, LineFragment, TextFragment};
use crate::geom::{Edges, Rect};

/// Positions computed along different paths (absolute coordinates made
/// relative, or the reverse) differ in the last bits: lengths count as equal
/// within a hundredth of a pixel, or a millionth of their magnitude.
fn close(a: f32, b: f32) -> bool {
    a == b || (a - b).abs() <= 0.01_f32.max(a.abs().max(b.abs()) * 1e-6)
}

/// Rects compare within their coordinates' precision: a size computed as
/// the difference of two positions far down a long page carries the
/// rounding of those positions (a few f32 ulps at y = 33 000 is 0.01 px).
fn close_rect(a: Rect, b: Rect) -> bool {
    let magnitude = [a.x, a.y, a.width, a.height, b.x, b.y, b.width, b.height]
        .iter()
        .fold(0.0_f32, |m, v| m.max(v.abs()));
    let tolerance = 0.01_f32.max(magnitude * 4e-6);
    let near = |p: f32, q: f32| p == q || (p - q).abs() <= tolerance;
    near(a.x, b.x) && near(a.y, b.y) && near(a.width, b.width) && near(a.height, b.height)
}

fn close_edges(a: Edges, b: Edges) -> bool {
    close(a.top, b.top)
        && close(a.right, b.right)
        && close(a.bottom, b.bottom)
        && close(a.left, b.left)
}

fn close_opt(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => close(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// The first difference between two layouts of the same document (a
/// description with the path to the differing fragment), or `None` when
/// they are the same: geometry (within rounding), fragment kinds and
/// flags, computed values, text, glyph positions, caret stops and
/// decorations, and the tree's document size, canvas colour, legend gaps
/// and top layer.
pub fn first_difference(a: &FragmentTree, b: &FragmentTree, dom: &Dom) -> Option<String> {
    if !close_rect(
        Rect::new(0.0, 0.0, a.viewport.width, a.viewport.height),
        Rect::new(0.0, 0.0, b.viewport.width, b.viewport.height),
    ) {
        return Some("viewport".into());
    }
    if !close(a.document_size.width, b.document_size.width)
        || !close(a.document_size.height, b.document_size.height)
    {
        return Some(format!(
            "document size {:?} vs {:?}",
            a.document_size, b.document_size
        ));
    }
    if a.canvas_background != b.canvas_background {
        return Some("canvas background".into());
    }
    // (Within rounding, like the geometry: a gap derives from positions
    // that another order of additions rounds differently.)
    let same_gap = |g: &crate::fragment::LegendGap, h: Option<&crate::fragment::LegendGap>| {
        h.is_some_and(|h| {
            close(g.border_offset, h.border_offset) && close(g.x0, h.x0) && close(g.x1, h.x1)
        })
    };
    if a.legend_gaps.len() != b.legend_gaps.len()
        || a.legend_gaps
            .iter()
            .any(|(n, g)| !same_gap(g, b.legend_gaps.get(n)))
    {
        let mut nodes: Vec<String> = a
            .legend_gaps
            .iter()
            .filter(|(n, g)| !same_gap(g, b.legend_gaps.get(n)))
            .map(|(n, g)| format!("{n:?} {g:?} vs {:?}", b.legend_gaps.get(n)))
            .chain(
                b.legend_gaps
                    .iter()
                    .filter(|(n, _)| !a.legend_gaps.contains_key(n))
                    .map(|(n, g)| format!("{n:?} none vs {g:?}")),
            )
            .collect();
        nodes.sort();
        return Some(format!("legend gaps: {}", nodes.join("; ")));
    }
    if a.top_layer != b.top_layer {
        return Some("top layer".into());
    }
    let mut path = Vec::new();
    box_difference(&a.root, &b.root, dom, &mut path, 0)
}

fn at(path: &[String], what: &str) -> String {
    format!("{} at {}", what, path.join(" > "))
}

fn style_differs(
    a: &Arc<rustomium_style::computed::ComputedValues>,
    b: &Arc<rustomium_style::computed::ComputedValues>,
) -> bool {
    !Arc::ptr_eq(a, b) && **a != **b
}

/// The first differing line of the two values' debug output.
fn value_difference(
    a: &rustomium_style::computed::ComputedValues,
    b: &rustomium_style::computed::ComputedValues,
) -> String {
    let (a, b) = (format!("{a:#?}"), format!("{b:#?}"));
    a.lines()
        .zip(b.lines())
        .find(|(x, y)| x != y)
        .map_or_else(String::new, |(x, y)| {
            format!("{} vs {}", x.trim(), y.trim())
        })
}

fn box_difference(
    a: &BoxFragment,
    b: &BoxFragment,
    dom: &Dom,
    path: &mut Vec<String>,
    depth: usize,
) -> Option<String> {
    path.push(describe_node(dom, a.node, a.pseudo));
    let r = (|| {
        if a.node != b.node || a.pseudo != b.pseudo {
            return Some(at(
                path,
                &format!("box for {}", describe_node(dom, b.node, b.pseudo)),
            ));
        }
        if a.kind != b.kind
            || a.is_float != b.is_float
            || a.is_abspos != b.is_abspos
            || a.is_atomic_inline != b.is_atomic_inline
            || a.background_propagated != b.background_propagated
            || a.is_flex_item != b.is_flex_item
            || a.is_grid_item != b.is_grid_item
            || a.borders_collapsed != b.borders_collapsed
            || a.in_slot != b.in_slot
            || a.abspos_slots != b.abspos_slots
            || a.containing_block != b.containing_block
        {
            return Some(at(path, "box kind or flags"));
        }
        if !close_rect(a.rect, b.rect) {
            return Some(at(path, &format!("rect {:?} vs {:?}", a.rect, b.rect)));
        }
        if !close_edges(a.border, b.border)
            || !close_edges(a.padding, b.padding)
            || !close_edges(a.margin, b.margin)
        {
            return Some(at(path, "border, padding or margin"));
        }
        if !close_opt(a.baseline, b.baseline) {
            return Some(at(
                path,
                &format!("baseline {:?} vs {:?}", a.baseline, b.baseline),
            ));
        }
        match (&a.transform, &b.transform) {
            (None, None) => {}
            (Some(x), Some(y)) if x.iter().zip(y.iter()).all(|(p, q)| close(*p, *q)) => {}
            _ => return Some(at(path, "transform")),
        }
        if style_differs(&a.style, &b.style) {
            return Some(at(
                path,
                &format!("computed values ({})", value_difference(&a.style, &b.style)),
            ));
        }
        let (ca, cb) = (a.collapsed_border_segments(), b.collapsed_border_segments());
        if ca.len() != cb.len()
            || ca.iter().zip(cb).any(|(x, y)| {
                !close_rect(x.rect, y.rect)
                    || x.style != y.style
                    || x.color != y.color
                    || x.horizontal != y.horizontal
            })
        {
            return Some(at(path, "collapsed borders"));
        }
        children_difference(&a.children, &b.children, dom, path, depth)
    })();
    path.pop();
    r
}

fn children_difference(
    a: &[Fragment],
    b: &[Fragment],
    dom: &Dom,
    path: &mut Vec<String>,
    depth: usize,
) -> Option<String> {
    if depth > crate::box_tree::MAX_DEPTH * 4 {
        return None;
    }
    if a.len() != b.len() {
        return Some(at(path, &format!("{} children vs {}", a.len(), b.len())));
    }
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let d = match (x, y) {
            (Fragment::Box(x), Fragment::Box(y)) => box_difference(x, y, dom, path, depth + 1),
            (Fragment::Line(x), Fragment::Line(y)) => {
                path.push(format!("line {i}"));
                let d = line_difference(x, y, dom, path, depth + 1);
                path.pop();
                d
            }
            (Fragment::Text(x), Fragment::Text(y)) => {
                path.push(format!("text {i}"));
                let d = text_difference(x, y, path);
                path.pop();
                d
            }
            _ => Some(at(path, &format!("child {i} kind"))),
        };
        if d.is_some() {
            return d;
        }
    }
    None
}

fn line_difference(
    a: &LineFragment,
    b: &LineFragment,
    dom: &Dom,
    path: &mut Vec<String>,
    depth: usize,
) -> Option<String> {
    if !close_rect(a.rect, b.rect) || !close(a.baseline, b.baseline) {
        return Some(at(path, &format!("line {:?} vs {:?}", a.rect, b.rect)));
    }
    children_difference(&a.children, &b.children, dom, path, depth)
}

fn text_difference(a: &TextFragment, b: &TextFragment, path: &[String]) -> Option<String> {
    if a.node != b.node || a.pseudo != b.pseudo || a.text != b.text {
        return Some(at(path, &format!("text {:?} vs {:?}", a.text, b.text)));
    }
    if !close_rect(a.rect, b.rect) || !close(a.baseline, b.baseline) {
        return Some(at(
            path,
            &format!("text {:?}: {:?} vs {:?}", a.text, a.rect, b.rect),
        ));
    }
    if style_differs(&a.style, &b.style) {
        return Some(at(
            path,
            &format!(
                "text computed values ({})",
                value_difference(&a.style, &b.style)
            ),
        ));
    }
    if a.decorations != b.decorations || a.metrics != b.metrics {
        return Some(at(path, "text decorations or metrics"));
    }
    if a.runs.len() != b.runs.len()
        || a.runs.iter().zip(&b.runs).any(|(x, y)| {
            x.font != y.font
                || x.size != y.size
                || x.glyphs.len() != y.glyphs.len()
                || x.glyphs
                    .iter()
                    .zip(&y.glyphs)
                    .any(|(p, q)| p.id != q.id || !close(p.x, q.x) || !close(p.y, q.y))
        })
    {
        return Some(at(path, &format!("glyphs of {:?}", a.text)));
    }
    if a.offsets.map != b.offsets.map
        || a.offsets.stops.len() != b.offsets.stops.len()
        || a.offsets
            .stops
            .iter()
            .zip(&b.offsets.stops)
            .any(|(p, q)| p.0 != q.0 || !close(p.1, q.1))
    {
        return Some(at(path, &format!("caret stops of {:?}", a.text)));
    }
    None
}
