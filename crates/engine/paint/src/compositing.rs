//! Compositing effects of stacking contexts: `mix-blend-mode` and isolated
//! groups (Compositing and Blending 1 §3), and the backdrop of
//! `backdrop-filter` (Filter Effects 2 §3).

use rustomium_gfx::{
    Affine, BlendMode as GBlend, Color, DisplayItem, DisplayList, Rect as GRect, Shape,
};
use rustomium_style::compositing::BlendMode;
use rustomium_style::svg::FilterFunction;

/// The display list blend mode of a computed blend mode.
pub(crate) fn blend(m: BlendMode) -> GBlend {
    match m {
        BlendMode::Normal => GBlend::Normal,
        BlendMode::Multiply => GBlend::Multiply,
        BlendMode::Screen => GBlend::Screen,
        BlendMode::Overlay => GBlend::Overlay,
        BlendMode::Darken => GBlend::Darken,
        BlendMode::Lighten => GBlend::Lighten,
        BlendMode::ColorDodge => GBlend::ColorDodge,
        BlendMode::ColorBurn => GBlend::ColorBurn,
        BlendMode::HardLight => GBlend::HardLight,
        BlendMode::SoftLight => GBlend::SoftLight,
        BlendMode::Difference => GBlend::Difference,
        BlendMode::Exclusion => GBlend::Exclusion,
        BlendMode::Hue => GBlend::Hue,
        BlendMode::Saturation => GBlend::Saturation,
        BlendMode::Color => GBlend::Color,
        BlendMode::Luminosity => GBlend::Luminosity,
        BlendMode::PlusLighter => GBlend::PlusLighter,
    }
}

/// How `items` (balanced) blend a group that is not normal with what is
/// drawn before them: through a `PushBlend` that only transforms, scroll
/// groups and clips enclose (an opacity, mask or blend group around it is
/// the group it blends in). `Some(true)` when a clip encloses it (clips
/// do not isolate: it still blends with what is under the clip). The
/// stacking context whose content they are must then be an isolated
/// group of its own.
pub(crate) fn blends_at_top(items: &[DisplayItem]) -> Option<bool> {
    // Open groups inside `items`: whether each isolates, and clips.
    let mut stack: Vec<(bool, bool)> = Vec::new();
    let mut out = None;
    for item in items {
        match item {
            DisplayItem::PushBlend(m) => {
                if *m != GBlend::Normal && !stack.iter().any(|g| g.0) {
                    let clipped = stack.iter().any(|g| g.1);
                    out = Some(out.unwrap_or(false) || clipped);
                }
                stack.push((true, false));
            }
            DisplayItem::PushMask(_) | DisplayItem::PushOpacity(_) => {
                stack.push((true, false));
            }
            DisplayItem::PushClip(..) => stack.push((false, true)),
            DisplayItem::Pop => {
                stack.pop();
            }
            i if i.is_push() => stack.push((false, false)),
            _ => {}
        }
    }
    out
}

/// The inverse of `t` (`None` if it is not invertible).
pub(crate) fn invert(t: Affine) -> Option<Affine> {
    let [a, b, c, d, e, f] = t.0;
    let det = a * d - b * c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
    Some(Affine([
        ia,
        ib,
        ic,
        id,
        -(ia * e + ic * f),
        -(ib * e + id * f),
    ]))
}

/// Where the backdrop of a `backdrop-filter` starts: the painting of the
/// closest backdrop root so far (Filter Effects 2 §3.1), from item `start`
/// of the list being painted, at stack `depth`, in the coordinates the
/// stacking context transforms `ctm` map to the document's.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BackdropRoot {
    pub(crate) start: usize,
    pub(crate) depth: usize,
    pub(crate) ctm: Affine,
    /// The root is the page's: its painting is over the white the
    /// browser draws the page on.
    pub(crate) page: bool,
}

/// Whether filter functions read pixels around each pixel (the backdrop
/// is then mirrored at the border box edges, Filter Effects 2 §3.2).
fn samples_around(filters: &[FilterFunction]) -> bool {
    filters.iter().any(|f| {
        matches!(
            f,
            FilterFunction::Blur(b) if *b > 0.0
        ) || matches!(
            f,
            FilterFunction::DropShadow { .. } | FilterFunction::Url(_)
        )
    })
}

/// The backdrop of a box with border box `border_box` (current
/// coordinates, which `ctm` maps to the document's): the items of `list`
/// from `root` up to `end`, closed, in the current coordinates, clipped to
/// what can show in the border box. `None` when there is nothing (or the transforms are singular).
pub(crate) fn backdrop(
    list: &DisplayList,
    root: BackdropRoot,
    end: usize,
    depth: usize,
    ctm: Affine,
    border_box: GRect,
) -> Option<DisplayList> {
    let items = list.items().get(root.start..end)?;
    if border_box.is_empty()
        || !(root.page || items.iter().any(|i| !i.is_push() && *i != DisplayItem::Pop))
    {
        return None;
    }
    // From the root's coordinates to the current ones.
    let to_current = invert(ctm)?;
    let rel = to_current * root.ctm;
    // Only what can show in the box: the filter's result is kept while its
    // backdrop stays the same, so a change elsewhere on the page must not
    // be part of it. (A few device pixels of margin.)
    let [a, b, c, d, ..] = to_current.0;
    let margin = 4.0 * (a.abs() + b.abs() + c.abs() + d.abs()).max(1.0) as f32;
    let area = GRect::new(
        border_box.x0 - margin,
        border_box.y0 - margin,
        border_box.x1 + margin,
        border_box.y1 + margin,
    );
    let mut content = DisplayList::new();
    content.push_transform(rel);
    for item in rustomium_gfx::clone_items_showing_in(items, rel, area) {
        content.push(item);
    }
    for _ in root.depth..depth {
        content.pop();
    }
    content.pop();
    Some(content)
}

/// The input of the `filters` of a backdrop: its [`backdrop`] `content`
/// (over white if it is the `page`'s) in the border box, and mirrored at
/// its edges when they sample around pixels.
pub(crate) fn filter_input(
    content: &std::sync::Arc<DisplayList>,
    page: bool,
    border_box: GRect,
    filters: &[FilterFunction],
) -> DisplayList {
    // (Shared by the tiles: the backdrop is everything painted so far.)
    let mut out = DisplayList::new();
    let tiles: &[(i32, i32)] = if samples_around(filters) {
        &[
            (0, 0),
            (-1, -1),
            (0, -1),
            (1, -1),
            (-1, 0),
            (1, 0),
            (-1, 1),
            (0, 1),
            (1, 1),
        ]
    } else {
        &[(0, 0)]
    };
    let (x0, y0, x1, y1) = (
        f64::from(border_box.x0),
        f64::from(border_box.y0),
        f64::from(border_box.x1),
        f64::from(border_box.y1),
    );
    for &(dx, dy) in tiles {
        // A reflection about the edge between the box and the tile.
        let (sx, ex) = match dx {
            -1 => (-1.0, 2.0 * x0),
            1 => (-1.0, 2.0 * x1),
            _ => (1.0, 0.0),
        };
        let (sy, ey) = match dy {
            -1 => (-1.0, 2.0 * y0),
            1 => (-1.0, 2.0 * y1),
            _ => (1.0, 0.0),
        };
        let mirrored = dx != 0 || dy != 0;
        if mirrored {
            out.push_transform(Affine([sx, 0.0, 0.0, sy, ex, ey]));
        }
        out.push_clip(Shape::Rect(border_box));
        if page {
            out.fill_rect(border_box, Color::WHITE);
        }
        out.push_list(content.clone());
        out.pop();
        if mirrored {
            out.pop();
        }
    }
    out
}

/// The result of a `backdrop-filter`, kept while what it was made from is
/// the same.
pub(crate) struct KeptBackdrop {
    pub(crate) content: std::sync::Arc<DisplayList>,
    pub(crate) page: bool,
    pub(crate) border_box: GRect,
    pub(crate) ctm: Affine,
    pub(crate) viewport: GRect,
    pub(crate) filters: Vec<FilterFunction>,
    pub(crate) color: rustomium_style::computed::Rgba,
    pub(crate) out: std::sync::Arc<DisplayList>,
    /// The last paint that used it.
    pub(crate) used: u64,
}

impl KeptBackdrop {
    /// Whether filtering for `other` (its `out` and `used` aside) gives
    /// the same.
    pub(crate) fn holds_for(&self, other: &KeptBackdrop) -> bool {
        self.page == other.page
            && self.border_box == other.border_box
            && self.ctm == other.ctm
            && self.viewport == other.viewport
            && self.color == other.color
            && self.filters == other.filters
            && self.content.same_as(&other.content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_at_top_skips_isolated_blends() {
        let mut l = DisplayList::new();
        l.push_transform(Affine::translate(1.0, 2.0));
        l.push(DisplayItem::PushBlend(GBlend::Multiply));
        l.pop();
        l.pop();
        assert_eq!(blends_at_top(l.items()), Some(false));
        l.push_clip(Shape::Rect(GRect::new(0.0, 0.0, 1.0, 1.0)));
        l.push(DisplayItem::PushBlend(GBlend::Screen));
        l.pop();
        l.pop();
        assert_eq!(blends_at_top(l.items()), Some(true));
        let mut l = DisplayList::new();
        l.push_opacity(0.5);
        l.push(DisplayItem::PushBlend(GBlend::Multiply));
        l.pop();
        l.pop();
        l.push(DisplayItem::PushBlend(GBlend::Normal));
        l.pop();
        assert_eq!(blends_at_top(l.items()), None);
    }

    #[test]
    fn inverts_affines() {
        let t = Affine([2.0, 0.5, -1.0, 3.0, 10.0, -4.0]);
        let p = (t * invert(t).unwrap()).0;
        for (v, w) in p.iter().zip(Affine::IDENTITY.0) {
            assert!((v - w).abs() < 1e-9);
        }
        assert!(invert(Affine::scale(0.0)).is_none());
    }

    #[test]
    fn backdrop_is_closed_clipped_and_mirrored() {
        let mut l = DisplayList::new();
        l.fill_rect(GRect::new(0.0, 0.0, 50.0, 50.0), Color::rgba(0, 0, 0, 255));
        l.push_clip(Shape::Rect(GRect::new(0.0, 0.0, 100.0, 100.0)));
        l.fill_rect(GRect::new(0.0, 0.0, 50.0, 50.0), Color::rgba(0, 0, 0, 255));
        let root = BackdropRoot {
            start: 0,
            depth: 0,
            ctm: Affine::IDENTITY,
            page: false,
        };
        let bb = GRect::new(10.0, 10.0, 30.0, 30.0);
        let content = backdrop(&l, root, l.len(), 1, Affine::IDENTITY, bb).unwrap();
        assert_eq!(content.depth(), 0);
        let content = std::sync::Arc::new(content);
        let plain = filter_input(&content, false, bb, &[]);
        assert_eq!(plain.depth(), 0);
        let blurred = filter_input(&content, false, bb, &[FilterFunction::Blur(2.0)]);
        assert_eq!(blurred.depth(), 0);
        assert!(blurred.len() > plain.len() * 8);
        // Nothing drawn: no backdrop.
        let mut e = DisplayList::new();
        e.push_opacity(0.5);
        assert!(backdrop(&e, root, e.len(), 1, Affine::IDENTITY, bb).is_none());
    }
}
