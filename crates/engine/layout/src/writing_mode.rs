//! Vertical writing modes (CSS Writing Modes 4).
//!
//! Layout works in flow-relative coordinates: a box is laid out in the
//! space of its parent's writing mode, where `x` is the inline axis and `y`
//! the block axis, with the existing (horizontal) algorithms. For a
//! document with vertical writing modes [`prepare`] makes a copy of the box
//! tree whose computed values are *transposed* into that space (`width`
//! is the inline size, `margin-top` the block-start margin, ...).
//!
//! A box whose writing mode differs from its parent's (a *boundary*; it
//! establishes an independent formatting context, §3.1) gets an anonymous
//! inner box holding its contents, laid out in the box's own writing mode
//! by [`layout_boundary`]; the fragments are then mapped into the parent's
//! space. When the inline axes are orthogonal (§7.3), the available inline
//! size is the box's block size if definite, else that of its containing
//! block or the initial containing block, and its auto inline size is
//! fit-content. At the end [`restore_styles`] gives the fragments their
//! physical computed values back.
//!
//! The root element takes the writing mode of `<body>` (the principal
//! writing mode, §8). Text in vertical lines is painted rotated (or
//! upright, `text-orientation`) by the painter.
//!
//! Not supported: scrolling of vertical scroll containers from their
//! block-start edge, baselines of orthogonal boxes (synthesized from the
//! border box), vertical glyph advances for upright text (the horizontal
//! advance is used).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_style::computed::{
    ComputedValues, Direction, Display, DisplayInside, DisplayOutside, Sides, WritingMode,
};

use crate::block::{Cb, PendingAbs, layout_bfc_root, new_box_fragment};
use crate::box_tree::{BoxId, BoxKind, BoxTree, LayoutBox, PseudoElement};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment, FragmentList};
use crate::geom::{Edges, Rect, Size};
use crate::sizing::{self, Horizontal};

/// The geometry of a writing mode: where blocks and lines progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Class {
    /// `horizontal-tb`.
    H,
    /// `vertical-rl` and `sideways-rl`: lines top to bottom, blocks right
    /// to left.
    Vrl,
    /// `vertical-lr`: lines top to bottom, blocks left to right (the
    /// line-over side is the right).
    Vlr,
    /// `sideways-lr`: lines bottom to top, blocks left to right.
    Slr,
}

impl Class {
    pub(crate) fn of(wm: WritingMode) -> Class {
        match wm {
            WritingMode::HorizontalTb => Class::H,
            WritingMode::VerticalRl | WritingMode::SidewaysRl => Class::Vrl,
            WritingMode::VerticalLr => Class::Vlr,
            WritingMode::SidewaysLr => Class::Slr,
        }
    }

    pub(crate) fn vertical(self) -> bool {
        self != Class::H
    }

    /// Physical sides (0 top, 1 right, 2 bottom, 3 left) of the
    /// flow-relative top (block-start), right (line-right), bottom
    /// (block-end) and left (line-left).
    pub(crate) fn sides(self) -> [usize; 4] {
        match self {
            Class::H => [0, 1, 2, 3],
            Class::Vrl => [1, 2, 3, 0],
            Class::Vlr => [3, 2, 1, 0],
            Class::Slr => [3, 0, 1, 2],
        }
    }
}

/// A box whose writing mode differs from its parent's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Boundary {
    /// The anonymous box holding its contents.
    pub(crate) inner: BoxId,
    /// The parent's writing mode (the box's own geometry).
    pub(crate) outer: Class,
    /// The box's writing mode (its contents').
    pub(crate) own: Class,
    /// A fixed `max-height` of the parent (in the parent's space): limits
    /// the available inline size of orthogonal contents (§7.3.1).
    pub(crate) parent_max: Option<f32>,
}

impl Boundary {
    pub(crate) fn orthogonal(&self) -> bool {
        self.outer.vertical() != self.own.vertical()
    }
}

/// What layout needs to know of the writing modes of a document.
#[derive(Debug, Default)]
pub(crate) struct WmInfo {
    pub(crate) boundaries: HashMap<BoxId, Boundary>,
    /// The boundary of each inner box.
    pub(crate) outer_of: HashMap<BoxId, BoxId>,
    /// Elements whose boxes are boundaries.
    nodes: HashSet<(NodeId, Option<PseudoElement>)>,
    /// Transposed computed values (by address) and their physical originals.
    restore: HashMap<usize, Arc<ComputedValues>>,
    /// The space each transposed computed values (by address) is in.
    class_of: HashMap<usize, Class>,
    /// The viewport (the initial containing block).
    pub(crate) viewport: Size,
}

fn side<T: Copy>(s: &Sides<T>, i: usize) -> T {
    match i {
        0 => s.top,
        1 => s.right,
        2 => s.bottom,
        _ => s.left,
    }
}

fn logical_sides<T: Copy>(s: &Sides<T>, class: Class) -> Sides<T> {
    let [t, r, b, l] = class.sides();
    Sides {
        top: side(s, t),
        right: side(s, r),
        bottom: side(s, b),
        left: side(s, l),
    }
}

/// `s` expressed in the flow-relative space of `class`.
pub(crate) fn transpose(s: &ComputedValues, class: Class) -> ComputedValues {
    let mut t = s.clone();
    t.margin = logical_sides(&s.margin, class);
    t.padding = logical_sides(&s.padding, class);
    t.border = logical_sides(&s.border, class);
    t.inset = logical_sides(&s.inset, class);
    if class.vertical() {
        t.width = s.height;
        t.height = s.width;
        t.width_stretch = s.height_stretch;
        t.height_stretch = s.width_stretch;
        t.min_width = s.min_height;
        t.min_height = s.min_width;
        t.max_width = s.max_height;
        t.max_height = s.max_width;
        t.overflow_x = s.overflow_y;
        t.overflow_y = s.overflow_x;
        t.aspect_ratio.ratio = s.aspect_ratio.ratio.map(|r| 1.0 / r);
        physical_justify(&mut t, class);
    }
    t
}

/// `justify-content: left | right` of a column flex container in vertical
/// writing mode: physical sides of its (horizontal) block axis.
fn physical_justify(t: &mut ComputedValues, class: Class) {
    use rustomium_style::computed::{AlignKeyword as K, FlexDirection as F};
    if !class.vertical()
        || !matches!(t.flex_direction, F::Column | F::ColumnReverse)
        || !matches!(t.justify_content.keyword, K::Left | K::Right)
    {
        return;
    }
    let left_is_start = class != Class::Vrl;
    t.justify_content.keyword = if (t.justify_content.keyword == K::Left) == left_is_start {
        K::Start
    } else {
        K::End
    };
}

/// The values of the inner box of a boundary with values `s`: inherited
/// ones, and those of a container (flex, grid, multicol, ...).
fn inner_values(s: &ComputedValues) -> ComputedValues {
    let mut t = ComputedValues::inherited_from(s);
    t.display = match s.display {
        Display::Normal { inside, .. } => Display::Normal {
            outside: DisplayOutside::Block,
            inside: match inside {
                DisplayInside::Flow => DisplayInside::FlowRoot,
                other => other,
            },
            list_item: false,
        },
        _ => Display::BLOCK,
    };
    t.flex_direction = s.flex_direction;
    t.flex_wrap = s.flex_wrap;
    t.justify_content = s.justify_content;
    t.align_content = s.align_content;
    t.align_items = s.align_items;
    t.justify_items = s.justify_items;
    t.row_gap = s.row_gap;
    t.column_gap = s.column_gap;
    t.webkit_box_align = s.webkit_box_align;
    t.webkit_box_orient = s.webkit_box_orient;
    t.grid = s.grid.clone();
    t.multicol = s.multicol;
    t.table_layout = s.table_layout;
    t.text_overflow = s.text_overflow.clone();
    t.max_lines = s.max_lines;
    t.continue_ = s.continue_;
    t.clamp_lines = s.clamp_lines;
    t.content_visibility = s.content_visibility;
    t
}

struct Prep<'a> {
    tree: &'a mut BoxTree,
    info: WmInfo,
    memo: HashMap<(usize, Class), Arc<ComputedValues>>,
}

impl Prep<'_> {
    fn transposed(&mut self, s: &Arc<ComputedValues>, class: Class) -> Arc<ComputedValues> {
        if class == Class::H {
            return s.clone();
        }
        let key = (Arc::as_ptr(s) as usize, class);
        if let Some(t) = self.memo.get(&key) {
            return t.clone();
        }
        let t = Arc::new(transpose(s, class));
        self.info
            .restore
            .insert(Arc::as_ptr(&t) as usize, s.clone());
        self.info.class_of.insert(Arc::as_ptr(&t) as usize, class);
        self.memo.insert(key, t.clone());
        t
    }

    fn visit(
        &mut self,
        id: BoxId,
        parent: Class,
        own_wm: WritingMode,
        parent_max: Option<f32>,
        depth: usize,
    ) {
        if depth > crate::box_tree::MAX_DEPTH * 2 {
            return;
        }
        let b = self.tree.get(id);
        if matches!(b.kind, BoxKind::Text(_) | BoxKind::LineBreak) {
            return;
        }
        let own = Class::of(own_wm);
        let style = b.style.clone();
        let container = matches!(
            b.kind,
            BoxKind::BlockFlow
                | BoxKind::InlineFlow
                | BoxKind::Inline
                | BoxKind::Flex
                | BoxKind::Grid
                | BoxKind::Table
        );
        let table_part = matches!(
            style.display,
            Display::Internal(
                rustomium_style::computed::DisplayInternal::TableRow
                    | rustomium_style::computed::DisplayInternal::TableRowGroup
                    | rustomium_style::computed::DisplayInternal::TableHeaderGroup
                    | rustomium_style::computed::DisplayInternal::TableFooterGroup
                    | rustomium_style::computed::DisplayInternal::TableColumn
                    | rustomium_style::computed::DisplayInternal::TableColumnGroup
            )
        );
        if own != parent && container && !table_part {
            self.make_boundary(id, parent, own, parent_max, depth);
            return;
        }
        let t = self.transposed(&style, parent);
        let m = self.tree.get_mut(id);
        m.style = t;
        if own.vertical()
            && let BoxKind::Replaced(r) = &mut m.kind
            && r.kind == crate::box_tree::ReplacedKind::Widget
        {
            // A form control in vertical writing mode: its natural size
            // (in its own writing mode) turned; no baseline.
            r.intrinsic = r.intrinsic.map(|s| Size::new(s.height, s.width));
            r.baseline = None;
        }
        if parent.vertical()
            && let BoxKind::Replaced(r) = &mut m.kind
        {
            // Natural sizes are physical.
            r.intrinsic = r.intrinsic.map(|s| Size::new(s.height, s.width));
            std::mem::swap(&mut r.attr_width, &mut r.attr_height);
            r.natural_ratio = r.natural_ratio.map(|q| 1.0 / q);
        }
        let b = self.tree.get(id);
        let max = fixed_max_block(&b.style).or(if b.node.is_none() { parent_max } else { None });
        let children = b.children.clone();
        for c in children {
            let wm = self.tree.get(c).style.writing_mode;
            self.visit(c, own, wm, max, depth + 1);
        }
    }

    fn make_boundary(
        &mut self,
        id: BoxId,
        parent: Class,
        own: Class,
        parent_max: Option<f32>,
        depth: usize,
    ) {
        let b = self.tree.get(id).clone();
        let mut outer = (*b.style).clone();
        // An inline box with another writing mode is an inline-block;
        // a block container establishes a new formatting context.
        if let Display::Normal {
            outside, list_item, ..
        } = outer.display
        {
            outer.display = Display::Normal {
                outside,
                inside: DisplayInside::FlowRoot,
                list_item,
            };
        }
        let outer = Arc::new(outer);
        let t = Arc::new(transpose(&outer, parent));
        self.info
            .restore
            .insert(Arc::as_ptr(&t) as usize, b.style.clone());
        self.info.class_of.insert(Arc::as_ptr(&t) as usize, parent);
        let kind = match &b.kind {
            BoxKind::Inline => BoxKind::InlineFlow,
            k => k.clone(),
        };
        let inner = LayoutBox {
            kind,
            node: None,
            pseudo: None,
            style: Arc::new({
                let mut v = inner_values(&b.style);
                physical_justify(&mut v, own);
                v
            }),
            children: b.children.clone(),
            decorations: b.decorations.clone(),
            first_part: true,
            last_part: true,
            span: 1,
            row_span: 1,
            rendered_legend: None,
        };
        let inner_id = self.tree.push(inner);
        {
            let m = self.tree.get_mut(id);
            m.kind = BoxKind::BlockFlow;
            m.style = t;
            m.children = vec![inner_id];
            m.decorations = Arc::from([]);
            m.first_part = true;
            m.last_part = true;
        }
        if let Some(n) = b.node {
            self.info.nodes.insert((n, b.pseudo));
        }
        self.info.outer_of.insert(inner_id, id);
        self.info.boundaries.insert(
            id,
            Boundary {
                inner: inner_id,
                outer: parent,
                own,
                parent_max,
            },
        );
        let max = fixed_max_block(&transpose(&b.style, own));
        for c in b.children {
            let wm = self.tree.get(c).style.writing_mode;
            self.visit(c, own, wm, max, depth + 1);
        }
    }
}

/// The fixed `max-height` of a box (content box), if any.
fn fixed_max_block(s: &ComputedValues) -> Option<f32> {
    match s.max_height {
        rustomium_style::computed::MaxSize::LengthPercentage(l) if !l.has_percentage() => {
            let bp = match s.box_sizing {
                rustomium_style::computed::BoxSizing::ContentBox => 0.0,
                rustomium_style::computed::BoxSizing::BorderBox => {
                    sizing::border(s).vertical() + sizing::padding(s, 0.0).vertical()
                }
            };
            Some((l.px - bp).max(0.0))
        }
        _ => None,
    }
}

/// The used writing mode of the root box: `<body>`'s for an HTML root
/// element with a body child (CSS Writing Modes 4 §8).
fn root_writing_mode(tree: &BoxTree, dom: &Dom, root: BoxId) -> WritingMode {
    let r = tree.get(root);
    // (Not with containment on the root or body: CSS Contain 2 §3.)
    let contained = |s: &ComputedValues| s.contain != rustomium_style::ui::Contain::default();
    if let Some(n) = r.node
        && dom.is_html_element(n, "html")
        && !contained(&r.style)
    {
        for &c in &r.children {
            let cb = tree.get(c);
            if let Some(cn) = cb.node
                && cb.pseudo.is_none()
                && dom.is_html_element(cn, "body")
            {
                if contained(&cb.style) {
                    break;
                }
                return cb.style.writing_mode;
            }
        }
    }
    r.style.writing_mode
}

fn has_vertical(tree: &BoxTree, id: BoxId, depth: usize) -> bool {
    let b = tree.get(id);
    if b.style.writing_mode.is_vertical() {
        return true;
    }
    depth < crate::box_tree::MAX_DEPTH * 2
        && b.children.iter().any(|&c| has_vertical(tree, c, depth + 1))
}

/// For a document with vertical writing modes: the box tree to lay out
/// (see the module docs) and what layout needs to know. `None` for
/// horizontal documents (laid out as they are).
pub(crate) fn prepare(tree: &BoxTree, dom: &Dom) -> Option<(BoxTree, WmInfo)> {
    let root = tree.root()?;
    if !has_vertical(tree, root, 0) {
        return None;
    }
    let mut copy = tree.clone();
    let root_wm = root_writing_mode(tree, dom, root);
    let mut prep = Prep {
        tree: &mut copy,
        info: WmInfo::default(),
        memo: HashMap::new(),
    };
    prep.visit(root, Class::H, root_wm, None, 0);
    let info = prep.info;
    Some((copy, info))
}

/// The available inline size of an orthogonal flow (§7.3.1): the
/// containing block's size in that axis if definite, else the initial
/// containing block's; less the box's margins, borders and padding.
fn orthogonal_available(
    ctx: &LayoutContext<'_>,
    style: &ComputedValues,
    cb: Cb,
    bd: &Boundary,
    bp_v: f32,
) -> f32 {
    let icb = ctx.wm.as_ref().map_or(Size::new(0.0, 0.0), |w| w.viewport);
    let icb = if bd.outer.vertical() {
        icb.width
    } else {
        icb.height
    };
    let outer = match (cb.height, bd.parent_max) {
        (Some(h), _) => h,
        (None, Some(m)) => m.min(icb),
        (None, None) => icb,
    };
    let m = sizing::margins_auto_zero(style, cb.width);
    (outer - m.vertical() - bp_v).max(0.0)
}

/// The border-box min/max-content inline sizes (in the parent's space) of
/// boundary `id` with orthogonal contents: its block size when laid out
/// at its available inline size.
pub(crate) fn orthogonal_content_sizes(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bd: Boundary,
) -> IntrinsicSizes {
    let key = (id, ctx.orthogonal_avail.map(f32::to_bits));
    if let Some(s) = ctx.orthogonal_sizes.get(&key) {
        return *s;
    }
    let style = ctx.tree.get(id).style.clone();
    let border = sizing::border(&style);
    let padding = sizing::padding(&style, 0.0);
    let bp_v = border.vertical() + padding.vertical();
    let cb = Cb {
        width: 0.0,
        height: None,
        rtl: false,
    };
    let cb = Cb {
        height: ctx.orthogonal_avail,
        ..cb
    };
    let inline = match sizing::definite_height(&style, cb.height, bp_v) {
        Some(h) => h,
        None => {
            let avail = orthogonal_available(ctx, &style, cb, &bd, bp_v);
            let saved = ctx.orthogonal_avail.take();
            let c = crate::intrinsic::intrinsic_sizes(ctx, bd.inner);
            ctx.orthogonal_avail = saved;
            sizing::used_height(&style, cb.height, bp_v, c.max.min(avail.max(c.min)))
        }
    };
    let block = inner_block_size(ctx, bd, inline, None);
    let r = IntrinsicSizes {
        min: block,
        max: block,
    };
    ctx.orthogonal_sizes.insert(key, r);
    r
}

fn inner_rtl(ctx: &LayoutContext<'_>, inner: BoxId) -> bool {
    ctx.tree.get(inner).style.direction == Direction::Rtl
}

/// The content-box intrinsic inline sizes of the contents of box `id` if
/// it is an orthogonal boundary (a physical height in the parent's space).
pub(crate) fn orthogonal_inline_sizes(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
) -> Option<IntrinsicSizes> {
    let bd = *ctx.wm.as_ref()?.boundaries.get(&id)?;
    if !bd.orthogonal() {
        return None;
    }
    Some(crate::intrinsic::intrinsic_sizes(ctx, bd.inner))
}

/// The block size of the contents of boundary `bd` laid out at inline
/// size `inline` (with block size `block` if definite).
fn inner_block_size(
    ctx: &mut LayoutContext<'_>,
    bd: Boundary,
    inline: f32,
    block: Option<f32>,
) -> f32 {
    let h = Horizontal {
        content_width: inline,
        ..Horizontal::default()
    };
    let cb = Cb {
        width: inline,
        height: block,
        rtl: inner_rtl(ctx, bd.inner),
    };
    let (f, _) = layout_bfc_root(ctx, bd.inner, &h, cb, block, block.is_some());
    f.rect.height
}

/// Lays out boundary `id` (see the module docs) as a formatting context
/// root with the given horizontal metrics, as `layout_bfc_root` does.
pub(crate) fn layout_boundary(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bd: Boundary,
    h: &Horizontal,
    cb: Cb,
    forced_height: Option<f32>,
) -> (BoxFragment, Vec<PendingAbs>) {
    let style = ctx.tree.get(id).style.clone();
    let bp_v = h.border.vertical() + h.padding.vertical();
    let bp_h = h.border.horizontal() + h.padding.horizontal();
    let mut cw = h.content_width;
    let mut definite = forced_height
        .or_else(|| sizing::definite_height_or_ratio(&style, cb.height, bp_v, cw, bp_h));
    let is_root = ctx.tree.root() == Some(id);
    // A height from the aspect ratio is not below the contents' min-content
    // inline size with `min-height: auto` (CSS Sizing 4 §5.2).
    if bd.orthogonal()
        && forced_height.is_none()
        && sizing::definite_height(&style, cb.height, bp_v).is_none()
        && matches!(style.min_height, rustomium_style::computed::Size::Auto)
        && style.overflow_y == rustomium_style::computed::Overflow::Visible
        && let Some(v) = definite
    {
        let saved = ctx.orthogonal_avail.replace(cw);
        let c = crate::intrinsic::intrinsic_sizes(ctx, bd.inner);
        ctx.orthogonal_avail = saved;
        definite = Some(v.max(c.min));
    }
    let (inline, block) = if bd.orthogonal() {
        let inline = match definite {
            Some(v) => v,
            None => {
                let avail = orthogonal_available(ctx, &style, cb, &bd, bp_v);
                let fit = if is_root {
                    avail
                } else {
                    let saved = ctx.orthogonal_avail.replace(cw);
                    let c = crate::intrinsic::intrinsic_sizes(ctx, bd.inner);
                    ctx.orthogonal_avail = saved;
                    c.max.min(avail.max(c.min))
                };
                sizing::used_height(&style, cb.height, bp_v, fit)
            }
        };
        // An auto width sized from the contents (by the parent, without
        // knowing this containing block) is their block size at this
        // inline size.
        if !is_root
            && sizing::width_is_auto(&style)
            && !style.width_stretch
            && (crate::intrinsic::content_sizes(ctx, id).max - cw).abs() < 0.01
        {
            let content = inner_block_size(ctx, bd, inline, None);
            let min = sizing::specified_size(
                style.min_width,
                Some(cb.width),
                style.box_sizing,
                bp_h,
                None,
                0.0,
            )
            .unwrap_or(0.0);
            let max = sizing::specified_max(
                style.max_width,
                Some(cb.width),
                style.box_sizing,
                bp_h,
                None,
                0.0,
            );
            cw = sizing::clamp(content, min, max);
        }
        (inline, Some(cw))
    } else {
        (cw, definite)
    };
    let ih = Horizontal {
        content_width: inline,
        ..Horizontal::default()
    };
    let icb = Cb {
        width: inline,
        height: block,
        rtl: inner_rtl(ctx, bd.inner),
    };
    let (mut inner, mut pending) = layout_bfc_root(ctx, bd.inner, &ih, icb, block, block.is_some());
    // Absolutely positioned descendants left: their containing block is
    // taken to be this box's padding box.
    if !pending.is_empty() {
        let pad = map_edges(h.padding, bd.outer, Class::H);
        let pad = edges_from_phys(bd.own, pad);
        let cbr = Rect::new(
            -pad.left,
            -pad.top,
            inline + pad.horizontal(),
            inner.rect.height + pad.vertical(),
        );
        let rtl = inner_rtl(ctx, bd.inner);
        for _ in 0..=ctx.tree.len() {
            if pending.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for p in std::mem::take(&mut pending) {
                let env = crate::anchor::env(ctx, p.box_id, &inner);
                let (mut child, mut more) = crate::positioned::layout_abspos_in(
                    ctx,
                    p.box_id,
                    p.static_pos,
                    p.static_rtl,
                    p.static_align,
                    cbr,
                    rtl,
                    env.as_ref(),
                );
                child.in_slot = p.in_slot && !p.crossed_clip;
                // (Not the anonymous inner box's padding box: for the
                // resolved values of the insets.)
                child.containing_block = Some(Box::new(cbr));
                inner.children.push(Fragment::Box(child));
                next.append(&mut more);
            }
            pending = next;
        }
    }
    // A table is never narrower than its contents (CSS Tables 3 §3.9.3),
    // in either axis.
    let table = bd.orthogonal() && ctx.tree.get(bd.inner).kind == BoxKind::Table;
    if table {
        cw = cw.max(inner.rect.height);
    }
    let content_h = if table {
        inline.max(inner.rect.width)
    } else if bd.orthogonal() {
        inline
    } else {
        match definite {
            Some(v) => v,
            None => sizing::used_height_or_ratio(
                &style,
                cb.height,
                bp_v,
                inner.rect.height.max(0.0),
                cw,
                bp_h,
            ),
        }
    };
    // Into the parent's space.
    if bd.own == Class::Vlr {
        flip_lines(&mut inner.children, ctx.wm.as_deref(), 0);
    }
    let own_size = Size::new(inner.rect.width, inner.rect.height);
    let mut f = Fragment::Box(inner);
    convert(&mut f, own_size, bd.own, bd.outer, 0);
    f.translate(h.border.left + h.padding.left, h.border.top + h.padding.top);
    let margins = sizing::margins_auto_zero(&style, cb.width);
    let rect = Rect::new(0.0, 0.0, cw + bp_h, content_h + bp_v);
    let mut frag = new_box_fragment(
        ctx,
        id,
        BoxFragmentKind::Block,
        rect,
        h,
        (margins.top, margins.bottom),
    );
    frag.children = vec![f].into();
    (frag, Vec::new())
}

/// In `vertical-lr` lines the line-over side is the block-end side: the
/// contents of lines are mirrored in the block axis.
fn flip_lines(list: &mut FragmentList, info: Option<&WmInfo>, depth: usize) {
    if depth > crate::box_tree::MAX_DEPTH * 4 {
        return;
    }
    for c in list.iter_mut() {
        match c {
            Fragment::Line(l) => {
                let h = l.rect.height;
                mirror(&mut l.children, h, info, depth + 1);
            }
            Fragment::Box(b) if !is_boundary(b, info) => {
                flip_lines(&mut b.children, info, depth + 1);
            }
            _ => {}
        }
    }
}

fn is_boundary(b: &BoxFragment, info: Option<&WmInfo>) -> bool {
    match (b.node, info) {
        (Some(n), Some(i)) => i.nodes.contains(&(n, b.pseudo)),
        _ => false,
    }
}

/// Mirrors the fragments of `list` in a parent of height `h` (and the
/// contents of inline boxes in theirs); lines inside atomic inlines are
/// flipped as lines of their own.
fn mirror(list: &mut FragmentList, h: f32, info: Option<&WmInfo>, depth: usize) {
    if depth > crate::box_tree::MAX_DEPTH * 4 {
        return;
    }
    for c in list.iter_mut() {
        let r = c.rect();
        set_rect(c, Rect::new(r.x, h - r.y - r.height, r.width, r.height));
        if let Fragment::Box(b) = c {
            std::mem::swap(&mut b.margin.top, &mut b.margin.bottom);
            std::mem::swap(&mut b.border.top, &mut b.border.bottom);
            std::mem::swap(&mut b.padding.top, &mut b.padding.bottom);
            if b.kind == BoxFragmentKind::Inline {
                let bh = b.rect.height;
                mirror(&mut b.children, bh, info, depth + 1);
            } else if !is_boundary(b, info) {
                flip_lines(&mut b.children, info, depth + 1);
            }
        }
    }
}

fn set_rect(f: &mut Fragment, r: Rect) {
    match f {
        Fragment::Box(b) => b.rect = r,
        Fragment::Line(l) => l.rect = r,
        Fragment::Text(t) => t.rect = r,
    }
}

/// Rect `r` (relative to a parent of size `parent`) in flow-relative
/// space `class` to physical coordinates.
fn rect_to_phys(class: Class, r: Rect, parent: Size) -> Rect {
    match class {
        Class::H => r,
        Class::Vrl => Rect::new(parent.height - r.y - r.height, r.x, r.height, r.width),
        Class::Vlr => Rect::new(r.y, r.x, r.height, r.width),
        Class::Slr => Rect::new(r.y, parent.width - r.x - r.width, r.height, r.width),
    }
}

/// Physical rect `r` (relative to a parent of physical size `parent`) to
/// flow-relative space `class`.
fn rect_from_phys(class: Class, r: Rect, parent: Size) -> Rect {
    match class {
        Class::H => r,
        Class::Vrl => Rect::new(r.y, parent.width - r.x - r.width, r.height, r.width),
        Class::Vlr => Rect::new(r.y, r.x, r.height, r.width),
        Class::Slr => Rect::new(parent.height - r.y - r.height, r.x, r.height, r.width),
    }
}

fn phys_size(class: Class, s: Size) -> Size {
    if class.vertical() {
        Size::new(s.height, s.width)
    } else {
        s
    }
}

fn edge(e: &Edges, i: usize) -> f32 {
    match i {
        0 => e.top,
        1 => e.right,
        2 => e.bottom,
        _ => e.left,
    }
}

fn edge_mut(e: &mut Edges, i: usize) -> &mut f32 {
    match i {
        0 => &mut e.top,
        1 => &mut e.right,
        2 => &mut e.bottom,
        _ => &mut e.left,
    }
}

/// Flow-relative edges in `class` to physical ones.
fn edges_to_phys(class: Class, e: Edges) -> Edges {
    let s = class.sides();
    let mut out = Edges::ZERO;
    for (k, &p) in s.iter().enumerate() {
        *edge_mut(&mut out, p) = edge(&e, k);
    }
    out
}

/// Physical edges to flow-relative ones in `class`.
fn edges_from_phys(class: Class, e: Edges) -> Edges {
    let s = class.sides();
    let mut out = Edges::ZERO;
    for (k, &p) in s.iter().enumerate() {
        *edge_mut(&mut out, k) = edge(&e, p);
    }
    out
}

fn map_edges(e: Edges, from: Class, to: Class) -> Edges {
    edges_from_phys(to, edges_to_phys(from, e))
}

fn map_rect(r: Rect, parent: Size, from: Class, to: Class) -> Rect {
    let p = rect_to_phys(from, r, parent);
    rect_from_phys(to, p, phys_size(from, parent))
}

/// Maps fragment `f` (relative to a parent of size `parent`, both in
/// space `from`) and its subtree into space `to`.
fn convert(f: &mut Fragment, parent: Size, from: Class, to: Class, depth: usize) {
    if from == to || depth > crate::box_tree::MAX_DEPTH * 4 {
        return;
    }
    let r = f.rect();
    let own = Size::new(r.width, r.height);
    set_rect(f, map_rect(r, parent, from, to));
    let children = match f {
        Fragment::Box(b) => {
            b.margin = map_edges(b.margin, from, to);
            b.border = map_edges(b.border, from, to);
            b.padding = map_edges(b.padding, from, to);
            if let Some(cb) = &mut b.containing_block {
                **cb = map_rect(**cb, parent, from, to);
            }
            if let Some(segs) = &mut b.collapsed_borders {
                for s in Arc::make_mut(segs) {
                    s.rect = map_rect(s.rect, own, from, to);
                    if from.vertical() != to.vertical() {
                        s.horizontal = !s.horizontal;
                    }
                }
            }
            &mut b.children
        }
        Fragment::Line(l) => &mut l.children,
        Fragment::Text(_) => return,
    };
    for c in children.iter_mut() {
        convert(c, own, from, to, depth + 1);
    }
}

impl WmInfo {
    /// The physical computed values of the (transposed) values `s` of a
    /// box, and the space `s` is in.
    pub(crate) fn physical(&self, s: &Arc<ComputedValues>) -> (Arc<ComputedValues>, Class) {
        let key = Arc::as_ptr(s) as usize;
        match (self.restore.get(&key), self.class_of.get(&key)) {
            (Some(p), Some(c)) => (p.clone(), *c),
            _ => (s.clone(), Class::H),
        }
    }
}

/// Gives the fragments below `root` their physical computed values back.
pub(crate) fn restore_styles(root: &mut BoxFragment, info: &WmInfo) {
    fn walk(list: &mut FragmentList, info: &WmInfo, depth: usize) {
        if depth > crate::box_tree::MAX_DEPTH * 4 {
            return;
        }
        for c in list.iter_mut() {
            match c {
                Fragment::Box(b) => {
                    if let Some(s) = info.restore.get(&(Arc::as_ptr(&b.style) as usize)) {
                        b.style = s.clone();
                    }
                    walk(&mut b.children, info, depth + 1);
                }
                Fragment::Line(l) => walk(&mut l.children, info, depth + 1),
                Fragment::Text(t) => {
                    if let Some(s) = info.restore.get(&(Arc::as_ptr(&t.style) as usize)) {
                        t.style = s.clone();
                    }
                }
            }
        }
    }
    walk(&mut root.children, info, 0);
}
