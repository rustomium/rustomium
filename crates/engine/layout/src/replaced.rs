//! Sizing of replaced elements.
//!
//! CSS 2 §10.3.2 / §10.6.2: <https://www.w3.org/TR/CSS2/visudet.html#inline-replaced-width>
//!
//! Natural sizes come from the [`IntrinsicSizes`](crate::IntrinsicSizes)
//! hook (decoded images, later), else from the `width`/`height` attributes.
//! When nothing is known, `<img>` gets a 16×16 placeholder and other
//! replaced elements the CSS default object size of 300×150.

use rustomium_style::computed::ComputedValues;

use crate::block::Cb;
use crate::box_tree::{Replaced, ReplacedKind};
use crate::sizing::{self, Horizontal};

/// Placeholder size of an image whose size is unknown.
pub const IMAGE_PLACEHOLDER: f32 = 16.0;

/// Used content width and height of a replaced element.
pub(crate) fn used_size(style: &ComputedValues, r: &Replaced, cb: Cb) -> (f32, f32) {
    let border = sizing::border(style);
    let padding = sizing::padding(style, cb.width);
    let bp_h = border.horizontal() + padding.horizontal();
    let bp_v = border.vertical() + padding.vertical();

    let ratio_from = |w: f32, h: f32| (w > 0.0 && h > 0.0).then_some(w / h);
    let intrinsic_ratio = r
        .intrinsic
        .and_then(|s| ratio_from(s.width, s.height))
        .or(r.natural_ratio);
    let nat_w = r.attr_width.or(r.intrinsic.map(|s| s.width));
    let nat_h = r.attr_height.or(r.intrinsic.map(|s| s.height));
    let natural_ratio = intrinsic_ratio.or_else(|| match (nat_w, nat_h) {
        (Some(w), Some(h)) => ratio_from(w, h),
        _ => None,
    });
    // Form-control widgets have no aspect ratio: a CSS width does not
    // change their natural height.
    let natural_ratio = natural_ratio.filter(|_| r.kind != ReplacedKind::Widget);
    // `aspect-ratio` (CSS Sizing 4 §5.1): `auto && <ratio>` prefers the
    // natural ratio, a lone `<ratio>` overrides it.
    // <https://www.w3.org/TR/css-sizing-4/#aspect-ratio>
    let ar = if r.ignores_aspect_ratio {
        rustomium_style::computed::AspectRatio::AUTO
    } else {
        style.aspect_ratio
    };
    let ratio = match ar.ratio {
        Some(q) if !ar.auto || natural_ratio.is_none() => Some(q),
        _ => natural_ratio,
    };
    // A ratio but no natural size: CSS 2 §10.3.2 suggests the width of a
    // block in normal flow (the containing block's available width), as
    // browsers do for SVG images with only a `viewBox`.
    let ratio_only = nat_w.is_none() && nat_h.is_none() && ratio.is_some();
    let fill_w = {
        let m = |v| sizing::lpa(v, cb.width).unwrap_or(0.0);
        (cb.width - m(style.margin.left) - m(style.margin.right) - bp_h).max(0.0)
    };
    // `aspect-ratio` applies to the box-sizing box: convert to content box.
    let bs_border = style.box_sizing == rustomium_style::computed::BoxSizing::BorderBox
        && ar.ratio.is_some()
        && ratio == ar.ratio;
    let h_of = |w: f32, q: f32| {
        if bs_border {
            ((w + bp_h) / q - bp_v).max(0.0)
        } else {
            w / q
        }
    };
    let w_of = |h: f32, q: f32| {
        if bs_border {
            ((h + bp_v) * q - bp_h).max(0.0)
        } else {
            h * q
        }
    };
    let (default_w, default_h) = match r.kind {
        ReplacedKind::Image => (IMAGE_PLACEHOLDER, IMAGE_PLACEHOLDER),
        _ => (300.0, 150.0),
    };

    let css_w = sizing::specified_size(
        style.width,
        Some(cb.width),
        style.box_sizing,
        bp_h,
        None,
        0.0,
    );
    let css_h = sizing::specified_size(style.height, cb.height, style.box_sizing, bp_v, None, 0.0);
    let (w, h) = match (css_w, css_h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (
            w,
            match ratio {
                Some(q) => h_of(w, q),
                None => nat_h.unwrap_or(if r.kind == ReplacedKind::Image {
                    w
                } else {
                    default_h
                }),
            },
        ),
        (None, Some(h)) => (
            match ratio {
                Some(q) => w_of(h, q),
                None => nat_w.unwrap_or(if r.kind == ReplacedKind::Image {
                    h
                } else {
                    default_w
                }),
            },
            h,
        ),
        (None, None) if ratio_only => {
            let q = ratio.unwrap_or(1.0);
            (fill_w, h_of(fill_w, q))
        }
        (None, None) => match (nat_w, nat_h, ratio) {
            // A `<ratio>` overriding the natural one keeps the natural width.
            (Some(w), Some(_), Some(q)) if natural_ratio != Some(q) => (w, h_of(w, q)),
            (Some(w), Some(h), _) => (w, h),
            (Some(w), None, Some(q)) => (w, h_of(w, q)),
            (None, Some(h), Some(q)) => (w_of(h, q), h),
            (Some(w), None, None) => (
                w,
                if r.kind == ReplacedKind::Image {
                    w
                } else {
                    default_h
                },
            ),
            (None, Some(h), None) => (
                if r.kind == ReplacedKind::Image {
                    h
                } else {
                    default_w
                },
                h,
            ),
            (None, None, _) => (default_w, default_h),
        },
    };
    let min_w = sizing::specified_size(
        style.min_width,
        Some(cb.width),
        style.box_sizing,
        bp_h,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max_w = sizing::specified_max(
        style.max_width,
        Some(cb.width),
        style.box_sizing,
        bp_h,
        None,
        0.0,
    );
    let min_h = sizing::specified_size(
        style.min_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    )
    .unwrap_or(0.0);
    let max_h = sizing::specified_max(
        style.max_height,
        cb.height,
        style.box_sizing,
        bp_v,
        None,
        0.0,
    );
    let w2 = sizing::clamp(w, min_w, max_w);
    let h2 = sizing::clamp(h, min_h, max_h);
    // Keep the aspect ratio when only one dimension was constrained and the
    // other is automatic (simplified CSS 2 §10.4 table).
    match (css_w, css_h, ratio) {
        (_, None, Some(q)) if (w2 - w).abs() > 0.001 => {
            (w2, sizing::clamp(h_of(w2, q), min_h, max_h))
        }
        (None, _, Some(q)) if (h2 - h).abs() > 0.001 => {
            (sizing::clamp(w_of(h2, q), min_w, max_w), h2)
        }
        _ => (w2, h2),
    }
}

/// Horizontal metrics of a block-level replaced element of content width
/// `w` (margins per CSS 2 §10.3.4, i.e. the §10.3.3 rules).
pub(crate) fn block_level_horizontal(style: &ComputedValues, cb_width: f32, w: f32) -> Horizontal {
    let border = sizing::border(style);
    let padding = sizing::padding(style, cb_width);
    let ml = sizing::lpa(style.margin.left, cb_width);
    let mr = sizing::lpa(style.margin.right, cb_width);
    let rem = cb_width - w - border.horizontal() - padding.horizontal();
    let (l, r) = match (ml, mr) {
        (None, None) if rem > 0.0 => (rem / 2.0, rem / 2.0),
        (None, None) => (0.0, rem),
        (None, Some(r)) => (rem - r, r),
        (Some(l), None) => (l, rem - l),
        (Some(l), Some(_)) => (l, rem - l),
    };
    Horizontal {
        content_width: w,
        margin_left: l,
        margin_right: r,
        border,
        padding,
    }
}
