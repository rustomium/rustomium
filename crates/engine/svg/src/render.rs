//! The rendering tree walk: viewports, groups, `use`, shapes, markers,
//! clipping, masking and group opacity.

use std::rc::Rc;
use std::sync::Arc;

use rustomium_dom::{Dom, ElementData, Namespace, NodeId};
use rustomium_gfx::{
    Affine, Brush, Color, CpuRenderer, DisplayItem, DisplayList, FillRule, Gradient, LineCap,
    LineJoin, Path, Point, Rect, Shape, StrokeStyle,
};
use rustomium_style::computed::{
    ComputedValues, Display, LengthPercentage, Overflow, Rgba, Size as CssSize, StyleLookup,
    TransformBox, TransformFunction, Visibility,
};
use rustomium_style::svg::{
    PaintLayer, StrokeLinecap, StrokeLinejoin, SvgFillRule, SvgPaint, SvgValues, VectorEffect, bits,
};

use crate::paint::Painter;
use crate::parse::{self, Length, Unit};
use crate::path::{self, Vertex, VertexKind};
use crate::{IdMap, MAX_ELEMENTS, MAX_USE_DEPTH, RenderOptions};

/// Most pattern tiles drawn for one paint.
const MAX_PATTERN_TILES: usize = 4096;
/// Largest raster (per side, in device pixels) made for a luminance mask.
const MAX_MASK_RASTER: f32 = 2048.0;

/// The styles an element is rendered with.
#[derive(Clone)]
pub(crate) struct Style {
    pub(crate) svg: Arc<SvgValues>,
    pub(crate) color: Rgba,
    pub(crate) visible: bool,
    pub(crate) cv: Arc<ComputedValues>,
}

impl Style {
    pub(crate) fn font_size(&self) -> f32 {
        self.cv.font.size
    }
}

/// The paints of the element that `context-fill` / `context-stroke`
/// refer to (the shape using a marker, or a `<use>`).
#[derive(Clone)]
pub(crate) struct ContextPaint {
    pub(crate) fill: SvgPaint,
    pub(crate) stroke: SvgPaint,
    pub(crate) fill_opacity: f32,
    pub(crate) stroke_opacity: f32,
    pub(crate) color: Rgba,
    pub(crate) bbox: Option<Rect>,
}

/// Rendering state passed down the tree.
#[derive(Clone)]
pub(crate) struct State {
    /// Size of the nearest viewport (percentage basis).
    pub(crate) vw: f32,
    pub(crate) vh: f32,
    /// User space to root space.
    pub(crate) ctm: Affine,
    /// Inside a `<use>` instance: inheritance follows the instance tree.
    pub(crate) instance: bool,
    /// Draw brushes as luminance-to-alpha (mask content).
    pub(crate) lum: bool,
    /// Paints for `context-fill` / `context-stroke`.
    pub(crate) context: Option<Rc<ContextPaint>>,
    /// The element hit testing reports for shapes (the outermost `<use>`).
    pub(crate) hit: Option<NodeId>,
}

impl State {
    pub(crate) fn x(&self, lp: LengthPercentage) -> f32 {
        parse::sane(lp.px + lp.fraction * self.vw)
    }

    pub(crate) fn y(&self, lp: LengthPercentage) -> f32 {
        parse::sane(lp.px + lp.fraction * self.vh)
    }

    pub(crate) fn diagonal(&self) -> f32 {
        ((self.vw * self.vw + self.vh * self.vh) / 2.0).sqrt()
    }

    pub(crate) fn other(&self, lp: LengthPercentage) -> f32 {
        parse::sane(lp.px + lp.fraction * self.diagonal())
    }

    pub(crate) fn len_x(&self, l: Length, font: f32) -> f32 {
        l.resolve(self.vw, font)
    }

    pub(crate) fn len_y(&self, l: Length, font: f32) -> f32 {
        l.resolve(self.vh, font)
    }

    pub(crate) fn len_other(&self, l: Length, font: f32) -> f32 {
        l.resolve(self.diagonal(), font)
    }
}

/// An SVG element name we render directly.
fn is_graphic(name: &str) -> bool {
    matches!(
        name,
        "g" | "a"
            | "switch"
            | "svg"
            | "use"
            | "path"
            | "rect"
            | "circle"
            | "ellipse"
            | "line"
            | "polyline"
            | "polygon"
            | "text"
            | "image"
            | "foreignObject"
    )
}

pub(crate) fn is_shape(name: &str) -> bool {
    matches!(
        name,
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
    )
}

/// Conditional processing (SVG 2 §5.7): `requiredExtensions` (no
/// extensions are supported) and `systemLanguage` (the user language is
/// English).
fn passes_conditions(e: &ElementData) -> bool {
    if e.attribute_ns(None, "requiredExtensions").is_some() {
        return false;
    }
    if let Some(langs) = e.attribute_ns(None, "systemLanguage") {
        return langs.split(',').map(str::trim).any(|l| {
            let l = l.to_ascii_lowercase();
            l == "en" || l.starts_with("en-")
        });
    }
    true
}

/// Whether conditional processing leaves `node` in the picture: it passes
/// its own conditions, and is the child a `<switch>` takes.
pub(crate) fn is_active(dom: &Dom, node: NodeId) -> bool {
    let Some(e) = dom.element(node) else {
        return false;
    };
    if !passes_conditions(e) {
        return false;
    }
    let is_switch = |p: &NodeId| {
        dom.element(*p)
            .is_some_and(|p| p.namespace == Some(Namespace::Svg) && &*p.local_name == "switch")
    };
    let Some(parent) = dom.parent(node).filter(is_switch) else {
        return true;
    };
    switch_child(dom, parent) == Some(node)
}

/// The child a `<switch>` draws.
fn switch_child(dom: &Dom, node: NodeId) -> Option<NodeId> {
    dom.children(node).find(|c| {
        dom.element(*c).is_some_and(|e| {
            e.namespace == Some(Namespace::Svg) && is_graphic(&e.local_name) && passes_conditions(e)
        })
    })
}

/// The boxes of an SVG element (see `Renderer::reference_box`).
#[derive(Clone, Copy)]
enum SvgBox {
    Fill,
    Stroke,
    View,
}

pub(crate) fn fill_rule(r: SvgFillRule) -> FillRule {
    match r {
        SvgFillRule::NonZero => FillRule::NonZero,
        SvgFillRule::EvenOdd => FillRule::EvenOdd,
    }
}

pub(crate) fn to_color(c: Rgba, alpha: f32) -> Color {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::rgba(ch(c.r), ch(c.g), ch(c.b), ch(c.a * alpha))
}

/// A `href` / `xlink:href` attribute.
pub(crate) fn href(e: &ElementData) -> Option<&str> {
    e.attribute_ns(None, "href")
        .or_else(|| e.attribute_ns(Some(&Namespace::XLink), "href"))
}

/// The renderer for one root.
pub(crate) struct Renderer<'a> {
    pub(crate) dom: &'a Dom,
    pub(crate) styles: &'a dyn StyleLookup,
    pub(crate) ids: &'a IdMap,
    pub(crate) opts: &'a RenderOptions<'a>,
    pub(crate) list: DisplayList,
    budget: usize,
    /// References being expanded (cycle detection).
    pub(crate) refs: Vec<NodeId>,
    /// A luminance conversion met a colour that is not white.
    pub(crate) lum_dark: bool,
    pub(crate) collect_boxes: bool,
    pub(crate) boxes: Vec<(NodeId, Rect)>,
    /// The visible part of the root space: limits filter regions too
    /// large to rasterize.
    pub(crate) filter_limit: Option<Rect>,
    /// A filter region was limited by [`Renderer::filter_limit`].
    pub(crate) filter_limited: bool,
    /// The part of the user space a filter's input can draw in, when its
    /// content is clipped (a backdrop, clipped to the border box and its
    /// mirror images): filter regions keep within it, since the content's
    /// bounds leave clips out.
    pub(crate) filter_clip: Option<Rect>,
}

impl<'a> Renderer<'a> {
    pub(crate) fn new(
        dom: &'a Dom,
        styles: &'a dyn StyleLookup,
        ids: &'a IdMap,
        opts: &'a RenderOptions<'a>,
    ) -> Self {
        Renderer {
            dom,
            styles,
            ids,
            opts,
            list: DisplayList::new(),
            budget: MAX_ELEMENTS,
            refs: Vec::new(),
            lum_dark: false,
            collect_boxes: false,
            boxes: Vec::new(),
            filter_limit: None,
            filter_limited: false,
            filter_clip: None,
        }
    }

    /// Spends one unit of the element budget.
    pub(crate) fn spend(&mut self) -> bool {
        if self.budget == 0 {
            return false;
        }
        self.budget -= 1;
        true
    }

    // ------------------------------------------------------------ styles

    /// The style of `node`, inheriting from `parent` along the instance
    /// tree when `instance` is set.
    pub(crate) fn style_for(&self, node: NodeId, parent: Option<&Style>, instance: bool) -> Style {
        let own = self.styles.element_styles(node).map(|s| s.primary.clone());
        let Some(cv) = own else {
            // Unstyled (e.g. inside a `display: none` HTML subtree): inherit.
            let base = parent.map_or_else(
                || Arc::new(ComputedValues::initial()),
                |p| Arc::new(ComputedValues::inherited_from(&p.cv)),
            );
            return Style {
                svg: parent.map_or_else(|| base.svg.clone(), |p| SvgValues::inherit(&p.svg)),
                color: parent.map_or(base.color, |p| p.color),
                visible: parent.is_none_or(|p| p.visible),
                cv: base,
            };
        };
        match parent {
            Some(p) if instance => {
                let spec = cv.svg.specified;
                let mut svg = (*SvgValues::inherit(&p.svg)).clone();
                let own = &cv.svg;
                svg.vector_effect = own.vector_effect;
                svg.stop_color = own.stop_color;
                svg.stop_opacity = own.stop_opacity;
                svg.clip_path = own.clip_path.clone();
                svg.clip_shape = own.clip_shape.clone();
                svg.cx = own.cx;
                svg.cy = own.cy;
                svg.r = own.r;
                svg.rx = own.rx;
                svg.ry = own.ry;
                svg.x = own.x;
                svg.y = own.y;
                svg.d = own.d.clone();
                svg.filter = own.filter.clone();
                svg.flood_color = own.flood_color;
                svg.flood_opacity = own.flood_opacity;
                svg.lighting_color = own.lighting_color;
                svg.tainted_colors = own.tainted_colors;
                let mut bit = 1u32;
                while bit <= bits::COLOR_INTERPOLATION {
                    if spec & bit != 0 && bit & (bits::COLOR | bits::VISIBILITY) == 0 {
                        svg.copy_inherited(bit, own);
                    }
                    bit <<= 1;
                }
                let color = if spec & bits::COLOR != 0 {
                    cv.color
                } else {
                    p.color
                };
                let visible = if spec & bits::VISIBILITY != 0 {
                    cv.visibility == Visibility::Visible
                } else {
                    p.visible
                };
                Style {
                    svg: Arc::new(svg),
                    color,
                    visible,
                    cv,
                }
            }
            _ => Style {
                svg: cv.svg.clone(),
                color: cv.color,
                visible: cv.visibility == Visibility::Visible,
                cv,
            },
        }
    }

    // ------------------------------------------------------------ references

    /// The element a `url(#id)` / `#id` reference points to, if its local
    /// name is one of `names` (any SVG element when empty).
    pub(crate) fn lookup(&self, reference: &str, names: &[&str]) -> Option<NodeId> {
        let id = parse::fragment(reference, self.opts.document_url)?;
        let n = self.ids.get(self.dom, id)?;
        let e = self.dom.element(n)?;
        (e.namespace == Some(Namespace::Svg)
            && (names.is_empty() || names.contains(&&*e.local_name)))
        .then_some(n)
    }

    /// Enters reference `n`; `false` on a cycle or too deep nesting.
    pub(crate) fn enter(&mut self, n: NodeId) -> bool {
        if self.refs.len() >= MAX_USE_DEPTH || self.refs.contains(&n) {
            return false;
        }
        self.refs.push(n);
        true
    }

    pub(crate) fn leave(&mut self) {
        self.refs.pop();
    }

    // ------------------------------------------------------------ root

    pub(crate) fn render_root(&mut self, root: NodeId, width: f32, height: f32) -> DisplayList {
        let (width, height) = (parse::sane(width), parse::sane(height));
        let Some(e) = self.dom.element(root) else {
            return DisplayList::new();
        };
        if !(width > 0.0 && height > 0.0) {
            return DisplayList::new();
        }
        let style = self.style_for(root, None, false);
        let st = State {
            vw: width,
            vh: height,
            ctm: Affine::IDENTITY,
            instance: false,
            lum: false,
            context: None,
            hit: None,
        };
        // The root's CSS box handles its own transform, opacity, clipping
        // of the box and so on; only the viewport is set up here.
        self.viewport(
            root,
            e,
            &style,
            &st,
            Rect::new(0.0, 0.0, width, height),
            true,
        );
        // Defensive: embedders require balanced lists.
        while self.list.depth() > 0 {
            self.list.pop();
        }
        std::mem::take(&mut self.list)
    }

    /// Renders the children of a viewport element (`svg`, or `symbol`
    /// through `use`) into the viewport rectangle `port`.
    fn viewport(
        &mut self,
        node: NodeId,
        e: &ElementData,
        style: &Style,
        st: &State,
        port: Rect,
        clip_default: bool,
    ) {
        if !(port.width() > 0.0 && port.height() > 0.0)
            || parse::view_box_disabled(e.attribute_ns(None, "viewBox"))
        {
            return;
        }
        let clip = clip_default
            && (style.cv.overflow_x != Overflow::Visible
                || style.cv.overflow_y != Overflow::Visible);
        if clip {
            self.list.push_clip(Shape::Rect(port));
        }
        let vb = e.attribute_ns(None, "viewBox").and_then(parse::view_box);
        let ar = parse::aspect_ratio(e.attribute_ns(None, "preserveAspectRatio").unwrap_or(""));
        let (t, vw, vh) = match vb {
            Some(vb) => (
                parse::view_box_transform(vb, ar, port),
                vb.width(),
                vb.height(),
            ),
            None => (
                Affine::translate(port.x0, port.y0),
                port.width(),
                port.height(),
            ),
        };
        let mut inner = st.clone();
        inner.vw = vw;
        inner.vh = vh;
        inner.ctm = st.ctm * t;
        let pushed = t != Affine::IDENTITY;
        if pushed {
            self.list.push_transform(t);
        }
        let dom = self.dom;
        for c in dom.children(node) {
            self.render_node(c, style, &inner);
        }
        if pushed {
            self.list.pop();
        }
        if clip {
            self.list.pop();
        }
    }

    // ------------------------------------------------------------ elements

    pub(crate) fn render_node(&mut self, node: NodeId, parent: &Style, st: &State) {
        let dom = self.dom;
        let Some(e) = dom.element(node) else { return };
        if e.namespace != Some(Namespace::Svg) || !is_graphic(&e.local_name) {
            return;
        }
        if !self.spend() || !passes_conditions(e) {
            return;
        }
        let style = self.style_for(node, Some(parent), st.instance);
        if style.cv.display == Display::None {
            return;
        }
        let name: &str = &e.local_name;
        // Empty shapes and images are not rendered, so their filters are
        // not either.
        if style.svg.filter.is_some() {
            let empty = if is_shape(name) {
                self.geometry(e, &style, st)
                    .is_none_or(|(g, _)| path::bbox(&g).is_none())
            } else if name == "image" {
                crate::image::image_rect(self, e, &style, st).is_none()
            } else {
                false
            };
            if empty {
                return;
            }
        }
        // Group opacity folds into the paint of a shape that paints only
        // one of fill and stroke (no overlap, so the result is identical).
        let fold = is_shape(name) && self.single_paint(name, &style);
        self.with_effects(
            node,
            e,
            &style,
            st,
            fold,
            |r, st, fold_opacity| match name {
                "g" | "a" => {
                    for c in dom.children(node) {
                        r.render_node(c, &style, st);
                    }
                }
                "switch" => {
                    if let Some(c) = switch_child(dom, node) {
                        r.render_node(c, &style, st);
                    }
                }
                "svg" => r.nested_svg(node, e, &style, st),
                "use" => r.use_element(node, e, &style, st),
                "text" => crate::text::render_text(r, node, &style, st, fold_opacity),
                "image" => crate::image::render_image(r, e, &style, st),
                "foreignObject" => r.foreign_object(node, &style, st),
                _ => r.shape(node, e, &style, st, fold_opacity),
            },
        );
    }

    /// Whether a shape paints only its fill or only its stroke (and no
    /// markers), so group opacity can be folded into the paint.
    fn single_paint(&self, name: &str, style: &Style) -> bool {
        let s = &style.svg;
        let fill = s.fill != SvgPaint::None && !matches!(name, "line");
        let stroke = s.stroke != SvgPaint::None;
        let markers = s.marker_start.is_some() || s.marker_mid.is_some() || s.marker_end.is_some();
        !(fill && stroke) && !markers
    }

    /// The local transform of an element: a CSS `transform` if set, else
    /// its `transform` attribute.
    pub(crate) fn local_transform(
        &mut self,
        node: NodeId,
        e: &ElementData,
        style: &Style,
        st: &State,
    ) -> Affine {
        let t = &style.cv.transforms;
        // The `transform` attribute stands for the `transform` property
        // when that is not set (SVG 2 §8.5); `transform-origin` and the
        // individual transform properties apply to it too.
        let attr = if t.transform.is_empty() {
            e.attribute_ns(None, "transform").map(parse::transform)
        } else {
            None
        };
        if !t.is_transformed() && attr.is_none_or(|a| a == Affine::IDENTITY) {
            return Affine::IDENTITY;
        }
        let reference = self.reference_box(
            node,
            e,
            style,
            st,
            match t.transform_box {
                TransformBox::FillBox | TransformBox::ContentBox => SvgBox::Fill,
                TransformBox::StrokeBox | TransformBox::BorderBox => SvgBox::Stroke,
                TransformBox::ViewBox => SvgBox::View,
            },
        );
        css_matrix(t, reference, attr)
    }

    /// An SVG element's fill, stroke or view box (for `transform-box` and
    /// the reference box of `clip-path` shapes), in its user space.
    fn reference_box(
        &mut self,
        node: NodeId,
        e: &ElementData,
        style: &Style,
        st: &State,
        which: SvgBox,
    ) -> Rect {
        match which {
            SvgBox::Fill => self
                .bbox(node, style, st)
                .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0)),
            // The stroke box (approximated: the fill box grown by half the
            // stroke width); `border-box` means `stroke-box` in SVG.
            SvgBox::Stroke => {
                let b = self
                    .bbox(node, style, st)
                    .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
                // Shapes only (groups use their fill box); a non-scaling
                // stroke does not count, as in browsers.
                let w = if style.svg.stroke == SvgPaint::None
                    || style.svg.vector_effect == VectorEffect::NonScalingStroke
                    || !is_shape(&e.local_name)
                {
                    0.0
                } else {
                    self.stroke_width(style, st) / 2.0
                };
                b.inflate(w, w)
            }
            SvgBox::View => Rect::new(0.0, 0.0, st.vw, st.vh),
        }
    }

    /// The `clip-path` basic shape of an SVG element (CSS Masking 1 §5.1),
    /// in its user space: the shape and its fill rule. Without a CSS box,
    /// `content-box` and `padding-box` mean `fill-box`, `border-box` and
    /// `margin-box` mean `stroke-box`.
    fn shape_clip(
        &mut self,
        node: NodeId,
        e: &ElementData,
        style: &Style,
        st: &State,
    ) -> Option<(Shape, rustomium_gfx::FillRule)> {
        use rustomium_style::shape::{ResolvedShape, ShapeBox};
        let c = style.svg.clip_shape.clone()?;
        let which = match c.reference {
            ShapeBox::Fill | ShapeBox::Content | ShapeBox::Padding => SvgBox::Fill,
            ShapeBox::Stroke | ShapeBox::Border | ShapeBox::Margin => SvgBox::Stroke,
            ShapeBox::View => SvgBox::View,
        };
        let r = self.reference_box(node, e, style, st, which);
        let nonzero = rustomium_gfx::FillRule::NonZero;
        Some(match c.resolve((r.x0, r.y0, r.width(), r.height())) {
            ResolvedShape::Rect {
                rect: (x, y, w, h),
                radii,
            } => {
                let rect = Rect::new(x, y, x + w, y + h);
                let rad =
                    rustomium_gfx::CornerRadii::new(radii[0].0, radii[1].0, radii[2].0, radii[3].0);
                if rad.is_zero() {
                    (Shape::Rect(rect), nonzero)
                } else {
                    (Shape::RoundedRect(rect, rad), nonzero)
                }
            }
            ResolvedShape::Ellipse { cx, cy, rx, ry } => (
                Shape::Ellipse(Rect::new(cx - rx, cy - ry, cx + rx, cy + ry)),
                nonzero,
            ),
            ResolvedShape::Polygon { rule, points } => {
                let pts: Vec<rustomium_gfx::Point> = points
                    .iter()
                    .map(|&(x, y)| rustomium_gfx::Point::new(x, y))
                    .collect();
                (
                    Shape::Path(rustomium_gfx::Path::polygon(&pts)),
                    fill_rule(rule),
                )
            }
        })
    }

    /// Applies an element's transform, clip path, mask and opacity around
    /// `content`. `fold` asks for opacity to be passed to `content` instead
    /// of creating a group.
    fn with_effects(
        &mut self,
        node: NodeId,
        e: &ElementData,
        style: &Style,
        st: &State,
        fold: bool,
        content: impl FnOnce(&mut Self, &State, f32),
    ) {
        let local = self.local_transform(node, e, style, st);
        if path::invert(local).is_none() {
            return;
        }
        let mut inner = st.clone();
        let transformed = local != Affine::IDENTITY;
        if transformed {
            self.list.push_transform(local);
            inner.ctm = st.ctm * local;
        }
        let opacity = if style.cv.opacity.is_finite() {
            style.cv.opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let clip = style
            .svg
            .clip_path
            .as_deref()
            .and_then(|u| self.lookup(u, &["clipPath"]));
        let mask = mask_reference(&style.cv).and_then(|u| self.lookup(&u, &["mask"]));
        // Hit testing ignores filters (they do not change the shapes).
        let filter = if self.collect_boxes {
            None
        } else {
            style.svg.filter.clone()
        };
        let fold = fold && filter.is_none();
        let needs_bbox = clip.is_some() || mask.is_some() || filter.is_some();
        let bbox = if needs_bbox {
            self.bbox(node, style, &inner)
        } else {
            None
        };
        // A basic shape clips like a `<clipPath>`, outside it.
        let shaped = match self.shape_clip(node, e, style, &inner) {
            Some((shape, rule)) => {
                self.list.push_clip_with_rule(shape, rule);
                true
            }
            None => false,
        };
        let mut clip_token = None;
        if let Some(c) = clip {
            match self.begin_clip(c, bbox, &inner) {
                Some(t) => clip_token = Some(t),
                None => {
                    if shaped {
                        self.list.pop();
                    }
                    if transformed {
                        self.list.pop();
                    }
                    return;
                }
            }
        }
        let mut mask_token = None;
        if let Some(m) = mask {
            match self.begin_mask(m, bbox, &inner) {
                Some(t) => mask_token = Some(t),
                None => {
                    if let Some(t) = clip_token {
                        self.abort_group(t);
                    }
                    if shaped {
                        self.list.pop();
                    }
                    if transformed {
                        self.list.pop();
                    }
                    return;
                }
            }
        }
        let group = opacity < 1.0 && !fold;
        if group {
            self.list.push_opacity(opacity);
        }
        match &filter {
            Some(f) => {
                // Filter, then clip, mask and opacity (Filter Effects 1 §4).
                let saved = std::mem::take(&mut self.list);
                let mut plain = inner.clone();
                plain.lum = false;
                content(self, &plain, 1.0);
                let mut drawn = std::mem::replace(&mut self.list, saved);
                while drawn.depth() > 0 {
                    drawn.pop();
                }
                self.apply_filter(style, &inner, f, drawn, bbox);
            }
            None => content(self, &inner, if fold { opacity } else { 1.0 }),
        }
        if group {
            self.list.pop();
        }
        if let Some(t) = mask_token {
            self.end_mask(t, &inner);
        }
        if let Some(t) = clip_token {
            self.end_clip(t, &inner);
        }
        if shaped {
            self.list.pop();
        }
        if transformed {
            self.list.pop();
        }
    }

    // ------------------------------------------------------------ svg / use

    /// The viewport of a `<foreignObject>` in its user space.
    pub(crate) fn foreign_rect(&self, style: &Style, st: &State) -> Option<Rect> {
        let x = st.x(style.svg.x);
        let y = st.y(style.svg.y);
        let w = size_or(style.cv.width, st.vw, 0.0);
        let h = size_or(style.cv.height, st.vh, 0.0);
        (w > 0.0 && h > 0.0).then(|| Rect::new(x, y, x + w, y + h))
    }

    /// A `<foreignObject>`: its HTML content, laid out by the embedder in
    /// its viewport, clipped to it unless `overflow` is visible.
    fn foreign_object(&mut self, node: NodeId, style: &Style, st: &State) {
        let Some(r) = self.foreign_rect(style, st) else {
            return;
        };
        if self.collect_boxes {
            self.boxes
                .push((st.hit.unwrap_or(node), path::map_rect(st.ctm, r)));
            return;
        }
        // `visibility` is inherited by the HTML content, which may show
        // itself again.
        let Some(content) = self
            .opts
            .foreign
            .and_then(|f| f.paint(node, r.width(), r.height()))
        else {
            return;
        };
        let clip =
            style.cv.overflow_x != Overflow::Visible || style.cv.overflow_y != Overflow::Visible;
        if clip {
            self.list.push_clip(Shape::Rect(r));
        }
        self.list.push_transform(Affine::translate(r.x0, r.y0));
        // SVG 2 §8.10 (EstablishingStackingContex): the content is a
        // stacking context, so an isolated group (Compositing and
        // Blending 1 §3.1): what blends in it blends only with it.
        let isolate = blends(&content, 0);
        if isolate {
            self.list.push_blend(rustomium_gfx::BlendMode::Normal);
        }
        if st.lum {
            // Mask content: colours become luminance.
            let converted = self.convert_list(&content);
            self.list.push_list(Arc::new(converted));
        } else {
            self.list.push_list(content);
        }
        if isolate {
            self.list.pop();
        }
        self.list.pop();
        if clip {
            self.list.pop();
        }
    }

    fn nested_svg(&mut self, node: NodeId, e: &ElementData, style: &Style, st: &State) {
        let s = &style.svg;
        let x = st.x(s.x);
        let y = st.y(s.y);
        let w = size_or(style.cv.width, st.vw, st.vw);
        let h = size_or(style.cv.height, st.vh, st.vh);
        self.viewport(node, e, style, st, Rect::new(x, y, x + w, y + h), true);
    }

    fn use_element(&mut self, node: NodeId, e: &ElementData, style: &Style, st: &State) {
        let Some(target) = href(e).and_then(|h| self.lookup(h, &[])) else {
            return;
        };
        // A reference to an ancestor (or the element itself) is an error.
        if self.dom.is_inclusive_ancestor(target, node) || !self.enter(target) {
            return;
        }
        let x = st.x(style.svg.x);
        let y = st.y(style.svg.y);
        let fs = style.font_size();
        let attr_len = |name: &str, basis: f32| {
            e.attribute_ns(None, name)
                .and_then(parse::length)
                .map(|l| l.resolve(basis, fs))
        };
        let uw = attr_len("width", st.vw);
        let uh = attr_len("height", st.vh);
        let t = Affine::translate(x, y);
        let moved = x != 0.0 || y != 0.0;
        if moved {
            self.list.push_transform(t);
        }
        let mut inner = st.clone();
        inner.ctm = st.ctm * t;
        inner.instance = true;
        inner.hit = st.hit.or(Some(node));
        inner.context = Some(Rc::new(ContextPaint {
            fill: style.svg.fill.clone(),
            stroke: style.svg.stroke.clone(),
            fill_opacity: style.svg.fill_opacity,
            stroke_opacity: style.svg.stroke_opacity,
            color: style.color,
            bbox: None,
        }));
        let dom = self.dom;
        if let Some(te) = dom.element(target) {
            match &*te.local_name {
                "symbol" => {
                    let ts = self.style_for(target, Some(style), true);
                    if self.spend() && ts.cv.display != Display::None {
                        let sx = te
                            .attribute_ns(None, "x")
                            .and_then(parse::length)
                            .map_or(0.0, |l| inner.len_x(l, fs));
                        let sy = te
                            .attribute_ns(None, "y")
                            .and_then(parse::length)
                            .map_or(0.0, |l| inner.len_y(l, fs));
                        let sym_len = |name: &str, basis: f32| {
                            te.attribute_ns(None, name)
                                .and_then(parse::length)
                                .map(|l| l.resolve(basis, fs))
                        };
                        let w = uw.or_else(|| sym_len("width", st.vw)).unwrap_or(st.vw);
                        let h = uh.or_else(|| sym_len("height", st.vh)).unwrap_or(st.vh);
                        self.viewport(
                            target,
                            te,
                            &ts,
                            &inner,
                            Rect::new(sx, sy, sx + w, sy + h),
                            true,
                        );
                    }
                }
                "svg" => {
                    if self.spend() {
                        let ts = self.style_for(target, Some(style), true);
                        if ts.cv.display != Display::None {
                            let sx = inner.x(ts.svg.x);
                            let sy = inner.y(ts.svg.y);
                            let w = uw.unwrap_or_else(|| size_or(ts.cv.width, st.vw, st.vw));
                            let h = uh.unwrap_or_else(|| size_or(ts.cv.height, st.vh, st.vh));
                            self.viewport(
                                target,
                                te,
                                &ts,
                                &inner,
                                Rect::new(sx, sy, sx + w, sy + h),
                                true,
                            );
                        }
                    }
                }
                _ => self.render_node(target, style, &inner),
            }
        }
        if moved {
            self.list.pop();
        }
        self.leave();
    }

    // ------------------------------------------------------------ shapes

    /// The geometry of a shape element in its user space, and whether it
    /// can be filled.
    pub(crate) fn geometry(
        &self,
        e: &ElementData,
        style: &Style,
        st: &State,
    ) -> Option<(Path, bool)> {
        let s = &style.svg;
        let fs = style.font_size();
        let attr = |name: &str| e.attribute_ns(None, name).and_then(parse::length);
        Some(match &*e.local_name {
            "path" => {
                let p = match &s.d {
                    Some(d) => path::parse_path_cached(d),
                    None => path::parse_path_cached(e.attribute_ns(None, "d")?),
                };
                (p, true)
            }
            "rect" => {
                let x = st.x(s.x);
                let y = st.y(s.y);
                let w = size_or(style.cv.width, st.vw, 0.0);
                let h = size_or(style.cv.height, st.vh, 0.0);
                if !(w > 0.0 && h > 0.0) {
                    return None;
                }
                let rx = s.rx.map(|v| st.x(v).max(0.0));
                let ry = s.ry.map(|v| st.y(v).max(0.0));
                let (rx, ry) = match (rx, ry) {
                    (None, None) => (0.0, 0.0),
                    (Some(a), None) => (a, a),
                    (None, Some(b)) => (b, b),
                    (Some(a), Some(b)) => (a, b),
                };
                (
                    rounded_rect(x, y, w, h, rx.min(w / 2.0), ry.min(h / 2.0)),
                    true,
                )
            }
            "circle" => {
                let r = st.other(s.r);
                if r <= 0.0 {
                    return None;
                }
                (Path::circle(Point::new(st.x(s.cx), st.y(s.cy)), r), true)
            }
            "ellipse" => {
                let rx = s.rx.map(|v| st.x(v));
                let ry = s.ry.map(|v| st.y(v));
                let (rx, ry) = match (rx, ry) {
                    (Some(a), Some(b)) => (a, b),
                    (Some(a), None) => (a, a),
                    (None, Some(b)) => (b, b),
                    (None, None) => return None,
                };
                if rx <= 0.0 || ry <= 0.0 {
                    return None;
                }
                let (cx, cy) = (st.x(s.cx), st.y(s.cy));
                (
                    Path::ellipse(Rect::new(cx - rx, cy - ry, cx + rx, cy + ry)),
                    true,
                )
            }
            "line" => {
                let x1 = attr("x1").map_or(0.0, |l| st.len_x(l, fs));
                let y1 = attr("y1").map_or(0.0, |l| st.len_y(l, fs));
                let x2 = attr("x2").map_or(0.0, |l| st.len_x(l, fs));
                let y2 = attr("y2").map_or(0.0, |l| st.len_y(l, fs));
                let mut p = Path::new();
                p.move_to(x1, y1).line_to(x2, y2);
                (p, false)
            }
            name @ ("polyline" | "polygon") => {
                let points = e.attribute_ns(None, "points")?;
                if points.trim_start().starts_with(',') {
                    return None;
                }
                let pts = parse::numbers(points, 2_000_000);
                let mut p = Path::new();
                for (i, xy) in pts.as_chunks::<2>().0.iter().enumerate() {
                    if i == 0 {
                        p.move_to(xy[0], xy[1]);
                    } else {
                        p.line_to(xy[0], xy[1]);
                    }
                }
                if p.is_empty() {
                    return None;
                }
                if name == "polygon" {
                    p.close();
                }
                (p, true)
            }
            _ => return None,
        })
    }

    fn shape(&mut self, node: NodeId, e: &ElementData, style: &Style, st: &State, fold: f32) {
        let Some((geom, fillable)) = self.geometry(e, style, st) else {
            return;
        };
        if geom.is_empty() || !style.visible {
            return;
        }
        let bbox = path::bbox(&geom);
        if self.collect_boxes
            && let Some(b) = bbox
        {
            let w = self.stroke_width(style, st) / 2.0;
            self.boxes.push((
                st.hit.unwrap_or(node),
                path::map_rect(st.ctm, b.inflate(w, w)),
            ));
        }
        for layer in style.svg.paint_order.0 {
            match layer {
                PaintLayer::Fill if fillable => {
                    self.fill(&geom, style, st, bbox, fold);
                }
                PaintLayer::Stroke => self.stroke(&geom, style, st, bbox, fold),
                PaintLayer::Markers
                    if matches!(&*e.local_name, "path" | "line" | "polyline" | "polygon") =>
                {
                    self.markers(&geom, style, st, bbox);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn fill(
        &mut self,
        geom: &Path,
        style: &Style,
        st: &State,
        bbox: Option<Rect>,
        fold: f32,
    ) {
        let s = &style.svg;
        let Some(p) = self.resolve_paint(&s.fill, s.fill_opacity * fold, style.color, st, bbox)
        else {
            return;
        };
        let rule = fill_rule(s.fill_rule);
        match p {
            Painter::Brush(b) => {
                let b = self.convert(b, st);
                self.list.fill_path(geom.clone(), rule, b);
            }
            Painter::Transformed(b, t) => {
                let Some(inv) = path::invert(t) else { return };
                let b = self.convert(b, st);
                self.list.push_transform(t);
                self.list
                    .fill_path(path::transform_path(geom, inv), rule, b);
                self.list.pop();
            }
            Painter::Pattern(_) => {
                let Some(bounds) = bbox else { return };
                let g = geom.clone();
                self.paint_through_mask(bounds, &p, st, |r| {
                    r.list.fill_path(g, rule, Color::BLACK);
                });
            }
        }
    }

    pub(crate) fn stroke_width(&self, style: &Style, st: &State) -> f32 {
        st.other(style.svg.stroke_width).max(0.0)
    }

    /// The stroke parameters (`None` when nothing is stroked).
    pub(crate) fn stroke_style(&self, style: &Style, st: &State) -> Option<StrokeStyle> {
        let s = &style.svg;
        let width = self.stroke_width(style, st);
        if width.is_nan() || width <= 0.0 {
            return None;
        }
        let mut out = StrokeStyle::new(width);
        out.cap = match s.stroke_linecap {
            StrokeLinecap::Butt => LineCap::Butt,
            StrokeLinecap::Round => LineCap::Round,
            StrokeLinecap::Square => LineCap::Square,
        };
        out.join = match s.stroke_linejoin {
            StrokeLinejoin::Round => LineJoin::Round,
            StrokeLinejoin::Bevel => LineJoin::Bevel,
            StrokeLinejoin::Miter | StrokeLinejoin::MiterClip | StrokeLinejoin::Arcs => {
                LineJoin::Miter
            }
        };
        out.miter_limit = s.stroke_miterlimit;
        if let Some(list) = &s.stroke_dasharray {
            let mut d: Vec<f32> = list.iter().map(|l| st.other(*l)).collect();
            if d.len() % 2 == 1 {
                d.extend_from_within(..);
            }
            let total: f32 = d.iter().sum();
            if !d.is_empty() && d.iter().all(|v| *v >= 0.0 && v.is_finite()) && total > 0.0 {
                // Very fine patterns cost a lot to dash and look solid anyway.
                if total * 1000.0 >= width.max(1.0) {
                    out.dashes = d;
                    out.dash_offset = st.other(s.stroke_dashoffset);
                }
            }
        }
        Some(out)
    }

    pub(crate) fn stroke(
        &mut self,
        geom: &Path,
        style: &Style,
        st: &State,
        bbox: Option<Rect>,
        fold: f32,
    ) {
        let s = &style.svg;
        let Some(mut ss) = self.stroke_style(style, st) else {
            return;
        };
        let Some(p) = self.resolve_paint(&s.stroke, s.stroke_opacity * fold, style.color, st, bbox)
        else {
            return;
        };
        let non_scaling = s.vector_effect == VectorEffect::NonScalingStroke;
        if non_scaling {
            let Some(inv) = path::invert(st.ctm) else {
                return;
            };
            let host = path::transform_path(geom, st.ctm);
            match &p {
                Painter::Brush(Brush::Solid(c)) => {
                    let c = self.convert(Brush::Solid(*c), st);
                    self.list.push_transform(inv);
                    self.list.stroke(Shape::Path(host), c, ss);
                    self.list.pop();
                }
                _ => {
                    let Some(b) = path::bbox(geom) else { return };
                    let k = ss.width / path::scale_factor(st.ctm).max(1e-6) * 2.0 + 1.0;
                    self.paint_through_mask(b.inflate(k, k), &p, st, |r| {
                        r.list.push_transform(inv);
                        r.list.stroke(Shape::Path(host), Color::BLACK, ss);
                        r.list.pop();
                    });
                }
            }
            return;
        }
        match p {
            Painter::Brush(b) => {
                let b = self.convert(b, st);
                self.list.stroke(Shape::Path(geom.clone()), b, ss);
            }
            Painter::Transformed(b, t) if path::is_conformal(t) => {
                let Some(inv) = path::invert(t) else { return };
                let k = path::scale_factor(t);
                if k.is_nan() || k <= 0.0 {
                    return;
                }
                ss.width /= k;
                for d in &mut ss.dashes {
                    *d /= k;
                }
                ss.dash_offset /= k;
                let b = self.convert(b, st);
                self.list.push_transform(t);
                self.list
                    .stroke(Shape::Path(path::transform_path(geom, inv)), b, ss);
                self.list.pop();
            }
            p => {
                let Some(b) = path::bbox(geom) else { return };
                let k = ss.width * 2.0 + 1.0;
                let g = geom.clone();
                self.paint_through_mask(b.inflate(k, k), &p, st, |r| {
                    r.list.stroke(Shape::Path(g), Color::BLACK, ss);
                });
            }
        }
    }

    /// Paints `painter` over `bounds`, masked by the geometry `draw` emits
    /// (opaque black): used for patterns and gradients that cannot be
    /// expressed as a plain brush for this geometry.
    pub(crate) fn paint_through_mask(
        &mut self,
        bounds: Rect,
        painter: &Painter,
        st: &State,
        draw: impl FnOnce(&mut Self),
    ) {
        if !(bounds.width() > 0.0 && bounds.height() > 0.0) {
            return;
        }
        self.list.push_clip(Shape::Rect(bounds));
        self.paint_area(bounds, painter, st);
        self.list.push_mask(Shape::Rect(bounds));
        draw(self);
        self.list.pop();
        self.list.pop();
    }

    /// Fills `area` with a painter.
    fn paint_area(&mut self, area: Rect, painter: &Painter, st: &State) {
        match painter {
            Painter::Brush(b) => {
                let b = self.convert(b.clone(), st);
                self.list.fill_rect(area, b);
            }
            Painter::Transformed(b, t) => {
                let Some(inv) = path::invert(*t) else { return };
                let b = self.convert(b.clone(), st);
                self.list.push_transform(*t);
                self.list
                    .fill(Shape::Path(path::transform_path(&Path::rect(area), inv)), b);
                self.list.pop();
            }
            Painter::Pattern(p) => {
                let Some(inv) = path::invert(p.transform) else {
                    return;
                };
                let local = path::map_rect(inv, area);
                let tile = p.tile;
                if !(tile.width() > 0.0 && tile.height() > 0.0) {
                    return;
                }
                let i0 = ((local.x0 - tile.x0) / tile.width()).floor();
                let i1 = ((local.x1 - tile.x0) / tile.width()).ceil();
                let j0 = ((local.y0 - tile.y0) / tile.height()).floor();
                let j1 = ((local.y1 - tile.y0) / tile.height()).ceil();
                let count = (i1 - i0).max(0.0) * (j1 - j0).max(0.0);
                if !count.is_finite() || count <= 0.0 {
                    return;
                }
                let content = if st.lum {
                    Arc::new(self.convert_list(&p.content))
                } else {
                    p.content.clone()
                };
                self.list.push_transform(p.transform);
                let mut n = 0;
                let mut j = j0;
                'outer: while j < j1 {
                    let mut i = i0;
                    while i < i1 {
                        n += 1;
                        if n > MAX_PATTERN_TILES {
                            break 'outer;
                        }
                        let x = tile.x0 + i * tile.width();
                        let y = tile.y0 + j * tile.height();
                        self.list.push_transform(Affine::translate(x, y));
                        self.list.push_clip(Shape::Rect(Rect::new(
                            0.0,
                            0.0,
                            tile.width(),
                            tile.height(),
                        )));
                        self.list.push_list(content.clone());
                        self.list.pop();
                        self.list.pop();
                        i += 1.0;
                    }
                    j += 1.0;
                }
                self.list.pop();
            }
        }
    }

    // ------------------------------------------------------------ luminance

    /// A brush converted for luminance masks (when `st.lum`).
    pub(crate) fn convert(&mut self, b: Brush, st: &State) -> Brush {
        if !st.lum {
            return b;
        }
        let mut dark = false;
        let mut lum = |c: Color| {
            let l = (0.2126 * f32::from(c.r) + 0.7152 * f32::from(c.g) + 0.0722 * f32::from(c.b))
                / 255.0;
            if l < 0.999 {
                dark = true;
            }
            Color::rgba(
                0,
                0,
                0,
                (l * f32::from(c.a)).round().clamp(0.0, 255.0) as u8,
            )
        };
        let out = match b {
            Brush::Solid(c) => Brush::Solid(lum(c)),
            Brush::LinearGradient { start, end, stops } => Brush::LinearGradient {
                start,
                end,
                stops: stops
                    .into_iter()
                    .map(|mut s| {
                        s.color = lum(s.color);
                        s
                    })
                    .collect(),
            },
            Brush::RadialGradient {
                center,
                radius,
                stops,
            } => Brush::RadialGradient {
                center,
                radius,
                stops: stops
                    .into_iter()
                    .map(|mut s| {
                        s.color = lum(s.color);
                        s
                    })
                    .collect(),
            },
            Brush::Gradient(g) => {
                let Gradient {
                    kind,
                    stops,
                    repeat,
                } = *g;
                Brush::Gradient(Box::new(Gradient {
                    kind,
                    stops: stops
                        .into_iter()
                        .map(|mut s| {
                            s.color = lum(s.color);
                            s
                        })
                        .collect(),
                    repeat,
                }))
            }
        };
        if dark {
            self.lum_dark = true;
        }
        out
    }

    /// A display list with every brush converted to luminance.
    fn convert_list(&mut self, list: &DisplayList) -> DisplayList {
        let st = State {
            vw: 0.0,
            vh: 0.0,
            ctm: Affine::IDENTITY,
            instance: false,
            lum: true,
            context: None,
            hit: None,
        };
        let mut out = DisplayList::new();
        for item in list.items() {
            let item = match item.clone() {
                DisplayItem::Fill { shape, brush, rule } => DisplayItem::Fill {
                    shape,
                    brush: self.convert(brush, &st),
                    rule,
                },
                DisplayItem::Stroke {
                    shape,
                    brush,
                    style,
                } => DisplayItem::Stroke {
                    shape,
                    brush: self.convert(brush, &st),
                    style,
                },
                DisplayItem::Glyphs(mut run) => {
                    run.brush = self.convert(run.brush, &st);
                    DisplayItem::Glyphs(run)
                }
                DisplayItem::Image { image, dest } => DisplayItem::Image {
                    image: image.luminance_to_alpha(),
                    dest,
                },
                DisplayItem::List(l) => DisplayItem::List(Arc::new(self.convert_list(&l))),
                other => other,
            };
            match item {
                DisplayItem::List(l) => out.push_list(l),
                other => out.push(other),
            }
        }
        out
    }

    // ------------------------------------------------------------ clip paths

    /// Starts clipping to `<clipPath>` `clip`; `None` if nothing remains
    /// visible (the element is not rendered).
    fn begin_clip(&mut self, clip: NodeId, bbox: Option<Rect>, st: &State) -> Option<GroupToken> {
        let dom = self.dom;
        let ce = dom.element(clip)?;
        if !self.enter(clip) {
            // A self-referencing clip path clips everything away.
            return None;
        }
        let obb = ce.attribute_ns(None, "clipPathUnits") == Some("objectBoundingBox");
        let mut t = ce
            .attribute_ns(None, "transform")
            .map_or(Affine::IDENTITY, parse::transform);
        if obb {
            let Some(b) = bbox.filter(|b| b.width() > 0.0 && b.height() > 0.0) else {
                self.leave();
                return None;
            };
            t = Affine::translate(b.x0, b.y0)
                * Affine::scale_non_uniform(b.width(), b.height())
                * t;
        }
        let clip_style = self.style_for(clip, None, false);
        let region = self.clip_bounds(clip, &clip_style, t, st);
        self.leave();
        let region = region.filter(|r| r.width() > 0.0 && r.height() > 0.0)?;
        self.list.push_clip(Shape::Rect(region));
        Some(GroupToken {
            node: clip,
            region,
            transform: t,
            bbox,
        })
    }

    fn abort_group(&mut self, _t: GroupToken) {
        self.list.pop();
    }

    fn end_clip(&mut self, t: GroupToken, st: &State) {
        self.list.push_mask(Shape::Rect(t.region));
        if self.enter(t.node) {
            let clip_style = self.style_for(t.node, None, false);
            // A clip path can itself be clipped.
            let nested = clip_style
                .svg
                .clip_path
                .as_deref()
                .and_then(|u| self.lookup(u, &["clipPath"]));
            let mut nested_token = None;
            if let Some(n) = nested {
                nested_token = self.begin_clip(n, t.bbox, st);
                if nested_token.is_none() {
                    // Clipped away entirely: an empty mask.
                    self.leave();
                    self.list.pop();
                    self.list.pop();
                    return;
                }
            }
            if t.transform != Affine::IDENTITY {
                self.list.push_transform(t.transform);
            }
            self.clip_content(t.node, &clip_style, st);
            if t.transform != Affine::IDENTITY {
                self.list.pop();
            }
            if let Some(nt) = nested_token {
                self.end_clip(nt, st);
            }
            self.leave();
        }
        self.list.pop();
        self.list.pop();
    }

    /// The children of a clip path drawn opaque with their `clip-rule`.
    fn clip_content(&mut self, clip: NodeId, clip_style: &Style, st: &State) {
        let dom = self.dom;
        for c in dom.children(clip) {
            let Some(ce) = dom.element(c) else { continue };
            if ce.namespace != Some(Namespace::Svg) || !self.spend() {
                continue;
            }
            let name: &str = &ce.local_name;
            if !(is_shape(name) || name == "text" || name == "use") || !passes_conditions(ce) {
                continue;
            }
            let style = self.style_for(c, Some(clip_style), false);
            if style.cv.display == Display::None {
                continue;
            }
            let local = self.local_transform(c, ce, &style, st);
            let pushed = local != Affine::IDENTITY;
            if pushed {
                self.list.push_transform(local);
            }
            if name == "use" {
                self.clip_use(c, ce, &style, st);
            } else {
                self.clip_shape(c, ce, &style, st);
            }
            if pushed {
                self.list.pop();
            }
        }
    }

    fn clip_shape(&mut self, node: NodeId, e: &ElementData, style: &Style, st: &State) {
        if !style.visible {
            return;
        }
        let rule = fill_rule(style.svg.clip_rule);
        if &*e.local_name == "text" {
            crate::text::render_text_solid(self, node, style, st, rule);
            return;
        }
        if let Some((g, _)) = self.geometry(e, style, st) {
            self.list.fill_path(g, rule, Color::BLACK);
        }
    }

    fn clip_use(&mut self, _node: NodeId, e: &ElementData, style: &Style, st: &State) {
        let Some(target) = href(e).and_then(|h| self.lookup(h, &[])) else {
            return;
        };
        let dom = self.dom;
        let Some(te) = dom.element(target) else {
            return;
        };
        let tn: &str = &te.local_name;
        if !(is_shape(tn) || tn == "text") || !self.enter(target) {
            return;
        }
        let x = st.x(style.svg.x);
        let y = st.y(style.svg.y);
        let ts = self.style_for(target, Some(style), true);
        if ts.cv.display != Display::None {
            let local = self.local_transform(target, te, &ts, st);
            let t = Affine::translate(x, y) * local;
            self.list.push_transform(t);
            self.clip_shape(target, te, &ts, st);
            self.list.pop();
        }
        self.leave();
    }

    /// The bounds of a clip path's content in the referencing user space.
    fn clip_bounds(
        &mut self,
        clip: NodeId,
        clip_style: &Style,
        t: Affine,
        st: &State,
    ) -> Option<Rect> {
        let dom = self.dom;
        let mut out = None;
        for c in dom.children(clip) {
            let Some(ce) = dom.element(c) else { continue };
            if ce.namespace != Some(Namespace::Svg) {
                continue;
            }
            let name: &str = &ce.local_name;
            if !(is_shape(name) || name == "text" || name == "use") {
                continue;
            }
            let style = self.style_for(c, Some(clip_style), false);
            if style.cv.display == Display::None || !style.visible && name != "use" {
                continue;
            }
            let local = self.local_transform(c, ce, &style, st);
            if let Some(b) = self.bbox(c, &style, st) {
                out = path::union(out, Some(path::map_rect(t * local, b)));
            }
        }
        out
    }

    // ------------------------------------------------------------ masks

    fn begin_mask(&mut self, mask: NodeId, bbox: Option<Rect>, st: &State) -> Option<GroupToken> {
        let dom = self.dom;
        let me = dom.element(mask)?;
        let obb = me.attribute_ns(None, "maskUnits") != Some("userSpaceOnUse");
        let fs = self.style_for(mask, None, false).font_size();
        let attr = |name: &str, default: Length| {
            me.attribute_ns(None, name)
                .and_then(parse::length)
                .unwrap_or(default)
        };
        let x = attr("x", Length::percent(-10.0));
        let y = attr("y", Length::percent(-10.0));
        let w = attr("width", Length::percent(120.0));
        let h = attr("height", Length::percent(120.0));
        let region = if obb {
            let b = bbox.filter(|b| b.width() > 0.0 && b.height() > 0.0)?;
            let frac = |l: Length| match l.unit {
                Unit::Percent => l.value / 100.0,
                _ => l.value,
            };
            Rect::new(
                b.x0 + frac(x) * b.width(),
                b.y0 + frac(y) * b.height(),
                b.x0 + frac(x) * b.width() + frac(w) * b.width(),
                b.y0 + frac(y) * b.height() + frac(h) * b.height(),
            )
        } else {
            let (x, y) = (st.len_x(x, fs), st.len_y(y, fs));
            Rect::new(x, y, x + st.len_x(w, fs), y + st.len_y(h, fs))
        };
        if !(region.width() > 0.0 && region.height() > 0.0) {
            return None;
        }
        self.list.push_clip(Shape::Rect(region));
        Some(GroupToken {
            node: mask,
            region,
            transform: Affine::IDENTITY,
            bbox,
        })
    }

    fn end_mask(&mut self, t: GroupToken, st: &State) {
        let dom = self.dom;
        let Some(me) = dom.element(t.node) else {
            self.list.pop();
            return;
        };
        let luminance = me.attribute_ns(None, "mask-type") != Some("alpha")
            && !me
                .attribute_ns(None, "style")
                .is_some_and(|s| s.replace(' ', "").contains("mask-type:alpha"));
        let content_t = if me.attribute_ns(None, "maskContentUnits") == Some("objectBoundingBox") {
            match t.bbox {
                Some(b) => {
                    Affine::translate(b.x0, b.y0) * Affine::scale_non_uniform(b.width(), b.height())
                }
                None => {
                    self.list.pop();
                    return;
                }
            }
        } else {
            Affine::IDENTITY
        };
        let saved = std::mem::take(&mut self.list);
        let saved_dark = std::mem::replace(&mut self.lum_dark, false);
        let mut inner = st.clone();
        inner.lum = luminance;
        inner.instance = false;
        inner.ctm = st.ctm * content_t;
        self.mask_children(t.node, content_t, &inner);
        let mut content = std::mem::replace(&mut self.list, saved);
        let dark = std::mem::replace(&mut self.lum_dark, saved_dark);
        if luminance && dark {
            // Dark mask content composites differently from its alpha:
            // render it, then convert luminance to alpha per pixel.
            let saved = std::mem::take(&mut self.list);
            let mut plain = inner.clone();
            plain.lum = false;
            self.mask_children(t.node, content_t, &plain);
            let colour = std::mem::replace(&mut self.list, saved);
            content = DisplayList::new();
            if let Some(img) = self.rasterize(&colour, t.region, st) {
                content.image(img.luminance_to_alpha(), t.region);
            }
        }
        while content.depth() > 0 {
            content.pop();
        }
        self.list.push_mask(Shape::Rect(t.region));
        self.list.push_list(Arc::new(content));
        self.list.pop();
        self.list.pop();
    }

    fn mask_children(&mut self, mask: NodeId, content_t: Affine, st: &State) {
        if !self.enter(mask) {
            return;
        }
        let mask_style = self.style_for(mask, None, false);
        let pushed = content_t != Affine::IDENTITY;
        if pushed {
            self.list.push_transform(content_t);
        }
        let dom = self.dom;
        for c in dom.children(mask) {
            self.render_node(c, &mask_style, st);
        }
        if pushed {
            self.list.pop();
        }
        self.leave();
    }

    /// Rasterizes `list` (user space) over `region` at the current scale.
    fn rasterize(
        &self,
        list: &DisplayList,
        region: Rect,
        st: &State,
    ) -> Option<rustomium_gfx::Image> {
        let scale = if self.opts.raster_scale > 0.0 {
            self.opts.raster_scale
        } else {
            2.0
        };
        let mut s = path::scale_factor(st.ctm) * scale;
        if !(s.is_finite() && s > 0.0) {
            return None;
        }
        let longest = region.width().max(region.height()) * s;
        if longest > MAX_MASK_RASTER {
            s *= MAX_MASK_RASTER / longest;
        }
        let w = (region.width() * s).ceil().max(1.0) as u32;
        let h = (region.height() * s).ceil().max(1.0) as u32;
        let mut wrapped = DisplayList::new();
        wrapped.push_transform(Affine::translate(-region.x0, -region.y0));
        wrapped.append(list);
        wrapped.pop();
        let img = CpuRenderer::new().render(&wrapped, w, h, s, Color::TRANSPARENT);
        Some(rustomium_gfx::Image::from_rgba(img))
    }

    // ------------------------------------------------------------ markers

    fn markers(&mut self, geom: &Path, style: &Style, st: &State, bbox: Option<Rect>) {
        let s = &style.svg;
        if s.marker_start.is_none() && s.marker_mid.is_none() && s.marker_end.is_none() {
            return;
        }
        let find =
            |r: &Self, u: &Option<Arc<str>>| u.as_deref().and_then(|u| r.lookup(u, &["marker"]));
        let start = find(self, &s.marker_start);
        let mid = find(self, &s.marker_mid);
        let end = find(self, &s.marker_end);
        let sw = self.stroke_width(style, st);
        let ctx = Rc::new(ContextPaint {
            fill: s.fill.clone(),
            stroke: s.stroke.clone(),
            fill_opacity: s.fill_opacity,
            stroke_opacity: s.stroke_opacity,
            color: style.color,
            bbox,
        });
        let verts = path::vertices(geom);
        for v in verts {
            let m = match v.kind {
                VertexKind::Start => start,
                VertexKind::Mid => mid,
                VertexKind::End => end,
            };
            if let Some(m) = m {
                self.marker(m, &v, sw, st, &ctx);
            }
        }
    }

    fn marker(&mut self, m: NodeId, v: &Vertex, sw: f32, st: &State, ctx: &Rc<ContextPaint>) {
        let dom = self.dom;
        let Some(me) = dom.element(m) else { return };
        if !self.spend() || !self.enter(m) {
            return;
        }
        let ms = self.style_for(m, None, false);
        let fs = ms.font_size();
        let num_attr = |name: &str, default: f32| {
            me.attribute_ns(None, name)
                .and_then(parse::length)
                .map_or(default, |l| l.resolve(0.0, fs))
        };
        let mw = num_attr("markerWidth", 3.0);
        let mh = num_attr("markerHeight", 3.0);
        if !(mw > 0.0 && mh > 0.0) {
            self.leave();
            return;
        }
        let angle = match me.attribute_ns(None, "orient").map(str::trim) {
            Some("auto") => v.angle,
            Some("auto-start-reverse") => {
                if v.kind == VertexKind::Start {
                    v.angle + std::f32::consts::PI
                } else {
                    v.angle
                }
            }
            Some(a) => parse_angle(a).unwrap_or(0.0),
            None => 0.0,
        };
        let stroke_units = me.attribute_ns(None, "markerUnits") != Some("userSpaceOnUse");
        let scale = if stroke_units { sw } else { 1.0 };
        if parse::view_box_disabled(me.attribute_ns(None, "viewBox")) {
            self.leave();
            return;
        }
        let vb = me.attribute_ns(None, "viewBox").and_then(parse::view_box);
        let ar = parse::aspect_ratio(me.attribute_ns(None, "preserveAspectRatio").unwrap_or(""));
        let port = Rect::new(0.0, 0.0, mw, mh);
        let vbt = vb.map_or(Affine::IDENTITY, |vb| {
            parse::view_box_transform(vb, ar, port)
        });
        let rx = num_attr("refX", 0.0);
        let ry = num_attr("refY", 0.0);
        let r = vbt.apply(Point::new(rx, ry));
        let base = Affine::translate(v.point.x, v.point.y)
            * Affine::rotate(angle)
            * Affine::scale(scale)
            * Affine::translate(-r.x, -r.y);
        let clip = ms.cv.overflow_x != Overflow::Visible || ms.cv.overflow_y != Overflow::Visible;
        self.list.push_transform(base);
        if clip {
            let c = vb.map_or(port, |vb| path::map_rect(vbt, vb).intersect(&port));
            self.list
                .push_clip(Shape::Rect(if vb.is_some() { port } else { c }));
        }
        self.list.push_transform(vbt);
        let mut inner = st.clone();
        inner.ctm = st.ctm * base * vbt;
        inner.instance = false;
        inner.context = Some(ctx.clone());
        if let Some(vb) = vb {
            inner.vw = vb.width();
            inner.vh = vb.height();
        } else {
            inner.vw = mw;
            inner.vh = mh;
        }
        for c in dom.children(m) {
            self.render_node(c, &ms, &inner);
        }
        self.list.pop();
        if clip {
            self.list.pop();
        }
        self.list.pop();
        self.leave();
    }

    // ------------------------------------------------------------ bounding boxes

    /// The object bounding box of `node` in its user space (before its
    /// own transform), without stroke.
    pub(crate) fn bbox(&mut self, node: NodeId, style: &Style, st: &State) -> Option<Rect> {
        let dom = self.dom;
        let e = dom.element(node)?;
        if !self.spend() {
            return None;
        }
        let name: &str = &e.local_name;
        match name {
            n if is_shape(n) => self
                .geometry(e, style, st)
                .and_then(|(g, _)| path::bbox(&g)),
            "text" => crate::text::text_bbox(self, node, style, st),
            "image" => crate::image::image_rect(self, e, style, st),
            "foreignObject" => self.foreign_rect(style, st),
            "g" | "a" | "switch" | "svg" | "symbol" | "clipPath" | "mask" | "marker" => {
                let mut out = None;
                for c in dom.children(node) {
                    let Some(ce) = dom.element(c) else { continue };
                    if ce.namespace != Some(Namespace::Svg)
                        || !is_graphic(&ce.local_name)
                        || !is_active(dom, c)
                    {
                        continue;
                    }
                    let cs = self.style_for(c, Some(style), st.instance);
                    if cs.cv.display == Display::None {
                        continue;
                    }
                    let local = self.local_transform(c, ce, &cs, st);
                    if let Some(b) = self.bbox(c, &cs, st) {
                        out = path::union(out, Some(path::map_rect(local, b)));
                    }
                }
                out
            }
            "use" => {
                let target = href(e).and_then(|h| self.lookup(h, &[]))?;
                if self.dom.is_inclusive_ancestor(target, node) || !self.enter(target) {
                    return None;
                }
                let x = st.x(style.svg.x);
                let y = st.y(style.svg.y);
                let te = dom.element(target)?;
                let ts = self.style_for(target, Some(style), true);
                let mut inner = st.clone();
                inner.instance = true;
                let local = if matches!(&*te.local_name, "symbol" | "svg") {
                    Affine::IDENTITY
                } else {
                    self.local_transform(target, te, &ts, &inner)
                };
                let b = self.bbox(target, &ts, &inner);
                self.leave();
                b.map(|b| path::map_rect(Affine::translate(x, y) * local, b))
            }
            _ => None,
        }
    }
}

/// An isolated group started for a clip path or mask.
pub(crate) struct GroupToken {
    node: NodeId,
    region: Rect,
    transform: Affine,
    bbox: Option<Rect>,
}

/// The `mask` reference of an element: the first mask layer's image when
/// it is a fragment URL.
fn mask_reference(cv: &ComputedValues) -> Option<String> {
    let layers = &cv.backgrounds.mask.layers;
    let first = layers.images.first()?;
    match first {
        Some(rustomium_style::computed::CssImage::Url(u)) if u.contains('#') => Some(u.to_string()),
        _ => None,
    }
}

/// A `width`/`height` used value: `auto` gives `auto_value`.
pub(crate) fn size_or(size: CssSize, basis: f32, auto_value: f32) -> f32 {
    match size {
        CssSize::LengthPercentage(lp) => parse::sane(lp.px + lp.fraction * basis).max(0.0),
        _ => auto_value,
    }
}

/// A rectangle with elliptical corners.
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) -> Path {
    if rx <= 0.0 || ry <= 0.0 {
        return Path::rect(Rect::new(x, y, x + w, y + h));
    }
    let mut p = Path::new();
    p.move_to(x + rx, y);
    p.line_to(x + w - rx, y);
    path::arc_to(
        &mut p,
        (x + w - rx, y),
        (rx, ry),
        0.0,
        false,
        true,
        (x + w, y + ry),
    );
    p.line_to(x + w, y + h - ry);
    path::arc_to(
        &mut p,
        (x + w, y + h - ry),
        (rx, ry),
        0.0,
        false,
        true,
        (x + w - rx, y + h),
    );
    p.line_to(x + rx, y + h);
    path::arc_to(
        &mut p,
        (x + rx, y + h),
        (rx, ry),
        0.0,
        false,
        true,
        (x, y + h - ry),
    );
    p.line_to(x, y + ry);
    path::arc_to(&mut p, (x, y + ry), (rx, ry), 0.0, false, true, (x + rx, y));
    p.close();
    p
}

/// An angle attribute (`orient`): a number in degrees or with a unit.
fn parse_angle(s: &str) -> Option<f32> {
    let s = s.trim();
    let (num, factor) = if let Some(n) = s.strip_suffix("deg") {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix("grad") {
        (n, 0.9)
    } else if let Some(n) = s.strip_suffix("rad") {
        (n, 180.0 / std::f32::consts::PI)
    } else if let Some(n) = s.strip_suffix("turn") {
        (n, 360.0)
    } else {
        (s, 1.0)
    };
    parse::number(num).map(|v| (v * factor).to_radians())
}

/// A 4×4 matrix, row-major (`m[row][col]`), acting on column vectors.
type Mat4 = [[f64; 4]; 4];

const IDENTITY4: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn mul4(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for (r, row) in out.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

fn translate4(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY4;
    m[0][3] = f64::from(x);
    m[1][3] = f64::from(y);
    m[2][3] = f64::from(z);
    m
}

fn scale4(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY4;
    m[0][0] = f64::from(x);
    m[1][1] = f64::from(y);
    m[2][2] = f64::from(z);
    m
}

fn from_2d(a: Affine) -> Mat4 {
    let [a, b, c, d, e, f] = a.0;
    [
        [a, c, 0.0, e],
        [b, d, 0.0, f],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// Rotation by `deg` degrees about the axis (x, y, z) (CSS Transforms 2).
fn rotate4(x: f32, y: f32, z: f32, deg: f32) -> Mat4 {
    let (x, y, z) = (f64::from(x), f64::from(y), f64::from(z));
    let len = (x * x + y * y + z * z).sqrt();
    if len == 0.0 || !len.is_finite() {
        return IDENTITY4;
    }
    let (x, y, z) = (x / len, y / len, z / len);
    let (s, c) = f64::from(deg).to_radians().sin_cos();
    let t = 1.0 - c;
    [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y, 0.0],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x, 0.0],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// The 2D matrix of the CSS transform properties for reference box `rb`.
/// `attr` replaces the `transform` list (the SVG attribute). 3D
/// functions are composed in 3D and the result is flattened onto the
/// z = 0 plane; a perspective that keeps that plane parallel to the
/// screen (e.g. `perspective() translateZ()`) is exact.
fn css_matrix(
    t: &rustomium_style::computed::TransformValues,
    rb: Rect,
    attr: Option<Affine>,
) -> Affine {
    let w = rb.width();
    let h = rb.height();
    let ox = rb.x0 + t.origin.0.resolve(w);
    let oy = rb.y0 + t.origin.1.resolve(h);
    let oz = t.origin.2;
    let mut m = translate4(ox, oy, oz);
    if let Some((x, y, z)) = t.translate {
        m = mul4(&m, &translate4(x.resolve(w), y.resolve(h), z));
    }
    if let Some(r) = t.rotate {
        m = mul4(&m, &rotate4(r.x, r.y, r.z, r.angle));
    }
    if let Some((x, y, z)) = t.scale {
        m = mul4(&m, &scale4(x, y, z));
    }
    for f in &t.transform {
        let fm = match *f {
            TransformFunction::Matrix(v) => from_2d(Affine(v.map(f64::from))),
            TransformFunction::Matrix3d(a) => {
                let mut r = [[0.0; 4]; 4];
                for (col, chunk) in a.chunks(4).enumerate() {
                    for (row, v) in chunk.iter().enumerate() {
                        r[row][col] = f64::from(*v);
                    }
                }
                r
            }
            TransformFunction::Translate(x, y, z) => translate4(x.resolve(w), y.resolve(h), z.px),
            TransformFunction::Scale(x, y, z) => scale4(x, y, z),
            TransformFunction::Rotate(a) => rotate4(0.0, 0.0, 1.0, a),
            TransformFunction::Rotate3d(x, y, z, a) => rotate4(x, y, z, a),
            TransformFunction::Skew(ax, ay) => {
                from_2d(Affine::skew(ax.to_radians(), ay.to_radians()))
            }
            TransformFunction::Perspective(Some(d)) if d.px > 0.0 => {
                let mut p = IDENTITY4;
                p[3][2] = -1.0 / f64::from(d.px.max(1.0));
                p
            }
            TransformFunction::Perspective(_) => IDENTITY4,
        };
        m = mul4(&m, &fm);
    }
    if let Some(a) = attr {
        m = mul4(&m, &from_2d(a));
    }
    m = mul4(&m, &translate4(-ox, -oy, -oz));
    // Flatten: points (x, y, 0, 1) map to (m00 x + m01 y + m03, …) / w.
    let mut out = Affine([m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3]]);
    let w4 = m[3][3];
    if m[3][0].abs() < 1e-12 && m[3][1].abs() < 1e-12 && w4.abs() > 1e-12 {
        out = Affine(out.0.map(|v| v / w4));
    }
    if out.0.iter().all(|v| v.is_finite()) {
        parse::snap(out)
    } else {
        Affine::IDENTITY
    }
}

/// Whether `list` (or a list it embeds, up to a few levels) has a group
/// that blends with what is under it in a mode other than normal.
fn blends(list: &DisplayList, depth: usize) -> bool {
    list.items().iter().any(|i| match i {
        DisplayItem::PushBlend(m) => *m != rustomium_gfx::BlendMode::Normal,
        DisplayItem::List(l) => depth < 8 && blends(l, depth + 1),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angles() {
        assert!((parse_angle("90").unwrap() - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert!((parse_angle("0.5turn").unwrap() - std::f32::consts::PI).abs() < 1e-5);
        assert!(parse_angle("x").is_none());
    }

    #[test]
    fn blending_content_is_found_in_embedded_lists() {
        let mut inner = DisplayList::new();
        inner.push_blend(rustomium_gfx::BlendMode::Difference);
        inner.pop();
        let inner = Arc::new(inner);
        let mut outer = DisplayList::new();
        outer.push_blend(rustomium_gfx::BlendMode::Normal);
        outer.pop();
        assert!(!blends(&outer, 0));
        outer.push_list(inner);
        assert!(blends(&outer, 0));
    }
}
