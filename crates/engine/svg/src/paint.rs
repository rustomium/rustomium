//! Paint servers: solid colours, `linearGradient`, `radialGradient` and
//! `pattern` (SVG 2 §14).

use std::sync::Arc;

use rustomium_dom::NodeId;
use rustomium_gfx::{
    Affine, Brush, DisplayList, Gradient, GradientKind, GradientStop, Point, Rect,
};
use rustomium_style::computed::Rgba;
use rustomium_style::svg::{PaintFallback, SvgColor, SvgPaint};

use crate::parse::{self, Length, Unit};
use crate::path;
use crate::render::{Renderer, State, to_color};

/// Longest `href` chain followed between paint servers.
const MAX_CHAIN: usize = 16;
/// Most gradient stops used.
const MAX_STOPS: usize = 1024;

/// A resolved paint.
pub(crate) enum Painter {
    /// A brush in the user space of the painted element.
    Brush(Brush),
    /// A brush defined in a space mapped to user space by the transform.
    Transformed(Brush, Affine),
    /// A pattern.
    Pattern(PatternPaint),
}

/// A resolved pattern: tiles of `content` at `tile` (pattern space),
/// mapped to user space by `transform`.
pub(crate) struct PatternPaint {
    pub(crate) tile: Rect,
    pub(crate) transform: Affine,
    pub(crate) content: Arc<DisplayList>,
}

/// How gradient colours continue outside 0–1.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spread {
    Pad,
    Reflect,
    Repeat,
}

impl Renderer<'_> {
    /// Resolves a `fill`/`stroke` paint for an element with object
    /// bounding box `bbox`; `None` paints nothing.
    pub(crate) fn resolve_paint(
        &mut self,
        paint: &SvgPaint,
        opacity: f32,
        color: Rgba,
        st: &State,
        bbox: Option<Rect>,
    ) -> Option<Painter> {
        if opacity <= 0.0 {
            return None;
        }
        match paint {
            SvgPaint::None => None,
            SvgPaint::Color(c) => Some(Painter::Brush(Brush::Solid(to_color(*c, opacity)))),
            SvgPaint::CurrentColor => Some(Painter::Brush(Brush::Solid(to_color(color, opacity)))),
            SvgPaint::ContextFill | SvgPaint::ContextStroke => {
                let ctx = st.context.clone()?;
                let (p, o) = if *paint == SvgPaint::ContextFill {
                    (&ctx.fill, ctx.fill_opacity)
                } else {
                    (&ctx.stroke, ctx.stroke_opacity)
                };
                if matches!(p, SvgPaint::ContextFill | SvgPaint::ContextStroke) {
                    return None;
                }
                let mut outer = st.clone();
                outer.context = None;
                self.resolve_paint(p, opacity * o, ctx.color, &outer, ctx.bbox.or(bbox))
            }
            SvgPaint::Url(u, fallback) => {
                match self.lookup(u, &["linearGradient", "radialGradient", "pattern"]) {
                    Some(n) => {
                        if !self.enter(n) {
                            return None;
                        }
                        let out = self.paint_server(n, opacity, st, bbox);
                        self.leave();
                        out
                    }
                    None => match fallback {
                        PaintFallback::Unspecified | PaintFallback::None => None,
                        PaintFallback::Color(c) => {
                            Some(Painter::Brush(Brush::Solid(to_color(*c, opacity))))
                        }
                        PaintFallback::CurrentColor => {
                            Some(Painter::Brush(Brush::Solid(to_color(color, opacity))))
                        }
                    },
                }
            }
        }
    }

    /// The `href` chain of a paint server (itself first), following only
    /// elements named in `names`.
    fn chain(&self, n: NodeId, names: &[&str]) -> Vec<NodeId> {
        let mut out = vec![n];
        let mut cur = n;
        while out.len() < MAX_CHAIN {
            let Some(e) = self.dom.element(cur) else {
                break;
            };
            let Some(next) = crate::render::href(e).and_then(|h| self.lookup(h, names)) else {
                break;
            };
            if out.contains(&next) {
                break;
            }
            out.push(next);
            cur = next;
        }
        out
    }

    fn paint_server(
        &mut self,
        n: NodeId,
        opacity: f32,
        st: &State,
        bbox: Option<Rect>,
    ) -> Option<Painter> {
        let dom = self.dom;
        let e = dom.element(n)?;
        match &*e.local_name {
            "pattern" => self.pattern(n, st, bbox).map(Painter::Pattern),
            _ => self.gradient(n, opacity, st, bbox),
        }
    }

    /// The colour stops of a gradient chain.
    fn stops(&self, chain: &[NodeId], opacity: f32) -> Vec<GradientStop> {
        let dom = self.dom;
        let holder = chain.iter().copied().find(|&g| {
            dom.element_children(g)
                .any(|c| dom.element(c).is_some_and(|e| &*e.local_name == "stop"))
        });
        let Some(holder) = holder else {
            return Vec::new();
        };
        let mut out: Vec<GradientStop> = Vec::new();
        let mut last = 0.0f32;
        for c in dom.element_children(holder) {
            let Some(se) = dom.element(c) else { continue };
            if &*se.local_name != "stop" {
                continue;
            }
            if out.len() >= MAX_STOPS {
                break;
            }
            let offset = se
                .attribute_ns(None, "offset")
                .and_then(parse::length)
                .map_or(0.0, |l| match l.unit {
                    Unit::Percent => l.value / 100.0,
                    _ => l.value,
                })
                .clamp(0.0, 1.0)
                .max(last);
            last = offset;
            let style = self.style_for(c, None, false);
            let col = match style.svg.stop_color {
                SvgColor::Color(c) => c,
                SvgColor::CurrentColor => style.color,
            };
            out.push(GradientStop::new(
                offset,
                to_color(col, style.svg.stop_opacity * opacity),
            ));
        }
        out
    }

    fn gradient(
        &mut self,
        n: NodeId,
        opacity: f32,
        st: &State,
        bbox: Option<Rect>,
    ) -> Option<Painter> {
        let chain = self.chain(n, &["linearGradient", "radialGradient"]);
        let stops = self.stops(&chain, opacity);
        let last = stops.last()?.color;
        if stops.len() == 1 {
            return Some(Painter::Brush(Brush::Solid(last)));
        }
        let dom = self.dom;
        let attr = |name: &str| {
            chain
                .iter()
                .find_map(|&g| dom.element(g).and_then(|e| e.attribute_ns(None, name)))
        };
        let obb = attr("gradientUnits") != Some("userSpaceOnUse");
        let fs = self.style_for(n, None, false).font_size();
        let units = if obb {
            let b = bbox.filter(|b| b.width() > 0.0 && b.height() > 0.0)?;
            Affine::translate(b.x0, b.y0) * Affine::scale_non_uniform(b.width(), b.height())
        } else {
            Affine::IDENTITY
        };
        // An empty or invalid transform does not override the template's.
        let gt = chain
            .iter()
            .find_map(|&g| {
                dom.element(g)
                    .and_then(|e| e.attribute_ns(None, "gradientTransform"))
                    .and_then(parse::transform_opt)
            })
            .unwrap_or(Affine::IDENTITY);
        let t = units * gt;
        path::invert(t)?;
        let spread = match attr("spreadMethod") {
            Some("reflect") => Spread::Reflect,
            Some("repeat") => Spread::Repeat,
            _ => Spread::Pad,
        };
        let len = |name: &str, default: Length, axis: u8| -> f32 {
            let l = attr(name).and_then(parse::length).unwrap_or(default);
            if obb {
                match l.unit {
                    Unit::Percent => l.value / 100.0,
                    _ => l.value,
                }
            } else {
                match axis {
                    0 => st.len_x(l, fs),
                    1 => st.len_y(l, fs),
                    _ => st.len_other(l, fs),
                }
            }
        };
        let is_linear = dom
            .element(n)
            .is_some_and(|e| &*e.local_name == "linearGradient");
        if is_linear {
            let s = Point::new(
                len("x1", Length::percent(0.0), 0),
                len("y1", Length::percent(0.0), 1),
            );
            let e = Point::new(
                len("x2", Length::percent(100.0), 0),
                len("y2", Length::percent(0.0), 1),
            );
            if (e.x - s.x).abs() < 1e-9 && (e.y - s.y).abs() < 1e-9 {
                return Some(Painter::Brush(Brush::Solid(last)));
            }
            let (s, e) = map_linear(t, s, e)?;
            let (e, stops, repeat) = spread_linear(s, e, stops, spread);
            return Some(Painter::Brush(Brush::Gradient(Box::new(Gradient {
                kind: GradientKind::Linear { start: s, end: e },
                stops,
                repeat,
            }))));
        }
        let c = Point::new(
            len("cx", Length::percent(50.0), 0),
            len("cy", Length::percent(50.0), 1),
        );
        let r = len("r", Length::percent(50.0), 2);
        if r.is_nan() || r <= 0.0 {
            return Some(Painter::Brush(Brush::Solid(last)));
        }
        // The focal radius shifts the stops (the focal point itself is not
        // supported: gradients are drawn centred).
        let fr = len("fr", Length::percent(0.0), 2).clamp(0.0, r);
        let mut stops = stops;
        if fr > 0.0 {
            let k = fr / r;
            for s in &mut stops {
                s.offset = k + s.offset * (1.0 - k);
            }
        }
        let (r, stops, repeat) = spread_radial(r, stops, spread);
        let make = |center: Point, radius: f32| {
            Brush::Gradient(Box::new(Gradient {
                kind: GradientKind::Radial { center, radius },
                stops: stops.clone(),
                repeat,
            }))
        };
        if path::is_conformal(t) {
            let center = t.apply(c);
            return Some(Painter::Brush(make(center, r * path::scale_factor(t))));
        }
        Some(Painter::Transformed(make(c, r), t))
    }

    fn pattern(&mut self, n: NodeId, st: &State, bbox: Option<Rect>) -> Option<PatternPaint> {
        let chain = self.chain(n, &["pattern"]);
        let dom = self.dom;
        let attr = |name: &str| {
            chain
                .iter()
                .find_map(|&g| dom.element(g).and_then(|e| e.attribute_ns(None, name)))
        };
        let fs = self.style_for(n, None, false).font_size();
        let obb = attr("patternUnits") != Some("userSpaceOnUse");
        let content_obb = attr("patternContentUnits") == Some("objectBoundingBox");
        let b = bbox.filter(|b| b.width() > 0.0 && b.height() > 0.0);
        if (obb || content_obb) && b.is_none() {
            return None;
        }
        let frac = |l: Length| match l.unit {
            Unit::Percent => l.value / 100.0,
            _ => l.value,
        };
        let get = |name: &str| attr(name).and_then(parse::length).unwrap_or(Length::ZERO);
        let tile = if let (true, Some(b)) = (obb, b) {
            let x = b.x0 + frac(get("x")) * b.width();
            let y = b.y0 + frac(get("y")) * b.height();
            Rect::new(
                x,
                y,
                x + frac(get("width")) * b.width(),
                y + frac(get("height")) * b.height(),
            )
        } else {
            let x = st.len_x(get("x"), fs);
            let y = st.len_y(get("y"), fs);
            Rect::new(
                x,
                y,
                x + st.len_x(get("width"), fs),
                y + st.len_y(get("height"), fs),
            )
        };
        if !(tile.width() > 0.0 && tile.height() > 0.0) {
            return None;
        }
        let transform = chain
            .iter()
            .find_map(|&p| {
                dom.element(p)
                    .and_then(|e| e.attribute_ns(None, "patternTransform"))
                    .and_then(parse::transform_opt)
            })
            .unwrap_or(Affine::IDENTITY);
        path::invert(transform)?;
        if parse::view_box_disabled(attr("viewBox")) {
            return None;
        }
        let vb = attr("viewBox").and_then(parse::view_box);
        let ar = parse::aspect_ratio(attr("preserveAspectRatio").unwrap_or(""));
        let port = Rect::new(0.0, 0.0, tile.width(), tile.height());
        let content_t = match (vb, content_obb, b) {
            (Some(vb), _, _) => parse::view_box_transform(vb, ar, port),
            (None, true, Some(b)) => Affine::scale_non_uniform(b.width(), b.height()),
            _ => Affine::IDENTITY,
        };
        let holder = chain
            .iter()
            .copied()
            .find(|&p| dom.element_children(p).next().is_some())?;
        let style = self.style_for(holder, None, false);
        let saved = std::mem::take(&mut self.list);
        let mut inner = st.clone();
        inner.instance = false;
        inner.lum = false;
        inner.context = None;
        inner.ctm = st.ctm * transform * Affine::translate(tile.x0, tile.y0) * content_t;
        if let Some(vb) = vb {
            inner.vw = vb.width();
            inner.vh = vb.height();
        }
        let pushed = content_t != Affine::IDENTITY;
        if pushed {
            self.list.push_transform(content_t);
        }
        for c in dom.children(holder) {
            self.render_node(c, &style, &inner);
        }
        if pushed {
            self.list.pop();
        }
        let mut content = std::mem::replace(&mut self.list, saved);
        while content.depth() > 0 {
            content.pop();
        }
        Some(PatternPaint {
            tile,
            transform,
            content: Arc::new(content),
        })
    }
}

/// Maps a linear gradient vector through `t` (exact: an affine image of a
/// linear gradient is a linear gradient).
fn map_linear(t: Affine, s: Point, e: Point) -> Option<(Point, Point)> {
    let [a, b, c, d, _, _] = t.0;
    let det = a * d - b * c;
    if det.abs() < 1e-12 {
        return None;
    }
    let (dx, dy) = (f64::from(e.x - s.x), f64::from(e.y - s.y));
    let dd = dx * dx + dy * dy;
    // g = A^-T d / |d|²; A^-T = 1/det [d -b; -c a].
    let gx = (d * dx - b * dy) / det / dd;
    let gy = (-c * dx + a * dy) / det / dd;
    let gg = gx * gx + gy * gy;
    if gg <= 0.0 || !gg.is_finite() {
        return None;
    }
    let s2 = t.apply(s);
    let e2 = Point::new(s2.x + (gx / gg) as f32, s2.y + (gy / gg) as f32);
    Some((s2, e2))
}

/// Mirrors stops for `reflect`: the 0–1 range becomes 0–2 (forward then
/// backward), repeated.
fn reflect_stops(stops: Vec<GradientStop>) -> Vec<GradientStop> {
    let mut out: Vec<GradientStop> = stops
        .iter()
        .map(|s| GradientStop::new(s.offset / 2.0, s.color))
        .collect();
    out.extend(
        stops
            .iter()
            .rev()
            .map(|s| GradientStop::new(1.0 - s.offset / 2.0, s.color)),
    );
    out
}

fn spread_linear(
    s: Point,
    e: Point,
    stops: Vec<GradientStop>,
    spread: Spread,
) -> (Point, Vec<GradientStop>, bool) {
    match spread {
        Spread::Pad => (e, stops, false),
        Spread::Repeat => (e, stops, true),
        Spread::Reflect => (
            Point::new(s.x + 2.0 * (e.x - s.x), s.y + 2.0 * (e.y - s.y)),
            reflect_stops(stops),
            true,
        ),
    }
}

fn spread_radial(
    r: f32,
    stops: Vec<GradientStop>,
    spread: Spread,
) -> (f32, Vec<GradientStop>, bool) {
    match spread {
        Spread::Pad => (r, stops, false),
        Spread::Repeat => (r, stops, true),
        Spread::Reflect => (r * 2.0, reflect_stops(stops), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_mapping_is_exact() {
        // Scaling x by 2 doubles the gradient vector.
        let (s, e) = map_linear(
            Affine::scale_non_uniform(2.0, 1.0),
            Point::new(0.0, 0.0),
            Point::new(1.0, 0.0),
        )
        .unwrap();
        assert_eq!(s, Point::new(0.0, 0.0));
        assert!((e.x - 2.0).abs() < 1e-5 && e.y.abs() < 1e-5);
        // A skew keeps isolines parallel to the skewed axis: the gradient
        // along x under skewY stays horizontal in offset terms.
        let t = Affine([1.0, 1.0, 0.0, 1.0, 0.0, 0.0]);
        let (s, e) = map_linear(t, Point::new(0.0, 0.0), Point::new(1.0, 0.0)).unwrap();
        // Point (1, 1) = t(1, 0) must be at offset 1.
        let (dx, dy) = (e.x - s.x, e.y - s.y);
        let off = (1.0 * dx + 1.0 * dy) / (dx * dx + dy * dy);
        assert!((off - 1.0).abs() < 1e-5);
        assert!(map_linear(Affine([0.0; 6]), Point::new(0.0, 0.0), Point::new(1.0, 0.0)).is_none());
    }

    #[test]
    fn reflect_doubles() {
        let stops = vec![
            GradientStop::new(0.0, rustomium_gfx::Color::BLACK),
            GradientStop::new(1.0, rustomium_gfx::Color::WHITE),
        ];
        let r = reflect_stops(stops);
        assert_eq!(r.len(), 4);
        assert_eq!(r[1].offset, 0.5);
        assert_eq!(r[3].color, rustomium_gfx::Color::BLACK);
        let (r, _, rep) = spread_radial(5.0, Vec::new(), Spread::Reflect);
        assert_eq!((r, rep), (10.0, true));
    }
}
