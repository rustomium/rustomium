//! Min-content / max-content inline sizes (for shrink-to-fit widths).
//!
//! CSS Sizing 3 §5: <https://drafts.csswg.org/css-sizing-3/#intrinsic-sizes>
//! CSS 2 §10.3.5 (shrink-to-fit): <https://www.w3.org/TR/CSS2/visudet.html#float-width>
//!
//! Results are border-box sizes, cached per box for the layout pass.
//! Percentages are treated as `auto` (cyclic percentage contributions).

use rustomium_style::computed::{BoxSizing, ComputedValues, LengthPercentageAuto, MaxSize, Size};

use crate::block::Cb;
use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::inline;
use crate::replaced;
use crate::sizing;

fn fixed(size: Size) -> Option<f32> {
    match size {
        Size::LengthPercentage(l) if !l.has_percentage() && l.px.is_finite() => Some(l.px.max(0.0)),
        _ => None,
    }
}

fn fixed_max(size: MaxSize) -> Option<f32> {
    match size {
        MaxSize::LengthPercentage(l) if !l.has_percentage() && l.px.is_finite() => {
            Some(l.px.max(0.0))
        }
        _ => None,
    }
}

/// Border + padding with percentages ignored.
pub(crate) fn bp_horizontal(style: &ComputedValues) -> f32 {
    let b = sizing::border(style);
    let p = &style.padding;
    let px = |l: rustomium_style::computed::LengthPercentage| {
        if l.px.is_finite() { l.px.max(0.0) } else { 0.0 }
    };
    b.horizontal() + px(p.left) + px(p.right)
}

/// Fixed horizontal margins (`auto` and percentages count as 0).
pub(crate) fn margin_horizontal(style: &ComputedValues) -> f32 {
    let m = |v: LengthPercentageAuto| match v {
        LengthPercentageAuto::LengthPercentage(l) if l.px.is_finite() => l.px,
        _ => 0.0,
    };
    m(style.margin.left) + m(style.margin.right)
}

/// Border-box min/max-content sizes of `id`.
pub(crate) fn intrinsic_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    if let Some(s) = ctx.intrinsic_cache.get(&id) {
        return *s;
    }
    if let Some(s) = ctx.kept_intrinsic(id) {
        ctx.intrinsic_cache.insert(id, s);
        if let Some(p) = &mut ctx.incremental {
            p.stats.intrinsic_kept += 1;
        }
        return s;
    }
    if let Some(p) = &mut ctx.incremental {
        p.stats.intrinsic_computed += 1;
    }
    let b = ctx.tree.get(id);
    let style = b.style.clone();
    let bp = bp_horizontal(&style);
    let to_content = |v: f32| match style.box_sizing {
        BoxSizing::ContentBox => v,
        BoxSizing::BorderBox => (v - bp).max(0.0),
    };
    if b.kind == BoxKind::Table {
        // Tables: min/max from the column widths (CSS 2 §17.5.2.2); a fixed
        // width never goes below the minimum (border-box sizes).
        let r = crate::table::intrinsic_table_sizes(ctx, id);
        let result = match fixed(style.width) {
            Some(w) => {
                let w = match style.box_sizing {
                    BoxSizing::ContentBox => w + bp,
                    BoxSizing::BorderBox => w.max(bp),
                };
                let v = w.max(r.min);
                IntrinsicSizes { min: v, max: v }
            }
            None => r,
        };
        ctx.intrinsic_cache.insert(id, result);
        return result;
    }
    let content = if let Some(w) = fixed(style.width) {
        IntrinsicSizes {
            min: to_content(w),
            max: to_content(w),
        }
    } else {
        content_sizes(ctx, id)
    };
    let mut min = content.min;
    let mut max = content.max;
    if let Some(mx) = fixed_max(style.max_width) {
        let mx = to_content(mx);
        min = min.min(mx);
        max = max.min(mx);
    }
    if let Some(mn) = fixed(style.min_width) {
        let mn = to_content(mn);
        min = min.max(mn);
        max = max.max(mn);
    }
    let result = IntrinsicSizes {
        min: min + bp,
        max: max.max(min) + bp,
    };
    ctx.intrinsic_cache.insert(id, result);
    result
}

/// Content-box min/max-content inline sizes of `id` from its contents
/// alone, ignoring its own `width`/`min-width`/`max-width` (the "content
/// size suggestion" of CSS Flexbox 1 §4.5 and flex base sizes).
pub(crate) fn content_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    if let Some(bd) = ctx
        .wm
        .as_ref()
        .and_then(|w| w.boundaries.get(&id).copied())
        .filter(|b| b.orthogonal())
    {
        return crate::writing_mode::orthogonal_content_sizes(ctx, id, bd);
    }
    let b = ctx.tree.get(id);
    let style = b.style.clone();
    // Size and inline-size containment (`container-type`): the inline
    // size is determined as if the box were empty (CSS Containment 2 §3).
    if style.container.ty.is_container() && !matches!(b.kind, BoxKind::Replaced(_)) {
        return IntrinsicSizes { min: 0.0, max: 0.0 };
    }
    if crate::multicol::is_multicol_container(ctx, id) {
        return crate::multicol::content_sizes(ctx, id, |ctx| flow_content_sizes(ctx, id));
    }
    flow_content_sizes(ctx, id)
}

/// [`content_sizes`] without the multicol adjustment.
fn flow_content_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    let b = ctx.tree.get(id);
    let style = b.style.clone();
    match &b.kind {
        BoxKind::Replaced(r) => {
            let at = |width: f32| {
                replaced::used_size(
                    &style,
                    r,
                    Cb {
                        width,
                        height: None,
                        rtl: false,
                    },
                )
                .0
            };
            let w = at(0.0);
            if r.natural_ratio.is_some() && r.intrinsic.is_none() && sizing::width_is_auto(&style) {
                // Ratio-only content fills the available width: its
                // max-content size is the default object width (CSS
                // Images 3 §4.3), its min-content size what it shrinks to.
                let bp = bp_horizontal(&style);
                return IntrinsicSizes {
                    min: w,
                    max: at(300.0 + bp + margin_horizontal(&style)).max(w),
                };
            }
            IntrinsicSizes { min: w, max: w }
        }
        BoxKind::InlineFlow => inline::intrinsic_inline_sizes(ctx, id),
        BoxKind::BlockFlow => {
            let mut min: f32 = 0.0;
            let mut max: f32 = 0.0;
            let mut float_run: f32 = 0.0;
            let children = ctx.tree.get(id).children.clone();
            for c in children {
                let cb = ctx.tree.get(c);
                if cb.is_absolutely_positioned() {
                    continue;
                }
                let is_float = cb.is_float();
                let mh = margin_horizontal(&cb.style);
                let s = intrinsic_sizes(ctx, c);
                min = min.max(s.min + mh);
                if is_float {
                    float_run += s.max + mh;
                    max = max.max(float_run);
                } else {
                    float_run = 0.0;
                    max = max.max(s.max + mh);
                }
            }
            IntrinsicSizes { min, max }
        }
        BoxKind::Flex => crate::flex::intrinsic_flex_sizes(ctx, id),
        BoxKind::Grid => crate::grid::intrinsic_grid_sizes(ctx, id),
        BoxKind::Table => {
            let r = crate::table::intrinsic_table_sizes(ctx, id);
            let bp = bp_horizontal(&style);
            IntrinsicSizes {
                min: (r.min - bp).max(0.0),
                max: (r.max - bp).max(0.0),
            }
        }
        _ => IntrinsicSizes::default(),
    }
}
