//! Where the elements of an inline `<svg>` are, for scripts: bounding
//! boxes, transformations to the viewport and to the root, and the
//! positions of the characters of text (`getBBox()`, `getCTM()`,
//! `getScreenCTM()` and `SVGTextContentElement`, SVG 2 §4.6 and §11.11).
//!
//! It walks from the root to the element with the state the renderer
//! would have there, so the answers are what is drawn.

use std::rc::Rc;

use rustomium_dom::{Dom, Namespace, NodeId};
use rustomium_gfx::{Affine, Point, Rect};
use rustomium_style::computed::{Display, StyleLookup};

use crate::render::{Renderer, State, Style, size_or};
use crate::{IdMap, RenderOptions, parse, text};

/// Where one UTF-16 code unit of a text element is, in its user space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharGeometry {
    /// The current text position before the character.
    pub start: Point,
    /// The current text position after it.
    pub end: Point,
    /// The box of its glyph cell (its advance by the font's ascent and
    /// descent), before the rotation.
    pub extent: Rect,
    /// The rotation of the glyph, in degrees.
    pub rotation: f32,
    /// Its advance (0 for the second unit of a surrogate pair).
    pub advance: f32,
}

/// The characters of a text content element.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TextGeometry {
    /// The addressable characters (as UTF-16 code units).
    pub chars: Vec<CharGeometry>,
    /// The sum of the advances, or the element's `textLength`.
    pub length: f32,
}

/// Where an element is.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementGeometry {
    /// The object bounding box (fill geometry only) in the element's user
    /// space; `None` if it has none (an empty group or path).
    pub bbox: Option<Rect>,
    /// User space to the coordinate system of the nearest viewport
    /// element (that of the element itself for the root).
    pub to_viewport: Affine,
    /// User space to the box the root is drawn in.
    pub to_root: Affine,
    /// The characters, for text content elements.
    pub text: Option<Rc<TextGeometry>>,
    /// Whether it is drawn where it is in the tree: not `display: none`
    /// or part of a `<defs>`, a `<clipPath>` and the like.
    pub rendered: bool,
}

fn is_svg(dom: &Dom, n: NodeId, name: Option<&str>) -> bool {
    dom.element(n).is_some_and(|e| {
        e.namespace == Some(Namespace::Svg) && name.is_none_or(|name| &*e.local_name == name)
    })
}

/// The outermost `<svg>` of the SVG fragment `node` is in (itself if it is
/// one); `None` if there is none.
pub fn outermost_svg(dom: &Dom, node: NodeId) -> Option<NodeId> {
    let mut found = None;
    let mut cur = Some(node);
    while let Some(n) = cur {
        if !is_svg(dom, n, None) || is_svg(dom, n, Some("foreignObject")) && n != node {
            break;
        }
        if is_svg(dom, n, Some("svg")) {
            found = Some(n);
        }
        cur = dom.parent(n);
    }
    found
}

/// The geometry of `node`, an element of the inline `<svg>` `root`
/// ([`outermost_svg`]) which is drawn in a `width` × `height` box: what it
/// has or would have if it were rendered. `None` if it is not in `root`.
/// `texts` keeps the last text element between calls.
#[allow(clippy::too_many_arguments)]
pub fn element_geometry(
    dom: &Dom,
    root: NodeId,
    styles: &dyn StyleLookup,
    ids: &IdMap,
    width: f32,
    height: f32,
    options: &RenderOptions<'_>,
    node: NodeId,
    texts: &mut text::TextCache,
) -> Option<ElementGeometry> {
    let mut path = Vec::new();
    let mut cur = node;
    while cur != root {
        path.push(cur);
        cur = dom.parent(cur)?;
    }
    let mut r = Renderer::new(dom, styles, ids, options);
    let mut style = r.style_for(root, None, false);
    let mut rendered = style.cv.display != Display::None;
    let mut drawn = true;
    let mut st = State {
        vw: parse::sane(width),
        vh: parse::sane(height),
        ctm: Affine::IDENTITY,
        instance: false,
        lum: false,
        context: None,
        hit: None,
    };
    let port = Rect::new(0.0, 0.0, st.vw, st.vh);
    let mut to_viewport = enter_viewport(dom, root, &mut st, port);
    let mut outer = Affine::IDENTITY;
    let mut in_text: Option<(NodeId, Style)> = None;
    let mut bbox = None;
    if path.is_empty() {
        bbox = r.bbox(root, &style, &st);
    }
    while let Some(n) = path.pop() {
        let e = dom.element(n)?;
        let own = r.style_for(n, Some(&style), false);
        // (What is not drawn itself has no box; what is in it has.)
        drawn = own.cv.display != Display::None
            && crate::render::is_active(dom, n)
            && !matches!(
                &*e.local_name,
                "defs"
                    | "symbol"
                    | "clipPath"
                    | "mask"
                    | "marker"
                    | "pattern"
                    | "linearGradient"
                    | "radialGradient"
                    | "filter"
            );
        rendered &= drawn;
        // Parts of a text element are laid out with it, in its space.
        if in_text.is_none() {
            let local = r.local_transform(n, e, &own, &st);
            st.ctm = st.ctm * local;
            to_viewport = to_viewport * local;
            if &*e.local_name == "text" {
                in_text = Some((n, own.clone()));
            }
        }
        if is_svg(dom, n, Some("svg")) {
            let (x, y) = (st.x(own.svg.x), st.y(own.svg.y));
            let w = size_or(own.cv.width, st.vw, st.vw);
            let h = size_or(own.cv.height, st.vh, st.vh);
            // (The box of its content is in the space its `viewBox` makes.)
            outer = to_viewport;
            to_viewport = enter_viewport(dom, n, &mut st, Rect::new(x, y, x + w, y + h));
        }
        if path.is_empty() && in_text.is_none() {
            bbox = r.bbox(n, &own, &st);
        }
        style = own;
    }
    if node != root && is_svg(dom, node, Some("svg")) {
        // The matrix of a viewport element goes to the viewport around it.
        to_viewport = outer * to_viewport;
    }
    let text = in_text.and_then(|(t, s)| {
        let g = text::text_geometry(&mut r, t, &s, &st, node, texts)?;
        bbox = g.1;
        Some(g.0)
    });
    Some(ElementGeometry {
        bbox: bbox.filter(|_| drawn),
        to_viewport,
        to_root: st.ctm,
        text,
        rendered,
    })
}

/// Makes `st` the state inside the viewport element `n` whose viewport is
/// `port`; the transform its `viewBox` makes.
fn enter_viewport(dom: &Dom, n: NodeId, st: &mut State, port: Rect) -> Affine {
    let attr = |name: &str| dom.element(n).and_then(|e| e.attribute_ns(None, name));
    let t = match attr("viewBox").and_then(parse::view_box) {
        Some(vb) => {
            let ar = parse::aspect_ratio(attr("preserveAspectRatio").unwrap_or(""));
            (st.vw, st.vh) = (vb.width(), vb.height());
            parse::view_box_transform(vb, ar, port)
        }
        None => {
            (st.vw, st.vh) = (port.width(), port.height());
            Affine::translate(port.x0, port.y0)
        }
    };
    st.ctm = st.ctm * t;
    t
}
