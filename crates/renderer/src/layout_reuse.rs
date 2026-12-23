//! Keeping the last layout when DOM changes cannot affect it.
//!
//! Scripts often change the DOM between layout queries in ways that leave
//! the boxes untouched: toggling a `data-*` attribute or a class that no
//! rule cares about, inserting `<script>` elements, editing hidden
//! subtrees, moving a carousel with `transform`. After the (incremental)
//! restyle, the layout of the previous DOM version is still exact when
//!
//! - every logged change is one layout cannot see: an attribute change of
//!   an HTML element whose boxes layout builds from styles alone (not
//!   `<img>`, form controls, tables, lists, SVG, ...), any change inside an
//!   unrendered (`display: none`) subtree, the insertion of a comment or of
//!   an element that is itself `display: none`, character data of a
//!   comment, or changes outside this document;
//! - every element's computed styles (and pseudo-elements) are equal to the
//!   ones the layout was built with, or differ only in non-inherited
//!   paint properties ([`paint_only_difference`]); those values are then
//!   patched into the fragments (which must all hold the element's old
//!   values; derived styles such as table wrappers' make it relay out).
//!   Only `display: none` elements may come or go.
//!
//! Anything else (text, removals, an unknown kind of change, attributes
//! of a shadow host's children, a change log that does not reach back)
//! relays out. Stylesheets, fonts, images and the viewport are separate
//! layout inputs and always relay out. `RUSTOMIUM_VERIFY_LAYOUT=1` relays
//! out anyway and compares geometry and fragment styles with the kept
//! layout; `RUSTOMIUM_FULL_LAYOUT=1` turns keeping off. (A layout that
//! is not kept is an incremental one: `rustomium_layout::layout_incremental`
//! builds the boxes of what changed, unless `RUSTOMIUM_FULL_BOX_TREE=1`,
//! and lays out what they affect.)

use std::sync::Arc;

use rustomium_dom::{Dom, DomChange, ElementData, Namespace, NodeData, NodeId};
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{ComputedValues, Display, ElementStyles, StyleLookup};
use rustomium_style::selectors::PseudoElement;

/// HTML elements whose layout reads attributes (or other node state)
/// directly, or that are replaced or rendered specially: their attribute
/// changes always relay out.
fn attributes_matter(e: &ElementData) -> bool {
    if e.namespace != Some(Namespace::Html) {
        return true;
    }
    matches!(
        &*e.local_name,
        "img"
            | "picture"
            | "source"
            | "input"
            | "textarea"
            | "select"
            | "option"
            | "optgroup"
            | "button"
            | "datalist"
            | "meter"
            | "progress"
            | "output"
            | "table"
            | "caption"
            | "colgroup"
            | "col"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "ol"
            | "ul"
            | "li"
            | "menu"
            | "dir"
            | "iframe"
            | "frame"
            | "frameset"
            | "embed"
            | "object"
            | "canvas"
            | "video"
            | "audio"
            | "details"
            | "summary"
            | "dialog"
            | "fieldset"
            | "legend"
            | "slot"
            | "template"
            | "marquee"
            | "map"
            | "area"
            | "image"
            | "svg"
            | "math"
    )
}

/// Whether `e` (an element) generates no boxes and has none inside: no
/// styles (inside a `display: none` subtree) or `display: none` itself.
/// Elements in other namespaces count as rendered (SVG keeps used
/// elements styled inside hidden subtrees).
fn unrendered(dom: &Dom, styles: &ComputedStyles, e: NodeId) -> bool {
    let Some(el) = dom.element(e) else {
        return false;
    };
    if el.namespace != Some(Namespace::Html) {
        return false;
    }
    match styles.element_styles(e) {
        None => {
            // Unstyled: inside a `display: none` subtree if some HTML
            // ancestor is `display: none` (else it is not styled for
            // another reason; be conservative).
            dom.ancestors(e).any(|a| {
                dom.element(a).is_some()
                    && styles
                        .element_styles(a)
                        .is_some_and(|s| s.primary.display == Display::None)
            })
        }
        Some(s) => s.primary.display == Display::None,
    }
}

/// Whether `n` is an `<svg>` root (an SVG-namespace `svg` element: a
/// replaced box).
fn is_svg_root(dom: &Dom, n: NodeId) -> bool {
    dom.element(n)
        .is_some_and(|e| e.namespace == Some(Namespace::Svg) && &*e.local_name == "svg")
}

/// Whether node `n` is inside the content of an `<svg>` root: rendered
/// into the root's replaced box at paint (from the DOM and the styles),
/// never laid out as boxes of the document (`<foreignObject>` content
/// included).
fn in_svg_content(dom: &Dom, n: NodeId) -> bool {
    dom.ancestors(n).any(|a| is_svg_root(dom, a))
}

/// Whether node `n` is a `<select>` or inside one: the widget is measured
/// from its options' text and attributes whatever their styles (an option's
/// label is the text of all its descendants, hidden ones included).
fn in_select(dom: &Dom, n: NodeId) -> bool {
    std::iter::once(n)
        .chain(dom.ancestors(n))
        .any(|a| dom.is_html_element(a, "select"))
}

/// Whether the node `n`, now inserted under `parent`, adds no boxes.
fn insertion_invisible(dom: &Dom, styles: &ComputedStyles, n: NodeId, parent: NodeId) -> bool {
    if !dom.contains(n) || dom.parent(n) != Some(parent) {
        // Moved or removed again: a removal shows up as its own change.
        return true;
    }
    match dom.data(n) {
        NodeData::Comment(_) | NodeData::ProcessingInstruction { .. } => true,
        NodeData::Element(e) => {
            e.namespace == Some(Namespace::Html)
                && styles
                    .element_styles(n)
                    .is_some_and(|s| s.primary.display == Display::None)
        }
        _ => false,
    }
}

/// Whether the DOM changes since `since` may change the layout built for
/// `document` at that version, given the new `styles` (conservative: `true`
/// when unsure).
#[cfg(test)]
pub(crate) fn changes_affect_layout(
    dom: &Dom,
    document: NodeId,
    since: u64,
    styles: &ComputedStyles,
) -> bool {
    layout_change(dom, document, since, styles).is_some()
}

/// The first DOM change since `since` that may change the layout built for
/// `document` at that version (a description for traces), or `None`.
pub(crate) fn layout_change(
    dom: &Dom,
    document: NodeId,
    since: u64,
    styles: &ComputedStyles,
) -> Option<String> {
    let Some(changes) = dom.changes_since(since) else {
        return Some("the change log does not reach back".into());
    };
    let name = |n: NodeId| {
        dom.element(n)
            .map_or_else(|| "?".to_owned(), |e| e.local_name.to_string())
    };
    // Nodes of this document that are in the tree now (changes to
    // detached nodes show up again when they are inserted).
    let here =
        |n: NodeId| dom.contains(n) && dom.node_document(n) == document && dom.is_connected(n);
    let mut i = 0;
    while i < changes.len() {
        let change = changes[i].1;
        i += 1;
        match change {
            DomChange::Data(n) => {
                if !here(n) {
                    continue;
                }
                // Inside an `<svg>` root: painted, not laid out.
                if in_svg_content(dom, n) {
                    continue;
                }
                if in_select(dom, n) {
                    return Some("a change inside a <select>".into());
                }
                match dom.data(n) {
                    NodeData::Element(e) => {
                        if unrendered(dom, styles, n) {
                            continue;
                        }
                        // Light-DOM children of a shadow host: the `slot`
                        // attribute decides where (and whether) they render.
                        if dom.parent(n).is_some_and(|p| dom.shadow_root(p).is_some()) {
                            return Some(format!(
                                "an attribute of <{}> in a shadow host",
                                e.local_name
                            ));
                        }
                        if attributes_matter(e)
                            || dom.ancestors(n).any(|a| {
                                dom.element(a)
                                    .is_some_and(|ae| ae.namespace != Some(Namespace::Html))
                            })
                        {
                            return Some(format!("an attribute of <{}>", e.local_name));
                        }
                    }
                    NodeData::Comment(_) | NodeData::ProcessingInstruction { .. } => {}
                    NodeData::Text(_) => {
                        let hidden = dom.parent(n).is_some_and(|p| {
                            dom.element(p).is_some() && unrendered(dom, styles, p)
                        });
                        if !hidden {
                            return Some(format!(
                                "text in <{}>",
                                dom.parent(n).map(name).unwrap_or_default()
                            ));
                        }
                    }
                    _ => return Some("a document or doctype change".into()),
                }
            }
            DomChange::Children(p) => {
                if !here(p) {
                    continue;
                }
                // Children of an `<svg>` root or inside its content (the
                // `Inserted` changes that follow are judged on their own).
                if is_svg_root(dom, p) || in_svg_content(dom, p) {
                    continue;
                }
                if dom.element(p).is_some() && in_select(dom, p) {
                    return Some(format!("children of <{}> inside a <select>", name(p)));
                }
                if dom.element(p).is_none() || !unrendered(dom, styles, p) {
                    // An insertion is logged as `Children(parent)` and then
                    // `Inserted(node)`; anything else is a removal.
                    match changes.get(i) {
                        Some(&(_, DomChange::Inserted(n)))
                            if dom.element(p).is_some()
                                && insertion_invisible(dom, styles, n, p) =>
                        {
                            i += 1;
                        }
                        Some(&(_, DomChange::Inserted(n))) => {
                            return Some(format!("<{}> inserted into <{}>", name(n), name(p)));
                        }
                        _ => return Some(format!("a child removed from <{}>", name(p))),
                    }
                }
            }
            // Judged with the `Children` change logged before it.
            DomChange::Removed { .. } => {}
            DomChange::Inserted(n) => {
                if !here(n) {
                    continue;
                }
                let Some(p) = dom.parent(n) else { continue };
                if in_svg_content(dom, n) {
                    continue;
                }
                if in_select(dom, p) {
                    return Some(format!("<{}> inserted inside a <select>", name(n)));
                }
                if dom.element(p).is_none() {
                    return Some("a node inserted outside an element".into());
                }
                if !unrendered(dom, styles, p) && !insertion_invisible(dom, styles, n, p) {
                    return Some(format!("<{}> inserted into <{}>", name(n), name(p)));
                }
            }
        }
    }
    None
}

/// Whether the DOM changes since `since` may change the `<image>` elements
/// of inline SVG (which load like CSS images): an `image` element changed
/// or inserted (or inside an inserted subtree), or something removed.
pub(crate) fn svg_images_may_change(dom: &Dom, since: u64) -> bool {
    let Some(changes) = dom.changes_since(since) else {
        return true;
    };
    let is_image = |n: NodeId| {
        dom.element(n)
            .is_some_and(|e| e.namespace == Some(Namespace::Svg) && &*e.local_name == "image")
    };
    changes.iter().any(|&(_, c)| match c {
        DomChange::Data(n) => dom.contains(n) && is_image(n),
        DomChange::Inserted(n) => {
            !dom.contains(n) || is_image(n) || dom.descendants(n).any(is_image)
        }
        DomChange::Removed { .. } => true,
        DomChange::Children(_) => false,
    })
}

fn pseudos(s: &ElementStyles) -> [(Option<PseudoElement>, Option<&Arc<ComputedValues>>); 5] {
    [
        (None, Some(&s.primary)),
        (Some(PseudoElement::Before), s.before.as_ref()),
        (Some(PseudoElement::After), s.after.as_ref()),
        (Some(PseudoElement::Marker), s.marker.as_ref()),
        (Some(PseudoElement::Backdrop), s.backdrop.as_ref()),
    ]
}

/// What a change of an element's computed values needs, by its effect
/// (as engines classify style changes): nothing, a repaint, or layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StyleChangeEffect {
    /// Equal values.
    None,
    /// Only painting reads the properties that changed (the fragments get
    /// the new values; inherited ones reach the descendants through their
    /// own changes and anonymous boxes through
    /// `rustomium_layout::restyle_fragments_inheriting`).
    Paint,
    /// Boxes or geometry may change.
    Layout,
}

/// Classifies the change from `a` to `b` (see [`paint_only_difference`]).
pub(crate) fn style_change_effect(a: &ComputedValues, b: &ComputedValues) -> StyleChangeEffect {
    if a == b {
        StyleChangeEffect::None
    } else if paint_only_difference(a, b) {
        StyleChangeEffect::Paint
    } else {
        StyleChangeEffect::Layout
    }
}

/// Whether `a` and `b` differ only in properties layout does not read:
/// background and border colours (not of borders in collapsed-border
/// tables, whose segments hold resolved colours), background layers, masks and shadows,
/// opacity, outlines, cursor, pointer events, transforms of boxes that
/// stay transformed (a transformed box contains positioned descendants),
/// the colour of text decorations (see [`StyleDiff::decorating`]), and the
/// inherited `color`, `visibility` (not `collapse`, which
/// tables and flex containers lay out), `text-shadow`, `-webkit-text-stroke`
/// and `caret-color`.
/// Descendants inheriting such a value differ the same way and are judged
/// on their own.
pub(crate) fn paint_only_difference(a: &ComputedValues, b: &ComputedValues) -> bool {
    use rustomium_style::computed::{BorderCollapse, Visibility};
    let mut x = b.clone();
    x.background_color = a.background_color;
    x.opacity = a.opacity;
    x.cursor = a.cursor;
    x.pointer_events = a.pointer_events;
    x.outline = a.outline;
    let separate = a.border_collapse == BorderCollapse::Separate;
    for (x, a) in [
        (&mut x.border.top, &a.border.top),
        (&mut x.border.right, &a.border.right),
        (&mut x.border.bottom, &a.border.bottom),
        (&mut x.border.left, &a.border.left),
    ] {
        if separate || (a.width == 0.0 && x.width == 0.0) {
            x.color = a.color;
        }
    }
    x.color = a.color;
    x.color_exact = a.color_exact.clone();
    x.text_decoration_color = a.text_decoration_color;
    if a.visibility != Visibility::Collapse && b.visibility != Visibility::Collapse {
        x.visibility = a.visibility;
    }
    x.text_shadow = a.text_shadow.clone();
    x.text_stroke_width = a.text_stroke_width;
    x.text_stroke_color = a.text_stroke_color;
    x.caret_color = a.caret_color;
    // Which inherited properties the element sets itself (`<use>` and
    // SVG painting read it; set with `color` or `visibility`).
    if a.svg.specified != b.svg.specified {
        let mut svg = (*x.svg).clone();
        svg.specified = a.svg.specified;
        x.svg = Arc::new(svg);
    }
    if a.backgrounds.decoration_break_clone == b.backgrounds.decoration_break_clone {
        x.backgrounds = a.backgrounds.clone();
    }
    // A transformed box contains its positioned descendants: only changes
    // between two transforms (the fragments' matrices and the scrollable
    // size are recomputed).
    if a.transforms.is_transformed() == b.transforms.is_transformed() {
        x.transforms = a.transforms.clone();
    }
    // Blend modes and isolation; backdrop filters and `will-change` that
    // keep containing positioned descendants or not (as transforms do).
    let contains = |c: &rustomium_style::compositing::CompositingValues| {
        (
            c.backdrop_filter.is_some(),
            c.will_change_containing_block(),
        )
    };
    if contains(&a.compositing) == contains(&b.compositing) {
        x.compositing = a.compositing.clone();
    }
    x == *a
}

/// Whether the root or `<body>` gives the canvas the same background with
/// the values `a` and `b` (what layout reads of them for it).
fn same_canvas(a: &ComputedValues, b: &ComputedValues) -> bool {
    a.background_color == b.background_color
        && (Arc::ptr_eq(&a.backgrounds, &b.backgrounds) || a.backgrounds == b.backgrounds)
}

/// The first differing field of two computed values (for traces; only
/// with `RUSTOMIUM_TRACE_RENDERER` set, the formatting is not free).
fn first_difference(a: &ComputedValues, b: &ComputedValues) -> String {
    static TRACE: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some());
    if !*TRACE {
        return "a property".into();
    }
    let (a, b) = (format!("{a:#?}"), format!("{b:#?}"));
    a.lines()
        .zip(b.lines())
        .find(|(x, y)| x != y)
        .map_or_else(String::new, |(x, y)| {
            format!("{} -> {}", x.trim(), y.trim())
        })
}

/// How the styles of a document changed between two resolves.
#[derive(Debug, Default)]
pub(crate) struct StyleDiff {
    /// Equal values in different allocations: (element, pseudo, old value).
    pub(crate) equal: Vec<(NodeId, Option<PseudoElement>, Arc<ComputedValues>)>,
    /// Paint-only changes by (element, pseudo): (old value, new value).
    pub(crate) paint_only: PaintChanges,
    /// The elements (or whose pseudo-elements) the color of whose text
    /// decoration changed: the text below them holds it.
    pub(crate) decorating: Vec<NodeId>,
}

/// Values of an element or pseudo-element: (old, new). (Looked up for
/// every fragment of the layout: the fast hasher of node ids.)
pub(crate) type PaintChanges = std::collections::HashMap<
    (NodeId, Option<PseudoElement>),
    (Arc<ComputedValues>, Arc<ComputedValues>),
    std::hash::BuildHasherDefault<rustomium_dom::NodeIdHasher>,
>;

/// Compares the styles of every element of `document`: an error (naming the
/// element, for traces) if some element's boxes may change (a change
/// classified [`StyleChangeEffect::Layout`], a pseudo-element or an
/// element with boxes coming or going), else what differs. Changed
/// backgrounds of the root and `<body>` count as layout changes (they
/// become the canvas colour at layout). Elements inside `<svg>` roots are not
/// compared: they have no boxes (their values are read at paint).
pub(crate) fn compare_styles(
    dom: &Dom,
    document: NodeId,
    old: &ComputedStyles,
    new: &ComputedStyles,
) -> Result<StyleDiff, String> {
    let root = dom.document_element(document);
    let body = root.and_then(|r| {
        dom.children(r)
            .find(|&c| dom.element(c).is_some_and(|e| e.is_html("body")))
    });
    let mut diff = StyleDiff::default();
    // After an incremental restyle, the elements whose styles were set or
    // removed since `old` (the others hold `old`'s values); else all of
    // them. Shadow trees are styled too (and `:host` rules follow their
    // host).
    let restyled = old.styles_epoch().and_then(|e| new.changed_since(e));
    let journal = restyled.is_some();
    let nodes: Box<dyn Iterator<Item = NodeId>> = if let Some(mut list) = restyled {
        list.sort_unstable_by_key(|n| (n.index(), n.generation()));
        list.dedup();
        // (The nodes a walk of the document would visit.)
        Box::new(
            list.into_iter()
                .filter(move |&n| dom.contains(n) && dom.shadow_including_root(n) == document),
        )
    } else if dom.has_shadow_roots() {
        Box::new(dom.shadow_including_descendants(document).into_iter())
    } else {
        Box::new(dom.descendants(document))
    };
    let what = |n: NodeId, why: &str| {
        let e = dom.element(n).expect("element");
        match e.attribute("id") {
            Some(id) => format!("<{}#{id}>: {why}", e.local_name),
            None => format!("<{}>: {why}", e.local_name),
        }
    };
    // Elements inside `<svg>` roots: no boxes, their values are read at
    // paint (any change is a repaint).
    // (In tree order, from the parents seen; from the journal, by walking
    // up, with what the walks found kept by parent.)
    let mut svg_content: rustomium_dom::NodeSet = Default::default();
    let mut svg_parent: std::collections::HashMap<NodeId, bool> = Default::default();
    // (Elements alike share their old and their new values: each pair is
    // compared once.)
    let mut effects: std::collections::HashMap<(usize, usize), StyleChangeEffect> =
        Default::default();
    let mut effect_of = |x: &Arc<ComputedValues>, y: &Arc<ComputedValues>| {
        *effects
            .entry((Arc::as_ptr(x) as usize, Arc::as_ptr(y) as usize))
            .or_insert_with(|| style_change_effect(x, y))
    };
    let mut inside_svg = |p: NodeId| -> bool {
        if let Some(&known) = svg_parent.get(&p) {
            return known;
        }
        let inside = is_svg_root(dom, p) || in_svg_content(dom, p);
        svg_parent.insert(p, inside);
        inside
    };
    for n in nodes {
        if dom.element(n).is_none() {
            continue;
        }
        if let Some(p) = dom.parent(n) {
            let inside = if journal {
                dom.element(p).is_some() && inside_svg(p)
            } else {
                is_svg_root(dom, p) || svg_content.contains(&p)
            };
            if inside {
                svg_content.insert(n);
                continue;
            }
        }
        match (old.element_styles(n), new.element_styles(n)) {
            (None, None) => {}
            (Some(s), None) | (None, Some(s)) => {
                if s.primary.display != Display::None {
                    return Err(what(n, "boxes come or go"));
                }
            }
            (Some(a), Some(b)) => {
                if a.selection != b.selection {
                    return Err(what(n, "::selection"));
                }
                for ((pseudo, x), (_, y)) in pseudos(a).into_iter().zip(pseudos(b)) {
                    match (x, y) {
                        (None, None) => {}
                        (Some(x), Some(y)) => {
                            if Arc::ptr_eq(x, y) {
                                continue;
                            }
                            match effect_of(x, y) {
                                StyleChangeEffect::None => {
                                    diff.equal.push((n, pseudo, x.clone()));
                                }
                                StyleChangeEffect::Paint
                                    if (Some(n) != root && Some(n) != body)
                                        || same_canvas(x, y) =>
                                {
                                    if x.text_decoration_color != y.text_decoration_color
                                        && x.text_decoration_line != Default::default()
                                    {
                                        diff.decorating.push(n);
                                    }
                                    diff.paint_only.insert((n, pseudo), (x.clone(), y.clone()));
                                }
                                _ => {
                                    return Err(what(
                                        n,
                                        &format!("{} changed", first_difference(x, y)),
                                    ));
                                }
                            }
                        }
                        _ => return Err(what(n, "a pseudo-element comes or goes")),
                    }
                }
            }
        }
    }
    Ok(diff)
}

/// Points `new`'s computed values at `old`'s shared ones wherever they are
/// equal in different allocations (after a full restyle, or elements that
/// were restyled to the same values), so the box tree of an incremental
/// relayout finds unchanged boxes by pointer and the fragments of kept
/// subtrees hold the same values as the styles.
pub(crate) fn adopt_equal_values(
    dom: &Dom,
    document: NodeId,
    old: &ComputedStyles,
    new: &mut ComputedStyles,
) {
    // After an incremental restyle, only the elements it restyled can
    // differ by pointer (the others kept `old`'s values).
    let restyled = old.styles_epoch().and_then(|e| new.changed_since(e));
    let nodes: Box<dyn Iterator<Item = NodeId>> = if let Some(mut list) = restyled {
        list.sort_unstable_by_key(|n| (n.index(), n.generation()));
        list.dedup();
        Box::new(
            list.into_iter()
                .filter(move |&n| dom.contains(n) && dom.node_document(n) == document),
        )
    } else if dom.has_shadow_roots() {
        Box::new(dom.shadow_including_descendants(document).into_iter())
    } else {
        Box::new(dom.descendants(document))
    };
    let mut equal = Vec::new();
    for n in nodes {
        if dom.element(n).is_none() {
            continue;
        }
        let (Some(a), Some(b)) = (old.element_styles(n), new.element_styles(n)) else {
            continue;
        };
        for ((pseudo, x), (_, y)) in pseudos(a).into_iter().zip(pseudos(b)) {
            if let (Some(x), Some(y)) = (x, y)
                && !Arc::ptr_eq(x, y)
                && **x == **y
            {
                equal.push((n, pseudo, x.clone()));
            }
        }
    }
    for (n, pseudo, style) in equal {
        new.set_style(n, pseudo, style);
    }
}

/// If every element of `document` has the same computed styles in `new`
/// as in `old` (elements without boxes aside), points `new` at `old`'s
/// shared values where they are equal (fragments hold those) and returns
/// `true`.
#[cfg(test)]
pub(crate) fn adopt_equal_styles(
    dom: &Dom,
    document: NodeId,
    old: &ComputedStyles,
    new: &mut ComputedStyles,
) -> bool {
    match compare_styles(dom, document, old, new) {
        Ok(d) if d.paint_only.is_empty() => {
            for (n, pseudo, style) in d.equal {
                new.set_style(n, pseudo, style);
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_style::{ResolveOptions, Stylist};

    fn parse(html: &str) -> (Dom, NodeId) {
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, html, rustomium_dom::ParseOptions::default());
        (dom, document)
    }

    fn element(dom: &mut Dom, doc: NodeId, name: &str) -> NodeId {
        dom.create_element(doc, Some(Namespace::Html), None, name, Vec::new())
    }

    fn resolve(stylist: &mut Stylist, dom: &Dom, document: NodeId) -> ComputedStyles {
        let device = crate::document::device(crate::protocol::Viewport {
            width: 800.0,
            height: 600.0,
            scale: 1.0,
            dark: false,
        });
        stylist.resolve_with(dom, document, &device, ResolveOptions::default())
    }

    fn find(dom: &Dom, document: NodeId, id: &str) -> NodeId {
        dom.descendants(document)
            .find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("id") == Some(id))
            })
            .expect("element")
    }

    /// Applies `change` and reports (changes affect layout, styles equal).
    fn check(html: &str, change: impl FnOnce(&mut Dom, NodeId)) -> (bool, bool) {
        let (mut dom, document) = parse(html);
        let mut stylist = Stylist::new();
        let old = resolve(&mut stylist, &dom, document);
        let since = dom.version();
        change(&mut dom, document);
        let mut new = resolve(&mut stylist, &dom, document);
        let affects = changes_affect_layout(&dom, document, since, &new);
        let equal = adopt_equal_styles(&dom, document, &old, &mut new);
        (affects, equal)
    }

    const PAGE: &str = "<!doctype html><style>.big{width:500px} [data-x=on]{color:red}</style>\
        <body><div id=a>text</div><div id=h style=display:none><span id=s>x</span></div>\
        <ul><li id=li>1</li></ul><img id=img></body>";

    #[test]
    fn unused_attribute_keeps_layout() {
        let (affects, equal) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            dom.set_attribute(a, "data-y", "1");
        });
        assert!(!affects);
        assert!(equal);
    }

    #[test]
    fn class_with_layout_rule_relays_out() {
        let (affects, equal) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            dom.set_attribute(a, "class", "big");
        });
        assert!(!affects, "the attribute alone is invisible to layout");
        assert!(!equal, "but the styles differ");
    }

    #[test]
    fn paint_only_style_change_is_not_equal() {
        let (_, equal) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            dom.set_attribute(a, "data-x", "on");
        });
        assert!(!equal);
    }

    #[test]
    fn layout_attributes_relay_out() {
        for id in ["li", "img"] {
            let (affects, _) = check(PAGE, |dom, d| {
                let n = find(dom, d, id);
                dom.set_attribute(n, "width", "10");
            });
            assert!(affects, "{id}");
        }
    }

    #[test]
    fn text_and_removals_relay_out() {
        let (affects, _) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            let t = dom.first_child(a).expect("text");
            dom.replace_data(t, 0, 4, "other");
        });
        assert!(affects);
        let (affects, _) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            dom.remove(a);
        });
        assert!(affects);
    }

    #[test]
    fn hidden_subtree_changes_keep_layout() {
        let (affects, equal) = check(PAGE, |dom, d| {
            let s = find(dom, d, "s");
            let t = dom.first_child(s).expect("text");
            dom.replace_data(t, 0, 1, "changed");
            let h = find(dom, d, "h");
            let p = element(dom, d, "p");
            dom.append_child(h, p).expect("appended");
            dom.remove(s);
        });
        assert!(!affects);
        assert!(equal);
    }

    #[test]
    fn shadow_host_children_attributes_relay_out() {
        let shadow = |dom: &mut Dom, d: NodeId| {
            let a = find(dom, d, "a");
            let root = dom.attach_shadow_root(
                a,
                rustomium_dom::ShadowRootData::new(a, rustomium_dom::ShadowRootMode::Open),
            );
            let slot = element(dom, d, "slot");
            dom.append_child(root, slot).expect("appended");
            let child = element(dom, d, "span");
            dom.append_child(a, child).expect("appended");
            child
        };
        let (mut dom, document) = parse(PAGE);
        let child = shadow(&mut dom, document);
        let mut stylist = Stylist::new();
        resolve(&mut stylist, &dom, document);
        let since = dom.version();
        dom.set_attribute(child, "slot", "other");
        let styles2 = resolve(&mut stylist, &dom, document);
        assert!(changes_affect_layout(&dom, document, since, &styles2));
        // Other elements still keep the layout.
        let since = dom.version();
        let body = dom.parent(find(&dom, document, "a")).expect("body");
        dom.set_attribute(body, "data-x", "1");
        let styles3 = resolve(&mut stylist, &dom, document);
        assert!(!changes_affect_layout(&dom, document, since, &styles3));
    }

    #[test]
    fn inserting_hidden_elements_keeps_layout() {
        let (affects, equal) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            let body = dom.parent(a).expect("body");
            let script = element(dom, d, "script");
            dom.append_child(body, script).expect("appended");
            let c = dom.create_comment(d, "c");
            dom.append_child(body, c).expect("appended");
        });
        assert!(!affects);
        assert!(equal);
        let (affects, _) = check(PAGE, |dom, d| {
            let a = find(dom, d, "a");
            let body = dom.parent(a).expect("body");
            let div = element(dom, d, "div");
            dom.append_child(body, div).expect("appended");
        });
        assert!(affects);
    }

    /// A select is measured from its options' text, hidden descendants
    /// included: a `display: none` element with text inserted into an
    /// option, an attribute or text change inside a hidden option, all
    /// relay out. (Fuzz seed 481: a `<dialog>` inserted into an option.)
    #[test]
    fn changes_inside_a_select_relay_out() {
        const SELECT: &str = "<!doctype html><body><select>            <option id=o>one</option><option id=h style=display:none>two</option>            </select></body>";
        let (affects, _) = check(SELECT, |dom, d| {
            let o = find(dom, d, "o");
            let dialog = element(dom, d, "dialog");
            let t = dom.create_text(d, " longer label");
            dom.append_child(dialog, t).expect("appended");
            dom.append_child(o, dialog).expect("appended");
        });
        assert!(affects);
        let (affects, _) = check(SELECT, |dom, d| {
            let h = find(dom, d, "h");
            dom.set_attribute(h, "label", "a much longer label");
        });
        assert!(affects);
        let (affects, _) = check(SELECT, |dom, d| {
            let h = find(dom, d, "h");
            let t = dom.first_child(h).expect("text");
            dom.replace_data(t, 0, 3, "a much longer label");
        });
        assert!(affects);
    }
}
