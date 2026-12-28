//! Absolute and fixed positioning.
//!
//! - CSS 2 §10.3.7 (absolutely positioned, non-replaced widths): <https://www.w3.org/TR/CSS2/visudet.html#abs-non-replaced-width>
//! - CSS 2 §10.3.8 (replaced): <https://www.w3.org/TR/CSS2/visudet.html#abs-replaced-width>
//! - CSS 2 §10.6.4 / §10.6.5 (heights): <https://www.w3.org/TR/CSS2/visudet.html#abs-non-replaced-height>
//! - CSS 2 §10.1 (containing blocks): <https://www.w3.org/TR/CSS2/visudet.html#containing-block-details>
//!
//! Absolutely positioned boxes travel up the layout as [`PendingAbs`] with
//! their static position until a positioned block container (their
//! containing block) finishes; fixed boxes travel to the viewport. Inline
//! boxes are not used as containing blocks yet (documented gap).

use rustomium_style::computed::{
    AlignKeyword, Alignment, BoxSizing, Direction, LengthPercentage, OverflowPosition, Position,
    Size,
};

use crate::block::{
    Cb, PendingAbs, StaticAlign, layout_bfc_root, new_box_fragment, offset_pending,
};
use crate::box_tree::{BoxId, BoxKind};
use crate::context::LayoutContext;
use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment};
use crate::geom::{Point, Rect};
use crate::intrinsic::intrinsic_sizes;
use crate::replaced;
use crate::sizing::{self, Horizontal};

/// If `frag` is a positioned box (a containing block for absolutely
/// positioned descendants), lays out `pending` (relative to `frag`'s border
/// box) into it. Returns what still needs an ancestor (fixed boxes, or all
/// of them when `frag` is not positioned).
pub(crate) fn resolve_pending(
    ctx: &mut LayoutContext<'_>,
    frag: &mut BoxFragment,
    pending: Vec<PendingAbs>,
) -> Vec<PendingAbs> {
    // A transformed box is the containing block of absolutely positioned
    // and fixed descendants (CSS Transforms 1 §2).
    let transformed =
        crate::transform::is_transformed(&frag.style) && frag.kind != BoxFragmentKind::Inline;
    // Boxes passed up through a clipping box that is not their containing
    // block are not painted at their slot (see `BoxFragment::in_slot`).
    // The root element's `overflow` applies to the viewport (CSS Overflow
    // 3 §3.3), which never clips fixed boxes: with `html { overflow-x:
    // hidden }` they still paint at their slot, inside the stacking
    // contexts (and `clip-path`s) of their ancestors.
    let root_element = frag.node.is_some()
        && frag.pseudo.is_none()
        && ctx
            .tree
            .root()
            .is_some_and(|r| ctx.tree.get(r).node == frag.node);
    let clips =
        (frag.clips_overflow() && !root_element) || (frag.is_abspos && frag.style.clip.is_some());
    let confines = frag.confines_escaping();
    let shaped = frag.style.svg.clip_shape.is_some() && frag.kind != BoxFragmentKind::Inline;
    let layer = crate::fragment::may_layer(&frag.style);
    let pass_up = |mut p: PendingAbs| {
        p.crossed_clip |= clips && !p.confined && (p.nested || !confines);
        p.confined |= shaped && !p.crossed_clip;
        p.nested |= layer;
        p
    };
    if pending.is_empty() || (frag.style.position == Position::Static && !transformed) {
        return pending.into_iter().map(pass_up).collect();
    }
    let cb = frag.padding_rect().translate(-frag.rect.x, -frag.rect.y);
    let cb_rtl = frag.style.direction == Direction::Rtl;
    let mut rest = Vec::new();
    for p in pending {
        if p.fixed && !transformed {
            rest.push(pass_up(p));
            continue;
        }
        let env = crate::anchor::env(ctx, p.box_id, frag);
        let (mut child, mut more) = layout_abspos_in(
            ctx,
            p.box_id,
            p.static_pos,
            p.static_rtl,
            p.static_align,
            cb,
            cb_rtl,
            env.as_ref(),
        );
        child.in_slot = p.in_slot && !p.crossed_clip;
        frag.children.push(Fragment::Box(child));
        // Fixed descendants of the abspos box: relative to frag now.
        rest.append(&mut more);
    }
    rest
}

/// Lays out every pending box against `cb` (the viewport / initial
/// containing block). Fragments are appended to `frag` (the viewport).
pub(crate) fn resolve_all(
    ctx: &mut LayoutContext<'_>,
    frag: &mut BoxFragment,
    mut pending: Vec<PendingAbs>,
    cb: Rect,
) {
    // The initial containing block has the root element's direction.
    let cb_rtl = ctx
        .tree
        .root()
        .is_some_and(|r| ctx.tree.get(r).style.direction == Direction::Rtl);
    // Bounded: every round lays out at least one box and boxes are finite.
    for _ in 0..=ctx.tree.len() {
        if pending.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for p in pending {
            let env = crate::anchor::env(ctx, p.box_id, frag);
            let (mut child, mut more) = layout_abspos_in(
                ctx,
                p.box_id,
                p.static_pos,
                p.static_rtl,
                p.static_align,
                cb,
                cb_rtl,
                env.as_ref(),
            );
            child.in_slot = p.in_slot && !p.crossed_clip;
            frag.children.push(Fragment::Box(child));
            next.append(&mut more);
        }
        pending = next;
    }
}

/// Lays out an absolutely positioned box. `static_pos` and `cb` (the
/// containing block's padding box) are relative to the containing block
/// fragment's border box, as is the returned fragment. Also returns fixed
/// descendants still pending (same coordinates).
///
/// `static_align` aligns the box in its static-position rectangle when
/// both insets of an axis are `auto` (grid and flex containers). When both
/// insets of an axis are set, `justify-self` / `align-self` align the box
/// in its inset-modified containing block (CSS Align 3 §5.1 / §6.1, CSS
/// Position 3 §4): `normal` stretches non-replaced boxes of automatic
/// size, other values size them to fit their content. `cb_rtl` is the
/// containing block's direction (its `start` side). The anchors the box
/// can use are `anchors` (see [`crate::anchor::env`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_abspos_in(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    static_pos: Point,
    static_rtl: bool,
    static_align: Option<StaticAlign>,
    cb: Rect,
    cb_rtl: bool,
    anchors: Option<&crate::anchor::AnchorEnv>,
) -> (BoxFragment, Vec<PendingAbs>) {
    if let Some(env) = anchors {
        return crate::anchor::layout(
            ctx,
            id,
            static_pos,
            static_rtl,
            static_align,
            cb,
            cb_rtl,
            env,
        );
    }
    let style = ctx.tree.get(id).style.clone();
    place(
        ctx,
        id,
        style,
        static_pos,
        static_rtl,
        static_align,
        cb,
        cb_rtl,
        false,
    )
}

/// Lays out box `id` with computed values `style` (its own, or those of a
/// position option with no anchor functions left: `resolved`, whose
/// height the box's own `height` must not override).
#[allow(clippy::too_many_arguments)]
pub(crate) fn place(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    style: std::sync::Arc<rustomium_style::computed::ComputedValues>,
    static_pos: Point,
    static_rtl: bool,
    static_align: Option<StaticAlign>,
    cb: Rect,
    cb_rtl: bool,
    resolved: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    let b = ctx.tree.get(id);
    let replaced = match b.kind {
        BoxKind::Replaced(r) => Some(r),
        _ => None,
    };
    let cbw = cb.width;
    let cbh = cb.height;
    let border = sizing::border(&style);
    let padding = sizing::padding(&style, cbw);
    let bp_h = border.horizontal() + padding.horizontal();
    let bp_v = border.vertical() + padding.vertical();
    let left = sizing::lpa(style.inset.left, cbw);
    let right = sizing::lpa(style.inset.right, cbw);
    let top = sizing::lpa(style.inset.top, cbh);
    let bottom = sizing::lpa(style.inset.bottom, cbh);
    let ml = sizing::lpa(style.margin.left, cbw);
    let mr = sizing::lpa(style.margin.right, cbw);
    let mt = sizing::lpa(style.margin.top, cbw);
    let mb = sizing::lpa(style.margin.bottom, cbw);
    let (ml0, mr0, mt0, mb0) = (
        ml.unwrap_or(0.0),
        mr.unwrap_or(0.0),
        mt.unwrap_or(0.0),
        mb.unwrap_or(0.0),
    );
    let rtl = style.direction == Direction::Rtl;
    // `auto` behaves as `normal` for the position of an abspos box.
    let jself = style.justify_self.used();
    let aself = style.align_self.used();
    // (A table's `normal` is `start`, as for a replaced box.)
    // (Of a writing-mode boundary, its contents are the table.)
    let is_table = ctx.tree.get(id).kind == BoxKind::Table
        || ctx
            .wm
            .as_ref()
            .and_then(|w| w.boundaries.get(&id))
            .is_some_and(|b| ctx.tree.get(b.inner).kind == BoxKind::Table);
    let stretch_w = stretches(jself, replaced.is_some() || is_table);
    let stretch_h = stretches(aself, replaced.is_some() || is_table);
    let child_cb = Cb {
        width: cbw,
        height: Some(cbh),
        rtl: false,
    };

    // ----- width (§10.3.7) -----
    // `stretch` sizes a replaced box of automatic size to its inset-modified
    // containing block (the other size follows its aspect ratio).
    let replaced_size = replaced.map(|r| {
        let border_box = style.box_sizing == BoxSizing::BorderBox;
        let stretched = |size: Size, a: Alignment, room: Option<f32>, bp: f32| match (size, room) {
            (Size::Auto, Some(room)) if a.keyword == AlignKeyword::Stretch => {
                Some(Size::LengthPercentage(LengthPercentage::px(
                    (room - bp).max(0.0) + if border_box { bp } else { 0.0 },
                )))
            }
            _ => None,
        };
        let room_w = left.zip(right).map(|(l, r)| cbw - l - r - ml0 - mr0);
        let room_h = top.zip(bottom).map(|(t, b)| cbh - t - b - mt0 - mb0);
        let w = stretched(style.width, jself, room_w, bp_h);
        let h = stretched(style.height, aself, room_h, bp_v);
        if w.is_none() && h.is_none() {
            return replaced::used_size(&style, &r, child_cb);
        }
        let mut st = (*style).clone();
        if let Some(w) = w {
            st.width = w;
        }
        if let Some(h) = h {
            st.height = h;
        }
        replaced::used_size(&st, &r, child_cb)
    });
    let width = match replaced_size {
        Some((w, _)) => w,
        None => {
            let content_intr = |ctx: &mut LayoutContext<'_>| {
                let i = intrinsic_sizes(ctx, id);
                ((i.min - bp_h).max(0.0), (i.max - bp_h).max(0.0))
            };
            // With both insets `auto` the box starts at its static position
            // (CSS 2 §10.3.7 rule 3: available width up to the far edge).
            let (from_left, from_right) = match (left, right, static_align) {
                (None, None, None) if static_rtl => (0.0, cbw - (static_pos.x - cb.x)),
                (None, None, None) => (static_pos.x - cb.x, 0.0),
                _ => (left.unwrap_or(0.0), right.unwrap_or(0.0)),
            };
            let avail = (cbw - from_left - from_right - ml0 - mr0 - bp_h).max(0.0);
            // A table never gets more than its containing block's width,
            // even from a static position before the near edge (as in
            // other engines: WPT css-tables/absolute-tables-010; other
            // boxes do, css-grid/abspos/descendant-static-position-001).
            let avail = if is_table {
                avail.min((cbw - ml0 - mr0 - bp_h).max(0.0))
            } else {
                avail
            };
            let spec = {
                let cell = std::cell::RefCell::new(&mut *ctx);
                let f = || {
                    let mut c = cell.borrow_mut();
                    let (min, max) = content_intr(&mut c);
                    crate::context::IntrinsicSizes { min, max }
                };
                sizing::specified_size(
                    style.width,
                    Some(cbw),
                    style.box_sizing,
                    bp_h,
                    Some(&f),
                    avail,
                )
            };
            // An auto-width table is shrink-to-fit (CSS Tables 3 §3.9.3)
            // unless stretched explicitly.
            let w = match spec {
                Some(w) => w,
                None => match (left, right) {
                    (Some(l), Some(r)) if stretch_w => (cbw - l - r - ml0 - mr0 - bp_h).max(0.0),
                    _ => {
                        let (min, max) = content_intr(ctx);
                        max.min(avail.max(min))
                    }
                },
            };
            let max_w = sizing::specified_max(
                style.max_width,
                Some(cbw),
                style.box_sizing,
                bp_h,
                None,
                0.0,
            );
            let min_w = sizing::specified_size(
                style.min_width,
                Some(cbw),
                style.box_sizing,
                bp_h,
                None,
                0.0,
            )
            .unwrap_or(0.0);
            sizing::clamp(w, min_w, max_w)
        }
    };
    let static_x = static_pos.x - cb.x;
    let (l, mlu, mru) = match (left, right) {
        (None, None) => match static_align {
            Some(a) => (
                StaticAlign::place(
                    static_x,
                    a.width,
                    width + bp_h + ml0 + mr0,
                    a.x,
                    a.safe_x,
                    cbw,
                ),
                ml0,
                mr0,
            ),
            None if static_rtl => (static_x - width - bp_h - ml0 - mr0, ml0, mr0),
            None => (static_x, ml0, mr0),
        },
        (Some(l), None) => (l, ml0, mr0),
        (None, Some(r)) => (cbw - r - width - bp_h - ml0 - mr0, ml0, mr0),
        (Some(l), Some(r)) => {
            let rem = cbw - l - r - width - bp_h;
            match (ml, mr) {
                (None, None) if rem >= 0.0 => (l, rem / 2.0, rem / 2.0),
                (None, None) if cb_rtl => (l, rem, 0.0),
                (None, None) => (l, 0.0, rem),
                (None, Some(m)) => (l, rem - m, m),
                (Some(m), None) => (l, m, rem - m),
                (Some(m), Some(m2)) => {
                    let factor = self_factor(jself, true, cb_rtl, rtl);
                    let pos = align_in_imcb(
                        l,
                        cbw - r,
                        cbw,
                        width + bp_h + m + m2,
                        factor,
                        jself,
                        cb_rtl,
                    );
                    (pos, m, m2)
                }
            }
        }
    };
    let h = Horizontal {
        content_width: width,
        margin_left: mlu,
        margin_right: mru,
        border,
        padding,
    };

    // ----- content / height (§10.6.4) -----
    let height_auto = matches!(style.height, rustomium_style::computed::Size::Auto);
    let forced = if replaced.is_none() && height_auto && stretch_h {
        match (top, bottom) {
            (Some(t), Some(bm)) => Some((cbh - t - bm - mt0 - mb0 - bp_v).max(0.0)),
            _ => None,
        }
    } else {
        None
    };
    // (A position option's own height: the box's computed one may differ.)
    let forced = match forced {
        None if resolved && replaced.is_none() && !height_auto => {
            sizing::specified_size(style.height, Some(cbh), style.box_sizing, bp_v, None, 0.0).map(
                |h| {
                    let max = sizing::specified_max(
                        style.max_height,
                        Some(cbh),
                        style.box_sizing,
                        bp_v,
                        None,
                        0.0,
                    );
                    let min = sizing::specified_size(
                        style.min_height,
                        Some(cbh),
                        style.box_sizing,
                        bp_v,
                        None,
                        0.0,
                    )
                    .unwrap_or(0.0);
                    sizing::clamp(h, min, max)
                },
            )
        }
        f => f,
    };
    let (mut frag, mut pending) = match replaced_size {
        Some((w, hh)) => {
            let rect = Rect::new(0.0, 0.0, w + bp_h, hh + bp_v);
            (
                new_box_fragment(ctx, id, BoxFragmentKind::Replaced, rect, &h, (mt0, mb0)),
                Vec::new(),
            )
        }
        None => {
            // An orthogonal flow's available inline size (CSS Writing
            // Modes 4 §7.3) is the inset-modified containing block's
            // height when both insets are set.
            let orthogonal = ctx
                .wm
                .as_ref()
                .and_then(|w| w.boundaries.get(&id))
                .is_some_and(|b| b.orthogonal());
            let cb_for = match (top, bottom) {
                (Some(t), Some(bm)) if orthogonal && height_auto && forced.is_none() => Cb {
                    height: Some((cbh - t - bm - mt0 - mb0).max(0.0)),
                    ..child_cb
                },
                _ => child_cb,
            };
            layout_bfc_root(ctx, id, &h, cb_for, forced, true)
        }
    };
    let border_h = frag.rect.height;
    let static_y = static_pos.y - cb.y;
    let (t, mtu, mbu) = match (top, bottom) {
        (None, None) => match static_align {
            Some(a) => (
                StaticAlign::place(static_y, a.height, border_h + mt0 + mb0, a.y, a.safe_y, cbh),
                mt0,
                mb0,
            ),
            None => (static_y, mt0, mb0),
        },
        (Some(t), None) => (t, mt0, mb0),
        (None, Some(bm)) => (cbh - bm - border_h - mt0 - mb0, mt0, mb0),
        (Some(t), Some(bm)) => {
            let rem = cbh - t - bm - border_h;
            match (mt, mb) {
                (None, None) => (t, rem / 2.0, rem / 2.0),
                (None, Some(m)) => (t, rem - m, m),
                (Some(m), None) => (t, m, rem - m),
                (Some(m), Some(m2)) => {
                    let factor = self_factor(aself, false, false, false);
                    let pos =
                        align_in_imcb(t, cbh - bm, cbh, border_h + m + m2, factor, aself, false);
                    (pos, m, m2)
                }
            }
        }
    };
    frag.margin.top = mtu;
    frag.margin.bottom = mbu;
    frag.is_abspos = true;
    let x = cb.x + l + mlu;
    let y = cb.y + t + mtu;
    frag.translate(x, y);
    offset_pending(&mut pending, x, y);
    (frag, pending)
}

/// Whether `justify-self` / `align-self` stretches an abspos box of
/// automatic size whose insets are both set: `stretch`, and `normal` for
/// non-replaced boxes (CSS Align 3 §5.1 / §6.1); `auto` is `normal`.
fn stretches(a: Alignment, replaced: bool) -> bool {
    match a.keyword {
        AlignKeyword::Stretch => true,
        AlignKeyword::Normal | AlignKeyword::Auto => !replaced,
        _ => false,
    }
}

/// Where `justify-self` (`justify`, the horizontal axis) or `align-self`
/// (vertical) puts an abspos box in its inset-modified containing block:
/// 0 = left / top, 0.5 = center, 1 = right / bottom. `start` follows the
/// containing block (`cb_rtl`), `self-start` the box (`rtl`); `normal` and
/// `stretch` (on a box that cannot stretch) align as `start`, baselines as
/// `start` / `end`.
pub(crate) fn self_factor(a: Alignment, justify: bool, cb_rtl: bool, rtl: bool) -> f32 {
    use AlignKeyword as K;
    let start = if justify && cb_rtl { 1.0 } else { 0.0 };
    let self_start = if justify && rtl { 1.0 } else { 0.0 };
    match a.keyword {
        K::Center => 0.5,
        K::End | K::FlexEnd | K::LastBaseline => 1.0 - start,
        K::SelfStart => self_start,
        K::SelfEnd => 1.0 - self_start,
        K::Left if justify => 0.0,
        K::Right if justify => 1.0,
        _ => start,
    }
}

/// Position (relative to the containing block) of a margin box of `size`
/// aligned by `factor` in the inset-modified containing block `[start,
/// end]` of a containing block of size `cb`. Unless `unsafe` (or `normal`),
/// a box that overflows the inset-modified containing block is kept inside
/// the union of it and the containing block where it fits; where it does
/// not, it only stops overflowing the union's start side (`safe` alike;
/// CSS Align 3 §4.4, CSS Position 3 §4.1).
fn align_in_imcb(
    start: f32,
    end: f32,
    cb: f32,
    size: f32,
    factor: f32,
    a: Alignment,
    cb_rtl: bool,
) -> f32 {
    let pos = start + (end - start - size) * factor;
    // `normal` / `stretch` keep CSS 2's over-constrained positions.
    let normal = matches!(
        a.keyword,
        AlignKeyword::Normal | AlignKeyword::Stretch | AlignKeyword::Auto
    );
    if normal || a.overflow == OverflowPosition::Unsafe || size <= end - start {
        return pos;
    }
    let (lo, hi) = (start.min(0.0), end.max(cb));
    if size > hi - lo {
        // Too large: only the overflow on the start side is removed.
        return if cb_rtl {
            pos.min(hi - size)
        } else {
            pos.max(lo)
        };
    }
    pos.clamp(lo, hi - size)
}
