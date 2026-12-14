//! Page content: a display list as PDF content stream operators.
//!
//! The page's user space is CSS px with y down (`0.75 0 0 -0.75 0 h cm`
//! first), so display list coordinates are written as they are. Push
//! items become `q` … `Q` (clips, transforms), or transparency group
//! XObjects (opacity, blend modes). Items PDF cannot express are drawn as
//! images (see [`Walker::rasterize`]).

use std::fmt::Write as _;
use std::sync::Arc;

use rustomium_gfx::{
    Affine, BlendMode, Border, BoxShadow, Brush, Color, CpuRenderer, DisplayItem, DisplayList,
    FillRule, GlyphRun, GradientKind, GradientStop, Image, LineCap, LineJoin, Path, PathEl, Point,
    Rect, Shape, StrokeStyle,
};

use crate::object::{Ref, push_num};
use crate::{PdfOptions, PdfWriter};

/// Most items drawn per page (flattened).
const MAX_ITEMS: usize = 2_000_000;
/// Most tiles of a tiled image drawn one by one.
const MAX_TILES: usize = 4096;
/// Largest side of an image drawn for an item, in pixels.
const MAX_RASTER_SIDE: f32 = 8192.0;

/// Writes the content stream of a page of `size` CSS px.
pub(crate) fn page_content(
    w: &mut PdfWriter,
    size: (f32, f32),
    list: &DisplayList,
    options: &PdfOptions<'_>,
) -> String {
    let mut items: Vec<&DisplayItem> = Vec::new();
    flatten(list, &mut items, 0);
    let pops = matching_pops(&items);
    let mut walker = Walker {
        w,
        options,
        page: Rect::new(0.0, 0.0, size.0, size.1),
        out: String::with_capacity(1 << 14),
        stack: Vec::new(),
        ctm: Affine::IDENTITY,
        cpu: None,
    };
    let _ = writeln!(
        walker.out,
        "0.75 0 0 -0.75 0 {} cm",
        crate::object::num(size.1 * 0.75)
    );
    // A mask at the top level masks the page: draw it all as an image.
    if has_top_level_mask(&items, &pops, 0, items.len()) {
        walker.rasterize(&items, walker.page);
    } else {
        walker.walk(&items, &pops, 0, items.len());
    }
    // (Unbalanced lists: close what is open.)
    while !walker.stack.is_empty() {
        walker.pop();
    }
    walker.out
}

/// The items of `list`, nested lists expanded.
fn flatten<'a>(list: &'a DisplayList, out: &mut Vec<&'a DisplayItem>, depth: usize) {
    for item in list.items() {
        if out.len() >= MAX_ITEMS {
            return;
        }
        match item {
            DisplayItem::List(l) if depth < 64 => flatten(l, out, depth + 1),
            DisplayItem::List(_) => {}
            _ => out.push(item),
        }
    }
}

fn is_push(item: &DisplayItem) -> bool {
    matches!(
        item,
        DisplayItem::PushClip(..)
            | DisplayItem::PushMask(_)
            | DisplayItem::PushOpacity(_)
            | DisplayItem::PushBlend(_)
            | DisplayItem::PushTransform(_)
            | DisplayItem::PushScrollOffset(_)
            | DisplayItem::PushSticky(_)
            | DisplayItem::PushFixed(_)
            | DisplayItem::PushScroller(_)
            | DisplayItem::PushScrollerOffsets(_)
    )
}

/// For each push item, the index of its `Pop` (or the end).
fn matching_pops(items: &[&DisplayItem]) -> Vec<usize> {
    let mut out = vec![items.len(); items.len()];
    let mut open: Vec<usize> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if is_push(item) {
            open.push(i);
        } else if matches!(item, DisplayItem::Pop)
            && let Some(p) = open.pop()
        {
            out[p] = i;
        }
    }
    out
}

/// Whether `items[from..to]` has a `PushMask` at its top level.
fn has_top_level_mask(items: &[&DisplayItem], pops: &[usize], from: usize, to: usize) -> bool {
    let mut i = from;
    while i < to {
        if matches!(items[i], DisplayItem::PushMask(_)) {
            return true;
        }
        i = if is_push(items[i]) {
            pops[i] + 1
        } else {
            i + 1
        };
    }
    false
}

/// An open push.
enum Frame {
    /// `q` written.
    Saved { ctm: Affine },
    /// A transparency group: its content goes into its own buffer.
    Group {
        parent: String,
        ctm: Affine,
        gstate: String,
    },
}

struct Walker<'w, 'o> {
    w: &'w mut PdfWriter,
    options: &'o PdfOptions<'o>,
    page: Rect,
    out: String,
    stack: Vec<Frame>,
    /// User space to page px.
    ctm: Affine,
    cpu: Option<CpuRenderer>,
}

fn color_ops(out: &mut String, c: Color, stroke: bool) {
    for v in [c.r, c.g, c.b] {
        push_num(out, f32::from(v) / 255.0);
        out.push(' ');
    }
    out.push_str(if stroke { "RG\n" } else { "rg\n" });
}

fn path_ops(out: &mut String, shape: &Shape) {
    match shape {
        Shape::Rect(r) => {
            let _ = writeln!(
                out,
                "{} {} {} {} re",
                n(r.x0),
                n(r.y0),
                n(r.x1 - r.x0),
                n(r.y1 - r.y0)
            );
        }
        _ => elements(out, &shape.to_path()),
    }
}

fn n(v: f32) -> String {
    crate::object::num(v)
}

fn elements(out: &mut String, path: &Path) {
    let mut at = Point::new(0.0, 0.0);
    let mut start = at;
    let pt = |out: &mut String, p: Point| {
        push_num(out, p.x);
        out.push(' ');
        push_num(out, p.y);
        out.push(' ');
    };
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                pt(out, p);
                out.push_str("m\n");
                at = p;
                start = p;
            }
            PathEl::LineTo(p) => {
                pt(out, p);
                out.push_str("l\n");
                at = p;
            }
            PathEl::QuadTo(c, p) => {
                let c1 = Point::new(
                    at.x + (c.x - at.x) * 2.0 / 3.0,
                    at.y + (c.y - at.y) * 2.0 / 3.0,
                );
                let c2 = Point::new(p.x + (c.x - p.x) * 2.0 / 3.0, p.y + (c.y - p.y) * 2.0 / 3.0);
                pt(out, c1);
                pt(out, c2);
                pt(out, p);
                out.push_str("c\n");
                at = p;
            }
            PathEl::CurveTo(c1, c2, p) => {
                pt(out, c1);
                pt(out, c2);
                pt(out, p);
                out.push_str("c\n");
                at = p;
            }
            PathEl::Close => {
                out.push_str("h\n");
                at = start;
            }
        }
    }
}

fn shape_bounds(shape: &Shape) -> Rect {
    match shape {
        Shape::Rect(r) | Shape::RoundedRect(r, _) | Shape::Ellipse(r) => *r,
        Shape::Path(p) => {
            let mut b: Option<Rect> = None;
            let mut add = |q: Point| {
                let r = b.get_or_insert(Rect::new(q.x, q.y, q.x, q.y));
                r.x0 = r.x0.min(q.x);
                r.y0 = r.y0.min(q.y);
                r.x1 = r.x1.max(q.x);
                r.y1 = r.y1.max(q.y);
            };
            for el in p.elements() {
                match *el {
                    PathEl::MoveTo(q) | PathEl::LineTo(q) => add(q),
                    PathEl::QuadTo(a, q) => {
                        add(a);
                        add(q);
                    }
                    PathEl::CurveTo(a, c, q) => {
                        add(a);
                        add(c);
                        add(q);
                    }
                    PathEl::Close => {}
                }
            }
            b.unwrap_or(Rect::ZERO)
        }
    }
}

fn outset(r: Rect, by: f32) -> Rect {
    Rect::new(r.x0 - by, r.y0 - by, r.x1 + by, r.y1 + by)
}

/// The bounds of what `item` draws, in its user space (`None`: nothing,
/// or unknown).
fn item_bounds(item: &DisplayItem) -> Option<Rect> {
    Some(match item {
        DisplayItem::Fill { shape, .. } => shape_bounds(shape),
        DisplayItem::Stroke { shape, style, .. } => outset(
            shape_bounds(shape),
            style.width.abs() * style.miter_limit.max(1.0),
        ),
        DisplayItem::Border(b) => b.rect,
        DisplayItem::BoxShadow(s) => {
            if s.inset {
                s.rect
            } else {
                let r = outset(s.rect, s.spread.max(0.0) + s.blur.abs() * 1.5 + 1.0);
                Rect::new(
                    r.x0 + s.offset.x,
                    r.y0 + s.offset.y,
                    r.x1 + s.offset.x,
                    r.y1 + s.offset.y,
                )
            }
        }
        DisplayItem::Glyphs(run) => {
            let mut r: Option<Rect> = None;
            for g in &run.glyphs {
                let x = run.origin.x + g.x;
                let y = run.origin.y + g.y;
                let gr = Rect::new(
                    x - run.size,
                    y - run.size * 1.5,
                    x + run.size * 2.0,
                    y + run.size,
                );
                r = Some(match r {
                    None => gr,
                    Some(a) => Rect::new(
                        a.x0.min(gr.x0),
                        a.y0.min(gr.y0),
                        a.x1.max(gr.x1),
                        a.y1.max(gr.y1),
                    ),
                });
            }
            r?
        }
        DisplayItem::Image { dest, .. } => *dest,
        DisplayItem::Video { dest, .. } => *dest,
        DisplayItem::TiledImage { area, .. } => *area,
        _ => return None,
    })
}

fn transform_rect(t: &Affine, r: Rect) -> Rect {
    let pts = [
        t.apply(Point::new(r.x0, r.y0)),
        t.apply(Point::new(r.x1, r.y0)),
        t.apply(Point::new(r.x0, r.y1)),
        t.apply(Point::new(r.x1, r.y1)),
    ];
    let mut out = Rect::new(pts[0].x, pts[0].y, pts[0].x, pts[0].y);
    for p in &pts[1..] {
        out.x0 = out.x0.min(p.x);
        out.y0 = out.y0.min(p.y);
        out.x1 = out.x1.max(p.x);
        out.y1 = out.y1.max(p.y);
    }
    out
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let r = Rect::new(
        a.x0.max(b.x0),
        a.y0.max(b.y0),
        a.x1.min(b.x1),
        a.y1.min(b.y1),
    );
    (r.x1 > r.x0 && r.y1 > r.y0 && r.x0.is_finite() && r.y1.is_finite()).then_some(r)
}

fn invert(t: &Affine) -> Option<Affine> {
    let [a, b, c, d, e, f] = t.0;
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    Some(Affine([
        d / det,
        -b / det,
        -c / det,
        a / det,
        (c * f - d * e) / det,
        (b * e - a * f) / det,
    ]))
}

fn affine_ops(out: &mut String, t: &Affine) {
    for v in t.0 {
        push_num(out, v as f32);
        out.push(' ');
    }
    out.push_str("cm\n");
}

/// The stops of a gradient, sorted, covering 0–1.
fn normalized_stops(stops: &[GradientStop]) -> Vec<GradientStop> {
    let mut s: Vec<GradientStop> = stops
        .iter()
        .filter(|s| s.offset.is_finite())
        .map(|s| GradientStop::new(s.offset.clamp(0.0, 1.0), s.color))
        .collect();
    s.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    if s.is_empty() {
        return s;
    }
    if s[0].offset > 0.0 {
        s.insert(0, GradientStop::new(0.0, s[0].color));
    }
    if s.last().is_some_and(|l| l.offset < 1.0) {
        let c = s[s.len() - 1].color;
        s.push(GradientStop::new(1.0, c));
    }
    if s.len() == 1 {
        s.push(GradientStop::new(1.0, s[0].color));
    }
    s
}

/// A PDF gradient: shading type, coords, stops.
struct Shade {
    kind: u8,
    coords: Vec<f32>,
    stops: Vec<GradientStop>,
}

fn shade(brush: &Brush) -> Option<Shade> {
    let (kind, coords, stops) = match brush {
        Brush::Solid(_) => return None,
        Brush::LinearGradient { start, end, stops } => {
            (2, vec![start.x, start.y, end.x, end.y], stops)
        }
        Brush::RadialGradient {
            center,
            radius,
            stops,
        } => (
            3,
            vec![center.x, center.y, 0.0, center.x, center.y, *radius],
            stops,
        ),
        Brush::Gradient(g) => {
            if g.repeat {
                return None;
            }
            match g.kind {
                GradientKind::Linear { start, end } => {
                    (2, vec![start.x, start.y, end.x, end.y], &g.stops)
                }
                GradientKind::Radial { center, radius } => (
                    3,
                    vec![center.x, center.y, 0.0, center.x, center.y, radius],
                    &g.stops,
                ),
                GradientKind::Sweep { .. } => return None,
            }
        }
    };
    let stops = normalized_stops(stops);
    if stops.is_empty() || coords.iter().any(|c| !c.is_finite()) {
        return None;
    }
    Some(Shade {
        kind,
        coords,
        stops,
    })
}

/// Whether `brush` can be written (solid, or a gradient PDF can shade).
fn expressible(brush: &Brush) -> bool {
    matches!(brush, Brush::Solid(_)) || shade(brush).is_some()
}

impl Walker<'_, '_> {
    fn walk(&mut self, items: &[&DisplayItem], pops: &[usize], from: usize, to: usize) {
        let mut i = from;
        while i < to {
            let item = items[i];
            if is_push(item) {
                let end = pops[i].min(to);
                if matches!(item, DisplayItem::PushMask(_))
                    || (!matches!(item, DisplayItem::PushTransform(_))
                        && has_top_level_mask(items, pops, i + 1, end))
                    || matches!(item, DisplayItem::PushBlend(BlendMode::PlusLighter))
                {
                    // Masks (and modes PDF lacks) need the group drawn as
                    // an image.
                    let bounds = match item {
                        DisplayItem::PushClip(s, _) => {
                            intersect(transform_rect(&self.ctm, shape_bounds(s)), self.page)
                        }
                        _ => Some(self.page),
                    };
                    if let Some(b) = bounds {
                        let end_incl = (end + 1).min(items.len());
                        self.rasterize(&items[i..end_incl], b);
                    }
                    i = end + 1;
                    continue;
                }
                self.push(item);
                i += 1;
                continue;
            }
            match item {
                DisplayItem::Pop => self.pop(),
                _ => self.draw(item),
            }
            i += 1;
        }
    }

    fn push(&mut self, item: &DisplayItem) {
        let ctm = self.ctm;
        match item {
            DisplayItem::PushClip(shape, rule) => {
                self.out.push_str("q\n");
                path_ops(&mut self.out, shape);
                self.out.push_str(match rule {
                    FillRule::NonZero => "W n\n",
                    FillRule::EvenOdd => "W* n\n",
                });
                self.stack.push(Frame::Saved { ctm });
            }
            DisplayItem::PushTransform(t) => {
                self.out.push_str("q\n");
                affine_ops(&mut self.out, t);
                self.ctm = ctm * *t;
                self.stack.push(Frame::Saved { ctm });
            }
            DisplayItem::PushOpacity(a) => {
                let a = if a.is_finite() {
                    a.clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let gs = self.gstate(&format!("/ca {} /CA {}", n(a), n(a)));
                let parent = std::mem::take(&mut self.out);
                self.stack.push(Frame::Group {
                    parent,
                    ctm,
                    gstate: gs,
                });
            }
            DisplayItem::PushBlend(mode) => {
                let gs = self.gstate(&format!("/BM /{}", blend_name(*mode)));
                let parent = std::mem::take(&mut self.out);
                self.stack.push(Frame::Group {
                    parent,
                    ctm,
                    gstate: gs,
                });
            }
            _ => {
                // Scroll, sticky and fixed groups draw as painted.
                self.out.push_str("q\n");
                self.stack.push(Frame::Saved { ctm });
            }
        }
    }

    fn pop(&mut self) {
        match self.stack.pop() {
            Some(Frame::Saved { ctm }) => {
                self.out.push_str("Q\n");
                self.ctm = ctm;
            }
            Some(Frame::Group {
                parent,
                ctm,
                gstate,
            }) => {
                let content = std::mem::replace(&mut self.out, parent);
                self.ctm = ctm;
                let form = self.w.file.alloc();
                // (The bounding box is the page in the group's space.)
                let bbox = invert(&ctm)
                    .map(|inv| transform_rect(&inv, self.page))
                    .unwrap_or(self.page);
                self.w.file.stream(
                    form,
                    &format!(
                        "/Type /XObject /Subtype /Form /BBox [{} {} {} {}] /Group << /S /Transparency >> /Resources {}",
                        n(bbox.x0),
                        n(bbox.y0),
                        n(bbox.x1),
                        n(bbox.y1),
                        self.w.resources_ref
                    ),
                    content.as_bytes(),
                    true,
                );
                let name = self.w.resources.xobject(form);
                let _ = writeln!(self.out, "q /{gstate} gs /{name} Do Q");
            }
            None => {}
        }
    }

    /// The name of an ExtGState with these entries.
    fn gstate(&mut self, entries: &str) -> String {
        if let Some((_, name)) = self.w.resources.gstates.get(entries) {
            return name.clone();
        }
        let r = self.w.file.alloc();
        self.w
            .file
            .object(r, &format!("<< /Type /ExtGState {entries} >>"));
        let name = format!("G{}", self.w.resources.gstates.len());
        self.w
            .resources
            .gstates
            .insert(entries.to_owned(), (r, name.clone()));
        name
    }

    /// Sets the fill (or stroke) colour and its alpha.
    fn set_color(&mut self, c: Color, stroke: bool) {
        color_ops(&mut self.out, c, stroke);
        if c.a < 255 {
            let a = f32::from(c.a) / 255.0;
            let key = if stroke { "CA" } else { "ca" };
            let gs = self.gstate(&format!("/{key} {}", n(a)));
            let _ = writeln!(self.out, "/{gs} gs");
        }
    }

    /// Fills the current clip with `brush` (a gradient PDF can shade).
    fn shade_clip(&mut self, s: &Shade) {
        let (color, alpha) = self.shading(s);
        if let Some(mask) = alpha {
            let _ = writeln!(self.out, "/{mask} gs");
        }
        let _ = writeln!(self.out, "/{color} sh");
    }

    /// A shading (and, for stops with alpha, the name of an ExtGState with
    /// the alpha as a soft mask).
    fn shading(&mut self, s: &Shade) -> (String, Option<String>) {
        let coords: Vec<String> = s.coords.iter().map(|c| n(*c)).collect();
        let function = |w: &mut PdfWriter, alpha: bool| -> Ref {
            let comps = |c: Color| -> String {
                if alpha {
                    n(f32::from(c.a) / 255.0)
                } else {
                    format!(
                        "{} {} {}",
                        n(f32::from(c.r) / 255.0),
                        n(f32::from(c.g) / 255.0),
                        n(f32::from(c.b) / 255.0)
                    )
                }
            };
            let mut parts = Vec::new();
            for pair in s.stops.windows(2) {
                parts.push(format!(
                    "<< /FunctionType 2 /Domain [0 1] /C0 [{}] /C1 [{}] /N 1 >>",
                    comps(pair[0].color),
                    comps(pair[1].color)
                ));
            }
            let r = w.file.alloc();
            if parts.len() == 1 {
                w.file.object(r, &parts[0]);
            } else {
                let bounds: Vec<String> = s.stops[1..s.stops.len() - 1]
                    .iter()
                    .map(|st| n(st.offset))
                    .collect();
                let encode: Vec<&str> = parts.iter().map(|_| "0 1").collect();
                w.file.object(
                    r,
                    &format!(
                        "<< /FunctionType 3 /Domain [0 1] /Functions [{}] /Bounds [{}] /Encode [{}] >>",
                        parts.join(" "),
                        bounds.join(" "),
                        encode.join(" ")
                    ),
                );
            }
            r
        };
        let shading_obj = |w: &mut PdfWriter, alpha: bool| -> Ref {
            let f = function(w, alpha);
            let r = w.file.alloc();
            w.file.object(
                r,
                &format!(
                    "<< /ShadingType {} /ColorSpace /{} /Coords [{}] /Function {f} /Extend [true true] >>",
                    s.kind,
                    if alpha { "DeviceGray" } else { "DeviceRGB" },
                    coords.join(" ")
                ),
            );
            r
        };
        let color = shading_obj(self.w, false);
        let color_name = self.w.resources.shading(color);
        let alpha = if s.stops.iter().any(|st| st.color.a < 255) {
            let a = shading_obj(self.w, true);
            let a_name = self.w.resources.shading(a);
            let form = self.w.file.alloc();
            let bbox = invert(&self.ctm)
                .map(|inv| transform_rect(&inv, self.page))
                .unwrap_or(self.page);
            self.w.file.stream(
                form,
                &format!(
                    "/Type /XObject /Subtype /Form /BBox [{} {} {} {}] /Group << /S /Transparency /CS /DeviceGray >> /Resources {}",
                    n(bbox.x0),
                    n(bbox.y0),
                    n(bbox.x1),
                    n(bbox.y1),
                    self.w.resources_ref
                ),
                format!("/{a_name} sh\n").as_bytes(),
                false,
            );
            // (A soft mask's ExtGState is used once: no cache.)
            let r = self.w.file.alloc();
            self.w.file.object(
                r,
                &format!("<< /Type /ExtGState /SMask << /S /Luminosity /G {form} >> >>"),
            );
            let name = format!("G{}", self.w.resources.gstates.len());
            self.w
                .resources
                .gstates
                .insert(format!("smask {}", r.0), (r, name.clone()));
            Some(name)
        } else {
            None
        };
        (color_name, alpha)
    }

    fn draw(&mut self, item: &DisplayItem) {
        match item {
            DisplayItem::Fill { shape, brush, rule } => {
                let op = match rule {
                    FillRule::NonZero => "f\n",
                    FillRule::EvenOdd => "f*\n",
                };
                match brush {
                    Brush::Solid(c) => {
                        if c.a == 0 {
                            return;
                        }
                        self.out.push_str("q\n");
                        self.set_color(*c, false);
                        path_ops(&mut self.out, shape);
                        self.out.push_str(op);
                        self.out.push_str("Q\n");
                    }
                    _ => match shade(brush) {
                        Some(s) => {
                            self.out.push_str("q\n");
                            path_ops(&mut self.out, shape);
                            self.out
                                .push_str(if op == "f\n" { "W n\n" } else { "W* n\n" });
                            self.shade_clip(&s);
                            self.out.push_str("Q\n");
                        }
                        None => self.rasterize_item(item),
                    },
                }
            }
            DisplayItem::Stroke {
                shape,
                brush,
                style,
            } => match brush {
                Brush::Solid(c) => {
                    if c.a == 0 || !(style.width.is_finite() && style.width > 0.0) {
                        return;
                    }
                    self.out.push_str("q\n");
                    self.set_color(*c, true);
                    stroke_style(&mut self.out, style);
                    path_ops(&mut self.out, shape);
                    self.out.push_str("S\nQ\n");
                }
                _ => self.rasterize_item(item),
            },
            DisplayItem::Border(b) => self.border(b),
            DisplayItem::BoxShadow(s) => self.box_shadow(item, s),
            DisplayItem::Glyphs(run) => self.glyphs(item, run),
            DisplayItem::Image { image, dest } => self.image(image, *dest, true),
            DisplayItem::TiledImage {
                image, tile, area, ..
            } => self.tiled(item, image, *tile, *area),
            DisplayItem::Video { .. } => self.rasterize_item(item),
            // (Out-of-process frames are not part of the page's list.)
            DisplayItem::RemoteFrame { .. } => {}
            _ => {}
        }
    }

    fn border(&mut self, b: &Border) {
        let r = b.rect;
        let w = b.widths;
        let inner = Rect::new(r.x0 + w.left, r.y0 + w.top, r.x1 - w.right, r.y1 - w.bottom);
        if inner.x1 < inner.x0 || inner.y1 < inner.y0 {
            // Widths larger than the box: fill it.
            if let Some(c) = b.colors.iter().find(|c| c.a > 0) {
                let item = DisplayItem::Fill {
                    shape: Shape::RoundedRect(r, b.radii),
                    brush: Brush::Solid(*c),
                    rule: FillRule::NonZero,
                };
                self.draw(&item);
            }
            return;
        }
        let rd = b.radii;
        let inner_radii = rustomium_gfx::CornerRadii {
            top_left: (rd.top_left - w.left.max(w.top)).max(0.0),
            top_right: (rd.top_right - w.right.max(w.top)).max(0.0),
            bottom_right: (rd.bottom_right - w.right.max(w.bottom)).max(0.0),
            bottom_left: (rd.bottom_left - w.left.max(w.bottom)).max(0.0),
        };
        let rounded = [rd.top_left, rd.top_right, rd.bottom_right, rd.bottom_left]
            .iter()
            .any(|&v| v > 0.0);
        let ring = |out: &mut String| {
            if rounded {
                elements(out, &Path::rounded_rect(r, rd));
                elements(out, &Path::rounded_rect(inner, inner_radii));
            } else {
                path_ops(out, &Shape::Rect(r));
                path_ops(out, &Shape::Rect(inner));
            }
        };
        let [top, right, bottom, left] = b.colors;
        let widths = [w.top, w.right, w.bottom, w.left];
        if top == right && right == bottom && bottom == left {
            if top.a == 0 {
                return;
            }
            self.out.push_str("q\n");
            self.set_color(top, false);
            ring(&mut self.out);
            self.out.push_str("f*\nQ\n");
            return;
        }
        // One side at a time, clipped to its trapezoid.
        let (o, i) = (r, inner);
        let sides = [
            [(o.x0, o.y0), (o.x1, o.y0), (i.x1, i.y0), (i.x0, i.y0)],
            [(o.x1, o.y0), (o.x1, o.y1), (i.x1, i.y1), (i.x1, i.y0)],
            [(o.x1, o.y1), (o.x0, o.y1), (i.x0, i.y1), (i.x1, i.y1)],
            [(o.x0, o.y1), (o.x0, o.y0), (i.x0, i.y0), (i.x0, i.y1)],
        ];
        for (k, c) in b.colors.iter().enumerate() {
            if c.a == 0 || widths[k] <= 0.0 {
                continue;
            }
            self.out.push_str("q\n");
            for (j, (x, y)) in sides[k].iter().enumerate() {
                let _ = writeln!(
                    self.out,
                    "{} {} {}",
                    n(*x),
                    n(*y),
                    if j == 0 { "m" } else { "l" }
                );
            }
            self.out.push_str("h W n\n");
            self.set_color(*c, false);
            ring(&mut self.out);
            self.out.push_str("f*\nQ\n");
        }
    }

    fn box_shadow(&mut self, item: &DisplayItem, s: &BoxShadow) {
        if s.color.a == 0 {
            return;
        }
        if s.inset || s.blur.abs() > 0.01 {
            self.rasterize_item(item);
            return;
        }
        let r = outset(s.rect, s.spread);
        let r = Rect::new(
            r.x0 + s.offset.x,
            r.y0 + s.offset.y,
            r.x1 + s.offset.x,
            r.y1 + s.offset.y,
        );
        if r.x1 <= r.x0 || r.y1 <= r.y0 {
            return;
        }
        let grow = |v: f32| {
            if v > 0.0 {
                (v + s.spread).max(0.0)
            } else {
                0.0
            }
        };
        let radii = rustomium_gfx::CornerRadii {
            top_left: grow(s.radii.top_left),
            top_right: grow(s.radii.top_right),
            bottom_right: grow(s.radii.bottom_right),
            bottom_left: grow(s.radii.bottom_left),
        };
        // Not under the box itself.
        self.out.push_str("q\n");
        let big = outset(r, 10_000.0);
        path_ops(&mut self.out, &Shape::Rect(big));
        elements(&mut self.out, &Path::rounded_rect(s.rect, s.radii));
        self.out.push_str("W* n\n");
        self.set_color(s.color, false);
        elements(&mut self.out, &Path::rounded_rect(r, radii));
        self.out.push_str("f\nQ\n");
    }

    fn glyphs(&mut self, item: &DisplayItem, run: &GlyphRun) {
        if run.glyphs.is_empty() || !(run.size.is_finite() && run.size > 0.0) {
            return;
        }
        if !expressible(&run.brush) {
            self.rasterize_item(item);
            return;
        }
        let mut glyphs = Vec::with_capacity(run.glyphs.len());
        for g in &run.glyphs {
            match self.w.fonts.glyph(&mut self.w.file, &run.font, g.id) {
                Some(p) => glyphs.push((p, run.origin.x + g.x, run.origin.y + g.y)),
                None => {
                    self.rasterize_item(item);
                    return;
                }
            }
        }
        self.w.stats.glyphs += glyphs.len();
        self.out.push_str("q\n");
        let bold = run.font.synthetic_bold();
        let gradient = match &run.brush {
            Brush::Solid(c) => {
                if c.a == 0 {
                    self.out.push_str("Q\n");
                    return;
                }
                self.set_color(*c, false);
                if bold {
                    self.set_color(*c, true);
                }
                None
            }
            b => shade(b),
        };
        if bold {
            let _ = writeln!(self.out, "{} w 1 j", n(run.size / 30.0));
        }
        let mode = match (gradient.is_some(), bold) {
            (true, false) => "7",
            (true, true) => "7",
            (false, true) => "2",
            (false, false) => "0",
        };
        let size = run.size;
        let _ = writeln!(self.out, "BT {mode} Tr");
        let mut font: Option<Ref> = None;
        // The pending TJ: (code bytes, x of the next glyph if no adjustment, y).
        let mut open = false;
        let mut next_x = 0.0f32;
        let mut line_y = f32::NAN;
        for (g, x, y) in &glyphs {
            if font != Some(g.font) {
                if open {
                    self.out.push_str("] TJ\n");
                    open = false;
                }
                let name = self.w.resources.font(g.font);
                let _ = writeln!(self.out, "/{name} 1 Tf");
                font = Some(g.font);
            }
            let same_line = open && (*y - line_y).abs() < 0.001;
            if !same_line {
                if open {
                    self.out.push_str("] TJ\n");
                }
                let _ = write!(
                    self.out,
                    "{} 0 0 {} {} {} Tm [",
                    n(size),
                    n(-size),
                    n(*x),
                    n(*y)
                );
                open = true;
                line_y = *y;
            } else {
                // Text space units are `size` px; TJ numbers are 1/1000.
                let adjust = (next_x - x) / size * 1000.0;
                if adjust.abs() > 0.05 {
                    push_num(&mut self.out, adjust);
                }
            }
            if g.two_bytes {
                let _ = write!(self.out, "<{:04X}>", g.code);
            } else {
                let _ = write!(self.out, "<{:02X}>", g.code & 0xFF);
            }
            next_x = x + g.width / 1000.0 * size;
        }
        if open {
            self.out.push_str("] TJ\n");
        }
        self.out.push_str("ET\n");
        if let Some(s) = gradient {
            self.shade_clip(&s);
        }
        self.out.push_str("Q\n");
    }

    /// Embeds `image` (once) and returns its XObject name.
    fn image_name(&mut self, image: &Image, smooth: bool) -> Option<String> {
        let key = image.id() ^ u64::from(smooth);
        if let Some(r) = self.w.images.get(&key) {
            let r = *r;
            return Some(self.w.resources.xobject(r));
        }
        let rgba = image.straight_rgba()?;
        let r = self.embed_rgba(image.width(), image.height(), &rgba, smooth, true)?;
        self.w.images.insert(key, r);
        Some(self.w.resources.xobject(r))
    }

    /// Writes an image XObject of straight RGBA pixels.
    fn embed_rgba(
        &mut self,
        w: u32,
        h: u32,
        rgba: &[u8],
        smooth: bool,
        photo_ok: bool,
    ) -> Option<Ref> {
        if w == 0 || h == 0 || rgba.len() < (w as usize) * (h as usize) * 4 {
            return None;
        }
        let px = (w as usize) * (h as usize);
        let opaque = rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let mut rgb = Vec::with_capacity(px * 3);
        let mut alpha = Vec::with_capacity(if opaque { 0 } else { px });
        for p in rgba.as_chunks::<4>().0.iter().take(px) {
            rgb.extend_from_slice(&p[..3]);
            if !opaque {
                alpha.push(p[3]);
            }
        }
        let interpolate = if smooth { " /Interpolate true" } else { "" };
        let smask = if opaque {
            String::new()
        } else {
            let m = self.w.file.alloc();
            self.w.file.stream(
                m,
                &format!(
                    "/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8{interpolate}"
                ),
                &alpha,
                true,
            );
            format!(" /SMask {m}")
        };
        let r = self.w.file.alloc();
        let dict = format!(
            "/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8{interpolate}{smask}"
        );
        let jpeg = match self.options.jpeg {
            Some(encode) if photo_ok && opaque && px >= 128 * 128 && photographic(&rgb) => {
                encode(w, h, rgba, 0.9)
            }
            _ => None,
        };
        match jpeg {
            Some(j) => self.w.file.stream_filtered(r, &dict, "/DCTDecode", &j),
            None => self.w.file.stream(r, &dict, &rgb, true),
        }
        self.w.stats.images += 1;
        Some(r)
    }

    fn image(&mut self, image: &Image, dest: Rect, smooth: bool) {
        let Some(name) = self.image_name(image, smooth) else {
            return;
        };
        let (w, h) = (dest.x1 - dest.x0, dest.y1 - dest.y0);
        if !(w.is_finite() && h.is_finite()) || w == 0.0 || h == 0.0 {
            return;
        }
        let _ = writeln!(
            self.out,
            "q {} 0 0 {} {} {} cm /{name} Do Q",
            n(w),
            n(-h),
            n(dest.x0),
            n(dest.y0 + h)
        );
    }

    fn tiled(&mut self, item: &DisplayItem, image: &Image, tile: Rect, area: Rect) {
        let (tw, th) = (tile.x1 - tile.x0, tile.y1 - tile.y0);
        if !(tw > 0.01 && th > 0.01) {
            return;
        }
        let ix0 = ((area.x0 - tile.x0) / tw).floor();
        let ix1 = ((area.x1 - tile.x0) / tw).ceil();
        let iy0 = ((area.y0 - tile.y0) / th).floor();
        let iy1 = ((area.y1 - tile.y0) / th).ceil();
        let count = (ix1 - ix0).max(0.0) * (iy1 - iy0).max(0.0);
        if !count.is_finite() || count > MAX_TILES as f32 {
            self.rasterize_item(item);
            return;
        }
        self.out.push_str("q\n");
        path_ops(&mut self.out, &Shape::Rect(area));
        self.out.push_str("W n\n");
        let mut y = iy0;
        while y < iy1 {
            let mut x = ix0;
            while x < ix1 {
                let x0 = tile.x0 + x * tw;
                let y0 = tile.y0 + y * th;
                self.image(image, Rect::new(x0, y0, x0 + tw, y0 + th), true);
                x += 1.0;
            }
            y += 1.0;
        }
        self.out.push_str("Q\n");
    }

    fn rasterize_item(&mut self, item: &DisplayItem) {
        let Some(b) = item_bounds(item) else {
            return;
        };
        let Some(b) = intersect(transform_rect(&self.ctm, b), self.page) else {
            return;
        };
        self.rasterize(&[item], b);
    }

    /// Draws `items` (in the current user space) as an image covering
    /// `bounds` (page px).
    fn rasterize(&mut self, items: &[&DisplayItem], bounds: Rect) {
        let scale = (self.options.raster_dpi / 96.0).clamp(0.5, 8.0);
        let b = Rect::new(
            (bounds.x0 - 1.0).floor().max(self.page.x0),
            (bounds.y0 - 1.0).floor().max(self.page.y0),
            (bounds.x1 + 1.0).ceil().min(self.page.x1),
            (bounds.y1 + 1.0).ceil().min(self.page.y1),
        );
        let (bw, bh) = (b.x1 - b.x0, b.y1 - b.y0);
        if bw <= 0.0 || bh <= 0.0 {
            return;
        }
        let scale = scale.min(MAX_RASTER_SIDE / bw).min(MAX_RASTER_SIDE / bh);
        let (pw, ph) = ((bw * scale).ceil() as u32, (bh * scale).ceil() as u32);
        if pw == 0 || ph == 0 {
            return;
        }
        let mut list = DisplayList::new();
        list.push_transform(Affine::translate(-b.x0, -b.y0) * self.ctm);
        let mut inner = DisplayList::new();
        for item in items {
            inner.push((*item).clone());
        }
        list.push_list(Arc::new(inner));
        list.pop();
        let cpu = self.cpu.get_or_insert_with(CpuRenderer::new);
        let img = cpu.render_with_videos(
            &list,
            pw,
            ph,
            scale,
            Color::TRANSPARENT,
            self.options.videos,
        );
        if img.data.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
            return;
        }
        let Some(r) = self.embed_rgba(pw, ph, &img.data, true, false) else {
            return;
        };
        self.w.stats.rasterized += 1;
        let name = self.w.resources.xobject(r);
        // Back to page px, then the image over `b`.
        let Some(inv) = invert(&self.ctm) else {
            return;
        };
        self.out.push_str("q\n");
        affine_ops(&mut self.out, &inv);
        let _ = writeln!(
            self.out,
            "{} 0 0 {} {} {} cm /{name} Do Q",
            n(bw),
            n(-bh),
            n(b.x0),
            n(b.y1)
        );
    }
}

fn stroke_style(out: &mut String, s: &StrokeStyle) {
    let _ = writeln!(
        out,
        "{} w {} J {} j {} M",
        n(s.width),
        match s.cap {
            LineCap::Butt => 0,
            LineCap::Round => 1,
            LineCap::Square => 2,
        },
        match s.join {
            LineJoin::Miter => 0,
            LineJoin::Round => 1,
            LineJoin::Bevel => 2,
        },
        n(s.miter_limit.max(1.0))
    );
    if !s.dashes.is_empty()
        && s.dashes.iter().all(|d| d.is_finite() && *d >= 0.0)
        && s.dashes.iter().any(|d| *d > 0.0)
    {
        let d: Vec<String> = s.dashes.iter().take(32).map(|v| n(*v)).collect();
        let _ = writeln!(out, "[{}] {} d", d.join(" "), n(s.dash_offset));
    }
}

fn blend_name(mode: BlendMode) -> &'static str {
    match mode {
        BlendMode::Normal | BlendMode::PlusLighter => "Normal",
        BlendMode::Multiply => "Multiply",
        BlendMode::Screen => "Screen",
        BlendMode::Overlay => "Overlay",
        BlendMode::Darken => "Darken",
        BlendMode::Lighten => "Lighten",
        BlendMode::ColorDodge => "ColorDodge",
        BlendMode::ColorBurn => "ColorBurn",
        BlendMode::HardLight => "HardLight",
        BlendMode::SoftLight => "SoftLight",
        BlendMode::Difference => "Difference",
        BlendMode::Exclusion => "Exclusion",
        BlendMode::Hue => "Hue",
        BlendMode::Saturation => "Saturation",
        BlendMode::Color => "Color",
        BlendMode::Luminosity => "Luminosity",
    }
}

/// Whether RGB pixels look like a photograph (many colours): JPEG suits
/// those, Flate suits flat graphics and text.
fn photographic(rgb: &[u8]) -> bool {
    let px = rgb.len() / 3;
    let step = (px / 4096).max(1);
    let mut seen = std::collections::HashSet::new();
    for i in (0..px).step_by(step) {
        let p = &rgb[i * 3..i * 3 + 3];
        seen.insert([p[0] >> 2, p[1] >> 2, p[2] >> 2]);
        if seen.len() > 600 {
            return true;
        }
    }
    false
}
