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
//!    [`layout_incremental`] keeps the layouts of unchanged subtrees
//!    between passes in a [`LayoutCache`] (incremental relayout; see the
//!    `incremental` module), with the same result as a full layout
//!    ([`first_difference`] compares two layouts).
//! 3. [`FragmentTree`] answers queries: [`FragmentTree::hit_test`],
//!    [`FragmentTree::border_boxes`] / [`FragmentTree::bounding_box`], the
//!    scrollable [`FragmentTree::document_size`], and a text
//!    [`FragmentTree::dump`] for golden tests.
//! 4. [`apply_scroll_offsets`] scrolls the contents of scroll containers
//!    (`overflow: auto` boxes and the like) after layout, and
//!    [`apply_sticky_offsets`] moves `position: sticky` boxes for those and
//!    the document's scroll offset (module `sticky`).
//!
//! Supported: block layout with margin collapsing and clearance (CSS 2
//! §8.3.1, §9.5.2, §10.3, §10.6), min/max sizes and `box-sizing`, floats,
//! inline layout (white-space processing, `text-transform`, UAX #14 line
//! breaking with `overflow-wrap` fallback, inline box edges across lines,
//! `line-height`, `vertical-align`, `text-align` incl. `justify`,
//! `text-indent`, basic bidi), inline-blocks with shrink-to-fit widths,
//! relative/absolute/fixed/sticky positioning, `overflow` clip boxes, flex layout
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
//! (flattened to 2D), `writing-mode`, inline boxes as
//! containing blocks for absolutely positioned descendants, fragmentation.
//!
//! Robustness: layout never panics on malformed input, box nesting is
//! bounded by [`MAX_DEPTH`] (deeper content is flattened into inline text),
//! and line breaking is linear in paragraph length.

#![forbid(unsafe_code)]

mod anchor;
mod block;
mod box_tree;
mod compare;
mod context;
mod fixed;
mod flex;
mod float;
mod fonts;
mod fragment;
mod geom;
mod grid;
mod hit;
mod incremental;
mod inline;
mod intrinsic;
mod multicol;
mod observe;
mod paged;
mod paint_timing;
mod paths;
mod positioned;
mod replaced;
mod scroll;
pub mod scroll_snap;
mod sizing;
mod sticky;
mod table;
pub mod testing;
mod transform;
mod writing_mode;

use std::sync::Arc;

use rustomium_dom::{Dom, NodeData, NodeId};
use rustomium_style::computed::{ComputedValues, Rgba, StyleLookup};
use rustomium_text::FontContext;

pub use box_tree::{
    BoxId, BoxKind, BoxTree, IntrinsicSizes, LayoutBox, MAX_DEPTH, NaturalDimensions,
    PseudoElement, Replaced, ReplacedKind, TextDecoration, WidgetSize,
};
pub use compare::first_difference;
pub use fixed::apply_fixed_offsets;
pub use fonts::text_style;
pub use fragment::{
    AbsposSlot, AnchorScroll, BoxFragment, BoxFragmentKind, CollapsedBorderSegment, Fragment,
    FragmentKinds, FragmentList, FragmentTree, GridAxisTracks, GridTracks, HitTestResult,
    LegendGap, LineFragment, PositionedGlyph, TextFragment, TextOffsets, TextRun,
};
pub use geom::{Edges, Point, Rect, Size};
pub use incremental::{IncrementalStats, KeptSize, LayoutCache};
pub use observe::{BoxKey, ObservedAncestor, ObservedBox, accumulate_transform, map_rect};
pub use paged::{MAX_PAGES, paginate};
pub use paint_timing::{PaintScan, PaintedItem, PaintedKind, ScanMemo, ShiftBox};
pub use paths::FragmentPaths;
pub use replaced::IMAGE_PLACEHOLDER;
pub use scroll::{
    ScrollContainer, WHEEL_MIN_OVERFLOW, apply_scroll_offsets, is_scroll_container,
    is_user_scroller, margins_bottom, max_scroll, scroll_containers, user_scroll_containers,
    wheel_scroll_containers,
};
pub use sticky::{StickyPass, StickyState, StickyView, apply_sticky_offsets};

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

/// Whether `changes` logged DOM changes are more than it pays to look at one
/// by one to keep the boxes (or the layout) of a document of `size` boxes:
/// a fresh build costs about as much as looking at 20 changes per box.
///
/// (The log is shared by all documents of the arena: a page that rebuilds a
/// list through `innerHTML` in a loop logs tens of thousands of changes per
/// frame, which the small documents around it would look at too.)
pub fn change_log_too_long(changes: usize, size: usize) -> bool {
    changes > 1024 + 16 * size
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

/// [`layout_with_options`] keeping the layouts of unchanged subtrees
/// between calls in `cache` (incremental relayout, see the
/// `incremental` module): the result is the same as a full layout's.
/// When the fonts of `fonts` changed since the last call (its generation),
/// the layouts of the boxes that may use the web font families registered
/// since are dropped, or the whole cache when other fonts changed.
pub fn layout_incremental(
    dom: &Dom,
    document: NodeId,
    styles: &dyn StyleLookup,
    fonts: &mut FontContext,
    options: LayoutOptions<'_>,
    cache: &mut LayoutCache,
) -> FragmentTree {
    let t0 = std::time::Instant::now();
    let font_generation = fonts.generation();
    // The kept tree is updated in place: the boxes of unchanged subtrees
    // keep their ids.
    let (mut tree, prev) = match cache.take_previous(fonts) {
        Some((tree, prev)) => (tree, Some(prev)),
        None => (BoxTree::default(), None),
    };
    let hook = options.intrinsic_sizes;
    cache.box_tree_check = None;
    let (plan, plan_info) = if cache.partial_builds() || cache.verify() {
        tree.plan(dom, document, styles, hook, cache.verify())
    } else {
        (
            box_tree::Plan::Full("partial builds are off"),
            box_tree::PlanInfo::default(),
        )
    };
    let partial = cache.partial_builds() && !matches!(plan, box_tree::Plan::Full(_));
    // Checking with partial builds off: a copy of the tree takes the
    // partial build.
    let mut shadow = (cache.verify() && !partial && !matches!(plan, box_tree::Plan::Full(_)))
        .then(|| tree.clone());
    // Memos are only of use to a later partial build (while the top layer
    // has elements there is none).
    let memos = (cache.partial_builds() || cache.verify()) && dom.top_layer().is_empty();
    let update = |tree: &mut BoxTree, plan: &box_tree::Plan| {
        let t = std::time::Instant::now();
        tree.begin_pass();
        let root = match plan {
            box_tree::Plan::Unchanged => tree.root(),
            box_tree::Plan::Partial(dirty) => {
                tree.build_into(dom, document, styles, hook, Some(dirty), true)
            }
            box_tree::Plan::Full(_) => tree.build_into(dom, document, styles, hook, None, memos),
        };
        let counts = (tree.built(), tree.memo_counts());
        let build = t.elapsed();
        incremental::update_tree(tree, root);
        let full = matches!(plan, box_tree::Plan::Full(_));
        tree.finish_pass(dom, document, full);
        tree.set_intrinsic_epochs(hook);
        let dirty = match plan {
            box_tree::Plan::Partial(d) => Some(d),
            _ => None,
        };
        tree.note_styles(styles, dirty, full);
        (counts, build, t.elapsed() - build)
    };
    let full = box_tree::Plan::Full("");
    let ((built, (kept_elements, built_elements)), _, matching) =
        update(&mut tree, if partial { &plan } else { &full });
    // (Planning counts as building.)
    let build = t0.elapsed() - matching;
    debug_assert_eq!(tree.check_consistency(), Ok(()));
    if let Some(shadow) = &mut shadow {
        update(shadow, &plan);
        cache.box_tree_check = Some(match shadow.check_consistency() {
            Ok(()) => shadow.first_difference(&tree, dom).map_or(Ok(()), Err),
            Err(e) => Err(e),
        });
    } else if cache.verify() && partial {
        let fresh = BoxTree::build(dom, document, styles, hook);
        cache.box_tree_check = Some(match tree.check_consistency() {
            Ok(()) => tree.first_difference(&fresh, dom).map_or(Ok(()), Err),
            Err(e) => Err(e),
        });
    }
    drop(shadow);
    if let Some(e) = plan_info.check {
        cache.box_tree_check = Some(Err(e));
    }
    let mut pass = incremental::PassState::new(prev, &tree);
    pass.stats.built = built;
    pass.stats.built_elements = built_elements;
    pass.stats.kept_elements = kept_elements;
    pass.stats.memos = plan_info.memos;
    pass.stats.memos_looked_at = plan_info.looked_at;
    pass.stats.replaced_queried = plan_info.replaced_queried;
    pass.stats.changes = plan_info.changes;
    pass.stats.full_build = !partial;
    pass.stats.box_tree_checked = cache.box_tree_check.is_some();
    if let box_tree::Plan::Full(why) = &plan {
        pass.stats.full_reason = why;
    }
    pass.stats.build_us = build.as_micros() as u64;
    pass.stats.match_us = matching.as_micros() as u64;
    let t2 = std::time::Instant::now();
    let (hits0, shaped0) = fonts.shape_counts();
    let vertical = writing_mode::prepare(&tree, dom);
    let (fragments, rec, mut stats) = if let Some((wtree, info)) = vertical {
        // (Vertical writing modes: laid out from a transposed copy of the
        // tree, nothing kept for the next pass.)
        let mut ctx = LayoutContext::new(&wtree, fonts);
        ctx.wm = Some(std::rc::Rc::new(info));
        let fragments = layout_with_context(&mut ctx, dom, options.viewport);
        (fragments, incremental::Recorded::default(), pass.stats)
    } else {
        let mut ctx = LayoutContext::new(&tree, fonts);
        ctx.incremental = Some(pass);
        let fragments = layout_with_context(&mut ctx, dom, options.viewport);
        let pass = ctx.incremental.take().expect("set above");
        let (rec, stats) = pass.finish(&ctx.intrinsic_cache);
        (fragments, rec, stats)
    };
    stats.layout_us = t2.elapsed().as_micros() as u64;
    let (hits1, shaped1) = fonts.shape_counts();
    stats.shape_hits = hits1 - hits0;
    stats.shaped = shaped1 - shaped0;
    cache.stats = stats;
    cache.store(tree, font_generation, rec);
    fragments
}

/// Lays out an already built box tree.
pub fn layout_box_tree(
    tree: &BoxTree,
    dom: &Dom,
    fonts: &mut FontContext,
    viewport: Size,
) -> FragmentTree {
    if let Some((tree, info)) = writing_mode::prepare(tree, dom) {
        let mut ctx = LayoutContext::new(&tree, fonts);
        ctx.wm = Some(std::rc::Rc::new(info));
        return layout_with_context(&mut ctx, dom, viewport);
    }
    let mut ctx = LayoutContext::new(tree, fonts);
    layout_with_context(&mut ctx, dom, viewport)
}

fn layout_with_context(ctx: &mut LayoutContext<'_>, dom: &Dom, viewport: Size) -> FragmentTree {
    let viewport = Size::new(sanitize(viewport.width), sanitize(viewport.height));
    if let Some(wm) = &mut ctx.wm
        && let Some(w) = std::rc::Rc::get_mut(wm)
    {
        w.viewport = viewport;
    }
    let tree = ctx.tree;
    ctx.anchors = anchor::build_index(tree, dom).map(std::rc::Rc::new);
    let mut vp = BoxFragment {
        node: None,
        pseudo: None,
        style: Arc::new(ComputedValues::initial()),
        kind: BoxFragmentKind::Viewport,
        rect: Rect::new(0.0, 0.0, viewport.width, viewport.height),
        border: Edges::ZERO,
        padding: Edges::ZERO,
        margin: Edges::ZERO,
        children: FragmentList::new(),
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
        scroll_offset: Point::ZERO,
        sticky: None,
        abspos_slots: None,
        containing_block: None,
        grid_tracks: None,
        anchor_scroll: None,
        in_slot: false,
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
            let h = block::widths(ctx, root, viewport.width, cb.rtl, AutoWidth::Fill);
            let (mut f, p) = block::layout_bfc_root(ctx, root, &h, cb, None, true);
            f.translate(h.margin_left, f.margin.top);
            (f, p)
        } else {
            let (mut f, p) = block::layout_atomic(ctx, root, cb);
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
            ctx,
            &mut vp,
            pending,
            Rect::new(0.0, 0.0, viewport.width, viewport.height),
        );
    }
    if let Some(wm) = &ctx.wm {
        writing_mode::restore_styles(&mut vp, wm);
    }
    transform::assign(&mut vp);
    let mut extent = (viewport.width, viewport.height);
    // Fixed boxes placed in the viewport do not scroll.
    for c in vp.children.iter().filter(|c| !fixed::is_viewport_fixed(c)) {
        scroll_extent(c, Point::ZERO, &transform::IDENTITY, &mut extent, 0);
    }
    let mut tree = FragmentTree {
        root: vp,
        viewport,
        document_size: Size::new(extent.0, extent.1),
        canvas_background,
        legend_gaps: std::mem::take(&mut ctx.legend_gaps),
        top_layer: dom.top_layer(),
        fixed_scroll: Point::ZERO,
    };
    // Sticky boxes for the unscrolled document (the scrollable overflow
    // counts them at their in-flow positions).
    apply_sticky_offsets(&mut tree, Point::ZERO);
    tree
}

/// Recomputes the scrollable size of the document (after
/// [`restyle_fragments`] changed transforms, which count towards it).
pub fn refresh_document_size(tree: &mut FragmentTree) {
    let viewport = tree.viewport;
    let mut extent = (viewport.width, viewport.height);
    for c in tree
        .root
        .children
        .iter()
        .filter(|c| !fixed::is_viewport_fixed(c))
    {
        scroll_extent(c, Point::ZERO, &transform::IDENTITY, &mut extent, 0);
    }
    tree.document_size = Size::new(extent.0, extent.1);
}

/// Accumulates the scrollable overflow extent (CSS Overflow 3 §2.2),
/// skipping content clipped by `overflow` boxes. Transformed boxes count
/// with their transformed bounding box (`acc` maps untransformed document
/// coordinates to the final ones).
///
/// Below untransformed boxes the extent of a child list is the one it
/// remembers ([`FragmentList::extent`], as if its box were at the origin,
/// moved to where the box is): a relayout shares the lists of unchanged
/// subtrees, so a pass only looks at what changed.
pub(crate) fn scroll_extent(
    f: &Fragment,
    origin: Point,
    acc: &transform::Affine,
    extent: &mut (f32, f32),
    depth: usize,
) {
    let mut complete = true;
    extent_of(f, origin, acc, extent, depth, &mut complete, true);
}

/// [`scroll_extent`], with the extents the lists remember (`cached`) or
/// not (the same arithmetic); clears `complete` when something was too
/// deep to look at.
fn extent_of(
    f: &Fragment,
    origin: Point,
    acc: &transform::Affine,
    extent: &mut (f32, f32),
    depth: usize,
    complete: &mut bool,
    cached: bool,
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
        *complete = false;
        return;
    }
    let Some(list) = f.child_list() else {
        return;
    };
    if *acc == transform::IDENTITY {
        let compute = |items: &[Fragment]| {
            let mut e = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            let mut all = true;
            for c in items {
                let id = &transform::IDENTITY;
                extent_of(c, Point::ZERO, id, &mut e, depth + 1, &mut all, cached);
            }
            (e, all)
        };
        let ((x, y), all) = if cached {
            list.extent(compute)
        } else {
            compute(&list[..])
        };
        *complete &= all;
        extent.0 = extent.0.max(r.x + x);
        extent.1 = extent.1.max(r.y + y);
        return;
    }
    for c in list {
        extent_of(c, r.origin(), acc, extent, depth + 1, complete, cached);
    }
}

/// What [`FragmentList::extent`] remembers for `items` (at `depth` 0),
/// computed without what the lists below remember (for checking them).
pub(crate) fn list_extent_uncached(items: &[Fragment]) -> (f32, f32) {
    let mut e = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut all = true;
    for c in items {
        extent_of(
            c,
            Point::ZERO,
            &transform::IDENTITY,
            &mut e,
            1,
            &mut all,
            false,
        );
    }
    e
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
/// keep it. Transform matrices are recomputed for restyled boxes. With
/// `paths`, only the fragments of the elements they lead to are looked at.
pub fn restyle_fragments(
    tree: &mut FragmentTree,
    dom: &Dom,
    paths: Option<&FragmentPaths>,
    lookup: &mut RestyleLookup<'_>,
) {
    debug_assert!(
        paths.is_none_or(|p| p.complete(tree)),
        "fragments off their paths"
    );
    update_fragments_with(
        &mut tree.root,
        &|f| paths.is_none_or(|p| p.below(f)),
        None,
        (),
        &mut |f, _| (restyled(f, dom, lookup), ()),
        &mut set_fragment_style,
    );
}

/// The new values of `f` alone (see [`restyle_fragments`]).
fn restyled(
    f: &Fragment,
    dom: &Dom,
    lookup: &mut RestyleLookup<'_>,
) -> Option<Arc<ComputedValues>> {
    match f {
        Fragment::Box(b) => {
            let n = b.node?;
            lookup(n, b.pseudo, false, &b.style)
        }
        Fragment::Line(_) => None,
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
            lookup(owner?, t.pseudo, true, &t.style)
        }
    }
}

/// Gives fragment `f` the values `s` (and a box its transform matrix).
fn set_fragment_style(f: &mut Fragment, s: Arc<ComputedValues>) {
    match f {
        Fragment::Box(b) => {
            b.style = s;
            if b.kind != BoxFragmentKind::Inline && b.kind != BoxFragmentKind::Viewport {
                let content = b.content_rect().translate(-b.rect.x, -b.rect.y);
                b.transform = transform::box_matrix(&b.style, b.rect.width, b.rect.height, content)
                    .map(Box::new);
            }
        }
        Fragment::Text(t) => t.style = s,
        Fragment::Line(_) => {}
    }
}

/// The values of an anonymous box with `display` inheriting from `parent`
/// (as the box tree makes them).
fn anonymous_values(
    parent: &ComputedValues,
    display: rustomium_style::computed::Display,
) -> ComputedValues {
    let mut s = ComputedValues::inherited_from(parent);
    s.display = display;
    s
}

/// `held`, values the box tree or layout derived from an element's values
/// `old` (a copy with other `overflow` for `<body>`, `position` for a table
/// inside its wrapper, …), derived from `new` instead: when `new` differs
/// from `old` only in its text color, the colors that follow it and other
/// inherited paint-only properties, which every derivation takes over.
/// `None`: other changes, or not told apart. `own`: a box of the element,
/// whose values are a copy of the element's with some replaced (else an
/// anonymous one, with initial values of properties not inherited).
fn recolored(
    held: &ComputedValues,
    old: &ComputedValues,
    new: &ComputedValues,
    own: bool,
) -> Option<ComputedValues> {
    if held.color != old.color
        || held.color_exact != old.color_exact
        || held.text_shadow != old.text_shadow
        || held.visibility != old.visibility
        || held.caret_color != old.caret_color
    {
        return None;
    }
    // (The colors that may follow `color`, of each.)
    let colors = |s: &ComputedValues| {
        [
            s.text_decoration_color,
            s.border.top.color,
            s.border.right.color,
            s.border.bottom.color,
            s.border.left.color,
        ]
    };
    let mut plain = old.clone();
    let mut out = held.clone();
    let targets = |s: &mut ComputedValues, v: [rustomium_style::computed::Rgba; 5]| {
        s.text_decoration_color = v[0];
        s.border.top.color = v[1];
        s.border.right.color = v[2];
        s.border.bottom.color = v[3];
        s.border.left.color = v[4];
    };
    let mut to = colors(held);
    for ((to, o), n) in to.iter_mut().zip(colors(old)).zip(colors(new)) {
        if o != old.color {
            // Its own color: kept where it was copied.
            if o != n {
                return None;
            }
            if *to == old.color {
                *to = new.color;
            }
        } else if n != new.color {
            // Its own color, equal to the old text color by chance: a copy
            // has it, inheriting boxes follow `color`.
            return None;
        } else if *to == old.color {
            *to = new.color;
        }
    }
    targets(&mut out, to);
    targets(&mut plain, colors(new));
    for s in [&mut plain, &mut out] {
        s.color = new.color;
        s.color_exact = new.color_exact.clone();
        s.text_shadow = new.text_shadow.clone();
        s.visibility = new.visibility;
        s.caret_color = new.caret_color;
    }
    // (Which SVG properties, `color` among them, the element specifies.)
    if old.svg.specified != new.svg.specified {
        Arc::make_mut(&mut plain.svg).specified = new.svg.specified;
        if own {
            if held.svg != old.svg {
                return None;
            }
            out.svg = new.svg.clone();
        }
    }
    (plain == *new).then_some(out)
}

/// The values a box holds after its source values changed from `old` to
/// `new`, when it holds `held` (`Some(None)`: unchanged; `None`: values
/// derived in a way that cannot be redone here). `own`: a box of the
/// element whose values these are, not an anonymous one.
fn rederive(
    held: &Arc<ComputedValues>,
    old: &Arc<ComputedValues>,
    new: &Arc<ComputedValues>,
    own: bool,
) -> Option<Option<Arc<ComputedValues>>> {
    if Arc::ptr_eq(held, old) || own && held == old {
        return Some(Some(new.clone()));
    }
    if Arc::ptr_eq(held, new) {
        return Some(None);
    }
    // An anonymous box (or a pseudo-element without rules) inheriting
    // from the source.
    // (The anonymous blocks of a box clipping overflow have its
    // `text-overflow`, which is not a paint-only property.)
    let anonymous = |parent: &ComputedValues| {
        let mut s = anonymous_values(parent, held.display);
        if held.text_overflow == parent.text_overflow {
            s.text_overflow = parent.text_overflow.clone();
        }
        s
    };
    let before = anonymous(old);
    if **held != before {
        return recolored(held, old, new, own).map(|s| Some(Arc::new(s)));
    }
    let after = anonymous(new);
    Some((after != before).then(|| Arc::new(after)))
}

/// The value changes of [`restyle_fragments_inheriting`]: `(old, new)` of
/// an element (or pseudo-element), for its `(node, pseudo)`.
pub type StyleChange<'a> = dyn Fn(NodeId, Option<PseudoElement>) -> Option<(Arc<ComputedValues>, Arc<ComputedValues>)>
    + 'a;

/// The values of an element (or pseudo-element), for its `(node, pseudo)`.
pub type CurrentStyle<'a> =
    dyn Fn(NodeId, Option<PseudoElement>) -> Option<Arc<ComputedValues>> + 'a;

/// The element (or pseudo-element) of the table in the anonymous wrapper
/// box `b`.
fn wrapped_table(b: &BoxFragment) -> Option<(NodeId, Option<PseudoElement>)> {
    use rustomium_style::computed::{Display, DisplayInside};
    let is_table = |s: &ComputedValues| {
        matches!(
            s.display,
            Display::Normal {
                inside: DisplayInside::Table,
                ..
            }
        )
    };
    if b.node.is_some() || !is_table(&b.style) {
        return None;
    }
    b.children.iter().find_map(|c| match c {
        Fragment::Box(t) if is_table(&t.style) => Some((t.node?, t.pseudo)),
        _ => None,
    })
}

/// What [`restyle_fragments_inheriting`] gives a fragment.
struct Restyled {
    style: Option<Arc<ComputedValues>>,
    decorations: Option<Arc<[TextDecoration]>>,
}

/// [`restyle_fragments`] for changes of properties that do not affect
/// layout, inherited ones included: `changed(node, pseudo)` gives the old
/// and new values of the elements (and pseudo-elements) that changed.
/// Fragments holding an element's old values get the new ones, and so do
/// those whose values the box tree derived from them by inheritance
/// (anonymous boxes below a changed box, again for their own anonymous
/// children). `paths` leads to the elements that changed: nothing else is
/// looked at. Returns `false` and changes nothing when a fragment of a
/// changed element holds values derived otherwise (a table wrapper's,
/// for instance), or an anonymous box values that do not inherit from its
/// parent box: the caller lays out again.
///
/// With `current` (the elements' new values), the colors of text
/// decorations change too: `paths` must lead to the elements below a
/// decorating element then, whose text holds its decoration.
pub fn restyle_fragments_inheriting(
    tree: &mut FragmentTree,
    dom: &Dom,
    paths: &FragmentPaths,
    changed: &StyleChange<'_>,
    current: Option<&CurrentStyle<'_>>,
) -> bool {
    debug_assert!(paths.complete(tree), "fragments off their paths");
    type Change = Option<(Arc<ComputedValues>, Arc<ComputedValues>)>;
    let ok = std::cell::Cell::new(true);
    // Whether every changed box keeps the kinds its values give it: the
    // lists copied on the way then keep the kinds they remembered
    // (`FragmentList::kinds`; checked by `stale_fragment_kinds`).
    let same_kinds = std::cell::Cell::new(true);
    // The decorations of a text of `owner` that has `held`: `Err` when they
    // are not those of the old values.
    let decorations = |owner: NodeId,
                       pseudo: Option<PseudoElement>,
                       held: &[TextDecoration]|
     -> Result<Option<Arc<[TextDecoration]>>, ()> {
        let Some(current) = current.filter(|_| !held.is_empty()) else {
            return Ok(None);
        };
        let old = |n: NodeId, p| changed(n, p).map(|(old, _)| old).or_else(|| current(n, p));
        let before = box_tree::text_decorations(dom, owner, pseudo, &old).ok_or(())?;
        if before != held {
            return Err(());
        }
        let after = box_tree::text_decorations(dom, owner, pseudo, current).ok_or(())?;
        Ok((after != held).then(|| Arc::from(after)))
    };
    // The context: how the values of the nearest box above changed.
    update_fragments_with(
        &mut tree.root,
        &|f| paths.below(f),
        Some(&same_kinds),
        None,
        &mut |f: &Fragment, above: &Change| -> (Option<Restyled>, Change) {
            if !ok.get() {
                return (None, None);
            }
            match f {
                Fragment::Box(b) => {
                    let source = match b.node {
                        Some(n) => changed(n, b.pseudo),
                        // (The wrapper box of a table takes the values of
                        // the table, not of its parent.)
                        None => match wrapped_table(b) {
                            Some(table) => changed(table.0, table.1),
                            None => above.clone(),
                        },
                    };
                    let Some((old, new)) = source else {
                        return (None, None);
                    };
                    match rederive(&b.style, &old, &new, b.node.is_some()) {
                        Some(Some(s)) => {
                            if FragmentList::kinds_of_values(&b.style)
                                != FragmentList::kinds_of_values(&s)
                                || (b.style.overflow_x, b.style.overflow_y)
                                    != (s.overflow_x, s.overflow_y)
                            {
                                same_kinds.set(false);
                            }
                            let restyled = Restyled {
                                style: Some(s.clone()),
                                decorations: None,
                            };
                            (Some(restyled), Some((b.style.clone(), s)))
                        }
                        Some(None) => (None, None),
                        None => {
                            ok.set(false);
                            (None, None)
                        }
                    }
                }
                // (Anonymous boxes inside lines inherit from the box above.)
                Fragment::Line(_) => (None, above.clone()),
                Fragment::Text(t) => {
                    let owner = match (t.node, t.pseudo) {
                        (Some(n), Some(_)) => Some(n),
                        (Some(n), None) if dom.element(n).is_some() => Some(n),
                        // (A text inherits from its parent in the flat
                        // tree: a slotted text from its slot.)
                        (Some(n), None) => dom.flat_tree_parent(n).or_else(|| dom.parent(n)),
                        _ => None,
                    };
                    let Some(owner) = owner else {
                        // An ellipsis: with the values and decorations of
                        // the block container.
                        let style = match above {
                            Some((old, new)) => rederive(&t.style, old, new, true),
                            None => Some(None),
                        };
                        let decorated = current.is_some() && !t.decorations.is_empty();
                        let Some(style) = style.filter(|_| !decorated) else {
                            ok.set(false);
                            return (None, None);
                        };
                        let decorations = None;
                        return (
                            style.map(|s| Restyled {
                                style: Some(s),
                                decorations,
                            }),
                            None,
                        );
                    };
                    let style = match changed(owner, t.pseudo) {
                        Some((old, new)) => rederive(&t.style, &old, &new, true),
                        None => Some(None),
                    };
                    let decorations = decorations(owner, t.pseudo, &t.decorations);
                    let (Some(style), Ok(decorations)) = (style, decorations) else {
                        ok.set(false);
                        return (None, None);
                    };
                    let any = style.is_some() || decorations.is_some();
                    (any.then_some(Restyled { style, decorations }), None)
                }
            }
        },
        &mut |f, r| {
            if !ok.get() {
                return;
            }
            if let (Fragment::Text(t), Some(d)) = (&mut *f, r.decorations) {
                t.decorations = d;
            }
            if let Some(s) = r.style {
                set_fragment_style(f, s);
            }
        },
    );
    ok.get()
}

/// Updates the fragments below `root` (not `root` itself) for which
/// `compute` returns a value, with `apply`. `compute` runs first over the
/// whole tree without modifying it; then only the child lists on the paths
/// to updated fragments are made mutable, so lists shared with kept
/// layouts (see [`FragmentList`]) are copied only where something changes.
///
/// With `kinds`, `compute` only has values for fragments of those kinds:
/// subtrees without them are not scanned (see [`FragmentList::kinds`]).
pub(crate) fn update_fragments<T>(
    root: &mut BoxFragment,
    kinds: Option<FragmentKinds>,
    compute: &mut dyn FnMut(&Fragment) -> Option<T>,
    apply: &mut dyn FnMut(&mut Fragment, T),
) {
    if kinds.is_some_and(|k| !root.children.has(k)) {
        return;
    }
    update_fragments_with(
        root,
        &|f| kinds.is_none_or(|k| f.subtree_has(k)),
        None,
        (),
        &mut |f, _| (compute(f), ()),
        apply,
    );
}

/// The `compute` of [`update_fragments_with`].
pub(crate) type ContextCompute<'a, T, C> = dyn FnMut(&Fragment, &C) -> (Option<T>, C) + 'a;

/// [`update_fragments`] where `compute` also sees a context handed down
/// from the parent fragment's call (`root_context` for the children of
/// `root`): `compute(fragment, context)` returns the fragment's value and
/// the context of its children. Below the fragments `descend` refuses,
/// nothing is scanned.
///
/// With `same_kinds` set after `compute` ran over the tree, the updates
/// cannot change any list's [`FragmentKinds`]: the lists made mutable
/// keep the kinds they remembered.
pub(crate) fn update_fragments_with<T, C>(
    root: &mut BoxFragment,
    descend: &dyn Fn(&Fragment) -> bool,
    same_kinds: Option<&std::cell::Cell<bool>>,
    root_context: C,
    compute: &mut ContextCompute<'_, T, C>,
    apply: &mut dyn FnMut(&mut Fragment, T),
) {
    const LIMIT: usize = box_tree::MAX_DEPTH * 4;
    struct Plan<T> {
        value: Vec<Option<T>>,
        /// The subtree (inclusive) has a value.
        any: Vec<bool>,
        /// Fragments in the subtree (inclusive), in preorder.
        size: Vec<u32>,
    }
    fn scan<T, C>(
        f: &Fragment,
        depth: usize,
        descend: &dyn Fn(&Fragment) -> bool,
        context: &C,
        compute: &mut ContextCompute<'_, T, C>,
        plan: &mut Plan<T>,
    ) -> bool {
        let i = plan.value.len();
        let (v, inner) = if depth > LIMIT {
            plan.value.push(None);
            plan.any.push(false);
            plan.size.push(1);
            return false;
        } else {
            compute(f, context)
        };
        let mut any = v.is_some();
        plan.value.push(v);
        plan.any.push(false);
        plan.size.push(1);
        if descend(f) {
            for c in f.children() {
                any |= scan(c, depth + 1, descend, &inner, compute, plan);
            }
        }
        plan.any[i] = any;
        plan.size[i] = (plan.value.len() - i) as u32;
        any
    }
    fn children_at<T>(f: &Fragment, i: usize, plan: &Plan<T>) -> Vec<usize> {
        // The children were not scanned (nothing to find below).
        if plan.size[i] == 1 {
            return Vec::new();
        }
        let mut j = i + 1;
        let mut out = Vec::with_capacity(f.children().len());
        for _ in f.children() {
            out.push(j);
            j += plan.size[j] as usize;
        }
        out
    }
    fn update_list<T>(
        list: &mut FragmentList,
        at: &[usize],
        depth: usize,
        keep: bool,
        plan: &mut Plan<T>,
        apply: &mut dyn FnMut(&mut Fragment, T),
    ) {
        if !at.iter().any(|&k| plan.any[k]) {
            return;
        }
        let known = keep.then(|| list.remembered_kinds()).flatten();
        for (c, &k) in list.iter_mut().zip(at) {
            if plan.any[k] {
                update(c, k, depth, keep, plan, apply);
            }
        }
        if let Some(known) = known {
            list.restore_kinds(known);
        }
    }
    fn update<T>(
        f: &mut Fragment,
        i: usize,
        depth: usize,
        keep: bool,
        plan: &mut Plan<T>,
        apply: &mut dyn FnMut(&mut Fragment, T),
    ) {
        if let Some(v) = plan.value[i].take() {
            apply(f, v);
        }
        if depth > LIMIT {
            return;
        }
        let at = children_at(f, i, plan);
        match f {
            Fragment::Box(b) => update_list(&mut b.children, &at, depth + 1, keep, plan, apply),
            Fragment::Line(l) => update_list(&mut l.children, &at, depth + 1, keep, plan, apply),
            Fragment::Text(_) => {}
        }
    }
    let mut plan = Plan {
        value: Vec::new(),
        any: Vec::new(),
        size: Vec::new(),
    };
    let mut at = Vec::with_capacity(root.children.len());
    for c in &root.children {
        at.push(plan.value.len());
        scan(c, 1, descend, &root_context, compute, &mut plan);
    }
    let keep = same_kinds.is_some_and(std::cell::Cell::get);
    update_list(&mut root.children, &at, 1, keep, &mut plan, apply);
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
                if l.children.has(FragmentKinds::CONTAINER) {
                    for c in &l.children {
                        visit(c, out, depth + 1);
                    }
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
            // Size containment does not apply to non-atomic inline boxes:
            // they are never size containers.
            && b.kind != BoxFragmentKind::Inline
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
        if b.children.has(FragmentKinds::CONTAINER) {
            for c in &b.children {
                visit(c, out, depth + 1);
            }
        }
    }
    let mut out = std::collections::HashMap::new();
    visit_box(&tree.root, &mut out, 0);
    out
}
