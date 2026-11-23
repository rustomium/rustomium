//! Box tree and layout: block, inline, float, positioned, flex, grid and
//! table layout, plus transforms and aspect ratios.
//!
//! Pipeline (architecture spec §4.3):
//!
//! 1. [`BoxTree::build`] turns the DOM plus computed styles
//!    ([`StyleLookup`], decision D-13) into a box tree: block containers,
//!    inline boxes, text runs, anonymous blocks, `::before`/`::after`,
//!    list markers, `<br>` and replaced elements.
//! 2. [`layout`] lays the tree out against the viewport and returns an
//!    immutable [`FragmentTree`]: box fragments with border/padding/margin
//!    edges, line boxes and shaped text fragments carrying glyph runs.
//! 3. [`FragmentTree`] answers queries: [`FragmentTree::hit_test`],
//!    [`FragmentTree::border_boxes`] / [`FragmentTree::bounding_box`], the
//!    scrollable [`FragmentTree::document_size`], and a text
//!    [`FragmentTree::dump`] for golden tests.
//!
//! Supported: block layout with margin collapsing and clearance (CSS 2
//! §8.3.1, §9.5.2, §10.3, §10.6), min/max sizes and `box-sizing`, floats,
//! inline layout (white-space processing, `text-transform`, UAX #14 line
//! breaking with `overflow-wrap` fallback, inline box edges across lines,
//! `line-height`, `vertical-align`, `text-align` incl. `justify`,
//! `text-indent`, basic bidi), inline-blocks with shrink-to-fit widths,
//! relative/absolute/fixed positioning, `overflow` clip boxes, flex layout
//! (CSS Flexbox 1 §9, module `flex`) and table layout (CSS 2 §17 with the
//! HTML table rules: anonymous table objects, automatic and fixed column
//! widths, `colspan`/`rowspan`, separated and collapsed borders, captions,
//! cell `vertical-align`; module `table`), grid layout (CSS Grid 2:
//! placement incl. auto-placement and `dense`, the track sizing algorithm,
//! alignment, abspos grid areas; module `grid`), CSS Transforms (used
//! matrices on fragments, honoured by hit testing, [`FragmentTree::border_boxes`]
//! and the scrollable extent; transformed boxes contain fixed/absolute
//! descendants; module `transform`) and `aspect-ratio` for boxes and
//! replaced elements, including content with a natural ratio but no natural
//! size ([`NaturalDimensions`]). Font ascent/descent/line gap are
//! rounded to whole pixels as in Blink, so `line-height: normal` is integral.
//!
//! Not yet: subgrid (laid out as `none`), 3D rendering of transforms
//! (flattened to 2D), `writing-mode`,
//! scrolling of inner boxes, `position: sticky` offsets, inline boxes as
//! containing blocks for absolutely positioned descendants, fragmentation,
//! incremental relayout.
//!
//! Robustness: layout never panics on malformed input, box nesting is
//! bounded by [`MAX_DEPTH`] (deeper content is flattened into inline text),
//! and line breaking is linear in paragraph length.

#![forbid(unsafe_code)]

mod block;
mod box_tree;
mod context;
mod flex;
mod float;
mod fonts;
mod fragment;
mod geom;
mod grid;
mod inline;
mod intrinsic;
mod positioned;
mod replaced;
mod sizing;
mod table;
pub mod testing;
mod transform;

use std::sync::Arc;

use rustomium_dom::{Dom, NodeData, NodeId};
use rustomium_style::computed::{ComputedValues, Rgba, StyleLookup};
use rustomium_text::FontContext;

pub use box_tree::{
    BoxId, BoxKind, BoxTree, IntrinsicSizes, LayoutBox, MAX_DEPTH, NaturalDimensions,
    PseudoElement, Replaced, ReplacedKind, TextDecoration, WidgetSize,
};
pub use fonts::text_style;
pub use fragment::{
    BoxFragment, BoxFragmentKind, CollapsedBorderSegment, Fragment, FragmentTree, HitTestResult,
    LegendGap, LineFragment, PositionedGlyph, TextFragment, TextOffsets, TextRun,
};
pub use geom::{Edges, Point, Rect, Size};
pub use replaced::IMAGE_PLACEHOLDER;

use block::{Cb, offset_pending};
use context::LayoutContext;
use sizing::AutoWidth;

/// Options for [`layout_with_options`].
#[derive(Clone, Copy)]
pub struct LayoutOptions<'a> {
    /// Viewport size in CSS px (the initial containing block).
    pub viewport: Size,
    /// Natural sizes of replaced elements (images), if known.
    pub intrinsic_sizes: Option<&'a dyn IntrinsicSizes>,
}

impl std::fmt::Debug for LayoutOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutOptions")
            .field("viewport", &self.viewport)
            .field("intrinsic_sizes", &self.intrinsic_sizes.is_some())
            .finish()
    }
}

/// Builds the box tree of `document` and lays it out in a `viewport`.
pub fn layout(
    dom: &Dom,
    document: NodeId,
    styles: &dyn StyleLookup,
    fonts: &mut FontContext,
    viewport: Size,
) -> FragmentTree {
    layout_with_options(
        dom,
        document,
        styles,
        fonts,
        LayoutOptions {
            viewport,
            intrinsic_sizes: None,
        },
    )
}

/// [`layout`] with all options.
pub fn layout_with_options(
    dom: &Dom,
    document: NodeId,
    styles: &dyn StyleLookup,
    fonts: &mut FontContext,
    options: LayoutOptions<'_>,
) -> FragmentTree {
    let tree = BoxTree::build(dom, document, styles, options.intrinsic_sizes);
    layout_box_tree(&tree, dom, fonts, options.viewport)
}

fn sanitize(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0e7)
    } else {
        0.0
    }
}

/// Lays out an already built box tree.
pub fn layout_box_tree(
    tree: &BoxTree,
    dom: &Dom,
    fonts: &mut FontContext,
    viewport: Size,
) -> FragmentTree {
    let viewport = Size::new(sanitize(viewport.width), sanitize(viewport.height));
    let mut ctx = LayoutContext::new(tree, fonts);
    let mut vp = BoxFragment {
        node: None,
        pseudo: None,
        style: Arc::new(ComputedValues::initial()),
        kind: BoxFragmentKind::Viewport,
        rect: Rect::new(0.0, 0.0, viewport.width, viewport.height),
        border: Edges::ZERO,
        padding: Edges::ZERO,
        margin: Edges::ZERO,
        children: Vec::new(),
        baseline: None,
        is_float: false,
        is_abspos: false,
        is_atomic_inline: false,
        background_propagated: false,
        is_flex_item: false,
        is_grid_item: false,
        transform: None,
        borders_collapsed: false,
        collapsed_borders: None,
    };
    let mut canvas_background = Rgba::TRANSPARENT;
    if let Some(root) = tree.root() {
        let root_box = tree.get(root);
        let cb = Cb {
            width: viewport.width,
            height: Some(viewport.height),
            rtl: root_box.style.direction == rustomium_style::computed::Direction::Rtl,
        };
        let style = root_box.style.clone();
        let (mut frag, mut pending) = if root_box.is_formatting_root_kind() {
            let h = block::widths(&mut ctx, root, viewport.width, cb.rtl, AutoWidth::Fill);
            let (mut f, p) = block::layout_bfc_root(&mut ctx, root, &h, cb, None, true);
            f.translate(h.margin_left, f.margin.top);
            (f, p)
        } else {
            let (mut f, p) = block::layout_atomic(&mut ctx, root, cb);
            f.translate(f.margin.left, f.margin.top);
            (f, p)
        };
        let (dx, dy) = block::relative_offset(&style, cb);
        frag.translate(dx, dy);
        offset_pending(&mut pending, frag.rect.x, frag.rect.y);

        // Canvas background (CSS Backgrounds 3 §2.11.2): the root's, or
        // <body>'s for an HTML root with a transparent background.
        frag.background_propagated = true;
        // "Transparent and none": a root with background images keeps them.
        if !style.background_color.is_transparent() || !style.backgrounds.background.is_none() {
            canvas_background = style.background_color;
        } else if let Some(root_node) = root_box.node
            && dom.is_html_element(root_node, "html")
        {
            for child in &mut frag.children {
                if let Fragment::Box(b) = child
                    && let Some(n) = b.node
                    && b.pseudo.is_none()
                    && dom.is_html_element(n, "body")
                {
                    canvas_background = b.style.background_color;
                    b.background_propagated = true;
                    break;
                }
            }
        }
        vp.children.push(Fragment::Box(frag));
        positioned::resolve_all(
            &mut ctx,
            &mut vp,
            pending,
            Rect::new(0.0, 0.0, viewport.width, viewport.height),
        );
    }
    transform::assign(&mut vp, 0);
    let mut extent = (viewport.width, viewport.height);
    for c in &vp.children {
        scroll_extent(c, Point::ZERO, &transform::IDENTITY, &mut extent, 0);
    }
    FragmentTree {
        root: vp,
        viewport,
        document_size: Size::new(extent.0, extent.1),
        canvas_background,
        legend_gaps: std::mem::take(&mut ctx.legend_gaps),
        top_layer: dom.top_layer(),
    }
}

/// Recomputes the scrollable size of the document (after
/// [`restyle_fragments`] changed transforms, which count towards it).
pub fn refresh_document_size(tree: &mut FragmentTree) {
    let viewport = tree.viewport;
    let mut extent = (viewport.width, viewport.height);
    for c in &tree.root.children {
        scroll_extent(c, Point::ZERO, &transform::IDENTITY, &mut extent, 0);
    }
    tree.document_size = Size::new(extent.0, extent.1);
}

/// Accumulates the scrollable overflow extent (CSS Overflow 3 §2.2),
/// skipping content clipped by `overflow` boxes. Transformed boxes count
/// with their transformed bounding box (`acc` maps untransformed document
/// coordinates to the final ones).
fn scroll_extent(
    f: &Fragment,
    origin: Point,
    acc: &transform::Affine,
    extent: &mut (f32, f32),
    depth: usize,
) {
    let r = f.rect().translate(origin.x, origin.y);
    let own;
    let acc = match f {
        Fragment::Box(b) if b.transform.is_some() => {
            own = transform::mul(
                acc,
                &transform::around(
                    b.transform.as_deref().unwrap_or(&transform::IDENTITY),
                    r.origin(),
                ),
            );
            &own
        }
        _ => acc,
    };
    if r.width > 0.0 || r.height > 0.0 {
        let m = transform::map_rect(acc, r);
        extent.0 = extent.0.max(m.right());
        extent.1 = extent.1.max(m.bottom());
    }
    if let Fragment::Box(b) = f
        && b.clips_overflow()
    {
        return;
    }
    if depth > MAX_DEPTH * 4 {
        return;
    }
    for c in f.children() {
        scroll_extent(c, r.origin(), acc, extent, depth + 1);
    }
}

/// The text of a DOM text node, if `node` is one (convenience for callers
/// mapping hit-test results).
pub fn text_of(dom: &Dom, node: NodeId) -> Option<&str> {
    match dom.data(node) {
        NodeData::Text(t) => Some(t),
        _ => None,
    }
}

/// The style lookup of [`restyle_fragments`].
pub type RestyleLookup<'a> = dyn FnMut(NodeId, Option<PseudoElement>, bool, &Arc<ComputedValues>) -> Option<Arc<ComputedValues>>
    + 'a;

/// Replaces the computed values of laid-out fragments without relayout,
/// for animations of properties that don't affect layout (opacity,
/// transforms, colours, shadows). `lookup(node, pseudo, is_text, old)`
/// returns the new style of a fragment generated by `node` (for text, the
/// text node's parent element) whose current style is `old`, or `None` to
/// keep it. Transform matrices are recomputed for restyled boxes.
pub fn restyle_fragments(tree: &mut FragmentTree, dom: &Dom, lookup: &mut RestyleLookup<'_>) {
    fn visit(f: &mut Fragment, dom: &Dom, lookup: &mut RestyleLookup<'_>, depth: usize) {
        if depth > box_tree::MAX_DEPTH * 4 {
            return;
        }
        match f {
            Fragment::Box(b) => visit_box(b, dom, lookup, depth),
            Fragment::Line(l) => {
                for c in &mut l.children {
                    visit(c, dom, lookup, depth + 1);
                }
            }
            Fragment::Text(t) => {
                let owner = match (t.node, t.pseudo) {
                    (Some(n), Some(_)) => Some(n),
                    (Some(n), None) => {
                        if dom.element(n).is_some() {
                            Some(n)
                        } else {
                            dom.parent(n)
                        }
                    }
                    _ => None,
                };
                if let Some(n) = owner
                    && let Some(s) = lookup(n, t.pseudo, true, &t.style)
                {
                    t.style = s;
                }
            }
        }
    }
    fn visit_box(b: &mut BoxFragment, dom: &Dom, lookup: &mut RestyleLookup<'_>, depth: usize) {
        if let Some(n) = b.node
            && let Some(s) = lookup(n, b.pseudo, false, &b.style)
        {
            b.style = s;
            if b.kind != BoxFragmentKind::Inline && b.kind != BoxFragmentKind::Viewport {
                let content = b.content_rect().translate(-b.rect.x, -b.rect.y);
                b.transform = transform::box_matrix(&b.style, b.rect.width, b.rect.height, content)
                    .map(Box::new);
            }
        }
        for c in &mut b.children {
            visit(c, dom, lookup, depth + 1);
        }
    }
    visit_box(&mut tree.root, dom, lookup, 0);
}

/// Content-box sizes of the size containers (`container-type: size |
/// inline-size`) in a laid-out tree (their first fragment), for
/// `@container` queries.
pub fn container_sizes(tree: &FragmentTree) -> std::collections::HashMap<NodeId, (f32, f32)> {
    fn visit(f: &Fragment, out: &mut std::collections::HashMap<NodeId, (f32, f32)>, depth: usize) {
        if depth > box_tree::MAX_DEPTH * 4 {
            return;
        }
        match f {
            Fragment::Box(b) => visit_box(b, out, depth),
            Fragment::Line(l) => {
                for c in &l.children {
                    visit(c, out, depth + 1);
                }
            }
            Fragment::Text(_) => {}
        }
    }
    fn visit_box(
        b: &BoxFragment,
        out: &mut std::collections::HashMap<NodeId, (f32, f32)>,
        depth: usize,
    ) {
        if let Some(n) = b.node
            && b.pseudo.is_none()
            && b.style.container.ty.is_container()
        {
            let c = b.content_rect();
            // Only the contained axes can be queried: an inline-size
            // container's height depends on its content.
            let h = if b.style.container.ty == rustomium_style::container::ContainerType::Size {
                c.height.max(0.0)
            } else {
                0.0
            };
            out.entry(n).or_insert((c.width.max(0.0), h));
        }
        for c in &b.children {
            visit(c, out, depth + 1);
        }
    }
    let mut out = std::collections::HashMap::new();
    visit_box(&tree.root, &mut out, 0);
    out
}
