//! SVG filters (Filter Effects 1): the `filter` property on SVG elements,
//! with `url()` references to `<filter>` elements and the CSS filter
//! functions.
//!
//! A filtered element's content is rendered to its own display list,
//! rasterized on the CPU over the filter region (at the current device
//! scale, on a pixel grid aligned with the device pixels when the user
//! space is not rotated), run through the primitive graph ([`ops`]) and
//! drawn back as an image. Clipping, masking and opacity apply to the
//! result. Elements without `filter` pay nothing.

mod blur;
pub(crate) mod ops;

use std::collections::HashMap;

use rustomium_dom::{ElementData, Namespace, NodeId};
use rustomium_gfx::{Affine, CpuRenderer, DisplayItem, DisplayList, Point, Rect, RgbaImage};
use rustomium_style::svg::{ColorInterpolation, FilterFunction, SvgColor};

use crate::parse::{self, Length, Unit};
use crate::path;
use crate::render::{Renderer, State, Style, href};
use ops::{Buffer, IRect, Px};

/// Most pixels of one filter raster (the resolution drops beyond).
const MAX_FILTER_PIXELS: f32 = 4096.0 * 2048.0;
/// Longest side of a filter raster.
const MAX_FILTER_SIDE: f32 = 8192.0;
/// Most primitives evaluated for one filter.
const MAX_PRIMITIVES: usize = 256;
/// Most `<filter>` references followed through `href`.
const MAX_HREF_CHAIN: usize = 8;

/// The pixel grid of a filter raster.
pub(crate) struct Grid {
    /// User space to raster pixels.
    m: Affine,
    /// Raster pixels to user space.
    inv: Affine,
    w: usize,
    h: usize,
    /// Raster pixels to the user space, for drawing the result.
    pixel_to_user_s: Affine,
    /// The raster in the "S" space (integers).
    p: Rect,
}

impl Grid {
    /// The grid covering `region` (user space) for an element whose user
    /// space maps to the root by `ctm`, at `raster_scale` device pixels per
    /// root unit.
    fn new(region: Rect, ctm: Affine, raster_scale: f32) -> Option<Grid> {
        let [a, b, c, d, _, _] = ctm.0;
        let axis_aligned = b.abs() < 1e-9 && c.abs() < 1e-9;
        let mut s = if axis_aligned {
            Affine::scale(raster_scale) * ctm
        } else {
            Affine::scale(path::scale_factor(ctm) * raster_scale)
        };
        if !s.0.iter().all(|v| v.is_finite()) || (a * d - b * c).abs() < 1e-12 {
            return None;
        }
        let q = path::map_rect(s, region);
        let (pw, ph) = (q.width().ceil() + 1.0, q.height().ceil() + 1.0);
        if !(pw.is_finite() && ph.is_finite() && pw >= 2.0 && ph >= 2.0) {
            return None;
        }
        let mut p = round_out(q);
        let longest = pw.max(ph);
        let mut k = 1.0f32;
        if pw * ph > MAX_FILTER_PIXELS {
            k = (MAX_FILTER_PIXELS / (pw * ph)).sqrt();
        }
        if longest * k > MAX_FILTER_SIDE {
            k = MAX_FILTER_SIDE / longest;
        }
        if k < 1.0 {
            s = Affine::scale(k) * s;
            p = round_out(path::map_rect(s, region));
        }
        if !(p.width() >= 1.0
            && p.height() >= 1.0
            && p.width() <= MAX_FILTER_SIDE + 2.0
            && p.height() <= MAX_FILTER_SIDE + 2.0)
        {
            return None;
        }
        let m = Affine::translate(-p.x0, -p.y0) * s;
        let inv = path::invert(m)?;
        let pixel_to_user_s = path::invert(s)?;
        Some(Grid {
            m,
            inv,
            w: p.width() as usize,
            h: p.height() as usize,
            pixel_to_user_s,
            p,
        })
    }

    /// Whether `region` exceeds the raster limits at full resolution.
    fn too_large(region: Rect, ctm: Affine, raster_scale: f32) -> bool {
        let k = path::scale_factor(ctm) * raster_scale;
        let (w, h) = (region.width() * k, region.height() * k);
        !(w * h <= MAX_FILTER_PIXELS && w.max(h) <= MAX_FILTER_SIDE)
    }

    /// A user space rectangle in raster pixels (edges rounded).
    fn rect(&self, r: Rect) -> IRect {
        let q = path::map_rect(self.m, r);
        let f = |v: f32| v.round().clamp(-1.0e6, 1.0e6) as i32;
        IRect::new(f(q.x0), f(q.y0), f(q.x1), f(q.y1))
    }

    /// Raster pixels per user unit along x.
    fn sx(&self) -> f32 {
        let [a, b, ..] = self.m.0;
        (a * a + b * b).sqrt() as f32
    }

    /// Raster pixels per user unit along y.
    fn sy(&self) -> f32 {
        let [_, _, c, d, ..] = self.m.0;
        (c * c + d * d).sqrt() as f32
    }

    /// A user space vector in raster pixels.
    fn vec(&self, dx: f32, dy: f32) -> (f32, f32) {
        let [a, b, c, d, ..] = self.m.0;
        let (dx, dy) = (f64::from(dx), f64::from(dy));
        ((a * dx + c * dy) as f32, (b * dx + d * dy) as f32)
    }

    fn bounds(&self) -> IRect {
        IRect::new(0, 0, self.w as i32, self.h as i32)
    }
}

fn round_out(r: Rect) -> Rect {
    let f = |v: f32| v.clamp(-1.0e7, 1.0e7);
    Rect::new(
        f(r.x0).floor(),
        f(r.y0).floor(),
        f(r.x1).ceil(),
        f(r.y1).ceil(),
    )
}

/// One step of a `filter` list.
enum Step {
    /// A `<filter>` element.
    Element(FilterDef),
    /// A CSS filter function.
    Function(FilterFunction),
}

/// A resolved `<filter>` element.
struct FilterDef {
    /// The element holding the primitives.
    primitives_of: NodeId,
    /// The element itself (for styles).
    node: NodeId,
    /// Filter region in user space.
    region: Rect,
    /// `primitiveUnits="objectBoundingBox"`.
    obb: bool,
}

/// What a `filter` list does to an element.
enum Plan {
    /// Not filtered (the list is ignored).
    Ignore,
    /// Nothing is rendered.
    Hide,
    /// Apply these steps over this region.
    Apply(Vec<Step>, Rect),
}

/// A primitive result: its pixels and subregion.
#[derive(Clone)]
struct Res {
    buf: Buffer,
    sub: IRect,
    /// Derived from `currentcolor` or other content that must not be
    /// observable through a displacement map (Filter Effects 1 §11).
    tainted: bool,
}

impl Renderer<'_> {
    /// Draws `content` (the element's rendering in its user space) through
    /// `filters`.
    pub(crate) fn apply_filter(
        &mut self,
        style: &Style,
        st: &State,
        filters: &[FilterFunction],
        content: DisplayList,
        bbox: Option<Rect>,
    ) {
        // A chain of functions without effect (`blur(0)`, often used to
        // force compositing layers) draws the content as it is.
        if filters.iter().all(is_identity) {
            self.list.push_list(std::sync::Arc::new(content));
            return;
        }
        let plan = self.plan(style, st, filters, &content, bbox);
        let (steps, mut region) = match plan {
            Plan::Ignore => {
                self.list.push_list(std::sync::Arc::new(content));
                return;
            }
            Plan::Hide => return,
            Plan::Apply(steps, region) => (steps, region),
        };
        if let Some(clip) = self.filter_clip.take() {
            region = region.intersect(&clip);
            if !(region.width() > 0.0 && region.height() > 0.0) {
                return;
            }
        }
        let scale = if self.opts.raster_scale > 0.0 {
            self.opts.raster_scale
        } else {
            2.0
        };
        if let Some(limit) = self.filter_limit
            && Grid::too_large(region, st.ctm, scale)
            && let Some(inv) = path::invert(st.ctm)
        {
            // Only the visible part (with a margin for blurs and offsets).
            let margin = limit.width().max(limit.height()) * 0.5;
            let limit = path::map_rect(inv, limit.inflate(margin, margin));
            region = region.intersect(&limit);
            self.filter_limited = true;
            if !(region.width() > 0.0 && region.height() > 0.0) {
                return;
            }
        }
        let Some(grid) = Grid::new(region, st.ctm, scale) else {
            return;
        };
        let mut drawn = rasterize(&content, &grid);
        // A blur alone (most backdrop filters) works on the bytes.
        if let [Step::Function(FilterFunction::Blur(s))] = steps[..]
            && blur::blur_bytes(
                &mut drawn.data,
                grid.w,
                s * grid.sx(),
                s * grid.sy(),
                threads(grid.w * grid.h),
            )
        {
            self.filtered(drawn, &grid, st);
            return;
        }
        let mut source = to_buffer(drawn, &grid);
        let mut tainted = false;
        for step in &steps {
            let out = match step {
                Step::Element(def) => self.run_filter(def, style, st, &grid, source, tainted, bbox),
                Step::Function(f) => {
                    if let FilterFunction::DropShadow {
                        color: SvgColor::CurrentColor,
                        ..
                    } = f
                    {
                        tainted = true;
                    }
                    Some((run_function(f, style, &grid, source), tainted))
                }
            };
            match out {
                Some((b, t)) => {
                    source = b;
                    tainted = t;
                }
                None => return,
            }
        }
        self.filtered(to_image(source.into_space(false)), &grid, st);
    }

    /// Draws the result of a filter.
    fn filtered(&mut self, image: RgbaImage, grid: &Grid, st: &State) {
        let mut image = rustomium_gfx::Image::from_rgba(image);
        if st.lum {
            // Luminance must be taken of the composited mask content:
            // make the mask render it in colour and convert it as a whole.
            self.lum_dark = true;
            image = image.luminance_to_alpha();
        }
        self.list.push_transform(grid.pixel_to_user_s);
        self.list.image(image, grid.p);
        self.list.pop();
    }

    /// See [`crate::filter_html`].
    pub(crate) fn filter_html(
        &mut self,
        node: NodeId,
        content: &DisplayList,
        border_box: Rect,
        transform: Affine,
    ) -> Option<DisplayList> {
        let filters = self.style_for(node, None, false).svg.filter.clone()?;
        self.filter_html_with(
            node, &filters, content, border_box, transform, false, None,
        )
    }

    /// [`Self::filter_html`] with the filter functions `filters` (a
    /// `backdrop-filter` when `backdrop`: `content` is then clipped to the
    /// border box and its mirror images around it, and the filter region
    /// keeps to that, see [`backdrop_clip`]). `part` (in the coordinates of
    /// `border_box`): the part of a backdrop's result that is needed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn filter_html_with(
        &mut self,
        node: NodeId,
        filters: &[FilterFunction],
        content: &DisplayList,
        border_box: Rect,
        transform: Affine,
        backdrop: bool,
        part: Option<Rect>,
    ) -> Option<DisplayList> {
        let style = self.style_for(node, None, false);
        let (w, h) = (border_box.width(), border_box.height());
        let st = State {
            vw: w,
            vh: h,
            ctm: transform * Affine::translate(border_box.x0, border_box.y0),
            instance: false,
            lum: false,
            context: None,
            hit: None,
        };
        let mut local = DisplayList::new();
        local.push_transform(Affine::translate(-border_box.x0, -border_box.y0));
        if backdrop {
            // (Large: the whole page painted so far, shared, not copied.)
            local.push_list(std::sync::Arc::new(content.clone()));
        } else {
            local.append(content);
        }
        local.pop();
        let bbox = (w > 0.0 && h > 0.0).then(|| Rect::new(0.0, 0.0, w, h));
        self.filter_clip = if backdrop {
            Some(bbox.map_or(Rect::new(0.0, 0.0, 0.0, 0.0), |b| {
                let clip = backdrop_clip(b, filters);
                match part {
                    Some(p) => {
                        // What the filters read around the part, too.
                        let reach = reach(filters);
                        let p = Rect::new(
                            p.x0 - border_box.x0,
                            p.y0 - border_box.y0,
                            p.x1 - border_box.x0,
                            p.y1 - border_box.y0,
                        );
                        clip.intersect(&p.inflate(reach, reach))
                    }
                    None => clip,
                }
            }))
        } else {
            None
        };
        self.list
            .push_transform(Affine::translate(border_box.x0, border_box.y0));
        self.apply_filter(&style, &st, filters, local, bbox);
        self.list.pop();
        Some(std::mem::take(&mut self.list))
    }

    /// Resolves the steps of a `filter` list and the region they cover.
    fn plan(
        &mut self,
        style: &Style,
        st: &State,
        filters: &[FilterFunction],
        content: &DisplayList,
        bbox: Option<Rect>,
    ) -> Plan {
        let mut steps = Vec::new();
        let mut region: Option<Rect> = None;
        let mut visual: Option<Rect> = None;
        for f in filters {
            match f {
                FilterFunction::Url(u) => {
                    let Some(n) = self.lookup(u, &["filter"]) else {
                        // A missing or wrong reference: no filter at all
                        // (Filter Effects 1 §5).
                        return Plan::Ignore;
                    };
                    let Some(def) = self.filter_def(n, style, st, bbox) else {
                        return Plan::Hide;
                    };
                    region = path::union(region, Some(def.region));
                    steps.push(Step::Element(def));
                }
                f => {
                    // (A clipped input, a backdrop: the clip bounds it,
                    // without walking the whole page it holds.)
                    if visual.is_none() && region.is_none() {
                        visual = self.filter_clip;
                    }
                    let base = match region {
                        Some(r) => r,
                        None => match visual {
                            Some(v) => v,
                            None => {
                                let Some(v) = list_bounds(content) else {
                                    return Plan::Hide;
                                };
                                visual = Some(v);
                                v
                            }
                        },
                    };
                    let (grow, shift) = function_extent(f);
                    let mut r = base.inflate(grow, grow);
                    r = r.union(&Rect::new(
                        r.x0 + shift.0,
                        r.y0 + shift.1,
                        r.x1 + shift.0,
                        r.y1 + shift.1,
                    ));
                    region = Some(r);
                    steps.push(Step::Function(f.clone()));
                }
            }
        }
        match region {
            Some(r) if r.width() > 0.0 && r.height() > 0.0 => Plan::Apply(steps, r),
            _ => Plan::Hide,
        }
    }

    /// Resolves a `<filter>` element (attributes inherited through
    /// `href`); `None` when its region is empty or it has no primitives
    /// (the element is then not rendered).
    fn filter_def(
        &mut self,
        node: NodeId,
        style: &Style,
        st: &State,
        bbox: Option<Rect>,
    ) -> Option<FilterDef> {
        let dom = self.dom;
        let mut chain = vec![node];
        let mut cur = node;
        while chain.len() < MAX_HREF_CHAIN {
            let Some(next) = dom
                .element(cur)
                .and_then(href)
                .and_then(|h| self.lookup(h, &["filter"]))
            else {
                break;
            };
            if chain.contains(&next) {
                break;
            }
            chain.push(next);
            cur = next;
        }
        let attr = |name: &str| {
            chain
                .iter()
                .find_map(|&n| dom.element(n).and_then(|e| e.attribute_ns(None, name)))
        };
        let primitives_of = chain
            .iter()
            .copied()
            .find(|&n| dom.children(n).any(|c| is_primitive(dom.element(c))))?;
        let obb_units = attr("filterUnits") != Some("userSpaceOnUse");
        let obb = attr("primitiveUnits") == Some("objectBoundingBox");
        let fs = style.font_size();
        let len =
            |name: &str, default: Length| attr(name).and_then(parse::length).unwrap_or(default);
        let x = len("x", Length::percent(-10.0));
        let y = len("y", Length::percent(-10.0));
        let w = len("width", Length::percent(120.0));
        let h = len("height", Length::percent(120.0));
        let region = if obb_units {
            let b = bbox.filter(|b| b.width() > 0.0 && b.height() > 0.0)?;
            Rect::new(
                b.x0 + fraction(x) * b.width(),
                b.y0 + fraction(y) * b.height(),
                b.x0 + (fraction(x) + fraction(w)) * b.width(),
                b.y0 + (fraction(y) + fraction(h)) * b.height(),
            )
        } else {
            let (x, y) = (st.len_x(x, fs), st.len_y(y, fs));
            Rect::new(x, y, x + st.len_x(w, fs), y + st.len_y(h, fs))
        };
        if !(region.width() > 0.0 && region.height() > 0.0) {
            return None;
        }
        Some(FilterDef {
            primitives_of,
            node,
            region,
            obb,
        })
    }

    /// Runs the primitives of a `<filter>` on `source` (sRGB); `None` when
    /// the element is not rendered. Returns the result and whether it is
    /// tainted.
    #[allow(clippy::too_many_arguments)]
    fn run_filter(
        &mut self,
        def: &FilterDef,
        style: &Style,
        st: &State,
        grid: &Grid,
        source: Buffer,
        source_tainted: bool,
        bbox: Option<Rect>,
    ) -> Option<(Buffer, bool)> {
        let dom = self.dom;
        let region = grid.rect(def.region).intersect(&grid.bounds());
        let mut source = source;
        source.clip(region);
        let filter_style = self.style_for(def.node, Some(style), false);
        let mut cx = Ctx {
            grid,
            region,
            bbox,
            obb: def.obb,
            st: st.clone(),
            source,
            source_tainted,
            source_alpha: None,
            results: HashMap::new(),
            last: None,
            filter_region_user: def.region,
        };
        let mut count = 0;
        for c in dom.children(def.primitives_of) {
            let Some(e) = dom.element(c) else { continue };
            if !is_primitive(Some(e)) {
                continue;
            }
            count += 1;
            if count > MAX_PRIMITIVES || !self.spend() {
                break;
            }
            let ps = self.style_for(c, Some(&filter_style), false);
            let res = self.primitive(c, e, &ps, &mut cx)?;
            if let Some(name) = e.attribute_ns(None, "result")
                && !name.trim().is_empty()
            {
                cx.results.insert(name.trim().to_owned(), res.clone());
            }
            cx.last = Some(res);
        }
        let out = cx.last?;
        Some((out.buf, out.tainted))
    }

    /// Evaluates one primitive; `None` when the filter is in error.
    fn primitive(
        &mut self,
        node: NodeId,
        e: &ElementData,
        ps: &Style,
        cx: &mut Ctx<'_>,
    ) -> Option<Res> {
        let linear = ps.svg.color_interpolation_filters != ColorInterpolation::SRgb;
        let name: &str = &e.local_name;
        let num = |n: &str, d: f32| e.attribute_ns(None, n).and_then(parse::number).unwrap_or(d);
        let nums = |n: &str| {
            e.attribute_ns(None, n)
                .and_then(|v| parse::strict_numbers(v, 1 << 20))
        };
        let grid = cx.grid;
        // Inputs.
        let in1 = cx.input(e.attribute_ns(None, "in"));
        let in2 = matches!(name, "feBlend" | "feComposite" | "feDisplacementMap")
            .then(|| cx.input(e.attribute_ns(None, "in2")));
        let merge_inputs: Vec<Input> = if name == "feMerge" {
            self.dom
                .children(node)
                .filter_map(|c| {
                    let ce = self.dom.element(c)?;
                    (ce.namespace == Some(Namespace::Svg) && &*ce.local_name == "feMergeNode")
                        .then(|| cx.input(ce.attribute_ns(None, "in")))
                })
                .collect()
        } else {
            Vec::new()
        };
        // Default subregion: the union of the inputs' subregions, or the
        // filter region without inputs or with a standard input.
        let default_sub = match name {
            "feFlood" | "feImage" | "feTurbulence" => cx.region,
            "feMerge" if merge_inputs.is_empty() => cx.region,
            "feMerge" => merge_inputs
                .iter()
                .fold(IRect::EMPTY, |a, i| a.union(&cx.sub_of(i))),
            _ => {
                let mut r = cx.sub_of(&in1);
                if let Some(i2) = &in2 {
                    r = r.union(&cx.sub_of(i2));
                }
                r
            }
        };
        let sub = cx.subregion(e, ps, default_sub);
        let current =
            |c: SvgColor, bit: u8| c == SvgColor::CurrentColor || ps.svg.tainted_colors & bit != 0;
        let mut tainted = match name {
            "feFlood" => current(ps.svg.flood_color, rustomium_style::svg::TAINT_FLOOD),
            "feImage" => false,
            "feTurbulence" => false,
            "feMerge" => merge_inputs.iter().any(|i| cx.taint_of(i)),
            _ => cx.taint_of(&in1) || in2.as_ref().is_some_and(|i| cx.taint_of(i)),
        };
        match name {
            "feDropShadow" => {
                tainted |= current(ps.svg.flood_color, rustomium_style::svg::TAINT_FLOOD);
            }
            "feDiffuseLighting" | "feSpecularLighting" => {
                tainted |= current(ps.svg.lighting_color, rustomium_style::svg::TAINT_LIGHTING);
            }
            // The map's taint does not spread (Filter Effects 1 §11).
            "feDisplacementMap" => tainted = cx.taint_of(&in1),
            _ => {}
        }
        let buf_in = |cx: &mut Ctx<'_>, i: &Input| cx.fetch(i).into_space(linear);
        let flood_color = |c: SvgColor, opacity: f32| -> Px {
            let c = match c {
                SvgColor::Color(c) => c,
                SvgColor::CurrentColor => ps.color,
            };
            let mut rgb = [c.r, c.g, c.b];
            if linear {
                rgb = rgb.map(ops::srgb_to_linear);
            }
            [rgb[0], rgb[1], rgb[2], (c.a * opacity).clamp(0.0, 1.0)]
        };
        let buf = match name {
            "feFlood" => {
                let mut b = Buffer::new(grid.w, grid.h, linear);
                ops::flood(
                    &mut b,
                    sub,
                    flood_color(ps.svg.flood_color, ps.svg.flood_opacity),
                );
                b
            }
            "feOffset" => {
                let (dx, dy) = cx.user_vec(num("dx", 0.0), num("dy", 0.0));
                let (dx, dy) = grid.vec(dx, dy);
                let src = buf_in(cx, &in1);
                ops::offset(&src, dx.round() as i32, dy.round() as i32, sub)
            }
            "feGaussianBlur" => {
                let v = nums("stdDeviation").unwrap_or_default();
                let (a, b) = match v.as_slice() {
                    [] => (0.0, 0.0),
                    [a] => (*a, *a),
                    [a, b] => (*a, *b),
                    _ => (0.0, 0.0),
                };
                let (a, b) = cx.user_vec(a.max(0.0), b.max(0.0));
                let src = buf_in(cx, &in1);
                ops::gaussian_blur(src, a * grid.sx(), b * grid.sy(), sub)
            }
            "feDropShadow" => {
                let v = nums("stdDeviation").unwrap_or_else(|| vec![2.0]);
                let (a, b) = match v.as_slice() {
                    [a] => (*a, *a),
                    [a, b] => (*a, *b),
                    _ => (0.0, 0.0),
                };
                let (a, b) = cx.user_vec(a.max(0.0), b.max(0.0));
                let (dx, dy) = cx.user_vec(num("dx", 2.0), num("dy", 2.0));
                let (dx, dy) = grid.vec(dx, dy);
                let src = buf_in(cx, &in1);
                let color = flood_color(ps.svg.flood_color, ps.svg.flood_opacity);
                let mut shadow = src.blank();
                for (o, s) in shadow.px.iter_mut().zip(&src.px) {
                    let k = s[3] * color[3];
                    *o = [color[0] * k, color[1] * k, color[2] * k, k];
                }
                let blurred =
                    ops::gaussian_blur(shadow, a * grid.sx(), b * grid.sy(), src.bounds());
                let mut out = ops::offset(&blurred, dx.round() as i32, dy.round() as i32, sub);
                ops::merge_over(&mut out, &src, sub);
                out
            }
            "feBlend" => {
                let mode = e
                    .attribute_ns(None, "mode")
                    .map_or(Some(ops::BlendMode::Normal), ops::BlendMode::parse)
                    .unwrap_or(ops::BlendMode::Normal);
                let a = buf_in(cx, &in1);
                let b = buf_in(cx, in2.as_ref()?);
                ops::blend(&a, &b, mode, sub)
            }
            "feComposite" => {
                let op = match e.attribute_ns(None, "operator").map(str::trim) {
                    Some("in") => ops::CompositeOp::In,
                    Some("out") => ops::CompositeOp::Out,
                    Some("atop") => ops::CompositeOp::Atop,
                    Some("xor") => ops::CompositeOp::Xor,
                    Some("lighter") => ops::CompositeOp::Lighter,
                    Some("arithmetic") => ops::CompositeOp::Arithmetic(
                        num("k1", 0.0),
                        num("k2", 0.0),
                        num("k3", 0.0),
                        num("k4", 0.0),
                    ),
                    _ => ops::CompositeOp::Over,
                };
                let a = buf_in(cx, &in1);
                let b = buf_in(cx, in2.as_ref()?);
                ops::composite(&a, &b, op, sub)
            }
            "feMerge" => {
                let mut out = Buffer::new(grid.w, grid.h, linear);
                for i in &merge_inputs {
                    let b = buf_in(cx, i);
                    ops::merge_over(&mut out, &b, sub);
                }
                out
            }
            "feColorMatrix" => {
                let src = buf_in(cx, &in1);
                let values = e.attribute_ns(None, "values");
                match e
                    .attribute_ns(None, "type")
                    .map(str::trim)
                    .unwrap_or("matrix")
                {
                    "saturate" => {
                        let s = values.and_then(parse::number).unwrap_or(1.0).max(0.0);
                        ops::color_matrix(&src, &saturate_matrix(s), sub)
                    }
                    "hueRotate" => {
                        let d = values.and_then(parse::number).unwrap_or(0.0);
                        ops::color_matrix(&src, &hue_rotate_matrix(d), sub)
                    }
                    "luminanceToAlpha" => ops::luminance_to_alpha(&src, sub),
                    _ => match values.and_then(|v| parse::strict_numbers(v, 20)) {
                        Some(v) if v.len() == 20 => {
                            let m: [f32; 20] = std::array::from_fn(|i| v[i]);
                            ops::color_matrix(&src, &m, sub)
                        }
                        _ => ops::copy(&src, sub),
                    },
                }
            }
            "feComponentTransfer" => {
                let mut f: [ops::Transfer; 4] = std::array::from_fn(|_| ops::Transfer::Identity);
                for c in self.dom.children(node) {
                    let Some(ce) = self.dom.element(c) else {
                        continue;
                    };
                    if ce.namespace != Some(Namespace::Svg) {
                        continue;
                    }
                    let k = match &*ce.local_name {
                        "feFuncR" => 0,
                        "feFuncG" => 1,
                        "feFuncB" => 2,
                        "feFuncA" => 3,
                        _ => continue,
                    };
                    f[k] = transfer(ce);
                }
                let src = buf_in(cx, &in1);
                ops::component_transfer(&src, &f, sub)
            }
            "feMorphology" => {
                let v = nums("radius").unwrap_or_default();
                let (a, b) = match v.as_slice() {
                    [a] => (*a, *a),
                    [a, b] => (*a, *b),
                    _ => (0.0, 0.0),
                };
                let src = buf_in(cx, &in1);
                if a < 0.0 || b < 0.0 || (a == 0.0 && b == 0.0) {
                    ops::copy(&src, sub)
                } else {
                    let (a, b) = cx.user_vec(a, b);
                    let rx = (a * grid.sx()).round().max(0.0) as usize;
                    let ry = (b * grid.sy()).round().max(0.0) as usize;
                    let dilate = e.attribute_ns(None, "operator").map(str::trim) == Some("dilate");
                    ops::morphology(&src, rx, ry, dilate, sub)
                }
            }
            "feTile" => {
                let tile = cx.sub_of(&in1);
                let src = buf_in(cx, &in1);
                ops::tile(&src, tile, sub)
            }
            "feImage" => self.fe_image(e, cx, sub, linear),
            "feTurbulence" => fe_turbulence(e, cx, sub, linear),
            "feConvolveMatrix" => {
                let edges = cx.sub_of(&in1);
                let src = buf_in(cx, &in1);
                fe_convolve(e, &src, edges, sub)
            }
            "feDisplacementMap" => {
                let scale = num("scale", 0.0);
                let (sx, sy) = cx.user_vec(scale, scale);
                let channel = |n: &str| match e.attribute_ns(None, n).map(str::trim) {
                    Some("R") => 0,
                    Some("G") => 1,
                    Some("B") => 2,
                    _ => 3,
                };
                let src = buf_in(cx, &in1);
                let in2 = in2.as_ref()?;
                if cx.taint_of(in2) {
                    // A tainted map must not be observable: pass through.
                    let mut b = src;
                    b.clip(sub);
                    return Some(Res {
                        buf: b,
                        sub,
                        tainted,
                    });
                }
                let map = buf_in(cx, in2);
                ops::displacement(
                    &src,
                    &map,
                    sx * grid.sx(),
                    sy * grid.sy(),
                    channel("xChannelSelector"),
                    channel("yChannelSelector"),
                    sub,
                )
            }
            "feDiffuseLighting" | "feSpecularLighting" => {
                let edges = cx.sub_of(&in1);
                let src = buf_in(cx, &in1);
                self.fe_lighting(node, e, ps, cx, &src, edges, sub, linear)
            }
            _ => Buffer::new(grid.w, grid.h, linear),
        };
        let mut buf = buf;
        buf.clip(sub);
        Some(Res { buf, sub, tainted })
    }

    #[allow(clippy::too_many_arguments)]
    fn fe_lighting(
        &mut self,
        node: NodeId,
        e: &ElementData,
        ps: &Style,
        cx: &Ctx<'_>,
        src: &Buffer,
        edges: IRect,
        sub: IRect,
        linear: bool,
    ) -> Buffer {
        let num = |n: &str, d: f32| e.attribute_ns(None, n).and_then(parse::number).unwrap_or(d);
        let specular = &*e.local_name == "feSpecularLighting";
        let dom = self.dom;
        let light = dom.children(node).find_map(|c| {
            let le = dom.element(c)?;
            if le.namespace != Some(Namespace::Svg) {
                return None;
            }
            let ln = |n: &str, d: f32| {
                le.attribute_ns(None, n)
                    .and_then(parse::number)
                    .unwrap_or(d)
            };
            match &*le.local_name {
                "feDistantLight" => Some(ops::Light::Distant {
                    azimuth: ln("azimuth", 0.0),
                    elevation: ln("elevation", 0.0),
                }),
                "fePointLight" => Some(ops::Light::Point {
                    pos: cx.light_point(ln("x", 0.0), ln("y", 0.0), ln("z", 0.0)),
                }),
                "feSpotLight" => Some(ops::Light::Spot {
                    pos: cx.light_point(ln("x", 0.0), ln("y", 0.0), ln("z", 0.0)),
                    at: cx.light_point(
                        ln("pointsAtX", 0.0),
                        ln("pointsAtY", 0.0),
                        ln("pointsAtZ", 0.0),
                    ),
                    exponent: ln("specularExponent", 1.0),
                    cone: le
                        .attribute_ns(None, "limitingConeAngle")
                        .and_then(parse::number),
                }),
                _ => None,
            }
        });
        let Some(light) = light else {
            return src.blank();
        };
        let c = match ps.svg.lighting_color {
            SvgColor::Color(c) => c,
            SvgColor::CurrentColor => ps.color,
        };
        let mut color = [c.r, c.g, c.b];
        if linear {
            color = color.map(ops::srgb_to_linear);
        }
        let exponent = if specular {
            let x = num("specularExponent", 1.0);
            if !(1.0..=128.0).contains(&x) {
                return src.blank();
            }
            Some(x)
        } else {
            None
        };
        let constant = if specular {
            num("specularConstant", 1.0)
        } else {
            num("diffuseConstant", 1.0)
        };
        if constant < 0.0 {
            return src.blank();
        }
        let p = ops::Lighting {
            surface_scale: num("surfaceScale", 1.0),
            constant,
            specular_exponent: exponent,
            color,
            light,
            z_scale: (cx.grid.sx() * cx.grid.sy()).sqrt(),
        };
        let mut out = ops::lighting(src, &p, edges, sub);
        out.linear = linear;
        out
    }

    fn fe_image(&mut self, e: &ElementData, cx: &Ctx<'_>, sub: IRect, linear: bool) -> Buffer {
        let grid = cx.grid;
        let blank = Buffer::new(grid.w, grid.h, linear);
        let Some(h) = href(e).map(str::trim).filter(|h| !h.is_empty()) else {
            return blank;
        };
        let mut list = DisplayList::new();
        if h.starts_with('#') || parse::fragment(h, self.opts.document_url).is_some() {
            // An element, rendered like `<use>` would (in the user space
            // of the filtered element).
            let Some(target) = self.lookup(h, &[]) else {
                return blank;
            };
            if !self.enter(target) {
                return blank;
            }
            let saved = std::mem::take(&mut self.list);
            let parent = self.style_for(target, None, false);
            let mut st = cx.st.clone();
            st.lum = false;
            self.render_node(target, &parent, &st);
            list = std::mem::replace(&mut self.list, saved);
            self.leave();
            while list.depth() > 0 {
                list.pop();
            }
        } else {
            let Some(img) = self.opts.images.and_then(|l| l.image(h)) else {
                return blank;
            };
            let (iw, ih) = (img.width() as f32, img.height() as f32);
            if !(iw > 0.0 && ih > 0.0) {
                return blank;
            }
            let port = cx.sub_user(e);
            let ar = parse::aspect_ratio(e.attribute_ns(None, "preserveAspectRatio").unwrap_or(""));
            let t = parse::view_box_transform(Rect::new(0.0, 0.0, iw, ih), ar, port);
            list.push_clip(rustomium_gfx::Shape::Rect(port));
            list.push_transform(t);
            list.image(img, Rect::new(0.0, 0.0, iw, ih));
            list.pop();
            list.pop();
        }
        let mut b = to_buffer(rasterize(&list, grid), grid).into_space(linear);
        b.clip(sub);
        b
    }
}

/// The evaluation state of one `<filter>`.
struct Ctx<'g> {
    grid: &'g Grid,
    /// The filter region in raster pixels.
    region: IRect,
    filter_region_user: Rect,
    bbox: Option<Rect>,
    /// `primitiveUnits="objectBoundingBox"`.
    obb: bool,
    st: State,
    source: Buffer,
    source_tainted: bool,
    source_alpha: Option<Buffer>,
    results: HashMap<String, Res>,
    last: Option<Res>,
}

/// A primitive input.
enum Input {
    Source,
    SourceAlpha,
    /// `BackgroundImage`, `FillPaint`, … (transparent black here).
    Transparent,
    Named(String),
    Previous,
}

impl Ctx<'_> {
    fn input(&self, attr: Option<&str>) -> Input {
        match attr.map(str::trim) {
            Some("SourceGraphic") => Input::Source,
            Some("SourceAlpha") => Input::SourceAlpha,
            Some("BackgroundImage" | "BackgroundAlpha" | "FillPaint" | "StrokePaint") => {
                Input::Transparent
            }
            Some(n) if self.results.contains_key(n) => Input::Named(n.to_owned()),
            _ => Input::Previous,
        }
    }

    fn sub_of(&self, i: &Input) -> IRect {
        match i {
            Input::Named(n) => self.results.get(n).map_or(self.region, |r| r.sub),
            Input::Previous => self.last.as_ref().map_or(self.region, |r| r.sub),
            _ => self.region,
        }
    }

    fn taint_of(&self, i: &Input) -> bool {
        match i {
            Input::Named(n) => self
                .results
                .get(n)
                .map_or(self.source_tainted, |r| r.tainted),
            Input::Previous => self
                .last
                .as_ref()
                .map_or(self.source_tainted, |r| r.tainted),
            Input::Source | Input::SourceAlpha => self.source_tainted,
            Input::Transparent => false,
        }
    }

    fn fetch(&mut self, i: &Input) -> Buffer {
        match i {
            Input::Named(n) => match self.results.get(n) {
                Some(r) => r.buf.clone(),
                None => self.source.clone(),
            },
            Input::Previous => match &self.last {
                Some(r) => r.buf.clone(),
                None => self.source.clone(),
            },
            Input::Source => self.source.clone(),
            Input::SourceAlpha => self
                .source_alpha
                .get_or_insert_with(|| {
                    let mut b = self.source.clone();
                    for p in &mut b.px {
                        *p = [0.0, 0.0, 0.0, p[3]];
                    }
                    b
                })
                .clone(),
            Input::Transparent => self.source.blank(),
        }
    }

    /// A pair of lengths along x and y in user units (`primitiveUnits`).
    fn user_vec(&self, x: f32, y: f32) -> (f32, f32) {
        match (self.obb, self.bbox) {
            (true, Some(b)) => (x * b.width(), y * b.height()),
            _ => (x, y),
        }
    }

    /// A light source position in raster pixels.
    fn light_point(&self, x: f32, y: f32, z: f32) -> [f32; 3] {
        let (x, y, z) = match (self.obb, self.bbox) {
            (true, Some(b)) => (
                b.x0 + x * b.width(),
                b.y0 + y * b.height(),
                z * ((b.width() * b.width() + b.height() * b.height()) / 2.0).sqrt(),
            ),
            _ => (x, y, z),
        };
        let p = self.grid.m.apply(Point::new(x, y));
        [p.x, p.y, z * (self.grid.sx() * self.grid.sy()).sqrt()]
    }

    /// The primitive subregion in user space (defaults: the filter region).
    fn sub_user(&self, e: &ElementData) -> Rect {
        let fr = self.filter_region_user;
        self.sub_rect(e, fr)
    }

    fn sub_rect(&self, e: &ElementData, default: Rect) -> Rect {
        let get = |n: &str| e.attribute_ns(None, n).and_then(parse::length);
        let (x, y, w, h) = (get("x"), get("y"), get("width"), get("height"));
        let fs = 16.0;
        let resolve = |l: Length, origin: f32, size: f32, basis: f32, offset: bool| -> f32 {
            if self.obb && self.bbox.is_some() {
                let v = fraction(l) * size;
                if offset { origin + v } else { v }
            } else {
                l.resolve(basis, fs)
            }
        };
        let (bx, by, bw, bh) = match self.bbox {
            Some(b) => (b.x0, b.y0, b.width(), b.height()),
            None => (0.0, 0.0, 0.0, 0.0),
        };
        let x0 = x.map_or(default.x0, |l| resolve(l, bx, bw, self.st.vw, true));
        let y0 = y.map_or(default.y0, |l| resolve(l, by, bh, self.st.vh, true));
        let x1 = w.map_or(default.x1, |l| x0 + resolve(l, 0.0, bw, self.st.vw, false));
        let y1 = h.map_or(default.y1, |l| y0 + resolve(l, 0.0, bh, self.st.vh, false));
        // A given position keeps the default size.
        let x1 = if w.is_none() && x.is_some() {
            x0 + default.width()
        } else {
            x1
        };
        let y1 = if h.is_none() && y.is_some() {
            y0 + default.height()
        } else {
            y1
        };
        Rect::new(x0, y0, x1, y1)
    }

    /// The primitive subregion in raster pixels, clipped to the filter
    /// region.
    fn subregion(&self, e: &ElementData, _ps: &Style, default: IRect) -> IRect {
        let has = ["x", "y", "width", "height"]
            .iter()
            .any(|n| e.attribute_ns(None, n).is_some());
        if !has {
            return default.intersect(&self.region);
        }
        let d = self.grid.inv;
        let def_user = path::map_rect(
            d,
            Rect::new(
                default.x0 as f32,
                default.y0 as f32,
                default.x1 as f32,
                default.y1 as f32,
            ),
        );
        let r = self.sub_rect(e, def_user);
        if !(r.width() >= 0.0 && r.height() >= 0.0) {
            return IRect::EMPTY;
        }
        self.grid.rect(r).intersect(&self.region)
    }
}

fn fraction(l: Length) -> f32 {
    match l.unit {
        Unit::Percent => l.value / 100.0,
        _ => l.value,
    }
}

/// Whether `e` is a filter primitive element.
fn is_primitive(e: Option<&ElementData>) -> bool {
    e.is_some_and(|e| {
        e.namespace == Some(Namespace::Svg)
            && matches!(
                &*e.local_name,
                "feBlend"
                    | "feColorMatrix"
                    | "feComponentTransfer"
                    | "feComposite"
                    | "feConvolveMatrix"
                    | "feDiffuseLighting"
                    | "feDisplacementMap"
                    | "feDropShadow"
                    | "feFlood"
                    | "feGaussianBlur"
                    | "feImage"
                    | "feMerge"
                    | "feMorphology"
                    | "feOffset"
                    | "feSpecularLighting"
                    | "feTile"
                    | "feTurbulence"
            )
    })
}

/// A `feFuncX` element's transfer function.
fn transfer(e: &ElementData) -> ops::Transfer {
    let num = |n: &str, d: f32| e.attribute_ns(None, n).and_then(parse::number).unwrap_or(d);
    let table = || {
        e.attribute_ns(None, "tableValues")
            .and_then(|v| parse::strict_numbers(v, 4096))
            .unwrap_or_default()
    };
    match e.attribute_ns(None, "type").map(str::trim) {
        Some("table") => ops::Transfer::Table(table()),
        Some("discrete") => ops::Transfer::Discrete(table()),
        Some("linear") => ops::Transfer::Linear(num("slope", 1.0), num("intercept", 0.0)),
        Some("gamma") => ops::Transfer::Gamma(
            num("amplitude", 1.0),
            num("exponent", 1.0),
            num("offset", 0.0),
        ),
        _ => ops::Transfer::Identity,
    }
}

fn fe_turbulence(e: &ElementData, cx: &Ctx<'_>, sub: IRect, linear: bool) -> Buffer {
    let grid = cx.grid;
    let mut out = Buffer::new(grid.w, grid.h, linear);
    let freq = e
        .attribute_ns(None, "baseFrequency")
        .and_then(|v| parse::strict_numbers(v, 2));
    let (fx, fy) = match freq.as_deref() {
        None | Some([]) => (0.0, 0.0),
        Some([a]) => (*a, *a),
        Some([a, b, ..]) => (*a, *b),
    };
    if fx < 0.0 || fy < 0.0 {
        return out;
    }
    let octaves = e
        .attribute_ns(None, "numOctaves")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(1)
        .clamp(0, 24) as u32;
    let seed = e
        .attribute_ns(None, "seed")
        .and_then(parse::number)
        .unwrap_or(0.0)
        .round() as i64;
    let fractal = match e.attribute_ns(None, "type").map(str::trim) {
        Some("fractalNoise") => true,
        None | Some("turbulence") => false,
        Some(_) => return out,
    };
    let stitch = e.attribute_ns(None, "stitchTiles").map(str::trim) == Some("stitch");
    let tile_user = cx.sub_user(e);
    let tile = stitch.then_some([
        f64::from(tile_user.x0),
        f64::from(tile_user.y0),
        f64::from(tile_user.width()),
        f64::from(tile_user.height()),
    ]);
    let t = ops::Turbulence::new(seed);
    let r = sub.intersect(&out.bounds());
    let freq = [f64::from(fx), f64::from(fy)];
    for y in r.y0..r.y1 {
        for x in r.x0..r.x1 {
            let p = grid.inv.apply(Point::new(x as f32, y as f32));
            let pt = [f64::from(p.x), f64::from(p.y)];
            let c: Px = std::array::from_fn(|ch| {
                ops::turbulence_value(t.turbulence(ch, pt, freq, octaves, fractal, tile), fractal)
            });
            ops::put_straight(&mut out, x, y, c);
        }
    }
    out
}

fn fe_convolve(e: &ElementData, src: &Buffer, edges: IRect, sub: IRect) -> Buffer {
    let pass = || ops::copy(src, sub);
    let order = match e.attribute_ns(None, "order") {
        None => Some(vec![3.0]),
        Some(v) => parse::strict_numbers(v, 2),
    };
    let (ox, oy) = match order.as_deref() {
        Some([a]) => (*a, *a),
        Some([a, b]) => (*a, *b),
        _ => return src.blank(),
    };
    if ox < 1.0 || oy < 1.0 || ox.fract() != 0.0 || oy.fract() != 0.0 || ox * oy > 4096.0 {
        return src.blank();
    }
    let (ox, oy) = (ox as usize, oy as usize);
    let Some(kernel) = e
        .attribute_ns(None, "kernelMatrix")
        .and_then(|v| parse::strict_numbers(v, 4096))
    else {
        return src.blank();
    };
    if kernel.len() != ox * oy {
        return src.blank();
    }
    let sum: f32 = kernel.iter().sum();
    let divisor = match e.attribute_ns(None, "divisor").and_then(parse::number) {
        Some(d) if d != 0.0 => d,
        _ => {
            if sum == 0.0 {
                1.0
            } else {
                sum
            }
        }
    };
    let target = |n: &str, order: usize| -> Option<usize> {
        match e.attribute_ns(None, n) {
            None => Some(order / 2),
            Some(v) => {
                let t = v.trim().parse::<i64>().ok()?;
                (t >= 0 && (t as usize) < order).then_some(t as usize)
            }
        }
    };
    let (Some(tx), Some(ty)) = (target("targetX", ox), target("targetY", oy)) else {
        return src.blank();
    };
    let edge = match e.attribute_ns(None, "edgeMode").map(str::trim) {
        Some("wrap") => ops::EdgeMode::Wrap,
        Some("none") => ops::EdgeMode::None,
        _ => ops::EdgeMode::Duplicate,
    };
    let preserve_alpha = e.attribute_ns(None, "preserveAlpha").map(str::trim) == Some("true");
    let bias = e
        .attribute_ns(None, "bias")
        .and_then(parse::number)
        .unwrap_or(0.0);
    let _ = pass;
    ops::convolve(
        src,
        &ops::Convolve {
            order_x: ox,
            order_y: oy,
            kernel: &kernel,
            divisor,
            bias,
            target_x: tx,
            target_y: ty,
            edge,
            preserve_alpha,
        },
        edges,
        sub,
    )
}

/// Whether a filter function leaves its input unchanged.
fn is_identity(f: &FilterFunction) -> bool {
    match *f {
        FilterFunction::Url(_) => false,
        FilterFunction::Blur(s) => s <= 0.0,
        FilterFunction::Brightness(a)
        | FilterFunction::Contrast(a)
        | FilterFunction::Opacity(a)
        | FilterFunction::Saturate(a) => a == 1.0,
        FilterFunction::Grayscale(a) | FilterFunction::Invert(a) | FilterFunction::Sepia(a) => {
            a == 0.0
        }
        FilterFunction::HueRotate(d) => d.rem_euclid(360.0) == 0.0,
        FilterFunction::DropShadow { color, .. } => {
            matches!(color, SvgColor::Color(c) if c.a <= 0.0)
        }
    }
}

/// How far a filter function reaches beyond its input: a margin and an
/// offset.
fn function_extent(f: &FilterFunction) -> (f32, (f32, f32)) {
    match f {
        FilterFunction::Blur(s) => (3.0 * s, (0.0, 0.0)),
        FilterFunction::DropShadow { dx, dy, blur, .. } => (3.0 * blur, (*dx, *dy)),
        _ => (0.0, (0.0, 0.0)),
    }
}

/// Where the backdrop of a box with border box `bbox` (in its user space)
/// can matter to `filters`: the backdrop is drawn only inside the border
/// box and its mirror images around it (Filter Effects 2 §3.2), and the
/// result is clipped to the border box, so what lies farther from it than
/// the filters reach changes nothing. (The content's own bounds leave the
/// clips out: without this, a small blurred button would rasterize and
/// blur the whole visible page behind it.)
pub(crate) fn backdrop_clip(bbox: Rect, filters: &[FilterFunction]) -> Rect {
    let mirrored = bbox.inflate(bbox.width(), bbox.height());
    if filters.iter().any(|f| matches!(f, FilterFunction::Url(_))) {
        return mirrored;
    }
    let reach = reach(filters);
    bbox.inflate(reach, reach).intersect(&mirrored)
}

/// How far around a pixel the filter functions read (`url()` filters:
/// unknown, not counted).
pub(crate) fn reach(filters: &[FilterFunction]) -> f32 {
    filters
        .iter()
        .map(|f| {
            let (grow, (dx, dy)) = function_extent(f);
            grow.abs() + dx.abs().max(dy.abs())
        })
        .sum()
}

/// Whether a filter over `border_box` is rasterized at full resolution,
/// on the device pixel grid: a part filtered alone then has the pixels of
/// the whole.
pub(crate) fn on_device_grid(
    border_box: Rect,
    filters: &[FilterFunction],
    ctm: Affine,
    raster_scale: f32,
) -> bool {
    let [_, b, c, ..] = ctm.0;
    let r = backdrop_clip(border_box, filters);
    // (Two pixels: `Grid::new` rounds the region out.)
    let r = r.inflate(2.0, 2.0);
    b.abs() < 1e-9 && c.abs() < 1e-9 && !Grid::too_large(r, ctm, raster_scale)
}

/// Applies a CSS filter function (in sRGB) to `src`.
fn run_function(f: &FilterFunction, style: &Style, grid: &Grid, src: Buffer) -> Buffer {
    let src = src.into_space(false);
    let all = src.bounds();
    let linear_fn = |slope: f32, intercept: f32| ops::Transfer::Linear(slope, intercept);
    match *f {
        FilterFunction::Url(_) => src,
        FilterFunction::Blur(s) => ops::gaussian_blur(src, s * grid.sx(), s * grid.sy(), all),
        FilterFunction::Brightness(a) => ops::component_transfer(
            &src,
            &[
                linear_fn(a, 0.0),
                linear_fn(a, 0.0),
                linear_fn(a, 0.0),
                ops::Transfer::Identity,
            ],
            all,
        ),
        FilterFunction::Contrast(a) => {
            let i = 0.5 - 0.5 * a;
            ops::component_transfer(
                &src,
                &[
                    linear_fn(a, i),
                    linear_fn(a, i),
                    linear_fn(a, i),
                    ops::Transfer::Identity,
                ],
                all,
            )
        }
        FilterFunction::Invert(a) => {
            let t = ops::Transfer::Table(vec![a, 1.0 - a]);
            ops::component_transfer(
                &src,
                &[t.clone(), t.clone(), t, ops::Transfer::Identity],
                all,
            )
        }
        FilterFunction::Opacity(a) => ops::component_transfer(
            &src,
            &[
                ops::Transfer::Identity,
                ops::Transfer::Identity,
                ops::Transfer::Identity,
                ops::Transfer::Table(vec![0.0, a]),
            ],
            all,
        ),
        FilterFunction::Grayscale(a) => ops::color_matrix(&src, &grayscale_matrix(a), all),
        FilterFunction::Sepia(a) => ops::color_matrix(&src, &sepia_matrix(a), all),
        FilterFunction::Saturate(a) => ops::color_matrix(&src, &saturate_matrix(a), all),
        FilterFunction::HueRotate(d) => ops::color_matrix(&src, &hue_rotate_matrix(d), all),
        FilterFunction::DropShadow {
            color,
            dx,
            dy,
            blur,
        } => {
            let c = match color {
                SvgColor::Color(c) => c,
                SvgColor::CurrentColor => style.color,
            };
            let mut shadow = src.blank();
            for (o, s) in shadow.px.iter_mut().zip(&src.px) {
                let k = s[3] * c.a;
                *o = [c.r * k, c.g * k, c.b * k, k];
            }
            let blurred = ops::gaussian_blur(shadow, blur * grid.sx(), blur * grid.sy(), all);
            let (dx, dy) = grid.vec(dx, dy);
            let mut out = ops::offset(&blurred, dx.round() as i32, dy.round() as i32, all);
            ops::merge_over(&mut out, &src, all);
            out
        }
    }
}

/// Rasterizes a user space display list onto the grid (sRGB,
/// premultiplied).
fn rasterize(list: &DisplayList, grid: &Grid) -> RgbaImage {
    let mut wrapped = DisplayList::new();
    wrapped.push_transform(grid.m);
    wrapped.append(list);
    wrapped.pop();
    let (w, h) = (grid.w as u32, grid.h as u32);
    let mut out = RgbaImage::new(w, h);
    let band = h.div_ceil(threads(grid.w * grid.h) as u32).max(1);
    let parts = out.data.chunks_mut((band * w * 4).max(1) as usize);
    run_all(parts.enumerate().map(|(i, part)| {
        let wrapped = &wrapped;
        move || {
            let y = i as u32 * band;
            let drawn = CpuRenderer::new().render_region(
                wrapped,
                w,
                h,
                1.0,
                rustomium_gfx::Color::TRANSPARENT,
                &rustomium_gfx::NoVideo,
                rustomium_gfx::DamageRect::new(0, y, w, band.min(h - y)),
            );
            part.copy_from_slice(&drawn.data);
        }
    }));
    out
}

/// On how many threads to work on a raster of `pixels`: more than one for
/// large ones only (the backdrop of a whole window, filtered again as the
/// page behind it scrolls).
fn threads(pixels: usize) -> usize {
    const PIXELS_PER_THREAD: usize = 128 * 1024;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (pixels / PIXELS_PER_THREAD).min(cores / 2).clamp(1, 4)
}

/// Runs the parts of a work, at the same time if there is more than one.
fn run_all<F: FnOnce() + Send>(parts: impl Iterator<Item = F>) {
    let mut parts = parts;
    let Some(first) = parts.next() else { return };
    std::thread::scope(|s| {
        for part in parts {
            s.spawn(part);
        }
        first();
    });
}

/// The pixels of a raster for the filter primitives.
fn to_buffer(img: RgbaImage, grid: &Grid) -> Buffer {
    let px = premultiplied(&img.data);
    if px.len() != grid.w * grid.h {
        return Buffer::new(grid.w, grid.h, false);
    }
    Buffer {
        w: grid.w,
        h: grid.h,
        px,
        linear: false,
    }
}

/// Straight RGBA8 pixels as premultiplied ones.
fn premultiplied(data: &[u8]) -> Vec<[f32; 4]> {
    let unit: [f32; 256] = std::array::from_fn(|i| i as f32 / 255.0);
    let pixel = |&[r, g, b, a]: &[u8; 4]| {
        let a = unit[usize::from(a)];
        let ch = |v: u8| unit[usize::from(v)] * a;
        [ch(r), ch(g), ch(b), a]
    };
    data.as_chunks::<4>().0.iter().map(pixel).collect()
}

/// A premultiplied buffer as a straight RGBA8 image.
fn to_image(b: Buffer) -> RgbaImage {
    let mut img = RgbaImage::new(b.w as u32, b.h as u32);
    for (d, p) in img.data.as_chunks_mut::<4>().0.iter_mut().zip(&b.px) {
        let a = p[3].clamp(0.0, 1.0);
        if a >= 1.0 {
            // The usual case (a page's backdrop), without divisions and
            // branches per channel.
            *d = p.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as i32 as u8);
            continue;
        }
        if a <= 0.0 {
            *d = [0; 4];
            continue;
        }
        // (Rounded so, not with `round()`: a call per channel.)
        let byte = |v: f32| (v * 255.0 + 0.5) as u8;
        let ch = |v: f32| byte((v / a).clamp(0.0, 1.0));
        *d = [ch(p[0]), ch(p[1]), ch(p[2]), byte(a)];
    }
    img
}

/// The bounds of what a user space display list draws (approximate:
/// strokes grow by their width, glyphs by their size; clips ignored).
pub(crate) fn list_bounds(list: &DisplayList) -> Option<Rect> {
    fn walk(list: &DisplayList, t: Affine, out: &mut Option<Rect>, depth: usize) {
        let mut stack = vec![t];
        for item in list.items() {
            let cur = *stack.last().unwrap_or(&t);
            let r = match item {
                DisplayItem::Fill { shape, .. } => path::bbox(&shape.to_path()),
                DisplayItem::Stroke { shape, style, .. } => {
                    path::bbox(&shape.to_path()).map(|b| b.inflate(style.width, style.width))
                }
                DisplayItem::Glyphs(run) => {
                    let mut b: Option<Rect> = None;
                    for g in &run.glyphs {
                        let x = run.origin.x + g.x;
                        let y = run.origin.y + g.y;
                        b = path::union(
                            b,
                            Some(Rect::new(
                                x - run.size,
                                y - run.size * 1.2,
                                x + run.size * 1.5,
                                y + run.size * 0.5,
                            )),
                        );
                    }
                    b
                }
                DisplayItem::Image { dest, .. } => Some(*dest),
                DisplayItem::TiledImage { area, .. } => Some(*area),
                DisplayItem::BoxShadow(s) => Some(s.rect.inflate(
                    s.blur + s.spread + s.offset.x.abs(),
                    s.blur + s.spread + s.offset.y.abs(),
                )),
                DisplayItem::Border(b) => Some(b.rect),
                DisplayItem::PushTransform(m) => {
                    stack.push(cur * *m);
                    None
                }
                DisplayItem::PushClip(..)
                | DisplayItem::PushMask(_)
                | DisplayItem::PushOpacity(_)
                | DisplayItem::PushBlend(_)
                | DisplayItem::PushScrollOffset(_)
                | DisplayItem::PushSticky(_)
                | DisplayItem::PushFixed(_)
                | DisplayItem::PushScroller(_)
                | DisplayItem::PushScrollerOffsets(_) => {
                    stack.push(cur);
                    None
                }
                DisplayItem::Pop => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    None
                }
                DisplayItem::List(l) => {
                    if depth < 16 {
                        walk(l, cur, out, depth + 1);
                    }
                    None
                }
                _ => None,
            };
            if let Some(r) = r {
                *out = path::union(*out, Some(path::map_rect(cur, r)));
            }
        }
    }
    let mut out = None;
    walk(list, Affine::IDENTITY, &mut out, 0);
    out.filter(|r| r.width() > 0.0 && r.height() > 0.0)
}

pub(crate) use rustomium_gfx::canvas_filter::{
    grayscale_matrix, hue_rotate_matrix, saturate_matrix, sepia_matrix,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The pixel conversions give exactly what their definitions do.
    #[test]
    fn conversions_match_their_definitions() {
        let data: Vec<u8> = (0..=255u8)
            .flat_map(|a| (0..=255u8).flat_map(move |v| [v, 255 - v, v / 3, a]))
            .collect();
        let px = premultiplied(&data);
        for (p, got) in data.as_chunks::<4>().0.iter().zip(&px) {
            let a = f32::from(p[3]) / 255.0;
            let ch = |v: u8| f32::from(v) / 255.0 * a;
            assert_eq!(*got, [ch(p[0]), ch(p[1]), ch(p[2]), a]);
        }
        // (Blurs leave values between bytes, a little out of range too.)
        let steps = (-20..1100).map(|i| i as f32 / 1000.0);
        let px: Vec<[f32; 4]> = steps
            .flat_map(|v| [1.0, 1.000_01, 0.999_9, 0.5, 0.0].map(|a| [v, v * 0.7, 1.0 - v, a]))
            .collect();
        let image = to_image(Buffer {
            w: px.len(),
            h: 1,
            px: px.clone(),
            linear: false,
        });
        for (p, got) in px.iter().zip(image.data.as_chunks::<4>().0) {
            let a = p[3].clamp(0.0, 1.0);
            let byte = |v: f32| (v * 255.0 + 0.5) as u8;
            let ch = |v: f32| byte((v / a).clamp(0.0, 1.0));
            let want = if a <= 0.0 {
                [0; 4]
            } else {
                [ch(p[0]), ch(p[1]), ch(p[2]), byte(a)]
            };
            assert_eq!(*got, want, "{p:?}");
        }
    }
}
