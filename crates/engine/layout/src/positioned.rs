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

use rustomium_style::computed::{Direction, Position};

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
    let pass_up = |mut p: PendingAbs| {
        p.crossed_clip |= clips;
        p
    };
    if pending.is_empty() || (frag.style.position == Position::Static && !transformed) {
        return pending.into_iter().map(pass_up).collect();
    }
    let cb = frag.padding_rect().translate(-frag.rect.x, -frag.rect.y);
    let mut rest = Vec::new();
    for p in pending {
        if p.fixed && !transformed {
            rest.push(pass_up(p));
            continue;
        }
        let (mut child, mut more) =
            layout_abspos_aligned(ctx, p.box_id, p.static_pos, p.static_align, cb);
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
    // Bounded: every round lays out at least one box and boxes are finite.
    for _ in 0..=ctx.tree.len() {
        if pending.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for p in pending {
            let (mut child, mut more) =
                layout_abspos_aligned(ctx, p.box_id, p.static_pos, p.static_align, cb);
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
/// both insets of an axis are `auto` (grid containers).
pub(crate) fn layout_abspos_aligned(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    static_pos: Point,
    static_align: Option<StaticAlign>,
    cb: Rect,
) -> (BoxFragment, Vec<PendingAbs>) {
    let b = ctx.tree.get(id);
    let style = b.style.clone();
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
    let child_cb = Cb {
        width: cbw,
        height: Some(cbh),
        rtl: false,
    };

    // ----- width (§10.3.7) -----
    let replaced_size = replaced.map(|r| replaced::used_size(&style, &r, child_cb));
    let width = match replaced_size {
        Some((w, _)) => w,
        None => {
            let content_intr = |ctx: &mut LayoutContext<'_>| {
                let i = intrinsic_sizes(ctx, id);
                ((i.min - bp_h).max(0.0), (i.max - bp_h).max(0.0))
            };
            let avail =
                (cbw - left.unwrap_or(0.0) - right.unwrap_or(0.0) - ml0 - mr0 - bp_h).max(0.0);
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
            // An auto-width table is always shrink-to-fit (CSS Tables 3 §3.9.3).
            let is_table = ctx.tree.get(id).kind == BoxKind::Table;
            let w = match spec {
                Some(w) => w,
                None => match (left, right) {
                    (Some(l), Some(r)) if !is_table => (cbw - l - r - ml0 - mr0 - bp_h).max(0.0),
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
            None if rtl => (static_x - width - bp_h - ml0 - mr0, ml0, mr0),
            None => (static_x, ml0, mr0),
        },
        (Some(l), None) => (l, ml0, mr0),
        (None, Some(r)) => (cbw - r - width - bp_h - ml0 - mr0, ml0, mr0),
        (Some(l), Some(r)) => {
            let rem = cbw - l - r - width - bp_h;
            match (ml, mr) {
                (None, None) if rem >= 0.0 => (l, rem / 2.0, rem / 2.0),
                (None, None) if rtl => (l, rem, 0.0),
                (None, None) => (l, 0.0, rem),
                (None, Some(m)) => (l, rem - m, m),
                (Some(m), None) => (l, m, rem - m),
                (Some(m), Some(m2)) => {
                    if rtl {
                        (l, rem - m2, m2)
                    } else {
                        (l, m, rem - m)
                    }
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
    let forced = if replaced.is_none() && height_auto {
        match (top, bottom) {
            (Some(t), Some(bm)) => Some((cbh - t - bm - mt0 - mb0 - bp_v).max(0.0)),
            _ => None,
        }
    } else {
        None
    };
    let (mut frag, mut pending) = match replaced_size {
        Some((w, hh)) => {
            let rect = Rect::new(0.0, 0.0, w + bp_h, hh + bp_v);
            (
                new_box_fragment(ctx, id, BoxFragmentKind::Replaced, rect, &h, (mt0, mb0)),
                Vec::new(),
            )
        }
        None => layout_bfc_root(ctx, id, &h, child_cb, forced, true),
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
                (Some(m), Some(m2)) => (t, m, m2),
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
