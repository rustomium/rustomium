//! Used widths/heights, margins, borders and padding.
//!
//! - CSS 2 §10.3 (widths and margins): <https://www.w3.org/TR/CSS2/visudet.html#Computing_widths_and_margins>
//! - CSS 2 §10.4 (min/max widths): <https://www.w3.org/TR/CSS2/visudet.html#min-max-widths>
//! - CSS 2 §10.6 / §10.7 (heights): <https://www.w3.org/TR/CSS2/visudet.html#Computing_heights_and_margins>
//! - CSS Box Sizing 3 (`box-sizing`, intrinsic keywords): <https://drafts.csswg.org/css-sizing-3/>

use rustomium_style::computed::{
    BoxSizing, ComputedValues, LengthPercentage, LengthPercentageAuto, MaxSize, Size,
};

use crate::context::IntrinsicSizes;
use crate::geom::Edges;

/// Resolves a length-percentage, treating non-finite results as 0.
pub(crate) fn lp(v: LengthPercentage, basis: f32) -> f32 {
    let r = v.resolve(basis);
    if r.is_finite() { r } else { 0.0 }
}

/// `None` for `auto`.
pub(crate) fn lpa(v: LengthPercentageAuto, basis: f32) -> Option<f32> {
    match v {
        LengthPercentageAuto::Auto => None,
        LengthPercentageAuto::LengthPercentage(l) => Some(lp(l, basis)),
    }
}

/// Used padding (percentages refer to the containing block's width).
pub(crate) fn padding(style: &ComputedValues, cb_width: f32) -> Edges {
    let p = &style.padding;
    Edges::new(
        lp(p.top, cb_width).max(0.0),
        lp(p.right, cb_width).max(0.0),
        lp(p.bottom, cb_width).max(0.0),
        lp(p.left, cb_width).max(0.0),
    )
}

/// Used border widths.
pub(crate) fn border(style: &ComputedValues) -> Edges {
    let b = &style.border;
    let w = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
    Edges::new(
        w(b.top.width),
        w(b.right.width),
        w(b.bottom.width),
        w(b.left.width),
    )
}

/// Used margins with `auto` treated as zero.
pub(crate) fn margins_auto_zero(style: &ComputedValues, cb_width: f32) -> Edges {
    let m = &style.margin;
    Edges::new(
        lpa(m.top, cb_width).unwrap_or(0.0),
        lpa(m.right, cb_width).unwrap_or(0.0),
        lpa(m.bottom, cb_width).unwrap_or(0.0),
        lpa(m.left, cb_width).unwrap_or(0.0),
    )
}

/// A specified size converted to a content-box size, or `None` for `auto`
/// (or a percentage against an indefinite basis). Intrinsic keywords are
/// resolved with `intrinsic` (content-box min/max) when given.
pub(crate) fn specified_size(
    size: Size,
    basis: Option<f32>,
    box_sizing: BoxSizing,
    bp: f32,
    intrinsic: Option<&dyn Fn() -> IntrinsicSizes>,
    available: f32,
) -> Option<f32> {
    match size {
        Size::Auto => None,
        Size::LengthPercentage(l) => {
            if l.has_percentage() && basis.is_none() {
                return None;
            }
            let v = lp(l, basis.unwrap_or(0.0));
            Some(match box_sizing {
                BoxSizing::ContentBox => v.max(0.0),
                BoxSizing::BorderBox => (v - bp).max(0.0),
            })
        }
        Size::MinContent => intrinsic.map(|f| f().min),
        Size::MaxContent => intrinsic.map(|f| f().max),
        Size::FitContent => intrinsic.map(|f| {
            let s = f();
            s.max.min(available.max(s.min))
        }),
    }
}

/// A specified max size as a content-box size, `None` for `none`.
pub(crate) fn specified_max(
    size: MaxSize,
    basis: Option<f32>,
    box_sizing: BoxSizing,
    bp: f32,
    intrinsic: Option<&dyn Fn() -> IntrinsicSizes>,
    available: f32,
) -> Option<f32> {
    let as_size = match size {
        MaxSize::None => return None,
        MaxSize::LengthPercentage(l) => Size::LengthPercentage(l),
        MaxSize::MinContent => Size::MinContent,
        MaxSize::MaxContent => Size::MaxContent,
        MaxSize::FitContent => Size::FitContent,
    };
    specified_size(as_size, basis, box_sizing, bp, intrinsic, available)
}

/// Clamps a content size between min and max (min wins, CSS 2 §10.4).
pub(crate) fn clamp(v: f32, min: f32, max: Option<f32>) -> f32 {
    let v = match max {
        Some(m) => v.min(m),
        None => v,
    };
    v.max(min).max(0.0)
}

/// Horizontal metrics of a block-level box.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Horizontal {
    pub(crate) content_width: f32,
    pub(crate) margin_left: f32,
    pub(crate) margin_right: f32,
    pub(crate) border: Edges,
    pub(crate) padding: Edges,
}

/// How `width: auto` is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoWidth {
    /// Fill the containing block (in-flow blocks, CSS 2 §10.3.3).
    Fill,
    /// Shrink-to-fit (floats, inline-blocks; CSS 2 §10.3.5 / §10.3.9).
    ShrinkToFit,
}

/// Content-box intrinsic sizes from border-box ones.
fn content_intrinsic(i: IntrinsicSizes, bp: f32) -> IntrinsicSizes {
    IntrinsicSizes {
        min: (i.min - bp).max(0.0),
        max: (i.max - bp).max(0.0),
    }
}

/// Resolves width and horizontal margins of a non-replaced box.
///
/// `intrinsic` returns the box's border-box min/max-content sizes (only
/// called when needed).
pub(crate) fn block_widths(
    style: &ComputedValues,
    cb_width: f32,
    cb_rtl: bool,
    mode: AutoWidth,
    intrinsic: &dyn Fn() -> IntrinsicSizes,
) -> Horizontal {
    let border = border(style);
    let padding = padding(style, cb_width);
    let bp = border.horizontal() + padding.horizontal();
    let ml = lpa(style.margin.left, cb_width);
    let mr = lpa(style.margin.right, cb_width);
    let content_intr = || content_intrinsic(intrinsic(), bp);
    let available = (cb_width - ml.unwrap_or(0.0) - mr.unwrap_or(0.0) - bp).max(0.0);
    let specified = specified_size(
        style.width,
        Some(cb_width),
        style.box_sizing,
        bp,
        Some(&content_intr),
        available,
    );
    let max = specified_max(
        style.max_width,
        Some(cb_width),
        style.box_sizing,
        bp,
        Some(&content_intr),
        available,
    );
    let min = specified_size(
        style.min_width,
        Some(cb_width),
        style.box_sizing,
        bp,
        Some(&content_intr),
        available,
    )
    .unwrap_or(0.0);
    let rtl = cb_rtl;

    let solve = |width: Option<f32>| -> (f32, f32, f32) {
        match width {
            None => match mode {
                AutoWidth::Fill => {
                    let l = ml.unwrap_or(0.0);
                    let r = mr.unwrap_or(0.0);
                    ((cb_width - l - r - bp).max(0.0), l, r)
                }
                AutoWidth::ShrinkToFit => {
                    let i = content_intr();
                    let w = i.max.min(available.max(i.min));
                    (w, ml.unwrap_or(0.0), mr.unwrap_or(0.0))
                }
            },
            Some(w) => {
                if mode == AutoWidth::ShrinkToFit {
                    return (w, ml.unwrap_or(0.0), mr.unwrap_or(0.0));
                }
                let rem = cb_width - w - bp;
                match (ml, mr) {
                    (None, None) => {
                        if rem >= 0.0 {
                            (w, rem / 2.0, rem / 2.0)
                        } else if rtl {
                            (w, rem, 0.0)
                        } else {
                            (w, 0.0, rem)
                        }
                    }
                    (None, Some(r)) => (w, rem - r, r),
                    (Some(l), None) => (w, l, rem - l),
                    (Some(l), Some(r)) => {
                        if rtl {
                            (w, rem - r, r)
                        } else {
                            (w, l, rem - l)
                        }
                    }
                }
            }
        }
    };
    let (mut w, mut l, mut r) = solve(specified);
    if let Some(max) = max
        && w > max
    {
        (w, l, r) = solve(Some(max));
    }
    if w < min {
        (w, l, r) = solve(Some(min));
    }
    Horizontal {
        content_width: w.max(0.0),
        margin_left: l,
        margin_right: r,
        border,
        padding,
    }
}

/// Horizontal margins of a block-level box whose used width is already
/// known (`auto` margins absorb the rest, CSS 2 §10.3.3).
pub(crate) fn solve_margins(
    style: &ComputedValues,
    cb_width: f32,
    rtl: bool,
    content_width: f32,
    bp: f32,
) -> (f32, f32) {
    let ml = lpa(style.margin.left, cb_width);
    let mr = lpa(style.margin.right, cb_width);
    let rem = cb_width - content_width - bp;
    match (ml, mr) {
        (None, None) => {
            if rem >= 0.0 {
                (rem / 2.0, rem / 2.0)
            } else if rtl {
                (rem, 0.0)
            } else {
                (0.0, rem)
            }
        }
        (None, Some(r)) => (rem - r, r),
        (Some(l), None) => (l, rem - l),
        (Some(l), Some(r)) => {
            if rtl {
                (rem - r, r)
            } else {
                (l, rem - l)
            }
        }
    }
}

/// Used content height given the auto (content-based) height, CSS 2 §10.6.3 / §10.7.
pub(crate) fn used_height(
    style: &ComputedValues,
    cb_height: Option<f32>,
    bp_vertical: f32,
    auto_height: f32,
) -> f32 {
    let specified = specified_size(
        style.height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    );
    // Size containment (`container-type: size`): sized as if empty
    // (CSS Containment 2 §3.1).
    let auto_height = if style.container.ty == rustomium_style::container::ContainerType::Size {
        0.0
    } else {
        auto_height
    };
    let h = specified.unwrap_or(auto_height);
    let min = specified_size(
        style.min_height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max = specified_max(
        style.max_height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    );
    clamp(h, min, max)
}

/// The specified content height, if definite.
pub(crate) fn definite_height(
    style: &ComputedValues,
    cb_height: Option<f32>,
    bp_vertical: f32,
) -> Option<f32> {
    let h = specified_size(
        style.height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    )?;
    let min = specified_size(
        style.min_height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max = specified_max(
        style.max_height,
        cb_height,
        style.box_sizing,
        bp_vertical,
        None,
        0.0,
    );
    Some(clamp(h, min, max))
}

/// Whether `width` is `auto` (or an unresolvable intrinsic keyword).
pub(crate) fn width_is_auto(style: &ComputedValues) -> bool {
    matches!(style.width, Size::Auto)
}

/// The preferred aspect ratio of a non-replaced box (`aspect-ratio` with a
/// `<ratio>`; `auto` alone gives none). CSS Sizing 4 §5.1:
/// <https://www.w3.org/TR/css-sizing-4/#aspect-ratio>
pub(crate) fn box_ratio(style: &ComputedValues) -> Option<f32> {
    style
        .aspect_ratio
        .ratio
        .filter(|r| r.is_finite() && *r > 0.0)
}

/// The content height a box of content width `content_w` gets from its
/// preferred aspect ratio (which applies to the `box-sizing` box), clamped
/// by `min-height` / `max-height`. `None` without a ratio or when `height`
/// is not `auto` (which a percentage of an indefinite height behaves as,
/// CSS 2 §10.5).
pub(crate) fn ratio_height(
    style: &ComputedValues,
    content_w: f32,
    bp_h: f32,
    bp_v: f32,
    cb_height: Option<f32>,
) -> Option<f32> {
    let r = box_ratio(style)?;
    let auto = match style.height {
        Size::Auto => true,
        Size::LengthPercentage(l) => l.has_percentage() && cb_height.is_none(),
        _ => false,
    };
    if !auto {
        return None;
    }
    let h = match style.box_sizing {
        BoxSizing::ContentBox => content_w / r,
        BoxSizing::BorderBox => ((content_w + bp_h) / r - bp_v).max(0.0),
    };
    let min = specified_size(
        style.min_height,
        cb_height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max = specified_max(
        style.max_height,
        cb_height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    );
    Some(clamp(h, min, max))
}

/// The content width an `auto`-width box with a preferred aspect ratio
/// gets from a fixed `height` (percentages are ignored here).
pub(crate) fn ratio_width_from_height(style: &ComputedValues, bp_h: f32, bp_v: f32) -> Option<f32> {
    let r = box_ratio(style)?;
    if !width_is_auto(style) {
        return None;
    }
    let Size::LengthPercentage(l) = style.height else {
        return None;
    };
    if l.has_percentage() || !l.px.is_finite() {
        return None;
    }
    Some(match style.box_sizing {
        BoxSizing::ContentBox => l.px.max(0.0) * r,
        BoxSizing::BorderBox => (l.px.max(bp_v) * r - bp_h).max(0.0),
    })
}

/// [`definite_height`], falling back to the height from the preferred
/// aspect ratio at content width `content_w`.
pub(crate) fn definite_height_or_ratio(
    style: &ComputedValues,
    cb_height: Option<f32>,
    bp_vertical: f32,
    content_w: f32,
    bp_h: f32,
) -> Option<f32> {
    definite_height(style, cb_height, bp_vertical)
        .or_else(|| ratio_height(style, content_w, bp_h, bp_vertical, cb_height))
}

/// [`used_height`] with the preferred aspect ratio: an `auto` height comes
/// from the ratio, but (with `min-height: auto` and visible overflow) never
/// below the content height (CSS Sizing 4 §5.2, automatic minimum size).
pub(crate) fn used_height_or_ratio(
    style: &ComputedValues,
    cb_height: Option<f32>,
    bp_vertical: f32,
    auto_height: f32,
    content_w: f32,
    bp_h: f32,
) -> f32 {
    match ratio_height(style, content_w, bp_h, bp_vertical, cb_height) {
        Some(h) => {
            let visible = matches!(
                style.overflow_y,
                rustomium_style::computed::Overflow::Visible
                    | rustomium_style::computed::Overflow::Clip
            );
            if visible && matches!(style.min_height, Size::Auto) {
                // The content-based minimum never exceeds a definite max size.
                let max = specified_max(
                    style.max_height,
                    cb_height,
                    style.box_sizing,
                    bp_vertical,
                    None,
                    0.0,
                );
                h.max(max.map_or(auto_height, |m| auto_height.min(m)))
            } else {
                h
            }
        }
        None => used_height(style, cb_height, bp_vertical, auto_height),
    }
}

/// Whether the automatic content-based minimum height applies to a box
/// with a preferred aspect ratio (`min-height: auto`, visible overflow).
pub(crate) fn content_min_applies(style: &ComputedValues) -> bool {
    matches!(style.min_height, Size::Auto)
        && matches!(
            style.overflow_y,
            rustomium_style::computed::Overflow::Visible
                | rustomium_style::computed::Overflow::Clip
        )
}
